//! Process commands: task table views, spawn/kill/wait, and program loading.
//!
//! The SFS is the source of programs; this module owns the loader paths and
//! the child-reaping bookkeeping.

use super::*;
use crate::{ipc, syscall};

const TASK_LIST_CAPACITY: usize = 32;

/// QEMU virt GIC distributor: the shell holds this range only to delegate it
/// to the IRQ/MMIO probes.
const GICD_BASE: u64 = 0x0800_0000;

const GICD_SIZE: u64 = 0x1_0000;

const EMPTY_TASK: syscall::TaskInfo = syscall::TaskInfo {
    id: 0,
    state: 0,
    program: 0,
    argument: 0,
};

const TASK_DEAD: u64 = 6;

const TASK_STOPPED: u64 = 7;

/// Resolves the live task whose executable is `program`.
///
/// Task IDs depend on the spawn order of the whole boot, so nothing may assume
/// them. Dead and stopped tasks are skipped: a respawned driver must be found by
/// its program, not by a stale ID that still sits in the task table.
pub fn find_task_id(program: u64) -> Option<u64> {
    find_task_id_preferring(program, 0)
}

/// Same as [`find_task_id`], but uses `preferred` when that task is alive and
/// really runs `program`. A hint is never trusted on liveness alone.
///
/// The most recently spawned match wins. That matters for a hardware driver: a
/// respawned instance re-runs device setup and therefore owns the device, while
/// the older instance is left talking to a virtqueue the device no longer uses.
pub fn find_task_id_preferring(program: u64, preferred: u64) -> Option<u64> {
    let mut tasks = [EMPTY_TASK; TASK_LIST_CAPACITY];
    let count = syscall::task_list(&mut tasks)?;
    let tasks = &tasks[..count.min(TASK_LIST_CAPACITY)];
    let live = |task: &syscall::TaskInfo| {
        task.program == program && task.state != TASK_DEAD && task.state != TASK_STOPPED
    };
    tasks
        .iter()
        .rev()
        .find(|task| task.id == preferred && live(task))
        .or_else(|| tasks.iter().rev().find(|task| live(task)))
        .map(|task| task.id)
}

/// Releases the driver's shared DMA window. Best effort: a driver that already
/// exited is not an error, its buffer is reclaimed with the task.
pub(super) fn acknowledge_disk_buffer(driver: u64) {
    let acknowledgement = ipc::Message::new(0, &[0xA5]);
    let _ = syscall::send(driver, &acknowledgement);
}

/// Waits for a reply from `task_id` only, bounded so a driver that dies without
/// answering cannot block the shell forever. Unrelated queued messages are
/// discarded, which is fine: nothing else sends to the interactive shell.
pub(super) fn receive_from(task_id: u64, buffer: &mut ipc::Message) -> bool {
    let deadline = syscall::uptime_ticks().saturating_add(RESPONSE_TIMEOUT_TICKS);
    loop {
        if !syscall::task_alive(task_id) {
            return false;
        }
        match syscall::receive_timeout(buffer, RESPONSE_POLL_TICKS) {
            Ok(()) => {
                if buffer.sender == task_id {
                    return true;
                }
            }
            Err(_) => {
                if syscall::uptime_ticks() >= deadline {
                    return false;
                }
            }
        }
    }
}

pub(super) fn run_utility(program: u64, arguments: &str) {
    // One atomic spawn+handoff: the child owns the console before its first
    // timeslice, so a two-line command cannot finish before the handoff (which
    // used to print "Could not assign the foreground console." and lose output).
    let Some(cap_id) = syscall::spawn_with_args_console(program, 0, arguments) else {
        syscall::print("Could not start program.\r\n");
        return;
    };
    let event = syscall::wait_event(cap_id);
    match event {
        Some(syscall::WaitEvent::Exited(0)) => {}
        Some(syscall::WaitEvent::Exited(status)) => {
            syscall::print("Program exited with status ");
            syscall::print_dec_u64(status);
            syscall::print("\r\n");
        }
        Some(syscall::WaitEvent::Stopped) => {
            syscall::print("Program CapId=");
            syscall::print_dec_u64(cap_id);
            syscall::print(" stopped\r\n");
        }
        None => syscall::print("Could not wait for program.\r\n"),
    }
}

/// Loads an ELF from the filesystem (`run <path>`) and runs it in the
/// foreground: the kernel reads the file, loads it and spawns it, then the
/// shell lends it the console and waits — mirroring `run_utility`, but with the
/// executable resolved from the VFS instead of the embedded program table.
pub(super) fn run_elf(path: &str) {
    run_elf_with(path, syscall::spawn_path, true);
}

