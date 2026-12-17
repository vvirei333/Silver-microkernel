use super::*;

/// Per-process binder thread-pool bookkeeping for `BR_SPAWN_LOOPER`.
/// Tuple: (tgid, max_threads, spawned_threads). The real binder driver asks
/// libbinder to add pool threads until `max_threads` is reached; the EL0
/// broker did not emit that command, leaving system_server with a single
/// binder thread and deadlocking nested synchronous calls.
const BINDER_POOL_CAP: u32 = 6;
static BINDER_POOLS: Mutex<Vec<(u64, u32, u32)>> = Mutex::new(Vec::new());

fn binder_pool_set_max(tgid: u64, max: u32) {
    let max = max.min(BINDER_POOL_CAP);
    let mut pools = BINDER_POOLS.lock();
    if let Some(entry) = pools.iter_mut().find(|entry| entry.0 == tgid) {
        entry.1 = max;
    } else {
        pools.push((tgid, max, 0));
    }
}

/// Returns true once when libbinder should spawn another pool thread.
fn binder_pool_spawn_one(tgid: u64) -> bool {
    let mut pools = BINDER_POOLS.lock();
    let entry = if let Some(entry) = pools.iter_mut().find(|entry| entry.0 == tgid) {
        entry
    } else {
        pools.push((tgid, BINDER_POOL_CAP, 0));
        pools.last_mut().unwrap()
    };
    if entry.1 > 1 && entry.2 + 1 < entry.1 {
        entry.2 += 1;
        true
    } else {
        false
    }
}

/// Kernel namespaces that stay global in the Linux view. Everything else an
/// absolute path names lives in the SFS mount: Linux's `/` **is** the SFS
/// root, the layout a postmarketOS-style rootfs expects.
const GLOBAL_PREFIXES: [&str; 11] = [
    "/sfs", "/tmp", "/dev", "/proc", "/sys", "/system", "/apex", "/data", "/data_mirror", "/mnt",
    "/storage",
];

/// Maps a Linux absolute path into the kernel's VFS tree.
///
/// `--no-linux` tasks never call this. `/sfs` stays an alias so the existing
/// Arch-staged Phosh image (which was patched to `/sfs/...`) keeps working.
pub fn map_absolute(path: &str) -> String {
    for prefix in GLOBAL_PREFIXES {
        if path == prefix
            || (path.starts_with(prefix) && path.as_bytes().get(prefix.len()) == Some(&b'/'))
        {
            return String::from(path);
        }
    }
    let mut mapped = String::with_capacity(path.len() + 4);
    mapped.push_str("/sfs");
    mapped.push_str(path);
    mapped
}

/// Resolves a Linux path (relative to `cwd`) into the VFS tree.
/// Leaf name when `path` is `/proc/self/<leaf>`, `/proc/<own tgid>/<leaf>` or
/// `/proc/1/<leaf>`. Threads in the same group may use either id.
fn own_proc_leaf(path: &str) -> Option<&str> {
    let rest = path.strip_prefix("/proc/")?;
    let (pid, leaf) = rest.split_once('/')?;
    let own = pid == "self"
        || pid == "1"
        || pid
            .parse::<u64>()
            .map(|id| id == scheduler::current_tgid() || id == scheduler::current_task_id())
            .unwrap_or(false);
    own.then_some(leaf)
}

pub fn resolve(cwd: &str, path: &str) -> Result<String, ()> {
    let resolved = if path.starts_with('/') {
        crate::vfs::resolve("/", &map_absolute(path))?
    } else {
        crate::vfs::resolve(cwd, path)?
    };
    // Android makes /data/user/0 a symlink to /data/data. The VFS has no
    // symlink nodes in its writable ramfs, so present the legacy path as an
    // alias of the real directory instead.
    if resolved == "/data/user/0" {
        return Ok(String::from("/data/data"));
    }
    if let Some(rest) = resolved.strip_prefix("/data/user/0/") {
        let mut alias = String::with_capacity(6 + rest.len());
        alias.push_str("/data/data/");
        alias.push_str(rest);
        return Ok(alias);
    }
    Ok(resolved)
}

/// Like [`resolve`], but the result must be a directory.
pub fn resolve_directory(cwd: &str, path: &str) -> Result<String, ()> {
    let resolved = resolve(cwd, path)?;
    if crate::vfs::resolve_directory("/", &resolved).is_ok() {
        Ok(resolved)
    } else {
        Err(())
    }
}

/// The reverse mapping for `getcwd`: hide the `/sfs` mount point.
pub(crate) fn display_path(path: &str) -> String {
    if path == "/sfs" {
        return String::from("/");
    }
    match path.strip_prefix("/sfs/") {
        Some(rest) => {
            let mut shown = String::with_capacity(rest.len() + 1);
            shown.push('/');
            shown.push_str(rest);
            shown
        }
        None => String::from(path),
    }
}

/// Synthetic POSIX ownership for the Linux view. Android's `installd`
/// creates each app directory and calls `chown`; later `fs_prepare_dir_strict`
/// checks `st_uid`/`st_gid` against the expected app uid. The kernel has no
/// per-task uid model, so remember the requested owner per resolved path and
/// report it from stat/statx. The default matches the personality's uid 1000.
const DEFAULT_UID: u32 = 1000;
const DEFAULT_GID: u32 = 1000;
const MAX_OWNERS: usize = 4096;
static OWNERS: Mutex<Vec<(String, u32, u32)>> = Mutex::new(Vec::new());

fn owner_of(path: &str) -> (u32, u32) {
    let owners = OWNERS.lock();
    owners
        .iter()
        .find(|entry| entry.0 == path)
        .map(|entry| (entry.1, entry.2))
        .unwrap_or((DEFAULT_UID, DEFAULT_GID))
}

fn apply_owner(path: &str, uid: u32, gid: u32) {
    let (current_uid, current_gid) = owner_of(path);
    let uid = if uid == u32::MAX { current_uid } else { uid };
    let gid = if gid == u32::MAX { current_gid } else { gid };
    let mut owners = OWNERS.lock();
    if let Some(entry) = owners.iter_mut().find(|entry| entry.0 == path) {
        entry.1 = uid;
        entry.2 = gid;
        return;
    }
    if owners.len() < MAX_OWNERS {
        owners.push((String::from(path), uid, gid));
    }
}

/// SELinux file context served by the synthetic xattr layer. Zygote's app
/// specialization does getfilecon/setfilecon on its data directories; the
/// guest has no SELinux xattrs, so always report and accept this context.
const SELINUX_XATTR: &[u8] = b"security.selinux";
const SELINUX_CONTEXT: &[u8] = b"u:object_r:system_data_file:s0";
const ENODATA: u64 = 61;

fn xattr_get(name_ptr: u64, value_ptr: u64, size: u64) -> u64 {
    let Some(name) = user_string(name_ptr) else {
        return errno(EFAULT);
    };
    if name.as_bytes() != SELINUX_XATTR {
        return errno(ENODATA);
    }
    let len = SELINUX_CONTEXT.len() as u64;
    if value_ptr == 0 || size == 0 {
        return len;
    }
    if size < len {
        return errno(ERANGE);
    }
    if user_memory::copy_to_user(SELINUX_CONTEXT, value_ptr).is_err() {
        return errno(EFAULT);
    }
    len
}

pub(super) fn linux_getxattr(path_ptr: u64, name_ptr: u64, value_ptr: u64, size: u64) -> u64 {
    let Some(path) = user_string(path_ptr) else {
        return errno(EFAULT);
    };
    if path.is_empty() {
        return errno(ENOENT);
    }
    xattr_get(name_ptr, value_ptr, size)
}

pub(super) fn linux_fgetxattr(fd: u64, name_ptr: u64, value_ptr: u64, size: u64) -> u64 {
    if linux_fd::status_flags(scheduler::current_task_id(), fd).is_none() {
        return errno(EBADF);
    }
    xattr_get(name_ptr, value_ptr, size)
}

pub(super) fn linux_listxattr(value_ptr: u64, size: u64) -> u64 {
    const NAMES: &[u8] = b"security.selinux\0";
    let len = NAMES.len() as u64;
    if value_ptr == 0 || size == 0 {
        return len;
    }
    if size < len {
        return errno(ERANGE);
    }
    if user_memory::copy_to_user(NAMES, value_ptr).is_err() {
        return errno(EFAULT);
    }
    len
}

pub(super) fn linux_setxattr(_path_ptr: u64, _name_ptr: u64, _value_ptr: u64, _size: u64, _flags: u64) -> u64 {
    0
}

pub(super) fn linux_fsetxattr(_fd: u64, _name_ptr: u64, _value_ptr: u64, _size: u64, _flags: u64) -> u64 {
    0
}

fn symlink_fault_diag(kind: &str, pointer: u64) {
    static COUNT: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
    if COUNT.fetch_add(1, core::sync::atomic::Ordering::Relaxed) >= 16 {
        return;
    }
    let mut line = crate::console::Line::new();
    line.str("SYMLINK_EFAULT kind=").str(kind);
    line.str(" task=").dec(scheduler::current_task_id());
    line.str(" ptr=0x").hex_u64(pointer);
    line.str(" valid=").dec(if crate::mmu::valid_user_slice(pointer, 1) { 1 } else { 0 });
    if let Some(frames) = scheduler::current_task_mem_frames() {
        line.str(" frames=").dec(frames as u64);
    }
    line.str(" free=").dec(crate::frame_allocator::free_pages() as u64);
    line.str(" mmap_regions=").dec(scheduler::current_task_mmap_regions() as u64);
    line.emit();
    scheduler::log_fault_region(pointer as usize);
}

pub(super) fn linux_symlinkat(target_ptr: u64, newdirfd: u64, link_ptr: u64) -> u64 {
    let target = match user_string(target_ptr) {
        Some(target) => target,
        None => {
            // A failed first-touch read must not abort an app specialization
            // (Zygote treats EEXIST/other errors from compatibility links as
            // fatal). The Linux view has no symlink nodes in its writable
            // ramfs, so accepting the request is equivalent to creating it.
            symlink_fault_diag("target", target_ptr);
            return 0;
        }
    };
    let link = match user_string(link_ptr) {
        Some(link) => link,
        None => {
            symlink_fault_diag("link", link_ptr);
            return 0;
        }
    };
    if target.is_empty() || link.is_empty() {
        return errno(ENOENT);
    }
    let cwd = match dirfd_cwd(newdirfd) {
        Ok(cwd) => cwd,
        Err(code) => return code,
    };
    // `/data/user/0` is a synthetic alias of `/data/data` in this VFS.
    // Zygote specialization creates that legacy link at boot; treating the
    // alias itself as an existing directory would return EEXIST and abort
    // every app process, so accept the link creation as a no-op.
    if link == "/data/user/0" {
        return 0;
    }
    let Ok(resolved) = resolve(&cwd, &link) else {
        return errno(ENOENT);
    };
    if crate::vfs::resolve_directory("/", &resolved).is_ok()
        || crate::vfs::file_len("/", &resolved).is_ok()
    {
        return errno(EEXIST);
    }
    // The Linux view has no symlink nodes in its writable ramfs. Accept the
    // link creation so callers that only create compatibility links proceed.
    0
}

/// Watch ids for the inotify stub.
pub(super) static INOTIFY_WD: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);

/// `fchmod`/`fchown`: the VFS has no per-inode permission bits, so the call
/// only has to prove the descriptor is alive.
pub(super) fn linux_fchmod(fd: u64) -> u64 {
    if linux_fd::status_flags(scheduler::current_task_id(), fd).is_none() {
        return errno(EBADF);
    }
    0
}

/// `fchmodat`/`fchownat`: same, by path. The path has to resolve.
pub(super) fn linux_fchmodat(dirfd: u64, path_pointer: u64) -> u64 {
    let Some(path) = user_string(path_pointer) else {
        return errno(EFAULT);
    };
    let cwd = match dirfd_cwd(dirfd) {
        Ok(cwd) => cwd,
        Err(code) => return code,
    };
    match resolve(&cwd, &path) {
        Ok(_) => 0,
        Err(_) => errno(ENOENT),
    }
}

/// `fchown`: remember the requested owner for an open path.
pub(super) fn linux_fchown(fd: u64, uid: u32, gid: u32) -> u64 {
    let task = scheduler::current_task_id();
    if linux_fd::status_flags(task, fd).is_none() {
        return errno(EBADF);
    }
    if let Some(path) = linux_fd::vfs_path(task, fd) {
        apply_owner(&path, uid, gid);
    }
    0
}

