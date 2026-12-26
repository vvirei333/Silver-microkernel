//! Ring3 entry (`enter_ring3` via iretq, argument in rdi) and the kernel
//! syscall dispatcher for both personalities: native Silver numbers and
//! the lean Linux x86_64 shim. Split out of `main.rs` (see
//! `docs/ARCH_MAP.md`); target home `kernel/bsd/linux_abi` (Linux side)
//! plus the native dispatch in `kernel/mach/syscall.rs` once the shared
//! kernel binary exists.

use crate::interrupts::{
    halt_forever, install_user_tables, rdmsr, wrmsr, GDT, LINUX_PERSONALITY, TSS, UCODE_R3,
    UDATA_R3, USER_RSP,
};
use crate::serial;
use crate::serial::{putc, write_hex, write_str, write_u64};
use crate::{getc, LINUX_BRK_CUR, LINUX_MMAP_CUR, LINUX_WINDOW_END};
use core::sync::atomic::{AtomicU64, Ordering};

#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct SyscallFrame {
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub rcx: u64,
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub rbp: u64,
    pub rbx: u64,
    /// RAX at syscall entry (the syscall number before dispatch).
    pub rax: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct Ring3Context {
    pub frame: SyscallFrame,
    pub rsp: u64,
}

impl Ring3Context {
    unsafe fn capture(frame: *const SyscallFrame) -> Option<Self> {
        if frame.is_null() {
            return None;
        }
        let frame = core::ptr::read(frame);
        let rsp = core::ptr::read_volatile(core::ptr::addr_of!(USER_RSP));
        if rsp < 0x10000 || rsp >= 0x0000_8000_0000_0000 || frame.rcx >= 0x0000_8000_0000_0000 {
            return None;
        }
        Some(Self { frame, rsp })
    }
}

extern "C" {
    fn restore_ring3_context(frame: *const SyscallFrame, user_rsp: u64) -> !;
}

#[allow(dead_code)] // called by the scheduler after it selects a task
pub(crate) unsafe fn restore_ring3(context: Ring3Context) -> ! {
    restore_ring3_context(&context.frame, context.rsp)
}

// Unsupported Linux syscall diagnostics are emitted once per number. A
// userspace retry loop must not turn a useful error into an unbounded UART
// flood that hides the actual boot trace.
static UNSUPPORTED_LINUX_SYSCALLS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

fn linux_unavailable_process_syscall(number: u64, name: &str) -> u64 {
    let first = usize::try_from(number)
        .ok()
        .filter(|&n| n < 512)
        .map(|n| {
            let mask = 1u64 << (n % 64);
            UNSUPPORTED_LINUX_SYSCALLS[n / 64].fetch_or(mask, Ordering::Relaxed) & mask == 0
        })
        .unwrap_or(true);
    if first {
        write_str("[linux] unavailable process syscall=");
        write_u64(number);
        write_str(" name=");
        for byte in name.bytes() {
            putc(byte);
        }
        #[cfg(silver_limine)]
        if let Some(task) = crate::tasks::current_info() {
            write_str(" pid=");
            write_u64(task.pid as u64);
        }
        write_str(" reason=no-task-context\r\n");
    }
    (-38i64) as u64 // ENOSYS; never fabricate a child PID.
}

#[cfg(silver_limine)]
static mut LINUX_FDS: [Option<&'static [u8]>; 12] = [None; 12];
static mut LINUX_FD_MODES: [u32; 12] = [0; 12];
#[cfg(silver_limine)]
static mut LINUX_FD_OFFSETS: [u64; 12] = [0; 12];
#[cfg(silver_limine)]
static mut LINUX_FD_PATHS: [[u8; 128]; 12] = [[0; 128]; 12];
#[cfg(silver_limine)]
static mut LINUX_FD_PATH_LEN: [usize; 12] = [0; 12];
#[cfg(silver_limine)]
static mut LINUX_FD_WRITABLE: [bool; 12] = [false; 12];
#[cfg(silver_limine)]
static mut LINUX_FD_RUN_NODE: [u8; 12] = [0; 12];

#[cfg(silver_limine)]
fn linux_resolve_at(dirfd: u64, path: &[u8]) -> Option<([u8; 256], usize)> {
    let mut resolved = [0u8; 256];
    if path.first() == Some(&b'/') {
        let len = path.len().min(resolved.len());
        resolved[..len].copy_from_slice(&path[..len]);
        return Some((resolved, len));
    }
    let base = if dirfd == (-100i64) as u64 {
        &[][..]
    } else {
        let fd = usize::try_from(dirfd).ok()?;
        if fd >= 12 {
            return None;
        }
        let len = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_FD_PATH_LEN[fd])) }.min(128);
        unsafe {
            core::slice::from_raw_parts(core::ptr::addr_of!(LINUX_FD_PATHS[fd]) as *const u8, len)
        }
    };
    let base = base.strip_prefix(b"/").unwrap_or(base);
    let mut len = 0;
    if !base.is_empty() {
        let count = base.len().min(resolved.len());
        resolved[..count].copy_from_slice(&base[..count]);
        len = count;
        if len < resolved.len() {
            resolved[len] = b'/';
            len += 1;
        }
    }
    let count = path.len().min(resolved.len().saturating_sub(len));
    resolved[len..len + count].copy_from_slice(&path[..count]);
    len += count;
    Some((resolved, len))
}

unsafe fn linux_write_stat(dst: u64, inode: u64, mode: u32, size: u64) {
    let out = dst as *mut u8;
    core::ptr::write_bytes(out, 0, 144);
    // Linux x86_64 struct stat (144 bytes): dev@0, ino@8, nlink@16,
    // mode@24, uid@28, gid@32, rdev@40, size@48, blksize@56, blocks@64.
    core::ptr::write_volatile(out.add(0) as *mut u64, 1);
    core::ptr::write_volatile(out.add(8) as *mut u64, inode);
    core::ptr::write_volatile(out.add(16) as *mut u64, 1);
    core::ptr::write_volatile(out.add(24) as *mut u32, mode);
    core::ptr::write_volatile(out.add(48) as *mut i64, size as i64);
    core::ptr::write_volatile(out.add(56) as *mut i64, 4096);
    core::ptr::write_volatile(out.add(64) as *mut i64, ((size + 511) / 512) as i64);
}

