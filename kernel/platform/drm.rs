//! A small DRM/KMS device backed by virtio-gpu.
//!
//! `/dev/dri/card0` exposes the part of the DRM API a compositor needs to
//! take over the display: one CRTC, one connected connector with a single
//! mode, dumb buffers, framebuffer objects and page flips. Dumb buffers are
//! contiguous frames; `MAP_DUMB` hands out their physical address as the mmap
//! offset and `mmap` maps them Normal Non-Cacheable, the same protocol as
//! every other DMA surface.
//!
//! A page flip creates (once) a virtio-gpu 2D resource for the buffer, points
//! scanout 0 at it and transfers the pixels, so a flip is a real mode-set on
//! the device. Completion is reported as a `DRM_EVENT_VBLANK` on `read`.
//!
//! There is no plane, cursor or property API yet: this is the smallest device
//! that `drmModeGetResources`, `drmModeCreateDumbBuffer`,
//! `drmModeAddFB2`/`drmModeAddFB` and `drmModePageFlip` accept.

use crate::console;
use crate::frame_allocator;
use crate::memory::phys_to_virt;
use crate::user_memory;

use alloc::vec::Vec;

pub const MAX_BUFFERS: usize = 8;

const DRM_IOCTL_VERSION: u64 = 0xC040_6400;
const DRM_IOCTL_GET_CAP: u64 = 0xC010_640C;
const DRM_IOCTL_MODE_GETRESOURCES: u64 = 0xC040_64A0;
const DRM_IOCTL_MODE_GETCRTC: u64 = 0xC068_64A1;
const DRM_IOCTL_MODE_SETCRTC: u64 = 0xC068_64A2;
const DRM_IOCTL_MODE_GETENCODER: u64 = 0xC014_64A6;
const DRM_IOCTL_MODE_GETCONNECTOR: u64 = 0xC050_64A7;
const DRM_IOCTL_MODE_ADDFB: u64 = 0xC01C_64AE;
// drm-rs also sends the 28-byte legacy ADDFB; match either size.
const DRM_IOCTL_MODE_ADDFB_ALT: u64 = 0xC020_64AE;
// drm-rs 0.14 closes framebuffers through CLOSEFB before falling back to RMFB.
const DRM_IOCTL_MODE_CLOSEFB: u64 = 0xC008_64D0;
const DRM_IOCTL_MODE_RMFB: u64 = 0xC004_64AF;
const DRM_IOCTL_MODE_PAGE_FLIP: u64 = 0xC018_64B0;
const DRM_IOCTL_MODE_CREATE_DUMB: u64 = 0xC020_64B2;
const DRM_IOCTL_MODE_MAP_DUMB: u64 = 0xC010_64B3;
const DRM_IOCTL_MODE_DESTROY_DUMB: u64 = 0xC004_64B4;
const DRM_IOCTL_MODE_ADDFB2: u64 = 0xC068_64B8;

// Syncobj: Mesa probes SYNCOBJ_EVENTFD during EGL init and advertises
// EGL_ANDROID_native_fence_sync only when it answers. The GPU transfer
// worker requires that extension. llvmpipe completes fences on the CPU, so
// a signaled-bit table plus eventfd-backed fence fds is enough.
const DRM_IOCTL_SYNCOBJ_CREATE: u64 = 0xC008_64BF;
const DRM_IOCTL_SYNCOBJ_DESTROY: u64 = 0xC004_64C0;
const DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD: u64 = 0xC018_64C1;
const DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE: u64 = 0xC018_64C2;
const DRM_IOCTL_SYNCOBJ_WAIT: u64 = 0xC018_64C3;
const DRM_IOCTL_SYNCOBJ_RESET: u64 = 0xC010_64C4;
const DRM_IOCTL_SYNCOBJ_SIGNAL: u64 = 0xC010_64C5;
const DRM_IOCTL_SYNCOBJ_EVENTFD: u64 = 0xC018_64C6;
const DRM_SYNCOBJ_CREATE_SIGNALED: u32 = 1;
const DRM_SYNCOBJ_FD_FLAGS_EXPORT_SYNC_FILE: u32 = 1;
const DRM_SYNCOBJ_FD_FLAGS_IMPORT_SYNC_FILE: u32 = 1;
const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL: u32 = 1;
const DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT: u32 = 2;
const DRM_SYNCOBJ_EVENTFD_FLAGS_SIGNAL: u32 = 1;

const DRM_CAP_DUMB_BUFFER: u64 = 1;
const DRM_CAP_TIMESTAMP_MONOTONIC: u64 = 6;
const DRM_CAP_SYNCOBJ: u64 = 17;

const DRM_MODE_CONNECTED: u32 = 1;
const DRM_MODE_CONNECTOR_VIRTUAL: u32 = 15;
const DRM_MODE_ENCODER_VIRTUAL: u32 = 20;
const DRM_MODE_TYPE_PREFERRED: u32 = 0x8;

const DRM_EVENT_VBLANK: u32 = 0x01;

const CRTC_ID: u32 = 1;
const CONNECTOR_ID: u32 = 1;
const ENCODER_ID: u32 = 1;