/// `linuxstart <app>`: resolves `<app>-serve` first, then `<app>`, under
/// `/sfs` and `/sfs/apps`. `linuxstart phosh` therefore finds
/// `/sfs/phosh-serve` without the user remembering the suffix.
#[cfg(feature = "linux-abi")]
pub(super) fn run_linux_start(name: &str) {
    if name.is_empty() {
        syscall::print("Usage: linuxstart <app>  (e.g. linuxstart phosh)\r\n");
        return;
    }
    let mut path = [0_u8; 160];
    for suffix in [b"-serve".as_slice(), b"".as_slice()] {
        for prefix in [b"/sfs/".as_slice(), b"/sfs/apps/".as_slice()] {
            let total = prefix.len() + name.len() + suffix.len();
            if total >= path.len() {
                continue;
            }
            path[..prefix.len()].copy_from_slice(prefix);
            path[prefix.len()..prefix.len() + name.len()].copy_from_slice(name.as_bytes());
            path[prefix.len() + name.len()..total].copy_from_slice(suffix);
            if let Ok(text) = core::str::from_utf8(&path[..total]) {
                if let Some(cap_id) = syscall::spawn_linux_path(text) {
                    run_spawned(cap_id, false);
                    return;
                }
            }
        }
    }
    syscall::print("linuxstart: no such app '");
    syscall::print(name);
    syscall::print("'\r\n");
}

/// Loads a foreign ELF (`linuxrun <path>`) and runs it with the Linux syscall
/// personality. The kernel assigns the console inside the spawn, before the
/// child can run on any CPU, so no `console_set` round trip is needed.
#[cfg(feature = "linux-abi")]
pub(super) fn run_linux_elf(path: &str) {
    run_elf_with(path, syscall::spawn_linux_path, false);
}

/// `linuxrun <path> [args...]`: load the ELF and pass the remaining words as
/// argv, so tools that take a subcommand (`service list`) work unchanged.
#[cfg(feature = "linux-abi")]
pub(super) fn run_linux_command(rest: &str) {
    let mut words = rest.split_whitespace();
    let Some(path) = words.next() else {
        syscall::print("Usage: linuxrun <path> [args...]\r\n");
        return;
    };
    let mut args = [""; 16];
    let mut count = 0usize;
    for word in words {
        if count == args.len() {
            break;
        }
        args[count] = word;
        count += 1;
    }
    let Some(cap_id) = syscall::spawn_linux_args(path, &args[..count]) else {
        syscall::print("run: cannot load '");
        syscall::print(path);
        syscall::print("'\r\n");
        return;
    };
    run_spawned(cap_id, false);
}

/// `linuxrun-<app>`: resolves `/sfs/apps/<app>` then `/sfs/<app>`, so a
/// installed bundle and a plain test binary share one short command.
#[cfg(feature = "linux-abi")]
pub(super) fn run_linux_alias(name: &str) {
    run_elf_with(name, spawn_linux_alias, false);
}

#[cfg(feature = "linux-abi")]
pub(super) fn spawn_linux_alias(name: &str) -> Option<u64> {
    if name.is_empty() {
        return None;
    }
    let mut path = [0_u8; 160];
    // Short name order: an installed bundle, the SFS root, then the Linux
    // test naming convention (`/sfs/linux-<app>`). The last one means
    // `linuxrun-binder` and `binder` both find the probe without a path.
    for prefix in [
        b"/sfs/apps/".as_slice(),
        b"/sfs/".as_slice(),
        b"/sfs/linux-".as_slice(),
        b"/bin/".as_slice(),
        b"/bin/linux-".as_slice(),
    ] {
        let total = prefix.len() + name.len();
        if total >= path.len() {
            continue;
        }
        path[..prefix.len()].copy_from_slice(prefix);
        path[prefix.len()..total].copy_from_slice(name.as_bytes());
        if let Ok(text) = core::str::from_utf8(&path[..total]) {
            if let Some(id) = syscall::spawn_linux_path(text) {
                return Some(id);
            }
        }
    }
    None
}

pub(super) fn run_elf_with(path: &str, spawn: fn(&str) -> Option<u64>, assign_console: bool) {
    if path.is_empty() {
        syscall::print("Usage: run <path>\r\n");
        return;
    }
    let Some(cap_id) = spawn(path) else {
        syscall::print("run: cannot load '");
        syscall::print(path);
        syscall::print("'\r\n");
        return;
    };
    run_spawned(cap_id, assign_console);
}

pub(super) fn run_spawned(cap_id: u64, assign_console: bool) {
    if assign_console && !syscall::console_set(cap_id) {
        syscall::print("run: could not assign the foreground console.\r\n");
        let _ = syscall::kill(cap_id);
        let _ = syscall::wait(cap_id);
        return;
    }
    let event = syscall::wait_event(cap_id);
    match event {
        Some(syscall::WaitEvent::Exited(0)) => {}
        Some(syscall::WaitEvent::Exited(status)) => {
            syscall::print("Program exited with status ");
            syscall::print_dec_u64(status);
            syscall::print("\r\n");
        }
        Some(syscall::WaitEvent::Stopped) => {
            syscall::print("Program CapId=");
            syscall::print_dec_u64(cap_id);
            syscall::print(" stopped\r\n");
        }
        None => syscall::print("run: could not wait for program.\r\n"),
    }
}

