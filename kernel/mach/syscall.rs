//! System call interface: tasks request kernel services through `svc #0`.
//!
//! Calling convention: call number in x8, arguments in x0-x5, result in x0.
//! SYS_ALLOC_DMA additionally returns the buffer's physical address in x1.
//! The SVC trampoline (exception_svc_dispatch in main.rs) saves the full
//! register bank plus ELR_EL1/SPSR_EL1 on the kernel stack before dispatch.
//! Keeping ELR/SPSR in the *stack frame* is essential: syscalls like
//! receive() block and switch to another task, and other tasks take
//! exceptions that overwrite the CPU-global ELR_EL1/SPSR_EL1 registers.
//! The per-task stack copy is what makes eret land back in the right task.

use alloc::{format, vec, vec::Vec};

use silver_microkernel::mem_policy;

use crate::{
    allocator, capability, channel, console, elf, frame_allocator, ipc, memory, mmu, mutex,
    scheduler, timer, user_memory, vfs,
};

pub const SYS_SLEEP: u64 = 1;
pub const SYS_SEND: u64 = 2;
pub const SYS_RECEIVE: u64 = 3;
pub const SYS_REGISTER: u64 = 4;
pub const SYS_LOOKUP: u64 = 5;
pub const SYS_PRINT: u64 = 6;
pub const SYS_WHOAMI: u64 = 7;
pub const SYS_PRINT_HEX: u64 = 8;
pub const SYS_PRINT_DEC: u64 = 9;
pub const SYS_MUTEX_LOCK: u64 = 10;
pub const SYS_MUTEX_UNLOCK: u64 = 11;
pub const SYS_CHAN_SEND: u64 = 12;
pub const SYS_CHAN_RECV: u64 = 13;
pub const SYS_SPAWN: u64 = 14;
pub const SYS_EXIT: u64 = 15;
pub const SYS_UNREGISTER: u64 = 16;
pub const SYS_TASK_ALIVE: u64 = 17;
pub const SYS_BRK: u64 = 18;
pub const SYS_READ: u64 = 19;
pub const SYS_UPTIME: u64 = 20;
pub const SYS_MEMINFO: u64 = 21;
pub const SYS_TASK_LIST: u64 = 22;
pub const SYS_SPAWN_ARGS: u64 = 23;
pub const SYS_ARGS: u64 = 24;
pub const SYS_WAIT: u64 = 25;
pub const SYS_KILL: u64 = 26;
pub const SYS_FS_OPEN: u64 = 27;
pub const SYS_FS_READ: u64 = 28;
pub const SYS_FS_WRITE: u64 = 29;
pub const SYS_FS_CREATE: u64 = 30;
pub const SYS_FS_CLOSE: u64 = 31;
pub const SYS_FS_READ_DIR: u64 = 32;
pub const SYS_FS_MKDIR: u64 = 33;
pub const SYS_CHDIR: u64 = 34;
pub const SYS_GETCWD: u64 = 35;
pub const SYS_FS_UNLINK: u64 = 36;
pub const SYS_FS_RMDIR: u64 = 37;
pub const SYS_FS_RENAME: u64 = 38;
pub const SYS_CONSOLE_SET: u64 = 39;
pub const SYS_TASK_RESUME: u64 = 40;
pub const SYS_WAIT_EVENT: u64 = 41;
pub const SYS_CAP_GET_TASK_ID: u64 = 60;
pub const SYS_CAP_GRANT: u64 = 61;
pub const SYS_MAP_PHYS: u64 = 62;
/// Maps a non-DRAM physical range as Normal Non-Cacheable user memory.
pub const SYS_MAP_PHYS_NC: u64 = 96;
pub const SYS_BIND_IRQ: u64 = 63;
pub const SYS_WAIT_IRQ: u64 = 64;
pub const SYS_TRY_SEND: u64 = 65;
pub const SYS_STOP_CONSOLE: u64 = 66;
pub const SYS_ALLOC_DMA: u64 = 67;
pub const SYS_PCI_READ: u64 = 68;
pub const SYS_PCI_WRITE: u64 = 69;
pub const SYS_SPAWN_PATH: u64 = 70;
pub const SYS_POWER_OFF: u64 = 71;
/// Reset through PSCI `SYSTEM_RESET`; requires `CAP_POWER`, same as power-off.
pub const SYS_POWER_RESET: u64 = 97;
/// Returns the caller's first capability id for a target covering `rights`.
pub const SYS_CAP_FIND: u64 = 99;
/// Owner-consented, region-scoped DMA share: `(recipient, base, size)`.
pub const SYS_DMA_GRANT_SELF: u64 = 101;
/// Delegate a device MMIO sub-range the caller already owns.
pub const SYS_MMIO_GRANT: u64 = 102;
/// Claim a PCI BAR range (requires `CAP_PCI`) and receive a region-scoped
/// `CAP_MMIO` for exactly that range.
pub const SYS_MMIO_CLAIM: u64 = 103;
/// Whether the platform/DT bound a driver program.
pub const SYS_DRIVER_BOUND: u64 = 104;
/// Like `SYS_SPAWN_ARGS`, but the new task owns the console before it is
/// dispatched: no window in which a fast child can run (and lose its output)
/// before the parent hands it the console.
pub const SYS_SPAWN_ARGS_CONSOLE: u64 = 105;

/// Copies the kernel's human-readable platform identity into a user buffer.
/// Silver userspace uses it for `fastfetch`; there is no path through Linux
/// ABI, which has its own `/proc` view.
pub const SYS_PLATFORM_INFO: u64 = 109;
/// Irreversibly enter Capsicum-style capability mode. Path-based operations
/// are refused from then on; already-open descriptors stay usable under their
/// own rights. Returns 0 on success, `SYSCALL_ERROR` when no task is current.
pub const SYS_CAP_ENTER: u64 = 106;
/// `cap_rights_limit(fd, mask)`: clears every fd right not in `mask`. The mask
/// may only narrow; unknown bits fail the call instead of being ignored.
pub const SYS_CAP_RIGHTS_LIMIT: u64 = 107;
/// `cap_rights_get(fd)`: returns the descriptor's current rights mask.
pub const SYS_CAP_RIGHTS_GET: u64 = 108;
/// Spawns a dynamically loaded ELF with the AArch64 **Linux** syscall
/// personality (`x8` = Linux syscall number) instead of the Silver table.
pub const SYS_SPAWN_LINUX_PATH: u64 = 98;
/// `SYS_SPAWN_LINUX_ARGS(path, packed_args, len)`: like the path call, with
/// extra argv entries (NUL-separated) so tools such as `service list` receive
/// their subcommand instead of only argv[0].
pub const SYS_SPAWN_LINUX_ARGS: u64 = 116;
/// `task_freeze(cap)`: Jetsam-style suspension of a target task. Requires
/// `CAP_FREEZE` on the capability. Idempotent.
pub const SYS_TASK_FREEZE: u64 = 117;
/// `task_thaw(cap)`: reverses `SYS_TASK_FREEZE`, restoring the exact prior
/// scheduling state (ready, blocked, or a still-future sleep deadline).
pub const SYS_TASK_THAW: u64 = 118;
/// `power_state()`: current power state (0 active, 1 idle, 2 standby).
pub const SYS_POWER_STATE: u64 = 119;
/// `power_info(buffer)`: copies a `PowerInfo` snapshot (battery, charger,
/// thermal, charge policy, memory pressure) to EL0. Read-only; any task.
pub const SYS_POWER_INFO: u64 = 120;
/// `power_report(buffer)`: charger/battery driver publishes measurements.
/// Requires global `CAP_POWER`; the kernel stores them, `dragon` interprets.
pub const SYS_POWER_REPORT: u64 = 121;
/// `power_charge(mode)`: request off/trickle/slow/normal/fast. Requires
/// `CAP_POWER`; returns the effective clamped mode. The kernel records the
/// policy ceiling, the charger driver enforces the hardware limit.
pub const SYS_POWER_CHARGE: u64 = 122;
/// `power_suspend(mode)`: 0 = shallow standby (park APs, WFI), 1 = deep PSCI
/// `SYSTEM_SUSPEND` (reserved until the resume vector exists). Requires
/// `CAP_POWER`.
pub const SYS_POWER_SUSPEND: u64 = 123;
/// `pm_stats(buffer)`: process-lifecycle event counters since boot
/// (`froze`/`thawed`/`killed`). Read-only; `dragon status` uses it.
pub const SYS_PM_STATS: u64 = 124;
/// `task_freeze_id(pid)`: freeze any live task by task id. Requires the
/// global `CAP_POLICY` privilege; the policy daemon (`dragon`) uses it to
/// suspend a victim selected from `SYS_TASK_LIST`.
pub const SYS_TASK_FREEZE_ID: u64 = 125;
/// `task_thaw_id(pid)`: reverse `SYS_TASK_FREEZE_ID`. Requires `CAP_POLICY`.
pub const SYS_TASK_THAW_ID: u64 = 126;
pub const SYS_MMAP: u64 = 72;
pub const SYS_MUNMAP: u64 = 73;
pub const SYS_MOUNT: u64 = 80;
pub const SYS_UMOUNT: u64 = 81;
pub const SYS_GETPPID: u64 = 82;
pub const SYS_WAITPID: u64 = 83;
pub const SYS_SPAWN_ARGSV: u64 = 84;
pub const SYS_MEMINFO_V2: u64 = 85;
pub const SYS_HEALTH: u64 = 86;
pub const SYS_FS_REPLACE: u64 = 87;
pub const SYS_FS_USAGE: u64 = 88;
/// Fills an EL0 buffer from the kernel CSPRNG: `random(buffer, length)`.
/// Returns the byte count, or `SYSCALL_ERROR` on a bad buffer.
pub const SYS_RANDOM: u64 = 90;
/// Returns the current memory-pressure level: 0 normal, 1 warning,
/// 2 critical. Native ABI only; the Linux ABI keeps its own errno space.
pub const SYS_MEMORY_PRESSURE: u64 = 91;
/// Arm a hardware write watchpoint: `debug_watch(address, length)`.
/// Debug builds only (`gdb-stub`).
pub const SYS_DEBUG_WATCH: u64 = 92;
/// Copy the kernel console ring into an EL0 buffer: `log_dump(buffer, len)`.
/// Returns the byte count. Native ABI only; `dmesg` uses it.
pub const SYS_LOG_DUMP: u64 = 93;
/// Unconditional boot/diagnostic console write for privileged services.
/// Unlike `SYS_PRINT` it is not gated on holding the interactive console, so
/// supervisors and boot-time services can report progress while a foreground
/// shell owns the terminal. Requires `CAP_CONSOLE_GRANT`.
pub const SYS_KLOG: u64 = 110;
/// `SYS_UART_INFO(which)`: expose the console UART's live description
/// (0 base, 1 size, 2 intid, 3 kind) so the userspace console driver binds to
/// the tree instead of a hard-coded address. Requires `CAP_MMIO`.
pub const SYS_UART_INFO: u64 = 111;
/// Generic device port used by an EL0 server (attach/fetch/reply).
pub const SYS_PORT_ATTACH: u64 = 112;
pub const SYS_PORT_FETCH: u64 = 113;
/// Like `SYS_PORT_FETCH`, but also writes the submitting task id to a pointer.
pub const SYS_PORT_FETCH_ID: u64 = 127;
pub const SYS_PORT_REPLY: u64 = 114;
/// `SYS_PORT_DEATH()`: returns the next exited process tgid, or error when
/// the queue is empty. Requires `CAP_CONSOLE_GRANT` like the port server.
pub const SYS_PORT_DEATH: u64 = 128;
/// Creates a non-blocking `AF_UNIX` socket pair for the caller and writes the
/// two descriptor numbers (`u64` each) to the given buffer. Used by the EL0
/// binder broker to make `BitTube`s for services that hand file descriptors
/// to clients; descriptor policy stays in EL0.
pub const SYS_SOCKETPAIR: u64 = 115;
/// `SYS_FD_SEND(fd, buffer, length)`: sends one datagram on an AF_UNIX socket
/// descriptor in the caller's table (the broker's synthetic vsync BitTube).
pub const SYS_FD_SEND: u64 = 129;

