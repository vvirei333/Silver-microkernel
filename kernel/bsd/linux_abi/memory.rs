use super::*;

struct FutexWaiter {
    address: u64,
    tgid: u64,
    task: u64,
    woken: bool,
}

static FUTEX_WAITERS: Mutex<Vec<FutexWaiter>> = Mutex::new(Vec::new());

// Linux AArch64 syscall numbers (asm-generic/unistd.h).

pub(super) fn linux_brk(requested: u64) -> u64 {
    let current = scheduler::change_program_break(0).unwrap_or(0) as u64;
    let result = if requested == 0 {
        current
    } else {
        scheduler::change_program_break(requested as usize)
            .map(|address| address as u64)
            .unwrap_or(current)
    };
    result
}

/// `futex(2)`: without thread support a contended wait cannot be woken by
/// another task in the same address space. `FUTEX_WAIT` therefore validates
/// the value, sleeps for the requested timeout (or 10 ms when none is given)
/// and reports `-ETIMEDOUT`; `FUTEX_WAKE` reports zero waiters. This keeps
/// single-threaded libc paths working without pretending threads exist.
pub(super) fn linux_futex(address: u64, operation: u64, value: u64, timeout: u64) -> u64 {
    const FUTEX_WAIT: u64 = 0;
    const FUTEX_WAKE: u64 = 1;
    const FUTEX_REQUEUE: u64 = 3;
    const FUTEX_CMP_REQUEUE: u64 = 4;
    const FUTEX_WAKE_OP: u64 = 5;
    const FUTEX_WAIT_BITSET: u64 = 9;
    const FUTEX_WAKE_BITSET: u64 = 10;
    const ETIMEDOUT: u64 = 110;
    let task = scheduler::current_task_id();
    let tgid = scheduler::current_tgid();
    match operation & 0x7f {
        FUTEX_WAIT | FUTEX_WAIT_BITSET => {
            let mut raw = [0_u8; 4];
            if user_memory::copy_from_user(address, &mut raw).is_err() {
                return errno(EFAULT);
            }
            if u32::from_le_bytes(raw) != value as u32 {
                return errno(EAGAIN);
            }
            let is_bitset = operation & 0x7f == FUTEX_WAIT_BITSET;
            let deadline = if timeout == 0 {
                None
            } else {
                let mut bytes = [0_u8; 16];
                if user_memory::copy_from_user(timeout, &mut bytes).is_err() {
                    return errno(EFAULT);
                }
                let seconds = i64::from_le_bytes(bytes[..8].try_into().unwrap());
                let nanoseconds = i64::from_le_bytes(bytes[8..].try_into().unwrap());
                if seconds < 0 {
                    None
                } else {
                    let millis = (seconds as u64).saturating_mul(1000)
                        + nanoseconds.max(0) as u64 / 1_000_000;
                    let absolute = timer::milliseconds_to_ticks(millis);
                    if is_bitset {
                        // FUTEX_WAIT_BITSET takes an absolute CLOCK_MONOTONIC
                        // deadline (bionic's pthread_cond_timedwait uses it).
                        Some(absolute)
                    } else {
                        Some(timer::ticks().saturating_add(timer::milliseconds_to_ticks(millis)))
                    }
                }
            };
            FUTEX_WAITERS.lock().push(FutexWaiter {
                address,
                tgid,
                task,
                woken: false,
            });
            loop {
                {
                    let mut waiters = FUTEX_WAITERS.lock();
                    let Some(entry) = waiters
                        .iter()
                        .find(|entry| entry.task == task && entry.address == address)
                    else {
                        return 0;
                    };
                    if entry.woken {
                        waiters.retain(|entry| entry.task != task || entry.address != address);
                        return 0;
                    }
                }
                let mut current = [0_u8; 4];
                if user_memory::copy_from_user(address, &mut current).is_err() {
                    futex_cleanup(task);
                    return errno(EFAULT);
                }
                if u32::from_le_bytes(current) != value as u32 {
                    futex_cleanup(task);
                    return 0;
                }
                if let Some(deadline) = deadline {
                    if timer::ticks() >= deadline {
                        futex_cleanup(task);
                        return errno(ETIMEDOUT);
                    }
                }
                // Futex waits are interruptible by unblocked signals, just
                // like Linux. libunwindstack's self-unwind sends a signal to
                // the thread while it is blocked in a condition-variable
                // futex wait; without EINTR the handler never runs.
                let deliverable = crate::linux_signal::pending(task)
                    & !crate::linux_signal::blocked(task);
                if deliverable != 0 {
                    futex_cleanup(task);
                    return errno(EINTR);
                }
                scheduler::sleep(1);
            }
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => futex_wake_address(address, tgid, value as usize) as u64,
        // No second wait queue: treat requeue as a wake of up to
        // nr_wake + nr_requeue waiters on the source address. ART's
        // ConditionVariable::Broadcast uses FUTEX_REQUEUE_PRIVATE with
        // nr_wake=0 and nr_requeue=INT_MAX; ignoring nr_requeue left all
        // condition-variable waiters asleep forever.
        FUTEX_REQUEUE | FUTEX_CMP_REQUEUE => {
            let nr_wake = value as usize;
            let nr_requeue = timeout as usize;
            futex_wake_address(address, tgid, nr_wake.saturating_add(nr_requeue)) as u64
        }
        FUTEX_WAKE_OP => 0,
        _ => errno(ENOSYS),
    }
}

/// Wakes up to `count` waiters on `(address, tgid)`. Returns how many were
/// marked; `wake_for_signal` also interrupts their polling sleep.
pub fn futex_wake_address(address: u64, tgid: u64, count: usize) -> usize {
    let mut wake = Vec::new();
    {
        let mut waiters = FUTEX_WAITERS.lock();
        for entry in waiters.iter_mut() {
            if wake.len() >= count {
                break;
            }
            if entry.address == address && entry.tgid == tgid && !entry.woken {
                entry.woken = true;
                wake.push(entry.task);
            }
        }
    }
    for task in &wake {
        scheduler::wake_for_signal(*task);
    }
    wake.len()
}

pub fn futex_cleanup(task: u64) {
    FUTEX_WAITERS.lock().retain(|entry| entry.task != task);
}


/// Same untagging rule as `user_memory`: bionic/scudo may keep a heap tag in
/// the top byte, which hardware ignores under TBI0 but software walks do not.
fn robust_user_address(address: u64) -> u64 {
    let stripped = address & 0x00ff_ffff_ffff_ffff;
    if stripped < (1_u64 << 48) {
        stripped
    } else {
        address
    }
}

fn robust_read_u32(address: u64) -> Option<u32> {
    let address = robust_user_address(address);
    if !crate::mmu::valid_user_slice(address, 4) {
        return None;
    }
    let mut raw = [0_u8; 4];
    user_memory::copy_from_user(address, &mut raw).ok()?;
    Some(u32::from_le_bytes(raw))
}

fn robust_write_u32(address: u64, value: u32) -> bool {
    let address = robust_user_address(address);
    if !crate::mmu::valid_user_slice_mut(address, 4) {
        return false;
    }
    user_memory::copy_to_user(&value.to_le_bytes(), address).is_ok()
}

fn robust_read_u64(address: u64) -> Option<u64> {
    let address = robust_user_address(address);
    if !crate::mmu::valid_user_slice(address, 8) {
        return None;
    }
    let mut raw = [0_u8; 8];
    user_memory::copy_from_user(address, &mut raw).ok()?;
    Some(u64::from_le_bytes(raw))
}

fn robust_write_u64(address: u64, value: u64) -> bool {
    let address = robust_user_address(address);
    if !crate::mmu::valid_user_slice_mut(address, 8) {
        return false;
    }
    user_memory::copy_to_user(&value.to_le_bytes(), address).is_ok()
}

/// `set_robust_list(2)`: Linux validates the struct size and stores the head
/// pointer; user memory is not dereferenced until the thread exits.
pub(super) fn linux_set_robust_list(head: u64, len: u64) -> u64 {
    if len != silver_microkernel::robust::ROBUST_LIST_HEAD_LEN {
        return errno(EINVAL);
    }
    scheduler::set_current_robust_list(if head == 0 { None } else { Some(head) });
    0
}

/// `get_robust_list(2)`: returns one thread's head pointer and struct size.
pub(super) fn linux_get_robust_list(pid: u64, head_ptr: u64, len_ptr: u64) -> u64 {
    let pid = pid as u32 as i32;
    if pid < 0 {
        return errno(ESRCH);
    }
    let lookup = pid as u64;
    let Some(head) = scheduler::task_robust_list(lookup) else {
        return errno(ESRCH);
    };
    if !robust_write_u64(len_ptr, silver_microkernel::robust::ROBUST_LIST_HEAD_LEN) {
        return errno(EFAULT);
    }
    if !robust_write_u64(head_ptr, head.unwrap_or(0)) {
        return errno(EFAULT);
    }
    0
}

/// Marks one dying thread's owned robust futex as owner-dead and wakes a
/// waiter. Linux's `handle_futex_death`: only a word whose TID field still
/// names this thread is touched; `FUTEX_WAITERS` is preserved while the TID
/// is replaced by `FUTEX_OWNER_DIED`.
fn handle_futex_death(address: u64, tid: u64, tgid: u64) {
    let address = robust_user_address(address);
    let Some(value) = robust_read_u32(address) else {
        return;
    };
    let Some(new_value) = silver_microkernel::robust::death_replacement(value, tid as u32) else {
        return;
    };
    if !robust_write_u32(address, new_value) {
        return;
    }
    futex_wake_address(address, tgid, 1);
}

/// Walks a thread's robust futex list from user memory in the *currently
/// active* address space. A malformed, looping or unmapped list simply stops
/// the walk: it can never fault the kernel. Normal self-exit calls this in
/// the dying task's own space; the reaper switches to the killed task's
/// TTBR0 before calling it.
pub fn robust_list_exit(head: u64, tid: u64, tgid: u64) {
    let head = robust_user_address(head);
    let Some(next) = robust_read_u64(head) else {
        return;
    };
    let Some(offset) = robust_read_u64(head + 8).map(|raw| raw as i64) else {
        return;
    };
    let pending = robust_read_u64(head + 16).unwrap_or(0);
    let offset_bits = offset as u64;
    let mut entry = next;
    let mut visited = 0usize;
    while entry != head && entry != 0 && visited < 2048 {
        visited += 1;
        // Read `next` before touching the futex: the mutex word and the list
        // node share the user object, and a concurrent unlock may clear it.
        let Some(entry_next) = robust_read_u64(entry) else {
            break;
        };
        handle_futex_death(entry.wrapping_add(offset_bits), tid, tgid);
        if entry_next == entry {
            break;
        }
        entry = entry_next;
    }
    if pending != 0 {
        handle_futex_death(pending.wrapping_add(offset_bits), tid, tgid);
    }
}

pub(super) fn linux_mmap(
    address: u64,
    length: u64,
    prot: u64,
    flags: u64,
    fd: u64,
    offset: u64,
) -> u64 {
    const MAP_SHARED: u64 = 0x01;
    const MAP_PRIVATE: u64 = 0x02;
    const MAP_FIXED: u64 = 0x10;
    const MAP_ANONYMOUS: u64 = 0x20;
    const MAP_FIXED_NOREPLACE: u64 = 0x10_0000;
    const PROT_WRITE: u64 = 0x2;
    const PAGE_SIZE: u64 = crate::memory::PAGE_SIZE as u64;

    if length == 0 {
        return errno(EINVAL);
    }
    // Read permission is implied by every mapping we create; reject unknown
    // protection bits rather than silently ignoring them.
    if prot & !0x7 != 0 {
        return errno(EINVAL);
    }
    if flags & (MAP_PRIVATE | MAP_SHARED) == 0 {
        return errno(EINVAL);
    }
    let fixed_bits = MAP_FIXED | MAP_FIXED_NOREPLACE;
    let mut fixed = if flags & fixed_bits != 0 {
        if address == 0 || address % PAGE_SIZE != 0 {
            return errno(EINVAL);
        }
        if flags & MAP_FIXED_NOREPLACE != 0
            && !scheduler::mmap_range_is_free(address as usize, length as usize)
        {
            return errno(EEXIST);
        }
        Some(address as usize)
    } else {
        // A hint without MAP_FIXED is advisory, but Linux honours it when the
        // range is free. ART maps the boot image at its recorded address with
        // such a hint and treats a different placement as a failure.
        let span = length.div_ceil(PAGE_SIZE) * PAGE_SIZE;
        if address != 0
            && address % PAGE_SIZE == 0
            && address as usize >= crate::mmu::USER_MAP_VA_MIN
            && address.checked_add(span).is_some()
            && scheduler::mmap_range_is_free(address as usize, span as usize)
        {
            Some(address as usize)
        } else {
            None
        }
    };

    if flags & MAP_ANONYMOUS != 0 {
        // Anonymous memory is lazily backed, like Linux: the virtual range is
        // reserved now and each page is committed when it is first touched.
        // Eager backing charged the whole span up front, so a single 8 MiB
        // `pthread_create` stack cost 2048 frames of the per-task budget even
        // though only a handful of its pages are ever used; a GTK-sized
        // process (most of its budget already spent on library mappings) then
        // failed the charge and thread creation returned EAGAIN. A pure
        // `PROT_NONE` reservation was already handled this way (glibc's
        // 128 MiB `new_heap` probe, ld.so's library spans). `MAP_SHARED`
        // anonymous pages live in one object, so a child sees the parent's
        // stores instead of taking them COW.
        let shared = flags & MAP_SHARED != 0;
        let placed = match (fixed, shared) {
            (Some(address), true) => {
                scheduler::mmap_anonymous_at_lazy_shared(length as usize, prot, address)
            }
            (Some(address), false) => {
                scheduler::mmap_anonymous_at_lazy(length as usize, prot, address)
            }
            (None, true) => scheduler::mmap_anonymous_lazy_shared(length as usize, prot),
            (None, false) => scheduler::mmap_anonymous_lazy(length as usize, prot),
        };
        scheduler::mmap_ring_record(0, placed.unwrap_or(0), length as usize, prot | flags);
        return placed.map(|placed| placed as u64).unwrap_or(errno(ENOMEM));
    }

    // File-backed mapping needs a descriptor that still grants mmap.
    if let Err(code) = linux_fd::require_right(scheduler::current_task_id(), fd, linux_fd::FD_MMAP)
    {
        return errno(code);
    }
    // File-backed mapping. Linux requires a page-aligned file offset.
    if offset % PAGE_SIZE != 0 {
        return errno(EINVAL);
    }
    // A `MAP_SHARED` memfd is a true shared window: every process that maps
    // the same file (passed over SCM_RIGHTS) sees the same frames. This is
    // what Wayland's `wl_shm` buffers use. An SFS file instead goes through
    // the path-keyed page cache below: shared stores update the cached page
    // and are written back by `msync`, `munmap` or teardown.
    if flags & MAP_SHARED != 0 && linux_fd::is_prime(scheduler::current_task_id(), fd) {
        let task = scheduler::current_task_id();
        let Some((pa, size)) = linux_fd::prime_info(task, fd) else {
            return errno(EINVAL);
        };
        if length as usize > size {
            return errno(EINVAL);
        }
        return crate::drm::map_prime(pa + offset as usize, length as usize)
            .map(|placed| placed as u64)
            .unwrap_or(errno(EINVAL));
    }
    if flags & MAP_SHARED != 0 && linux_fd::is_drm(scheduler::current_task_id(), fd) {
        // DRM dumb buffers: the offset is the buffer's guest-physical address,
        // handed out by DRM_IOCTL_MODE_MAP_DUMB.
        if offset == 0 {
            return errno(EINVAL);
        }
        return crate::drm::map_dumb(length as usize, offset as usize)
            .map(|placed| placed as u64)
            .unwrap_or(errno(EINVAL));
    }
    if flags & MAP_SHARED != 0 && linux_fd::is_gpufb(scheduler::current_task_id(), fd) {
        // The virtio-gpu scanout. The kernel owns the contiguous frames; the
        // mapping is Non-Cacheable so the device sees the compositor's writes.
        if offset != 0 {
            return errno(EINVAL);
        }
        return scheduler::map_gpufb(length as usize)
            .map(|placed| placed as u64)
            .unwrap_or(errno(ENOMEM));
    }
    if flags & MAP_SHARED != 0 && linux_fd::is_ivshmem(scheduler::current_task_id(), fd) {
        // Host-shared display surface. The kernel owns the BAR placement and
        // maps it Non-Cacheable; only offset 0 of the window is meaningful.
        if offset != 0 || length as usize > crate::ivshmem::BAR_SIZE {
            return errno(EINVAL);
        }
        return scheduler::map_ivshmem(length as usize)
            .map(|placed| placed as u64)
            .unwrap_or(errno(ENOMEM));
    }
    if flags & MAP_SHARED != 0 {
        let task = scheduler::current_task_id();
        if let Ok((physical, owner)) =
            linux_fd::memfd_shared(task, fd, offset as usize, length as usize)
        {
            let placed = scheduler::mmap_shared_file(length as usize, prot, fixed, physical, owner);
            return placed.map(|placed| placed as u64).unwrap_or(errno(ENOMEM));
        }
        if prot & PROT_WRITE != 0 {
            if let Err(code) =
                linux_fd::require_right(scheduler::current_task_id(), fd, linux_fd::FD_WRITE)
            {
                return errno(code);
            }
        }
    }
    // MAP_PRIVATE: copy the file range into fresh frames, one page at a time.
    // A library segment is routinely larger than the whole-file read cap
    // (`MAX_FILE_BYTES`, 8 MiB — libgtk-3 is ~8.5 MiB), and the contiguous
    // allocator cannot find a 2000-page run after a few hundred mappings.
    // Mesa's `libgallium` pulls in `libLLVM`, which is 171 MiB; the loader
    // maps each PT_LOAD segment with one mmap. The mapping is still paged
    // (one frame per file page), so the cap only bounds a single request.
    const MAX_FILE_MMAP_BYTES: usize = 256 * 1024 * 1024;
    if length as usize > MAX_FILE_MMAP_BYTES {
        return errno(ENOMEM);
    }
    let task = scheduler::current_task_id();
    // A file from the (immutable) filesystem is mapped lazily: the loader maps
    // whole PT_LOAD segments, and an eager copy of libLLVM alone cost 7.7 s of
    // block-device reads for pages the program never executes. memfd and other
    // synthetic descriptors keep the eager path below.
    if let Some(path) = linux_fd::vfs_path(task, fd) {
        let shared = flags & MAP_SHARED != 0;
        let may_write = shared && linux_fd::require_right(task, fd, linux_fd::FD_WRITE).is_ok();
        let placed = scheduler::mmap_file_lazy(
            length as usize,
            prot,
            fixed,
            path,
            offset as usize,
            shared,
            may_write,
        );
        scheduler::mmap_ring_record(1, placed.unwrap_or(0), length as usize, prot | flags);
        return placed.map(|placed| placed as u64).unwrap_or(errno(ENOMEM));
    }
    if flags & MAP_SHARED != 0 && prot & PROT_WRITE != 0 {
        // A writable shared window needs frames owned by the file; only
        // memfd, DRM and SFS files have that. A read-only shared mapping of
        // a synthetic descriptor still falls back to the paged snapshot path.
        return errno(EINVAL);
    }
    let placed = scheduler::mmap_file_paged(length as usize, prot, fixed, |page_offset, buffer| {
        // The buffer arrives zeroed; a short read leaves the rest as the
        // zero-fill Linux expects past EOF.
        linux_fd::pread(task, fd, offset + page_offset as u64, buffer).is_ok()
    });
    placed.map(|placed| placed as u64).unwrap_or(errno(ENOMEM))
}

pub(super) fn linux_mprotect(address: u64, length: u64, prot: u64) -> u64 {
    const PAGE_SIZE: u64 = crate::memory::PAGE_SIZE as u64;
    if address % PAGE_SIZE != 0 || prot & !0x7 != 0 {
        return errno(EINVAL);
    }
    if length == 0 {
        return 0;
    }
    if scheduler::mprotect(address as usize, length as usize, prot) {
        0
    } else {
        crate::console::write_str("LINUX: mprotect failed addr=0x");
        crate::console::write_hex_u64(address);
        crate::console::write_str(" len=0x");
        crate::console::write_hex_u64(length);
        crate::console::write_str(" prot=0x");
        crate::console::write_hex_u64(prot);
        crate::console::write_str("\r\n");
        errno(ENOMEM)
    }
}

/// `madvise(2)`: only the reclaim hints have semantics here. ART releases
/// region-space chunks with `MADV_DONTNEED`/`MADV_FREE`; keeping the frames
/// charged made a boot-time heap grow without bound.
pub(super) fn linux_madvise(address: u64, length: u64, advice: u64) -> u64 {
    const MADV_DONTNEED: u64 = 4;
    const MADV_FREE: u64 = 8;
    if advice != MADV_DONTNEED && advice != MADV_FREE {
        return 0;
    }
    if address == 0
        || address % crate::memory::PAGE_SIZE as u64 != 0
        || length > 64 * 1024 * 1024 * 1024
    {
        return errno(EINVAL);
    }
    if length == 0 {
        return 0;
    }
    if scheduler::discard(address as usize, length as usize) {
        0
    } else {
        errno(EINVAL)
    }
}

pub(super) fn linux_msync(address: u64, length: u64, flags: u64) -> u64 {
    const PAGE_SIZE: u64 = crate::memory::PAGE_SIZE as u64;
    const MS_ASYNC: u64 = 1;
    const MS_INVALIDATE: u64 = 2;
    const MS_SYNC: u64 = 4;
    if address % PAGE_SIZE != 0
        || flags & !(MS_ASYNC | MS_INVALIDATE | MS_SYNC) != 0
        || flags & MS_ASYNC != 0 && flags & MS_SYNC != 0
    {
        return errno(EINVAL);
    }
    if length == 0 {
        return 0;
    }
    if scheduler::msync(address as usize, length as usize) {
        0
    } else {
        // Linux returns ENOMEM for a range that is not mapped. ART's low-4GB
        // allocator probes each page with msync and treats ENOMEM as "free";
        // EINVAL made it treat the hole as a hard error and restart the scan,
        // walking gigabytes of address space.
        errno(ENOMEM)
    }
}

/// `mremap`: bionic uses it for the CFI shadow and for growing the atexit
/// table. Lazy anonymous ranges can grow, shrink and move; a move keeps the
/// pages in their `VmObject`, so no contents are copied.
pub(super) fn linux_mremap(
    old_address: u64,
    old_size: u64,
    new_size: u64,
    flags: u64,
    new_address: u64,
) -> u64 {
    const MREMAP_MAYMOVE: u64 = 1;
    const MREMAP_FIXED: u64 = 2;
    let page = crate::memory::PAGE_SIZE as u64;
    if old_address == 0
        || old_size == 0
        || new_size == 0
        || old_size % page != 0
        || new_size % page != 0
        || flags & !(MREMAP_MAYMOVE | MREMAP_FIXED) != 0
    {
        return errno(EINVAL);
    }
    if flags & MREMAP_FIXED != 0 {
        // Linux requires MREMAP_MAYMOVE with MREMAP_FIXED and a page-aligned
        // destination. The hint must not be silently ignored.
        if flags & MREMAP_MAYMOVE == 0 || new_address == 0 || new_address % page != 0 {
            return errno(EINVAL);
        }
        return match scheduler::mremap_fixed(
            old_address as usize,
            old_size as usize,
            new_size as usize,
            new_address as usize,
        ) {
            Some(address) => address as u64,
            None => errno(ENOMEM),
        };
    }
    // libc++abi's atexit table grows in place before falling back to a move.
    let in_place = scheduler::mremap_fixed(
        old_address as usize,
        old_size as usize,
        new_size as usize,
        old_address as usize,
    );
    if in_place.is_some() {
        return old_address;
    }
    if flags & MREMAP_MAYMOVE == 0 {
        return errno(ENOMEM);
    }
    // Reserve a fresh span and move the lazy region there; its object pages
    // follow the address, so no contents are copied.
    let Some(placed) = scheduler::mmap_anonymous_lazy(new_size as usize, 0x3) else {
        return errno(ENOMEM);
    };
    match scheduler::mremap_fixed(
        old_address as usize,
        old_size as usize,
        new_size as usize,
        placed,
    ) {
        Some(address) => address as u64,
        None => errno(ENOMEM),
    }
}

pub(super) fn linux_munmap(address: u64, length: u64) -> u64 {
    if address == 0 || length == 0 {
        return errno(EINVAL);
    }
    scheduler::mmap_ring_record(3, address as usize, length as usize, 0);
    if scheduler::munmap(address as usize, length as usize) {
        0
    } else {
        errno(EINVAL)
    }
}
