use super::fs::{dirfd_cwd, resolve, user_string, user_string_array};
use super::*;

/// `sched_getattr(2)`: SCHED_OTHER, no runtime constraints. The caller's
/// size field is untrusted - a kernel Vec with a user capacity would panic
/// the allocator, so anything past the struct cap reports EINVAL.
pub(super) fn linux_sched_getattr(attr_pointer: u64, size: u64) -> u64 {
    if attr_pointer == 0 || size < 48 || size > 256 {
        return errno(EINVAL);
    }
    let mut attr = alloc::vec![0_u8; size as usize];
    attr[0..4].copy_from_slice(&((size as u32).to_le_bytes())); // size
    attr[4..8].copy_from_slice(&0_u32.to_le_bytes()); // SCHED_OTHER
    if user_memory::copy_to_user(&attr, attr_pointer).is_err() {
        return errno(EFAULT);
    }
    0
}

/// `sched_getparam(2)`: every task is SCHED_OTHER with priority 0. ART reads
/// this after applying a nice value, and aborts Thread::Init when the call is
/// missing.
pub(super) fn linux_sched_getparam(pid: u64, param_pointer: u64) -> u64 {
    // pid is a tid here; the policy is uniform, so no lookup is needed.
    let _ = pid;
    if param_pointer == 0 {
        return errno(EFAULT);
    }
    let priority = 0_i32.to_le_bytes();
    if user_memory::copy_to_user(&priority, param_pointer).is_err() {
        return errno(EFAULT);
    }
    0
}

/// `sched_setaffinity(2)`: validate the mask and accept it. The kernel does
/// not track masks, so the task may run on any vCPU; a mask with no bit set
/// is still EINVAL like Linux.
pub(super) fn linux_sched_setaffinity(pid: u64, size: u64, mask_pointer: u64) -> u64 {
    let _ = pid;
    if size < 8 || size > 1024 || mask_pointer == 0 {
        return errno(EINVAL);
    }
    let mut raw = [0_u8; 8];
    if user_memory::copy_from_user(mask_pointer, &mut raw).is_err() {
        return errno(EFAULT);
    }
    let mask = u64::from_le_bytes(raw);
    if mask == 0 {
        return errno(EINVAL);
    }
    0
}

/// `mincore(2)`: report which pages of a mapped range are resident. Lazy
/// mappings have not been faulted yet, so they report 0 like Linux does for
/// pages inside a VMA that are still on disk/swap.
pub(super) fn linux_mincore(address: u64, length: u64, vector_pointer: u64) -> u64 {
    const PAGE: u64 = crate::memory::PAGE_SIZE as u64;
    if address % PAGE != 0 || vector_pointer == 0 {
        return errno(EINVAL);
    }
    if length == 0 {
        return 0;
    }
    let Some(end) = address.checked_add(length) else {
        return errno(ENOMEM);
    };
    let Some(pages) = (end - address + PAGE - 1).checked_div(PAGE) else {
        return errno(ENOMEM);
    };
    if pages > 1 << 20 {
        return errno(ENOMEM);
    }
    let mut vec = alloc::vec![0_u8; pages as usize];
    let mut cursor = address;
    for byte in vec.iter_mut() {
        if scheduler::mmap_range_is_free(cursor as usize, PAGE as usize)
            && crate::mmu::debug_user_pte(scheduler::current_task_ttbr0(), cursor as usize) == 0
        {
            return errno(ENOMEM);
        }
        *byte = 1;
        cursor += PAGE;
    }
    if user_memory::copy_to_user(&vec, vector_pointer).is_err() {
        return errno(EFAULT);
    }
    0
}

/// `execve(2)`: replace the process image. On success the syscall trampoline
/// must return to a different EL0 entry and stack, so this mutates the saved
/// frame (ELR) and SP_EL0 instead of returning normally.
pub(super) fn linux_execve(
    frame: &mut [u64; crate::syscall::FRAME_QUADWORDS],
    path_pointer: u64,
    argv_pointer: u64,
    envp_pointer: u64,
) -> u64 {
    // Path-based exec would reopen exactly the namespace capability mode is
    // meant to remove; `execveat(fd, "", ..., AT_EMPTY_PATH)` is the escape.
    if scheduler::current_task_capability_mode() {
        return errno(EPERM);
    }
    let Some(path) = user_string(path_pointer) else {
        return errno(EFAULT);
    };
    if path.is_empty() {
        return errno(ENOENT);
    }
    let Some(argv) = user_string_array(argv_pointer) else {
        return errno(EFAULT);
    };
    let Some(envp) = user_string_array(envp_pointer) else {
        return errno(EFAULT);
    };
    let cwd = scheduler::current_task_cwd();
    exec_path(frame, &cwd, path, argv, envp)
}