const ARGUMENT_LIMIT: usize = 192;
const PATH_LIMIT: usize = 191;
const IO_LIMIT: usize = 4096;
/// SFS allocation granularity, used for conservative quota forecasts.
const FS_BLOCK_SIZE: usize = 512;
/// Upper bound on a file loaded for execution, so a huge VFS blob cannot be
/// cloned into kernel memory before `elf::load_elf` rejects its segments. This
/// matches the VFS file cap: the heap is only 2 MiB.
/// Native ELFs are small; this bounds the whole-file read the native loader
/// performs (`vfs::read_file`), independently of the 256 MiB format cap.
const EXEC_FILE_LIMIT: usize = 32 * 1024 * 1024;
/// A foreign (Linux) main executable is streamed from the VFS, so it may be
/// larger than the whole-file read cap. The bound is the image frame budget
/// (`linux_elf::MAX_IMAGE_PAGES`), not a transient heap buffer.
#[cfg(feature = "linux-abi")]
const LINUX_EXEC_LIMIT: usize = 32 * 1024 * 1024;
/// Upper bound on a versioned spawn-arguments block copied from userspace.
const SPAWN_ARGS_LIMIT: usize = 4096;

/// Well-known Scout task ID.
///
/// * demo boot and the fog PoC start Scout directly after idle, so it is 1;
/// * the normal QEMU boot starts silverd first (id 1) and lets it create
///   Scout second, so Scout is 2.
#[cfg(any(feature = "demo-tasks", feature = "fog"))]
pub const SCOUT_ID: u64 = 1;
#[cfg(all(not(feature = "demo-tasks"), not(feature = "fog")))]
pub const SCOUT_ID: u64 = 2;

/// Longest name the nameserver protocol carries: payload is 32 bytes, two go
/// to the "R "/"L " prefix.
const NAME_LIMIT: usize = ipc::PAYLOAD_SIZE - 2;

/// Written into x0 when the call number is not in the table.
pub const SYSCALL_ERROR: u64 = u64::MAX;
pub const SYSCALL_TIMEOUT: u64 = u64::MAX - 1;

/// Upper bound on the kernel-side nameserver RPC (`R`/`U`/`L` to SCOUT_ID).
/// Scout is an EL0 task: if it hangs, every register/lookup must fail with
/// `SYSCALL_TIMEOUT` instead of sleeping forever. 3000 ticks = 30 s at 100 Hz.
const NAME_RPC_TIMEOUT_TICKS: u64 = 3000;
pub const SYSCALL_STOPPED: u64 = u64::MAX - 2;
/// `SYS_WAITPID`: no such child, or its zombie record was already consumed.
pub const SYSCALL_ECHILD: u64 = u64::MAX - 3;

/// Frame layout built by the SVC trampoline: x0-x30, then ELR, then SPSR.
pub(crate) const FRAME_QUADWORDS: usize = 33;

/// Stable userspace ABI for SYS_MEMINFO. All values are byte counts.
#[repr(C)]
struct MemoryInfo {
    total_bytes: u64,
    used_bytes: u64,
    free_bytes: u64,
}

#[repr(C)]
struct MemoryInfoV2 {
    version: u64,
    size: u64,
    total_bytes: u64,
    used_bytes: u64,
    free_bytes: u64,
    task_frames: u64,
    heap_pages: u64,
    mmap_bytes: u64,
    dma_pages: u64,
    capabilities: u64,
    open_files: u64,
}

/// `SYS_PM_STATS`: monotonic process-lifecycle event counters. Live state is
/// read from `SYS_TASK_LIST`; these say how often policy acted since boot.
#[repr(C)]
struct PmStats {
    freeze_events: u64,
    thaw_events: u64,
    kill_events: u64,
}

#[repr(C)]
struct FsUsageInfo {
    inodes: u64,
    data_blocks: u64,
    metadata_blocks: u64,
    blocks: u64,
}

#[repr(C)]
struct HealthInfo {
    version: u64,
    size: u64,
    total_pages: u64,
    free_pages: u64,
    live_tasks: u64,
    zombies: u64,
    open_files: u64,
    dma_leaked_pages: u64,
    dma_quarantined_pages: u64,
    kernel_heap_used: u64,
    kernel_heap_free: u64,
    kernel_heap_total: u64,
    memory_pressure: u64,
    uptime_ticks: u64,
}

/// Kernel objects the demo tasks share. They live behind the syscall
/// boundary: user tasks hold the demo mutex across several syscalls, so
/// the lock is raw (no guard can survive the SVC round trips).
static DEMO_MUTEX: mutex::Mutex<()> = mutex::Mutex::new(());
static DEMO_CHANNEL: channel::Channel<u64> = channel::Channel::new(2);

/// IRQ-return hook for asynchronous Linux signals. The assembly trampoline
/// passes the saved user register bank (x0-x30, ELR, SPSR) before the epilogue
/// publishes ELR/SPSR. Only an EL0t context can receive a signal; an
/// interrupt taken in EL1 (kernel code) is left alone.
#[no_mangle]
pub extern "C" fn silver_irq_signal_return(frame: *mut u64) {
    if frame.is_null() {
        return;
    }
    let frame = unsafe { &mut *(frame as *mut [u64; FRAME_QUADWORDS]) };
    // Same gate as the sigreturn sanitizer: only a native AArch64 EL0t
    // context (M[4:0] = 0) may receive a signal frame. M[4] would select
    // AArch32, which has no signal-frame layout here.
    let from_el0 = frame[32] & 0x1F == 0;
    scheduler::note_irq_pc(frame[31], from_el0);
    if !from_el0 {
        return;
    }
    #[cfg(feature = "linux-abi")]
    if scheduler::current_personality() == scheduler::Personality::Linux {
        let _kernel_lock = crate::smp::BklGuard::new();
        crate::linux_signal::deliver_pending(frame, None);
    }
}

/// Entry point for the SVC trampoline. `frame` points at the saved register
/// bank on the kernel stack; the result is written into frame[0] (x0).
#[no_mangle]
extern "C" fn silver_handle_syscall(frame: *mut u64) {
    // The watched page was made writable to let a logged store retire; the
    // store has executed by now, so read-only protection goes back on.
    #[cfg(feature = "gdb-stub")]
    crate::debug::reprotect_soft_page();
    // Kernel-lock protocol: a task executing kernel code holds the kernel
    // lock. Blocking paths release it around `schedule` and re-acquire on
    // resume, so this guard is dropped exactly once, on the syscall's final
    // return path, right before the trampoline `eret`s back to EL0.
    let _kernel_lock = crate::smp::BklGuard::new();
    let frame = unsafe { &mut *(frame as *mut [u64; FRAME_QUADWORDS]) };
    // P1 diagnostic: frame[32] is the SPSR the trampoline saved at SVC entry
    // (x0-x30 at +0..240, ELR at +248, SPSR at +256 = word 32). Volatile so
    // the store cannot sink past a hang point.
    crate::smp::USER_PSR.store_volatile(frame[32] as u32);
    // P3 diagnostic: coherent timer/GIC delivery snapshot (read-only).
    crate::gic::diag_timer_snapshot();
    let number = frame[8]; // x8 carries the call number
    crate::smp::probe(22);
    #[cfg(feature = "linux-abi")]
    scheduler::note_syscall(frame[8], frame[0], frame[1]);
    #[cfg(feature = "linux-abi")]
    scheduler::set_current_user_frame(frame as *mut _ as u64);

    let result = dispatch_for_personality(frame, number);
    #[cfg(feature = "linux-abi")]
    scheduler::clear_current_user_frame();

    // `rt_sigreturn` has already restored the full user bank, x0 included;
    // writing this syscall's own result over it would replace the resumed
    // value with 0 (a `waitpid` would report 0 instead of the child pid).
    #[cfg(feature = "linux-abi")]
    let restored_by_sigreturn = scheduler::current_personality() == scheduler::Personality::Linux
        && number == crate::linux_abi::SYS_RT_SIGRETURN;
    #[cfg(not(feature = "linux-abi"))]
    let restored_by_sigreturn = false;
    if !restored_by_sigreturn {
        frame[0] = result;
    }
    // A signal raised by this syscall (or by another task) is entered on the
    // way back to EL0. `frame[0]` is set first so delivery can replace x0 with
    // the signal number.
    #[cfg(feature = "linux-abi")]
    if scheduler::current_personality() == scheduler::Personality::Linux {
        crate::linux_signal::deliver_pending(frame, None);
    }
}