pub(super) fn foreground_task(cap_id: Option<&str>) {
    let Some(cap_id) = cap_id.and_then(parse_number) else {
        syscall::print("Usage: fg <cap>\r\n");
        return;
    };
    if !syscall::resume(cap_id) || !syscall::console_set(cap_id) {
        syscall::print("fg: invalid or exited task\r\n");
        return;
    }
    let event = syscall::wait_event(cap_id);
    match event {
        Some(syscall::WaitEvent::Exited(status)) => {
            syscall::print("Foreground CapId=");
            syscall::print_dec_u64(cap_id);
            syscall::print(" exited with status ");
            syscall::print_dec_u64(status);
            syscall::print("\r\n");
        }
        Some(syscall::WaitEvent::Stopped) => {
            syscall::print("Stopped CapId=");
            syscall::print_dec_u64(cap_id);
            syscall::print("\r\n");
        }
        None => syscall::print("fg: could not wait for task\r\n"),
    }
}

pub(super) fn kill_task(cap_id: Option<&str>) {
    let Some(cap_id) = cap_id.and_then(parse_number) else {
        syscall::print("Usage: kill <cap>\r\n");
        return;
    };
    if syscall::kill(cap_id) {
        syscall::print("Killed CapId=");
        syscall::print_dec_u64(cap_id);
        syscall::print("\r\n");
    } else {
        syscall::print("kill: invalid capability or task already exited\r\n");
    }
}

/// `freeze <cap>` / `thaw <cap>`: the same Jetsam primitive `dragon` uses.
/// The capability check is `CAP_FREEZE`, separate from `CAP_KILL`, so the
/// shell can suspend a task without being able to destroy it.
pub(super) fn freeze_command(cap_id: Option<&str>, thaw: bool) {
    let Some(cap_id) = cap_id.and_then(parse_number) else {
        syscall::print(if thaw {
            "Usage: thaw <cap>\r\n"
        } else {
            "Usage: freeze <cap>\r\n"
        });
        return;
    };
    let ok = if thaw {
        syscall::thaw(cap_id)
    } else {
        syscall::freeze(cap_id)
    };
    if ok {
        syscall::print(if thaw { "Thawed CapId=" } else { "Froze CapId=" });
        syscall::print_dec_u64(cap_id);
        syscall::print("\r\n");
    } else {
        syscall::print("freeze: invalid capability, idle task, or task exited\r\n");
    }
}

/// `power`: kernel-held power snapshot. Policy belongs to `dragon`/`chimera`;
/// the shell only displays what the kernel was told and what it currently
/// enforces.
pub(super) fn power_command() {
    let Some(info) = syscall::power_info() else {
        syscall::print("power: snapshot unavailable\r\n");
        return;
    };
    syscall::print("state:    ");
    syscall::print(match info.state {
        syscall::POWER_IDLE => "idle\r\n",
        syscall::POWER_STANDBY => "standby\r\n",
        _ => "active\r\n",
    });
    syscall::print("battery:  ");
    syscall::print_dec_u64(u64::from(info.battery_percent));
    syscall::print("% (");
    syscall::print(battery_name(info.battery_status));
    syscall::print(")\r\n");
    syscall::print("charger:  ");
    syscall::print(charger_name(info.charger_type));
    if info.input_present != 0 {
        syscall::print(" input=");
        syscall::print_dec_u64(u64::from(info.input_limit_ua / 1000));
        syscall::print("mA cap=");
        syscall::print_dec_u64(u64::from(info.charge_limit_ua / 1000));
        syscall::print("mA");
    }
    syscall::print("\r\n");
    syscall::print("mode:     ");
    syscall::print(charge_name(info.charge_mode));
    syscall::print("  thermal: ");
    if info.thermal_c < 0 {
        syscall::print("-");
        syscall::print_dec_u64(info.thermal_c.unsigned_abs() as u64);
    } else {
        syscall::print_dec_u64(info.thermal_c as u64);
    }
    syscall::print("C  pressure: ");
    syscall::print_dec_u64(u64::from(info.memory_pressure));
    syscall::print("\r\n");
}

/// `dragon status`: energy/memory policy view. Live task state comes from the
/// scheduler, event totals from the kernel's freeze/thaw/kill counters, and
/// RAM from the frame allocator. No hardware access, no Android vocabulary.
pub(super) fn dragon_command(topic: Option<&str>) {
    let topic = topic.map(|word| word.trim_start_matches('-'));
    match topic {
        None | Some("status") => dragon_status(),
        Some("reclaim") => dragon_send(b"reclaim", "reclaim requested"),
        Some("thaw") => dragon_send(b"thaw", "thaw requested"),
        _ => syscall::print("usage: dragon status | reclaim | thaw\r\n"),
    }
}

