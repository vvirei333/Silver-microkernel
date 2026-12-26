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

/// Legacy Multiboot remains allocation-free until that boot protocol exposes
/// a trustworthy usable-memory map.  The Limine path has a bounded allocator
/// backed by its type-0 memory-map ranges (`heap.rs`).
#[cfg(not(silver_limine))]
struct NullAlloc;
#[cfg(not(silver_limine))]
unsafe impl core::alloc::GlobalAlloc for NullAlloc {
    unsafe fn alloc(&self, _layout: core::alloc::Layout) -> *mut u8 {
        core::ptr::null_mut()
    }
    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: core::alloc::Layout) {}
}

#[cfg(not(silver_limine))]
#[global_allocator]
static GLOBAL: NullAlloc = NullAlloc;

/// Shared architecture/form-factor detection (same file the AArch64 lib
/// compiles). Only its `const` surface is used here, so no allocator is
/// needed in this freestanding image.
#[path = "../../../kernel/platform/arch.rs"]
#[allow(dead_code)]
mod arch;

mod acpi;
#[cfg(silver_limine)]
mod aspace;
#[cfg(not(silver_limine))]
mod boot;
mod cpu;
#[cfg(silver_limine)]
mod heap;
mod interrupts;
mod limine;
#[cfg(silver_limine)]
mod limine_boot;
mod pci;
mod pci_broker;
#[cfg(silver_limine)]
mod physmem;
#[cfg(silver_limine)]
mod ramfs;
mod serial;
mod storage;
mod syscall;
#[cfg(silver_limine)]
mod tasks;
mod virtio;

#[cfg(not(silver_limine))]
use boot::PAGE_TABLES;
#[cfg(silver_limine)]
use limine_boot::PAGE_TABLES;

#[cfg(silver_limine)]
use crate::limine::MODULE_REQUEST;
use interrupts::{halt_forever, install_user_tables, kbd_pop, ps2_init, rdmsr, wrmsr};
use syscall::enter_ring3;

use cpu::{cpu_info, cpu_name, enable_simd, CpuInfo};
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
    Some((unsafe { core::ptr::read_volatile(base.add(1)) }, unsafe {
        core::ptr::read_volatile(base.add(2))
    }))
}

// ELF64 loader for x86_64 userspace images (stage 5).
//
// silverd is the first x86 userspace task. Howler remains embedded as a
// recovery console payload and is selected only when init cannot start.
// Segments are copied into the identity map at their link VAs (the map
// already covers 0..2 GiB; userspace receives dedicated pool pages below), BSS tails
// are zeroed, and control enters `e_entry` in ring3 with the program
// argument in `rdi`. There is no per-process address space yet — this is
// the single-task loader the scheduler stage will replace.
// ---------------------------------------------------------------------------

static INIT_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/silverd.elf"));
static HOWLER_ELF: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/howler.elf"));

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
    Some(u64::from_le_bytes([
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
    ]))
}

#[cfg(silver_limine)]
fn rootfs_virtual_to_physical(address: u64) -> u64 {
    let response = unsafe {
        core::ptr::read_volatile(core::ptr::addr_of!(
            crate::limine::EXECUTABLE_ADDRESS_REQUEST.response
        ))
    };
    if response == 0 {
        return address;
    }
    let mapping = unsafe { &*(response as *const crate::limine::ExecutableAddressResponse) };
    address
        .wrapping_sub(mapping.virtual_base)
        .wrapping_add(mapping.physical_base)
}

#[cfg(silver_limine)]
pub(crate) fn limine_hhdm() -> Option<u64> {
    let response = unsafe {
        core::ptr::read_volatile(core::ptr::addr_of!(crate::limine::HHDM_REQUEST.response))
    };
    if response == 0 {
        return None;
    }
    Some(unsafe { (*(response as *const crate::limine::HhdmResponse)).offset })
}