/// Routes the call by the task's spawn-time personality. The binary is built
/// without any Linux code when the `linux-abi` feature is off: the branch and
/// the module simply do not exist.
fn dispatch_for_personality(frame: &mut [u64; FRAME_QUADWORDS], number: u64) -> u64 {
    #[cfg(feature = "linux-abi")]
    if scheduler::current_personality() == scheduler::Personality::Linux {
        return crate::linux_abi::dispatch(frame);
    }
    match number {
        SYS_SLEEP => {
            scheduler::sleep(frame[0]);
            0
        }
        SYS_SEND => sys_send(frame[0], frame[1]),
        SYS_TRY_SEND => sys_try_send(frame[0], frame[1]),
        SYS_RECEIVE => sys_receive(frame[0], frame[1]),
        SYS_REGISTER => sys_register_name(frame[0]),
        SYS_LOOKUP => sys_lookup_name(frame[0]),
        SYS_PRINT => sys_print(frame[0], frame[1]),
        SYS_WHOAMI => scheduler::current_task_id(),
        SYS_PRINT_HEX => sys_print_hex(frame[0]),
        SYS_PRINT_DEC => sys_print_dec(frame[0]),
        SYS_MUTEX_LOCK => {
            DEMO_MUTEX.raw_lock();
            0
        }
        SYS_MUTEX_UNLOCK => {
            if DEMO_MUTEX.raw_unlock() {
                0
            } else {
                SYSCALL_ERROR
            }
        }
        SYS_CHAN_SEND => {
            DEMO_CHANNEL.send(frame[0]);
            0
        }
        SYS_CHAN_RECV => DEMO_CHANNEL.receive(),
        SYS_SPAWN => scheduler::spawn_user_with_cap(frame[0], frame[1]).unwrap_or(SYSCALL_ERROR),
        SYS_EXIT => scheduler::exit_current_with_status(frame[0]),
        SYS_UNREGISTER => sys_unregister_name(frame[0]),
        SYS_TASK_ALIVE => u64::from(scheduler::task_alive(frame[0])),
        SYS_BRK => scheduler::change_program_break(frame[0] as usize)
            .map(|address| address as u64)
            .unwrap_or(SYSCALL_ERROR),
        SYS_READ => {
            if scheduler::current_task_owns_console() {
                console::read_byte().map(u64::from).unwrap_or(SYSCALL_ERROR)
            } else {
                SYSCALL_ERROR
            }
        }
        SYS_UPTIME => timer::ticks(),
        SYS_MEMINFO => sys_meminfo(frame[0]),
        SYS_MEMINFO_V2 => sys_meminfo_v2(frame[0]),
        SYS_RANDOM => sys_random(frame[0], frame[1]),
        SYS_MEMORY_PRESSURE => frame_allocator::pressure_level() as u64,
        #[cfg(feature = "gdb-stub")]
        SYS_DEBUG_WATCH => {
            if frame[1] == 0 {
                crate::debug::disarm();
                0
            } else {
                // Hardware first (real boards), plus the software page watch
                // that QEMU TCG can honour.
                let _hardware = crate::debug::arm_write(frame[0], frame[1]);
                let armed = if frame[1] == 4096 {
                    // Page watch in log mode: every write to the page is
                    // reported with its store address and PC, none kills.
                    crate::debug::arm_soft_log(frame[0], frame[1])
                } else {
                    crate::debug::arm_soft(frame[0], frame[1])
                };
                if armed {
                    1
                } else {
                    0
                }
            }
        }
        SYS_HEALTH => sys_health(frame[0]),
        SYS_LOG_DUMP => sys_log_dump(frame[0], frame[1]),
        SYS_KLOG => sys_klog(frame[0], frame[1]),
        SYS_UART_INFO => sys_uart_info(frame[0]),
        SYS_PORT_ATTACH => sys_port_attach(),
        SYS_PORT_FETCH => sys_port_fetch(frame[0], frame[1]),
        SYS_PORT_FETCH_ID => sys_port_fetch_id(frame[0], frame[1], frame[2]),
        SYS_PORT_REPLY => sys_port_reply(frame[0], frame[1], frame[2]),
        SYS_PORT_DEATH => sys_port_death(),
        SYS_SOCKETPAIR => sys_socketpair(frame[0]),
        SYS_FD_SEND => sys_fd_send(frame[0], frame[1], frame[2]),
        SYS_PLATFORM_INFO => sys_platform_info(frame[0], frame[1]),
        SYS_TASK_LIST => sys_task_list(frame[0], frame[1]),
        SYS_SPAWN_ARGS => sys_spawn_with_args(frame[0], frame[1], frame[2], frame[3]),
        SYS_SPAWN_ARGS_CONSOLE => {
            sys_spawn_with_args_console(frame[0], frame[1], frame[2], frame[3])
        }
        SYS_ARGS => sys_arguments(frame[0], frame[1]),
        SYS_WAIT => scheduler::capability_task_id_with_rights(frame[0], capability::CAP_WAIT)
            .and_then(scheduler::wait_for_task)
            .unwrap_or(SYSCALL_ERROR),
        SYS_CONSOLE_SET => {
            if scheduler::capability_task_id_with_rights(frame[0], capability::CAP_CONSOLE_GRANT)
                .map(scheduler::set_console_owner)
                .unwrap_or(false)
            {
                0
            } else {
                SYSCALL_ERROR
            }
        }
        SYS_TASK_RESUME => {
            if scheduler::capability_task_id_with_rights(frame[0], capability::CAP_RESUME)
                .map(scheduler::resume_task)
                .unwrap_or(false)
            {
                0
            } else {
                SYSCALL_ERROR
            }
        }
        SYS_WAIT_EVENT => {
            match scheduler::capability_task_id_with_rights(frame[0], capability::CAP_WAIT)
                .and_then(scheduler::wait_for_task_event)
            {
                Some(scheduler::WaitEvent::Exited(status)) => status.code,
                Some(scheduler::WaitEvent::Stopped) => SYSCALL_STOPPED,
                None => SYSCALL_ERROR,
            }
        }
        SYS_KILL => {
            if scheduler::capability_task_id_with_rights(frame[0], capability::CAP_KILL)
                .map(|target| scheduler::kill_task(target, None))
                .unwrap_or(false)
            {
                0
            } else {
                SYSCALL_ERROR
            }
        }
        SYS_TASK_FREEZE => {
            if scheduler::capability_task_id_with_rights(frame[0], capability::CAP_FREEZE)
                .map(scheduler::freeze_task)
                .unwrap_or(false)
            {
                0
            } else {
                SYSCALL_ERROR
            }
        }
        SYS_TASK_THAW => {
            if scheduler::capability_task_id_with_rights(frame[0], capability::CAP_FREEZE)
                .map(scheduler::thaw_task)
                .unwrap_or(false)
            {
                0
            } else {
                SYSCALL_ERROR
            }
        }
        SYS_POWER_STATE => u64::from(crate::pm::state()),
        SYS_POWER_INFO => sys_power_info(frame[0]),
        SYS_POWER_REPORT => sys_power_report(frame[0]),
        SYS_POWER_CHARGE => sys_power_charge(frame[0]),
        SYS_POWER_SUSPEND => sys_power_suspend(frame[0]),
        SYS_PM_STATS => sys_pm_stats(frame[0]),
        SYS_TASK_FREEZE_ID => {
            if scheduler::current_task_has_rights(capability::CAP_POLICY)
                && scheduler::freeze_task(frame[0])
            {
                0
            } else {
                SYSCALL_ERROR
            }
        }
        SYS_TASK_THAW_ID => {
            if scheduler::current_task_has_rights(capability::CAP_POLICY)
                && scheduler::thaw_task(frame[0])
            {
                0
            } else {
                SYSCALL_ERROR
            }
        }
        SYS_FS_OPEN => sys_fs_open(frame[0], frame[1]),
        SYS_FS_READ => sys_fs_read(frame[0], frame[1], frame[2]),
        SYS_FS_WRITE => sys_fs_write(frame[0], frame[1], frame[2]),
        SYS_FS_CREATE => sys_fs_create(frame[0]),
        SYS_FS_CLOSE => sys_fs_close(frame[0]),
        SYS_FS_READ_DIR => sys_fs_read_dir(frame[0], frame[1], frame[2]),
        SYS_FS_MKDIR => sys_fs_mkdir(frame[0]),
        SYS_CHDIR => sys_chdir(frame[0]),
        SYS_GETCWD => sys_getcwd(frame[0], frame[1]),
        SYS_FS_UNLINK => sys_fs_unlink(frame[0]),
        SYS_FS_RMDIR => sys_fs_rmdir(frame[0]),
        SYS_FS_RENAME => sys_fs_rename(frame[0], frame[1]),
        SYS_FS_REPLACE => sys_fs_replace(frame[0], frame[1]),
        SYS_FS_USAGE => sys_fs_usage(frame[0], frame[1]),
        SYS_CAP_GET_TASK_ID => scheduler::capability_task_id(frame[0]).unwrap_or(SYSCALL_ERROR),
        SYS_CAP_FIND => scheduler::cap_find_for_target(frame[0], frame[1] as u32),
        SYS_CAP_ENTER => {
            if scheduler::enter_current_task_capability_mode() {
                0
            } else {
                SYSCALL_ERROR
            }
        }
        SYS_CAP_RIGHTS_LIMIT => sys_cap_rights_limit(frame[0], frame[1] as u32),
        SYS_CAP_RIGHTS_GET => sys_cap_rights_get(frame[0]),
        SYS_DMA_GRANT_SELF => {
            if scheduler::dma_grant_self(frame[0], frame[1] as usize, frame[2] as usize) {
                0
            } else {
                SYSCALL_ERROR
            }
        }
        SYS_MMIO_GRANT => {
            if scheduler::mmio_grant(frame[0], frame[1] as usize, frame[2] as usize) {
                0
            } else {
                SYSCALL_ERROR
            }
        }
        SYS_MMIO_CLAIM => {
            if scheduler::mmio_claim(frame[0] as usize, frame[1] as usize) {
                0
            } else {
                SYSCALL_ERROR
            }
        }
        SYS_DRIVER_BOUND => u64::from(crate::driver_resources::bound(frame[0])),
        SYS_CAP_GRANT => {
            if scheduler::grant_capability(frame[0], frame[1], frame[2] as u32) {
                0
            } else {
                SYSCALL_ERROR
            }
        }
        SYS_MAP_PHYS => sys_map_phys(frame[0], frame[1]),
        SYS_MAP_PHYS_NC => scheduler::map_phys_nc_to_current(frame[0] as usize, frame[1] as usize)
            .map(|address| address as u64)
            .unwrap_or(SYSCALL_ERROR),
        SYS_BIND_IRQ => {
            if frame[0] <= u64::from(u32::MAX) && scheduler::bind_irq(frame[0] as u32) {
                0
            } else {
                SYSCALL_ERROR
            }
        }
        SYS_WAIT_IRQ => {
            if scheduler::wait_irq() {
                0
            } else {
                SYSCALL_ERROR
            }
        }
        SYS_STOP_CONSOLE => {
            if !scheduler::current_task_has_rights(capability::CAP_CONSOLE_GRANT) {
                SYSCALL_ERROR
            } else {
                if scheduler::stop_console_owner() {
                    scheduler::schedule_released();
                }
                0
            }
        }
        SYS_ALLOC_DMA => match scheduler::alloc_dma_for_current(frame[0] as usize) {
            Some((virtual_address, physical_address, _generation)) => {
                frame[1] = physical_address as u64;
                virtual_address as u64
            }
            None => SYSCALL_ERROR,
        },
        SYS_PCI_READ => sys_pci_read(frame[0]),
        SYS_PCI_WRITE => sys_pci_write(frame[0], frame[1]),
        SYS_SPAWN_PATH => sys_spawn_path(frame[0]),
        #[cfg(feature = "linux-abi")]
        #[cfg(feature = "linux-abi")]
        SYS_SPAWN_LINUX_PATH => sys_spawn_linux_path(frame[0]),
        #[cfg(feature = "linux-abi")]
        SYS_SPAWN_LINUX_ARGS => sys_spawn_linux_args(frame[0], frame[1], frame[2]),
        #[cfg(not(feature = "linux-abi"))]
        SYS_SPAWN_LINUX_PATH | SYS_SPAWN_LINUX_ARGS => SYSCALL_ERROR,
        SYS_POWER_OFF => sys_power_off(),
        SYS_POWER_RESET => sys_power_reset(),
        SYS_MMAP => scheduler::mmap_anonymous(frame[1] as usize, frame[2])
            .map(|address| address as u64)
            .unwrap_or(SYSCALL_ERROR),
        SYS_MUNMAP => {
            if scheduler::munmap(frame[0] as usize, frame[1] as usize) {
                0
            } else {
                SYSCALL_ERROR
            }
        }
        SYS_MOUNT => sys_fs_mount(frame[0], frame[1], frame[2], frame[3]),
        SYS_UMOUNT => sys_fs_umount(frame[0], frame[1]),
        SYS_GETPPID => scheduler::current_task_ppid().unwrap_or(0),
        SYS_WAITPID => sys_waitpid(frame[0], frame[1]),
        SYS_SPAWN_ARGSV => sys_spawn_with_argsv(frame[0], frame[1], frame[2], frame[3]),
        _ => SYSCALL_ERROR,
    }
}

/// True once the caller has opted into capability mode. Every path-based
/// operation uses this as its first gate; descriptor operations are checked
/// by the VFS against the descriptor's own rights instead.
fn path_calls_denied() -> bool {
    scheduler::current_task_capability_mode()
}

fn sys_cap_rights_limit(fd: u64, mask: u32) -> u64 {
    if vfs::limit_fd_rights(scheduler::current_task_id(), fd, mask).is_ok() {
        0
    } else {
        SYSCALL_ERROR
    }
}

fn sys_cap_rights_get(fd: u64) -> u64 {
    vfs::fd_rights(scheduler::current_task_id(), fd)
        .map(u64::from)
        .unwrap_or(SYSCALL_ERROR)
}

fn sys_map_phys(phys_addr: u64, size: u64) -> u64 {
    scheduler::map_phys_to_current(phys_addr as usize, size as usize)
        .map(|address| address as u64)
        .unwrap_or(SYSCALL_ERROR)
}

fn sys_pci_read(offset: u64) -> u64 {
    if !scheduler::current_task_has_rights(capability::CAP_PCI) {
        return SYSCALL_ERROR;
    }
    // Fail closed when this profile never mapped the ECAM window (the
    // identity VM profile maps only the low 1 GiB MMIO window). Dereferencing
    // an unmapped ECAM address would take a kernel data abort.
    if !crate::mmu::device_window_mapped(crate::mmu::PCI_ECAM_BASE, crate::mmu::PCI_ECAM_SIZE) {
        return SYSCALL_ERROR;
    }
    let Some(address) = pci_config_address(offset) else {
        return SYSCALL_ERROR;
    };
    u64::from(unsafe { core::ptr::read_volatile(address as *const u32) })
}

fn sys_pci_write(offset: u64, value: u64) -> u64 {
    if !scheduler::current_task_has_rights(capability::CAP_PCI) {
        return SYSCALL_ERROR;
    }
    let Some(address) = pci_config_address(offset) else {
        return SYSCALL_ERROR;
    };
    unsafe { core::ptr::write_volatile(address as *mut u32, value as u32) };
    0
}

