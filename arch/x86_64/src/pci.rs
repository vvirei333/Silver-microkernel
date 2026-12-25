//! PCI configuration space via the CF8/CFC mechanism: bus scan and BAR
//! probing for display-class devices. Split out of `main.rs` (see
//! `docs/ARCH_MAP.md`); target home is `kernel/platform/x86_64/pci.rs`
//! with the mechanism moving to a shared `drivers/pci` later.

use crate::serial::{inl, outl, putc, write_hex, write_str, write_u64};

/// PCI configuration-space read via the CF8/CFC mechanism (ports
/// 0xCF8/0xCFC). Works on q35/i440fx and real PC chipsets; ECAM/PCIe
/// config space comes later.
fn pci_read32(bus: u8, dev: u8, func: u8, offset: u8) -> u32 {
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

pub(crate) fn pci_scan() {
    let mut found = 0u32;
    for dev in 0..32u8 {
        let header = pci_read32(0, dev, 0, 0x0E) >> 16;
        let functions = if header & 0x80 != 0 { 8 } else { 1 };
        for func in 0..functions {
            let id = pci_read32(0, dev, func, 0x00);
            if id & 0xFFFF == 0xFFFF || id == 0 {
                continue;
            }
            let class = pci_read32(0, dev, func, 0x08);
            write_str("pci 00:");
            write_hex(dev as u64);
            putc(b'.');
            write_u64(func as u64);
            write_str(" vendor=");
            write_hex((id & 0xFFFF) as u64);
            match id & 0xFFFF {
                0x10DE => write_str("(NVIDIA)"),
                0x1002 => write_str("(AMD)"),
                0x8086 => write_str("(Intel)"),
                _ => {}
            }
            write_str(" device=");
            write_hex((id >> 16) as u64);
            write_str(" class=");
            write_hex((class >> 24) as u64);
            write_str(" subclass=");
            write_hex(((class >> 16) & 0xFF) as u64);
            write_str("\r\n");
            // Display devices: report each BAR's decoded address and size
            // (write-all-ones probe, original restored). This is the lean
            // first step toward driving the GPU framebuffer — no driver
            // fat, just "where is the hardware and how big is it".
            if class >> 24 == 0x03 {
                for bar in 0..6u8 {
                    let off = 0x10 + bar * 4;
                    let orig = pci_read32(0, dev, func, off);
                    if orig == 0 {
                        continue;
                    }
                    unsafe { outl(0xCF8, 0x8000_0000 | ((dev as u32) << 11) | ((func as u32) << 8) | off as u32) };
                    unsafe { outl(0xCFC, 0xFFFF_FFFF) };
                    let mask = pci_read32(0, dev, func, off);
                    unsafe { outl(0xCF8, 0x8000_0000 | ((dev as u32) << 11) | ((func as u32) << 8) | off as u32) };
                    unsafe { outl(0xCFC, orig) };
                    write_str("  BAR");
                    write_u64(bar as u64);
                    write_str(" addr=");
                    write_hex((orig & !0xF) as u64);
                    write_str(" size=");
                    write_hex((!(mask & !0xF)).wrapping_add(1) as u64);
                    write_str("\r\n");
                }
            }
            found += 1;
        }
    }
    write_str("pci: ");
    write_u64(found as u64);
    write_str(" function(s) on bus 0\r\n");
}

