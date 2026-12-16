use super::cap::{cap_denies_cwd, silver_cap};
use super::fs::*;
use super::ipc::*;
use super::memory::*;
use super::process::*;
use super::*;

/// Private Silver extension: op 0 enter capability mode, 1 limit fd rights,
/// 2 read fd rights. Not part of the Linux ABI.
const SYS_SILVER_CAP: u64 = 0x534c_5601;
const SYS_DUP: u64 = 23;
const SYS_DUP3: u64 = 24;
const SYS_EVENTFD2: u64 = 19;
const SYS_POLL: u64 = 7;
const SYS_FUTEX: u64 = 98;
const SYS_MEMFD_CREATE: u64 = 279;
const SYS_MEMBARRIER: u64 = 283;
const SYS_IOCTL: u64 = 29;
const SYS_FCNTL: u64 = 25;
const SYS_STATX: u64 = 291;
const SYS_FCHMOD: u64 = 52;
const SYS_FCHMODAT: u64 = 53;
const SYS_FCHOWNAT: u64 = 54;
const SYS_FCHOWN: u64 = 55;
const SYS_CLOSE_RANGE: u64 = 436;
const SYS_GETCWD: u64 = 17;
const SYS_CHDIR: u64 = 49;
const SYS_OPENAT: u64 = 56;
const SYS_PIPE2: u64 = 59;
const SYS_PPOLL: u64 = 73;
const SYS_SIGNALFD4: u64 = 74;
const SYS_FSYNC: u64 = 82;
const SYS_FDATASYNC: u64 = 83;
const SYS_RT_SIGTIMEDWAIT: u64 = 137;
const SYS_SCHED_SETPARAM: u64 = 118;
const SYS_SCHED_SETSCHEDULER: u64 = 119;
const SYS_SCHED_GETSCHEDULER: u64 = 120;
const SYS_RT_SIGQUEUEINFO: u64 = 129;
const SYS_RT_TGSIGQUEUEINFO: u64 = 240;
const SYS_SCHED_GETPARAM: u64 = 121;
const SYS_SCHED_SETAFFINITY: u64 = 122;
const SYS_SCHED_GET_PRIORITY_MAX: u64 = 125;
const SYS_SCHED_GET_PRIORITY_MIN: u64 = 126;
const SYS_SCHED_RR_GET_INTERVAL: u64 = 127;
const SYS_SYNC: u64 = 81;
const SYS_MINCORE: u64 = 232;
const SYS_INOTIFY_INIT1: u64 = 26;
const SYS_INOTIFY_ADD_WATCH: u64 = 27;
const SYS_INOTIFY_RM_WATCH: u64 = 28;
const SYS_SET_PRIORITY: u64 = 140;
const SYS_GET_PRIORITY: u64 = 141;
const SYS_SCHED_GETATTR: u64 = 275;
const SYS_SCHED_SETATTR: u64 = 274;
const SYS_CLOCK_ADJTIME: u64 = 264;
const SYS_CLOSE: u64 = 57;
const SYS_LSEEK: u64 = 62;
const SYS_READ: u64 = 63;
const SYS_WRITE: u64 = 64;
const SYS_WRITEV: u64 = 66;
const SYS_READV: u64 = 65;
const SYS_SENDFILE: u64 = 71;
const SYS_COPY_FILE_RANGE: u64 = 285;
const SYS_READLINKAT: u64 = 78;
const SYS_FSTAT: u64 = 80;
const SYS_NEWFSTATAT: u64 = 79;
const SYS_FACCESSAT: u64 = 48;
const SYS_GETDENTS64: u64 = 61;
const SYS_EXIT: u64 = 93;
const SYS_CLONE: u64 = 220;
const SYS_WAIT4: u64 = 260;
const SYS_EXECVE: u64 = 221;
const SYS_EXECVEAT: u64 = 281;
const SYS_EXIT_GROUP: u64 = 94;
const SYS_SET_TID_ADDRESS: u64 = 96;
const SYS_SET_ROBUST_LIST: u64 = 99;
const SYS_GET_ROBUST_LIST: u64 = 100;
const SYS_CLOCK_GETTIME: u64 = 113;
const SYS_KILL: u64 = 129;
const SYS_TGKILL: u64 = 131;
const SYS_SIGALTSTACK: u64 = 132;
const SYS_RT_SIGACTION: u64 = 134;
pub const SYS_RT_SIGRETURN: u64 = 139;
const SYS_CLOCK_GETRES: u64 = 114;
const SYS_CLOCK_NANOSLEEP: u64 = 115;
const SYS_NANOSLEEP: u64 = 101;
const SYS_GETTIMEOFDAY: u64 = 169;
const SYS_RT_SIGPROCMASK: u64 = 135;
const SYS_RT_SIGSUSPEND: u64 = 133;
const SYS_UNAME: u64 = 160;
const SYS_GETPID: u64 = 172;
const SYS_GETPPID: u64 = 173;
const SYS_SETREGID: u64 = 143;
const SYS_SETGID: u64 = 144;
const SYS_SETREUID: u64 = 145;
const SYS_SETUID: u64 = 146;
const SYS_SETRESUID: u64 = 147;
const SYS_GETRESUID: u64 = 148;
const SYS_SETRESGID: u64 = 149;
const SYS_GETRESGID: u64 = 150;
const SYS_SETFSUID: u64 = 151;
const SYS_SETFSGID: u64 = 152;
const SYS_PROCESS_VM_READV: u64 = 270;
const SYS_PROCESS_VM_WRITEV: u64 = 271;
const SYS_GETGROUPS: u64 = 158;
const SYS_SETGROUPS: u64 = 159;
const SYS_GETUID: u64 = 174;
const SYS_GETEUID: u64 = 175;
const SYS_GETGID: u64 = 176;
const SYS_GETEGID: u64 = 177;
const SYS_GETRLIMIT: u64 = 163;
const SYS_PRCTL: u64 = 167;
const SYS_SCHED_GETAFFINITY: u64 = 123;
const SYS_GETTID: u64 = 178;
const SYS_SCHED_YIELD: u64 = 124;
const SYS_BRK: u64 = 214;
const SYS_MUNMAP: u64 = 215;
const SYS_MREMAP: u64 = 216;
const SYS_MMAP: u64 = 222;
const SYS_MPROTECT: u64 = 226;
const SYS_MSYNC: u64 = 227;
const SYS_MADVISE: u64 = 233;
const SYS_PRLIMIT64: u64 = 261;
const SYS_GETRANDOM: u64 = 278;
const SYS_RSEQ: u64 = 293;
const SYS_PREAD64: u64 = 67;
const SYS_PWRITE64: u64 = 68;
const SYS_EPOLL_CREATE1: u64 = 20;
const SYS_EPOLL_CTL: u64 = 21;
const SYS_EPOLL_PWAIT: u64 = 22;
const SYS_EPOLL_PWAIT2: u64 = 441;
const SYS_TIMERFD_CREATE: u64 = 85;
const SYS_TIMERFD_SETTIME: u64 = 86;
const SYS_TIMERFD_GETTIME: u64 = 87;
const SYS_FLOCK: u64 = 32;
const SYS_SETXATTR: u64 = 5;
const SYS_LSETXATTR: u64 = 6;
const SYS_FSETXATTR: u64 = 7;
const SYS_GETXATTR: u64 = 8;
const SYS_LGETXATTR: u64 = 9;
const SYS_FGETXATTR: u64 = 10;
const SYS_LISTXATTR: u64 = 11;
const SYS_LLISTXATTR: u64 = 12;
const SYS_FLISTXATTR: u64 = 13;
const SYS_REMOVEXATTR: u64 = 14;
const SYS_LREMOVEXATTR: u64 = 15;
const SYS_FREMOVEXATTR: u64 = 16;
const SYS_MKDIRAT: u64 = 34;
const SYS_UNLINKAT: u64 = 35;
const SYS_SYMLINKAT: u64 = 36;
const SYS_LINKAT: u64 = 37;
const SYS_RENAMEAT: u64 = 38;
const SYS_RENAMEAT2: u64 = 276;
const SYS_UMOUNT2: u64 = 39;
const SYS_MOUNT: u64 = 40;
const SYS_UNSHARE: u64 = 97;
const SYS_CAPGET: u64 = 90;
const SYS_CAPSET: u64 = 91;
const SYS_PIVOT_ROOT: u64 = 41;
const SYS_STATFS: u64 = 43;
const SYS_FSTATFS: u64 = 44;
const SYS_CHROOT: u64 = 51;
const SYS_SETPGID: u64 = 154;
const SYS_GETPGID: u64 = 155;
const SYS_GETSID: u64 = 156;
const SYS_SETSID: u64 = 157;
const SYS_SETHOSTNAME: u64 = 161;
const SYS_GETRUSAGE: u64 = 165;
const SYS_UMASK: u64 = 166;
const SYS_SYSINFO: u64 = 179;
const SYS_UTIMENSAT: u64 = 88;
const SYS_FACCESSAT2: u64 = 439;
const SYS_FTRUNCATE: u64 = 46;
const SYS_FALLOCATE: u64 = 47;
const SYS_SOCKET: u64 = 198;
const SYS_SOCKETPAIR: u64 = 199;
const SYS_BIND: u64 = 200;
const SYS_LISTEN: u64 = 201;
const SYS_ACCEPT: u64 = 202;
const SYS_CONNECT: u64 = 203;
const SYS_GETSOCKNAME: u64 = 204;
const SYS_GETPEERNAME: u64 = 205;
const SYS_SENDTO: u64 = 206;
const SYS_RECVFROM: u64 = 207;
const SYS_SETSOCKOPT: u64 = 208;
const SYS_GETSOCKOPT: u64 = 209;
const SYS_SHUTDOWN: u64 = 210;
const SYS_SENDMSG: u64 = 211;
const SYS_RECVMSG: u64 = 212;
const SYS_ACCEPT4: u64 = 242;

