//! On-screen keyboard for the Redmi panel.
//!
//! There is no USB or UART input on the phone, so the only way to type
//! "poweroff" is a panel overlay driven by the FocalTech touch controller.
//! The keyboard is deliberately a kernel overlay: it paints directly into the
//! cont_splash framebuffer and feeds bytes into the same console input queue
//! the shell already reads through SYS_READ. The shell therefore does the line
//! editing and command execution; this module only provides the keys.

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use silver_microkernel::simplefb::{Canvas, Info};

use crate::console;
use crate::fb_log;
use crate::nvt_touch;
use crate::synaptics_s3910;
use crate::memory;

#[path = "../platform/font5x7.rs"]
mod font5x7;

const SCALE: usize = 3;
const GLYPH_ADVANCE: usize = (font5x7::GLYPH_WIDTH as usize + 1) * SCALE;
const PANEL_H: usize = 520;
const TAB_H: usize = 56;
const ROW_H: usize = 58;
const ROW_GAP: usize = 6;
const KEY_GAP: usize = 6;

const BG: u32 = 0xFF07_0B14;
const PANEL: u32 = 0xFF10_1826;
const PANEL_EDGE: u32 = 0xFF2C_3E5C;
const KEY: u32 = 0xFF1B_2A42;
const KEY_EDGE: u32 = 0xFF3C_577A;
const KEY_ACTIVE: u32 = 0xFF1B_6F8A;
const FG: u32 = 0xFFE4_EDF9;
const MUTED: u32 = 0xFF8F_A3BF;
const ACCENT: u32 = 0xFF39_D2FF;

static INITIALIZED: AtomicBool = AtomicBool::new(false);
static TOUCH_READY: AtomicBool = AtomicBool::new(false);
static VISIBLE: AtomicBool = AtomicBool::new(false);
static DIGITS: AtomicBool = AtomicBool::new(false);
static TEXT_LEN: AtomicUsize = AtomicUsize::new(0);
const TEXT_CAP: usize = 48;
static mut TEXT: [u8; TEXT_CAP] = [0; TEXT_CAP];

#[derive(Copy, Clone)]
enum Key {
    Char(u8),
    Delete,
    Space,
    Enter,
    Hide,
    Mode,
}

fn panel_y(info: &Info) -> usize {
    info.height.saturating_sub(PANEL_H)
}

fn tab_y(info: &Info) -> usize {
    info.height.saturating_sub(TAB_H)
}

fn draw_text(canvas: &mut Canvas, x: usize, y: usize, text: &str, scale: usize, color: u32) {
    let mut cursor = x;
    for byte in text.bytes() {
        let glyph = font5x7::glyph(byte as char);
        for (column, bits) in glyph.iter().enumerate() {
            for row in 0..font5x7::GLYPH_HEIGHT as usize {
                if *bits & (1 << row) != 0 {
                    canvas.fill_rect(
                        cursor + column * scale,
                        y + row * scale,
                        scale,
                        scale,
                        color,
                    );
                }
            }
        }
        cursor += (font5x7::GLYPH_WIDTH as usize + 1) * scale;
    }
}

fn text_width(text: &str, scale: usize) -> usize {
    text.len() * (font5x7::GLYPH_WIDTH as usize + 1) * scale
}

fn draw_centered(canvas: &mut Canvas, x: usize, y: usize, w: usize, text: &str, scale: usize, color: u32) {
    let width = text_width(text, scale);
    let left = x + w.saturating_sub(width) / 2;
    draw_text(canvas, left, y, text, scale, color);
}

fn button(canvas: &mut Canvas, x: usize, y: usize, w: usize, h: usize, label: &str, active: bool) {
    canvas.fill_rect(x, y, w, h, if active { KEY_ACTIVE } else { KEY });
    canvas.fill_rect(x, y, w, 2, KEY_EDGE);
    canvas.fill_rect(x, y + h.saturating_sub(2), w, 2, KEY_EDGE);
    let scale = 3;
    let label_y = y + h.saturating_sub(font5x7::GLYPH_HEIGHT as usize * scale) / 2;
    draw_centered(canvas, x, label_y, w, label, scale, FG);
}

fn draw_text_field(canvas: &mut Canvas, info: &Info) {
    let y = panel_y(info) + 48;
    canvas.fill_rect(16, y, info.width.saturating_sub(32), 52, BG);
    canvas.fill_rect(16, y, info.width.saturating_sub(32), 2, PANEL_EDGE);
    canvas.fill_rect(16, y + 50, info.width.saturating_sub(32), 2, PANEL_EDGE);

    let length = TEXT_LEN.load(Ordering::Acquire).min(TEXT_CAP);
    let text = unsafe { core::str::from_utf8(&TEXT[..length]).unwrap_or("") };
    let mut visible = text;
    // Keep the newest characters in view; the buffer is longer than the field.
    while text_width(visible, 3) + 120 > info.width && !visible.is_empty() {
        visible = &visible[1..];
    }
    draw_text(canvas, 28, y + 17, visible, 3, FG);
    let cursor_x = 28 + text_width(visible, 3) + 2;
    canvas.fill_rect(cursor_x.min(info.width - 30), y + 14, 3, 24, ACCENT);
}