/// `execveat(2)`: the fd-relative form, and the only way to exec after
/// entering capability mode. A non-empty path still needs `dirfd` lookup
/// rights; an empty path with `AT_EMPTY_PATH` uses the descriptor itself.
pub(super) fn linux_execveat(
    frame: &mut [u64; crate::syscall::FRAME_QUADWORDS],
    dirfd: u64,
    path_pointer: u64,
    argv_pointer: u64,
    envp_pointer: u64,
    flags: u64,
) -> u64 {
    const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
    const AT_EMPTY_PATH: u64 = 0x1000;
    if flags & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
        return errno(EINVAL);
    }
    let Some(path) = user_string(path_pointer) else {
        return errno(EFAULT);
    };
    let Some(argv) = user_string_array(argv_pointer) else {
        return errno(EFAULT);
    };
    let Some(envp) = user_string_array(envp_pointer) else {
        return errno(EFAULT);
    };
    if path.is_empty() {
        if flags & AT_EMPTY_PATH == 0 {
            return errno(ENOENT);
        }
        let task = scheduler::current_task_id();
        if let Err(code) =
            linux_fd::require_right(task, dirfd, linux_fd::FD_READ | linux_fd::FD_FSTAT)
        {
            return errno(code);
        }
        if let Some(resolved) = linux_fd::vfs_path(task, dirfd) {
            return exec_path(frame, "/", resolved, argv, envp);
        }
        // Anonymous files have no path, so read the image out of the memfd.
        let bytes = match linux_fd::memfd_bytes(task, dirfd, 32 * 1024 * 1024) {
            Ok(bytes) => bytes,
            Err(code) => return errno(code),
        };
        return exec_bytes(frame, bytes, argv, envp);
    }
    let cwd = match dirfd_cwd(dirfd) {
        Ok(cwd) => cwd,
        Err(code) => return code,
    };
    exec_path(frame, &cwd, path, argv, envp)
}

fn exec_path(
    frame: &mut [u64; crate::syscall::FRAME_QUADWORDS],
    cwd: &str,
    path: alloc::string::String,
    argv: Vec<Vec<u8>>,
    envp: Vec<Vec<u8>>,
) -> u64 {
    const EXEC_LIMIT: usize = 32 * 1024 * 1024;
    // `execve` from a `CLONE_VM` sibling would build a new address space and
    // then release the leader's, pulling the tables out from under every
    // running thread. Until a thread takes over the whole group, refuse
    // instead of corrupting the process.
    if scheduler::current_is_thread() {
        return errno(EINVAL);
    }
    crate::console::write_str(&path);
    crate::console::write_str("\r\n");
    let mut target = path;
    let mut arguments = argv;
    let mut depth = 0u32;
    let resolved = loop {
        let Ok(resolved) = resolve(cwd, &target) else {
            return errno(ENOENT);
        };
        if !scheduler::current_read_path_allowed(&resolved) {
            return errno(EACCES);
        }
        match crate::vfs::file_len(cwd, &resolved) {
            Ok(length) if length <= EXEC_LIMIT => {}
            _ => {
                return errno(ENOENT);
            }
        }
        // A `#!` script is executed through its interpreter, like Linux: the
        // kernel never tries to load shell text as an ELF.
        let header = crate::vfs::read_at(cwd, &resolved, 0, 256).unwrap_or_default();
        if header.starts_with(b"#!") {
            depth += 1;
            if depth > 4 {
                return errno(ENOEXEC);
            }
            let Some((interpreter, argument)) = parse_shebang(&header[2..]) else {
                return errno(ENOEXEC);
            };
            let mut next = Vec::with_capacity(arguments.len() + 2);
            next.push(interpreter.clone().into_bytes());
            if let Some(argument) = argument {
                next.push(argument.into_bytes());
            }
            next.push(target.clone().into_bytes());
            for item in arguments.iter().skip(1) {
                next.push(item.clone());
            }
            arguments = next;
            target = interpreter;
            continue;
        }
        break resolved;
    };
    let Ok(image) = crate::linux_elf::load_linux_program_path(cwd, &resolved, EXEC_LIMIT) else {
        return errno(ENOEXEC);
    };
    replace_image(frame, image, arguments, envp)
}

/// Commits a loaded image to the current task. Kept separate so both the
/// path loader and the descriptor loader end at exactly one place.
fn replace_image(
    frame: &mut [u64; crate::syscall::FRAME_QUADWORDS],
    image: crate::linux_elf::LinuxImage,
    arguments: Vec<Vec<u8>>,
    envp: Vec<Vec<u8>>,
) -> u64 {
    let Some(result) = scheduler::exec_linux_current(image, arguments, envp) else {
        return errno(ENOMEM);
    };
    // A successful exec closes every `FD_CLOEXEC` descriptor. Rust's
    // `Command::spawn` relies on this to close the child end of its
    // exec-error socketpair and unblock the parent.
    linux_fd::close_cloexec(scheduler::current_task_id());
    // ELR is frame word 31 (x0-x30, ELR, SPSR). The user stack pointer lives
    // in SP_EL0, which the trampoline does not touch.
    frame[31] = result.entry as u64;
    unsafe {
        core::arch::asm!("msr sp_el0, {}", in(reg) result.stack_pointer);
    }
    0
}

/// Executes an ELF (or a `#!` script) already read from a descriptor.
fn exec_bytes(
    frame: &mut [u64; crate::syscall::FRAME_QUADWORDS],
    bytes: Vec<u8>,
    argv: Vec<Vec<u8>>,
    envp: Vec<Vec<u8>>,
) -> u64 {
    const EXEC_LIMIT: usize = 32 * 1024 * 1024;
    if bytes.starts_with(b"#!") {
        let header = &bytes[..bytes.len().min(256)];
        let Some((interpreter, argument)) = parse_shebang(&header[2..]) else {
            return errno(ENOEXEC);
        };
        let mut arguments = Vec::with_capacity(argv.len() + 2);
        arguments.push(interpreter.clone().into_bytes());
        if let Some(argument) = argument {
            arguments.push(argument.into_bytes());
        }
        arguments.extend(argv);
        return exec_path(frame, "/", interpreter, arguments, envp);
    }
    let Ok(image) = crate::linux_elf::load_linux_program("/", &bytes, EXEC_LIMIT) else {
        return errno(ENOEXEC);
    };
    replace_image(frame, image, argv, envp)
}

