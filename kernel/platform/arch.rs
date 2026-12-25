//! CPU architecture and form-factor identity.
//!
//! The kernel lives in two worlds now: AArch64 is the mobile target
//! (phones/tablets under WerewolfOS, FDT describes the board), and x86_64 is
//! the PC target (QEMU `q35`/real desktops, no device tree at all). The arch
//! is a compile-time fact of the binary we built (`target_arch`), but giving
//! it a name here means every boot log, `uname`-style report and future
//! platform branch asks one question (`arch::current()`) instead of
//! scattering `cfg!`s. A binary never contains both paths: an x86_64 image
//! cannot accidentally walk the AArch64 boot stub and vice versa.
//!
//! [`form_factor`] is the *policy* consequence of the arch, kept separate
//! from detection: it says which distribution profile an image belongs to
//! (mobile AArch64 vs PC x86_64), so WerewolfOS can decide what to seed —
//! and, later, so an x86_64 build knows a Wayland compositor is the
//! eventual goal instead of the Android personality.

/// CPU architecture this binary was compiled for.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Arch {
    Aarch64,
    X86_64,
    Other,
}

impl Arch {
    /// Architecture of the running binary. Compile-time `cfg`, so this is
    /// free and cannot disagree with the code that is actually linked.
    pub const fn current() -> Self {
        #[cfg(target_arch = "aarch64")]
        {
            Arch::Aarch64
        }
        #[cfg(target_arch = "x86_64")]
        {
            Arch::X86_64
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        {
            Arch::Other
        }
    }

    /// Parses the names other tools use (`aarch64`, `arm64`, `x86_64`,
    /// `amd64`). Unknown strings are `Other`, never a guess.
    pub fn from_name(name: &str) -> Self {
        match name {
            "aarch64" | "arm64" => Arch::Aarch64,
            "x86_64" | "amd64" => Arch::X86_64,
            _ => Arch::Other,
        }
    }

    /// Canonical lowercase name, as in `uname -m` and Rust target names.
    pub const fn name(self) -> &'static str {
        match self {
            Arch::Aarch64 => "aarch64",
            Arch::X86_64 => "x86_64",
            Arch::Other => "unknown",
        }
    }

    pub const fn is_aarch64(self) -> bool {
        matches!(self, Arch::Aarch64)
    }

    pub const fn is_x86_64(self) -> bool {
        matches!(self, Arch::X86_64)
    }

    /// Whether this arch boots from a device tree. AArch64 boards hand the
    /// kernel a DTB; x86_64 PCs have none (firmware tables play that role
    /// later), so FDT parsing must never run there.
    pub const fn boots_with_fdt(self) -> bool {
        matches!(self, Arch::Aarch64)
    }

    /// The `svc #0` trap is AArch64-only; x86_64 userspace uses the
    /// `syscall` instruction. The userspace syscall layer asks this instead
    /// of hard-coding a trap per binary.
    pub const fn user_trap(self) -> UserTrap {
        match self {
            Arch::Aarch64 => UserTrap::Svc,
            Arch::X86_64 => UserTrap::SyscallInstruction,
            Arch::Other => UserTrap::None,
        }
    }
}

/// How EL0 asks the kernel for a service on this arch.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum UserTrap {
    /// AArch64 `svc #0`, number in x8, args x0..x3, result in x0.
    Svc,
    /// x86_64 `syscall`, number in rax, args rdi/rsi/rdx/r10, result in rax.
    SyscallInstruction,
    /// No defined EL0 trap on this arch yet.
    None,
}

/// Distribution profile an image belongs to. This is policy, not hardware
/// detection: it follows from the arch, and it is what WerewolfOS image
/// builders and the kernel boot log branch on.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FormFactor {
    /// Phones/tablets: AArch64, FDT describes the board, Android
    /// personality is the eventual userspace goal.
    Mobile,
    /// PCs and QEMU x86_64: no FDT, PC firmware/hardware, a desktop
    /// (Wayland compositor) is the eventual goal; today only the console
    /// shell runs here.
    Pc,
    Unknown,
}

impl FormFactor {
    pub const fn of(arch: Arch) -> Self {
        match arch {
            Arch::Aarch64 => FormFactor::Mobile,
            Arch::X86_64 => FormFactor::Pc,
            Arch::Other => FormFactor::Unknown,
        }
    }

    /// Form factor of the running binary.
    pub const fn current() -> Self {
        Self::of(Arch::current())
    }

    pub const fn name(self) -> &'static str {
        match self {
            FormFactor::Mobile => "mobile",
            FormFactor::Pc => "pc",
            FormFactor::Unknown => "unknown",
        }
    }
}

/// One-line identity for boot logs and `uname`-style reports, as the
/// `(arch, form)` pair behind `arch=x86_64 form=pc`. Returned as names,
/// not an allocated string, so the x86_64 early-boot image (no allocator
/// yet) can print it too.
pub const fn describe() -> (&'static str, &'static str) {
    (Arch::current().name(), FormFactor::current().name())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_matches_the_host() {
        // `cargo test --lib` runs on the developer's host (x86_64 Linux in
        // practice); the aarch64 cross build is covered by the kernel build.
        #[cfg(target_arch = "x86_64")]
        assert_eq!(Arch::current(), Arch::X86_64);
        #[cfg(not(target_arch = "x86_64"))]
        assert_ne!(Arch::current(), Arch::X86_64);
    }

    #[test]
    fn names_round_trip() {
        for arch in [Arch::Aarch64, Arch::X86_64] {
            assert_eq!(Arch::from_name(arch.name()), arch);
        }
        assert_eq!(Arch::from_name("arm64"), Arch::Aarch64);
        assert_eq!(Arch::from_name("amd64"), Arch::X86_64);
        assert_eq!(Arch::from_name("riscv64"), Arch::Other);
        assert_eq!(Arch::from_name(""), Arch::Other);
    }

    #[test]
    fn form_factor_follows_arch() {
        assert_eq!(FormFactor::of(Arch::Aarch64), FormFactor::Mobile);
        assert_eq!(FormFactor::of(Arch::X86_64), FormFactor::Pc);
        assert_eq!(FormFactor::of(Arch::Other), FormFactor::Unknown);
    }

    #[test]
    fn fdt_and_trap_policy() {
        assert!(Arch::Aarch64.boots_with_fdt());
        assert!(!Arch::X86_64.boots_with_fdt());
        assert_eq!(Arch::Aarch64.user_trap(), UserTrap::Svc);
        assert_eq!(Arch::X86_64.user_trap(), UserTrap::SyscallInstruction);
        assert_eq!(Arch::Other.user_trap(), UserTrap::None);
    }

    #[test]
    fn describe_mentions_arch_and_form() {
        let (arch, form) = describe();
        assert_eq!(arch, Arch::current().name());
        assert_eq!(form, FormFactor::current().name());
    }
}
