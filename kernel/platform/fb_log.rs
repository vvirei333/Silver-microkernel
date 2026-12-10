//! On-screen boot console for a simple framebuffer.
//!
//! Linux-like boot logs are not useful if the only channel is a UART that a
//! phone does not expose. The Redmi panel is already mapped as `cont_splash`,
//! so the same console writes are mirrored here after the framebuffer is
//! initialised. The UART remains the primary channel on QEMU; this module is
//! dormant until `init` sees a usable canvas.
//!
//! Writes are line-oriented and scroll the body while keeping a fixed header.
//! Every completed line is cleaned to the point of coherency so the display
//! controller sees it even though the kernel maps DRAM as write-back cacheable.

use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use silver_microkernel::simplefb::{Canvas, Info};

// Reuse the browser's 5x7 font instead of keeping a second glyph table.
#[path = "../../userspace/src/font5x7.rs"]
mod font5x7;

const SCALE: usize = 3;
const CELL_W: usize = (font5x7::GLYPH_WIDTH as usize + 1) * SCALE;
const CELL_H: usize = (font5x7::GLYPH_HEIGHT as usize + 3) * SCALE;
const MARGIN_X: usize = 24;
const HEADER_H: usize = 168;
#[cfg(feature = "fog")]
const BOTTOM: usize = 80;
#[cfg(not(feature = "fog"))]
const BOTTOM: usize = 24;

const BG: u32 = 0xFF05_070C;
const FG: u32 = 0xFFD8_E2F0;
const TITLE: u32 = 0xFF39_D2FF;
const MUTED: u32 = 0xFF8F_A3BF;
const ACCENT: u32 = 0xFF1B_6F8A;

static READY: AtomicBool = AtomicBool::new(false);
// When the on-screen keyboard is expanded it owns the lower panel. Log drawing
// pauses rather than painting over the keys; the parser resumes on collapse.
static OVERLAY_ACTIVE: AtomicBool = AtomicBool::new(false);
static LOCK: AtomicBool = AtomicBool::new(false);
/// Diagnostic progress counter, painted by [`set_step`]. Deliberately not
/// covered by [`LOCK`]: it exists precisely for the case where the console
/// path is what wedged.
static STEP: AtomicUsize = AtomicUsize::new(0);
/// Last value a diagnostic step read, shown next to the step number.
/// `usize::MAX` means "no value".
static VALUE: AtomicUsize = AtomicUsize::new(usize::MAX);
/// When set, `VALUE` is a count of seconds and is drawn in decimal. A photo of
/// the band then dates the boot, which is what separates "the SoC reset two
/// seconds after this step" from "it hung here".
static VALUE_IS_SECONDS: AtomicBool = AtomicBool::new(false);
/// Last second the liveness beacon was drawn for, so the timer tick only
/// repaints when the value visible in a photo actually changes.
static BEAT: AtomicUsize = AtomicUsize::new(usize::MAX);
static BASE: AtomicUsize = AtomicUsize::new(0);
static WIDTH: AtomicUsize = AtomicUsize::new(0);
static HEIGHT: AtomicUsize = AtomicUsize::new(0);
static STRIDE: AtomicUsize = AtomicUsize::new(0);
static COLS: AtomicUsize = AtomicUsize::new(0);
static ROWS: AtomicUsize = AtomicUsize::new(0);
static CURSOR_X: AtomicUsize = AtomicUsize::new(0);
static CURSOR_Y: AtomicUsize = AtomicUsize::new(0);
// ANSI/VT parser state. The shell uses SGR colours, erase-line and relative
// cursor moves for line editing; without this the panel prints the raw
// `[40m`/`[2K` bytes. `ESC_STATE` is 1 after ESC and 2 inside CSI.
static ANSI_STATE: AtomicUsize = AtomicUsize::new(0);
static ANSI_VALUE: AtomicUsize = AtomicUsize::new(0);

struct Guard;

impl Guard {
    fn acquire() -> Option<Self> {
        if LOCK
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            Some(Self)
        } else {
            None
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        LOCK.store(false, Ordering::Release);
    }
}

