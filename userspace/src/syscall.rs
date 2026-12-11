#![allow(dead_code)] // Each executable uses a subset of the shared syscall API.

use crate::ipc;

const SYS_SLEEP: u64 = 1;
const SYS_SEND: u64 = 2;
const SYS_RECEIVE: u64 = 3;
const SYS_REGISTER: u64 = 4;
const SYS_LOOKUP: u64 = 5;
const SYS_PRINT: u64 = 6;
const SYS_WHOAMI: u64 = 7;
const SYS_PRINT_HEX: u64 = 8;
const SYS_PRINT_DEC: u64 = 9;
const SYS_MUTEX_LOCK: u64 = 10;
const SYS_MUTEX_UNLOCK: u64 = 11;
const SYS_CHAN_SEND: u64 = 12;
const SYS_CHAN_RECV: u64 = 13;
const SYS_SPAWN: u64 = 14;
const SYS_EXIT: u64 = 15;
const SYS_UNREGISTER: u64 = 16;
const SYS_TASK_ALIVE: u64 = 17;
const SYS_BRK: u64 = 18;
const SYS_READ: u64 = 19;
const SYS_UPTIME: u64 = 20;
const SYS_MEMINFO: u64 = 21;
const SYS_TASK_LIST: u64 = 22;
const SYS_SPAWN_ARGS: u64 = 23;
const SYS_ARGS: u64 = 24;
const SYS_WAIT: u64 = 25;
const SYS_KILL: u64 = 26;
const SYS_FS_OPEN: u64 = 27;
const SYS_FS_READ: u64 = 28;
const SYS_FS_WRITE: u64 = 29;
const SYS_FS_CREATE: u64 = 30;
const SYS_FS_CLOSE: u64 = 31;
const SYS_FS_READ_DIR: u64 = 32;
const SYS_FS_MKDIR: u64 = 33;
const SYS_CHDIR: u64 = 34;
const SYS_GETCWD: u64 = 35;
const SYS_FS_UNLINK: u64 = 36;
const SYS_FS_RMDIR: u64 = 37;
const SYS_FS_RENAME: u64 = 38;
const SYS_FS_REPLACE: u64 = 87;
const SYS_FS_USAGE: u64 = 88;
const SYS_RANDOM: u64 = 90;
const SYS_DEBUG_WATCH: u64 = 92;
const SYS_CONSOLE_SET: u64 = 39;
const SYS_TASK_RESUME: u64 = 40;
const SYS_WAIT_EVENT: u64 = 41;
const SYS_CAP_GET_TASK_ID: u64 = 60;
const SYS_CAP_GRANT: u64 = 61;
const SYS_CAP_FIND: u64 = 99;
const SYS_DMA_GRANT_SELF: u64 = 101;
const SYS_MMIO_GRANT: u64 = 102;
const SYS_MMIO_CLAIM: u64 = 103;
const SYS_DRIVER_BOUND: u64 = 104;
/// Spawn with the console handed to the child inside the spawn itself.
const SYS_SPAWN_ARGS_CONSOLE: u64 = 105;
const SYS_PLATFORM_INFO: u64 = 109;
const SYS_MAP_PHYS: u64 = 62;
const SYS_MAP_PHYS_NC: u64 = 96;
const SYS_BIND_IRQ: u64 = 63;
const SYS_WAIT_IRQ: u64 = 64;
const SYS_TRY_SEND: u64 = 65;
const SYS_STOP_CONSOLE: u64 = 66;
const SYS_ALLOC_DMA: u64 = 67;
const SYS_PCI_READ: u64 = 68;
const SYS_PCI_WRITE: u64 = 69;
const SYS_SPAWN_PATH: u64 = 70;
/// Spawns an ELF with the AArch64 Linux syscall personality.
const SYS_SPAWN_LINUX_PATH: u64 = 98;
const SYS_SPAWN_LINUX_ARGS: u64 = 116;
const SYS_POWER_OFF: u64 = 71;
const SYS_POWER_RESET: u64 = 97;
const SYS_TASK_FREEZE: u64 = 117;
const SYS_TASK_THAW: u64 = 118;
const SYS_POWER_STATE: u64 = 119;
const SYS_POWER_INFO: u64 = 120;
const SYS_POWER_REPORT: u64 = 121;
const SYS_POWER_CHARGE: u64 = 122;
const SYS_POWER_SUSPEND: u64 = 123;
const SYS_PM_STATS: u64 = 124;
const SYS_TASK_FREEZE_ID: u64 = 125;
const SYS_TASK_THAW_ID: u64 = 126;
const SYS_MMAP: u64 = 72;
const SYS_MUNMAP: u64 = 73;
const SYS_MOUNT: u64 = 80;
const SYS_UMOUNT: u64 = 81;
const SYS_GETPPID: u64 = 82;
const SYS_WAITPID: u64 = 83;
const SYS_SPAWN_ARGSV: u64 = 84;
const SYS_MEMINFO_V2: u64 = 85;
const SYS_HEALTH: u64 = 86;
const SYS_LOG_DUMP: u64 = 93;
const SYS_KLOG: u64 = 110;
const SYS_UART_INFO: u64 = 111;
const SYS_PORT_ATTACH: u64 = 112;
const SYS_PORT_FETCH: u64 = 113;
const SYS_PORT_FETCH_ID: u64 = 127;
const SYS_PORT_REPLY: u64 = 114;

/// `prot` bits for `mmap`: read / write / execute.
pub const PROT_READ: u64 = 1;
pub const PROT_WRITE: u64 = 2;
pub const PROT_EXEC: u64 = 4;
/// `mmap` flag for a private anonymous mapping (no file backing).
pub const MAP_ANONYMOUS: u64 = 0x20;