#[cfg(silver_limine)]
fn active_cr3() -> u64 {
    let value: u64;
    unsafe {
        core::arch::asm!("mov {}, cr3", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    value & !0xfff
}

/// Supervisor-only PCI MMIO window, with up to 512 independent 2 MiB mappings.
/// Limine's HHDM does not promise mappings for PCI BARs above 4 GiB.
#[cfg(silver_limine)]
const PCI_MMIO_VA: u64 = 0xffff_9000_0000_0000;

#[cfg(silver_limine)]
#[repr(C, align(4096))]
struct PciMmioTables {
    pdpt: [u64; 512],
    pd: [u64; 512],
}

#[cfg(silver_limine)]
static mut PCI_MMIO_TABLES: PciMmioTables = PciMmioTables {
    pdpt: [0; 512],
    pd: [0; 512],
};

#[cfg(silver_limine)]
pub(crate) fn map_pci_mmio_2m(physical_address: u64) -> Result<u64, &'static str> {
    if physical_address & 0x1f_ffff != 0 {
        return Err("PCI MMIO BAR is not 2 MiB aligned");
    }
    let hhdm = limine_hhdm().ok_or("HHDM response unavailable")?;
    let root = (hhdm + active_cr3()) as *mut u64;
    let pml4_index = ((PCI_MMIO_VA >> 39) & 0x1ff) as usize;
    let pdpt_index = ((PCI_MMIO_VA >> 30) & 0x1ff) as usize;
    let first_pd_index = ((PCI_MMIO_VA >> 21) & 0x1ff) as usize;
    let (pdpt_phys, pd_phys) = unsafe {
        (
            rootfs_virtual_to_physical(core::ptr::addr_of!(PCI_MMIO_TABLES.pdpt) as u64),
            rootfs_virtual_to_physical(core::ptr::addr_of!(PCI_MMIO_TABLES.pd) as u64),
        )
    };
    unsafe {
        let pml4e = core::ptr::read_volatile(root.add(pml4_index));
        if pml4e & 1 != 0 && (pml4e & !0xfff) != pdpt_phys {
            return Err("PCI MMIO PML4 slot already in use");
        }
        core::ptr::write_volatile(root.add(pml4_index), pdpt_phys | 0x3);
        let pdpt = (hhdm + pdpt_phys) as *mut u64;
        let pdpte = core::ptr::read_volatile(pdpt.add(pdpt_index));
        if pdpte & 1 != 0 && (pdpte & !0xfff) != pd_phys {
            return Err("PCI MMIO PDPT slot already in use");
        }
        core::ptr::write_volatile(pdpt.add(pdpt_index), pd_phys | 0x3);
        let pd = (hhdm + pd_phys) as *mut u64;
        let mut slot = None;
        for offset in 0..512usize {
            let index = (first_pd_index + offset) & 0x1ff;
            let current = core::ptr::read_volatile(pd.add(index));
            if current & 1 != 0 && (current & !0x1f_ffff) == physical_address {
                slot = Some(index);
                break;
            }
            if current & 1 == 0 && slot.is_none() {
                slot = Some(index);
            }
        }
        let index = slot.ok_or("PCI MMIO window exhausted")?;
        let current = core::ptr::read_volatile(pd.add(index));
        let virtual_address = PCI_MMIO_VA + ((index - first_pd_index) & 0x1ff) as u64 * 0x20_0000;
        // Present, writable, cache-disable, write-through, 2 MiB page.
        if current & 1 == 0 {
            core::ptr::write_volatile(pd.add(index), physical_address | 0x9b);
            core::arch::asm!("invlpg [{address}]", address = in(reg) virtual_address, options(nostack, preserves_flags));
        }
        return Ok(virtual_address);
    }
}

#[cfg(silver_limine)]
fn map_active_user_2m(virtual_address: u64, physical_address: u64) -> Result<(), &'static str> {
    let hhdm = limine_hhdm().ok_or("HHDM response unavailable")?;
    let root = (hhdm + active_cr3()) as *mut u64;
    let pml4_index = ((virtual_address >> 39) & 0x1ff) as usize;
    let pdpt_index = ((virtual_address >> 30) & 0x1ff) as usize;
    let pd_index = ((virtual_address >> 21) & 0x1ff) as usize;
    let pml4e = unsafe { core::ptr::read_volatile(root.add(pml4_index)) };
    if pml4e & 1 == 0 {
        return Err("active PML4 entry missing");
    }
    // Limine's identity/HHDM mappings are supervisor-only. User mappings
    // require U/S at every level, not merely the leaf 2 MiB PDE.
    unsafe {
        core::ptr::write_volatile(root.add(pml4_index), pml4e | 4 | 2 | 1);
    }
    let pdpt = (hhdm + (pml4e & !0xfff)) as *mut u64;
    let pdpte = unsafe { core::ptr::read_volatile(pdpt.add(pdpt_index)) };
    if pdpte & 1 == 0 {
        return Err("active PDPT entry missing");
    }
    if pdpte & (1 << 7) != 0 {
        return Err("active PDPT uses 1 GiB page");
    }
    unsafe {
        core::ptr::write_volatile(pdpt.add(pdpt_index), pdpte | 4 | 2 | 1);
    }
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
pub(crate) const LINUX_EXEC_HANDOFF: u64 = 0xfeed_face_cafe_babe;
#[no_mangle]
pub(crate) static mut LINUX_EXEC_RIP: u64 = 0;
#[no_mangle]
pub(crate) static mut LINUX_EXEC_RSP: u64 = 0;
#[no_mangle]
pub(crate) static mut LINUX_LOADER_ENTRY: u64 = 0;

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
        let file_end = seg
            .offset
            .checked_add(seg.filesz)
            .ok_or("file range overflow")?;
        let va_end = seg
            .vaddr
            .checked_add(seg.memsz as u64)
            .ok_or("VA range overflow")?;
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
    let window_base = if linked_base == 0 {
        USER_IMAGE_VA
    } else {
        linked_base
    };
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
            core::ptr::write_volatile(
                tables.add(1024 + index),
                pool_phys + (index as u64 * 0x20_0000) | 0x87,
            );
        }
        #[cfg(not(silver_limine))]
        core::ptr::write_volatile(tables.add(1048), stack_phys | 0x87);
    }
    #[cfg(silver_limine)]
    for index in 0..8usize {
        map_active_user_2m(
            USER_IMAGE_VA + index as u64 * 0x20_0000,
            pool_phys + index as u64 * 0x20_0000,
        )?;
    }
    #[cfg(silver_limine)]
    map_active_user_2m(
        USER_STACK_VA,
        rootfs_virtual_to_physical(core::ptr::addr_of_mut!(USER_STACK_POOL) as u64),
    )?;
    // Evict the old identity translations for the two reserved user VAs.
    unsafe {
        core::arch::asm!("invlpg [{a}]", a = in(reg) window_base, options(nostack, preserves_flags));
        core::arch::asm!("invlpg [{a}]", a = in(reg) USER_STACK_VA, options(nostack, preserves_flags));
    }
    for seg in &segs[..count] {
        #[cfg(silver_limine)]
        let dest = (limine_hhdm().ok_or("HHDM response unavailable")?
            + pool_phys
            + (seg.vaddr - linked_base)) as *mut u8;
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
    Ok((
        entry.wrapping_add(relocation),
        phdr_va.wrapping_add(relocation),
        phnum as u64,
    ))
}

fn load_user_elf() -> Result<(u64, u64, u64), &'static str> {
    load_elf_image(INIT_ELF)
}