/// Parses the rest of a `#!` line: the interpreter path and at most one
/// optional argument (Linux passes the remainder as one argument).
pub(super) fn parse_shebang(bytes: &[u8]) -> Option<(String, Option<String>)> {
    let line = bytes.split(|byte| *byte == b'\n').next()?;
    let text = core::str::from_utf8(line).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    let (interpreter, rest) = match text.split_once(|character: char| character.is_whitespace()) {
        Some((interpreter, rest)) => (interpreter, rest.trim()),
        None => (text, ""),
    };
    if interpreter.is_empty() {
        return None;
    }
    Some((
        String::from(interpreter),
        if rest.is_empty() {
            None
        } else {
            Some(String::from(rest))
        },
    ))
}

/// `clone(2)` with fork semantics (`SIGCHLD`, no shared VM). Thread creation
/// is not supported yet and is reported as `-ENOSYS`.
pub(super) fn linux_clone(
    frame: &mut [u64; crate::syscall::FRAME_QUADWORDS],
    flags: u64,
    stack: u64,
    parent_tid: u64,
    tls: u64,
    child_tid: u64,
) -> u64 {
    const CLONE_VM: u64 = 0x0000_0100;
    const CLONE_VFORK: u64 = 0x0000_4000;
    const CLONE_SIGHAND: u64 = 0x0000_0800;
    const CLONE_THREAD: u64 = 0x0001_0000;
    const CLONE_SETTLS: u64 = 0x0008_0000;
    const CLONE_PARENT_SETTID: u64 = 0x0010_0000;
    const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
    const CLONE_CHILD_SETTID: u64 = 0x0100_0000;

    if flags & CLONE_VM != 0 {
        if flags & CLONE_VFORK != 0 && flags & CLONE_THREAD == 0 {
            // `vfork`: BusyBox, dash and musl's `posix_spawn` compile spawn
            // paths against it. Real vfork shares the address space and
            // suspends the parent until the child execs; a full copy is
            // semantically safe for the `vfork`/`execve` pattern and keeps
            // the parent runnable. A non-zero `stack` is musl's `__clone`
            // trampoline: the child must start on *that* stack, because the
            // function pointer it calls is stored at its top.
            return match scheduler::fork_current_with_sp(
                frame,
                if stack != 0 { Some(stack) } else { None },
            ) {
                Some(pid) => {
                    crate::linux_signal::inherit(scheduler::current_task_id(), pid);
                    if flags & CLONE_PARENT_SETTID != 0 && parent_tid != 0 {
                        let _ = user_memory::copy_to_user(&(pid as u32).to_le_bytes(), parent_tid);
                    }
                    pid
                }
                None => errno(EAGAIN),
            };
        }
        if flags & CLONE_THREAD == 0 {
            // Shared VM without a thread group would need a process object.
            return errno(ENOSYS);
        }
        if stack == 0 {
            return errno(EINVAL);
        }
        let clear = if flags & CLONE_CHILD_CLEARTID != 0 {
            Some(child_tid)
        } else {
            None
        };
        return match scheduler::spawn_thread(
            frame,
            stack,
            // Without CLONE_SETTLS the child keeps the caller's TLS value
            // (Linux semantics); zero would make its first thread-pointer
            // dereference fault at address 8.
            if flags & CLONE_SETTLS != 0 {
                tls
            } else {
                scheduler::current_user_tls()
            },
            parent_tid,
            child_tid,
            flags & CLONE_PARENT_SETTID != 0,
            flags & CLONE_CHILD_SETTID != 0,
            clear,
        ) {
            Some(tid) => {
                crate::linux_signal::inherit(scheduler::current_task_id(), tid);
                tid
            }
            None => errno(EAGAIN),
        };
    }

    // A plain `fork` may still pass a stack/TLS pointer (musl's `fork`
    // forwards TPIDR_EL0); `fork_current` copies the parent's TLS, so both
    // are ignored rather than rejected.
    if flags & CLONE_THREAD != 0 || flags & CLONE_SIGHAND != 0 {
        return errno(EINVAL);
    }
    match scheduler::fork_current(frame) {
        Some(pid) => {
            crate::linux_signal::inherit(scheduler::current_task_id(), pid);
            if flags & CLONE_PARENT_SETTID != 0 && parent_tid != 0 {
                let _ = user_memory::copy_to_user(&(pid as u32).to_le_bytes(), parent_tid);
            }
            if flags & (CLONE_CHILD_SETTID | CLONE_CHILD_CLEARTID) != 0 && child_tid != 0 {
                let _ = scheduler::set_child_tid(
                    pid,
                    child_tid,
                    pid as u32,
                    flags & CLONE_CHILD_CLEARTID != 0,
                );
            }
            pid
        }
        None => errno(EAGAIN),
    }
}

/// `wait4(2)`. Normal exits use `(code & 0xff) << 8` (WIFEXITED and
/// WEXITSTATUS); a signal death uses the signal number in the low seven bits
/// (WIFSIGNALED and WTERMSIG). Core-dump and stopped statuses are not produced
/// by this kernel yet.
pub(super) fn linux_wait4(pid: i64, status_pointer: u64, options: u64) -> Result<u64, u64> {
    const WNOHANG: u64 = 1;
    match scheduler::wait_child(pid, options & WNOHANG != 0) {
        scheduler::WaitChild::Exited(child, status) => {
            // A user SIGCHLD handler must still run after the reap; only
            // default/ignored dispositions consume the pending bit here.
            let task = scheduler::current_task_id();
            let handler = crate::linux_signal::action(task, crate::linux_signal::SIGCHLD)
                .map(|action| action.handler)
                .unwrap_or(crate::linux_signal::SIG_DFL);
            if handler == crate::linux_signal::SIG_DFL || handler == crate::linux_signal::SIG_IGN {
                crate::linux_signal::clear_pending(task, crate::linux_signal::SIGCHLD);
            }
            if status_pointer != 0 {
                let word = match status.signal {
                    Some(signal) => signal as u32 & 0x7f,
                    None => ((status.code & 0xff) << 8) as u32,
                };
                user_memory::copy_to_user(&word.to_le_bytes(), status_pointer)
                    .map_err(|_| EFAULT)?;
            }
            Ok(child)
        }
        scheduler::WaitChild::StillRunning => Ok(0),
        scheduler::WaitChild::NoChild => Err(ECHILD),
    }
}

