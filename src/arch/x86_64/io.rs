use anyhow::Result;
use crate::syscall_check;
use crate::{ VM, VCPU, IO, IODevice, KVMIO, TTY, VmControl, VmConfig, SerialSpec, SerialOut, start_serial, kvm_irq_level, gpa_to_host, KVM_EXIT_IO_IN, KVM_EXIT_IO_OUT, read_le32, read_le16, PCIFunction, write_le16, write_le32 };
use std::sync::{ Arc, Mutex };
use libc::_IOW;
use std::collections::VecDeque;
use super::i8042::{ I8042, I8042_DATA, I8042_COMMAND };
use super::power::{ AcpiSleep, ResetControl, SLEEP_CONTROL_PORT, SLEEP_STATUS_PORT, RESET_CONTROL_PORT };
use super::pci::{ HostBridge, HOST_BRIDGE_ADDR, PCI_CONFIG_ADDRESS, PCI_CONFIG_DATA };
use super::vga::{ Vga, VGA_PORTS, VGA_FRAMEBUFFER, VGA_FRAMEBUFFER_SIZE, VGA_DAC_WRITE_PORTS };

const KVM_IRQ_LINE: libc::Ioctl = _IOW::<kvm_irq_level>(KVMIO, 0x61);

/* COM1: its eight ports, and its ISA IRQ. */
pub const UART_PORT: u16 = 0x3f8;
pub const UART_IRQ: u32 = 4;

pub fn arch_update_irq(level: u32, vm_fd: libc::c_int, num: u32) -> Result<()> {
    let mut irq : kvm_irq_level = unsafe { std::mem::zeroed() };
    irq.level = level;
    irq.__bindgen_anon_1.irq = num;

    syscall_check("KVM_IRQ_LINE", unsafe {
        libc::ioctl(vm_fd, KVM_IRQ_LINE, &mut irq)
    })?;

    Ok(())
}

pub struct UART {
    /* The divisor latch, at 0x3f8 and 0x3f9 while LCR's DLAB is set. */
    dll: u8,
    dlm: u8,
    ier: u8, /* 0x3f9 */
    fcr: u8, /* 0x3fa */
    lcr: u8, /* 0x3fb */
    mcr: u8, /* 0x3fc */
    #[allow(dead_code)]
    lsr: u8, /* 0x3fd */
    #[allow(dead_code)]
    msr: u8, /* 0x3fe */
    scr: u8, /* 0x3ff */
    thr_ipending: bool,
    irq_level: bool,
    vm_fd: libc::c_int,
    rx: VecDeque<u8>,
    out: SerialOut
}

impl TTY for UART {
    fn send_char(&mut self, ch: u8) -> Result<()> {
        self.rx.push_back(ch);
        self.update_irq()
    }
}

impl UART {
    fn update_irq(&mut self) -> Result<()> {
        let level = self.mcr & 0x08 != 0
            && ((self.ier & 0x01 != 0 && !self.rx.is_empty())
            || (self.ier & 0x02 != 0 && self.thr_ipending));

        if level != self.irq_level {
            self.irq_level = level;
            arch_update_irq(if level { 1 } else { 0 } as u32, self.vm_fd, UART_IRQ)?;
        }

        Ok(())
    }

    fn new(vm_fd: libc::c_int, control: Arc<VmControl>, serial: &SerialSpec) -> Result<Arc<Mutex<Self>>> {
        let uart = Arc::new(Mutex::new(UART { dll: 0x0, dlm: 0x0, ier: 0x0, fcr: 0x0, lcr: 0x0, mcr: 0x0, lsr: 0x0, msr: 0x0, scr: 0x0, thr_ipending: false, irq_level: false, vm_fd, rx: VecDeque::new(), out: SerialOut::default() }));

        let out = start_serial(serial, uart.clone(), control)?;
        uart.lock().unwrap().out = out;
        Ok(uart)
    }
}