pub const USER_HEAP_VA: usize = 0x4020_0000;
pub const USER_HEAP_MAX_SIZE: usize = 0x20_0000;
pub const PROGRAM_DEMO: u64 = 0;
pub const PROGRAM_SILVERD: u64 = 1;
pub const PROGRAM_SCOUT: u64 = 2;
pub const PROGRAM_HOWL: u64 = 3;
pub const PROGRAM_HOWLER: u64 = 4;
pub const PROGRAM_LS: u64 = 5;
pub const PROGRAM_CAT: u64 = 6;
pub const PROGRAM_ECHO: u64 = 7;
pub const PROGRAM_SAY: u64 = 8;
pub const PROGRAM_SL: u64 = 9;
pub const PROGRAM_NET_DRIVER: u64 = 12;
pub const PROGRAM_NET_SERVER: u64 = 13;
pub const PROGRAM_BIGDIR: u64 = 17;
pub const PROGRAM_BIGFILE: u64 = 18;
pub const PROGRAM_UTILS: u64 = 19;
pub const PROGRAM_WOLFSER: u64 = 20;
/// Native security regression probe (M2 capability gates). It carries no
/// initial rights: only the shell grants it `CAP_MMIO` for the run.
pub const PROGRAM_SECPROBE: u64 = 21;
/// Android personality skeleton: the `android.servicemanager` task.
pub const PROGRAM_ANDROID_INIT: u64 = 22;
/// Android personality skeleton: the `android.echo` service.
pub const PROGRAM_ANDROID_ECHO: u64 = 23;
/// Android personality skeleton: phase-1 smoke test client.
pub const PROGRAM_ANDROID_PROBE: u64 = 24;
/// EL0 binder broker service.
pub const PROGRAM_BINDERD: u64 = 25;
pub const PROGRAM_DRAGON: u64 = 26;
pub const PROGRAM_CHIMERA: u64 = 27;
/// Sentinel program ID for tasks spawned from a dynamically loaded ELF.
pub const PROGRAM_DYNAMIC: u64 = u64::MAX - 1;
/// May lend the console and write the unconditional diagnostic channel.
pub const CAP_CONSOLE_GRANT: u32 = 1 << 2;
pub const CAP_MMIO: u32 = 1 << 4;
pub const CAP_IRQ: u32 = 1 << 5;
pub const CAP_PCI: u32 = 1 << 6;
pub const CAP_MOUNT: u32 = 1 << 7;
pub const CAP_POWER: u32 = 1 << 8;
pub const CAP_KILL: u32 = 1 << 0;
pub const CAP_WAIT: u32 = 1 << 1;
/// Map a physical range the owner consented to share; region-scoped.
pub const CAP_DMA_SHARE: u32 = 1 << 10;
pub const CAP_FREEZE: u32 = 1 << 11;
pub const CAP_POLICY: u32 = 1 << 12;
pub const OPEN_READ: u64 = 0;
pub const OPEN_WRITE: u64 = 1;
pub const OPEN_APPEND: u64 = 2;
pub const DIR_NAME_CAPACITY: usize = 256;
pub const PATH_LIMIT: usize = 191;
const SYSCALL_ERROR: u64 = u64::MAX;
/// Exit status a service returns when the hardware it needs is absent on this
/// machine. The supervisor parks it (no restart loop); `svc restart` retries.
pub const STATUS_NOT_APPLICABLE: u64 = 0x7f;
const SYSCALL_TIMEOUT: u64 = u64::MAX - 1;
const SYSCALL_STOPPED: u64 = u64::MAX - 2;
const SYSCALL_ECHILD: u64 = u64::MAX - 3;
const NAME_LIMIT: usize = ipc::PAYLOAD_SIZE - 2;

#[derive(Copy, Clone)]
#[repr(C)]
pub struct MemoryInfo {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub free_bytes: u64,
}

#[derive(Copy, Clone)]
#[repr(C)]
pub struct MemoryInfoV2 {
    pub version: u64,
    pub size: u64,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub free_bytes: u64,
    pub task_frames: u64,
    pub heap_pages: u64,
    pub mmap_bytes: u64,
    pub dma_pages: u64,
    pub capabilities: u64,
    pub open_files: u64,
}

#[derive(Copy, Clone)]
#[repr(C)]
pub struct FsUsage {
    pub inodes: u64,
    pub data_blocks: u64,
    pub metadata_blocks: u64,
    pub blocks: u64,
}

#[derive(Copy, Clone)]
#[repr(C)]
pub struct HealthInfo {
    pub version: u64,
    pub size: u64,
    pub total_pages: u64,
    pub free_pages: u64,
    pub live_tasks: u64,
    pub zombies: u64,
    pub open_files: u64,
    pub dma_leaked_pages: u64,
    pub dma_quarantined_pages: u64,
    pub kernel_heap_used: u64,
    pub kernel_heap_free: u64,
    pub kernel_heap_total: u64,
    pub memory_pressure: u64,
    pub uptime_ticks: u64,
}

/// Power states, matching `kernel/platform/pm.rs`.
pub const POWER_ACTIVE: u32 = 0;
pub const POWER_IDLE: u32 = 1;
pub const POWER_STANDBY: u32 = 2;

/// Charge rates `SYS_POWER_CHARGE` accepts; the kernel clamps to `FAST`.
pub const CHARGE_OFF: u32 = 0;
pub const CHARGE_TRICKLE: u32 = 1;
pub const CHARGE_SLOW: u32 = 2;
pub const CHARGE_NORMAL: u32 = 3;
pub const CHARGE_FAST: u32 = 4;

pub const BATTERY_UNKNOWN: u32 = 0;
pub const BATTERY_CHARGING: u32 = 1;
pub const BATTERY_DISCHARGING: u32 = 2;
pub const BATTERY_FULL: u32 = 3;
pub const BATTERY_ABSENT: u32 = 4;

pub const CHARGER_NONE: u32 = 0;
pub const CHARGER_SDP: u32 = 1;
pub const CHARGER_DCP: u32 = 2;
pub const CHARGER_CDP: u32 = 3;
pub const CHARGER_PD: u32 = 4;
pub const CHARGER_WIRELESS: u32 = 5;

/// Measurement published by a charger/battery driver (`SYS_POWER_REPORT`).
#[derive(Copy, Clone)]
#[repr(C)]
pub struct PowerReport {
    pub battery_percent: u32,
    pub status: u32,
    pub charger_type: u32,
    pub input_present: u32,
    pub input_limit_ua: u32,
    pub battery_uv: u32,
    pub thermal_c: i32,
    pub flags: u32,
}

/// Snapshot read by `SYS_POWER_INFO`.
#[derive(Copy, Clone)]
#[repr(C)]
pub struct PowerInfo {
    pub state: u32,
    pub battery_percent: u32,
    pub battery_status: u32,
    pub charger_type: u32,
    pub input_present: u32,
    pub input_limit_ua: u32,
    pub battery_uv: u32,
    pub thermal_c: i32,
    pub charge_mode: u32,
    pub charge_limit_ua: u32,
    pub memory_pressure: u32,
    pub flags: u32,
}

