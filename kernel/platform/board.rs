//! Platform identity: which machine are we on, and how do we prove it?
//!
//! This module is the *pure* half of platform detection: the identity enum,
//! the device-tree `compatible` matcher and the cached answer. It lives in the
//! shared library so both the kernel and `cargo test --lib` can exercise it;
//! the hardware half (`MIDR_EL1` reads, called from `src/platform.rs`) stays in
//! the kernel binary because reading a system register cannot be tested on an
//! x86_64 host.
//!
//! Why this exists at all: UART, GIC, DRAM and the kernel load address differ
//! per machine. An unrecognised CPU must end up as [`Kind::Unknown`] so every
//! device path fails closed — routing MMIO to another SoC's addresses is a bus
//! abort, not a graceful degradation.

use core::sync::atomic::{AtomicU8, Ordering};

/// A chip identity derived from the vendor's device-tree `compatible` list.
///
/// This borrows from the live DTB, so nothing here is tied to one board:
/// the kernel prints exactly the vendor and part the bootloader published.
/// `name` is `UNKNOWN` when the tree names a platform but no chip part.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct Soc<'a> {
    pub vendor: &'a str,
    pub name: &'a str,
    pub platform: &'a str,
}

fn looks_like_chip(part: &str) -> bool {
    let Some(first_digit) = part.find(|c: char| c.is_ascii_digit()) else {
        return false;
    };
    let (prefix, digits) = part.split_at(first_digit);
    let prefix_len = prefix.len();
    let digit_len = digits.len();
    (2..=6).contains(&prefix_len)
        && prefix.bytes().all(|byte| byte.is_ascii_alphabetic())
        && (3..=5).contains(&digit_len)
        && digits.bytes().all(|byte| byte.is_ascii_digit())
}

/// Extracts the first SoC-looking `vendor,part` entry, falling back to the
/// first platform entry (the part before a board suffix such as `-idp`).
/// Entries are matched whole; no substring test can turn an unrelated board
/// name into a chip. The caller must print `UNKNOWN` when this returns `None`.
pub fn soc_from_compatible(compatible: &str) -> Option<Soc<'_>> {
    let mut platform: Option<(&str, &str)> = None;
    let mut chip: Option<(&str, &str)> = None;
    for entry in compatible.split('\0') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let Some((vendor, device)) = entry.split_once(',') else {
            continue;
        };
        if vendor == "linux" && device == "dummy-virt" {
            return Some(Soc {
                vendor: "QEMU",
                name: "VIRT",
                platform: "QEMU",
            });
        }
        let part = device.split('-').next().unwrap_or(device);
        if chip.is_none() && looks_like_chip(part) {
            chip = Some((vendor, part));
        }
        if platform.is_none() && !part.is_empty() {
            platform = Some((vendor, part));
        }
    }
    if let Some((vendor, name)) = chip {
        return Some(Soc {
            vendor,
            name,
            platform: platform.map(|(_, name)| name).unwrap_or("UNKNOWN"),
        });
    }
    platform.map(|(vendor, name)| Soc {
        vendor,
        // A platform codename that the vendor never spells out as a chip is
        // still a real SoC identity when the board family is known. `khaje`
        // is the SM6225 (Snapdragon 680) family used by the Redmi 10C; the
        // live FDT names only `qcom,khaje`, not `qcom,sm6225`.
        name: known_chip_for_platform(vendor, name).unwrap_or("UNKNOWN"),
        platform: name,
    })
}

