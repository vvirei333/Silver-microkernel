//! Synaptics S3910 TouchComm (TCM) touch driver on QUPv3 GENI SPI.
//!
//! Board facts come from the live device tree rather than hard-coded
//! register maps: the touch node (`synaptics-s3910`, or an enabled
//! `synaptics,tcm-spi-hbp`) names reset/IRQ/enable GPIOs and panel
//! coordinates, its parent `spi@...` node gives the GENI SE base, and the
//! GCC/TLMM nodes give the clock controller and pin controller windows.
//!
//! The fallbacks below are the Realme GT Neo 5 (SM8475 / taro) values
//! extracted from the stock DTBO: SE4 at 0x990000, GCC at 0x100000, TLMM at
//! 0xf000000, reset GPIO20, IRQ GPIO21, enable-1v8 GPIO97, SPI GPIO16..19
//! muxed to `qup4`. Every fallback is logged.
//!
//! Wire protocol (Synaptics TouchComm, GPL vendor driver):
//!   * write: one SPI transfer `[cmd, len_lo, len_hi, payload...]`,
//!   * read: poll 9 bytes, header `[0xa5, code, len_lo, len_hi]`, payload,
//!     final padding byte `0x5a`; longer responses continue with a
//!     `[0xa5, 0x03, ...]` header on each next SPI read.
//! Commands used for bring-up: IDENTIFY (0x02), RESET (0x04),
//! GET_APPLICATION_INFO (0x20), GET_TOUCH_REPORT_CONFIG (0x25).
//! REPORT_TOUCH (0x11) payloads are parsed through the device's own report
//! configuration bytecode, the same way the Linux touch module does.

use core::arch::asm;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use crate::console;
use crate::fdt::{Fdt, NodeEvent};
use crate::memory::phys_to_virt;

// --- Realme GT Neo 5 (SM8475) fallbacks, used only without a live node ----

const FALLBACK_SE_BASE: u64 = 0x0099_0000;
const FALLBACK_GCC_BASE: u64 = 0x0010_0000;
const FALLBACK_TLMM_BASE: u64 = 0x0F00_0000;
const FALLBACK_RESET: u32 = 20;
const FALLBACK_IRQ: u32 = 21;
const FALLBACK_ENABLE: u32 = 97;
const FALLBACK_SPI_PINS: [u32; 4] = [16, 17, 18, 19];
const FALLBACK_PANEL_W: u32 = 1240;
const FALLBACK_PANEL_H: u32 = 2772;

// --- QUPv3 GENI SE registers (device data, same layout across SEs) --------

const GENI_OUTPUT_CTRL: usize = 0x24;
const GENI_FORCE_DEFAULT_REG: usize = 0x20;
const SE_GENI_CGC_CTRL: usize = 0x28;
const SE_GENI_STATUS: usize = 0x40;
const GENI_SER_M_CLK_CFG: usize = 0x48;
const SE_GENI_CLK_SEL: usize = 0x7c;
const SE_GENI_DMA_MODE_EN: usize = 0x258;
const SE_GENI_BYTE_GRAN: usize = 0x254;
const SE_GENI_TX_PACKING_CFG0: usize = 0x260;
const SE_GENI_TX_PACKING_CFG1: usize = 0x264;
const SE_GENI_RX_PACKING_CFG0: usize = 0x284;
const SE_GENI_RX_PACKING_CFG1: usize = 0x288;
const SE_GENI_M_CMD0: usize = 0x600;
const SE_GENI_M_CMD_CTRL: usize = 0x604;
const SE_GENI_M_IRQ_STATUS: usize = 0x610;
const SE_GENI_M_IRQ_EN: usize = 0x614;
const SE_GENI_M_IRQ_CLEAR: usize = 0x618;
const SE_GENI_S_IRQ_EN: usize = 0x644;
const SE_GENI_S_IRQ_CLEAR: usize = 0x648;
const SE_GENI_TX_FIFO: usize = 0x700;
const SE_GENI_RX_FIFO: usize = 0x780;
const SE_GENI_TX_FIFO_STATUS: usize = 0x800;
const SE_GENI_RX_FIFO_STATUS: usize = 0x804;
const SE_GENI_RX_WATERMARK_REG: usize = 0x810;
const SE_GENI_RX_RFR_WATERMARK_REG: usize = 0x814;
const SE_GSI_EVENT_EN: usize = 0xe18;
const SE_IRQ_EN: usize = 0xe1c;
const SE_HW_PARAM_1: usize = 0xe28;
const SE_DMA_GENERAL_CFG: usize = 0xe30;
const SE_FW: usize = 0x68;
const SE_SPI_TRANS_CFG: usize = 0x25c;
const SE_SPI_CPHA: usize = 0x224;
const SE_SPI_LOOPBACK: usize = 0x22c;
const SE_SPI_CPOL: usize = 0x230;
const SE_SPI_DEMUX_OUTPUT_INV: usize = 0x24c;
const SE_SPI_DEMUX_SEL: usize = 0x250;
const SE_SPI_WORD_LEN: usize = 0x268;
const SE_SPI_TX_TRANS_LEN: usize = 0x26c;
const SE_SPI_RX_TRANS_LEN: usize = 0x270;

const M_CMD_ACTIVE: u32 = 1 << 0;
const M_CMD_DONE: u32 = 1 << 0;
const M_CMD_ABORT: u32 = 1 << 1;
const M_CMD_OVERRUN: u32 = 1 << 1;
const M_ILLEGAL_CMD: u32 = 1 << 2;
const M_CMD_FAILURE: u32 = 1 << 3;
const SPI_TX_ONLY: u32 = 1;
const SPI_TX_RX: u32 = 7;
const M_OPCODE_SHIFT: u32 = 27;
const TX_FIFO_WC: u32 = 0x0FFF_FFFF;
const RX_FIFO_WC: u32 = 0x01FF_FFFF;
const RX_LAST: u32 = 1 << 31;

