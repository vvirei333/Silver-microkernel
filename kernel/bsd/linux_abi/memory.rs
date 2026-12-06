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
    if requested == 0 {
        return current;
    }
    scheduler::change_program_break(requested as usize)
        .map(|address| address as u64)
        .unwrap_or(current)
}

/// `futex(2)`: without thread support a contended wait cannot be woken by
/// another task in the same address space. `FUTEX_WAIT` therefore validates
/// the value, sleeps for the requested timeout (or 10 ms when none is given)
/// and reports `-ETIMEDOUT`; `FUTEX_WAKE` reports zero waiters. This keeps
/// single-threaded libc paths working without pretending threads exist.
pub(super) fn linux_futex(address: u64, operation: u64, value: u64, timeout: u64) -> u64 {
    const FUTEX_WAIT: u64 = 0;
    const FUTEX_WAKE: u64 = 1;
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
                    Some(timer::ticks().saturating_add(timer::milliseconds_to_ticks(millis)))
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
                scheduler::sleep(1);
            }
        }
        FUTEX_WAKE | FUTEX_WAKE_BITSET => futex_wake_address(address, tgid, value as usize) as u64,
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
    let fixed = if flags & fixed_bits != 0 {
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
        // A hint without MAP_FIXED is advisory; first-fit ignores it.
        None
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
        #[cfg(feature = "linux-abi-trace")]
        if placed.is_none() {
            crate::console::write_str("LINUX MMAP anon FAIL addr=0x");
            crate::console::write_hex_u64(address);
            crate::console::write_str(" len=0x");
            crate::console::write_hex_u64(length);
            crate::console::write_str(" prot=0x");
            crate::console::write_hex_u64(prot);
            crate::console::write_str(" flags=0x");
            crate::console::write_hex_u64(flags);
            crate::console::write_str("\r\n");
        }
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
        errno(EINVAL)
    }
}