/// Installs the text console on `info`; idempotent after the first success.
pub fn init(info: Info) {
    if info.width == 0 || info.height <= HEADER_H + BOTTOM || info.stride < info.width {
        return;
    }
    let Some(bytes) = info.bytes() else {
        return;
    };
    let Some(cols) = (info.width - 2 * MARGIN_X).checked_div(CELL_W) else {
        return;
    };
    let Some(rows) = (info.height - HEADER_H - BOTTOM).checked_div(CELL_H) else {
        return;
    };
    if cols == 0 || rows == 0 {
        return;
    }
    let Some(_guard) = Guard::acquire() else {
        return;
    };
    if READY.load(Ordering::Acquire) {
        return;
    }

    let base = crate::memory::phys_to_virt(info.base as usize);
    let pixels = unsafe { core::slice::from_raw_parts_mut(base as *mut u32, bytes / 4) };
    let Some(mut canvas) = Canvas::new(pixels, info.width, info.height, info.stride) else {
        return;
    };
    canvas.fill(BG);
    canvas.fill_rect(0, 0, info.width, 4, TITLE);
    let title_y = 24;
    let mut x = draw_line(&mut canvas, MARGIN_X, title_y, "SILVER MICROKERNEL ", TITLE);
    draw_line(&mut canvas, x, title_y, silver_microkernel::VERSION, MUTED);

    // Everything below comes from the live device tree. There is no board
    // table here: an unknown vendor still prints its own strings, and an
    // unnamed chip is reported as UNKNOWN rather than guessed.
    let platform = crate::fog::info();
    let model = platform.model_str();
    let model_y = 24 + CELL_H;
    x = draw_line(&mut canvas, MARGIN_X, model_y, "MODEL ", MUTED);
    draw_line(&mut canvas, x, model_y, model, FG);

    let soc_y = 24 + CELL_H * 2;
    match platform.soc() {
        Some(soc) => {
            x = draw_line(&mut canvas, MARGIN_X, soc_y, "SOC ", MUTED);
            x = draw_line(&mut canvas, x, soc_y, soc.vendor, TITLE);
            x = draw_line(&mut canvas, x, soc_y, " ", MUTED);
            x = draw_line(&mut canvas, x, soc_y, soc.name, TITLE);
            x = draw_line(&mut canvas, x, soc_y, "  PLATFORM ", MUTED);
            draw_line(&mut canvas, x, soc_y, soc.platform, FG);
        }
        None => {
            draw_line(
                &mut canvas,
                MARGIN_X,
                soc_y,
                "SOC UNKNOWN (NO VENDOR ID)",
                MUTED,
            );
        }
    }

    let compat_y = 24 + CELL_H * 3;
    x = draw_line(&mut canvas, MARGIN_X, compat_y, "COMPAT ", MUTED);
    draw_line(&mut canvas, x, compat_y, platform.compatible_str(), FG);
    canvas.fill_rect(MARGIN_X, HEADER_H - 6, info.width - 2 * MARGIN_X, 2, ACCENT);

    BASE.store(base, Ordering::Relaxed);
    WIDTH.store(info.width, Ordering::Relaxed);
    HEIGHT.store(info.height, Ordering::Relaxed);
    STRIDE.store(info.stride, Ordering::Relaxed);
    COLS.store(cols, Ordering::Relaxed);
    ROWS.store(rows, Ordering::Relaxed);
    CURSOR_X.store(0, Ordering::Relaxed);
    CURSOR_Y.store(0, Ordering::Relaxed);
    crate::mmu::clean_range_to_poc(base, bytes);
    READY.store(true, Ordering::Release);
}

/// Mirrors console bytes into the framebuffer. Safe before `init` and from
/// exception context; a busy lock drops bytes rather than risking a deadlock.
pub fn set_overlay(active: bool) {
    OVERLAY_ACTIVE.store(active, Ordering::Release);
}