fn load_howler_elf() -> Result<(u64, u64, u64), &'static str> {
    load_elf_image(HOWLER_ELF)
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
        let off = phoff
            .checked_add(i.checked_mul(phentsize).ok_or("phdr overflow")?)
            .ok_or("phdr overflow")?;
        let kind = elf_u32(elf, off).ok_or("rootfs phdr truncated")?;
        if kind == 6 && phoff >= elf_u64(elf, off + 8).unwrap_or(u64::MAX) as usize {
            phdr_va = elf_u64(elf, off + 16).unwrap_or(0)
                + (phoff as u64 - elf_u64(elf, off + 8).unwrap_or(0));
        }
        if kind != 1 {
            continue;
        }
        let vaddr = elf_u64(elf, off + 16).ok_or("rootfs LOAD vaddr missing")?;
        let offset = elf_u64(elf, off + 8).ok_or("rootfs LOAD offset missing")? as usize;
        let filesz = elf_u64(elf, off + 32).ok_or("rootfs LOAD filesz missing")? as usize;
        let memsz = elf_u64(elf, off + 40).ok_or("rootfs LOAD memsz missing")? as usize;
        if memsz < filesz || offset.checked_add(filesz).ok_or("rootfs file overflow")? > elf.len() {
            return Err("rootfs LOAD range invalid");
        }
        min_va = min_va.min(vaddr);
        max_va = max_va.max(
            vaddr
                .checked_add(memsz as u64)
                .ok_or("rootfs VA overflow")?,
        );
        if phoff >= offset && phoff < offset + filesz {
            phdr_va = vaddr + (phoff - offset) as u64;
        }
    }
    if min_va == u64::MAX {
        return Err("rootfs ELF has no LOAD segments");
    }
    let linked_base = min_va & !0x1f_ffff;
    let span = max_va
        .checked_sub(linked_base)
        .ok_or("rootfs ELF span invalid")?;
    if span > 0x8_00000 || target_base < USER_IMAGE_VA || target_base >= USER_STACK_VA {
        return Err("rootfs ELF does not fit user window");
    }
    if target_base == INTERP_IMAGE_VA {
        let aligned_base = min_va & !0x1f_ffff;
        if linked_base != aligned_base {
            return Err("interpreter base alignment mismatch");
        }
    }
    let pool_virt = core::ptr::addr_of_mut!(USER_IMAGE_POOL) as u64;
    let pool_phys = rootfs_virtual_to_physical(pool_virt);
    let first_page = ((target_base - USER_IMAGE_VA) / 0x20_0000) as usize;
    let page_count = ((span + 0x1f_ffff) / 0x20_0000) as usize;
    if first_page.checked_add(page_count).unwrap_or(usize::MAX) > 24 {
        return Err("rootfs ELF page window exhausted");
    }
    for index in 0..page_count {
        map_active_user_2m(
            target_base + index as u64 * 0x20_0000,
            pool_phys + (first_page + index) as u64 * 0x20_0000,
        )?;
    }
    let copy_base = limine_hhdm().ok_or("HHDM response unavailable")?
        + pool_phys
        + first_page as u64 * 0x20_0000;
    unsafe {
        for i in 0..phnum {
            let off = phoff + i * phentsize;
            if elf_u32(elf, off).unwrap_or(0) != 1 {
                continue;
            }
            let vaddr = elf_u64(elf, off + 16).unwrap_or(0);
            let offset = elf_u64(elf, off + 8).unwrap_or(0) as usize;
            let filesz = elf_u64(elf, off + 32).unwrap_or(0) as usize;
            let memsz = elf_u64(elf, off + 40).unwrap_or(0) as usize;
            let dest = (copy_base + (vaddr - linked_base)) as *mut u8;
            core::ptr::copy_nonoverlapping(elf.as_ptr().add(offset), dest, filesz);
            if memsz > filesz {
                core::ptr::write_bytes(dest.add(filesz), 0, memsz - filesz);
            }
        }
    }
    Ok((
        entry.wrapping_add(target_base).wrapping_sub(linked_base),
        phdr_va.wrapping_add(target_base).wrapping_sub(linked_base),
        phnum as u64,
    ))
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
            match load_howler_elf() {
                Ok((entry, _, _)) => {
                    write_str("userspace: starting Howler recovery entry=");
                    write_hex(entry);
                    write_str("\r\n");
                    enter_ring3(entry, 0, false, 0)
                }
                Err(_) => {}
            }
        }
    }
}

/// Starts the x86 Linux personality from the Alpine-like Limine module. The
/// early silverd handoff is non-returning when the personality is available.
pub(crate) fn run_linux_personality() -> ! {
    #[cfg(silver_limine)]
    {
        run_dynamic_rootfs_init();
        write_str("linux-personality: returned unexpectedly\r\n");
    }
    #[cfg(not(silver_limine))]
    write_str("linux-personality: Limine rootfs unavailable\r\n");
    halt_forever()
}

/// Build the Linux `_start` initial stack (argc/argv/envp/auxv) at the
/// top of the user stack buffer and return its SP. Strings and the
/// AT_RANDOM bytes sit above the words; SP is 16-byte aligned.
fn linux_initial_sp(phdr_va: u64, phnum: u64, entry: u64) -> u64 {
    linux_initial_sp_with_base(phdr_va, phnum, entry, 0, b"linuxrun")
}

fn linux_initial_sp_with_base(
    phdr_va: u64,
    phnum: u64,
    entry: u64,
    interp_base: u64,
    argv0: &[u8],
) -> u64 {
    let top = USER_STACK_TOP;
    let argv0_ptr = top - 16;
    let random_ptr = top - 32;
    unsafe {
        for (i, &b) in argv0.iter().chain(core::iter::once(&0)).enumerate() {
            core::ptr::write_volatile((argv0_ptr as *mut u8).add(i), b);
        }
        for i in 0..16u64 {
            core::ptr::write_volatile((random_ptr as *mut u8).add(i as usize), (i * 37 + 11) as u8);
        }
    }
    let words: [u64; 34] = [
        1,
        argv0_ptr,
        0,
        0, // argc, argv[0], NULL, envp terminator
        3,
        phdr_va,
        4,
        56,
        5,
        phnum,
        6,
        4096,
        7,
        interp_base,
        9,
        entry, // AT_PHDR/PHENT/PHNUM/PAGESZ/BASE/ENTRY
        11,
        1000,
        12,
        1000,
        13,
        1000,
        14,
        1000, // UID/GID/EUID/EGID
        16,
        0,
        17,
        100, // HWCAP, CLKTCK
        25,
        random_ptr,
        31,
        argv0_ptr, // AT_RANDOM, AT_EXECFN
        0,
        0, // AT_NULL
    ];
    let used_words = words.len();
    let mut sp = top - 128 - (used_words as u64) * 8;
    sp &= !0xF;
    for (i, &w) in words[..used_words].iter().enumerate() {
        unsafe { core::ptr::write_volatile((sp as *mut u64).add(i), w) };
    }
    sp
}