/// `mremap(2)`: resize a mapping, moving it when `MREMAP_MAYMOVE` is set.
///
/// Three cases are handled without copying:
///   * the requested range already fits inside the recorded region, so a
///     shrink just unmaps the tail and a grow up to the region end is a no-op;
///   * growth past the region end extends a lazy region when the following
///     address space is free.
/// Otherwise the caller asked for a move: a fresh lazy mapping is created at
/// the requested (or kernel-chosen) address, the old bytes are copied through
/// the user mappings, and the old region is unmapped. Shared windows are
/// refused rather than silently unsharing their frames.
pub(super) fn linux_mremap(
    old_address: u64,
    old_size: u64,
    new_size: u64,
    flags: u64,
    new_address: u64,
) -> u64 {
    const MREMAP_MAYMOVE: u64 = 1;
    const MREMAP_FIXED: u64 = 2;
    const PAGE_SIZE: u64 = crate::memory::PAGE_SIZE as u64;

    if old_address == 0
        || old_address % PAGE_SIZE != 0
        || old_size == 0
        || new_size == 0
        || flags & !(MREMAP_MAYMOVE | MREMAP_FIXED) != 0
    {
        return errno(EINVAL);
    }
    let fixed = flags & MREMAP_FIXED != 0;
    if fixed && (flags & MREMAP_MAYMOVE == 0 || new_address == 0 || new_address % PAGE_SIZE != 0)
    {
        return errno(EINVAL);
    }

    #[cfg(feature = "linux-abi-trace")]
    {
        crate::console::write_str("LINUX MREMAP old=0x");
        crate::console::write_hex_u64(old_address);
        crate::console::write_str(" old_len=0x");
        crate::console::write_hex_u64(old_size);
        crate::console::write_str(" new_len=0x");
        crate::console::write_hex_u64(new_size);
        crate::console::write_str(" flags=0x");
        crate::console::write_hex_u64(flags);
        crate::console::write_str("\r\n");
    }
    let old_pages = old_size.div_ceil(PAGE_SIZE) as usize;
    let new_pages = new_size.div_ceil(PAGE_SIZE) as usize;
    let Some(old_span) = old_pages.checked_mul(PAGE_SIZE as usize) else {
        return errno(EINVAL);
    };
    let Some(new_span) = new_pages.checked_mul(PAGE_SIZE as usize) else {
        return errno(EINVAL);
    };
    let Some((region_pages, prot, copyable)) =
        scheduler::mmap_region_info(old_address as usize)
    else {
        return errno(EINVAL);
    };
    // Linux only remaps a range that starts at the beginning of a mapping.
    if old_pages > region_pages {
        return errno(EINVAL);
    }
    let Some(region_span) = region_pages.checked_mul(PAGE_SIZE as usize) else {
        return errno(EINVAL);
    };

    // Already inside the recorded region: shrink unmaps the tail, and a grow
    // that stays below the region end needs no new pages. `MREMAP_FIXED`
    // always moves, even when the new size fits.
    if new_pages <= region_pages && !fixed {
        if new_pages < old_pages {
            let tail = (old_address as usize).saturating_add(new_span);
            let tail_len = old_span.saturating_sub(new_span);
            if !scheduler::munmap(tail, tail_len) {
                return errno(EINVAL);
            }
        }
        return old_address;
    }

    if !fixed && scheduler::mmap_extend_region(old_address as usize, new_pages - region_pages) {
        return old_address;
    }
    if flags & MREMAP_MAYMOVE == 0 {
        return errno(ENOMEM);
    }
    if !copyable {
        // Shared frames belong to an object other processes may map; moving
        // them would break that identity.
        return errno(ENOMEM);
    }
    if old_pages != region_pages {
        // A partial-range move would have to split the source region first;
        // refuse instead of copying the wrong span.
        return errno(ENOMEM);
    }

    let target = if fixed {
        let requested = new_address as usize;
        let Some(end) = requested.checked_add(new_span) else {
            return errno(EINVAL);
        };
        let old_end = (old_address as usize).saturating_add(region_span);
        // Copying through overlapping user ranges would overwrite the source.
        if requested < old_end && (old_address as usize) < end {
            return errno(EINVAL);
        }
        Some(requested)
    } else {
        None
    };
    let placed = match target {
        Some(requested) => scheduler::mmap_anonymous_at_lazy(new_span, prot, requested),
        None => scheduler::mmap_anonymous_lazy(new_span, prot),
    };
    let Some(placed) = placed else {
        return errno(ENOMEM);
    };

    // Copy the whole old region (including any pages beyond `old_size` that
    // share the same recorded mapping) so no data is lost by the move.
    const CHUNK: usize = 64 * 1024;
    let copy_len = region_span.min(new_span);
    let mut buffer = alloc::vec![0_u8; CHUNK.min(copy_len.max(1))];
    let mut offset = 0usize;
    while offset < copy_len {
        let chunk = (copy_len - offset).min(CHUNK);
        let from = (old_address as usize) + offset;
        let to = placed + offset;
        if user_memory::copy_from_user(from as u64, &mut buffer[..chunk]).is_err()
            || user_memory::copy_to_user(&buffer[..chunk], to as u64).is_err()
        {
            let _ = scheduler::munmap(placed, new_span);
            return errno(EFAULT);
        }
        offset += chunk;
    }
    if !scheduler::munmap(old_address as usize, region_span) {
        let _ = scheduler::munmap(placed, new_span);
        return errno(EINVAL);
    }
    placed as u64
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

/// `madvise(2)`. Most advice is a performance hint we can ignore, but
/// `MADV_WIPEONFORK` is a security promise: a child would receive the
/// parent's pages. Report it as unsupported instead of silently not wiping.
pub(super) fn linux_madvise(advice: u64) -> u64 {
    const MADV_DONTFORK: u64 = 10;
    const MADV_WIPEONFORK: u64 = 18;
    if advice == MADV_DONTFORK || advice == MADV_WIPEONFORK {
        errno(ENOSYS)
    } else {
        0
    }
}
