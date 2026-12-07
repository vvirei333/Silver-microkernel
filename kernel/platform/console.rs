//! Platform-agnostic console: routes every UART call to the right driver.
//!
//! QEMU `virt` uses a PL011; the SM6225 Redmi uses a Qualcomm GENI SE UART.
//! The rest of the kernel only talks to `console::`, so the boot path never
//! has to know which physical device is behind it. The platform is detected
//! once (`platform::detect()`) and the GENI base comes either from the live
//! FDT (`fog::probe`).
//!
//! `Kind::Unknown` deliberately has no output path: writing to an unproven
//! MMIO address is a bus abort, so silence is the only safe behaviour.

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

use crate::fdt::UartKind;
use crate::platform::{self, Kind};

/// Best-effort writer serialization for the single UART FIFO.
///
/// Every CPU shares one transmitter; without this, two PEs interleave bytes
/// *inside* one `write_str` and the boot log becomes unreadable (visible as
/// soon as three APs print on QEMU `-smp 4`). This is deliberately not a hard
/// spinlock: `pl011::write_byte` re-enables IRQs while it waits for FIFO space,
/// so the owner can be preempted and the lock must never be held across a
/// context switch by contract. A bounded spin serializes the common short
/// write; on timeout the caller writes anyway, because interleaved diagnostics
/// beat a silent hang (this path is also used by the panic dumper).
static WRITER_BUSY: AtomicBool = AtomicBool::new(false);
const WRITER_SPIN_LIMIT: u32 = 100_000;

// Software input queue. The on-screen keyboard injects bytes here; the shell
// drains them through SYS_READ exactly as it would drain the UART. Keeping it
// in the console means no driver or syscall contract changes are needed.
const INPUT_CAPACITY: usize = 128;
static INPUT_BYTES: [AtomicU8; INPUT_CAPACITY] = [const { AtomicU8::new(0) }; INPUT_CAPACITY];
static INPUT_HEAD: AtomicUsize = AtomicUsize::new(0);
static INPUT_TAIL: AtomicUsize = AtomicUsize::new(0);

/// Injects one byte into the console input stream (used by the touch keyboard).
/// A full queue drops the newest byte rather than blocking the UI.
pub fn inject_byte(byte: u8) {
    let tail = INPUT_TAIL.load(Ordering::Relaxed);
    let next = (tail + 1) % INPUT_CAPACITY;
    if next == INPUT_HEAD.load(Ordering::Acquire) {
        return;
    }
    INPUT_BYTES[tail].store(byte, Ordering::Relaxed);
    INPUT_TAIL.store(next, Ordering::Release);
}

fn injected_byte() -> Option<u8> {
    let head = INPUT_HEAD.load(Ordering::Relaxed);
    if head == INPUT_TAIL.load(Ordering::Acquire) {
        return None;
    }
    let byte = INPUT_BYTES[head].load(Ordering::Relaxed);
    INPUT_HEAD.store((head + 1) % INPUT_CAPACITY, Ordering::Release);
    Some(byte)
}

struct WriterGuard {
    owned: bool,
}

impl WriterGuard {
    fn acquire() -> Self {
        let mut spins = 0u32;
        loop {
            if WRITER_BUSY
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return Self { owned: true };
            }
            spins += 1;
            if spins >= WRITER_SPIN_LIMIT {
                return Self { owned: false };
            }
            unsafe {
                core::arch::asm!("yield", options(nomem, nostack, preserves_flags));
            }
        }
    }
}

