//! Small physical-page allocator for the Limine x86_64 path.
//!
//! It tracks only 4 KiB pages explicitly reported as usable by Limine and
//! removes the kernel heap range before exposing pages. Allocation is
//! contiguous only at one-page granularity; DMA and huge-page consumers need
//! a separate constrained allocator.

use core::cell::UnsafeCell;
use core::hint::spin_loop;
use core::sync::atomic::{AtomicBool, Ordering};

const PAGE_SIZE: u64 = 4096;
const MAX_PHYSICAL_ADDRESS: u64 = 1u64 << 52;
const MAX_REGIONS: usize = 64;
const FREE_CAPACITY: usize = 8192;

#[derive(Clone, Copy)]
struct Region {
    base: u64,
    next: u64,
    end: u64,
}

const EMPTY_REGION: Region = Region {
    base: 0,
    next: 0,
    end: 0,
};

struct State {
    regions: [Region; MAX_REGIONS],
    region_count: usize,
    free: [u64; FREE_CAPACITY],
    free_len: usize,
    total_pages: u64,
}

impl State {
    const fn new() -> Self {
        Self {
            regions: [EMPTY_REGION; MAX_REGIONS],
            region_count: 0,
            free: [0; FREE_CAPACITY],
            free_len: 0,
            total_pages: 0,
        }
    }

    fn add_region(&mut self, start: u64, end: u64) {
        if start >= end || self.region_count == MAX_REGIONS {
            return;
        }
        let start = (start + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        let end = end & !(PAGE_SIZE - 1);
        if start >= end {
            return;
        }
        self.regions[self.region_count] = Region {
            base: start,
            next: start,
            end,
        };
        self.region_count += 1;
        self.total_pages = self.total_pages.saturating_add((end - start) / PAGE_SIZE);
    }
}

struct LockedState {
    ready: AtomicBool,
    locked: AtomicBool,
    state: UnsafeCell<State>,
}

unsafe impl Sync for LockedState {}

impl LockedState {
    const fn new() -> Self {
        Self {
            ready: AtomicBool::new(false),
            locked: AtomicBool::new(false),
            state: UnsafeCell::new(State::new()),
        }
    }

    fn lock(&self) {
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            spin_loop();
        }
    }

    fn unlock(&self) {
        self.locked.store(false, Ordering::Release);
    }
}

static STATE: LockedState = LockedState::new();

/// Build the allocator from Limine's usable entries, excluding the existing
/// heap. Low memory is left out because it contains legacy and firmware
/// structures even when parts of it are reported as usable.
pub unsafe fn initialize_from_limine(
    heap_base: u64,
    heap_len: usize,
) -> Result<(usize, u64), &'static str> {
    if STATE.ready.load(Ordering::Acquire) {
        return Err("physical allocator already initialized");
    }
    let response_ptr =
        core::ptr::read_volatile(core::ptr::addr_of!(crate::limine::MEMMAP_REQUEST.response));
    if response_ptr == 0 {
        return Err("memory map response missing");
    }
    let response = &*(response_ptr as *const crate::limine::MemmapResponse);
    if response.entries == 0 || response.entry_count == 0 {
        return Err("memory map is empty");
    }

    let heap_end = heap_base
        .checked_add(heap_len as u64)
        .ok_or("heap range overflow")?;
    let state = &mut *STATE.state.get();
    let entries = response.entries as *const usize;
    for index in 0..response.entry_count as usize {
        let entry_ptr = core::ptr::read_volatile(entries.add(index));
        if entry_ptr == 0 {
            continue;
        }
        let entry = &*(entry_ptr as *const crate::limine::MemmapEntry);
        if entry.kind != 0 {
            continue;
        }
        let Some(end) = entry.base.checked_add(entry.length) else {
            continue;
        };
        let end = end.min(MAX_PHYSICAL_ADDRESS);
        let start = entry.base.max(0x0100_0000);
        if end <= start {
            continue;
        }
        if end <= heap_base || start >= heap_end {
            state.add_region(start, end);
        } else {
            state.add_region(start, heap_base.min(end));
            state.add_region(heap_end.max(start), end);
        }
    }
    if state.region_count == 0 || state.total_pages == 0 {
        return Err("no usable 4 KiB pages after exclusions");
    }
    STATE.ready.store(true, Ordering::Release);
    Ok((state.region_count, state.total_pages))
}

pub fn allocate_page() -> Option<u64> {
    if !STATE.ready.load(Ordering::Acquire) {
        return None;
    }
    STATE.lock();
    let state = unsafe { &mut *STATE.state.get() };
    let page = if state.free_len != 0 {
        state.free_len -= 1;
        Some(state.free[state.free_len])
    } else {
        let mut found = None;
        for region in &mut state.regions[..state.region_count] {
            if region.next < region.end {
                found = Some(region.next);
                region.next += PAGE_SIZE;
                break;
            }
        }
        found
    };
    STATE.unlock();
    page
}

/// Return a page previously allocated by this module. Duplicate frees and
/// addresses outside tracked ranges are rejected.
pub fn free_page(page: u64) -> bool {
    if page & (PAGE_SIZE - 1) != 0 || !STATE.ready.load(Ordering::Acquire) {
        return false;
    }
    STATE.lock();
    let state = unsafe { &mut *STATE.state.get() };
    let owned = state.regions[..state.region_count]
        .iter()
        .any(|region| page >= region.base && page < region.next);
    let duplicate = state.free[..state.free_len].contains(&page);
    let result = owned && !duplicate && state.free_len < FREE_CAPACITY;
    if result {
        state.free[state.free_len] = page;
        state.free_len += 1;
    }
    STATE.unlock();
    result
}

pub fn stats() -> Option<(usize, u64, usize)> {
    if !STATE.ready.load(Ordering::Acquire) {
        return None;
    }
    STATE.lock();
    let state = unsafe { &*STATE.state.get() };
    let mut unallocated = 0u64;
    for region in &state.regions[..state.region_count] {
        unallocated = unallocated.saturating_add((region.end - region.next) / PAGE_SIZE);
    }
    let free_pages = unallocated.saturating_add(state.free_len as u64);
    let result = (state.region_count, free_pages, state.free_len);
    STATE.unlock();
    Some(result)
}
