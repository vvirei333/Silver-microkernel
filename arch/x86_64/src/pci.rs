//! PCI configuration space inventory for the x86_64 PC path.
//!
//! This is deliberately an inventory pass. It reads configuration space through
//! CF8/CFC, walks every bus, and reports the resources already assigned by the
//! firmware or QEMU. It does not write BARs to probe their size: doing that to a
//! live device can disrupt an active display, storage controller, or NIC. BAR
//! sizing belongs in the device broker after ownership and reset policy exist.

use crate::serial::{inl, outl, putc, write_hex, write_str, write_u64};

pub(crate) const MAX_PCI_DEVICES: usize = 128;

#[derive(Clone, Copy)]
pub(crate) struct PciBar {
    pub value: u64,
    pub io: bool,
    pub prefetchable: bool,
}

impl PciBar {
    const EMPTY: Self = Self {
        value: 0,
        io: false,
        prefetchable: false,
    };
}

#[derive(Clone, Copy)]
pub(crate) struct PciDevice {
    pub bdf: u16,
    pub vendor: u16,
    pub device: u16,
    pub class: u8,
    pub subclass: u8,
    pub prog_if: u8,
    pub irq: u8,
    pub bars: [PciBar; 6],
    pub bar_count: u8,
}

impl PciDevice {
    const EMPTY: Self = Self {
        bdf: 0,
        vendor: 0xffff,
        device: 0,
        class: 0,
        subclass: 0,
        prog_if: 0,
        irq: 0xff,
        bars: [PciBar::EMPTY; 6],
        bar_count: 0,
    };
}

pub(crate) static mut PCI_DEVICES: [PciDevice; MAX_PCI_DEVICES] =
    [PciDevice::EMPTY; MAX_PCI_DEVICES];
pub(crate) static mut PCI_DEVICE_COUNT: usize = 0;

#[cfg(silver_limine)]
static mut ECAM: Option<(u64, u16, u8, u8)> = None;

#[cfg(silver_limine)]
pub(crate) fn ecam_add_segment(base: u64, segment: u16, first_bus: u8, last_bus: u8) {
    unsafe {
        ECAM = Some((base, segment, first_bus, last_bus));
    }
}

pub(crate) fn pci_read32(bus: u8, dev: u8, func: u8, offset: u8) -> u32 {
    #[cfg(silver_limine)]
    if let Some((base, segment, first, last)) = unsafe { ECAM } {
        if segment == 0 && bus >= first && bus <= last {
            let phys = base
                + (((bus - first) as u64) << 20)
                + ((dev as u64) << 15)
                + ((func as u64) << 12)
                + (offset as u64 & !3);
            if let Ok(window) = crate::map_pci_mmio_2m(phys & !0x1f_ffff) {
                return unsafe {
                    core::ptr::read_volatile((window + (phys & 0x1f_ffff)) as *const u32)
                };
            }
        }
    }
    let address = 0x8000_0000u32
        | ((bus as u32) << 16)
        | ((dev as u32) << 11)
        | ((func as u32) << 8)
        | (offset as u32 & 0xFC);
    unsafe {
        outl(0xCF8, address);
        inl(0xCFC)
    }
}

fn print_class(class: u8, subclass: u8) {
    match (class, subclass) {
        (0x01, 0x08) => write_str("(NVMe)"),
        (0x02, 0x00) => write_str("(Ethernet)"),
        (0x03, _) => write_str("(display)"),
        (0x04, 0x03) => write_str("(HDA)"),
        (0x0c, 0x03) => write_str("(USB)"),
        (0x06, 0x04) => write_str("(PCI bridge)"),
        _ => {}
    }
}

fn report_bar(bus: u8, dev: u8, func: u8, bar: u8, value: u32) {
    if value == 0 || value == 0xffff_ffff {
        return;
    }
    let kind = value & 1;
    write_str("  BAR");
    write_u64(bar as u64);
    write_str(" addr=");
    if kind != 0 {
        write_hex((value & !3) as u64);
        write_str(" io");
    } else {
        let mem_type = (value >> 1) & 3;
        if mem_type == 2 && bar < 5 {
            let high = pci_read32(bus, dev, func, 0x10 + (bar + 1) * 4);
            write_hex(((high as u64) << 32) | (value as u64 & !0xF));
            write_str(" mmio64");
        } else {
            write_hex((value & !0xF) as u64);
            write_str(if value & 8 != 0 {
                " mmio-prefetch"
            } else {
                " mmio"
            });
        }
    }
    write_str("\r\n");
}