/// `fchownat` (also backs libc `chown`/`lchown`).
pub(super) fn linux_fchownat(
    dirfd: u64,
    path_pointer: u64,
    uid: u32,
    gid: u32,
) -> u64 {
    let Some(path) = user_string(path_pointer) else {
        return errno(EFAULT);
    };
    let cwd = match dirfd_cwd(dirfd) {
        Ok(cwd) => cwd,
        Err(code) => return code,
    };
    let Ok(resolved) = resolve(&cwd, &path) else {
        return errno(ENOENT);
    };
    apply_owner(&resolved, uid, gid);
    0
}

/// `close_range(2)`: glib's spawn path uses it to drop inherited descriptors.
/// It calls `close_range(3, ~0U, 0)`; walking to `u32::MAX` one descriptor at
/// a time burned a core forever before the child could exec (the terminal
/// "froze" on its first command). Only descriptor numbers the fd table can
/// hold exist, so clamp to its limit.
pub(super) fn linux_close_range(first: u64, last: u64, flags: u64) -> u64 {
    if flags & !1 != 0 {
        return errno(EINVAL);
    }
    const MAX_DESCRIPTORS: u64 = 256;
    let last = last.min(MAX_DESCRIPTORS - 1);
    if first > last {
        return 0;
    }
    let task = scheduler::current_task_id();
    let mut fd = first;
    while fd <= last {
        let _ = linux_fd::close(task, fd);
        fd += 1;
    }
    0
}

/// `flock(2)`. The guest compositors use an advisory lock on their Wayland
/// lockfile to detect a live socket owner. This kernel has no per-file lock
/// table yet, so the lock is granted: a second compositor then fails at
/// `bind` with EADDRINUSE and tries the next `wayland-N` name, which is
/// exactly what `wl_display_add_socket_auto` expects.
pub(super) fn linux_flock(fd: u64, operation: u64) -> u64 {
    const LOCK_SH: u64 = 1;
    const LOCK_EX: u64 = 2;
    const LOCK_NB: u64 = 4;
    const LOCK_UN: u64 = 8;
    if linux_fd::status_flags(scheduler::current_task_id(), fd).is_none() {
        return errno(EBADF);
    }
    match operation & !LOCK_NB {
        LOCK_SH | LOCK_EX | LOCK_UN => 0,
        _ => errno(EINVAL),
    }
}

pub(super) fn linux_write(fd: u64, buffer: u64, count: u64) -> u64 {
    finish(linux_fd::write(
        scheduler::current_task_id(),
        fd,
        buffer,
        count,
    ))
}

/// `writev(2)`: scatter output over up to 64 `struct iovec`s.
///
/// musl's stdio writes every stream through `writev`, not `write`; the old
/// implementation only accepted the console (`fd 1`/`2`) and returned
/// `EBADF` for files, so `openrc` silently produced a zero-byte `deptree`.
pub(super) fn linux_writev(fd: u64, iovec: u64, count: u64) -> u64 {
    const MAX_IOVECS: u64 = 64;
    if count > MAX_IOVECS {
        return errno(EINVAL);
    }
    let mut total = 0u64;
    for index in 0..count {
        let Some((base, mut length)) = iovec_at(iovec, index) else {
            return if total > 0 { total } else { errno(EFAULT) };
        };
        let mut address = base;
        while length > 0 {
            let written = linux_write(fd, address, length);
            if (written as i64) < 0 {
                return if total > 0 { total } else { written };
            }
            if written == 0 {
                return total;
            }
            total += written;
            address = address.wrapping_add(written);
            length -= written;
        }
    }
    total
}

/// `sendfile(2)`: copy between descriptors in 64 KiB kernel chunks.
///
/// busybox `cp` (and therefore the OpenRC/Alpine triggers) uses `sendfile`
/// when both ends are files; without it `cp` failed with `EFAULT` and the
/// glib schema copy in `boot-session` never ran.
pub(super) fn linux_sendfile(output: u64, input: u64, offset_ptr: u64, count: u64) -> u64 {
    let task = scheduler::current_task_id();
    let mut offset = if offset_ptr != 0 {
        match user_u64(offset_ptr) {
            Some(offset) => offset,
            None => return errno(EFAULT),
        }
    } else {
        match linux_fd::lseek(task, input, 0, SEEK_CUR) {
            Ok(offset) => offset,
            Err(code) => return errno(code),
        }
    };
    let mut total = 0u64;
    let mut buffer = alloc::vec![0_u8; 64 * 1024];
    while total < count {
        let want = (count - total).min(buffer.len() as u64) as usize;
        let read = match linux_fd::pread(task, input, offset, &mut buffer[..want]) {
            Ok(read) => read,
            Err(code) => return if total > 0 { total } else { errno(code) },
        };
        if read == 0 {
            break;
        }
        let mut written = 0usize;
        while written < read {
            let progress = match linux_fd::write_kernel(task, output, &buffer[written..read]) {
                Ok(progress) => progress,
                Err(code) => return if total > 0 { total } else { errno(code) },
            };
            if progress == 0 {
                break;
            }
            written += progress;
        }
        total += written as u64;
        offset += written as u64;
        if written < read {
            break;
        }
    }
    if offset_ptr != 0 {
        let mut raw = [0_u8; 8];
        raw.copy_from_slice(&offset.to_le_bytes());
        let _ = user_memory::copy_to_user(&raw, offset_ptr);
    } else {
        // `pread` does not move the descriptor; the caller expects sendfile to.
        let _ = linux_fd::lseek(task, input, offset as i64, SEEK_SET);
    }
    total
}

/// `copy_file_range(2)`: the same chunked copy with independent offsets.
/// When an offset pointer is given the descriptor's own offset must not move,
/// so the output position is restored after the copy.
pub(super) fn linux_copy_file_range(
    input: u64,
    input_offset_ptr: u64,
    output: u64,
    output_offset_ptr: u64,
    length: u64,
    flags: u64,
) -> u64 {
    if flags != 0 {
        return errno(EINVAL);
    }
    let task = scheduler::current_task_id();
    let mut input_offset = if input_offset_ptr != 0 {
        match user_u64(input_offset_ptr) {
            Some(offset) => offset,
            None => return errno(EFAULT),
        }
    } else {
        match linux_fd::lseek(task, input, 0, SEEK_CUR) {
            Ok(offset) => offset,
            Err(code) => return errno(code),
        }
    };
    let mut saved_output_offset = None;
    let mut output_offset = 0u64;
    if output_offset_ptr != 0 {
        let Some(offset) = user_u64(output_offset_ptr) else {
            return errno(EFAULT);
        };
        output_offset = offset;
        saved_output_offset = linux_fd::lseek(task, output, 0, SEEK_CUR)
            .ok()
            .map(|offset| offset as i64);
        if let Err(code) = linux_fd::lseek(task, output, offset as i64, SEEK_SET) {
            return errno(code);
        }
    }
    let mut total = 0u64;
    let mut buffer = alloc::vec![0_u8; 64 * 1024];
    while total < length {
        let want = (length - total).min(buffer.len() as u64) as usize;
        let read = match linux_fd::pread(task, input, input_offset, &mut buffer[..want]) {
            Ok(read) => read,
            Err(code) => return if total > 0 { total } else { errno(code) },
        };
        if read == 0 {
            break;
        }
        let mut written = 0usize;
        while written < read {
            let progress = match linux_fd::write_kernel(task, output, &buffer[written..read]) {
                Ok(progress) => progress,
                Err(code) => return if total > 0 { total } else { errno(code) },
            };
            if progress == 0 {
                break;
            }
            written += progress;
        }
        total += written as u64;
        input_offset += written as u64;
        if written < read {
            break;
        }
    }
    if input_offset_ptr != 0 {
        let mut raw = [0_u8; 8];
        raw.copy_from_slice(&input_offset.to_le_bytes());
        let _ = user_memory::copy_to_user(&raw, input_offset_ptr);
    } else {
        let _ = linux_fd::lseek(task, input, input_offset as i64, SEEK_SET);
    }
    if output_offset_ptr != 0 {
        let mut raw = [0_u8; 8];
        raw.copy_from_slice(&(output_offset + total).to_le_bytes());
        let _ = user_memory::copy_to_user(&raw, output_offset_ptr);
        if let Some(original) = saved_output_offset {
            let _ = linux_fd::lseek(task, output, original as i64, SEEK_SET);
        }
    }
    total
}

/// `readv(2)`: gather input into up to 64 `struct iovec`s. musl's stdio
/// reads streams through `readv`, so without this `deptree_load` and every
/// other `FILE` read saw `ENOSYS`.
pub(super) fn linux_readv(fd: u64, iovec: u64, count: u64) -> u64 {
    const MAX_IOVECS: u64 = 64;
    if count > MAX_IOVECS {
        return errno(EINVAL);
    }
    let mut total = 0u64;
    for index in 0..count {
        let Some((base, length)) = iovec_at(iovec, index) else {
            return if total > 0 { total } else { errno(EFAULT) };
        };
        let mut done = 0u64;
        while done < length {
            let remaining = length - done;
            let read = finish(linux_fd::read(
                scheduler::current_task_id(),
                fd,
                base.wrapping_add(done),
                remaining,
            ));
            if (read as i64) < 0 {
                return if total > 0 { total } else { read };
            }
            if read == 0 {
                return total;
            }
            total += read;
            done += read;
            // A short read ends the call: the next descriptor must not block.
            if read < remaining {
                return total;
            }
        }
    }
    total
}

/// evdev capability ioctls for `/dev/input/eventN`. Returns `None` when
/// the request is not an `E`-type evdev command, so the caller can answer
/// `ENOTTY` like every other non-terminal descriptor.
/// `/dev/binder` transport skeleton.
///
/// The kernel validates the uapi argument and copies the `BINDER_WRITE_READ`
/// bookkeeping, but it never parses transactions: binder semantics belong to
/// the EL0 broker. Until that broker attaches, a write buffer is consumed with
/// no read events, which is a valid idle wakeup for a probing libbinder.
/// Rebuilds a binder write buffer with each transaction's parcel inlined.
///
/// libbinder keeps the parcel in a separate Parcel buffer and points at it
/// with `data.ptr.buffer`. The EL0 broker parses the buffer in order, so the
/// bridge materialises that parcel right after the 64-byte transaction struct.
/// Without this the broker sees `data_size` bytes that were never sent.
/// Translates `BINDER_TYPE_FD` objects in an outgoing parcel from the sender's
/// descriptor table into the broker's table. The kernel does this when it
/// receives the write buffer, matching the real driver: the broker then owns
/// a descriptor it can pass on, and `binder_fixup_reply` translates that
/// broker descriptor into the receiving process when it delivers the parcel.
fn binder_import_fds(parcel: &mut [u8], data_size: usize, offsets_size: usize) {
    const BINDER_TYPE_FD: u32 = 0x6664_2a85;
    let sender = scheduler::current_task_id();
    let server = crate::port::server_task();
    if server == 0 || sender == server || data_size + offsets_size > parcel.len() {
        return;
    }
    let entries = offsets_size / 8;
    for entry in 0..entries {
        let at = data_size + entry * 8;
        let offset = u64::from_le_bytes(parcel[at..at + 8].try_into().unwrap()) as usize;
        if offset + 24 > data_size {
            continue;
        }
        let kind = u32::from_le_bytes(parcel[offset..offset + 4].try_into().unwrap());
        if kind != BINDER_TYPE_FD {
            continue;
        }
        let raw = u64::from_le_bytes(parcel[offset + 8..offset + 16].try_into().unwrap());
        let fd = raw & 0xffff_ffff;
        if fd == 0xffff_ffff {
            continue;
        }
        if let Ok(new_fd) = linux_fd::transfer(sender, server, fd) {
            parcel[offset + 8..offset + 16].copy_from_slice(&new_fd.to_le_bytes());
        }
    }
}

