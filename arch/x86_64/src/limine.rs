//! Limine protocol requests for the x86_64 PC image.
//!
//! The request records are ABI-compatible with Limine v10. Limine can fill the
//! response pointers once the dedicated higher-half entry path is enabled.

#![allow(dead_code)]

pub const COMMON_MAGIC: u64 = 0xc7b1_dd30_df4c_8b88;
pub const COMMON_MAGIC_2: u64 = 0x0a82_e883_a194_f07b;

#[repr(C)]
pub struct HhdmRequest {
    pub id: [u64; 4],
    pub revision: u64,
    pub response: usize,
}

#[repr(C)]
pub struct HhdmResponse {
    pub revision: u64,
    pub offset: u64,
}

#[repr(C)]
pub struct FramebufferRequest {
    pub id: [u64; 4],
    pub revision: u64,
    pub response: usize,
}

#[repr(C)]
pub struct FramebufferResponse {
    pub revision: u64,
    pub framebuffer_count: u64,
    pub framebuffers: usize,
}

#[repr(C)]
pub struct Framebuffer {
    pub address: usize,
    pub width: u64,
    pub height: u64,
    pub pitch: u64,
    pub bpp: u16,
    pub memory_model: u8,
    pub red_mask_size: u8,
    pub red_mask_shift: u8,
    pub green_mask_size: u8,
    pub green_mask_shift: u8,
    pub blue_mask_size: u8,
    pub blue_mask_shift: u8,
    pub unused: [u8; 7],
    pub edid_size: u64,
    pub edid: usize,
    pub mode_count: u64,
    pub modes: usize,
    pub upright_rotation: u64,
}

#[repr(C)]
pub struct MemmapRequest {
    pub id: [u64; 4],
    pub revision: u64,
    pub response: usize,
}

#[repr(C)]
pub struct MemmapResponse {
    pub revision: u64,
    pub entry_count: u64,
    pub entries: usize,
}

#[repr(C)]
pub struct RsdpRequest {
    pub id: [u64; 4],
    pub revision: u64,
    pub response: usize,
}

#[repr(C)]
pub struct RsdpResponse {
    pub revision: u64,
    pub address: usize,
}

const FB_ID: [u64; 4] = [COMMON_MAGIC, COMMON_MAGIC_2, 0x9d58_27dc_d881_dd75, 0xa314_8604_f6fa_b11b];
const HHDM_ID: [u64; 4] = [COMMON_MAGIC, COMMON_MAGIC_2, 0x48dc_f1cb_8ad2_b852, 0x6398_4e95_9a98_244b];
const MEMMAP_ID: [u64; 4] = [COMMON_MAGIC, COMMON_MAGIC_2, 0x67cf_3d9d_378a_806f, 0xe304_acdf_c50c_3c62];
const RSDP_ID: [u64; 4] = [COMMON_MAGIC, COMMON_MAGIC_2, 0xc5e7_7b6b_397e_7b43, 0x2763_7845_accd_cf3c];

#[used]
#[link_section = ".limine_requests_start"]
pub static LIMINE_REQUESTS_START: [u64; 4] = [
    0xf6b8_f4b3_9de7_d1ae,
    0xfab9_1a69_40fc_b9cf,
    0x785c_6ed0_15d3_e316,
    0x181e_920a_7852_b9d9,
];

#[used]
#[link_section = ".limine_requests"]
pub static mut FRAMEBUFFER_REQUEST: FramebufferRequest = FramebufferRequest {
    id: FB_ID,
    revision: 0,
    response: 0,
};

#[used]
#[link_section = ".limine_requests"]
pub static mut HHDM_REQUEST: HhdmRequest = HhdmRequest {
    id: HHDM_ID,
    revision: 0,
    response: 0,
};

#[used]
#[link_section = ".limine_requests"]
pub static mut MEMMAP_REQUEST: MemmapRequest = MemmapRequest {
    id: MEMMAP_ID,
    revision: 0,
    response: 0,
};

#[used]
#[link_section = ".limine_requests"]
pub static mut RSDP_REQUEST: RsdpRequest = RsdpRequest {
    id: RSDP_ID,
    revision: 0,
    response: 0,
};

#[used]
#[link_section = ".limine_requests_end"]
pub static LIMINE_REQUESTS_END: [u64; 2] = [0xadc0_e053_1bb1_0d03, 0x9572_709f_3176_4c62];