/// `rt_sigsuspend(2)`: install `mask`, sleep until a deliverable signal is
/// pending, then restore the caller's previous mask and return EINTR. The
/// pending signal is delivered on the return to EL0, so the handler runs with
/// the mask that was passed to sigsuspend; mksh waits for SIGCHLD this way and
/// spins forever if the call is ENOSYS.
pub(super) fn linux_rt_sigsuspend(mask_pointer: u64, size: u64) -> u64 {
    if mask_pointer == 0 || size < 8 {
        return errno(EINVAL);
    }
    let mut raw = [0_u8; 8];
    if user_memory::copy_from_user(mask_pointer, &mut raw).is_err() {
        return errno(EFAULT);
    }
    let mask = u64::from_le_bytes(raw);
    let task = scheduler::current_task_id();
    let previous = crate::linux_signal::blocked(task);
    crate::linux_signal::set_blocked(task, mask);
    let ready = loop {
        let ready = crate::linux_signal::pending(task) & !crate::linux_signal::blocked(task);
        if ready != 0 {
            break ready;
        }
        scheduler::sleep(1);
    };
    // Default-ignored signals (SIGCHLD, SIGCONT, SIGWINCH, ...) wake
    // sigsuspend but have no handler to run. Consume them here or the bit
    // stays pending forever and every retry returns immediately (mksh spins
    // on sigsuspend instead of reaping its child).
    for signal in 1..=64_u32 {
        let bit = 1_u64 << (signal - 1);
        if ready & bit == 0 {
            continue;
        }
        let handler = crate::linux_signal::action(task, signal)
            .map(|action| action.handler)
            .unwrap_or(crate::linux_signal::SIG_DFL);
        let ignored = handler == crate::linux_signal::SIG_IGN
            || (handler == crate::linux_signal::SIG_DFL
                && !crate::linux_signal::default_terminates(signal));
        if ignored {
            crate::linux_signal::clear_pending(task, signal);
        } else {
            // The caller's previous mask (restored now) may block this
            // signal; it still has to run the handler that woke sigsuspend.
            crate::linux_signal::force_delivery(task, signal);
        }
    }
    crate::linux_signal::set_blocked(task, previous);
    errno(EINTR)
}

/// `rt_sigprocmask(2)`: block/unblock/set the calling task's signal mask.
pub(super) fn linux_rt_sigprocmask(how: u64, set_pointer: u64, old_pointer: u64) -> u64 {
    let task = scheduler::current_task_id();
    let old = crate::linux_signal::blocked(task);
    if set_pointer != 0 {
        let mut raw = [0_u8; 8];
        if user_memory::copy_from_user(set_pointer, &mut raw).is_err() {
            return errno(EFAULT);
        }
        let set = u64::from_le_bytes(raw);
        let mask = match how {
            0 => old | set,  // SIG_BLOCK
            1 => old & !set, // SIG_UNBLOCK
            2 => set,        // SIG_SETMASK
            _ => return errno(EINVAL),
        };
        crate::linux_signal::set_blocked(task, mask);
    }
    if old_pointer != 0 && user_memory::copy_to_user(&old.to_le_bytes(), old_pointer).is_err() {
        return errno(EFAULT);
    }
    0
}

/// `signalfd4(2)`: create or update a descriptor that receives its masked
/// signals as readable records. calloop's `Signals` source needs it; without
/// it the compositor's first `?` fails with a stale errno.
pub(super) fn linux_signalfd4(fd: u64, set_pointer: u64, size: u64, flags: u64) -> u64 {
    const SFD_NONBLOCK: u64 = 0x4000;
    if size != 8 {
        return errno(EINVAL);
    }
    let mut raw = [0_u8; 8];
    if set_pointer != 0 && user_memory::copy_from_user(set_pointer, &mut raw).is_err() {
        return errno(EFAULT);
    }
    let mask = if set_pointer == 0 {
        0
    } else {
        u64::from_le_bytes(raw)
    };
    let fd = fd as i64 as i32 as i64;
    finish(crate::linux_fd::signalfd(
        scheduler::current_task_id(),
        fd,
        mask,
        flags & SFD_NONBLOCK != 0,
    ))
}