pub fn write_bytes(bytes: &[u8]) {
    if !READY.load(Ordering::Acquire) || bytes.is_empty() || OVERLAY_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let Some(_guard) = Guard::acquire() else {
        return;
    };
    if !READY.load(Ordering::Relaxed) {
        return;
    }
    let base = BASE.load(Ordering::Relaxed);
    let width = WIDTH.load(Ordering::Relaxed);
    let height = HEIGHT.load(Ordering::Relaxed);
    let stride = STRIDE.load(Ordering::Relaxed);
    let cols = COLS.load(Ordering::Relaxed);
    let rows = ROWS.load(Ordering::Relaxed);
    if base == 0 || cols == 0 || rows == 0 {
        return;
    }
    let Some(length) = stride.checked_mul(height) else {
        return;
    };
    let pixels = unsafe { core::slice::from_raw_parts_mut(base as *mut u32, length) };
    let Some(mut canvas) = Canvas::new(pixels, width, height, stride) else {
        return;
    };
    let mut x = CURSOR_X.load(Ordering::Relaxed);
    let mut y = CURSOR_Y.load(Ordering::Relaxed);

    for &byte in bytes {
        let state = ANSI_STATE.load(Ordering::Relaxed);
        if state == 1 {
            // CSI is the only sequence family this console needs. Every other
            // two-byte escape is dropped rather than drawn literally.
            ANSI_STATE.store(if byte == b'[' { 2 } else { 0 }, Ordering::Relaxed);
            ANSI_VALUE.store(0, Ordering::Relaxed);
            continue;
        }
        if state == 2 {
            if byte.is_ascii_digit() {
                let value = ANSI_VALUE
                    .load(Ordering::Relaxed)
                    .saturating_mul(10)
                    .saturating_add((byte - b'0') as usize);
                ANSI_VALUE.store(value, Ordering::Relaxed);
                continue;
            }
            if byte == b';' || byte == b'?' {
                // SGR accepts a parameter list; the panel does not paint
                // colour yet, so only the first number matters for moves.
                continue;
            }
            if (0x40..=0x7e).contains(&byte) {
                let value = ANSI_VALUE.load(Ordering::Relaxed);
                let count = if value == 0 { 1 } else { value };
                match byte {
                    // ED (2J) and CUP (H) are deliberately ignored: the boot
                    // log above the shell is the only hardware diagnostic on
                    // this panel, so the shell must not erase it.
                    b'K' => {
                        for column in 0..cols {
                            erase_cell(&mut canvas, column, y);
                        }
                        clean_line(y);
                    }
                    b'D' => x = x.saturating_sub(count),
                    b'C' => x = (x + count).min(cols),
                    b'A' => y = y.saturating_sub(count),
                    b'B' => y = (y + count).min(rows.saturating_sub(1)),
                    _ => {}
                }
            }
            ANSI_STATE.store(0, Ordering::Relaxed);
            continue;
        }
        if byte == 0x1b {
            ANSI_STATE.store(1, Ordering::Relaxed);
            continue;
        }
        match byte {
            b'\r' => x = 0,
            b'\n' => {
                clean_line(y);
                x = 0;
                y += 1;
                if y >= rows {
                    scroll(&mut canvas);
                    y = rows - 1;
                }
            }
            0x08 => {
                if x > 0 {
                    x -= 1;
                    erase_cell(&mut canvas, x, y);
                }
            }
            b'\t' => {
                let spaces = 4 - (x % 4);
                for _ in 0..spaces {
                    let (next_x, next_y) = put_byte(&mut canvas, b' ', x, y, cols, rows);
                    x = next_x;
                    y = next_y;
                }
            }
            0x20..=0x7E => {
                let (next_x, next_y) = put_byte(&mut canvas, byte, x, y, cols, rows);
                x = next_x;
                y = next_y;
            }
            _ => {}
        }
    }
    CURSOR_X.store(x, Ordering::Relaxed);
    CURSOR_Y.store(y, Ordering::Relaxed);
}

pub fn write_byte(byte: u8) {
    write_bytes(&[byte]);
}

