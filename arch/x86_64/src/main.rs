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

#[cfg(not(silver_limine))]
mod boot;
#[cfg(silver_limine)]
mod limine_boot;
mod cpu;
mod interrupts;
mod limine;
mod pci;
mod serial;
mod syscall;

#[cfg(not(silver_limine))]
use boot::PAGE_TABLES;
#[cfg(silver_limine)]
use limine_boot::PAGE_TABLES;

#[cfg(silver_limine)]
use crate::limine::MODULE_REQUEST;
use interrupts::{halt_forever, install_user_tables, kbd_pop, ps2_init, rdmsr, wrmsr};
use syscall::enter_ring3;

use cpu::{CpuInfo, cpu_info, cpu_name, enable_simd};
use pci::pci_scan;
use serial::{inb, outb, putc, serial_init, write_hex, write_str, write_u64};

#[cfg(silver_limine)]
#[derive(Clone, Copy)]
struct RootfsModule {
    base: usize,
    size: usize,
    files: u32,
    bytes: u64,
}

#[cfg(silver_limine)]
static mut ROOTFS_MODULE: Option<RootfsModule> = None;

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
// already covers 0..2 GiB; userspace receives dedicated pool pages below), BSS tails
// are zeroed, and control enters `e_entry` in ring3 with the program
// argument in `rdi`. There is no per-process address space yet — this is
// the single-task loader the scheduler stage will replace.
// ---------------------------------------------------------------------------

static USER_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/uart_driver.elf"));

/// Physical backing for the loaded user image: an aligned 16 MiB window.
/// The ELF links at 0x4000_0000, which identity-maps onto the PCI hole
/// above low RAM — so the loader remaps that chunk's PDPT entry to this
/// pool (in real DRAM) and copies segments relative to the window base.
#[repr(C, align(2097152))]
struct UserImagePool([u8; 24 * 2097152]);
static mut USER_IMAGE_POOL: UserImagePool = UserImagePool([0; 24 * 2097152]);

/// Dedicated physical backing for the user stack. It is separate from all
/// kernel stacks and data, so its user mapping cannot expose kernel memory.
#[repr(C, align(2097152))]
struct UserStackPool([u8; 2097152]);
static mut USER_STACK_POOL: UserStackPool = UserStackPool([0; 2097152]);

const USER_IMAGE_VA: u64 = 0x4000_0000;
const INTERP_IMAGE_VA: u64 = 0x4100_0000;
const USER_STACK_VA: u64 = 0x4300_0000;
const USER_STACK_TOP: u64 = USER_STACK_VA + 0x20_0000;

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

#[cfg(silver_limine)]
fn rootfs_virtual_to_physical(address: u64) -> u64 {
    let response = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(crate::limine::EXECUTABLE_ADDRESS_REQUEST.response)) };
    if response == 0 { return address; }
    let mapping = unsafe { &*(response as *const crate::limine::ExecutableAddressResponse) };
    address.wrapping_sub(mapping.virtual_base).wrapping_add(mapping.physical_base)
}

#[cfg(silver_limine)]
fn limine_hhdm() -> Option<u64> {
    let response = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(crate::limine::HHDM_REQUEST.response)) };
    if response == 0 { return None; }
    Some(unsafe { (*(response as *const crate::limine::HhdmResponse)).offset })
}

#[cfg(silver_limine)]
fn active_cr3() -> u64 {
    let value: u64;
    unsafe { core::arch::asm!("mov {}, cr3", out(reg) value, options(nomem, nostack, preserves_flags)); }
    value & !0xfff
}