#[cfg(silver_limine)]
pub(crate) fn linux_execve(path: &[u8]) -> bool {
    if path != b"/sbin/openrc" {
        return false;
    }
    let Some(program) = linux_rootfs_file(path) else {
        return false;
    };
    let Ok((entry, phdr, phnum)) = map_dynamic_elf(program, USER_IMAGE_VA) else {
        return false;
    };
    // execve starts a fresh interpreter instance. Reusing the loader image
    // that initialized the previous BusyBox task leaves its dynamic-linker
    // state initialized and skips relocation of the new executable's PLT/GOT.
    let Some(loader) = linux_rootfs_file(b"/lib/ld-musl-x86_64.so.1") else {
        return false;
    };
    let Ok((loader_entry, _, _)) = map_dynamic_elf(loader, INTERP_IMAGE_VA) else {
        return false;
    };
    unsafe {
        core::ptr::write(core::ptr::addr_of_mut!(LINUX_LOADER_ENTRY), loader_entry);
    }
    let stack = linux_initial_sp_with_base(phdr, phnum, entry, INTERP_IMAGE_VA, path);
    unsafe {
        core::ptr::write(core::ptr::addr_of_mut!(LINUX_EXEC_RIP), loader_entry);
        core::ptr::write(core::ptr::addr_of_mut!(LINUX_EXEC_RSP), stack);
    }
    write_str("[linux] exec handoff ");
    for &byte in path {
        putc(byte);
    }
    write_str(" loader=");
    write_hex(loader_entry);
    write_str(" entry=");
    write_hex(entry);
    write_str(" phdr=");
    write_hex(phdr);
    write_str(" sp=");
    write_hex(stack);
    write_str("\r\n");
    true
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

#[cfg(silver_limine)]
fn aspace_probe_elf() -> [u8; 0x110] {
    let mut image = [0u8; 0x110];
    image[0..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
    image[16..18].copy_from_slice(&2u16.to_le_bytes());
    image[18..20].copy_from_slice(&62u16.to_le_bytes());
    image[20..24].copy_from_slice(&1u32.to_le_bytes());
    image[24..32].copy_from_slice(&0x4000_1000u64.to_le_bytes());
    image[32..40].copy_from_slice(&64u64.to_le_bytes());
    image[52..54].copy_from_slice(&64u16.to_le_bytes());
    image[54..56].copy_from_slice(&56u16.to_le_bytes());
    image[56..58].copy_from_slice(&2u16.to_le_bytes());

    let first = 64;
    image[first..first + 4].copy_from_slice(&1u32.to_le_bytes());
    image[first + 4..first + 8].copy_from_slice(&5u32.to_le_bytes());
    image[first + 8..first + 16].copy_from_slice(&0x100u64.to_le_bytes());
    image[first + 16..first + 24].copy_from_slice(&0x4000_1000u64.to_le_bytes());
    image[first + 32..first + 40].copy_from_slice(&8u64.to_le_bytes());
    image[first + 40..first + 48].copy_from_slice(&8u64.to_le_bytes());
    image[first + 48..first + 56].copy_from_slice(&1u64.to_le_bytes());

    let second = first + 56;
    image[second..second + 4].copy_from_slice(&1u32.to_le_bytes());
    image[second + 4..second + 8].copy_from_slice(&6u32.to_le_bytes());
    image[second + 8..second + 16].copy_from_slice(&0x108u64.to_le_bytes());
    image[second + 16..second + 24].copy_from_slice(&0x4000_2000u64.to_le_bytes());
    image[second + 32..second + 40].copy_from_slice(&4u64.to_le_bytes());
    image[second + 40..second + 48].copy_from_slice(&8u64.to_le_bytes());
    image[second + 48..second + 56].copy_from_slice(&1u64.to_le_bytes());

    image[0x100..0x108].copy_from_slice(b"EXECSEG!");
    image[0x108..0x10c].copy_from_slice(b"DATA");
    image
}

#[no_mangle]
pub extern "C" fn kmain(multiboot_info: u64) -> ! {
    serial_init();
    let nx_enabled = cpu::enable_nx();
    write_str("nx=");
    write_str(if nx_enabled {
        "enabled\r\n"
    } else {
        "unavailable\r\n"
    });
    #[cfg(silver_limine)]
    {
        match unsafe { heap::initialize_from_limine() } {
            Ok((physical, bytes)) => {
                write_str("heap=ready phys=");
                write_hex(physical);
                write_str(" bytes=");
                write_u64(bytes as u64);
                if let Some(free) = heap::GLOBAL.free_bytes() {
                    write_str(" free=");
                    write_u64(free as u64);
                }
                write_str("\r\n");
                match unsafe { physmem::initialize_from_limine(physical, bytes) } {
                    Ok((regions, total_pages)) => {
                        write_str("physmem=ready regions=");
                        write_u64(regions as u64);
                        write_str(" pages=");
                        write_u64(total_pages);
                        if let Some(page) = physmem::allocate_page() {
                            let hhdm = limine_hhdm().unwrap_or(0);
                            let alias = (hhdm + page) as *mut u64;
                            unsafe { core::ptr::write_volatile(alias, 0x5349_4c56_4552_5047) };
                            let valid =
                                unsafe { core::ptr::read_volatile(alias) == 0x5349_4c56_4552_5047 };
                            let returned = physmem::free_page(page);
                            let reused = physmem::allocate_page();
                            let recycled = reused == Some(page);
                            if let Some(reused_page) = reused {
                                let _ = physmem::free_page(reused_page);
                            }
                            write_str(" probe=");
                            write_str(if valid && returned && recycled {
                                "alloc-map-free-reuse-ok"
                            } else {
                                "failed"
                            });
                            write_str(" first=");
                            write_hex(page);
                            if let Some((_, free_pages, recycled)) = physmem::stats() {
                                write_str(" free_pages=");
                                write_u64(free_pages);
                                write_str(" recycled=");
                                write_u64(recycled as u64);
                            }
                        } else {
                            write_str(" probe=no-free-page");
                        }
                        write_str("\r\n");
                    }
                    Err(reason) => {
                        write_str("physmem=unavailable reason=");
                        write_str(reason);
                        write_str("\r\n");
                    }
                }
            }
            Err(reason) => {
                write_str("heap=unavailable reason=");
                write_str(reason);
                write_str("\r\n");
            }
        }
        match aspace::AddressSpace::new_empty_user() {
            Ok(mut space) => {
                let elf = aspace_probe_elf();
                match space.load_elf64(&elf) {
                    Ok(loaded) => {
                        let code_va = 0x4000_1000u64;
                        let data_va = 0x4000_2000u64;
                        let code_phys = space.user_page_physical(code_va).ok().flatten();
                        let data_phys = space.user_page_physical(data_va).ok().flatten();
                        let code_flags = space.user_page_flags(code_va).ok().flatten();
                        let data_flags = space.user_page_flags(data_va).ok().flatten();
                        let hhdm = limine_hhdm().unwrap_or(0);
                        let code_ok = code_phys.map(|physical| unsafe {
                            core::slice::from_raw_parts((hhdm + physical) as *const u8, 8)
                                == b"EXECSEG!"
                        }) == Some(true);
                        let data_bss_ok = data_phys.map(|physical| unsafe {
                            let page = (hhdm + physical) as *const u8;
                            core::slice::from_raw_parts(page, 4) == b"DATA"
                                && core::slice::from_raw_parts(page.add(4), 4) == [0; 4]
                        }) == Some(true);
                        let stack_empty = space.user_page_physical(0x4300_0000) == Ok(None);
                        if code_ok
                            && data_bss_ok
                            && stack_empty
                            && code_flags
                                == Some(aspace::UserPageFlags {
                                    writable: false,
                                    executable: true,
                                })
                            && data_flags
                                == Some(aspace::UserPageFlags {
                                    writable: true,
                                    executable: false,
                                })
                            && loaded.mapped_pages == 2
                        {
                            let original = active_cr3();
                            unsafe { space.activate() };
                            let switched = active_cr3() == space.root_physical();
                            let user_data = data_va as *mut u64;
                            unsafe { core::ptr::write_volatile(user_data, 0x5553_4552_5041_4745) };
                            let user_readback = unsafe {
                                core::ptr::read_volatile(user_data) == 0x5553_4552_5041_4745
                            };
                            write_str("aspace=active root=");
                            write_hex(active_cr3());
                            unsafe {
                                core::arch::asm!(
                                    "mov cr3, {}",
                                    in(reg) original,
                                    options(nostack, preserves_flags)
                                );
                            }
                            let code_unmapped = space.unmap_user_page(code_va).is_ok();
                            let data_unmapped = space.unmap_user_page(data_va).is_ok();
                            let released = space.release().is_ok();
                            write_str(" elf-entry=");
                            write_hex(loaded.entry);
                            write_str(" elf-segments=");
                            write_u64(loaded.load_segments as u64);
                            write_str(" elf-pages=");
                            write_u64(loaded.mapped_pages as u64);
                            write_str(" aspace-probe=");
                            write_str(
                                if switched
                                    && user_readback
                                    && code_unmapped
                                    && data_unmapped
                                    && released
                                {
                                    "elf-load-segment-bss-user-access-release-ok"
                                } else {
                                    "failed"
                                },
                            );
                            write_str("\r\n");
                        } else {
                            write_str("aspace-probe=elf-content-check-failed\r\n");
                            let _ = space.release();
                        }
                    }
                    Err(reason) => {
                        write_str("aspace-probe=elf-load-failed reason=");
                        write_str(reason);
                        write_str("\r\n");
                        let _ = space.release();
                    }
                }
            }
            Err(reason) => {
                write_str("aspace=unavailable reason=");
                write_str(reason);
                write_str("\r\n");
            }
        }
        write_str("paging=Limine active CR3=");
        let cr3: u64;
        unsafe {
            core::arch::asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack, preserves_flags));
        }
        write_hex(cr3);
        unsafe {
            let response = core::ptr::read_volatile(core::ptr::addr_of!(
                crate::limine::EXECUTABLE_ADDRESS_REQUEST.response
            ));
            if response != 0 {
                let address = &*(response as *const crate::limine::ExecutableAddressResponse);
                write_str(" image_phys=");
                write_hex(address.physical_base);
                write_str(" image_virt=");
                write_hex(address.virtual_base);
            }
        }
        write_str("\r\n");
        report_limine_platform();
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

    pci_broker::reset();
    pci_scan();
    pci_broker::report();
    virtio::discover();
    storage::boot_mount_and_probe();

    #[cfg(silver_limine)]
    match limine_boot_mode() {
        LimineBootMode::AlpineInit => {
            write_str("boot-mode=alpine-init (Limine module)\r\n");
            run_linux_personality();
        }
        LimineBootMode::Recovery => {
            write_str("boot-mode=recovery-shell\r\n");
            shell(&cpu, multiboot_info);
        }
        LimineBootMode::Silver => {
            write_str("boot-mode=silver-init\r\n");
        }
    }

    // Start the embedded native userspace console service after kernel storage
    // is ready. The in-kernel shell is retained strictly as a recovery path
    // when the user ELF is absent or cannot be loaded.
    write_str("userspace: starting silverd init\r\n");
    // The build script selects silverd as the init ELF. If it cannot be
    // loaded, fall back to the embedded Howler ELF for recovery console use.
    run_user_elf();
    write_str("userspace: init unavailable; entering recovery shell\r\n");

    shell(&cpu, multiboot_info);
}

#[cfg(silver_limine)]
#[derive(Clone, Copy)]
enum LimineBootMode {
    Silver,
    AlpineInit,
    Recovery,
}

#[cfg(silver_limine)]
fn limine_cmdline_has(token: &[u8]) -> bool {
    let response = unsafe {
        core::ptr::read_volatile(core::ptr::addr_of!(
            crate::limine::EXECUTABLE_CMDLINE_REQUEST.response
        ))
    };
    if response == 0 {
        return false;
    }
    let command_line = unsafe {
        core::ptr::read_volatile(core::ptr::addr_of!(
            (*(response as *const crate::limine::ExecutableCmdlineResponse)).cmdline
        ))
    };
    if command_line == 0 || token.is_empty() || token.len() > 255 {
        return false;
    }

    let mut buffer = [0u8; 256];
    let mut length = 0usize;
    while length < buffer.len() {
        let byte = unsafe { core::ptr::read_volatile((command_line as *const u8).add(length)) };
        if byte == 0 {
            break;
        }
        buffer[length] = byte;
        length += 1;
    }
    if length == buffer.len() {
        return false;
    }
    buffer[..length]
        .split(|byte| *byte == b' ' || *byte == b'\t')
        .any(|field| field == token)
}

#[cfg(silver_limine)]
fn limine_boot_mode() -> LimineBootMode {
    if limine_cmdline_has(b"werewolf.mode=alpine-init") {
        LimineBootMode::AlpineInit
    } else if limine_cmdline_has(b"werewolf.mode=recovery") {
        LimineBootMode::Recovery
    } else {
        LimineBootMode::Silver
    }
}

#[cfg(silver_limine)]
fn report_limine_platform() {
    unsafe {
        let framebuffer_response = core::ptr::read_volatile(core::ptr::addr_of!(
            crate::limine::FRAMEBUFFER_REQUEST.response
        ));
        if framebuffer_response == 0 {
            write_str("gop=unavailable\r\n");
        } else {
            let response = &*(framebuffer_response as *const crate::limine::FramebufferResponse);
            if response.framebuffer_count == 0 || response.framebuffers == 0 {
                write_str("gop=unavailable\r\n");
            } else {
                let framebuffer = &*(core::ptr::read_volatile(response.framebuffers as *const usize)
                    as *const crate::limine::Framebuffer);
                write_str("gop=ready address=");
                write_hex(framebuffer.address as u64);
                write_str(" size=");
                write_u64(framebuffer.pitch.saturating_mul(framebuffer.height));
                write_str(" mode=");
                write_u64(framebuffer.width);
                putc(b'x');
                write_u64(framebuffer.height);
                write_str(" pitch=");
                write_u64(framebuffer.pitch);
                write_str(" bpp=");
                write_u64(framebuffer.bpp as u64);
                write_str("\r\n");
                draw_gop_probe(framebuffer);
            }
        }

        let rsdp_response =
            core::ptr::read_volatile(core::ptr::addr_of!(crate::limine::RSDP_REQUEST.response));
        if rsdp_response == 0 {
            write_str("acpi=unavailable\r\n");
        } else {
            let response = &*(rsdp_response as *const crate::limine::RsdpResponse);
            write_str("acpi=rsdp address=");
            write_hex(response.address as u64);
            write_str("\r\n");
            crate::acpi::report(response.address as u64);
        }

        let memmap_response =
            core::ptr::read_volatile(core::ptr::addr_of!(crate::limine::MEMMAP_REQUEST.response));
        if memmap_response == 0 {
            write_str("memory=Limine map unavailable\r\n");
            return;
        }
        let response = &*(memmap_response as *const crate::limine::MemmapResponse);
        write_str("memory=Limine entries=");
        write_u64(response.entry_count);
        write_str("\r\n");
        let mut total_usable = 0u64;
        let entries = response.entries as *const usize;
        for index in 0..response.entry_count as usize {
            let entry_ptr = core::ptr::read_volatile(entries.add(index));
            if entry_ptr == 0 {
                continue;
            }
            let entry = &*(entry_ptr as *const crate::limine::MemmapEntry);
            write_str("memory[");
            write_u64(index as u64);
            write_str("] base=");
            write_hex(entry.base);
            write_str(" len=");
            write_hex(entry.length);
            write_str(" kind=");
            write_u64(entry.kind);
            write_str("\r\n");
            // Limine type 0 is usable RAM.
            if entry.kind == 0 {
                total_usable = total_usable.saturating_add(entry.length);
            }
        }
        write_str("memory=usable_bytes=");
        write_u64(total_usable);
        write_str("\r\n");
    }
}

/// Paint a small colour bar using the real Limine GOP framebuffer as a
/// boot-time format/mapping check. This leaves the rest of the mode untouched.
#[cfg(silver_limine)]
fn draw_gop_probe(framebuffer: &crate::limine::Framebuffer) {
    if framebuffer.bpp != 32
        || framebuffer.address == 0
        || framebuffer.width == 0
        || framebuffer.pitch < framebuffer.width * 4
        || framebuffer.height == 0
    {
        write_str("gop-probe=unsupported-format\r\n");
        return;
    }
    let masks = [
        (framebuffer.red_mask_size, framebuffer.red_mask_shift),
        (framebuffer.green_mask_size, framebuffer.green_mask_shift),
        (framebuffer.blue_mask_size, framebuffer.blue_mask_shift),
    ];
    if masks.iter().any(|(size, shift)| {
        *size == 0 || *size > 8 || *shift >= 32 || *size as u16 + *shift as u16 > 32
    }) {
        write_str("gop-probe=invalid-channel-mask\r\n");
        return;
    }
    let colors = [
        (255u8, 0u8, 0u8),
        (0, 255, 0),
        (0, 0, 255),
        (255, 255, 255),
        (255, 255, 0),
        (0, 255, 255),
        (255, 0, 255),
        (32, 32, 32),
    ];
    let height = framebuffer.height.min(48) as usize;
    let width = framebuffer.width as usize;
    let pitch = framebuffer.pitch as usize;
    let pixels = framebuffer.address as *mut u8;
    for y in 0..height {
        for x in 0..width {
            let (r, g, b) = colors[(x * colors.len() / width).min(colors.len() - 1)];
            let values = [r, g, b];
            let mut pixel = 0u32;
            for i in 0..3 {
                let bits = masks[i].0 as u32;
                let max = (1u32 << bits) - 1;
                pixel |= ((values[i] as u32 * max / 255) << masks[i].1) & (max << masks[i].1);
            }
            unsafe {
                core::ptr::write_volatile(pixels.add(y * pitch + x * 4) as *mut u32, pixel);
            }
        }
    }
    write_str("gop-probe=drawn 8-colour-bars\r\n");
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
            if saw {
                break;
            } else {
                continue;
            }
        }
        if !(b'0'..=b'7').contains(byte) {
            return None;
        }
        value = value.checked_mul(8)?.checked_add((byte - b'0') as u64)?;
        saw = true;
    }
    if saw {
        Some(value)
    } else {
        Some(0)
    }
}