// SM8475 (taro) GCC QUPv3 wrap1 SE4 clocks. These offsets are from the
// upstream gcc-sm8450 driver; the SE's DTS clocks are <&gcc 0x5e 0x86 0x87>.
const GCC_QUPV3_WRAP_BRANCH_VOTE: usize = 0x62008;
const GCC_WRAP1_SE4_BRANCH_BITS: u32 = (1 << 26) | (1 << 20) | (1 << 21);
const GCC_WRAP1_SE4_RCG: usize = 0x284e4;
const GCC_WRAP1_SE4_RCG_MND: usize = 0x284e8;
const GCC_WRAP1_SE4_CBCR: usize = 0x284dc;
const GCC_WRAP1_M_AHB: usize = 0x28004;
const GCC_WRAP1_S_AHB: usize = 0x28008;

const TLMM_GPIO_STRIDE: u64 = 0x1000;
const QUP4_FUNCTION: u32 = 95; // sm8450 pinctrl enum: ..., qup3=94, qup4=95

// --- TouchComm protocol ----------------------------------------------------

const TCM_MARKER: u8 = 0xa5;
const TCM_PADDING: u8 = 0x5a;
const TCM_HEADER_SIZE: usize = 4;

const CMD_IDENTIFY: u8 = 0x02;
const CMD_RESET: u8 = 0x04;
const CMD_RUN_APPLICATION_FIRMWARE: u8 = 0x14;
const CMD_GET_APPLICATION_INFO: u8 = 0x20;
const CMD_GET_TOUCH_REPORT_CONFIG: u8 = 0x25;
const CMD_GET_FEATURES: u8 = 0x32;

const STATUS_IDLE: u8 = 0x00;
const STATUS_OK: u8 = 0x01;
const STATUS_BUSY: u8 = 0x02;
const STATUS_CONTINUED_READ: u8 = 0x03;

const MODE_APPLICATION: u8 = 0x01;

const REPORT_IDENTIFY: u8 = 0x10;
const REPORT_TOUCH: u8 = 0x11;

const APP_STATUS_BOOTING: u16 = 0x01;
const APP_STATUS_UPDATING: u16 = 0x02;

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_ABS: u16 = 3;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const BTN_TOUCH: u16 = 0x14a;

const MAX_OBJECTS: usize = 10;
const MAX_CONFIG: usize = 128;
const TCM_BUF: usize = 256;
const TCM_FIRST_READ: usize = 9;

// --- state ----------------------------------------------------------------

#[derive(Clone, Copy)]
struct Bind {
    se: u64,
    gcc: u64,
    tlmm: u64,
    reset: Option<u32>,
    irq: u32,
    enable: Option<u32>,
    panel_w: u32,
    panel_h: u32,
}

static BOUND: AtomicBool = AtomicBool::new(false);
static READY: AtomicBool = AtomicBool::new(false);
static DOWN: AtomicBool = AtomicBool::new(false);
static BUSY: AtomicBool = AtomicBool::new(false);
static LAST_POLL: AtomicUsize = AtomicUsize::new(0);
static PROBE_ERRORS: AtomicUsize = AtomicUsize::new(0);
static SPI_ERRORS: AtomicUsize = AtomicUsize::new(0);
static mut BIND: Option<Bind> = None;
static mut TOUCH_CONFIG: [u8; MAX_CONFIG] = [0; MAX_CONFIG];
static mut TOUCH_CONFIG_LEN: usize = 0;
static mut MAX_X: u32 = FALLBACK_PANEL_W;
static mut MAX_Y: u32 = FALLBACK_PANEL_H;

fn bind() -> &'static Bind {
    unsafe {
        (*ptr::addr_of!(BIND))
            .as_ref()
            .expect("S3910 bind used before init")
    }
}

fn note_error(counter: &AtomicUsize) {
    counter.fetch_add(1, Ordering::Relaxed);
}

// --- tiny timer/GPIO helpers (same counter-based scheme as other drivers) --

fn counter() -> u64 {
    let value: u64;
    unsafe { asm!("mrs {}, cntpct_el0", out(reg) value, options(nomem, nostack)) };
    value
}

fn counter_frequency() -> u64 {
    let value: u64;
    unsafe { asm!("mrs {}, cntfrq_el0", out(reg) value, options(nomem, nostack)) };
    if value == 0 { 19_200_000 } else { value }
}

fn delay_us(microseconds: u64) {
    let start = counter();
    let ticks = microseconds.saturating_mul(counter_frequency()) / 1_000_000;
    while counter().wrapping_sub(start) < ticks {
        core::hint::spin_loop();
    }
}

fn delay_ms(milliseconds: u64) {
    delay_us(milliseconds.saturating_mul(1000));
}

fn barrier() {
    unsafe { asm!("dsb sy", options(nomem, nostack)) };
}

fn se_read(offset: usize) -> u32 {
    unsafe { ptr::read_volatile(phys_to_virt(bind().se as usize + offset) as *const u32) }
}

fn se_write(offset: usize, value: u32) {
    unsafe { ptr::write_volatile(phys_to_virt(bind().se as usize + offset) as *mut u32, value) }
}

fn gcc_read(offset: usize) -> u32 {
    unsafe { ptr::read_volatile(phys_to_virt(bind().gcc as usize + offset) as *const u32) }
}

fn gcc_write(offset: usize, value: u32) {
    unsafe { ptr::write_volatile(phys_to_virt(bind().gcc as usize + offset) as *mut u32, value) }
}

fn pin_offset(pin: u32) -> usize {
    (bind().tlmm + pin as u64 * TLMM_GPIO_STRIDE) as usize
}

fn tlmm_read(offset: usize) -> u32 {
    unsafe { ptr::read_volatile(phys_to_virt(offset) as *const u32) }
}

fn tlmm_write(offset: usize, value: u32) {
    unsafe { ptr::write_volatile(phys_to_virt(offset) as *mut u32, value) }
}

/// pull 0:1, function 2:5, drive 6:8, output-enable 9.
fn gpio_config(pin: u32, function: u32, pull: u32, drive: u32, output: bool) {
    let value =
        (pull & 0x3) | ((function & 0xF) << 2) | ((drive & 0x7) << 6) | ((output as u32) << 9);
    tlmm_write(pin_offset(pin), value);
}

fn gpio_set(pin: u32, high: bool) {
    let offset = pin_offset(pin) + 4;
    let mut value = tlmm_read(offset);
    if high {
        value |= 0b10;
    } else {
        value &= !0b10;
    }
    tlmm_write(offset, value);
}