/// `rt_sigtimedwait(2)`: dequeue one pending signal from the set atomically.
/// A null timeout blocks until a matching signal arrives (bionic's
/// `sigwaitinfo`); a non-null pointer is a relative timespec after which the
/// call returns `EAGAIN`.
pub(super) fn linux_rt_sigtimedwait(set_pointer: u64, info_pointer: u64, timeout_pointer: u64) -> u64 {
    const SIGINFO_SIZE: usize = 128;
    let task = scheduler::current_task_id();
    let mut set = [0_u8; 8];
    if set_pointer != 0 && user_memory::copy_from_user(set_pointer, &mut set).is_err() {
        return errno(EFAULT);
    }
    let mask = if set_pointer == 0 {
        0
    } else {
        u64::from_le_bytes(set)
    };
    if mask == 0 {
        return errno(EINVAL);
    }
    // NULL timeout means "wait forever", which is what bionic's
    // `sigwaitinfo` uses. A non-NULL pointer is a relative timespec.
    let deadline = if timeout_pointer == 0 {
        u64::MAX
    } else {
        let mut raw = [0_u8; 16];
        if user_memory::copy_from_user(timeout_pointer, &mut raw).is_err() {
            return errno(EFAULT);
        }
        let seconds = u64::from_le_bytes(raw[0..8].try_into().unwrap()) as i64;
        let nanos = i64::from_le_bytes(raw[8..16].try_into().unwrap());
        if seconds < 0 || nanos < 0 || nanos >= 1_000_000_000 {
            return errno(EINVAL);
        }
        let millis = seconds.saturating_mul(1000) + nanos / 1_000_000;
        timer::ticks().saturating_add(timer::milliseconds_to_ticks(millis as u64))
    };
    loop {
        let pending = crate::linux_signal::pending(task) & mask;
        for signal in 1..=64_u32 {
            if pending & (1 << (signal - 1)) == 0 {
                continue;
            }
            crate::linux_signal::clear_pending(task, signal);
            if info_pointer != 0 {
                let mut record = [0_u8; SIGINFO_SIZE];
                record[0..4].copy_from_slice(&signal.to_le_bytes()); // ssi_signo
                record[12..16].copy_from_slice(&(-1_i32).to_le_bytes()); // SI_KERNEL
                if user_memory::copy_to_user(&record, info_pointer).is_err() {
                    return errno(EFAULT);
                }
            }
            return signal as u64;
        }
        if timer::ticks() >= deadline {
            return errno(EAGAIN);
        }
        scheduler::sleep(1);
    }
}

/// `rt_sigaction(2)`: store/retrieve one disposition. The AArch64
/// `struct sigaction` is `{ handler, flags, restorer, mask }` (32 bytes).
pub(super) fn linux_rt_sigaction(signal: u64, action_pointer: u64, old_pointer: u64) -> u64 {
    if signal == 0 || signal > 64 {
        return errno(EINVAL);
    }
    // POSIX/Linux do not permit changing SIGKILL or SIGSTOP dispositions.
    // In particular, accepting SIG_IGN for SIGKILL would make linux_kill's
    // ignored-disposition fast path bypass the unconditionally fatal signal.
    if action_pointer != 0 {
        // Match by value: a cast is not a pattern in current Rust.
        let sigkill = u64::from(crate::linux_signal::SIGKILL);
        let sigstop = u64::from(crate::linux_signal::SIGSTOP);
        if signal == sigkill || signal == sigstop {
            return errno(EINVAL);
        }
    }
    let task = scheduler::current_task_id();
    if old_pointer != 0 {
        let old = crate::linux_signal::action(task, signal as u32).unwrap_or_default();
        let mut bytes = [0_u8; 32];
        bytes[..8].copy_from_slice(&old.handler.to_le_bytes());
        bytes[8..16].copy_from_slice(&old.flags.to_le_bytes());
        bytes[16..24].copy_from_slice(&old.restorer.to_le_bytes());
        bytes[24..32].copy_from_slice(&old.mask.to_le_bytes());
        if user_memory::copy_to_user(&bytes, old_pointer).is_err() {
            return errno(EFAULT);
        }
    }
    if action_pointer != 0 {
        let mut bytes = [0_u8; 32];
        if user_memory::copy_from_user(action_pointer, &mut bytes).is_err() {
            return errno(EFAULT);
        }
        let action = crate::linux_signal::Action {
            handler: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            flags: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
            restorer: u64::from_le_bytes(bytes[16..24].try_into().unwrap()),
            mask: u64::from_le_bytes(bytes[24..32].try_into().unwrap()),
        };
        crate::linux_signal::set_action(task, signal as u32, action);
    }
    0
}

/// `sigaltstack(2)`: register/read the alternate signal stack. The kernel
/// `stack_t` is `{ sp, flags(int), pad, size }` (24 bytes).
pub(super) fn linux_sigaltstack(stack_pointer: u64, old_pointer: u64) -> u64 {
    const SS_ONSTACK: u64 = 1;
    const SS_DISABLE: u64 = 2;
    const MINSIGSTKSZ: u64 = 2048;
    let task = scheduler::current_task_id();

    if old_pointer != 0 {
        let mut bytes = [0_u8; 24];
        if let Some((sp, size)) = crate::linux_signal::altstack(task) {
            bytes[..8].copy_from_slice(&sp.to_le_bytes());
            let flags = if crate::linux_signal::on_altstack(task) {
                SS_ONSTACK
            } else {
                0
            };
            bytes[8..12].copy_from_slice(&(flags as i32).to_le_bytes());
            bytes[16..24].copy_from_slice(&size.to_le_bytes());
        } else {
            bytes[8..12].copy_from_slice(&(SS_DISABLE as i32).to_le_bytes());
        }
        if user_memory::copy_to_user(&bytes, old_pointer).is_err() {
            return errno(EFAULT);
        }
    }

    if stack_pointer != 0 {
        let mut bytes = [0_u8; 24];
        if user_memory::copy_from_user(stack_pointer, &mut bytes).is_err() {
            return errno(EFAULT);
        }
        let sp = u64::from_le_bytes(bytes[..8].try_into().unwrap());
        let flags = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as u64;
        let size = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
        if flags & SS_DISABLE != 0 {
            crate::linux_signal::set_altstack(task, None);
        } else if flags & SS_ONSTACK != 0 || sp == 0 || size < MINSIGSTKSZ {
            return errno(EINVAL);
        } else if sp.checked_add(size).is_none() {
            return errno(EINVAL);
        } else {
            crate::linux_signal::set_altstack(task, Some((sp, size)));
        }
    }
    0
}