fn report_function(bus: u8, dev: u8, func: u8, id: u32, header: u8) -> PciDevice {
    let class_word = pci_read32(bus, dev, func, 0x08);
    let class = (class_word >> 24) as u8;
    let subclass = (class_word >> 16) as u8;
    let prog_if = (class_word >> 8) as u8;
    let irq = (pci_read32(bus, dev, func, 0x3c) & 0xff) as u8;

    write_str("pci ");
    write_hex(bus as u64);
    putc(b':');
    write_hex(dev as u64);
    putc(b'.');
    write_u64(func as u64);
    write_str(" vendor=");
    write_hex((id & 0xffff) as u64);
    write_str(" device=");
    write_hex((id >> 16) as u64);
    write_str(" class=");
    write_hex(class as u64);
    putc(b'/');
    write_hex(subclass as u64);
    write_str(" prog=");
    write_hex(prog_if as u64);
    write_str(" irq=");
    write_u64(irq as u64);
    putc(b' ');
    print_class(class, subclass);
    write_str("\r\n");

    // Type 0 endpoints have six BARs; PCI-to-PCI bridges have two.
    let bar_count = if header & 0x7f == 0x00 {
        6
    } else if header & 0x7f == 0x01 {
        2
    } else {
        0
    };
    let mut bars = [PciBar::EMPTY; 6];
    let mut bar_count_seen = 0u8;
    let mut bar = 0u8;
    while bar < bar_count {
        let value = pci_read32(bus, dev, func, 0x10 + bar * 4);
        report_bar(bus, dev, func, bar, value);
        if value != 0 && value != 0xffff_ffff && bar < 6 {
            let io = value & 1 != 0;
            let prefetchable = !io && value & 8 != 0;
            let address = if io {
                (value & !3) as u64
            } else if (value >> 1) & 3 == 2 && bar < 5 {
                ((pci_read32(bus, dev, func, 0x10 + (bar + 1) * 4) as u64) << 32)
                    | (value as u64 & !0xF)
            } else {
                (value & !0xF) as u64
            };
            bars[bar as usize] = PciBar {
                value: address,
                io,
                prefetchable,
            };
            bar_count_seen = bar_count_seen.max(bar + 1);
        }
        bar += if value & 1 == 0 && (value >> 1) & 3 == 2 {
            2
        } else {
            1
        };
    }
    PciDevice {
        bdf: ((bus as u16) << 8) | ((dev as u16) << 3) | func as u16,
        vendor: id as u16,
        device: (id >> 16) as u16,
        class,
        subclass,
        prog_if,
        irq,
        bars,
        bar_count: bar_count_seen,
    }
}

pub(crate) fn pci_scan() {
    // Inventory refresh: the broker table describes the current scan, so a
    // repeated `pci` command must not append duplicate BDF records.
    unsafe {
        PCI_DEVICE_COUNT = 0;
    }
    let mut found = 0u32;
    for bus in 0..=u8::MAX {
        for dev in 0..32u8 {
            let id0 = pci_read32(bus, dev, 0, 0x00);
            if id0 & 0xffff == 0xffff || id0 == 0 {
                continue;
            }
            let header0 = (pci_read32(bus, dev, 0, 0x0c) >> 16) as u8;
            let functions = if header0 & 0x80 != 0 { 8 } else { 1 };
            for func in 0..functions {
                let id = if func == 0 {
                    id0
                } else {
                    pci_read32(bus, dev, func, 0x00)
                };
                if id & 0xffff == 0xffff || id == 0 {
                    continue;
                }
                let header = (pci_read32(bus, dev, func, 0x0c) >> 16) as u8;
                let record = report_function(bus, dev, func, id, header);
                unsafe {
                    if PCI_DEVICE_COUNT < MAX_PCI_DEVICES {
                        PCI_DEVICES[PCI_DEVICE_COUNT] = record;
                        PCI_DEVICE_COUNT += 1;
                    }
                }
                found += 1;
            }
        }
    }
    write_str("pci: ");
    write_u64(found as u64);
    write_str(" function(s) across buses 00-ff\r\n");
}
