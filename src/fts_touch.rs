//! Minimal FocalTech fts_ts touch driver over the QUPv3 SE0 GENI SPI.
//!
//! The Redmi 10C variant in this tree exposes a FocalTech controller on
//! spi@4a80000 (QUPv3 SE0), not the Novatek part some public ports assume.
//! Android's live device tree names the node novatek@0, but its binding
//! driver is fts_ts; the wire protocol below is the FocalTech one.
//!
//! Only what the on-screen keyboard needs is implemented: reset, a polled
//! full-duplex SPI transfer, chip-ID/firmware probes and the register-0x02
//! point report. No firmware upgrade, gestures, ESD work or interrupts.

use core::arch::asm;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};

use crate::console;
use crate::memory::phys_to_virt;

const SE_BASE: usize = 0x04A8_0000;
const GCC_BASE: usize = 0x0140_0000;
/// SM6225 TLMM. Taken from the live device tree on this unit, which exports
/// the node as `400000.pinctrl`; the older `0x0400_0000` guess names no
/// peripheral on this SoC and the first read there never completes (the CPU
/// stalls on the bus, so even the timer interrupt stops).
const TLMM_BASE: usize = 0x0040_0000;
/// AP watchdog block (`f017000.qcom,wdt`). The bootloader may leave it armed
/// with a short bite time; a kernel that never pokes it gets reset within
/// seconds — which is indistinguishable from a bus stall unless it is measured.
/// Read `WDT_EN` here, then clear it so a diagnostic boot outlives its own hang.
const WDT_BASE: usize = 0x0F01_7000;
/// Pet register: any write reloads the countdown. Only the parked diagnostic
/// wait uses it; the bring-up path does not touch the watchdog again.
#[allow(dead_code)]
const WDT_RST: usize = 0x4;
const WDT_EN: usize = 0x8;
const WDT_STATUS: usize = 0xC;
const WDT_BITE_TIME: usize = 0x10;

const GPIO_IRQ: usize = 80;
const GPIO_RESET: usize = 86;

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
const SE_HW_PARAM_0: usize = 0xe24;
const SE_DMA_GENERAL_CFG: usize = 0xe30;

const SE_SPI_CPHA: usize = 0x224;
const SE_SPI_LOOPBACK: usize = 0x22c;
const SE_SPI_CPOL: usize = 0x230;
const SE_SPI_DEMUX_OUTPUT_INV: usize = 0x24c;
const SE_SPI_DEMUX_SEL: usize = 0x250;
const SE_SPI_TRANS_CFG: usize = 0x25c;
const SE_SPI_WORD_LEN: usize = 0x268;
const SE_SPI_TX_TRANS_LEN: usize = 0x26c;
const SE_SPI_RX_TRANS_LEN: usize = 0x270;

const M_CMD_ACTIVE: u32 = 1 << 0;
const M_CMD_DONE: u32 = 1 << 0;
const M_CMD_FAILURE: u32 = 1 << 3;
const M_CMD_OVERRUN: u32 = 1 << 1;
const M_ILLEGAL_CMD: u32 = 1 << 2;
const SPI_TX_RX: u32 = 7;
const M_OPCODE_SHIFT: u32 = 27;
const TX_FIFO_WC: u32 = 0x0FFF_FFFF;
const RX_FIFO_WC: u32 = 0x01FF_FFFF;
const RX_LAST: u32 = 1 << 31;

const FTS_READ_CMD: u8 = 0x80 | 0x20;
const FTS_DUMMY: usize = 3;
const FTS_TOUCH_DATA_LEN: usize = 10 * 6 + 3;

const FTS_REG_CHIP_ID: u8 = 0xA3;
const FTS_REG_FW_VER: u8 = 0xA6;
const FTS_REG_TOUCH: u8 = 0x02;

static READY: AtomicBool = AtomicBool::new(false);
static DOWN: AtomicBool = AtomicBool::new(false);
static DOWN_X: AtomicU16 = AtomicU16::new(0);
static DOWN_Y: AtomicU16 = AtomicU16::new(0);
static DOWN_AT: AtomicU64 = AtomicU64::new(0);
static LAST_POLL: AtomicU64 = AtomicU64::new(0);

fn se_read(offset: usize) -> u32 {
    unsafe { ptr::read_volatile(phys_to_virt(SE_BASE + offset) as *const u32) }
}

