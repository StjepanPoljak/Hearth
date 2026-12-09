use anyhow::{ anyhow, bail, Context, Result };
use object::{ Object, ObjectSection };
use crate::{ VirtioDevice, DescChain, GuestError, GuestMemory, gpa_to_host, read_guest_ptr, write_guest_ptr, read_file, PAGE_SIZE };
use std::sync::atomic::{ fence, Ordering };

/* virtio-bpf, a proof of concept: Hearth loads the BPF programs of an
 * object file into the guest's kernel, through the guest's virtio-bpf
 * driver, and prints what they write to their ring buffer, which it
 * reads straight from guest memory: tracing the guest from the host.
 * Each program runs at a tracepoint (tp_btf), or as a kernel function
 * is called (fentry) or returns (fexit).
 *
 * The device asks, the driver answers: the driver keeps one chain on the
 * queue, its reply to the last request and room for the next. The
 * requests, in order: create the ring buffer, give its pages, and load
 * and attach each program. The format is the driver's
 * include/uapi/linux/virtio_bpf.h. Over vsock, Hearth can then load the
 * programs again, and close the ones before. */

/* Not assigned by the virtio specification. */
const VIRTIO_ID_BPF: u32 = 0xbf;
const OP_BPF: u32 = 1;
const OP_RINGBUF: u32 = 2;
/* Over vsock only, include/uapi/linux/vsock_bpf.h. */
const OP_CLOSE: u32 = 3;
const MAX_BUFS: usize = 4;

/* From the bpf() ABI, include/uapi/linux/bpf.h. */
const BPF_MAP_CREATE: u32 = 0;
const BPF_PROG_LOAD: u32 = 5;
const BPF_RAW_TRACEPOINT_OPEN: u32 = 17;
const BPF_MAP_TYPE_RINGBUF: u32 = 27;
const BPF_PROG_TYPE_TRACING: u32 = 26;
const BPF_TRACE_RAW_TP: u32 = 23;
const BPF_TRACE_FENTRY: u32 = 24;
const BPF_TRACE_FEXIT: u32 = 25;
const BPF_PSEUDO_MAP_FD: u8 = 1;
const BPF_RINGBUF_BUSY_BIT: u32 = 1 << 31;
const BPF_RINGBUF_DISCARD_BIT: u32 = 1 << 30;
const BPF_RINGBUF_HDR_SZ: u64 = 8;

const RINGBUF_SIZE: u32 = 64 << 10;
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/* BTF kinds, from include/uapi/linux/btf.h. */
const BTF_KIND_TYPEDEF: usize = 8;
const BTF_KIND_FUNC: usize = 12;

/* The sections a program can be in, as libbpf names them: the prefix,
 * how the program attaches, and the BTF type it attaches to, by kind
 * and by a prefix to its name. The kernel describes each tracepoint
 * with a typedef, and each function with a FUNC. */
const SECTIONS: [(&str, u32, usize, &str); 3] = [
    ("tp_btf/", BPF_TRACE_RAW_TP, BTF_KIND_TYPEDEF, "btf_trace_"),
    ("fentry/", BPF_TRACE_FENTRY, BTF_KIND_FUNC, ""),
    ("fexit/", BPF_TRACE_FEXIT, BTF_KIND_FUNC, "")
];

/* A program from a clang -target bpf object: the instructions of a
 * section from SECTIONS, where they refer to the ring buffer, and the
 * BTF type in the guest kernel that the program attaches to. */
pub(crate) struct Program {
    section: String,
    attach_type: u32,
    btf_id: u32,
    insns: Vec<u8>,
    map_refs: Vec<usize>
}

impl Program {
    /* Every program in the object, one per section from SECTIONS. */
    pub(crate) fn load_all(path: &str, kernel: &str) -> Result<Vec<Self>> {
        let data = read_file(path)?;
        let elf = object::File::parse(&*data).with_context(|| format!("{} is not an ELF object", path))?;
        let mut programs = vec![];
        for section in elf.sections() {
            let name = section.name()?;
            let Some(&(prefix, attach_type, kind, type_prefix)) =
                SECTIONS.iter().find(|(prefix, ..)| name.starts_with(prefix)) else { continue };
            /* The programs have one map, the ring buffer, so every
             * relocation is a reference to it: a 64-bit load of its
             * address. */
            let map_refs = section.relocations().map(|(offset, _)| offset as usize).collect();
            let btf_id = btf_id(kernel, kind, &format!("{}{}", type_prefix, &name[prefix.len()..]))?;
            programs.push(Program { section: name.to_string(), attach_type, btf_id, insns: section.data()?.to_vec(), map_refs });
        }
        if programs.is_empty() {
            bail!("{} has no tp_btf/TRACEPOINT, fentry/FUNCTION or fexit/FUNCTION section", path);
        }
        Ok(programs)
    }

