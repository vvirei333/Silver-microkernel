//! Early x86_64 PC boot path for the Silver microkernel.
//!
//! Stage 1 of the x86_64 port. QEMU (`-kernel`, Multiboot 1) hands us a
//! 32-bit protected-mode CPU at 1 MiB; the assembly stub below builds an
//! identity map (first 1 GiB as 2 MiB pages), switches to long mode and
//! calls [`kmain`]. From there everything is Rust:
//!
//! * the 16550 UART on COM1 is the console (the PC analogue of the PL011
//!   the AArch64 kernel drives; Howler's x86_64 successor will map this
//!   same port range from EL0-style userspace once the mach layer lands),
//! * CPUID names the processor, the architecture/form-factor module
//!   (`kernel/platform/arch.rs`, shared with the AArch64 tree) says this
//!   image is `x86_64`/`pc` — never mobile, never FDT,
//! * a small line shell proves the machine is alive and taking commands.
//!
//! This is deliberately **not** the full microkernel yet: paging here is a
//! flat identity map, there is no IDT/APIC/scheduler, and the shell runs in
//! ring 0. Those stages replace this file's `kmain` tail one by one; the
//! boot stub, linker placement and serial console stay.
#![no_std]
#![no_main]

extern crate alloc;

/// Stage-1 placeholder allocator: this early image has no heap yet, so any
/// allocation fails closed (null) instead of linking a real allocator.
struct NullAlloc;
unsafe impl core::alloc::GlobalAlloc for NullAlloc {
    unsafe fn alloc(&self, _layout: core::alloc::Layout) -> *mut u8 {
        core::ptr::null_mut()
    }
    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: core::alloc::Layout) {}
}

#[global_allocator]
static GLOBAL: NullAlloc = NullAlloc;

/// Shared architecture/form-factor detection (same file the AArch64 lib
/// compiles). Only its `const` surface is used here, so no allocator is
/// needed in this freestanding image.
#[path = "../../../kernel/platform/arch.rs"]
#[allow(dead_code)]
mod arch;

// ---------------------------------------------------------------------------
// Boot stub: Multiboot 1 header, 32-bit setup, long mode, then `kmain`.
// ---------------------------------------------------------------------------