fn se_write(offset: usize, value: u32) {
    unsafe { ptr::write_volatile(phys_to_virt(SE_BASE + offset) as *mut u32, value) }
}

fn gcc_read(offset: usize) -> u32 {
    unsafe { ptr::read_volatile(phys_to_virt(GCC_BASE + offset) as *const u32) }
}

fn gcc_write(offset: usize, value: u32) {
    unsafe { ptr::write_volatile(phys_to_virt(GCC_BASE + offset) as *mut u32, value) }
}

fn tlmm_write(offset: usize, value: u32) {
    unsafe { ptr::write_volatile(phys_to_virt(TLMM_BASE + offset) as *mut u32, value) }
}

fn tlmm_read(offset: usize) -> u32 {
    unsafe { ptr::read_volatile(phys_to_virt(TLMM_BASE + offset) as *const u32) }
}

fn wdt_read(offset: usize) -> u32 {
    unsafe { ptr::read_volatile(phys_to_virt(WDT_BASE + offset) as *const u32) }
}

fn wdt_write(offset: usize, value: u32) {
    unsafe { ptr::write_volatile(phys_to_virt(WDT_BASE + offset) as *mut u32, value) }
}

fn barrier() {
    unsafe { asm!("dsb sy", options(nomem, nostack)) };
}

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

fn delay_ms(milliseconds: u64) {
    let start = counter();
    let ticks = milliseconds.saturating_mul(counter_frequency()) / 1000;
    while counter().wrapping_sub(start) < ticks {
        core::hint::spin_loop();
    }
}

fn delay_us(microseconds: u64) {
    let start = counter();
    let ticks = microseconds.saturating_mul(counter_frequency()) / 1_000_000;
    while counter().wrapping_sub(start) < ticks {
        core::hint::spin_loop();
    }
}

/// Qualcomm TLMM: pull in bits 0:1, function in 2:5, drive in 6:8, OE bit 9.
#[allow(dead_code)]
fn gpio_config(pin: usize, function: u32, pull: u32, drive: u32, output: bool) {
    let value = (pull & 0x3) | ((function & 0xF) << 2) | ((drive & 0x7) << 6) | ((output as u32) << 9);
    tlmm_write(pin * 0x1000, value);
}

fn gpio_set(pin: usize, high: bool) {
    tlmm_write(pin * 0x1000 + 4, high as u32);
}

fn clocks_on() {
    // GCC QUPv3 SE0 branch vote and root clock. The bootloader has already
    // programmed the parent rate; only the enable/halt bits are touched.
    let vote = gcc_read(0x7900c);
    gcc_write(0x7900c, vote | 0x7c0);
    gcc_write(0x1f14c, 0);
    let rcg = gcc_read(0x1f148);
    gcc_write(0x1f148, rcg | 1);
    for _ in 0..100_000 {
        if gcc_read(0x1f148) & 1 != 0 {
            break;
        }
    }
    for _ in 0..100_000 {
        if gcc_read(0x1f144) & (1 << 31) == 0 {
            break;
        }
    }
    barrier();
}

fn reset_panel() {
    gpio_set(GPIO_RESET, false);
    delay_ms(20);
    gpio_set(GPIO_RESET, true);
    delay_ms(250);
}

fn se_init() {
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

    // 19.2 MHz parent / (2 << 4) -> 9.6 MHz SPI clock.
    se_write(GENI_SER_M_CLK_CFG, (2 << 4) | 1);
    se_write(SE_GENI_CLK_SEL, 0);

    se_write(SE_SPI_CPHA, 0);
    se_write(SE_SPI_CPOL, 0);
    se_write(SE_SPI_LOOPBACK, 0);
    se_write(SE_SPI_DEMUX_SEL, 0);
    se_write(SE_SPI_DEMUX_OUTPUT_INV, 0);
    se_write(SE_SPI_TRANS_CFG, 0);
    se_write(SE_SPI_WORD_LEN, 4);

    se_write(SE_GENI_BYTE_GRAN, 0);
    // 4 x 8-bit words per FIFO entry, MSB first.
    se_write(SE_GENI_TX_PACKING_CFG0, 0x0007_F8FE);
    se_write(SE_GENI_TX_PACKING_CFG1, 0x000F_FEFE);
    se_write(SE_GENI_RX_PACKING_CFG0, 0x0007_F8FE);
    se_write(SE_GENI_RX_PACKING_CFG1, 0x000F_FEFE);

    se_write(SE_GENI_RX_WATERMARK_REG, 1);
    se_write(SE_GENI_RX_RFR_WATERMARK_REG, 2);
    barrier();
}