    /* The instructions, with the map references pointing to map_fd. */
    fn insns(&self, map_fd: u32) -> Vec<u8> {
        let mut insns = self.insns.clone();
        for &insn in &self.map_refs {
            /* struct bpf_insn: code, dst_reg:4 src_reg:4, off, imm */
            insns[insn + 1] = (insns[insn + 1] & 0x0f) | (BPF_PSEUDO_MAP_FD << 4);
            insns[insn + 4..insn + 8].copy_from_slice(&map_fd.to_le_bytes());
        }
        insns
    }
}

/* The requests, one after another, whichever way they reach the guest:
 * the virtio-bpf device here, or a vsock connection (vsock.rs). */
/* What the guest is answering. */
#[derive(Clone, Copy)]
enum Step {
    Start,
    CreateMap,
    MapRingBuffer,
    Load(usize),
    Attach(usize),
    /* Closing the fds in BpfLoader::closing. */
    Close,
    /* Nothing asked: the programs run, or the first ones failed. */
    Idle
}

pub struct BpfLoader {
    /* For messages: the transport, e.g. "virtio-bpf". */
    name: &'static str,
    mem: GuestMemory,
    programs: Vec<Program>,
    step: Step,
    map_fd: u32,
    /* The fds of the programs and their links, as the guest gave them. */
    fds: Vec<u32>,
    /* While loading programs again: the fds of the ones running. */
    running: Option<Vec<u32>>,
    /* What to load again once the guest has answered. */
    pending: Option<Vec<Program>>,
    closing: Vec<u32>
}

impl BpfLoader {
    pub fn new(name: &'static str, path: &str, kernel: &str, mem: GuestMemory) -> Result<Self> {
        let programs = Program::load_all(path, kernel)?;
        for program in &programs {
            println!("{}: {} for {} (BTF type {}).\r", name, path, program.section, program.btf_id);
        }
        Ok(BpfLoader { name, mem, programs, step: Step::Start, map_fd: 0, fds: vec![],
                       running: None, pending: None, closing: vec![] })
    }

    /* The first request, which answers nothing. */
    pub fn first_request(&mut self) -> Option<Vec<u8>> {
        self.next_request(0, vec![])
    }

    /* The next request, given the guest's reply to the last, a struct
     * virtio_bpf_reply; None when there is nothing more for now. */
    pub fn next_request_for(&mut self, reply: &[u8]) -> Result<Option<Vec<u8>>, GuestError> {
        if reply.len() < 8 || reply.len() % 8 != 0 {
            return Err(GuestError(format!("reply of {} bytes", reply.len())));
        }
        let mut words = reply.chunks(8).map(|w| u64::from_le_bytes(w.try_into().unwrap()));
        let ret = words.next().unwrap() as i64;
        Ok(self.next_request(ret, words.collect()))
    }

    /* Loads these programs in place of the ones running, which are closed
     * once all of them are attached. The request to send now, if the
     * guest is not answering another. */
    pub(crate) fn reload(&mut self, programs: Vec<Program>) -> Option<Vec<u8>> {
        println!("{}: loading {} programs again.\r", self.name, programs.len());
        self.pending = Some(programs);
        match self.step {
            Step::Idle => self.idle(),
            _ => None
        }
    }

    /* What a step does, for messages. */
    fn describe(&self, step: Step) -> String {
        match step {
            Step::CreateMap => "Creating the ring buffer".into(),
            Step::MapRingBuffer => "Mapping the ring buffer".into(),
            Step::Load(i) => format!("Loading {}", self.programs[i].section),
            Step::Attach(i) => format!("Attaching {}", self.programs[i].section),
            Step::Close => format!("Closing fd {}", self.closing[0]),
            Step::Start | Step::Idle => String::new()
        }
    }

