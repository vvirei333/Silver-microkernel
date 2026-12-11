//! Power and energy policy interface.
//!
//! The kernel owns **mechanism and the last authenticated report**; the policy
//! lives in EL0 (`dragon`). Nothing here knows a battery chemistry, a charger
//! topology, a fuel-gauge register or a vendor GPIO: a charger/battery driver
//! proves the device through the ordinary MMIO/IRQ capabilities, reads it, and
//! reports numbers with `SYS_POWER_REPORT`. `dragon` decides when to suspend,
//! which charge rate to request and which task to freeze under pressure.
//!
//! The split mirrors the rest of Silver: the privileged layer dispatches
//! resources and enforces limits, the personality decides policy. A Darwin or
//! Android power daemon can replace `dragon` without touching the kernel.
//!
//! Levels:
//! * [`STATE_ACTIVE`]   – normal scheduling;
//! * [`STATE_IDLE`]     – all CPUs idle, shallow WFI;
//! * [`STATE_STANDBY`]  – APs parked, boot CPU in WFI until an interrupt;
//! * deep suspend is a separate, explicit `PSCI SYSTEM_SUSPEND` call that the
//!   firmware may refuse; it is never entered implicitly.
//!
//! Charge rates are a *request*: `charge_limit_ua` is the ceiling policy
//! selected, while `input_limit_ua` is what the charger/cable actually
//! negotiated (SDP/DCP/PD). The kernel checks ranges, never hardware.

use core::sync::atomic::{AtomicU32, AtomicU8, Ordering};

use crate::smp::SpinLock;

pub const STATE_ACTIVE: u8 = 0;
pub const STATE_IDLE: u8 = 1;
pub const STATE_STANDBY: u8 = 2;
pub const STATE_SUSPENDING: u8 = 3;

pub const CHARGE_OFF: u32 = 0;
pub const CHARGE_TRICKLE: u32 = 1;
pub const CHARGE_SLOW: u32 = 2;
pub const CHARGE_NORMAL: u32 = 3;
pub const CHARGE_FAST: u32 = 4;
pub const CHARGE_MAX: u32 = CHARGE_FAST;

/// Kernel-set report flags occupy the top bits; the low bits belong to the
/// driver. `THERMAL_RANGE` means the reported temperature is physically
/// implausible and policy must not trust it.
pub const FLAG_THERMAL_RANGE: u32 = 1 << 31;
const THERMAL_MIN_C: i32 = -40;
const THERMAL_MAX_C: i32 = 125;

/// Battery status codes shared with userspace (`0` unknown).
pub const BATTERY_UNKNOWN: u32 = 0;
pub const BATTERY_CHARGING: u32 = 1;
pub const BATTERY_DISCHARGING: u32 = 2;
pub const BATTERY_FULL: u32 = 3;
pub const BATTERY_ABSENT: u32 = 4;

/// Charger/cable classes reported by the port driver (USB Type-C CC, PD
/// contract, wireless). The kernel treats them as opaque numbers.
pub const CHARGER_NONE: u32 = 0;
pub const CHARGER_SDP: u32 = 1;
pub const CHARGER_DCP: u32 = 2;
pub const CHARGER_CDP: u32 = 3;
pub const CHARGER_PD: u32 = 4;
pub const CHARGER_WIRELESS: u32 = 5;

/// Report a charger/battery driver sends. Every field is a measurement or a
/// negotiated value; policy never writes here.
#[repr(C)]
#[derive(Copy, Clone, Default)]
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

/// Snapshot returned by `SYS_POWER_INFO`: the report above plus the state and
/// policy fields the kernel currently holds.
#[repr(C)]
#[derive(Copy, Clone, Default)]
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