core::arch::global_asm!(
    r#"
    .code32
    .section .text.boot, "ax"
    .align 4
    .global _multiboot_header
_multiboot_header:
    .long 0x1BADB002          // Multiboot 1 magic
    .long 0                   // flags: ELF addresses are authoritative
    .long -0x1BADB002         // checksum: magic + flags + checksum == 0
    .long 0, 0, 0, 0, 0       // header_addr, load_addr, load_end, bss_end, entry (0 = ELF entry)

    .global _start
_start:
    cli
    movl %ebx, %ebp           // Multiboot info pointer -> rdi in long mode
    movl $boot_stack_top, %esp

    // Zero the page tables (PML4 page + PDPT page live at PAGE_TABLES).
    movl $PAGE_TABLES, %edi
    movl $3072, %ecx          // 3 pages * 4096 / 4
    xorl %eax, %eax
    rep stosl

    // PML4[0] -> PDPT; PDPT[i] -> 2 MiB page i (identity, RW, present).
    movl $(PAGE_TABLES + 4096), %eax
    orl $7, %eax                // present | RW | U/S (all levels need U/S for ring3)
    movl %eax, PAGE_TABLES
    movl $0x83, %eax          // present | writable | huge page (1 GiB entries)
    movl $(PAGE_TABLES + 4096), %edi
    movl $512, %ecx
1:  movl %eax, (%edi)
    movl $0, 4(%edi)
    addl $0x40000000, %eax
    addl $8, %edi
    loop 1b

    // Subdivide PDPT0[1] (the 1 GiB identity entry at phys 1 GiB) into a
    // PD table of 2 MiB pages, so the ELF loader can remap the single
    // 2 MiB chunk at VA 0x4000_0000 onto its DRAM pool (the identity phys
    // there is the PCI hole). Other PDPT0 entries stay 1 GiB huge pages.
    movl $(PAGE_TABLES + 8192), %eax
    orl $3, %eax
    movl %eax, PAGE_TABLES + 4104
    movl $0x40000083, %eax        // phys 1 GiB | present|RW|huge
    movl $(PAGE_TABLES + 8192), %edi
    movl $512, %ecx
2:  movl %eax, (%edi)
    movl $0, 4(%edi)
    addl $0x200000, %eax
    addl $8, %edi
    loop 2b

    orl $4, (PAGE_TABLES + 4096)  // U/S on PDPT[0]: ring3 may touch the image page

    movl $PAGE_TABLES, %eax
    movl %eax, %cr3

    // PAE on, then long mode in EFER.
    movl %cr4, %eax
    orl $0x20, %eax           // CR4.PAE
    movl %eax, %cr4
    movl $0xC0000080, %ecx    // EFER MSR
    rdmsr
    orl $0x100, %eax          // EFER.LME
    wrmsr

    // Enter long mode: paging + protection together.
    movl %cr0, %eax
    orl $0x80000001, %eax     // CR0.PG | CR0.PE
    movl %eax, %cr0

    lgdt gdt64_descriptor
    ljmp $0x10, $long_mode_entry

    .code64
long_mode_entry:
    movw $0x08, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    movw %ax, %fs
    movw %ax, %gs
    lea boot_stack_top(%rip), %rsp
    movq %rbp, %rdi           // Multiboot info pointer
    call kmain
1:  hlt
    jmp 1b

    .align 8
gdt64:
    .quad 0                   // 0x00 null
    .quad 0x00CF92000000FFFF  // 0x08 kernel data64 (idx1)
    .quad 0x00AF9A000000FFFF  // 0x10 kernel code64: L=1, R/X (idx2)
    .quad 0x00CFF2000000FFFF  // 0x18 user data64, ring3 (idx3) -> 0x1B
    .quad 0x00AFFA000000FFFF  // 0x20 user code64: L=1, ring3 (idx4) -> 0x23
gdt64_descriptor:
    .word gdt64_descriptor - gdt64 - 1
    .long gdt64

    // ---- syscall entry (ring3 -> ring0 via `syscall`) -------------------
    // STAR was programmed by kmain: CS=kernel code (0x10), sysret CS=+16
    // (user code 0x20|3), sysret SS=+8 (user data 0x18|3).
    // Entry stack is the USER stack; switch to the syscall kernel stack,
    // stash the user RSP, shuffle args to the SysV handler ABI
    // (num=rdi, a0=rsi, a1=rdx, a2=rcx, a3=r8), call, then sysretq.
    .section .text, "ax"
    .global syscall_entry
syscall_entry:
    movq %rsp, USER_RSP(%rip)
    lea syscall_stack_top(%rip), %rsp
    pushq %rcx                // return RIP (restored for sysret)
    pushq %r11                // return RFLAGS
    pushq %r10                // a3
    pushq %rdx                // a2
    pushq %rsi                // a1
    pushq %rdi                // a0
    movq %rax, %rdi           // syscall number
    movq (%rsp), %rsi         // a0
    movq 8(%rsp), %rdx        // a1
    movq 16(%rsp), %rcx       // a2
    movq 24(%rsp), %r8        // a3
    call syscall_dispatch
    addq $32, %rsp            // drop the four arg copies
    popq %r11                 // return RFLAGS
    popq %rcx                 // return RIP
    movq USER_RSP(%rip), %r10
    movq %r10, %rsp
    sysretq

    // ---- default exception stub ------------------------------------------
    // CPU pushes [rip, cs, rflags] (+rsp/ss from ring3); the stub adds a
    // dummy error word and vector 255, saves the scratch bank, and calls
    // the Rust reporter, which prints and halts.
    .global isr_default
isr_default:
    pushq $0                  // dummy error code
    pushq $255                // vector placeholder
    pushq %rax
    pushq %rcx
    pushq %rdx
    pushq %rsi
    pushq %rdi
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    movq %rsp, %rdi
    call exception_report
1:  cli
    hlt
    jmp 1b

    // Timer IRQ stub (vector 32 after PIC remap): same register frame as
    // `isr_default`, but returns via iretq after the Rust handler EOIs.
    .global isr_timer
isr_timer:
    pushq $0
    pushq $32
    pushq %rax
    pushq %rcx
    pushq %rdx
    pushq %rsi
    pushq %rdi
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    movq %rsp, %rdi
    call timer_handler
    popq %r11
    popq %r10
    popq %r9
    popq %r8
    popq %rdi
    popq %rsi
    popq %rdx
    popq %rcx
    popq %rax
    addq $16, %rsp
    iretq

    // Keyboard IRQ1 stub (vector 33): same frame/restore as the timer.
    .global isr_keyboard
isr_keyboard:
    pushq $0
    pushq $33
    pushq %rax
    pushq %rcx
    pushq %rdx
    pushq %rsi
    pushq %rdi
    pushq %r8
    pushq %r9
    pushq %r10
    pushq %r11
    movq %rsp, %rdi
    call keyboard_handler
    popq %r11
    popq %r10
    popq %r9
    popq %r8
    popq %rdi
    popq %rsi
    popq %rdx
    popq %rcx
    popq %rax
    addq $16, %rsp
    iretq

    // ---- embedded ring3 test program --------------------------------------
    // Prints via SYS 6 (ptr=rdi, len=rsi), checks SYS 7 (whoami) == 42,
    // then SYS 1 (exit marker) and spins. The kernel reports each syscall
    // on COM1; QEMU is stopped by the harness timeout.
    .global user_test_entry
user_test_entry:
    movq $6, %rax
    leaq user_msg(%rip), %rdi
    movq $(user_msg_end - user_msg), %rsi
    syscall
    movq $7, %rax
    syscall
    cmpq $42, %rax
    jne 2f
    movq $1, %rax
    syscall
1:  jmp 1b
2:  jmp 2b

    // Linux-personality test: Linux x86_64 syscall numbers, not Silver's.
    // write(1, msg, len) then exit(60) with status 7.
    .global linux_test_entry
linux_test_entry:
    movq $1, %rax
    movq $1, %rdi
    leaq linux_msg(%rip), %rsi
    movq $(linux_msg_end - linux_msg), %rdx
    syscall
    movq $63, %rax                  // uname(&utsbuf)
    leaq linux_utsbuf(%rip), %rdi
    syscall
    movq $0, %rax                   // read(0, &readbuf, 1)
    movq $0, %rdi
    leaq linux_readbuf(%rip), %rsi
    movq $1, %rdx
    syscall
    cmpq $1, %rax
    jne 2f
    movq $1, %rax                   // write(1, &readbuf, 1): echo the byte
    movq $1, %rdi
    leaq linux_readbuf(%rip), %rsi
    movq $1, %rdx
    syscall
    movq $231, %rax                 // exit_group(3)
    movq $3, %rdi
    syscall
1:  jmp 1b
2:  jmp 2b

    .section .rodata
linux_msg:
    .ascii "hello from linux personality\r\n"
linux_msg_end:
user_msg:
    .ascii "hello from ring3 via syscall\r\n"
user_msg_end:

    .section .bss
    .align 16
    .global syscall_stack
syscall_stack:
    .skip 65536
    .global syscall_stack_top
syscall_stack_top:
    .global user_stack
user_stack:
    .skip 16384
    .global user_stack_top
user_stack_top:
    .global boot_stack
boot_stack:
    .skip 65536
    .global boot_stack_top
boot_stack_top:
    .global linux_utsbuf
linux_utsbuf:
    .skip 512
    .global linux_readbuf
linux_readbuf:
    .skip 16
"#, options(att_syntax));

// Page tables (PML4 + PDPT) zeroed by the stub above.
#[repr(C, align(4096))]
#[allow(dead_code)]
struct PageTables {
    pml4: [u64; 512],
    pdpt: [u64; 512],
    pd: [u64; 512],
}

#[no_mangle]
static mut PAGE_TABLES: PageTables = PageTables {
    pml4: [0; 512],
    pdpt: [0; 512],
    pd: [0; 512],
};

// ---------------------------------------------------------------------------
// Port I/O and the 16550A on COM1.
// ---------------------------------------------------------------------------

unsafe fn outb(port: u16, value: u8) {
    unsafe {
        core::arch::asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack));
    }
}

unsafe fn inb(port: u16) -> u8 {
    let value: u8;
    unsafe {
        core::arch::asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack));
    }
    value
}

unsafe fn outl(port: u16, value: u32) {
    unsafe {
        core::arch::asm!("out dx, eax", in("dx") port, in("eax") value, options(nomem, nostack));
    }
}

unsafe fn inl(port: u16) -> u32 {
    let value: u32;
    unsafe {
        core::arch::asm!("in eax, dx", in("dx") port, out("eax") value, options(nomem, nostack));
    }
    value
}

/// PCI configuration-space read via the CF8/CFC mechanism (ports
/// 0xCF8/0xCFC). Works on q35/i440fx and real PC chipsets; ECAM/PCIe
/// config space comes later.
fn pci_read32(bus: u8, dev: u8, func: u8, offset: u8) -> u32 {
    let address = 0x8000_0000u32
        | ((bus as u32) << 16)
        | ((dev as u32) << 11)
        | ((func as u32) << 8)
        | (offset as u32 & 0xFC);
    unsafe {
        outl(0xCF8, address);
        inl(0xCFC)
    }
}