fn fifo_depth() -> u32 {
    let param = se_read(SE_HW_PARAM_0);
    let depth = (param >> 16) & 0xFF;
    if depth == 0 { 16 } else { depth }
}

/// Full-duplex SPI transfer. Returns false on timeout, command failure or a
/// malformed RX length. FTS always sends and receives the same byte count.
fn transfer(tx: &[u8], rx: &mut [u8]) -> bool {
    let length = tx.len().min(rx.len());
    if length == 0 {
        return true;
    }
    let depth = fifo_depth().max(2);

    se_write(SE_GENI_M_IRQ_CLEAR, 0xFFFF_FFFF);
    se_write(SE_SPI_TX_TRANS_LEN, length as u32);
    se_write(SE_SPI_RX_TRANS_LEN, length as u32);
    let stale = se_read(SE_GENI_RX_FIFO_STATUS) & RX_FIFO_WC;
    for _ in 0..stale {
        let _ = se_read(SE_GENI_RX_FIFO);
    }

    se_write(SE_GENI_M_CMD0, (SPI_TX_RX << M_OPCODE_SHIFT) | 0);

    let mut tx_index = 0usize;
    let mut rx_index = 0usize;
    let deadline = counter().saturating_add(counter_frequency() / 20);

    while counter() < deadline {
        let mut tx_words = se_read(SE_GENI_TX_FIFO_STATUS) & TX_FIFO_WC;
        while tx_index < length && tx_words + 1 < depth {
            let mut word = 0u32;
            for byte in 0..4 {
                let index = tx_index + byte;
                if index < length {
                    word |= (tx[index] as u32) << (byte * 8);
                }
            }
            se_write(SE_GENI_TX_FIFO, word);
            tx_index = (tx_index + 4).min(length);
            tx_words += 1;
        }

        let status = se_read(SE_GENI_RX_FIFO_STATUS);
        let words = status & RX_FIFO_WC;
        for _ in 0..words {
            let word = se_read(SE_GENI_RX_FIFO);
            for byte in 0..4 {
                let index = rx_index + byte;
                if index < length {
                    rx[index] = ((word >> (byte * 8)) & 0xFF) as u8;
                }
            }
            rx_index = (rx_index + 4).min(length);
        }

        let irq = se_read(SE_GENI_M_IRQ_STATUS);
        if irq & (M_CMD_FAILURE | M_CMD_OVERRUN | M_ILLEGAL_CMD) != 0 {
            return false;
        }
        if irq & M_CMD_DONE != 0 || se_read(SE_GENI_STATUS) & M_CMD_ACTIVE == 0 {
            let status = se_read(SE_GENI_RX_FIFO_STATUS);
            let words = status & RX_FIFO_WC;
            for _ in 0..words {
                let word = se_read(SE_GENI_RX_FIFO);
                for byte in 0..4 {
                    let index = rx_index + byte;
                    if index < length {
                        rx[index] = ((word >> (byte * 8)) & 0xFF) as u8;
                    }
                }
                rx_index = (rx_index + 4).min(length);
            }
            let _ = status & RX_LAST;
            return rx_index >= length;
        }
        core::hint::spin_loop();
    }
    false
}

fn read_register(address: u8, data: &mut [u8]) -> bool {
    if data.is_empty() || data.len() > 64 {
        return false;
    }
    let length = 4 + FTS_DUMMY + data.len() + 2;
    let mut tx = [0u8; 80];
    let mut rx = [0u8; 80];
    tx[0] = address;
    tx[1] = FTS_READ_CMD;
    tx[2] = ((data.len() >> 8) & 0xFF) as u8;
    tx[3] = (data.len() & 0xFF) as u8;
    if !transfer(&tx[..length], &mut rx[..length]) {
        return false;
    }
    delay_us(200);
    if rx[3] & 0xA0 != 0 {
        return false;
    }
    data.copy_from_slice(&rx[4 + FTS_DUMMY..4 + FTS_DUMMY + data.len()]);
    true
}