/// `kill(2)`/`tgkill(2)`. `SIGKILL` and default-terminating signals terminate
/// the target; a default-ignored signal (including `SIGCHLD`) is a no-op; a
/// user handler is recorded as pending and entered when the target next
/// returns to EL0. `pid == 0` or a negative pid targets the caller (no process
/// groups).
pub(super) fn linux_kill(pid: i64, signal: u64) -> u64 {
    const ESRCH: u64 = 3;
    if signal > 64 {
        return errno(EINVAL);
    }
    let task = scheduler::current_task_id();
    let target = if pid > 0 { pid as u64 } else { task };
    if target != task {
        if !scheduler::task_alive(target) {
            return errno(ESRCH);
        }
        // Linux checks the sender's credentials here. Every task runs as uid
        // 0 in this system, so a uid comparison would authorize everything;
        // the real boundary is the kernel object graph: self, own threads,
        // parent/child, an explicit CAP_KILL handle, or another Linux task.
        // Native daemons (net_server, wolfser, drivers) are unreachable from
        // a stray pid guess.
        if !may_signal(task, target) {
            return errno(EPERM);
        }
    }
    if signal == 0 {
        return 0;
    }
    let signal = signal as u32;
    let handler = if crate::linux_signal::has_table(target) {
        crate::linux_signal::action(target, signal)
            .map(|action| action.handler)
            .unwrap_or(crate::linux_signal::SIG_DFL)
    } else {
        crate::linux_signal::SIG_DFL
    };
    if handler == crate::linux_signal::SIG_IGN {
        return 0;
    }
    if handler == crate::linux_signal::SIG_DFL {
        if crate::linux_signal::default_terminates(signal) || signal == crate::linux_signal::SIGKILL
        {
            if target == task || scheduler::group_leader(target) == scheduler::group_leader(task) {
                // A default-terminating signal ends the whole thread group
                // (glibc abort() raises against itself, pthread_kill can target
                // a sibling): the other threads share the leader's address
                // space and would fault on the torn-down pages if one Task died
                // alone.
                scheduler::exit_group_signaled(signal as u8);
            }
            let _ = scheduler::kill_task(target, Some(signal as u8));
        }
        return 0;
    }
    // A real handler: remember the signal and, for another task, wake it from
    // sleep/block so its next return to EL0 (SVC or IRQ) enters the handler.
    crate::linux_signal::raise(target, signal);
    if target != task {
        scheduler::wake_for_signal(target);
    }
    0
}

/// Authorization for `kill(2)`: self, same thread group, parent or child, a
/// delegated `CAP_KILL` handle, or another Linux task. Native daemons stay out
/// of reach unless a handle explicitly grants `CAP_KILL`.
#[cfg(feature = "linux-abi")]
pub(super) fn may_signal(sender: u64, target: u64) -> bool {
    if sender == target || scheduler::group_leader(sender) == scheduler::group_leader(target) {
        return true;
    }
    if scheduler::task_parent(target) == Some(sender)
        || scheduler::task_parent(sender) == Some(target)
    {
        return true;
    }
    if scheduler::task_has_target_rights(sender, target, crate::capability::CAP_KILL) {
        return true;
    }
    matches!(
        (
            scheduler::task_personality(sender),
            scheduler::task_personality(target),
        ),
        (
            Some(scheduler::Personality::Linux),
            Some(scheduler::Personality::Linux)
        )
    )
}

/// Monotonic time from the 100 Hz scheduler tick as `(seconds, nanoseconds)`.
fn monotonic_time() -> (u64, u64) {
    let ticks = timer::ticks();
    (ticks / 100, (ticks % 100) * 10_000_000)
}

pub(super) fn linux_clock_gettime(clock: u64, timespec: u64) -> u64 {
    const CLOCK_REALTIME: u64 = 0;
    const CLOCK_REALTIME_COARSE: u64 = 5;
    // Only the realtime clocks are wall-clock; every other id keeps the
    // monotonic tick count (including CPU-time ids glibc may probe).
    let (seconds, nanoseconds) = if matches!(clock, CLOCK_REALTIME | CLOCK_REALTIME_COARSE) {
        crate::rtc::now()
            .map(|(seconds, micros)| (seconds, micros * 1_000))
            .unwrap_or_else(monotonic_time)
    } else {
        monotonic_time()
    };
    let mut bytes = [0_u8; 16];
    bytes[..8].copy_from_slice(&seconds.to_le_bytes());
    bytes[8..].copy_from_slice(&nanoseconds.to_le_bytes());
    if user_memory::copy_to_user(&bytes, timespec).is_err() {
        return errno(EFAULT);
    }
    0
}

/// `clock_getres(2)`: the scheduler tick is the resolution.
pub(super) fn linux_clock_getres(resolution: u64) -> u64 {
    if resolution == 0 {
        return 0;
    }
    let mut bytes = [0_u8; 16];
    bytes[8..].copy_from_slice(&10_000_000_u64.to_le_bytes());
    if user_memory::copy_to_user(&bytes, resolution).is_err() {
        return errno(EFAULT);
    }
    0
}

pub(super) fn linux_gettimeofday(time: u64) -> u64 {
    if time == 0 {
        return 0;
    }
    let (seconds, micros) = crate::rtc::now().unwrap_or_else(|| {
        let ticks = timer::ticks();
        (ticks / 100, (ticks % 100) * 10_000)
    });
    let mut bytes = [0_u8; 16];
    bytes[..8].copy_from_slice(&seconds.to_le_bytes());
    bytes[8..16].copy_from_slice(&micros.to_le_bytes());
    if user_memory::copy_to_user(&bytes, time).is_err() {
        return errno(EFAULT);
    }
    0
}

