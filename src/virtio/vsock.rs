use anyhow::Result;
use crate::{ VirtioDevice, DescChain, GuestError, GuestMemory, VmControl, BpfLoader, Job, JobResult };
use serde_json::Value;
use std::collections::VecDeque;
use std::sync::{ Arc, Mutex };
use std::time::Duration;

/* virtio-vsock, only as much as --bpf-vsock needs: the one connection
 * the guest kernel's vsock BPF loader makes at boot, to the host's port
 * 191, on which Hearth sends the same requests as through virtio-bpf.
 * Each message on it is a le32 length, then a struct vsock_bpf_req from
 * Hearth, or a struct vsock_bpf_reply from the guest, laid out as their
 * virtio-bpf counterparts; see the guest's include/uapi/linux/vsock_bpf.h.
 * No host socket is behind it: Hearth itself is the host's end. The
 * packets are include/uapi/linux/virtio_vsock.h's.
 *
 * Hearth keeps the connection open, so that the QMP monitor can load,
 * attach, detach and unload programs while the guest runs. */

const VIRTIO_ID_VSOCK: u32 = 19;
const QUEUE_RX: u32 = 0;
const QUEUE_TX: u32 = 1;
/* The event queue, 2, is for live migration: nothing goes on it. */

const HOST_CID: u64 = 2;
const GUEST_CID: u64 = 3;
const BPF_PORT: u32 = 191;

/* struct virtio_vsock_hdr, 44 bytes, packed: src_cid, dst_cid, src_port,
 * dst_port, len, type, op, flags, buf_alloc, fwd_cnt. */
const HDR_SIZE: usize = 44;
const TYPE_STREAM: u16 = 1;
const OP_REQUEST: u16 = 1;
const OP_RESPONSE: u16 = 2;
const OP_RST: u16 = 3;
const OP_SHUTDOWN: u16 = 4;
const OP_RW: u16 = 5;
const OP_CREDIT_UPDATE: u16 = 6;
const OP_CREDIT_REQUEST: u16 = 7;

/* What Hearth tells the guest it can take before it says it has read it.
 * Hearth takes data as it comes, and says so each time half of this has
 * come, so that a reply longer than this does not wait for credit. */
const BUF_ALLOC: u32 = 64 << 10;
/* Linux posts receive buffers of a header and 4 KiB. */
const RX_PAYLOAD_MAX: usize = 4096;

struct Hdr {
    src_port: u32,
    dst_port: u32,
    len: u32,
    type_: u16,
    op: u16
}

fn parse_hdr(pkt: &[u8]) -> Option<(Hdr, u64)> {
    let u16_at = |off: usize| u16::from_le_bytes(pkt[off..off + 2].try_into().unwrap());
    let u32_at = |off: usize| u32::from_le_bytes(pkt[off..off + 4].try_into().unwrap());
    if pkt.len() < HDR_SIZE {
        return None;
    }
    let dst_cid = u64::from_le_bytes(pkt[8..16].try_into().unwrap());
    Some((Hdr { src_port: u32_at(16), dst_port: u32_at(20), len: u32_at(24), type_: u16_at(28), op: u16_at(30) }, dst_cid))
}

/* The connection, which the device and the thread watching the object
 * file share. */
struct Conn {
    loader: BpfLoader,
    control: Arc<VmControl>,
    /* The guest's port, while it is connected. */
    peer_port: Option<u32>,
    /* What the guest sent and Hearth has not yet read whole. */
    from_guest: Vec<u8>,
    /* How many bytes of it Hearth has taken, for the guest's credit, and
     * how many the guest was last told of. */
    fwd_cnt: u32,
    fwd_cnt_sent: u32,
    /* Packets for the guest, waiting for its receive buffers. */
    to_guest: VecDeque<Vec<u8>>
}

pub struct VirtioVsock {
    conn: Arc<Mutex<Conn>>
}

/* How long the monitor waits for the guest to do a job. */
const JOB_TIMEOUT: Duration = Duration::from_secs(10);

/* The monitor's way to the guest's loader. */
#[derive(Clone)]
pub struct BpfHandle {
    conn: Arc<Mutex<Conn>>,
    kernel: String
}