#[cfg(silver_limine)]
fn map_active_user_2m(virtual_address: u64, physical_address: u64) -> Result<(), &'static str> {
    let hhdm = limine_hhdm().ok_or("HHDM response unavailable")?;
    let root = (hhdm + active_cr3()) as *mut u64;
    let pml4_index = ((virtual_address >> 39) & 0x1ff) as usize;
    let pdpt_index = ((virtual_address >> 30) & 0x1ff) as usize;
    let pd_index = ((virtual_address >> 21) & 0x1ff) as usize;
    let pml4e = unsafe { core::ptr::read_volatile(root.add(pml4_index)) };
    if pml4e & 1 == 0 { return Err("active PML4 entry missing"); }
    // Limine's identity/HHDM mappings are supervisor-only. User mappings
    // require U/S at every level, not merely the leaf 2 MiB PDE.
    unsafe { core::ptr::write_volatile(root.add(pml4_index), pml4e | 4 | 2 | 1); }
    let pdpt = (hhdm + (pml4e & !0xfff)) as *mut u64;
    let pdpte = unsafe { core::ptr::read_volatile(pdpt.add(pdpt_index)) };
    if pdpte & 1 == 0 { return Err("active PDPT entry missing"); }
    if pdpte & (1 << 7) != 0 { return Err("active PDPT uses 1 GiB page"); }
    unsafe { core::ptr::write_volatile(pdpt.add(pdpt_index), pdpte | 4 | 2 | 1); }
    let pd = (hhdm + (pdpte & !0xfff)) as *mut u64;
    unsafe {
        core::ptr::write_volatile(pd.add(pd_index), (physical_address & !0x1f_ffff) | 0x87);
        core::arch::asm!("invlpg [{address}]", address = in(reg) virtual_address, options(nostack, preserves_flags));
    }
    Ok(())
}

/// Loads `USER_ELF`; on success returns its entry point and every PT_LOAD
/// segment has been copied/zeroed into the pool window and made
/// user-accessible.
static mut LINUX_BRK_CUR: u64 = 0;
static mut LINUX_MMAP_CUR: u64 = 0;
static mut LINUX_WINDOW_END: u64 = 0;

fn load_elf_image(elf: &[u8]) -> Result<(u64, u64, u64), &'static str> {
    #[derive(Clone, Copy)]
    struct Seg {
        offset: usize,
        vaddr: u64,
        filesz: usize,
        memsz: usize,
    }
    if elf.is_empty() {
        return Err("empty ELF image");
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
    let linked_base = min_va & !0x1F_FFFFu64;
    let window_base = if linked_base == 0 { USER_IMAGE_VA } else { linked_base };
    if linked_base != 0 && window_base != USER_IMAGE_VA {
        return Err("stage5 ELF must be linked in the reserved 0x40000000 image window");
    }
    if max_va - linked_base > 0x10_00000 {
        return Err("ELF wider than the 16 MiB pool window");
    }
    // Keep the entire identity map supervisor-only. Userspace gets two
    // dedicated physical large pages: one for the image and one for stack.
    let pool_virt = core::ptr::addr_of_mut!(USER_IMAGE_POOL) as u64;
    let pool_phys = rootfs_virtual_to_physical(pool_virt);
    let stack_phys = core::ptr::addr_of_mut!(USER_STACK_POOL) as u64;
    #[cfg(not(silver_limine))]
    let tables = core::ptr::addr_of_mut!(PAGE_TABLES) as *mut u64;
    unsafe {
        // PDPT[1] addresses the prebuilt PD covering 1..2 GiB.
        #[cfg(not(silver_limine))]
        let pdpt_entry = tables.add(512 + 1);
        #[cfg(not(silver_limine))]
        core::ptr::write_volatile(pdpt_entry, core::ptr::read_volatile(pdpt_entry) | 7);
        #[cfg(not(silver_limine))]
        for index in 0..24usize {
            core::ptr::write_volatile(tables.add(1024 + index), pool_phys + (index as u64 * 0x20_0000) | 0x87);
        }
        #[cfg(not(silver_limine))]
        core::ptr::write_volatile(tables.add(1048), stack_phys | 0x87);
    }
    #[cfg(silver_limine)]
    for index in 0..8usize {
        map_active_user_2m(USER_IMAGE_VA + index as u64 * 0x20_0000, pool_phys + index as u64 * 0x20_0000)?;
    }
    #[cfg(silver_limine)]
    map_active_user_2m(USER_STACK_VA, rootfs_virtual_to_physical(core::ptr::addr_of_mut!(USER_STACK_POOL) as u64))?;
    // Evict the old identity translations for the two reserved user VAs.
    unsafe {
        core::arch::asm!("invlpg [{a}]", a = in(reg) window_base, options(nostack, preserves_flags));
        core::arch::asm!("invlpg [{a}]", a = in(reg) USER_STACK_VA, options(nostack, preserves_flags));
    }
    for seg in &segs[..count] {
        #[cfg(silver_limine)]
        let dest = (limine_hhdm().ok_or("HHDM response unavailable")? + pool_phys + (seg.vaddr - linked_base)) as *mut u8;
        #[cfg(not(silver_limine))]
        let dest = (pool_phys + (seg.vaddr - linked_base)) as *mut u8;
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
        core::ptr::write(core::ptr::addr_of_mut!(LINUX_WINDOW_END), USER_STACK_VA);
    }
    let relocation = USER_IMAGE_VA.wrapping_sub(linked_base);
    Ok((entry.wrapping_add(relocation), phdr_va.wrapping_add(relocation), phnum as u64))
}