/// Picks the new effective id from `setreuid`/`setresuid` arguments,
/// ignoring `-1` placeholders encoded as all-ones u32.
fn pick_id3(first: u64, second: u64, third: u64) -> Option<u32> {
    for value in [first, second, third] {
        let id = value as u32;
        if id != u32::MAX {
            return Some(id);
        }
    }
    None
}

pub fn dispatch(frame: &mut [u64; crate::syscall::FRAME_QUADWORDS]) -> u64 {
    let number = frame[8];
    let result = dispatch_body(frame);
    // Last-N syscall trace of the Linux guest stack: (nr, arg0, arg1,
    // result, task). With the fd numbers visible, a "which fd should have
    // been open" question answers itself from the open/close history around
    // the failing call. Native tasks (init, shell, net_server) have small
    // ids and are skipped; the boot-session's OpenRC helpers stay below 120
    // as well, so their sysinit loops cannot flush the window.
    // mprotect/prlimit/futex floods from Mesa/GLib would wash the ring out;
    // they are never the interesting failures.
    if crate::scheduler::current_task_id() >= 120
        && !matches!(number, 226 | 172 | 141 | 119 | 120 | 274 | 275 | 113)
    {
        // futex (98) is traced for the engine-idle investigation; clock_gettime
        // (113) is filtered — a busy compositor loop emits thousands per
        // minute and drowns the failure window. Dumps must stay close to the
        // moment either way.
        let index = TRACE_RING_INDEX.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        let slot = index % TRACE_RING_LEN;
        unsafe {
            TRACE_RING[slot][0] = number;
            TRACE_RING[slot][1] = frame[0];
            TRACE_RING[slot][2] = frame[1];
            TRACE_RING[slot][3] = result;
            TRACE_RING[slot][4] = crate::scheduler::current_task_id();
        }
    }
    if (result as i64) < 0 {
        let code = (result as i64).unsigned_abs();
        #[cfg(feature = "linux-abi-trace")]
        {
            crate::console::write_str("LINUX ERR ");
            crate::console::write_dec_u64(number);
            crate::console::write_str(" -> ");
            crate::console::write_dec_u64(code);
            crate::console::write_str("\r\n");
        }
        // EACCES/ENOSYS/EPROTONOSUPPORT/EAFNOSUPPORT carry the boot-blocking
        // failures; the noisy idle loop (ENOENT/ECHILD/ENOMEM) must not flush
        // it.
        if code == EACCES || code == ENOSYS || code == EPROTONOSUPPORT || code == EAFNOSUPPORT {
            let index = FAIL_RING_INDEX.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            let mut path = [0_u8; 48];
            // The path argument is arg1 for every path syscall (openat,
            // faccessat, mkdirat, unlinkat, newfstatat, statx...).
            let _ = user_memory::copy_from_user(frame[1], &mut path);
            let slot = index % FAIL_RING_LEN;
            let mut record = [0_u64; 8];
            record[0] = number;
            record[1] = code;
            record[2] = frame[0];
            record[3] = frame[1];
            record[4] = frame[2];
            for (word, bytes) in record[5..].iter_mut().zip(path.chunks_exact(8)) {
                *word = u64::from_le_bytes(bytes.try_into().unwrap());
            }
            unsafe {
                FAIL_RING[slot] = record;
            }
        }
    }
    result
}

