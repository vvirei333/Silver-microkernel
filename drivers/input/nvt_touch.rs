//! Novatek NT36525B TDDI touch driver on QUPv3 SE0 (GENI SPI), Redmi 10C.
//!
//! The live tree names the controller `novatek@0` on `spi@4a80000` and the
//! Android stack binds the Novatek protocol; the panel is the BOE
//! `c3q_43_03_0b_fhdp_video` TDDI. This driver speaks that protocol over the
//! GENI SPI master in FIFO mode, with no GPI DMA.
//!
//! Binding is from the live device tree, not from board constants:
//!   * `spi@4a80000` (`qcom,geni-spi`) gives the SE base,
//!   * the GCC node gives the clock controller base,
//!   * the pinctrl node gives the TLMM window (west tile is SM6115 data),
//!   * the touch node gives reset/IRQ GPIOs and the SPI chip select.
//! Fallbacks exist only for a tree that omits a node, and every fallback is
//! logged. The SPI pins themselves are already muxed to `qup0` by the
//! bootloader; this driver re-applies that mux at the correct TLMM base so a
//! cold boot is not at the mercy of what Android left behind.
//!
//! Only what the on-screen keyboard and an evdev client need: a polled event
//! buffer, the first contact, and press/move/release evdev records.

use core::arch::asm;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use crate::console;
use crate::fdt::{Fdt, NodeEvent};
use crate::memory::phys_to_virt;

// --- fallbacks, used only when the live tree omits the node -----------------

const FALLBACK_SE_BASE: u64 = 0x04A8_0000;
const FALLBACK_GCC_BASE: u64 = 0x0140_0000;
const FALLBACK_TLMM_WINDOW: u64 = 0x0040_0000;
const SM6115_TILE_OFFSETS: [u64; 3] = [0x0010_0000, 0x0050_0000, 0x0090_0000];
const TILE_WEST: usize = 0;
const TILE_SOUTH: usize = 1;
const TILE_EAST: usize = 2;
const FALLBACK_RESET: u32 = 86;
const FALLBACK_IRQ: u32 = 80;

// --- QUPv3 SE0 / GCC register offsets (device data, not board addresses) ----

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
const SE_HW_PARAM_0: usize = 0xe24;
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
const SPI_RX_ONLY: u32 = 2;
const SPI_TX_RX: u32 = 7;
const SPI_FRAGMENT: u32 = 1 << 2;
const M_OPCODE_SHIFT: u32 = 27;
const TX_FIFO_WC: u32 = 0x0FFF_FFFF;
const RX_FIFO_WC: u32 = 0x01FF_FFFF;
const RX_LAST: u32 = 1 << 31;

const GCC_SE0_VOTE: usize = 0x7900c;
const GCC_SE0_VOTE_BITS: u32 = 0x7c0;
const GCC_SE0_RCG: usize = 0x1f148;
const GCC_SE0_CBCR: usize = 0x1f144;

// --- Novatek protocol ------------------------------------------------------

const NVT_PAGE_CMD: u8 = 0xFF;
const NVT_FWINFO: u32 = 0x78;
const NVT_PAGES: [u32; 4] = [0x21c00, 0x11a00, 0x22d00, 0x11e00];
const NVT_EVENT_LEN: usize = 65;
const NVT_MAX_TOUCH: usize = 10;

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_ABS: u16 = 3;
const ABS_X: u16 = 0;
const ABS_Y: u16 = 1;
const BTN_TOUCH: u16 = 0x14a;

#[derive(Clone, Copy)]
struct Bind {
    se: u64,
    gcc: u64,
    tlmm: [u64; 3],
    tiled: bool,
    reset: Option<u32>,
    irq: u32,
    panel_w: u32,
    panel_h: u32,
}

