//! Memory milestone: the frame allocator, the boot framebuffer proof and the
//! heap.
//!
//! Each step is a precondition for the next: the allocator needs a window the
//! board description can vouch for, the framebuffer proof needs frames, and the
//! heap needs the MMU's mapping helpers the allocator already exercised.

use alloc::boxed::Box;

#[cfg(not(feature = "fog"))]
use crate::boot_metrics;
use crate::{allocator, console, exceptions, frame_allocator, memory, ram_log};

#[cfg(feature = "crosvm")]
fn mark(byte: u8) {
    crate::ns16550::write_byte(byte);
}

/// Minimal boot framebuffer proof. On the phone the Redmi `cont_splash`
/// region is painted directly; on QEMU (and any non-fog profile) a small
/// frame-allocator surface validates the writer without a display.
fn simplefb_boot() {
    #[cfg(feature = "fog")]
    {
        if let Some(info) = crate::display::panel() {
            crate::fb_log::init(info);
            console::write_str("SIMPLEFB: base=0x");
            console::write_hex_u64(info.base);
            console::write_str(" ");
            console::write_dec_u64(info.width as u64);
            console::write_str("x");
            console::write_dec_u64(info.height as u64);
            console::write_str(" stride=");
            console::write_dec_u64(info.stride as u64);
            console::write_str("\r\n");
            ram_log::log("SIMPLEFB PANEL");
        } else {
            console::write_str("SIMPLEFB: no panel described\r\n");
        }
    }

    #[cfg(not(feature = "fog"))]
    {
        const WIDTH: usize = 128;
        const HEIGHT: usize = 96;
        const STRIDE: usize = 128;
        let pages = (WIDTH * HEIGHT * 4).div_ceil(memory::PAGE_SIZE);
        let Some((physical, generation)) = frame_allocator::alloc_contiguous_pages_tagged(pages)
        else {
            console::write_str("SIMPLEFB TEST: NO FRAMES\r\n");
            return;
        };
        let pointer = memory::phys_to_virt(physical) as *mut u32;
        let pixels = unsafe { core::slice::from_raw_parts_mut(pointer, STRIDE * HEIGHT) };
        let mut ok = false;
        let mut painted = false;
        if let Some(mut canvas) =
            silver_microkernel::simplefb::Canvas::new(pixels, WIDTH, HEIGHT, STRIDE)
        {
            canvas.paint_boot();
            painted = true;
        }
        if painted {
            ok = pixels[0] != 0 && pixels[STRIDE * (HEIGHT / 3) + WIDTH / 2] == 0xFF39_D2FF;
        }
        frame_allocator::free_contiguous_pages_tagged(physical, pages, generation);
        if ok {
            console::write_str("SIMPLEFB TEST PASS 128x96\r\n");
        } else {
            console::write_str("SIMPLEFB TEST FAIL\r\n");
        }
    }
}

/// Brings up the frame allocator, paints the boot framebuffer proof and the
/// heap. Failures stop the boot rather than continuing with a subsystem the
/// rest of the kernel would have to defend against.
///
/// Returns the heap base (for the fog banner) and a live heap allocation. The
/// caller keeps that allocation until the boot self-tests have run, so the
/// heap is provably still valid once they have exercised the allocator.
pub fn init() -> (usize, Box<u64>) {
    #[cfg(feature = "crosvm")]
    mark(b'1');
    let memory_map = memory::current();
    if !memory_map.is_valid() || memory_map.available.is_empty() {
        #[cfg(feature = "fog")]
        console::write_str("SILVER FOG HALT: invalid memory map\r\n");
        exceptions::silver_handle_exception(6, 0, 0, 0);
    }
    #[cfg(feature = "crosvm")]
    mark(b'2');
    let available_pages = frame_allocator::init(memory_map.available);
    #[cfg(feature = "crosvm")]
    mark(b'3');
    let self_test = frame_allocator::run_self_test();
    #[cfg(feature = "crosvm")]
    mark(b'4');
    if !memory_map.is_valid() || available_pages == 0 || !self_test {
        exceptions::silver_handle_exception(6, 0, 0, 0);
    }
    ram_log::log("FRAME ALLOC OK");
    simplefb_boot();

    // The heap comes before the filesystem: mounting validates the image with
    // `sfs_format::fsck`, which now tracks one bit per data block (a 16 MiB
    // rootfs has more blocks than a single file's `MAX_FILE_BLOCKS` window and
    // no longer fits a fixed stack array).
    #[cfg(feature = "crosvm")]
    mark(b'5');
    let Some(heap_base) = allocator::init() else {
        exceptions::silver_handle_exception(7, 0, 0, 0);
    };

    let value = Box::new(42_u64);
    #[cfg(not(feature = "fog"))]
    {
        let value_address = (&*value as *const u64) as usize;
        console::write_str("HEAP=OK BASE=");
        console::write_hex_u64(heap_base as u64);
        console::write_str(" VALUE=");
        console::write_hex_u64(*value);
        console::write_str(" ADDR=");
        console::write_hex_u64(value_address as u64);
        console::write_str("\r\n");
        boot_metrics::log_milestone("Heap init");
    }
    ram_log::log("HEAP OK");
    crate::log_info!(
        "boot",
        "heap ready base=0x{:x} test_value={}",
        heap_base as u64,
        *value
    );
    (heap_base, value)
}