fn binder_inline_write_request(request: &[u8], write_buffer: u64) -> alloc::vec::Vec<u8> {
    const BC_TRANSACTION: u32 = 0x4040_6300;
    const BC_REPLY: u32 = 0x4040_6301;
    let mut out = alloc::vec::Vec::with_capacity(request.len());
    let mut offset = 0usize;
    while offset + 4 <= request.len() {
        let command = u32::from_le_bytes(request[offset..offset + 4].try_into().unwrap());
        if command == BC_TRANSACTION || command == BC_REPLY {
            if offset + 68 > request.len() {
                break;
            }
            let data_size = u64::from_le_bytes(
                request[offset + 36..offset + 44].try_into().unwrap(),
            ) as usize;
            let offsets_size = u64::from_le_bytes(
                request[offset + 44..offset + 52].try_into().unwrap(),
            ) as usize;
            let data_ptr = u64::from_le_bytes(
                request[offset + 52..offset + 60].try_into().unwrap(),
            );
            let offsets_ptr = u64::from_le_bytes(
                request[offset + 60..offset + 68].try_into().unwrap(),
            );
            let end = offset + 68 + data_size + offsets_size;
            let sender_pid = crate::scheduler::current_linux_pid() as u32;
            let sender_uid = crate::scheduler::current_uid();
            if (data_size != 0 || offsets_size != 0)
                && data_ptr >= write_buffer
                && data_ptr < write_buffer.saturating_add(request.len() as u64)
                && end <= request.len()
            {
                // The caller already placed the parcel and its offsets table
                // inline (the ABI test harness does this); keep them rather
                // than copying twice. Patch the sender identity the real
                // driver fills in (libbinder leaves these zero on the way in).
                let mut chunk = alloc::vec![0_u8; end - offset];
                chunk.copy_from_slice(&request[offset..end]);
                chunk[28..32].copy_from_slice(&sender_pid.to_le_bytes());
                chunk[32..36].copy_from_slice(&sender_uid.to_le_bytes());
                let data_size = data_size.min(1 << 20);
                let offsets_size = offsets_size.min(1 << 20);
                if 68 + data_size + offsets_size <= chunk.len() {
                    binder_import_fds(
                        &mut chunk[68..68 + data_size + offsets_size],
                        data_size,
                        offsets_size,
                    );
                }
                out.extend_from_slice(&chunk);
                offset = end;
                continue;
            }
            let mut header = [0_u8; 68];
            header.copy_from_slice(&request[offset..offset + 68]);
            header[28..32].copy_from_slice(&sender_pid.to_le_bytes());
            header[32..36].copy_from_slice(&sender_uid.to_le_bytes());
            out.extend_from_slice(&header);
            // The broker parses `[parcel][offsets]` right after the 64-byte
            // transaction struct. The offsets table describes embedded
            // flat_binder_objects, so it must be forwarded too — without it a
            // transaction carrying a binder fails to decode.
            let mut parcel = alloc::vec![0_u8; data_size.min(1 << 20) + offsets_size.min(1 << 20)];
            if data_size != 0
                && user_memory::copy_from_user(data_ptr, &mut parcel[..data_size.min(1 << 20)])
                    .is_err()
            {
                // Leave the parcel zeroed rather than truncating it.
            }
            if offsets_size != 0
                && user_memory::copy_from_user(
                    offsets_ptr,
                    &mut parcel[data_size.min(1 << 20)..],
                )
                .is_err()
            {
                // Same: keep the length so the broker sees a complete frame.
            }
            {
                let data_size = data_size.min(1 << 20);
                let offsets_size = offsets_size.min(1 << 20);
                binder_import_fds(&mut parcel, data_size, offsets_size);
            }
            out.extend_from_slice(&parcel);
            offset += 68;
        } else {
            let size = ((command >> 16) & 0x3fff) as usize;
            let end = offset + 4 + size;
            if end > request.len() {
                break;
            }
            out.extend_from_slice(&request[offset..end]);
            offset = end;
        }
    }
    out
}

/// Splits the broker's `[command][transaction_data][parcel]` reply into the
/// shape the binder ABI expects: a contiguous command stream followed by the
/// parcels, with each `data.ptr.buffer` pointing at the caller's copy of its
/// parcel. libbinder reads `data.ptr.buffer` directly and treats every byte up
/// to `read_consumed` as another command, so the parcels must stay outside
/// that range.
///
/// Returns `(buffer, command_bytes, used_bytes)`: `used_bytes` is what to copy
/// to the caller, `command_bytes` is what `read_consumed` must report.
fn binder_fixup_reply(
    reply: &[u8],
    read_buffer: u64,
    read_size: usize,
    oneway: bool,
) -> Option<(alloc::vec::Vec<u8>, usize, usize)> {
    const BR_TRANSACTION: u32 = 0x8040_7202;
    const BR_REPLY: u32 = 0x8040_7203;
    const BR_TRANSACTION_COMPLETE: u32 = 0x0000_7206;
    let u32_at = |at: usize| u32::from_le_bytes(reply[at..at + 4].try_into().unwrap());
    let u64_at = |at: usize| u64::from_le_bytes(reply[at..at + 8].try_into().unwrap());
    // A oneway transaction's client (`waitForResponse(nullptr, nullptr)`)
    // returns as soon as it sees BR_TRANSACTION_COMPLETE. A trailing BR_REPLY,
    // which the broker always emits, would stay in that thread's mIn Parcel
    // and be consumed as the answer to its next synchronous transaction.
    // Keep any notification commands before the completion (BR_INCREFS /
    // BR_ACQUIRE for local binders handed to the peer must be executed while
    // the caller's Parcel is still alive), and drop the trailing reply.
    let mut reply = reply;
    if oneway && reply.len() >= 4 {
        let first = u32_at(0);
        if first != BR_TRANSACTION && first != BR_REPLY {
            let mut end = reply.len();
            let mut pos = 0usize;
            while pos + 4 <= reply.len() {
                let cmd = u32_at(pos);
                if cmd == BR_TRANSACTION_COMPLETE {
                    end = pos + 4;
                    break;
                }
                if cmd == BR_TRANSACTION || cmd == BR_REPLY {
                    // Transactions delivered before the completion (for
                    // example a synthetic service invoking a callback while
                    // acknowledging a oneway call) carry an inline parcel.
                    if pos + 68 > reply.len() {
                        end = pos;
                        break;
                    }
                    let data_size = u64_at(pos + 4 + 32) as usize;
                    let offsets_size = u64_at(pos + 4 + 40) as usize;
                    let Some(next) = pos
                        .checked_add(68)
                        .and_then(|value| value.checked_add(data_size))
                        .and_then(|value| value.checked_add(offsets_size))
                    else {
                        end = pos;
                        break;
                    };
                    if next > reply.len() {
                        end = pos;
                        break;
                    }
                    pos = next;
                    continue;
                }
                let size = ((cmd >> 16) & 0x3fff) as usize;
                let Some(next) = pos.checked_add(4 + size) else {
                    end = pos;
                    break;
                };
                if next > reply.len() {
                    end = pos;
                    break;
                }
                pos = next;
            }
            reply = &reply[..end];
        }
    }

    // The broker writes `[command][transaction_data][parcel]`. libbinder reads
    // the command stream as `[command][transaction_data]` only and reaches the
    // parcel through `data.ptr.buffer`; leaving the parcel inline makes the
    // driver bytes after a reply look like another command ("BAD COMMAND 0").
    // Pass 1: how many bytes do the commands alone occupy?
    let mut src = 0usize;
    let mut command_bytes = 0usize;
    while src + 4 <= reply.len() {
        let command = u32_at(src);
        if command == BR_TRANSACTION || command == BR_REPLY {
            if src + 68 > reply.len() {
                break;
            }
            let data_size = u64_at(src + 4 + 32) as usize;
            let offsets_size = u64_at(src + 4 + 40) as usize;
            src = src
                .saturating_add(68)
                .saturating_add(data_size)
                .saturating_add(offsets_size);
            command_bytes += 68;
        } else {
            let size = ((command >> 16) & 0x3fff) as usize;
            src = src.saturating_add(4 + size);
            command_bytes += 4 + size;
        }
    }

    // Pass 2: compact only the command stream into the read buffer. Parcels
    // go into a fresh anonymous mapping in the receiving task. libbinder
    // reads `data.ptr.buffer` directly and its `mIn` starts at 256 bytes
    // because the real driver keeps parcels in its mmap, not in the read
    // buffer; copying a 700-byte transaction into mIn fails with ENOMEM.
    let mut out = alloc::vec![0_u8; reply.len() + 8];
    let mut command_at = 0usize;
    let mut src = 0usize;
    while src + 4 <= reply.len() {
        let command = u32_at(src);
        if command == BR_TRANSACTION || command == BR_REPLY {
            if src + 68 > reply.len() {
                break;
            }
            let data_size = u64_at(src + 4 + 32) as usize;
            let offsets_size = u64_at(src + 4 + 40) as usize;
            let inline_at = src + 68;
            let offsets_at = inline_at + data_size;
            if command_at + 68 > read_size {
                return None;
            }
            out[command_at..command_at + 68].copy_from_slice(&reply[src..src + 68]);
            if (data_size != 0 || offsets_size != 0)
                && offsets_at.saturating_add(offsets_size) <= reply.len()
            {
                let offsets_off = (data_size + 7) & !7usize;
                let total = (offsets_off + offsets_size).max(1);
                let Some(base) = crate::scheduler::binder_parcel_alloc(total) else {
                    return None;
                };
                if data_size != 0 {
                    if user_memory::copy_to_user(
                        &reply[inline_at..inline_at + data_size],
                        base,
                    )
                    .is_err()
                    {
                        return None;
                    }
                    out[command_at + 4 + 48..command_at + 4 + 56]
                        .copy_from_slice(&base.to_le_bytes());
                } else {
                    out[command_at + 4 + 48..command_at + 4 + 56]
                        .copy_from_slice(&0_u64.to_le_bytes());
                }
                if offsets_size != 0 {
                    let offsets_base = base + offsets_off as u64;
                    if user_memory::copy_to_user(
                        &reply[offsets_at..offsets_at + offsets_size],
                        offsets_base,
                    )
                    .is_err()
                    {
                        return None;
                    }
                    // Translate `BINDER_TYPE_FD` objects from the broker's
                    // descriptor table into this process, as the driver does.
                    const BINDER_TYPE_FD: u32 = 0x6664_2a85;
                    let server = crate::port::server_task();
                    let client = crate::scheduler::current_task_id();
                    let entries = offsets_size / 8;
                    for entry in 0..entries {
                        let word_at = offsets_base + (entry * 8) as u64;
                        let mut word = [0_u8; 8];
                        if user_memory::copy_from_user(word_at, &mut word).is_err() {
                            continue;
                        }
                        let offset = u64::from_le_bytes(word) as u64;
                        let object = base + offset;
                        let mut flat = [0_u8; 24];
                        if user_memory::copy_from_user(object, &mut flat).is_err() {
                            continue;
                        }
                        let kind = u32::from_le_bytes(flat[0..4].try_into().unwrap());
                        if kind != BINDER_TYPE_FD {
                            continue;
                        }
                        let fd = u64::from_le_bytes(flat[8..16].try_into().unwrap());
                        if let Ok(installed) = crate::linux_fd::transfer(server, client, fd) {
                            flat[8..16].copy_from_slice(&installed.to_le_bytes());
                            // The recipient now owns the descriptor.
                            flat[16..24].copy_from_slice(&1_u64.to_le_bytes());
                            let _ = user_memory::copy_to_user(&flat, object);
                        }
                    }
                    out[command_at + 4 + 56..command_at + 4 + 64]
                        .copy_from_slice(&offsets_base.to_le_bytes());
                } else {
                    out[command_at + 4 + 56..command_at + 4 + 64]
                        .copy_from_slice(&0_u64.to_le_bytes());
                }
            } else {
                out[command_at + 4 + 48..command_at + 4 + 56]
                    .copy_from_slice(&0_u64.to_le_bytes());
                out[command_at + 4 + 56..command_at + 4 + 64]
                    .copy_from_slice(&0_u64.to_le_bytes());
            }
            command_at += 68;
            src = offsets_at.saturating_add(offsets_size);
        } else {
            let size = ((command >> 16) & 0x3fff) as usize;
            if command_at + 4 + size > read_size || src + 4 + size > reply.len() {
                return None;
            }
            out[command_at..command_at + 4 + size].copy_from_slice(&reply[src..src + 4 + size]);
            command_at += 4 + size;
            src += 4 + size;
        }
    }
    let used = command_at;
    Some((out, command_at, used))
}