fn gpio_get(pin: u32) -> bool {
    tlmm_read(pin_offset(pin) + 4) & 1 != 0
}

fn lock_bus() -> bool {
    BUSY.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

fn unlock_bus() {
    BUSY.store(false, Ordering::Release);
}

// --- GENI SPI SE bring-up --------------------------------------------------

fn clocks_on() -> bool {
    // Vote all three QUPv3 wrap1 SE4/AHB branches and select BI_TCXO
    // (19.2 MHz) with MND=0 on the SE source. Source clock needs the RCG
    // handshake; the three branches are voted in the GCC vote register.
    let vote = gcc_read(GCC_QUPV3_WRAP_BRANCH_VOTE);
    gcc_write(
        GCC_QUPV3_WRAP_BRANCH_VOTE,
        vote | GCC_WRAP1_SE4_BRANCH_BITS,
    );
    gcc_write(GCC_WRAP1_SE4_RCG_MND, 0);
    gcc_write(GCC_WRAP1_SE4_RCG, gcc_read(GCC_WRAP1_SE4_RCG) | 1);

    let mut rcg = false;
    for _ in 0..100_000 {
        if gcc_read(GCC_WRAP1_SE4_RCG) & 1 == 0 {
            rcg = true;
            break;
        }
    }
    let mut branch = true;
    for offset in [GCC_WRAP1_SE4_CBCR, GCC_WRAP1_M_AHB, GCC_WRAP1_S_AHB] {
        let mut halted = true;
        for _ in 0..100_000 {
            if gcc_read(offset) & (1 << 31) == 0 {
                halted = false;
                break;
            }
        }
        branch &= !halted;
    }
    barrier();
    console::write_str("SYNA: gcc rcg=");
    console::write_dec_u64(rcg as u64);
    console::write_str(" branch=");
    console::write_dec_u64(branch as u64);
    console::write_str("\r\n");
    rcg
}

fn fifo_depth() -> u32 {
    let rx = se_read(SE_HW_PARAM_1);
    let depth = (rx >> 16) & 0x3F;
    if depth < 4 || depth > 16 { 16 } else { depth }
}

fn se_init() -> bool {
    let fw = se_read(SE_FW);
    if (fw >> 8) & 0xFF != 1 {
        console::write_str("SYNA: SE4 has no GENI SPI firmware, fw=0x");
        console::write_hex_u64(fw as u64);
        console::write_str("\r\n");
        return false;
    }
    let status = se_read(SE_GENI_STATUS);
    if status & 0x1001 != 0 {
        console::write_str("SYNA: SE4 busy status=0x");
        console::write_hex_u64(status as u64);
        console::write_str("\r\n");
        return false;
    }

    se_write(SE_GENI_DMA_MODE_EN, 0);
    se_write(SE_GENI_M_IRQ_EN, 0);
    se_write(SE_GENI_S_IRQ_EN, 0);
    se_write(SE_GENI_M_IRQ_CLEAR, 0xFFFF_FFFF);
    se_write(SE_GENI_S_IRQ_CLEAR, 0xFFFF_FFFF);
    se_write(SE_GSI_EVENT_EN, 0);
    se_write(SE_IRQ_EN, 0);
    se_write(GENI_OUTPUT_CTRL, 0x7F);
    se_write(GENI_FORCE_DEFAULT_REG, 1);
    se_write(SE_GENI_CGC_CTRL, se_read(SE_GENI_CGC_CTRL) | 0x7F);
    se_write(SE_DMA_GENERAL_CFG, se_read(SE_DMA_GENERAL_CFG) | 0xF);

    // 19.2 MHz TCXO / 2 = 9.6 MHz SPI clock, within the 12 MHz normal limit.
    se_write(GENI_SER_M_CLK_CFG, (2 << 4) | 1);
    se_write(SE_GENI_CLK_SEL, 0);
    se_write(SE_SPI_CPHA, 0);
    se_write(SE_SPI_CPOL, 0);
    se_write(SE_SPI_LOOPBACK, 0);
    se_write(SE_SPI_DEMUX_SEL, 0);
    se_write(SE_SPI_DEMUX_OUTPUT_INV, 0);
    se_write(SE_SPI_TRANS_CFG, se_read(SE_SPI_TRANS_CFG) & !(1 << 1));
    se_write(SE_SPI_WORD_LEN, 4);
    se_write(SE_GENI_BYTE_GRAN, 0);
    se_write(SE_GENI_TX_PACKING_CFG0, 0x0007_F8FE);
    se_write(SE_GENI_TX_PACKING_CFG1, 0x000F_FEFE);
    se_write(SE_GENI_RX_PACKING_CFG0, 0x0007_F8FE);
    se_write(SE_GENI_RX_PACKING_CFG1, 0x000F_FEFE);

    let depth = fifo_depth();
    se_write(SE_GENI_RX_WATERMARK_REG, if depth > 3 { depth - 3 } else { 1 });
    se_write(
        SE_GENI_RX_RFR_WATERMARK_REG,
        if depth > 2 { depth - 2 } else { 1 },
    );
    se_write(SE_GENI_M_IRQ_EN, 0x4);
    barrier();
    true
}

/// One GENI primary-sequencer FIFO transfer (no GPI DMA), identical to the
/// proven Novatek path: opcode is SPI_TX_ONLY / SPI_RX_ONLY / SPI_TX_RX and
/// both lengths are in bytes.
fn transfer(opcode: u32, params: u32, tx: &[u8], rx: &mut [u8]) -> bool {
    let length = tx.len().max(rx.len());
    if length == 0 {
        return true;
    }
    let depth = fifo_depth().max(2);

    se_write(SE_GENI_M_IRQ_CLEAR, 0xFFFF_FFFF);
    se_write(SE_SPI_TX_TRANS_LEN, tx.len() as u32);
    se_write(SE_SPI_RX_TRANS_LEN, rx.len() as u32);
    let stale = se_read(SE_GENI_RX_FIFO_STATUS) & RX_FIFO_WC;
    for _ in 0..stale {
        let _ = se_read(SE_GENI_RX_FIFO);
    }

    se_write(SE_GENI_M_CMD0, (opcode << M_OPCODE_SHIFT) | (params & 0x7FFF_FFFF));

    let mut tx_index = 0usize;
    let mut rx_index = 0usize;
    let deadline = counter().saturating_add(counter_frequency() / 20);

    while counter() < deadline {
        let mut tx_words = se_read(SE_GENI_TX_FIFO_STATUS) & TX_FIFO_WC;
        while tx_index < tx.len() && tx_words < depth {
            let mut word = 0u32;
            for byte in 0..4 {
                let index = tx_index + byte;
                if index < tx.len() {
                    word |= (tx[index] as u32) << (byte * 8);
                }
            }
            se_write(SE_GENI_TX_FIFO, word);
            tx_index = (tx_index + 4).min(tx.len());
            tx_words += 1;
        }

        let status = se_read(SE_GENI_RX_FIFO_STATUS);
        let words = status & RX_FIFO_WC;
        for _ in 0..words {
            let word = se_read(SE_GENI_RX_FIFO);
            for byte in 0..4 {
                let index = rx_index + byte;
                if index < rx.len() {
                    rx[index] = ((word >> (byte * 8)) & 0xFF) as u8;
                }
            }
            rx_index = (rx_index + 4).min(rx.len());
        }

        let irq = se_read(SE_GENI_M_IRQ_STATUS);
        if irq & (M_CMD_FAILURE | M_CMD_OVERRUN | M_ILLEGAL_CMD) != 0 {
            note_error(&SPI_ERRORS);
            return false;
        }
        if irq & M_CMD_DONE != 0 || se_read(SE_GENI_STATUS) & M_CMD_ACTIVE == 0 {
            let status = se_read(SE_GENI_RX_FIFO_STATUS);
            let words = status & RX_FIFO_WC;
            for _ in 0..words {
                let word = se_read(SE_GENI_RX_FIFO);
                for byte in 0..4 {
                    let index = rx_index + byte;
                    if index < rx.len() {
                        rx[index] = ((word >> (byte * 8)) & 0xFF) as u8;
                    }
                }
                rx_index = (rx_index + 4).min(rx.len());
            }
            let _ = status & RX_LAST;
            if rx_index < rx.len() {
                note_error(&SPI_ERRORS);
                return false;
            }
            return true;
        }
        core::hint::spin_loop();
    }
    se_write(SE_GENI_M_CMD_CTRL, M_CMD_ABORT);
    for _ in 0..10_000 {
        if se_read(SE_GENI_STATUS) & M_CMD_ACTIVE == 0 {
            break;
        }
        core::hint::spin_loop();
    }
    note_error(&SPI_ERRORS);
    false
}

fn spi_read(data: &mut [u8]) -> bool {
    let tx = [0xFFu8; TCM_BUF];
    if data.len() > tx.len() {
        return false;
    }
    transfer(SPI_TX_RX, 0, &tx[..data.len()], data)
}

fn spi_write(data: &[u8]) -> bool {
    transfer(SPI_TX_ONLY, 0, data, &mut [])
}

// --- TouchComm message transport ------------------------------------------

/// Reads one complete TCM message (header + payload + padding). Returns
/// `(code, payload length)` and copies only the payload into `out`.
fn tcm_read_message(out: &mut [u8]) -> Option<(u8, usize)> {
    let mut first = [0xFFu8; TCM_FIRST_READ];
    if !spi_read(&mut first) || first[0] != TCM_MARKER {
        return None;
    }
    let code = first[1];
    let payload_len = u16::from_le_bytes([first[2], first[3]]) as usize;
    if payload_len > out.len() || payload_len + 1 > TCM_BUF * 2 {
        return None;
    }
    let total = TCM_HEADER_SIZE + payload_len + 1;
    if total <= TCM_FIRST_READ {
        if first[TCM_HEADER_SIZE + payload_len] != TCM_PADDING {
            return None;
        }
        out[..payload_len].copy_from_slice(&first[TCM_HEADER_SIZE..TCM_HEADER_SIZE + payload_len]);
        return Some((code, payload_len));
    }
    let first_payload = TCM_FIRST_READ - TCM_HEADER_SIZE;
    let copy_first = first_payload.min(payload_len);
    out[..copy_first].copy_from_slice(&first[TCM_HEADER_SIZE..TCM_HEADER_SIZE + copy_first]);

    let mut got = copy_first;
    let mut remaining = total - TCM_FIRST_READ; // includes the padding byte
    while remaining > 0 {
        let chunk = remaining.min(TCM_BUF - 2);
        let mut buf = [0xFFu8; TCM_BUF];
        if !spi_read(&mut buf[..chunk + 2]) {
            return None;
        }
        if buf[0] != TCM_MARKER || buf[1] != STATUS_CONTINUED_READ {
            return None;
        }
        // Copy payload bytes, then remember the padding byte at out[payload_len].
        let data = &buf[2..2 + chunk];
        let payload_left = payload_len.saturating_sub(got);
        let take = payload_left.min(chunk);
        if take > 0 {
            out[got..got + take].copy_from_slice(&data[..take]);
            got += take;
        }
        if payload_left < chunk {
            // Last byte of the final continuation is the message padding.
            if data[chunk - 1] != TCM_PADDING {
                return None;
            }
        }
        remaining -= chunk;
    }
    if got != payload_len {
        return None;
    }
    Some((code, payload_len))
}

fn dispatch_async_report(code: u8, payload: &[u8]) {
    if code == REPORT_IDENTIFY {
        return;
    }
    if code == REPORT_TOUCH {
        let _ = touch_report(payload);
    }
}

/// Sends a command and waits for its status response. Unsolicited reports
/// arriving before the response are dispatched and skipped.
fn tcm_command(cmd: u8, payload: &[u8], response: &mut [u8]) -> Option<usize> {
    if payload.len() + 3 > TCM_BUF {
        return None;
    }
    let mut tx = [0u8; TCM_BUF];
    tx[0] = cmd;
    tx[1] = (payload.len() & 0xFF) as u8;
    tx[2] = (payload.len() >> 8) as u8;
    tx[3..3 + payload.len()].copy_from_slice(payload);
    if !spi_write(&tx[..3 + payload.len()]) {
        return None;
    }
    let mut msg = [0u8; TCM_BUF];
    for _ in 0..500 {
        if let Some((code, len)) = tcm_read_message(&mut msg) {
            if code < REPORT_IDENTIFY {
                if code == STATUS_OK || code == STATUS_IDLE || code == STATUS_BUSY
                    || code == 0x03
                {
                    if code != STATUS_OK && code != 0x03 {
                        // IDLE/BUSY responses carry no payload; keep waiting.
                        delay_ms(1);
                        continue;
                    }
                    let take = len.min(response.len());
                    response[..take].copy_from_slice(&msg[..take]);
                    return Some(take);
                }
                // Any other status code (<0x10) is a command error.
                return None;
            }
            dispatch_async_report(code, &msg[..len]);
        }
        delay_ms(1);
    }
    None
}

fn send_command_only(cmd: u8) -> bool {
    let tx = [cmd, 0, 0];
    spi_write(&tx)
}

// --- device tree binding ---------------------------------------------------

const MAX_PATH: usize = 96;
const MAX_DEPTH: usize = 20;

#[derive(Clone, Copy)]
struct PathBuf {
    bytes: [u8; MAX_PATH],
    len: u8,
}

impl Default for PathBuf {
    fn default() -> Self {
        Self { bytes: [0; MAX_PATH], len: 0 }
    }
}

impl PathBuf {
    fn set(&mut self, text: &str) -> bool {
        let bytes = text.as_bytes();
        if bytes.len() >= MAX_PATH {
            return false;
        }
        self.bytes[..bytes.len()].copy_from_slice(bytes);
        self.len = bytes.len() as u8;
        true
    }
    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len as usize]).unwrap_or("")
    }
    fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NodeKind {
    Other,
    TouchLow,
    TouchHigh,
    Spi,
    Gcc,
    Tlmm,
}

