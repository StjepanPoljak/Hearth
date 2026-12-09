use anyhow::Result;
use crate::{ VM, VmConfig };

pub const VIRTIO_BLK_MMIO_ADDR: u64 = 0xd000_0000;
pub const VIRTIO_BLK_IRQ: u32 = 0x5;
pub const VIRTIO_NET_MMIO_ADDR: u64 = 0xd001_0000;
pub const VIRTIO_NET_IRQ: u32 = 0x6;
/* IRQ 7 is the 8259's spurious one. */
pub const VIRTIO_BALLOON_MMIO_ADDR: u64 = 0xd002_0000;
pub const VIRTIO_BALLOON_IRQ: u32 = 10;
pub const VIRTIO_BPF_MMIO_ADDR: u64 = 0xd003_0000;
pub const VIRTIO_BPF_IRQ: u32 = 11;

impl VM {
    pub fn arch_init_mmio_devices(&mut self, config: &VmConfig) -> Result<()> {
        self.init_virtio_blk(config, VIRTIO_BLK_MMIO_ADDR, VIRTIO_BLK_IRQ)?;
        self.init_virtio_net(config, VIRTIO_NET_MMIO_ADDR, VIRTIO_NET_IRQ)?;
        if config.balloon {
            self.init_virtio_balloon(VIRTIO_BALLOON_MMIO_ADDR, VIRTIO_BALLOON_IRQ);
        }
        match (&config.bpf, &config.linux) {
            (Some(bpf), Some(kernel)) if config.bpf_vsock =>
                self.init_virtio_vsock_bpf(bpf, kernel, VIRTIO_BPF_MMIO_ADDR, VIRTIO_BPF_IRQ)?,
            (Some(bpf), Some(kernel)) => self.init_virtio_bpf(bpf, kernel, VIRTIO_BPF_MMIO_ADDR, VIRTIO_BPF_IRQ)?,
            _ => ()
        }
        Ok(())
    }
}