fn load_user_elf() -> Result<(u64, u64, u64), &'static str> {
    load_elf_image(USER_ELF)
}

#[cfg(silver_limine)]
fn map_dynamic_elf(elf: &[u8], target_base: u64) -> Result<(u64, u64, u64), &'static str> {
    if elf.len() < 64 || &elf[..4] != b"\x7fELF" || elf[4] != 2 || elf[5] != 1 {
        return Err("rootfs ELF header invalid");
    }
    let entry = elf_u64(elf, 24).ok_or("rootfs ELF entry missing")?;
    let phoff = elf_u64(elf, 32).ok_or("rootfs ELF phoff missing")? as usize;
    let phentsize = elf_u16(elf, 54).ok_or("rootfs ELF phentsize missing")? as usize;
    let phnum = elf_u16(elf, 56).ok_or("rootfs ELF phnum missing")? as usize;
    let mut min_va = u64::MAX;
    let mut max_va = 0u64;
    let mut phdr_va = 0u64;
    for i in 0..phnum {
        let off = phoff.checked_add(i.checked_mul(phentsize).ok_or("phdr overflow")?).ok_or("phdr overflow")?;
        let kind = elf_u32(elf, off).ok_or("rootfs phdr truncated")?;
        if kind == 6 && phoff >= elf_u64(elf, off + 8).unwrap_or(u64::MAX) as usize {
            phdr_va = elf_u64(elf, off + 16).unwrap_or(0) + (phoff as u64 - elf_u64(elf, off + 8).unwrap_or(0));
        }
        if kind != 1 { continue; }
        let vaddr = elf_u64(elf, off + 16).ok_or("rootfs LOAD vaddr missing")?;
        let offset = elf_u64(elf, off + 8).ok_or("rootfs LOAD offset missing")? as usize;
        let filesz = elf_u64(elf, off + 32).ok_or("rootfs LOAD filesz missing")? as usize;
        let memsz = elf_u64(elf, off + 40).ok_or("rootfs LOAD memsz missing")? as usize;
        if memsz < filesz || offset.checked_add(filesz).ok_or("rootfs file overflow")? > elf.len() {
            return Err("rootfs LOAD range invalid");
        }
        min_va = min_va.min(vaddr);
        max_va = max_va.max(vaddr.checked_add(memsz as u64).ok_or("rootfs VA overflow")?);
        if phoff >= offset && phoff < offset + filesz {
            phdr_va = vaddr + (phoff - offset) as u64;
        }
    }
    if min_va == u64::MAX { return Err("rootfs ELF has no LOAD segments"); }
    let linked_base = min_va & !0x1f_ffff;
    let span = max_va.checked_sub(linked_base).ok_or("rootfs ELF span invalid")?;
    if span > 0x8_00000 || target_base < USER_IMAGE_VA || target_base >= USER_STACK_VA {
        return Err("rootfs ELF does not fit user window");
    }
    if target_base == INTERP_IMAGE_VA {
        let aligned_base = min_va & !0x1f_ffff;
        if linked_base != aligned_base { return Err("interpreter base alignment mismatch"); }
    }
    let pool_virt = core::ptr::addr_of_mut!(USER_IMAGE_POOL) as u64;
    let pool_phys = rootfs_virtual_to_physical(pool_virt);
    let first_page = ((target_base - USER_IMAGE_VA) / 0x20_0000) as usize;
    let page_count = ((span + 0x1f_ffff) / 0x20_0000) as usize;
    if first_page.checked_add(page_count).unwrap_or(usize::MAX) > 24 { return Err("rootfs ELF page window exhausted"); }
    for index in 0..page_count {
        map_active_user_2m(
            target_base + index as u64 * 0x20_0000,
            pool_phys + (first_page + index) as u64 * 0x20_0000,
        )?;
    }
    let copy_base = limine_hhdm().ok_or("HHDM response unavailable")? + pool_phys
        + first_page as u64 * 0x20_0000;
    unsafe {
        for i in 0..phnum {
            let off = phoff + i * phentsize;
            if elf_u32(elf, off).unwrap_or(0) != 1 { continue; }
            let vaddr = elf_u64(elf, off + 16).unwrap_or(0);
            let offset = elf_u64(elf, off + 8).unwrap_or(0) as usize;
            let filesz = elf_u64(elf, off + 32).unwrap_or(0) as usize;
            let memsz = elf_u64(elf, off + 40).unwrap_or(0) as usize;
            let dest = (copy_base + (vaddr - linked_base)) as *mut u8;
            core::ptr::copy_nonoverlapping(elf.as_ptr().add(offset), dest, filesz);
            if memsz > filesz { core::ptr::write_bytes(dest.add(filesz), 0, memsz - filesz); }
        }
    }
    Ok((entry.wrapping_add(target_base).wrapping_sub(linked_base), phdr_va.wrapping_add(target_base).wrapping_sub(linked_base), phnum as u64))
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
    linux_initial_sp_with_base(phdr_va, phnum, entry, 0)
}