fn write_register(address: u8, value: u8) -> bool {
    let mut tx = [0u8; 16];
    let mut rx = [0u8; 16];
    tx[0] = address;
    tx[1] = 0;
    tx[2] = 0;
    tx[3] = 1;
    tx[4 + FTS_DUMMY] = value;
    let length = 4 + FTS_DUMMY + 1;
    if !transfer(&tx[..length], &mut rx[..length]) {
        return false;
    }
    delay_us(200);
    rx[3] & 0xA0 == 0
}

/// Reads the chip-ID and firmware registers. `None` means the transport
/// answered nothing at all, which is the difference between "SPI works but the
/// part is asleep" and "no SPI at all".
fn probe() -> Option<(u8, u8)> {
    let mut chip = [0u8; 1];
    let mut firmware = [0u8; 1];
    if !read_register(FTS_REG_CHIP_ID, &mut chip) {
        return None;
    }
    let firmware_ok = read_register(FTS_REG_FW_VER, &mut firmware);
    Some((chip[0], if firmware_ok { firmware[0] } else { 0 }))
}

/// Prints one complete diagnostic line. Every line ends with `\r\n` on purpose:
/// the panel console cleans a row to the display only when the line ends, so a
/// hang in the middle of a line leaves the *previous* line as the last visible
/// one and hides which step actually ran. Each risky access is therefore
/// announced on a completed line before it happens.
fn line(text: &str) {
    console::write_str(text);
    console::write_str("\r\n");
}

fn hex_line(prefix: &str, value: u32) {
    console::write_str(prefix);
    console::write_str("0x");
    console::write_hex_u64(value as u64);
    console::write_str("\r\n");
}

/// Prints the probe result and answers whether the transport came up.
fn report(result: Option<(u8, u8)>) -> bool {
    match result {
        Some((chip, firmware)) => {
            console::write_str("TOUCH: chip=0x");
            console::write_hex_u64(chip as u64);
            console::write_str(" fw=0x");
            console::write_hex_u64(firmware as u64);
            console::write_str("\r\n");
            chip != 0 && chip != 0xFF
        }
        None => {
            line("TOUCH: chip=NO-RESPONSE");
            false
        }
    }
}

/// Publishes a step and holds it long enough for the panel to show it. Without
/// the pause the whole bring-up repaints the band within a millisecond, which is
/// why a photo of an earlier run could not name a single step.
fn step(number: usize) {
    crate::fb_log::set_step(number);
    delay_ms(150);
}

/// Waits without touching any new register. Retained because a diagnostic boot
/// needs a place to sit still while a photo is taken; the bring-up path no
/// longer uses it.
#[allow(dead_code)]
fn wait(seconds: u64) {
    let until = counter().saturating_add(counter_frequency().saturating_mul(seconds));
    while counter() < until {
        wdt_write(WDT_RST, 1);
        delay_ms(100);
    }
}

