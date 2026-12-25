//! Pure UEFI hand-off validation shared by the future x86_64 EFI stub and the
//! kernel platform layer.
//!
//! This module does not call UEFI Boot Services and does not make firmware
//! pointers safe by itself. The EFI loader must copy descriptors into these
//! records before `ExitBootServices`; the kernel then validates the copied
//! records and never retains firmware-owned pointers.

/// GOP framebuffer information copied from `EFI_GRAPHICS_OUTPUT_PROTOCOL_MODE`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct GopInfo {
    pub framebuffer: u64,
    pub framebuffer_size: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    /// 0 = RGBX/BGRX 32-bit packed format, 1 = bitmask format.
    pub pixel_format: u32,
}

impl GopInfo {
    pub const fn valid(&self) -> bool {
        self.framebuffer != 0
            && self.framebuffer_size != 0
            && self.width != 0
            && self.height != 0
            && self.stride >= self.width
            && self.pixel_format <= 1
            && (self.stride as u64).saturating_mul(self.height as u64).saturating_mul(4)
                <= self.framebuffer_size
    }
}

/// A copied ACPI RSDP (ACPI 1.0/2.0 common prefix plus the extended fields).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C, packed)]
pub struct Rsdp {
    pub signature: [u8; 8],
    pub checksum: u8,
    pub oem_id: [u8; 6],
    pub revision: u8,
    pub rsdt_address: u32,
    pub length: u32,
    pub xsdt_address: u64,
    pub extended_checksum: u8,
    pub reserved: [u8; 3],
}

impl Rsdp {
    pub fn signature_valid(&self) -> bool {
        self.signature.as_slice() == b"RSD PTR "
    }

    pub fn valid(&self) -> bool {
        if !self.signature_valid() {
            return false;
        }
        let legacy_ok = unsafe {
            checksum(core::slice::from_raw_parts(
                self as *const Self as *const u8,
                20,
            )) == 0
        };
        if !legacy_ok {
            return false;
        }
        if self.revision < 2 {
            return true;
        }
        // The copied record contains the complete ACPI 2.0 RSDP. A larger
        // firmware length cannot be validated from this fixed-size copy.
        if self.length != core::mem::size_of::<Self>() as u32 {
            return false;
        }
        let extended_checksum_ok = unsafe {
            checksum(core::slice::from_raw_parts(
                self as *const Self as *const u8,
                self.length as usize,
            )) == 0
        };
        extended_checksum_ok
            && self.xsdt_address != 0
    }
}

pub fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte))
}

/// Validate the copied boot records before enabling the graphical console.
pub fn validate_boot_display(gop: Option<GopInfo>) -> Option<GopInfo> {
    gop.filter(GopInfo::valid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gop_accepts_consistent_rgb_framebuffer() {
        let info = GopInfo {
            framebuffer: 0x8000_0000,
            framebuffer_size: 1920 * 1080 * 4,
            width: 1920,
            height: 1080,
            stride: 1920,
            pixel_format: 0,
        };
        assert!(info.valid());
        assert_eq!(validate_boot_display(Some(info)), Some(info));
    }

    #[test]
    fn gop_rejects_overflow_or_short_buffer() {
        let info = GopInfo {
            framebuffer: 1,
            framebuffer_size: 4096,
            width: u32::MAX,
            height: u32::MAX,
            stride: u32::MAX,
            pixel_format: 0,
        };
        assert!(!info.valid());
        assert!(validate_boot_display(Some(info)).is_none());
    }

    #[test]
    fn rsdp_v1_checksum_is_checked() {
        let mut rsdp = Rsdp {
            signature: *b"RSD PTR ",
            checksum: 0,
            oem_id: *b"SILVER",
            revision: 0,
            rsdt_address: 0x1000,
            length: 0,
            xsdt_address: 0,
            extended_checksum: 0,
            reserved: [0; 3],
        };
        let bytes = unsafe {
            core::slice::from_raw_parts(&rsdp as *const Rsdp as *const u8, 20)
        };
        rsdp.checksum = 0u8.wrapping_sub(checksum(&bytes[0..20]));
        assert!(rsdp.valid());
        rsdp.oem_id[0] ^= 1;
        assert!(!rsdp.valid());
    }
}