/// Board-family codenames whose chip part is not present in the live FDT.
/// Keep this table small and exact: a platform name is not a wildcard.
fn known_chip_for_platform<'a>(vendor: &str, platform: &str) -> Option<&'a str> {
    if vendor.eq_ignore_ascii_case("qcom") && platform.eq_ignore_ascii_case("khaje") {
        return Some("SM6225");
    }
    None
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Kind {
    /// QEMU `virt` (`-cpu cortex-a72`): PL011 UART, GICv2, DRAM @ 0x4000_0000.
    Qemu,
    /// Xiaomi Redmi 10C (SM6225 "fog"/"khaje"): GENI UART, GICv3.
    Fog,
    /// Raspberry Pi 5 (BCM2712, Cortex-A76): PL011 debug UART, GIC-400.
    ///
    /// Only the identity is wired here (from the live device tree). The console
    /// and interrupt paths for this board do not exist yet; the generic SDHCI
    /// storage core does, but has no BCM2712 hardware log — see `docs/PI5.md`.
    /// A BCM2712 boot must fail closed rather than fall into another
    /// platform's MMIO map.
    Bcm2712,
    /// Lenovo Legion Y700 Gen 3 (TB321FU, SM8650 "pineapple"/"kirby").
    /// GENI debug UART at 0x0089_c000, GICv3, DRAM split across low and
    /// high banks (see docs: Y700 memory map).
    Kirby,
    /// No reliable identification. Every device path must fail closed.
    Unknown,
}

impl Kind {
    pub fn is_fog(self) -> bool {
        matches!(self, Kind::Fog | Kind::Kirby)
    }

    /// SM6225 and SM8650 use a GICv3 with a system-register CPU interface;
    /// QEMU `virt`, BCM2712 (GIC-400 = GICv2) and `Unknown` do not. A live
    /// tree can override this (`driver_resources::gic_is_v3`).
    pub fn uses_gicv3(self) -> bool {
        matches!(self, Kind::Fog | Kind::Kirby)
    }

    /// Whether a physical board (as opposed to an emulator) is claimed.
    pub fn is_board(self) -> bool {
        matches!(self, Kind::Fog | Kind::Bcm2712 | Kind::Kirby)
    }

    /// Driver-routing label. This is *not* the chip name: the SoC is read from
    /// the vendor FDT and printed separately.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Qemu => "QEMU VIRT",
            Kind::Fog => "FOG",
            Kind::Bcm2712 => "BCM2712",
            Kind::Kirby => "KIRBY/SM8650",
            Kind::Unknown => "UNKNOWN",
        }
    }
}

const UNINITIALISED: u8 = 0;
const TAG_QEMU: u8 = 1;
const TAG_FOG: u8 = 3;
const TAG_UNKNOWN: u8 = 4;
const TAG_BCM2712: u8 = 5;
const TAG_KIRBY: u8 = 6;

static KIND: AtomicU8 = AtomicU8::new(UNINITIALISED);

pub const fn encode(kind: Kind) -> u8 {
    match kind {
        Kind::Qemu => TAG_QEMU,
        Kind::Fog => TAG_FOG,
        Kind::Bcm2712 => TAG_BCM2712,
        Kind::Kirby => TAG_KIRBY,
        Kind::Unknown => TAG_UNKNOWN,
    }
}

pub const fn decode(tag: u8) -> Option<Kind> {
    match tag {
        TAG_QEMU => Some(Kind::Qemu),
        TAG_FOG => Some(Kind::Fog),
        TAG_BCM2712 => Some(Kind::Bcm2712),
        TAG_KIRBY => Some(Kind::Kirby),
        TAG_UNKNOWN => Some(Kind::Unknown),
        _ => None,
    }
}

/// Records the identity proved by the live FDT. Called once, before the console
/// is initialised.
pub fn force(kind: Kind) {
    KIND.store(encode(kind), Ordering::Release);
}

/// The identity recorded so far, if any.
pub fn cached() -> Option<Kind> {
    decode(KIND.load(Ordering::Acquire))
}

/// Maps a `MIDR_EL1` part number to a platform identity.
///
/// Only parts that are unambiguous in this project are recognised: `0xD08` is
/// our QEMU `-cpu cortex-a72`. A Cortex-A76 (`0xD0B`, Raspberry Pi 5) is
/// deliberately *not* mapped here:
/// the same core appears in many machines, so BCM2712 must be proved from the
/// device tree instead of guessed from the CPU.
pub const fn kind_from_midr_part(part: u32) -> Kind {
    match part {
        0xD08 => Kind::Qemu,
        _ => Kind::Unknown,
    }
}

/// Maps a device-tree root `compatible` list to a platform identity.
///
/// The value is the raw FDT property: NUL-separated strings, most specific
/// first (`raspberrypi,5-model-b\0brcm,bcm2712\0...`). Each entry is matched
/// whole — a substring test would accept a vendor string that merely mentions
/// the SoC — and only identities whose peripheral map we know are returned.
pub fn kind_from_compatible(compatible: &str) -> Option<Kind> {
    for entry in compatible.split('\0') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        if entry == "brcm,bcm2712" || entry.starts_with("raspberrypi,5-") {
            return Some(Kind::Bcm2712);
        }
        if entry == "qcom,kirby" || entry == "qcom,kirby-qrd" {
            return Some(Kind::Kirby);
        }
    }
    None
}