fn pci_config_address(offset: u64) -> Option<usize> {
    if offset % 4 != 0 || offset >= mmu::PCI_ECAM_SIZE as u64 {
        return None;
    }
    Some(memory::phys_to_virt(mmu::PCI_ECAM_BASE + offset as usize))
}

fn sys_spawn_with_args(program: u64, argument: u64, ptr: u64, len: u64) -> u64 {
    if len > ARGUMENT_LIMIT as u64 {
        return SYSCALL_ERROR;
    }
    let mut arguments = vec![0_u8; len as usize];
    if user_memory::copy_from_user(ptr, &mut arguments).is_err() {
        return SYSCALL_ERROR;
    }
    scheduler::spawn_user_with_args_and_cap(program, argument, arguments).unwrap_or(SYSCALL_ERROR)
}

/// `SYS_SPAWN_ARGS_CONSOLE(program, argument, ptr, len)`.
///
/// Identical argument handling to [`sys_spawn_with_args`], plus the console
/// handoff performed inside the spawn (see
/// `scheduler::spawn_user_with_args_console_and_cap`). The caller must hold
/// `CAP_CONSOLE_GRANT`: it is lending the console it owns, not taking someone
/// else's.
fn sys_spawn_with_args_console(program: u64, argument: u64, ptr: u64, len: u64) -> u64 {
    if !scheduler::current_task_can_lend_console() {
        return SYSCALL_ERROR;
    }
    if len > ARGUMENT_LIMIT as u64 {
        return SYSCALL_ERROR;
    }
    let mut arguments = vec![0_u8; len as usize];
    if user_memory::copy_from_user(ptr, &mut arguments).is_err() {
        return SYSCALL_ERROR;
    }
    scheduler::spawn_user_with_args_console_and_cap(program, argument, arguments)
        .unwrap_or(SYSCALL_ERROR)
}

/// `SYS_WAITPID(pid, status_ptr)`: waits for an authorized child (direct child
/// or `CAP_WAIT` holder) and consumes its zombie record. `status_ptr == 0`
/// skips the copyout. A consumed/absent/foreign target returns
/// `SYSCALL_ECHILD`; a bad status pointer returns `SYSCALL_ERROR`.
///
/// Transaction order is peek -> validate destination -> consume -> write.
///
/// The blocking wait releases the kernel lock, but the moment it returns a
/// zombie is only peeked. The destination is then checked for EL0 write access
/// without touching it, so a waiter that loses the race (another task consumes
/// the zombie first) returns ECHILD with an unmodified user buffer. Consume
/// still revalidates pid/state/status before removing the record.
///
/// The check and the final `copy_to_user` run in the same BKL-protected,
/// non-blocking critical section: no `schedule`/BKL release/allocation happens
/// in between, and only the current task can change its own TTBR0 mappings, so
/// the validated pointer stays writable for the write. `copy_to_user` repeats
/// the validation, which is why the post-consume write cannot fault in this
/// memory model.
fn sys_waitpid(pid: u64, status_ptr: u64) -> u64 {
    let Some(status) = scheduler::wait_status_for_pid(pid) else {
        return SYSCALL_ECHILD;
    };
    if status_ptr != 0 && !mmu::valid_user_slice_mut(status_ptr, core::mem::size_of::<u64>() as u64)
    {
        // Nothing was written and the zombie is untouched: a retry with a
        // valid destination reports the same status exactly once.
        return SYSCALL_ERROR;
    }
    if !scheduler::consume_zombie(pid, status) {
        // Lost the race: another waiter consumed the zombie between the peek
        // and here. The user buffer is still untouched because the copyout
        // happens only after a successful consume.
        return SYSCALL_ECHILD;
    }
    if status_ptr != 0 {
        let bytes = status.code.to_le_bytes();
        if user_memory::copy_to_user(&bytes[..], status_ptr).is_err() {
            // Unreachable: the same pointer was validated above and no mapping
            // change can occur while the BKL is held. Kept as a defensive
            // error path rather than an unchecked store.
            return SYSCALL_ERROR;
        }
    }
    0
}

/// `SYS_SPAWN_ARGSV(program, argument, block_ptr, block_len)`: validates the
/// versioned argv/envp block and spawns an embedded program with it. The old
/// `SYS_SPAWN_ARGS`/`SYS_ARGS` flat-blob path is untouched.
fn sys_spawn_with_argsv(program: u64, argument: u64, block_ptr: u64, block_len: u64) -> u64 {
    if block_len == 0 || block_len > SPAWN_ARGS_LIMIT as u64 {
        return SYSCALL_ERROR;
    }
    let mut block = vec![0_u8; block_len as usize];
    if user_memory::copy_from_user(block_ptr, &mut block).is_err() {
        return SYSCALL_ERROR;
    }
    let Some(args) = silver_microkernel::parse_spawn_args(&block) else {
        return SYSCALL_ERROR;
    };
    scheduler::spawn_user_with_argv_envp_and_cap(program, argument, args.argv, args.envp)
        .unwrap_or(SYSCALL_ERROR)
}

/// Loads the file at `path` from the VFS and spawns it as a dynamically loaded
/// ELF task. Returns the capability handle to the new task, or `SYSCALL_ERROR`.
///
/// The kernel reads the file itself (rather than the shell shipping the bytes):
/// the ELF is far larger than the 4 KiB single-copy limit, and the loader
/// already validates every byte against the 2 MiB image window.
/// Bundle manifest: `write=<absolute prefix>` (one directive per line, `#`
/// starts a comment). It grants a dynamic ELF a path-scoped write window when
/// it has no global `CAP_FS_WRITE`.
fn bundle_write_scope(cwd: &str, elf_path: &str) -> silver_microkernel::bundle::BundlePolicy {
    const MANIFEST_MAX: usize = 512;
    let none = silver_microkernel::bundle::BundlePolicy::default();
    if elf_path.len() + ".manifest".len() > vfs::MAX_PATH_LEN {
        return none;
    }
    // `notes.elf` is described by `notes.manifest`; anything else gets
    // `.manifest` appended verbatim.
    let manifest = match elf_path.strip_suffix(".elf") {
        Some(stem) => format!("{stem}.manifest"),
        None => format!("{elf_path}.manifest"),
    };
    match vfs::file_len(cwd, &manifest) {
        Ok(length) if length != 0 && length <= MANIFEST_MAX => {}
        _ => return none,
    }
    let Ok(bytes) = vfs::read_file(cwd, &manifest) else {
        return none;
    };
    let Ok(text) = core::str::from_utf8(&bytes) else {
        return none;
    };
    silver_microkernel::bundle::parse_manifest(text)
}

fn sys_spawn_path(path_ptr: u64) -> u64 {
    if path_calls_denied() {
        return SYSCALL_ERROR;
    }
    let cwd = scheduler::current_task_cwd();
    with_path(path_ptr, |path| {
        // Length first: `read_file` would otherwise allocate the whole blob
        // before the limit below could reject it.
        match vfs::file_len(&cwd, path) {
            Ok(length) if length <= EXEC_FILE_LIMIT => {}
            _ => return SYSCALL_ERROR,
        }
        let Ok(bytes) = vfs::read_file(&cwd, path) else {
            return SYSCALL_ERROR;
        };
        if bytes.len() > EXEC_FILE_LIMIT {
            return SYSCALL_ERROR;
        }
        let image = match elf::load_elf(&bytes) {
            Ok(image) => image,
            Err(_) => return SYSCALL_ERROR,
        };
        let policy = bundle_write_scope(&cwd, path);
        // Integrity first, then authenticity. A keyed build requires both;
        // an unkeyed build accepts integrity-only bundles but refuses any
        // manifest that claims a signature it cannot check.
        if silver_microkernel::bundle::verify(
            &bytes,
            &policy,
            silver_microkernel::bundle_sig::trusted_key(),
        )
        .is_err()
        {
            return SYSCALL_ERROR;
        }
        scheduler::spawn_elf_with_policy(image, 0, policy.write_prefix, policy.quota)
            .unwrap_or(SYSCALL_ERROR)
    })
}

/// Loads and runs a foreign (Linux ABI) ELF from the filesystem.
#[cfg(feature = "linux-abi")]
fn sys_spawn_linux_path(path_ptr: u64) -> u64 {
    spawn_linux_argv(path_ptr, &[])
}

#[cfg(feature = "linux-abi")]
fn sys_spawn_linux_args(path_ptr: u64, args_ptr: u64, args_len: u64) -> u64 {
    if args_len as usize > 1024 {
        return SYSCALL_ERROR;
    }
    let mut packed = vec![0_u8; args_len as usize];
    if args_len != 0 && crate::user_memory::copy_from_user(args_ptr, &mut packed).is_err() {
        return SYSCALL_ERROR;
    }
    let mut extra: Vec<Vec<u8>> = Vec::new();
    for word in packed.split(|byte| *byte == 0) {
        if word.is_empty() {
            continue;
        }
        extra.push(word.to_vec());
    }
    spawn_linux_argv(path_ptr, &extra)
}