#[cfg(silver_limine)]
fn linux_read_cstr(address: u64) -> Option<&'static [u8]> {
    if address == 0 {
        return None;
    }
    let bytes = unsafe { core::slice::from_raw_parts(address as *const u8, 256) };
    let end = bytes.iter().position(|byte| *byte == 0)?;
    Some(unsafe { core::slice::from_raw_parts(address as *const u8, end) })
}

#[cfg(silver_limine)]
fn linux_ramfs_error(error: crate::ramfs::Error) -> u64 {
    let errno = match error {
        crate::ramfs::Error::NotFound => 2,
        crate::ramfs::Error::Exists => 17,
        crate::ramfs::Error::NotDirectory => 20,
        crate::ramfs::Error::IsDirectory => 21,
        crate::ramfs::Error::NoSpace => 28,
        crate::ramfs::Error::Invalid => 22,
    };
    (-(errno as i64)) as u64
}

#[cfg(silver_limine)]
fn linux_is_run_path(path: &[u8]) -> bool {
    path == b"/run" || path.starts_with(b"/run/") || path == b"run" || path.starts_with(b"run/")
}

#[cfg(silver_limine)]
fn linux_install_fd(
    path: &[u8],
    data: &'static [u8],
    mode: u32,
    writable: bool,
    run_node: Option<usize>,
) -> Result<u64, u64> {
    if path.len() > 128 {
        return Err((-36i64) as u64);
    }
    let slots = unsafe { &mut *core::ptr::addr_of_mut!(LINUX_FDS) };
    let Some(fd) = (3..12).find(|&fd| slots[fd].is_none()) else {
        return Err((-24i64) as u64);
    };
    slots[fd] = Some(data);
    unsafe {
        core::ptr::write_bytes(
            core::ptr::addr_of_mut!(LINUX_FD_PATHS[fd]) as *mut u8,
            0,
            128,
        );
        core::ptr::copy_nonoverlapping(
            path.as_ptr(),
            core::ptr::addr_of_mut!(LINUX_FD_PATHS[fd]) as *mut u8,
            path.len(),
        );
        core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_PATH_LEN[fd]), path.len());
        core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_MODES[fd]), mode);
        core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_OFFSETS[fd]), 0);
        core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_WRITABLE[fd]), writable);
        core::ptr::write(
            core::ptr::addr_of_mut!(LINUX_FD_RUN_NODE[fd]),
            run_node.map_or(0, |node| (node + 1) as u8),
        );
    }
    Ok(fd as u64)
}

#[cfg(silver_limine)]
fn linux_open_path(path: &[u8], flags: u64) -> Result<u64, u64> {
    let access = flags & 3;
    if linux_is_run_path(path) {
        let is_directory = crate::ramfs::is_directory(path);
        if flags & 0x1_0000 != 0 && !is_directory {
            return Err((-20i64) as u64);
        }
        let node = if is_directory {
            crate::ramfs::open_directory(path).map_err(linux_ramfs_error)?
        } else {
            if access == 0 && flags & 0x200 != 0 {
                return Err((-13i64) as u64);
            }
            crate::ramfs::open(path, flags & 0x40 != 0, flags & 0x200 != 0)
                .map_err(linux_ramfs_error)?
        };
        let mode = crate::ramfs::mode(node).ok_or((-2i64) as u64)?;
        return linux_install_fd(path, &[], mode, access != 0, Some(node));
    }

    let is_directory = path == b"/";
    let (data, mode) = if is_directory {
        (&[][..], 0o040755)
    } else if path == b"/dev/null" {
        (&[][..], 0o020666)
    } else if let Some(data) = crate::linux_rootfs_file(path) {
        if access != 0 {
            return Err((-30i64) as u64);
        }
        (data, 0o100444)
    } else if crate::linux_rootfs_is_dir(path) {
        (&[][..], 0o040755)
    } else if flags & 0x40 != 0 {
        return Err((-30i64) as u64);
    } else {
        return Err((-2i64) as u64);
    };
    linux_install_fd(path, data, mode, path == b"/dev/null", None)
}

extern "C" {}

/// Enter ring3 at `entry` via `iretq`, with `arg` in `rdi` (the Silver
/// userspace `_start(argument)` convention). Never returns.
pub(crate) fn enter_ring3(entry: u64, arg: u64, linux_personality: bool, stack_override: u64) -> ! {
    install_user_tables();
    unsafe {
        core::ptr::write(
            core::ptr::addr_of_mut!(LINUX_PERSONALITY),
            linux_personality,
        )
    };
    unsafe {
        write_str("tss rsp0=");
        write_hex(core::ptr::read(
            (core::ptr::addr_of!(TSS) as *const u8).add(4) as *const u64,
        ));
        write_str(" gdt5=");
        write_hex(core::ptr::read(
            (core::ptr::addr_of!(GDT) as *const u64).add(5),
        ));
        write_str(" gdt6=");
        write_hex(core::ptr::read(
            (core::ptr::addr_of!(GDT) as *const u64).add(6),
        ));
        write_str("\r\n");
    }
    write_str("entering ring3 (iretq)...\r\n");
    let stack = if stack_override != 0 {
        stack_override
    } else {
        crate::USER_STACK_TOP
    };
    #[cfg(silver_limine)]
    if linux_personality {
        let _ = crate::tasks::initialize_linux_init(entry, arg, stack);
    }
    write_str("ring3 frame rip=");
    write_hex(entry);
    write_str(" rsp=");
    write_hex(stack);
    write_str(" cs=");
    write_hex(UCODE_R3);
    write_str(" ss=");
    write_hex(UDATA_R3);
    write_str("\r\n");
    unsafe {
        core::arch::asm!(
            "push {ss}",
            "push {rsp}",
            "push {flags}",
            "push {cs}",
            "push {rip}",
            "mov {arg}, rdi",
            "iretq",
            ss = in(reg) UDATA_R3,
            rsp = in(reg) stack,
            // IF=1, bit 1 set. IOPL remains zero: ring3 cannot execute port
            // I/O directly and must use the syscall console interface.
            flags = in(reg) 0x0202u64,
            cs = in(reg) UCODE_R3,
            rip = in(reg) entry,
            arg = in(reg) arg,
            options(nostack, noreturn),
        );
    }
}

