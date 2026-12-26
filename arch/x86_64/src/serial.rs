//! Port I/O primitives and the 16550A UART on COM1.
//!
//! Split out of `main.rs` (see `docs/ARCH_MAP.md`): this is the PC console
//! device. The shell's input mux (`getc`: PS/2 ring buffer first, then
//! this port) stays in `main.rs` for now.

// ---------------------------------------------------------------------------
// Port I/O and the 16550A on COM1.
// ---------------------------------------------------------------------------

pub(crate) unsafe fn outb(port: u16, value: u8) {
    unsafe {
        core::arch::asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack));
    }
}

pub(crate) unsafe fn inb(port: u16) -> u8 {
    let value: u8;
    unsafe {
        core::arch::asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack));
    }
    value
}

pub(crate) unsafe fn outl(port: u16, value: u32) {
    unsafe {
        core::arch::asm!("out dx, eax", in("dx") port, in("eax") value, options(nomem, nostack));
    }
}

pub(crate) unsafe fn inl(port: u16) -> u32 {
    let value: u32;
    unsafe {
        core::arch::asm!("in eax, dx", in("dx") port, out("eax") value, options(nomem, nostack));
    }
    value
}

pub(crate) const COM1: u16 = 0x3F8;
const COM_LSR: u16 = COM1 + 5;
const COM_THR_EMPTY: u8 = 0x20;
const COM_DATA_READY: u8 = 0x01;

pub(crate) fn serial_init() {
    unsafe {
        // 38400 baud, 8n1, FIFOs on. QEMU is indifferent to the divisor;
        // real hardware is not, so program it properly.
        outb(COM1 + 1, 0x00); // IER off while configuring
        outb(COM1 + 3, 0x80); // DLAB
        outb(COM1 + 0, 3); // divisor lo: 1.8432 MHz / (16*3) = 38400
        outb(COM1 + 1, 0);
        outb(COM1 + 3, 0x03); // 8n1, DLAB off
        outb(COM1 + 2, 0xC7); // FIFO enable, clear RX/TX, 14-byte threshold
        outb(COM1 + 4, 0x0B); // DTR | RTS | OUT2
    }
}

pub(crate) fn putc(byte: u8) {
    unsafe {
        while inb(COM_LSR) & COM_THR_EMPTY == 0 {
            core::hint::spin_loop();
        }
        outb(COM1, byte);
    }
}

pub(crate) fn write_str(text: &str) {
    for &byte in text.as_bytes() {
        putc(if byte == b'\n' { b'\n' } else { byte });
    }
}

pub(crate) fn write_u64(mut value: u64) {
    if value == 0 {
        putc(b'0');
        return;
    }
    let mut buf = [0_u8; 20];
    let mut len = 0;
    while value > 0 {
        buf[len] = b'0' + (value % 10) as u8;
        len += 1;
        value /= 10;
    }
    while len > 0 {
        len -= 1;
        putc(buf[len]);
    }
}

pub(crate) fn write_hex(mut value: u64) {
    putc(b'0');
    putc(b'x');
    if value == 0 {
        putc(b'0');
        return;
    }
    let mut buf = [0_u8; 16];
    let mut len = 0;
    while value > 0 {
        let digit = (value & 0xF) as u8;
        buf[len] = if digit < 10 {
            b'0' + digit
        } else {
            b'a' + digit - 10
        };
        len += 1;
        value >>= 4;
    }
    while len > 0 {
        len -= 1;
        putc(buf[len]);
    }
}

/// One non-blocking serial receive poll (the keyboard leg lives in main).
pub(crate) fn poll_serial() -> Option<u8> {
    if unsafe { inb(COM_LSR) } & COM_DATA_READY != 0 {
        Some(unsafe { inb(COM1) })
    } else {
        None
    }
}