#[cfg(feature = "linux-abi")]
fn spawn_linux_argv(path_ptr: u64, extra: &[Vec<u8>]) -> u64 {
    if path_calls_denied() {
        return SYSCALL_ERROR;
    }
    let cwd = scheduler::current_task_cwd();
    with_path(path_ptr, |path| {
        let length = match vfs::file_len(&cwd, path) {
            Ok(length) if length <= LINUX_EXEC_LIMIT => length,
            _ => return SYSCALL_ERROR,
        };
        // The same bundle policy applies. A plain ELF has no digest, so its
        // bytes never need to be materialised; only a manifest that actually
        // claims a digest makes us read the file for verification.
        let policy = bundle_write_scope(&cwd, path);
        let verdict = if policy.hash.is_some() || policy.signature.is_some() {
            if length > vfs::MAX_FILE_BYTES {
                return SYSCALL_ERROR;
            }
            let Ok(bytes) = vfs::read_file_limit(&cwd, path, vfs::MAX_FILE_BYTES) else {
                return SYSCALL_ERROR;
            };
            silver_microkernel::bundle::verify(
                &bytes,
                &policy,
                silver_microkernel::bundle_sig::trusted_key(),
            )
        } else {
            silver_microkernel::bundle::verify(
                &[],
                &policy,
                silver_microkernel::bundle_sig::trusted_key(),
            )
        };
        if verdict.is_err() {
            return SYSCALL_ERROR;
        }
        let image = match crate::linux_elf::load_linux_program_path(&cwd, path, LINUX_EXEC_LIMIT) {
            Ok(image) => image,
            Err(error) => {
                crate::console::write_str("LINUX: cannot load ");
                crate::console::write_str(path);
                crate::console::write_str(": ");
                crate::console::write_str(crate::linux_elf::error_name(error));
                crate::console::write_str("\r\n");
                return SYSCALL_ERROR;
            }
        };
        let mut argv = vec![path.as_bytes().to_vec()];
        argv.extend(extra.iter().cloned());
        let mut envp = vec![
            b"PATH=/bin:/sbin:/usr/bin:/usr/sbin".to_vec(),
            b"HOME=/".to_vec(),
            b"TERM=vt100".to_vec(),
            // Writable scratch tree for runtime sockets and lock files.
            b"TMPDIR=/tmp".to_vec(),
            // Writable scratch tree for runtime sockets and lock files.
            // The Wayland/Phosh stack and the ABI tests bind their sockets
            // under /tmp; an init system that wants /run exports it itself.
            b"XDG_RUNTIME_DIR=/tmp".to_vec(),
            b"WAYLAND_DISPLAY=wayland-test".to_vec(),
            b"XDG_DATA_DIRS=/sfs/share".to_vec(),
            b"XDG_CONFIG_HOME=/tmp/.config".to_vec(),
            b"XDG_CACHE_HOME=/tmp/.cache".to_vec(),
            // The SFS root is mounted at /sfs, so that is where shared
            // libraries live. A real distro would use /lib and /usr/lib.
            b"LD_LIBRARY_PATH=/sfs:/system/lib64:/apex/com.android.runtime/lib64/bionic:/apex/com.android.art/lib64:/apex/com.android.i18n/lib64:/apex/com.android.os.statsd/lib64:/apex/com.android.conscrypt/lib64:/apex/com.android.tethering/lib64:/apex/com.android.permission/lib64:/apex/com.android.media/lib64:/apex/com.android.wifi/lib64:/apex/com.android.uwb/lib64:/apex/com.android.scheduling/lib64:/apex/com.android.profiling/lib64:/apex/com.android.adbd/lib64:/apex/com.android.tzdata/lib64:/apex/com.android.mediaprovider/lib64://system/lib64/d1:/system/lib64/d2:/system/lib64/d3:/system/lib64/d4:/system/lib64/d5:/system/lib64/d6:/system/lib64/d7:/system/lib64/d8:/system/lib64/d9:/system/lib64/d10:/system/lib64/d11:/system/lib64/d12:/system/lib64/d13:/system/lib64/d14:/system/lib64/d15:/apex/com.android.art/lib64".to_vec(),
            // Android's property area is created by init, which this image
            // does not run yet. The bring-up image carries tiny shims for the
            // property area, logging and exit status. Preload only the ones
            // that exist: a missing soname makes the linker abort before the
            // main executable runs, and a complete GSI root has none of them.
            b"".to_vec(),
            // The paths Android code reads from the environment. init sets
            // these on a real device; without ANDROID_DATA the runtime exits
            // before it parses its own arguments.
            b"ANDROID_ROOT=/system".to_vec(),
            b"ANDROID_DATA=/data".to_vec(),
            b"ANDROID_ART_ROOT=/apex/com.android.art".to_vec(),
            b"ANDROID_I18N_ROOT=/apex/com.android.i18n".to_vec(),
            b"ANDROID_TZDATA_ROOT=/apex/com.android.tzdata".to_vec(),
            // The class path init exports for zygote; libart maps these jars
            // from the boot image at VM creation.
            b"BOOTCLASSPATH=/apex/com.android.art/javalib/core-oj.jar:/apex/com.android.art/javalib/core-libart.jar:/apex/com.android.art/javalib/okhttp.jar:/apex/com.android.art/javalib/bouncycastle.jar:/apex/com.android.art/javalib/apache-xml.jar:/apex/com.android.conscrypt/javalib/conscrypt.jar:/apex/com.android.i18n/javalib/core-icu4j.jar:/system/framework/framework.jar:/system/framework/framework-graphics.jar:/system/framework/framework-location.jar:/system/framework/framework-ondeviceintelligence-platform.jar:/system/framework/ext.jar:/system/framework/telephony-common.jar:/system/framework/voip-common.jar:/system/framework/ims-common.jar:/apex/com.android.adservices/javalib/framework-adservices.jar:/apex/com.android.adservices/javalib/framework-sdksandbox.jar:/apex/com.android.appsearch/javalib/framework-appsearch.jar:/apex/com.android.bt/javalib/framework-bluetooth.jar:/apex/com.android.configinfrastructure/javalib/framework-configinfrastructure.jar:/apex/com.android.crashrecovery/javalib/framework-crashrecovery.jar:/apex/com.android.ipsec/javalib/android.net.ipsec.ike.jar:/apex/com.android.media/javalib/updatable-media.jar:/apex/com.android.mediaprovider/javalib/framework-mediaprovider.jar:/apex/com.android.mediaprovider/javalib/framework-pdf-v.jar:/apex/com.android.mediaprovider/javalib/framework-pdf.jar:/apex/com.android.mediaprovider/javalib/framework-photopicker.jar:/apex/com.android.nfcservices/javalib/framework-nfc.jar:/apex/com.android.ondevicepersonalization/javalib/framework-ondevicepersonalization.jar:/apex/com.android.permission/javalib/framework-permission-s.jar:/apex/com.android.permission/javalib/framework-permission.jar:/apex/com.android.profiling/javalib/framework-profiling.jar:/apex/com.android.scheduling/javalib/framework-scheduling.jar:/apex/com.android.telephonycore/javalib/framework-telephony.jar:/apex/com.android.tethering/javalib/framework-connectivity-b.jar:/apex/com.android.tethering/javalib/framework-connectivity-t.jar:/apex/com.android.tethering/javalib/framework-connectivity.jar:/apex/com.android.tethering/javalib/framework-tethering.jar:/apex/com.android.uwb/javalib/framework-ranging.jar:/apex/com.android.uwb/javalib/framework-uwb.jar:/apex/com.android.wifi/javalib/framework-wifi.jar:/apex/com.android.os.statsd/javalib/framework-statsd.jar:/apex/com.android.devicelock/javalib/framework-devicelock.jar:/apex/com.android.healthfitness/javalib/framework-healthfitness.jar:/apex/com.android.sdkext/javalib/framework-sdkextensions.jar:/apex/com.android.virt/javalib/framework-virtualization.jar".to_vec(),
            b"DEX2OATBOOTCLASSPATH=/apex/com.android.art/javalib/core-oj.jar:/apex/com.android.art/javalib/core-libart.jar:/apex/com.android.art/javalib/okhttp.jar:/apex/com.android.art/javalib/bouncycastle.jar:/apex/com.android.art/javalib/apache-xml.jar:/apex/com.android.conscrypt/javalib/conscrypt.jar:/apex/com.android.i18n/javalib/core-icu4j.jar:/system/framework/framework.jar:/system/framework/framework-graphics.jar:/system/framework/framework-location.jar:/system/framework/framework-ondeviceintelligence-platform.jar:/system/framework/ext.jar:/system/framework/telephony-common.jar:/system/framework/voip-common.jar:/system/framework/ims-common.jar:/apex/com.android.adservices/javalib/framework-adservices.jar:/apex/com.android.adservices/javalib/framework-sdksandbox.jar:/apex/com.android.appsearch/javalib/framework-appsearch.jar:/apex/com.android.bt/javalib/framework-bluetooth.jar:/apex/com.android.configinfrastructure/javalib/framework-configinfrastructure.jar:/apex/com.android.crashrecovery/javalib/framework-crashrecovery.jar:/apex/com.android.ipsec/javalib/android.net.ipsec.ike.jar:/apex/com.android.media/javalib/updatable-media.jar:/apex/com.android.mediaprovider/javalib/framework-mediaprovider.jar:/apex/com.android.mediaprovider/javalib/framework-pdf-v.jar:/apex/com.android.mediaprovider/javalib/framework-pdf.jar:/apex/com.android.mediaprovider/javalib/framework-photopicker.jar:/apex/com.android.nfcservices/javalib/framework-nfc.jar:/apex/com.android.ondevicepersonalization/javalib/framework-ondevicepersonalization.jar:/apex/com.android.permission/javalib/framework-permission-s.jar:/apex/com.android.permission/javalib/framework-permission.jar:/apex/com.android.profiling/javalib/framework-profiling.jar:/apex/com.android.scheduling/javalib/framework-scheduling.jar:/apex/com.android.telephonycore/javalib/framework-telephony.jar:/apex/com.android.tethering/javalib/framework-connectivity-b.jar:/apex/com.android.tethering/javalib/framework-connectivity-t.jar:/apex/com.android.tethering/javalib/framework-connectivity.jar:/apex/com.android.tethering/javalib/framework-tethering.jar:/apex/com.android.uwb/javalib/framework-ranging.jar:/apex/com.android.uwb/javalib/framework-uwb.jar:/apex/com.android.wifi/javalib/framework-wifi.jar:/apex/com.android.os.statsd/javalib/framework-statsd.jar:/apex/com.android.devicelock/javalib/framework-devicelock.jar:/apex/com.android.healthfitness/javalib/framework-healthfitness.jar:/apex/com.android.sdkext/javalib/framework-sdkextensions.jar:/apex/com.android.virt/javalib/framework-virtualization.jar".to_vec(),
            // gdk-pixbuf on Arch is built against glycin; its loaders live
            // under the SFS root, and bubblewrap is unavailable here.
            b"GLYCIN_DATA_DIR=/sfs/share".to_vec(),
            // glycin only honours this exact value; "1" leaves the bwrap
            // sandbox enabled and the loader is then spawned through a
            // namespace tool this kernel does not provide.
            b"GLYCIN_DISABLE_SANDBOX=i-know-the-risks".to_vec(),
            // async-global-executor's default pool is sized from
            // `available_parallelism` (2 here). glycin needs a few more
            // workers: zbus's `executor.tick()` loop and its socket reader
            // otherwise starve each other and the Init reply is never read.
            b"ASYNC_GLOBAL_EXECUTOR_THREADS=4".to_vec(),
        ];
        let mut preload = alloc::string::String::new();
        for shim in [
            "libsilverexit.so",
            "libsilverlog.so",
            "libsilverprop.so",
            "libsilverselinux.so",
            "libsilverboot.so",
        ] {
            let path = format!("/system/lib64/{shim}");
            if crate::vfs::file_len("/", &path).is_ok() {
                if !preload.is_empty() {
                    preload.push(':');
                }
                preload.push_str(&path);
            }
        }
        if !preload.is_empty() {
            envp.push(format!("LD_PRELOAD={preload}").into_bytes());
        }
        scheduler::spawn_linux_elf_with_args(image, policy.write_prefix, policy.quota, argv, envp)
            .unwrap_or(SYSCALL_ERROR)
    })
}

/// Powers the machine down through PSCI `SYSTEM_OFF`. The conduit is selected
/// by the platform in [`crate::power`]: QEMU `virt` needs `virtualization=on`
/// for the HVC conduit, Qualcomm uses the secure monitor. A missing conduit
/// traps and the exception vector reports a panic instead of pretending the
/// machine is off.
fn sys_power_off() -> u64 {
    if !scheduler::current_task_has_rights(capability::CAP_POWER) {
        return SYSCALL_ERROR;
    }
    console::write_str("POWER OFF: PSCI SYSTEM_OFF\r\n");
    crate::power::system_off()
}

/// Copies the process-lifecycle event counters. Same shape as `PowerInfo`: a
/// plain struct copy, no policy in the kernel.
fn sys_pm_stats(stats_ptr: u64) -> u64 {
    let (freeze_events, thaw_events, kill_events) = scheduler::pm_stats();
    let stats = PmStats {
        freeze_events,
        thaw_events,
        kill_events,
    };
    let bytes = unsafe {
        core::slice::from_raw_parts(
            (&stats as *const PmStats).cast::<u8>(),
            core::mem::size_of::<PmStats>(),
        )
    };
    if user_memory::copy_to_user(bytes, stats_ptr).is_err() {
        SYSCALL_ERROR
    } else {
        0
    }
}

/// Copies the kernel's power snapshot to EL0. Read-only and harmless, so any
/// task may ask (`dragon` and the shell both do).
fn sys_power_info(info_ptr: u64) -> u64 {
    let info = crate::pm::info(crate::frame_allocator::pressure_level() as u32);
    let bytes = unsafe {
        core::slice::from_raw_parts(
            (&info as *const crate::pm::PowerInfo).cast::<u8>(),
            core::mem::size_of::<crate::pm::PowerInfo>(),
        )
    };
    if user_memory::copy_to_user(bytes, info_ptr).is_err() {
        SYSCALL_ERROR
    } else {
        0
    }
}

/// Stores a charger/battery measurement. Only a task holding the global
/// `CAP_POWER` right may report; the kernel validates ranges and never touches
/// the hardware itself.
fn sys_power_report(report_ptr: u64) -> u64 {
    if !scheduler::current_task_has_rights(capability::CAP_POWER) {
        return SYSCALL_ERROR;
    }
    let mut report = crate::pm::PowerReport::default();
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(
            (&mut report as *mut crate::pm::PowerReport).cast::<u8>(),
            core::mem::size_of::<crate::pm::PowerReport>(),
        )
    };
    if user_memory::copy_from_user(report_ptr, bytes).is_err() {
        return SYSCALL_ERROR;
    }
    crate::pm::store_report(report);
    0
}