/// Commands go to the daemon's mailbox, so the shell never freezes a task
/// behind the policy's back; `dragon` owns victim selection and the ledger of
/// what it suspended.
fn dragon_send(command: &[u8], confirmation: &str) {
    let Some(id) = syscall::lookup("dragon") else {
        syscall::print("dragon: daemon is not running (bg dragon)\r\n");
        return;
    };
    let message = crate::ipc::Message::new(0, command);
    if syscall::send(id, &message) {
        syscall::print("dragon: ");
        syscall::print(confirmation);
        syscall::print("\r\n");
    } else {
        syscall::print("dragon: mailbox refused the command\r\n");
    }
}

fn dragon_status() {
    syscall::print("dragon status\r\n");
    if let Some(health) = syscall::health_info() {
        let free_mib = health.free_pages.saturating_mul(4) / 1024;
        syscall::print("  RAM free   ");
        syscall::print_dec_u64(free_mib);
        syscall::print(" MiB (pressure ");
        match health.memory_pressure {
            2 => syscall::print("critical"),
            1 => syscall::print("warning"),
            _ => syscall::print("normal"),
        }
        syscall::print(")\r\n");
    }
    let mut tasks = [EMPTY_TASK; TASK_LIST_CAPACITY];
    let count = syscall::task_list(&mut tasks).unwrap_or(0);
    let (mut running, mut ready, mut sleeping, mut blocked, mut frozen, mut stopped, mut dead) =
        (0_u64, 0_u64, 0_u64, 0_u64, 0_u64, 0_u64, 0_u64);
    for task in &tasks[..count] {
        match task.state {
            1 => ready += 1,
            2 => running += 1,
            3 | 5 => sleeping += 1,
            4 => blocked += 1,
            6 => dead += 1,
            7 => stopped += 1,
            8 => frozen += 1,
            _ => {}
        }
    }
    syscall::print("  tasks      run ");
    syscall::print_dec_u64(running);
    syscall::print(" ready ");
    syscall::print_dec_u64(ready);
    syscall::print(" sleep ");
    syscall::print_dec_u64(sleeping);
    syscall::print(" blocked ");
    syscall::print_dec_u64(blocked);
    syscall::print(" frozen ");
    syscall::print_dec_u64(frozen);
    syscall::print(" stopped ");
    syscall::print_dec_u64(stopped);
    syscall::print(" dead ");
    syscall::print_dec_u64(dead);
    syscall::print("\r\n");
    if let Some(stats) = syscall::pm_stats() {
        syscall::print("  events     froze ");
        syscall::print_dec_u64(stats.freeze_events);
        syscall::print(" thawed ");
        syscall::print_dec_u64(stats.thaw_events);
        syscall::print(" killed ");
        syscall::print_dec_u64(stats.kill_events);
        syscall::print("\r\n");
    }
    if frozen + stopped > 0 {
        syscall::print("  suspended  ");
        let mut first = true;
        for task in &tasks[..count] {
            if task.state != 7 && task.state != 8 {
                continue;
            }
            if !first {
                syscall::print(", ");
            }
            first = false;
            syscall::print_dec_u64(task.id);
            syscall::print(":");
            syscall::print(program_name(task.program).trim_end());
        }
        syscall::print("\r\n");
    }
}

/// `chimera battlevel` (also `-battlevel`): the battery percentage `chimera`
/// published to the kernel, printed on its own line. This is the shell's view
/// of the same snapshot `dragon` reads; it never talks to hardware itself.
pub(super) fn chimera_command(topic: Option<&str>) {
    let topic = topic.map(|word| word.trim_start_matches('-'));
    match topic {
        Some("battlevel") => {
            syscall::print("\r\nchimera battlevel - ");
            match syscall::power_info() {
                Some(info) if info.battery_status != syscall::BATTERY_ABSENT => {
                    syscall::print_dec_u64(u64::from(info.battery_percent));
                    syscall::print("%\r\n");
                }
                Some(_) => syscall::print("absent\r\n"),
                None => syscall::print("unavailable\r\n"),
            }
        }
        _ => syscall::print("usage: chimera battlevel\r\n"),
    }
}

fn battery_name(status: u32) -> &'static str {
    match status {
        syscall::BATTERY_CHARGING => "charging",
        syscall::BATTERY_DISCHARGING => "discharging",
        syscall::BATTERY_FULL => "full",
        syscall::BATTERY_ABSENT => "absent",
        _ => "unknown",
    }
}

fn charger_name(kind: u32) -> &'static str {
    match kind {
        syscall::CHARGER_SDP => "USB SDP",
        syscall::CHARGER_DCP => "USB DCP",
        syscall::CHARGER_CDP => "USB CDP",
        syscall::CHARGER_PD => "USB-PD",
        syscall::CHARGER_WIRELESS => "wireless",
        _ => "none",
    }
}

fn charge_name(mode: u32) -> &'static str {
    match mode {
        syscall::CHARGE_TRICKLE => "trickle",
        syscall::CHARGE_SLOW => "slow",
        syscall::CHARGE_NORMAL => "normal",
        syscall::CHARGE_FAST => "fast",
        _ => "off",
    }
}