/// Kernel side of the Silver syscall ABI on x86_64 (native numbers plus
/// the Linux personality shim). Called from the `syscall` entry stub.
#[no_mangle]
pub extern "C" fn syscall_dispatch(
    number: u64,
    a0: u64,
    a1: u64,
    a2: u64,
    a3: u64,
    a4: u64,
    a5: u64,
    frame: *const SyscallFrame,
) -> u64 {
    let Some(context) = (unsafe { Ring3Context::capture(frame) }) else {
        return (-14i64) as u64;
    };
    if context.frame.rdi != a0
        || context.frame.rsi != a1
        || context.frame.rdx != a2
        || context.frame.r10 != a3
        || context.frame.r8 != a4
        || context.frame.r9 != a5
    {
        return (-5i64) as u64;
    }
    // Linux x86_64 personality (the same idea as the AArch64 `linux_abi`
    // module, kept deliberately tiny here): only the numbers a first
    // Linux ELF needs. fd=1 write and exit; everything else fails closed
    // until the ported fd/VFS layer lands.
    let linux = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_PERSONALITY)) };
    if linux {
        #[cfg(feature = "linux-trace")]
        {
            write_str("[linux] syscall=");
            write_u64(number);
            write_str(" a0=");
            write_hex(a0);
            write_str(" a1=");
            write_hex(a1);
            write_str(" a2=");
            write_hex(a2);
            write_str(" a3=");
            write_hex(a3);
            write_str(" a4=");
            write_hex(a4);
            write_str(" a5=");
            write_hex(a5);
            write_str(" rip=");
            write_hex(context.frame.rcx);
            write_str(" rsp=");
            write_hex(context.rsp);
            #[cfg(silver_limine)]
            if let Some(task) = crate::tasks::current_info() {
                write_str(" pid=");
                write_u64(task.pid as u64);
                write_str(" parent=");
                write_u64(task.parent_pid as u64);
                write_str(" state=");
                write_u64(task.state as u64);
                write_str(" cr3=");
                write_hex(task.cr3);
                write_str(" kstack=");
                write_hex(task.kernel_stack_top);
                write_str(" aspace=");
                write_str(if task.owns_address_space {
                    "owned"
                } else {
                    "borrowed"
                });
                write_str(" ctx=");
                write_str(if task.has_context { "saved" } else { "missing" });
            }
            write_str("\r\n");
        }
        let result = (|| {
            match number {
                2 => {
                    let Some(path) = linux_read_cstr(a0) else {
                        return (-14i64) as u64;
                    };
                    write_str("[linux] open ");
                    for &byte in path {
                        putc(byte);
                    }
                    write_str("\r\n");
                    linux_open_path(path, a1).unwrap_or_else(|error| error)
                }
                257 => {
                    // openat(dirfd, path, flags, mode). This early rootfs shim
                    // resolves relative names against the saved directory path.
                    if a1 == 0 {
                        return (-14i64) as u64;
                    }
                    let Some(input) = linux_read_cstr(a1) else {
                        return (-14i64) as u64;
                    };
                    let Some((resolved, path_len)) = linux_resolve_at(a0, input) else {
                        return (-9i64) as u64;
                    };
                    let path = &resolved[..path_len];
                    write_str("[linux] openat ");
                    for &byte in path {
                        putc(byte);
                    }
                    write_str("\r\n");
                    linux_open_path(path, a2).unwrap_or_else(|error| error)
                }
                3 => {
                    let fd = a0 as usize;
                    if fd >= 12 {
                        return (-9i64) as u64;
                    }
                    let slots = unsafe { &mut *core::ptr::addr_of_mut!(LINUX_FDS) };
                    if slots[fd].is_none() {
                        return (-9i64) as u64;
                    }
                    slots[fd] = None;
                    unsafe {
                        core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_RUN_NODE[fd]), 0);
                        core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_WRITABLE[fd]), false);
                    }
                    2
                }
                8 => {
                    // lseek(fd, offset, whence), including negative relative
                    // offsets represented in two's complement.
                    let fd = a0 as usize;
                    if fd >= 12 {
                        return (-9i64) as u64;
                    }
                    let slots = unsafe { &*core::ptr::addr_of!(LINUX_FDS) };
                    let Some(data) = slots[fd] else {
                        return (-9i64) as u64;
                    };
                    let current = unsafe {
                        core::ptr::read(core::ptr::addr_of!(LINUX_FD_OFFSETS[fd])) as i64
                    };
                    let run_node =
                        unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_FD_RUN_NODE[fd])) };
                    let length = if run_node == 0 {
                        data.len()
                    } else {
                        crate::ramfs::len((run_node - 1) as usize).unwrap_or(0)
                    } as i64;
                    let base = match a2 {
                        0 => 0i64,
                        1 => current,
                        2 => length,
                        _ => return (-22i64) as u64,
                    };
                    let result = base.saturating_add(a1 as i64);
                    if result < 0 || result as usize > data.len() {
                        return (-22i64) as u64;
                    }
                    unsafe {
                        core::ptr::write(
                            core::ptr::addr_of_mut!(LINUX_FD_OFFSETS[fd]),
                            result as u64,
                        );
                    }
                    result as u64
                }
                4 | 5 | 6 => {
                    if a1 == 0 {
                        return (-14i64) as u64;
                    }
                    let slots = unsafe { &*core::ptr::addr_of!(LINUX_FDS) };
                    let modes = unsafe { &*core::ptr::addr_of!(LINUX_FD_MODES) };
                    let mode: u32 = if a0 <= 2 {
                        0o020666
                    } else {
                        *modes.get(a0 as usize).unwrap_or(&0o100444)
                    };
                    let (inode, size) = slots
                        .get(a0 as usize)
                        .and_then(|slot| *slot)
                        .map_or((a0 + 1, 0), |data| {
                            (data.as_ptr() as u64, data.len() as u64)
                        });
                    let run_node = if a0 < 12 {
                        unsafe {
                            core::ptr::read(core::ptr::addr_of!(LINUX_FD_RUN_NODE[a0 as usize]))
                        }
                    } else {
                        0
                    };
                    let (inode, mode, size) = if run_node == 0 {
                        (inode, mode, size)
                    } else {
                        let node = (run_node - 1) as usize;
                        (
                            node as u64 + 2,
                            crate::ramfs::mode(node).unwrap_or(0),
                            crate::ramfs::len(node).unwrap_or(0) as u64,
                        )
                    };
                    unsafe {
                        linux_write_stat(a1, inode, mode, size);
                    }
                    0
                }
                21 => {
                    let Some(path) = linux_read_cstr(a0) else {
                        return (-14i64) as u64;
                    };
                    if path == b"/"
                        || path == b"/dev/null"
                        || crate::linux_rootfs_file(path).is_some()
                        || crate::linux_rootfs_is_dir(path)
                    {
                        0
                    } else {
                        (-2i64) as u64
                    }
                }
                89 => {
                    if a1 == 0 {
                        return (-14i64) as u64;
                    }
                    let Some(path) = linux_read_cstr(a0) else {
                        return (-14i64) as u64;
                    };
                    if let Some(data) = crate::linux_rootfs_file(path) {
                        unsafe {
                            linux_write_stat(a1, data.as_ptr() as u64, 0o100444, data.len() as u64);
                        }
                        return 0;
                    }
                    if crate::linux_rootfs_is_dir(path) {
                        unsafe { linux_write_stat(a1, 1, 0o040755, 0) };
                        0
                    } else {
                        (-2i64) as u64
                    }
                }
                262 => {
                    if a2 == 0 {
                        return (-14i64) as u64;
                    }
                    let Some(input) = linux_read_cstr(a1) else {
                        return (-14i64) as u64;
                    };
                    let Some((resolved, path_len)) = linux_resolve_at(a0, input) else {
                        return (-9i64) as u64;
                    };
                    let path = &resolved[..path_len];
                    if linux_is_run_path(path) {
                        let Some((node, mode, size)) = crate::ramfs::stat(path) else {
                            return (-2i64) as u64;
                        };
                        unsafe { linux_write_stat(a2, node as u64 + 2, mode, size as u64) };
                        return 0;
                    }
                    if let Some(data) = crate::linux_rootfs_file(path) {
                        unsafe {
                            linux_write_stat(a2, data.as_ptr() as u64, 0o100444, data.len() as u64);
                        }
                        return 0;
                    }
                    if crate::linux_rootfs_is_dir(path) {
                        unsafe { linux_write_stat(a2, 1, 0o040755, 0) };
                        0
                    } else {
                        (-2i64) as u64
                    }
                }
                0 => {
                    let fd = a0 as usize;
                    if fd == 0 {
                        if a1 == 0 || a2 > 256 {
                            return (-14i64) as u64;
                        }
                        for i in 0..a2 as usize {
                            unsafe {
                                core::ptr::write_volatile((a1 as *mut u8).add(i), getc());
                            }
                        }
                        return a2;
                    }
                    if fd >= 12 || a1 == 0 {
                        return (-9i64) as u64;
                    }
                    let slots = unsafe { &*core::ptr::addr_of!(LINUX_FDS) };
                    let Some(data) = slots[fd] else {
                        return (-9i64) as u64;
                    };
                    let offset = unsafe {
                        core::ptr::read(core::ptr::addr_of!(LINUX_FD_OFFSETS[fd])) as usize
                    };
                    let run_node =
                        unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_FD_RUN_NODE[fd])) };
                    if run_node != 0 {
                        let mut buffer = [0u8; 4096];
                        let count = (a2 as usize).min(buffer.len());
                        let read = match crate::ramfs::read(
                            (run_node - 1) as usize,
                            offset,
                            &mut buffer[..count],
                        ) {
                            Ok(read) => read,
                            Err(error) => return linux_ramfs_error(error),
                        };
                        unsafe {
                            core::ptr::copy_nonoverlapping(buffer.as_ptr(), a1 as *mut u8, read);
                            core::ptr::write(
                                core::ptr::addr_of_mut!(LINUX_FD_OFFSETS[fd]),
                                (offset + read) as u64,
                            );
                        }
                        return read as u64;
                    }
                    let count = (a2 as usize).min(data.len().saturating_sub(offset));
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            data.as_ptr().add(offset),
                            a1 as *mut u8,
                            count,
                        );
                        core::ptr::write(
                            core::ptr::addr_of_mut!(LINUX_FD_OFFSETS[fd]),
                            (offset + count) as u64,
                        );
                    }
                    count as u64
                }
                17 => {
                    // pread64(fd, buf, count, offset): unlike read, this does
                    // not advance the descriptor cursor. Dynamic loaders use it
                    // while probing a newly opened shared object.
                    let fd = a0 as usize;
                    if fd >= 12 || a1 == 0 {
                        return (-9i64) as u64;
                    }
                    let slots = unsafe { &*core::ptr::addr_of!(LINUX_FDS) };
                    let Some(data) = slots[fd] else {
                        return (-9i64) as u64;
                    };
                    let offset = (a3 as usize).min(data.len());
                    let run_node =
                        unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_FD_RUN_NODE[fd])) };
                    if run_node != 0 {
                        let mut buffer = [0u8; 4096];
                        let count = (a2 as usize).min(buffer.len());
                        let read = match crate::ramfs::read(
                            (run_node - 1) as usize,
                            a3 as usize,
                            &mut buffer[..count],
                        ) {
                            Ok(read) => read,
                            Err(error) => return linux_ramfs_error(error),
                        };
                        unsafe {
                            core::ptr::copy_nonoverlapping(buffer.as_ptr(), a1 as *mut u8, read)
                        };
                        return read as u64;
                    }
                    let count = (a2 as usize).min(data.len().saturating_sub(offset));
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            data.as_ptr().add(offset),
                            a1 as *mut u8,
                            count,
                        );
                    }
                    count as u64
                }
                1 => {
                    // write(fd=a0, buf=a1, len=a2); stdout/stderr both go to
                    // the console at this stage (glibc fatal diagnostics use fd 2).
                    if a0 >= 3 && a0 < 12 {
                        let fd = a0 as usize;
                        let writable =
                            unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_FD_WRITABLE[fd])) };
                        if !writable || a1 == 0 {
                            return (-9i64) as u64;
                        }
                        let run_node =
                            unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_FD_RUN_NODE[fd])) };
                        if run_node == 0 {
                            let mode =
                                unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_FD_MODES[fd])) };
                            return if mode & 0o170000 == 0o020000 {
                                a2
                            } else {
                                (-9i64) as u64
                            };
                        }
                        let count = (a2 as usize).min(4096);
                        let mut input = [0u8; 4096];
                        for index in 0..count {
                            input[index] =
                                unsafe { core::ptr::read_volatile((a1 as *const u8).add(index)) };
                        }
                        let offset = unsafe {
                            core::ptr::read(core::ptr::addr_of!(LINUX_FD_OFFSETS[fd])) as usize
                        };
                        let written = match crate::ramfs::write(
                            (run_node - 1) as usize,
                            offset,
                            &input[..count],
                        ) {
                            Ok(written) => written,
                            Err(error) => return linux_ramfs_error(error),
                        };
                        unsafe {
                            core::ptr::write(
                                core::ptr::addr_of_mut!(LINUX_FD_OFFSETS[fd]),
                                (offset + written) as u64,
                            );
                        }
                        return written as u64;
                    }
                    if (a0 != 1 && a0 != 2) || a1 == 0 || a2 > 256 {
                        return u64::MAX;
                    }
                    for i in 0..a2 as usize {
                        putc(unsafe { core::ptr::read_volatile((a1 as *const u8).add(i)) });
                    }
                    a2
                }
                20 => {
                    // writev(fd=a0, iov=a1, iovcnt=a2): iovec pairs (ptr,len).
                    if (a0 != 1 && a0 != 2) || a1 == 0 || a2 > 16 {
                        return u64::MAX;
                    }
                    let mut total = 0u64;
                    for i in 0..a2 as usize {
                        let base = unsafe { (a1 as *const u8).add(i * 16) };
                        let ptr = unsafe { core::ptr::read_volatile(base as *const u64) };
                        let len = unsafe { core::ptr::read_volatile(base.add(8) as *const u64) };
                        if ptr == 0 || len > 4096 {
                            return u64::MAX;
                        }
                        for j in 0..len as usize {
                            putc(unsafe { core::ptr::read_volatile((ptr as *const u8).add(j)) });
                        }
                        total += len;
                    }
                    total
                }
                63 => {
                    // uname(struct utsname *a0): six 65-byte fields. The
                    // values mirror the AArch64 Linux personality identity.
                    if a0 == 0 {
                        return u64::MAX;
                    }
                    let mut uts = [0u8; 390];
                    let fields: [(usize, &[u8]); 4] = [
                        (0, b"Linux"),
                        (65, b"silver-pc"),
                        (130, b"6.6.0-silver"),
                        (260, b"x86_64"),
                    ];
                    for (off, text) in fields {
                        uts[off..off + text.len()].copy_from_slice(text);
                    }
                    for (i, &b) in uts.iter().enumerate() {
                        unsafe { core::ptr::write_volatile((a0 as *mut u8).add(i), b) };
                    }
                    0
                }
                158 => {
                    // arch_prctl: FS base is the one glibc TLS cannot live
                    // without — write the MSR directly (stage: no GS either).
                    match a0 {
                        0x1002 => {
                            wrmsr(0xC000_0100, a1);
                            0
                        }
                        0x1003 => {
                            if a1 == 0 {
                                return u64::MAX;
                            }
                            let fs_base = rdmsr(0xC000_0100);
                            unsafe { core::ptr::write_volatile(a1 as *mut u64, fs_base) };
                            0
                        }
                        _ => u64::MAX,
                    }
                }
                10 => 0, // mprotect: current early mappings are permissive 2 MiB pages.
                11 => 0, // munmap: arena remains mapped for the single early task.
                13 => 0, // rt_sigaction: signal delivery is not enabled yet.
                41 => {
                    // Give early OpenRC a disposable socket descriptor so its
                    // capability probes can finish. Networking is not wired yet;
                    // later socket operations still return EAFNOSUPPORT.
                    let slots = unsafe { &mut *core::ptr::addr_of_mut!(LINUX_FDS) };
                    let Some(fd) = (3..12).find(|&fd| slots[fd].is_none()) else {
                        return (-24i64) as u64;
                    };
                    slots[fd] = Some(&[][..]);
                    unsafe {
                        core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_MODES[fd]), 0o140777);
                    }
                    unsafe {
                        core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_OFFSETS[fd]), 0);
                    }
                    fd as u64
                }
                42 | 43 | 44 | 45 | 46 | 47 | 48 | 49 | 50 | 51 | 52 | 53 => (-97i64) as u64,
                58 => linux_unavailable_process_syscall(number, "vfork"),
                59 => {
                    // execve is kept explicit while process creation is absent;
                    // report the attempted program so the serial boot trace names
                    // the next userspace boundary instead of silently failing.
                    let Some(path) = linux_read_cstr(a0) else {
                        return (-14i64) as u64;
                    };
                    {
                        write_str("[linux] execve ");
                        for &byte in path {
                            putc(byte);
                        }
                        write_str("\r\n");
                    }
                    if crate::linux_execve(path) {
                        0
                    } else {
                        (-2i64) as u64
                    }
                }
                96 => 0, // gettimeofday: return the zero boot epoch for the legacy ABI.
                228 => {
                    // clock_gettime(clockid, timespec*) -> deterministic boot time.
                    if a1 == 0 {
                        return (-14i64) as u64;
                    }
                    unsafe {
                        core::ptr::write_bytes(a1 as *mut u8, 0, 16);
                    }
                    0
                }
                16 => 0, // ioctl: early console and /dev/null operations are no-ops.
                72 => {
                    // fcntl: BusyBox uses descriptor flags while preparing the
                    // inittab streams. Keep close-on-exec state local to this
                    // single task and accept the common flag operations.
                    match a1 {
                        0 | 1030 => {
                            let source = a0 as usize;
                            if source >= 12 {
                                return (-9i64) as u64;
                            }
                            let current = unsafe { &*core::ptr::addr_of!(LINUX_FDS) }[source];
                            if current.is_none() {
                                return (-9i64) as u64;
                            }
                            let start = (a2 as usize).max(3).min(12);
                            let slots = unsafe { &mut *core::ptr::addr_of_mut!(LINUX_FDS) };
                            let Some(target) = (start..12).find(|&fd| slots[fd].is_none()) else {
                                return (-24i64) as u64;
                            };
                            slots[target] = current;
                            unsafe {
                                core::ptr::write(
                                    core::ptr::addr_of_mut!(LINUX_FD_MODES[target]),
                                    core::ptr::read(core::ptr::addr_of!(LINUX_FD_MODES[source])),
                                );
                            }
                            unsafe {
                                core::ptr::write(
                                    core::ptr::addr_of_mut!(LINUX_FD_OFFSETS[target]),
                                    core::ptr::read(core::ptr::addr_of!(LINUX_FD_OFFSETS[source])),
                                );
                                core::ptr::write(
                                    core::ptr::addr_of_mut!(LINUX_FD_RUN_NODE[target]),
                                    core::ptr::read(core::ptr::addr_of!(LINUX_FD_RUN_NODE[source])),
                                );
                                core::ptr::write(
                                    core::ptr::addr_of_mut!(LINUX_FD_WRITABLE[target]),
                                    core::ptr::read(core::ptr::addr_of!(LINUX_FD_WRITABLE[source])),
                                );
                            }
                            target as u64
                        }
                        1 => 0, // F_GETFD
                        2 => 0, // F_SETFD
                        3 => 0, // F_GETFL
                        4 => 0, // F_SETFL
                        _ => (-22i64) as u64,
                    }
                }
                80 => 0, // chdir: the tar root is the only supported working directory.
                14 => {
                    // rt_sigprocmask(how, set, oldset, sigsetsize); no signals
                    // are delivered yet, but libc expects an empty mask to work.
                    if a3 != 8 {
                        return (-22i64) as u64;
                    }
                    0
                }
                34 => {
                    // pause(): there is no signal scheduler in the single-task
                    // bring-up personality. Stop in the kernel instead of
                    // returning ENOSYS and letting musl execute its ring3 hlt
                    // fallback.
                    halt_forever()
                }
                35 => {
                    // nanosleep: deterministic single-task early boot; do not
                    // block the only CPU while timer/scheduler support is absent.
                    if a1 != 0 {
                        unsafe {
                            core::ptr::write_volatile(a1 as *mut u64, 0);
                        }
                    }
                    0
                }
                169 => {
                    // gettimeofday(tv, tz); report a stable boot-time epoch.
                    if a0 != 0 {
                        unsafe {
                            core::ptr::write_volatile(a0 as *mut i64, 0);
                            core::ptr::write_volatile((a0 as *mut i64).add(1), 0);
                        }
                    }
                    0
                }
                24 => 0, // sched_yield: single runnable task.
                22 => {
                    // pipe(int fd[2]): provide two console-backed descriptors for
                    // early OpenRC logging and dependency processing.
                    if a0 == 0 {
                        return (-14i64) as u64;
                    }
                    let slots = unsafe { &mut *core::ptr::addr_of_mut!(LINUX_FDS) };
                    let Some(read_fd) = (3..12).find(|&fd| slots[fd].is_none()) else {
                        return (-24i64) as u64;
                    };
                    slots[read_fd] = Some(&[][..]);
                    let Some(write_fd) = ((read_fd + 1)..12).find(|&fd| slots[fd].is_none()) else {
                        slots[read_fd] = None;
                        return (-24i64) as u64;
                    };
                    slots[write_fd] = Some(&[][..]);
                    unsafe {
                        core::ptr::write_volatile(a0 as *mut u32, read_fd as u32);
                        core::ptr::write_volatile((a0 as *mut u32).add(1), write_fd as u32);
                    }
                    0
                }
                39 => 1,  // getpid
                112 => 1, // getppid: the single initial task has the kernel as parent.
                102 => 0, // getuid
                104 => 0, // getgid
                107 => 0, // geteuid
                108 => 0, // getegid
                186 => 1, // gettid
                201 => 0, // time: epoch unavailable in this boot slice.
                202 => 0, // futex: one task; no wait queue yet.
                83 => {
                    let Some(path) = linux_read_cstr(a0) else {
                        return (-14i64) as u64;
                    };
                    if !linux_is_run_path(path) {
                        return (-30i64) as u64;
                    }
                    match crate::ramfs::mkdir(path, a1 as u32) {
                        Ok(()) => 0,
                        Err(error) => linux_ramfs_error(error),
                    }
                }
                258 => {
                    let Some(input) = linux_read_cstr(a1) else {
                        return (-14i64) as u64;
                    };
                    let Some((resolved, path_len)) = linux_resolve_at(a0, input) else {
                        return (-9i64) as u64;
                    };
                    let path = &resolved[..path_len];
                    if !linux_is_run_path(path) {
                        return (-30i64) as u64;
                    }
                    match crate::ramfs::mkdir(path, a2 as u32) {
                        Ok(()) => 0,
                        Err(error) => linux_ramfs_error(error),
                    }
                }
                91 => {
                    let fd = a0 as usize;
                    if fd >= 12 {
                        return (-9i64) as u64;
                    }
                    let run_node =
                        unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_FD_RUN_NODE[fd])) };
                    if run_node == 0 {
                        return (-30i64) as u64;
                    }
                    crate::ramfs::chmod_node((run_node - 1) as usize, a1 as u32)
                        .map_or_else(linux_ramfs_error, |_| 0)
                }
                268 | 452 => {
                    let Some(input) = linux_read_cstr(a1) else {
                        return (-14i64) as u64;
                    };
                    let Some((resolved, path_len)) = linux_resolve_at(a0, input) else {
                        return (-9i64) as u64;
                    };
                    let path = &resolved[..path_len];
                    if !linux_is_run_path(path) {
                        return (-30i64) as u64;
                    }
                    crate::ramfs::chmod(path, a2 as u32).map_or_else(linux_ramfs_error, |_| 0)
                }
                56 => linux_unavailable_process_syscall(number, "clone"),
                57 => linux_unavailable_process_syscall(number, "fork"),
                61 => (-10i64) as u64, // ECHILD: no child exists in this task model.
                217 => {
                    // getdents64: expose the small set of directory entries
                    // OpenRC needs while the rootfs tar remains read-only.
                    let fd = a0 as usize;
                    if fd >= 12 || a1 == 0 || a2 < 24 {
                        return (-9i64) as u64;
                    }
                    let len =
                        unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_FD_PATH_LEN[fd])) };
                    let path = unsafe {
                        core::slice::from_raw_parts(
                            core::ptr::addr_of!(LINUX_FD_PATHS[fd]) as *const u8,
                            len,
                        )
                    };
                    let run_node =
                        unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_FD_RUN_NODE[fd])) };
                    if run_node != 0 {
                        if crate::ramfs::kind((run_node - 1) as usize) != Some(1) {
                            return (-20i64) as u64;
                        }
                        let mut out = 0usize;
                        let mut cursor = unsafe {
                            core::ptr::read(core::ptr::addr_of!(LINUX_FD_OFFSETS[fd])) as usize
                        };
                        loop {
                            let Some(entry) = crate::ramfs::next_child(path, cursor) else {
                                break;
                            };
                            let reclen = (19 + entry.name_len + 1 + 7) & !7;
                            if out + reclen > a2 as usize {
                                break;
                            }
                            unsafe {
                                let dst = (a1 as *mut u8).add(out);
                                core::ptr::write_bytes(dst, 0, reclen);
                                core::ptr::write_volatile(dst as *mut u64, entry.node as u64 + 2);
                                core::ptr::write_volatile(
                                    dst.add(8) as *mut i64,
                                    entry.node as i64,
                                );
                                core::ptr::write_volatile(dst.add(16) as *mut u16, reclen as u16);
                                core::ptr::write_volatile(
                                    dst.add(18),
                                    if entry.kind == 1 { 4 } else { 8 },
                                );
                                core::ptr::copy_nonoverlapping(
                                    entry.name.as_ptr(),
                                    dst.add(19),
                                    entry.name_len,
                                );
                                core::ptr::write(
                                    core::ptr::addr_of_mut!(LINUX_FD_OFFSETS[fd]),
                                    entry.node as u64,
                                );
                            }
                            cursor = entry.node;
                            out += reclen;
                        }
                        return out as u64;
                    }
                    let entries: &[&[u8]] =
                        if path.ends_with(b"/etc/runlevels") || path == b"/etc/runlevels" {
                            &[b"sysinit", b"boot", b"default", b"shutdown"]
                        } else if path.ends_with(b"/run/openrc") || path == b"/run/openrc" {
                            &[b"deptree", b"depconfig", b"softlevel", b"krunlevel"]
                        } else {
                            &[b".", b".."]
                        };
                    let mut out = 0usize;
                    let pos = unsafe {
                        core::ptr::read(core::ptr::addr_of!(LINUX_FD_OFFSETS[fd])) as usize
                    };
                    for (index, name) in entries.iter().enumerate().skip(pos) {
                        let reclen = (19 + name.len() + 1 + 7) & !7;
                        if out + reclen > a2 as usize {
                            break;
                        }
                        unsafe {
                            let dst = (a1 as *mut u8).add(out);
                            core::ptr::write_bytes(dst, 0, reclen);
                            core::ptr::write_volatile(dst as *mut u64, (index + 1) as u64);
                            core::ptr::write_volatile(dst.add(16) as *mut u16, reclen as u16);
                            core::ptr::copy_nonoverlapping(name.as_ptr(), dst.add(19), name.len());
                            core::ptr::write_volatile(
                                core::ptr::addr_of_mut!(LINUX_FD_OFFSETS[fd]),
                                (index + 1) as u64,
                            );
                        }
                        out += reclen;
                    }
                    out as u64
                }
                273 | 293 | 302 | 334 => 0,
                218 => 0, // set_tid_address
                60 | 231 => {
                    write_str("[linux] exit status=");
                    write_u64(a0);
                    write_str("\r\n");
                    halt_forever()
                }
                9 => {
                    // mmap(addr=a0 hint ignored, len=a1, prot, flags, fd, off):
                    // bump-allocate inside the loaded image window. The stage
                    // loader maps one 2 MiB window, so that is the arena.
                    let len = (a1 + 0xFFF) & !0xFFF;
                    let bump = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_MMAP_CUR)) };
                    let end = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_WINDOW_END)) };
                    let fixed = a0 != 0 && (a3 & 0x10) != 0;
                    let cur = if fixed { a0 } else { bump };
                    if a1 == 0 || cur + len > end || cur == 0 {
                        return u64::MAX;
                    }
                    // Linux guarantees zero-filled fresh mappings; the pool
                    // arena holds stale ELF bytes until we clear them.
                    unsafe {
                        core::ptr::write_bytes(cur as *mut u8, 0, len as usize);
                    }
                    // File backed mappings are needed by OpenRC after exec: the
                    // dynamic loader opens librc.so and expects mmap to expose
                    // its bytes. Anonymous mappings retain the zero-fill path.
                    if a4 < 12 {
                        let slots = unsafe { &*core::ptr::addr_of!(LINUX_FDS) };
                        if let Some(data) = slots[a4 as usize] {
                            // ELF PT_LOAD entries can start partway through a
                            // page. Linux maps from the page-aligned file offset
                            // and places those bytes at the start of the aligned
                            // virtual page, leaving the prefix before p_vaddr
                            // backed by the preceding file bytes.
                            let page_off = (a5 as usize) & !0xfff;
                            let prefix = (a5 as usize) - page_off;
                            let start = page_off.min(data.len());
                            let count = (len as usize)
                                .saturating_sub(prefix)
                                .min(data.len() - start);
                            if count != 0 {
                                unsafe {
                                    core::ptr::copy_nonoverlapping(
                                        data.as_ptr().add(start),
                                        (cur as *mut u8).add(prefix),
                                        count,
                                    );
                                }
                            }
                        }
                    }
                    if !fixed {
                        unsafe {
                            core::ptr::write(core::ptr::addr_of_mut!(LINUX_MMAP_CUR), cur + len);
                        }
                    }
                    cur
                }
                // These operations are not implemented by this experimental
                // single-task loader. Fail closed rather than report success.
                12 => {
                    // brk(addr=a0): 0 queries; shrinking/growing inside the
                    // window just moves the break (pages already present).
                    let cur = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_BRK_CUR)) };
                    let end = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_WINDOW_END)) };
                    if a0 != 0 && a0 >= cur.saturating_sub(0x1000_0000) && a0 < end {
                        if a0 > cur {
                            unsafe {
                                core::ptr::write_bytes(cur as *mut u8, 0, (a0 - cur) as usize)
                            };
                        }
                        unsafe { core::ptr::write(core::ptr::addr_of_mut!(LINUX_BRK_CUR), a0) };
                        a0
                    } else {
                        cur
                    }
                }
                _ => {
                    let first = usize::try_from(number)
                        .ok()
                        .filter(|&n| n < 512)
                        .map(|n| {
                            let mask = 1u64 << (n % 64);
                            UNSUPPORTED_LINUX_SYSCALLS[n / 64].fetch_or(mask, Ordering::Relaxed)
                                & mask
                                == 0
                        })
                        .unwrap_or(true);
                    if first {
                        write_str("[linux] unsupported syscall=");
                        write_u64(number);
                        write_str("\r\n");
                    }
                    (-38i64) as u64
                } // -ENOSYS: unknown Linux ABI number
            }
        })();
        #[cfg(silver_limine)]
        {
            let mut resume = context;
            resume.frame.rax = result;
            let _ = crate::tasks::save_current(resume);
        }
        return result;
    }
    match number {
        6 => {
            write_str("[syscall] n=6");
            let len = a1 as usize;
            if a0 == 0 || len > 256 {
                return u64::MAX;
            }
            let mut buf = [0_u8; 256];
            for i in 0..len {
                buf[i] = unsafe { core::ptr::read_volatile((a0 as *const u8).add(i)) };
            }
            for &b in &buf[..len] {
                putc(b);
            }
            write_str("[syscall] print done len=");
            write_u64(len as u64);
            write_str("\r\n");
            len as u64
        }
        7 => 42,
        19 => {
            // Native userspace console input: one non-blocking byte. The
            // userspace UART service uses this instead of port I/O.
            match serial::poll_serial().or_else(crate::interrupts::kbd_pop) {
                Some(byte) => byte as u64,
                None => u64::MAX,
            }
        }
        1 => {
            write_str("[syscall] ring3 exit requested\r\n");
            0
        }
        15 => {
            write_str("[syscall] ring3 SYS_EXIT status=");
            write_u64(a0);
            write_str(" (stage5: halting; no scheduler yet)\r\n");
            halt_forever()
        }
        111 => {
            // SYS_UART_INFO: 0=base 1=size 2=irq 3=kind (3 = NS16550).
            match a0 {
                0 => 0x3F8,
                1 => 8,
                2 => 4,
                3 => 3,
                _ => u64::MAX,
            }
        }
        130 => {
            write_str("[x86] silverd requested Linux personality\r\n");
            crate::run_linux_personality()
        }
        // Quiet polling-path syscalls Howler spins on; real semantics land
        // with the scheduler (stage 6): receive times out, wait_irq
        // returns immediately (busy poll), try_send fails (no tasks yet),
        // stop_console is a no-op without a console owner.
        3 => u64::MAX - 1, // SYS_RECEIVE timeout sentinel
        64 => 0,           // SYS_WAIT_IRQ
        65 => u64::MAX,    // SYS_TRY_SEND
        66 => 0,           // SYS_STOP_CONSOLE
        _ => {
            write_str("[syscall] n=");
            write_u64(number);
            write_str(" unknown\r\n");
            u64::MAX
        }
    }
}