static BOUND: AtomicBool = AtomicBool::new(false);
static mut BIND: Option<Bind> = None;
static READY: AtomicBool = AtomicBool::new(false);
static BUSY: AtomicBool = AtomicBool::new(false);
static DOWN: AtomicBool = AtomicBool::new(false);
static LAST_POLL: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
// Small probe summary survives the auto-reset in ramoops. Android's unrooted
// shell cannot read pstore directly, but this keeps the device-side evidence.
static PROBE_TIMEOUTS: AtomicUsize = AtomicUsize::new(0);
static PROBE_COMMAND_ERRORS: AtomicUsize = AtomicUsize::new(0);
static PROBE_SHORT_READS: AtomicUsize = AtomicUsize::new(0);
static LAST_PROBE_ADDRESS: AtomicU32 = AtomicU32::new(0);
static LAST_PROBE_IRQ: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy)]
enum SpiError {
    None,
    Command(u32),
    Timeout,
    ShortRead { expected: usize, actual: usize },
}

static mut LAST_SPI_ERROR: SpiError = SpiError::None;

fn set_spi_error(error: SpiError) {
    unsafe { *ptr::addr_of_mut!(LAST_SPI_ERROR) = error };
}

fn spi_error() -> SpiError {
    unsafe { *ptr::addr_of!(LAST_SPI_ERROR) }
}

fn bind() -> &'static Bind {
    unsafe {
        (*ptr::addr_of!(BIND))
            .as_ref()
            .expect("touch bind used before init")
    }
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

fn sm6115_tile(pin: u32) -> usize {
    match pin {
        8..=11 | 18..=64 | 87..=88 | 90..=91 => TILE_EAST,
        72..=79 | 98..=112 | 118..=120 => TILE_SOUTH,
        _ => TILE_WEST,
    }
}