fn linux_initial_sp_with_base(phdr_va: u64, phnum: u64, entry: u64, interp_base: u64) -> u64 {
    let top = USER_STACK_TOP;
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
        3, phdr_va, 4, 56, 5, phnum, 6, 4096, 7, interp_base, 9, entry, // AT_PHDR/PHENT/PHNUM/PAGESZ/BASE/ENTRY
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
    #[cfg(silver_limine)]
    {
        write_str("paging=Limine active CR3=");
        let cr3: u64;
        unsafe { core::arch::asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags)); }
        write_hex(cr3);
        unsafe {
            let response = core::ptr::read_volatile(core::ptr::addr_of!(crate::limine::EXECUTABLE_ADDRESS_REQUEST.response));
            if response != 0 {
                let address = &*(response as *const crate::limine::ExecutableAddressResponse);
                write_str(" image_phys="); write_hex(address.physical_base);
                write_str(" image_virt="); write_hex(address.virtual_base);
            }
        }
        write_str("\r\n");
    }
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
    #[cfg(silver_limine)]
    report_limine_rootfs_module();

    shell(&cpu, multiboot_info);
}


#[cfg(silver_limine)]
fn report_limine_rootfs_module() {
    unsafe {
        let response = core::ptr::read_volatile(core::ptr::addr_of!(MODULE_REQUEST.response));
        if response == 0 {
            write_str("rootfs=Limine module response unavailable\r\n");
            return;
        }
        let response = &*(response as *const crate::limine::ModuleResponse);
        if response.module_count == 0 || response.modules == 0 {
            write_str("rootfs=Limine module missing\r\n");
            return;
        }
        let file_ptr = core::ptr::read_volatile(response.modules as *const usize);
        if file_ptr == 0 {
            write_str("rootfs=Limine module pointer missing\r\n");
            return;
        }
        let file = &*(file_ptr as *const crate::limine::LimineFile);
        write_str("rootfs=Limine module loaded bytes=");
        write_u64(file.size);
        write_str(" address=");
        write_hex(file.address as u64);
        let module = RootfsModule {
            base: file.address,
            size: file.size as usize,
            files: 0,
            bytes: 0,
        };
        let indexed = index_rootfs_tar(module);
        if indexed.files == 0 {
            write_str(" format=invalid\r\n");
            return;
        }
        core::ptr::write(core::ptr::addr_of_mut!(ROOTFS_MODULE), Some(indexed));
        write_str(" format=tar files=");
        write_u64(indexed.files as u64);
        write_str(" payload_bytes=");
        write_u64(indexed.bytes);
        write_str(" (read-only lookup mounted)\r\n");
    }
}

#[cfg(silver_limine)]
fn tar_octal(bytes: &[u8]) -> Option<u64> {
    let mut value = 0u64;
    let mut saw = false;
    for byte in bytes {
        if *byte == 0 || *byte == b' ' {
            if saw { break; } else { continue; }
        }
        if !(b'0'..=b'7').contains(byte) { return None; }
        value = value.checked_mul(8)?.checked_add((byte - b'0') as u64)?;
        saw = true;
    }
    if saw { Some(value) } else { Some(0) }
}