fn pci_scan() {
    let mut found = 0u32;
    for dev in 0..32u8 {
        let header = pci_read32(0, dev, 0, 0x0E) >> 16;
        let functions = if header & 0x80 != 0 { 8 } else { 1 };
        for func in 0..functions {
            let id = pci_read32(0, dev, func, 0x00);
            if id & 0xFFFF == 0xFFFF || id == 0 {
                continue;
            }
            let class = pci_read32(0, dev, func, 0x08);
            write_str("pci 00:");
            write_hex(dev as u64);
            putc(b'.');
            write_u64(func as u64);
            write_str(" vendor=");
            write_hex((id & 0xFFFF) as u64);
            match id & 0xFFFF {
                0x10DE => write_str("(NVIDIA)"),
                0x1002 => write_str("(AMD)"),
                0x8086 => write_str("(Intel)"),
                _ => {}
            }
            write_str(" device=");
            write_hex((id >> 16) as u64);
            write_str(" class=");
            write_hex((class >> 24) as u64);
            write_str(" subclass=");
            write_hex(((class >> 16) & 0xFF) as u64);
            write_str("\r\n");
            // Display devices: report each BAR's decoded address and size
            // (write-all-ones probe, original restored). This is the lean
            // first step toward driving the GPU framebuffer — no driver
            // fat, just "where is the hardware and how big is it".
            if class >> 24 == 0x03 {
                for bar in 0..6u8 {
                    let off = 0x10 + bar * 4;
                    let orig = pci_read32(0, dev, func, off);
                    if orig == 0 {
                        continue;
                    }
                    unsafe { outl(0xCF8, 0x8000_0000 | ((dev as u32) << 11) | ((func as u32) << 8) | off as u32) };
                    unsafe { outl(0xCFC, 0xFFFF_FFFF) };
                    let mask = pci_read32(0, dev, func, off);
                    unsafe { outl(0xCF8, 0x8000_0000 | ((dev as u32) << 11) | ((func as u32) << 8) | off as u32) };
                    unsafe { outl(0xCFC, orig) };
                    write_str("  BAR");
                    write_u64(bar as u64);
                    write_str(" addr=");
                    write_hex((orig & !0xF) as u64);
                    write_str(" size=");
                    write_hex((!(mask & !0xF)).wrapping_add(1) as u64);
                    write_str("\r\n");
                }
            }
            found += 1;
        }
    }
    write_str("pci: ");
    write_u64(found as u64);
    write_str(" function(s) on bus 0\r\n");
}

const COM1: u16 = 0x3F8;
const COM_LSR: u16 = COM1 + 5;
const COM_THR_EMPTY: u8 = 0x20;
const COM_DATA_READY: u8 = 0x01;

fn serial_init() {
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

fn putc(byte: u8) {
    unsafe {
        while inb(COM_LSR) & COM_THR_EMPTY == 0 {
            core::hint::spin_loop();
        }
        outb(COM1, byte);
    }
}

fn write_str(text: &str) {
    for &byte in text.as_bytes() {
        putc(if byte == b'\n' { b'\n' } else { byte });
    }
}

fn write_u64(mut value: u64) {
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

fn write_hex(mut value: u64) {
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
        buf[len] = if digit < 10 { b'0' + digit } else { b'a' + digit - 10 };
        len += 1;
        value >>= 4;
    }
    while len > 0 {
        len -= 1;
        putc(buf[len]);
    }
}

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

fn ps2_init() {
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
        core::ptr::write_volatile((core::ptr::addr_of_mut!(KBD_RING) as *mut u8).add(head), byte);
        core::ptr::write_volatile(core::ptr::addr_of_mut!(KBD_HEAD), next);
    }
}

