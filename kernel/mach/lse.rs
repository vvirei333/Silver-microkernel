//! Software emulation of the ARMv8.1 LSE atomics.
//!
//! Android 12+ arm64 userland (bionic's linker, for one) is built with LSE
//! instructions in the baseline: `ldapr*`, `ldadd*`, `ldset*`, `swp*` and
//! `cas*` appear on ordinary startup paths. A CPU without `ARMv8.1-Atomics`
//! (QEMU's `cortex-a72`, early ARMv8 cores) raises an "unknown reason"
//! exception instead of executing them, which aborts the dynamic linker
//! before the first constructor runs.
//!
//! This module decodes the handful of encodings the userland uses and
//! performs the operation with plain loads/stores, then advances ELR past
//! the instruction. Ordering is provided with `dmb ish` around the access.
//!
//! Scope: it is an *emulation*, not a monitor. It is correct for a single
//! CPU (the QEMU profile and the bring-up VM both run one vCPU). On a
//! multi-CPU machine without LSE the read-modify-write must be serialised;
//! this code is not used there because the hardware executes LSE natively.

use crate::user_memory;

const INSN_SIZE: u64 = 4;

fn register(frame: *mut u64, index: u32) -> u64 {
    if index == 31 {
        0
    } else {
        unsafe { *frame.add(index as usize) }
    }
}

fn set_register(frame: *mut u64, index: u32, value: u64) {
    if index != 31 {
        unsafe { *frame.add(index as usize) = value; }
    }
}

fn load(address: u64, size: u32) -> Option<u64> {
    let mut raw = [0_u8; 8];
    let slice = &mut raw[..size as usize];
    user_memory::copy_from_user(address & 0x00ff_ffff_ffff_ffff, slice).ok()?;
    let mut value = 0_u64;
    for (index, byte) in slice.iter().enumerate() {
        value |= u64::from(*byte) << (index * 8);
    }
    Some(value)
}

fn store(address: u64, size: u32, value: u64) -> bool {
    let bytes = value.to_le_bytes();
    user_memory::copy_to_user(
        &bytes[..size as usize],
        address & 0x00ff_ffff_ffff_ffff,
    )
    .is_ok()
}

fn size_bytes(size: u32) -> u32 {
    1_u32 << size
}

fn size_mask(size: u32) -> u64 {
    match size {
        0 => 0xff,
        1 => 0xffff,
        2 => 0xffff_ffff,
        _ => u64::MAX,
    }
}

fn sign_extend(value: u64, size: u32) -> i64 {
    let bits = 8 * size_bytes(size);
    let shift = 64 - bits;
    ((value << shift) as i64) >> shift
}

fn barrier() {
    unsafe { core::arch::asm!("dmb ish", options(nostack, preserves_flags)); }
}

fn load_acquire_barrier() {
    unsafe { core::arch::asm!("dmb ishld", options(nostack, preserves_flags)); }
}

/// Emulates the instruction at `elr` if it is one of the LSE atomics this
/// kernel understands. On success returns `true` and advances the saved
/// ELR by one instruction.
pub fn emulate(frame: *mut u64, elr: u64) -> bool {
    let insn = match load(elr, 4) {
        Some(raw) => raw as u32,
        None => return false,
    };
    let rt = insn & 0x1f;
    let rn = (insn >> 5) & 0x1f;
    let rs = (insn >> 16) & 0x1f;
    let size = (insn >> 30) & 3;
    let bytes = size_bytes(size);

    // LDAPUR*/STLUR*: acquire load / release store with an unscaled signed
    // 9-bit offset (the arm64 baseline uses STLURB for one-byte atomics in
    // libc's heap-tagging path).
    if insn & 0x3f20_0000 == 0x1900_0000 || insn & 0x3f20_0000 == 0x1940_0000 {
        let acquire = insn & 0x0020_0000 != 0;
        let offset = ((insn >> 12) & 0x1ff) as i64;
        let offset = if offset & 0x100 != 0 { offset - 0x200 } else { offset };
        let base = register(frame, rn) as i64;
        let address = base.wrapping_add(offset) as u64;
        if acquire {
            let Some(value) = load(address, bytes) else { return false; };
            barrier();
            load_acquire_barrier();
            set_register(frame, rt, value);
        } else {
            barrier();
            if !store(address, bytes, register(frame, rt)) {
                return false;
            }
        }
        return advance(frame, elr);
    }

    // LDAPR/LDAPRB/LDAPRH/LDAPR (acquire load, no writeback).
    if insn & 0x3fff_fc00 == 0x38bf_c000 {
        let address = register(frame, rn);
        let Some(value) = load(address, bytes) else { return false; };
        barrier();
        load_acquire_barrier();
        set_register(frame, rt, value);
        return advance(frame, elr);
    }

    // CAS/CASA/CASL/CASAL: compare Rs with memory, store Rt on match,
    // return the old value in Rs.
    if insn & 0x3f20_7c00 == 0x0820_7c00 {
        let address = register(frame, rn);
        let expected = register(frame, rs) & size_mask(size);
        let Some(old) = load(address, bytes) else { return false; };
        if (insn >> 22) & 1 != 0 {
            barrier();
        }
        let mut new = old;
        if (old & size_mask(size)) == expected {
            new = register(frame, rt) & size_mask(size);
            if !store(address, bytes, new) {
                return false;
            }
        }
        if (insn >> 15) & 1 != 0 {
            barrier();
        }
        load_acquire_barrier();
        set_register(frame, rs, old & size_mask(size));
        return advance(frame, elr);
    }

    // LD<op> and SWP: read-modify-write, old value into Rt unless Rt is 31.
    if insn & 0x3f20_0000 == 0x3820_0000 {
        let address = register(frame, rn);
        let operand = register(frame, rs) & size_mask(size);
        let Some(old) = load(address, bytes) else { return false; };
        if (insn >> 23) & 1 != 0 {
            barrier();
        }
        let opc = (insn >> 12) & 0xf;
        let value = match opc {
            0x0 => old.wrapping_add(operand),           // LDADD
            0x1 => old & !operand,                      // LDCLR
            0x2 => old ^ operand,                       // LDEOR
            0x3 => old | operand,                       // LDSET
            0x4 => {                                    // LDSMAX
                if sign_extend(old, size) >= sign_extend(operand, size) {
                    old
                } else {
                    operand
                }
            }
            0x5 => {                                    // LDSMIN
                if sign_extend(old, size) <= sign_extend(operand, size) {
                    old
                } else {
                    operand
                }
            }
            0x6 => {                                    // LDUMAX
                if (old & size_mask(size)) >= operand {
                    old
                } else {
                    operand
                }
            }
            0x7 => {                                    // LDUMIN
                if (old & size_mask(size)) <= operand {
                    old
                } else {
                    operand
                }
            }
            0x8 => operand,                             // SWP
            _ => return false,
        };
        let value = value & size_mask(size);
        if !store(address, bytes, value) {
            return false;
        }
        if (insn >> 22) & 1 != 0 {
            barrier();
        }
        load_acquire_barrier();
        set_register(frame, rt, old & size_mask(size));
        return advance(frame, elr);
    }

    false
}

fn advance(frame: *mut u64, elr: u64) -> bool {
    // Saved frame layout: x0..x30 in slots 0..30, ELR in slot 31.
    unsafe { *frame.add(31) = elr + INSN_SIZE; }
    true
}