fn draw_tab(canvas: &mut Canvas, info: &Info) {
    let y = tab_y(info);
    canvas.fill_rect(0, y, info.width, TAB_H, PANEL);
    canvas.fill_rect(0, y, info.width, 3, ACCENT);
    let ready = TOUCH_READY.load(Ordering::Acquire);
    let label = if ready { "KEYBOARD  -  TAP TO OPEN" } else { "KEYBOARD  -  TOUCH OFFLINE" };
    draw_centered(canvas, 0, y + 17, info.width, label, 3, if ready { FG } else { MUTED });
}

fn each_key(digits: bool, mut f: impl FnMut(Key, usize, usize, usize, usize)) {
    // Panel-relative coordinates; callers add panel_y + vertical offsets.
    let width = 720usize;
    let rows: [[&[u8]; 4]; 2] = [
        [b"1234567890", b"qwertyuiop", b"asdfghjkl", b"zxcvbnm,."],
        [b"qwertyuiop", b"asdfghjkl", b"zxcvbnm,.", b"1234567890"],
    ];
    let selected = if digits { &rows[0] } else { &rows[1] };
    let row_y = 122usize;
    for (row_index, row) in selected.iter().enumerate() {
        let count = row.len();
        let total = count * 64 + count.saturating_sub(1) * KEY_GAP;
        let start = (width.saturating_sub(total)) / 2;
        for (column, &byte) in row.iter().enumerate() {
            let x = start + column * (64 + KEY_GAP);
            let y = row_y + row_index * (ROW_H + ROW_GAP);
            f(Key::Char(byte), x, y, 64, ROW_H);
        }
    }

    // Bottom action row.
    let labels: [(Key, &str); 5] = [
        (Key::Mode, if digits { "ABC" } else { "123" }),
        (Key::Space, "SPACE"),
        (Key::Delete, "DEL"),
        (Key::Enter, "ENTER"),
        (Key::Hide, "HIDE"),
    ];
    let key_w = 130usize;
    let total = labels.len() * key_w + (labels.len() - 1) * 8;
    let start = (width.saturating_sub(total)) / 2;
    let y = row_y + 4 * (ROW_H + ROW_GAP) + 10;
    for (index, (key, _label)) in labels.iter().enumerate() {
        let x = start + index * (key_w + 8);
        f(*key, x, y, key_w, ROW_H);
    }
}

fn draw_panel(canvas: &mut Canvas, info: &Info) {
    let y = panel_y(info);
    canvas.fill_rect(0, y, info.width, PANEL_H, PANEL);
    canvas.fill_rect(0, y, info.width, 3, ACCENT);
    draw_text(canvas, 20, y + 16, "SILVER KEYBOARD", 3, ACCENT);
    draw_text(canvas, 20, y + 78, "TYPE INTO THE SHELL - ENTER RUNS THE LINE", 2, MUTED);
    draw_text_field(canvas, info);

    let digits = DIGITS.load(Ordering::Relaxed);
    let labels: [(Key, &str); 5] = [
        (Key::Mode, if digits { "ABC" } else { "123" }),
        (Key::Space, "SPACE"),
        (Key::Delete, "DEL"),
        (Key::Enter, "ENTER"),
        (Key::Hide, "HIDE"),
    ];
    each_key(digits, |key, x, key_y, w, h| {
        let mut one = [0u8; 1];
        let label: &str = match key {
            Key::Char(byte) => {
                one[0] = byte.to_ascii_uppercase();
                core::str::from_utf8(&one).unwrap_or("?")
            }
            _ => labels
                .iter()
                .find(|(candidate, _)| same_key(*candidate, key))
                .map(|(_, label)| *label)
                .unwrap_or("?"),
        };
        button(canvas, x, y + key_y, w, h, label, matches!(key, Key::Enter | Key::Hide));
    });
}

fn same_key(a: Key, b: Key) -> bool {
    matches!(
        (a, b),
        (Key::Delete, Key::Delete)
            | (Key::Space, Key::Space)
            | (Key::Enter, Key::Enter)
            | (Key::Hide, Key::Hide)
            | (Key::Mode, Key::Mode)
    )
}

fn with_canvas(action: impl FnOnce(&mut Canvas, &Info)) {
    let Some(info) = crate::display::panel() else {
        return;
    };
    if info.width == 0 || info.height <= PANEL_H || info.stride < info.width {
        return;
    }
    let Some(bytes) = info.bytes() else {
        return;
    };
    let base = memory::phys_to_virt(info.base as usize);
    let pixels = unsafe { core::slice::from_raw_parts_mut(base as *mut u32, bytes / 4) };
    let Some(mut canvas) = Canvas::new(pixels, info.width, info.height, info.stride) else {
        return;
    };
    action(&mut canvas, &info);
}

fn redraw() {
    with_canvas(|canvas, info| {
        if VISIBLE.load(Ordering::Acquire) {
            draw_panel(canvas, info);
        } else {
            draw_tab(canvas, info);
        }
    });
}

