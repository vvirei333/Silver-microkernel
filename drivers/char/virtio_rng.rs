//! Polled virtio-rng-pci entropy source.
//!
//! Linux's `virtio-rng` driver exposes the hypervisor's random number device
//! as a character device; Silver does not need a userspace node for it — the
//! kernel CSPRNG mixes device bytes directly whenever it reseeds. The device
//! has one virtqueue: the driver publishes a device-writable buffer, the
//! device fills it with random bytes and returns it through the used ring.
//!
//! Like the virtio-input driver this path is synchronous and polled, with no
//! interrupt or status queue work. A missing device is not a boot failure;
//! `fill()` simply returns zero and the CSPRNG keeps its software sources.

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::console;
use crate::frame_allocator;
use crate::memory::phys_to_virt;

const PCI_VENDOR_VIRTIO: u16 = 0x1AF4;
/// Modern non-transitional `virtio-rng-pci`.
const PCI_DEVICE_RNG_MODERN: u16 = 0x1044;
/// Transitional `virtio-rng-pci`; its modern capability block still lives in
/// BAR4 on QEMU's virt machine.
const PCI_DEVICE_RNG_TRANSITIONAL: u16 = 0x1005;

/// BAR4 window inside the first 1 GiB device map; disjoint from blk, gpu,
/// SDHCI, ivshmem and the input windows.
const BAR4_PA: usize = 0x1090_0000;

const NOTIFY_OFF: usize = 0x3000;
const QUEUE_SIZE: usize = 16;
const PAGE: usize = 4096;
const VIRTQ_DESC_F_WRITE: u16 = 2;

static COMMON_PA: AtomicUsize = AtomicUsize::new(0);
static NOTIFY_PA: AtomicUsize = AtomicUsize::new(0);

struct Queue {
    notify: usize,
    descriptors: usize,
    available: usize,
    used: usize,
    size: usize,
    buffer_va: usize,
    buffer_pa: usize,
    last_used: u16,
}

static mut QUEUE: Option<Queue> = None;