/// `nanosleep`/`clock_nanosleep`: blocking is a scheduler sleep, clamped so a
/// program cannot wedge the kernel with an absurd timeout.
pub(super) fn linux_nanosleep(request: u64, remaining: u64) -> u64 {
    let mut bytes = [0_u8; 16];
    if user_memory::copy_from_user(request, &mut bytes).is_err() {
        return errno(EFAULT);
    }
    let seconds = u64::from_le_bytes(bytes[..8].try_into().unwrap());
    let nanoseconds = u64::from_le_bytes(bytes[8..].try_into().unwrap());
    let millis = seconds
        .saturating_mul(1000)
        .saturating_add(nanoseconds / 1_000_000)
        .min(60_000);
    if millis != 0 {
        scheduler::sleep(millis);
    } else {
        scheduler::yield_current();
    }
    if remaining != 0 {
        let zero = [0_u8; 16];
        let _ = user_memory::copy_to_user(&zero, remaining);
    }
    0
}

/// Writes the real/effective/saved id triple. The Linux personality runs
/// everything as root, so all three slots read back 0; a bad user pointer is
/// ignored rather than failing the call.
/// `process_vm_readv(2)` / `process_vm_writev(2)`: every thread group owns one
/// address space and libunwindstack asks for its own process, so same-pid
/// transfers copy through the normal user-memory helpers. A foreign pid is
/// reported as ESRCH; partial transfers return the byte count like Linux.
pub(super) fn linux_process_vm(pid: u64, local_iov: u64, liovcnt: u64,
                               remote_iov: u64, riovcnt: u64, write: bool) -> u64 {
    const ESRCH: u64 = 3;
    const IOV_MAX: u64 = 1024;
    const CHUNK: usize = 4096;
    if liovcnt == 0 || riovcnt == 0 || liovcnt > IOV_MAX || riovcnt > IOV_MAX {
        return errno(EINVAL);
    }
    if pid == 0 || pid != crate::scheduler::current_linux_pid() {
        return errno(ESRCH);
    }
    fn read_iovecs(base: u64, count: u64) -> Option<alloc::vec::Vec<(u64, usize)>> {
        let mut out = alloc::vec::Vec::with_capacity(count as usize);
        for index in 0..count {
            let mut raw = [0_u8; 16];
            let at = base.checked_add(index.checked_mul(16)?)?;
            user_memory::copy_from_user(at, &mut raw).ok()?;
            let pointer = u64::from_le_bytes(raw[0..8].try_into().ok()?);
            let length = u64::from_le_bytes(raw[8..16].try_into().ok()?);
            out.push((pointer, usize::try_from(length).ok()?));
        }
        Some(out)
    }
    let (Some(local), Some(remote)) = (read_iovecs(local_iov, liovcnt),
                                      read_iovecs(remote_iov, riovcnt)) else {
        return errno(EFAULT);
    };
    let mut buffer = alloc::vec![0_u8; CHUNK];
    let mut left = 0_usize;
    let mut right = 0_usize;
    let mut local_offset = 0_usize;
    let mut remote_offset = 0_usize;
    let mut copied = 0_u64;
    loop {
        while left < local.len() && local_offset >= local[left].1 {
            left += 1;
            local_offset = 0;
        }
        while right < remote.len() && remote_offset >= remote[right].1 {
            right += 1;
            remote_offset = 0;
        }
        if left >= local.len() || right >= remote.len() {
            break;
        }
        let available_local = local[left].1 - local_offset;
        let available_remote = remote[right].1 - remote_offset;
        let mut wanted = available_local.min(available_remote);
        if wanted == 0 {
            break;
        }
        while wanted > 0 {
            let step = wanted.min(buffer.len());
            let local_pointer = local[left].0 + local_offset as u64;
            let remote_pointer = remote[right].0 + remote_offset as u64;
            let result = if write {
                user_memory::copy_from_user(local_pointer, &mut buffer[..step])
                    .and_then(|()| user_memory::copy_to_user(&buffer[..step], remote_pointer))
            } else {
                user_memory::copy_from_user(remote_pointer, &mut buffer[..step])
                    .and_then(|()| user_memory::copy_to_user(&buffer[..step], local_pointer))
            };
            if result.is_err() {
                return if copied > 0 { copied } else { errno(EFAULT) };
            }
            copied += step as u64;
            local_offset += step;
            remote_offset += step;
            wanted -= step;
        }
    }
    copied
}

/// `capget(2)`/`capset(2)`: Linux capability sets do not exist in this
/// personality (uid 0 is implicit and the kernel checks capabilities through
/// its own object graph), so report an empty set and accept writes. Zygote
/// reads its capabilities before forking system_server and aborts if
/// capget is missing; the zero result also makes the child's capset a no-op.
pub(super) fn linux_capget(header: u64, data: u64) -> u64 {
    const VERSION_3: u32 = 0x2008_0522;
    if header == 0 {
        return errno(EFAULT);
    }
    let mut raw = [0_u8; 8];
    if user_memory::copy_from_user(header, &mut raw).is_err() {
        return errno(EFAULT);
    }
    let version = u32::from_le_bytes(raw[0..4].try_into().unwrap());
    if version != VERSION_3 && version != 0x1998_0338 && version != 0x2007_1026 {
        return errno(EINVAL);
    }
    if data != 0 {
        // Two `__user_cap_data_struct` records for _LINUX_CAPABILITY_VERSION_3
        // (effective, permitted, inheritable). The guest runs as root and the
        // kernel has no capability object graph, so report the full set:
        // inputflinger aborts with LOG_ALWAYS_FATAL unless CAP_BLOCK_SUSPEND
        // (36) is effective, and other components probe capabilities too.
        let mut full = [0_u8; 24];
        for word in 0..6 {
            full[word * 4..word * 4 + 4].copy_from_slice(&0xffff_ffff_u32.to_le_bytes());
        }
        if user_memory::copy_to_user(&full, data).is_err() {
            return errno(EFAULT);
        }
    }
    0
}

