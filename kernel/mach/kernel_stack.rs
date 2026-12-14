//! Guarded kernel stacks.
//!
//! Task kernel stacks used to be plain 4-page frame-allocator runs mapped by
//! the kernel's 2 MiB TTBR1 blocks. A downward overflow silently overwrote
//! whichever frame happened to be below the stack. This module reserves one
//! 2 MiB-aligned block, splits its TTBR1 descriptor into 4 KiB pages, and
//! hands out slots laid out as:
//!
//! ```text
//! [ guard ][ stack page 0 ][ stack page 1 ][ stack page 2 ][ stack page 3 ]
//!   4 KiB        4 KiB            4 KiB            4 KiB            4 KiB
//! ```
//!
//! The guard page is never mapped. Stack pages are mapped only while the slot
//! is allocated; freeing a stack unmaps its pages, so even a stale kernel
//! stack pointer faults instead of touching a recycled frame.
//!
//! The arena blocks are permanent after init: their physical pages are not
//! returned to the frame allocator. That is deliberate — the block
//! descriptor is replaced once and remains a page table for the lifetime of
//! the kernel.

use core::sync::atomic::{AtomicBool, Ordering};

use crate::frame_allocator;
use crate::memory::PAGE_SIZE;
use crate::mmu;
use crate::smp::SpinLock;

/// Four stack pages keep the existing 16 KiB task stack size.
pub const STACK_PAGES: usize = 4;
/// One unmapped page below each stack.
const GUARD_PAGES: usize = 1;
const SLOT_PAGES: usize = STACK_PAGES + GUARD_PAGES;
/// One 2 MiB block that `install_kernel_stack_arena` can split into 4 KiB
/// pages; 102 guarded slots fit with two pages left over.
const BLOCK_PAGES: usize = 512;
const SLOTS_PER_BLOCK: usize = BLOCK_PAGES / SLOT_PAGES;
/// Android's system_server alone runs well over a hundred threads, and app
/// processes add more. One 2 MiB block (102 slots) ran out during
/// `startOtherServices` and `pthread_create` started returning `EAGAIN`;
/// reserve up to four blocks (8 MiB) and grow on demand.
const MAX_BLOCKS: usize = 4;
const SLOT_LIMIT: usize = SLOTS_PER_BLOCK * MAX_BLOCKS;
const USED_WORDS: usize = (SLOT_LIMIT + 63) / 64;

struct Arena {
    bases: [usize; MAX_BLOCKS],
    tables: [usize; MAX_BLOCKS],
    block_count: usize,
    used: [u64; USED_WORDS],
    initialized: bool,
}

static ARENA: SpinLock<Arena> = SpinLock::new(Arena {
    bases: [0; MAX_BLOCKS],
    tables: [0; MAX_BLOCKS],
    block_count: 0,
    used: [0; USED_WORDS],
    initialized: false,
});

/// Serializes the whole init, not just the final publish. Two parallel boot
/// paths must not both allocate and split a 2 MiB block: the loser would
/// leave an extra L2 block pointing at an empty table.
static INIT_CLAIMED: AtomicBool = AtomicBool::new(false);

/// Reserves and splits the first kernel stack arena block. Runs once, after
/// the frame allocator is usable. Returns false when no 2 MiB-aligned run
/// exists or the TTBR1 block cannot be split; the caller must then fail the
/// boot closed.
pub fn init() -> bool {
    // Claim init atomically before any allocation or TTBR1 mutation. The
    // ARENA flag alone is only published at the end, so two parallel calls
    // could otherwise both get past a pre-check and split two blocks.
    if INIT_CLAIMED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    if ARENA.lock().initialized {
        return false;
    }

    let Some((base, generation)) =
        frame_allocator::alloc_contiguous_pages_aligned_tagged(BLOCK_PAGES, BLOCK_PAGES)
    else {
        return false;
    };

    let Some(table) = mmu::install_kernel_stack_arena(base) else {
        frame_allocator::free_contiguous_pages_tagged(base, BLOCK_PAGES, generation);
        return false;
    };

    let mut arena = ARENA.lock();
    if arena.initialized {
        // Only reachable if two boot paths raced. The block is already
        // split; leaking this run is safer than freeing pages that the new
        // page table no longer maps.
        return false;
    }
    arena.bases[0] = base;
    arena.tables[0] = table;
    arena.block_count = 1;
    arena.used = [0; USED_WORDS];
    arena.initialized = true;
    true
}

/// Adds one more 2 MiB arena block. Only called with the arena lock held.
fn grow(arena: &mut Arena) -> bool {
    if arena.block_count >= MAX_BLOCKS {
        return false;
    }
    let Some((base, generation)) =
        frame_allocator::alloc_contiguous_pages_aligned_tagged(BLOCK_PAGES, BLOCK_PAGES)
    else {
        return false;
    };
    let Some(table) = mmu::install_kernel_stack_arena(base) else {
        frame_allocator::free_contiguous_pages_tagged(base, BLOCK_PAGES, generation);
        return false;
    };
    arena.bases[arena.block_count] = base;
    arena.tables[arena.block_count] = table;
    arena.block_count += 1;
    true
}