/// `svc restart <name>`: asks silverd to restart one supervised service.
/// The supervisor owns the child capabilities, so the shell cannot kill and
/// respawn a service without bypassing the restart policy.
#[cfg(feature = "android-personality")]
const SERVICE_NAMES: [&str; 9] = [
    "scout",
    "net_driver",
    "net_server",
    "howl",
    "howler",
    "android_init",
    "android_echo",
    "android_probe",
    "binderd",
];
#[cfg(not(feature = "android-personality"))]
const SERVICE_NAMES: [&str; 5] = ["scout", "net_driver", "net_server", "howl", "howler"];

pub(super) fn svc_command(action: Option<&str>, name: Option<&str>) {
    if action.is_none() {
        svc_status();
        return;
    }
    if action != Some("restart") {
        syscall::print("usage: svc restart <name>\r\n");
        return;
    }
    let Some(name) = name else {
        syscall::print("usage: svc restart <name>\r\n");
        return;
    };
    if !SERVICE_NAMES.iter().any(|service| *service == name) {
        syscall::print("svc: unknown service '");
        syscall::print(name);
        syscall::print("'\r\n");
        return;
    }
    let Some(supervisor) = find_task_id(syscall::PROGRAM_SILVERD) else {
        syscall::print("svc: silverd is not running\r\n");
        return;
    };

    const SVC_RESTART: u8 = 0xF1;
    let mut payload = [0_u8; ipc::PAYLOAD_SIZE];
    payload[0] = SVC_RESTART;
    let bytes = name.as_bytes();
    let length = bytes.len().min(payload.len() - 1);
    payload[1..1 + length].copy_from_slice(&bytes[..length]);
    if syscall::send(supervisor, &ipc::Message::new(0, &payload)) {
        syscall::print("svc: restart '");
        syscall::print(name);
        syscall::print("' requested; run 'ps' in a second\r\n");
    } else {
        syscall::print("svc: supervisor mailbox is unavailable\r\n");
    }
}

/// `svc`: prints the supervisor's own view of its services. The supervisor is
/// the authority: `ps` shows scheduler states, this shows supervised liveness
/// and how often each service was restarted.
fn svc_status() {
    let Some(supervisor) = find_task_id(syscall::PROGRAM_SILVERD) else {
        syscall::print("svc: silverd is not running\r\n");
        return;
    };
    const SVC_STATUS: u8 = 0xF2;
    let mut request = [0_u8; ipc::PAYLOAD_SIZE];
    request[0] = SVC_STATUS;
    if !syscall::send(supervisor, &ipc::Message::new(0, &request)) {
        syscall::print("svc: supervisor mailbox is unavailable\r\n");
        return;
    }
    // Same bounded-wait pattern as the other driver replies: discard unrelated
    // traffic, give up when the deadline expires.
    let deadline = syscall::uptime_ticks().saturating_add(RESPONSE_TIMEOUT_TICKS);
    let mut reply = ipc::Message::new(0, &[]);
    let payload = loop {
        if !syscall::task_alive(supervisor) {
            syscall::print("svc: supervisor exited\r\n");
            return;
        }
        match syscall::receive_timeout(&mut reply, RESPONSE_POLL_TICKS) {
            Ok(()) if reply.sender == supervisor && reply.payload[0] == SVC_STATUS => {
                break reply.payload
            }
            Err(_) if syscall::uptime_ticks() >= deadline => {
                syscall::print("svc: no supervisor reply\r\n");
                return;
            }
            _ => {}
        }
    };
    for (index, name) in SERVICE_NAMES.iter().enumerate() {
        let running = payload[1 + index] != 0;
        let restarts = payload[1 + 5 + index];
        syscall::print(name);
        for _ in 0..(11usize.saturating_sub(name.len())) {
            syscall::print(" ");
        }
        if running {
            syscall::print("running  restarts ");
        } else {
            syscall::print("down     restarts ");
        }
        syscall::print_dec_u64(u64::from(restarts));
        syscall::print("\r\n");
    }
}

pub(super) fn wait_task(cap_id: Option<&str>) {
    let Some(cap_id) = cap_id.and_then(parse_number) else {
        syscall::print("Usage: wait <cap>\r\n");
        return;
    };
    if let Some(status) = syscall::wait(cap_id) {
        syscall::print("CapId=");
        syscall::print_dec_u64(cap_id);
        syscall::print(" exited with status ");
        syscall::print_dec_u64(status);
        syscall::print("\r\n");
    } else {
        syscall::print("wait: unknown capability or status already consumed\r\n");
    }
}