fn kbd_pop() -> Option<u8> {
    unsafe {
        let tail = core::ptr::read_volatile(core::ptr::addr_of!(KBD_TAIL));
        if tail == core::ptr::read_volatile(core::ptr::addr_of!(KBD_HEAD)) {
            return None;
        }
        let byte = core::ptr::read_volatile((core::ptr::addr_of!(KBD_RING) as *const u8).add(tail));
        core::ptr::write_volatile(core::ptr::addr_of_mut!(KBD_TAIL), (tail + 1) % KBD_RING_SIZE);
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

fn getc() -> u8 {
    loop {
        if let Some(byte) = kbd_pop() {
            return byte;
        }
        let flags = unsafe { inb(COM_LSR) };
        if flags & COM_DATA_READY != 0 {
            return unsafe { inb(COM1) };
        }
        core::hint::spin_loop();
    }
}

// ---------------------------------------------------------------------------
// CPU identity via CPUID.
// ---------------------------------------------------------------------------

struct CpuInfo {
    vendor: [u8; 12],
    brand: [u8; 48],
    family: u32,
    model: u32,
    max_leaf: u32,
    /// AMD extended topology/features (leaves 0x8000_0001/0x8000_0008);
    /// zero on non-AMD CPUs. Kept to two words: the target PC is AMD, and
    /// cores/NX/SVM are all the early boot path needs to know.
    amd_cores_minus1: u32,
    amd_feature_edx: u32,
}

fn cpu_info() -> CpuInfo {
    use core::arch::x86_64::{__cpuid, __cpuid_count};
    let vendor_leaf = __cpuid(0);
    let mut vendor = [0_u8; 12];
    for (slot, reg) in [vendor_leaf.ebx, vendor_leaf.edx, vendor_leaf.ecx]
        .iter()
        .enumerate()
    {
        vendor[slot * 4..slot * 4 + 4].copy_from_slice(&reg.to_le_bytes());
    }
    let signature = __cpuid(1);
    let family = ((signature.eax >> 8) & 0xF)
        + if ((signature.eax >> 8) & 0xF) == 0xF {
            (signature.eax >> 20) & 0xFF
        } else {
            0
        };
    let model = ((signature.eax >> 4) & 0xF)
        + if ((signature.eax >> 8) & 0xF) == 0x6 || ((signature.eax >> 8) & 0xF) == 0xF {
            ((signature.eax >> 16) & 0xF) << 4
        } else {
            0
        };
    let mut brand = [0_u8; 48];
    if __cpuid(0x8000_0000).eax >= 0x8000_0004 {
        for i in 0..3 {
            let leaf = __cpuid_count(0x8000_0002 + i, 0);
            for (slot, reg) in [leaf.eax, leaf.ebx, leaf.ecx, leaf.edx].iter().enumerate() {
                let off = i as usize * 16 + slot * 4;
                brand[off..off + 4].copy_from_slice(&reg.to_le_bytes());
            }
        }
    }
    let max_ext = __cpuid(0x8000_0000).eax;
    let (amd_cores_minus1, amd_feature_edx) = if max_ext >= 0x8000_0008 {
        (
            __cpuid(0x8000_0008).ecx & 0xFF,
            if max_ext >= 0x8000_0001 {
                __cpuid(0x8000_0001).edx
            } else {
                0
            },
        )
    } else {
        (0, 0)
    };
    CpuInfo {
        vendor,
        brand,
        family,
        model,
        max_leaf: vendor_leaf.eax,
        amd_cores_minus1,
        amd_feature_edx,
    }
}

fn cpu_name(cpu: &CpuInfo) -> &str {
    let end = cpu.brand.iter().position(|&b| b == 0).unwrap_or(cpu.brand.len());
    let text = core::str::from_utf8(&cpu.brand[..end]).unwrap_or("");
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "unknown CPU"
    } else {
        trimmed
    }
}

// ---------------------------------------------------------------------------
// Multiboot info (v1): flags @0, mem_lower KiB @4, mem_upper KiB @8.
// ---------------------------------------------------------------------------

fn multiboot_memory_kib(info_ptr: u64) -> Option<(u32, u32)> {
    if info_ptr == 0 {
        return None;
    }
    let base = info_ptr as *const u32;
    let flags = unsafe { core::ptr::read_volatile(base) };
    if flags & 1 == 0 {
        return None;
    }
    Some((
        unsafe { core::ptr::read_volatile(base.add(1)) },
        unsafe { core::ptr::read_volatile(base.add(2)) },
    ))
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
const UDATA_R3: u64 = UDATA_SEL | 3;
const UCODE_R3: u64 = UCODE_SEL | 3;

#[no_mangle]
static mut USER_RSP: u64 = 0;

/// Current task's syscall personality (stage: single task). The mobile
/// kernel gets the same split from its `linux_abi` module; on x86 the
/// dispatch below maps the Linux number table when this is set.
static mut LINUX_PERSONALITY: bool = false;

extern "C" {
    fn syscall_entry();
    fn isr_default();
    fn isr_timer();
    fn isr_keyboard();
    fn user_test_entry();
    fn linux_test_entry();
    static user_stack_top: u8;
    static boot_stack_top: u8;
}

// 104-byte TSS as raw bytes: `rsp0` lives at offset 4 (right after a u32
// reserved word), which `repr(C)` would pad to 8 — the CPU reads offset 4,
// so a padded struct hands it a garbage kernel stack. Offsets are written
// by hand below.
static mut TSS: [u8; 104] = [0; 104];

static mut GDT: [u64; 7] = [0; 7];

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

fn wrmsr(msr: u32, value: u64) {
    unsafe {
        core::arch::asm!(
            "wrmsr",
            in("ecx") msr,
            in("eax") value as u32,
            in("edx") (value >> 32) as u32,
            options(nostack, preserves_flags),
        );
    }
}

fn rdmsr(msr: u32) -> u64 {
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

fn install_user_tables() {
    pic_remap_timer_only();
    let tss_addr = core::ptr::addr_of_mut!(TSS) as u64;
    let boot_top = core::ptr::addr_of!(boot_stack_top) as u64;
    unsafe {
        // rsp0 @4, IOPB offset @102 (=104: no I/O bitmap).
        core::ptr::write(core::ptr::addr_of_mut!(TSS) as *mut u8 as *mut u64, 0);
        core::ptr::write((core::ptr::addr_of_mut!(TSS) as *mut u8).add(4) as *mut u64, boot_top);
        core::ptr::write((core::ptr::addr_of_mut!(TSS) as *mut u8).add(102) as *mut u16, 104u16);
    }
    let tss_limit: u64 = 103;
    let tss_lo = tss_limit
        | ((tss_addr & 0xFFFF) << 16)
        | (((tss_addr >> 16) & 0xFF) << 32)
        | (0x89u64 << 40)
        | (((tss_addr >> 24) & 0xFF) << 48)
        | (((tss_addr >> 32) & 0xFF) << 56);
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
            d = in(reg) &desc,
            in("ax") TSS_SEL as u16,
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
    apic_timer_init();
}

/// Enter ring3 at `entry` via `iretq`, with `arg` in `rdi` (the Silver
/// userspace `_start(argument)` convention). Never returns.
fn enter_ring3(entry: u64, arg: u64, linux_personality: bool, stack_override: u64) -> ! {
    install_user_tables();
    unsafe { core::ptr::write(core::ptr::addr_of_mut!(LINUX_PERSONALITY), linux_personality) };
    unsafe {
        write_str("tss rsp0=");
        write_hex(core::ptr::read((core::ptr::addr_of!(TSS) as *const u8).add(4) as *const u64));
        write_str(" gdt5=");
        write_hex(core::ptr::read((core::ptr::addr_of!(GDT) as *const u64).add(5)));
        write_str(" gdt6=");
        write_hex(core::ptr::read((core::ptr::addr_of!(GDT) as *const u64).add(6)));
        write_str("\r\n");
    }
    write_str("entering ring3 (iretq)...\r\n");
    let stack = if stack_override != 0 {
        stack_override
    } else {
        core::ptr::addr_of!(user_stack_top) as u64
    };
    unsafe {
        core::arch::asm!(
            "push {ss}",
            "push {rsp}",
            "push {flags}",
            "push {cs}",
            "push {rip}",
            "mov {arg}, rdi",
            "iretq",
            ss = in(reg) UDATA_R3,
            rsp = in(reg) stack,
            flags = in(reg) 0x3202u64, // IF + IOPL3 (stage: grants ring3 port I/O to the 16550)
            cs = in(reg) UCODE_R3,
            rip = in(reg) entry,
            arg = in(reg) arg,
            options(nostack, noreturn),
        );
    }
}

/// Enter the embedded ring3 test program via `iretq`. Never returns.
fn enter_user_test() -> ! {
    enter_ring3(user_test_entry as *const () as usize as u64, 0, false, 0)
}

/// Enter the Linux-personality test program. Never returns.
fn enter_linux_test() -> ! {
    enter_ring3(linux_test_entry as *const () as usize as u64, 0, true, 0)
}

// ---------------------------------------------------------------------------
// ELF64 loader for x86_64 userspace images (stage 5).
//
// The image is the prebuilt `uart_driver` (Howler) ELF embedded by
// `build.rs` (`SILVER_X86_USER_ELF` or the sibling WerewolfOS build dir).
// Segments are copied into the identity map at their link VAs (the map
// already covers 0..2 GiB; U/S is set per 2 MiB chunk below), BSS tails
// are zeroed, and control enters `e_entry` in ring3 with the program
// argument in `rdi`. There is no per-process address space yet — this is
// the single-task loader the scheduler stage will replace.
// ---------------------------------------------------------------------------

static USER_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/uart_driver.elf"));

/// Physical backing for the loaded user image: one 2 MiB-aligned window.
/// The ELF links at 0x4000_0000, which identity-maps onto the PCI hole
/// above low RAM — so the loader remaps that chunk's PDPT entry to this
/// pool (in real DRAM) and copies segments relative to the window base.
#[repr(C, align(2097152))]
struct UserImagePool([u8; 2097152]);
static mut USER_IMAGE_POOL: UserImagePool = UserImagePool([0; 2097152]);

fn elf_u16(slice: &[u8], off: usize) -> Option<u16> {
    let b = slice.get(off..off + 2)?;
    Some(u16::from_le_bytes([b[0], b[1]]))
}
fn elf_u32(slice: &[u8], off: usize) -> Option<u32> {
    let b = slice.get(off..off + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}
fn elf_u64(slice: &[u8], off: usize) -> Option<u64> {
    let b = slice.get(off..off + 8)?;
    Some(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
}

/// Set U/S on every 2 MiB chunk covering `[start, end)`.
fn set_user_range(start: u64, end: u64) {
    if start >= end {
        return;
    }
    let first = start >> 21;
    let last = (end - 1) >> 21;
    let tables = core::ptr::addr_of_mut!(PAGE_TABLES) as *mut u64;
    for chunk in first..=last {
        unsafe {
            if chunk < 512 {
                core::ptr::write_volatile(tables, core::ptr::read_volatile(tables) | 4);
                let pdpt0 = tables.add(512 + chunk as usize);
                core::ptr::write_volatile(pdpt0, core::ptr::read_volatile(pdpt0) | 4);
            } else {
                // 2 MiB chunks under PDPT0[chunk / 512] (subdivided entries).
                let pdpt_entry = tables.add(512 + (chunk / 512) as usize);
                core::ptr::write_volatile(pdpt_entry, core::ptr::read_volatile(pdpt_entry) | 4);
                let pd_entry = tables.add(1024 + (chunk % 512) as usize);
                core::ptr::write_volatile(pd_entry, core::ptr::read_volatile(pd_entry) | 4);
            }
        }
    }
}

/// Loads `USER_ELF`; on success returns its entry point and every PT_LOAD
/// segment has been copied/zeroed into the pool window and made
/// user-accessible.
static mut LINUX_BRK_CUR: u64 = 0;
static mut LINUX_MMAP_CUR: u64 = 0;
static mut LINUX_WINDOW_END: u64 = 0;

fn load_user_elf() -> Result<(u64, u64, u64), &'static str> {
    #[derive(Clone, Copy)]
    struct Seg {
        offset: usize,
        vaddr: u64,
        filesz: usize,
        memsz: usize,
    }
    let elf: &[u8] = USER_ELF;
    if elf.is_empty() {
        return Err("no user ELF embedded (build WerewolfOS uart_driver for x86_64 or set SILVER_X86_USER_ELF)");
    }
    if elf.len() < 64 || &elf[0..4] != b"\x7fELF" {
        return Err("bad ELF magic");
    }
    if elf[4] != 2 || elf[5] != 1 {
        return Err("not a 64-bit little-endian ELF");
    }
    if elf_u16(elf, 18) != Some(0x3E) {
        return Err("not an x86_64 ELF");
    }
    let entry = elf_u64(elf, 24).ok_or("truncated ELF header")?;
    let phoff = elf_u64(elf, 32).ok_or("truncated ELF header")? as usize;
    let phentsize = elf_u16(elf, 54).ok_or("truncated ELF header")? as usize;
    let phnum = elf_u16(elf, 56).ok_or("truncated ELF header")? as usize;
    if phentsize < 56 {
        return Err("program header entry too small");
    }
    let mut segs = [Seg {
        offset: 0,
        vaddr: 0,
        filesz: 0,
        memsz: 0,
    }; 16];
    let mut count = 0usize;
    let mut min_va = u64::MAX;
    let mut max_va = 0u64;
    for i in 0..phnum {
        let off = phoff.checked_add(i * phentsize).ok_or("phdr overflow")?;
        if elf_u32(elf, off).ok_or("truncated phdr")? != 1 {
            continue; // PT_LOAD only
        }
        let seg = Seg {
            offset: elf_u64(elf, off + 8).ok_or("truncated phdr")? as usize,
            vaddr: elf_u64(elf, off + 16).ok_or("truncated phdr")?,
            filesz: elf_u64(elf, off + 32).ok_or("truncated phdr")? as usize,
            memsz: elf_u64(elf, off + 40).ok_or("truncated phdr")? as usize,
        };
        if seg.memsz < seg.filesz {
            return Err("segment memsz < filesz");
        }
        let file_end = seg.offset.checked_add(seg.filesz).ok_or("file range overflow")?;
        let va_end = seg.vaddr.checked_add(seg.memsz as u64).ok_or("VA range overflow")?;
        if file_end > elf.len() {
            return Err("segment extends past ELF file");
        }
        if va_end > 0x8000_0000 {
            return Err("segment beyond the 2 GiB identity map");
        }
        if count >= segs.len() {
            return Err("too many PT_LOAD segments for stage5 loader");
        }
        segs[count] = seg;
        count += 1;
        min_va = min_va.min(seg.vaddr);
        max_va = max_va.max(va_end);
    }
    if count == 0 {
        return Err("ELF has no PT_LOAD segments");
    }
    // VA of the program headers (for AT_PHDR): the segment that contains
    // the file's phdr table, rebased onto its load VA.
    let phdr_va = segs[..count]
        .iter()
        .find(|seg| phoff >= seg.offset && phoff < seg.offset + seg.filesz)
        .map(|seg| seg.vaddr + (phoff - seg.offset) as u64)
        .unwrap_or(0);
    let window_base = min_va & !0x1F_FFFFu64;
    if max_va - window_base > 0x20_0000 {
        return Err("ELF wider than the single 2 MiB pool window (stage5)");
    }
    // Remap the window chunk to the pool's physical pages and make it
    // user-accessible (present | RW | huge | US).
    let pool_phys = core::ptr::addr_of_mut!(USER_IMAGE_POOL) as u64;
    let chunk = window_base >> 21;
    let tables = core::ptr::addr_of_mut!(PAGE_TABLES) as *mut u64;
    unsafe {
        if chunk < 512 {
            let pml4_0 = tables;
            core::ptr::write_volatile(pml4_0, core::ptr::read_volatile(pml4_0) | 4);
            let entry = tables.add(512 + chunk as usize);
            core::ptr::write_volatile(entry, pool_phys | 0x87);
        } else {
            // PDPT0[chunk/512] points at the PD table (set by the boot
            // stub); make the walk user-accessible and remap the 2 MiB
            // leaf onto the pool. PDPT entry must keep PS=0.
            let pdpt_entry = tables.add(512 + (chunk / 512) as usize);
            core::ptr::write_volatile(pdpt_entry, core::ptr::read_volatile(pdpt_entry) | 7);
            let entry = tables.add(1024 + (chunk % 512) as usize);
            core::ptr::write_volatile(entry, pool_phys | 0x87);
        }
    }
    // The remapped chunk may still sit in the TLB from the identity map.
    unsafe {
        core::arch::asm!("invlpg [{a}]", a = in(reg) window_base, options(nostack, preserves_flags));
    }
    for seg in &segs[..count] {
        let dest = (pool_phys + (seg.vaddr - window_base)) as *mut u8;
        unsafe {
            core::ptr::copy_nonoverlapping(elf.as_ptr().add(seg.offset), dest, seg.filesz);
            if seg.memsz > seg.filesz {
                core::ptr::write_bytes(dest.add(seg.filesz), 0, seg.memsz - seg.filesz);
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        }
        write_str("LOAD vaddr=");
        write_hex(seg.vaddr);
        write_str(" filesz=");
        write_u64(seg.filesz as u64);
        write_str(" memsz=");
        write_u64(seg.memsz as u64);
        write_str("\r\n");
    }
    unsafe {
        let base = (max_va + 0xFFF) & !0xFFF;
        core::ptr::write(core::ptr::addr_of_mut!(LINUX_BRK_CUR), base);
        core::ptr::write(core::ptr::addr_of_mut!(LINUX_MMAP_CUR), base + 0x1_0000);
        core::ptr::write(core::ptr::addr_of_mut!(LINUX_WINDOW_END), window_base + 0x20_0000);
    }
    Ok((entry, phdr_va, phnum as u64))
}

/// Load the embedded user ELF and enter it in ring3. Returns to the shell
/// only when loading failed.
fn run_user_elf() {
    match load_user_elf() {
        Ok((entry, _, _)) => {
            write_str("user ELF entry=");
            write_hex(entry);
            write_str("\r\n");
            enter_ring3(entry, 0, false, 0)
        }
        Err(why) => {
            write_str("runelf: ");
            write_str(why);
            write_str("\r\n");
        }
    }
}

/// Build the Linux `_start` initial stack (argc/argv/envp/auxv) at the
/// top of the user stack buffer and return its SP. Strings and the
/// AT_RANDOM bytes sit above the words; SP is 16-byte aligned.
fn linux_initial_sp(phdr_va: u64, phnum: u64, entry: u64) -> u64 {
    let top = core::ptr::addr_of!(user_stack_top) as u64;
    let argv0_ptr = top - 16;
    let random_ptr = top - 32;
    unsafe {
        for (i, &b) in b"linuxrun\0".iter().enumerate() {
            core::ptr::write_volatile((argv0_ptr as *mut u8).add(i), b);
        }
        for i in 0..16u64 {
            core::ptr::write_volatile((random_ptr as *mut u8).add(i as usize), (i * 37 + 11) as u8);
        }
    }
    let words: [u64; 34] = [
        1, argv0_ptr, 0, 0, // argc, argv[0], NULL, envp terminator
        3, phdr_va, 4, 56, 5, phnum, 6, 4096, 7, 0, 9, entry, // AT_PHDR/PHENT/PHNUM/PAGESZ/BASE/ENTRY
        11, 1000, 12, 1000, 13, 1000, 14, 1000, // UID/GID/EUID/EGID
        16, 0, 17, 100, // HWCAP, CLKTCK
        25, random_ptr, 31, argv0_ptr, // AT_RANDOM, AT_EXECFN
        0, 0, // AT_NULL
    ];
    let used_words = words.len();
    let mut sp = top - 128 - (used_words as u64) * 8;
    sp &= !0xF;
    for (i, &w) in words[..used_words].iter().enumerate() {
        unsafe { core::ptr::write_volatile((sp as *mut u64).add(i), w) };
    }
    sp
}

/// Load the embedded ELF as a Linux-personality task. Never returns on
/// success; returns to the shell only when loading failed.
fn run_linux_elf() {
    match load_user_elf() {
        Ok((entry, phdr_va, phnum)) => {
            write_str("linuxrun entry=");
            write_hex(entry);
            write_str("\r\n");
            let sp = linux_initial_sp(phdr_va, phnum, entry);
            enter_ring3(entry, 0, true, sp);
        }
        Err(why) => {
            write_str("linuxrun: ");
            write_str(why);
            write_str("\r\n");
        }
    }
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
        write_str(" fsbase=");
        write_hex(rdmsr(0xC000_0101));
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
#[no_mangle]
pub extern "C" fn syscall_dispatch(number: u64, a0: u64, a1: u64, a2: u64, _a3: u64) -> u64 {
    // Linux x86_64 personality (the same idea as the AArch64 `linux_abi`
    // module, kept deliberately tiny here): only the numbers a first
    // Linux ELF needs. fd=1 write and exit; everything else fails closed
    // until the ported fd/VFS layer lands.
    let linux = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_PERSONALITY)) };
    if linux {
        return match number {
            1 => {
                // write(fd=a0, buf=a1, len=a2); stdout/stderr both go to
                // the console at this stage (glibc fatal diagnostics use fd 2).
                if (a0 != 1 && a0 != 2) || a1 == 0 || a2 > 256 {
                    return u64::MAX;
                }
                for i in 0..a2 as usize {
                    putc(unsafe { core::ptr::read_volatile((a1 as *const u8).add(i)) });
                }
                a2
            }
            20 => {
                // writev(fd=a0, iov=a1, iovcnt=a2): iovec pairs (ptr,len).
                if (a0 != 1 && a0 != 2) || a1 == 0 || a2 > 16 {
                    return u64::MAX;
                }
                let mut total = 0u64;
                for i in 0..a2 as usize {
                    let base = unsafe { (a1 as *const u8).add(i * 16) };
                    let ptr = unsafe { core::ptr::read_volatile(base as *const u64) };
                    let len = unsafe { core::ptr::read_volatile(base.add(8) as *const u64) };
                    if ptr == 0 || len > 4096 {
                        return u64::MAX;
                    }
                    for j in 0..len as usize {
                        putc(unsafe { core::ptr::read_volatile((ptr as *const u8).add(j)) });
                    }
                    total += len;
                }
                total
            }
            0 => {
                // read(fd=0, buf=a1, len=a2) from the COM1 console.
                if a0 != 0 || a1 == 0 || a2 > 256 {
                    return u64::MAX;
                }
                for i in 0..a2 as usize {
                    let byte = getc();
                    unsafe { core::ptr::write_volatile((a1 as *mut u8).add(i), byte) };
                }
                a2
            }
            63 => {
                // uname(struct utsname *a1): six 65-byte fields. The
                // values mirror the AArch64 Linux personality identity.
                if a1 == 0 {
                    return u64::MAX;
                }
                let mut uts = [0u8; 390];
                let fields: [(usize, &[u8]); 4] = [
                    (0, b"Linux"),
                    (65, b"silver-pc"),
                    (130, b"6.6.0-silver"),
                    (260, b"x86_64"),
                ];
                for (off, text) in fields {
                    uts[off..off + text.len()].copy_from_slice(text);
                }
                for (i, &b) in uts.iter().enumerate() {
                    unsafe { core::ptr::write_volatile((a1 as *mut u8).add(i), b) };
                }
                0
            }
            158 => {
                // arch_prctl: FS base is the one glibc TLS cannot live
                // without — write the MSR directly (stage: no GS either).
                match a0 {
                    0x1002 => {
                        wrmsr(0xC000_0101, a1);
                        0
                    }
                    0x1003 => {
                        if a1 == 0 {
                            return u64::MAX;
                        }
                        let fs_base = rdmsr(0xC000_0101);
                        unsafe { core::ptr::write_volatile(a1 as *mut u64, fs_base) };
                        0
                    }
                    _ => u64::MAX,
                }
            }
            60 | 231 => {
                write_str("[linux] exit status=");
                write_u64(a0);
                write_str("\r\n");
                halt_forever()
            }
            9 => {
                // mmap(addr=a0 hint ignored, len=a1, prot, flags, fd, off):
                // bump-allocate inside the loaded image window. The stage
                // loader maps one 2 MiB window, so that is the arena.
                let len = (a1 + 0xFFF) & !0xFFF;
                let cur = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_MMAP_CUR)) };
                let end = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_WINDOW_END)) };
                if a1 == 0 || cur + len > end || cur == 0 {
                    return u64::MAX;
                }
                // Linux guarantees zero-filled fresh mappings; the pool
                // arena holds stale ELF bytes until we clear them.
                unsafe {
                    core::ptr::write_bytes(cur as *mut u8, 0, len as usize);
                    core::ptr::write(core::ptr::addr_of_mut!(LINUX_MMAP_CUR), cur + len);
                }
                cur
            }
            11 => 0, // munmap: arena memory is reclaimed with the task later
            12 => {
                // brk(addr=a0): 0 queries; shrinking/growing inside the
                // window just moves the break (pages already present).
                let cur = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_BRK_CUR)) };
                let end = unsafe { core::ptr::read(core::ptr::addr_of!(LINUX_WINDOW_END)) };
                if a0 != 0 && a0 >= cur.saturating_sub(0x1000_0000) && a0 < end {
                    if a0 > cur {
                        unsafe { core::ptr::write_bytes(cur as *mut u8, 0, (a0 - cur) as usize) };
                    }
                    unsafe { core::ptr::write(core::ptr::addr_of_mut!(LINUX_BRK_CUR), a0) };
                    a0
                } else {
                    cur
                }
            }
            218 => 1, // set_tid_address: report a fixed tid
            273 => 0, // set_robust_list
            302 => 0, // prlimit64: tolerate, limits untouched
            _ => u64::MAX,
        };
    }
    match number {
        6 => {
            write_str("[syscall] n=6");
            let len = a1 as usize;
            if a0 == 0 || len > 256 {
                return u64::MAX;
            }
            let mut buf = [0_u8; 256];
            for i in 0..len {
                buf[i] = unsafe { core::ptr::read_volatile((a0 as *const u8).add(i)) };
            }
            for &b in &buf[..len] {
                putc(b);
            }
            write_str("[syscall] print done len=");
            write_u64(len as u64);
            write_str("\r\n");
            len as u64
        }
        7 => 42,
        1 => {
            write_str("[syscall] ring3 exit requested\r\n");
            0
        }
        15 => {
            write_str("[syscall] ring3 SYS_EXIT status=");
            write_u64(a0);
            write_str(" (stage5: halting; no scheduler yet)\r\n");
            halt_forever()
        }
        111 => {
            // SYS_UART_INFO: 0=base 1=size 2=irq 3=kind (3 = NS16550).
            match a0 {
                0 => 0x3F8,
                1 => 8,
                2 => 4,
                3 => 3,
                _ => u64::MAX,
            }
        }
        // Quiet polling-path syscalls Howler spins on; real semantics land
        // with the scheduler (stage 6): receive times out, wait_irq
        // returns immediately (busy poll), try_send fails (no tasks yet),
        // stop_console is a no-op without a console owner.
        3 => u64::MAX - 1, // SYS_RECEIVE timeout sentinel
        64 => 0,          // SYS_WAIT_IRQ
        65 => u64::MAX,   // SYS_TRY_SEND
        66 => 0,          // SYS_STOP_CONSOLE
        _ => {
            write_str("[syscall] n=");
            write_u64(number);
            write_str(" unknown\r\n");
            u64::MAX
        }
    }
}

