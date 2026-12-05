//! Display backend selected at runtime.
//!
//! QEMU presents through virtio-gpu. A real phone has no virtio-gpu: the
//! bootloader leaves the panel scanning out the `cont_splash` region, so the
//! same DRM dumb buffers are copied straight into that window. This is
//! deliberately not an SDE/DSI driver; it is the smallest honest KMS backend
//! that can put a compositor frame on the glass.
//!
//! The panel description (base, size, stride) is resolved from the live device
//! tree at boot ([`silver_microkernel::simplefb::from_fdt`]). No board is
//! named here: a machine that publishes a `simple-framebuffer` or a
//! `cont_splash` reservation + panel geometry gets the backend, and one that
//! does not gets `None`.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use silver_microkernel::simplefb::{Info, PixelFormat};

static PANEL_READY: AtomicBool = AtomicBool::new(false);
static PANEL_BASE: AtomicU64 = AtomicU64::new(0);
static PANEL_WIDTH: AtomicU32 = AtomicU32::new(0);
static PANEL_HEIGHT: AtomicU32 = AtomicU32::new(0);
static PANEL_STRIDE: AtomicU32 = AtomicU32::new(0);

/// Installs the boot framebuffer the tree described. Idempotent: the first
/// successful call wins, so a later probe cannot point DRM at another window.
pub fn set_panel(info: Info) {
    if info.base == 0 || info.width == 0 || info.height == 0 || info.stride < info.width {
        return;
    }
    if PANEL_READY.load(Ordering::Acquire) {
        return;
    }
    PANEL_BASE.store(info.base, Ordering::Release);
    PANEL_WIDTH.store(info.width as u32, Ordering::Release);
    PANEL_HEIGHT.store(info.height as u32, Ordering::Release);
    PANEL_STRIDE.store(info.stride as u32, Ordering::Release);
    PANEL_READY.store(true, Ordering::Release);
}

/// The resolved boot framebuffer, if the machine has one.
pub fn panel() -> Option<Info> {
    if !PANEL_READY.load(Ordering::Acquire) {
        return None;
    }
    Some(Info {
        base: PANEL_BASE.load(Ordering::Acquire),
        width: PANEL_WIDTH.load(Ordering::Acquire) as usize,
        height: PANEL_HEIGHT.load(Ordering::Acquire) as usize,
        stride: PANEL_STRIDE.load(Ordering::Acquire) as usize,
        format: PixelFormat::Argb8888,
    })
}

/// Kept for callers that still ask about the platform identity; display
/// decisions no longer use it.
pub fn is_fog() -> bool {
    crate::platform::detect().is_fog()
}

/// True when `/dev/dri/card0` has a backend to drive.
pub fn available() -> bool {
    panel().is_some() || crate::virtio_gpu::size().is_some()
}

/// True when a real render node exists (virtio-gpu 3D today).
pub fn render_available() -> bool {
    crate::virtio_gpu::size().is_some()
}

/// Active scanout size in pixels.
pub fn size() -> Option<(u32, u32)> {
    if let Some(panel) = panel() {
        return Some((panel.width as u32, panel.height as u32));
    }
    crate::virtio_gpu::size()
}

/// Bytes per scanout row.
pub fn pitch() -> Option<u32> {
    if let Some(panel) = panel() {
        return Some((panel.stride * 4) as u32);
    }
    crate::virtio_gpu::size().map(|(width, _)| width * 4)
}

/// Copies a packed XRGB/ARGB dumb buffer into the live scanout.
///
/// `pa` is the framebuffer physical address, `pitch` is its row stride in
/// bytes. The panel scans the boot region continuously, so writing the new
/// pixels and cleaning them to the point of coherency completes the flip.
pub fn present(pa: usize, length: usize, width: u32, height: u32, pitch: u32) -> bool {
    if let Some(panel) = panel() {
        return present_cont_splash(panel, pa, length, width, height, pitch);
    }
    let Some(resource) = crate::virtio_gpu::create_resource_pages(pa, length, width, height, true)
    else {
        return false;
    };
    crate::virtio_gpu::present_resource(resource, pa, length, width, height)
}

fn present_cont_splash(
    panel: Info,
    pa: usize,
    length: usize,
    width: u32,
    height: u32,
    pitch: u32,
) -> bool {
    if panel.format != PixelFormat::Argb8888 || pa == 0 || width == 0 || height == 0 {
        return false;
    }
    if width as usize > panel.width || height as usize > panel.height {
        return false;
    }
    let Some(source_len) = (pitch as usize).checked_mul(height as usize) else {
        return false;
    };
    if (pitch as usize) < (width as usize) * 4 || source_len > length {
        return false;
    }
    let source = crate::memory::phys_to_virt(pa) as *const u8;
    let destination = crate::memory::phys_to_virt(panel.base as usize) as *mut u8;
    let destination_pitch = panel.stride * 4;
    let copy_pitch = (pitch as usize).min(destination_pitch);
    for row in 0..height as usize {
        let src = unsafe { source.add(row * pitch as usize) };
        let dst = unsafe { destination.add(row * destination_pitch) };
        unsafe {
            core::ptr::copy_nonoverlapping(src, dst, copy_pitch);
        }
    }
    crate::mmu::clean_range_to_poc(destination as usize, destination_pitch * height as usize);
    true
}
