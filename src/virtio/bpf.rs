use anyhow::{ anyhow, bail, Context, Result };
use object::{ Object, ObjectSection };
use crate::{ VirtioDevice, DescChain, GuestError, GuestMemory, gpa_to_host, read_guest_ptr, write_guest_ptr, read_file, PAGE_SIZE };
use std::collections::VecDeque;
use std::sync::atomic::{ fence, Ordering };
use std::sync::mpsc::Sender;
use serde_json::{ json, Value };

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
 * include/uapi/linux/virtio_bpf.h. Over vsock, the QMP monitor can then
 * load, attach, detach and unload programs while the guest runs. */

/* Not assigned by the virtio specification. */
const VIRTIO_ID_BPF: u32 = 0xbf;
const OP_BPF: u32 = 1;
const OP_RINGBUF: u32 = 2;
/* Over vsock only, include/uapi/linux/vsock_bpf.h. */
const OP_CLOSE: u32 = 3;
/* virtio-bpf's request has room for this many buffers, always. */
const VIRTIO_MAX_BUFS: usize = 4;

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
/* What the guest's loader is asked to do: by --bpf at boot, or the QMP
 * monitor. Programs are known by the IDs Hearth gives them. */
pub(crate) enum Job {
    /* Load an object's programs, and attach them, or not. */
    Load { object: String, programs: Vec<Program>, attach: bool },
    Attach(u32),
    Detach(u32),
    Unload(u32)
}

/* What a job returns, as a QMP reply would: a value, or why it failed. */
pub(crate) type JobResult = Result<Value, String>;

/* A program loaded in the guest. */
struct Loaded {
    id: u32,
    object: String,
    section: String,
    prog_fd: u32,
    /* While it is attached. */
    link_fd: Option<u32>
}

/* One request to the guest, within a job. */
#[derive(Clone, Copy)]
enum Action {
    /* The job's program at this index. */
    Load(usize),
    Attach(u32),
    Close(u32)
}

/* The job the guest is working through. */
struct Running {
    job: Job,
    reply: Option<Sender<JobResult>>,
    actions: VecDeque<Action>,
    current: Option<Action>,
    /* The programs it loaded, to close again if it fails. */
    created: Vec<u32>,
    error: Option<String>
}

/* Before any job: the ring buffer, which all the programs write to. */
#[derive(Clone, Copy, PartialEq)]
enum Setup {
    Start,
    CreateMap,
    MapRingBuffer,
    Ready,
    Failed
}

pub struct BpfLoader {
    /* For messages: the transport, e.g. "virtio-bpf". */
    name: &'static str,
    mem: GuestMemory,
    setup: Setup,
    map_fd: u32,
    loaded: Vec<Loaded>,
    next_id: u32,
    jobs: VecDeque<(Job, Option<Sender<JobResult>>)>,
    running: Option<Running>
}

impl BpfLoader {
    pub fn new(name: &'static str, mem: GuestMemory) -> Self {
        BpfLoader { name, mem, setup: Setup::Start, map_fd: 0, loaded: vec![], next_id: 1,
                    jobs: VecDeque::new(), running: None }
    }

    /* The programs of an object, as a job that loads and attaches them. */
    pub(crate) fn load_job(&self, path: &str, kernel: &str, attach: bool) -> Result<Job> {
        let programs = Program::load_all(path, kernel)?;
        for program in &programs {
            println!("{}: {} for {} (BTF type {}).\r", self.name, path, program.section, program.btf_id);
        }
        Ok(Job::Load { object: path.to_string(), programs, attach })
    }

    /* Whether the guest's loader is there to take jobs. */
    pub(crate) fn ready(&self) -> bool {
        self.setup == Setup::Ready
    }

    /* Queues a job, whose result goes to reply. The request to send now,
     * if the guest is not answering another. */
    pub(crate) fn submit(&mut self, job: Job, reply: Option<Sender<JobResult>>) -> Option<Vec<u8>> {
        self.jobs.push_back((job, reply));
        match (self.setup, &self.running) {
            (Setup::Ready, None) => self.next_job(),
            _ => None
        }
    }

