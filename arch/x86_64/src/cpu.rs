//! CPU identity (CPUID vendor/brand/family/model + AMD extended leaves)
//! and FPU/SSE/AVX enablement (CR4.OSFXSR/OSXSAVE + XCR0).
//! Split out of `main.rs` (see `docs/ARCH_MAP.md`); target home
//! `arch/x86_64/cpu/`.

use core::sync::atomic::{AtomicBool, Ordering};

static NX_ENABLED: AtomicBool = AtomicBool::new(false);

/// Enable EFER.NXE only when the processor advertises the NX bit.
pub(crate) fn enable_nx() -> bool {
    use core::arch::x86_64::__cpuid;
    if __cpuid(0x8000_0000).eax < 0x8000_0001 || __cpuid(0x8000_0001).edx & (1 << 20) == 0 {
        return false;
    }
    unsafe {
        let low: u32;
        let high: u32;
        core::arch::asm!(
            "rdmsr",
            in("ecx") 0xC000_0080u32,
            out("eax") low,
            out("edx") high,
            options(nomem, nostack, preserves_flags),
        );
        let efer = ((high as u64) << 32) | low as u64 | (1 << 11);
        core::arch::asm!(
            "wrmsr",
            in("ecx") 0xC000_0080u32,
            in("eax") efer as u32,
            in("edx") (efer >> 32) as u32,
            options(nomem, nostack, preserves_flags),
        );
    }
    NX_ENABLED.store(true, Ordering::Release);
    true
}

pub(crate) fn nx_enabled() -> bool {
    NX_ENABLED.load(Ordering::Acquire)
}

// ---------------------------------------------------------------------------
// CPU identity via CPUID.
// ---------------------------------------------------------------------------

pub(crate) struct CpuInfo {
    pub(crate) vendor: [u8; 12],
    pub(crate) brand: [u8; 48],
    pub(crate) family: u32,
    pub(crate) model: u32,
    pub(crate) max_leaf: u32,
    /// AMD extended topology/features (leaves 0x8000_0001/0x8000_0008);
    /// zero on non-AMD CPUs. Kept to two words: the target PC is AMD, and
    /// cores/NX/SVM are all the early boot path needs to know.
    pub(crate) amd_cores_minus1: u32,
    pub(crate) amd_feature_edx: u32,
}

pub(crate) fn cpu_info() -> CpuInfo {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    let vendor_leaf = __cpuid(0);
    let mut vendor = [0_u8; 12];
    for (slot, reg) in [vendor_leaf.ebx, vendor_leaf.edx, vendor_leaf.ecx]
        .iter()
        .enumerate()
    {
        vendor[slot * 4..slot * 4 + 4].copy_from_slice(&reg.to_le_bytes());
    }
    let signature = __cpuid(1);
    let family = ((signature.eax >> 8) & 0xF)
        + if ((signature.eax >> 8) & 0xF) == 0xF {
            (signature.eax >> 20) & 0xFF
        } else {
            0
        };
    let model = ((signature.eax >> 4) & 0xF)
        + if ((signature.eax >> 8) & 0xF) == 0x6 || ((signature.eax >> 8) & 0xF) == 0xF {
            ((signature.eax >> 16) & 0xF) << 4
        } else {
            0
        };
    let mut brand = [0_u8; 48];
    if __cpuid(0x8000_0000).eax >= 0x8000_0004 {
        for i in 0..3 {
            let leaf = __cpuid_count(0x8000_0002 + i, 0);
            for (slot, reg) in [leaf.eax, leaf.ebx, leaf.ecx, leaf.edx].iter().enumerate() {
                let off = i as usize * 16 + slot * 4;
                brand[off..off + 4].copy_from_slice(&reg.to_le_bytes());
            }
        }
    }
    let max_ext = __cpuid(0x8000_0000).eax;
    let (amd_cores_minus1, amd_feature_edx) = if max_ext >= 0x8000_0008 {
        (
            __cpuid(0x8000_0008).ecx & 0xFF,
            if max_ext >= 0x8000_0001 {
                __cpuid(0x8000_0001).edx
            } else {
                0
            },
        )
    } else {
        (0, 0)
    };
    CpuInfo {
        vendor,
        brand,
        family,
        model,
        max_leaf: vendor_leaf.eax,
        amd_cores_minus1,
        amd_feature_edx,
    }
}

pub(crate) fn cpu_name(cpu: &CpuInfo) -> &str {
    let end = cpu
        .brand
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(cpu.brand.len());
    let text = core::str::from_utf8(&cpu.brand[..end]).unwrap_or("");
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "unknown CPU"
    } else {
        trimmed
    }
}

/// Enable x87/SSE (and AVX when the CPU has it): CR4.OSFXSR always on
/// x86_64, OSXSAVE+XCR0 (x87|SSE|AVX) only when CPUID says the state and
/// the instruction both exist. Without this, glibc's AVX IFUNCs die with
/// #UD in ring3 even on `-cpu max`.
pub(crate) fn enable_simd() {
    use core::arch::x86_64::__cpuid;
    let leaf1 = __cpuid(1);
    let has_sse = leaf1.edx & (1 << 25) != 0;
    let cr4: u64;
    unsafe {
        core::arch::asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
    }
    let mut new_cr4 = cr4;
    if has_sse {
        new_cr4 |= (1 << 9) | (1 << 10); // OSFXSR | OSXMMEXCPT
    }
    // NB: CPUID bit 27 (OSXSAVE) only reports state *we* enabled via
    // CR4, so requiring it here would never turn AVX on. XSAVE+AVX is
    // the real gate; we set OSXSAVE ourselves below.
    let avx_usable = leaf1.ecx & (1 << 26) != 0 // XSAVE
        && leaf1.ecx & (1 << 28) != 0; // AVX
    if avx_usable {
        new_cr4 |= 1 << 18; // OSXSAVE
    }
    unsafe {
        core::arch::asm!("mov cr4, {}", in(reg) new_cr4, options(nomem, nostack, preserves_flags));
    }
    if avx_usable {
        let xcr0: u64 = 0x7; // x87 | SSE | YMM
        unsafe {
            core::arch::asm!(
                "xsetbv",
                in("ecx") 0u32,
                in("eax") xcr0 as u32,
                in("edx") (xcr0 >> 32) as u32,
                options(nomem, nostack, preserves_flags),
            );
        }
    }
}