pub(super) fn show_health() {
    let Some(info) = syscall::health_info() else {
        syscall::print("health: unavailable\r\n");
        return;
    };
    let used_pages = info.total_pages.saturating_sub(info.free_pages);
    let used_kib = used_pages.saturating_mul(4);
    syscall::print("WerewolfOS health v");
    syscall::print_dec_u64(info.version);
    syscall::print("\r\n");
    syscall::print("  frames: used ");
    syscall::print_dec_u64(used_pages);
    syscall::print(" / ");
    syscall::print_dec_u64(info.total_pages);
    syscall::print(" (");
    syscall::print_dec_u64(used_kib);
    syscall::print(" KiB)\r\n");
    syscall::print("  tasks:  live ");
    syscall::print_dec_u64(info.live_tasks);
    syscall::print(" zombie ");
    syscall::print_dec_u64(info.zombies);
    syscall::print("\r\n");
    syscall::print("  files:  open ");
    syscall::print_dec_u64(info.open_files);
    syscall::print("\r\n");
    syscall::print("  heap:   used ");
    syscall::print_dec_u64(info.kernel_heap_used / 1024);
    syscall::print(" / ");
    syscall::print_dec_u64(info.kernel_heap_total / 1024);
    syscall::print(" KiB (free ");
    syscall::print_dec_u64(info.kernel_heap_free / 1024);
    syscall::print(" KiB)\r\n");
    syscall::print("  memory: ");
    match info.memory_pressure {
        1 => syscall::print("warning"),
        2 => syscall::print("critical"),
        _ => syscall::print("normal"),
    }
    syscall::print("\r\n");
    syscall::print("  dma:    leaked ");
    syscall::print_dec_u64(info.dma_leaked_pages);
    syscall::print(" quarantined ");
    syscall::print_dec_u64(info.dma_quarantined_pages);
    syscall::print("\r\n  uptime: ");
    syscall::print_dec_u64(info.uptime_ticks);
    syscall::print(" ticks\r\n");
}

pub(super) fn show_tasks() {
    let mut tasks = [EMPTY_TASK; TASK_LIST_CAPACITY];
    let Some(count) = syscall::task_list(&mut tasks) else {
        syscall::print("Could not read the task list.\r\n");
        return;
    };

    syscall::print("ID  PROGRAM      ARG  STATE\r\n");
    for task in &tasks[..count] {
        syscall::print_dec_u64(task.id);
        syscall::print("   ");
        syscall::print(program_name(task.program));
        syscall::print("  ");
        syscall::print_dec_u64(task.argument);
        syscall::print("    ");
        syscall::print(state_name(task.state));
        syscall::print("\r\n");
    }
}

pub(super) fn program_name(program: u64) -> &'static str {
    match program {
        syscall::PROGRAM_DEMO => "demo        ",
        syscall::PROGRAM_SILVERD => "silverd     ",
        syscall::PROGRAM_SCOUT => "scout       ",
        syscall::PROGRAM_HOWL => "howl        ",
        syscall::PROGRAM_HOWLER => "howler      ",
        syscall::PROGRAM_LS => "ls          ",
        syscall::PROGRAM_CAT => "cat         ",
        syscall::PROGRAM_ECHO => "echo        ",
        syscall::PROGRAM_SAY => "say         ",
        syscall::PROGRAM_SL => "sl          ",
        syscall::PROGRAM_UTILS => "utils       ",
        syscall::PROGRAM_NET_DRIVER => "net_driver  ",
        syscall::PROGRAM_NET_SERVER => "net_server  ",
        syscall::PROGRAM_ANDROID_INIT => "android_init",
        syscall::PROGRAM_ANDROID_ECHO => "android_echo",
        syscall::PROGRAM_ANDROID_PROBE => "android_probe",
        syscall::PROGRAM_BINDERD => "binderd     ",
        syscall::PROGRAM_DRAGON => "dragon      ",
        syscall::PROGRAM_CHIMERA => "chimera     ",
        syscall::PROGRAM_DYNAMIC => "elf         ",
        _ => "kernel      ",
    }
}

pub(super) fn state_name(state: u64) -> &'static str {
    match state {
        1 => "ready",
        2 => "running",
        3 => "sleeping",
        4 => "blocked",
        5 => "blocked-timeout",
        6 => "dead",
        7 => "stopped",
        8 => "frozen",
        _ => "unknown",
    }
}

/// Hands a hand-spawned driver the rights the kernel does not grant by itself.
///
/// `CapTable::grant` requires the caller (the shell) to hold the right it passes
/// on, so only `CAP_MMIO` is delegated here — that is the entry `silvershell`
/// receives. `CAP_PCI` is granted by the kernel at spawn time for the block
/// driver and is deliberately not held by the shell.
///
/// Spawning still succeeds when the grant fails; the task simply runs without
/// device access, which is a diagnosable state rather than a silent one.
pub(super) fn grant_device_rights(cap_id: u64, task_id: u64, program: u64) {
    let rights = match program {
        syscall::PROGRAM_NET_DRIVER | syscall::PROGRAM_NET_SERVER => syscall::CAP_MMIO,
        // Power daemons publish measurements and request charge rates; the
        // kernel accepts either only from a holder of global CAP_POWER.
        syscall::PROGRAM_DRAGON => syscall::CAP_POWER | syscall::CAP_POLICY,
        syscall::PROGRAM_CHIMERA => syscall::CAP_POWER,
        _ => return,
    };
    // Recipient must be the task ID: the CapId only names the shell's own entry
    // for that task, and the kernel resolves recipients by task ID.
    if !syscall::cap_grant(cap_id, task_id, rights) {
        syscall::print("Spawned, but the capability grant failed: the task runs unprivileged.\r\n");
    }
}