#[derive(Clone, Copy, Default)]
struct Paths {
    touch: PathBuf,
    spi: PathBuf,
    gcc: PathBuf,
    tlmm: PathBuf,
}

fn next_dt_string<'a>(rest: &mut &'a [u8]) -> Option<&'a str> {
    if rest.is_empty() {
        return None;
    }
    let end = rest.iter().position(|&byte| byte == 0)?;
    let text = core::str::from_utf8(&rest[..end]).ok()?;
    *rest = &rest[end + 1..];
    Some(text)
}

fn classify(value: &[u8]) -> NodeKind {
    let mut kind = NodeKind::Other;
    let mut rest = value;
    while let Some(text) = next_dt_string(&mut rest) {
        if text.contains("synaptics-s3910") || text == "synaptics,tcm-spi" {
            return NodeKind::TouchHigh;
        }
        if text.contains("synaptics,tcm-spi-hbp") || text.starts_with("synaptics,tcm") {
            if kind == NodeKind::Other {
                kind = NodeKind::TouchLow;
            }
        }
        if text.contains("geni-spi") || text.contains("geni-se-qup") {
            if kind == NodeKind::Other || kind == NodeKind::TouchLow {
                kind = NodeKind::Spi;
            }
        } else if text.starts_with("qcom,")
            && (text.contains("gcc") || text.contains("cape-gcc"))
            && !text.contains("disp")
            && !text.contains("cam")
            && !text.contains("gpu")
            && !text.contains("video")
            && !text.contains("lpass")
            && !text.contains("debug")
        {
            if kind == NodeKind::Other || kind == NodeKind::TouchLow {
                kind = NodeKind::Gcc;
            }
        } else if kind == NodeKind::Other || kind == NodeKind::TouchLow {
            if (text.contains("tlmm") || text.contains("pinctrl")) && text.starts_with("qcom,") {
                kind = NodeKind::Tlmm;
            }
        }
    }
    kind
}

