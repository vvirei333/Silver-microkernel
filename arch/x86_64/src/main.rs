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
    movl $2048, %ecx          // 2 pages * 4096 / 4
    xorl %eax, %eax
    rep stosl

    // PML4[0] -> PDPT; PDPT[i] -> 2 MiB page i (identity, RW, present).
    movl $(PAGE_TABLES + 4096), %eax
    orl $3, %eax
    movl %eax, PAGE_TABLES
    movl $0x83, %eax          // present | writable | huge page
    movl $(PAGE_TABLES + 4096), %edi
    movl $512, %ecx
1:  movl %eax, (%edi)
    movl $0, 4(%edi)
    addl $0x200000, %eax
    addl $8, %edi
    loop 1b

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
    ljmp $0x08, $long_mode_entry

    .code64
long_mode_entry:
    movw $0x10, %ax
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
    .quad 0                   // null
    .quad 0x00AF9A000000FFFF  // kernel code64: L=1, R/X
    .quad 0x00CF92000000FFFF  // kernel data64
gdt64_descriptor:
    .word gdt64_descriptor - gdt64 - 1
    .long gdt64

    .section .bss
    .align 16
    .comm boot_stack, 65536
    .global boot_stack_top
boot_stack_top:
"#, options(att_syntax));

// Page tables (PML4 + PDPT) zeroed by the stub above.
#[repr(align(4096))]
#[allow(dead_code)]
struct PageTables {
    pml4: [u64; 512],
    pdpt: [u64; 512],
}

#[no_mangle]
static mut PAGE_TABLES: PageTables = PageTables {
    pml4: [0; 512],
    pdpt: [0; 512],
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

fn getc() -> u8 {
    loop {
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
    CpuInfo {
        vendor,
        brand,
        family,
        model,
        max_leaf: vendor_leaf.eax,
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
// kmain: banner, CPU/architecture report, line shell on COM1.
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn kmain(multiboot_info: u64) -> ! {
    serial_init();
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
                write_str("commands: help, arch, cpu, mem, reboot, poweroff\r\n");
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
