//! `dragon` — power, energy and memory-pressure policy daemon.
//!
//! The kernel exposes mechanism (`SYS_POWER_*`, `SYS_TASK_FREEZE/THAW`); this
//! EL0 task owns the *policy*: which charge rate to request, when to enter
//! standby, and which background task to suspend under memory pressure.
//! Battery chemistry, thermal models and charger negotiation belong to
//! `chimera`, which publishes measurements the kernel stores.
//!
//! The daemon is deliberately boring: a 2 s policy tick, no hardcoded device
//! addresses and no Android or Darwin vocabulary. A different personality can
//! replace this binary without touching the kernel.
//!
//! Jetsam note: freezing another task needs `CAP_FREEZE` over that task. In the
//! current image those handles live with the spawning supervisor; this skeleton
//! reports pressure and leaves the victim selection hook explicit rather than
//! pretending it can suspend arbitrary tasks.

#![no_std]
#![no_main]

#[path = "../ipc.rs"]
mod ipc;
#[path = "../syscall.rs"]
mod syscall;

use core::panic::PanicInfo;

const POLICY_TICK_MS: u64 = 2_000;

/// Temperature thresholds, in degrees Celsius. Policy constants live here, not
/// in the kernel: another personality may choose completely different ones.
const THERMAL_SLOW_C: i32 = 40;
const THERMAL_TRICKLE_C: i32 = 45;

#[no_mangle]
#[link_section = ".text._start"]
pub extern "C" fn _start(_supervisor: u64) -> ! {
    let _ = syscall::register("dragon");
    let mut applied_mode = u32::MAX;
    loop {
        if let Some(info) = syscall::power_info() {
            let wanted = choose_charge(&info);
            if wanted != applied_mode {
                if let Some(effective) = syscall::power_charge(wanted) {
                    applied_mode = effective;
                    syscall::print("dragon: charge=");
                    syscall::print(charge_name(effective));
                    syscall::print(" battery=");
                    syscall::print_dec_u64(u64::from(info.battery_percent));
                    syscall::print("% temp=");
                    print_temp(info.thermal_c);
                    syscall::print("C\r\n");
                }
            }
            if info.memory_pressure >= 2 {
                // Critical pressure: the policy hook. Victim selection needs
                // CAP_FREEZE handles (supervisor-owned); log the decision point
                // so a future supervisor-backed dragon can act on it.
                syscall::print("dragon: pressure critical, reclaim requested\r\n");
            }
        }
        syscall::sleep(POLICY_TICK_MS);
    }
}

/// Charge policy skeleton: never charge without input, stop at full, derate
/// with temperature, and prefer fast only when the cable can actually supply
/// it and the battery is not near full.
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

fn charge_name(mode: u32) -> &'static str {
    match mode {
        syscall::CHARGE_TRICKLE => "trickle",
        syscall::CHARGE_SLOW => "slow",
        syscall::CHARGE_NORMAL => "normal",
        syscall::CHARGE_FAST => "fast",
        _ => "off",
    }
}

fn print_temp(celsius: i32) {
    if celsius < 0 {
        syscall::print("-");
        syscall::print_dec_u64(celsius.unsigned_abs() as u64);
    } else {
        syscall::print_dec_u64(celsius as u64);
    }
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    loop {
        unsafe { core::arch::asm!("wfe", options(nomem, nostack)) };
    }
}
