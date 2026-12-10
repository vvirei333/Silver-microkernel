//! Minimal 8250/16550-compatible UART (polling transmitter).
//!
//! crosvm's `hardware=serial` exposes an 8250 to the guest and describes it in
//! the generated device tree as `ns16550a`. Silver only needs console output:
//! poll LSR.THRE and write THR. No interrupts, no baud programming (the VMM
//! already configured the line), no FIFO assumptions.

use core::sync::atomic::{AtomicU64, Ordering};

const THR: usize = 0;
const IER: usize = 1;
const LSR: usize = 5;
const LSR_DATA: u8 = 0x01;
const LSR_THRE: u8 = 0x20;
const TX_SPIN_LIMIT: u32 = 1_000_000;

static BASE: AtomicU64 = AtomicU64::new(0);

pub fn init_at(base: usize) {
    if base == 0 {
        return;
    }
    BASE.store(base as u64, Ordering::Release);
    unsafe {
        // Disable all UART interrupts: this driver polls.
        core::ptr::write_volatile((base as *mut u8).add(IER), 0);
    }
}

fn base() -> usize {
    BASE.load(Ordering::Acquire) as usize
}

fn read(index: usize) -> u8 {
    unsafe { core::ptr::read_volatile((base() as *const u8).add(index)) }
}

fn write(index: usize, value: u8) {
    unsafe { core::ptr::write_volatile((base() as *mut u8).add(index), value) };
}

pub fn write_byte(byte: u8) {
    if base() == 0 {
        return;
    }
    let mut spins = 0u32;
    while read(LSR) & LSR_THRE == 0 {
        spins += 1;
        if spins >= TX_SPIN_LIMIT {
            return;
        }
    }
    write(THR, byte);
}

pub fn write_str(message: &str) {
    for byte in message.bytes() {
        write_byte(byte);
    }
}

pub fn write_bytes(bytes: &[u8]) {
    for &byte in bytes {
        write_byte(byte);
    }
}

pub fn read_byte() -> Option<u8> {
    if base() == 0 || read(LSR) & LSR_DATA == 0 {
        return None;
    }
    Some(read(THR))
}

/// Polled console: interrupts are never enabled.
pub fn handle_irq() {}