impl BpfHandle {
    /* Has the guest do the job, and waits for its result. */
    pub(crate) fn run(&self, job: Job) -> JobResult {
        let (reply, result) = std::sync::mpsc::channel();
        {
            let mut conn = self.conn.lock().unwrap();
            if !conn.loader.ready() {
                return Err("the guest's vsock BPF loader has not connected".into());
            }
            let req = conn.loader.submit(job, Some(reply));
            conn.send_to_peer(req);
        }
        result.recv_timeout(JOB_TIMEOUT).unwrap_or_else(|_| Err("the guest did not answer in time".into()))
    }

    /* Reads an object's programs: before taking the lock, as it reads the
     * kernel's BTF. */
    pub(crate) fn load(&self, path: &str, attach: bool) -> JobResult {
        let job = self.conn.lock().unwrap().loader.load_job(path, &self.kernel, attach);
        self.run(job.map_err(|e| format!("{:#}", e))?)
    }

    pub(crate) fn list(&self) -> Value {
        self.conn.lock().unwrap().loader.list()
    }
}

impl VirtioVsock {
    /* With path, loads and attaches its programs once the guest connects. */
    pub fn new(path: Option<&str>, kernel: &str, mem: GuestMemory, control: Arc<VmControl>) -> Result<(Self, BpfHandle)> {
        let mut loader = BpfLoader::new("vsock-bpf", mem);
        if let Some(path) = path {
            let job = loader.load_job(path, kernel, true)?;
            loader.submit(job, None);
        }
        let conn = Arc::new(Mutex::new(Conn { loader, control, peer_port: None, from_guest: vec![], fwd_cnt: 0,
                                              fwd_cnt_sent: 0, to_guest: VecDeque::new() }));
        Ok((VirtioVsock { conn: conn.clone() }, BpfHandle { conn, kernel: kernel.to_string() }))
    }
}

impl Conn {
    fn send_to_peer(&mut self, req: Option<Vec<u8>>) {
        if let Some(port) = self.peer_port {
            self.send_request(port, req);
        }
    }

    /* Queues a packet for the guest, and has the vcpu thread deliver it
     * once this notification is handled. */
    fn send(&mut self, dst_port: u32, op: u16, flags: u32, payload: &[u8]) {
        self.send_from(BPF_PORT, dst_port, op, flags, payload);
    }

    /* From another of the host's ports: the guest matches a reset to its
     * socket by both ports. */
    fn send_from(&mut self, src_port: u32, dst_port: u32, op: u16, flags: u32, payload: &[u8]) {
        let mut pkt = Vec::with_capacity(HDR_SIZE + payload.len());
        pkt.extend(HOST_CID.to_le_bytes());
        pkt.extend(GUEST_CID.to_le_bytes());
        pkt.extend(src_port.to_le_bytes());
        pkt.extend(dst_port.to_le_bytes());
        pkt.extend((payload.len() as u32).to_le_bytes());
        pkt.extend(TYPE_STREAM.to_le_bytes());
        pkt.extend(op.to_le_bytes());
        pkt.extend(flags.to_le_bytes());
        pkt.extend(BUF_ALLOC.to_le_bytes());
        pkt.extend(self.fwd_cnt.to_le_bytes());
        self.fwd_cnt_sent = self.fwd_cnt;
        pkt.extend(payload);
        self.to_guest.push_back(pkt);
        self.control.kick();
    }

    /* A request goes as its length, then itself, in pieces that fit the
     * guest's receive buffers. None is nothing to ask for now: the
     * connection stays open. */
    fn send_request(&mut self, port: u32, req: Option<Vec<u8>>) {
        let Some(req) = req else { return };
        let mut msg = (req.len() as u32).to_le_bytes().to_vec();
        msg.extend(req);
        for piece in msg.chunks(RX_PAYLOAD_MAX) {
            self.send(port, OP_RW, 0, piece);
        }
    }