fn pci_address(bus: u8, device: u8, function: u8, offset: usize) -> Option<usize> {
    if offset % 4 != 0 || offset >= 0x1000 {
        return None;
    }
    Some(phys_to_virt(
        crate::virtio_blk::ecam_base()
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

unsafe fn clean(address: usize, length: usize) {
    let line = crate::cache::line_bytes().max(4);
    let mut current = address & !(line - 1);
    let end = address + length;
    while current < end {
        core::arch::asm!("dc cvac, {}", in(reg) current, options(nostack, preserves_flags));
        current += line;
    }
    core::arch::asm!("dsb sy", options(nostack));
}

unsafe fn invalidate(address: usize, length: usize) {
    let line = crate::cache::line_bytes().max(4);
    let mut current = address & !(line - 1);
    let end = address + length;
    while current < end {
        core::arch::asm!("dc ivac, {}", in(reg) current, options(nostack, preserves_flags));
        current += line;
    }
    core::arch::asm!("dsb sy", options(nostack));
}

fn find_device() -> Option<(u8, u8, u8)> {
    let (first, last) = crate::virtio_blk::pci_bus_range();
    for bus in first..=last {
        for device in 0..32u8 {
            for function in 0..8u8 {
                let Some(id) = pci_read32(bus, device, function, 0x00) else {
                    continue;
                };
                let product = (id >> 16) as u16;
                if id as u16 == PCI_VENDOR_VIRTIO
                    && (product == PCI_DEVICE_RNG_MODERN
                        || product == PCI_DEVICE_RNG_TRANSITIONAL)
                {
                    return Some((bus, device, function));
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
    if !pci_write32(bus, device, function, 0x04, command | 0x6) {
        return false;
    }
    let Some(bar4) = pci_read32(bus, device, function, 0x20) else {
        return false;
    };
    if (bar4 & !0xF) == 0 {
        let _ = pci_write32(bus, device, function, 0x24, 0);
        let _ = pci_write32(bus, device, function, 0x20, BAR4_PA as u32);
    }
    let Some(bar4) = pci_read32(bus, device, function, 0x20) else {
        return false;
    };
    let base = bar4 & !0xF;
    if base == !0xF {
        return false;
    }
    if base != BAR4_PA as u32 {
        if !pci_write32(bus, device, function, 0x20, BAR4_PA as u32) {
            return false;
        }
    }
    let Some(assigned) = pci_read32(bus, device, function, 0x20) else {
        return false;
    };
    if (assigned & !0xF) != BAR4_PA as u32 {
        console::write_str("VIRTIO-RNG: BAR4 relocation failed\r\n");
        return false;
    }

    // Walk the modern virtio capabilities to find the common and notify
    // registers. QEMU places both inside BAR4; fall back to its fixed layout
    // when the capability list is absent.
    let mut common = (BAR4_PA + 0x0000) as usize;
    let mut notify = (BAR4_PA + NOTIFY_OFF) as usize;
    let status = pci_read32(bus, device, function, 0x04).unwrap_or(0) >> 16;
    if status & 0x10 != 0 {
        let mut pointer = (pci_read32(bus, device, function, 0x34).unwrap_or(0) & 0xfc) as usize;
        for _ in 0..48 {
            if pointer < 0x40 || pointer >= 0x100 {
                break;
            }
            let Some(word) = pci_read32(bus, device, function, pointer & !3) else {
                break;
            };
            let id = (word & 0xff) as u8;
            let next = ((word >> 8) & 0xff) as usize;
            let length = ((word >> 16) & 0xff) as usize;
            if id == 0x09 && length >= 16 {
                let byte = |offset: usize| -> u8 {
                    let at = pointer + offset;
                    let word = pci_read32(bus, device, function, at & !3).unwrap_or(0);
                    ((word >> ((at & 3) * 8)) & 0xff) as u8
                };
                let kind = byte(3);
                let bar = byte(4);
                let offset = pci_read32(bus, device, function, pointer + 8).unwrap_or(0) as usize;
                if bar == 4 {
                    let address = BAR4_PA + offset;
                    match kind {
                        1 => common = address,
                        2 => notify = address,
                        _ => {}
                    }
                }
            }
            if next == 0 {
                break;
            }
            pointer = next;
        }
    }
    COMMON_PA.store(common, Ordering::Release);
    NOTIFY_PA.store(notify, Ordering::Release);
    true
}

unsafe fn read8(common: usize, offset: usize) -> u8 {
    core::ptr::read_volatile((phys_to_virt(common) + offset) as *const u8)
}
unsafe fn read16(common: usize, offset: usize) -> u16 {
    core::ptr::read_volatile((phys_to_virt(common) + offset) as *const u16)
}
unsafe fn write8(common: usize, offset: usize, value: u8) {
    core::ptr::write_volatile((phys_to_virt(common) + offset) as *mut u8, value);
}
unsafe fn write16(common: usize, offset: usize, value: u16) {
    core::ptr::write_volatile((phys_to_virt(common) + offset) as *mut u16, value);
}
unsafe fn write32(common: usize, offset: usize, value: u32) {
    core::ptr::write_volatile((phys_to_virt(common) + offset) as *mut u32, value);
}
unsafe fn write64(common: usize, offset: usize, value: u64) {
    core::ptr::write_volatile((phys_to_virt(common) + offset) as *mut u64, value);
}

unsafe fn init_queue(common: usize) -> Option<Queue> {
    write8(common, 0x14, 0); // reset
    write8(common, 0x14, 1); // ACKNOWLEDGE
    write8(common, 0x14, 3); // ACKNOWLEDGE | DRIVER

    // VIRTIO_F_VERSION_1 is feature bit 32, selected through word 1.
    write32(common, 0x08, 0);
    write32(common, 0x0C, 0);
    write32(common, 0x08, 1);
    write32(common, 0x0C, 1);
    write8(common, 0x14, 3 | 8); // FEATURES_OK
    let status = read8(common, 0x14);
    if status & 8 == 0 {
        console::write_str("VIRTIO-RNG: FEATURES_OK rejected status=");
        console::write_hex_u64(status as u64);
        console::write_str("\r\n");
        return None;
    }

    write16(common, 0x16, 0); // queue_select = 0
    let max_queue = read16(common, 0x18);
    if max_queue == 0 {
        console::write_str("VIRTIO-RNG: queue missing\r\n");
        return None;
    }
    // QEMU's virtio-rng exposes a small queue (8 descriptors); use the
    // device's size capped at our static bound rather than demanding 16.
    let size = max_queue.min(QUEUE_SIZE as u16) as usize;
    write16(common, 0x18, size as u16);
    let selected = read16(common, 0x18);
    if selected as usize != size {
        console::write_str("VIRTIO-RNG: queue_size readback=");
        console::write_dec_u64(selected as u64);
        console::write_str("\r\n");
        return None;
    }

    let descriptor_span = (size * 16).div_ceil(PAGE) * PAGE;
    let available_span = (size * 2 + 6).div_ceil(PAGE) * PAGE;
    let used_span = (size * 8 + 6).div_ceil(PAGE) * PAGE;
    let total = descriptor_span + available_span + used_span + PAGE;
    let (ring_pa, _tag) = frame_allocator::alloc_contiguous_pages_tagged(total / PAGE)?;
    let ring_va = phys_to_virt(ring_pa);
    core::ptr::write_bytes(ring_va as *mut u8, 0, total);

    let available_pa = ring_pa + descriptor_span;
    let used_pa = available_pa + available_span;
    let buffer_pa = used_pa + used_span;
    let buffer_va = phys_to_virt(buffer_pa);

    write64(common, 0x20, ring_pa as u64);
    write64(common, 0x28, available_pa as u64);
    write64(common, 0x30, used_pa as u64);
    core::arch::asm!("dsb sy", options(nostack));
    write16(common, 0x1C, 1);
    let enabled = read16(common, 0x1C);
    if enabled != 1 {
        console::write_str("VIRTIO-RNG: queue_enable readback=");
        console::write_dec_u64(enabled as u64);
        console::write_str("\r\n");
        return None;
    }
    write8(common, 0x14, 3 | 8 | 4); // DRIVER_OK

    Some(Queue {
        notify: NOTIFY_PA.load(Ordering::Acquire),
        descriptors: ring_va,
        available: phys_to_virt(available_pa),
        used: phys_to_virt(used_pa),
        size,
        buffer_va,
        buffer_pa,
        last_used: 0,
    })
}

fn submit(queue: &mut Queue, length: usize) -> usize {
    let length = length.min(PAGE);
    if length == 0 {
        return 0;
    }
    unsafe {
        // One descriptor, always id 0, pointing at the shared page buffer.
        let descriptor = queue.descriptors;
        core::ptr::write_volatile(descriptor as *mut u64, queue.buffer_pa as u64);
        core::ptr::write_volatile((descriptor + 8) as *mut u32, length as u32);
        core::ptr::write_volatile((descriptor + 12) as *mut u16, VIRTQ_DESC_F_WRITE);
        core::ptr::write_volatile((descriptor + 14) as *mut u16, 0);
        let avail_index = core::ptr::read_volatile((queue.available + 2) as *const u16);
        core::ptr::write_volatile(
            (queue.available + 4 + (avail_index as usize % queue.size) * 2) as *mut u16,
            0,
        );
        clean(queue.descriptors, queue.size * 16);
        clean(queue.available, 4 + queue.size * 2);
        core::ptr::write_volatile((queue.available + 2) as *mut u16, avail_index.wrapping_add(1));
        clean(queue.available, 4);
        core::arch::asm!("dsb sy", options(nostack));
        core::ptr::write_volatile(phys_to_virt(queue.notify) as *mut u16, 0);

        let start = crate::timer::ticks();
        let used_index = loop {
            let used = core::ptr::read_volatile((queue.used + 2) as *const u16);
            if used != queue.last_used {
                break used;
            }
            if crate::timer::ticks().wrapping_sub(start) > 200 {
                return 0;
            }
            core::hint::spin_loop();
        };
        let slot = queue.last_used as usize % queue.size;
        let entry = queue.used + 4 + slot * 8;
        let id = core::ptr::read_volatile(entry as *const u16);
        let written = core::ptr::read_volatile((entry + 4) as *const u32) as usize;
        queue.last_used = used_index;
        if id != 0 || written == 0 {
            return 0;
        }
        let written = written.min(length);
        invalidate(queue.buffer_va, written);
        written
    }
}

/// Fills `out` from the virtio-rng device. Returns the number of bytes read,
/// or zero when no device is present or the queue timed out.
pub fn fill(out: &mut [u8]) -> usize {
    let slot = unsafe { &mut *core::ptr::addr_of_mut!(QUEUE) };
    let Some(queue) = slot.as_mut() else {
        return 0;
    };
    let request = out.len().min(PAGE);
    let written = submit(queue, request);
    if written == 0 {
        return 0;
    }
    unsafe {
        core::ptr::copy_nonoverlapping(queue.buffer_va as *const u8, out.as_mut_ptr(), written);
    }
    written
}

/// Probes a virtio-rng PCI function and, when present, seeds the CSPRNG with
/// bytes from it. A missing device changes nothing.
pub fn init() -> bool {
    if !cfg!(feature = "gunyah-vm") && crate::platform::detect() != crate::platform::Kind::Qemu {
        return false;
    }
    let Some((bus, device, function)) = find_device() else {
        return false;
    };
    if !claim_device(bus, device, function) {
        console::write_str("VIRTIO-RNG: BAR4 claim failed\r\n");
        return false;
    }
    let common = COMMON_PA.load(Ordering::Acquire);
    let Some(queue) = (unsafe { init_queue(common) }) else {
        console::write_str("VIRTIO-RNG: queue init failed\r\n");
        return false;
    };
    unsafe {
        let slot = core::ptr::addr_of_mut!(QUEUE) as *mut Option<Queue>;
        *slot = Some(queue);
    }
    let mut seed = [0_u8; 64];
    let got = fill(&mut seed);
    if got != 0 {
        crate::entropy::stir(&seed[..got]);
    }
    console::write_str("VIRTIO-RNG READY: ");
    console::write_dec_u64(got as u64);
    console::write_str(" bytes\r\n");
    true
}
