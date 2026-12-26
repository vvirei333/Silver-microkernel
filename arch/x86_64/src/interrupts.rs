//! Interrupt machinery: PS/2 keyboard (IRQ1 ring buffer), runtime
//! GDT/TSS + IDT, PIC remap, LAPIC timer calibration, MSR helpers and the
//! default exception reporter. Split out of `main.rs` (see
//! `docs/ARCH_MAP.md`); target home `arch/x86_64/interrupts/`.

use crate::serial::{inb, outb, write_hex, write_str, write_u64};

// ---------------------------------------------------------------------------
// PS/2 keyboard (8042): polled init here, bytes land in a ring buffer from
// IRQ1 and `getc` drains it before the serial port. Bounded waits
// everywhere: a machine without the controller must not hang the boot.
// ---------------------------------------------------------------------------

const KBD_RING_SIZE: usize = 128;
static mut KBD_RING: [u8; KBD_RING_SIZE] = [0; KBD_RING_SIZE];
static mut KBD_HEAD: usize = 0;
static mut KBD_TAIL: usize = 0;
static mut KBD_SHIFT: bool = false;
static mut KBD_EXTENDED: bool = false;

fn ps2_wait_read() -> bool {
    for _ in 0..100_000 {
        if unsafe { inb(0x64) } & 0x01 != 0 {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

fn ps2_wait_write() -> bool {
    for _ in 0..100_000 {
        if unsafe { inb(0x64) } & 0x02 == 0 {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

pub(crate) fn ps2_init() {
    unsafe {
        outb(0x64, 0xAD); // disable first port clock while configuring
        let _ = ps2_wait_write();
        // Flush any stale output bytes.
        while unsafe { inb(0x64) } & 0x01 != 0 {
            let _ = inb(0x60);
        }
        // Configuration byte: IRQ1 enable | translate set2 -> set1.
        outb(0x64, 0x20);
        if ps2_wait_read() {
            let config = inb(0x60);
            outb(0x64, 0x60);
            let _ = ps2_wait_write();
            outb(0x60, config | 0x41);
            let _ = ps2_wait_write();
        }
        outb(0x64, 0xAE); // re-enable first port
        let _ = ps2_wait_write();
        // Reset the keyboard; expect ACK (0xFA).
        outb(0x60, 0xFF);
        if ps2_wait_read() {
            let _ = inb(0x60);
        }
        if ps2_wait_read() {
            let _ = inb(0x60);
        }
    }
}

fn kbd_push(byte: u8) {
    unsafe {
        let head = core::ptr::read_volatile(core::ptr::addr_of!(KBD_HEAD));
        let next = (head + 1) % KBD_RING_SIZE;
        if next == core::ptr::read_volatile(core::ptr::addr_of!(KBD_TAIL)) {
            return; // full: drop, the shell will miss a keystroke at worst
        }
        core::ptr::write_volatile(
            (core::ptr::addr_of_mut!(KBD_RING) as *mut u8).add(head),
            byte,
        );
        core::ptr::write_volatile(core::ptr::addr_of_mut!(KBD_HEAD), next);
    }
}

pub(crate) fn kbd_pop() -> Option<u8> {
    unsafe {
        let tail = core::ptr::read_volatile(core::ptr::addr_of!(KBD_TAIL));
        if tail == core::ptr::read_volatile(core::ptr::addr_of!(KBD_HEAD)) {
            return None;
        }
        let byte = core::ptr::read_volatile((core::ptr::addr_of!(KBD_RING) as *const u8).add(tail));
        core::ptr::write_volatile(
            core::ptr::addr_of_mut!(KBD_TAIL),
            (tail + 1) % KBD_RING_SIZE,
        );
        Some(byte)
    }
}

const SCAN_LOWER: &[u8] = b"\0\x1b1234567890-=\x08\tqwertyuiop[]\r\0asdfghjkl;'`\0\\zxcvbnm,./";
const SCAN_SHIFT: &[u8] = b"\0\x1b!@#$%^&*()_+\x08\tQWERTYUIOP{}\r\0ASDFGHJKL:\"~\0|ZXCVBNM<>?";

#[no_mangle]
pub extern "C" fn keyboard_handler(_frame: *const ExceptionFrame) {
    unsafe { outb(0x20, 0x20) }; // EOI (keyboard is master-only IRQ1)
    if unsafe { inb(0x64) } & 0x01 == 0 {
        return;
    }
    let code = unsafe { inb(0x60) };
    let extended = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(KBD_EXTENDED)) };
    if code == 0xE0 {
        unsafe { core::ptr::write_volatile(core::ptr::addr_of_mut!(KBD_EXTENDED), true) };
        return;
    }
    if extended {
        unsafe { core::ptr::write_volatile(core::ptr::addr_of_mut!(KBD_EXTENDED), false) };
        return; // arrow keys etc: not text input, drop for now
    }
    if code == 0x2A || code == 0x36 {
        unsafe { core::ptr::write_volatile(core::ptr::addr_of_mut!(KBD_SHIFT), true) };
        return;
    }
    if code == 0xAA || code == 0xB6 {
        unsafe { core::ptr::write_volatile(core::ptr::addr_of_mut!(KBD_SHIFT), false) };
        return;
    }
    if code & 0x80 != 0 {
        return; // break code
    }
    let ch = if code == 0x39 {
        b' '
    } else if (code as usize) < SCAN_LOWER.len() {
        let shift = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(KBD_SHIFT)) };
        let byte = SCAN_LOWER[code as usize];
        if shift && byte != 0 {
            SCAN_SHIFT[code as usize]
        } else {
            byte
        }
    } else {
        0
    };
    if ch != 0 {
        kbd_push(ch);
    }
}

// ---------------------------------------------------------------------------
// User-mode transition infrastructure (stage 2): runtime GDT + TSS, IDT,
// syscall MSRs, the ring3 test entry and the kernel syscall dispatcher.
// The boot GDT gets us into long mode; this richer table is installed by
// `kmain` once Rust is running, exactly like a real kernel would reload
// its descriptors after early boot.
// ---------------------------------------------------------------------------

#[allow(dead_code)]
const KDATA_SEL: u64 = 0x08;
const KCODE_SEL: u64 = 0x10;
const UDATA_SEL: u64 = 0x18;
const UCODE_SEL: u64 = 0x20;
const TSS_SEL: u64 = 0x28;
pub(crate) const UDATA_R3: u64 = UDATA_SEL | 3;
pub(crate) const UCODE_R3: u64 = UCODE_SEL | 3;

#[no_mangle]
pub(crate) static mut USER_RSP: u64 = 0;

/// Current task's syscall personality (stage: single task). The mobile
/// kernel gets the same split from its `linux_abi` module; on x86 the
/// dispatch below maps the Linux number table when this is set.
pub(crate) static mut LINUX_PERSONALITY: bool = false;

extern "C" {
    fn syscall_entry();
    static syscall_stack_top: u8;
    fn isr_default();
    fn isr_page_fault();
    fn isr_general_protection();
    fn isr_timer();
    fn isr_keyboard();
    static boot_stack_top: u8;
}

// 104-byte TSS as raw bytes: `rsp0` lives at offset 4 (right after a u32
// reserved word), which `repr(C)` would pad to 8 — the CPU reads offset 4,
// so a padded struct hands it a garbage kernel stack. Offsets are written
// by hand below.
pub(crate) static mut TSS: [u8; 104] = [0; 104];

/// Kernel stack selected by the current task for the SYSCALL entry stub.
/// Kept as a raw symbol because the assembly trampoline reads it directly.
#[no_mangle]
pub(crate) static mut CURRENT_SYSCALL_STACK_TOP: u64 = 0;

pub(crate) static mut GDT: [u64; 7] = [0; 7];

#[repr(C, packed)]
struct TableDescriptor {
    limit: u16,
    base: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct IdtEntry {
    offset_low: u16,
    selector: u16,
    ist: u8,
    attributes: u8,
    offset_mid: u16,
    offset_high: u32,
    reserved: u32,
}

static mut IDT: [IdtEntry; 256] = [IdtEntry {
    offset_low: 0,
    selector: 0,
    ist: 0,
    attributes: 0,
    offset_mid: 0,
    offset_high: 0,
    reserved: 0,
}; 256];

pub(crate) fn wrmsr(msr: u32, value: u64) {
    unsafe {
        core::arch::asm!(
            "wrmsr",
            in("ecx") msr,
            in("eax") value as u32,
            in("edx") (value >> 32) as u32,
            // This block deliberately uses the stack for the far return.
            options(preserves_flags),
        );
    }
}

pub(crate) fn rdmsr(msr: u32) -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!(
            "rdmsr",
            in("ecx") msr,
            lateout("eax") lo,
            lateout("edx") hi,
            options(nostack, preserves_flags),
        );
    }
    ((hi as u64) << 32) | lo as u64
}

/// Remap the legacy 8259 PICs to vectors 32..47 (their reset vectors
/// 8..15 collide with CPU exceptions) and unmask IRQ0 (timer) + IRQ1
/// (PS/2 keyboard). IOAPIC/LAPIC replace this later; QEMU q35 still
/// exposes the pair and the PIT ticks without any setup.
fn pic_remap_timer_only() {
    unsafe {
        outb(0x20, 0x11); // ICW1: initialise, ICW4 follows
        outb(0xA0, 0x11);
        outb(0x21, 32); // ICW2: master vectors 32..39
        outb(0xA1, 40); // ICW2: slave vectors 40..47
        outb(0x21, 0x04); // ICW3: slave on IRQ2
        outb(0xA1, 0x02); // ICW3: cascade identity
        outb(0x21, 0x01); // ICW4: 8086 mode
        outb(0xA1, 0x01);
        outb(0x21, 0xFF); // mask everything...
        outb(0xA1, 0xFF);
        outb(0x21, 0xFC); // ...except IRQ0 (timer) and IRQ1 (keyboard)
    }
}

static mut TIMER_TICKS: u64 = 0;

/// Timer IRQ handler: count, EOI, report the first tick once. Runs on the
/// ring0 stack switched via TSS (from ring3) or the interrupted ring0 stack.
#[no_mangle]
pub extern "C" fn timer_handler(_frame: *const ExceptionFrame) {
    let tick = unsafe {
        let t = core::ptr::addr_of_mut!(TIMER_TICKS);
        *t += 1;
        *t
    };
    unsafe {
        // EOI only the source that fired: under KVM a stray PIC EOI after
        // a LAPIC tick made the following iretq to ring3 fault (#GP).
        if core::ptr::read(core::ptr::addr_of!(APIC_TIMER_READY)) {
            lapic_write(LAPIC_EOI, 0);
        } else {
            outb(0x20, 0x20);
        }
    };
    if tick == 1 {
        write_str("[timer] first tick (IRQ0 vector 32, EOI sent)\r\n");
    }
}

// ---------------------------------------------------------------------------
// Local APIC timer: calibrated against PIT channel 2, then IRQ0 on the PIC
// is masked off and the tick comes from the LAPIC (vector 32). Falls back
// to the PIC timer when anything is missing — the shell must boot either
// way. LAPIC MMIO at 0xFEE0_0000 is reachable through the identity map.
// ---------------------------------------------------------------------------

const LAPIC_BASE: usize = 0xFEE0_0000;
const LAPIC_EOI: usize = LAPIC_BASE + 0xB0;
const LAPIC_SPURIOUS: usize = LAPIC_BASE + 0xF0;
const LAPIC_LVT_TIMER: usize = LAPIC_BASE + 0x320;
const LAPIC_TIMER_DIVIDE: usize = LAPIC_BASE + 0x3E0;
const LAPIC_TIMER_INIT: usize = LAPIC_BASE + 0x380;
const LAPIC_TIMER_CUR: usize = LAPIC_BASE + 0x390;

static mut APIC_TIMER_READY: bool = false;

#[cfg(silver_limine)]
static mut IOAPIC: Option<(u64, u32, u32)> = None; // virtual base, GSI base, pin count

#[cfg(silver_limine)]
pub(crate) fn ioapic_register(base: u32, gsi_base: u32) -> bool {
    let Ok(va) = crate::map_pci_mmio_2m((base as u64) & !0x1f_ffff) else {
        return false;
    };
    let va = va + (base as u64 & 0x1f_ffff);
    let read = |reg: u32| unsafe {
        core::ptr::write_volatile(va as *mut u32, reg);
        core::ptr::read_volatile((va + 0x10) as *const u32)
    };
    let max_redir = ((read(1) >> 16) & 0xff) + 1;
    unsafe {
        IOAPIC = Some((va, gsi_base, max_redir));
    }
    true
}

/// Program one GSI and leave it masked unless the caller explicitly enables it.
#[cfg(silver_limine)]
pub(crate) fn ioapic_set_gsi(
    gsi: u32,
    vector: u8,
    destination: u8,
    active_low: bool,
    level: bool,
    masked: bool,
) -> bool {
    let Some((base, first, pins)) = (unsafe { IOAPIC }) else {
        return false;
    };
    let Some(pin) = gsi.checked_sub(first).filter(|pin| *pin < pins) else {
        return false;
    };
    let low_reg = 0x10 + pin * 2;
    let mut low = vector as u32 | ((masked as u32) << 16);
    if active_low {
        low |= 1 << 13;
    }
    if level {
        low |= 1 << 15;
    }
    unsafe {
        core::ptr::write_volatile(base as *mut u32, low_reg + 1);
        core::ptr::write_volatile((base + 0x10) as *mut u32, (destination as u32) << 24);
        core::ptr::write_volatile(base as *mut u32, low_reg);
        core::ptr::write_volatile((base + 0x10) as *mut u32, low);
    }
    true
}

unsafe fn lapic_write(offset_addr: usize, value: u32) {
    unsafe { core::ptr::write_volatile(offset_addr as *mut u32, value) };
}

unsafe fn lapic_read(offset_addr: usize) -> u32 {
    unsafe { core::ptr::read_volatile(offset_addr as *const u32) }
}

/// PIT channel 2 one-shot wait used only for calibration: programs the
/// counter for `count` PIT ticks (~0.838 us each) and polls the gate pin.
/// Returns false on timeout instead of hanging a controller-less machine.
fn pit2_wait(count: u16) -> bool {
    unsafe {
        outb(0x43, 0xB2); // channel 2, lobyte/hibyte, mode 0 (one-shot)
        outb(0x42, (count & 0xFF) as u8);
        outb(0x42, (count >> 8) as u8);
        for _ in 0..2_000_000 {
            if inb(0x61) & 0x20 != 0 {
                return true;
            }
            core::hint::spin_loop();
        }
    }
    false
}

fn apic_timer_init() {
    use core::arch::x86_64::__cpuid;
    if unsafe { core::ptr::read(core::ptr::addr_of!(APIC_TIMER_READY)) } {
        return;
    }
    if __cpuid(1).edx & (1 << 9) == 0 {
        write_str("[apic] no local APIC in CPUID, PIT timer kept\r\n");
        return;
    }
    unsafe {
        // Spurious vector 0xFF + enable; divide by 16; masked LVT while
        // calibrating so a stray expiry cannot vector into a half-set IDT.
        lapic_write(LAPIC_SPURIOUS, 0x1FF);
        lapic_write(LAPIC_TIMER_DIVIDE, 0x3);
        lapic_write(LAPIC_LVT_TIMER, 0x20 | (1 << 16));
        lapic_write(LAPIC_TIMER_INIT, 0xFFFF_FFFF);
    }
    // 65535 PIT ticks ~= 54925 us; LAPIC elapsed in that window scales to
    // a 10 ms initial count.
    if !pit2_wait(0xFFFF) {
        write_str("[apic] PIT2 calibration timeout, PIT timer kept\r\n");
        return;
    }
    let elapsed = 0xFFFF_FFFFu32 - unsafe { lapic_read(LAPIC_TIMER_CUR) };
    if elapsed == 0 {
        write_str("[apic] LAPIC timer did not count, PIT timer kept\r\n");
        return;
    }
    let per_10ms = (elapsed as u64 * 10_000 / 54_925) as u32;
    unsafe {
        lapic_write(LAPIC_TIMER_INIT, 0);
        lapic_write(LAPIC_LVT_TIMER, 0x20); // vector 32, periodic, unmasked
        lapic_write(LAPIC_TIMER_INIT, per_10ms);
        // PIC IRQ0 off: the LAPIC owns vector 32 now.
        let mask = inb(0x21);
        outb(0x21, mask | 0x01);
        core::ptr::write(core::ptr::addr_of_mut!(APIC_TIMER_READY), true);
    }
    write_str("[apic] timer calibrated initcount=");
    write_hex(per_10ms as u64);
    write_str(" (10ms tick)\r\n");
}

pub(crate) fn install_user_tables() {
    pic_remap_timer_only();
    let tss_addr = core::ptr::addr_of_mut!(TSS) as u64;
    let boot_top = core::ptr::addr_of!(boot_stack_top) as u64;
    let syscall_top = core::ptr::addr_of!(syscall_stack_top) as u64;
    unsafe {
        // rsp0 @4, IOPB offset @102 (=104: no I/O bitmap).
        core::ptr::write(core::ptr::addr_of_mut!(TSS) as *mut u8 as *mut u64, 0);
        core::ptr::write(
            (core::ptr::addr_of_mut!(TSS) as *mut u8).add(4) as *mut u64,
            boot_top,
        );
        core::ptr::write_volatile(
            core::ptr::addr_of_mut!(CURRENT_SYSCALL_STACK_TOP),
            syscall_top,
        );
        core::ptr::write(
            (core::ptr::addr_of_mut!(TSS) as *mut u8).add(102) as *mut u16,
            104u16,
        );
    }
    let tss_limit: u64 = 103;
    let tss_lo = tss_limit
        | ((tss_addr & 0xFFFF) << 16)
        | (((tss_addr >> 16) & 0xFF) << 32)
        | (0x89u64 << 40)
        | (((tss_addr >> 24) & 0xFF) << 56);
    // The upper descriptor qword stores base[63:32] in bits 31:0;
    // the remaining upper bits are reserved and must stay zero.
    let tss_hi = tss_addr >> 32;
    let gdt = [
        0u64,
        0x00CF_9200_0000_FFFF, // kernel data
        0x00AF_9A00_0000_FFFF, // kernel code
        0x00CF_F200_0000_FFFF, // user data
        0x00AF_FA00_0000_FFFF, // user code
        tss_lo,
        tss_hi,
    ];
    unsafe {
        core::ptr::write(core::ptr::addr_of_mut!(GDT), gdt);
        let desc = TableDescriptor {
            limit: (core::mem::size_of::<[u64; 7]>() - 1) as u16,
            base: core::ptr::addr_of!(GDT) as u64,
        };
        core::arch::asm!(
            "lgdt [{d}]",
            "ltr ax",
            // Limine may enter with selectors belonging to its loader GDT.
            // Reload every segment register and perform a far return so the
            // first hardware IRQ uses the kernel GDT installed above.
            "push 0x10",
            "lea rdx, [rip + 2f]",
            "push rdx",
            "retfq",
            "2:",
            "mov dx, 0x08",
            "mov ds, dx",
            "mov es, dx",
            "mov ss, dx",
            d = in(reg) &desc,
            in("ax") TSS_SEL as u16,
            out("rdx") _,
            options(nostack, preserves_flags),
        );
    }

    // IDT: vectors 0..32 to the default reporter for now (stage 2); real
    // per-vector handlers land with the timer/APIC stage.
    let handler = isr_default as *const () as usize as u64;
    unsafe {
        let idt = core::ptr::addr_of_mut!(IDT);
        for i in 0..32 {
            core::ptr::write(
                (*idt).as_mut_ptr().add(i),
                IdtEntry {
                    offset_low: handler as u16,
                    selector: KCODE_SEL as u16,
                    ist: 0,
                    attributes: 0x8E,
                    offset_mid: (handler >> 16) as u16,
                    offset_high: (handler >> 32) as u32,
                    reserved: 0,
                },
            );
        }
        let page_fault = isr_page_fault as *const () as usize as u64;
        core::ptr::write(
            (*idt).as_mut_ptr().add(14),
            IdtEntry {
                offset_low: page_fault as u16,
                selector: KCODE_SEL as u16,
                ist: 0,
                attributes: 0x8E,
                offset_mid: (page_fault >> 16) as u16,
                offset_high: (page_fault >> 32) as u32,
                reserved: 0,
            },
        );
        let general_protection = isr_general_protection as *const () as usize as u64;
        core::ptr::write(
            (*idt).as_mut_ptr().add(13),
            IdtEntry {
                offset_low: general_protection as u16,
                selector: KCODE_SEL as u16,
                ist: 0,
                attributes: 0x8E,
                offset_mid: (general_protection >> 16) as u16,
                offset_high: (general_protection >> 32) as u32,
                reserved: 0,
            },
        );
        // Vector 32 (timer after PIC remap) gets the returning stub.
        let timer = isr_timer as *const () as usize as u64;
        core::ptr::write(
            (*idt).as_mut_ptr().add(32),
            IdtEntry {
                offset_low: timer as u16,
                selector: KCODE_SEL as u16,
                ist: 0,
                attributes: 0x8E,
                offset_mid: (timer >> 16) as u16,
                offset_high: (timer >> 32) as u32,
                reserved: 0,
            },
        );
        let keyboard = isr_keyboard as *const () as usize as u64;
        core::ptr::write(
            (*idt).as_mut_ptr().add(33),
            IdtEntry {
                offset_low: keyboard as u16,
                selector: KCODE_SEL as u16,
                ist: 0,
                attributes: 0x8E,
                offset_mid: (keyboard >> 16) as u16,
                offset_high: (keyboard >> 32) as u32,
                reserved: 0,
            },
        );
        let desc = TableDescriptor {
            limit: (core::mem::size_of::<[IdtEntry; 256]>() - 1) as u16,
            base: idt as u64,
        };
        core::arch::asm!("lidt [{d}]", d = in(reg) &desc, options(nostack, preserves_flags));
    }

    // syscall/sysret machinery: STAR (syscall CS = kernel code, sysret
    // CS = +16 = user code, sysret SS = +8 = user data), LSTAR handler,
    // SFMASK clears IF on entry, EFER.SCE enables the instruction.
    wrmsr(0xC000_0081, (KCODE_SEL << 48) | (KCODE_SEL << 32));
    wrmsr(0xC000_0082, syscall_entry as *const () as usize as u64);
    wrmsr(0xC000_0084, 1 << 9);
    wrmsr(0xC000_0080, rdmsr(0xC000_0080) | 1);
    // Keep the first Limine bring-up on the already validated 8259/PIT path.
    // LAPIC calibration and routing can be enabled after the Limine interrupt
    // return path is stable on real hardware.
    #[cfg(not(silver_limine))]
    apic_timer_init();
}

/// Interrupt/exception frame built by `isr_default` (see the asm stub).
#[repr(C)]
pub struct ExceptionFrame {
    r11: u64,
    r10: u64,
    r9: u64,
    r8: u64,
    rdi: u64,
    rsi: u64,
    rdx: u64,
    rcx: u64,
    rax: u64,
    vector: u64,
    error: u64,
    rip: u64,
    cs: u64,
    rflags: u64,
    rsp: u64,
    ss: u64,
}

#[no_mangle]
pub extern "C" fn exception_report(frame: *const ExceptionFrame) -> ! {
    unsafe {
        let f = &*frame;
        write_str("\r\nEXCEPTION rax=");
        write_hex(f.rax);
        write_str(" vector=");
        write_hex(f.vector);
        write_str(" error=");
        write_hex(f.error);
        write_str(" fsbase=");
        write_hex(rdmsr(0xC000_0100));
        write_str(" r10=");
        write_hex(f.r10);
        write_str(" r9=");
        write_hex(f.r9);
        write_str(" r8=");
        write_hex(f.r8);
        write_str(" rdx=");
        write_hex(f.rdx);
        write_str(" rip=");
        write_hex(f.rip);
        write_str(" cs=");
        write_hex(f.cs);
        write_str(" rsp=");
        write_hex(f.rsp);
        write_str(" ss=");
        write_hex(f.ss);
        write_str("\r\nstage2: default handler halting (per-vector handlers pending)\r\n");
    }
    halt_forever();
}

/// Kernel side of the Silver syscall ABI on x86_64.
/// Numbers are the userspace table (`SYS_*` in WerewolfOS syscall.rs):
/// 1 = exit marker, 6 = print, 7 = whoami for this stage.

pub(crate) fn halt_forever() -> ! {
    loop {
        unsafe {
            core::arch::asm!("hlt", options(nomem, nostack));
        }
    }
}

/// Select the kernel stack used by both privilege-entry paths for the
/// currently running task. The caller must pass a mapped, aligned stack top.
pub(crate) fn set_kernel_stack_top(top: u64) -> bool {
    if top == 0 || top & 0xf != 0 {
        return false;
    }
    unsafe {
        core::ptr::write_volatile(
            (core::ptr::addr_of_mut!(TSS) as *mut u8).add(4) as *mut u64,
            top,
        );
        core::ptr::write_volatile(core::ptr::addr_of_mut!(CURRENT_SYSCALL_STACK_TOP), top);
    }
    true
}