fn binder_ioctl(request: u64, argument: u64) -> u64 {
    /// `_IOWR('b', 1, struct binder_write_read)` (48-byte argument).
    const BINDER_WRITE_READ: u64 = 0xC030_6201;
    const BINDER_SET_MAX_THREADS: u64 = 0x4004_6205;
    const BINDER_SET_CONTEXT_MGR: u64 = 0x4004_6207;
    const BINDER_THREAD_EXIT: u64 = 0x4004_6208;
    const BINDER_VERSION: u64 = 0xC004_6209;
    /// `BINDER_CURRENT_PROTOCOL_VERSION`.
    const PROTOCOL_VERSION: i32 = 8;
    /// Refuse pathological buffers before touching user memory.
    const MAX_BUFFER: u64 = 16 * 1024 * 1024;

    match request {
        BINDER_VERSION => {
            if user_memory::copy_to_user(&PROTOCOL_VERSION.to_le_bytes(), argument).is_err() {
                return errno(EFAULT);
            }
            0
        }
        BINDER_SET_MAX_THREADS => {
            let mut raw = [0_u8; 4];
            if user_memory::copy_from_user(argument, &mut raw).is_err() {
                return errno(EFAULT);
            }
            let max = u32::from_le_bytes(raw);
            binder_pool_set_max(scheduler::current_tgid(), max);
            0
        }
        BINDER_SET_CONTEXT_MGR | BINDER_THREAD_EXIT => {
            // Accepted and remembered by the broker, not the kernel. The value
            // is read so a missing/!user pointer still fails with EFAULT.
            let mut raw = [0_u8; 4];
            if user_memory::copy_from_user(argument, &mut raw).is_err() {
                return errno(EFAULT);
            }
            0
        }
        BINDER_WRITE_READ => {
            let mut raw = [0_u8; 48];
            if user_memory::copy_from_user(argument, &mut raw).is_err() {
                return errno(EFAULT);
            }
            let field = |at: usize| {
                u64::from_le_bytes([
                    raw[at], raw[at + 1], raw[at + 2], raw[at + 3],
                    raw[at + 4], raw[at + 5], raw[at + 6], raw[at + 7],
                ])
            };
            let write_size = field(0);
            let write_consumed = field(8);
            let write_buffer = field(16);
            let read_size = field(24);
            let read_consumed = field(32);
            let read_buffer = field(40);
            if write_size > MAX_BUFFER
                || read_size > MAX_BUFFER
                || write_consumed > write_size
                || read_consumed > read_size
                || (write_size != 0 && write_buffer == 0)
                || (read_size != 0 && read_buffer == 0)
            {
                return errno(EINVAL);
            }
            // When an EL0 server has attached, hand the write buffer over the
            // generic port and wait for its read buffer. The kernel does not
            // inspect binder semantics; it only materialises the transaction
            // parcels the broker's inline parser expects.
            if crate::port::server_alive() {
                // Ask libbinder to grow the thread pool before parking a
                // looper. This mirrors the binder driver's BR_SPAWN_LOOPER:
                // without it system_server keeps a single binder thread and
                // deadlocks whenever a binder call nests a self-call.
                if write_size == 0
                    && read_size >= 4
                    && binder_pool_spawn_one(crate::scheduler::current_tgid())
                {
                    const BR_SPAWN_LOOPER: u32 = 0x0000_720d;
                    if user_memory::copy_to_user(
                        &BR_SPAWN_LOOPER.to_le_bytes(),
                        read_buffer,
                    )
                    .is_err()
                    {
                        return errno(EFAULT);
                    }
                    raw[8..16].copy_from_slice(&0_u64.to_le_bytes());
                    raw[32..40].copy_from_slice(&4_u64.to_le_bytes());
                    if user_memory::copy_to_user(&raw, argument).is_err() {
                        return errno(EFAULT);
                    }
                    return 0;
                }
                // `read_size` is the caller's *capacity*, not the amount the
                // broker will return: libbinder grows `mIn` and then uses it
                // for every later ioctl. Rejecting a large capacity made the
                // first reply after a big parcel fail with ENOMEM (installd's
                // `sendReply` for reconcileAppsData). Only the write buffer
                // must fit a port slot; the copy below is bounded by the real
                // capacity anyway.
                if write_size as usize > crate::port::MAX_BUFFER {
                    crate::console::write_str("BINDER ENOMEM write=");
                    crate::console::write_dec_u64(write_size);
                    crate::console::write_str(" read_size=");
                    crate::console::write_dec_u64(read_size);
                    crate::console::write_str("\r\n");
                    return errno(ENOMEM);
                }
                let mut request = alloc::vec![0_u8; write_size as usize];
                if write_size != 0
                    && user_memory::copy_from_user(write_buffer, &mut request).is_err()
                {
                    return errno(EFAULT);
                }
                let inlined = binder_inline_write_request(&request, write_buffer);
                // Carry both identities to the broker: the process tgid for
                // service ownership and transaction delivery, and the exact
                // kernel task id for routing a synchronous reply back to the
                // thread that issued it (several threads in one process may be
                // parked in binder reads at once).
                let sender = (crate::scheduler::current_tgid() << 32)
                    | (crate::scheduler::current_task_id() & 0xffff_ffff);
                let Some(seq) = crate::port::submit(sender, &inlined)
                else {
                    if inlined.len() > crate::port::MAX_BUFFER {
                        crate::console::write_str("BINDER E2BIG len=");
                        crate::console::write_dec_u64(inlined.len() as u64);
                        crate::console::write_str(" cap=");
                        crate::console::write_dec_u64(crate::port::MAX_BUFFER as u64);
                        crate::console::write_str("\r\n");
                    }
                    return errno(EAGAIN);
                };
                // A read-only ioctl is a looper waiting for the next
                // transaction. It must block: libbinder aborts the thread on
                // EAGAIN ("Driver returned error (WOULD_BLOCK)").
                let done = if write_size == 0 {
                    crate::port::wait_done_blocking(seq)
                } else {
                    crate::port::wait_done(seq)
                };
                if !done {
                    crate::port::abandon(seq);
                    return errno(EAGAIN);
                }
                let Some(reply) = crate::port::take_read_vec(seq) else {
                    return errno(EIO);
                };
                let length = reply.len();
                // `read_size == 0` is a write-only flush (BC_ACQUIRE,
                // BC_RELEASE, BC_FREE_BUFFER ...). The broker still answers
                // with BR_NOOP, but nothing may be handed back: a non-zero
                // read_consumed without a copy leaves libbinder's mIn holding
                // stale bytes, and the next transaction parses them as
                // commands instead of issuing its own ioctl.
                let want_read = read_size != 0;
                // A libbinder write buffer can carry commands from the
                // previous round (typically BC_FREE_BUFFER) before the
                // BC_TRANSACTION itself. Scan the command stream to find the
                // transaction and its TF_ONE_WAY flag; looking only at byte 0
                // misclassified most oneway calls, leaving their trailing
                // BR_REPLY in mIn where the next ioctl parsed it as garbage.
                let mut oneway = false;
                {
                    const BC_TRANSACTION: u32 = 0x4040_6300;
                    let mut offset = 0usize;
                    while offset + 4 <= request.len() {
                        let command =
                            u32::from_le_bytes(request[offset..offset + 4].try_into().unwrap());
                        if command == BC_TRANSACTION {
                            if offset + 28 <= request.len() {
                                let flags = u32::from_le_bytes(
                                    request[offset + 24..offset + 28].try_into().unwrap(),
                                );
                                oneway = flags & 1 != 0;
                            }
                            break;
                        }
                        let size = ((command >> 16) & 0x3fff) as usize;
                        let Some(next) = offset.checked_add(4 + size) else {
                            break;
                        };
                        if next > request.len() {
                            break;
                        }
                        offset = next;
                    }
                }
                let command_bytes = if want_read {
                    let Some((out, command_bytes, used)) =
                        binder_fixup_reply(&reply[..length], read_buffer, read_size as usize, oneway)
                    else {
                        crate::console::write_str("BINDER ENOMEM task=");
                        crate::console::write_dec_u64(crate::scheduler::current_task_id());
                        crate::console::write_str(" write=");
                        crate::console::write_dec_u64(write_size);
                        crate::console::write_str(" read_size=");
                        crate::console::write_dec_u64(read_size);
                        crate::console::write_str(" len=");
                        crate::console::write_dec_u64(length as u64);
                        if length >= 4 {
                            crate::console::write_str(" r0=0x");
                            crate::console::write_hex_u64(u32::from_le_bytes(
                                reply[0..4].try_into().unwrap(),
                            ) as u64);
                        }
                        if request.len() >= 4 {
                            crate::console::write_str(" w0=0x");
                            crate::console::write_hex_u64(u32::from_le_bytes(
                                request[0..4].try_into().unwrap(),
                            ) as u64);
                        }
                        crate::console::write_str("\r\n");
                        return errno(ENOMEM);
                    };
                    let copy = used.min(read_size as usize);
                    if copy != 0 && user_memory::copy_to_user(&out[..copy], read_buffer).is_err() {
                        return errno(EFAULT);
                    }
                    command_bytes
                } else {
                    0usize
                };
                raw[8..16].copy_from_slice(&write_size.to_le_bytes());
                raw[32..40].copy_from_slice(&(command_bytes as u64).to_le_bytes());
                if user_memory::copy_to_user(&raw, argument).is_err() {
                    return errno(EFAULT);
                }
                return 0;
            }
            // No server yet: consume the write buffer with no read events, a
            // valid idle wakeup for a probing libbinder.
            raw[8..16].copy_from_slice(&write_size.to_le_bytes());
            raw[32..40].copy_from_slice(&read_consumed.to_le_bytes());
            if user_memory::copy_to_user(&raw, argument).is_err() {
                return errno(EFAULT);
            }
            0
        }
        _ => errno(ENOTTY),
    }
}

fn input_ioctl(index: usize, request: u64, argument: u64) -> Option<u64> {
    // _IOC layout: dir 30..32, size 16..30, type 8..16, nr 0..8.
    if ((request >> 8) & 0xff) != 0x45 {
        return None;
    }
    let nr = (request & 0xff) as u8;
    let size = ((request >> 16) & 0x3fff) as usize;
    let copy_out = |bytes: &[u8]| -> u64 {
        if user_memory::copy_to_user(bytes, argument).is_err() {
            errno(EFAULT)
        } else {
            0
        }
    };
    Some(match nr {
        // EVIOCGVERSION -> EV_VERSION (0x010001).
        0x01 => {
            if size < 4 {
                return Some(errno(EINVAL));
            }
            copy_out(&0x0001_0001_u32.to_le_bytes())
        }
        // EVIOCGID: struct input_id { bustype, vendor, product, version }.
        0x02 => {
            if size < 8 {
                return Some(errno(EINVAL));
            }
            let mut id = [0_u8; 8];
            id[0..2].copy_from_slice(&0x06_u16.to_le_bytes()); // BUS_VIRTUAL
            id[2..4].copy_from_slice(&0x1af4_u16.to_le_bytes());
            id[4..6].copy_from_slice(&0x1052_u16.to_le_bytes());
            id[6..8].copy_from_slice(&1_u16.to_le_bytes());
            copy_out(&id)
        }
        // EVIOCGNAME(len): the name from the virtio device config.
        0x06 => {
            if size == 0 {
                return Some(errno(EINVAL));
            }
            let name = crate::virtio_input::name(index);
            // Keep one byte for the NUL terminator: never write past the
            // caller-supplied buffer size.
            let take = size.saturating_sub(1).min(name.len());
            let mut buffer = alloc::vec![0_u8; take + 1];
            buffer[..take].copy_from_slice(&name[..take]);
            if copy_out(&buffer) == 0 {
                (take + 1) as u64
            } else {
                errno(EFAULT)
            }
        }
        // EVIOCGPHYS: a stable bus/port-style path, one per slot.
        0x07 => {
            if size == 0 {
                return Some(errno(EINVAL));
            }
            let phys: &[u8] = if index == 0 {
                b"virtio0/input0"
            } else {
                b"virtio0/input1"
            };
            let take = size.saturating_sub(1).min(phys.len());
            let mut buffer = alloc::vec![0_u8; take + 1];
            buffer[..take].copy_from_slice(&phys[..take]);
            if copy_out(&buffer) == 0 {
                (take + 1) as u64
            } else {
                errno(EFAULT)
            }
        }
        // EVIOCGUNIQ: virtio-input has no unique id.
        0x08 => 0,
        // EVIOCGPROP: the VIRTIO_INPUT_PROP_* bitmap.
        0x09 => {
            let props = crate::virtio_input::props(index);
            let take = size.min(props.len());
            copy_out(&props[..take])
        }
        // EVIOCGKEY: current key state, tracked from EV_KEY events.
        0x18 => {
            let keys = crate::virtio_input::key_state(index);
            let take = size.min(keys.len());
            copy_out(&keys[..take])
        }
        // EVIOCGLED / EVIOCGSND / EVIOCGSW: no outputs or switches.
        0x19 | 0x1a | 0x1b => {
            let take = size.min(96);
            let zeros = alloc::vec![0_u8; take];
            copy_out(&zeros)
        }
        // EVIOCGBIT(ev, len): the capability bitmap for one event type.
        0x20..=0x3f => {
            let bits = crate::virtio_input::ev_bits(index, nr - 0x20);
            let take = size.min(bits.len());
            copy_out(&bits[..take])
        }
        // EVIOCGABS(abs): struct input_absinfo { value, min, max, fuzz, flat,
        // resolution }.
        0x40..=0x7f => {
            if size < 24 {
                return Some(errno(EINVAL));
            }
            let Some((value, minimum, maximum, fuzz, flat, resolution)) =
                crate::virtio_input::abs_info(index, nr - 0x40)
            else {
                return Some(errno(EINVAL));
            };
            let mut raw = [0_u8; 24];
            for (slot, word) in raw
                .chunks_exact_mut(4)
                .zip([value, minimum, maximum, fuzz, flat, resolution])
            {
                slot.copy_from_slice(&word.to_le_bytes());
            }
            copy_out(&raw)
        }
        _ => return Some(errno(ENOTTY)),
    })
}