pub(super) fn linux_capset(_header: u64, _data: u64) -> u64 {
    0
}

/// `prctl(2)`: only the thread name is meaningful for the staged runtime;
/// everything else keeps the old permissive success.
pub(super) fn linux_prctl(option: u64, argument: u64) -> u64 {
    const PR_SET_NAME: u64 = 15;
    const PR_GET_NAME: u64 = 16;
    const PR_CAPBSET_READ: u64 = 23;
    const PR_CAPBSET_DROP: u64 = 24;
    // Linux's capability bounding set ends at CAP_CHECKPOINT_RESTORE (40).
    // Zygote's child specialization walks it with PR_CAPBSET_READ until the
    // kernel answers EINVAL; returning 0 for every unknown option made that
    // loop run forever (millions of prctl calls, the app never attached).
    const CAP_LAST_CAP: u64 = 40;
    match option {
        PR_CAPBSET_READ => {
            if argument <= CAP_LAST_CAP {
                1
            } else {
                errno(EINVAL)
            }
        }
        PR_CAPBSET_DROP => {
            if argument <= CAP_LAST_CAP {
                0
            } else {
                errno(EINVAL)
            }
        }
        PR_SET_NAME => {
            if argument == 0 {
                return errno(EFAULT);
            }
            let mut raw = [0_u8; 16];
            if user_memory::copy_from_user(argument, &mut raw).is_err() {
                return errno(EFAULT);
            }
            let length = raw.iter().position(|byte| *byte == 0).unwrap_or(raw.len());
            crate::scheduler::set_current_task_name(&raw[..length]);
            0
        }
        PR_GET_NAME => {
            if argument == 0 {
                return errno(EFAULT);
            }
            let raw = [0_u8; 16];
            if user_memory::copy_to_user(&raw, argument).is_err() {
                return errno(EFAULT);
            }
            0
        }
        _ => 0,
    }
}

pub(super) fn linux_getres_id(real: u64, effective: u64, saved: u64, id: u32) -> u64 {
    let bytes = id.to_le_bytes();
    for pointer in [real, effective, saved] {
        if pointer != 0 {
            let _ = crate::user_memory::copy_to_user(&bytes, pointer);
        }
    }
    0
}

pub(super) fn linux_getrlimit(resource: u64, buffer: u64) -> u64 {
    const RLIMIT_STACK: u64 = 3;
    const RLIMIT_NOFILE: u64 = 7;
    let limit: u64 = match resource {
        RLIMIT_STACK => 8 * 1024 * 1024,
        RLIMIT_NOFILE => crate::linux_fd::MAX_FDS as u64,
        _ => 1 << 30,
    };
    let mut bytes = [0_u8; 16];
    bytes[..8].copy_from_slice(&limit.to_le_bytes());
    bytes[8..].copy_from_slice(&limit.to_le_bytes());
    if user_memory::copy_to_user(&bytes, buffer).is_err() {
        return errno(EFAULT);
    }
    0
}

pub(super) fn linux_sched_getaffinity(size: u64, mask: u64) -> u64 {
    if size < 8 {
        return errno(EINVAL);
    }
    let size = (size as usize).min(1024);
    // Report the CPUs the machine actually has. Rust's
    // `available_parallelism` and async-global-executor size their worker
    // pool from this; answering "one CPU" on an SMP guest collapses the
    // executor to a single thread, which starves zbus's reader behind the
    // executor's `tick()` loop.
    let cpus = crate::smp::cpu_count().clamp(1, size * 8);
    let mut bytes = alloc::vec![0_u8; size];
    for cpu in 0..cpus {
        bytes[cpu / 8] |= 1 << (cpu % 8);
    }
    if user_memory::copy_to_user(&bytes, mask).is_err() {
        return errno(EFAULT);
    }
    size as u64
}

pub(super) fn linux_uname(buffer: u64) -> u64 {
    // `struct utsname` is six 65-byte fields.
    let mut bytes = [0_u8; 6 * 65];
    let fields: [&[u8]; 6] = [
        b"Linux",
        b"werewolf",
        crate::platform::LINUX_RELEASE.as_bytes(),
        b"#1 SMP",
        b"aarch64",
        b"(none)",
    ];
    for (index, text) in fields.iter().enumerate() {
        let start = index * 65;
        bytes[start..start + text.len()].copy_from_slice(text);
    }
    if user_memory::copy_to_user(&bytes, buffer).is_err() {
        return errno(EFAULT);
    }
    0
}

pub(super) fn linux_getrandom(buffer: u64, length: u64, flags: u64) -> u64 {
    // GRND_NONBLOCK(1) | GRND_RANDOM(2) | GRND_INSECURE(4). The kernel CSPRNG
    // never blocks, so all three are answered with real random bytes.
    if flags & !0x7 != 0 {
        return errno(EINVAL);
    }
    let length = length.min(256) as usize;
    let mut bytes = alloc::vec![0_u8; length];
    crate::entropy::fill(&mut bytes);
    if user_memory::copy_to_user(&bytes, buffer).is_err() {
        return errno(EFAULT);
    }
    length as u64
}