#[cfg(silver_limine)]
fn tar_name_matches(header: &[u8], path: &[u8]) -> bool {
    let name = &header[..100];
    let mut end = 0;
    while end < name.len() && name[end] != 0 {
        end += 1;
    }
    let name = &name[..end];
    (name == path) || (name.strip_prefix(b"./").unwrap_or(name) == path)
}

#[cfg(silver_limine)]
fn tar_type(header: &[u8]) -> u8 {
    if header[156] == 0 {
        b'0'
    } else {
        header[156]
    }
}

#[cfg(silver_limine)]
fn rootfs_lookup(path: &[u8]) -> Option<&'static [u8]> {
    let module = unsafe { core::ptr::read(core::ptr::addr_of!(ROOTFS_MODULE))? };
    let mut offset = 0usize;
    let mut pax_path: Option<[u8; 100]> = None;
    while offset.checked_add(512)? <= module.size {
        let header =
            unsafe { core::slice::from_raw_parts((module.base + offset) as *const u8, 512) };
        if header.iter().all(|byte| *byte == 0) {
            return None;
        }
        let size = tar_octal(&header[124..136])? as usize;
        let data_offset = offset.checked_add(512)?;
        if data_offset.checked_add(size)? > module.size {
            return None;
        }
        if tar_type(header) == b'x' {
            let data = unsafe {
                core::slice::from_raw_parts((module.base + data_offset) as *const u8, size)
            };
            let mut cursor = 0usize;
            while cursor < data.len() {
                let end = data[cursor..].iter().position(|byte| *byte == b'\n')? + cursor;
                let record = &data[cursor..end];
                let space = record.iter().position(|byte| *byte == b' ')?;
                let length = core::str::from_utf8(&record[..space])
                    .ok()?
                    .parse::<usize>()
                    .ok()?;
                if length > data.len() - cursor {
                    return None;
                }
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
            let end = path_buf
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(path_buf.len());
            path_buf[..end]
                .strip_prefix(b"./")
                .unwrap_or(&path_buf[..end])
                == path
        } else {
            tar_name_matches(header, path)
        };
        if path_matches
            && (tar_type(header) == b'0' || tar_type(header) == b'\0' || tar_type(header) == b'2')
        {
            return Some(unsafe {
                core::slice::from_raw_parts((module.base + data_offset) as *const u8, size)
            });
        }
        offset = data_offset.checked_add((size + 511) & !511)?;
    }
    None
}