    fn load(&self, i: usize) -> Vec<u8> {
        let program = &self.programs[i];
        let insns = program.insns(self.map_fd);
        let attr = attr(&[(0, BPF_PROG_TYPE_TRACING), (4, insns.len() as u32 / 8),
                          (68, program.attach_type), (108, program.btf_id)]);
        /* The license: GPL lets the program call any helper. */
        bpf(BPF_PROG_LOAD, &attr, &[(8, &insns), (16, b"GPL\0")])
    }

    /* Starts loading what is pending, or rests. */
    fn idle(&mut self) -> Option<Vec<u8>> {
        let Some(programs) = self.pending.take() else {
            self.step = Step::Idle;
            return None;
        };
        self.programs = programs;
        self.running = Some(std::mem::take(&mut self.fds));
        self.step = Step::Load(0);
        Some(self.load(0))
    }

    /* Closes these fds, the last first, so links before programs. */
    fn close(&mut self, fds: Vec<u32>, what: &str) -> Option<Vec<u8>> {
        if !fds.is_empty() {
            println!("{}: closing the {} fds of {}.\r", self.name, fds.len(), what);
        }
        self.closing = fds.into_iter().rev().collect();
        match self.closing.first() {
            Some(&fd) => {
                self.step = Step::Close;
                Some(request(OP_CLOSE, fd, &[], &[]))
            }
            None => self.idle()
        }
    }

    /* A program failed to load or attach: the first ones stay as far as
     * they got, but programs loaded again are closed, and the ones that
     * ran before them run on. */
    fn failed(&mut self) -> Option<Vec<u8>> {
        let Some(running) = self.running.take() else {
            self.step = Step::Idle;
            return None;
        };
        println!("{}: the programs before run on.\r", self.name);
        let new = std::mem::replace(&mut self.fds, running);
        self.close(new, "the programs that failed")
    }

    /* The next request, given the guest's reply to the last: what bpf()
     * returned, then any addresses. None when there is nothing more. */
    fn next_request(&mut self, ret: i64, addrs: Vec<u64>) -> Option<Vec<u8>> {
        if ret < 0 && !matches!(self.step, Step::Start | Step::Idle) {
            let err = std::io::Error::from_raw_os_error(-ret as i32);
            println!("{}: {} failed: {}.\r", self.name, self.describe(self.step), err);
            match self.step {
                Step::Load(_) | Step::Attach(_) => return self.failed(),
                Step::Close => (),
                _ => {
                    self.step = Step::Idle;
                    return None;
                }
            }
        }
        let (step, req) = match self.step {
            Step::Start => (Step::CreateMap,
                            bpf(BPF_MAP_CREATE, &attr(&[(0, BPF_MAP_TYPE_RINGBUF), (12, RINGBUF_SIZE)]), &[])),
            Step::CreateMap => {
                self.map_fd = ret as u32;
                (Step::MapRingBuffer, request(OP_RINGBUF, self.map_fd, &[], &[]))
            }
            /* The ring buffer outlives the programs, which all write to it. */
            Step::MapRingBuffer => {
                let (name, mem) = (self.name, self.mem.clone());
                std::thread::spawn(move || read_ring_buffer(name, mem, addrs));
                (Step::Load(0), self.load(0))
            }
            /* No name: the program was loaded for what it attaches to. */
            Step::Load(i) => {
                self.fds.push(ret as u32);
                (Step::Attach(i), bpf(BPF_RAW_TRACEPOINT_OPEN, &attr(&[(8, ret as u32)]), &[]))
            }
            Step::Attach(i) => {
                self.fds.push(ret as u32);
                if i + 1 < self.programs.len() {
                    (Step::Load(i + 1), self.load(i + 1))
                } else {
                    println!("{}: {} attached; printing what they write.\r", self.name, self.programs.len());
                    let running = self.running.take().unwrap_or_default();
                    return self.close(running, "the programs before");
                }
            }
            Step::Close => {
                self.closing.remove(0);
                match self.closing.first() {
                    Some(&fd) => (Step::Close, request(OP_CLOSE, fd, &[], &[])),
                    None => return self.idle()
                }
            }
            Step::Idle => return None
        };
        self.step = step;
        Some(req)
    }
}

