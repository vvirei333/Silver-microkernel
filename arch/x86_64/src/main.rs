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

mod boot;
mod cpu;
mod interrupts;
mod pci;
mod serial;
mod syscall;

use boot::PAGE_TABLES;
use interrupts::{halt_forever, install_user_tables, kbd_pop, ps2_init, rdmsr, wrmsr};
use syscall::{enter_linux_test, enter_ring3, enter_user_test};

extern "C" {
    static user_stack_top: u8;
}
use cpu::{CpuInfo, cpu_info, cpu_name, enable_simd};
use pci::pci_scan;
use serial::{inb, outb, putc, serial_init, write_hex, write_str, write_u64};

// ---------------------------------------------------------------------------
// Boot stub: Multiboot 1 header, 32-bit setup, long mode, then `kmain`.
// ---------------------------------------------------------------------------


pub(crate) fn getc() -> u8 {
    loop {
        if let Some(byte) = kbd_pop() {
            return byte;
        }
        if let Some(byte) = serial::poll_serial() {
            return byte;
        }
        core::hint::spin_loop();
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


// kmain: banner, CPU/architecture report, line shell on COM1.
// ---------------------------------------------------------------------------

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

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    write_str("\r\nPANIC: ");
    write_str(info.message().as_str().unwrap_or("?"));
    write_str("\r\n");
    halt_forever();
}