#[cfg(silver_limine)]
pub(crate) fn linux_rootfs_file(path: &[u8]) -> Option<&'static [u8]> {
    let path = path.strip_prefix(b"/").unwrap_or(path);
    if path.is_empty() || path.split(|byte| *byte == b'/').any(|part| part == b"..") {
        return None;
    }
    rootfs_lookup(path)
}

#[cfg(silver_limine)]
fn tar_field_end(field: &[u8]) -> usize {
    field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len())
}

#[cfg(silver_limine)]
fn tar_header_path(header: &[u8], out: &mut [u8; 256]) -> Option<usize> {
    let name = &header[..100];
    let name = &name[..tar_field_end(name)];
    let prefix = &header[345..500];
    let prefix = &prefix[..tar_field_end(prefix)];
    let mut len = 0usize;
    if !prefix.is_empty() {
        if prefix.len() + 1 + name.len() > out.len() {
            return None;
        }
        out[..prefix.len()].copy_from_slice(prefix);
        len = prefix.len();
        out[len] = b'/';
        len += 1;
    }
    if len + name.len() > out.len() {
        return None;
    }
    out[len..len + name.len()].copy_from_slice(name);
    len += name.len();
    let normalized = out[..len].strip_prefix(b"./").unwrap_or(&out[..len]);
    if normalized.len() != len {
        out.copy_within(2..len, 0);
        len -= 2;
    }
    if len != 0 && out[len - 1] == b'/' {
        len -= 1;
    }
    Some(len)
}

