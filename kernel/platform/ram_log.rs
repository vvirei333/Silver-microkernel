//! RAM console: mirrors boot milestones into Android's pstore ramoops zone so
//! the log survives a crash reboot and can be read back from Linux.
//!
//! The reservation is owned by the bootloader and described by the live FDT
//! (`/reserved-memory/ramoops@...`). On the Redmi 10C it is at 0x5D00_0000.
//! The kernel selects the `pmsg` zone when the node publishes one, otherwise the
//! `console` zone, and writes a valid `persistent_ram` header (sig/start/size).
//! After the warm reset Android exposes the text through `/sys/fs/pstore/`.
//!
//! Every write is cleaned to the point of coherency: a reset must not leave
//! the text sitting dirty in a cache that the firmware discards.
//!
//! QEMU has no such reservation and would fault on the access, so the log is
//! disabled there; the UART is the emulator's debug channel.

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::memory::phys_to_virt;

/// `struct persistent_ram_header`: sig, start, size (u32 LE each).
const HEADER_SIZE: usize = 12;
/// PERSISTENT_RAM_SIG from pstore_ram.c.
const RAMOOPS_SIG: u32 = 0x4347_4239;

static BASE: AtomicUsize = AtomicUsize::new(0);
static SIZE: AtomicUsize = AtomicUsize::new(0);
static CURSOR: AtomicUsize = AtomicUsize::new(0);

/// Resets the selected zone header. Must run after the boot stub installed the
/// high-half alias; `phys_to_virt` reads through that alias.
pub fn init() {
    let Some((base, size)) = zone() else {
        return;
    };
    BASE.store(base, Ordering::Relaxed);
    SIZE.store(size, Ordering::Relaxed);
    CURSOR.store(0, Ordering::Relaxed);
    write_header(0);
    log("RAM LOG READY");
}

/// Selects the zone to write. Fog reads the live reservation; a missing or
/// malformed node means no log rather than a guessed physical address.
fn zone() -> Option<(usize, usize)> {
    #[cfg(all(feature = "fog", feature = "fog-ram-log"))]
    {
        let ramoops = crate::fog::info().ramoops?;
        let base = ramoops.region.start;
        let console_size = u64::from(ramoops.console_size);
        let pmsg_size = u64::from(ramoops.pmsg_size);

        let (start, size) = if pmsg_size != 0 {
            let pmsg_start = base.checked_add(console_size)?;
            if pmsg_start.checked_add(pmsg_size)? > ramoops.region.end {
                // A pmsg size without a console offset is still a usable
                // zone at the base; anything else would overrun `reg`.
                if console_size == 0 {
                    (base, pmsg_size)
                } else {
                    return None;
                }
            } else {
                (pmsg_start, pmsg_size)
            }
        } else if console_size != 0 {
            (base, console_size)
        } else {
            return None;
        };

        if size <= HEADER_SIZE as u64 {
            return None;
        }
        return Some((usize::try_from(start).ok()?, usize::try_from(size).ok()?));
    }

    #[cfg(not(all(feature = "fog", feature = "fog-ram-log")))]
    {
        None
    }
}

/// Appends one line: `SILVER <text>\n`. Truncates at the zone end.
pub fn log(text: &str) {
    if BASE.load(Ordering::Relaxed) == 0 {
        return;
    }
    append(b"SILVER ");
    append(text.as_bytes());
    append(b"\n");
}

pub fn log_raw(text: &str) {
    if BASE.load(Ordering::Relaxed) == 0 {
        return;
    }
    append(text.as_bytes());
}

pub fn log_hex(value: u64) {
    if BASE.load(Ordering::Relaxed) == 0 {
        return;
    }
    let mut digits = [0_u8; 16];
    for (index, digit) in digits.iter_mut().rev().enumerate() {
        let nibble = ((value >> (index * 4)) & 0xF) as u8;
        *digit = if nibble < 10 {
            b'0' + nibble
        } else {
            b'A' + nibble - 10
        };
    }
    append(&digits);
}

fn append(bytes: &[u8]) {
    let base = BASE.load(Ordering::Relaxed);
    let size = SIZE.load(Ordering::Relaxed);
    if base == 0 || size <= HEADER_SIZE {
        return;
    }
    let mut line = [0_u8; 64];
    let mut length = 0;
    for byte in bytes {
        if length >= line.len() - 1 || *byte == 0 {
            break;
        }
        line[length] = *byte;
        length += 1;
    }

    let cursor = CURSOR.load(Ordering::Relaxed);
    if cursor + length > size - HEADER_SIZE {
        return;
    }
    unsafe {
        let pointer = phys_to_virt(base + HEADER_SIZE + cursor) as *mut u8;
        for (offset, byte) in line[..length].iter().enumerate() {
            pointer.add(offset).write_volatile(*byte);
        }
    }
    CURSOR.store(cursor + length, Ordering::Relaxed);
    write_header(cursor + length);
}

/// Writes sig/start/size and pushes the zone to the point of coherency: the
/// header and the text must reach DRAM before any crash reset.
fn write_header(size: usize) {
    let base = BASE.load(Ordering::Relaxed);
    if base == 0 {
        return;
    }
    let header = phys_to_virt(base) as *mut u32;
    unsafe {
        header.write_volatile(RAMOOPS_SIG.to_le()); // sig
        header.add(1).write_volatile(0); // start
        header.add(2).write_volatile(size as u32); // size
    }
    clean_zone_to_poc(base, HEADER_SIZE + size);
}

/// `dc cvac` up to the point of coherency for the touched range.
fn clean_zone_to_poc(base: usize, bytes: usize) {
    let virtual_base = phys_to_virt(base);
    let start = virtual_base & !63;
    let end = (virtual_base + bytes + 63) & !63;
    unsafe {
        let mut line = start;
        while line < end {
            core::arch::asm!(
                "dc cvac, {line}",
                line = in(reg) line,
                options(nostack, preserves_flags),
            );
            line += 64;
        }
        core::arch::asm!("dsb sy", options(nostack, preserves_flags));
    }
}