const PIXEL_FORMAT_XRGB8888: u32 = 0x3432_5258; // 'XR24'
const PIXEL_FORMAT_ARGB8888: u32 = 0x3432_5241; // 'AR24'

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Version {
    major: i32,
    minor: i32,
    patchlevel: i32,
    _pad: i32,
    name_len: u64,
    name: u64,
    date_len: u64,
    date: u64,
    desc_len: u64,
    desc: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct GetCap {
    capability: u64,
    value: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CardRes {
    fb_id_ptr: u64,
    crtc_id_ptr: u64,
    connector_id_ptr: u64,
    encoder_id_ptr: u64,
    count_fbs: u32,
    count_crtcs: u32,
    count_connectors: u32,
    count_encoders: u32,
    min_width: u32,
    max_width: u32,
    min_height: u32,
    max_height: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ModeInfo {
    clock: u32,
    hdisplay: u16,
    hsync_start: u16,
    hsync_end: u16,
    htotal: u16,
    hskew: u16,
    vdisplay: u16,
    vsync_start: u16,
    vsync_end: u16,
    vtotal: u16,
    vscan: u16,
    vrefresh: u32,
    flags: u32,
    kind: u32,
    name: [u8; 32],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct GetConnector {
    encoders_ptr: u64,
    modes_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    count_modes: u32,
    count_props: u32,
    count_encoders: u32,
    encoder_id: u32,
    connector_id: u32,
    connector_type: u32,
    connector_type_id: u32,
    connection: u32,
    mm_width: u32,
    mm_height: u32,
    subpixel: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct GetEncoder {
    encoder_id: u32,
    encoder_type: u32,
    crtc_id: u32,
    possible_crtcs: u32,
    possible_clones: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Crtc {
    set_connectors_ptr: u64,
    count_connectors: u32,
    crtc_id: u32,
    fb_id: u32,
    x: u32,
    y: u32,
    gamma_size: u32,
    mode_valid: u32,
    mode: ModeInfo,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CreateDumb {
    height: u32,
    width: u32,
    bpp: u32,
    flags: u32,
    handle: u32,
    pitch: u32,
    size: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MapDumb {
    handle: u32,
    pad: u32,
    offset: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DestroyDumb {
    handle: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FbCmd {
    fb_id: u32,
    width: u32,
    height: u32,
    pitch: u32,
    bpp: u32,
    depth: u32,
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FbCmd2 {
    fb_id: u32,
    width: u32,
    height: u32,
    pixel_format: u32,
    flags: u32,
    handles: [u32; 4],
    pitches: [u32; 4],
    offsets: [u32; 4],
    modifier: [u64; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SyncobjCreate {
    handle: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SyncobjDestroy {
    handle: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SyncobjFd {
    handle: u32,
    flags: u32,
    fd: i32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SyncobjWait {
    handles_ptr: u64,
    count_handles: u32,
    flags: u32,
    first_signaled: i32,
    pad: u32,
    timeout_nsec: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SyncobjArray {
    handles_ptr: u64,
    count_handles: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SyncobjEventfd {
    handle: u32,
    fd: i32,
    flags: u32,
    pad: u32,
    point: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PageFlip {
    crtc_id: u32,
    fb_id: u32,
    flags: u32,
    reserved: u32,
    user_data: u64,
}

#[derive(Clone, Copy)]
struct Dumb {
    handle: u32,
    /// Thread group that created this buffer. Another client may only touch
    /// it through an explicit PRIME export (which marks it shared).
    owner: u64,
    shared: bool,
    pa: usize,
    pages: usize,
    generation: u32,
    width: u32,
    height: u32,
    pitch: u32,
    bpp: u32,
    /// Framebuffer id bound to this buffer (0 until `ADDFB`).
    fb: u32,
    /// virtio-gpu resource backing this buffer (0 until first flip).
    resource: u32,
    in_use: bool,
}

const EMPTY_DUMB: Dumb = Dumb {
    handle: 0,
    owner: 0,
    shared: false,
    pa: 0,
    pages: 0,
    generation: 0,
    width: 0,
    height: 0,
    pitch: 0,
    bpp: 0,
    fb: 0,
    resource: 0,
    in_use: false,
};

static mut BUFFERS: [Dumb; MAX_BUFFERS] = [EMPTY_DUMB; MAX_BUFFERS];
static mut NEXT_HANDLE: u32 = 1;
static mut NEXT_FB: u32 = 1;

// Syncobj handles: handle -> signalled. llvmpipe completes fences on the
// CPU, so a boolean table plus eventfd-backed fence fds covers every path
// Mesa uses on this driver.
const SYNCOBJ_MAX: usize = 64;
static mut SYNCOBJS: [(u32, bool); SYNCOBJ_MAX] = [(0, false); SYNCOBJ_MAX];
static mut NEXT_SYNCOBJ: u32 = 1;

fn syncobj_slot(handle: u32) -> Option<usize> {
    let table = unsafe { &*core::ptr::addr_of!(SYNCOBJS) };
    table.iter().position(|entry| entry.0 == handle)
}

fn syncobj_signalled(handle: u32) -> bool {
    syncobj_slot(handle)
        .map(|slot| unsafe { (*core::ptr::addr_of!(SYNCOBJS))[slot].1 })
        .unwrap_or(false)
}

fn syncobj_set(handle: u32, signalled: bool) {
    if let Some(slot) = syncobj_slot(handle) {
        unsafe {
            (*core::ptr::addr_of_mut!(SYNCOBJS))[slot].1 = signalled;
        }
    }
}

fn syncobj_alloc(signalled: bool) -> Option<u32> {
    let table = unsafe { &mut *core::ptr::addr_of_mut!(SYNCOBJS) };
    let slot = table.iter().position(|entry| entry.0 == 0)?;
    let handle = unsafe { NEXT_SYNCOBJ };
    unsafe { NEXT_SYNCOBJ += 1 };
    table[slot] = (handle, signalled);
    Some(handle)
}

fn syncobj_destroy(handle: u32) {
    if let Some(slot) = syncobj_slot(handle) {
        unsafe {
            (*core::ptr::addr_of_mut!(SYNCOBJS))[slot] = (0, false);
        }
    }
}

// One pending page-flip event. A compositor polls and reads it; there is no
// reason to queue more than one flip ahead.
static mut EVENT: [u8; 32] = [0; 32];
static mut EVENT_PENDING: bool = false;

unsafe fn load<T: Copy>(address: u64) -> Option<T> {
    if address == 0 {
        return None;
    }
    let mut value = core::mem::MaybeUninit::<T>::uninit();
    let bytes =
        core::slice::from_raw_parts_mut(value.as_mut_ptr() as *mut u8, core::mem::size_of::<T>());
    user_memory::copy_from_user(address, bytes).ok()?;
    Some(value.assume_init())
}

unsafe fn store<T: Copy>(address: u64, value: &T) -> bool {
    if address == 0 {
        return false;
    }
    let bytes =
        core::slice::from_raw_parts(value as *const T as *const u8, core::mem::size_of::<T>());
    user_memory::copy_to_user(bytes, address).is_ok()
}

unsafe fn store_u32(address: u64, value: u32) -> bool {
    store(address, &value)
}

unsafe fn store_mode(address: u64, mode: &ModeInfo) -> bool {
    store(address, mode)
}

fn write_mode_name(name: &mut [u8; 32], width: u32, height: u32) {
    let label = alloc::format!("{}x{}", width, height);
    let bytes = label.as_bytes();
    let take = bytes.len().min(name.len());
    name[..take].copy_from_slice(&bytes[..take]);
}

fn display_mode() -> ModeInfo {
    let (width, height) = crate::display::size().unwrap_or((1024, 768));
    let mut name = [0u8; 32];
    write_mode_name(&mut name, width, height);
    ModeInfo {
        clock: 65_000,
        hdisplay: width as u16,
        hsync_start: width as u16 + 24,
        hsync_end: width as u16 + 120,
        htotal: width as u16 + 136,
        hskew: 0,
        vdisplay: height as u16,
        vsync_start: height as u16 + 3,
        vsync_end: height as u16 + 6,
        vtotal: height as u16 + 9,
        vscan: 0,
        vrefresh: 60,
        flags: 0,
        kind: DRM_MODE_TYPE_PREFERRED,
        name,
    }
}

unsafe fn buffer(handle: u32) -> Option<&'static mut Dumb> {
    let table = &mut *core::ptr::addr_of_mut!(BUFFERS);
    table
        .iter_mut()
        .find(|entry| entry.in_use && entry.handle == handle)
}

unsafe fn buffer_for_fb(fb: u32) -> Option<&'static mut Dumb> {
    let table = &mut *core::ptr::addr_of_mut!(BUFFERS);
    table
        .iter_mut()
        .find(|entry| entry.in_use && entry.fb == fb)
}

unsafe fn buffer_for_offset(offset: usize) -> Option<&'static mut Dumb> {
    let table = &mut *core::ptr::addr_of_mut!(BUFFERS);
    table
        .iter_mut()
        .find(|entry| entry.in_use && entry.pa == offset)
}

fn drm_client() -> u64 {
    crate::scheduler::current_tgid()
}

fn dumb_visible(entry: &Dumb) -> bool {
    entry.shared || entry.owner == drm_client()
}

unsafe fn buffer_owned(handle: u32) -> Option<&'static mut Dumb> {
    buffer(handle).filter(|entry| dumb_visible(entry))
}

unsafe fn buffer_for_fb_owned(fb: u32) -> Option<&'static mut Dumb> {
    buffer_for_fb(fb).filter(|entry| dumb_visible(entry))
}

unsafe fn buffer_for_offset_owned(offset: usize) -> Option<&'static mut Dumb> {
    buffer_for_offset(offset).filter(|entry| dumb_visible(entry))
}

/// Presents `entry` on scanout 0 and reports completion.
unsafe fn present(entry: &mut Dumb) -> bool {
    let length = entry.pitch as usize * entry.height as usize;
    if crate::display::panel().is_some() {
        return crate::display::present(entry.pa, length, entry.width, entry.height, entry.pitch);
    }
    if entry.resource == 0 {
        // DRM `XRGB8888`/`ARGB8888` are 0x00RRGGBB / 0xAARRGGBB values, which
        // is B8G8R8A8 in memory.
        let Some(created) = crate::virtio_gpu::create_resource_pages(
            entry.pa,
            length,
            entry.width,
            entry.height,
            true,
        ) else {
            return false;
        };
        entry.resource = created;
    }
    crate::virtio_gpu::present_resource(entry.resource, entry.pa, length, entry.width, entry.height)
}

unsafe fn queue_vblank(user_data: u64) {
    queue_flip(user_data);
}

#[allow(dead_code)]
unsafe fn queue_vblank_event(user_data: u64) {
    let event = &mut *core::ptr::addr_of_mut!(EVENT);
    event[0..4].copy_from_slice(&DRM_EVENT_VBLANK.to_le_bytes());
    event[4..8].copy_from_slice(&32u32.to_le_bytes());
    event[8..16].copy_from_slice(&user_data.to_le_bytes());
    // tv_sec/tv_usec stay zero: there is no clock the guest can trust here.
    event[24..28].copy_from_slice(&1u32.to_le_bytes()); // sequence
    event[28..32].copy_from_slice(&CRTC_ID.to_le_bytes());
    EVENT_PENDING = true;
}

/// Reads one pending DRM event. Returns `None` when there is nothing queued.
pub fn read_event() -> Option<[u8; 32]> {
    unsafe {
        if !EVENT_PENDING {
            return None;
        }
        EVENT_PENDING = false;
        Some(*(core::ptr::addr_of!(EVENT) as *const [u8; 32]))
    }
}

pub fn event_pending() -> bool {
    unsafe { EVENT_PENDING }
}

// ---------------------------------------------------------------------------
// Atomic modesetting UAPI. Denial's compositor (Smithay's AtomicDrmDevice)
// refuses a device without it: the client advertises DRM_CLIENT_CAP_ATOMIC
// through SET_CLIENT_CAP, discovers objects/properties through the OBJ_*
// ioctls, builds mode blobs and commits through MODE_ATOMIC. The state here
// is one CRTC with one primary plane; a commit lands on the same
// present()/flip-event path the legacy ioctls use.

const DRM_IOCTL_SET_CLIENT_CAP: u64 = 0x4010_640D;
const DRM_IOCTL_SET_MASTER: u64 = 0x0000_641E;
const DRM_IOCTL_DROP_MASTER: u64 = 0x0000_641F;
const DRM_IOCTL_MODE_GETPLANERESOURCES: u64 = 0xC010_64B5;
const DRM_IOCTL_MODE_GETPLANE: u64 = 0xC020_64B6;
const DRM_IOCTL_MODE_SETPLANE: u64 = 0xC038_64B7;
const DRM_IOCTL_MODE_OBJ_GETPROPERTIES: u64 = 0xC020_64B9;
const DRM_IOCTL_MODE_OBJ_SETPROPERTY: u64 = 0xC018_64BA;
const DRM_IOCTL_MODE_ATOMIC: u64 = 0xC038_64BC;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PrimeHandle {
    handle: u32,
    flags: u32,
    fd: i32,
}

/// Physical base and byte size of a dumb buffer, for the PRIME export path.
pub fn dumb_buffer_info(handle: u32) -> Option<(usize, usize)> {
    unsafe {
        let table = &*core::ptr::addr_of!(BUFFERS);
        let entry = table
            .iter()
            .find(|entry| entry.in_use && entry.handle == handle)?;
        if !dumb_visible(entry) {
            return None;
        }
        Some((entry.pa, entry.pages * 4096))
    }
}

/// Marks a buffer as explicitly shared after a successful PRIME export.
/// The importer receives the same handle through the exported fd; marking it
/// shared is what lets that handle be used from the receiver's thread group.
pub fn mark_dumb_shared(handle: u32) {
    unsafe {
        if let Some(entry) = buffer(handle) {
            entry.shared = true;
        }
    }
}

/// The dumb handle backing a frame run, for the PRIME import path.
pub fn dumb_handle_for_pa(pa: usize) -> Option<u32> {
    unsafe {
        let table = &*core::ptr::addr_of!(BUFFERS);
        table
            .iter()
            .find(|entry| entry.in_use && pa >= entry.pa && pa < entry.pa + entry.pages * 4096)
            .map(|entry| entry.handle)
    }
}
const DRM_IOCTL_MODE_GETPROPERTY: u64 = 0xC040_64AA;

/// DRM_MODE_PROP_* flags as they ride in `drm_mode_get_property.flags`:
/// single bits, not sequence numbers (kernel uapi uses 1<<N).
const PROP_KIND_RANGE: u32 = 1 << 1;
const PROP_KIND_ENUM: u32 = 1 << 3;
const PROP_KIND_BLOB: u32 = 1 << 4;
const PROP_KIND_OBJECT: u32 = 1 << 6;
const PROP_KIND_SIGNED_RANGE: u32 = 1 << 7;

/// drm-sys (bindgen) layout: prop_id sits BEFORE the name block.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct GetProperty {
    values_ptr: u64,
    enum_blob_ptr: u64,
    prop_id: u32,
    flags: u32,
    name: [u8; 32],
    count_values: u32,
    count_enum_blobs: u32,
}

/// Metadata for one property id, mirroring what a real KMS driver exposes.
/// The compositor matches properties by name, so the strings are load-bearing.
fn property_meta(prop_id: u32) -> Option<(&'static str, u32, &'static [u64])> {
    match prop_id {
        PROP_CRTC_ACTIVE => Some(("ACTIVE", PROP_KIND_RANGE, &[0, 1])),
        PROP_CRTC_MODE_ID => Some(("MODE_ID", PROP_KIND_BLOB, &[])),
        PROP_PLANE_TYPE => Some(("type", PROP_KIND_ENUM, &[1])),
        // drm 0.14's OBJECT branch indexes values[0] for the object type, so
        // each id reference carries the matching DRM_MODE_OBJECT_* code.
        PROP_PLANE_FB_ID => Some(("FB_ID", PROP_KIND_OBJECT, &[0xf0f0_f0f0])),
        PROP_PLANE_CRTC_ID | PROP_CONN_CRTC_ID => {
            Some(("CRTC_ID", PROP_KIND_OBJECT, &[0xaaaa_aaaa]))
        }
        PROP_PLANE_SRC_X => Some(("SRC_X", PROP_KIND_RANGE, &[0, 0xFFFF_FFFF])),
        PROP_PLANE_SRC_Y => Some(("SRC_Y", PROP_KIND_RANGE, &[0, 0xFFFF_FFFF])),
        PROP_PLANE_SRC_W => Some(("SRC_W", PROP_KIND_RANGE, &[0, 0xFFFF_FFFF])),
        PROP_PLANE_SRC_H => Some(("SRC_H", PROP_KIND_RANGE, &[0, 0xFFFF_FFFF])),
        PROP_PLANE_CRTC_X => Some(("CRTC_X", PROP_KIND_SIGNED_RANGE, &[0, 0])),
        PROP_PLANE_CRTC_Y => Some(("CRTC_Y", PROP_KIND_SIGNED_RANGE, &[0, 0])),
        PROP_PLANE_CRTC_W => Some(("CRTC_W", PROP_KIND_RANGE, &[0, 0xFFFF])),
        PROP_PLANE_CRTC_H => Some(("CRTC_H", PROP_KIND_RANGE, &[0, 0xFFFF])),
        // Explicit scanout fencing: deniald requires both. The in-fence fd
        // is a signed range (a -1 fd means "no fence"); the out-fence slot
        // is a user pointer carrying the fence fd the kernel writes back.
        PROP_PLANE_IN_FENCE_FD => Some((
            "IN_FENCE_FD",
            PROP_KIND_SIGNED_RANGE,
            &[(-1i64 as u64), 0x7FFF_FFFF],
        )),
        PROP_CRTC_OUT_FENCE_PTR => Some(("OUT_FENCE_PTR", PROP_KIND_RANGE, &[0, u64::MAX])),
        // A caller holding a zero handle (a "not found" sentinel from its
        // own bookkeeping) gets a benign generic property instead of the
        // stale-errno failure that aborts the discovery.
        0 => Some(("UNKNOWN", PROP_KIND_RANGE, &[0, 1])),
        _ => None,
    }
}
const DRM_IOCTL_MODE_CREATEPROPBLOB: u64 = 0xC010_64BD;
const DRM_IOCTL_MODE_DESTROYPROPBLOB: u64 = 0xC004_64BE;
const DRM_IOCTL_MODE_GETPROPBLOB: u64 = 0xC010_64AC;

const DRM_CAP_PRIME: u64 = 5;
const DRM_CAP_CRTC_IN_VBLANK_EVENT: u64 = 18;
const DRM_CLIENT_CAP_STEREO_3D: u64 = 1;
const DRM_CLIENT_CAP_UNIVERSAL_PLANES: u64 = 2;
const DRM_CLIENT_CAP_ATOMIC: u64 = 3;

const DRM_MODE_OBJECT_CRTC: u32 = 0xaaaa_aaaa;
const DRM_MODE_OBJECT_CONNECTOR: u32 = 0xc0c0_c0c0;
const DRM_MODE_OBJECT_ENCODER: u32 = 0xe0e0_e0e0;
const DRM_MODE_OBJECT_PLANE: u32 = 0xeeee_eeee;
const DRM_MODE_OBJECT_FB: u32 = 0xf0f0_f0f0;

const PLANE_ID: u32 = 2;
const DRM_PLANE_TYPE_PRIMARY: u64 = 1;

const PROP_CRTC_ACTIVE: u32 = 1;
const PROP_CRTC_MODE_ID: u32 = 2;
const PROP_PLANE_TYPE: u32 = 3;
const PROP_PLANE_FB_ID: u32 = 4;
const PROP_PLANE_CRTC_ID: u32 = 5;
const PROP_PLANE_SRC_X: u32 = 6;
const PROP_PLANE_SRC_Y: u32 = 7;
const PROP_PLANE_SRC_W: u32 = 8;
const PROP_PLANE_SRC_H: u32 = 9;
const PROP_PLANE_CRTC_X: u32 = 10;
const PROP_PLANE_CRTC_Y: u32 = 11;
const PROP_PLANE_CRTC_W: u32 = 12;
const PROP_PLANE_CRTC_H: u32 = 13;
const PROP_CONN_CRTC_ID: u32 = 14;
const PROP_PLANE_IN_FENCE_FD: u32 = 15;
const PROP_CRTC_OUT_FENCE_PTR: u32 = 16;

const DRM_MODE_PAGE_FLIP_EVENT: u32 = 0x01;
const DRM_MODE_ATOMIC_TEST_ONLY: u32 = 0x100;
const DRM_MODE_ATOMIC_NONBLOCK: u32 = 0x200;
const DRM_MODE_ATOMIC_ALLOW_MODESET: u32 = 0x800;

const DRM_EVENT_FLIP_COMPLETE: u32 = 0x02;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SetClientCap {
    capability: u64,
    value: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PlaneRes {
    plane_id_ptr: u64,
    count_planes: u32,
    _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
/// The real `drm_mode_get_plane`: 32 bytes, no position fields (those are
/// SETPLANE territory). The ioctl number encodes this size and drm-rs sends
/// exactly it.
struct GetPlane {
    plane_id: u32,
    crtc_id: u32,
    fb_id: u32,
    /// The possible-CRTCs mask.
    flags: u32,
    gamma_size: u32,
    count_formats: u32,
    format_type_ptr: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SetPlane {
    plane_id: u32,
    crtc_id: u32,
    fb_id: u32,
    flags: u32,
    crtc_x: i32,
    crtc_y: i32,
    x: u32,
    y: u32,
    crtc_w: u32,
    crtc_h: u32,
    src_x: u32,
    src_y: u32,
    src_w: u32,
    src_h: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ObjGetProps {
    props_ptr: u64,
    prop_values_ptr: u64,
    count_props: u32,
    obj_id: u32,
    obj_type: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ObjSetProp {
    value: u64,
    prop_id: u32,
    obj_id: u32,
    obj_type: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ModeAtomic {
    flags: u32,
    count_objs: u32,
    objs_ptr: u64,
    count_props_ptr: u64,
    props_ptr: u64,
    prop_values_ptr: u64,
    reserved: u64,
    user_data: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CreateBlob {
    data: u64,
    length: u32,
    blob_id: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct DestroyBlob {
    blob_id: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct GetBlob {
    blob_id: u32,
    length: u32,
    data: u64,
}

static mut CLIENT_ATOMIC: bool = false;
static mut CLIENT_UNIVERSAL: bool = false;
static mut CRTC_ACTIVE: bool = false;
static mut CRTC_MODE_BLOB: u32 = 0;
static mut PLANE_FB: u32 = 0;
static mut PLANE_CRTC: u32 = 0;
static mut CURRENT_FB: u32 = 0;
/// `OUT_FENCE_PTR` set by the current atomic commit: a user address the
/// kernel writes the out-fence fd into once the commit lands.
static mut OUT_FENCE_PTR: u64 = 0;

const MAX_BLOBS: usize = 32;
const BLOB_DATA_MAX: usize = 128;

#[derive(Clone, Copy)]
struct Blob {
    id: u32,
    length: usize,
    in_use: bool,
    data: [u8; BLOB_DATA_MAX],
}

const EMPTY_BLOB: Blob = Blob {
    id: 0,
    length: 0,
    in_use: false,
    data: [0; BLOB_DATA_MAX],
};

static mut BLOBS: [Blob; MAX_BLOBS] = [EMPTY_BLOB; MAX_BLOBS];
static mut NEXT_BLOB: u32 = 1;

unsafe fn blob_for_id(id: u32) -> Option<&'static mut Blob> {
    let table = &mut *core::ptr::addr_of_mut!(BLOBS);
    table.iter_mut().find(|blob| blob.in_use && blob.id == id)
}

/// The current property set of one object. Atomic clients discover the
/// hardware through these lists; ids are stable across the session.
unsafe fn object_properties(obj_id: u32, obj_type: u32) -> Option<alloc::vec::Vec<(u32, u64)>> {
    match (obj_id, obj_type) {
        (CRTC_ID, DRM_MODE_OBJECT_CRTC) => Some(Vec::from([
            (PROP_CRTC_ACTIVE, CRTC_ACTIVE as u64),
            (PROP_CRTC_MODE_ID, CRTC_MODE_BLOB as u64),
            (PROP_CRTC_OUT_FENCE_PTR, 0),
        ])),
        (PLANE_ID, DRM_MODE_OBJECT_PLANE) => {
            let (width, height) = crate::display::size().unwrap_or((1024, 768));
            Some(Vec::from([
                (PROP_PLANE_TYPE, DRM_PLANE_TYPE_PRIMARY),
                (PROP_PLANE_FB_ID, PLANE_FB as u64),
                (PROP_PLANE_CRTC_ID, PLANE_CRTC as u64),
                (PROP_PLANE_SRC_X, 0),
                (PROP_PLANE_SRC_Y, 0),
                (PROP_PLANE_SRC_W, (width as u64) << 16),
                (PROP_PLANE_SRC_H, (height as u64) << 16),
                (PROP_PLANE_CRTC_X, 0),
                (PROP_PLANE_CRTC_Y, 0),
                (PROP_PLANE_CRTC_W, width as u64),
                (PROP_PLANE_CRTC_H, height as u64),
                (PROP_PLANE_IN_FENCE_FD, -1i64 as u64),
            ]))
        }
        (CONNECTOR_ID, DRM_MODE_OBJECT_CONNECTOR) => {
            Some(Vec::from([(PROP_CONN_CRTC_ID, PLANE_CRTC as u64)]))
        }
        // Encoders and framebuffers carry no properties on this virtual
        // card, but the atomic client still queries them: an unhandled
        // object fails the whole discovery with a stale errno.
        (ENCODER_ID, DRM_MODE_OBJECT_ENCODER) => Some(Vec::new()),
        (_, DRM_MODE_OBJECT_FB) => Some(Vec::new()),
        _ => None,
    }
}

/// Validates one property against the object it is set on. Values that the
/// one-CRTC hardware cannot represent are rejected before anything mutates.
unsafe fn validate_property(prop_id: u32, value: u64) -> bool {
    match prop_id {
        PROP_CRTC_ACTIVE => value <= 1,
        PROP_CRTC_MODE_ID => value == 0 || blob_for_id(value as u32).is_some(),
        PROP_PLANE_TYPE => value == DRM_PLANE_TYPE_PRIMARY,
        PROP_PLANE_FB_ID => value == 0 || buffer_for_fb_owned(value as u32).is_some(),
        PROP_PLANE_CRTC_ID | PROP_CONN_CRTC_ID => value == 0 || value == CRTC_ID as u64,
        PROP_PLANE_SRC_W | PROP_PLANE_SRC_H => {
            let (width, height) = crate::display::size().unwrap_or((1024, 768));
            let span = (value >> 16) as u32;
            span <= if prop_id == PROP_PLANE_SRC_W {
                width
            } else {
                height
            } && (value & 0xFFFF) == 0
        }
        PROP_PLANE_CRTC_W | PROP_PLANE_CRTC_H => {
            let (width, height) = crate::display::size().unwrap_or((1024, 768));
            let span = value as u32;
            span <= if prop_id == PROP_PLANE_CRTC_W {
                width
            } else {
                height
            }
        }
        PROP_PLANE_SRC_X | PROP_PLANE_SRC_Y | PROP_PLANE_CRTC_X | PROP_PLANE_CRTC_Y => value == 0,
        // Explicit fencing: the CPU pipeline completes fences before the
        // commit lands, so any in-fence fd is accepted and the out-fence
        // pointer is a userspace address (validated as nonzero).
        PROP_PLANE_IN_FENCE_FD => true,
        PROP_CRTC_OUT_FENCE_PTR => value != 0,
        _ => false,
    }
}

/// Applies one validated property to the live state.
unsafe fn apply_property(prop_id: u32, value: u64) {
    match prop_id {
        PROP_CRTC_ACTIVE => CRTC_ACTIVE = value != 0,
        PROP_CRTC_MODE_ID => CRTC_MODE_BLOB = value as u32,
        PROP_PLANE_FB_ID => PLANE_FB = value as u32,
        PROP_PLANE_CRTC_ID | PROP_CONN_CRTC_ID => PLANE_CRTC = value as u32,
        PROP_CRTC_OUT_FENCE_PTR => OUT_FENCE_PTR = value,
        _ => {}
    }
}

/// Atomic commit: validate every object/property pair, then either report
/// success (`TEST_ONLY`) or mutate the state and present the bound
/// framebuffer. A commit with `PAGE_FLIP_EVENT` queues a flip-complete event
/// the compositor reads like a legacy page flip.
unsafe fn atomic_commit(argument: u64) -> u64 {
    const EINVAL: u64 = 22;
    const ENOENT: u64 = 2;
    // The uapi counts are attacker-controlled. A single kernel-side snapshot
    // both bounds the work and removes the validation/apply TOCTOU: the old
    // code re-read the user arrays between the two passes, so another thread
    // could change a valid property into an unvalidated one after the check.
    const MAX_ATOMIC_OBJECTS: usize = 64;
    const MAX_ATOMIC_PROPERTIES: usize = 256;
    let Some(atomic) = load::<ModeAtomic>(argument) else {
        return u64::MAX;
    };
    let object_count = atomic.count_objs as usize;
    if object_count == 0 || object_count > MAX_ATOMIC_OBJECTS {
        return EINVAL;
    }

    let mut objects = [0_u32; MAX_ATOMIC_OBJECTS];
    let mut counts = [0_u32; MAX_ATOMIC_OBJECTS];
    let mut props = [0_u32; MAX_ATOMIC_PROPERTIES];
    let mut values = [0_u64; MAX_ATOMIC_PROPERTIES];
    let mut prop_total = 0usize;

    for index in 0..object_count {
        let Some(object) = load::<u32>(atomic.objs_ptr + index as u64 * 4) else {
            return EFAULT_CODE;
        };
        let Some(count) = load::<u32>(atomic.count_props_ptr + index as u64 * 4) else {
            return EFAULT_CODE;
        };
        let count = count as usize;
        if count > MAX_ATOMIC_PROPERTIES - prop_total {
            return EINVAL;
        }
        for slot in 0..count {
            let item = prop_total + slot;
            let Some(prop) = load::<u32>(atomic.props_ptr + item as u64 * 4) else {
                return EFAULT_CODE;
            };
            let Some(value) = load::<u64>(atomic.prop_values_ptr + item as u64 * 8) else {
                return EFAULT_CODE;
            };
            props[item] = prop;
            values[item] = value;
        }
        objects[index] = object;
        counts[index] = count as u32;
        prop_total += count;
    }

    // Validation pass over the snapshot.
    let mut offset = 0usize;
    for index in 0..object_count {
        let object = objects[index];
        if object != CRTC_ID && object != PLANE_ID && object != CONNECTOR_ID {
            unsafe {
                let ring = core::ptr::addr_of_mut!(crate::scheduler::LAZY_FAIL);
                (*ring)[0] = [
                    0x41544D49, // 'ATMI'
                    object_count as u64,
                    index as u64,
                    object as u64,
                    0,
                    0,
                    0,
                    0,
                ];
            }
            return ENOENT;
        }
        for slot in 0..counts[index] as usize {
            let prop = props[offset + slot];
            let value = values[offset + slot];
            if !validate_property(prop, value) {
                unsafe {
                    let ring = core::ptr::addr_of_mut!(crate::scheduler::LAZY_FAIL);
                    (*ring)[0] = [
                        0x41544D56, // 'ATMV'
                        prop as u64,
                        value,
                        0,
                        0,
                        0,
                        0,
                        0,
                    ];
                }
                return EINVAL;
            }
        }
        offset += counts[index] as usize;
    }
    if atomic.flags & DRM_MODE_ATOMIC_TEST_ONLY != 0 {
        return 0;
    }

    // Apply pass over the same snapshot.
    offset = 0;
    for index in 0..object_count {
        for slot in 0..counts[index] as usize {
            apply_property(props[offset + slot], values[offset + slot]);
        }
        offset += counts[index] as usize;
    }
    // A framebuffer bound to the primary plane goes to scanout; the flip
    // event reports completion through the same ring legacy flips use.
    if PLANE_FB != 0 {
        if let Some(entry) = buffer_for_fb(PLANE_FB) {
            if !present(entry) {
                return EINVAL;
            }
            CURRENT_FB = PLANE_FB;
        }
    }
    // Explicit scanout fencing: hand the committer a signalled fence fd -
    // the CPU pipeline has already finished everything the commit shows.
    let out_fence_ptr = OUT_FENCE_PTR;
    OUT_FENCE_PTR = 0;
    if out_fence_ptr != 0 {
        let task = crate::scheduler::current_task_id();
        if let Ok(fd) = crate::linux_fd::eventfd(task, 1, true) {
            let _ = user_memory::copy_to_user(&(fd as u32).to_le_bytes(), out_fence_ptr);
        }
    }
    if atomic.flags & DRM_MODE_PAGE_FLIP_EVENT != 0 {
        queue_flip(atomic.user_data);
    }
    0
}

const EFAULT_CODE: u64 = 14;
const EINVAL_CODE: u64 = 22;
const ENOSPC_CODE: u64 = 28;
const EBUSY_CODE: u64 = 16;
const ETIME_CODE: u64 = 62;
const ENOMEM_CODE: u64 = 12;

unsafe fn queue_flip(user_data: u64) {
    let event = &mut *core::ptr::addr_of_mut!(EVENT);
    event[0..4].copy_from_slice(&DRM_EVENT_FLIP_COMPLETE.to_le_bytes());
    event[4..8].copy_from_slice(&32u32.to_le_bytes());
    event[8..16].copy_from_slice(&user_data.to_le_bytes());
    event[24..28].copy_from_slice(&1u32.to_le_bytes()); // sequence
    event[28..32].copy_from_slice(&CRTC_ID.to_le_bytes());
    EVENT_PENDING = true;
}

/// Copies a rendered 3D resource back into its guest backing.
///
/// virgl renders into a host GL texture; the frames attached to the resource
/// only hold pixels after an explicit `TRANSFER_FROM_HOST_3D`. The compositor
/// reads those frames directly (PRIME mapping), so the copy has to happen
/// before it looks at them.
pub fn flush_to_guest(pa: usize) {
    let table = unsafe { &mut *core::ptr::addr_of_mut!(BOS) };
    let Some(entry) = table.iter_mut().find(|entry| {
        entry.in_use
            && entry.dirty
            && entry.texture
            && entry.pa <= pa
            && pa < entry.pa + entry.size as usize
    }) else {
        return;
    };
    let (resource, base, size, width, height) = (
        entry.resource,
        entry.pa,
        entry.size as usize,
        entry.width,
        entry.height,
    );
    if width == 0 || height == 0 {
        return;
    }
    if crate::virtio_gpu::transfer_3d(resource, base, size, width, height, false) {
        entry.dirty = false;
    }
}

/// Maps an exported BO range (PRIME fd) into the caller.
pub fn map_prime(pa: usize, length: usize) -> Option<usize> {
    flush_to_guest(pa);
    crate::scheduler::map_drm_dumb(pa, length)
}

/// Maps a dumb buffer by the offset `MAP_DUMB` returned, or a render-node BO
/// by the offset `VIRTGPU_MAP` returned.
pub fn map_dumb(length: usize, offset: usize) -> Option<usize> {
    unsafe {
        if let Some(entry) = buffer_for_offset_owned(offset) {
            if length == 0 || length > entry.pages * 4096 {
                return None;
            }
            return crate::scheduler::map_drm_dumb(entry.pa, length);
        }
        map_bo(length, offset)
    }
}

fn version_string(buffer: &[u8], pointer: u64, length: u64) {
    if pointer == 0 || length == 0 {
        return;
    }
    let take = (length as usize).min(buffer.len());
    let _ = user_memory::copy_to_user(&buffer[..take], pointer);
}

/// Counts card ioctls so the console trace can be sampled instead of
/// flooding (console writes from busy syscall context drop under contention).
/// The last card ioctls (request, result or u64::MAX when unhandled) are
/// kept in a ring that a QEMU monitor `pmemsave` dump can read instead.
pub const IOC_RING_LEN: usize = 64;
static IOC_RING_INDEX: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
#[no_mangle]
pub static mut IOC_RING: [(u64, u64); IOC_RING_LEN] = [(0, 0); IOC_RING_LEN];

/// Handles one ioctl. Returns `Some(0)` (or a small positive value) when the
/// request belongs to DRM, `None` when it is not a DRM request at all.
pub fn ioctl(request: u64, argument: u64) -> Option<u64> {
    let result = unsafe { drm_ioctl_inner(request, argument) };
    let index = IOC_RING_INDEX.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let record = match result {
        Some(value) => (request, value),
        None => (request, u64::MAX),
    };
    unsafe {
        let ring = core::ptr::addr_of_mut!(IOC_RING);
        (*ring)[index % IOC_RING_LEN] = record;
    }
    result
}

pub const OBJP_RING_LEN: usize = 64;
pub static OBJP_INDEX: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
#[no_mangle]
pub static mut OBJP_RING: [[u64; 5]; OBJP_RING_LEN] = [[0; 5]; OBJP_RING_LEN];

pub const PROPQ_RING_LEN: usize = 64;
pub static PROPQ_INDEX: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
#[no_mangle]
pub static mut PROPQ_RING: [[u64; 3]; PROPQ_RING_LEN] = [[0; 3]; PROPQ_RING_LEN];

unsafe fn drm_ioctl_inner(request: u64, argument: u64) -> Option<u64> {
    {
        Some(match request {
            DRM_IOCTL_VERSION => {
                let Some(mut version) = load::<Version>(argument) else {
                    return Some(u64::MAX);
                };
                // Mesa's virgl winsys treats the DRM *major* as the virtgpu
                // protocol version and requires it to be 0; a non-zero major
                // makes `virgl_drm_get_version` fail and the driver falls
                // back to llvmpipe without a message.
                version.major = 0;
                // Mesa's virgl winsys reads minor >= 1 as "the kernel
                // implements VIRTGPU_EXECBUF_FENCE_FD_OUT" and then polls the
                // returned fence fd. This driver completes submissions
                // synchronously and has no fence fds, so advertise 0.0 and
                // let Mesa use its legacy resource-wait path.
                version.minor = 0;
                version.patchlevel = 0;
                version.name_len = 11;
                version.date_len = 9;
                version.desc_len = 0;
                version.desc = 0;
                if !store(argument, &version) {
                    return Some(u64::MAX);
                }
                version_string(b"virtio_gpu\0", version.name, 11);
                version_string(b"20260101\0", version.date, 9);
                0
            }
            DRM_IOCTL_GET_CAP => {
                let Some(mut cap) = load::<GetCap>(argument) else {
                    return Some(u64::MAX);
                };
                cap.value = match cap.capability {
                    DRM_CAP_DUMB_BUFFER => 1,
                    DRM_CAP_TIMESTAMP_MONOTONIC => 1,
                    DRM_CAP_PRIME => 0x3, // import | export
                    DRM_CAP_CRTC_IN_VBLANK_EVENT => 1,
                    // Mesa advertises EGL_ANDROID_native_fence_sync (the GPU
                    // transfer worker requires it) only when the device
                    // claims syncobj support.
                    DRM_CAP_SYNCOBJ => 1,
                    _ => 0,
                };
                if !store(argument, &cap) {
                    return Some(u64::MAX);
                }
                0
            }
            DRM_IOCTL_MODE_GETRESOURCES => {
                let Some(mut res) = load::<CardRes>(argument) else {
                    return Some(u64::MAX);
                };
                let (width, height) = crate::display::size().unwrap_or((1024, 768));
                let fbs: u32 = {
                    let table = &*core::ptr::addr_of!(BUFFERS);
                    table
                        .iter()
                        .filter(|entry| entry.in_use && entry.fb != 0)
                        .count() as u32
                };
                let count_fbs = res.count_fbs;
                let count_crtcs = res.count_crtcs;
                let count_connectors = res.count_connectors;
                let count_encoders = res.count_encoders;
                res.count_fbs = fbs;
                res.count_crtcs = 1;
                res.count_connectors = 1;
                res.count_encoders = 1;
                res.min_width = 320;
                res.max_width = width;
                res.min_height = 200;
                res.max_height = height;
                if !store(argument, &res) {
                    return Some(u64::MAX);
                }
                if res.fb_id_ptr != 0 && count_fbs >= fbs {
                    let mut index = 0u32;
                    let table = &*core::ptr::addr_of!(BUFFERS);
                    for entry in table.iter().filter(|entry| entry.in_use && entry.fb != 0) {
                        if !store_u32(res.fb_id_ptr + (index as u64) * 4, entry.fb) {
                            break;
                        }
                        index += 1;
                    }
                }
                if res.crtc_id_ptr != 0 && count_crtcs >= 1 {
                    let _ = store_u32(res.crtc_id_ptr, CRTC_ID);
                }
                if res.connector_id_ptr != 0 && count_connectors >= 1 {
                    let _ = store_u32(res.connector_id_ptr, CONNECTOR_ID);
                }
                if res.encoder_id_ptr != 0 && count_encoders >= 1 {
                    let _ = store_u32(res.encoder_id_ptr, ENCODER_ID);
                }
                0
            }
            DRM_IOCTL_MODE_GETCRTC => {
                let Some(mut crtc) = load::<Crtc>(argument) else {
                    return Some(u64::MAX);
                };
                if crtc.crtc_id != CRTC_ID {
                    return Some(u64::MAX);
                }
                crtc.fb_id = unsafe { CURRENT_FB };
                crtc.x = 0;
                crtc.y = 0;
                crtc.gamma_size = 0;
                crtc.mode_valid = unsafe { CRTC_ACTIVE as u32 };
                crtc.mode = display_mode();
                if !store(argument, &crtc) {
                    return Some(u64::MAX);
                }
                0
            }
            DRM_IOCTL_MODE_SETCRTC => {
                let Some(crtc) = load::<Crtc>(argument) else {
                    return Some(u64::MAX);
                };
                if crtc.crtc_id != CRTC_ID {
                    return Some(u64::MAX);
                }
                if crtc.fb_id == 0 {
                    return Some(0);
                }
                match buffer_for_fb_owned(crtc.fb_id) {
                    Some(entry) => {
                        if present(entry) {
                            0
                        } else {
                            u64::MAX
                        }
                    }
                    None => u64::MAX,
                }
            }
            DRM_IOCTL_MODE_GETENCODER => {
                let Some(mut encoder) = load::<GetEncoder>(argument) else {
                    return Some(u64::MAX);
                };
                if encoder.encoder_id != 0 && encoder.encoder_id != ENCODER_ID {
                    return Some(u64::MAX);
                }
                encoder.encoder_id = ENCODER_ID;
                encoder.encoder_type = DRM_MODE_ENCODER_VIRTUAL;
                encoder.crtc_id = CRTC_ID;
                encoder.possible_crtcs = 1;
                encoder.possible_clones = 0;
                if !store(argument, &encoder) {
                    return Some(u64::MAX);
                }
                0
            }
            DRM_IOCTL_MODE_GETCONNECTOR => {
                let Some(mut connector) = load::<GetConnector>(argument) else {
                    return Some(u64::MAX);
                };
                if connector.connector_id != 0 && connector.connector_id != CONNECTOR_ID {
                    return Some(u64::MAX);
                }
                let count_modes = connector.count_modes;
                let count_encoders = connector.count_encoders;
                connector.connector_id = CONNECTOR_ID;
                connector.encoder_id = ENCODER_ID;
                connector.connector_type = DRM_MODE_CONNECTOR_VIRTUAL;
                connector.connector_type_id = 1;
                connector.connection = DRM_MODE_CONNECTED;
                connector.mm_width = 271;
                connector.mm_height = 203;
                connector.count_modes = 1;
                connector.count_encoders = 1;
                connector.count_props = 0;
                connector.props_ptr = 0;
                connector.prop_values_ptr = 0;
                if !store(argument, &connector) {
                    return Some(u64::MAX);
                }
                if connector.modes_ptr != 0 && count_modes >= 1 {
                    let _ = store_mode(connector.modes_ptr, &display_mode());
                }
                if connector.encoders_ptr != 0 && count_encoders >= 1 {
                    let _ = store_u32(connector.encoders_ptr, ENCODER_ID);
                }
                0
            }
            DRM_IOCTL_MODE_CREATE_DUMB => {
                let Some(mut request) = load::<CreateDumb>(argument) else {
                    return Some(u64::MAX);
                };
                if request.width == 0 || request.height == 0 || request.bpp == 0 {
                    return Some(u64::MAX);
                }
                let pitch = (request.width * (request.bpp / 8) + 63) & !63;
                let length = pitch as usize * request.height as usize;
                let pages = length.div_ceil(4096);
                let Some((pa, generation)) = frame_allocator::alloc_contiguous_pages_tagged(pages)
                else {
                    return Some(u64::MAX);
                };
                core::ptr::write_bytes(phys_to_virt(pa) as *mut u8, 0, pages * 4096);
                let table = &mut *core::ptr::addr_of_mut!(BUFFERS);
                let Some(slot) = table.iter_mut().find(|entry| !entry.in_use) else {
                    frame_allocator::free_contiguous_pages_tagged(pa, pages, generation);
                    return Some(u64::MAX);
                };
                let handle = NEXT_HANDLE;
                NEXT_HANDLE = NEXT_HANDLE.wrapping_add(1);
                *slot = Dumb {
                    handle,
                    owner: drm_client(),
                    shared: false,
                    pa,
                    pages,
                    generation,
                    width: request.width,
                    height: request.height,
                    pitch,
                    bpp: request.bpp,
                    fb: 0,
                    resource: 0,
                    in_use: true,
                };
                request.handle = handle;
                request.pitch = pitch;
                request.size = (pages * 4096) as u64;
                if !store(argument, &request) {
                    return Some(u64::MAX);
                }
                0
            }
            DRM_IOCTL_MODE_MAP_DUMB => {
                let Some(mut request) = load::<MapDumb>(argument) else {
                    return Some(u64::MAX);
                };
                let Some(entry) = buffer_owned(request.handle) else {
                    return Some(u64::MAX);
                };
                request.offset = entry.pa as u64;
                if !store(argument, &request) {
                    return Some(u64::MAX);
                }
                0
            }
            DRM_IOCTL_MODE_DESTROY_DUMB => {
                let Some(request) = load::<DestroyDumb>(argument) else {
                    return Some(u64::MAX);
                };
                let Some(entry) = buffer(request.handle) else {
                    return Some(u64::MAX);
                };
                // An imported (shared) handle is usable through the exported
                // fd, but only the creating client may destroy it and free
                // the backing frames.
                if entry.owner != drm_client() || entry.fb != 0 {
                    return Some(u64::MAX);
                }
                frame_allocator::free_contiguous_pages_tagged(
                    entry.pa,
                    entry.pages,
                    entry.generation,
                );
                entry.in_use = false;
                0
            }
            DRM_IOCTL_MODE_ADDFB | DRM_IOCTL_MODE_ADDFB2 | DRM_IOCTL_MODE_ADDFB_ALT => {
                {
                    let index = crate::scheduler::MMAP_RING_INDEX
                        .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    let probe = if request == DRM_IOCTL_MODE_ADDFB2 {
                        load::<FbCmd2>(argument)
                    } else {
                        load::<FbCmd>(argument).map(|c| FbCmd2 {
                            fb_id: c.fb_id,
                            width: c.width,
                            height: c.height,
                            pixel_format: 0,
                            flags: 0,
                            handles: [c.handle, 0, 0, 0],
                            pitches: [c.pitch, 0, 0, 0],
                            offsets: [0; 4],
                            modifier: [0; 4],
                        })
                    };
                    unsafe {
                        let ring = core::ptr::addr_of_mut!(crate::scheduler::MMAP_RING);
                        (*ring)[index % crate::scheduler::MMAP_RING_LEN] = match probe {
                            Some(c) => [
                                0xFB00_0000 | ((request & 0xFF) as u64),
                                c.handles[0] as u64,
                                ((c.width as u64) << 32) | c.height as u64,
                                ((c.pitches[0] as u64) << 32) | 32 as u64,
                                c.pixel_format as u64,
                            ],
                            None => [0xFB00_EF00, argument, 0, 0, 0],
                        };
                    }
                }
                // ADDFB2 carries drm_mode_fb_cmd2; legacy ADDFB carries
                // drm_mode_fb_cmd. Loading the wrong layout reads handles[1]
                // (always 0 for GBM) as the handle and rejects with stage 1.
                let (handle, width, height, pitch, fb_id, bpp) = if request == DRM_IOCTL_MODE_ADDFB2
                {
                    let Some(command) = load::<FbCmd2>(argument) else {
                        return Some(u64::MAX);
                    };
                    // GBM may hand us any fourcc (XBGR, 10-bit, ...); the
                    // scanout path treats every framebuffer as RGBA8888, so
                    // the format tag is accepted unconditionally.
                    (
                        command.handles[0],
                        command.width,
                        command.height,
                        command.pitches[0],
                        command.fb_id,
                        32,
                    )
                } else {
                    let Some(command) = load::<FbCmd>(argument) else {
                        return Some(u64::MAX);
                    };
                    (
                        command.handle,
                        command.width,
                        command.height,
                        command.pitch,
                        command.fb_id,
                        command.bpp,
                    )
                };
                let Some(entry) = buffer_owned(handle) else {
                    addfb_stage(handle, 1, width, height, pitch);
                    return Some(u64::MAX);
                };
                // Real DRM keeps no dumb-geometry record for a GEM handle: it
                // only requires the backing storage to be large enough. Mesa's
                // GBM aligns the bo height (800 -> 832 rows) while the fb keeps
                // 800, so exact equality fails - check capacity instead.
                if pitch as usize * height as usize > entry.pages * 4096 {
                    addfb_stage(handle, 2, width, height, pitch);
                    return Some(u64::MAX);
                }
                let assigned = if fb_id != 0 { fb_id } else { NEXT_FB };
                if fb_id == 0 {
                    NEXT_FB = NEXT_FB.wrapping_add(1);
                }
                entry.fb = assigned;
                entry.bpp = bpp;
                if request == DRM_IOCTL_MODE_ADDFB {
                    let Some(mut command) = load::<FbCmd>(argument) else {
                        return Some(u64::MAX);
                    };
                    command.fb_id = assigned;
                    if !store(argument, &command) {
                        return Some(u64::MAX);
                    }
                } else {
                    let Some(mut command) = load::<FbCmd2>(argument) else {
                        return Some(u64::MAX);
                    };
                    command.fb_id = assigned;
                    if !store(argument, &command) {
                        return Some(u64::MAX);
                    }
                }
                0
            }
            DRM_IOCTL_MODE_RMFB | DRM_IOCTL_MODE_CLOSEFB => {
                // CLOSEFB (0xC00864D0) is drm-rs 0.14's preferred fb close;
                // it carries the same 4-byte fb id as RMFB.
                let Some(fb) = load::<u32>(argument) else {
                    return Some(u64::MAX);
                };
                match buffer_for_fb_owned(fb) {
                    Some(entry) => {
                        entry.fb = 0;
                        0
                    }
                    None => u64::MAX,
                }
            }
            DRM_IOCTL_MODE_PAGE_FLIP => {
                let Some(flip) = load::<PageFlip>(argument) else {
                    return Some(u64::MAX);
                };
                if flip.crtc_id != CRTC_ID {
                    return Some(u64::MAX);
                }
                let Some(entry) = buffer_for_fb_owned(flip.fb_id) else {
                    return Some(u64::MAX);
                };
                if !present(entry) {
                    return Some(u64::MAX);
                }
                queue_flip(flip.user_data);
                0
            }
            DRM_IOCTL_SET_MASTER | DRM_IOCTL_DROP_MASTER => {
                // Single-seat virtual card: master is always granted.
                0
            }
            DRM_IOCTL_SET_CLIENT_CAP => {
                let Some(cap) = load::<SetClientCap>(argument) else {
                    return Some(u64::MAX);
                };
                if cap.value != 0 && cap.value != 1 {
                    return Some(u64::MAX);
                }
                match cap.capability {
                    DRM_CLIENT_CAP_STEREO_3D => 0,
                    DRM_CLIENT_CAP_UNIVERSAL_PLANES => {
                        unsafe { CLIENT_UNIVERSAL = cap.value != 0 };
                        0
                    }
                    DRM_CLIENT_CAP_ATOMIC => {
                        unsafe { CLIENT_ATOMIC = cap.value != 0 };
                        0
                    }
                    // Unknown client capabilities are refused like Linux.
                    _ => u64::MAX,
                }
            }
            DRM_IOCTL_MODE_GETPLANERESOURCES => {
                let Some(mut res) = load::<PlaneRes>(argument) else {
                    return Some(u64::MAX);
                };
                let universal = unsafe { CLIENT_UNIVERSAL };
                let count = if universal { 1 } else { 0 };
                res.count_planes = count;
                if !store(argument, &res) {
                    return Some(u64::MAX);
                }
                if universal && res.plane_id_ptr != 0 {
                    let _ = store_u32(res.plane_id_ptr, PLANE_ID);
                }
                0
            }
            DRM_IOCTL_MODE_GETPLANE => {
                let Some(mut plane) = load::<GetPlane>(argument) else {
                    return Some(u64::MAX);
                };
                if plane.plane_id != PLANE_ID || !unsafe { CLIENT_UNIVERSAL } {
                    return Some(u64::MAX);
                }
                plane.crtc_id = unsafe { PLANE_CRTC };
                plane.fb_id = unsafe { PLANE_FB };
                // drm_mode_get_plane.flags carries the possible-CRTCs mask;
                // one CRTC means bit 0. drm-rs treats a zero mask as a plane
                // that cannot be assigned anywhere.
                plane.flags = 1;
                plane.gamma_size = 0;
                let format_capacity = plane.count_formats;
                plane.count_formats = 2;
                if !store(argument, &plane) {
                    return Some(u64::MAX);
                }
                // Same contract as OBJ_GETPROPERTIES: the reported count is
                // the real one, the copy is capped at the caller's buffer.
                let formats = [PIXEL_FORMAT_XRGB8888, PIXEL_FORMAT_ARGB8888];
                if plane.format_type_ptr != 0 {
                    for (index, format) in formats.iter().enumerate() {
                        if index as u32 >= format_capacity {
                            break;
                        }
                        let _ = store_u32(plane.format_type_ptr + (index as u64) * 4, *format);
                    }
                }
                0
            }
            DRM_IOCTL_MODE_SETPLANE => {
                let Some(set) = load::<SetPlane>(argument) else {
                    return Some(u64::MAX);
                };
                if set.plane_id != PLANE_ID {
                    return Some(u64::MAX);
                }
                if set.fb_id != 0 && buffer_for_fb_owned(set.fb_id).is_none() {
                    return Some(u64::MAX);
                }
                unsafe {
                    PLANE_FB = set.fb_id;
                    PLANE_CRTC = set.crtc_id;
                }
                if set.fb_id != 0 {
                    if let Some(entry) = buffer_for_fb_owned(set.fb_id) {
                        if !present(entry) {
                            return Some(u64::MAX);
                        }
                        unsafe { CURRENT_FB = set.fb_id };
                    }
                }
                0
            }
            DRM_IOCTL_MODE_OBJ_GETPROPERTIES => {
                let probe = unsafe { load::<ObjGetProps>(argument) };
                OBJP_INDEX.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                {
                    let slot = (OBJP_INDEX.load(core::sync::atomic::Ordering::Relaxed) - 1)
                        % OBJP_RING_LEN;
                    unsafe {
                        let ring = core::ptr::addr_of_mut!(OBJP_RING);
                        (*ring)[slot] = match probe {
                            Some(p) => [
                                p.obj_id as u64,
                                p.obj_type as u64,
                                p.count_props as u64,
                                p.props_ptr,
                                0,
                            ],
                            None => [0xE0000000, argument, 0, 0, 0],
                        };
                    }
                }
                let Some(mut props) = load::<ObjGetProps>(argument) else {
                    return Some(u64::MAX);
                };
                // drm-rs asks for the CRTC's properties right after the
                // connector's (same id 1 here) but passes an uninitialized
                // obj_type (0xcccccccc seen in the ring dump). Resolve by id
                // when the type is unknown: id 1 is the CRTC on this card.
                let entries = match unsafe { object_properties(props.obj_id, props.obj_type) } {
                    Some(entries) => entries,
                    None if props.obj_id == CRTC_ID => {
                        match unsafe { object_properties(CRTC_ID, DRM_MODE_OBJECT_CRTC) } {
                            Some(entries) => entries,
                            None => return Some(u64::MAX),
                        }
                    }
                    None => return Some(u64::MAX),
                };
                // The caller's count caps the copy; the reported count is the
                // real one (the caller reallocates and calls again). Writing
                // past the caller's buffer corrupts its heap.
                let capacity = props.count_props;
                props.count_props = entries.len() as u32;
                if !store(argument, &props) {
                    return Some(u64::MAX);
                }
                // Telemetry: which ids went out with this reply.
                unsafe {
                    let ring = core::ptr::addr_of_mut!(crate::scheduler::LAZY_FAIL);
                    (*ring)[0] = [
                        0x49445053, // 'SPDI'
                        props.obj_id as u64,
                        props.obj_type as u64,
                        entries.len() as u64,
                        capacity as u64,
                        props.props_ptr,
                        props.prop_values_ptr,
                        0,
                    ];
                    for (slot, (prop_id, value)) in entries.iter().enumerate() {
                        if slot >= 6 {
                            break;
                        }
                        let ring = core::ptr::addr_of_mut!(crate::scheduler::LAZY_FAIL);
                        (*ring)[1 + slot] = [*prop_id as u64, *value, 0, 0, 0, 0, 0, 0];
                    }
                }
                for (index, (prop_id, value)) in entries.iter().enumerate() {
                    if index as u32 >= capacity {
                        break;
                    }
                    let _ = store_u32(props.props_ptr + (index as u64) * 4, *prop_id);
                    let _ = store(props.prop_values_ptr + (index as u64) * 8, value);
                }
                0
            }
            DRM_IOCTL_MODE_OBJ_SETPROPERTY => {
                OBJP_INDEX.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                {
                    let slot = (OBJP_INDEX.load(core::sync::atomic::Ordering::Relaxed) - 1)
                        % OBJP_RING_LEN;
                    unsafe {
                        let ring = core::ptr::addr_of_mut!(OBJP_RING);
                        (*ring)[slot][4] = 0xFEED0000; // setprop seen
                    }
                }

                let Some(prop) = load::<ObjSetProp>(argument) else {
                    return Some(u64::MAX);
                };
                if unsafe { object_properties(prop.obj_id, prop.obj_type).is_none() } {
                    return Some(u64::MAX);
                }
                if !unsafe { validate_property(prop.prop_id, prop.value) } {
                    return Some(u64::MAX);
                }
                unsafe { apply_property(prop.prop_id, prop.value) };
                if prop.prop_id == PROP_PLANE_FB_ID && prop.value != 0 {
                    if let Some(entry) = buffer_for_fb_owned(prop.value as u32) {
                        if !present(entry) {
                            return Some(u64::MAX);
                        }
                        unsafe { CURRENT_FB = prop.value as u32 };
                    }
                }
                0
            }
            DRM_IOCTL_MODE_CREATEPROPBLOB => {
                let Some(mut cmd) = load::<CreateBlob>(argument) else {
                    return Some(u64::MAX);
                };
                if cmd.length == 0 || cmd.length as usize > BLOB_DATA_MAX || cmd.data == 0 {
                    return Some(u64::MAX);
                }
                let mut data = [0_u8; BLOB_DATA_MAX];
                if user_memory::copy_from_user(cmd.data, &mut data[..cmd.length as usize]).is_err()
                {
                    return Some(u64::MAX);
                }
                let (created, id) = unsafe {
                    let table = &mut *core::ptr::addr_of_mut!(BLOBS);
                    let next = core::ptr::addr_of_mut!(NEXT_BLOB).read();
                    match table.iter_mut().find(|blob| !blob.in_use) {
                        Some(slot) => {
                            *slot = Blob {
                                id: next,
                                length: cmd.length as usize,
                                in_use: true,
                                data,
                            };
                            core::ptr::addr_of_mut!(NEXT_BLOB).write(next + 1);
                            (true, next)
                        }
                        None => (false, 0),
                    }
                };
                if !created {
                    return Some(u64::MAX);
                }
                cmd.blob_id = id;
                if !store(argument, &cmd) {
                    return Some(u64::MAX);
                }
                0
            }
            DRM_IOCTL_MODE_DESTROYPROPBLOB => {
                let Some(cmd) = load::<DestroyBlob>(argument) else {
                    return Some(u64::MAX);
                };
                let destroyed = unsafe {
                    let table = &mut *core::ptr::addr_of_mut!(BLOBS);
                    match table
                        .iter_mut()
                        .find(|blob| blob.in_use && blob.id == cmd.blob_id)
                    {
                        Some(blob) => {
                            blob.in_use = false;
                            true
                        }
                        None => false,
                    }
                };
                if !destroyed {
                    // A missing blob is EINVAL, not the -1/EPERM that a raw
                    // u64::MAX sentinel produces in EL0.
                    return Some(EINVAL_CODE);
                }
                0
            }
            DRM_IOCTL_MODE_GETPROPBLOB => {
                let Some(mut cmd) = load::<GetBlob>(argument) else {
                    return Some(u64::MAX);
                };
                let Some(blob) = (unsafe { blob_for_id(cmd.blob_id) }) else {
                    return Some(u64::MAX);
                };
                cmd.length = blob.length as u32;
                if !store(argument, &cmd) {
                    return Some(u64::MAX);
                }
                if cmd.data != 0 {
                    let length = blob.length;
                    let bytes = blob.data;
                    if user_memory::copy_to_user(&bytes[..length], cmd.data).is_err() {
                        return Some(u64::MAX);
                    }
                }
                0
            }
            DRM_IOCTL_MODE_GETPROPERTY => {
                let Some(mut property) = load::<GetProperty>(argument) else {
                    return Some(u64::MAX);
                };
                {
                    let index = PROPQ_INDEX.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                    let slot = index % PROPQ_RING_LEN;
                    unsafe {
                        let ring = core::ptr::addr_of_mut!(PROPQ_RING);
                        (*ring)[slot][0] = property.prop_id as u64;
                        (*ring)[slot][1] = argument;
                        (*ring)[slot][2] = 0;
                    }
                }
                let Some((name, kind, values)) = property_meta(property.prop_id) else {
                    unsafe {
                        let ring = core::ptr::addr_of_mut!(crate::scheduler::LAZY_FAIL);
                        (*ring)[0] = [
                            0x50524F50, // 'PROP'
                            property.prop_id as u64,
                            property.flags as u64,
                            property.count_values as u64,
                            0,
                            0,
                            0,
                            0,
                        ];
                    }
                    return Some(u64::MAX);
                };
                let name_bytes = name.as_bytes();
                property.name = [0; 32];
                property.name[..name_bytes.len()].copy_from_slice(name_bytes);
                {
                    let index = PROPQ_INDEX.load(core::sync::atomic::Ordering::Relaxed);
                    let slot = (index - 1) % PROPQ_RING_LEN;
                    unsafe {
                        let ring = core::ptr::addr_of_mut!(PROPQ_RING);
                        (*ring)[slot][2] = u64::from_le_bytes({
                            let mut b = [0u8; 8];
                            b[..name_bytes.len().min(8)]
                                .copy_from_slice(&name_bytes[..name_bytes.len().min(8)]);
                            b
                        });
                    }
                }
                // The type code goes in the low bits; immutable/inline
                // modifiers stay clear.
                property.flags = kind;
                let value_capacity = property.count_values;
                let enum_capacity = property.count_enum_blobs;
                property.count_values = values.len() as u32;
                property.count_enum_blobs = 0;
                if !store(argument, &property) {
                    return Some(u64::MAX);
                }
                // Values are capped by the caller's capacity, like every
                // other list ioctl here.
                for (index, value) in values.iter().enumerate() {
                    if index as u32 >= value_capacity {
                        break;
                    }
                    let _ = store(property.values_ptr + (index as u64) * 8, value);
                }
                let _ = enum_capacity;
                0
            }
            DRM_IOCTL_PRIME_HANDLE_TO_FD => {
                let Some(mut prime) = load::<PrimeHandle>(argument) else {
                    return Some(u64::MAX);
                };
                match crate::linux_fd::prime_export_dumb(
                    crate::scheduler::current_task_id(),
                    prime.handle,
                ) {
                    Ok(fd) => {
                        prime.fd = fd as i32;
                        if !store(argument, &prime) {
                            return Some(u64::MAX);
                        }
                        0
                    }
                    // Not a dumb handle: it belongs to the virtgpu render
                    // node. Fall through so render_ioctl can export it;
                    // returning ENOENT here is what made GBM report an
                    // invalid fd for every virgl buffer.
                    Err(2) => return None,
                    Err(code) => errno_of(code),
                }
            }
            DRM_IOCTL_PRIME_FD_TO_HANDLE => {
                let Some(mut prime) = load::<PrimeHandle>(argument) else {
                    return Some(u64::MAX);
                };
                match crate::linux_fd::prime_import_dumb(
                    crate::scheduler::current_task_id(),
                    prime.fd as u64,
                ) {
                    Ok(handle) => {
                        prime.handle = handle;
                        if !store(argument, &prime) {
                            return Some(u64::MAX);
                        }
                        0
                    }
                    // Let the render-node handler try a virtgpu resource fd.
                    Err(_) => return None,
                }
            }
            DRM_IOCTL_MODE_ATOMIC => {
                if !unsafe { CLIENT_ATOMIC } {
                    return Some(u64::MAX);
                }
                unsafe { atomic_commit(argument) }
            }
            _ => return None,
        })
    }
}

fn addfb_stage(handle: u32, stage: u64, width: u32, height: u32, pitch: u32) {
    unsafe {
        let ring = core::ptr::addr_of_mut!(crate::scheduler::LAZY_FAIL);
        (*ring)[0] = [
            0x46425354, // 'FBST'
            handle as u64,
            stage,
            width as u64,
            height as u64,
            pitch as u64,
            0,
            0,
        ];
    }
}

fn errno_of(code: u64) -> u64 {
    code
}

/// Prints the device the driver exposes. Called once at boot.
pub fn report() {
    let (width, height) = crate::display::size().unwrap_or((1024, 768));
    console::write_str("DRM: /dev/dri/card0 ");
    console::write_dec_u64(width as u64);
    console::write_str("x");
    console::write_dec_u64(height as u64);
    console::write_str(" crtc 1 connector 1");
    if crate::virtio_gpu::virgl_available() {
        console::write_str(", renderD128 (virgl)");
    }
    console::write_str("\r\n");
}

// ---------------------------------------------------------------------------
// virtgpu render node (`/dev/dri/renderD128`)
// ---------------------------------------------------------------------------

const DRM_IOCTL_GEM_CLOSE: u64 = 0xC008_6409;
const DRM_IOCTL_GEM_FLINK: u64 = 0xC008_640A;
const DRM_IOCTL_GEM_OPEN: u64 = 0xC010_640B;
const DRM_IOCTL_PRIME_HANDLE_TO_FD: u64 = 0xC00C_642D;
const DRM_IOCTL_PRIME_FD_TO_HANDLE: u64 = 0xC00C_642E;
const DRM_IOCTL_VIRTGPU_MAP: u64 = 0xC010_6441;
const DRM_IOCTL_VIRTGPU_EXECBUFFER: u64 = 0xC040_6442;
const DRM_IOCTL_VIRTGPU_GETPARAM: u64 = 0xC010_6443;
const DRM_IOCTL_VIRTGPU_RESOURCE_CREATE: u64 = 0xC038_6444;
const DRM_IOCTL_VIRTGPU_RESOURCE_INFO: u64 = 0xC010_6445;
const DRM_IOCTL_VIRTGPU_TRANSFER_FROM_HOST: u64 = 0xC02C_6446;
const DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST: u64 = 0xC02C_6447;
const DRM_IOCTL_VIRTGPU_WAIT: u64 = 0xC008_6448;
const DRM_IOCTL_VIRTGPU_GET_CAPS: u64 = 0xC018_6449;
const DRM_IOCTL_VIRTGPU_CONTEXT_INIT: u64 = 0xC010_644B;

const VIRTGPU_PARAM_3D_FEATURES: u64 = 1;
const VIRTGPU_PARAM_CAPSET_QUERY_FIX: u64 = 2;
const VIRTGPU_PARAM_RESOURCE_BLOB: u64 = 3;
const VIRTGPU_PARAM_HOST_VISIBLE: u64 = 4;
const VIRTGPU_PARAM_CROSS_DEVICE: u64 = 5;
const VIRTGPU_PARAM_CONTEXT_INIT: u64 = 6;
const VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS: u64 = 7;
const VIRTGPU_PARAM_EXPLICIT_DEBUG_NAME: u64 = 8;

const VIRTGPU_EXECBUF_FENCE_FD_OUT: u32 = 0x2;

const MAX_BOS: usize = 32;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VirtgpuMap {
    offset: u64,
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VirtgpuExecbuffer {
    flags: u32,
    size: u32,
    command: u64,
    bo_handles: u64,
    num_bo_handles: u32,
    fence_fd: i32,
    ring_idx: u32,
    syncobj_stride: u32,
    num_in_syncobjs: u32,
    num_out_syncobjs: u32,
    in_syncobjs: u64,
    out_syncobjs: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VirtgpuGetparam {
    param: u64,
    value: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VirtgpuResourceCreate {
    target: u32,
    format: u32,
    bind: u32,
    width: u32,
    height: u32,
    depth: u32,
    array_size: u32,
    last_level: u32,
    nr_samples: u32,
    flags: u32,
    bo_handle: u32,
    res_handle: u32,
    size: u32,
    stride: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VirtgpuResourceInfo {
    bo_handle: u32,
    res_handle: u32,
    size: u32,
    blob_mem: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VirtgpuBox {
    x: u32,
    y: u32,
    z: u32,
    w: u32,
    h: u32,
    d: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VirtgpuTransfer {
    bo_handle: u32,
    box_: VirtgpuBox,
    level: u32,
    offset: u32,
    stride: u32,
    layer_stride: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VirtgpuWait {
    handle: u32,
    flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VirtgpuGetCaps {
    cap_set_id: u32,
    cap_set_ver: u32,
    addr: u64,
    size: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VirtgpuContextInit {
    num_params: u32,
    pad: u32,
    ctx_set_params: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct GemClose {
    handle: u32,
    pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct GemFlink {
    handle: u32,
    name: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct GemOpen {
    name: u32,
    handle: u32,
    size: u64,
}

#[derive(Clone, Copy)]
struct Bo {
    handle: u32,
    /// Thread group that created this GPU object; explicit GEM/PRIME sharing
    /// marks it visible to the receiver.
    owner: u64,
    shared: bool,
    resource: u32,
    pa: usize,
    pages: usize,
    generation: u32,
    size: u32,
    stride: u32,
    width: u32,
    height: u32,
    /// True for a texture (3D resource); false for a plain `PIPE_BUFFER`.
    texture: bool,
    /// The GPU rendered into this resource since the last host->guest copy.
    dirty: bool,
    /// GEM name assigned by `GEM_FLINK` (0 until then).
    name: u32,
    in_use: bool,
}

const EMPTY_BO: Bo = Bo {
    handle: 0,
    owner: 0,
    shared: false,
    resource: 0,
    pa: 0,
    pages: 0,
    generation: 0,
    size: 0,
    stride: 0,
    width: 0,
    height: 0,
    texture: false,
    dirty: false,
    name: 0,
    in_use: false,
};

static mut BOS: [Bo; MAX_BOS] = [EMPTY_BO; MAX_BOS];
static mut NEXT_BO: u32 = 1;
static mut NEXT_NAME: u32 = 1;
static mut CONTEXT_READY: bool = false;

unsafe fn bo(handle: u32) -> Option<&'static mut Bo> {
    let table = &mut *core::ptr::addr_of_mut!(BOS);
    table
        .iter_mut()
        .find(|entry| entry.in_use && entry.handle == handle)
}

fn bo_visible(entry: &Bo) -> bool {
    entry.shared || entry.owner == drm_client()
}

unsafe fn bo_owned(handle: u32) -> Option<&'static mut Bo> {
    bo(handle).filter(|entry| bo_visible(entry))
}

unsafe fn mark_bo_shared(handle: u32) {
    if let Some(entry) = bo(handle) {
        entry.shared = true;
    }
}

unsafe fn ensure_context() -> bool {
    if CONTEXT_READY {
        return true;
    }
    if !crate::virtio_gpu::create_context() {
        return false;
    }
    CONTEXT_READY = true;
    true
}

/// Maps a BO by the offset `VIRTGPU_MAP` returned.
pub fn map_bo(length: usize, offset: usize) -> Option<usize> {
    unsafe {
        let table = &*core::ptr::addr_of!(BOS);
        let entry = table
            .iter()
            .find(|entry| entry.in_use && entry.pa == offset)?;
        if !bo_visible(entry) {
            return None;
        }
        if length == 0 || length > entry.pages * 4096 {
            return None;
        }
        crate::scheduler::map_drm_dumb(entry.pa, length)
    }
}

/// Handles one virtgpu ioctl on a render node.
pub fn render_ioctl(request: u64, argument: u64) -> Option<u64> {
    unsafe {
        Some(match request {
            DRM_IOCTL_SYNCOBJ_CREATE => {
                let Some(mut command) = load::<SyncobjCreate>(argument) else {
                    return Some(u64::MAX);
                };
                let Some(handle) = syncobj_alloc(command.flags & DRM_SYNCOBJ_CREATE_SIGNALED != 0)
                else {
                    return Some(ENOSPC_CODE);
                };
                command.handle = handle;
                if !store(argument, &command) {
                    return Some(u64::MAX);
                }
                0
            }
            DRM_IOCTL_SYNCOBJ_DESTROY => {
                let Some(command) = load::<SyncobjDestroy>(argument) else {
                    return Some(u64::MAX);
                };
                syncobj_destroy(command.handle);
                0
            }
            DRM_IOCTL_SYNCOBJ_HANDLE_TO_FD => {
                let Some(mut command) = load::<SyncobjFd>(argument) else {
                    return Some(u64::MAX);
                };
                if !syncobj_signalled(command.handle) {
                    // The caller may only want a fence fd that becomes
                    // readable when the fence completes; llvmpipe completes
                    // during the flush that precedes the export, so an
                    // unsignalled handle here has nothing to wait on yet.
                    return Some(EINVAL_CODE);
                }
                let task = crate::scheduler::current_task_id();
                let Ok(fd) = crate::linux_fd::eventfd(task, 1, true) else {
                    return Some(ENOMEM_CODE);
                };
                command.fd = fd as i32;
                if !store(argument, &command) {
                    return Some(u64::MAX);
                }
                0
            }
            DRM_IOCTL_SYNCOBJ_FD_TO_HANDLE => {
                let Some(mut command) = load::<SyncobjFd>(argument) else {
                    return Some(u64::MAX);
                };
                let task = crate::scheduler::current_task_id();
                let signalled = crate::linux_fd::eventfd_peek(task, command.fd as u64)
                    .map(|value| value > 0)
                    .unwrap_or(false);
                let Some(handle) = syncobj_alloc(signalled) else {
                    return Some(ENOSPC_CODE);
                };
                command.handle = handle;
                if !store(argument, &command) {
                    return Some(u64::MAX);
                }
                0
            }
            DRM_IOCTL_SYNCOBJ_WAIT => {
                let Some(wait) = load::<SyncobjWait>(argument) else {
                    return Some(u64::MAX);
                };
                if wait.count_handles == 0 || wait.handles_ptr == 0 {
                    return Some(EINVAL_CODE);
                }
                let deadline = if wait.timeout_nsec >= 0x7FFF_FFFF_FFFF_FFFF {
                    crate::timer::ticks() + 10_000
                } else {
                    crate::timer::ticks()
                        + crate::timer::milliseconds_to_ticks(
                            (wait.timeout_nsec / 1_000_000).min(10_000) as u64,
                        )
                };
                loop {
                    let mut first_signalled: Option<u32> = None;
                    let mut all = true;
                    let mut any = false;
                    for index in 0..wait.count_handles as u64 {
                        let mut raw = [0_u8; 4];
                        if user_memory::copy_from_user(wait.handles_ptr + index * 4, &mut raw)
                            .is_err()
                        {
                            return Some(EFAULT_CODE);
                        }
                        let handle = u32::from_le_bytes(raw);
                        if syncobj_signalled(handle) {
                            any = true;
                            if first_signalled.is_none() {
                                first_signalled = Some(index as u32);
                            }
                        } else {
                            all = false;
                        }
                    }
                    let satisfied = if wait.flags & DRM_SYNCOBJ_WAIT_FLAGS_WAIT_ALL != 0 {
                        all
                    } else {
                        any
                    };
                    if satisfied {
                        if let Some(first) = first_signalled {
                            let mut command = wait;
                            command.first_signaled = first as i32;
                            if !store(argument, &command) {
                                return Some(u64::MAX);
                            }
                        }
                        return Some(0);
                    }
                    if wait.flags & DRM_SYNCOBJ_WAIT_FLAGS_WAIT_FOR_SUBMIT == 0 {
                        return Some(EBUSY_CODE);
                    }
                    if crate::timer::ticks() >= deadline {
                        return Some(ETIME_CODE);
                    }
                    crate::scheduler::sleep(1);
                }
            }
            DRM_IOCTL_SYNCOBJ_RESET | DRM_IOCTL_SYNCOBJ_SIGNAL => {
                let Some(array) = load::<SyncobjArray>(argument) else {
                    return Some(u64::MAX);
                };
                let signalled = request == DRM_IOCTL_SYNCOBJ_SIGNAL;
                for index in 0..array.count_handles as u64 {
                    let mut raw = [0_u8; 4];
                    if user_memory::copy_from_user(array.handles_ptr + index * 4, &mut raw).is_err()
                    {
                        return Some(EFAULT_CODE);
                    }
                    syncobj_set(u32::from_le_bytes(raw), signalled);
                }
                0
            }
            DRM_IOCTL_SYNCOBJ_EVENTFD => {
                let Some(eventfd) = load::<SyncobjEventfd>(argument) else {
                    return Some(u64::MAX);
                };
                // llvmpipe completes on the CPU: by the time Mesa wires an
                // eventfd to a syncobj the fence is either already signalled
                // or completes during the next flush, which runs before the
                // waiter reads. Signal the eventfd when the handle is
                // signalled now; otherwise arm nothing and let the caller's
                // next flush re-arm through the SIGNAL path.
                if syncobj_signalled(eventfd.handle)
                    && eventfd.flags & DRM_SYNCOBJ_EVENTFD_FLAGS_SIGNAL != 0
                {
                    let task = crate::scheduler::current_task_id();
                    crate::linux_fd::eventfd_signal(task, eventfd.fd as u64, 1);
                }
                0
            }
            DRM_IOCTL_VIRTGPU_GETPARAM => {
                let Some(getparam) = load::<VirtgpuGetparam>(argument) else {
                    return Some(u64::MAX);
                };
                let virgl = crate::virtio_gpu::virgl_available();
                // `value` is a user pointer to the result, not the result
                // itself: Mesa passes `&value` and reads its own local, so
                // the pointer must be saved before it is overwritten.
                let output = getparam.value;
                let value = match getparam.param {
                    VIRTGPU_PARAM_3D_FEATURES => virgl as u64,
                    VIRTGPU_PARAM_CAPSET_QUERY_FIX => 1,
                    VIRTGPU_PARAM_RESOURCE_BLOB => 0,
                    VIRTGPU_PARAM_HOST_VISIBLE => 0,
                    VIRTGPU_PARAM_CROSS_DEVICE => 0,
                    VIRTGPU_PARAM_CONTEXT_INIT => virgl as u64,
                    // Bit per capset id the device advertises.
                    VIRTGPU_PARAM_SUPPORTED_CAPSET_IDS => {
                        if !virgl {
                            0
                        } else {
                            crate::virtio_gpu::supported_capsets()
                        }
                    }
                    VIRTGPU_PARAM_EXPLICIT_DEBUG_NAME => 0,
                    // Unknown params: report value 0 ("unsupported") instead
                    // of leaving the request unhandled with a stale errno.
                    _ => 0,
                };
                if output == 0 || user_memory::copy_to_user(&value.to_le_bytes(), output).is_err() {
                    return Some(u64::MAX);
                }
                0
            }
            DRM_IOCTL_VIRTGPU_CONTEXT_INIT => {
                // The context is created lazily with capset 2; the parameters
                // (capset id, ring count) describe the same thing.
                if !ensure_context() {
                    return Some(u64::MAX);
                }
                0
            }
            DRM_IOCTL_VIRTGPU_GET_CAPS => {
                let Some(mut getcaps) = load::<VirtgpuGetCaps>(argument) else {
                    return Some(u64::MAX);
                };
                let Some((caps, version)) = crate::virtio_gpu::capset_caps(getcaps.cap_set_id)
                else {
                    return Some(u64::MAX);
                };
                if getcaps.cap_set_ver > version {
                    return Some(u64::MAX);
                }
                let take = (getcaps.size as usize).min(caps.len());
                if take == 0 || getcaps.addr == 0 {
                    return Some(u64::MAX);
                }
                if user_memory::copy_to_user(&caps[..take], getcaps.addr).is_err() {
                    return Some(u64::MAX);
                }
                getcaps.size = take as u32;
                if !store(argument, &getcaps) {
                    return Some(u64::MAX);
                }
                0
            }
            DRM_IOCTL_VIRTGPU_RESOURCE_CREATE => {
                let Some(mut create) = load::<VirtgpuResourceCreate>(argument) else {
                    return Some(u64::MAX);
                };
                if !ensure_context() {
                    return Some(u64::MAX);
                }
                let stride = if create.stride != 0 {
                    create.stride
                } else {
                    create.width * 4
                };
                let depth = create.depth.max(1);
                let layers = create.array_size.max(1);
                // `size` is an input from Mesa and is occasionally a bogus
                // placeholder (the GBM window-buffer path sends 1). Keep the
                // guest backing at least as large as the level-0 layout so a
                // host->guest readback can never run past the frames.
                let computed = stride
                    .saturating_mul(create.height)
                    .saturating_mul(depth)
                    .saturating_mul(layers);
                let size = create.size.max(computed);
                if size == 0 {
                    return Some(u64::MAX);
                }
                let pages = (size as usize).div_ceil(4096);
                let Some((pa, generation)) = frame_allocator::alloc_contiguous_pages_tagged(pages)
                else {
                    return Some(u64::MAX);
                };
                core::ptr::write_bytes(phys_to_virt(pa) as *mut u8, 0, pages * 4096);
                let Some(resource) = crate::virtio_gpu::create_resource_3d(
                    create.width,
                    create.height,
                    create.target,
                    create.format,
                    create.bind,
                ) else {
                    frame_allocator::free_contiguous_pages_tagged(pa, pages, generation);
                    return Some(u64::MAX);
                };
                // The host renders into guest memory, so the resource needs
                // the frames attached before any transfer can carry pixels.
                if !crate::virtio_gpu::attach_backing(resource, pa, size as usize)
                    || !crate::virtio_gpu::context_attach(resource)
                {
                    frame_allocator::free_contiguous_pages_tagged(pa, pages, generation);
                    return Some(u64::MAX);
                }
                let table = &mut *core::ptr::addr_of_mut!(BOS);
                let Some(slot) = table.iter_mut().find(|entry| !entry.in_use) else {
                    frame_allocator::free_contiguous_pages_tagged(pa, pages, generation);
                    return Some(u64::MAX);
                };
                let handle = NEXT_BO;
                NEXT_BO = NEXT_BO.wrapping_add(1);
                *slot = Bo {
                    name: 0,
                    handle,
                    owner: drm_client(),
                    shared: false,
                    resource,
                    pa,
                    pages,
                    generation,
                    size,
                    stride,
                    width: create.width,
                    height: create.height,
                    texture: create.target != 0,
                    dirty: false,
                    in_use: true,
                };
                create.bo_handle = handle;
                create.res_handle = resource;
                create.size = size;
                create.stride = stride;
                if !store(argument, &create) {
                    return Some(u64::MAX);
                }
                0
            }
            DRM_IOCTL_VIRTGPU_RESOURCE_INFO => {
                let Some(mut info) = load::<VirtgpuResourceInfo>(argument) else {
                    return Some(u64::MAX);
                };
                let Some(entry) = bo_owned(info.bo_handle) else {
                    return Some(u64::MAX);
                };
                info.res_handle = entry.resource;
                info.size = entry.size;
                info.blob_mem = 0;
                if !store(argument, &info) {
                    return Some(u64::MAX);
                }
                0
            }
            DRM_IOCTL_VIRTGPU_MAP => {
                let Some(mut map) = load::<VirtgpuMap>(argument) else {
                    return Some(u64::MAX);
                };
                let Some(entry) = bo_owned(map.handle) else {
                    return Some(u64::MAX);
                };
                map.offset = entry.pa as u64;
                if !store(argument, &map) {
                    return Some(u64::MAX);
                }
                0
            }
            DRM_IOCTL_VIRTGPU_EXECBUFFER => {
                let Some(exec) = load::<VirtgpuExecbuffer>(argument) else {
                    return Some(u64::MAX);
                };
                // Mesa's virgl winsys submits up to 64K dwords (256 KiB) in
                // one command buffer; a smaller cap rejected large shader
                // packets and left the host's long-shader state dangling.
                if exec.size == 0 || exec.size as usize > 256 * 1024 || exec.command == 0 {
                    return Some(u64::MAX);
                }
                if !ensure_context() {
                    return Some(u64::MAX);
                }
                let mut command = alloc::vec![0_u8; exec.size as usize];
                if user_memory::copy_from_user(exec.command, &mut command).is_err() {
                    return Some(u64::MAX);
                }
                // The command buffer and every referenced BO live in guest
                // memory that the guest writes through a cacheable mapping;
                // push them out before the device reads, and drop them after
                // the device wrote back.
                let mut referenced = alloc::vec![0_u32; 64];
                let count = (exec.num_bo_handles as usize).min(64);
                if count != 0 && exec.bo_handles != 0 {
                    let mut raw = alloc::vec![0_u8; count * 4];
                    if user_memory::copy_from_user(exec.bo_handles, &mut raw).is_ok() {
                        for index in 0..count {
                            referenced[index] = u32::from_le_bytes([
                                raw[index * 4],
                                raw[index * 4 + 1],
                                raw[index * 4 + 2],
                                raw[index * 4 + 3],
                            ]);
                        }
                    }
                }
                for handle in &referenced[..count] {
                    if let Some(entry) = bo_owned(*handle) {
                        crate::virtio_gpu::clean_range(entry.pa, entry.size as usize);
                    }
                }
                let submitted = crate::virtio_gpu::submit_3d(&command);
                for handle in &referenced[..count] {
                    if let Some(entry) = bo_owned(*handle) {
                        crate::virtio_gpu::invalidate_range(entry.pa, entry.size as usize);
                    }
                }
                if !submitted {
                    return Some(u64::MAX);
                }
                if count != 0 {
                    let table = &mut *core::ptr::addr_of_mut!(BOS);
                    for handle in &referenced[..count] {
                        if let Some(entry) = table
                            .iter_mut()
                            .find(|entry| entry.in_use && entry.handle == *handle)
                        {
                            entry.dirty = true;
                        }
                    }
                }
                0
            }
            DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST | DRM_IOCTL_VIRTGPU_TRANSFER_FROM_HOST => {
                let Some(transfer) = load::<VirtgpuTransfer>(argument) else {
                    return Some(u64::MAX);
                };
                let Some(entry) = bo_owned(transfer.bo_handle) else {
                    return Some(u64::MAX);
                };
                let width = if transfer.box_.w != 0 {
                    transfer.box_.w
                } else {
                    entry.width
                };
                let height = if transfer.box_.h != 0 {
                    transfer.box_.h
                } else {
                    entry.height
                };
                let length = entry.size as usize;
                if !crate::virtio_gpu::transfer_3d(
                    entry.resource,
                    entry.pa,
                    length,
                    width,
                    height,
                    request == DRM_IOCTL_VIRTGPU_TRANSFER_TO_HOST,
                ) {
                    return Some(u64::MAX);
                }
                0
            }
            DRM_IOCTL_VIRTGPU_WAIT => {
                let Some(wait) = load::<VirtgpuWait>(argument) else {
                    return Some(u64::MAX);
                };
                // Completion is synchronous in this driver; make the host's
                // writes visible before the caller reads the mapping.
                if let Some(entry) = bo_owned(wait.handle) {
                    crate::virtio_gpu::invalidate_range(entry.pa, entry.size as usize);
                }
                0
            }
            DRM_IOCTL_GEM_FLINK => {
                let Some(mut link) = load::<GemFlink>(argument) else {
                    return Some(u64::MAX);
                };
                let Some(entry) = bo_owned(link.handle) else {
                    return Some(u64::MAX);
                };
                if entry.name == 0 {
                    entry.name = NEXT_NAME;
                    NEXT_NAME = NEXT_NAME.wrapping_add(1);
                }
                entry.shared = true;
                link.name = entry.name;
                if !store(argument, &link) {
                    return Some(u64::MAX);
                }
                0
            }
            DRM_IOCTL_GEM_OPEN => {
                let Some(mut open) = load::<GemOpen>(argument) else {
                    return Some(u64::MAX);
                };
                let table = &*core::ptr::addr_of!(BOS);
                let Some(entry) = table
                    .iter()
                    .find(|entry| entry.in_use && entry.name != 0 && entry.name == open.name)
                else {
                    return Some(u64::MAX);
                };
                let entry_handle = entry.handle;
                let entry_size = entry.size as u64;
                mark_bo_shared(entry_handle);
                open.handle = entry_handle;
                open.size = entry_size;
                if !store(argument, &open) {
                    return Some(u64::MAX);
                }
                0
            }
            #[cfg(feature = "linux-abi")]
            DRM_IOCTL_PRIME_HANDLE_TO_FD => {
                let Some(mut prime) = load::<PrimeHandle>(argument) else {
                    return Some(u64::MAX);
                };
                let Some(entry) = bo_owned(prime.handle) else {
                    return Some(u64::MAX);
                };
                mark_bo_shared(prime.handle);
                let task = crate::scheduler::current_task_id();
                let size = entry.size as usize;
                match crate::linux_fd::prime_fd(task, entry.pa, size) {
                    Ok(fd) => prime.fd = fd as i32,
                    Err(_) => return Some(u64::MAX),
                }
                if !store(argument, &prime) {
                    return Some(u64::MAX);
                }
                0
            }
            #[cfg(feature = "linux-abi")]
            DRM_IOCTL_PRIME_FD_TO_HANDLE => {
                let Some(mut prime) = load::<PrimeHandle>(argument) else {
                    return Some(u64::MAX);
                };
                if prime.fd < 0 {
                    return Some(u64::MAX);
                }
                let task = crate::scheduler::current_task_id();
                let Some((pa, _size)) = crate::linux_fd::prime_info(task, prime.fd as u64) else {
                    return Some(u64::MAX);
                };
                // Handles are global in this kernel, so the importer can reuse
                // the original one.
                let table = &*core::ptr::addr_of!(BOS);
                let Some(entry) = table.iter().find(|entry| entry.in_use && entry.pa == pa) else {
                    return Some(u64::MAX);
                };
                let entry_handle = entry.handle;
                mark_bo_shared(entry_handle);
                prime.handle = entry_handle;
                if !store(argument, &prime) {
                    return Some(u64::MAX);
                }
                0
            }
            DRM_IOCTL_GEM_CLOSE => {
                let Some(close) = load::<GemClose>(argument) else {
                    return Some(u64::MAX);
                };
                let Some(entry) = bo(close.handle) else {
                    return Some(u64::MAX);
                };
                if entry.owner != drm_client() {
                    return Some(u64::MAX);
                }
                frame_allocator::free_contiguous_pages_tagged(
                    entry.pa,
                    entry.pages,
                    entry.generation,
                );
                entry.in_use = false;
                0
            }
            _ => return None,
        })
    }
}