impl Drop for WriterGuard {
    fn drop(&mut self) {
        if self.owned {
            WRITER_BUSY.store(false, Ordering::Release);
        }
    }
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum Active {
    None,
    Pl011,
    Geni,
    Ns16550,
}

fn active() -> Active {
    use crate::devices::{choose_console, ConsoleTransport};

    // Host-emulated guest: the probe already selected the UART node from the
    // live tree and recorded its programming model. Use that exact node; the
    // generic driver-node scan can prefer an unrelated PL011 stub.
    #[cfg(feature = "crosvm")]
    {
        let info = crate::fog::info();
        if info.uart_pa != 0 {
            match info.uart_kind {
                UartKind::Pl011 => {
                    PL011_BASE.store(info.uart_pa, core::sync::atomic::Ordering::Release);
                    return Active::Pl011;
                }
                UartKind::Ns16550 => {
                    NS16550_BASE.store(info.uart_pa, core::sync::atomic::Ordering::Release);
                    return Active::Ns16550;
                }
                UartKind::Geni => return Active::Geni,
            }
        }
    }

    // A UART the live device tree describes wins over any per-machine default:
    // a new board becomes console-capable by being described, not by adding a
    // match arm here. The base is taken from the same node, so no driver
    // assumes an address.
    let described = crate::driver_resources::dtb_uart_node();
    let builtin = builtin_uart_kind();

    match choose_console(described.map(|node| node.0), builtin) {
        ConsoleTransport::Pl011 => {
            let base = match described {
                Some((_, range, _)) => range.base,
                None => builtin_pl011_base(),
            };
            PL011_BASE.store(base, core::sync::atomic::Ordering::Release);
            Active::Pl011
        }
        ConsoleTransport::Geni => Active::Geni,
        ConsoleTransport::Ns16550 => Active::Ns16550,
        ConsoleTransport::None => Active::None,
    }
}

/// The UART the platform's built-in map offers when no tree was passed.
fn builtin_uart_kind() -> Option<crate::devices::DriverKind> {
    use crate::devices::DriverKind;
    match platform::detect() {
        Kind::Qemu => Some(DriverKind::Pl011),
        Kind::Fog => match crate::fog::info().uart_kind {
            UartKind::Pl011 => Some(DriverKind::Pl011),
            UartKind::Geni => Some(DriverKind::GeniUart),
            UartKind::Ns16550 => Some(DriverKind::Ns16550),
        },
        // Fails closed: no tree and no built-in UART means silence, never an
        // address copied from another machine.
        Kind::Kirby => {
            if cfg!(feature = "crosvm") {
                // The host-emulated guest has no Qualcomm GENI block; crosvm's
                // default serial is an NS16550A at 0x3f8.
                Some(DriverKind::Ns16550)
            } else {
                Some(DriverKind::GeniUart)
            }
        }
        Kind::Bcm2712 | Kind::Unknown => None,
    }
}

/// Physical base for the built-in PL011 (no tree): the fog probe publishes it,
/// everything else uses the platform's UART range.
fn builtin_pl011_base() -> u64 {
    if platform::detect() == Kind::Fog {
        crate::fog::info().uart_pa
    } else {
        crate::driver_resources::uart_range().map_or(0, |range| range.base)
    }
}

/// Physical base of the PL011 the console drives. Set by `active()` from the
/// live tree (or the platform default) before `pl011::init_at` runs.
static PL011_BASE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static NS16550_BASE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

pub fn init() {
    match active() {
        Active::Pl011 => {
            // `active()` records the tree-bound base; without a tree the
            // machine's built-in UART map supplies it.
            let mut base = PL011_BASE.load(core::sync::atomic::Ordering::Acquire);
            if base == 0 {
                base = crate::driver_resources::uart_range().map_or(0, |range| range.base);
            }
            // A reference clock from the tree replaces the documented default;
            // the baud divisor is then correct for this machine's UART.
            match crate::driver_resources::uart_clock() {
                Some(hz) => crate::pl011::init_at_clock(base, hz),
                None => {
                    crate::pl011::init_at(base);
                }
            }
        }
        Active::Geni => {
            let base = match platform::detect() {
                Kind::Fog => crate::fog::info().uart_pa as usize,
                _ => 0x0089_C000,
            };
            crate::geni_uart::init_at(base);
        }
        Active::Ns16550 => {
            let mut base = NS16550_BASE.load(core::sync::atomic::Ordering::Acquire);
            if base == 0 {
                base = crate::driver_resources::uart_range().map_or(0, |range| range.base);
            }
            if base == 0 && cfg!(feature = "crosvm") {
                base = 0x3f8;
            }
            crate::ns16550::init_at(base);
        }
        Active::None => {}
    }
}

/// One console line assembled in a stack buffer.
///
/// Every `console::write_*` call takes the writer lock separately, so a line
/// built from several calls can be cut in half by another CPU (the task-exit
/// trace is the visible case: a user task printing on CPU1 lands inside it).
/// Building the line first and emitting it with one [`Line::emit`] call makes
/// the whole line atomic without widening the writer lock around kernel code.
pub struct Line {
    buffer: [u8; Line::CAPACITY],
    len: usize,
}

impl Line {
    pub const CAPACITY: usize = 128;

    pub const fn new() -> Self {
        Self {
            buffer: [0; Self::CAPACITY],
            len: 0,
        }
    }

    pub fn str(&mut self, text: &str) -> &mut Self {
        let room = Self::CAPACITY - self.len;
        let take = text.len().min(room);
        self.buffer[self.len..self.len + take].copy_from_slice(&text.as_bytes()[..take]);
        self.len += take;
        self
    }

    pub fn byte(&mut self, byte: u8) -> &mut Self {
        if self.len < Self::CAPACITY {
            self.buffer[self.len] = byte;
            self.len += 1;
        }
        self
    }

    /// Appends `value` in decimal. A value that does not fit is dropped rather
    /// than printed truncated: a wrong number is worse than a short line.
    pub fn dec(&mut self, value: u64) -> &mut Self {
        let mut digits = [0_u8; 20];
        let mut count = 0;
        let mut remaining = value;
        loop {
            digits[count] = b'0' + (remaining % 10) as u8;
            count += 1;
            remaining /= 10;
            if remaining == 0 {
                break;
            }
        }
        if Self::CAPACITY - self.len >= count {
            for index in 0..count {
                self.buffer[self.len + index] = digits[count - 1 - index];
            }
            self.len += count;
        }
        self
    }