// ---------------------------------------------------------------------------
// kmain: banner, CPU/architecture report, line shell on COM1.
// ---------------------------------------------------------------------------

/// Enable x87/SSE (and AVX when the CPU has it): CR4.OSFXSR always on
/// x86_64, OSXSAVE+XCR0 (x87|SSE|AVX) only when CPUID says the state and
/// the instruction both exist. Without this, glibc's AVX IFUNCs die with
/// #UD in ring3 even on `-cpu max`.
fn enable_simd() {
    use core::arch::x86_64::__cpuid;
    let leaf1 = __cpuid(1);
    let has_sse = leaf1.edx & (1 << 25) != 0;
    let cr4: u64;
    unsafe {
        core::arch::asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
    }
    let mut new_cr4 = cr4;
    if has_sse {
        new_cr4 |= (1 << 9) | (1 << 10); // OSFXSR | OSXMMEXCPT
    }
    // NB: CPUID bit 27 (OSXSAVE) only reports state *we* enabled via
    // CR4, so requiring it here would never turn AVX on. XSAVE+AVX is
    // the real gate; we set OSXSAVE ourselves below.
    let avx_usable = leaf1.ecx & (1 << 26) != 0 // XSAVE
        && leaf1.ecx & (1 << 28) != 0; // AVX
    if avx_usable {
        new_cr4 |= 1 << 18; // OSXSAVE
    }
    unsafe {
        core::arch::asm!("mov cr4, {}", in(reg) new_cr4, options(nomem, nostack, preserves_flags));
    }
    if avx_usable {
        let xcr0: u64 = 0x7; // x87 | SSE | YMM
        unsafe {
            core::arch::asm!(
                "xsetbv",
                in("ecx") 0u32,
                in("eax") xcr0 as u32,
                in("edx") (xcr0 >> 32) as u32,
                options(nomem, nostack, preserves_flags),
            );
        }
    }
}