/* A union bpf_attr with these u32 fields set, by offset, and as long as
 * they need; the driver puts in the pointers. */
fn attr(fields: &[(usize, u32)]) -> Vec<u8> {
    let mut attr = vec![0; fields.iter().map(|(off, _)| (off + 4).next_multiple_of(8)).max().unwrap_or(0)];
    for &(off, val) in fields {
        attr[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }
    attr
}

fn bpf(cmd: u32, attr: &[u8], bufs: &[(u32, &[u8])]) -> Vec<u8> {
    request(OP_BPF, cmd, attr, bufs)
}

/* The ID of the type of this kind and name in the kernel ELF's BTF, its
 * .BTF section. That is a header, then the types, numbered from 1: each a
 * struct btf_type of 12 bytes (name, info, size or type), followed by
 * as many bytes as its kind takes. */
fn btf_id(kernel: &str, wanted_kind: usize, name: &str) -> Result<u32> {
    /* For each kind, the bytes after its struct btf_type: one part of
     * a fixed size, and one per element, vlen of them; as the kernel's
     * struct btf_layout describes them, in include/uapi/linux/btf.h. */
    const KINDS: [(usize, usize); 23] = [
        (0, 0),  /* UNKN */
        (4, 0),  /* INT: encoding */
        (0, 0),  /* PTR */
        (12, 0), /* ARRAY: struct btf_array */
        (0, 12), /* STRUCT: struct btf_member each */
        (0, 12), /* UNION */
        (0, 8),  /* ENUM: struct btf_enum each */
        (0, 0),  /* FWD */
        (0, 0),  /* TYPEDEF */
        (0, 0),  /* VOLATILE */
        (0, 0),  /* CONST */
        (0, 0),  /* RESTRICT */
        (0, 0),  /* FUNC */
        (0, 8),  /* FUNC_PROTO: struct btf_param each */
        (4, 0),  /* VAR: struct btf_var */
        (0, 12), /* DATASEC: struct btf_var_secinfo each */
        (0, 0),  /* FLOAT */
        (4, 0),  /* DECL_TAG: struct btf_decl_tag */
        (0, 0),  /* TYPE_TAG */
        (0, 12), /* ENUM64: struct btf_enum64 each */
        (4, 4),  /* LOC_PARAM: flags, then a value each */
        (0, 4),  /* LOC_PROTO: a type ID each */
        (0, 12)  /* LOCSEC: struct btf_loc each */
    ];

    let data = read_file(kernel)?;
    let elf = object::File::parse(&*data).with_context(|| format!("{} is not an ELF", kernel))?;
    let btf = elf.section_by_name(".BTF").ok_or(anyhow!("{} has no BTF", kernel))?.data()?;
    let u32_at = |off: usize| btf.get(off..off + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()));
    if btf.get(..2) != Some(&[0x9f, 0xeb]) {
        bail!("{}: .BTF is not BTF", kernel);
    }
    let hdr_len = u32_at(4) as usize;
    let (types, types_end) = (hdr_len + u32_at(8) as usize, hdr_len + (u32_at(8) + u32_at(12)) as usize);
    let strings = hdr_len + u32_at(16) as usize;

    let wanted = format!("{}\0", name);
    let (mut off, mut id) = (types, 1);
    while off + 12 <= types_end {
        let (name_off, info) = (u32_at(off) as usize, u32_at(off + 4));
        /* Before Linux 7.4, kind was 5 bits and vlen 16, with the bits
         * between them zero, so the wider fields read older BTF too. */
        let (kind, vlen) = ((info >> 24 & 0x7f) as usize, (info & 0xff_ffff) as usize);
        let type_name = btf.get(strings + name_off..).unwrap_or(&[]);
        if kind == wanted_kind && type_name.starts_with(wanted.as_bytes()) {
            return Ok(id);
        }
        let (fixed, per_elem) = KINDS.get(kind).ok_or(anyhow!("{}: BTF kind {} is new to Hearth", kernel, kind))?;
        off += 12 + fixed + vlen * per_elem;
        id += 1;
    }
    bail!("{}: no {} in its BTF; is there such a tracepoint or function, and not inlined?", kernel, name)
}