/// Process-lifecycle event totals since boot (`SYS_PM_STATS`).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub struct PmStats {
    pub freeze_events: u64,
    pub thaw_events: u64,
    pub kill_events: u64,
}

#[derive(Copy, Clone)]
#[repr(C)]
pub struct TaskInfo {
    pub id: u64,
    pub state: u64,
    pub program: u64,
    pub argument: u64,
}

#[derive(Copy, Clone)]
#[repr(C)]
pub struct DirEntry {
    pub name: [u8; DIR_NAME_CAPACITY],
    pub name_len: u64,
    pub kind: u64,
}

impl DirEntry {
    pub fn name(&self) -> Option<&str> {
        let len = usize::try_from(self.name_len).ok()?;
        core::str::from_utf8(self.name.get(..len)?).ok()
    }

    pub fn is_directory(&self) -> bool {
        self.kind == 2
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ReceiveError {
    Timeout,
    Failed,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum WaitEvent {
    Exited(u64),
    Stopped,
}

pub fn sleep(milliseconds: u64) {
    unsafe { syscall1(SYS_SLEEP, milliseconds) };
}

/// Non-blocking UART input. The shell sleeps briefly when no byte is available.
pub fn read() -> Option<u8> {
    match unsafe { syscall0(SYS_READ) } {
        SYSCALL_ERROR => None,
        byte => Some(byte as u8),
    }
}

pub fn uptime_ticks() -> u64 {
    unsafe { syscall0(SYS_UPTIME) }
}

/// Copies the kernel's live platform identity (`QCOM SM6225 (khaje)`,
/// `QEMU VIRT / AArch64`, ...) into `buffer` and returns it as text.
pub fn platform_name(buffer: &mut [u8]) -> Option<&str> {
    let length = unsafe {
        syscall2(
            SYS_PLATFORM_INFO,
            buffer.as_mut_ptr() as u64,
            buffer.len() as u64,
        )
    };
    if length == SYSCALL_ERROR {
        return None;
    }
    let length = usize::try_from(length).ok()?;
    core::str::from_utf8(buffer.get(..length)?).ok()
}

/// Reads the always-on system counter (`CNTPCT_EL0`) straight from EL0.
///
/// The kernel unmasks EL0 access per CPU in `timer::enable_el0_counter`, so this
/// costs one `mrs` and no trap: benchmarks can time user-space loops without a
/// syscall inside the window they measure (which would cost more than most of
/// the operations under test). Divide deltas by [`counter_frequency`] for time.
pub fn counter() -> u64 {
    let value: u64;
    unsafe {
        core::arch::asm!("mrs {}, cntpct_el0", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    value
}

/// Returns the counter rate in Hz (`CNTFRQ_EL0`). Readable at EL0; falls back to
/// 62.5 MHz (QEMU `virt`) only if firmware left it zero, which never happens on
/// a platform that reached EL0 in the first place.
pub fn counter_frequency() -> u64 {
    let value: u64;
    unsafe {
        core::arch::asm!("mrs {}, cntfrq_el0", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    if value == 0 {
        62_500_000
    } else {
        value
    }
}

/// Fills `buffer` from the kernel CSPRNG. Returns `false` when the kernel
/// rejects the destination, which only happens for a wild pointer.
pub fn random(buffer: &mut [u8]) -> bool {
    if buffer.is_empty() {
        return true;
    }
    (unsafe { syscall2(SYS_RANDOM, buffer.as_mut_ptr() as u64, buffer.len() as u64) })
        == buffer.len() as u64
}

pub fn memory_info() -> Option<MemoryInfo> {
    let mut info = MemoryInfo {
        total_bytes: 0,
        used_bytes: 0,
        free_bytes: 0,
    };
    if unsafe { syscall1(SYS_MEMINFO, &mut info as *mut MemoryInfo as u64) } == 0 {
        Some(info)
    } else {
        None
    }
}

pub fn memory_info_v2() -> Option<MemoryInfoV2> {
    let mut info = MemoryInfoV2 {
        version: 0,
        size: 0,
        total_bytes: 0,
        used_bytes: 0,
        free_bytes: 0,
        task_frames: 0,
        heap_pages: 0,
        mmap_bytes: 0,
        dma_pages: 0,
        capabilities: 0,
        open_files: 0,
    };
    if unsafe { syscall1(SYS_MEMINFO_V2, &mut info as *mut MemoryInfoV2 as u64) } == 0 {
        Some(info)
    } else {
        None
    }
}

/// Copies the kernel console ring into `buffer`; returns the byte count.
pub fn log_dump(buffer: &mut [u8]) -> Option<usize> {
    let result = unsafe {
        syscall2(
            SYS_LOG_DUMP,
            buffer.as_mut_ptr() as u64,
            buffer.len() as u64,
        )
    };
    if result == u64::MAX {
        None
    } else {
        Some(result as usize)
    }
}

pub fn health_info() -> Option<HealthInfo> {
    let mut info = HealthInfo {
        version: 0,
        size: 0,
        total_pages: 0,
        free_pages: 0,
        live_tasks: 0,
        zombies: 0,
        open_files: 0,
        dma_leaked_pages: 0,
        dma_quarantined_pages: 0,
        kernel_heap_used: 0,
        kernel_heap_free: 0,
        kernel_heap_total: 0,
        memory_pressure: 0,
        uptime_ticks: 0,
    };
    if unsafe { syscall1(SYS_HEALTH, &mut info as *mut HealthInfo as u64) } == 0 {
        Some(info)
    } else {
        None
    }
}

pub fn task_list(buffer: &mut [TaskInfo]) -> Option<usize> {
    match unsafe {
        syscall2(
            SYS_TASK_LIST,
            buffer.as_mut_ptr() as u64,
            buffer.len() as u64,
        )
    } {
        SYSCALL_ERROR => None,
        count => Some(count as usize),
    }
}

pub fn send(target: u64, message: &ipc::Message) -> bool {
    unsafe { syscall2(SYS_SEND, target, message as *const ipc::Message as u64) == 0 }
}

pub fn try_send(target: u64, message: &ipc::Message) -> bool {
    unsafe { syscall2(SYS_TRY_SEND, target, message as *const ipc::Message as u64) == 0 }
}

pub fn receive(buffer: &mut ipc::Message) -> bool {
    unsafe { receive_raw(buffer as *mut ipc::Message) }
}

/// Waits up to `timeout_ticks` timer ticks. Zero performs a non-blocking poll;
/// `u64::MAX` waits indefinitely. A deadline never discards an available message.
pub fn receive_timeout(buffer: &mut ipc::Message, timeout_ticks: u64) -> Result<(), ReceiveError> {
    match unsafe {
        syscall2(
            SYS_RECEIVE,
            buffer as *mut ipc::Message as u64,
            timeout_ticks,
        )
    } {
        0 => Ok(()),
        SYSCALL_TIMEOUT => Err(ReceiveError::Timeout),
        _ => Err(ReceiveError::Failed),
    }
}

/// Raw variant used by permission tests. Returns false without blocking when
/// the kernel rejects the output buffer.
pub unsafe fn receive_raw(buffer: *mut ipc::Message) -> bool {
    unsafe { syscall2(SYS_RECEIVE, buffer as u64, u64::MAX) == 0 }
}

/// One console line assembled in a stack buffer.
///
/// `SYS_PRINT` is atomic per call, but a line built from several calls is not:
/// a kernel trace from another CPU can be spliced between "Spawned task ID="
/// and the number. Build the line, then emit it once.
pub struct Line {
    buffer: [u8; Line::CAPACITY],
    len: usize,
}

impl Line {
    pub const CAPACITY: usize = 128;

    pub const fn new() -> Self {
        Self {
            buffer: [0; Self::CAPACITY],
            len: 0,
        }
    }

    pub fn str(&mut self, text: &str) -> &mut Self {
        let room = Self::CAPACITY - self.len;
        let take = text.len().min(room);
        self.buffer[self.len..self.len + take].copy_from_slice(&text.as_bytes()[..take]);
        self.len += take;
        self
    }

    /// Appends `value` in decimal. A value that does not fit is dropped rather
    /// than printed truncated.
    pub fn dec(&mut self, value: u64) -> &mut Self {
        let mut digits = [0_u8; 20];
        let mut count = 0;
        let mut remaining = value;
        loop {
            digits[count] = b'0' + (remaining % 10) as u8;
            count += 1;
            remaining /= 10;
            if remaining == 0 {
                break;
            }
        }
        if Self::CAPACITY - self.len >= count {
            for index in 0..count {
                self.buffer[self.len + index] = digits[count - 1 - index];
            }
            self.len += count;
        }
        self
    }

    pub fn emit(&self) {
        if self.len != 0 {
            print_bytes(&self.buffer[..self.len]);
        }
    }
}

pub fn print(text: &str) {
    print_bytes(text.as_bytes());
}

/// Unconditional diagnostic write to the console. Unlike [`print`] this is not
/// discarded when another task owns the interactive terminal; it requires
/// `CAP_CONSOLE_GRANT`.
pub fn klog(bytes: &[u8]) {
    unsafe { syscall2(SYS_KLOG, bytes.as_ptr() as u64, bytes.len() as u64) };
}

pub fn print_bytes(bytes: &[u8]) {
    unsafe { syscall2(SYS_PRINT, bytes.as_ptr() as u64, bytes.len() as u64) };
}

/// Console UART description from the live tree: `which` is 0 base, 1 size,
/// 2 INTID, 3 kind (1 PL011, 2 GENI, 3 NS16550, 0 none). Requires CAP_MMIO.
pub fn uart_info(which: u64) -> Option<u64> {
    match unsafe { syscall1(SYS_UART_INFO, which) } {
        SYSCALL_ERROR => None,
        value => Some(value),
    }
}

/// Registers the caller as the single device-port server.
pub fn port_attach() -> bool {
    unsafe { syscall0(SYS_PORT_ATTACH) == 0 }
}

/// Fetches one pending port request as `(seq, length)`.
pub fn port_fetch(buffer: &mut [u8]) -> Option<(u64, usize)> {
    let packed = unsafe { syscall2(SYS_PORT_FETCH, buffer.as_mut_ptr() as u64, buffer.len() as u64) };
    if packed == SYSCALL_ERROR {
        return None;
    }
    Some((packed >> 32, (packed & 0xffff_ffff) as usize))
}

/// Fetches one pending request as `(seq, length)` and the submitting task id.
pub fn port_fetch_id(buffer: &mut [u8], sender: &mut u64) -> Option<(u64, usize)> {
    let packed = unsafe {
        syscall3(
            SYS_PORT_FETCH_ID,
            buffer.as_mut_ptr() as u64,
            buffer.len() as u64,
            sender as *mut u64 as u64,
        )
    };
    if packed == SYSCALL_ERROR {
        return None;
    }
    Some((packed >> 32, (packed & 0xffff_ffff) as usize))
}

/// Publishes the reply for `seq`.
pub fn port_reply(seq: u64, bytes: &[u8]) -> bool {
    unsafe { syscall3(SYS_PORT_REPLY, seq, bytes.as_ptr() as u64, bytes.len() as u64) == 0 }
}

pub fn task_id() -> u64 {
    unsafe { syscall0(SYS_WHOAMI) }
}

pub fn print_hex_u64(value: u64) {
    unsafe { syscall1(SYS_PRINT_HEX, value) };
}

pub fn print_dec_u64(value: u64) {
    unsafe { syscall1(SYS_PRINT_DEC, value) };
}

pub fn mutex_lock() {
    unsafe { syscall0(SYS_MUTEX_LOCK) };
}

pub fn mutex_unlock() -> bool {
    unsafe { syscall0(SYS_MUTEX_UNLOCK) == 0 }
}

pub fn channel_send(value: u64) {
    unsafe { syscall1(SYS_CHAN_SEND, value) };
}

pub fn channel_receive() -> u64 {
    unsafe { syscall0(SYS_CHAN_RECV) }
}

pub fn spawn(program: u64, argument: u64) -> Option<u64> {
    let cap_id = unsafe { syscall2(SYS_SPAWN, program, argument) };
    optional_id(cap_id)
}

pub fn cap_get_task_id(cap_id: u64) -> Option<u64> {
    let task_id = unsafe { syscall1(SYS_CAP_GET_TASK_ID, cap_id) };
    optional_id(task_id)
}

pub fn cap_grant(cap_id: u64, recipient_task_id: u64, rights: u32) -> bool {
    unsafe { syscall3(SYS_CAP_GRANT, cap_id, recipient_task_id, rights as u64) == 0 }
}

/// Id of the caller's first capability for `target` covering `rights`.
pub fn cap_find(target: u64, rights: u32) -> Option<u64> {
    // The kernel answers 0 when no capability matches; unlike a task id, 0 is
    // never a valid capability id, so it must map to None here.
    match unsafe { syscall2(SYS_CAP_FIND, target, rights as u64) } {
        0 | SYSCALL_ERROR => None,
        id => Some(id),
    }
}

/// Owner-consented share: grant `recipient` the right to map exactly
/// `[base, base + size)` of a DMA run the caller owns.
pub fn dma_grant_self(recipient: u64, base: u64, size: u64) -> bool {
    unsafe { syscall3(SYS_DMA_GRANT_SELF, recipient, base, size) == 0 }
}

/// Delegate a device MMIO sub-range the caller already owns.
pub fn mmio_grant(recipient: u64, base: u64, size: u64) -> bool {
    unsafe { syscall3(SYS_MMIO_GRANT, recipient, base, size) == 0 }
}

/// Claim a PCI BAR range (requires CAP_PCI); the kernel records the claim and
/// grants a region-scoped CAP_MMIO for exactly that range.
pub fn mmio_claim(base: u64, size: u64) -> bool {
    unsafe { syscall2(SYS_MMIO_CLAIM, base, size) == 0 }
}

/// Whether the platform/DT bound a driver program (and therefore whether the
/// init task should spawn it).
pub fn driver_bound(program: u64) -> bool {
    unsafe { syscall1(SYS_DRIVER_BOUND, program) != 0 }
}

pub fn map_phys(phys_addr: u64, size: u64) -> Option<u64> {
    optional_id(unsafe { syscall2(SYS_MAP_PHYS, phys_addr, size) })
}

/// Maps a device-window range as Normal Non-Cacheable (shared host RAM such
/// as an ivshmem surface).
pub fn map_phys_nc(phys_addr: u64, size: u64) -> Option<u64> {
    optional_id(unsafe { syscall2(SYS_MAP_PHYS_NC, phys_addr, size) })
}

/// Returns the non-cacheable user virtual address and DMA physical address.
pub fn alloc_dma(size: u64) -> Option<(u64, u64)> {
    let (virtual_address, physical_address) = unsafe { syscall1_pair(SYS_ALLOC_DMA, size) };
    if virtual_address == SYSCALL_ERROR {
        None
    } else {
        Some((virtual_address, physical_address))
    }
}

pub fn pci_read32(offset: u64) -> Option<u32> {
    match unsafe { syscall1(SYS_PCI_READ, offset) } {
        SYSCALL_ERROR => None,
        value => Some(value as u32),
    }
}

pub fn pci_write32(offset: u64, value: u32) -> bool {
    unsafe { syscall2(SYS_PCI_WRITE, offset, u64::from(value)) == 0 }
}

pub fn bind_irq(intid: u64) -> bool {
    unsafe { syscall1(SYS_BIND_IRQ, intid) == 0 }
}

pub fn wait_irq() {
    unsafe { syscall0(SYS_WAIT_IRQ) };
}

pub fn stop_console() {
    unsafe { syscall0(SYS_STOP_CONSOLE) };
}

/// Powers the machine down via PSCI `SYSTEM_OFF`. Does not return on success.
pub fn power_off() {
    let _ = power_off_raw();
}

/// Raw `SYS_POWER_OFF` result. Unprivileged callers get `SYSCALL_ERROR`;
/// a successful call does not return. Test-only helper.
pub fn power_off_raw() -> u64 {
    unsafe { syscall0(SYS_POWER_OFF) }
}

/// Resets the machine via PSCI `SYSTEM_RESET`. Does not return on success.
pub fn power_reset() {
    let _ = power_reset_raw();
}

/// Raw `SYS_POWER_RESET` result. Requires `CAP_POWER`; a successful call does
/// not return.
pub fn power_reset_raw() -> u64 {
    unsafe { syscall0(SYS_POWER_RESET) }
}

/// Maps `length` bytes of anonymous memory. When `addr` is 0 the kernel chooses
/// a free virtual range; returns the mapped address or `None` on failure.
pub fn mmap(addr: usize, length: usize, prot: u64) -> Option<usize> {
    match unsafe { syscall3(SYS_MMAP, addr as u64, length as u64, prot) } {
        SYSCALL_ERROR => None,
        address => Some(address as usize),
    }
}

/// Unmaps the anonymous region at `addr` previously returned by `mmap`.
pub fn munmap(addr: usize, length: usize) -> bool {
    unsafe { syscall2(SYS_MUNMAP, addr as u64, length as u64) == 0 }
}

pub fn spawn_with_args(program: u64, argument: u64, arguments: &str) -> Option<u64> {
    if arguments.len() > 192 {
        return None;
    }
    let cap_id = unsafe {
        syscall4(
            SYS_SPAWN_ARGS,
            program,
            argument,
            arguments.as_ptr() as u64,
            arguments.len() as u64,
        )
    };
    optional_id(cap_id)
}

/// Spawns an embedded program and makes it the console owner before it can run.
///
/// Preferable to `spawn_with_args` + `console_set` for foreground commands: the
/// child is Ready as soon as the spawn returns, so a timer tick before the
/// handoff can let a fast command finish with its output discarded.
pub fn spawn_with_args_console(program: u64, argument: u64, arguments: &str) -> Option<u64> {
    if arguments.len() > 192 {
        return None;
    }
    let cap_id = unsafe {
        syscall4(
            SYS_SPAWN_ARGS_CONSOLE,
            program,
            argument,
            arguments.as_ptr() as u64,
            arguments.len() as u64,
        )
    };
    optional_id(cap_id)
}

/// Loads the ELF file at `path` from the filesystem and spawns it, returning a
/// capability handle to the new task. The kernel reads the file, so the shell
/// passes only the path.
pub fn spawn_path(path: &str) -> Option<u64> {
    let cap_id = with_path(path, |ptr| unsafe { syscall1(SYS_SPAWN_PATH, ptr) });
    optional_id(cap_id)
}

/// Spawns a foreign ELF with the Linux ABI personality; the child's `svc #0`
/// uses Linux syscall numbers instead of the Silver table.
#[cfg(feature = "linux-abi")]
pub fn spawn_linux_path(path: &str) -> Option<u64> {
    let cap_id = with_path(path, |ptr| unsafe { syscall1(SYS_SPAWN_LINUX_PATH, ptr) });
    optional_id(cap_id)
}

/// `linuxrun <path> <args...>`: the extra words become argv[1..]. The kernel
/// reads a packed NUL-separated list, so the shell never builds a pointer
/// array.
pub fn spawn_linux_args(path: &str, args: &[&str]) -> Option<u64> {
    let mut packed = [0_u8; 512];
    let mut length = 0usize;
    for arg in args {
        let end = length + arg.len();
        if end + 1 > packed.len() {
            break;
        }
        packed[length..end].copy_from_slice(arg.as_bytes());
        length = end + 1;
    }
    let cap_id = with_path(path, |ptr| unsafe {
        syscall3(SYS_SPAWN_LINUX_ARGS, ptr, packed.as_ptr() as u64, length as u64)
    });
    optional_id(cap_id)
}

/// Parent PID of the calling process (0 for boot-spawned tasks with no
/// parent).
pub fn getppid() -> u64 {
    unsafe { syscall0(SYS_GETPPID) }
}

/// Raw `SYS_WAITPID` returning the kernel result code (0 = success,
/// `SYSCALL_ERROR` = EFAULT/error, `SYSCALL_ECHILD` = absent/consumed).
/// Test-only helper used to exercise the transactional status pointer.
pub fn waitpid_raw(pid: u64, status_ptr: u64) -> u64 {
    unsafe { syscall2(SYS_WAITPID, pid, status_ptr) }
}

/// Waits for an authorized child (direct child or `CAP_WAIT` holder) and
/// consumes its zombie record. Returns the exit status, or `None` for an
/// absent / already-consumed / foreign PID (`ECHILD`).
pub fn waitpid(pid: u64) -> Option<u64> {
    let mut status = 0_u64;
    match waitpid_raw(pid, &mut status as *mut u64 as u64) {
        0 => Some(status),
        SYSCALL_ECHILD => None,
        _ => None,
    }
}

const SPAWN_BLOCK_MAX: usize = 512;
const MAX_SPAWN_ARGS: usize = 32;

/// Spawns an embedded program with a versioned `argv`/`envp` block. The block
/// is built on the caller's stack; the kernel validates it before spawning.
/// The legacy `spawn_with_args` flat blob is untouched.
pub fn spawn_with_argsv(program: u64, argument: u64, argv: &[&str], envp: &[&str]) -> Option<u64> {
    let mut block = [0_u8; SPAWN_BLOCK_MAX];
    let len = build_spawn_block(&mut block, argv, envp)?;
    let result = unsafe {
        syscall4(
            SYS_SPAWN_ARGSV,
            program,
            argument,
            block.as_ptr() as u64,
            len as u64,
        )
    };
    optional_id(result)
}

/// `[version][argc][envc][argv_off][envp_off][total_len]` + NUL-terminated
/// strings, matching `silver_microkernel::parse_spawn_args`.
fn build_spawn_block(block: &mut [u8], argv: &[&str], envp: &[&str]) -> Option<usize> {
    const HEADER: usize = 24;
    if block.len() < HEADER || argv.len() > MAX_SPAWN_ARGS || envp.len() > MAX_SPAWN_ARGS {
        return None;
    }
    let mut cursor = HEADER;
    let argv_off = cursor;
    for text in argv {
        if text.as_bytes().contains(&0) {
            return None;
        }
        let end = cursor.checked_add(text.len())?.checked_add(1)?;
        if end > block.len() {
            return None;
        }
        block[cursor..cursor + text.len()].copy_from_slice(text.as_bytes());
        block[cursor + text.len()] = 0;
        cursor = end;
    }
    let envp_off = cursor;
    for text in envp {
        if text.as_bytes().contains(&0) {
            return None;
        }
        let end = cursor.checked_add(text.len())?.checked_add(1)?;
        if end > block.len() {
            return None;
        }
        block[cursor..cursor + text.len()].copy_from_slice(text.as_bytes());
        block[cursor + text.len()] = 0;
        cursor = end;
    }
    block[0..4].copy_from_slice(&1_u32.to_le_bytes());
    block[4..8].copy_from_slice(&(argv.len() as u32).to_le_bytes());
    block[8..12].copy_from_slice(&(envp.len() as u32).to_le_bytes());
    block[12..16].copy_from_slice(&(argv_off as u32).to_le_bytes());
    block[16..20].copy_from_slice(&(envp_off as u32).to_le_bytes());
    block[20..24].copy_from_slice(&(cursor as u32).to_le_bytes());
    Some(cursor)
}

pub fn arguments(buffer: &mut [u8]) -> Option<usize> {
    match unsafe { syscall2(SYS_ARGS, buffer.as_mut_ptr() as u64, buffer.len() as u64) } {
        SYSCALL_ERROR => None,
        len => Some(len as usize),
    }
}

pub fn wait(cap_id: u64) -> Option<u64> {
    match unsafe { syscall1(SYS_WAIT, cap_id) } {
        SYSCALL_ERROR => None,
        status => Some(status),
    }
}

pub fn wait_event(cap_id: u64) -> Option<WaitEvent> {
    match unsafe { syscall1(SYS_WAIT_EVENT, cap_id) } {
        SYSCALL_ERROR => None,
        SYSCALL_STOPPED => Some(WaitEvent::Stopped),
        status => Some(WaitEvent::Exited(status)),
    }
}

pub fn kill(cap_id: u64) -> bool {
    unsafe { syscall1(SYS_KILL, cap_id) == 0 }
}

pub fn console_set(cap_id: u64) -> bool {
    unsafe { syscall1(SYS_CONSOLE_SET, cap_id) == 0 }
}

pub fn resume(cap_id: u64) -> bool {
    unsafe { syscall1(SYS_TASK_RESUME, cap_id) == 0 }
}

/// Jetsam-style suspension; requires `CAP_FREEZE` on the capability.
pub fn freeze(cap_id: u64) -> bool {
    unsafe { syscall1(SYS_TASK_FREEZE, cap_id) == 0 }
}

pub fn thaw(cap_id: u64) -> bool {
    unsafe { syscall1(SYS_TASK_THAW, cap_id) == 0 }
}

pub fn power_state() -> u32 {
    unsafe { syscall0(SYS_POWER_STATE) as u32 }
}

pub fn power_info() -> Option<PowerInfo> {
    let mut info = PowerInfo {
        state: 0,
        battery_percent: 0,
        battery_status: 0,
        charger_type: 0,
        input_present: 0,
        input_limit_ua: 0,
        battery_uv: 0,
        thermal_c: 0,
        charge_mode: 0,
        charge_limit_ua: 0,
        memory_pressure: 0,
        flags: 0,
    };
    match unsafe { syscall1(SYS_POWER_INFO, &mut info as *mut PowerInfo as u64) } {
        0 => Some(info),
        _ => None,
    }
}

/// Publishes a charger/battery measurement. Requires global `CAP_POWER`.
pub fn power_report(report: &PowerReport) -> bool {
    unsafe { syscall1(SYS_POWER_REPORT, report as *const PowerReport as u64) == 0 }
}

/// Requests a charge rate; returns the effective (clamped) mode, or `None`
/// when the caller lacks `CAP_POWER`.
pub fn power_charge(mode: u32) -> Option<u32> {
    match unsafe { syscall1(SYS_POWER_CHARGE, u64::from(mode)) } {
        SYSCALL_ERROR => None,
        effective => Some(effective as u32),
    }
}

/// 0 = shallow standby (park peers + WFI). Deep suspend is reserved.
pub fn power_suspend(mode: u32) -> bool {
    unsafe { syscall1(SYS_POWER_SUSPEND, u64::from(mode)) == 0 }
}

/// Freeze any live task by id; requires global `CAP_POLICY`.
pub fn freeze_id(task: u64) -> bool {
    unsafe { syscall1(SYS_TASK_FREEZE_ID, task) == 0 }
}

pub fn thaw_id(task: u64) -> bool {
    unsafe { syscall1(SYS_TASK_THAW_ID, task) == 0 }
}

pub fn pm_stats() -> Option<PmStats> {
    let mut stats = PmStats::default();
    match unsafe { syscall1(SYS_PM_STATS, &mut stats as *mut PmStats as u64) } {
        0 => Some(stats),
        _ => None,
    }
}

pub fn exit() -> ! {
    exit_with_status(0)
}

pub fn exit_with_status(status: u64) -> ! {
    unsafe { syscall1(SYS_EXIT, status) };
    loop {
        core::hint::spin_loop();
    }
}

fn optional_id(id: u64) -> Option<u64> {
    if id == SYSCALL_ERROR {
        None
    } else {
        Some(id)
    }
}

pub fn task_alive(id: u64) -> bool {
    unsafe { syscall1(SYS_TASK_ALIVE, id) != 0 }
}

/// Returns the current byte-granular program break.
pub fn program_break() -> Option<usize> {
    let address = unsafe { syscall1(SYS_BRK, 0) };
    if address == SYSCALL_ERROR {
        None
    } else {
        Some(address as usize)
    }
}

/// Grows or shrinks the current task's heap to an absolute program break.
pub fn set_program_break(address: usize) -> bool {
    unsafe { syscall1(SYS_BRK, address as u64) == address as u64 }
}

pub fn fs_open(path: &str, flags: u64) -> Option<u64> {
    let result = with_path(path, |ptr| unsafe { syscall2(SYS_FS_OPEN, ptr, flags) });
    optional_id(result)
}

pub fn fs_create(path: &str) -> bool {
    with_path(path, |ptr| unsafe { syscall1(SYS_FS_CREATE, ptr) }) == 0
}

pub fn fs_mkdir(path: &str) -> bool {
    with_path(path, |ptr| unsafe { syscall1(SYS_FS_MKDIR, ptr) }) == 0
}

pub fn fs_unlink(path: &str) -> bool {
    with_path(path, |ptr| unsafe { syscall1(SYS_FS_UNLINK, ptr) }) == 0
}

pub fn fs_rmdir(path: &str) -> bool {
    with_path(path, |ptr| unsafe { syscall1(SYS_FS_RMDIR, ptr) }) == 0
}

pub fn fs_rename(source: &str, destination: &str) -> bool {
    with_path(source, |source_ptr| {
        with_path(destination, |destination_ptr| unsafe {
            syscall2(SYS_FS_RENAME, source_ptr, destination_ptr)
        })
    }) == 0
}

pub fn fs_replace(source: &str, destination: &str) -> bool {
    with_path(source, |source_ptr| {
        with_path(destination, |destination_ptr| unsafe {
            syscall2(SYS_FS_REPLACE, source_ptr, destination_ptr)
        })
    }) == 0
}

/// Arms a hardware write watchpoint on `address` for `length` bytes;
/// `length == 0` disarms. Returns true when the kernel accepted it.
pub fn debug_watch(address: u64, length: u64) -> bool {
    unsafe { syscall2(SYS_DEBUG_WATCH, address, length) == 1 }
}

pub fn fs_usage(path: &str) -> Option<FsUsage> {
    let mut usage = FsUsage {
        inodes: 0,
        data_blocks: 0,
        metadata_blocks: 0,
        blocks: 0,
    };
    let result = with_path(path, |path_ptr| unsafe {
        syscall2(SYS_FS_USAGE, path_ptr, &mut usage as *mut FsUsage as u64)
    });
    if result == 0 {
        Some(usage)
    } else {
        None
    }
}

/// Mounts the in-kernel `ramfs` backend at `target` (must be an existing
/// directory and must not already carry a mount).
pub fn fs_mount(source: &str, target: &str, fstype: &str, flags: u64) -> bool {
    with_path(source, |source_ptr| {
        with_path(target, |target_ptr| {
            with_path(fstype, |fstype_ptr| unsafe {
                syscall4(SYS_MOUNT, source_ptr, target_ptr, fstype_ptr, flags)
            })
        })
    }) == 0
}

/// Unmounts `target`; the kernel refuses while it has child mounts, open
/// files or a task cwd underneath it.
pub fn fs_umount(target: &str, flags: u64) -> bool {
    with_path(target, |ptr| unsafe { syscall2(SYS_UMOUNT, ptr, flags) }) == 0
}

pub fn fs_close(fd: u64) -> bool {
    unsafe { syscall1(SYS_FS_CLOSE, fd) == 0 }
}

pub fn fs_read(fd: u64, buffer: &mut [u8]) -> Option<usize> {
    fs_read_raw(fd, buffer.as_mut_ptr() as u64, buffer.len() as u64)
}

/// Raw `SYS_FS_READ` with an arbitrary user pointer. Test-only: lets a probe
/// exercise the EFAULT path without creating an invalid Rust slice.
pub fn fs_read_raw(fd: u64, buffer_ptr: u64, len: u64) -> Option<usize> {
    match unsafe { syscall3(SYS_FS_READ, fd, buffer_ptr, len) } {
        SYSCALL_ERROR => None,
        count => Some(count as usize),
    }
}

pub fn fs_write(fd: u64, bytes: &[u8]) -> Option<usize> {
    match unsafe { syscall3(SYS_FS_WRITE, fd, bytes.as_ptr() as u64, bytes.len() as u64) } {
        SYSCALL_ERROR => None,
        count => Some(count as usize),
    }
}

pub fn fs_read_dir(path: &str, entries: &mut [DirEntry]) -> Option<usize> {
    let result = with_path(path, |ptr| unsafe {
        syscall3(
            SYS_FS_READ_DIR,
            ptr,
            entries.as_mut_ptr() as u64,
            entries.len() as u64,
        )
    });
    match result {
        SYSCALL_ERROR => None,
        count => Some(count as usize),
    }
}

pub fn fs_chdir(path: &str) -> bool {
    with_path(path, |ptr| unsafe { syscall1(SYS_CHDIR, ptr) }) == 0
}

pub fn fs_getcwd(buffer: &mut [u8]) -> Option<usize> {
    match unsafe { syscall2(SYS_GETCWD, buffer.as_mut_ptr() as u64, buffer.len() as u64) } {
        SYSCALL_ERROR => None,
        len => Some(len as usize),
    }
}

pub fn whoami() -> u64 {
    unsafe { syscall0(SYS_WHOAMI) }
}

pub fn register(name: &str) -> bool {
    if name.len() > NAME_LIMIT {
        return false;
    }
    with_nul(name, |ptr| unsafe { syscall1(SYS_REGISTER, ptr) }) == 0
}

pub fn unregister(name: &str) -> bool {
    if name.len() > NAME_LIMIT {
        return false;
    }
    with_nul(name, |ptr| unsafe { syscall1(SYS_UNREGISTER, ptr) }) == 0
}

pub fn lookup(name: &str) -> Option<u64> {
    if name.len() > NAME_LIMIT {
        return None;
    }
    let id = with_nul(name, |ptr| unsafe { syscall1(SYS_LOOKUP, ptr) });
    if id == 0 || id == SYSCALL_ERROR {
        None
    } else {
        Some(id)
    }
}

fn with_nul<R>(name: &str, call: impl FnOnce(u64) -> R) -> R {
    let mut buffer = [0_u8; NAME_LIMIT + 1];
    buffer[..name.len()].copy_from_slice(name.as_bytes());
    call(buffer.as_ptr() as u64)
}

fn with_path<R>(path: &str, call: impl FnOnce(u64) -> R) -> R {
    let mut buffer = [0_u8; PATH_LIMIT + 1];
    if path.len() > PATH_LIMIT {
        return call(u64::MAX);
    }
    buffer[..path.len()].copy_from_slice(path.as_bytes());
    call(buffer.as_ptr() as u64)
}

unsafe fn syscall0(number: u64) -> u64 {
    let result: u64;
    core::arch::asm!(
        "svc #0",
        in("x8") number,
        lateout("x0") result,
        options(nostack),
    );
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    result
}

unsafe fn syscall1(number: u64, arg0: u64) -> u64 {
    let result: u64;
    core::arch::asm!(
        "svc #0",
        in("x8") number,
        inlateout("x0") arg0 => result,
        options(nostack),
    );
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    result
}

unsafe fn syscall1_pair(number: u64, arg0: u64) -> (u64, u64) {
    let result0: u64;
    let result1: u64;
    core::arch::asm!(
        "svc #0",
        in("x8") number,
        inlateout("x0") arg0 => result0,
        lateout("x1") result1,
        options(nostack),
    );
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    (result0, result1)
}

unsafe fn syscall2_pair(number: u64, arg0: u64, arg1: u64) -> (u64, u64) {
    let result0: u64;
    let result1: u64;
    core::arch::asm!(
        "svc #0",
        in("x8") number,
        inlateout("x0") arg0 => result0,
        inlateout("x1") arg1 => result1,
        options(nostack),
    );
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    (result0, result1)
}

unsafe fn syscall1_quad(number: u64, arg0: u64) -> (u64, u64, u64, u64) {
    let result0: u64;
    let result1: u64;
    let result2: u64;
    let result3: u64;
    core::arch::asm!(
        "svc #0",
        in("x8") number,
        inlateout("x0") arg0 => result0,
        inlateout("x1") 0_u64 => result1,
        lateout("x2") result2,
        lateout("x3") result3,
        options(nostack),
    );
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    (result0, result1, result2, result3)
}

unsafe fn syscall2(number: u64, arg0: u64, arg1: u64) -> u64 {
    let result: u64;
    core::arch::asm!(
        "svc #0",
        in("x8") number,
        inlateout("x0") arg0 => result,
        in("x1") arg1,
        options(nostack),
    );
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    result
}

unsafe fn syscall3(number: u64, arg0: u64, arg1: u64, arg2: u64) -> u64 {
    let result: u64;
    core::arch::asm!(
        "svc #0",
        in("x8") number,
        inlateout("x0") arg0 => result,
        in("x1") arg1,
        in("x2") arg2,
        options(nostack),
    );
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    result
}

unsafe fn syscall4(number: u64, arg0: u64, arg1: u64, arg2: u64, arg3: u64) -> u64 {
    let result: u64;
    core::arch::asm!(
        "svc #0",
        in("x8") number,
        inlateout("x0") arg0 => result,
        in("x1") arg1,
        in("x2") arg2,
        in("x3") arg3,
        options(nostack),
    );
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    result
}