#[cfg(silver_limine)]
pub(crate) fn linux_rootfs_is_dir(path: &[u8]) -> bool {
    let Some(module) = (unsafe { core::ptr::read(core::ptr::addr_of!(ROOTFS_MODULE)) }) else {
        return false;
    };
    let path = path.strip_prefix(b"/").unwrap_or(path);
    let path = path.strip_suffix(b"/").unwrap_or(path);
    if path.is_empty() {
        return true;
    }
    let mut offset = 0usize;
    let mut candidate = [0u8; 256];
    while offset
        .checked_add(512)
        .is_some_and(|end| end <= module.size)
    {
        let header =
            unsafe { core::slice::from_raw_parts((module.base + offset) as *const u8, 512) };
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        let Some(size) = tar_octal(&header[124..136]).map(|size| size as usize) else {
            return false;
        };
        let data_offset = offset + 512;
        let Some(end) = data_offset.checked_add(size) else {
            return false;
        };
        if end > module.size {
            return false;
        }
        if tar_type(header) != b'x' {
            if let Some(len) = tar_header_path(header, &mut candidate) {
                if candidate[..len] == *path
                    || (candidate[..len].starts_with(path)
                        && candidate.get(path.len()) == Some(&b'/'))
                {
                    return true;
                }
            }
        }
        let Some(next) = data_offset.checked_add((size + 511) & !511) else {
            return false;
        };
        offset = next;
    }
    false
}

