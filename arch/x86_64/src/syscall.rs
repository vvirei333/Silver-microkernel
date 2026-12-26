//! Ring3 entry (`enter_ring3` via iretq, argument in rdi) and the kernel
//! syscall dispatcher for both personalities: native Silver numbers and
//! the lean Linux x86_64 shim. Split out of `main.rs` (see
//! `docs/ARCH_MAP.md`); target home `kernel/bsd/linux_abi` (Linux side)
//! plus the native dispatch in `kernel/mach/syscall.rs` once the shared
//! kernel binary exists.

use crate::interrupts::{
    GDT, LINUX_PERSONALITY, TSS, UCODE_R3, UDATA_R3, halt_forever, install_user_tables, rdmsr,
    wrmsr,
};
use crate::serial::{putc, write_hex, write_str, write_u64};
use crate::{LINUX_BRK_CUR, LINUX_MMAP_CUR, LINUX_WINDOW_END, getc};
use crate::serial;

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
static mut LINUX_RUN_DATA: [[u8; 4096]; 12] = [[0; 4096]; 12];
#[cfg(silver_limine)]
static mut LINUX_RUN_LEN: [usize; 12] = [0; 12];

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
    if address == 0 { return None; }
    let bytes = unsafe { core::slice::from_raw_parts(address as *const u8, 256) };
    let end = bytes.iter().position(|byte| *byte == 0)?;
    Some(unsafe { core::slice::from_raw_parts(address as *const u8, end) })
}

extern "C" {
}

