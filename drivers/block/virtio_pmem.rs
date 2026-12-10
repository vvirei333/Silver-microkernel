#![allow(dead_code)]
//! Polled virtio-pmem: the OS image lives in host RAM and is mapped into the
//! guest address space, so a sector read is a copy instead of a virtqueue
//! round trip. No descriptors, no notifications, no DMA hand-off, no
//! completion poll: the block path that intermittently stalled after ~50k
//! requests is off the hot path entirely.
//!
//! `crosvm run --pmem path=...` publishes a shared-memory PCI region and a
//! `virtio_pmem_config { start, size }` in device config space. `start` is a
//! guest physical address; the kernel reads it through the linear map after
//! remapping that range as Normal cacheable (the boot window maps the low
//! gigabyte as Device, which is unusably slow for bulk copies).

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::memory::phys_to_virt;

const PCI_VENDOR_VIRTIO: u16 = 0x1AF4;
/// Modern virtio device id for VIRTIO_ID_PMEM (27): 0x1040 + 27.
const PCI_DEVICE_PMEM: u16 = 0x105B;

static REGION_PA: AtomicUsize = AtomicUsize::new(0);
static REGION_SIZE: AtomicUsize = AtomicUsize::new(0);

static ECAM_PA: AtomicUsize = AtomicUsize::new(0);

pub fn set_ecam_base(base: usize) {
    ECAM_PA.store(base, Ordering::Relaxed);
}

fn ecam_base() -> usize {
    let value = ECAM_PA.load(Ordering::Relaxed);
    if value != 0 {
        value
    } else {
        crate::mmu::PCI_ECAM_BASE
    }
}

fn pci_address(bus: u8, device: u8, function: u8, offset: usize) -> Option<usize> {
    if offset % 4 != 0 || offset >= 0x1000 {
        return None;
    }
    Some(phys_to_virt(
        ecam_base()
            + ((bus as usize) << 20)
            + ((device as usize) << 15)
            + ((function as usize) << 12)
            + offset,
    ))
}

fn pci_read32(bus: u8, device: u8, function: u8, offset: usize) -> Option<u32> {
    let address = pci_address(bus, device, function, offset)?;
    Some(unsafe { core::ptr::read_volatile(address as *const u32) })
}

fn pci_write32(bus: u8, device: u8, function: u8, offset: usize, value: u32) -> bool {
    let Some(address) = pci_address(bus, device, function, offset) else {
        return false;
    };
    unsafe { core::ptr::write_volatile(address as *mut u32, value) };
    true
}

fn pci_read_u8(bus: u8, device: u8, function: u8, offset: usize) -> Option<u8> {
    let value = pci_read32(bus, device, function, offset & !3)?;
    Some(((value >> ((offset & 3) * 8)) & 0xff) as u8)
}

fn pci_read_u32_bytes(bus: u8, device: u8, function: u8, offset: usize) -> Option<u32> {
    // Capability fields are byte-aligned in config space.
    let mut value = 0u32;
    for index in 0..4 {
        value |= u32::from(pci_read_u8(bus, device, function, offset + index)?) << (index * 8);
    }
    Some(value)
}

fn find_device() -> Option<(u8, u8, u8)> {
    for bus in 0..=u8::MAX {
        for device in 0..32 {
            for function in 0..8 {
                let Some(id) = pci_read32(bus, device, function, 0x00) else {
                    continue;
                };
                if id == 0xFFFF_FFFF {
                    continue;
                }
                let vendor = id as u16;
                let product = (id >> 16) as u16;
                if vendor == PCI_VENDOR_VIRTIO && product == PCI_DEVICE_PMEM {
                    return Some((bus, device as u8, function as u8));
                }
            }
        }
    }
    None
}

fn claim_device(bus: u8, device: u8, function: u8) -> bool {
    let Some(command) = pci_read32(bus, device, function, 0x04) else {
        return false;
    };
    pci_write32(bus, device, function, 0x04, command | 0x2)
}

/// Reads the shared-memory and device-config capabilities. virtio-pmem has no
/// queue on the read path, so only these two register banks matter.
type Cap = (usize, usize, usize);

fn capabilities(bus: u8, device: u8, function: u8) -> Option<(Cap, Option<Cap>)> {
    let status = pci_read_u8(bus, device, function, 0x06)?;
    if status & (1 << 4) == 0 {
        return None;
    }
    let mut pointer = pci_read_u8(bus, device, function, 0x34)?;
    let mut device_cfg: Option<Cap> = None;
    let mut shared: Option<Cap> = None;
    let mut guard = 0;
    while pointer != 0 && guard < 48 {
        let id = pci_read_u8(bus, device, function, pointer as usize)?;
        let next = pci_read_u8(bus, device, function, pointer as usize + 1)?;
        if id == 0x09 {
            let base = pointer as usize;
            let cfg_type = pci_read_u8(bus, device, function, base + 3)?;
            let bar = pci_read_u8(bus, device, function, base + 4)? as usize;
            let offset = pci_read_u32_bytes(bus, device, function, base + 8)? as usize;
            let length = pci_read_u32_bytes(bus, device, function, base + 12)? as usize;
            match cfg_type {
                4 => device_cfg = Some((bar, offset, length)),
                // VIRTIO_PCI_CAP_SHARED_MEMORY_CFG: the pmem payload BAR.
                8 => shared = Some((bar, offset, length)),
                _ => {}
            }
        }
        pointer = next;
        guard += 1;
    }
    Some((device_cfg?, shared))
}