#[cfg(silver_limine)]
fn index_rootfs_tar(mut module: RootfsModule) -> RootfsModule {
    let mut offset = 0usize;
    while offset
        .checked_add(512)
        .is_some_and(|end| end <= module.size)
    {
        let header =
            unsafe { core::slice::from_raw_parts((module.base + offset) as *const u8, 512) };
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        let Some(size) = tar_octal(&header[124..136]) else {
            break;
        };
        let Some(data_offset) = offset.checked_add(512) else {
            break;
        };
        let Some(end) = data_offset.checked_add(size as usize) else {
            break;
        };
        if end > module.size {
            break;
        }
        // PAX/global metadata and directory records are valid tar entries,
        // but are not rootfs files consumed by the Linux personality.
        if tar_type(header) == b'0' || tar_type(header) == b'\0' || tar_type(header) == b'2' {
            module.files += 1;
            module.bytes += size;
        }
        // `data_offset` already points immediately after the 512-byte
        // header. Advance by the padded payload length from there; adding
        // it to `end` skips an extra header for every tar member.
        offset = data_offset.saturating_add((size as usize + 511) & !511);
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
            write_str(
                "rootfs-init: dynamic BusyBox requires musl PT_INTERP; using init.static\r\n",
            );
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
    let Ok((program_entry, program_phdr, program_phnum)) = map_dynamic_elf(program, USER_IMAGE_VA)
    else {
        write_str("rootfs-dynamic: BusyBox mapping failed\r\n");
        return;
    };
    let Ok((loader_entry, _, _)) = map_dynamic_elf(loader, INTERP_IMAGE_VA) else {
        write_str("rootfs-dynamic: musl loader mapping failed\r\n");
        return;
    };
    // musl's allocator and relocation path issue brk/mmap before the
    // executable starts. The Linux shim uses the 0x42000000..0x43000000
    // arena, so map every 2 MiB backing slot in the user image pool now.
    let pool_phys = rootfs_virtual_to_physical(core::ptr::addr_of_mut!(USER_IMAGE_POOL) as u64);
    for page in 0..24usize {
        if let Err(why) = map_active_user_2m(
            USER_IMAGE_VA + page as u64 * 0x20_0000,
            pool_phys + page as u64 * 0x20_0000,
        ) {
            write_str("rootfs-dynamic: arena mapping failed: ");
            write_str(why);
            write_str("\r\n");
            return;
        }
    }
    write_str("rootfs-dynamic: probe loader code=");
    unsafe {
        let pool_virt = core::ptr::addr_of!(USER_IMAGE_POOL) as u64;
        let pool_phys = rootfs_virtual_to_physical(pool_virt);
        write_str("src=");
        write_hex(loader.get(0).copied().unwrap_or(0) as u64);
        write_str(" virt=");
        write_hex(pool_virt);
        write_str(" phys=");
        write_hex(pool_phys);
        write_str(" virtdata=");
        write_hex(core::ptr::read_volatile(pool_virt as *const u64));
        let hhdm_rsp =
            core::ptr::read_volatile(core::ptr::addr_of!(crate::limine::HHDM_REQUEST.response));
        if hhdm_rsp != 0 {
            let hhdm = (*(hhdm_rsp as *const crate::limine::HhdmResponse)).offset;
            write_str(" physdata=");
            write_hex(core::ptr::read_volatile((hhdm + pool_phys) as *const u64));
        }
        let loader_word = core::ptr::read_volatile(loader_entry as *const u64);
        write_str(" entry=");
        write_hex(loader_word);
        write_str(" entry_bytes=");
        let program_word = core::ptr::read_volatile(program_entry as *const u64);
        write_hex(program_word);
        write_str("\r\n");
    }
    // The dynamic path does not use load_elf_image, so initialize the Linux
    // heap state explicitly before ld-musl issues brk/mmap during relocation.
    unsafe {
        core::ptr::write(core::ptr::addr_of_mut!(LINUX_BRK_CUR), 0x4200_0000);
        // Keep anonymous mmap allocations above the initial brk arena. The
        // previous shared base let musl's first mmap overwrite its heap.
        core::ptr::write(core::ptr::addr_of_mut!(LINUX_MMAP_CUR), 0x4210_0000);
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
        let hhdm = match limine_hhdm() {
            Some(value) => value,
            None => {
                write_str("rootfs-dynamic: missing HHDM\r\n");
                return;
            }
        };
        let stack_alias = (hhdm + stack_phys + 0x20_0000 - 0x200) as *mut u64;
        write_str("rootfs-dynamic: stack mapped pte probe at ");
        write_hex(stack_top);
        write_str("\r\n");
        core::ptr::write_volatile(stack_alias, 0x51_51_51_51);
    }
    write_str("rootfs-dynamic: musl entry=");
    write_hex(loader_entry);
    unsafe {
        core::ptr::write(core::ptr::addr_of_mut!(LINUX_LOADER_ENTRY), loader_entry);
    }
    write_str(" program entry=");
    write_hex(program_entry);
    write_str("\r\n");
    let stack = linux_initial_sp_with_base(
        program_phdr,
        program_phnum,
        program_entry,
        INTERP_IMAGE_VA,
        b"/sbin/init",
    );
    unsafe {
        let argc = core::ptr::read_volatile(stack as *const u64);
        write_str("rootfs-dynamic: initial argc=");
        write_u64(argc);
        write_str(" sp=");
        write_hex(stack);
        write_str("\r\n");
        // musl's early bootstrap reads the thread pointer before issuing
        // arch_prctl(ARCH_SET_FS); give that access a mapped per-task area.
        wrmsr(0xC000_0100, USER_STACK_TOP - 0x1000);
        write_str("rootfs-dynamic: fsbase=");
        write_hex(rdmsr(0xC000_0100));
        write_str("\r\n");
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
        if let Some(path) = command.trim().strip_prefix("sfs-cat ") {
            let mut offset = 0u64;
            let mut buffer = [0u8; 128];
            loop {
                match storage::read_path_range(path.as_bytes(), offset, &mut buffer) {
                    Some(0) => break,
                    Some(count) => {
                        for &byte in &buffer[..count] {
                            putc(byte);
                        }
                        offset += count as u64;
                    }
                    None => {
                        write_str("sfs-cat: path/read error\r\n");
                        break;
                    }
                }
            }
            write_str("\r\n");
            continue;
        }
        if let Some(path) = command.trim().strip_prefix("sfs-stat ") {
            match storage::metadata(path.as_bytes()) {
                Some(meta) => {
                    write_str("inode=");
                    write_u64(meta.inode as u64);
                    write_str(" type=");
                    write_str(match meta.kind {
                        1 => "file",
                        2 => "directory",
                        3 => "symlink",
                        _ => "unknown",
                    });
                    write_str(" size=");
                    write_u64(meta.size as u64);
                    write_str("\r\n");
                }
                None => write_str("sfs-stat: path/read error\r\n"),
            }
            continue;
        }
        if let Some(path) = command.trim().strip_prefix("sfs-ls ") {
            match storage::for_each_dir_entry(path.as_bytes(), |name, inode, kind| {
                write_str(match kind {
                    1 => "file ",
                    2 => "dir  ",
                    3 => "link ",
                    _ => "???? ",
                });
                write_str("inode=");
                write_u64(inode as u64);
                write_str(" ");
                for &byte in name {
                    putc(if byte.is_ascii_graphic() || byte == b' ' {
                        byte
                    } else {
                        b'?'
                    });
                }
                write_str("\r\n");
            }) {
                Some(count) => {
                    write_str("entries=");
                    write_u64(count as u64);
                    write_str("\r\n");
                }
                None => write_str("sfs-ls: path/read error\r\n"),
            }
            continue;
        }
        match command.trim() {
            "help" => {
                write_str("commands: help, arch, cpu, mem, pci, rootfs, sfs-ls /path, sfs-stat /path, sfs-cat /path, runelf, linuxrun, reboot, poweroff\r\n");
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
                    write_str(if cpu.amd_feature_edx & (1 << 20) != 0 {
                        "yes"
                    } else {
                        "no"
                    });
                    write_str(" svm=");
                    write_str(if cpu.amd_feature_edx & (1 << 2) != 0 {
                        "yes"
                    } else {
                        "no"
                    });
                    write_str(" syscall=");
                    write_str(if cpu.amd_feature_edx & (1 << 11) != 0 {
                        "yes"
                    } else {
                        "no"
                    });
                    write_str("\r\n");
                }
            }
            "pci" => {
                pci_scan();
            }
            "pci-broker" => {
                pci_broker::report();
            }
            "pci-broker-test" => {
                let _ = pci_broker::self_test();
            }
            "virtio" => {
                virtio::discover();
            }
            "virtio-init" => {
                virtio::transport_init();
            }
            "virtio-capacity" => {
                virtio::report_capacity();
            }
            "sfs-probe" => {
                virtio::probe_sfs();
            }
            "sfs-root" => {
                virtio::probe_sfs_root();
            }
            "sfs-metadata" => {
                virtio::probe_sfs_metadata();
            }
            "sfs-file" => {
                virtio::probe_sfs_file();
            }
            "virtio-read" => {
                virtio::read_sector_zero();
            }
            "virtio-write" => {
                virtio::write_sector_zero();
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