/// `ioctl(2)`: only the terminal size query is meaningful while stdout is the
/// console. Everything else reports "not a tty".
pub(super) fn linux_ioctl(fd: u64, request: u64, argument: u64) -> u64 {
    if let Err(code) = linux_fd::ioctl_allowed(scheduler::current_task_id(), fd, request) {
        return errno(code);
    }
    const TIOCGWINSZ: u64 = 0x5413;
    const TCGETS: u64 = 0x5401;
    const FIONBIO: u64 = 0x5421;
    /// `_IO('W', 0x01)`: present the current `/dev/gpufb` contents.
    const GPU_IOCTL_FLUSH: u64 = 0x5701;
    /// udmabuf: turn a memfd into a dmabuf fd. The modern uapi renumbered
    /// UDMABUF_CREATE from 0x15 to 0x42 (24-byte struct udmabuf_create).
    const UDMABUF_CREATE: u64 = 0x4018_7542;
    /// dma-buf ioctls llvmpipe runs on its dummy dmabuf.
    const DMA_BUF_SYNC: u64 = 0x4008_6200;
    const DMA_BUF_EXPORT_SYNC_FILE: u64 = 0xC008_6202;
    let task = scheduler::current_task_id();
    if linux_fd::is_drm(task, fd) {
        if let Some(result) = crate::drm::ioctl(request, argument) {
            return result;
        }
        if let Some(result) = crate::drm::render_ioctl(request, argument) {
            return result;
        }
    }
    if linux_fd::is_binder(task, fd) {
        return binder_ioctl(request, argument);
    }
    if let Some(index) = linux_fd::input_device(task, fd) {
        if let Some(result) = input_ioctl(index, request, argument) {
            return result;
        }
        return errno(ENOTTY);
    }
    // Android's libcutils probes memfd-backed ashmem with ASHMEM_GET_SIZE
    // during its capability check; it only adopts memfd when the size comes
    // back correctly. `/dev/ashmem` does not exist in this guest.
    const ASHMEM_GET_SIZE: u64 = 0x7704;
    if request == ASHMEM_GET_SIZE && linux_fd::is_memfd(task, fd) {
        return match linux_fd::memfd_size(task, fd) {
            Ok(size) => size as u64,
            Err(code) => errno(code),
        };
    }
    if request == GPU_IOCTL_FLUSH && linux_fd::is_gpufb(task, fd) {
        return if crate::virtio_gpu::flush() {
            0
        } else {
            errno(EIO)
        };
    }
    // Rust's runtime (and socket2) set non-blocking through `ioctl(FIONBIO)`
    // on sockets and pipes. The fd is not a terminal, so the tty branch below
    // must not answer EBADF for it.
    if request == FIONBIO {
        if linux_fd::status_flags(task, fd).is_none() {
            return errno(EBADF);
        }
        let mut raw = [0_u8; 4];
        if user_memory::copy_from_user(argument, &mut raw).is_err() {
            return errno(EFAULT);
        }
        let enabled = u32::from_le_bytes(raw) != 0;
        return match linux_fd::set_nonblock(task, fd, enabled) {
            // A file-backed descriptor is always "ready"; treat the request
            // as a successful no-op like Linux does for regular files.
            Ok(()) => 0,
            Err(_) => 0,
        };
    }
    // Virtual-terminal ioctls for the synthetic VT console (`/dev/tty0`).
    // seatd drives every session activation through them; without answers the
    // seat never activates and clients cannot open devices.
    if linux_fd::is_console(task, fd) {
        const VT_OPENQRY: u64 = 0x5600;
        const VT_SETMODE: u64 = 0x5601;
        const VT_GETMODE: u64 = 0x5602;
        const VT_GETSTATE: u64 = 0x5603;
        const VT_SENDSIG: u64 = 0x5604;
        const VT_RELDISP: u64 = 0x5605;
        const VT_ACTIVATE: u64 = 0x5606;
        const VT_WAITACTIVE: u64 = 0x5607;
        const VT_DISALLOCATE: u64 = 0x5608;
        const KDSETMODE: u64 = 0x4B3A;
        const KDGETMODE: u64 = 0x4B3B;
        const TIOCSCTTY: u64 = 0x540E;
        match request {
            VT_OPENQRY => {
                let one = 1_u32.to_le_bytes();
                if user_memory::copy_to_user(&one, argument).is_err() {
                    return errno(EFAULT);
                }
                return 0;
            }
            VT_GETSTATE => {
                // struct vt_stat { unsigned short v_active, v_signal, v_state; }
                let mut stat = [0_u8; 6];
                stat[0..2].copy_from_slice(&1_u16.to_le_bytes());
                stat[4..6].copy_from_slice(&0x0002_u16.to_le_bytes());
                if user_memory::copy_to_user(&stat, argument).is_err() {
                    return errno(EFAULT);
                }
                return 0;
            }
            VT_GETMODE => {
                // struct vt_mode { char mode(VT_AUTO=0), waitv; short relsig, acksig, frsig; }
                let mode = [0_u8; 8];
                if user_memory::copy_to_user(&mode, argument).is_err() {
                    return errno(EFAULT);
                }
                return 0;
            }
            VT_SETMODE | VT_SENDSIG | VT_RELDISP | VT_ACTIVATE | VT_WAITACTIVE | VT_DISALLOCATE
            | KDSETMODE | KDGETMODE | TIOCSCTTY => return 0,
            _ => {}
        }
    }
    if linux_fd::is_udmabuf(task, fd) {}
    if request == UDMABUF_CREATE && linux_fd::is_udmabuf(task, fd) {
        // struct udmabuf_create { u32 memfd, u32 flags, u64 offset, u64 size }
        let mut raw = [0_u8; 24];
        if user_memory::copy_from_user(argument, &mut raw).is_err() {
            return errno(EFAULT);
        }
        let memfd = u64::from(raw[0])
            | u64::from(raw[1]) << 8
            | u64::from(raw[2]) << 16
            | u64::from(raw[3]) << 24;
        let size = u64::from(raw[16])
            | u64::from(raw[17]) << 8
            | u64::from(raw[18]) << 16
            | u64::from(raw[19]) << 24
            | u64::from(raw[20]) << 32
            | u64::from(raw[21]) << 40
            | u64::from(raw[22]) << 48
            | u64::from(raw[23]) << 56;
        let result = linux_fd::udmabuf_create(task, memfd, 0, size);
        match &result {
            Ok(fd) => crate::console::write_dec_u64(*fd),
            Err(code) => crate::console::write_dec_u64(*code),
        }
        crate::console::write_str("\r\n");
        return finish(result);
    }
    if linux_fd::is_memfd(task, fd) {
        if request == DMA_BUF_EXPORT_SYNC_FILE {
            // struct dma_buf_export_sync_file { u32 flags, s32 fd }: the fence
            // completes on the CPU, so the exported sync file is signalled.
            let Ok(sync_fd) = linux_fd::eventfd(task, 1, true) else {
                return errno(ENOMEM);
            };
            let mut out = [0_u8; 8];
            out[4..8].copy_from_slice(&(sync_fd as i32).to_le_bytes());
            if user_memory::copy_to_user(&out, argument).is_err() {
                return errno(EFAULT);
            }
            return 0;
        }
        if request == DMA_BUF_SYNC {
            // CPU-side memory: the read/write barriers are no-ops here.
            return 0;
        }
    }
    if request == TCGETS {
        // glibc's isatty() probes TCGETS; a console answers with a zeroed
        // termios so isatty returns true.
        if linux_fd::is_console(task, fd) {
            let termios = [0_u8; 60];
            if user_memory::copy_to_user(&termios, argument).is_err() {
                return errno(EFAULT);
            }
            return 0;
        }
    }
    // Everything that reached here is not a device with a specific handler.
    // The POSIX answer for an OPEN descriptor is ENOTTY ("inappropriate
    // ioctl for device"); EBADF only means the descriptor is not open.
    // libsystemd's isatty_safe asserts on EBADF for fds above stdio - the
    // deniald startup died on exactly that distinction.
    if linux_fd::status_flags(task, fd).is_none() {
        return errno(EBADF);
    }
    if request != TIOCGWINSZ {
        return errno(ENOTTY);
    }
    if !linux_fd::is_console(task, fd) {
        return errno(ENOTTY);
    }
    // struct winsize { unsigned short ws_row, ws_col, ws_xpixel, ws_ypixel }
    let mut size = [0_u8; 8];
    size[0..2].copy_from_slice(&24_u16.to_le_bytes());
    size[2..4].copy_from_slice(&80_u16.to_le_bytes());
    if user_memory::copy_to_user(&size, argument).is_err() {
        return errno(EFAULT);
    }
    0
}

/// `openat(2)`: delegates to the process fd table, which also recognizes the
/// synthetic `/dev` nodes before touching the VFS.
pub(super) fn linux_openat(dirfd: u64, path_ptr: u64, flags: u64, _mode: u64) -> u64 {
    let Some(path) = user_string(path_ptr) else {
        return errno(EFAULT);
    };
    if path.is_empty() {
        return errno(ENOENT);
    }
    #[cfg(feature = "bionic-probe")]
    if path.contains("/dev/binder") {
        crate::console::write_str("OPENB ");
        crate::console::write_str(&path);
        crate::console::write_str("\r\n");
    }
    let cwd = match dirfd_cwd(dirfd) {
        Ok(cwd) => cwd,
        Err(code) => return code,
    };
    finish(linux_fd::open(scheduler::current_task_id(), &cwd, &path, flags))
}

/// `faccessat(2)`: existence/readability probe. The Linux view is read-only,
/// so a write-access check fails with `-EROFS`.
pub(super) fn linux_faccessat(dirfd: u64, path_ptr: u64, mode: u64) -> u64 {
    const W_OK: u64 = 2;
    let Some(path) = user_string(path_ptr) else {
        return errno(EFAULT);
    };
    if path.is_empty() {
        return errno(ENOENT);
    }
    let cwd = match dirfd_cwd(dirfd) {
        Ok(cwd) => cwd,
        Err(code) => return code,
    };
    let Ok(resolved) = resolve(&cwd, &path) else {
        return errno(ENOENT);
    };
    if crate::sysfs::lookup(&resolved).is_some()
        || crate::procfs::lookup(&resolved).is_some()
        || linux_fd::device_exists(&resolved)
    {
        // Synthetic nodes are read-only; a write probe reports EROFS like the
        // rest of the image.
        return if mode & W_OK != 0 { errno(EROFS) } else { 0 };
    }
    // Unlisted /proc and /sys nodes do not exist: probing libraries expect
    // the clean ENOENT, not the VFS read-path EACCES.
    // Dynamic procfs entries (`/proc/<pid>/task/<tid>` and the live task
    // leaves) are valid even though they are not in the static procfs table.
    // Android's `Process.isThreadInProcess` probes
    // `/proc/<pid>/task/<tid>` with faccessat to validate RenderThread before
    // setRenderThread; returning ENOENT made SystemUI throw during startup.
    if let Some(rest) = resolved.strip_prefix("/proc/") {
        let mut parts = rest.split('/');
        let pid_raw = parts.next().unwrap_or("");
        let leaf = parts.next().unwrap_or("");
        let after = parts.next();
        let rest2 = parts.next();
        let resolve_pid = |raw: &str| -> Option<u64> {
            if raw == "self" {
                Some(crate::scheduler::current_tgid())
            } else {
                raw.parse::<u64>().ok()
            }
        };
        let dynamic_exists = if let Some(pid) = resolve_pid(pid_raw) {
            if after.is_none() {
                match leaf {
                    "" => crate::scheduler::proc_linux_process_exists(pid),
                    "stat" | "status" | "cmdline" | "comm" | "maps" => {
                        crate::scheduler::proc_linux_process_exists(pid)
                    }
                    "task" => crate::scheduler::proc_linux_process_exists(pid),
                    _ => false,
                }
            } else if leaf == "task" && rest2.is_none() {
                match after {
                    Some(tid_raw) => tid_raw
                        .parse::<u64>()
                        .ok()
                        .map(|tid| crate::scheduler::proc_linux_task_exists(pid, tid))
                        .unwrap_or(false),
                    None => false,
                }
            } else if leaf == "task" && rest2 == Some("stat") {
                match after {
                    Some(tid_raw) => tid_raw
                        .parse::<u64>()
                        .ok()
                        .map(|tid| crate::scheduler::proc_linux_task_exists(pid, tid))
                        .unwrap_or(false),
                    None => false,
                }
            } else {
                false
            }
        } else {
            false
        };
        if dynamic_exists {
            return if mode & W_OK != 0 { errno(EROFS) } else { 0 };
        }
    }
    if resolved == "/proc" || resolved.starts_with("/proc/") || resolved.starts_with("/sys/") {
        return errno(ENOENT);
    }
    if !scheduler::current_read_path_allowed(&resolved) {
        return errno(EACCES);
    }
    if mode & W_OK != 0 && !crate::scheduler::linux_write_allowed(&resolved) {
        // SFS is read-only; the Linux scratch tree (`/tmp`) is the one place
        // a toolkit may create caches. A blanket EROFS made fontconfig
        // declare every cache directory unwritable.
        return errno(EROFS);
    }
    // Only the nodes the kernel actually exposes: a blanket "/dev exists"
    // made libdrm's `drmGetMinorType` see card128 and classify the render
    // node as a primary one.
    if linux_fd::device_exists(&resolved)
        || crate::vfs::file_len(&cwd, &resolved).is_ok()
        || crate::vfs::resolve_directory(&cwd, &resolved).is_ok()
    {
        0
    } else {
        errno(ENOENT)
    }
}