fn pin_offset(pin: u32) -> usize {
    let bind = bind();
    let tile = if bind.tiled {
        bind.tlmm[sm6115_tile(pin)]
    } else {
        bind.tlmm[TILE_WEST]
    };
    (tile + pin as u64 * 0x1000) as usize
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

// --- clock / SE bring-up ---------------------------------------------------

fn clocks_on() -> bool {
    let vote = gcc_read(GCC_SE0_VOTE);
    gcc_write(GCC_SE0_VOTE, vote | GCC_SE0_VOTE_BITS);
    // Parent 0 is BI_TCXO (19.2 MHz); mode 0 bypasses the MND divider.
    gcc_write(GCC_SE0_RCG + 4, 0);
    gcc_write(GCC_SE0_RCG, gcc_read(GCC_SE0_RCG) | 1);
    // The RCG command bit self-clears once the clock is running (the same
    // handshake as the branch halt bit), so wait for it to go low.
    let mut rcg = false;
    for _ in 0..100_000 {
        if gcc_read(GCC_SE0_RCG) & 1 == 0 {
            rcg = true;
            break;
        }
    }
    let mut branch = false;
    for _ in 0..100_000 {
        if gcc_read(GCC_SE0_CBCR) & (1 << 31) == 0 {
            branch = true;
            break;
        }
    }
    barrier();
    console::write_str("NVT: gcc rcg=");
    console::write_dec_u64(rcg as u64);
    console::write_str(" branch=");
    console::write_dec_u64(branch as u64);
    console::write_str("\r\n");
    rcg && branch
}

fn fifo_depth() -> u32 {
    let rx = se_read(SE_HW_PARAM_1);
    let depth = (rx >> 16) & 0x3F;
    if depth < 4 || depth > 16 { 16 } else { depth }
}

fn se_init() -> bool {
    let fw = se_read(SE_FW);
    if (fw >> 8) & 0xFF != 1 {
        console::write_str("NVT: SE0 has no GENI SPI firmware, fw=0x");
        console::write_hex_u64(fw as u64);
        console::write_str("\r\n");
        return false;
    }
    let status = se_read(SE_GENI_STATUS);
    if status & 0x1001 != 0 {
        console::write_str("NVT: SE0 busy status=0x");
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

    // 19.2 MHz parent / (2 << 4) -> 9.6 MHz SPI clock.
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

/// One GENI primary-sequencer FIFO command. `opcode` is SPI_TX_ONLY/RX_ONLY/
/// TX_RX; `params` carries the SPI fragment flag. Lengths are in bytes.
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
            set_spi_error(SpiError::Command(irq));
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
                set_spi_error(SpiError::ShortRead { expected: rx.len(), actual: rx_index });
                return false;
            }
            set_spi_error(SpiError::None);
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
    set_spi_error(SpiError::Timeout);
    false
}

fn nvt_set_page(address: u32) -> bool {
    let tx = [NVT_PAGE_CMD, (address >> 15) as u8, (address >> 7) as u8];
    transfer(SPI_TX_ONLY, 0, &tx, &mut [])
}

fn nvt_read_duplex(address: u32, data: &mut [u8]) -> bool {
    let mut tx = [0u8; 96];
    let mut rx = [0u8; 96];
    if data.len() + 2 > tx.len() {
        return false;
    }
    tx[0] = (address & 0x7F) as u8;
    if !transfer(SPI_TX_RX, 0, &tx[..data.len() + 2], &mut rx[..data.len() + 2]) {
        return false;
    }
    data.copy_from_slice(&rx[2..2 + data.len()]);
    true
}

fn nvt_read_split(address: u32, data: &mut [u8]) -> bool {
    let mut rx = [0u8; 96];
    if data.len() + 2 > rx.len() {
        return false;
    }
    let tx = [(address & 0x7F) as u8];
    if !transfer(SPI_TX_ONLY, SPI_FRAGMENT, &tx, &mut []) {
        return false;
    }
    if !transfer(SPI_RX_ONLY, 0, &[], &mut rx[..data.len() + 2]) {
        return false;
    }
    data.copy_from_slice(&rx[2..2 + data.len()]);
    true
}

fn nvt_read(address: u32, data: &mut [u8]) -> bool {
    if !nvt_set_page(address) {
        return false;
    }
    nvt_read_duplex(address, data) || nvt_read_split(address, data)
}

fn log_probe_error(address: u32) {
    LAST_PROBE_ADDRESS.store(address, Ordering::Relaxed);
    console::write_str("NVT: SPI probe addr=0x");
    console::write_hex_u64(address as u64);
    match spi_error() {
        SpiError::None => console::write_str(" read failed (unknown)"),
        SpiError::Command(status) => {
            PROBE_COMMAND_ERRORS.fetch_add(1, Ordering::Relaxed);
            LAST_PROBE_IRQ.store(status, Ordering::Relaxed);
            console::write_str(" command irq=0x");
            console::write_hex_u64(status as u64);
        }
        SpiError::Timeout => {
            PROBE_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
            console::write_str(" timeout");
        }
        SpiError::ShortRead { expected, actual } => {
            PROBE_SHORT_READS.fetch_add(1, Ordering::Relaxed);
            console::write_str(" short rx=");
            console::write_dec_u64(actual as u64);
            console::write_str("/");
            console::write_dec_u64(expected as u64);
        }
    }
    console::write_str("\r\n");
}

fn log_probe_summary(ready: bool) {
    crate::ram_log::log("NVT PROBE SUMMARY BEGIN");
    crate::ram_log::log(if ready { "NVT RESULT READY" } else { "NVT RESULT OFFLINE" });
    crate::ram_log::log_raw("NVT timeouts=");
    crate::ram_log::log_hex(PROBE_TIMEOUTS.load(Ordering::Relaxed) as u64);
    crate::ram_log::log_raw(" commands=");
    crate::ram_log::log_hex(PROBE_COMMAND_ERRORS.load(Ordering::Relaxed) as u64);
    crate::ram_log::log_raw(" short=");
    crate::ram_log::log_hex(PROBE_SHORT_READS.load(Ordering::Relaxed) as u64);
    crate::ram_log::log_raw(" last=0x");
    crate::ram_log::log_hex(LAST_PROBE_ADDRESS.load(Ordering::Relaxed) as u64);
    crate::ram_log::log_raw(" irq=0x");
    crate::ram_log::log_hex(LAST_PROBE_IRQ.load(Ordering::Relaxed) as u64);
    crate::ram_log::log_raw("\n");
    crate::ram_log::log("NVT PROBE SUMMARY END");
}

fn be16(data: &[u8], offset: usize) -> u32 {
    ((data[offset] as u32) << 8) | data[offset + 1] as u32
}

/// Finds the event page from FWINFO (`fw_ver + ~fw_ver == 0xff`).
fn find_page() -> Option<(u32, u32, u32)> {
    for page in NVT_PAGES {
        let mut info = [0u8; 17];
        if !nvt_read(page | NVT_FWINFO, &mut info) {
            log_probe_error(page | NVT_FWINFO);
            continue;
        }
        console::write_str("NVT: fwinfo page=0x");
        console::write_hex_u64(page as u64);
        console::write_str(" fw=0x");
        console::write_hex_u64(((info[0] as u64) << 8) | info[1] as u64);
        console::write_str(" size=");
        console::write_hex_u64(((info[4] as u64) << 24) | ((info[5] as u64) << 16) | ((info[6] as u64) << 8) | info[7] as u64);
        console::write_str("\r\n");
        if (info[0] as u16) + (info[1] as u16) != 0xFF {
            continue;
        }
        let be_x = be16(&info, 4);
        let be_y = be16(&info, 6);
        let le_x = be16(&info, 5);
        let le_y = be16(&info, 7);
        let (x, y) = if (200..=4096).contains(&be_x) && be_y > be_x && be_y <= 6000 {
            (be_x, be_y)
        } else {
            (le_x, le_y)
        };
        if !(200..=4096).contains(&x) || y <= x || y > 6000 {
            continue;
        }
        return Some((page, x, y));
    }
    None
}

fn emit(kind: u16, code: u16, value: i32) {
    crate::virtio_input::push_touch_event(kind, code, value);
}

fn emit_sync() {
    emit(EV_SYN, 0, 0);
}

/// Reads the 65-byte event frame and pushes the first contact to evdev.
fn report(page: u32, scale_x: u32, scale_y: u32, panel_w: u32, panel_h: u32) -> Option<(u16, u16)> {
    let mut data = [0u8; NVT_EVENT_LEN];
    if !nvt_read(page, &mut data) {
        return None;
    }
    let mut first = None;
    let mut any = false;
    for index in 0..NVT_MAX_TOUCH {
        let base = 6 * index;
        let id = data[base] >> 3;
        let kind = data[base] & 7;
        if id == 0 || id as usize > NVT_MAX_TOUCH || (kind != 1 && kind != 2) {
            continue;
        }
        let mut x = ((data[base + 1] as u32) << 4) | ((data[base + 3] as u32) >> 4);
        let mut y = ((data[base + 2] as u32) << 4) | ((data[base + 3] as u32) & 0xF);
        if scale_x != 0 && scale_x != panel_w {
            x = (x as u64 * panel_w as u64 / scale_x as u64) as u32;
        }
        if scale_y != 0 && scale_y != panel_h {
            y = (y as u64 * panel_h as u64 / scale_y as u64) as u32;
        }
        x = x.min(panel_w.saturating_sub(1));
        y = y.min(panel_h.saturating_sub(1));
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
        emit_sync();
        first
    } else {
        if DOWN.swap(false, Ordering::AcqRel) {
            emit(EV_KEY, BTN_TOUCH, 0);
            emit_sync();
        }
        None
    }
}

// --- device-tree binding ---------------------------------------------------

const MAX_PATH: usize = 96;
const MAX_DEPTH: usize = 20;

#[derive(Clone, Copy)]
struct PathBuf {
    bytes: [u8; MAX_PATH],
    len: u8,
}

impl Default for PathBuf {
    fn default() -> Self {
        Self {
            bytes: [0; MAX_PATH],
            len: 0,
        }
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
    Touch,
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
        if text.contains("novatek") || text.contains("nt36525") || text.contains("NVT-ts") {
            return NodeKind::Touch;
        }
        if text.contains("geni-spi") || text.contains("geni-se-qup") {
            kind = NodeKind::Spi;
        } else if text.starts_with("qcom,")
            && text.contains("gcc")
            && !text.contains("disp")
            && !text.contains("cam")
            && !text.contains("gpu")
            && !text.contains("video")
            && !text.contains("lpass")
            && !text.contains("debug")
        {
            if kind == NodeKind::Other {
                kind = NodeKind::Gcc;
            }
        } else if kind == NodeKind::Other
            && (text.contains("tlmm") || (text.contains("pinctrl") && !text.contains("lpass")))
            && text.starts_with("qcom,")
        {
            kind = NodeKind::Tlmm;
        }
    }
    kind
}

fn scan_paths(tree: &Fdt) -> Paths {
    let mut paths = Paths::default();
    let mut kinds = [NodeKind::Other; MAX_DEPTH];
    let mut depth = 0usize;
    let _ = tree.walk_events(&mut |event| match event {
        NodeEvent::Begin { .. } => {
            if depth < MAX_DEPTH {
                kinds[depth] = NodeKind::Other;
            }
            depth = (depth + 1).min(MAX_DEPTH);
        }
        NodeEvent::Property { name, value, .. } => {
            if name == "compatible" && depth > 0 {
                let index = depth - 1;
                if index < MAX_DEPTH {
                    let kind = classify(value);
                    if kind != NodeKind::Other {
                        kinds[index] = kind;
                    }
                }
            }
        }
        NodeEvent::End { path } => {
            if depth > 0 {
                depth -= 1;
            }
            let slot = match kinds.get(depth).copied().unwrap_or(NodeKind::Other) {
                NodeKind::Touch => &mut paths.touch,
                NodeKind::Spi => &mut paths.spi,
                NodeKind::Gcc => &mut paths.gcc,
                NodeKind::Tlmm => &mut paths.tlmm,
                NodeKind::Other => return,
            };
            if slot.is_empty() {
                let _ = slot.set(path);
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
    tlmm_ranges: [(u64, u64); 4],
    tlmm_count: usize,
    reset: Option<u32>,
    irq: Option<u32>,
    sm6115: bool,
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
            match name {
                _ if name.contains("gpio") && !name.ends_with("-names") => {
                    if let Some(pin) = gpio_pin(value) {
                        if name.contains("reset") {
                            parsed.reset = Some(pin);
                        } else if name.contains("irq") || name.contains("interrupt") {
                            parsed.irq = Some(pin);
                        }
                    }
                }
                _ => {}
            }
        } else if path == spi && name == "reg" {
            parsed.se = first_address(value);
        } else if path == gcc && name == "reg" {
            parsed.gcc = first_address(value);
        } else if path == tlmm {
            match name {
                "compatible" => {
                    let mut rest = value;
                    while let Some(text) = next_dt_string(&mut rest) {
                        if text.contains("sm6115") || text.contains("khaje") {
                            parsed.sm6115 = true;
                        }
                    }
                }
                "reg" => {
                    let entry = if value.len() >= 16 && value.len() % 16 == 0 { 16 } else { 8 };
                    let mut offset = 0usize;
                    while offset + entry <= value.len() && parsed.tlmm_count < 4 {
                        let (start, size) = if entry == 16 {
                            (
                                ((read_be32(value, offset).unwrap_or(0) as u64) << 32)
                                    | read_be32(value, offset + 4).unwrap_or(0) as u64,
                                ((read_be32(value, offset + 8).unwrap_or(0) as u64) << 32)
                                    | read_be32(value, offset + 12).unwrap_or(0) as u64,
                            )
                        } else {
                            (
                                read_be32(value, offset).unwrap_or(0) as u64,
                                read_be32(value, offset + 4).unwrap_or(0) as u64,
                            )
                        };
                        if start != 0 && size != 0 {
                            parsed.tlmm_ranges[parsed.tlmm_count] = (start, size);
                            parsed.tlmm_count += 1;
                        }
                        offset += entry;
                    }
                }
                _ => {}
            }
        }
    });
    parsed
}

fn resolve(paths: &Paths, parsed: &Parsed) -> Bind {
    let se = parsed.se.unwrap_or_else(|| {
        console::write_str("NVT: no geni-spi reg, using built-in SE0 base\r\n");
        FALLBACK_SE_BASE
    });
    let gcc = parsed.gcc.unwrap_or_else(|| {
        console::write_str("NVT: no GCC reg, using built-in GCC base\r\n");
        FALLBACK_GCC_BASE
    });

    let mut tlmm = [0u64; 3];
    let mut tiled = false;
    if parsed.tlmm_count > 0 {
        let base = parsed.tlmm_ranges[0].0;
        if parsed.sm6115 || parsed.tlmm_count > 1 || parsed.tlmm_ranges[0].1 >= 0x00C0_0000 {
            tlmm = [
                base + SM6115_TILE_OFFSETS[0],
                base + SM6115_TILE_OFFSETS[1],
                base + SM6115_TILE_OFFSETS[2],
            ];
            tiled = true;
        } else {
            tlmm = [base; 3];
        }
    } else {
        console::write_str("NVT: no pinctrl reg, using built-in SM6115 map\r\n");
        tlmm = [
            FALLBACK_TLMM_WINDOW + SM6115_TILE_OFFSETS[0],
            FALLBACK_TLMM_WINDOW + SM6115_TILE_OFFSETS[1],
            FALLBACK_TLMM_WINDOW + SM6115_TILE_OFFSETS[2],
        ];
        tiled = true;
    }

    let (panel_w, panel_h) = crate::display::panel()
        .map(|panel| (panel.width as u32, panel.height as u32))
        .unwrap_or((720, 1650));
    let reset = parsed.reset.or_else(|| {
        console::write_str("NVT: touch node has no reset gpio, using measured 86\r\n");
        Some(FALLBACK_RESET)
    });
    let irq = parsed.irq.unwrap_or(FALLBACK_IRQ);

    console::write_str("NVT: node ");
    console::write_str(paths.touch.as_str());
    console::write_str("\r\n");
    console::write_str("NVT: se=0x");
    console::write_hex_u64(se);
    console::write_str(" gcc=0x");
    console::write_hex_u64(gcc);
    console::write_str(" west=0x");
    console::write_hex_u64(tlmm[TILE_WEST]);
    console::write_str(" tiled=");
    console::write_dec_u64(tiled as u64);
    console::write_str("\r\n");
    console::write_str("NVT: reset=");
    console::write_dec_u64(reset.unwrap_or(u32::MAX) as u64);
    console::write_str(" irq=");
    console::write_dec_u64(irq as u64);
    console::write_str(" panel=");
    console::write_dec_u64(panel_w as u64);
    console::write_str("x");
    console::write_dec_u64(panel_h as u64);
    console::write_str("\r\n");

    Bind {
        se,
        gcc,
        tlmm,
        tiled,
        reset,
        irq,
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
        // The touch node's parent is the SE that carries it; a board has many
        // geni-spi nodes, so the parent path is the authoritative one.
        paths.spi = parent_path(&paths.touch);
        let parsed = read_properties(&tree, &paths);
        if !parsed.touch {
            return None;
        }
        Some(resolve(&paths, &parsed))
    }

    fn fallback() -> Self {
        Self {
            se: FALLBACK_SE_BASE,
            gcc: FALLBACK_GCC_BASE,
            tlmm: [
                FALLBACK_TLMM_WINDOW + SM6115_TILE_OFFSETS[0],
                FALLBACK_TLMM_WINDOW + SM6115_TILE_OFFSETS[1],
                FALLBACK_TLMM_WINDOW + SM6115_TILE_OFFSETS[2],
            ],
            tiled: true,
            reset: Some(FALLBACK_RESET),
            irq: FALLBACK_IRQ,
            panel_w: 720,
            panel_h: 1650,
        }
    }
}

fn step(number: usize) {
    crate::fb_log::set_step(number);
    delay_ms(80);
}

/// True when the controller was bound from the live tree.
pub fn bound_from_dt() -> bool {
    BOUND.load(Ordering::Acquire)
}

// --- probe / polling -------------------------------------------------------

fn configure_pins(bind: &Bind) {
    // GPIO0..3 = SCK/MOSI/MISO/CS, function qup0, 6 mA, no pull.
    for pin in 0..4 {
        gpio_config(pin, 1, 0, 2, false);
    }
    gpio_config(bind.irq, 0, 3, 3, false); // input, pull-up, 8 mA
    if let Some(reset) = bind.reset {
        gpio_config(reset, 0, 3, 3, true); // output, pull-up, idle high
        gpio_set(reset, true);
    }
}

fn reset_controller(bind: &Bind) {
    if let Some(reset) = bind.reset {
        gpio_set(reset, false);
        delay_ms(20);
        gpio_set(reset, true);
        delay_ms(250);
    }
}

pub fn init() -> bool {
    if crate::display::panel().is_none() {
        console::write_str("NVT: no panel, touch skipped\r\n");
        return false;
    }
    step(1);
    console::write_str("NVT: Novatek NT36525B init\r\n");
    let probed = Bind::probe();
    let from_dt = probed.is_some();
    let resolved = probed.unwrap_or_else(|| {
        console::write_str("NVT: no usable DT touch node, using built-in fog map\r\n");
        Bind::fallback()
    });
    unsafe {
        *ptr::addr_of_mut!(BIND) = Some(resolved);
    }
    BOUND.store(from_dt, Ordering::Release);
    let bind = bind();

    if !lock_bus() {
        console::write_str("NVT: bus busy\r\n");
        return false;
    }

    step(2);
    if !clocks_on() {
        unlock_bus();
        return false;
    }
    step(3);
    if !se_init() {
        unlock_bus();
        return false;
    }
    console::write_str("NVT: SE0 ready, depth=");
    console::write_dec_u64(fifo_depth() as u64);
    console::write_str("\r\n");

    step(4);
    configure_pins(bind);
    reset_controller(bind);
    console::write_str("NVT: pins configured, controller reset\r\n");

    step(5);
    let Some((page, scale_x, scale_y)) = find_page() else {
        console::write_str("NVT: no FWINFO page, touch offline\r\n");
        log_probe_summary(false);
        unlock_bus();
        return false;
    };
    console::write_str("NVT: page=0x");
    console::write_hex_u64(page as u64);
    console::write_str(" scale=");
    console::write_dec_u64(scale_x as u64);
    console::write_str("x");
    console::write_dec_u64(scale_y as u64);
    console::write_str("\r\n");

    unsafe {
        *ptr::addr_of_mut!(TOUCH_STATE) = Some(TouchState {
            page,
            scale_x,
            scale_y,
        });
    }
    READY.store(true, Ordering::Release);
    unlock_bus();
    let _ = crate::virtio_input::register_touch(
        "nvt_ts",
        bind.panel_w.saturating_sub(1) as i32,
        bind.panel_h.saturating_sub(1) as i32,
    );
    console::write_str("NVT: touch ready\r\n");
    log_probe_summary(true);
    step(6);
    true
}

#[derive(Clone, Copy)]
struct TouchState {
    page: u32,
    scale_x: u32,
    scale_y: u32,
}

static mut TOUCH_STATE: Option<TouchState> = None;

fn state() -> Option<TouchState> {
    unsafe { *ptr::addr_of!(TOUCH_STATE) }
}

pub fn poll() -> Option<(u16, u16)> {
    if !READY.load(Ordering::Acquire) {
        return None;
    }
    let Some(state) = state() else {
        return None;
    };
    let now = counter();
    let period = counter_frequency() / 66;
    let previous = LAST_POLL.load(Ordering::Relaxed);
    if previous != 0 && now.saturating_sub(previous) < period {
        return None;
    }
    LAST_POLL.store(now, Ordering::Relaxed);

    if !lock_bus() {
        return None;
    }
    let point = report(
        state.page,
        state.scale_x,
        state.scale_y,
        bind().panel_w,
        bind().panel_h,
    );
    unlock_bus();
    point
}