/// Records the requested charge rate; returns the effective clamped mode.
fn sys_power_charge(mode: u64) -> u64 {
    if !scheduler::current_task_has_rights(capability::CAP_POWER) {
        return SYSCALL_ERROR;
    }
    u64::from(crate::pm::set_charge_mode(mode as u32))
}

/// Power-state transitions. Shallow standby is implemented (park peers, WFI);
/// deep `SYSTEM_SUSPEND` stays closed until the kernel has a resume vector, so
/// a policy daemon cannot ask firmware to resume at address zero.
fn sys_power_suspend(mode: u64) -> u64 {
    if !scheduler::current_task_has_rights(capability::CAP_POWER) {
        return SYSCALL_ERROR;
    }
    match mode {
        0 => crate::pm::standby_shallow(),
        _ => SYSCALL_ERROR,
    }
}

/// Resets the machine through PSCI `SYSTEM_RESET`; same capability and conduit
/// rules as [`sys_power_off`].
fn sys_power_reset() -> u64 {
    if !scheduler::current_task_has_rights(capability::CAP_POWER) {
        return SYSCALL_ERROR;
    }
    console::write_str("POWER OFF: PSCI SYSTEM_RESET\r\n");
    crate::power::system_reset()
}

fn sys_arguments(buffer_ptr: u64, capacity: u64) -> u64 {
    let arguments = scheduler::current_task_arguments();
    if arguments.len() > capacity as usize {
        return SYSCALL_ERROR;
    }
    if arguments.is_empty() {
        return 0;
    }
    if user_memory::copy_to_user(&arguments, buffer_ptr).is_err() {
        return SYSCALL_ERROR;
    }
    arguments.len() as u64
}

fn sys_fs_open(path_ptr: u64, flags: u64) -> u64 {
    if path_calls_denied() {
        return SYSCALL_ERROR;
    }
    let cwd = scheduler::current_task_cwd();
    with_path(path_ptr, |path| {
        // Opening for write is the consent point for later `SYS_FS_WRITE` on
        // this descriptor, so the scope check happens here once.
        if flags & (vfs::OPEN_WRITE | vfs::OPEN_APPEND) != 0 && !write_path_allowed(&cwd, path) {
            return SYSCALL_ERROR;
        }
        vfs::open(scheduler::current_task_id(), &cwd, path, flags).unwrap_or(SYSCALL_ERROR)
    })
}

/// Authorizes a write-side path after resolving it against the task cwd. The
/// manifest prefix must be compared with the same absolute path the backend
/// will operate on; a raw `..` component must never walk out of the scope.
fn write_path_allowed(cwd: &str, path: &str) -> bool {
    match vfs::resolve(cwd, path) {
        Ok(resolved) => scheduler::fs_write_allowed(&resolved),
        Err(_) => false,
    }
}

fn sys_fs_create(path_ptr: u64) -> u64 {
    if path_calls_denied() {
        return SYSCALL_ERROR;
    }
    let cwd = scheduler::current_task_cwd();
    with_path(path_ptr, |path| {
        if !write_path_allowed(&cwd, path) {
            return SYSCALL_ERROR;
        }
        // A create over an existing file truncates it: no new inode and no
        // growth. Only a genuinely new name needs the conservative allowance.
        let existing = vfs::file_len(&cwd, path).is_ok();
        let (blocks, inodes) = if existing { (0, 0) } else { (1, 1) };
        if !scheduler::fs_quota_allows(blocks, inodes) {
            return SYSCALL_ERROR;
        }
        if vfs::create(&cwd, path).is_ok() {
            0
        } else {
            SYSCALL_ERROR
        }
    })
}

fn sys_fs_mkdir(path_ptr: u64) -> u64 {
    if path_calls_denied() {
        return SYSCALL_ERROR;
    }
    let cwd = scheduler::current_task_cwd();
    with_path(path_ptr, |path| {
        if !write_path_allowed(&cwd, path) {
            return SYSCALL_ERROR;
        }
        // New directory inode, its first data block and possible parent growth.
        if !scheduler::fs_quota_allows(2, 1) {
            return SYSCALL_ERROR;
        }
        if vfs::mkdir(&cwd, path).is_ok() {
            0
        } else {
            SYSCALL_ERROR
        }
    })
}

fn sys_fs_unlink(path_ptr: u64) -> u64 {
    if path_calls_denied() {
        return SYSCALL_ERROR;
    }
    let cwd = scheduler::current_task_cwd();
    with_path(path_ptr, |path| {
        if !write_path_allowed(&cwd, path) {
            return SYSCALL_ERROR;
        }
        if vfs::unlink(&cwd, path).is_ok() {
            0
        } else {
            SYSCALL_ERROR
        }
    })
}

fn sys_fs_rmdir(path_ptr: u64) -> u64 {
    if path_calls_denied() {
        return SYSCALL_ERROR;
    }
    let cwd = scheduler::current_task_cwd();
    with_path(path_ptr, |path| {
        if !write_path_allowed(&cwd, path) {
            return SYSCALL_ERROR;
        }
        if vfs::rmdir(&cwd, path, scheduler::cwd_in_use).is_ok() {
            0
        } else {
            SYSCALL_ERROR
        }
    })
}

fn sys_fs_rename(source_ptr: u64, destination_ptr: u64) -> u64 {
    if path_calls_denied() {
        return SYSCALL_ERROR;
    }
    let cwd = scheduler::current_task_cwd();
    with_path(source_ptr, |source| {
        with_path(destination_ptr, |destination| {
            if !write_path_allowed(&cwd, source) || !write_path_allowed(&cwd, destination) {
                return SYSCALL_ERROR;
            }
            if vfs::rename(&cwd, source, destination, scheduler::cwd_in_use).is_ok() {
                0
            } else {
                SYSCALL_ERROR
            }
        })
    })
}

fn sys_fs_usage(path_ptr: u64, out_ptr: u64) -> u64 {
    if path_calls_denied() {
        return SYSCALL_ERROR;
    }
    let cwd = scheduler::current_task_cwd();
    with_path(path_ptr, |path| {
        let Some(usage) = vfs::usage(&cwd, path) else {
            return SYSCALL_ERROR;
        };
        let info = FsUsageInfo {
            inodes: u64::from(usage.inodes),
            data_blocks: u64::from(usage.data_blocks),
            metadata_blocks: u64::from(usage.metadata_blocks),
            blocks: u64::from(usage.blocks()),
        };
        let bytes = unsafe {
            core::slice::from_raw_parts(
                (&info as *const FsUsageInfo).cast::<u8>(),
                core::mem::size_of::<FsUsageInfo>(),
            )
        };
        if user_memory::copy_to_user(bytes, out_ptr).is_err() {
            SYSCALL_ERROR
        } else {
            0
        }
    })
}

fn sys_fs_replace(source_ptr: u64, destination_ptr: u64) -> u64 {
    if path_calls_denied() {
        return SYSCALL_ERROR;
    }
    let cwd = scheduler::current_task_cwd();
    with_path(source_ptr, |source| {
        with_path(destination_ptr, |destination| {
            if !write_path_allowed(&cwd, source) || !write_path_allowed(&cwd, destination) {
                return SYSCALL_ERROR;
            }
            if vfs::replace(&cwd, source, destination).is_ok() {
                0
            } else {
                SYSCALL_ERROR
            }
        })
    })
}

/// `SYS_MOUNT(source, target, fstype, flags)`: mounts an in-kernel `ramfs`
/// backend at `target`. The point must already be a directory and must not
/// already carry a mount. The ABI is additive; old call numbers are untouched.
fn sys_fs_mount(source_ptr: u64, target_ptr: u64, fstype_ptr: u64, flags: u64) -> u64 {
    if path_calls_denied() || !scheduler::current_task_has_rights(capability::CAP_MOUNT) {
        return SYSCALL_ERROR;
    }
    let cwd = scheduler::current_task_cwd();
    with_path(source_ptr, |source| {
        with_path(target_ptr, |target| {
            with_path(fstype_ptr, |fstype| {
                if vfs::mount(&cwd, target, fstype, source, flags, scheduler::cwd_in_use).is_ok() {
                    0
                } else {
                    SYSCALL_ERROR
                }
            })
        })
    })
}

/// `SYS_UMOUNT(target, flags)`: refuses while the mount has child mounts,
/// open files or a task cwd underneath it.
fn sys_fs_umount(target_ptr: u64, flags: u64) -> u64 {
    if path_calls_denied() || !scheduler::current_task_has_rights(capability::CAP_MOUNT) {
        return SYSCALL_ERROR;
    }
    if flags != 0 {
        return SYSCALL_ERROR;
    }
    let cwd = scheduler::current_task_cwd();
    with_path(target_ptr, |target| {
        if vfs::umount(&cwd, target, scheduler::cwd_in_use).is_ok() {
            0
        } else {
            SYSCALL_ERROR
        }
    })
}

fn sys_chdir(path_ptr: u64) -> u64 {
    if path_calls_denied() {
        return SYSCALL_ERROR;
    }
    let cwd = scheduler::current_task_cwd();
    with_path(path_ptr, |path| {
        let Ok(resolved) = vfs::resolve_directory(&cwd, path) else {
            return SYSCALL_ERROR;
        };
        if scheduler::set_current_task_cwd(resolved) {
            0
        } else {
            SYSCALL_ERROR
        }
    })
}

fn sys_getcwd(buffer_ptr: u64, capacity: u64) -> u64 {
    let cwd = scheduler::current_task_cwd();
    let bytes = cwd.as_bytes();
    if bytes.len() > capacity as usize {
        return SYSCALL_ERROR;
    }
    if user_memory::copy_to_user(bytes, buffer_ptr).is_err() {
        return SYSCALL_ERROR;
    }
    bytes.len() as u64
}

fn sys_fs_close(fd: u64) -> u64 {
    if vfs::close(scheduler::current_task_id(), fd).is_ok() {
        0
    } else {
        SYSCALL_ERROR
    }
}

fn sys_fs_read(fd: u64, buffer_ptr: u64, len: u64) -> u64 {
    if len > IO_LIMIT as u64 {
        return SYSCALL_ERROR;
    }
    if len == 0 {
        return 0;
    }
    // Copyout and offset commit are one VFS transaction: an EFAULT leaves the
    // descriptor exactly where it was, so the next read retries the same bytes.
    match vfs::read_with(scheduler::current_task_id(), fd, len as usize, |bytes| {
        if bytes.is_empty() {
            Ok(())
        } else {
            user_memory::copy_to_user(bytes, buffer_ptr).map_err(|_| ())
        }
    }) {
        Ok(count) => count as u64,
        Err(()) => SYSCALL_ERROR,
    }
}

fn sys_fs_write(fd: u64, buffer_ptr: u64, len: u64) -> u64 {
    if len > IO_LIMIT as u64 {
        return SYSCALL_ERROR;
    }
    if len == 0 {
        return 0;
    }
    let mut bytes = vec![0_u8; len as usize];
    if user_memory::copy_from_user(buffer_ptr, &mut bytes).is_err() {
        return SYSCALL_ERROR;
    }
    // Conservative growth check: every payload block plus at most two metadata
    // levels. Existing usage is re-read on each call, so the over-estimate is
    // per-operation and cannot accumulate across writes.
    let blocks = (bytes.len().div_ceil(FS_BLOCK_SIZE) + 2) as u32;
    if !scheduler::fs_quota_allows(blocks, 0) {
        return SYSCALL_ERROR;
    }
    vfs::write(scheduler::current_task_id(), fd, &bytes)
        .map(|count| count as u64)
        .unwrap_or(SYSCALL_ERROR)
}

fn sys_fs_read_dir(path_ptr: u64, buffer_ptr: u64, capacity: u64) -> u64 {
    if path_calls_denied() {
        return SYSCALL_ERROR;
    }
    let cwd = scheduler::current_task_cwd();
    with_path(path_ptr, |path| {
        let Ok(entries) = vfs::read_dir(&cwd, path) else {
            return SYSCALL_ERROR;
        };
        let count = entries.len().min(capacity as usize).min(64);
        if count == 0 {
            return 0;
        }
        let bytes = unsafe {
            core::slice::from_raw_parts(
                entries.as_ptr().cast::<u8>(),
                count * core::mem::size_of::<vfs::DirEntry>(),
            )
        };
        if user_memory::copy_to_user(bytes, buffer_ptr).is_err() {
            return SYSCALL_ERROR;
        }
        count as u64
    })
}