fn scan_paths(tree: &Fdt) -> Paths {
    let mut paths = Paths::default();
    let mut kinds = [NodeKind::Other; MAX_DEPTH];
    let mut disabled = [false; MAX_DEPTH];
    let mut depth = 0usize;
    let mut touch_priority = 0u8;
    let _ = tree.walk_events(&mut |event| match event {
        NodeEvent::Begin { .. } => {
            if depth < MAX_DEPTH {
                kinds[depth] = NodeKind::Other;
                disabled[depth] = false;
            }
            depth = (depth + 1).min(MAX_DEPTH);
        }
        NodeEvent::Property { name, value, .. } => {
            if depth == 0 {
                return;
            }
            let index = depth - 1;
            if name == "compatible" && index < MAX_DEPTH {
                let kind = classify(value);
                if kinds[index] == NodeKind::Other || kind == NodeKind::TouchHigh || kind == NodeKind::Spi || kind == NodeKind::Gcc || kind == NodeKind::Tlmm {
                    kinds[index] = kind;
                }
            } else if name == "status" && index < MAX_DEPTH {
                let mut rest = value;
                if let Some(text) = next_dt_string(&mut rest) {
                    if text == "disabled" {
                        disabled[index] = true;
                    }
                }
            }
        }
        NodeEvent::End { path } => {
            if depth > 0 {
                depth -= 1;
            }
            let index = depth;
            let kind = kinds.get(index).copied().unwrap_or(NodeKind::Other);
            let off = disabled.get(index).copied().unwrap_or(false);
            if off {
                return;
            }
            match kind {
                NodeKind::TouchHigh => {
                    if touch_priority < 2 {
                        touch_priority = 2;
                        let _ = paths.touch.set(path);
                    }
                }
                NodeKind::TouchLow => {
                    if touch_priority < 1 {
                        touch_priority = 1;
                        let _ = paths.touch.set(path);
                    }
                }
                NodeKind::Spi => {
                    if paths.spi.is_empty() {
                        let _ = paths.spi.set(path);
                    }
                }
                NodeKind::Gcc => {
                    if paths.gcc.is_empty() {
                        let _ = paths.gcc.set(path);
                    }
                }
                NodeKind::Tlmm => {
                    if paths.tlmm.is_empty() {
                        let _ = paths.tlmm.set(path);
                    }
                }
                NodeKind::Other => {}
            }
        }
    });
    paths
}

#[derive(Clone, Copy, Default)]
struct Parsed {
    touch: bool,
    se: Option<u64>,
    gcc: Option<u64>,
    tlmm: Option<u64>,
    reset: Option<u32>,
    irq: Option<u32>,
    enable: Option<u32>,
    panel_w: Option<u32>,
    panel_h: Option<u32>,
}