impl IODevice for UART {
    fn handle(&mut self, io: &IO, base: *mut u8) -> Result<()> {
        let port = io.port;
        let direction = io.direction as u32;
        let size = io.size as usize;
        let count = io.count as usize;
        let offset = io.data_offset as usize;
        let data = unsafe {
            std::slice::from_raw_parts_mut(base.add(offset), size * count)
        };
        /* With DLAB set, the guest is setting the baud rate: its writes
         * to 0x3f8 and 0x3f9 are no character and no IER. */
        let dlab = self.lcr & 0x80 != 0;
        match (direction, port) {
            (KVM_EXIT_IO_OUT, 0x3f8) if dlab => self.dll = data[0],
            (KVM_EXIT_IO_IN, 0x3f8) if dlab => data[0] = self.dll,
            (KVM_EXIT_IO_OUT, 0x3f9) if dlab => self.dlm = data[0],
            (KVM_EXIT_IO_IN, 0x3f9) if dlab => data[0] = self.dlm,
            (KVM_EXIT_IO_OUT, 0x3f8) => {
                if data[0] == b'\n' {
                    self.out.write(b"\r");
                }
                self.out.write(&data[0..1]);
                self.thr_ipending = true;
            },
            (KVM_EXIT_IO_IN, 0x3f8) => data[0] = self.rx.pop_front().unwrap_or(0),
            (KVM_EXIT_IO_IN, 0x3fd) => data[0] = if self.rx.is_empty() { 0x60 } else { 0x61 },
            (KVM_EXIT_IO_OUT, 0x3f9) => {
                let v = data[0] & 0x0f;
                if v & 0x02 != 0 && self.ier & 0x02 == 0 {
                    self.thr_ipending = true;
                }
                self.ier = v;
            },
            (KVM_EXIT_IO_OUT, 0x3fa) => self.fcr = data[0] as u8,
            (KVM_EXIT_IO_OUT, 0x3fb) => self.lcr = data[0] as u8,
            (KVM_EXIT_IO_OUT, 0x3fc) => self.mcr = data[0] as u8,
            (KVM_EXIT_IO_IN, 0x3f9) => data[0] = self.ier,
            (KVM_EXIT_IO_IN, 0x3fa) => {
                let fifo = if self.fcr & 0x01 != 0 { 0xc0 } else { 0x00 };
                data[0] = if self.ier & 0x01 != 0 && !self.rx.is_empty() {
                    fifo | 0x04
                } else if self.ier & 0x02 != 0 && self.thr_ipending {
                    self.thr_ipending = false;
                    fifo | 0x02
                } else {
                    fifo | 0x01
                };
            },
            (KVM_EXIT_IO_IN, 0x3fe) => data[0] = if self.mcr & 0x10 != 0 {
                    ((self.mcr & 0x02) << 3) | ((self.mcr & 0x01) << 5)
                  | ((self.mcr & 0x04) << 4) | ((self.mcr & 0x08) << 4)
                } else { 0xb0 },
            (KVM_EXIT_IO_IN, 0x3ff) => data[0] = self.scr,
            (KVM_EXIT_IO_OUT, 0x3ff) => self.scr = data[0],
            (KVM_EXIT_IO_IN, 0x3f8..=0x3ff) => data[0] = 0x00,
            (KVM_EXIT_IO_OUT, _) => {},
            (KVM_EXIT_IO_IN, _) => data[0] = 0xff,
            (_, _) => data[0] = 0xff
        };

        self.update_irq()
    }
}

#[repr(u64)]
pub enum DeviceId {
    Uart = 0u64,
    I8042 = 1u64,
    Vga = 2u64,
    AcpiSleep = 3u64,
    ResetControl = 4u64,
    Unknown = !(0u64)
}

struct PCITest {
    data: u8
}
impl PCITest {
    fn new(data: u8) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self { data }))
    }
}

impl PCIFunction for PCITest {
    fn config_read(&self, offset: u16, size: u8) -> u32 {
        println!("Read at {:#x} of {}", offset, size);
        0u32
    }

    fn config_write(&mut self, offset: u16, size: u8, value: u32) {
        println!("Write {:#x} at {:#x} of {}", value, offset, size)
    }

    fn mmio_read(&self, bar: u8, offset: u64, size: u8) -> u64 { 0u64 }
    fn mmio_write(&mut self, bar: u8, offset: u64, size: u8, value: u64) { }
}

/* Move one 1, 2 or 4 byte port access between the kvm_run buffer and a
 * u32. Anything else (string I/O, odd sizes) reads as all ones and drops
 * writes, as on a bus where nothing answers. */
fn pio_access(io: &IO, direction: u32, data: &mut [u8],
              read: impl FnOnce(u8) -> u32,
              write: impl FnOnce(u8, u32)) {
    let size = io.size as u8;
    if direction == KVM_EXIT_IO_IN {
        match (size, io.count) {
            (1, 1) => data[0] = read(size) as u8,
            (2, 1) => write_le16(data, 0, read(size) as u16),
            (4, 1) => write_le32(data, 0, read(size)),
            _ => data.fill(0xff),
        }
    } else {
        let v = match (size, io.count) {
            (1, 1) => data[0] as u32,
            (2, 1) => read_le16(data, 0) as u32,
            (4, 1) => read_le32(data, 0),
            _ => return,
        };
        write(size, v);
    }
}