#[cfg(silver_limine)]
fn tar_name_matches(header: &[u8], path: &[u8]) -> bool {
    let name = &header[..100];
    let mut end = 0;
    while end < name.len() && name[end] != 0 { end += 1; }
    let name = &name[..end];
    (name == path) || (name.strip_prefix(b"./").unwrap_or(name) == path)
}

#[cfg(silver_limine)]
fn tar_type(header: &[u8]) -> u8 {
    if header[156] == 0 { b'0' } else { header[156] }
}

#[cfg(silver_limine)]
fn rootfs_lookup(path: &[u8]) -> Option<&'static [u8]> {
    let module = unsafe { core::ptr::read(core::ptr::addr_of!(ROOTFS_MODULE))? };
    let mut offset = 0usize;
    let mut pax_path: Option<[u8; 100]> = None;
    while offset.checked_add(512)? <= module.size {
        let header = unsafe { core::slice::from_raw_parts((module.base + offset) as *const u8, 512) };
        if header.iter().all(|byte| *byte == 0) { return None; }
        let size = tar_octal(&header[124..136])? as usize;
        let data_offset = offset.checked_add(512)?;
        if data_offset.checked_add(size)? > module.size { return None; }
        if tar_type(header) == b'x' {
            let data = unsafe { core::slice::from_raw_parts((module.base + data_offset) as *const u8, size) };
            let mut cursor = 0usize;
            while cursor < data.len() {
                let end = data[cursor..].iter().position(|byte| *byte == b'\n')? + cursor;
                let record = &data[cursor..end];
                let space = record.iter().position(|byte| *byte == b' ')?;
                let length = core::str::from_utf8(&record[..space]).ok()?.parse::<usize>().ok()?;
                if length > data.len() - cursor { return None; }
                let value = &data[cursor + space + 1..cursor + length - 1];
                if let Some(value) = value.strip_prefix(b"path=") {
                    let mut path_buf = [0u8; 100];
                    let length = value.len().min(path_buf.len());
                    path_buf[..length].copy_from_slice(&value[..length]);
                    pax_path = Some(path_buf);
                }
                cursor += length;
            }
            offset = data_offset.checked_add((size + 511) & !511)?;
            continue;
        }
        let path_matches = if let Some(path_buf) = pax_path.take() {
            let end = path_buf.iter().position(|byte| *byte == 0).unwrap_or(path_buf.len());
            path_buf[..end].strip_prefix(b"./").unwrap_or(&path_buf[..end]) == path
        } else {
            tar_name_matches(header, path)
        };
        if path_matches
            && (tar_type(header) == b'0' || tar_type(header) == b'\0' || tar_type(header) == b'2')
        {
            return Some(unsafe { core::slice::from_raw_parts((module.base + data_offset) as *const u8, size) });
        }
        offset = data_offset.checked_add((size + 511) & !511)?;
    }
    None
}

#[cfg(silver_limine)]
fn index_rootfs_tar(mut module: RootfsModule) -> RootfsModule {
    let mut offset = 0usize;
    while offset.checked_add(512).is_some_and(|end| end <= module.size) {
        let header = unsafe { core::slice::from_raw_parts((module.base + offset) as *const u8, 512) };
        if header.iter().all(|byte| *byte == 0) { break; }
        let Some(size) = tar_octal(&header[124..136]) else { break; };
        let Some(data_offset) = offset.checked_add(512) else { break; };
        let Some(end) = data_offset.checked_add(size as usize) else { break; };
        if end > module.size { break; }
        // PAX/global metadata and directory records are valid tar entries,
        // but are not rootfs files consumed by the Linux personality.
        if tar_type(header) == b'0' || tar_type(header) == b'\0' || tar_type(header) == b'2' {
            module.files += 1;
            module.bytes += size;
        }
        offset = end.saturating_add((size as usize + 511) & !511);
    }
    module
}

#[cfg(silver_limine)]
fn report_rootfs_lookup() {
    for (path, label) in [
        (b"sbin/init".as_slice(), "init"),
        (b"sbin/openrc".as_slice(), "openrc"),
        (b"lib/ld-musl-x86_64.so.1".as_slice(), "musl-loader"),
        (b"etc/werewolf-profile".as_slice(), "profile"),
    ] {
        write_str("rootfs ");
        write_str(label);
        write_str("=");
        match rootfs_lookup(path) {
            Some(data) => write_u64(data.len() as u64),
            None => write_str("missing"),
        }
        write_str(" bytes\r\n");
    }
}