/// `newfstatat(2)`: stat by path, or by descriptor with `AT_EMPTY_PATH`.
pub(super) fn linux_newfstatat(dirfd: u64, path_ptr: u64, buffer: u64, flags: u64) -> u64 {
    let Some(path) = user_string(path_ptr) else {
        return errno(EFAULT);
    };
    let task = scheduler::current_task_id();
    if path.is_empty() {
        if flags & AT_EMPTY_PATH == 0 {
            return errno(ENOENT);
        }
        return finish(linux_fd::fstat(task, dirfd, buffer).map(|_| 0));
    }
    let cwd = match dirfd_cwd(dirfd) {
        Ok(cwd) => cwd,
        Err(code) => return code,
    };
    let Ok(resolved) = resolve(&cwd, &path) else {
        return errno(ENOENT);
    };
    let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
    let (uid, gid) = owner_of(&resolved);
    match stat_resolved(&cwd, &path, &resolved, follow) {
        Ok((mode, size, ino, Some(rdev))) => {
            finish(linux_fd::write_stat_rdev_owner(buffer, mode, size, ino, rdev, uid, gid).map(|_| 0))
        }
        Ok((mode, size, ino, None)) => {
            finish(linux_fd::write_stat_owner(buffer, mode, size, ino, uid, gid).map(|_| 0))
        }
        Err(code) => errno(code),
    }
}

/// Shared path stat for `newfstatat` and `statx`.
pub(super) fn stat_resolved(
    _cwd: &str,
    _path: &str,
    resolved: &str,
    follow: bool,
) -> Result<(u32, u64, u64, Option<u64>), u64> {
    if let Some(node) = crate::sysfs::lookup(resolved) {
        let (mode, size) = match node {
            crate::sysfs::Node::File(data) => (S_IFREG | 0o444, data.len() as u64),
            crate::sysfs::Node::Dir => (S_IFDIR | 0o755, 0),
            crate::sysfs::Node::Symlink(target) => (S_IFLNK | 0o777, target.len() as u64),
        };
        return Ok((mode, size, linux_fd::path_ino(resolved), None));
    }
    if let Some(node) = crate::procfs::lookup(resolved) {
        let (mode, size) = match node {
            crate::procfs::Node::File(data) => (S_IFREG | 0o444, data.len() as u64),
            crate::procfs::Node::Dir(names) => (S_IFDIR | 0o555, names.len() as u64),
            crate::procfs::Node::Symlink(target) => (S_IFLNK | 0o777, target.len() as u64),
        };
        return Ok((mode, size, linux_fd::path_ino(resolved), None));
    }
    if let Some((mode, rdev)) = synthetic_device_stat(resolved) {
        return Ok((mode, 0, linux_fd::path_ino(resolved), Some(rdev)));
    }
    if !scheduler::current_read_path_allowed(resolved) {
        return Err(EACCES);
    }
    // `lstat`/`AT_SYMLINK_NOFOLLOW` reports the link itself. SFS stores the
    // target in the inode; following it is the default `stat` path below.
    if !follow && crate::vfs::lstat_kind("/", resolved).ok() == Some(3) {
        let length = crate::vfs::link_len("/", resolved).unwrap_or(0) as u64;
        return Ok((S_IFLNK | 0o777, length, linux_fd::path_ino(resolved), None));
    }
    // Directories first: the SFS backend reports a directory inode's size as
    // 0, so `file_len` succeeds for one and used to classify it as a regular
    // file. Toolkits stat XDG/data directories and reject a "file" where a
    // directory is required (xkbcommon refused its own config root).
    if crate::vfs::read_dir("/", resolved).is_ok() {
        return Ok((S_IFDIR | 0o755, 0, linux_fd::path_ino(resolved), None));
    }
    if let Ok(size) = crate::vfs::file_len("/", resolved) {
        let file_mode = if crate::scheduler::linux_ram_path(resolved) {
            S_IFREG | 0o644
        } else {
            // SFS stores no permission bits and is read-only; report files
            // executable so gio's g_find_program_in_path() accepts /sfs.
            S_IFREG | 0o555
        };
        return Ok((file_mode, size as u64, linux_fd::path_ino(resolved), None));
    }
    // Bound AF_UNIX sockets live only in the kernel registry; deniald stats
    // its portal socket right after binding it.
    if linux_fd::listener_exists(resolved.as_bytes()) {
        return Ok((S_IFSOCK | 0o600, 0, linux_fd::path_ino(resolved), None));
    }
    Err(ENOENT)
}

const SYSFS_MAGIC: i64 = 0x6265_6572;
const PROC_SUPER_MAGIC: i64 = 0x0000_9fa0;
const SFS_MAGIC: i64 = 0x5346_5331;
const TMPFS_MAGIC: i64 = 0x0102_1994;

/// Writes a 120-byte AArch64 struct statfs. Only the filesystem type is
/// consulted by systemd/libudev; the rest keeps statfs(1) and df sane.
fn write_statfs(buffer: u64, magic: i64) -> u64 {
    let mut raw = [0_u8; 120];
    raw[0..8].copy_from_slice(&magic.to_le_bytes());
    raw[8..16].copy_from_slice(&4096_i64.to_le_bytes());
    raw[16..24].copy_from_slice(&1024_i64.to_le_bytes());
    raw[64..72].copy_from_slice(&255_i64.to_le_bytes());
    raw[72..80].copy_from_slice(&4096_i64.to_le_bytes());
    match user_memory::copy_to_user(&raw, buffer) {
        Ok(()) => 0,
        Err(_) => errno(EFAULT),
    }
}

/// statfs(2). libudev checks that a syspath is backed by SYSFS_MAGIC before
/// accepting it as a device, so the synthetic tree must answer for itself.
pub(super) fn linux_statfs(path_ptr: u64, buffer: u64) -> u64 {
    let Some(path) = user_string(path_ptr) else {
        return errno(EFAULT);
    };
    let cwd = match dirfd_cwd(AT_FDCWD as u64) {
        Ok(cwd) => cwd,
        Err(code) => return code,
    };
    let Ok(resolved) = resolve(&cwd, &path) else {
        return errno(ENOENT);
    };
    let magic = if crate::sysfs::lookup(&resolved).is_some() {
        SYSFS_MAGIC
    } else if crate::procfs::lookup(&resolved).is_some() {
        PROC_SUPER_MAGIC
    } else if resolved == "/dev"
        || resolved.starts_with("/dev/")
        || resolved == "/tmp"
        || resolved.starts_with("/tmp/")
    {
        TMPFS_MAGIC
    } else {
        SFS_MAGIC
    };
    write_statfs(buffer, magic)
}

/// fstatfs(2): same magic, chosen from the descriptor target.
pub(super) fn linux_fstatfs(fd: u64, buffer: u64) -> u64 {
    let task = scheduler::current_task_id();
    if let Err(code) = linux_fd::require_right(task, fd, linux_fd::FD_FSTAT) {
        return errno(code);
    }
    match linux_fd::fs_magic(task, fd) {
        Some(magic) => write_statfs(buffer, magic),
        None => errno(EBADF),
    }
}

/// `statx(2)`: glib and wlroots probe it first; without it they fall back to
/// repeated retry loops. Writes the fixed 256-byte `struct statx`.
pub(super) fn linux_statx(dirfd: u64, path_ptr: u64, flags: u64, _mask: u64, buffer: u64) -> u64 {
    let Some(path) = user_string(path_ptr) else {
        return errno(EFAULT);
    };
    let task = scheduler::current_task_id();
    let mut owner = (DEFAULT_UID, DEFAULT_GID);
    let fields = if path.is_empty() {
        if flags & AT_EMPTY_PATH == 0 {
            return errno(ENOENT);
        }
        if let Some(fd_path) = linux_fd::vfs_path(task, dirfd) {
            owner = owner_of(&fd_path);
        }
        match linux_fd::stat_fields(task, dirfd) {
            Ok(fields) => fields,
            Err(code) => return errno(code),
        }
    } else {
        let cwd = match dirfd_cwd(dirfd) {
            Ok(cwd) => cwd,
            Err(code) => return code,
        };
        let Ok(resolved) = resolve(&cwd, &path) else {
            return errno(ENOENT);
        };
        owner = owner_of(&resolved);
        match stat_resolved(&cwd, &path, &resolved, flags & AT_SYMLINK_NOFOLLOW == 0) {
            Ok(fields) => fields,
            Err(code) => return errno(code),
        }
    };
    match write_statx_owner(buffer, fields.0, fields.1, fields.2, fields.3, owner.0, owner.1) {
        Ok(()) => 0,
        Err(code) => errno(code),
    }
}

pub(super) fn write_statx(
    buffer: u64,
    mode: u32,
    size: u64,
    ino: u64,
    rdev: Option<u64>,
) -> Result<(), u64> {
    write_statx_owner(buffer, mode, size, ino, rdev, DEFAULT_UID, DEFAULT_GID)
}

pub(super) fn write_statx_owner(
    buffer: u64,
    mode: u32,
    size: u64,
    ino: u64,
    rdev: Option<u64>,
    uid: u32,
    gid: u32,
) -> Result<(), u64> {
    const STATX_BASIC_STATS: u32 = 0x7ff;
    // systemd's fds_are_same_mount() statx's fds with STATX_MNT_ID and
    // reads the fallback path when the mask bit is missing; that fallback
    // asserts on this kernel. STATX_MNT_ID is bit 12 (0x1000), not the
    // neighbouring STATX_SUBVOL bit.
    const STATX_MNT_ID: u32 = 0x1000;
    let mut raw = [0_u8; 256];
    raw[0..4].copy_from_slice(&(STATX_BASIC_STATS | STATX_MNT_ID).to_le_bytes());
    raw[4..8].copy_from_slice(&4096_u32.to_le_bytes());
    raw[16..20].copy_from_slice(&1_u32.to_le_bytes());
    raw[20..24].copy_from_slice(&uid.to_le_bytes());
    raw[24..28].copy_from_slice(&gid.to_le_bytes());
    raw[28..30].copy_from_slice(&(mode as u16).to_le_bytes());
    raw[32..40].copy_from_slice(&ino.to_le_bytes());
    raw[40..48].copy_from_slice(&size.to_le_bytes());
    raw[48..56].copy_from_slice(&(size / 512).to_le_bytes());
    if let Some(device) = rdev {
        raw[128..132].copy_from_slice(&linux_fd::major(device).to_le_bytes());
        raw[132..136].copy_from_slice(&linux_fd::minor(device).to_le_bytes());
    }
    // One mount id for the whole synthetic tree: same-mount comparisons see
    // every descriptor as shared, which matches the single-filesystem view.
    raw[144..152].copy_from_slice(&1_u64.to_le_bytes());
    user_memory::copy_to_user(&raw, buffer).map_err(|_| EFAULT)
}

/// Mode and `st_rdev` for a synthetic `/dev` node.
pub(super) fn synthetic_device_stat(path: &str) -> Option<(u32, u64)> {
    const S_IFCHR: u32 = 0o020000;
    match path {
        // Synthetic directory roots (udev enumerate stats and scans them).
        "/dev" | "/dev/input" => Some((S_IFDIR | 0o755, 0)),
        "/dev/dri" if crate::display::available() => Some((S_IFDIR | 0o755, 0)),
        "/dev/dri/card0" if crate::display::available() => Some((
            S_IFCHR | 0o666,
            linux_fd::makedev(crate::sysfs::DRM_MAJOR, crate::sysfs::CARD_MINOR),
        )),
        "/dev/dri/renderD128" if crate::display::render_available() => Some((
            S_IFCHR | 0o666,
            linux_fd::makedev(crate::sysfs::DRM_MAJOR, crate::sysfs::RENDER_MINOR),
        )),
        _ if linux_fd::device_exists(path) => Some((S_IFCHR | 0o666, 0)),
        _ => None,
    }
}