fn push_byte(byte: u8) {
    let length = TEXT_LEN.load(Ordering::Acquire);
    if length < TEXT_CAP {
        unsafe {
            TEXT[length] = byte;
        }
        TEXT_LEN.store(length + 1, Ordering::Release);
    }
    console::inject_byte(byte);
    redraw();
}

fn backspace() {
    let length = TEXT_LEN.load(Ordering::Acquire);
    if length > 0 {
        TEXT_LEN.store(length - 1, Ordering::Release);
        console::inject_byte(0x7F);
        redraw();
    }
}

fn on_key(key: Key) {
    match key {
        Key::Char(byte) => push_byte(byte),
        Key::Space => push_byte(b' '),
        Key::Delete => backspace(),
        Key::Enter => {
            console::inject_byte(b'\r');
            TEXT_LEN.store(0, Ordering::Release);
            redraw();
        }
        Key::Mode => {
            let digits = DIGITS.load(Ordering::Relaxed);
            DIGITS.store(!digits, Ordering::Release);
            redraw();
        }
        Key::Hide => {
            VISIBLE.store(false, Ordering::Release);
            fb_log::set_overlay(false);
            with_canvas(|canvas, info| {
                let y = panel_y(info);
                canvas.fill_rect(0, y, info.width, PANEL_H, BG);
                draw_text(canvas, 20, y + 12, "KEYBOARD HIDDEN - TAP THE TAB TO REOPEN", 3, MUTED);
            });
            redraw();
        }
    }
}

fn on_tap(x: u16, y: u16) {
    let Some(info) = crate::display::panel() else {
        return;
    };
    let x = x as usize;
    let y = y as usize;
    if !VISIBLE.load(Ordering::Acquire) {
        if y >= tab_y(&info) {
            VISIBLE.store(true, Ordering::Release);
            fb_log::set_overlay(true);
            redraw();
        }
        return;
    }

    let top = panel_y(&info);
    if y < top || y >= info.height {
        return;
    }
    let local_y = y - top;
    let digits = DIGITS.load(Ordering::Relaxed);
    let mut hit = None;
    each_key(digits, |key, key_x, key_y, w, h| {
        if hit.is_none()
            && x >= key_x
            && x < key_x + w
            && local_y >= key_y
            && local_y < key_y + h
        {
            hit = Some(key);
        }
    });
    if let Some(key) = hit {
        on_key(key);
    }
}

/// Starts touch and paints the collapsed keyboard tab. Touch failure is
/// non-fatal: the tab still says so instead of pretending the panel works.
pub fn init() {
    if INITIALIZED.swap(true, Ordering::AcqRel) {
        return;
    }
    console::write_str("OSK: init\r\n");
    let ready = if synaptics_s3910::present_from_dt() {
        synaptics_s3910::init()
    } else {
        nvt_touch::init()
    };
    TOUCH_READY.store(ready, Ordering::Release);
    if !ready {
        console::write_str("TOUCH: keyboard overlay is visible but input is offline\r\n");
    }
    // The 30 s deadline armed at interrupt init is a dead-man switch for the
    // bring-up. Once the controller answered, extend it: the keyboard exists to
    // be typed on, and a RAM-only image still returns to Android on its own.
    #[cfg(feature = "fog-auto-reset")]
    if ready {
        crate::fog::arm_auto_reset(30);
    }
    redraw();
}

/// Polled from the scheduler idle loop. The first call does the bring-up: that
/// runs with interrupts enabled, so the fog auto-reset deadline armed by
/// `boot::interrupts::init` can still fire if touch initialisation wedges.
/// Drawing only happens on state changes, not on every poll.
pub fn poll() {
    if !INITIALIZED.load(Ordering::Acquire) {
        init();
        return;
    }
    status_line();
    let point = if synaptics_s3910::is_ready() {
        synaptics_s3910::poll()
    } else {
        nvt_touch::poll()
    };
    if let Some((x, y)) = point {
        on_tap(x, y);
    }
}

static LAST_STATUS: AtomicUsize = AtomicUsize::new(0);

/// One line every three seconds: touch binding and the auto-reset countdown.
/// On a phone with no UART this is the only way to see whether the tree bound
/// the controller, so it stays until the diagnostic image resets.
fn status_line() {
    let now = crate::timer::ticks() as usize;
    let last = LAST_STATUS.load(Ordering::Relaxed);
    if now.wrapping_sub(last) < 300 {
        return;
    }
    LAST_STATUS.store(now, Ordering::Relaxed);
    console::write_str("STATUS touch=");
    console::write_dec_u64(TOUCH_READY.load(Ordering::Acquire) as u64);
    console::write_str(" dt=");
    console::write_dec_u64(
        (nvt_touch::bound_from_dt() || synaptics_s3910::bound_from_dt()) as u64,
    );
    if let Some(seconds) = crate::fog::auto_reset_remaining() {
        console::write_str(" reset=");
        console::write_dec_u64(seconds);
        console::write_str("s");
    }
    console::write_str("\r\n");
}