#[cfg(silver_limine)]
fn run_rootfs_init() {
    let Some(init) = rootfs_lookup(b"sbin/init") else {
        write_str("rootfs-init: /sbin/init missing\r\n");
        return;
    };
    // Alpine's init is normally a symlink to BusyBox. The tar lookup returns
    // the symlink's empty payload, so resolve the known target explicitly.
    if init.len() >= 4 && &init[..4] == b"\x7fELF" {
        write_str("rootfs-init: direct ELF init is not yet selected\r\n");
        return;
    }
    let Some(busybox) = rootfs_lookup(b"bin/busybox") else {
        let Some(static_busybox) = rootfs_lookup(b"sbin/init.static") else {
            write_str("rootfs-init: BusyBox target missing\r\n");
            return;
        };
        run_static_rootfs_elf(static_busybox);
        return;
    };
    if busybox.len() < 64 {
        write_str("rootfs-init: BusyBox ELF truncated\r\n");
        return;
    }
    let phoff = elf_u64(busybox, 32).unwrap_or(0) as usize;
    let phentsize = elf_u16(busybox, 54).unwrap_or(0) as usize;
    let phnum = elf_u16(busybox, 56).unwrap_or(0) as usize;
    for i in 0..phnum {
        let off = phoff.saturating_add(i.saturating_mul(phentsize));
        if elf_u32(busybox, off).unwrap_or(0) == 3 {
            write_str("rootfs-init: dynamic BusyBox requires musl PT_INTERP; using init.static\r\n");
            if let Some(static_busybox) = rootfs_lookup(b"sbin/init.static") {
                run_static_rootfs_elf(static_busybox);
            }
            return;
        }
    }
    match load_elf_image(busybox) {
        Ok((entry, _, _)) => {
            write_str("rootfs-init: entering static BusyBox entry=");
            write_hex(entry);
            write_str("\r\n");
            enter_ring3(entry, 0, true, 0);
        }
        Err(why) => {
            write_str("rootfs-init: ");
            write_str(why);
            write_str("\r\n");
        }
    }
}

#[cfg(silver_limine)]
fn run_static_rootfs_elf(elf: &[u8]) {
    if elf.len() < 64 || &elf[..4] != b"\x7fELF" {
        write_str("rootfs-init: static fallback is not ELF\r\n");
        return;
    }
    let phoff = elf_u64(elf, 32).unwrap_or(0) as usize;
    let phentsize = elf_u16(elf, 54).unwrap_or(0) as usize;
    let phnum = elf_u16(elf, 56).unwrap_or(0) as usize;
    for i in 0..phnum {
        let off = phoff.saturating_add(i.saturating_mul(phentsize));
        if elf_u32(elf, off).unwrap_or(0) == 3 {
            write_str("rootfs-init: static fallback unexpectedly has PT_INTERP\r\n");
            return;
        }
    }
    match load_elf_image(elf) {
        Ok((entry, _, _)) => {
            write_str("rootfs-init: entering static BusyBox entry=");
            write_hex(entry);
            write_str("\r\n");
            enter_ring3(entry, 0, true, 0);
        }
        Err(why) => {
            write_str("rootfs-init: ");
            write_str(why);
            write_str("\r\n");
        }
    }
}