/// Copies a NUL-terminated string byte-by-byte so a valid string ending just
/// before a page boundary does not fail because the full buffer crosses it.
fn copy_cstring(pointer: u64, out: &mut [u8]) -> Option<usize> {
    for (index, slot) in out.iter_mut().enumerate() {
        let address = pointer.checked_add(index as u64)?;
        let mut byte = [0_u8; 1];
        user_memory::copy_from_user(address, &mut byte).ok()?;
        *slot = byte[0];
        if byte[0] == 0 {
            return Some(index);
        }
    }
    None
}

fn with_path(path_ptr: u64, call: impl FnOnce(&str) -> u64) -> u64 {
    let mut bytes = [0_u8; PATH_LIMIT + 1];
    let Some(end) = copy_cstring(path_ptr, &mut bytes) else {
        return SYSCALL_ERROR;
    };
    let Ok(path) = core::str::from_utf8(&bytes[..end]) else {
        return SYSCALL_ERROR;
    };
    call(path)
}

fn sys_task_list(buffer_ptr: u64, capacity: u64) -> u64 {
    let tasks = scheduler::task_infos();
    let count = tasks.len().min(capacity as usize).min(64);
    if count == 0 {
        return 0;
    }
    let bytes = unsafe {
        core::slice::from_raw_parts(
            tasks.as_ptr().cast::<u8>(),
            count * core::mem::size_of::<scheduler::TaskInfo>(),
        )
    };
    if user_memory::copy_to_user(bytes, buffer_ptr).is_err() {
        return SYSCALL_ERROR;
    }
    count as u64
}

fn sys_meminfo(info_ptr: u64) -> u64 {
    let total_bytes = memory::DRAM_SIZE as u64;
    let managed_total_bytes = (frame_allocator::total_pages() * memory::PAGE_SIZE) as u64;
    let managed_used_bytes = (frame_allocator::used_pages() * memory::PAGE_SIZE) as u64;
    let free_bytes = (frame_allocator::free_pages() * memory::PAGE_SIZE) as u64;
    let info = MemoryInfo {
        total_bytes,
        used_bytes: total_bytes - managed_total_bytes + managed_used_bytes,
        free_bytes,
    };
    let bytes = unsafe {
        core::slice::from_raw_parts(
            (&info as *const MemoryInfo).cast::<u8>(),
            core::mem::size_of::<MemoryInfo>(),
        )
    };
    if user_memory::copy_to_user(bytes, info_ptr).is_err() {
        return SYSCALL_ERROR;
    }
    0
}

fn sys_meminfo_v2(info_ptr: u64) -> u64 {
    let total_bytes = memory::DRAM_SIZE as u64;
    let managed_total_bytes = (frame_allocator::total_pages() * memory::PAGE_SIZE) as u64;
    let managed_used_bytes = (frame_allocator::used_pages() * memory::PAGE_SIZE) as u64;
    let task_id = scheduler::current_task_id();
    let (task_frames, heap_pages, mmap_bytes, dma_pages, capabilities) =
        scheduler::current_resource_counts().unwrap_or((0, 0, 0, 0, 0));
    let info = MemoryInfoV2 {
        version: 2,
        size: core::mem::size_of::<MemoryInfoV2>() as u64,
        total_bytes,
        used_bytes: total_bytes - managed_total_bytes + managed_used_bytes,
        free_bytes: (frame_allocator::free_pages() * memory::PAGE_SIZE) as u64,
        task_frames: task_frames as u64,
        heap_pages: heap_pages as u64,
        mmap_bytes: mmap_bytes as u64,
        dma_pages: dma_pages as u64,
        capabilities: capabilities as u64,
        open_files: vfs::open_count(task_id) as u64,
    };
    let bytes = unsafe {
        core::slice::from_raw_parts(
            (&info as *const MemoryInfoV2).cast::<u8>(),
            core::mem::size_of::<MemoryInfoV2>(),
        )
    };
    if user_memory::copy_to_user(bytes, info_ptr).is_err() {
        return SYSCALL_ERROR;
    }
    0
}

fn sys_random(buffer: u64, length: u64) -> u64 {
    let length = length.min(4096) as usize;
    if length == 0 {
        return 0;
    }
    let mut bytes = alloc::vec![0_u8; length];
    crate::entropy::fill(&mut bytes);
    if user_memory::copy_to_user(&bytes, buffer).is_err() {
        return SYSCALL_ERROR;
    }
    length as u64
}

fn sys_health(info_ptr: u64) -> u64 {
    let (live_tasks, zombies) = scheduler::task_counts();
    let total_pages = frame_allocator::total_pages();
    let free_pages = frame_allocator::free_pages();
    let (heap_used, heap_free, heap_total) = allocator::heap_stats();
    let info = HealthInfo {
        version: 2,
        size: core::mem::size_of::<HealthInfo>() as u64,
        total_pages: total_pages as u64,
        free_pages: free_pages as u64,
        live_tasks: live_tasks as u64,
        zombies: zombies as u64,
        open_files: vfs::open_total() as u64,
        dma_leaked_pages: scheduler::dma_leaked_pages() as u64,
        dma_quarantined_pages: scheduler::dma_quarantined_pages() as u64,
        kernel_heap_used: heap_used as u64,
        kernel_heap_free: heap_free as u64,
        kernel_heap_total: heap_total as u64,
        memory_pressure: mem_policy::pressure_level(free_pages, total_pages) as u64,
        uptime_ticks: timer::ticks(),
    };
    let bytes = unsafe {
        core::slice::from_raw_parts(
            (&info as *const HealthInfo).cast::<u8>(),
            core::mem::size_of::<HealthInfo>(),
        )
    };
    if user_memory::copy_to_user(bytes, info_ptr).is_err() {
        return SYSCALL_ERROR;
    }
    0
}

/// Copies the raw console ring (boot output plus structured entries) into the
/// caller's buffer. The ring is a rolling tail: a heavy userspace log can
/// evict early boot lines, exactly like `dmesg` on Linux.
fn sys_log_dump(ptr: u64, len: u64) -> u64 {
    if !scheduler::current_task_owns_console() {
        return SYSCALL_ERROR;
    }
    const LIMIT: usize = 32 * 1024;
    let length = (len as usize).min(LIMIT);
    if length == 0 || ptr == 0 {
        return 0;
    }
    let mut bytes = alloc::vec![0_u8; length];
    let count = crate::log::snapshot(&mut bytes);
    if count == 0 {
        return 0;
    }
    if user_memory::copy_to_user(&bytes[..count], ptr).is_err() {
        return SYSCALL_ERROR;
    }
    count as u64
}

/// Copies the live platform description (for example `QCOM SM6225 (khaje)`)
/// into the caller's buffer. Returns the byte count, or the syscall error when
/// the buffer is too small or not user-writable.
fn sys_platform_info(ptr: u64, capacity: u64) -> u64 {
    let text = crate::platform::description();
    let bytes = text.as_bytes();
    if bytes.len() > capacity as usize {
        return SYSCALL_ERROR;
    }
    if user_memory::copy_to_user(bytes, ptr).is_err() {
        return SYSCALL_ERROR;
    }
    bytes.len() as u64
}

fn sys_print(ptr: u64, len: u64) -> u64 {
    // Background output is deliberately discarded in the interactive MVP.
    // Kernel diagnostics use console directly and remain visible for all tasks.
    if !scheduler::current_task_owns_console() {
        return 0;
    }
    if len == 0 {
        return 0;
    }
    if len > 4096 {
        return SYSCALL_ERROR;
    }
    let mut bytes = vec![0_u8; len as usize];
    if user_memory::copy_from_user(ptr, &mut bytes).is_err() {
        return SYSCALL_ERROR;
    }
    write_console_bytes(&bytes);
    0
}

/// Writes `len` bytes from a user buffer to the console. Unlike `SYS_PRINT`
/// this has no 4 KiB cap; the buffer is copied in bounded chunks. Used by the
/// Linux ABI's `write(1|2, ...)`.
/// Console write without the single-owner check. The Linux layer uses it for
/// fd 1/2: a forked child inherits the terminal even though only one task
/// (the foreground `linuxrun`) holds console ownership in the Silver model.
#[cfg(feature = "linux-abi")]
pub(crate) fn write_user_output_shared(ptr: u64, len: u64) -> u64 {
    // A single write() must not be able to flood the serial line for
    // megabytes and bury the diagnostic log; the remainder is dropped.
    const MAX_SHARED_WRITE: u64 = 256 * 1024;
    let mut remaining = len.min(MAX_SHARED_WRITE) as usize;
    let mut address = ptr;
    while remaining != 0 {
        let chunk = remaining.min(4096);
        let mut bytes = vec![0_u8; chunk];
        if user_memory::copy_from_user(address, &mut bytes).is_err() {
            return SYSCALL_ERROR;
        }
        write_console_bytes(&bytes);
        remaining -= chunk;
        address = address.wrapping_add(chunk as u64);
    }
    0
}

/// `SYS_KLOG(ptr, len)`: writes user bytes straight to the kernel console.
///
/// This is the boot/diagnostic channel for supervised services whose output
/// must survive a foreground shell taking console ownership. It is deliberately
/// narrow: the caller must hold `CAP_CONSOLE_GRANT`, the same right that lets a
/// task lend the console, and each call is capped so no background task can
/// flood the serial line.
fn sys_klog(ptr: u64, len: u64) -> u64 {
    if !scheduler::current_task_has_rights(capability::CAP_CONSOLE_GRANT) {
        return SYSCALL_ERROR;
    }
    if len == 0 {
        return 0;
    }
    if len > 4096 {
        return SYSCALL_ERROR;
    }
    let mut bytes = vec![0_u8; len as usize];
    if user_memory::copy_from_user(ptr, &mut bytes).is_err() {
        return SYSCALL_ERROR;
    }
    crate::console::write_bytes(&bytes);
    0
}

/// Admin right for the single device-port server. It is the same trust class
/// as console lending: a boot-time service, not an arbitrary client.
fn sys_port_attach() -> u64 {
    if !scheduler::current_task_has_rights(capability::CAP_CONSOLE_GRANT) {
        return SYSCALL_ERROR;
    }
    if crate::port::attach() {
        0
    } else {
        SYSCALL_ERROR
    }
}

/// `SYS_PORT_FETCH(buffer, capacity)`: copies the pending request and returns
/// `(seq << 32) | length`, or `SYSCALL_ERROR` when nothing is queued.
fn sys_port_fetch(ptr: u64, capacity: u64) -> u64 {
    if !scheduler::current_task_has_rights(capability::CAP_CONSOLE_GRANT) {
        return SYSCALL_ERROR;
    }
    let capacity = capacity as usize;
    if capacity < crate::port::MAX_BUFFER || ptr == 0 {
        return SYSCALL_ERROR;
    }
    let mut buffer = alloc::vec![0_u8; crate::port::MAX_BUFFER];
    let Some((seq, _sender, len)) = crate::port::take_write(&mut buffer) else {
        return SYSCALL_ERROR;
    };
    if user_memory::copy_to_user(&buffer[..len], ptr).is_err() {
        return SYSCALL_ERROR;
    }
    ((seq & 0xffff_ffff) << 32) | (len as u64 & 0xffff_ffff)
}