/// Applies [`kind_from_compatible`] when it recognises the tree.
///
/// Returns the identity it forced, or `None` when the compatible list names no
/// machine this build knows. The boot path calls this once the FDT is parsed
/// and before the console is initialised; today only the `fog` path does so,
/// because no other physical board is supported (see `docs/PI5.md`).
pub fn force_from_compatible(compatible: &str) -> Option<Kind> {
    let kind = kind_from_compatible(compatible)?;
    force(kind);
    Some(kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_a_raspberry_pi_5_tree() {
        let compatible = "raspberrypi,5-model-b\0brcm,bcm2712\0";
        assert_eq!(kind_from_compatible(compatible), Some(Kind::Bcm2712));
    }

    #[test]
    fn recognises_the_soc_alone() {
        assert_eq!(kind_from_compatible("brcm,bcm2712"), Some(Kind::Bcm2712));
    }

    #[test]
    fn pi_4_is_not_claimed_as_a_pi_5() {
        assert_eq!(
            kind_from_compatible("raspberrypi,4-model-b\0brcm,bcm2711\0"),
            None
        );
    }

    #[test]
    fn qemu_and_empty_trees_name_no_board() {
        assert_eq!(kind_from_compatible("linux,dummy-virt"), None);
        assert_eq!(kind_from_compatible(""), None);
        // A substring match would be a bug: the SoC must be its own entry.
        assert_eq!(kind_from_compatible("vendor,not-brcm,bcm2712-thing"), None);
    }

    #[test]
    fn bcm2712_is_not_a_gicv3_platform_and_is_a_board() {
        assert!(!Kind::Bcm2712.uses_gicv3());
        assert!(Kind::Bcm2712.is_board());
        assert!(!Kind::Qemu.is_board());
        // Both handled Qualcomm boards use the system-register interface.
        assert!(Kind::Fog.uses_gicv3());
        assert!(Kind::Kirby.uses_gicv3());
    }

    #[test]
    fn midr_mapping_is_conservative() {
        assert_eq!(kind_from_midr_part(0xD08), Kind::Qemu);
        // The old tablet Kryo cluster is gone, not silently remapped.
        assert_eq!(kind_from_midr_part(0xD81), Kind::Unknown);
        // Cortex-A76: identity must come from the device tree, not from MIDR.
        assert_eq!(kind_from_midr_part(0xD0B), Kind::Unknown);
        assert_eq!(kind_from_midr_part(0), Kind::Unknown);
    }

    #[test]
    fn encode_and_decode_round_trip() {
        for kind in [Kind::Qemu, Kind::Fog, Kind::Bcm2712, Kind::Unknown] {
            assert_eq!(decode(encode(kind)), Some(kind));
        }
        assert_eq!(decode(UNINITIALISED), None);
        assert_eq!(decode(200), None);
    }

    #[test]
    fn soc_prefers_the_chip_entry_after_the_platform_entry() {
        let soc = soc_from_compatible("qcom,khaje-idp\0qcom,khaje\0qcom,sm6225\0")
            .expect("qualcomm tree");
        assert_eq!(soc.vendor, "qcom");
        assert_eq!(soc.name, "sm6225");
        assert_eq!(soc.platform, "khaje");
    }

    #[test]
    fn soc_reports_a_platform_without_inventing_a_chip() {
        let soc = soc_from_compatible("qcom,khaje-idp\0qcom,khaje\0").expect("platform");
        assert_eq!(soc.name, "SM6225");
        assert_eq!(soc.platform, "khaje");
    }

    #[test]
    fn soc_does_not_map_an_unknown_platform_codename_to_a_chip() {
        let soc = soc_from_compatible("qcom,khajexyz-idp\0qcom,khajexyz\0").expect("platform");
        assert_eq!(soc.name, "UNKNOWN");
        assert_eq!(soc.platform, "khajexyz");
    }

    #[test]
    fn soc_does_not_claim_an_unrelated_compatible_string() {
        let soc = soc_from_compatible("vendor,notqcom,sm6225-thing").expect("platform");
        assert_eq!(soc.name, "UNKNOWN");
    }

    #[test]
    fn soc_recognises_the_virtual_machine() {
        let soc = soc_from_compatible("linux,dummy-virt").expect("qemu");
        assert_eq!(soc.vendor, "QEMU");
        assert_eq!(soc.name, "VIRT");
    }
}