fn bar_base(bus: u8, device: u8, function: u8, bar: usize) -> Option<usize> {
    let value = pci_read32(bus, device, function, 0x10 + bar * 4)? & !0xF;
    if value == 0 || value == 0xFFFF_FFF0 {
        None
    } else {
        Some(value as usize)
    }
}

/// Prints the layout selected by the host. Bring-up only: the product boot
/// installs the device silently.
pub fn probe() {
    use crate::console::write_hex_u64;
    let Some((bus, device, function)) = find_device() else {
        crate::ns16550::write_str("PMEM absent\r\n");
        return;
    };
    crate::ns16550::write_str("PMEM ");
    write_hex_u64(u64::from(device));
    crate::ns16550::write_str(":");
    write_hex_u64(u64::from(function));
    let bars = [0usize, 1, 2, 3, 4, 5];
    for bar in bars {
        let value = pci_read32(bus, device, function, 0x10 + bar * 4).unwrap_or(0);
        if value & !0xF != 0 && value & !0xF != 0xFFFF_FFF0 {
            crate::ns16550::write_str(" b");
            write_hex_u64(bar as u64);
            crate::ns16550::write_str("=");
            write_hex_u64(u64::from(value & !0xF));
        }
    }
    crate::ns16550::write_str("\r\n");
    if let Some(((dbar, doff, _), shared)) = capabilities(bus, device, function) {
        crate::ns16550::write_str(" cfg ");
        write_hex_u64(dbar as u64);
        crate::ns16550::write_str("+");
        write_hex_u64(doff as u64);
        if let Some((sbar, soff, slen)) = shared {
            crate::ns16550::write_str(" shm ");
            write_hex_u64(sbar as u64);
            crate::ns16550::write_str("+");
            write_hex_u64(soff as u64);
            crate::ns16550::write_str(" l");
            write_hex_u64(slen as u64);
        }
        crate::ns16550::write_str("\r\n");
        if let Some(base) = bar_base(bus, device, function, dbar) {
            let cfg = phys_to_virt(base + doff);
            let start = unsafe { core::ptr::read_volatile(cfg as *const u64) };
            let size = unsafe { core::ptr::read_volatile((cfg + 8) as *const u64) };
            crate::ns16550::write_str(" st ");
            write_hex_u64(start);
            crate::ns16550::write_str(" sz ");
            write_hex_u64(size);
            crate::ns16550::write_str("\r\n");
        }
    } else {
        crate::ns16550::write_str(" no caps\r\n");
    }
}

/// Locates the pmem region and records its guest-physical start and size.
/// Returns false when the device is absent, exactly like a missing disk.
pub fn init() -> bool {
    let Some((bus, device, function)) = find_device() else {
        return false;
    };
    if !claim_device(bus, device, function) {
        return false;
    }
    let Some(((device_bar, device_off, _len), _)) = capabilities(bus, device, function) else {
        return false;
    };
    let Some(device_base) = bar_base(bus, device, function, device_bar) else {
        return false;
    };
    let cfg_va = phys_to_virt(device_base + device_off);
    let start = unsafe { core::ptr::read_volatile((cfg_va) as *const u64) };
    let size = unsafe { core::ptr::read_volatile((cfg_va + 8) as *const u64) };
    if start == 0 || size < 512 {
        return false;
    }
    REGION_PA.store(start as usize, Ordering::Release);
    REGION_SIZE.store(size as usize, Ordering::Release);
    true
}

pub fn available() -> bool {
    REGION_SIZE.load(Ordering::Acquire) >= 512
}

pub fn size_bytes() -> u64 {
    REGION_SIZE.load(Ordering::Acquire) as u64
}

pub fn sector_count() -> u64 {
    size_bytes() / 512
}

/// Copies one sector out of the host-backed region. `map_region` must have run
/// so `start` is reachable through the kernel linear map as Normal memory.
pub fn read_sector(sector: u64, buffer: &mut [u8; 512]) -> bool {
    let size = REGION_SIZE.load(Ordering::Acquire);
    let offset = match (sector as usize).checked_mul(512) {
        Some(value) => value,
        None => return false,
    };
    if offset + 512 > size {
        return false;
    }
    let source = phys_to_virt(REGION_PA.load(Ordering::Acquire) + offset);
    unsafe {
        core::ptr::copy_nonoverlapping(source as *const u8, buffer.as_mut_ptr(), 512);
    }
    true
}

/// Read-only device: the pmem region is the OS image. Writes fail closed so a
/// mutation cannot silently disappear.
pub fn write_sector(_sector: u64, _buffer: &[u8; 512]) -> bool {
    false
}