/// Liveness beacon owned by the timer interrupt, not by the console: one small
/// square in the top-right corner changes colour once per second. If the log
/// stops but the square keeps changing, the CPU and the panel are alive and the
/// stall is inside the console/OSK path. If the square freezes too, the CPU is
/// wedged (or interrupts stopped).
///
/// Takes **no** lock on purpose. The failure this probe exists for is a thread
/// that wedges while holding the console lock, and a try-lock beacon would be
/// the one thing it silences. Painting a 20x20 square from interrupt context
/// can race the log writer into a torn pixel; that is an acceptable price for a
/// signal that keeps ticking.
pub fn heartbeat(seconds: u64) {
    if !READY.load(Ordering::Acquire) {
        return;
    }
    let token = seconds as usize;
    if BEAT.swap(token, Ordering::Relaxed) == token {
        return;
    }
    let base = BASE.load(Ordering::Relaxed);
    let width = WIDTH.load(Ordering::Relaxed);
    let height = HEIGHT.load(Ordering::Relaxed);
    let stride = STRIDE.load(Ordering::Relaxed);
    if base == 0 || width < 64 || stride < width {
        return;
    }
    let Some(length) = stride.checked_mul(height) else {
        return;
    };
    let pixels = unsafe { core::slice::from_raw_parts_mut(base as *mut u32, length) };
    let Some(mut canvas) = Canvas::new(pixels, width, height, stride) else {
        return;
    };
    // Seven distinct colours, one per second: a photo always identifies the
    // exact second the beacon reached.
    const PALETTE: [u32; 7] = [
        0xFFFF_3B30, // red
        0xFFFF_9F0A, // orange
        0xFFFF_D60A, // yellow
        0xFF30_D158, // green
        0xFF0A_84FF, // blue
        0xFFBF_5AF2, // purple
        0xFFFF_FFFF, // white
    ];
    let colour = PALETTE[(seconds % PALETTE.len() as u64) as usize];
    let size = 20;
    let x = width.saturating_sub(size + 8);
    canvas.fill_rect(x, 6, size, size, colour);
    // The whole square must be written back: cleaning a single row leaves the
    // other 19 lines dirty in the D-cache, where the display controller cannot
    // see them, and the beacon looks frozen even while it runs.
    let rows = 32.min(height);
    crate::mmu::clean_range_to_poc(base, rows * stride * 4);
}

/// Publishes the diagnostic step and paints it as one full-width band along the
/// bottom edge of the panel, with a distinct colour per step.
///
/// Lock-free like the beacon: the ramp-up code calls this from the very thread
/// that the console can wedge. A band survives a photo of part of the screen,
/// and it does not depend on the text console, whose partial lines stay
/// invisible until their newline is cleaned to the display.
pub fn set_step(step: usize) {
    STEP.store(step, Ordering::Relaxed);
    VALUE.store(usize::MAX, Ordering::Relaxed);
    VALUE_IS_SECONDS.store(false, Ordering::Relaxed);
    paint_step_band();
}

/// Shows the value the current step just read next to the step number.
/// `usize::MAX` means "no value".
pub fn set_value(value: usize) {
    VALUE.store(value, Ordering::Relaxed);
    VALUE_IS_SECONDS.store(false, Ordering::Relaxed);
    paint_step_band();
}

/// Shows a second count next to the step number, in decimal. Repainting is the
/// caller's business: the band is a large fill, so it is only redrawn when the
/// number a photo would show actually changes.
pub fn set_clock(seconds: u64) {
    VALUE.store(seconds as usize, Ordering::Relaxed);
    VALUE_IS_SECONDS.store(true, Ordering::Relaxed);
    paint_step_band();
}

/// Paints the panic code across the top of the panel. Separate from the step
/// band so a photo still shows which step was running when it panicked.
pub fn panic_mark(code: u64) {
    paint_top_band("PANIC ", code, 0xFFFF_3B30);
}

/// Paints a reset/alarm reason across the top of the panel. A spontaneous
/// reboot then has a visible cause, which distinguishes it from a bus stall
/// (that paints nothing at all).
pub fn alarm_mark(prefix: &str, value: u64) {
    paint_top_band(prefix, value, 0xFFFF_9F0A);
}

/// One colour per step; a photo maps the band straight to the last step.
const STEP_COLOURS: [u32; 6] = [
    0xFF3A_86FF, // blue
    0xFF30_D158, // green
    0xFFFF_D60A, // yellow
    0xFFFF_9F0A, // orange
    0xFFBF_5AF2, // purple
    0xFFFF_5E7A, // pink
];