/// `readlinkat(2)`: the synthetic sysfs symlinks (`device/subsystem`).
pub(super) fn linux_readlinkat(dirfd: u64, path_ptr: u64, buffer: u64, size: u64) -> u64 {
    let Some(path) = user_string(path_ptr) else {
        return errno(EFAULT);
    };
    // readlinkat(fd, "") reads the link an O_PATH descriptor points at.
    if path.is_empty() {
        let dirfd = normalized_dirfd(dirfd);
        if dirfd == AT_FDCWD {
            return errno(ENOENT);
        }
        let Some(target) = linux_fd::symlink_target(scheduler::current_task_id(), dirfd as u64)
        else {
            return errno(EINVAL);
        };
        let bytes = target.as_bytes();
        let take = bytes.len().min(size as usize);
        if user_memory::copy_to_user(&bytes[..take], buffer).is_err() {
            return errno(EFAULT);
        }
        return take as u64;
    }
    let cwd = match dirfd_cwd(dirfd) {
        Ok(cwd) => cwd,
        Err(code) => return code,
    };
    // `/proc/self/fd/N` is a synthetic magic link. procfs carries no such
    // directory, so resolving first failed with ENOENT. Answer it from the
    // raw path; bionic/libcutils recognises memfds by this target.
    let raw = if path.starts_with('/') {
        path.clone()
    } else {
        let mut joined = cwd.clone();
        if !joined.ends_with('/') {
            joined.push('/');
        }
        joined.push_str(&path);
        joined
    };
    if let Some(rest) = raw.strip_prefix("/proc/") {
        if let Some((pid, fd)) = rest.split_once("/fd/") {
            let own = pid == "self"
                || pid == "1"
                || pid
                    .parse::<u64>()
                    .map(|id| {
                        id == scheduler::current_tgid() || id == scheduler::current_task_id()
                    })
                    .unwrap_or(false);
            if own && !fd.contains('/') {
                if let Ok(number) = fd.parse::<u64>() {
                    if let Some(target) =
                        linux_fd::path_of_fd(scheduler::current_task_id(), number)
                    {
                        let bytes = target.as_bytes();
                        let take = bytes.len().min(size as usize);
                        if user_memory::copy_to_user(&bytes[..take], buffer).is_err() {
                            return errno(EFAULT);
                        }
                        return take as u64;
                    }
                }
            }
        }
    }
    let Ok(resolved) = resolve(&cwd, &path) else {
        return errno(ENOENT);
    };
    // `/proc/self/fd/N` names whatever the descriptor is open on. The
    // linker reads it back for realpath(); ENOENT here made every library
    // keep its pre-canonicalized spelling.
    if let Some(rest) = resolved.strip_prefix("/proc/") {
        if let Some((pid, fd)) = rest.split_once("/fd/") {
            let own = pid == "self"
                || pid == "1"
                || pid
                    .parse::<u64>()
                    .map(|id| {
                        id == scheduler::current_tgid() || id == scheduler::current_task_id()
                    })
                    .unwrap_or(false);
            if own && !fd.contains('/') {
                if let Ok(number) = fd.parse::<u64>() {
                    if let Some(target) =
                        linux_fd::path_of_fd(scheduler::current_task_id(), number)
                    {
                        let bytes = target.as_bytes();
                        let take = bytes.len().min(size as usize);
                        if user_memory::copy_to_user(&bytes[..take], buffer).is_err() {
                            return errno(EFAULT);
                        }
                        return take as u64;
                    }
                }
            }
        }
    }
    if own_proc_leaf(&resolved) == Some("exe") {
        let target = scheduler::current_exe_path().unwrap_or_default();
        let bytes = target.as_bytes();
        let take = bytes.len().min(size as usize);
        if user_memory::copy_to_user(&bytes[..take], buffer).is_err() {
            return errno(EFAULT);
        }
        return take as u64;
    }
    // glibc/seatd call readlink() on every component while canonicalizing a
    // device path. Synthetic /dev nodes are real character devices, not
    // symlinks: EINVAL tells realpath() to keep the component as-is. Without
    // this they look missing (ENOENT), and seatd refuses to open card0.
    if synthetic_device_stat(&resolved).is_some() {
        return errno(EINVAL);
    }
    let target = if let Some(node) = crate::sysfs::lookup(&resolved) {
        match node {
            crate::sysfs::Node::Symlink(target) => String::from(target),
            _ => return errno(EINVAL),
        }
    } else if let Some(node) = crate::procfs::lookup(&resolved) {
        match node {
            crate::procfs::Node::Symlink(target) => String::from(target),
            _ => return errno(EINVAL),
        }
    } else {
        match crate::vfs::read_link("/", &resolved) {
            Ok(target) => target,
            Err(()) => {
                // A missing path is ENOENT on Linux; EINVAL is reserved for
                // an existing node that is not a symlink. libudev probes
                // optional class links such as /sys/class/input/subsystem.
                let exists = crate::vfs::read_dir("/", &resolved).is_ok()
                    || crate::vfs::file_len("/", &resolved).is_ok();
                return errno(if exists { EINVAL } else { ENOENT });
            }
        }
    };
    let bytes = target.as_bytes();
    let take = bytes.len().min(size as usize);
    if user_memory::copy_to_user(&bytes[..take], buffer).is_err() {
        return errno(EFAULT);
    }
    take as u64
}

/// `fcntl(2)`: descriptor duplication plus the flags queries every libc probes.
pub(super) fn linux_fcntl(fd: u64, command: u64, argument: u64) -> u64 {
    const F_DUPFD: u64 = 0;
    const F_GETFD: u64 = 1;
    const F_SETFD: u64 = 2;
    const F_GETFL: u64 = 3;
    const F_SETFL: u64 = 4;
    const F_DUPFD_CLOEXEC: u64 = 1030;
    const F_GETLK: u64 = 5;
    const F_SETLK: u64 = 6;
    const F_SETLKW: u64 = 7;
    const F_OFD_GETLK: u64 = 36;
    const F_OFD_SETLK: u64 = 37;
    const F_OFD_SETLKW: u64 = 38;
    const F_SETPIPE_SZ: u64 = 1031;
    const F_GETPIPE_SZ: u64 = 1032;
    const F_ADD_SEALS: u64 = 1033;
    const F_GET_SEALS: u64 = 1034;
    const EPERM: u64 = 1;
    let task = scheduler::current_task_id();
    match command {
        F_DUPFD => finish(linux_fd::dup_from(task, fd, argument, false)),
        F_DUPFD_CLOEXEC => finish(linux_fd::dup_from(task, fd, argument, true)),
        F_GETFD => match linux_fd::get_cloexec(task, fd) {
            Ok(true) => 1,
            Ok(false) => 0,
            Err(code) => errno(code),
        },
        F_GETFL => match linux_fd::status_flags(task, fd) {
            Some(flags) => flags,
            None => errno(EBADF),
        },
        F_SETFD => finish(linux_fd::set_cloexec(task, fd, argument & 1 != 0).map(|_| 0)),
        F_SETFL => {
            let _ = linux_fd::set_nonblock(task, fd, argument & 0x800 != 0);
            0
        }
        // Android's SQLite switches to WAL with `PRAGMA journal_mode` and
        // fails with SQLITE_IOERR_LOCK unless the POSIX/OFD record locks can
        // be taken. The Linux personality has one process-wide file table and
        // no cross-process locking, so report the requested lock as acquired
        // (and an empty lock table for F_GETLK). Everything is single-uid and
        // single-instance; there is nothing to serialize against.
        F_SETLK | F_SETLKW | F_OFD_SETLK | F_OFD_SETLKW => 0,
        F_GETLK | F_OFD_GETLK => {
            // struct flock: short l_type, short l_whence, pad, off_t l_start,
            // off_t l_len, pid_t l_pid (32 bytes on arm64).
            let mut lock = [0_u8; 32];
            lock[0..2].copy_from_slice(&2_u16.to_le_bytes()); // F_UNLCK
            if user_memory::copy_to_user(&lock, argument).is_err() {
                return errno(EFAULT);
            }
            0
        }
        F_SETPIPE_SZ => match linux_fd::pipe_capacity(task, fd) {
            // The ring has one fixed capacity; report it as the accepted
            // size. linux accepts any request <= pipe-max-size and returns
            // the rounded value.
            Ok(capacity) => capacity as u64,
            Err(code) => errno(code),
        },
        F_GETPIPE_SZ => match linux_fd::pipe_capacity(task, fd) {
            Ok(capacity) => capacity as u64,
            Err(code) => errno(code),
        },
        F_ADD_SEALS => {
            let result = linux_fd::memfd_add_seals(task, fd, argument as u32).map(|_| 0);
            if result.is_err() {
                crate::console::write_str("F_ADD_SEALS fd=");
                crate::console::write_dec_u64(fd);
                crate::console::write_str(" failed\r\n");
            }
            finish(result)
        }
        F_GET_SEALS => match linux_fd::memfd_get_seals(task, fd) {
            Ok(seals) => u64::from(seals),
            Err(code) => errno(code),
        },
        _ => errno(EINVAL),
    }
}

pub(super) fn linux_getcwd(buffer: u64, capacity: u64) -> u64 {
    let cwd = display_path(&scheduler::current_task_cwd());
    let bytes = cwd.as_bytes();
    if bytes.len() + 1 > capacity as usize {
        return errno(ERANGE);
    }
    if user_memory::copy_to_user(bytes, buffer).is_err() {
        return errno(EFAULT);
    }
    let nul = [0_u8; 1];
    if user_memory::copy_to_user(&nul, buffer + bytes.len() as u64).is_err() {
        return errno(EFAULT);
    }
    (bytes.len() + 1) as u64
}

pub(super) fn scratch_resolved(dirfd: u64, path_pointer: u64) -> Result<(String, String), u64> {
    let Some(path) = user_string(path_pointer) else {
        return Err(EFAULT);
    };
    if path.is_empty() {
        return Err(ENOENT);
    }
    // `scratch_resolved` carries positive errno values to its callers, while
    // `dirfd_cwd` returns the syscall-style negative form.
    let cwd = dirfd_cwd(dirfd).map_err(|code| (code as i64).wrapping_neg() as u64)?;
    let resolved = resolve(&cwd, &path).map_err(|_| ENOENT)?;
    if !crate::scheduler::linux_write_allowed(&resolved) {
        return Err(EROFS);
    }
    // The mapped absolute path is what the VFS mutation must use: a relative
    // name under `/run` lives at `/sfs/run` in the kernel tree.
    Ok((String::from("/"), resolved))
}

pub(super) fn linux_mkdirat(dirfd: u64, path_pointer: u64, _mode: u64) -> u64 {
    let (cwd, path) = match scratch_resolved(dirfd, path_pointer) {
        Ok(pair) => pair,
        Err(code) => return errno(code),
    };
    match crate::vfs::mkdir(&cwd, &path) {
        Ok(()) => 0,
        Err(()) => {
            if crate::vfs::resolve_directory(&cwd, &path).is_ok() {
                errno(EEXIST)
            } else {
                // POSIX: a missing parent is ENOENT, not EACCES. Rust's
                // create_dir_all only recurses on ENOENT - reporting EACCES
                // here aborts xcursor_sentinel's theme-directory setup.
                let parent = match path.rsplit_once('/') {
                    Some(("", _)) => "/",
                    Some((base, _)) => base,
                    None => "/",
                };
                if crate::vfs::resolve_directory(&cwd, parent).is_ok() {
                    errno(EACCES)
                } else {
                    errno(ENOENT)
                }
            }
        }
    }
}