#[no_mangle]
pub extern "C" fn kmain(multiboot_info: u64) -> ! {
    serial_init();
    enable_simd();
    ps2_init();
    // Interrupts before the shell: runtime GDT/TSS + IDT + PIC remap
    // (vectors 32/33 timer/keyboard). Until now this only ran on ring3
    // entry; the shell needs it too or IRQ1 has nowhere to go.
    install_user_tables();
    unsafe {
        core::arch::asm!("sti", options(nomem, nostack, preserves_flags));
    }
    let cpu = cpu_info();
    let detected = arch::Arch::current();
    let form = arch::FormFactor::current();

    write_str("\r\nSilver microkernel - x86_64 PC boot (stage 1)\r\n");
    write_str("arch=");
    write_str(detected.name());
    write_str(" form=");
    write_str(form.name());
    write_str("\r\n");
    write_str("cpu=");
    write_str(cpu_name(&cpu));
    write_str(" vendor=");
    write_str(core::str::from_utf8(&cpu.vendor).unwrap_or("????????????"));
    write_str(" family=");
    write_u64(cpu.family as u64);
    write_str(" model=");
    write_u64(cpu.model as u64);
    write_str(" max_leaf=");
    write_hex(cpu.max_leaf as u64);
    write_str("\r\n");
    if let Some((lower, upper)) = multiboot_memory_kib(multiboot_info) {
        write_str("memory_kib lower=");
        write_u64(lower as u64);
        write_str(" upper=");
        write_u64(upper as u64);
        write_str("\r\n");
    } else {
        write_str("memory_kib unknown (no Multiboot mem fields)\r\n");
    }
    write_str("console=COM1 (16550) input=serial shell=silver-pc\r\n");

    shell(&cpu, multiboot_info);
}

