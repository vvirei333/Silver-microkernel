//! Display backend selected at runtime.
//!
//! QEMU presents through virtio-gpu. A real Redmi `fog` has no virtio-gpu:
//! the bootloader leaves the panel scanning out the `cont_splash` region, so
//! the same DRM dumb buffers are copied straight into that window. This is
//! deliberately not an SDE/DSI driver; it is the smallest honest KMS backend
//! that can put a compositor frame on the glass.

use silver_microkernel::simplefb::{PixelFormat, FOG_PANEL};

/// True when this boot is on the Redmi `fog` panel.
pub fn is_fog() -> bool {
    crate::platform::detect().is_fog()
}

/// True when `/dev/dri/card0` has a backend to drive.
pub fn available() -> bool {
    is_fog() || crate::virtio_gpu::size().is_some()
}

/// True when a real render node exists (virtio-gpu 3D today).
pub fn render_available() -> bool {
    crate::virtio_gpu::size().is_some()
}

/// Active scanout size in pixels.
pub fn size() -> Option<(u32, u32)> {
    if is_fog() {
        return Some((FOG_PANEL.width as u32, FOG_PANEL.height as u32));
    }
    crate::virtio_gpu::size()
}

/// Bytes per scanout row.
pub fn pitch() -> Option<u32> {
    if is_fog() {
        return Some((FOG_PANEL.stride * 4) as u32);
    }
    crate::virtio_gpu::size().map(|(width, _)| width * 4)
}

/// Copies a packed XRGB/ARGB dumb buffer into the live scanout.
///
/// `pa` is the framebuffer physical address, `pitch` is its row stride in
/// bytes. The fog panel scans `cont_splash` continuously, so writing the new
/// pixels and cleaning them to the point of coherency completes the flip.
pub fn present(pa: usize, length: usize, width: u32, height: u32, pitch: u32) -> bool {
    if is_fog() {
        return present_cont_splash(pa, length, width, height, pitch);
    }
    let Some(resource) = crate::virtio_gpu::create_resource_pages(pa, length, width, height, true)
    else {
        return false;
    };
    crate::virtio_gpu::present_resource(resource, pa, length, width, height)
}

fn present_cont_splash(pa: usize, length: usize, width: u32, height: u32, pitch: u32) -> bool {
    if FOG_PANEL.format != PixelFormat::Argb8888 || pa == 0 || width == 0 || height == 0 {
        return false;
    }
    if width as usize > FOG_PANEL.width || height as usize > FOG_PANEL.height {
        return false;
    }
    let Some(source_len) = (pitch as usize).checked_mul(height as usize) else {
        return false;
    };
    if (pitch as usize) < (width as usize) * 4 || source_len > length {
        return false;
    }
    let source = crate::memory::phys_to_virt(pa) as *const u8;
    let destination = crate::memory::phys_to_virt(FOG_PANEL.base as usize) as *mut u8;
    let destination_pitch = FOG_PANEL.stride * 4;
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