#[cfg(silver_limine)]
fn run_dynamic_rootfs_init() {
    let Some(program) = rootfs_lookup(b"bin/busybox") else {
        write_str("rootfs-dynamic: /bin/busybox missing\r\n");
        return;
    };
    let Some(loader) = rootfs_lookup(b"lib/ld-musl-x86_64.so.1") else {
        write_str("rootfs-dynamic: musl loader missing\r\n");
        return;
    };
    let Ok((program_entry, program_phdr, program_phnum)) = map_dynamic_elf(program, USER_IMAGE_VA) else {
        write_str("rootfs-dynamic: BusyBox mapping failed\r\n");
        return;
    };
    let Ok((loader_entry, _, _)) = map_dynamic_elf(loader, INTERP_IMAGE_VA) else {
        write_str("rootfs-dynamic: musl loader mapping failed\r\n");
        return;
    };
    write_str("rootfs-dynamic: probe loader code=");
    unsafe {
        let pool_virt = core::ptr::addr_of!(USER_IMAGE_POOL) as u64;
        let pool_phys = rootfs_virtual_to_physical(pool_virt);
        write_str("src="); write_hex(loader.get(0).copied().unwrap_or(0) as u64);
        write_str(" virt="); write_hex(pool_virt);
        write_str(" phys="); write_hex(pool_phys);
        write_str(" virtdata="); write_hex(core::ptr::read_volatile(pool_virt as *const u64));
        let hhdm_rsp = core::ptr::read_volatile(core::ptr::addr_of!(crate::limine::HHDM_REQUEST.response));
        if hhdm_rsp != 0 {
            let hhdm = (*(hhdm_rsp as *const crate::limine::HhdmResponse)).offset;
            write_str(" physdata="); write_hex(core::ptr::read_volatile((hhdm + pool_phys) as *const u64));
        }
        let loader_word = core::ptr::read_volatile(loader_entry as *const u64);
        write_str(" entry="); write_hex(loader_word);
        write_str(" entry_bytes=");
        let program_word = core::ptr::read_volatile(program_entry as *const u64);
        write_hex(program_word);
        write_str("\r\n");
    }
    // The dynamic path does not use load_elf_image, so initialize the Linux
    // heap state explicitly before ld-musl issues brk/mmap during relocation.
    unsafe {
        core::ptr::write(core::ptr::addr_of_mut!(LINUX_BRK_CUR), 0x4200_0000);
        core::ptr::write(core::ptr::addr_of_mut!(LINUX_MMAP_CUR), 0x4200_0000);
        core::ptr::write(core::ptr::addr_of_mut!(LINUX_WINDOW_END), USER_STACK_VA);
    }
    // This path bypasses the legacy embedded ELF loader, so install the
    // dedicated stack mapping explicitly before writing argc/auxv.
    let stack_phys = rootfs_virtual_to_physical(core::ptr::addr_of_mut!(USER_STACK_POOL) as u64);
    if let Err(why) = map_active_user_2m(USER_STACK_VA, stack_phys) {
        write_str("rootfs-dynamic: stack mapping failed: ");
        write_str(why);
        write_str("\r\n");
        return;
    }
    let stack_top = USER_STACK_TOP - 0x100;
    unsafe {
        let hhdm = match limine_hhdm() { Some(value) => value, None => { write_str("rootfs-dynamic: missing HHDM\r\n"); return; } };
        let stack_alias = (hhdm + stack_phys + 0x20_0000 - 0x200) as *mut u64;
        write_str("rootfs-dynamic: stack mapped pte probe at "); write_hex(stack_top); write_str("\r\n");
        core::ptr::write_volatile(stack_alias, 0x51_51_51_51);
    }
    write_str("rootfs-dynamic: musl entry=");
    write_hex(loader_entry);
    write_str(" program entry=");
    write_hex(program_entry);
    write_str("\r\n");
    let stack = linux_initial_sp_with_base(program_phdr, program_phnum, program_entry, INTERP_IMAGE_VA);
    unsafe {
        let argc = core::ptr::read_volatile(stack as *const u64);
        write_str("rootfs-dynamic: initial argc="); write_u64(argc);
        write_str(" sp="); write_hex(stack); write_str("\r\n");
    }
    enter_ring3(loader_entry, 0, true, stack);
}

/// Limine enters the kernel in 64-bit mode with its own stack after filling
/// the protocol responses. The existing initialization is reusable; a zero
/// Multiboot pointer selects the non-Multiboot memory-report path.
#[no_mangle]
pub extern "C" fn limine_entry() -> ! {
    kmain(0)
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
                write_str("commands: help, arch, cpu, mem, pci, rootfs, runelf, linuxrun, reboot, poweroff\r\n");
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
            "rootfs" => {
                #[cfg(silver_limine)]
                report_rootfs_lookup();
                #[cfg(not(silver_limine))]
                write_str("rootfs: only available on Limine PC image\r\n");
            }
            "rootfs-init" => {
                #[cfg(silver_limine)]
                run_rootfs_init();
                #[cfg(not(silver_limine))]
                write_str("rootfs-init: only available on Limine PC image\r\n");
            }
            "rootfs-dynamic" => {
                #[cfg(silver_limine)]
                run_dynamic_rootfs_init();
                #[cfg(not(silver_limine))]
                write_str("rootfs-dynamic: only available on Limine PC image\r\n");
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
