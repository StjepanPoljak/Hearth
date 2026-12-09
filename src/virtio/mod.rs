#[allow(non_camel_case_types, non_upper_case_globals, non_snake_case, dead_code)]
mod virtio_bindings {
    include!(concat!(env!("OUT_DIR"), "/virtio-blk-bindings.rs"));
    include!(concat!(env!("OUT_DIR"), "/virtio-ring-bindings.rs"));
}

/* Something the guest's driver got wrong: a malformed request or a
 * vring pointing outside guest memory. It breaks only the device it was
 * sent to, which then needs a reset; the VM keeps running. */
#[derive(Debug)]
pub struct GuestError(pub String);

impl std::fmt::Display for GuestError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

mod queue;
mod mmio;
mod blk;
mod net;
mod balloon;
mod bpf;
mod vsock;

pub use queue::*;
pub use mmio::*;
pub use blk::*;
pub use net::*;
pub use balloon::*;
pub use bpf::*;
pub use vsock::*;

impl VM {
    /* Without a disk the slot still answers, as an empty one: the
     * guest is told about it either way. */
    pub fn init_virtio_blk(&mut self, config: &VmConfig, addr: u64, irq: u32) -> Result<()> {
        match &config.disk {
            Some(disk) => {
                let virtio_blk = VirtioMmio::new(VirtioBlk::new(disk)?, self.fd, irq);
                self.add_mmio_device(addr, VIRTIO_MMIO_SIZE, virtio_blk);
            }
            None => self.add_mmio_device(addr, VIRTIO_MMIO_SIZE, VirtioPlaceholder::new())
        }
        Ok(())
    }

    /* Only with --balloon: unlike disk and network slots, the guest is
     * told about this one only when it is there. */
    pub fn init_virtio_balloon(&mut self, addr: u64, irq: u32) {
        let balloon = VirtioMmio::new(VirtioBalloon::new(), self.fd, irq);
        self.add_mmio_device(addr, VIRTIO_MMIO_SIZE, balloon);
    }

    /* Only with --bpf, like the balloon. The program is attached through
     * the BTF of the kernel. */
    pub fn init_virtio_bpf(&mut self, path: &str, kernel: &str, addr: u64, irq: u32) -> Result<()> {
        let bpf = VirtioMmio::new(VirtioBpf::new(path, kernel, self.guest_memory.clone())?, self.fd, irq);
        self.add_mmio_device(addr, VIRTIO_MMIO_SIZE, bpf);
        Ok(())
    }

    /* With --bpf-vsock, in virtio-bpf's place: the programs go over a
     * vsock connection the guest kernel makes, from --bpf and --qmp. */
    pub fn init_virtio_vsock_bpf(&mut self, config: &VmConfig, kernel: &str, addr: u64, irq: u32) -> Result<()> {
        let (vsock, bpf) = VirtioVsock::new(config.bpf.as_deref(), kernel, self.guest_memory.clone(),
                                            self.control.clone())?;
        self.add_mmio_device(addr, VIRTIO_MMIO_SIZE, VirtioMmio::new(vsock, self.fd, irq));
        if let Some(path) = config.qmp.as_deref().and_then(|qmp| qmp.strip_prefix("unix:")) {
            crate::qmp::serve(path, bpf)?;
        }
        Ok(())
    }

    pub fn init_virtio_net(&mut self, config: &VmConfig, addr: u64, irq: u32) -> Result<()> {
        match &config.tap {
            Some(tap) => {
                let virtio_net = VirtioMmio::new(VirtioNet::new(tap, self.control.clone())?, self.fd, irq);
                self.add_mmio_device(addr, VIRTIO_MMIO_SIZE, virtio_net);
            }
            None => self.add_mmio_device(addr, VIRTIO_MMIO_SIZE, VirtioPlaceholder::new())
        }
        Ok(())
    }
}