fn dispatch_body(frame: &mut [u64; crate::syscall::FRAME_QUADWORDS]) -> u64 {
    let number = frame[8];
    let args = [frame[0], frame[1], frame[2], frame[3], frame[4], frame[5]];
    dispatch_inner(frame, number, args)
}

fn dispatch_inner(
    frame: &mut [u64; crate::syscall::FRAME_QUADWORDS],
    number: u64,
    args: [u64; 6],
) -> u64 {
    match number {
        SYS_WRITE => linux_write(args[0], args[1], args[2]),
        SYS_WRITEV => linux_writev(args[0], args[1], args[2]),
        SYS_READV => linux_readv(args[0], args[1], args[2]),
        SYS_SENDFILE => linux_sendfile(args[0], args[1], args[2], args[3]),
        SYS_COPY_FILE_RANGE => {
            linux_copy_file_range(args[0], args[1], args[2], args[3], args[4], args[5])
        }
        SYS_READ => finish(linux_fd::read(
            scheduler::current_task_id(),
            args[0],
            args[1],
            args[2],
        )),
        SYS_OPENAT => linux_openat(args[0], args[1], args[2], args[3]),
        SYS_EPOLL_CREATE1 => linux_epoll_create(args[0]),
        SYS_EPOLL_CTL => linux_epoll_ctl(args[0], args[1], args[2], args[3]),
        SYS_EPOLL_PWAIT => linux_epoll_wait(args[0], args[1], args[2], args[3] as i64),
        SYS_EPOLL_PWAIT2 => linux_epoll_wait2(args[0], args[1], args[2], args[3]),
        SYS_TIMERFD_CREATE => linux_timerfd_create(args[0], args[1]),
        SYS_TIMERFD_SETTIME => linux_timerfd_settime(args[0], args[1], args[2], args[3]),
        SYS_TIMERFD_GETTIME => linux_timerfd_gettime(args[0], args[1]),
        SYS_EVENTFD2 => finish(linux_fd::eventfd(
            scheduler::current_task_id(),
            args[0],
            args[1] & 0x800 != 0,
        )),
        SYS_MEMFD_CREATE => finish(linux_fd::memfd(scheduler::current_task_id())),
        // ART's fault handler registers private expedited barriers before it
        // can start the GC threads. The kernel keeps memory coherent across
        // the two vCPUs, so every command is a successful no-op; QUERY reports
        // the subset that uses only register/expedite semantics.
        SYS_MEMBARRIER => {
            // ART gates the call on `uname.release` (>= 4.14). With a modern
            // release string it issues QUERY/REGISTER PRIVATE EXPEDITED; the
            // kernel keeps memory coherent, so every command succeeds and
            // QUERY reports the register/expedite subset.
            if args[0] == 0 { 0x7f } else { 0 }
        }
        SYS_FTRUNCATE => {
            finish(linux_fd::truncate(scheduler::current_task_id(), args[0], args[1]).map(|_| 0))
        }
        SYS_FALLOCATE => {
            if args[1] != 0 {
                errno(ENOSYS)
            } else {
                finish(
                    linux_fd::memfd_fallocate(
                        scheduler::current_task_id(),
                        args[0],
                        args[2] as usize,
                        args[3] as usize,
                    )
                    .map(|_| 0),
                )
            }
        }
        SYS_FUTEX => linux_futex(args[0], args[1], args[2], args[3]),
        SYS_PIPE2 => linux_pipe2(args[0], args[1]),
        SYS_POLL => finish(linux_poll(args[0], args[1], args[2] as i32 as i64)),
        SYS_PPOLL => finish(linux_ppoll(args[0], args[1], args[2])),
        SYS_CLOSE => finish(linux_fd::close(scheduler::current_task_id(), args[0]).map(|_| 0)),
        SYS_PREAD64 => linux_pread(args[0], args[1], args[2], args[3]),
        SYS_PWRITE64 => linux_pwrite(args[0], args[1], args[2], args[3]),
        SYS_LSEEK => finish(linux_fd::lseek(
            scheduler::current_task_id(),
            args[0],
            args[1] as i64,
            args[2],
        )),
        SYS_SILVER_CAP => silver_cap(args[0], args[1], args[2], args[3]),
        SYS_DUP => finish(linux_fd::dup(scheduler::current_task_id(), args[0])),
        SYS_DUP3 => finish(linux_fd::dup2(
            scheduler::current_task_id(),
            args[0],
            args[1],
        )),
        SYS_FCNTL => linux_fcntl(args[0], args[1], args[2]),
        SYS_GETCWD => linux_getcwd(args[0], args[1]),
        SYS_CHDIR => linux_chdir(args[0]),
        SYS_MKDIRAT => linux_mkdirat(args[0], args[1], args[2]),
        SYS_UNLINKAT => linux_unlinkat(args[0], args[1], args[2]),
        SYS_SYMLINKAT => linux_symlinkat(args[0], args[1], args[2]),
        SYS_LINKAT => 0,
        SYS_SETXATTR | SYS_LSETXATTR => linux_setxattr(args[0], args[1], args[2], args[3], args[4]),
        SYS_FSETXATTR => linux_fsetxattr(args[0], args[1], args[2], args[3], args[4]),
        SYS_GETXATTR | SYS_LGETXATTR => linux_getxattr(args[0], args[1], args[2], args[3]),
        SYS_FGETXATTR => linux_fgetxattr(args[0], args[1], args[2], args[3]),
        SYS_LISTXATTR | SYS_LLISTXATTR | SYS_FLISTXATTR => linux_listxattr(args[1], args[2]),
        SYS_REMOVEXATTR | SYS_LREMOVEXATTR | SYS_FREMOVEXATTR => 0,
        SYS_RENAMEAT => linux_renameat(args[0], args[1], args[2], args[3], 0),
        SYS_RENAMEAT2 => linux_renameat(args[0], args[1], args[2], args[3], args[4]),
        SYS_IOCTL => linux_ioctl(args[0], args[1], args[2]),
        SYS_FSTAT => {
            finish(linux_fd::fstat(scheduler::current_task_id(), args[0], args[1]).map(|_| 0))
        }
        SYS_NEWFSTATAT => linux_newfstatat(args[0], args[1], args[2], args[3]),
        SYS_STATX => linux_statx(args[0], args[1], args[2], args[3], args[4]),
        SYS_FCHMOD => linux_fchmod(args[0]),
        SYS_FCHMODAT => linux_fchmodat(args[0], args[1]),
        SYS_FCHOWN => linux_fchown(args[0], args[1] as u32, args[2] as u32),
        SYS_FCHOWNAT => linux_fchownat(
            args[0],
            args[1],
            args[2] as u32,
            args[3] as u32,
        ),
        SYS_CLOSE_RANGE => linux_close_range(args[0], args[1], args[2]),
        SYS_MOUNT => linux_mount(args[0], args[1], args[2], args[3]),
        SYS_UNSHARE => linux_unshare(args[0]),
        SYS_CAPGET => linux_capget(args[0], args[1]),
        SYS_CAPSET => linux_capset(args[0], args[1]),
        SYS_UMOUNT2 => linux_umount(args[0], args[1]),
        // The Linux root already is the SFS mount; a chroot cannot narrow it
        // further because every path is mapped onto `/sfs`.
        SYS_CHROOT => {
            if cap_denies_cwd() {
                errno(EPERM)
            } else {
                0
            }
        }
        SYS_PIVOT_ROOT => errno(ENOSYS),
        SYS_SETSID => scheduler::current_tgid(),
        SYS_SETPGID | SYS_SETHOSTNAME => 0,
        SYS_GETPGID | SYS_GETSID => scheduler::current_tgid(),
        SYS_UMASK => 0o22,
        SYS_GETRUSAGE => linux_zero_struct(args[1], 144),
        SYS_SYSINFO => linux_sysinfo(args[0]),
        SYS_STATFS => {
            if cap_denies_cwd() {
                errno(EPERM)
            } else {
                linux_statfs(args[0], args[1])
            }
        }
        SYS_FSTATFS => linux_fstatfs(args[0], args[1]),
        SYS_UTIMENSAT => {
            if cap_denies_cwd() {
                errno(EPERM)
            } else {
                0
            }
        }
        SYS_FACCESSAT2 => linux_faccessat(args[0], args[1], args[2]),
        SYS_FACCESSAT => linux_faccessat(args[0], args[1], args[2]),
        SYS_GETDENTS64 => finish(linux_fd::getdents64(
            scheduler::current_task_id(),
            args[0],
            args[1],
            args[2],
        )),
        SYS_READLINKAT => linux_readlinkat(args[0], args[1], args[2], args[3]),
        SYS_NANOSLEEP => linux_nanosleep(args[0], args[1]),
        SYS_CLOCK_NANOSLEEP => linux_nanosleep(args[2], args[3]),
        SYS_CLOCK_GETRES => linux_clock_getres(args[1]),
        SYS_GETTIMEOFDAY => linux_gettimeofday(args[0]),
        SYS_SCHED_YIELD => {
            scheduler::yield_current();
            0
        }
        SYS_EXIT => {
            if args[0] != 0 {
                crate::console::write_str("EXITDBG status=");
                crate::console::write_dec_u64(args[0]);
                crate::console::write_str(" tid=");
                crate::console::write_dec_u64(scheduler::current_task_id());
                crate::scheduler::debug_task_name();
                crate::console::write_str("\r\n");
                crate::exceptions::dump_user_backtrace(frame.as_ptr());
            }
            scheduler::exit_current_with_status(args[0])
        }
        SYS_EXIT_GROUP => {
            if args[0] != 0 {
                crate::console::write_str("EXITDBG status=");
                crate::console::write_dec_u64(args[0]);
                crate::console::write_str(" tid=");
                crate::console::write_dec_u64(scheduler::current_task_id());
                crate::scheduler::debug_task_name();
                crate::console::write_str("\r\n");
                crate::exceptions::dump_user_backtrace(frame.as_ptr());
            }
            scheduler::exit_group(args[0])
        }
        SYS_EXECVE => linux_execve(frame, args[0], args[1], args[2]),
        SYS_EXECVEAT => linux_execveat(frame, args[0], args[1], args[2], args[3], args[4]),
        // arm64 clone(flags, stack, parent_tid, tls, child_tid): unlike
        // x86-64, the thread pointer is the *fourth* argument and the child
        // tid pointer the fifth (see glibc's aarch64 clone.S).
        SYS_CLONE => linux_clone(frame, args[0], args[1], args[2], args[3], args[4]),
        // `pid_t` is a 32-bit int. AArch64 writes to w0 zero the upper half,
        // so wait4(-1) arrives as 0x00000000FFFFFFFF and must be truncated
        // and sign-extended again.
        SYS_WAIT4 => finish(linux_wait4((args[0] as u32) as i32 as i64, args[1], args[2])),
        SYS_SET_TID_ADDRESS => scheduler::current_task_id(),
        SYS_SET_ROBUST_LIST => linux_set_robust_list(args[0], args[1]),
        SYS_GET_ROBUST_LIST => linux_get_robust_list(args[0], args[1], args[2]),
        SYS_CLOCK_GETTIME => linux_clock_gettime(args[0], args[1]),
        SYS_RT_SIGPROCMASK => linux_rt_sigprocmask(args[0], args[1], args[2]),
        SYS_RT_SIGSUSPEND => linux_rt_sigsuspend(args[0], args[1]),
        SYS_SIGNALFD4 => linux_signalfd4(args[0], args[1], args[2], args[3]),
        SYS_FSYNC | SYS_FDATASYNC => {
            // The VFS is RAM-backed (scratch tree) or writes straight through
            // to the SFS image; there is no dirty page cache to flush.
            finish(Ok(0))
        }
        SYS_RT_SIGTIMEDWAIT => linux_rt_sigtimedwait(args[0], args[1], args[2]),
        SYS_SCHED_SETPARAM => 0,
        // SCHED_OTHER for everything: the worker-priority warnings from
        // deniald's cpu_scheduling want a clean "accepted" answer.
        SYS_SCHED_SETSCHEDULER => {
            if args[1] > 6 {
                errno(EINVAL)
            } else {
                0
            }
        }
        // The policy is the return value itself (0 = SCHED_OTHER).
        SYS_SCHED_GETSCHEDULER => 0,
        // ART's Thread::SetNativePriority reads the prior parameters back
        // after changing the niceness. SCHED_OTHER always reports priority 0.
        SYS_SCHED_GETPARAM => linux_sched_getparam(args[0], args[1]),
        // dex2oat pins its worker pool. The kernel has no per-task cpu mask
        // yet, so accept any mask containing a valid online cpu; the
        // scheduler is free to place the task on either vCPU.
        SYS_SCHED_SETAFFINITY => linux_sched_setaffinity(args[0], args[1], args[2]),
        // libart probes heap residency with mincore before madvising.
        SYS_MINCORE => linux_mincore(args[0], args[1], args[2]),
        SYS_SYNC => 0,
        SYS_SCHED_GET_PRIORITY_MAX => match args[0] {
            1 | 2 => 99,
            3 => 0,
            5 => 99,
            6 => 99,
            _ => 0,
        },
        SYS_SCHED_GET_PRIORITY_MIN => 0,
        SYS_SCHED_RR_GET_INTERVAL => linux_zero_struct(args[1], 16),
        SYS_INOTIFY_INIT1 => finish(linux_fd::inotify_init(
            scheduler::current_task_id(),
            args[0] & 0x800 != 0,
        )),
        SYS_INOTIFY_ADD_WATCH => {
            if cap_denies_cwd() {
                return errno(EPERM);
            }
            if !linux_fd::is_inotify(scheduler::current_task_id(), args[0]) {
                errno(EBADF)
            } else {
                // Static watch ids: the instance never reports events, so the
                // id only needs to be valid for rm_watch.
                INOTIFY_WD.fetch_add(1, core::sync::atomic::Ordering::Relaxed) as u64
            }
        }
        SYS_INOTIFY_RM_WATCH => {
            if !linux_fd::is_inotify(scheduler::current_task_id(), args[0]) {
                errno(EBADF)
            } else {
                0
            }
        }
        SYS_SET_PRIORITY => 0,
        // The raw syscall returns `20 - nice`; bionic's getpriority wrapper
        // subtracts it from 20 to recover the nice value. Every task is nice 0.
        SYS_GET_PRIORITY => 20,
        SYS_SCHED_SETATTR => 0,
        SYS_SCHED_GETATTR => linux_sched_getattr(args[1], args[2]),
        SYS_CLOCK_ADJTIME => 0,
        SYS_RT_SIGACTION => linux_rt_sigaction(args[0], args[1], args[2]),
        SYS_RT_SIGRETURN => {
            crate::linux_signal::restore_frame(frame);
            0
        }
        SYS_SIGALTSTACK => linux_sigaltstack(args[0], args[1]),
        SYS_KILL => linux_kill(args[0] as i64, args[1]),
        // bionic re-raises a fatal signal through rt_tgsigqueueinfo when it
        // forwards the crash to debuggerd. The siginfo payload is not needed
        // for bring-up; deliver the signal to the target tid.
        SYS_RT_TGSIGQUEUEINFO => linux_kill(args[1] as i64, args[2]),
        SYS_RT_SIGQUEUEINFO => linux_kill(0, args[1]),
        SYS_TGKILL => {
            // bionic's abort() raises SIGABRT against the calling thread. The
            // default action tears the group down, so capture the abandoned
            // user stack now: that is the only trace of where ART decided to
            // LOG(FATAL) after failing to inflate a monitor.
            if args[2] == 6 && args[1] == scheduler::current_task_id() {
                crate::console::write_str("SIGABRT tid=");
                crate::console::write_dec_u64(scheduler::current_task_id());
                crate::scheduler::debug_task_name();
                crate::console::write_str(" tgid=");
                crate::console::write_dec_u64(scheduler::current_linux_pid());
                crate::console::write_str("\r\n");
                crate::exceptions::dump_user_backtrace(frame.as_ptr());
            }
            linux_kill(args[1] as i64, args[2])
        }
        SYS_UNAME => linux_uname(args[0]),
        SYS_GETPID => scheduler::current_linux_pid(),
        SYS_GETTID => scheduler::current_task_id(),
        SYS_GETPPID => scheduler::current_linux_ppid(),
        // Report the Android `system` uid/gid. Android treats uid 1000 as
        // the system process; a bare root uid makes every in-process binder
        // call look like a "Non-system caller" (SettingsProvider's onCreate
        // died on PackageManager.getSetupWizardPackageName). There is no
        // per-task uid model yet, so the whole Linux personality answers as
        // system, which is what the framework expects for system_server.
        SYS_GETUID | SYS_GETEUID => scheduler::current_uid() as u64,
        SYS_GETGID | SYS_GETEGID => scheduler::current_gid() as u64,
        // Zygote drops to and restores uid/gid around specialization. Store
        // the requested ids per task; binder reports them as sender_euid and
        // getuid/getresuid read them back.
        SYS_SETUID => {
            scheduler::set_current_uid(args[0] as u32);
            0
        }
        SYS_SETGID => {
            scheduler::set_current_gid(args[0] as u32);
            0
        }
        SYS_SETREUID | SYS_SETRESUID => {
            let uid = pick_id3(args[0], args[1], args[2]);
            if let Some(uid) = uid {
                scheduler::set_current_uid(uid);
            }
            0
        }
        SYS_SETREGID | SYS_SETRESGID => {
            let gid = pick_id3(args[0], args[1], args[2]);
            if let Some(gid) = gid {
                scheduler::set_current_gid(gid);
            }
            0
        }
        SYS_SETFSUID | SYS_SETFSGID | SYS_SETGROUPS => 0,
        SYS_GETRESUID => linux_getres_id(args[0], args[1], args[2], scheduler::current_uid()),
        SYS_GETRESGID => linux_getres_id(args[0], args[1], args[2], scheduler::current_gid()),
        SYS_GETGROUPS => 0,
        SYS_PROCESS_VM_READV => {
            linux_process_vm(args[0], args[1], args[2], args[3], args[4], false)
        }
        SYS_PROCESS_VM_WRITEV => {
            linux_process_vm(args[0], args[1], args[2], args[3], args[4], true)
        }
        SYS_GETRLIMIT => linux_getrlimit(args[0], args[1]),
        SYS_SCHED_GETAFFINITY => linux_sched_getaffinity(args[1], args[2]),
        SYS_PRCTL => linux_prctl(args[0], args[1]),
        SYS_BRK => linux_brk(args[0]),
        SYS_MUNMAP => linux_munmap(args[0], args[1]),
        SYS_MREMAP => linux_mremap(args[0], args[1], args[2], args[3], args[4]),
        SYS_MMAP => {
            // A multi-gigabyte anonymous reservation is never a legitimate
            // malloc request; it is the signature of a length derived from a
            // corrupt count. Print the caller so the request can be traced to
            // the library that computed it.
            if args[1] >= 0x4000_0000 {
                crate::console::write_str("BIGMMAP a=0x");
                crate::console::write_hex_u64(args[0]);
                crate::console::write_str(" l=0x");
                crate::console::write_hex_u64(args[1]);
                crate::console::write_str(" p=0x");
                crate::console::write_hex_u64(args[2]);
                crate::console::write_str(" elr=0x");
                crate::console::write_hex_u64(frame[31]);
                crate::console::write_str(" lr=0x");
                crate::console::write_hex_u64(frame[30]);
                crate::console::write_str("\r\n");
            }
            linux_mmap(args[0], args[1], args[2], args[3], args[4], args[5])
        }
        SYS_MPROTECT => linux_mprotect(args[0], args[1], args[2]),
        SYS_MSYNC => linux_msync(args[0], args[1], args[2]),
        SYS_MADVISE => linux_madvise(args[0], args[1], args[2]),
        SYS_PRLIMIT64 => {
            if args[3] != 0 {
                linux_getrlimit(args[1], args[3])
            } else {
                0
            }
        }
        SYS_GETRANDOM => linux_getrandom(args[0], args[1], args[2]),
        SYS_SOCKETPAIR => linux_socketpair(args[0], args[1], args[2], args[3]),
        SYS_SENDMSG => linux_sendmsg(args[0], args[1], args[2]),
        SYS_RECVMSG => linux_recvmsg(args[0], args[1], args[2]),
        SYS_SENDTO => linux_sendto(args[0], args[1], args[2], args[3]),
        SYS_RECVFROM => linux_recvfrom(args[0], args[1], args[2], args[3], args[4], args[5]),
        SYS_SHUTDOWN => finish(
            linux_fd::socket_shutdown(scheduler::current_task_id(), args[0], args[1]).map(|_| 0),
        ),
        SYS_GETSOCKNAME | SYS_GETPEERNAME => {
            linux_sockname(scheduler::current_task_id(), args[0], args[1], args[2])
        }
        SYS_SETSOCKOPT => linux_setsockopt(args[0], args[1]),
        SYS_GETSOCKOPT => linux_getsockopt(args[0], args[1], args[2], args[3], args[4]),
        SYS_FLOCK => linux_flock(args[0], args[1]),
        SYS_SOCKET => linux_socket(args[0], args[1], args[2]),
        SYS_BIND => linux_bind(args[0], args[1], args[2]),
        SYS_LISTEN => {
            finish(linux_fd::listen(scheduler::current_task_id(), args[0], args[1]).map(|_| 0))
        }
        SYS_CONNECT => linux_connect(args[0], args[1], args[2]),
        SYS_ACCEPT => linux_accept(args[0], args[1], args[2], 0),
        SYS_ACCEPT4 => linux_accept(args[0], args[1], args[2], args[3]),
        // glibc probes rseq and falls back when it is unsupported.
        SYS_RSEQ => errno(ENOSYS),
        _ => {
            #[cfg(feature = "linux-abi-trace")]
            trace_unsupported(number);
            errno(ENOSYS)
        }
    }
}

/// One console line per unsupported Linux syscall, so the next implementation
/// slice is driven by what a real libc actually asks for. Capped so a retry
/// loop cannot flood the console. Opt-in: `--features linux-abi-trace`.
#[cfg(feature = "linux-abi-trace")]
fn trace_unsupported(number: u64) {
    static mut COUNT: u32 = 0;
    unsafe {
        if COUNT < 48 {
            COUNT += 1;
            crate::console::write_str("LINUX ENOSYS ");
            crate::console::write_dec_u64(number);
            crate::console::write_str("\r\n");
        }
    }
}