static STATE: AtomicU8 = AtomicU8::new(STATE_ACTIVE);
static CHARGE_MODE: AtomicU32 = AtomicU32::new(CHARGE_OFF);
static REPORT: SpinLock<PowerReport> = SpinLock::new(PowerReport {
    battery_percent: 0,
    status: BATTERY_UNKNOWN,
    charger_type: CHARGER_NONE,
    input_present: 0,
    input_limit_ua: 0,
    battery_uv: 0,
    thermal_c: 0,
    flags: 0,
});

/// Requested ceiling for each mode, in microamps. These are policy defaults,
/// not hardware truth: the charger driver still clamps to what the cable and
/// the fuel gauge allow, and `dragon` may lower them for thermal reasons.
pub fn mode_limit_ua(mode: u32) -> u32 {
    match mode {
        CHARGE_OFF => 0,
        CHARGE_TRICKLE => 100_000,
        CHARGE_SLOW => 500_000,
        CHARGE_NORMAL => 1_500_000,
        CHARGE_FAST => 3_000_000,
        _ => 0,
    }
}

pub fn state() -> u8 {
    STATE.load(Ordering::Acquire)
}

pub fn set_state(next: u8) {
    STATE.store(next, Ordering::Release);
}

/// Stores a fresh driver report. Percent is clamped to 100 and the input limit
/// to 3 A; an out-of-range temperature is accepted but flagged, so a broken
/// driver cannot make `dragon` believe an impossible battery state.
pub fn store_report(report: PowerReport) {
    let mut report = report;
    report.battery_percent = report.battery_percent.min(100);
    report.input_limit_ua = report.input_limit_ua.min(3_000_000);
    report.input_present = u32::from(report.input_present != 0);
    report.flags &= !FLAG_THERMAL_RANGE;
    if !(THERMAL_MIN_C..=THERMAL_MAX_C).contains(&report.thermal_c) {
        report.flags |= FLAG_THERMAL_RANGE;
    }
    *REPORT.lock() = report;
}

/// Sets the requested charge rate. The mode is clamped, not rejected: a policy
/// daemon asking for an unknown rate gets the highest known one instead of a
/// silent no-op.
pub fn set_charge_mode(mode: u32) -> u32 {
    let mode = mode.min(CHARGE_MAX);
    CHARGE_MODE.store(mode, Ordering::Release);
    mode
}

pub fn charge_mode() -> u32 {
    CHARGE_MODE.load(Ordering::Acquire)
}

/// Current snapshot. The pressure level is supplied by the caller because the
/// allocator policy lives in `frame_allocator`, not here.
pub fn info(memory_pressure: u32) -> PowerInfo {
    let report = *REPORT.lock();
    let mode = charge_mode();
    PowerInfo {
        state: u32::from(state()),
        battery_percent: report.battery_percent,
        battery_status: report.status,
        charger_type: report.charger_type,
        input_present: report.input_present,
        input_limit_ua: report.input_limit_ua,
        battery_uv: report.battery_uv,
        thermal_c: report.thermal_c,
        charge_mode: mode,
        // The requested ceiling can never exceed what the port negotiated.
        charge_limit_ua: mode_limit_ua(mode).min(report.input_limit_ua),
        memory_pressure,
        flags: report.flags,
    }
}

/// Shallow standby: park every other CPU, then WFI on the caller until the
/// next interrupt. This is a real mechanism (it stops AP scheduling and drops
/// the boot CPU into a low-power wait) but not a full system suspend: devices
/// stay powered and wake sources stay armed. A full `PSCI SYSTEM_SUSPEND`
/// requires per-CPU save/restore and is entered only explicitly.
///
/// Must be called with the kernel lock held; `quiesce_begin` enforces that.
pub fn standby_shallow() -> u64 {
    set_state(STATE_STANDBY);
    let parked = crate::smp::quiesce_begin();
    if parked {
        unsafe {
            core::arch::asm!("wfi", options(nomem, nostack, preserves_flags));
        }
        crate::smp::quiesce_end();
    }
    set_state(STATE_ACTIVE);
    if parked {
        0
    } else {
        // Fail closed: peers did not acknowledge, nothing was slept.
        1
    }
}
