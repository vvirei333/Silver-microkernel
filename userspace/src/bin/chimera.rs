//! `chimera` — battery chemistry, thermal modelling and charger relay.
//!
//! A charger/fuel-gauge driver owns the hardware (I2C/GPIO/IRQ through the
//! ordinary capability path) and sends raw measurements here. `chimera` is the
//! only task expected to turn them into the kernel's power snapshot with
//! `SYS_POWER_REPORT`; `dragon` reads that snapshot and decides policy.
//!
//! Wire format (one NUL-terminated ASCII line per message), intentionally a
//! skeleton so a real driver can replace the source without an ABI change:
//!
//! `batt <percent> <status> <charger> <present> <input_ua> <uv> <temp_c> <flags>`
//!
//! `temp_c` may be negative. Unknown/garbled lines are ignored, never guessed:
//! a wrong battery number is worse than a stale one.

#![no_std]
#![no_main]

#[path = "../ipc.rs"]
mod ipc;
#[path = "../syscall.rs"]
mod syscall;

use core::panic::PanicInfo;

const POLL_TICKS: u64 = 25;

#[no_mangle]
#[link_section = ".text._start"]
pub extern "C" fn _start(_supervisor: u64) -> ! {
    let _ = syscall::register("chimera");
    let mut message = ipc::Message::new(0, b"");
    let mut announced = false;
    loop {
        match syscall::receive_timeout(&mut message, POLL_TICKS) {
            Ok(()) => {
                if let Some(report) = parse_report(message.text()) {
                    if syscall::power_report(&report) && !announced {
                        announced = true;
                        syscall::print("chimera: charger report accepted\r\n");
                    }
                }
            }
            Err(syscall::ReceiveError::Timeout) => {}
            Err(syscall::ReceiveError::Failed) => syscall::sleep(1),
        }
    }
}

/// Parses the measurement line. Returns `None` on any missing or malformed
/// field so a partial report can never overwrite a good one.
fn parse_report(text: &[u8]) -> Option<syscall::PowerReport> {
    let mut it = text.split(|byte| *byte == b' ');
    if it.next()? != b"batt".as_slice() {
        return None;
    }
    Some(syscall::PowerReport {
        battery_percent: number(it.next()?)?,
        status: number(it.next()?)?,
        charger_type: number(it.next()?)?,
        input_present: number(it.next()?)?,
        input_limit_ua: number(it.next()?)?,
        battery_uv: number(it.next()?)?,
        thermal_c: signed(it.next()?)?,
        flags: number(it.next()?)?,
    })
}

fn number(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return None;
    }
    let mut value: u32 = 0;
    for byte in bytes {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(u32::from(byte - b'0'))?;
    }
    Some(value)
}

fn signed(bytes: &[u8]) -> Option<i32> {
    if let Some(rest) = bytes.strip_prefix(b"-") {
        let magnitude = number(rest)?;
        return i32::try_from(magnitude).ok().map(|value| -value);
    }
    i32::try_from(number(bytes)?).ok()
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    loop {
        unsafe { core::arch::asm!("wfe", options(nomem, nostack)) };
    }
}
