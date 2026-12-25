//! Runtime platform identity (hardware half): reads `MIDR_EL1` and applies
//! the identity the device tree proves. The enum and the matcher live in
//! `src/board.rs` so they can be unit-tested on the host; this module keeps
//! only what needs a system register.
//!
//! The boot path needs one source of truth for "where am I?" because UART,
//! GIC, DRAM and the kernel load address differ per target. Two independent
//! signals are used:
//!
//! * the live FDT root `compatible` (authoritative when a DTB was passed),
//! * `MIDR_EL1` as a fallback for the two emulated/reference targets.
//!
//! An unrecognised CPU is **not** silently treated as the tablet any more:
//! that used to route MMIO to SM8650 addresses on any unknown AArch64 part,
//! which is a bus abort waiting to happen. `Kind::Unknown` makes the console
//! and interrupt paths fail closed instead.

/// Identity type shared with the kernel library (`src/board.rs`).
///
/// The enum, the `compatible` matcher and the cached answer live in the
/// library so `cargo test --lib` can cover them; this module adds the only
/// part that needs hardware: reading `MIDR_EL1`.
pub use silver_microkernel::board::Kind;

/// Records the identity proved by the live FDT. Called once, before the
/// console is initialised.
pub fn force(kind: Kind) {
    silver_microkernel::board::force(kind);
}

/// Returns the cached identity, detecting it from `MIDR_EL1` on first use.
pub fn detect() -> Kind {
    if let Some(kind) = silver_microkernel::board::cached() {
        return kind;
    }

    let part = ((midr_el1() >> 4) & 0xFFF) as u32;
    let kind = silver_microkernel::board::kind_from_midr_part(part);
    silver_microkernel::board::force(kind);
    kind
}

/// Human-readable platform identity for `/proc`-style userspace reports.
///
/// The shell's `fastfetch` used to hardcode `QEMU / ARM64`; this is the one
/// kernel-side formatter so every caller sees the live FDT identity.
pub fn description() -> alloc::string::String {
    #[cfg(feature = "fog")]
    if detect().is_fog() {
        let info = crate::fog::info();
        if let Some(soc) = info.soc() {
            return alloc::format!("{} {} ({})", soc.vendor, soc.name, soc.platform);
        }
        return alloc::format!("FOG ({})", info.compatible_str());
    }
    alloc::format!(
        "{} / {}",
        detect().name(),
        silver_microkernel::arch::Arch::current().name()
    )
}

/// Raw `MIDR_EL1` for the boot banner; identity still comes from the FDT.
pub fn midr() -> u64 {
    midr_el1()
}

fn midr_el1() -> u64 {
    let value: u64;
    unsafe {
        core::arch::asm!("mrs {}, midr_el1", out(reg) value, options(nomem, nostack));
    }
    value
}

/// Linux `AT_HWCAP`/`AT_HWCAP2` for the running CPU, derived from the
/// ID registers. Android compares these bits with the boot image's
/// `-march` feature string; returning zero made ART believe a CPU with
/// LSE/CRC/FP16/dotprod had none of them.
/// `uname.release` reported to the Linux personality. Android userland gates
/// features on the kernel version with a simple numeric parse (ART's
/// `art::membarrier` refuses to even issue the syscall below 4.14), so the
/// string must parse as a modern kernel. It describes the *interface* this
/// personality implements, not the microkernel's own version.
pub const LINUX_RELEASE: &str = "6.6.0-silver";

pub fn hwcap() -> (u64, u64) {
    let isar0: u64;
    let pfr0: u64;
    unsafe {
        core::arch::asm!("mrs {}, id_aa64isar0_el1", out(reg) isar0, options(nostack));
        core::arch::asm!("mrs {}, id_aa64pfr0_el1", out(reg) pfr0, options(nostack));
    }
    let field = |value: u64, shift: u32| (value >> shift) & 0xF;
    let mut hwcap = 0u64;
    let fp = field(pfr0, 16);
    let asimd = field(pfr0, 20);
    if fp != 0xF {
        hwcap |= 1 << 0; // HWCAP_FP
        if fp >= 1 {
            hwcap |= 1 << 9; // HWCAP_FPHP
        }
    }
    if asimd != 0xF {
        hwcap |= 1 << 1; // HWCAP_ASIMD
        if asimd >= 1 {
            hwcap |= 1 << 10; // HWCAP_ASIMDHP
        }
    }
    if field(isar0, 4) >= 1 {
        hwcap |= 1 << 3; // HWCAP_AES
    }
    if field(isar0, 8) >= 1 {
        hwcap |= 1 << 5; // HWCAP_SHA1
    }
    if field(isar0, 12) >= 1 {
        hwcap |= 1 << 6; // HWCAP_SHA2
    }
    if field(isar0, 16) >= 1 {
        hwcap |= 1 << 7; // HWCAP_CRC32
    }
    if field(isar0, 20) >= 2 {
        hwcap |= 1 << 8; // HWCAP_ATOMICS (LSE)
    }
    if field(isar0, 44) >= 1 {
        hwcap |= 1 << 20; // HWCAP_ASIMDDP (dotprod)
    }
    let mut hwcap2 = 0u64;
    let sve = field(pfr0, 32);
    if sve != 0 && sve != 0xF {
        hwcap2 |= 1 << 1; // HWCAP2_SVE
    }
    (hwcap, hwcap2)
}