/// Allocates one guarded stack and returns the physical base of its four
/// usable pages. The guard page below that base stays unmapped.
pub fn alloc() -> Option<usize> {
    let mut arena = ARENA.lock();
    if !arena.initialized {
        return None;
    }
    let mut slot = 0;
    loop {
        if slot >= SLOT_LIMIT {
            return None;
        }
        if arena.used[slot / 64] & (1_u64 << (slot % 64)) == 0 {
            break;
        }
        slot += 1;
    }
    while arena.block_count * SLOTS_PER_BLOCK <= slot {
        if !grow(&mut arena) {
            return None;
        }
    }
    let block = slot / SLOTS_PER_BLOCK;
    let local = slot % SLOTS_PER_BLOCK;
    let stack = arena.bases[block] + local * SLOT_PAGES * PAGE_SIZE + GUARD_PAGES * PAGE_SIZE;
    let first_index = local * SLOT_PAGES + GUARD_PAGES;
    if !mmu::set_kernel_stack_pages(
        arena.tables[block],
        first_index,
        stack,
        STACK_PAGES,
        true,
    ) {
        return None;
    }
    arena.used[slot / 64] |= 1_u64 << (slot % 64);
    Some(stack)
}

/// Releases a stack previously returned by [`alloc`]. The pages are unmapped
/// before the slot becomes reusable, so a stale stack pointer cannot read or
/// write a frame that later belongs to another task.
pub fn free(stack: usize) -> bool {
    let mut arena = ARENA.lock();
    if !arena.initialized {
        return false;
    }
    let Some(block) = (0..arena.block_count).find(|&index| {
        stack >= arena.bases[index] && stack < arena.bases[index] + BLOCK_PAGES * PAGE_SIZE
    }) else {
        return false;
    };
    let offset = stack - arena.bases[block];
    if offset % (SLOT_PAGES * PAGE_SIZE) != GUARD_PAGES * PAGE_SIZE {
        return false;
    }
    let local = offset / (SLOT_PAGES * PAGE_SIZE);
    if local >= SLOTS_PER_BLOCK {
        return false;
    }
    let slot = block * SLOTS_PER_BLOCK + local;
    let word = slot / 64;
    let bit = slot % 64;
    if arena.used[word] & (1_u64 << bit) == 0 {
        return false;
    }
    let first_index = local * SLOT_PAGES + GUARD_PAGES;
    if !mmu::set_kernel_stack_pages(
        arena.tables[block],
        first_index,
        stack,
        STACK_PAGES,
        false,
    ) {
        return false;
    }
    arena.used[word] &= !(1_u64 << bit);
    true
}

/// Boot-time proof that a slot maps its four pages, leaves the guard entry
/// invalid, and unmaps the pages again on free.
pub fn run_self_test() -> bool {
    let Some(stack) = alloc() else {
        return false;
    };
    let (table, local) = {
        let arena = ARENA.lock();
        if !arena.initialized {
            return false;
        }
        let Some(block) = (0..arena.block_count).find(|&index| {
            stack >= arena.bases[index] && stack < arena.bases[index] + BLOCK_PAGES * PAGE_SIZE
        }) else {
            return false;
        };
        let local = (stack - arena.bases[block]) / (SLOT_PAGES * PAGE_SIZE);
        (arena.tables[block], local)
    };

    let guard_index = local * SLOT_PAGES;
    let guard_unmapped = !mmu::kernel_page_is_mapped(table, guard_index);
    let stack_mapped = (0..STACK_PAGES)
        .all(|index| mmu::kernel_page_is_mapped(table, guard_index + GUARD_PAGES + index));
    let freed = free(stack);
    let unmapped_after = (0..STACK_PAGES)
        .all(|index| !mmu::kernel_page_is_mapped(table, guard_index + GUARD_PAGES + index));
    guard_unmapped && stack_mapped && freed && unmapped_after
}

pub fn capacity() -> usize {
    let arena = ARENA.lock();
    if arena.initialized {
        SLOT_LIMIT
    } else {
        0
    }
}

pub fn free_slots() -> usize {
    let arena = ARENA.lock();
    if !arena.initialized {
        return 0;
    }
    let used: usize = arena.used.iter().map(|word| word.count_ones() as usize).sum();
    SLOT_LIMIT - used
}

// Keep the slot arithmetic explicit and checked at compile time.
const _: () = assert!(SLOTS_PER_BLOCK * SLOT_PAGES <= BLOCK_PAGES);
const _: () = assert!(SLOT_LIMIT <= USED_WORDS * 64);
