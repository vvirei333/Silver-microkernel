//! Polled virtio-blk-pci driver owned by the kernel.
//!
//! First step of moving the filesystem into the kernel: VFS operations run
//! with IRQs disabled, so they cannot block on the EL0 block driver. The
//! kernel therefore needs its own synchronous disk path.
//!
//! One virtqueue, one outstanding request, no interrupts. The request page is
//! allocated once and reused. Rings and buffers live in Normal WB memory (the
//! kernel linear map), so every hand-off to the device is fenced with
//! `dc cvac` and every hand-back with `dc ivac`.
//!
//! QEMU's modern virtio-pci BAR4 layout is fixed: common 0x0000, ISR 0x1000,
//! device 0x2000, notify 0x3000 (the EL0 driver's log confirms notify at
//! BAR+0x3000). BAR4 is programmed to `BAR4_PA`, inside the first 1 GiB the
//! kernel maps Device-nGnRnE.

use core::sync::atomic::{compiler_fence, AtomicBool, AtomicUsize, Ordering};

use crate::console;
use crate::frame_allocator;
use crate::memory::phys_to_virt;

const PCI_VENDOR_VIRTIO: u16 = 0x1AF4;
const PCI_DEVICE_BLOCK_MODERN: u16 = 0x1042;
/// Transitional `virtio-blk-pci` (QEMU's default) still exposes the modern
/// capabilities in BAR4, which is all this driver needs.
const PCI_DEVICE_BLOCK_TRANSITIONAL: u16 = 0x1001;

/// `qemu virt` leaves BAR4 unassigned; the EL0 driver already used this
/// window, so the kernel claims the same one. crosvm instead assigns a BAR
/// (BAR0 on this build) from firmware; `BAR_PA` holds whichever base we found
/// in PCI config space.
const BAR4_PA: usize = 0x1010_0000;
static BAR_PA: AtomicUsize = AtomicUsize::new(BAR4_PA);
/// crosvm places the PCI ECAM at 0x0001_0000 and the device BARs after it.
/// Zero keeps the QEMU high-ECAM default.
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
const NOTIFY_OFF: usize = 0x3000;
const DEVICE_CFG_OFF: usize = 0x2000;

const QUEUE_SIZE: usize = 256;

/// Set when a request times out. The in-flight descriptor stays in the ring,
/// so reusing the slot would pair a new request with the stale completion;
/// the driver instead fail-stops and the filesystem reports I/O errors until
/// the next boot.
static STALLED: AtomicBool = AtomicBool::new(false);
/// Serializes device access and keeps the compiler from reordering a second
/// request's descriptor writes into the first request's window.
static DEVICE_LOCK: AtomicBool = AtomicBool::new(false);
static REQUESTS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static SLOW_REQUESTS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// One-shot UART tracing armed by the SFS cache warm-up, so only the first
/// few post-boot requests print and the boot log stays readable.
/// Largest single transfer, in 512-byte sectors. 64 KiB cuts a 64 KiB ELF
/// chunk from 128 round trips to one while staying inside the request buffer.
pub const MAX_SECTORS: usize = 128;
static MAX_CYCLES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

const VIRTQ_DESC_F_NEXT: u16 = 1;
const VIRTQ_DESC_F_WRITE: u16 = 2;
const VIRTIO_BLK_T_IN: u32 = 0;

struct Queue {
    descriptors: usize,
    available: usize,
    used: usize,
    notify: usize,
    last_used: u16,
    /// Header page (16-byte request header + 1-byte status) reused for every
    /// request. The payload lives in a separate, page-aligned buffer so a
    /// multi-sector DMA never straddles the header/status page.
    request: usize,
    request_pa: usize,
    data: usize,
    data_pa: usize,
    ring_pa: usize,
    available_pa: usize,
    used_pa: usize,
}

static mut QUEUE: Option<Queue> = None;