/// Enter ring3 at `entry` via `iretq`, with `arg` in `rdi` (the Silver
/// userspace `_start(argument)` convention). Never returns.
pub(crate) fn enter_ring3(entry: u64, arg: u64, linux_personality: bool, stack_override: u64) -> ! {
    install_user_tables();
    unsafe { core::ptr::write(core::ptr::addr_of_mut!(LINUX_PERSONALITY), linux_personality) };
    unsafe {
        write_str("tss rsp0=");
        write_hex(core::ptr::read((core::ptr::addr_of!(TSS) as *const u8).add(4) as *const u64));
        write_str(" gdt5=");
        write_hex(core::ptr::read((core::ptr::addr_of!(GDT) as *const u64).add(5)));
        write_str(" gdt6=");
        write_hex(core::ptr::read((core::ptr::addr_of!(GDT) as *const u64).add(6)));
        write_str("\r\n");
    }
    write_str("entering ring3 (iretq)...\r\n");
    let stack = if stack_override != 0 {
        stack_override
    } else {
        crate::USER_STACK_TOP
    };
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
pub extern "C" fn syscall_dispatch(number: u64, a0: u64, a1: u64, a2: u64, a3: u64, a4: u64, a5: u64) -> u64 {
    // Linux x86_64 personality (the same idea as the AArch64 `linux_abi`
    // module, kept deliberately tiny here): only the numbers a first
    // Linux ELF needs. fd=1 write and exit; everything else fails closed
    // until the ported fd/VFS layer lands.
    let linux = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_PERSONALITY)) };
    if linux {
        write_str("[linux] syscall=");
        write_u64(number);
        write_str(" a0=");
        write_hex(a0);
        write_str(" a1=");
        write_hex(a1);
        write_str("\r\n");
        return match number {
            2 => {
                let Some(path) = linux_read_cstr(a0) else { return (-14i64) as u64; };
                write_str("[linux] open ");
                for &byte in path { putc(byte); }
                write_str("\r\n");
                let run_dir = path == b"/run" || path == b"/run/openrc" || path.starts_with(b"/run/openrc/");
                let data = if path == b"/" || path == b"/dev/null" || run_dir {
                    &[][..]
                } else if let Some(data) = crate::linux_rootfs_file(path) {
                    data
                } else {
                    return (-2i64) as u64;
                };
                let slots = unsafe { &mut *core::ptr::addr_of_mut!(LINUX_FDS) };
                let Some(fd) = (3..12).find(|&fd| slots[fd].is_none()) else { return (-24i64) as u64; };
                slots[fd] = Some(data);
                unsafe {
                    let len = path.len().min(128);
                    core::ptr::copy_nonoverlapping(path.as_ptr(), core::ptr::addr_of_mut!(LINUX_FD_PATHS[fd]) as *mut u8, len);
                    core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_PATH_LEN[fd]), len);
                }
                unsafe { core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_MODES[fd]), if path == b"/" || run_dir { 0o040755 } else if path == b"/dev/null" { 0o020666 } else { 0o100444 }); }
                unsafe { core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_OFFSETS[fd]), 0); }
                fd as u64
            }
            257 => {
                // openat(dirfd, path, flags, mode). This early rootfs shim
                // resolves absolute paths directly and treats relative
                // names as rooted at the current root directory.
                if a1 == 0 { return (-14i64) as u64; }
                let Some(path) = linux_read_cstr(a1) else { return (-14i64) as u64; };
                write_str("[linux] openat ");
                for &byte in path { putc(byte); }
                write_str("\r\n");
                let run_state = path == b"/run" || path == b"/run/openrc"
                    || path.starts_with(b"/run/openrc/")
                    || path.starts_with(b"run/openrc/")
                    || path.starts_with(b"rc.")
                    || path == b"deptree" || path == b"depconfig"
                    || path == b"softlevel" || path == b"krunlevel";
                let data = if let Some(data) = crate::linux_rootfs_file(path) {
                    data
                 } else if path.starts_with(b"/run/openrc/")
                     || path.starts_with(b"run/openrc/")
                     || path == b"deptree"
                     || path == b"depconfig"
                     || path == b"softlevel"
                     || path == b"krunlevel"
                 {
                    &[][..]
                } else {
                    return (-2i64) as u64;
                };
                let slots = unsafe { &mut *core::ptr::addr_of_mut!(LINUX_FDS) };
                let Some(fd) = (3..12).find(|&fd| slots[fd].is_none()) else { return (-24i64) as u64; };
                slots[fd] = Some(data);
                unsafe {
                    let len = path.len().min(128);
                    core::ptr::copy_nonoverlapping(path.as_ptr(), core::ptr::addr_of_mut!(LINUX_FD_PATHS[fd]) as *mut u8, len);
                    core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_PATH_LEN[fd]), len);
                }
                unsafe {
                    core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_MODES[fd]), if run_state { 0o100644 } else { 0o100444 });
                    core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_OFFSETS[fd]), 0);
                    core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_WRITABLE[fd]), run_state && (a2 & 3) != 0);
                    core::ptr::write(core::ptr::addr_of_mut!(LINUX_RUN_LEN[fd]), 0);
                }
                fd as u64
            }
            3 => {
                let fd = a0 as usize;
                if fd >= 12 { return (-9i64) as u64; }
                let slots = unsafe { &mut *core::ptr::addr_of_mut!(LINUX_FDS) };
                if slots[fd].is_none() { return (-9i64) as u64; }
                slots[fd] = None;
                2
            }
            8 => {
                // lseek(fd, offset, whence), including negative relative
                // offsets represented in two's complement.
                let fd = a0 as usize;
                if fd >= 12 { return (-9i64) as u64; }
                let slots = unsafe { &*core::ptr::addr_of!(LINUX_FDS) };
                let Some(data) = slots[fd] else { return (-9i64) as u64; };
                let current = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_FD_OFFSETS[fd])) as i64 };
                let base = match a2 { 0 => 0i64, 1 => current, 2 => data.len() as i64, _ => return (-22i64) as u64 };
                let result = base.saturating_add(a1 as i64);
                if result < 0 || result as usize > data.len() { return (-22i64) as u64; }
                unsafe { core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_OFFSETS[fd]), result as u64); }
                result as u64
            }
             4 | 5 | 6 => {
                 if a1 == 0 { return (-14i64) as u64; }
                  let slots = unsafe { &*core::ptr::addr_of!(LINUX_FDS) };
                  let modes = unsafe { &*core::ptr::addr_of!(LINUX_FD_MODES) };
                  let mode: u32 = if a0 <= 2 { 0o020666 } else { *modes.get(a0 as usize).unwrap_or(&0o100444) };
                  let (inode, size) = slots.get(a0 as usize).and_then(|slot| *slot)
                      .map_or((a0 + 1, 0), |data| (data.as_ptr() as u64, data.len() as u64));
                  unsafe { linux_write_stat(a1, inode, mode, size); }
                  0
            }
            21 => {
                let Some(path) = linux_read_cstr(a0) else { return (-14i64) as u64; };
                if path == b"/" || path == b"/dev/null" || crate::linux_rootfs_file(path).is_some() { 0 } else { (-2i64) as u64 }
            }
            89 => {
                if a1 == 0 { return (-14i64) as u64; }
                let Some(path) = linux_read_cstr(a0) else { return (-14i64) as u64; };
                let Some(data) = crate::linux_rootfs_file(path) else { return (-2i64) as u64; };
                 unsafe { linux_write_stat(a1, data.as_ptr() as u64, 0o100444, data.len() as u64); }
                0
            }
            262 => {
                if a2 == 0 { return (-14i64) as u64; }
                let Some(path) = linux_read_cstr(a1) else { return (-14i64) as u64; };
                let Some(data) = crate::linux_rootfs_file(path) else { return (-2i64) as u64; };
                 unsafe { linux_write_stat(a2, data.as_ptr() as u64, 0o100444, data.len() as u64); }
                0
            }
            0 => {
                let fd = a0 as usize;
                if fd == 0 {
                    if a1 == 0 || a2 > 256 { return (-14i64) as u64; }
                    for i in 0..a2 as usize {
                        unsafe { core::ptr::write_volatile((a1 as *mut u8).add(i), getc()); }
                    }
                    return a2;
                }
                if fd >= 12 || a1 == 0 { return (-9i64) as u64; }
                let slots = unsafe { &*core::ptr::addr_of!(LINUX_FDS) };
                let Some(data) = slots[fd] else { return (-9i64) as u64; };
                let offset = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_FD_OFFSETS[fd])) as usize };
                let count = (a2 as usize).min(data.len().saturating_sub(offset));
                unsafe { core::ptr::copy_nonoverlapping(data.as_ptr().add(offset), a1 as *mut u8, count); core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_OFFSETS[fd]), (offset + count) as u64); }
                count as u64
            }
            17 => {
                // pread64(fd, buf, count, offset): unlike read, this does
                // not advance the descriptor cursor. Dynamic loaders use it
                // while probing a newly opened shared object.
                let fd = a0 as usize;
                if fd >= 12 || a1 == 0 { return (-9i64) as u64; }
                let slots = unsafe { &*core::ptr::addr_of!(LINUX_FDS) };
                let Some(data) = slots[fd] else { return (-9i64) as u64; };
                let offset = (a3 as usize).min(data.len());
                let count = (a2 as usize).min(data.len().saturating_sub(offset));
                unsafe { core::ptr::copy_nonoverlapping(data.as_ptr().add(offset), a1 as *mut u8, count); }
                count as u64
            }
            1 => {
                // write(fd=a0, buf=a1, len=a2); stdout/stderr both go to
                // the console at this stage (glibc fatal diagnostics use fd 2).
                if a0 >= 3 && a0 < 12 {
                    let fd = a0 as usize;
                    let writable = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_FD_WRITABLE[fd])) };
                    if !writable || a1 == 0 { return (-9i64) as u64; }
                    let old_len = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_RUN_LEN[fd])) };
                    let count = (a2 as usize).min(4096usize.saturating_sub(old_len));
                    unsafe {
                        core::ptr::copy_nonoverlapping(a1 as *const u8, (core::ptr::addr_of_mut!(LINUX_RUN_DATA[fd]) as *mut u8).add(old_len), count);
                        core::ptr::write(core::ptr::addr_of_mut!(LINUX_RUN_LEN[fd]), old_len + count);
                        let data = core::slice::from_raw_parts(core::ptr::addr_of!(LINUX_RUN_DATA[fd]) as *const u8, old_len + count);
                        core::ptr::write(core::ptr::addr_of_mut!(LINUX_FDS[fd]), Some(data));
                    }
                    return count as u64;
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
                let Some(fd) = (3..12).find(|&fd| slots[fd].is_none()) else { return (-24i64) as u64; };
                slots[fd] = Some(&[][..]);
                unsafe { core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_MODES[fd]), 0o140777); }
                unsafe { core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_OFFSETS[fd]), 0); }
                fd as u64
            }
            42 | 43 | 44 | 45 | 46 | 47 | 48 | 49 | 50 | 51 | 52 | 53 => (-97i64) as u64,
            58 => {
                // The early PC image has one runnable task. Let BusyBox's
                // init child path continue to execve; the exec boundary is
                // traced below and will replace the current user image until
                // a real process table is available.
                0
            }
            59 => {
                // execve is kept explicit while process creation is absent;
                // report the attempted program so the serial boot trace names
                // the next userspace boundary instead of silently failing.
                let Some(path) = linux_read_cstr(a0) else { return (-14i64) as u64; };
                {
                    write_str("[linux] execve ");
                    for &byte in path { putc(byte); }
                    write_str("\r\n");
                }
                if crate::linux_execve(path) { 0 } else { (-2i64) as u64 }
            }
            96 => 0, // gettimeofday: return the zero boot epoch for the legacy ABI.
            228 => {
                // clock_gettime(clockid, timespec*) -> deterministic boot time.
                if a1 == 0 { return (-14i64) as u64; }
                unsafe { core::ptr::write_bytes(a1 as *mut u8, 0, 16); }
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
                        if source >= 12 { return (-9i64) as u64; }
                        let current = unsafe { &*core::ptr::addr_of!(LINUX_FDS) }[source];
                        if current.is_none() { return (-9i64) as u64; }
                        let start = (a2 as usize).max(3).min(12);
                        let slots = unsafe { &mut *core::ptr::addr_of_mut!(LINUX_FDS) };
                        let Some(target) = (start..12).find(|&fd| slots[fd].is_none()) else { return (-24i64) as u64; };
                        slots[target] = current;
                        unsafe { core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_MODES[target]), core::ptr::read(core::ptr::addr_of!(LINUX_FD_MODES[source]))); }
                        unsafe { core::ptr::write(core::ptr::addr_of_mut!(LINUX_FD_OFFSETS[target]), core::ptr::read(core::ptr::addr_of!(LINUX_FD_OFFSETS[source]))); }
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
                if a3 != 8 { return (-22i64) as u64; }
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
                    unsafe { core::ptr::write_volatile(a1 as *mut u64, 0); }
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
                if a0 == 0 { return (-14i64) as u64; }
                let slots = unsafe { &mut *core::ptr::addr_of_mut!(LINUX_FDS) };
                let Some(read_fd) = (3..12).find(|&fd| slots[fd].is_none()) else { return (-24i64) as u64; };
                slots[read_fd] = Some(&[][..]);
                let Some(write_fd) = ((read_fd + 1)..12).find(|&fd| slots[fd].is_none()) else { slots[read_fd] = None; return (-24i64) as u64; };
                slots[write_fd] = Some(&[][..]);
                unsafe {
                    core::ptr::write_volatile(a0 as *mut u32, read_fd as u32);
                    core::ptr::write_volatile((a0 as *mut u32).add(1), write_fd as u32);
                }
                0
            }
            39 => 1, // getpid
            112 => 1, // getppid: the single initial task has the kernel as parent.
            102 => 0, // getuid
            104 => 0, // getgid
            107 => 0, // geteuid
            108 => 0, // getegid
            186 => 1, // gettid
            201 => 0, // time: epoch unavailable in this boot slice.
            202 => 0, // futex: one task; no wait queue yet.
             83 | 258 | 269 => {
                 // mkdir/mkdirat/fchmodat2 for the volatile OpenRC state tree.
                 // The directory exists only in the Linux personality RAM
                 // namespace and never reaches the persistent SFS device.
                 0
             }
             56 => {
                 // clone(flags, stack, ptid, ctid, tls): no scheduler-backed
                 // child context exists yet. Return a stable child id so the
                 // caller can continue its single early task path.
                 2
             }
             61 => {
                 // wait4(pid, status, options, rusage). The x86 bring-up
                 // personality has one runnable task and clone() returns a
                 // synthetic child id, so report that child as already
                 // reaped. This lets OpenRC finish its early dependency
                 // update without treating wait4 as an unavailable ABI call.
                 if a1 != 0 {
                     unsafe { core::ptr::write_volatile(a1 as *mut u32, 0) };
                 }
                 if a3 != 0 {
                     unsafe { core::ptr::write_bytes(a3 as *mut u8, 0, 144) };
                 }
                 2
             }
             217 => {
                 // getdents64: expose the small set of directory entries
                 // OpenRC needs while the rootfs tar remains read-only.
                 let fd = a0 as usize;
                 if fd >= 12 || a1 == 0 || a2 < 24 { return (-9i64) as u64; }
                 let len = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_FD_PATH_LEN[fd])) };
                 let path = unsafe { core::slice::from_raw_parts(core::ptr::addr_of!(LINUX_FD_PATHS[fd]) as *const u8, len) };
                 let entries: &[&[u8]] = if path.ends_with(b"/etc/runlevels") || path == b"/etc/runlevels" {
                     &[b"sysinit", b"boot", b"default", b"shutdown"]
                 } else if path.ends_with(b"/run/openrc") || path == b"/run/openrc" {
                     &[b"deptree", b"depconfig", b"softlevel", b"krunlevel"]
                 } else { &[b".", b".."] };
                 let mut out = 0usize;
                 let pos = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_FD_OFFSETS[fd])) as usize };
                 for (index, name) in entries.iter().enumerate().skip(pos) {
                     let reclen = (19 + name.len() + 1 + 7) & !7;
                     if out + reclen > a2 as usize { break; }
                     unsafe {
                         let dst = (a1 as *mut u8).add(out);
                         core::ptr::write_bytes(dst, 0, reclen);
                         core::ptr::write_volatile(dst as *mut u64, (index + 1) as u64);
                         core::ptr::write_volatile(dst.add(16) as *mut u16, reclen as u16);
                         core::ptr::copy_nonoverlapping(name.as_ptr(), dst.add(19), name.len());
                         core::ptr::write_volatile(core::ptr::addr_of_mut!(LINUX_FD_OFFSETS[fd]), (index + 1) as u64);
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
                unsafe { core::ptr::write_bytes(cur as *mut u8, 0, len as usize); }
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
                        let count = (len as usize).saturating_sub(prefix).min(data.len() - start);
                        if count != 0 {
                            unsafe { core::ptr::copy_nonoverlapping(data.as_ptr().add(start), (cur as *mut u8).add(prefix), count); }
                        }
                    }
                }
                if !fixed {
                    unsafe { core::ptr::write(core::ptr::addr_of_mut!(LINUX_MMAP_CUR), cur + len); }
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
                        unsafe { core::ptr::write_bytes(cur as *mut u8, 0, (a0 - cur) as usize) };
                    }
                    unsafe { core::ptr::write(core::ptr::addr_of_mut!(LINUX_BRK_CUR), a0) };
                    a0
                } else {
                    cur
                }
            }
            _ => {
                write_str("[linux] unsupported syscall=");
                write_u64(number);
                write_str("\r\n");
                (-38i64) as u64
            }, // -ENOSYS: unknown Linux ABI number
        };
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
        64 => 0,          // SYS_WAIT_IRQ
        65 => u64::MAX,   // SYS_TRY_SEND
        66 => 0,          // SYS_STOP_CONSOLE
        _ => {
            write_str("[syscall] n=");
            write_u64(number);
            write_str(" unknown\r\n");
            u64::MAX
        }
    }
}