/// `SYS_PORT_FETCH_ID(buffer, capacity, sender_ptr)`: as `SYS_PORT_FETCH`, and
/// also copies the submitting task id to `sender_ptr`.
fn sys_port_fetch_id(ptr: u64, capacity: u64, sender_ptr: u64) -> u64 {
    if !scheduler::current_task_has_rights(capability::CAP_CONSOLE_GRANT) {
        return SYSCALL_ERROR;
    }
    let capacity = capacity as usize;
    if capacity < crate::port::MAX_BUFFER || ptr == 0 || sender_ptr == 0 {
        return SYSCALL_ERROR;
    }
    let mut buffer = alloc::vec::Vec::new();
    let Some((seq, sender, len)) = crate::port::take_write_vec(&mut buffer) else {
        return SYSCALL_ERROR;
    };
    if user_memory::copy_to_user(&buffer[..len], ptr).is_err()
        || user_memory::copy_to_user(&sender.to_le_bytes(), sender_ptr).is_err()
    {
        return SYSCALL_ERROR;
    }
    ((seq & 0xffff_ffff) << 32) | (len as u64 & 0xffff_ffff)
}

/// `SYS_FD_SEND(fd, buffer, length)`: writes bytes to a socket descriptor in
/// the caller's table. Used by the broker to deliver synthetic vsync BitTube
/// events to the display event receivers.
fn sys_fd_send(fd: u64, buffer_ptr: u64, len: u64) -> u64 {
    let len = len as usize;
    if len == 0 || len > IO_LIMIT {
        return SYSCALL_ERROR;
    }
    let mut bytes = alloc::vec![0_u8; len];
    if user_memory::copy_from_user(buffer_ptr, &mut bytes).is_err() {
        return SYSCALL_ERROR;
    }
    match crate::linux_fd::socket_send(scheduler::current_task_id(), fd, &bytes, &[], true) {
        Ok(_) => 0,
        Err(_) => SYSCALL_ERROR,
    }
}

/// `SYS_PORT_DEATH()`: returns the next retired process tgid for the binder
/// broker's death-notification bookkeeping.
fn sys_port_death() -> u64 {
    if !scheduler::current_task_has_rights(capability::CAP_CONSOLE_GRANT) {
        return SYSCALL_ERROR;
    }
    crate::port::take_process_death().unwrap_or(SYSCALL_ERROR)
}

/// `SYS_SOCKETPAIR(buffer)`: creates a socket pair and writes both fd numbers.
#[cfg(feature = "linux-abi")]
fn sys_socketpair(ptr: u64) -> u64 {
    let task = scheduler::current_task_id();
    match crate::linux_fd::socketpair(task, true) {
        Ok((first, second)) => {
            let mut out = [0_u8; 16];
            out[0..8].copy_from_slice(&first.to_le_bytes());
            out[8..16].copy_from_slice(&second.to_le_bytes());
            if user_memory::copy_to_user(&out, ptr).is_err() {
                let _ = crate::linux_fd::close(task, first);
                let _ = crate::linux_fd::close(task, second);
                return SYSCALL_ERROR;
            }
            0
        }
        Err(_) => SYSCALL_ERROR,
    }
}

/// `SYS_PORT_REPLY(seq, buffer, length)`: publishes the reply for `seq`.
fn sys_port_reply(seq: u64, ptr: u64, length: u64) -> u64 {
    if !scheduler::current_task_has_rights(capability::CAP_CONSOLE_GRANT) {
        return SYSCALL_ERROR;
    }
    let length = length as usize;
    if length > crate::port::MAX_BUFFER || (length != 0 && ptr == 0) {
        return SYSCALL_ERROR;
    }
    let mut buffer = alloc::vec![0_u8; length];
    if user_memory::copy_from_user(ptr, &mut buffer).is_err() {
        return SYSCALL_ERROR;
    }
    if crate::port::complete(seq, &buffer) {
        0
    } else {
        SYSCALL_ERROR
    }
}

fn sys_uart_info(which: u64) -> u64 {
    if !scheduler::current_task_has_rights(capability::CAP_MMIO) {
        return SYSCALL_ERROR;
    }
    match which {
        0 => crate::driver_resources::uart_range()
            .map_or(SYSCALL_ERROR, |range| range.base),
        1 => crate::driver_resources::uart_range()
            .map_or(SYSCALL_ERROR, |range| range.size),
        2 => crate::driver_resources::uart_intid().map_or(SYSCALL_ERROR, u64::from),
        3 => u64::from(crate::console::kind_code()),
        _ => SYSCALL_ERROR,
    }
}

fn sys_print_hex(value: u64) -> u64 {
    if !scheduler::current_task_owns_console() {
        return 0;
    }
    let mut bytes = [0_u8; 16];
    for (index, byte) in bytes.iter_mut().enumerate() {
        let digit = ((value >> (60 - index * 4)) & 0xF) as u8;
        *byte = match digit {
            0x0..=0x9 => b'0' + digit,
            _ => b'A' + digit - 0xA,
        };
    }
    write_console_bytes(&bytes);
    0
}

fn sys_print_dec(value: u64) -> u64 {
    if !scheduler::current_task_owns_console() {
        return 0;
    }
    let mut digits = [0_u8; 20];
    let mut start = digits.len();
    let mut rest = value;
    loop {
        start -= 1;
        digits[start] = b'0' + (rest % 10) as u8;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    write_console_bytes(&digits[start..]);
    0
}

#[cfg(feature = "demo-tasks")]
fn write_console_bytes(bytes: &[u8]) {
    console::write_bytes_unlogged(bytes);
}

#[cfg(not(feature = "demo-tasks"))]
fn write_console_bytes(bytes: &[u8]) {
    const IPC_OUTPUT: u8 = 1;
    const DATA_CAPACITY: usize = ipc::PAYLOAD_SIZE - 2;

    // Console output is drained by whichever task currently owns PL011's
    // interrupt (Howler). Its task ID depends on spawn order, so it must never
    // be hardcoded: another task reusing that ID would swallow the output.
    // Before Howler binds INTID 33 the kernel writes to PL011 directly.
    let Some(sink) = scheduler::console_sink_task() else {
        console::write_bytes_unlogged(bytes);
        return;
    };

    for chunk in bytes.chunks(DATA_CAPACITY) {
        let mut message = ipc::Message {
            sender: scheduler::current_task_id(),
            payload: [0; ipc::PAYLOAD_SIZE],
        };
        message.payload[0] = IPC_OUTPUT;
        message.payload[1] = chunk.len() as u8;
        message.payload[2..2 + chunk.len()].copy_from_slice(chunk);
        match ipc::try_send(sink, message) {
            Ok(()) => {
                // TX IPC and hardware RX share Howler's event wait. Yield so a
                // burst of small print calls cannot fill the bounded mailbox.
                scheduler::notify_bound_task(sink);
                scheduler::yield_current();
            }
            Err(ipc::SendError::TargetDead) => console::write_bytes_unlogged(chunk),
            Err(ipc::SendError::QueueFull) => return,
        }
    }
}

fn sys_send(target: u64, message_ptr: u64) -> u64 {
    sys_send_impl(target, message_ptr, false)
}

fn sys_try_send(target: u64, message_ptr: u64) -> u64 {
    sys_send_impl(target, message_ptr, true)
}

fn sys_send_impl(target: u64, message_ptr: u64, nonblocking: bool) -> u64 {
    let mut message = ipc::Message {
        sender: 0,
        payload: [0; ipc::PAYLOAD_SIZE],
    };
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(
            (&mut message as *mut ipc::Message).cast::<u8>(),
            core::mem::size_of::<ipc::Message>(),
        )
    };
    if user_memory::copy_from_user(message_ptr, bytes).is_err() {
        return SYSCALL_ERROR;
    }
    // Identity is a kernel fact, not user-provided message payload. This also
    // protects nameserver replies and receive_from() from sender spoofing.
    message.sender = scheduler::current_task_id();
    let result = if nonblocking {
        ipc::try_send(target, message)
    } else {
        ipc::send(target, message)
    };
    if result.is_err() {
        return SYSCALL_ERROR;
    }
    0
}

fn sys_receive(buffer_ptr: u64, timeout_ticks: u64) -> u64 {
    let size = core::mem::size_of::<ipc::Message>() as u64;
    // Reject before blocking; copy_to_user checks again after the wakeup.
    if !mmu::valid_user_slice_mut(buffer_ptr, size) {
        return SYSCALL_ERROR;
    }
    let message = match ipc::receive_timeout(timeout_ticks) {
        Ok(message) => message,
        Err(ipc::ReceiveError::Timeout) => return SYSCALL_TIMEOUT,
        Err(ipc::ReceiveError::TargetDead) => return SYSCALL_ERROR,
    };
    let bytes = unsafe {
        core::slice::from_raw_parts(
            (&message as *const ipc::Message).cast::<u8>(),
            core::mem::size_of::<ipc::Message>(),
        )
    };
    if user_memory::copy_to_user(bytes, buffer_ptr).is_err() {
        return SYSCALL_ERROR;
    }
    0
}

// Nameserver RPC. These syscalls do a full request/reply round trip over
// IPC: build a text request, send it to SCOUT_ID, block in receive()
// for the reply. The nameserver itself never calls these.

fn sys_register_name(name_ptr: u64) -> u64 {
    let Some(name) = read_name(name_ptr) else {
        return SYSCALL_ERROR;
    };
    let Some(request) = build_request(b"R ", &name) else {
        return SYSCALL_ERROR;
    };

    if ipc::send(SCOUT_ID, request).is_err() {
        return SYSCALL_ERROR;
    }
    let Ok(reply) = ipc::receive_from_timeout(SCOUT_ID, NAME_RPC_TIMEOUT_TICKS) else {
        return SYSCALL_TIMEOUT;
    };
    if reply.text() == &b"OK"[..] {
        0
    } else {
        SYSCALL_ERROR
    }
}

fn sys_unregister_name(name_ptr: u64) -> u64 {
    let Some(name) = read_name(name_ptr) else {
        return SYSCALL_ERROR;
    };
    let Some(request) = build_request(b"U ", &name) else {
        return SYSCALL_ERROR;
    };

    if ipc::send(SCOUT_ID, request).is_err() {
        return SYSCALL_ERROR;
    }
    let Ok(reply) = ipc::receive_from_timeout(SCOUT_ID, NAME_RPC_TIMEOUT_TICKS) else {
        return SYSCALL_TIMEOUT;
    };
    if reply.text() == &b"OK"[..] {
        0
    } else {
        SYSCALL_ERROR
    }
}

fn sys_lookup_name(name_ptr: u64) -> u64 {
    let Some(name) = read_name(name_ptr) else {
        return 0;
    };
    let Some(request) = build_request(b"L ", &name) else {
        return 0;
    };

    if ipc::send(SCOUT_ID, request).is_err() {
        return SYSCALL_ERROR;
    }
    let Ok(reply) = ipc::receive_from_timeout(SCOUT_ID, NAME_RPC_TIMEOUT_TICKS) else {
        return SYSCALL_TIMEOUT;
    };
    match parse_id_reply(&reply) {
        Some(id) => id,
        None => 0,
    }
}

/// Copies a bounded NUL-terminated name from task memory.
fn read_name(ptr: u64) -> Option<Vec<u8>> {
    let mut bytes = [0_u8; NAME_LIMIT + 1];
    let end = copy_cstring(ptr, &mut bytes)?;
    Some(bytes[..end].to_vec())
}

fn build_request(prefix: &[u8], name: &[u8]) -> Option<ipc::Message> {
    if prefix.len() + name.len() > ipc::PAYLOAD_SIZE {
        return None;
    }
    let mut payload = [0_u8; ipc::PAYLOAD_SIZE];
    payload[..prefix.len()].copy_from_slice(prefix);
    payload[prefix.len()..prefix.len() + name.len()].copy_from_slice(name);
    Some(ipc::Message {
        sender: scheduler::current_task_id(),
        payload,
    })
}

fn parse_id_reply(reply: &ipc::Message) -> Option<u64> {
    let digits = reply.text().strip_prefix(b"ID ")?;
    if digits.is_empty() {
        return None;
    }
    let mut id = 0_u64;
    for &byte in digits {
        if !byte.is_ascii_digit() {
            return None;
        }
        id = id.checked_mul(10)?.checked_add(u64::from(byte - b'0'))?;
    }
    Some(id)
}