    /* Takes the guest's data, and answers each whole reply in it. */
    fn receive(&mut self, port: u32, data: &[u8]) -> Result<(), GuestError> {
        self.fwd_cnt = self.fwd_cnt.wrapping_add(data.len() as u32);
        self.from_guest.extend(data);
        while self.from_guest.len() >= 4 {
            let len = u32::from_le_bytes(self.from_guest[..4].try_into().unwrap()) as usize;
            if self.from_guest.len() < 4 + len {
                break;
            }
            let reply: Vec<u8> = self.from_guest.drain(..4 + len).skip(4).collect();
            let req = self.loader.next_request_for(&reply)?;
            self.send_request(port, req);
        }
        /* The guest stops sending when it runs out of credit. */
        if self.fwd_cnt.wrapping_sub(self.fwd_cnt_sent) >= BUF_ALLOC / 2 {
            self.send(port, OP_CREDIT_UPDATE, 0, &[]);
        }
        Ok(())
    }

    fn handle_tx(&mut self, pkt: &[u8]) -> Result<(), GuestError> {
        let (hdr, dst_cid) = parse_hdr(pkt).ok_or(GuestError(format!("packet of {} bytes", pkt.len())))?;
        let connected = self.peer_port == Some(hdr.src_port);
        if dst_cid != HOST_CID || hdr.type_ != TYPE_STREAM || hdr.dst_port != BPF_PORT {
            /* Nothing else listens. */
            if hdr.op != OP_RST {
                self.send_from(hdr.dst_port, hdr.src_port, OP_RST, 0, &[]);
            }
            return Ok(());
        }
        match hdr.op {
            OP_REQUEST if self.peer_port.is_none() => {
                self.peer_port = Some(hdr.src_port);
                self.send(hdr.src_port, OP_RESPONSE, 0, &[]);
                let req = self.loader.first_request();
                self.send_request(hdr.src_port, req);
            }
            OP_RW if connected => {
                let data = pkt.get(HDR_SIZE..HDR_SIZE + hdr.len as usize)
                    .ok_or(GuestError(format!("{} bytes of data in a packet of {}", hdr.len, pkt.len())))?;
                self.receive(hdr.src_port, &data.to_vec())?;
            }
            OP_CREDIT_REQUEST if connected => self.send(hdr.src_port, OP_CREDIT_UPDATE, 0, &[]),
            OP_CREDIT_UPDATE if connected => (),
            /* The guest closes: the reset completes it at once. */
            OP_SHUTDOWN if connected => {
                self.peer_port = None;
                self.send(hdr.src_port, OP_RST, 0, &[]);
            }
            OP_RST => if connected { self.peer_port = None },
            _ => self.send(hdr.src_port, OP_RST, 0, &[])
        }
        Ok(())
    }
}

impl VirtioDevice for VirtioVsock {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_VSOCK
    }

    fn name(&self) -> &'static str {
        "virtio-vsock"
    }

    fn features(&self, _sel: u32) -> u32 {
        0
    }

    fn queue_num_max(&self, queue: u32) -> u32 {
        match queue {
            0..=2 => 64,
            _ => 0
        }
    }

    /* struct virtio_vsock_config: the guest's CID, a le64. */
    fn read_config(&mut self, offset: u32, data: &mut [u8]) -> Result<()> {
        let cid = GUEST_CID.to_le_bytes();
        for (i, b) in data.iter_mut().enumerate() {
            *b = cid.get(offset as usize + i).copied().unwrap_or(0);
        }
        Ok(())
    }

    fn can_process(&self, queue: u32) -> bool {
        match queue {
            QUEUE_RX => !self.conn.lock().unwrap().to_guest.is_empty(),
            QUEUE_TX => true,
            _ => false
        }
    }

    fn process(&mut self, queue: u32, chain: &mut DescChain) -> Result<u32, GuestError> {
        let mut conn = self.conn.lock().unwrap();
        match queue {
            QUEUE_TX => conn.handle_tx(&chain.read_buf).map(|_| 0),
            QUEUE_RX => {
                let pkt = conn.to_guest.pop_front().unwrap();
                let mut copied = 0;
                for buf in chain.write_buf.iter_mut() {
                    let len = buf.len().min(pkt.len() - copied);
                    buf[..len].copy_from_slice(&pkt[copied..copied + len]);
                    copied += len;
                }
                if copied < pkt.len() {
                    return Err(GuestError(format!("a receive buffer of {} bytes, for a packet of {}", copied, pkt.len())));
                }
                Ok(copied as u32)
            }
            _ => Ok(0)
        }
    }
}