fn pci_address(bus: u8, device: u8, function: u8, offset: usize) -> Option<usize> {
    if offset % 4 != 0 || offset >= 0x1000 {
        return None;
    }
    Some(crate::memory::phys_to_virt(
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

unsafe fn clean(address: usize, length: usize) {
    // crosvm/Gunyah: the guest-RAM blob is shared with the device; a `dsb sy`
    // after cache maintenance intermittently wedges here with IRQs disabled.
    if cfg!(feature = "crosvm") {
        return;
    }
    let line = crate::cache::line_bytes().max(4);
    let mut current = address & !(line - 1);
    let end = address + length;
    while current < end {
        core::arch::asm!("dc cvac, {}", in(reg) current, options(nostack, preserves_flags));
        current += line;
    }
    core::arch::asm!("dsb ish", options(nostack));
}

unsafe fn invalidate(address: usize, length: usize) {
    if cfg!(feature = "crosvm") {
        return;
    }
    let line = crate::cache::line_bytes().max(4);
    let mut current = address & !(line - 1);
    let end = address + length;
    while current < end {
        core::arch::asm!("dc ivac, {}", in(reg) current, options(nostack, preserves_flags));
        current += line;
    }
    core::arch::asm!("dsb ish", options(nostack));
}

fn common(offset: usize) -> usize {
    phys_to_virt(BAR_PA.load(Ordering::Relaxed)) + offset
}

unsafe fn read8(offset: usize) -> u8 {
    core::ptr::read_volatile(common(offset) as *const u8)
}

unsafe fn read16(offset: usize) -> u16 {
    core::ptr::read_volatile(common(offset) as *const u16)
}

unsafe fn read32(offset: usize) -> u32 {
    core::ptr::read_volatile(common(offset) as *const u32)
}

unsafe fn write8(offset: usize, value: u8) {
    core::ptr::write_volatile(common(offset) as *mut u8, value)
}

unsafe fn write16(offset: usize, value: u16) {
    core::ptr::write_volatile(common(offset) as *mut u16, value)
}

unsafe fn write32(offset: usize, value: u32) {
    core::ptr::write_volatile(common(offset) as *mut u32, value)
}

unsafe fn write64(offset: usize, value: u64) {
    core::ptr::write_volatile(common(offset) as *mut u64, value)
}

fn find_device() -> Option<(u8, u8, u8)> {
    for bus in 0..=u8::MAX {
        for device in 0..32 {
            for function in 0..8 {
                let Some(id) = pci_read32(bus, device, function, 0x00) else {
                    continue;
                };
                let product = (id >> 16) as u16;
                if id as u16 == PCI_VENDOR_VIRTIO
                    && (product == PCI_DEVICE_BLOCK_MODERN
                        || product == PCI_DEVICE_BLOCK_TRANSITIONAL)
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
    // Firmware (crosvm) may already have assigned the modern virtio BAR0;
    // QEMU leaves BAR4 unassigned and needs the fixed relocation below.
    let bar0 = pci_read32(bus, device, function, 0x10).unwrap_or(0);
    let base0 = bar0 & !0xF;
    if base0 != 0 && base0 != 0xFFFF_FFF0 {
        BAR_PA.store(base0 as usize, Ordering::Relaxed);
        return true;
    }
    let Some(bar4) = pci_read32(bus, device, function, 0x20) else {
        return false;
    };
    let base = bar4 & !0xF;
    if base == !0xF {
        // BAR4 is not implemented: the modern capability block we need lives
        // in it, so there is nothing to drive.
        return false;
    }
    if base != BAR4_PA as u32 {
        // The MMIO helpers are compiled against `BAR4_PA`. Move the BAR there
        // (nothing else in this kernel drives the device) and verify the
        // read-back instead of trusting a write that may be ignored.
        if !pci_write32(bus, device, function, 0x20, BAR4_PA as u32) {
            return false;
        }
    }
    let Some(assigned) = pci_read32(bus, device, function, 0x20) else {
        return false;
    };
    if (assigned & !0xF) != BAR4_PA as u32 {
        console::write_str("VIRTIO: BAR4 relocation failed\r\n");
        return false;
    }
    BAR_PA.store(BAR4_PA, Ordering::Relaxed);
    true
}

const VIRTIO_PAGE: usize = 4096;

fn ring_spans() -> (usize, usize, usize, usize) {
    let descriptor_span = (QUEUE_SIZE * 16).div_ceil(VIRTIO_PAGE) * VIRTIO_PAGE;
    let available_span = (QUEUE_SIZE * 2 + 6).div_ceil(VIRTIO_PAGE) * VIRTIO_PAGE;
    let used_span = (QUEUE_SIZE * 8 + 6).div_ceil(VIRTIO_PAGE) * VIRTIO_PAGE;
    (
        descriptor_span,
        available_span,
        used_span,
        descriptor_span + available_span + used_span,
    )
}

/// Negotiates features and publishes a queue using already-allocated rings.
/// Separate from [`init_device`] so recovery can reuse the same memory: an
/// earlier version allocated fresh rings on every timeout and leaked tens of
/// megabytes during a boot.
unsafe fn program_device(ring_pa: usize, available_pa: usize, used_pa: usize) -> bool {
    write8(0x14, 0); // reset
    // The spec requires the status to read 0 before the driver continues.
    // Republishing a queue while the device is still resetting made later
    // recoveries fail permanently, which fail-stopped the filesystem.
    let mut wait = 0u32;
    while read8(0x14) != 0 {
        wait += 1;
        if wait > 1_000_000 {
            return false;
        }
        core::hint::spin_loop();
    }
    write8(0x14, 1); // ACKNOWLEDGE
    write8(0x14, 3); // ACKNOWLEDGE | DRIVER

    // Feature word 1, bit 0 = VIRTIO_F_VERSION_1 (bit 32).
    write32(0x08, 0);
    write32(0x0C, 0);
    write32(0x08, 1);
    write32(0x0C, 1);

    write8(0x14, 3 | 8); // FEATURES_OK
    if read8(0x14) & 8 == 0 {
        return false;
    }

    let max_queue = read16(0x18);
    if max_queue < QUEUE_SIZE as u16 {
        console::write_str("VIRTIO: queue too small\r\n");
        return false;
    }
    write16(0x18, QUEUE_SIZE as u16);
    if read16(0x18) != QUEUE_SIZE as u16 {
        console::write_str("VIRTIO: queue size rejected\r\n");
        return false;
    }

    write16(0x16, 0); // queue select 0
    if read16(0x18) == 0 {
        return false;
    }
    write64(0x20, ring_pa as u64);
    write64(0x28, available_pa as u64);
    write64(0x30, used_pa as u64);
    core::arch::asm!("dsb sy", options(nostack));
    write16(0x1C, 1);
    read16(0x1C) == 1
}

unsafe fn init_device() -> Option<Queue> {
    let page = VIRTIO_PAGE;
    let (descriptor_span, available_span, _used_span, total_span) = ring_spans();
    let (ring_pa, _tag) = frame_allocator::alloc_contiguous_pages_tagged(total_span / page)?;
    let ring_va = phys_to_virt(ring_pa);
    core::ptr::write_bytes(ring_va as *mut u8, 0, total_span);
    // Flush the zeroed rings to the point of coherency before publishing
    // them. With the caches on (fog::probe enables them early), a dirty
    // zero line later evicted over the device's used-ring write would make
    // the completion disappear.
    clean(ring_va, total_span);
    core::arch::asm!("dsb sy", options(nostack));

    let available_pa = ring_pa + descriptor_span;
    let used_pa = available_pa + available_span;

    if !program_device(ring_pa, available_pa, used_pa) {
        return None;
    }

    let (request_pa, _tag) = frame_allocator::alloc_page_tagged()?;
    let request_va = phys_to_virt(request_pa);
    core::ptr::write_bytes(request_va as *mut u8, 0, page);
    let data_pages = (MAX_SECTORS * 512).div_ceil(page);
    let (data_pa, _tag) = frame_allocator::alloc_contiguous_pages_tagged(data_pages)?;
    let data_va = phys_to_virt(data_pa);
    core::ptr::write_bytes(data_va as *mut u8, 0, data_pages * page);

    write8(0x14, 3 | 8 | 4); // DRIVER_OK

    Some(Queue {
        descriptors: ring_va,
        available: phys_to_virt(available_pa),
        used: phys_to_virt(used_pa),
        notify: phys_to_virt(BAR_PA.load(Ordering::Relaxed)) + NOTIFY_OFF,
        last_used: 0,
        request: request_va,
        request_pa,
        data: data_va,
        data_pa,
        ring_pa,
        available_pa,
        used_pa,
    })
}

pub fn sector_count() -> u64 {
    unsafe {
        let low = read32(DEVICE_CFG_OFF) as u64;
        let high = read32(DEVICE_CFG_OFF + 4) as u64;
        (high << 32) | low
    }
}

/// Rebuilds the virtio-blk queue after a stalled request. A reset makes the
/// device forget the abandoned descriptor, and a fresh queue gives the next
/// request a clean ring. The old rings are intentionally leaked: the device
/// may still hold their physical addresses until the reset completes.
fn recover() -> bool {
    // Take the queue out before the reset so its buffers survive, then
    // republish the *same* rings. Allocating new ones on every timeout leaked
    // memory fast enough to starve userspace later in the boot.
    let old = unsafe {
        let slot = core::ptr::addr_of_mut!(QUEUE) as *mut Option<Queue>;
        (*slot).take()
    };
    unsafe {
        write8(0x14, 0);
    }
    STALLED.store(false, Ordering::Release);
    let Some(mut queue) = old else {
        return match unsafe { init_device() } {
            Some(queue) => unsafe {
                let slot = core::ptr::addr_of_mut!(QUEUE) as *mut Option<Queue>;
                *slot = Some(queue);
                true
            },
            None => {
                STALLED.store(true, Ordering::Release);
                false
            }
        };
    };
    unsafe {
        let (_descriptor_span, _available_span, _used_span, total_span) = ring_spans();
        let ring_va = phys_to_virt(queue.ring_pa);
        core::ptr::write_bytes(ring_va as *mut u8, 0, total_span);
        clean(ring_va, total_span);
        core::arch::asm!("dsb sy", options(nostack));
        if !program_device(queue.ring_pa, queue.available_pa, queue.used_pa) {
            STALLED.store(true, Ordering::Release);
            return false;
        }
        queue.last_used = 0;
        write8(0x14, 3 | 8 | 4); // DRIVER_OK
        let slot = core::ptr::addr_of_mut!(QUEUE) as *mut Option<Queue>;
        *slot = Some(queue);
    }
    true
}

/// One complete request with the device exclusivity guarantee.
///
/// IRQs are masked for the whole polled exchange. The idle task releases the
/// kernel lock, so a timer IRQ could otherwise preempt it in the middle of a
/// request and run another task that reuses the same descriptors; the device
/// would then never complete either request. This was the source of the
/// intermittent SFS stalls during a Linux executable load.
fn cntpct() -> u64 {
    let value: u64;
    unsafe { core::arch::asm!("mrs {}, cntpct_el0", out(reg) value) };
    value
}

fn request(sector: u64, mut buffer: Option<&mut [u8]>, write: bool, sectors: usize) -> bool {
    use crate::interrupts;
    debug_assert!(sectors >= 1 && sectors <= MAX_SECTORS);
    let started = cntpct();
    let saved_daif = interrupts::save_and_disable_irq();
    let mut lock_spins = 0u64;
    while DEVICE_LOCK.swap(true, Ordering::Acquire) {
        lock_spins += 1;
        if lock_spins > 10_000_000 {
            STALLED.store(true, Ordering::Release);
            interrupts::restore_irq(saved_daif);
            return false;
        }
        core::hint::spin_loop();
    }
    // Fail-stop instead of resetting in place. A reset starts with an MMIO
    // read of the device status; when the transport is the thing that wedged,
    // that read itself blocks with IRQs disabled and the whole machine hangs.
    // Report the I/O error and let the caller decide; a fresh boot owns
    // recovery.
    let result = if request_once(sector, buffer.as_deref_mut(), write, sectors) {
        true
    } else {
        false
    };
    DEVICE_LOCK.store(false, Ordering::Release);
    interrupts::restore_irq(saved_daif);
    let elapsed = cntpct().wrapping_sub(started);
    let count = REQUESTS.fetch_add(1, Ordering::Relaxed) + 1;
    let slow = if elapsed > 1_000_000 {
        SLOW_REQUESTS.fetch_add(1, Ordering::Relaxed) + 1
    } else {
        SLOW_REQUESTS.load(Ordering::Relaxed)
    };
    MAX_CYCLES.fetch_max(elapsed, Ordering::Relaxed);
    #[cfg(all(feature = "crosvm", feature = "fog-quiet"))]
    if slow <= 24 && elapsed > 1_000_000 {
        crate::ns16550::write_str("BLK slow n=");
        crate::console::write_dec_u64(count);
        crate::ns16550::write_str(" cyc=");
        crate::console::write_dec_u64(elapsed);
        crate::ns16550::write_str("\r\n");
    }
    #[cfg(all(feature = "crosvm", feature = "fog-quiet"))]
    if count % 4096 == 0 {
        crate::ns16550::write_str("BLK n=");
        crate::console::write_dec_u64(count);
        crate::ns16550::write_str(" slow=");
        crate::console::write_dec_u64(slow);
        crate::ns16550::write_str(" max=");
        crate::console::write_dec_u64(MAX_CYCLES.load(Ordering::Relaxed));
        crate::ns16550::write_str("\r\n");
    }
    result
}

/// Reads one 512-byte sector through queue 0.
pub fn read_sector(sector: u64, buffer: &mut [u8; 512]) -> bool {
    request(sector, Some(buffer), false, 1)
}

/// Reads `sectors` consecutive sectors in a single request. The caller must
/// pass a buffer of at least `sectors * 512` bytes; the run is capped at
/// [`MAX_SECTORS`] so callers can chunk.
pub fn read_sectors(sector: u64, buffer: &mut [u8], sectors: usize) -> bool {
    if sectors == 0 || sectors > MAX_SECTORS || buffer.len() < sectors * 512 {
        return false;
    }
    request(sector, Some(&mut buffer[..sectors * 512]), false, sectors)
}

/// Writes one 512-byte sector through queue 0.
pub fn write_sector(sector: u64, buffer: &[u8; 512]) -> bool {
    let mut copy = *buffer;
    request(sector, Some(&mut copy), true, 1)
}

/// Writes `sectors` consecutive sectors in a single request.
pub fn write_sectors(sector: u64, buffer: &[u8], sectors: usize) -> bool {
    if sectors == 0 || sectors > MAX_SECTORS || buffer.len() < sectors * 512 {
        return false;
    }
    // Heap, not stack: a 128-sector request is 64 KiB, which is larger than
    // the whole kernel stack. The old stack array silently overflowed on the
    // manifest rewrite during seed_apps and corrupted the task context.
    let mut copy = alloc::vec![0u8; sectors * 512];
    copy.copy_from_slice(&buffer[..sectors * 512]);
    request(sector, Some(&mut copy[..sectors * 512]), true, sectors)
}

fn request_once(sector: u64, buffer: Option<&mut [u8]>, write: bool, sectors: usize) -> bool {
    if STALLED.load(Ordering::Acquire) {
        return false;
    }
    #[cfg(feature = "diag-marks")]
    if sector & 0xFFF == 0 {
        crate::ns16550::write_str("S=");
        for shift in (0..16).rev() {
            let nib = ((sector >> (shift * 4)) & 0xf) as u8;
            crate::ns16550::write_byte(if nib < 10 { b'0' + nib } else { b'a' + nib - 10 });
        }
        crate::ns16550::write_str("\r\n");
    }
    unsafe {
        let slot = core::ptr::addr_of_mut!(QUEUE) as *mut Option<Queue>;
        let Some(queue) = (*slot).as_mut() else {
            return false;
        };

        let length = sectors * 512;
        let header = queue.request;
        let data = queue.data;
        // One status byte per descriptor triplet. A single shared status byte
        // aliased a late completion from the previous request into the next
        // one, which let the driver reuse a buffer the device was still
        // writing (and lose requests). The head is computed below, but the
        // status slot is head/3; derive it from the available index here.
        let available_slot = core::ptr::read_volatile((queue.available + 2) as *const u16);
        let head = ((available_slot as usize) % (QUEUE_SIZE / 3)) * 3;
        let status = queue.request + 16 + head / 3;
        let header_pa = queue.request_pa;
        let data_pa = queue.data_pa;
        let status_pa = queue.request_pa + 16 + head / 3;

        core::ptr::write_volatile(header as *mut u32, if write { 1 } else { VIRTIO_BLK_T_IN });
        core::ptr::write_volatile((header + 4) as *mut u32, 0);
        core::ptr::write_volatile((header + 8) as *mut u64, sector);
        core::ptr::write_volatile(status as *mut u8, 0xFF_u8);
        if write {
            if let Some(source) = buffer.as_ref() {
                core::ptr::copy_nonoverlapping(source.as_ptr(), data as *mut u8, length);
            }
        }

        let desc = queue.descriptors + head * 16;
        core::ptr::write_volatile(desc as *mut u64, header_pa as u64);
        core::ptr::write_volatile((desc + 8) as *mut u32, 16);
        core::ptr::write_volatile((desc + 12) as *mut u16, VIRTQ_DESC_F_NEXT);
        core::ptr::write_volatile((desc + 14) as *mut u16, (head + 1) as u16);

        core::ptr::write_volatile((desc + 16) as *mut u64, data_pa as u64);
        core::ptr::write_volatile((desc + 24) as *mut u32, length as u32);
        core::ptr::write_volatile(
            (desc + 28) as *mut u16,
            if write {
                VIRTQ_DESC_F_NEXT
            } else {
                VIRTQ_DESC_F_NEXT | VIRTQ_DESC_F_WRITE
            },
        );
        core::ptr::write_volatile((desc + 30) as *mut u16, (head + 2) as u16);

        core::ptr::write_volatile((desc + 32) as *mut u64, status_pa as u64);
        core::ptr::write_volatile((desc + 40) as *mut u32, 1);
        core::ptr::write_volatile((desc + 44) as *mut u16, VIRTQ_DESC_F_WRITE);
        core::ptr::write_volatile((desc + 46) as *mut u16, 0);

        // available: u16 flags at +0, u16 idx at +2, ring[QUEUE_SIZE] at +4.
        core::ptr::write_volatile(
            (queue.available + 4 + (available_slot as usize % QUEUE_SIZE) * 2) as *mut u16,
            head as u16,
        );
        compiler_fence(Ordering::SeqCst);
        core::ptr::write_volatile(
            (queue.available + 2) as *mut u16,
            available_slot.wrapping_add(1),
        );

        clean(header, 17 + QUEUE_SIZE / 3);
        clean(queue.data, length);
        clean(desc, 48);
        clean(queue.available, 6 + QUEUE_SIZE * 2);
        compiler_fence(Ordering::SeqCst);

        core::ptr::write_volatile(queue.notify as *mut u16, 0);
        core::arch::asm!("dsb ish", options(nostack));

        // Completion is the per-triplet status byte. Gunyah does not make the
        // used ring index visible to the guest reliably, but the DMA'd status
        // byte always lands; waiting on `used.idx` stalled a request forever.
        // A real deadline (CNTFRQ/5 = 200 ms, with the timer module's 19.2 MHz
        // fallback) keeps a genuinely dead device from hanging the filesystem.
        let frequency = crate::timer::counter_hz();
        let deadline = cntpct().saturating_add(frequency / 5);
        let mut spins = 0u64;
        loop {
            // Do not run cache maintenance on the status line from the poll
            // loop. Under Gunyah the `dc ivac` + `dsb` occasionally wedged
            // while the device was DMA-writing the same line, leaving IRQs
            // disabled with no deadline check. The guest-RAM blob is shared
            // with the device, so the DMA'd byte is visible without it.
            let value = core::ptr::read_volatile(status as *const u8);
            if value != 0xFF {
                if value == 0 && !write {
                    if let Some(target) = buffer {
                        invalidate(data, length);
                        core::ptr::copy_nonoverlapping(data as *const u8, target.as_mut_ptr(), length);
                    }
                }
                return value == 0;
            }
            spins += 1;
            #[cfg(all(feature = "crosvm", feature = "fog-quiet"))]
            if spins % 1_000_000 == 0 {
                static PN: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
                let n = PN.fetch_add(1, Ordering::Relaxed);
                if n < 8 {
                    fn hx(v: u64) {
                        const HEX: &[u8; 16] = b"0123456789abcdef";
                        let mut text = [0u8; 16];
                        for (i, slot) in text.iter_mut().enumerate() {
                            *slot = HEX[((v >> (60 - i * 4)) & 0xf) as usize];
                        }
                        crate::ns16550::write_bytes(&text);
                    }
                    crate::ns16550::write_str("[p] c=");
                    hx(cntpct());
                    crate::ns16550::write_str(" d=");
                    hx(deadline);
                    crate::ns16550::write_str(" st=");
                    hx(core::ptr::read_volatile(status as *const u8) as u64);
                    crate::ns16550::write_str(" sec=");
                    hx(sector);
                    crate::ns16550::write_str("\r\n");
                }
            }
            // No periodic re-notify: each request is notified exactly once
            // after publishing. Re-writing the doorbell from the poll loop
            // wedged inside the following `dsb sy` when the transport was
            // slow, leaving IRQs disabled with no deadline check.
            if spins > 3_000_000 || cntpct() > deadline {
                if !STALLED.swap(true, Ordering::AcqRel) {
                    console::write_str(
                        "VIRTIO: device stalled; filesystem is read-only until reboot\r\n",
                    );
                }
                return false;
            }
            core::hint::spin_loop();
        }
    }
}

/// Puts the device back into reset so the EL0 driver can re-initialize it.
pub fn reset() {
    unsafe {
        write8(0x14, 0);
        let slot = core::ptr::addr_of_mut!(QUEUE) as *mut Option<Queue>;
        *slot = None;
    }
}

/// Claims the device and installs queue 0.
pub fn init() -> bool {
    // virtio-blk is a QEMU `virt` PCI device reached through the high ECAM
    // window at 0x40_1000_0000. That address is not mapped on a phone or the
    // non-QEMU: probing it takes a synchronous external abort before the first
    // config read can fail. Only the QEMU platform may touch PCI config space;
    // a phone port gets its storage from an eMMC/UFS driver instead.
    if !cfg!(feature = "crosvm") && crate::platform::detect() != crate::platform::Kind::Qemu {
        return false;
    }
    let Some((bus, device, function)) = find_device() else {
        console::write_str("KBLK: no virtio-blk device\r\n");
        return false;
    };
    if !claim_device(bus, device, function) {
        console::write_str("KBLK: BAR4 claim failed\r\n");
        return false;
    }
    let Some(queue) = (unsafe { init_device() }) else {
        console::write_str("KBLK: queue init failed\r\n");
        return false;
    };

    unsafe {
        let slot = core::ptr::addr_of_mut!(QUEUE) as *mut Option<Queue>;
        *slot = Some(queue);
    }
    true
}

/// Boot probe: reads sector 0 and verifies the SFS magic.
pub fn self_test() -> bool {
    if !init() {
        return false;
    }
    let mut sector = [0_u8; 512];
    if !read_sector(0, &mut sector) {
        console::write_str("KBLK: sector 0 read failed\r\n");
        reset();
        return false;
    }
    let magic = u32::from_le_bytes([sector[0], sector[1], sector[2], sector[3]]);
    console::write_str("KBLK: sector 0 magic 0x");
    console::write_hex_u64(u64::from(magic));
    console::write_str("\r\n");
    reset();
    magic == 0x5346_5321
}