fn paint_step_band() {
    if !READY.load(Ordering::Acquire) {
        return;
    }
    let base = BASE.load(Ordering::Relaxed);
    let width = WIDTH.load(Ordering::Relaxed);
    let height = HEIGHT.load(Ordering::Relaxed);
    let stride = STRIDE.load(Ordering::Relaxed);
    if base == 0 || width < 320 || stride < width {
        return;
    }
    let Some(length) = stride.checked_mul(height) else {
        return;
    };
    let pixels = unsafe { core::slice::from_raw_parts_mut(base as *mut u32, length) };
    let Some(mut canvas) = Canvas::new(pixels, width, height, stride) else {
        return;
    };
    // The bottom margin (`BOTTOM`) is reserved for the on-screen keyboard, so
    // the band lives there: it never competes with log text, and the keyboard
    // painting over it is itself the signal that touch came up.
    let band_h = 60;
    let top = height.saturating_sub(band_h + 12);
    let step = STEP.load(Ordering::Relaxed);
    let colour = STEP_COLOURS[step % STEP_COLOURS.len()];
    canvas.fill_rect(0, top, width, band_h, colour);

    let mut text = [0u8; 48];
    let mut used = push_str(&mut text, 0, "STEP ");
    used = push_dec(&mut text, used, step as u64);
    let value = VALUE.load(Ordering::Relaxed);
    if value != usize::MAX {
        if VALUE_IS_SECONDS.load(Ordering::Relaxed) {
            used = push_str(&mut text, used, "   t=");
            used = push_dec(&mut text, used, value as u64);
            used = push_str(&mut text, used, "s");
        } else {
            used = push_str(&mut text, used, "   0x");
            used = push_hex(&mut text, used, value as u64);
        }
    }
    if let Ok(label) = core::str::from_utf8(&text[..used]) {
        draw_text(&mut canvas, MARGIN_X, top + 9, label, BG, 6);
    }
    crate::mmu::clean_range_to_poc(base + top * stride * 4, band_h * stride * 4);
}

fn paint_top_band(prefix: &str, value: u64, colour: u32) {
    if !READY.load(Ordering::Acquire) {
        return;
    }
    let base = BASE.load(Ordering::Relaxed);
    let width = WIDTH.load(Ordering::Relaxed);
    let height = HEIGHT.load(Ordering::Relaxed);
    let stride = STRIDE.load(Ordering::Relaxed);
    if base == 0 || width < 320 || stride < width {
        return;
    }
    let Some(length) = stride.checked_mul(height) else {
        return;
    };
    let pixels = unsafe { core::slice::from_raw_parts_mut(base as *mut u32, length) };
    let Some(mut canvas) = Canvas::new(pixels, width, height, stride) else {
        return;
    };
    let band_h = 68.min(height);
    canvas.fill_rect(0, 0, width, band_h, colour);
    let mut text = [0u8; 48];
    let mut used = push_str(&mut text, 0, prefix);
    used = push_dec(&mut text, used, value);
    if let Ok(label) = core::str::from_utf8(&text[..used]) {
        let y = band_h.saturating_sub(42) / 2;
        draw_text(&mut canvas, MARGIN_X, y, label, BG, 6);
    }
    crate::mmu::clean_range_to_poc(base, band_h * stride * 4);
}

fn push_str(out: &mut [u8], mut used: usize, text: &str) -> usize {
    for byte in text.bytes() {
        if used < out.len() {
            out[used] = byte;
            used += 1;
        }
    }
    used
}

fn push_dec(out: &mut [u8], mut used: usize, value: u64) -> usize {
    let mut digits = [0u8; 20];
    let mut count = 0;
    let mut rest = value;
    if rest == 0 {
        digits[0] = b'0';
        count = 1;
    } else {
        while rest != 0 && count < digits.len() {
            digits[count] = b'0' + (rest % 10) as u8;
            rest /= 10;
            count += 1;
        }
    }
    while count > 0 {
        count -= 1;
        if used < out.len() {
            out[used] = digits[count];
            used += 1;
        }
    }
    used
}