    /* The programs loaded, for QMP's bpf-list. */
    pub(crate) fn list(&self) -> Value {
        Value::Array(self.loaded.iter().map(|p| json!({
            "id": p.id, "object": p.object, "section": p.section, "attached": p.link_fd.is_some()
        })).collect())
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

    fn find(&self, id: u32) -> Option<&Loaded> {
        self.loaded.iter().find(|p| p.id == id)
    }

    /* The next request, given the guest's reply to the last: what bpf()
     * returned, then any addresses. */
    fn next_request(&mut self, ret: i64, addrs: Vec<u64>) -> Option<Vec<u8>> {
        let err = || std::io::Error::from_raw_os_error(-ret as i32);
        match self.setup {
            Setup::Start => {
                self.setup = Setup::CreateMap;
                return Some(bpf(BPF_MAP_CREATE, &attr(&[(0, BPF_MAP_TYPE_RINGBUF), (12, RINGBUF_SIZE)]), &[]));
            }
            Setup::CreateMap | Setup::MapRingBuffer if ret < 0 => {
                println!("{}: Creating the ring buffer failed: {}.\r", self.name, err());
                self.setup = Setup::Failed;
                return None;
            }
            Setup::CreateMap => {
                self.map_fd = ret as u32;
                self.setup = Setup::MapRingBuffer;
                return Some(request(OP_RINGBUF, self.map_fd, &[], &[]));
            }
            /* The ring buffer outlives the programs, which all write to it. */
            Setup::MapRingBuffer => {
                let (name, mem) = (self.name, self.mem.clone());
                std::thread::spawn(move || read_ring_buffer(name, mem, addrs));
                self.setup = Setup::Ready;
                return self.next_job();
            }
            Setup::Failed => return None,
            Setup::Ready => ()
        }
        let current = self.running.as_mut()?.current.take();
        if ret < 0 && matches!(current, Some(Action::Load(_) | Action::Attach(_))) {
            let what = match (current, &self.running.as_ref().unwrap().job) {
                (Some(Action::Load(i)), Job::Load { programs, .. }) => format!("Loading {}", programs[i].section),
                (Some(Action::Attach(id)), _) =>
                    format!("Attaching {}", self.find(id).map_or("", |p| p.section.as_str())),
                _ => unreachable!()
            };
            self.running.as_mut().unwrap().error = Some(format!("{} failed: {}", what, err()));
            self.roll_back();
            return self.step();
        }
        let running = self.running.as_mut().unwrap();
        match (current, ret < 0) {
            (Some(Action::Load(i)), false) => {
                let Job::Load { object, programs, attach } = &running.job else { unreachable!() };
                let id = self.next_id;
                self.next_id += 1;
                self.loaded.push(Loaded { id, object: object.clone(), section: programs[i].section.clone(),
                                          prog_fd: ret as u32, link_fd: None });
                running.created.push(id);
                if *attach {
                    running.actions.push_front(Action::Attach(id));
                }
            }
            (Some(Action::Attach(id)), false) => {
                if let Some(p) = self.loaded.iter_mut().find(|p| p.id == id) {
                    p.link_fd = Some(ret as u32);
                }
            }
            (Some(Action::Close(fd)), true) => {
                println!("{}: Closing fd {} failed: {}.\r", self.name, fd, err());
            }
            _ => ()
        }
        self.step()
    }

    /* A job failed: the programs it loaded are closed again, and the
     * ones loaded before it stay as they were. */
    fn roll_back(&mut self) {
        let running = self.running.as_mut().unwrap();
        running.actions.clear();
        for id in std::mem::take(&mut running.created) {
            let i = self.loaded.iter().position(|p| p.id == id).unwrap();
            let p = self.loaded.remove(i);
            running.actions.extend(p.link_fd.map(Action::Close));
            running.actions.push_back(Action::Close(p.prog_fd));
        }
    }

    /* The running job's next request; or, when it is done, its result,
     * and the next job's first request. */
    fn step(&mut self) -> Option<Vec<u8>> {
        let running = self.running.as_mut()?;
        if let Some(action) = running.actions.pop_front() {
            running.current = Some(action);
            return Some(match action {
                Action::Load(i) => {
                    let Job::Load { programs, .. } = &running.job else { unreachable!() };
                    load(&programs[i], self.map_fd)
                }
                /* No name: the program was loaded for what it attaches to. */
                Action::Attach(id) => {
                    let prog_fd = self.loaded.iter().find(|p| p.id == id).unwrap().prog_fd;
                    bpf(BPF_RAW_TRACEPOINT_OPEN, &attr(&[(8, prog_fd)]), &[])
                }
                Action::Close(fd) => request(OP_CLOSE, fd, &[], &[])
            });
        }
        let running = self.running.take().unwrap();
        let result = match running.error {
            Some(error) => {
                println!("{}: {}.\r", self.name, error);
                Err(error)
            }
            None => Ok(self.report(&running))
        };
        if let Some(reply) = running.reply {
            let _ = reply.send(result);
        }
        self.next_job()
    }

    /* What a job that worked returns, and says on the console. */
    fn report(&self, running: &Running) -> Value {
        match &running.job {
            Job::Load { object, attach, .. } => {
                let programs: Vec<&Loaded> = running.created.iter().filter_map(|&id| self.find(id)).collect();
                for p in &programs {
                    println!("{}: program {} is {} from {}{}.\r", self.name, p.id, p.section, object,
                             if *attach { ", attached" } else { "" });
                }
                Value::Array(programs.iter().map(|p| json!({
                    "id": p.id, "section": p.section, "attached": p.link_fd.is_some()
                })).collect())
            }
            Job::Attach(id) => {
                println!("{}: program {} attached.\r", self.name, id);
                json!({})
            }
            Job::Detach(id) => {
                println!("{}: program {} detached.\r", self.name, id);
                json!({})
            }
            Job::Unload(id) => {
                println!("{}: program {} unloaded.\r", self.name, id);
                json!({})
            }
        }
    }

    /* Starts the next job: its first request, or, for one that needs
     * none or cannot be done, its result at once. */
    fn next_job(&mut self) -> Option<Vec<u8>> {
        let (job, reply) = self.jobs.pop_front()?;
        let (actions, error): (Vec<Action>, Option<String>) = match &job {
            Job::Load { programs, .. } => ((0..programs.len()).map(Action::Load).collect(), None),
            Job::Attach(id) => match self.find(*id) {
                None => (vec![], Some(format!("no program {}", id))),
                Some(p) if p.link_fd.is_some() => (vec![], Some(format!("program {} is attached already", id))),
                Some(_) => (vec![Action::Attach(*id)], None)
            },
            Job::Detach(id) => match self.loaded.iter_mut().find(|p| p.id == *id) {
                None => (vec![], Some(format!("no program {}", id))),
                Some(p) => match p.link_fd.take() {
                    None => (vec![], Some(format!("program {} is not attached", id))),
                    Some(fd) => (vec![Action::Close(fd)], None)
                }
            },
            /* The link first, which detaches the program, then the program. */
            Job::Unload(id) => match self.loaded.iter().position(|p| p.id == *id) {
                None => (vec![], Some(format!("no program {}", id))),
                Some(i) => {
                    let p = self.loaded.remove(i);
                    (p.link_fd.into_iter().chain([p.prog_fd]).map(Action::Close).collect(), None)
                }
            }
        };
        self.running = Some(Running { job, reply, actions: actions.into(), current: None, created: vec![], error });
        self.step()
    }
}

/* The request that loads a program, with its references to the ring
 * buffer pointing to map_fd. */
fn load(program: &Program, map_fd: u32) -> Vec<u8> {
    let insns = program.insns(map_fd);
    let attr = attr(&[(0, BPF_PROG_TYPE_TRACING), (4, insns.len() as u32 / 8),
                      (68, program.attach_type), (108, program.btf_id)]);
    /* The license: GPL lets the program call any helper. */
    bpf(BPF_PROG_LOAD, &attr, &[(8, &insns), (16, b"GPL\0")])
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

/* A struct vsock_bpf_req: the buffers' offsets and lengths, the attr,
 * then the buffers, each of whose address goes into the attr at the
 * offset given with it. */
fn request(op: u32, arg: u32, attr: &[u8], bufs: &[(u32, &[u8])]) -> Vec<u8> {
    let mut req = vec![];
    for val in [op, arg, attr.len() as u32, bufs.len() as u32] {
        req.extend(val.to_le_bytes());
    }
    for (off, buf) in bufs {
        req.extend(off.to_le_bytes());
        req.extend((buf.len() as u32).to_le_bytes());
    }
    req.extend(attr);
    for (_, buf) in bufs {
        req.extend(*buf);
    }
    req
}

/* The same as a struct virtio_bpf_req, which has room for
 * VIRTIO_MAX_BUFS buffers whatever their number. */
fn virtio_request(req: Vec<u8>) -> Result<Vec<u8>, GuestError> {
    let nr_bufs = u32::from_le_bytes(req[12..16].try_into().unwrap()) as usize;
    if nr_bufs > VIRTIO_MAX_BUFS {
        return Err(GuestError(format!("{} buffers for virtio-bpf, which takes {}", nr_bufs, VIRTIO_MAX_BUFS)));
    }
    let descs = 16 + nr_bufs * 8;
    let mut out = req[..descs].to_vec();
    out.resize(16 + VIRTIO_MAX_BUFS * 8, 0);
    out.extend(&req[descs..]);
    Ok(out)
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
        let mut loader = BpfLoader::new("virtio-bpf", mem);
        let job = loader.load_job(path, kernel, true)?;
        loader.submit(job, None);
        Ok(VirtioBpf { loader })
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
        let req = virtio_request(req)?;

        let Some(buf) = chain.write_buf.first_mut().filter(|buf| buf.len() >= req.len()) else {
            return Err(GuestError(format!("no room for a {}-byte request", req.len())));
        };
        buf[..req.len()].copy_from_slice(&req);
        Ok(req.len() as u32)
    }
}