fn read_be32(value: &[u8], offset: usize) -> Option<u32> {
    let bytes = value.get(offset..offset + 4)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn first_address(value: &[u8]) -> Option<u64> {
    if value.len() >= 16 {
        let address = ((read_be32(value, 0)? as u64) << 32) | read_be32(value, 4)? as u64;
        if address != 0 {
            return Some(address);
        }
    }
    let address = read_be32(value, 0)? as u64;
    (address != 0).then_some(address)
}

fn gpio_pin(value: &[u8]) -> Option<u32> {
    // GPIO specifier: <&tlmm pin flags>; the pin is the second 32-bit cell.
    if value.len() < 8 {
        return None;
    }
    read_be32(value, 4)
}

fn parent_path(path: &PathBuf) -> PathBuf {
    let text = path.as_str();
    let mut parent = PathBuf::default();
    if let Some(index) = text.rfind('/') {
        let _ = parent.set(&text[..index]);
    }
    parent
}

fn read_properties(tree: &Fdt, paths: &Paths) -> Parsed {
    let mut parsed = Parsed::default();
    let touch = paths.touch.as_str();
    let spi = paths.spi.as_str();
    let gcc = paths.gcc.as_str();
    let tlmm = paths.tlmm.as_str();
    let _ = tree.walk_events(&mut |event| {
        let NodeEvent::Property { path, name, value } = event else {
            return;
        };
        if path == touch {
            parsed.touch = true;
            if name.contains("gpio") && !name.ends_with("-names") {
                if let Some(pin) = gpio_pin(value) {
                    if name.contains("reset") {
                        parsed.reset = Some(pin);
                    } else if name.contains("irq") || name.contains("interrupt") {
                        parsed.irq = Some(pin);
                    } else if name.contains("enable") || name.contains("power")
                        || name.contains("vdd")
                    {
                        parsed.enable = Some(pin);
                    }
                }
            } else if name == "touchpanel,display-coords" && value.len() >= 8 {
                parsed.panel_w = read_be32(value, 0);
                parsed.panel_h = read_be32(value, 4);
            } else if name == "spi-max-frequency" {
                // Limit is already encoded in the SPI clock setup (9.6 MHz);
                // the property is only advisory here.
            }
        } else if path == spi && name == "reg" {
            parsed.se = first_address(value);
        } else if path == gcc && name == "reg" {
            parsed.gcc = first_address(value);
        } else if path == tlmm && name == "reg" {
            parsed.tlmm = first_address(value);
        }
    });
    parsed
}

fn resolve(paths: &Paths, parsed: &Parsed) -> Bind {
    let se = parsed.se.unwrap_or_else(|| {
        console::write_str("SYNA: no geni-spi reg, using SM8475 SE4 fallback\r\n");
        FALLBACK_SE_BASE
    });
    let gcc = parsed.gcc.unwrap_or_else(|| {
        console::write_str("SYNA: no GCC reg, using SM8475 GCC fallback\r\n");
        FALLBACK_GCC_BASE
    });
    let tlmm = parsed.tlmm.unwrap_or_else(|| {
        console::write_str("SYNA: no TLMM reg, using SM8475 TLMM fallback\r\n");
        FALLBACK_TLMM_BASE
    });
    let reset = parsed.reset.or_else(|| {
        console::write_str("SYNA: no reset-gpio, using 20\r\n");
        Some(FALLBACK_RESET)
    });
    let irq = parsed.irq.unwrap_or_else(|| {
        console::write_str("SYNA: no irq-gpio, using 21\r\n");
        FALLBACK_IRQ
    });
    let enable = parsed.enable.or_else(|| {
        console::write_str("SYNA: no enable1v8_gpio, using 97\r\n");
        Some(FALLBACK_ENABLE)
    });
    let fallback_panel = crate::display::panel()
        .map(|p| (p.width as u32, p.height as u32))
        .unwrap_or((FALLBACK_PANEL_W, FALLBACK_PANEL_H));
    let panel_w = parsed.panel_w.unwrap_or(fallback_panel.0).max(1);
    let panel_h = parsed.panel_h.unwrap_or(fallback_panel.1).max(1);

    console::write_str("SYNA: node ");
    console::write_str(paths.touch.as_str());
    console::write_str("\r\nSYNA: se=0x");
    console::write_hex_u64(se);
    console::write_str(" gcc=0x");
    console::write_hex_u64(gcc);
    console::write_str(" tlmm=0x");
    console::write_hex_u64(tlmm);
    console::write_str(" reset=");
    console::write_dec_u64(reset.unwrap_or(u32::MAX) as u64);
    console::write_str(" irq=");
    console::write_dec_u64(irq as u64);
    console::write_str(" enable=");
    console::write_dec_u64(enable.unwrap_or(u32::MAX) as u64);
    console::write_str(" panel=");
    console::write_dec_u64(panel_w as u64);
    console::write_str("x");
    console::write_dec_u64(panel_h as u64);
    console::write_str("\r\n");

    Bind {
        se,
        gcc,
        tlmm,
        reset,
        irq,
        enable,
        panel_w,
        panel_h,
    }
}

impl Bind {
    fn probe() -> Option<Self> {
        let params = crate::boot::get()?;
        let dtb = crate::fog::dtb_slice(&params)?;
        let tree = Fdt::new(dtb)?;
        let mut paths = scan_paths(&tree);
        if paths.touch.is_empty() {
            return None;
        }
        // The touch node's parent is its GENI SE; do not guess among the
        // many SPI controllers a Qualcomm tree describes.
        paths.spi = parent_path(&paths.touch);
        let parsed = read_properties(&tree, &paths);
        if !parsed.touch {
            return None;
        }
        Some(resolve(&paths, &parsed))
    }
}

/// True when the live device tree describes a Synaptics TCM touch node.
pub fn present_from_dt() -> bool {
    Bind::probe().is_some()
}

/// True when the controller was bound from the live tree.
pub fn bound_from_dt() -> bool {
    BOUND.load(Ordering::Acquire)
}

pub fn is_ready() -> bool {
    READY.load(Ordering::Acquire)
}

// --- hardware bring-up -----------------------------------------------------

fn configure_pins(bind: &Bind) {
    // SPI clock/data and chip select on QUP4 (GPIO16..19), 6 mA, no pull.
    for pin in FALLBACK_SPI_PINS {
        gpio_config(pin, QUP4_FUNCTION, 0, 2, false);
    }
    // Interrupt input with pull-up; active low is handled by reading the line
    // only as a wake hint, the actual data path polls the message FIFO.
    gpio_config(bind.irq, 0, 3, 3, false);
    if let Some(enable) = bind.enable {
        gpio_config(enable, 0, 3, 3, true);
        gpio_set(enable, true); // 1.8 V LDO enable is active high
        delay_ms(2);
    }
    if let Some(reset) = bind.reset {
        gpio_config(reset, 0, 3, 3, true);
        gpio_set(reset, false);
        delay_ms(20);
        gpio_set(reset, true);
        delay_ms(80);
    }
}

fn read_id_info(id: &mut [u8; 24]) -> bool {
    let mut info = [0u8; 24];
    let Some(len) = tcm_command(CMD_IDENTIFY, &[], &mut info) else {
        return false;
    };
    if len < 2 {
        return false;
    }
    *id = info;
    true
}

fn get_app_info() -> Option<(u32, u32, u32)> {
    let mut info = [0u8; 64];
    for _ in 0..10 {
        let len = tcm_command(CMD_GET_APPLICATION_INFO, &[], &mut info)?;
        if len < 38 {
            return None;
        }
        let status = u16::from_le_bytes([info[2], info[3]]);
        if status == APP_STATUS_BOOTING || status == APP_STATUS_UPDATING {
            delay_ms(50);
            continue;
        }
        let max_x = u16::from_le_bytes([info[32], info[33]]) as u32;
        let max_y = u16::from_le_bytes([info[34], info[35]]) as u32;
        let max_objects = u16::from_le_bytes([info[36], info[37]]) as u32;
        return Some((max_x, max_y, max_objects));
    }
    None
}

fn read_touch_config() -> bool {
    let mut cfg = [0u8; MAX_CONFIG];
    let Some(len) = tcm_command(CMD_GET_TOUCH_REPORT_CONFIG, &[], &mut cfg) else {
        return false;
    };
    if len == 0 {
        return false;
    }
    unsafe {
        let n = len.min(MAX_CONFIG);
        ptr::copy_nonoverlapping(cfg.as_ptr(), ptr::addr_of_mut!(TOUCH_CONFIG) as *mut u8, n);
        *ptr::addr_of_mut!(TOUCH_CONFIG_LEN) = n;
    }
    true
}

pub fn init() -> bool {
    if READY.load(Ordering::Acquire) {
        return true;
    }
    console::write_str("SYNA: Synaptics S3910 init\r\n");
    let Some(bind_value) = Bind::probe() else {
        console::write_str("SYNA: no S3910 touch node in live DT\r\n");
        return false;
    };
    BOUND.store(true, Ordering::Release);
    unsafe {
        *ptr::addr_of_mut!(BIND) = Some(bind_value);
    }
    let bind = bind();

    if !lock_bus() {
        return false;
    }
    if !clocks_on() {
        unlock_bus();
        return false;
    }
    if !se_init() {
        unlock_bus();
        return false;
    }
    console::write_str("SYNA: SE4 ready, depth=");
    console::write_dec_u64(fifo_depth() as u64);
    console::write_str("\r\n");

    configure_pins(bind);
    delay_ms(50);

    let mut id = [0u8; 24];
    if !read_id_info(&mut id) {
        console::write_str("SYNA: identify timeout, trying software RESET\r\n");
        let _ = send_command_only(CMD_RESET);
        delay_ms(100);
        if !read_id_info(&mut id) {
            console::write_str("SYNA: no identify response, touch offline\r\n");
            unlock_bus();
            return false;
        }
    }
    let mode = id[1];
    let build_id = u32::from_le_bytes([id[18], id[19], id[20], id[21]]);
    console::write_str("SYNA: version=0x");
    console::write_hex_u64(id[0] as u64);
    console::write_str(" mode=0x");
    console::write_hex_u64(mode as u64);
    console::write_str(" part=");
    let part_end = id[2..18].iter().position(|&b| b == 0).unwrap_or(16);
    if let Ok(text) = core::str::from_utf8(&id[2..2 + part_end]) {
        console::write_str(text);
    }
    console::write_str(" build=0x");
    console::write_hex_u64(build_id as u64);
    console::write_str("\r\n");

    if mode != MODE_APPLICATION {
        console::write_str("SYNA: not in application mode, running app firmware\r\n");
        let _ = tcm_command(CMD_RUN_APPLICATION_FIRMWARE, &[], &mut []);
        delay_ms(100);
        if !read_id_info(&mut id) {
            console::write_str("SYNA: re-identify failed\r\n");
            unlock_bus();
            return false;
        }
        if id[1] != MODE_APPLICATION {
            console::write_str("SYNA: still not in application mode\r\n");
            unlock_bus();
            return false;
        }
    }

    if !read_touch_config() {
        console::write_str("SYNA: warning: GET_TOUCH_REPORT_CONFIG failed\r\n");
    } else {
        let cfg_len = unsafe { *ptr::addr_of!(TOUCH_CONFIG_LEN) };
        console::write_str("SYNA: report config bytes=");
        console::write_dec_u64(cfg_len as u64);
        let cfg = ptr::addr_of!(TOUCH_CONFIG).cast::<u8>();
        for index in 0..cfg_len.min(12) {
            console::write_str(" ");
            console::write_hex_u64(unsafe { *cfg.add(index) } as u64);
        }
        console::write_str("\r\n");
    }

    let mut max_x = bind.panel_w;
    let mut max_y = bind.panel_h;
    if let Some((x, y, objects)) = get_app_info() {
        if x >= 100 && y >= 100 {
            max_x = x;
            max_y = y;
        }
        console::write_str("SYNA: app info max=");
        console::write_dec_u64(x as u64);
        console::write_str("x");
        console::write_dec_u64(y as u64);
        console::write_str(" objects=");
        console::write_dec_u64(objects as u64);
        console::write_str("\r\n");
    } else {
        console::write_str("SYNA: app info unavailable, using DT panel size\r\n");
    }
    unsafe {
        *ptr::addr_of_mut!(MAX_X) = max_x;
        *ptr::addr_of_mut!(MAX_Y) = max_y;
    }
    let _ = tcm_command(CMD_GET_FEATURES, &[], &mut [0u8; 4]);

    let _ = crate::virtio_input::register_touch(
        "syna_s3910",
        max_x.saturating_sub(1) as i32,
        max_y.saturating_sub(1) as i32,
    );
    READY.store(true, Ordering::Release);
    unlock_bus();
    console::write_str("SYNA: touch ready (errors spi=");
    console::write_dec_u64(SPI_ERRORS.load(Ordering::Relaxed) as u64);
    console::write_str(" probe=");
    console::write_dec_u64(PROBE_ERRORS.load(Ordering::Relaxed) as u64);
    console::write_str(")\r\n");
    true
}

// --- touch report configuration bytecode parser ---------------------------

fn report_bits(report: &[u8], offset: usize, bits: usize) -> u32 {
    if bits == 0 || bits > 32 || offset + bits > report.len() * 8 {
        return 0;
    }
    let mut output = 0u32;
    let mut remaining = bits;
    let mut bit_offset = offset % 8;
    let mut byte_offset = offset / 8;
    while remaining > 0 {
        let mut byte = report[byte_offset] >> bit_offset;
        let available = 8 - bit_offset;
        let take = available.min(remaining);
        let mask = 0xFFu8 >> (8 - take);
        byte &= mask;
        output |= (byte as u32) << (bits - remaining);
        bit_offset = 0;
        byte_offset += 1;
        remaining -= take;
    }
    output
}

/// Parses the device's touch report bytecode and returns the first active
/// touch in panel coordinates.
fn touch_report(payload: &[u8]) -> Option<(u16, u16)> {
    let cfg_len = unsafe { *ptr::addr_of!(TOUCH_CONFIG_LEN) };
    if cfg_len == 0 {
        return None;
    }
    let cfg = unsafe { core::slice::from_raw_parts(ptr::addr_of!(TOUCH_CONFIG).cast::<u8>(), cfg_len) };
    let max_objects = MAX_OBJECTS;
    let mut status = [0u8; MAX_OBJECTS];
    let mut xs = [0u32; MAX_OBJECTS];
    let mut ys = [0u32; MAX_OBJECTS];

    let mut idx = 0usize;
    let mut offset = 0usize;
    let mut obj = 0usize;
    let mut next = 0usize;
    let mut objects = 0u32;
    let mut end_foreach = 0usize;
    let mut active_only = false;
    let mut active_objects = 0u32;
    let mut num_active_objects = false;
    let mut count = 0usize;
    while idx < cfg.len() && count < 4096 {
        count += 1;
        let code = cfg[idx];
        idx += 1;
        match code {
            0 => break, // TOUCH_END
            1 => {
                obj = 0;
                next = idx;
                active_only = true;
            }
            2 => {
                obj = 0;
                next = idx;
                active_only = false;
            }
            3 => {
                end_foreach = idx;
                if active_only {
                    if num_active_objects {
                        objects += 1;
                        if objects < active_objects {
                            idx = next;
                        }
                    } else if offset < payload.len() * 8 {
                        idx = next;
                    }
                } else {
                    obj += 1;
                    if obj < max_objects {
                        idx = next;
                    }
                }
            }
            4 => {
                offset = (offset + 7) / 8 * 8;
            }
            _ => {
                if idx >= cfg.len() {
                    break;
                }
                let bits = cfg[idx] as usize;
                idx += 1;
                let value = report_bits(payload, offset, bits);
                offset += bits;
                match code {
                    6 => obj = (value as usize).min(max_objects - 1),
                    7 => status[obj] = value as u8,
                    8 => xs[obj] = value,
                    9 => ys[obj] = value,
                    24 => {
                        active_objects = value;
                        num_active_objects = true;
                        if value == 0 && end_foreach != 0 {
                            idx = end_foreach;
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    let max_x = unsafe { *ptr::addr_of!(MAX_X) };
    let max_y = unsafe { *ptr::addr_of!(MAX_Y) };
    let mut first = None;
    let mut any = false;
    for index in 0..max_objects {
        if status[index] != 1 && status[index] != 2 {
            continue;
        }
        let x = xs[index].min(max_x.saturating_sub(1));
        let y = ys[index].min(max_y.saturating_sub(1));
        emit(EV_ABS, ABS_X, x as i32);
        emit(EV_ABS, ABS_Y, y as i32);
        any = true;
        if first.is_none() {
            first = Some((x as u16, y as u16));
        }
    }
    if any {
        if !DOWN.swap(true, Ordering::AcqRel) {
            emit(EV_KEY, BTN_TOUCH, 1);
        }
        emit(EV_SYN, 0, 0);
        first
    } else {
        if DOWN.swap(false, Ordering::AcqRel) {
            emit(EV_KEY, BTN_TOUCH, 0);
            emit(EV_SYN, 0, 0);
        }
        None
    }
}

fn emit(kind: u16, code: u16, value: i32) {
    crate::virtio_input::push_touch_event(kind, code, value);
}

// --- polling ---------------------------------------------------------------

pub fn poll() -> Option<(u16, u16)> {
    if !READY.load(Ordering::Acquire) {
        return None;
    }
    let now = counter();
    let period = counter_frequency() / 60;
    let previous = LAST_POLL.load(Ordering::Relaxed);
    if previous != 0 && now.saturating_sub(previous as u64) < period {
        return None;
    }
    LAST_POLL.store(now as usize, Ordering::Relaxed);
    if !lock_bus() {
        return None;
    }
    let mut result = None;
    let mut msg = [0u8; TCM_BUF];
    if let Some((code, len)) = tcm_read_message(&mut msg) {
        if code == REPORT_TOUCH {
            result = touch_report(&msg[..len]);
        } else if code == REPORT_IDENTIFY {
            // Controller reset/restart notification: no touch frame.
        }
    }
    unlock_bus();
    let _ = gpio_get(bind().irq); // keep the line configured and readable
    result
}