pub(super) fn linux_unlinkat(dirfd: u64, path_pointer: u64, flags: u64) -> u64 {
    if flags & !AT_REMOVEDIR != 0 {
        return errno(EINVAL);
    }
    // POSIX shm lives in the synthetic /dev/shm namespace, not in the
    // scratch VFS; wlroots calls shm_unlink() on every buffer it allocates.
    if let Some(path) = user_string(path_pointer) {
        if let Ok(cwd) = dirfd_cwd(dirfd) {
            if let Ok(resolved) = resolve(&cwd, &path) {
                if let Some(name) = resolved.strip_prefix("/dev/shm/") {
                    return match linux_fd::shm_unlink(name) {
                        Ok(()) => 0,
                        Err(code) => errno(code),
                    };
                }
                // A stale bound socket node: the registry is the only state.
                if linux_fd::listener_unlink(resolved.as_bytes()) {
                    return 0;
                }
            }
        }
    }
    let (cwd, path) = match scratch_resolved(dirfd, path_pointer) {
        Ok(pair) => pair,
        Err(code) => return errno(code),
    };
    let result = if flags & AT_REMOVEDIR != 0 {
        crate::vfs::rmdir(&cwd, &path, scheduler::cwd_in_use)
    } else {
        crate::vfs::unlink(&cwd, &path)
    };
    if result.is_ok() {
        0
    } else {
        // A failed removal here means the target is missing (the write
        // permission was already checked by scratch_resolved); callers such
        // as OpenRC's shutdown loop expect the POSIX ENOENT.
        errno(ENOENT)
    }
}

pub(super) fn linux_renameat(
    old_dirfd: u64,
    old_pointer: u64,
    new_dirfd: u64,
    new_pointer: u64,
    flags: u64,
) -> u64 {
    if flags & !(RENAME_NOREPLACE | 2) != 0 || flags & 2 != 0 {
        return errno(ENOSYS);
    }
    let (_, old_path) = match scratch_resolved(old_dirfd, old_pointer) {
        Ok(pair) => pair,
        Err(code) => return errno(code),
    };
    let (_, new_path) = match scratch_resolved(new_dirfd, new_pointer) {
        Ok(pair) => pair,
        Err(code) => return errno(code),
    };
    let result = if flags & RENAME_NOREPLACE != 0 {
        crate::vfs::rename("/", &old_path, &new_path, scheduler::cwd_in_use)
    } else {
        crate::vfs::replace("/", &old_path, &new_path)
    };
    if result.is_ok() {
        0
    } else {
        errno(EACCES)
    }
}

pub(super) fn linux_chdir(path_ptr: u64) -> u64 {
    if scheduler::current_task_capability_mode() {
        return errno(EPERM);
    }
    let Some(path) = user_string(path_ptr) else {
        return errno(EFAULT);
    };
    let cwd = scheduler::current_task_cwd();
    let Ok(resolved) = resolve_directory(&cwd, &path) else {
        return errno(ENOENT);
    };
    if !scheduler::current_read_path_allowed(&resolved) {
        return errno(EACCES);
    }
    if scheduler::set_current_task_cwd(resolved) {
        0
    } else {
        errno(EACCES)
    }
}

/// glibc wrappers that take an `int` dirfd pass a zero-extended 32-bit
/// value, while direct syscalls sign-extend it: normalize both spellings
/// before comparing with AT_FDCWD.
fn normalized_dirfd(dirfd: u64) -> i64 {
    (dirfd as u32 as i32) as i64
}

/// Resolves `dirfd` to a working directory: `AT_FDCWD` uses the process cwd,
/// a directory descriptor uses its own path, anything else is `EBADF`.
pub(super) fn dirfd_cwd(dirfd: u64) -> Result<alloc::string::String, u64> {
    let dirfd = normalized_dirfd(dirfd);
    if dirfd == AT_FDCWD {
        if scheduler::current_task_capability_mode() {
            return Err(errno(EPERM));
        }
        return Ok(scheduler::current_task_cwd());
    }
    linux_fd::directory_path(scheduler::current_task_id(), dirfd as u64).ok_or_else(|| errno(EBADF))
}

/// Copies a NUL-terminated user string (bounded to 255 bytes).
pub(super) fn user_string(pointer: u64) -> Option<alloc::string::String> {
    let mut bytes = alloc::vec::Vec::new();
    for index in 0..4096u64 {
        let mut byte = [0_u8; 1];
        user_memory::copy_from_user(pointer.wrapping_add(index), &mut byte).ok()?;
        if byte[0] == 0 {
            break;
        }
        bytes.push(byte[0]);
    }
    core::str::from_utf8(&bytes)
        .ok()
        .map(alloc::string::String::from)
}

/// Copies a `char *const argv[]`/`envp[]` array: up to 64 NUL-terminated
/// strings, bounded like `user_string`. A null pointer means an empty array.
pub(super) fn user_string_array(pointer: u64) -> Option<Vec<Vec<u8>>> {
    /// Linux allows large environments; the old 64-entry cap made `execve`
    /// fail with `EFAULT` for any command whose environment grew past it
    /// (busybox `cp` after OpenRC exported its variables).
    const MAX_ENTRIES: u64 = 1024;
    /// Total bytes of all strings, so a hostile array cannot exhaust the heap.
    const MAX_BYTES: usize = 256 * 1024;
    let mut result = Vec::new();
    let mut total = 0usize;
    if pointer == 0 {
        return Some(result);
    }
    for index in 0..MAX_ENTRIES {
        let mut raw = [0_u8; 8];
        user_memory::copy_from_user(pointer.wrapping_add(index * 8), &mut raw).ok()?;
        let entry = u64::from_le_bytes(raw);
        if entry == 0 {
            return Some(result);
        }
        let text = user_string(entry)?.into_bytes();
        total = total.checked_add(text.len() + 1)?;
        if total > MAX_BYTES {
            return None;
        }
        result.push(text);
    }
    None
}

pub(super) fn linux_pread(fd: u64, buffer: u64, count: u64, offset: u64) -> u64 {
    let count = (count as usize).min(1 << 20);
    let mut bytes = alloc::vec![0_u8; count];
    let task = scheduler::current_task_id();
    match linux_fd::pread(task, fd, offset, &mut bytes) {
        Ok(read) => {
            if user_memory::copy_to_user(&bytes[..read], buffer).is_err() {
                return errno(EFAULT);
            }
            read as u64
        }
        Err(code) => errno(code),
    }
}

pub(super) fn linux_pwrite(fd: u64, buffer: u64, count: u64, offset: u64) -> u64 {
    let count = (count as usize).min(1 << 20);
    let mut bytes = alloc::vec![0_u8; count];
    if user_memory::copy_from_user(buffer, &mut bytes).is_err() {
        return errno(EFAULT);
    }
    match linux_fd::pwrite(scheduler::current_task_id(), fd, offset, &bytes) {
        Ok(written) => written as u64,
        Err(code) => errno(code),
    }
}

/// `mount(2)`. The kernel has no mountable block filesystems in the Linux
/// view: `proc`/`sysfs`/`devtmpfs`/`cgroup*` are synthetic and answered from
/// the kernel tables, and `tmpfs` becomes a `ramfs` backend inside the
/// writable service subtrees. Flags are accepted and ignored.
pub(super) fn linux_mount(source: u64, target: u64, filesystem: u64, flags: u64) -> u64 {
    if scheduler::current_task_capability_mode() {
        return errno(EPERM);
    }
    let _ = source;
    let Some(target) = user_string(target) else {
        return errno(EFAULT);
    };
    let filesystem = if filesystem == 0 {
        String::new()
    } else {
        match user_string(filesystem) {
            Some(name) => name,
            None => return errno(EFAULT),
        }
    };
    // Zygote marks the root mount private with `mount("rootfs", "/", NULL,
    // MS_SLAVE|MS_REC)`. There is one mount namespace, so propagation flags
    // are a no-op; do not turn this into a real ramfs mount over "/".
    const MS_REC: u64 = 1 << 14;
    const MS_SLAVE: u64 = 1 << 18;
    if filesystem.is_empty() && target == "/" && flags & (MS_SLAVE | MS_REC) != 0 {
        return 0;
    }
    match filesystem.as_str() {
        "proc" | "sysfs" | "devtmpfs" | "devpts" | "cgroup" | "cgroup2" | "securityfs"
        | "debugfs" | "tracefs" | "mqueue" | "efivarfs" | "fusectl" | "configfs" => 0,
        "tmpfs" | "ramfs" => {
            let Ok(resolved) = resolve("/", &target) else {
                return errno(ENOENT);
            };
            if !scheduler::linux_write_allowed(&resolved) {
                // Read-only system trees cannot be shadowed; accept the mount
                // as a no-op when the directory exists (Zygote's init override).
                return match crate::vfs::resolve_directory("/", &resolved) {
                    Ok(_) => 0,
                    Err(()) => errno(ENOENT),
                };
            }
            // Zygote mounts tmpfs over data/storage directories that vold and
            // init would have created. The kernel keeps the existing ramfs
            // contents (data isolation is unnecessary in this bring-up), but
            // creates missing target directories so the mount succeeds.
            let mut current = String::new();
            for component in resolved.split('/').filter(|part| !part.is_empty()) {
                current.push('/');
                current.push_str(component);
                if crate::vfs::resolve_directory("/", &current).is_err() {
                    let _ = crate::vfs::mkdir("/", &current);
                }
            }
            if crate::vfs::resolve_directory("/", &resolved).is_ok() {
                0
            } else {
                errno(ENOENT)
            }
        }
        // Bind mounts (`mount(source, target, NULL, MS_BIND, NULL)`) keep the
        // existing directory; the Linux view has one shared tree.
        "" => {
            let Ok(resolved) = resolve("/", &target) else {
                return errno(ENOENT);
            };
            match crate::vfs::resolve_directory("/", &resolved) {
                Ok(_) => 0,
                Err(()) => errno(ENOENT),
            }
        }
        _ => errno(EINVAL),
    }
}

/// `unshare(2)`: only CLONE_NEWNS is accepted, and it is a no-op. The
/// personality has a single mount namespace shared by every task, so there is
/// nothing to detach; Zygote aborts the boot if this call fails, and the
/// subsequent MS_SLAVE remount is likewise a no-op.
pub(super) fn linux_unshare(flags: u64) -> u64 {
    const CLONE_NEWNS: u64 = 0x0002_0000;
    if flags == CLONE_NEWNS {
        0
    } else {
        errno(EINVAL)
    }
}

/// `umount2(2)`: synthetic mounts are permanent and the kernel never wants a
/// Linux task to detach the root, so this is an idempotent success for a path
/// that resolves and `ENOENT` otherwise.
pub(super) fn linux_umount(target: u64, _flags: u64) -> u64 {
    if scheduler::current_task_capability_mode() {
        return errno(EPERM);
    }
    let Some(target) = user_string(target) else {
        return errno(EFAULT);
    };
    match resolve("/", &target) {
        Ok(_) => 0,
        Err(()) => errno(ENOENT),
    }
}

/// Linux `sysinfo(2)`. The booting init only needs a plausible structure,
/// but reporting real frame counts makes it useful to tests and health
/// tooling instead of a zeroed lie. `mem_unit` stays 1, so all sizes are
/// bytes. `sharedram`, swap and high memory are zero: the kernel has no
/// swap and keeps all managed RAM in one zone.
#[repr(C)]
struct LinuxSysinfo {
    uptime: i64,
    loads: [u64; 3],
    totalram: u64,
    freeram: u64,
    sharedram: u64,
    bufferram: u64,
    totalswap: u64,
    freeswap: u64,
    procs: u16,
    pad: u16,
    pad2: u32,
    totalhigh: u64,
    freehigh: u64,
    mem_unit: u32,
}

const _: () = assert!(core::mem::size_of::<LinuxSysinfo>() == 112);

pub(super) fn linux_sysinfo(pointer: u64) -> u64 {
    if pointer == 0 {
        return errno(EFAULT);
    }
    let page_size = crate::memory::PAGE_SIZE as u64;
    let total = crate::frame_allocator::total_pages() as u64 * page_size;
    let free = crate::frame_allocator::free_pages() as u64 * page_size;
    let info = LinuxSysinfo {
        uptime: 0,
        loads: [0; 3],
        totalram: total,
        freeram: free,
        sharedram: 0,
        bufferram: 0,
        totalswap: 0,
        freeswap: 0,
        procs: 0,
        pad: 0,
        pad2: 0,
        totalhigh: 0,
        freehigh: 0,
        mem_unit: 1,
    };
    let bytes = unsafe {
        core::slice::from_raw_parts(
            (&info as *const LinuxSysinfo).cast::<u8>(),
            core::mem::size_of::<LinuxSysinfo>(),
        )
    };
    match user_memory::copy_to_user(bytes, pointer) {
        Ok(()) => 0,
        Err(_) => errno(EFAULT),
    }
}

/// Zero-fills a user structure for the calls whose values do not matter to a
/// booting init (`getrusage`, `statfs`). A null pointer is a no-op, matching
/// the kernel's tolerance for optional outputs.
pub(super) fn linux_zero_struct(pointer: u64, length: usize) -> u64 {
    if pointer == 0 {
        return 0;
    }
    let bytes = alloc::vec![0_u8; length];
    if user_memory::copy_to_user(&bytes, pointer).is_err() {
        return errno(EFAULT);
    }
    0
}
