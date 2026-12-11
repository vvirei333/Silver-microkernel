//! `dragon` — power, energy and memory-pressure policy daemon.
//!
//! The kernel exposes mechanism (`SYS_POWER_*`, freeze/thaw); this EL0 task
//! owns the *policy*: which charge rate to request, when to enter standby and
//! which background task to suspend under memory pressure. Battery chemistry,
//! thermal models and charger negotiation belong to `chimera`.
//!
//! The daemon listens on its mailbox for two commands so the shell can drive
//! the policy without bypassing it:
//!
//! * `reclaim` — run one victim-selection pass now;
//! * `thaw`    — release every task this daemon suspended.
//!
//! It also runs the same pass automatically when the frame allocator reports
//! critical pressure. Freezing needs the global `CAP_POLICY` privilege; the
//! supervisor grants it together with `CAP_POWER` at spawn.

#![no_std]
#![no_main]

#[path = "../ipc.rs"]
mod ipc;
#[path = "../syscall.rs"]
mod syscall;

use core::panic::PanicInfo;

const POLICY_TICK_MS: u64 = 2_000;
const POLL_TICKS: u64 = 25;
const MAX_VICTIMS: usize = 8;

const THERMAL_SLOW_C: i32 = 40;
const THERMAL_TRICKLE_C: i32 = 45;

const EMPTY_TASK: syscall::TaskInfo = syscall::TaskInfo {
    id: 0,
    state: 0,
    program: 0,
    argument: 0,
};

/// Only app-like programs are eligible. An allowlist, not a blocklist: kernel
/// tasks (`program == u64::MAX`), idle contexts, supervisors, shells, drivers
/// and the binder broker must never be suspended by a memory heuristic. A new
/// program has to be added here (or to the policy's manifest later) before
/// `dragon` may touch it.
fn eligible(program: u64) -> bool {
    matches!(
        program,
        syscall::PROGRAM_LS
            | syscall::PROGRAM_CAT
            | syscall::PROGRAM_ECHO
            | syscall::PROGRAM_SAY
            | syscall::PROGRAM_SL
            | syscall::PROGRAM_UTILS
            | syscall::PROGRAM_WOLFSER
            | syscall::PROGRAM_BIGDIR
            | syscall::PROGRAM_BIGFILE
            | syscall::PROGRAM_DYNAMIC
    )
}

struct Policy {
    victims: [u64; MAX_VICTIMS],
    count: usize,
    applied_mode: u32,
    ticks: u64,
}

#[no_mangle]
#[link_section = ".text._start"]
pub extern "C" fn _start(_supervisor: u64) -> ! {
    let _ = syscall::register("dragon");
    let mut policy = Policy {
        victims: [0; MAX_VICTIMS],
        count: 0,
        applied_mode: u32::MAX,
        ticks: 0,
    };
    let mut message = ipc::Message::new(0, b"");
    loop {
        match syscall::receive_timeout(&mut message, POLL_TICKS) {
            Ok(()) => match message.text() {
                b"reclaim" => policy.reclaim(),
                b"thaw" => policy.thaw_all(),
                _ => {}
            },
            Err(syscall::ReceiveError::Timeout) => {}
            Err(syscall::ReceiveError::Failed) => syscall::sleep(1),
        }

        policy.ticks = policy.ticks.wrapping_add(1);
        policy.charge_tick();
        if let Some(info) = syscall::power_info() {
            // Automatic reclaim only at critical pressure and only when this
            // daemon has not already suspended something. Thawing is left to
            // the supervisor/policy caller: an app that stays in the
            // background does not need to run again just because pressure
            // eased.
            if info.memory_pressure >= 2 && policy.count == 0 {
                policy.reclaim();
            }
        }
    }
}

impl Policy {
    fn charge_tick(&mut self) {
        if self.ticks % 8 != 0 {
            return;
        }
        let Some(info) = syscall::power_info() else {
            return;
        };
        let wanted = choose_charge(&info);
        if wanted != self.applied_mode {
            if let Some(effective) = syscall::power_charge(wanted) {
                self.applied_mode = effective;
            }
        }
    }

    /// One Jetsam pass: pick the newest non-protected, non-idle task that is
    /// runnable or waiting, and suspend it. Newest-first is a policy choice:
    /// background apps are spawned after the boot services.
    fn reclaim(&mut self) {
        if self.count >= MAX_VICTIMS {
            return;
        }
        let mut tasks = [EMPTY_TASK; 64];
        let Some(count) = syscall::task_list(&mut tasks) else {
            return;
        };
        let me = syscall::whoami();
        let mut victim = 0_u64;
        for task in &tasks[..count] {
            if task.id == me || task.id == 0 || !eligible(task.program) {
                continue;
            }
            // Ready/running/sleeping/blocked/blocked-timeout are candidates;
            // dead (6), stopped (7), frozen (8) are not.
            if !(1..=5).contains(&task.state) {
                continue;
            }
            if task.id > victim {
                victim = task.id;
            }
        }
        if victim != 0 && syscall::freeze_id(victim) {
            self.victims[self.count] = victim;
            self.count += 1;
        }
    }

    fn thaw_all(&mut self) {
        for slot in 0..self.count {
            let id = self.victims[slot];
            if id != 0 {
                let _ = syscall::thaw_id(id);
            }
        }
        self.count = 0;
    }
}

fn choose_charge(info: &syscall::PowerInfo) -> u32 {
    if info.input_present == 0 {
        return syscall::CHARGE_OFF;
    }
    if info.battery_status == syscall::BATTERY_FULL {
        return syscall::CHARGE_OFF;
    }
    if info.thermal_c >= THERMAL_TRICKLE_C {
        return syscall::CHARGE_TRICKLE;
    }
    if info.thermal_c >= THERMAL_SLOW_C {
        return syscall::CHARGE_SLOW;
    }
    match info.charger_type {
        syscall::CHARGER_PD | syscall::CHARGER_DCP | syscall::CHARGER_CDP
            if info.battery_percent < 80 =>
        {
            syscall::CHARGE_FAST
        }
        syscall::CHARGER_NONE => syscall::CHARGE_OFF,
        _ => syscall::CHARGE_NORMAL,
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    loop {
        unsafe { core::arch::asm!("wfe", options(nomem, nostack)) };
    }
}
