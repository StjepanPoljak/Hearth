use crate::PCIFunction;

/* Config mechanism #1: a dword at CONFIG_ADDRESS selects a function and
 * a dword of its config space, which CONFIG_DATA's four ports reach. */
pub const PCI_CONFIG_ADDRESS: u16 = 0xcf8;
pub const PCI_CONFIG_DATA: u16 = 0xcfc;

/* What the DSDT's PCI0 gives the root bus for BARs. The ports start
 * above the ISA devices'; the memory sits between the virtio-mmio slots
 * at 0xd0000000 and the IOAPIC. */
pub const PCI_IO_WINDOW: (u16, u16) = (0x1000, 0xffff);
pub const PCI_MMIO_WINDOW: (u32, u32) = (0xe000_0000, 0xfebf_ffff);

/* CONFIG_ADDRESS of bus 0, device 0, function 0, enabled. */
pub const HOST_BRIDGE_ADDR: u32 = 0x8000_0000;

/* The host bridge's own function at 00:00.0. Hearth does the bridging;
 * this only tells the guest that 0xcf8 leads to a PCI bus: Linux trusts
 * config mechanism #1 once bus 0 has a host bridge. It has no BARs and
 * nothing writable. The IDs are the i440FX's, a conventional PCI host
 * bridge that guests know. */
pub struct HostBridge {
    config: [u8; 256]
}

impl HostBridge {
    pub fn new() -> Self {
        let mut config = [0u8; 256];
        config[0x00..0x02].copy_from_slice(&0x8086u16.to_le_bytes());
        config[0x02..0x04].copy_from_slice(&0x1237u16.to_le_bytes());
        /* Class 06 (bridge), subclass 00 (host), prog IF 00. */
        config[0x0b] = 0x06;
        /* Header type 0 at 0x0e, single function, stays 0. */
        HostBridge { config }
    }
}

impl PCIFunction for HostBridge {
    fn config_read(&self, offset: u16, size: u8) -> u32 {
        (0..size as usize).fold(0, |v, i| v | (self.config[offset as usize + i] as u32) << (8 * i))
    }

    fn config_write(&mut self, _offset: u16, _size: u8, _value: u32) {}

    fn mmio_read(&self, _bar: u8, _offset: u64, _size: u8) -> u64 { 0 }

    fn mmio_write(&mut self, _bar: u8, _offset: u64, _size: u8, _value: u64) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_bridge_ids() {
        let b = HostBridge::new();
        assert_eq!(b.config_read(0, 4), 0x1237_8086);
        assert_eq!(b.config_read(0x08, 4), 0x0600_0000);
        assert_eq!(b.config_read(0x0a, 2), 0x0600);
        assert_eq!(b.config_read(0x0e, 1), 0);
    }
}
