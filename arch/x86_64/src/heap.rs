//! Bounded physical-RAM heap for the Limine x86_64 boot path.
//!
//! The allocator only takes memory that Limine marks usable.  It is initialized
//! once, before entering any ELF image, and is intentionally unavailable on the
//! legacy Multiboot path until that path has a memory map of its own.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::hint::spin_loop;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, Ordering};
use linked_list_allocator::Heap;

const HEAP_BYTES: usize = 32 * 1024 * 1024;

pub struct KernelHeap {
    ready: AtomicBool,
    locked: AtomicBool,
    heap: UnsafeCell<Heap>,
}

unsafe impl Sync for KernelHeap {}

impl KernelHeap {
    pub const fn empty() -> Self {
        Self {
            ready: AtomicBool::new(false),
            locked: AtomicBool::new(false),
            heap: UnsafeCell::new(Heap::empty()),
        }
    }

    fn acquire(&self) {
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            spin_loop();
        }
    }

    fn release(&self) {
        self.locked.store(false, Ordering::Release);
    }

    /// Install a range already proven usable by the boot protocol.
    ///
    /// # Safety
    /// `base..base+len` must be writable, mapped, unused RAM and remain valid
    /// for the lifetime of the kernel.
    pub unsafe fn initialize(&self, base: *mut u8, len: usize) -> Result<(), ()> {
        if self.ready.load(Ordering::Acquire) || len < 4096 {
            return Err(());
        }
        self.acquire();
        if self.ready.load(Ordering::Relaxed) {
            self.release();
            return Err(());
        }
        (*self.heap.get()).init(base, len);
        self.ready.store(true, Ordering::Release);
        self.release();
        Ok(())
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub fn free_bytes(&self) -> Option<usize> {
        if !self.is_ready() {
            return None;
        }
        self.acquire();
        let free = unsafe { (*self.heap.get()).free() };
        self.release();
        Some(free)
    }
}

unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !self.is_ready() {
            return null_mut();
        }
        self.acquire();
        let result = (*self.heap.get())
            .allocate_first_fit(layout)
            .map(|block| block.as_ptr())
            .unwrap_or(null_mut());
        self.release();
        result
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if ptr.is_null() || !self.is_ready() {
            return;
        }
        self.acquire();
        (*self.heap.get()).deallocate(core::ptr::NonNull::new_unchecked(ptr), layout);
        self.release();
    }
}

#[global_allocator]
pub static GLOBAL: KernelHeap = KernelHeap::empty();

/// Select the first 32 MiB of the largest Limine usable range.  Limine has
/// already excluded the loaded kernel, modules, firmware tables, and reserved
/// regions from entries whose kind is zero.
pub unsafe fn initialize_from_limine() -> Result<(u64, usize), &'static str> {
    let response_ptr =
        core::ptr::read_volatile(core::ptr::addr_of!(crate::limine::MEMMAP_REQUEST.response));
    if response_ptr == 0 {
        return Err("memory map response missing");
    }
    let response = &*(response_ptr as *const crate::limine::MemmapResponse);
    if response.entries == 0 || response.entry_count == 0 {
        return Err("memory map is empty");
    }

    let entries = response.entries as *const usize;
    let mut selected_base = 0u64;
    let mut selected_len = 0u64;
    for i in 0..response.entry_count as usize {
        let entry_ptr = core::ptr::read_volatile(entries.add(i));
        if entry_ptr == 0 {
            continue;
        }
        let entry = &*(entry_ptr as *const crate::limine::MemmapEntry);
        if entry.kind == 0 && entry.base >= 0x0100_0000 && entry.length > selected_len {
            selected_base = entry.base;
            selected_len = entry.length;
        }
    }
    if selected_len < HEAP_BYTES as u64 {
        return Err("no usable range can hold the x86 heap");
    }
    let hhdm = crate::limine_hhdm().ok_or("HHDM response missing")?;
    let virtual_base = hhdm
        .checked_add(selected_base)
        .ok_or("heap HHDM address overflow")?;
    let len = HEAP_BYTES.min((selected_len & !0xfff) as usize);
    GLOBAL
        .initialize(virtual_base as *mut u8, len)
        .map_err(|_| "heap was already initialized or is too small")?;
    Ok((selected_base, len))
}