/// `secprobe <grant_foreign|dma_cross_read>`: native M2 capability
/// regressions. The probe binary has no initial rights, so a caller that
/// cannot delegate CAP_MMIO cannot turn it into a mapping proxy. The shell
/// is the trusted control plane and holds CAP_MMIO itself; it grants the
/// right to its own child for the run and gives it the foreground console.
pub(super) fn secprobe_command(test: Option<&str>) {
    let mode = match test {
        None => 0,
        Some("grant_foreign") => 1,
        Some("dma_cross_read") => 2,
        Some("mailbox_quota") => 3,
        Some("dma_region_confine") => 4,
        Some("irq_orphan") => 5,
        Some("mmio_range_confine") => 6,
        Some(_) => {
            syscall::print(
                "usage: secprobe <grant_foreign|dma_cross_read|mailbox_quota|dma_region_confine|irq_orphan|mmio_range_confine>\r\n",
            );
            return;
        }
    };
    let Some(cap_id) = syscall::spawn(syscall::PROGRAM_SECPROBE, mode) else {
        syscall::print("secprobe: cannot start the probe\r\n");
        return;
    };
    let Some(task_id) = syscall::cap_get_task_id(cap_id) else {
        let _ = syscall::kill(cap_id);
        syscall::print("secprobe: cannot resolve the probe task\r\n");
        return;
    };
    // Only the IRQ probe needs CAP_IRQ; everything else gets just CAP_MMIO.
    let rights = if mode == 5 {
        syscall::CAP_MMIO | syscall::CAP_IRQ
    } else {
        syscall::CAP_MMIO
    };
    if !syscall::cap_grant(cap_id, task_id, rights) {
        let _ = syscall::kill(cap_id);
        let _ = syscall::wait(cap_id);
        syscall::print("secprobe: capability grant failed\r\n");
        return;
    }
    // Device MMIO is region-scoped now. The IRQ and range probes map the GIC
    // distributor, so delegate exactly that range (the shell owns it as a
    // trusted control-plane capability; this is not ambient CAP_MMIO).
    if (mode == 5 || mode == 6)
        && !syscall::mmio_grant(task_id, GICD_BASE, GICD_SIZE)
    {
        let _ = syscall::kill(cap_id);
        let _ = syscall::wait(cap_id);
        syscall::print("secprobe: GIC range grant failed\r\n");
        return;
    }
    if !syscall::console_set(cap_id) {
        let _ = syscall::kill(cap_id);
        let _ = syscall::wait(cap_id);
        syscall::print("secprobe: cannot assign the console\r\n");
        return;
    }
    // Release the probe only after both the capability and the console are in
    // place: the child may have been scheduled on another CPU immediately
    // after spawn, and allocating DMA before the grant would fail the run.
    if !syscall::send(
        task_id,
        &ipc::Message::new(0, &0x5343_u64.to_le_bytes()),
    ) {
        let _ = syscall::kill(cap_id);
        let _ = syscall::wait(cap_id);
        syscall::print("secprobe: could not release the probe\r\n");
        return;
    }
    match syscall::wait_event(cap_id) {
        Some(syscall::WaitEvent::Exited(0)) => {}
        Some(syscall::WaitEvent::Exited(status)) => {
            syscall::print("secprobe: exit status ");
            syscall::print_dec_u64(status);
            syscall::print("\r\n");
        }
        Some(syscall::WaitEvent::Stopped) => syscall::print("secprobe: stopped\r\n"),
        None => syscall::print("secprobe: wait failed\r\n"),
    }
}

// ---------------------------------------------------------------------------
// Reaping fire-and-forget spawns
// ---------------------------------------------------------------------------

/// Cap handles of `spawn`/`bg` children whose exit nobody waits for.
///
/// The kernel keeps an exited task as a zombie record until its parent reaps
/// it (capped at 64, oldest statuses dropped), so eight `spawn` commands used to
/// leave `health` reporting `zombie 8` and `ps` listing dead tasks. The shell
/// now remembers the handles it did not wait for and reaps them here, without
/// ever blocking: a task that is still alive is skipped.
///
/// `static mut` matches the rest of this single-threaded program (see
/// `NET_WINDOW`); the shell runs on one task and nothing here is re-entered.
const UNREAPED_CAPACITY: usize = 16;

static mut UNREAPED: [(u64, u64); UNREAPED_CAPACITY] = [(0, 0); UNREAPED_CAPACITY];

static mut UNREAPED_NEXT: usize = 0;