/* A struct virtio_bpf_req: each buffer goes after the attr, and its
 * address into the attr at the offset given with it. */
fn request(op: u32, arg: u32, attr: &[u8], bufs: &[(u32, &[u8])]) -> Vec<u8> {
    let mut req = vec![];
    for val in [op, arg, attr.len() as u32, bufs.len() as u32] {
        req.extend(val.to_le_bytes());
    }
    for i in 0..MAX_BUFS {
        let (off, len) = bufs.get(i).map_or((0, 0), |(off, buf)| (*off, buf.len() as u32));
        req.extend(off.to_le_bytes());
        req.extend(len.to_le_bytes());
    }
    req.extend(attr);
    for (_, buf) in bufs {
        req.extend(*buf);
    }
    req
}

/* Reads the guest's BPF ring buffer as libbpf's ring_buffer__poll() does,
 * but through guest physical memory: addrs are the consumer position
 * page, the producer position page, then the data pages, which need not
 * be contiguous. Each record is printed as text. */
fn read_ring_buffer(name: &str, mem: GuestMemory, addrs: Vec<u64>) {
    let page = PAGE_SIZE;
    let (consumer, producer, data) = (addrs[0], addrs[1], &addrs[2..]);
    let mask = data.len() as u64 * page - 1;
    let ptr = |gpa: u64, len: usize| gpa_to_host(&mem, gpa, len).expect("ring buffer outside guest memory");
    let byte = |pos: u64| -> u8 {
        let off = pos & mask;
        read_guest_ptr(ptr(data[(off / page) as usize] + off % page, 1))
    };

    loop {
        let mut cons: u64 = read_guest_ptr(ptr(consumer, 8));
        let prod: u64 = read_guest_ptr(ptr(producer, 8));
        fence(Ordering::Acquire);
        while cons < prod {
            /* The header: the record's length and two flags, then its
             * page offset, which is only for the kernel. */
            let len = u32::from_le_bytes([byte(cons), byte(cons + 1), byte(cons + 2), byte(cons + 3)]);
            fence(Ordering::Acquire);
            if len & BPF_RINGBUF_BUSY_BIT != 0 {
                break;
            }
            let size = (len & !(BPF_RINGBUF_BUSY_BIT | BPF_RINGBUF_DISCARD_BIT)) as u64;
            if len & BPF_RINGBUF_DISCARD_BIT == 0 {
                let record: Vec<u8> = (0..size).map(|i| byte(cons + BPF_RINGBUF_HDR_SZ + i))
                    .take_while(|&b| b != 0).collect();
                println!("{}: {}\r", name, String::from_utf8_lossy(&record));
            }
            cons += (BPF_RINGBUF_HDR_SZ + size + 7) & !7;
        }
        /* Frees the space for the program. */
        fence(Ordering::Release);
        write_guest_ptr(ptr(consumer, 8), cons);
        std::thread::sleep(POLL_INTERVAL);
    }
}

pub struct VirtioBpf {
    loader: BpfLoader
}

impl VirtioBpf {
    pub fn new(path: &str, kernel: &str, mem: GuestMemory) -> Result<Self> {
        Ok(VirtioBpf { loader: BpfLoader::new("virtio-bpf", path, kernel, mem)? })
    }
}

impl VirtioDevice for VirtioBpf {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_BPF
    }

    fn name(&self) -> &'static str {
        "virtio-bpf"
    }

    fn features(&self, _sel: u32) -> u32 {
        0
    }

    fn queue_num_max(&self, queue: u32) -> u32 {
        match queue {
            0 => 4,
            _ => 0
        }
    }

    fn read_config(&mut self, _offset: u32, _data: &mut [u8]) -> Result<()> {
        Ok(())
    }

    /* Reads the reply and writes the next request; returns its length,
     * 0 when there is none. */
    fn process(&mut self, _queue: u32, chain: &mut DescChain) -> Result<u32, GuestError> {
        let Some(req) = self.loader.next_request_for(&chain.read_buf)? else { return Ok(0) };

        let Some(buf) = chain.write_buf.first_mut().filter(|buf| buf.len() >= req.len()) else {
            return Err(GuestError(format!("no room for a {}-byte request", req.len())));
        };
        buf[..req.len()].copy_from_slice(&req);
        Ok(req.len() as u32)
    }
}

