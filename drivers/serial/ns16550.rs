//! Minimal NS16550A console for host-emulated platforms (crosvm `virt`,
//! QEMU `virt` with a 16550, and any tree that names `ns16550a`).
//!
//! Output only: the kernel console is a single writer and the boot path does
//! not need RX yet. Register layout is the classic 8250 one, with 8-bit
//! registers at byte offsets from the base.

use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Physical base of the 16550 this boot drives; zero means "not bound".
static BASE_PA: AtomicU64 = AtomicU64::new(0);
static READY: AtomicBool = AtomicBool::new(false);

const THR: usize = 0; // transmit holding (write) / receive buffer (read)
const IER: usize = 1;
const FCR: usize = 2;
const LCR: usize = 3;
const MCR: usize = 4;
const LSR: usize = 5;

const LSR_THRE: u8 = 0x20;

#[inline]
fn read(base: usize, offset: usize) -> u8 {
    unsafe { read_volatile((base + offset) as *const u8) }
}

#[inline]
fn write(base: usize, offset: usize, value: u8) {
    unsafe { write_volatile((base + offset) as *mut u8, value) }
}

pub fn physical_base() -> u64 {
    BASE_PA.load(Ordering::Acquire)
}

/// Binds the driver. Baud configuration is left to the emulator/host: the
/// divisor is irrelevant for a host-emulated UART and touching DLAB risks
/// redirecting THR writes into the divisor latch if a loader left it set.
pub fn init_at(base_phys: u64) {
    if base_phys == 0 {
        READY.store(false, Ordering::Release);
        BASE_PA.store(0, Ordering::Release);
        return;
    }
    BASE_PA.store(base_phys, Ordering::Release);
    let base = crate::memory::phys_to_virt(base_phys as usize);
    write(base, IER, 0x00); // no interrupts: polled console
    write(base, LCR, 0x03); // 8 data bits, no parity, one stop; DLAB clear
    write(base, FCR, 0x07); // enable + clear both FIFOs
    write(base, MCR, 0x03); // DTR + RTS
    READY.store(true, Ordering::Release);
}

pub fn write_byte(byte: u8) {
    if !READY.load(Ordering::Acquire) {
        return;
    }
    let base = crate::memory::phys_to_virt(BASE_PA.load(Ordering::Relaxed) as usize);
    // Bounded wait: a dead emulator must not hang the console forever, but
    // 100 polls is too short for a busy host backend and silently drops most
    // of a boot log. 10k keeps the console lossless in practice.
    for _ in 0..10_000 {
        if read(base, LSR) & LSR_THRE != 0 {
            break;
        }
    }
    write(base, THR, byte);
}

pub fn write_str(message: &str) {
    for byte in message.bytes() {
        write_byte(byte);
    }
}

pub fn write_bytes(bytes: &[u8]) {
    for byte in bytes {
        write_byte(*byte);
    }
}