pub(super) fn remember_unreaped(cap_id: u64) {
    let Some(task_id) = syscall::cap_get_task_id(cap_id) else {
        return;
    };
    unsafe {
        UNREAPED[UNREAPED_NEXT % UNREAPED_CAPACITY] = (cap_id, task_id);
        UNREAPED_NEXT = UNREAPED_NEXT.wrapping_add(1);
    }
}

pub(super) fn reap_unreaped() {
    unsafe {
        for slot in UNREAPED.iter_mut() {
            if slot.1 == 0 || syscall::task_alive(slot.1) {
                continue;
            }
            let _ = syscall::wait(slot.0);
            *slot = (0, 0);
        }
    }
}

/// `spawn <program> [arg|text]` / `bg <program> [arg|text]`.
///
/// `spawn` hands the console to the child and returns without waiting (the
/// console returns to the shell when the child exits); `bg` keeps it. That is
/// the difference the help text always promised but the old code did not
/// implement: both verbs ran the identical fire-and-forget spawn.
///
/// The argument used to have to be a decimal integer, so `spawn ls /sfs` and
/// `spawn cat /sfs/readme.txt` were rejected with "Argument must be a
/// non-negative decimal integer." A decimal argument still selects the numeric
/// form (programs like `howler` take an INTID); anything else is passed to the
/// child as its argument string.
/// `spawn`/`bg <program> [rest of line]`: everything after the program name is
/// one argument string, so `bg utils seq 100000` reaches the utility intact.
pub(super) fn spawn_command(command: &str, background: bool) {
    let mut parts = command.splitn(3, char::is_whitespace);
    let _verb = parts.next();
    let program = parts.next();
    let argument = parts.next().map(str::trim).filter(|s| !s.is_empty());
    spawn_program(program, argument, background);
}

pub(super) fn spawn_program(program: Option<&str>, argument: Option<&str>, background: bool) {
    let Some(program) = program else {
        syscall::print(
            "Usage: spawn <demo|silverd|scout|howl|howler|ls|cat|echo|say|sl|utils|wolfser|net_driver|net_server|dragon|chimera> [arg]\r\n",
        );
        return;
    };
    let program = match program {
        "demo" => syscall::PROGRAM_DEMO,
        "silverd" => syscall::PROGRAM_SILVERD,
        "scout" => syscall::PROGRAM_SCOUT,
        "howl" => syscall::PROGRAM_HOWL,
        "howler" => syscall::PROGRAM_HOWLER,
        "ls" => syscall::PROGRAM_LS,
        "cat" => syscall::PROGRAM_CAT,
        "echo" => syscall::PROGRAM_ECHO,
        "say" => syscall::PROGRAM_SAY,
        "sl" => syscall::PROGRAM_SL,
        "utils" => syscall::PROGRAM_UTILS,
        "dragon" => syscall::PROGRAM_DRAGON,
        "chimera" => syscall::PROGRAM_CHIMERA,
        "wolfser" | "browser" => syscall::PROGRAM_WOLFSER,
        "net_driver" => syscall::PROGRAM_NET_DRIVER,
        "net_server" => syscall::PROGRAM_NET_SERVER,
        #[cfg(feature = "android-personality")]
        "android_init" => syscall::PROGRAM_ANDROID_INIT,
        #[cfg(feature = "android-personality")]
        "android_echo" => syscall::PROGRAM_ANDROID_ECHO,
        #[cfg(feature = "android-personality")]
        "android_probe" => syscall::PROGRAM_ANDROID_PROBE,
        _ => {
            syscall::print("Unknown program. See 'help' for the program list.\r\n");
            return;
        }
    };
    let numeric = argument.and_then(parse_number);
    let text_argument = argument.filter(|_| numeric.is_none());
    let numeric = numeric.unwrap_or(0);

    let cap_id = match (background, text_argument) {
        (true, Some(text)) => syscall::spawn_with_args(program, numeric, text),
        (true, None) => syscall::spawn(program, numeric),
        (false, Some(text)) => syscall::spawn_with_args_console(program, numeric, text),
        (false, None) => syscall::spawn_with_args_console(program, numeric, ""),
    };
    if let Some(cap_id) = cap_id {
        if let Some(id) = syscall::cap_get_task_id(cap_id) {
            grant_device_rights(cap_id, id, program);
            remember_unreaped(cap_id);
            let mut line = syscall::Line::new();
            line.str("Spawned task ID=").dec(id);
            line.str(" CapId=").dec(cap_id).str("\r\n");
            line.emit();
        } else {
            syscall::print("Spawned, but could not resolve CapId.\r\n");
        }
    } else {
        syscall::print("Spawn failed.\r\n");
    }
}

pub(super) fn parse_number(text: &str) -> Option<u64> {
    if text.is_empty() {
        return None;
    }
    let mut value = 0_u64;
    for byte in text.bytes() {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(u64::from(byte - b'0'))?;
    }
    Some(value)
}