fn shell(cpu: &CpuInfo, multiboot_info: u64) -> ! {
    let mut line = [0_u8; 128];
    loop {
        write_str("silver-pc> ");
        let mut len = 0usize;
        loop {
            let byte = getc();
            match byte {
                b'\r' | b'\n' => {
                    putc(b'\r');
                    putc(b'\n');
                    break;
                }
                0x7F | 0x08 => {
                    if len > 0 {
                        len -= 1;
                        write_str("\u{8} \u{8}");
                    }
                }
                _ if byte.is_ascii_graphic() || byte == b' ' => {
                    if len < line.len() {
                        line[len] = byte;
                        len += 1;
                        putc(byte);
                    }
                }
                3 => {
                    // Ctrl-C: abandon the line.
                    write_str("^C\r\n");
                    len = 0;
                    break;
                }
                _ => {}
            }
        }
        if len == 0 {
            continue;
        }
        let command = core::str::from_utf8(&line[..len]).unwrap_or("");
        match command.trim() {
            "help" => {
                write_str("commands: help, arch, cpu, mem, pci, usertest, linuxtest, runelf, linuxrun, reboot, poweroff\r\n");
            }
            "arch" => {
                write_str("arch=");
                write_str(arch::Arch::current().name());
                write_str(" form=");
                write_str(arch::FormFactor::current().name());
                write_str(" fdt=");
                write_str(if arch::Arch::current().boots_with_fdt() {
                    "yes"
                } else {
                    "no"
                });
                write_str(" trap=");
                write_str(match arch::Arch::current().user_trap() {
                    arch::UserTrap::Svc => "svc",
                    arch::UserTrap::SyscallInstruction => "syscall",
                    arch::UserTrap::None => "none",
                });
                write_str("\r\n");
            }
            "cpu" => {
                write_str(cpu_name(cpu));
                write_str("\r\n");
                if cpu.amd_feature_edx != 0 || cpu.vendor == *b"AuthenticAMD" {
                    write_str("amd cores=");
                    write_u64((cpu.amd_cores_minus1 + 1) as u64);
                    write_str(" nx=");
                    write_str(if cpu.amd_feature_edx & (1 << 20) != 0 { "yes" } else { "no" });
                    write_str(" svm=");
                    write_str(if cpu.amd_feature_edx & (1 << 2) != 0 { "yes" } else { "no" });
                    write_str(" syscall=");
                    write_str(if cpu.amd_feature_edx & (1 << 11) != 0 { "yes" } else { "no" });
                    write_str("\r\n");
                }
            }
            "pci" => {
                pci_scan();
            }
            "mem" => match multiboot_memory_kib(multiboot_info) {
                Some((lower, upper)) => {
                    write_str("lower_kib=");
                    write_u64(lower as u64);
                    write_str(" upper_kib=");
                    write_u64(upper as u64);
                    write_str("\r\n");
                }
                None => write_str("memory unknown\r\n"),
            },
            "usertest" => {
                enter_user_test();
            }
            "linuxtest" => {
                enter_linux_test();
            }
            "runelf" => {
                run_user_elf();
            }
            "linuxrun" => {
                run_linux_elf();
            }
            "reboot" => {
                write_str("rebooting\r\n");
                reboot();
            }
            "poweroff" => {
                write_str("poweroff requested (ACPI stage pending; halting; use QEMU monitor to quit)\r\n");
                halt_forever();
            }
            other => {
                write_str("silver-pc: unknown command: ");
                write_str(other);
                write_str("\r\n");
            }
        }
    }
}

fn reboot() -> ! {
    // 8042 keyboard controller CPU-reset pulse (works on QEMU q35/i440fx).
    loop {
        let status = unsafe { inb(0x64) };
        if status & 0x02 == 0 {
            break;
        }
        core::hint::spin_loop();
    }
    unsafe { outb(0x64, 0xFE) };
    halt_forever();
}

fn halt_forever() -> ! {
    loop {
        unsafe {
            core::arch::asm!("hlt", options(nomem, nostack));
        }
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    write_str("\r\nPANIC: ");
    write_str(info.message().as_str().unwrap_or("?"));
    write_str("\r\n");
    halt_forever();
}