impl VM {
    pub fn arch_init_io_devices(&mut self, vcpu: &VCPU, config: &VmConfig) -> Result<()> {
        let pci_test = PCITest::new(66);
        let uart = UART::new(self.fd, self.control.clone(), &config.serial)?;
        self.io_devices.insert(DeviceId::Uart as u64, uart.clone() as Arc<Mutex<dyn IODevice>>);
        let i8042 = I8042::new(self.fd, self.control.clone());
        self.io_devices.insert(DeviceId::I8042 as u64, i8042.clone() as Arc<Mutex<dyn IODevice>>);
        self.keyboard = Some(i8042);
        let framebuffer = gpa_to_host(&self.guest_memory, VGA_FRAMEBUFFER, VGA_FRAMEBUFFER_SIZE);
        let dirty_log = match framebuffer {
            Some(_) => Some(self.log_dirty_pages(VGA_FRAMEBUFFER, VGA_FRAMEBUFFER_SIZE)?),
            None => None
        };
        let region = framebuffer.and_then(|_| self.guest_memory.iter()
            .find(|r| r.guest_phys_addr <= VGA_FRAMEBUFFER
                && VGA_FRAMEBUFFER + VGA_FRAMEBUFFER_SIZE as u64 <= r.guest_phys_addr + r.mem_size as u64)
            .cloned());
        let (dac_port, dac_len) = VGA_DAC_WRITE_PORTS;
        let dac_writes = self.coalesce_pio(vcpu, dac_port, dac_len)?;
        let vga = Vga::new(framebuffer.map(|p| p as *const u8), region, dirty_log, dac_writes);
        self.io_devices.insert(DeviceId::Vga as u64, vga.clone() as Arc<Mutex<dyn IODevice>>);
        self.display = Some(vga);
        let sleep = Arc::new(Mutex::new(AcpiSleep::new(self.control.clone())));
        self.io_devices.insert(DeviceId::AcpiSleep as u64, sleep as Arc<Mutex<dyn IODevice>>);
        let reset = Arc::new(Mutex::new(ResetControl::new(self.control.clone())));
        self.io_devices.insert(DeviceId::ResetControl as u64, reset as Arc<Mutex<dyn IODevice>>);

        let mut pci_bus = self.pci_bus.lock().unwrap();
        pci_bus.devices.insert(HOST_BRIDGE_ADDR, Arc::new(Mutex::new(HostBridge::new())) as Arc<Mutex<dyn PCIFunction>>);
        pci_bus.devices.insert(0x80001000, pci_test.clone() as Arc<Mutex<dyn PCIFunction>>);

        Ok(())
    }

    pub fn get_io_data<'a>(&self, io: &IO, base: *mut u8) -> &'a mut [u8] {
        let size = io.size as usize;
        let count = io.count as usize;
        let offset = io.data_offset as usize;
        let data = unsafe {
            std::slice::from_raw_parts_mut(base.add(offset), size * count)
        };
        data
    }

    pub fn arch_handle_io(&self, io: &IO, base: *mut u8) -> Result<()> {
        let direction = io.direction as u32;

        let data = self.get_io_data(io, base);

        /* PCI's CONFIG_ADDRESS answers only a dword at 0xcf8; byte and
         * word accesses to 0xcf8-0xcfb are other registers (0xcf9 is
         * reset control) or nothing. */
        if io.port == PCI_CONFIG_ADDRESS && io.size == 4 {
            let mut pci_bus = self.pci_bus.lock().unwrap();
            let address = pci_bus.address;
            pio_access(io, direction, data,
                |_| address,
                |_, v| pci_bus.address = v & 0x80ff_fffc);
            return Ok(());
        }
        if (PCI_CONFIG_DATA..=PCI_CONFIG_DATA + 3).contains(&io.port) {
            let pci_bus = self.pci_bus.lock().unwrap();
            let address = pci_bus.address;
            let offset = (address & 0xfc) as u16 + (io.port - PCI_CONFIG_DATA);
            /* Disabled config cycles and accesses crossing the dword find
             * no device: reads float to all ones, writes are dropped. */
            let crosses = (offset & 3) as usize + io.size as usize > 4;
            let dev = if address & 0x8000_0000 != 0 && !crosses {
                pci_bus.devices.get(&(address & 0x80ff_ff00)).cloned()
            } else {
                None
            };
            drop(pci_bus);
            pio_access(io, direction, data,
                |size| match &dev {
                    Some(d) => d.lock().unwrap().config_read(offset, size),
                    None => 0xffff_ffff,
                },
                |size, v| if let Some(d) = &dev {
                    d.lock().unwrap().config_write(offset, size, v);
                });
            return Ok(());
        }

        let dev: DeviceId = match io.port {
            0x3f8..=0x3ff                           => DeviceId::Uart,
            I8042_DATA | I8042_COMMAND              => DeviceId::I8042,
            port if VGA_PORTS.contains(&port)       => DeviceId::Vga,
            SLEEP_CONTROL_PORT | SLEEP_STATUS_PORT  => DeviceId::AcpiSleep,
            RESET_CONTROL_PORT if io.size == 1      => DeviceId::ResetControl,
            _                                       => DeviceId::Unknown
        };
        if let Some(device) = self.io_devices.get(&(dev as u64)) {
            device.lock().unwrap().handle(io, base)?;
        } else if direction == KVM_EXIT_IO_IN {
            /* Nothing answers: the bus floats high. */
            data.fill(0xff);
        }

        Ok(())
    }
}