/// Initialises the panel and proves that the FTS transport answers.
///
/// Warm-boot rule: `fastboot boot` leaves Android's pinctrl and regulators in
/// place, so the SE0 pins are already muxed to `qup0` and the controller is
/// already powered. Writing a TLMM config register from here resets the SoC a
/// second or two later — the step band caught it at "writing pin0" — and a
/// first probe needs none of it, so this build only *reads* TLMM and reports
/// what Android left behind.
///
/// The step number is painted into the bottom band by `fb_log::set_step`, which
/// takes no lock and cleans its pixels immediately. If a step wedges the memory
/// bus, a photo still reads the last value it reached.
pub fn init() -> bool {
    let start = counter();
    step(1);
    console::write_str("TOUCH: begin B8\r\n");

    // Step 2: is the AP watchdog armed? A bootloader-armed watchdog with a short
    // bite time resets the SoC seconds after a hang, which until now looked
    // exactly like a stalled memory bus.
    step(2);
    line("TOUCH: reading watchdog");
    let wdt_en = wdt_read(WDT_EN);
    let wdt_bite = wdt_read(WDT_BITE_TIME);
    let wdt_status = wdt_read(WDT_STATUS);
    crate::fb_log::set_value(wdt_en as usize);
    hex_line("TOUCH: wdt en=", wdt_en);
    hex_line("TOUCH: wdt bite=", wdt_bite);
    hex_line("TOUCH: wdt status=", wdt_status);

    // Step 3: clear it, then never rely on it again.
    step(3);
    line("TOUCH: clearing watchdog");
    wdt_write(WDT_EN, 0);
    hex_line("TOUCH: wdt en after=", wdt_read(WDT_EN));

    // Step 4: what did Android leave on the SPI pins? Reads only. A pin already
    // at function 1 with drive 6 needs nothing from us; a pin at function 0
    // means the mux must be rewritten, which is where the reset came from.
    step(4);
    line("TOUCH: reading spi pin cfgs");
    for pin in 0..4 {
        let cfg = tlmm_read(pin * 0x1000);
        if pin == 0 {
            crate::fb_log::set_value(cfg as usize);
        }
        hex_line("TOUCH: pin cfg=", cfg);
    }

    // Step 5: the same for IRQ 80 and RESET 86.
    step(5);
    line("TOUCH: reading irq rst cfgs");
    let irq_cfg = tlmm_read(GPIO_IRQ * 0x1000);
    crate::fb_log::set_value(irq_cfg as usize);
    hex_line("TOUCH: irq cfg=", irq_cfg);
    hex_line("TOUCH: rst cfg=", tlmm_read(GPIO_RESET * 0x1000));

    // Step 6: SE0 branch and root clock. Android left them running, but a warm
    // boot from a suspended Android can hand them over gated.
    step(6);
    line("TOUCH: enabling qupv3 clocks");
    clocks_on();
    line("TOUCH: clocks ok");

    // Step 7: GENI SPI in FIFO mode.
    step(7);
    line("TOUCH: se init");
    delay_ms(5);
    se_init();
    line("TOUCH: se ok");

    // Step 8: does the controller answer with no pin work at all?
    step(8);
    line("TOUCH: probing chip id");
    let mut result = probe();
    if result.is_none() {
        // Step 9 is the only TLMM store in this driver, and the step band names
        // it so a reset here cannot be blamed on anything else. Android had the
        // pad as an output already, so the reset needs only the data register.
        step(9);
        line("TOUCH: pulsing reset pin 86");
        reset_panel();
        delay_ms(20);
        se_init();
        result = probe();
    }
    step(if result.is_some() { 10 } else { 11 });
    if let Some((chip, _)) = result {
        crate::fb_log::set_value(chip as usize);
    }

    if !report(result) {
        line("TOUCH: FocalTech not ready; keyboard has no touch");
        return false;
    }

    let _ = write_register(0x00, 0x00);
    delay_ms(20);
    READY.store(true, Ordering::Release);
    step(12);
    line("TOUCH: FocalTech ready");
    crate::fb_log::set_clock(counter().saturating_sub(start) / counter_frequency());
    true
}

/// Polls register 0x02 and reports a completed tap as (x, y).
pub fn poll() -> Option<(u16, u16)> {
    if !READY.load(Ordering::Acquire) {
        return None;
    }
    let now = counter();
    let period = counter_frequency() / 66;
    let previous = LAST_POLL.load(Ordering::Relaxed);
    if previous != 0 && now.saturating_sub(previous) < period {
        return None;
    }
    LAST_POLL.store(now, Ordering::Relaxed);

    let mut report = [0u8; FTS_TOUCH_DATA_LEN];
    if !read_register(FTS_REG_TOUCH, &mut report) {
        return None;
    }
    let points = report[1] & 0x0F;
    if points == 0 || points == 0x0F {
        if DOWN.swap(false, Ordering::AcqRel) {
            let x = DOWN_X.load(Ordering::Relaxed);
            let y = DOWN_Y.load(Ordering::Relaxed);
            let started = DOWN_AT.load(Ordering::Relaxed);
            let released = counter();
            let held = released.saturating_sub(started);
            if held <= counter_frequency() / 2 {
                return Some((x, y));
            }
        }
        return None;
    }

    let event = report[2] >> 6;
    let x = (((report[2] & 0x0F) as u16) << 11)
        | ((report[3] as u16) << 3)
        | (((report[6] & 0xE0) as u16) >> 5);
    let y = (((report[4] & 0x0F) as u16) << 11)
        | ((report[5] as u16) << 3)
        | (((report[6] & 0x1C) as u16) >> 2);

    if event == 0 || event == 2 {
        if !DOWN.swap(true, Ordering::AcqRel) {
            DOWN_X.store(x, Ordering::Relaxed);
            DOWN_Y.store(y, Ordering::Relaxed);
            DOWN_AT.store(now, Ordering::Relaxed);
        }
    } else if event == 1 {
        DOWN.store(false, Ordering::Release);
    }
    None
}