    /// Appends `value` as 16 zero-padded hex digits.
    pub fn hex_u64(&mut self, value: u64) -> &mut Self {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        if Self::CAPACITY - self.len >= 16 {
            for index in 0..16 {
                self.buffer[self.len + index] = HEX[((value >> (60 - index * 4)) & 0xF) as usize];
            }
            self.len += 16;
        }
        self
    }

    pub fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        let room = Self::CAPACITY - self.len;
        let take = bytes.len().min(room);
        self.buffer[self.len..self.len + take].copy_from_slice(&bytes[..take]);
        self.len += take;
        self
    }

    pub fn data(&self) -> &[u8] {
        &self.buffer[..self.len]
    }

    /// Writes the assembled line in one call (one writer-lock acquisition).
    pub fn emit(&self) -> usize {
        if self.len == 0 {
            return 0;
        }
        write_bytes(self.data());
        self.len
    }
}

pub fn write_byte(byte: u8) {
    #[cfg(feature = "fog-quiet")]
    {
        let _ = byte;
        return;
    }
    crate::fb_log::write_byte(byte);
    crate::log::capture(&[byte]);
    let _writer = WriterGuard::acquire();
    match active() {
        Active::Geni => crate::geni_uart::write_byte(byte),
        Active::Pl011 => crate::pl011::write_byte(byte),
        Active::Ns16550 => crate::ns16550::write_byte(byte),
        Active::None => {}
    }
}

pub fn write_str(message: &str) {
    #[cfg(feature = "fog-quiet")]
    {
        /* A hardware UART at a few bytes/s turns a full boot log into a
         * multi-minute stall. The quiet image keeps only the direct NS16550
         * markers and the explicit fault lines. */
        let _ = message;
        return;
    }
    crate::fb_log::write_bytes(message.as_bytes());
    crate::log::capture(message.as_bytes());
    let _writer = WriterGuard::acquire();
    match active() {
        Active::Geni => crate::geni_uart::write_str(message),
        Active::Pl011 => crate::pl011::write_str(message),
        Active::Ns16550 => crate::ns16550::write_str(message),
        Active::None => {}
    }
}

pub fn write_bytes(bytes: &[u8]) {
    write_bytes_inner(bytes, true)
}

/// Console output that did not originate in the kernel. EL0 `print`/`write`
/// takes this path so `dmesg` stays a kernel log: replaying a captured screen
/// clear or banner would erase the dump the user just asked for.
pub fn write_bytes_unlogged(bytes: &[u8]) {
    write_bytes_inner(bytes, false)
}

fn write_bytes_inner(bytes: &[u8], log: bool) {
    #[cfg(feature = "fog-quiet")]
    {
        // Suppress kernel log traffic only; userspace `write` goes through
        // `write_bytes_unlogged` (log == false) and must stay visible.
        if log {
            let _ = bytes;
            return;
        }
    }
    crate::fb_log::write_bytes(bytes);
    if log {
        crate::log::capture(bytes);
    }
    let _writer = WriterGuard::acquire();
    match active() {
        Active::Geni => crate::geni_uart::write_bytes(bytes),
        Active::Pl011 => crate::pl011::write_bytes(bytes),
        Active::Ns16550 => crate::ns16550::write_bytes(bytes),
        Active::None => {}
    }
}

pub fn write_hex_u64(value: u64) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut digits = [0_u8; 16];
    for (index, digit) in digits.iter_mut().enumerate() {
        *digit = HEX[((value >> (60 - index * 4)) & 0xF) as usize];
    }
    write_bytes(&digits);
}

pub fn write_dec_u64(value: u64) {
    let mut digits = [0_u8; 20];
    let mut count = 0;
    let mut remaining = value;
    loop {
        digits[count] = b'0' + (remaining % 10) as u8;
        count += 1;
        remaining /= 10;
        if remaining == 0 {
            break;
        }
    }
    let mut text = [0_u8; 20];
    for index in 0..count {
        text[index] = digits[count - 1 - index];
    }
    write_bytes(&text[..count]);
}

pub fn read_byte() -> Option<u8> {
    if let Some(byte) = injected_byte() {
        return Some(byte);
    }
    match active() {
        Active::Geni => crate::geni_uart::read_byte(),
        Active::Pl011 => crate::pl011::read_byte(),
        Active::Ns16550 => None,
        Active::None => None,
    }
}

pub fn handle_irq() {
    match active() {
        Active::Geni => crate::geni_uart::handle_irq(),
        Active::Pl011 => crate::pl011::handle_irq(),
        Active::Ns16550 => {}
        Active::None => {}
    }
}

pub fn take_stop_request() -> bool {
    match active() {
        Active::Geni => crate::geni_uart::take_stop_request(),
        Active::Pl011 => crate::pl011::take_stop_request(),
        Active::Ns16550 => false,
        Active::None => false,
    }
}