fn push_hex(out: &mut [u8], mut used: usize, value: u64) -> usize {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut started = false;
    for shift in (0..16).rev() {
        let nibble = ((value >> (shift * 4)) & 0xF) as usize;
        if nibble == 0 && !started && shift != 0 {
            continue;
        }
        started = true;
        if used < out.len() {
            out[used] = DIGITS[nibble];
            used += 1;
        }
    }
    used
}

fn put_byte(
    canvas: &mut Canvas<'_>,
    byte: u8,
    mut x: usize,
    mut y: usize,
    cols: usize,
    rows: usize,
) -> (usize, usize) {
    if x >= cols {
        clean_line(y);
        x = 0;
        y += 1;
        if y >= rows {
            scroll(canvas);
            y = rows - 1;
        }
    }
    draw_char(canvas, x, y, byte as char);
    (x + 1, y)
}

fn draw_char(canvas: &mut Canvas<'_>, x: usize, y: usize, character: char) {
    let left = MARGIN_X + x * CELL_W;
    let top = HEADER_H + y * CELL_H;
    erase_cell(canvas, x, y);
    let glyph = font5x7::glyph(character);
    for (column, bits) in glyph.iter().enumerate() {
        for row in 0..font5x7::GLYPH_HEIGHT as usize {
            if bits & (1 << row) != 0 {
                canvas.fill_rect(left + column * SCALE, top + row * SCALE, SCALE, SCALE, FG);
            }
        }
    }
}

fn erase_cell(canvas: &mut Canvas<'_>, x: usize, y: usize) {
    canvas.fill_rect(
        MARGIN_X + x * CELL_W,
        HEADER_H + y * CELL_H,
        CELL_W,
        CELL_H,
        BG,
    );
}

fn clean_line(y: usize) {
    let base = BASE.load(Ordering::Relaxed);
    let stride = STRIDE.load(Ordering::Relaxed);
    if base == 0 || stride == 0 {
        return;
    }
    let start = base + (HEADER_H + y * CELL_H) * stride * 4;
    crate::mmu::clean_range_to_poc(start, CELL_H * stride * 4);
}

fn scroll(canvas: &mut Canvas<'_>) {
    let base = BASE.load(Ordering::Relaxed);
    let width = WIDTH.load(Ordering::Relaxed);
    let height = HEIGHT.load(Ordering::Relaxed);
    let stride = STRIDE.load(Ordering::Relaxed);
    if base == 0 || stride == 0 || height <= HEADER_H + CELL_H {
        return;
    }
    let rows = height - HEADER_H - CELL_H;
    unsafe {
        let pointer = base as *mut u32;
        ptr::copy(
            pointer.add((HEADER_H + CELL_H) * stride),
            pointer.add(HEADER_H * stride),
            rows * stride,
        );
    }
    canvas.fill_rect(0, height - CELL_H, width, CELL_H, BG);
    crate::mmu::clean_range_to_poc(
        base + HEADER_H * stride * 4,
        (height - HEADER_H) * stride * 4,
    );
}

fn draw_line(canvas: &mut Canvas<'_>, x: usize, y: usize, text: &str, color: u32) -> usize {
    draw_text(canvas, x, y, text, color, SCALE)
}

/// Same glyph table at an arbitrary scale. The step band uses a 6x scale so the
/// number is readable in a photo taken mid-boot, when the screen is small in the
/// frame and moving.
fn draw_text(
    canvas: &mut Canvas<'_>,
    x: usize,
    y: usize,
    text: &str,
    colour: u32,
    scale: usize,
) -> usize {
    let mut column = x;
    for character in text.chars() {
        let glyph = font5x7::glyph(character);
        for (index, bits) in glyph.iter().enumerate() {
            for row in 0..font5x7::GLYPH_HEIGHT as usize {
                if bits & (1 << row) != 0 {
                    canvas.fill_rect(column + index * scale, y + row * scale, scale, scale, colour);
                }
            }
        }
        column += (font5x7::GLYPH_WIDTH as usize + 1) * scale;
    }
    column
}
