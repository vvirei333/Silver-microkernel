//! A private x86_64 page-table root with a cleared user image window.
//!
//! Kernel and HHDM top-level mappings stay shared. The PML4 and the lower
//! tables that cover the reserved user window are private, so later loaders
//! can populate one address space without changing the boot address space.

const PAGE_SIZE: u64 = 4096;
const HUGE_SIZE: u64 = 2 * 1024 * 1024;
const ADDRESS_MASK: u64 = 0x000f_ffff_ffff_f000;
const USER_BASE: u64 = 0x4000_0000;
const USER_END: u64 = 0x4320_0000;
const USER_PML4_INDEX: usize = ((USER_BASE >> 39) & 0x1ff) as usize;
const USER_PDPT_INDEX: usize = ((USER_BASE >> 30) & 0x1ff) as usize;
const USER_PD_INDEX: usize = ((USER_END - USER_BASE) / HUGE_SIZE) as usize;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct UserPageFlags {
    pub writable: bool,
    pub executable: bool,
}

pub struct LoadedElf {
    pub entry: u64,
    pub load_segments: usize,
    pub mapped_pages: usize,
}

#[derive(Clone, Copy)]
struct LoadSegment {
    offset: usize,
    virtual_address: u64,
    file_size: usize,
    memory_size: usize,
    flags: u32,
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let value = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([value[0], value[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let value = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes(value.try_into().ok()?))
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    let value = bytes.get(offset..offset.checked_add(8)?)?;
    Some(u64::from_le_bytes(value.try_into().ok()?))
}

pub struct AddressSpace {
    root_phys: u64,
    user_pdpt_phys: u64,
    user_pd_phys: u64,
    user_pts: [u64; USER_PD_INDEX],
}

fn hhdm() -> Result<u64, &'static str> {
    crate::limine_hhdm().ok_or("HHDM response unavailable")
}

fn table_ptr(hhdm: u64, physical: u64) -> *mut u64 {
    (hhdm + physical) as *mut u64
}

fn zero_page(hhdm: u64, physical: u64) {
    unsafe { core::ptr::write_bytes(table_ptr(hhdm, physical), 0, (PAGE_SIZE / 8) as usize) };
}

impl AddressSpace {
    /// Create a new root, copy kernel-visible top-level mappings, and install
    /// a private, initially empty PD for `[USER_BASE, USER_END)`.
    pub fn new_empty_user() -> Result<Self, &'static str> {
        let hhdm = hhdm()?;
        let root_phys = crate::physmem::allocate_page().ok_or("no page for PML4")?;
        let user_pdpt_phys = match crate::physmem::allocate_page() {
            Some(page) => page,
            None => {
                let _ = crate::physmem::free_page(root_phys);
                return Err("no page for private user PDPT");
            }
        };
        let user_pd_phys = match crate::physmem::allocate_page() {
            Some(page) => page,
            None => {
                let _ = crate::physmem::free_page(user_pdpt_phys);
                let _ = crate::physmem::free_page(root_phys);
                return Err("no page for private user PD");
            }
        };

        zero_page(hhdm, root_phys);
        zero_page(hhdm, user_pdpt_phys);
        zero_page(hhdm, user_pd_phys);

        let active_root_phys = unsafe {
            let value: u64;
            core::arch::asm!("mov {}, cr3", out(reg) value, options(nomem, nostack, preserves_flags));
            value & ADDRESS_MASK
        };
        let active_root = table_ptr(hhdm, active_root_phys);
        let new_root = table_ptr(hhdm, root_phys);
        unsafe {
            core::ptr::copy_nonoverlapping(active_root, new_root, 512);
        }

        let old_pml4e = unsafe { core::ptr::read_volatile(active_root.add(USER_PML4_INDEX)) };
        if old_pml4e & 1 == 0 {
            let _ = crate::physmem::free_page(user_pd_phys);
            let _ = crate::physmem::free_page(user_pdpt_phys);
            let _ = crate::physmem::free_page(root_phys);
            return Err("active user PML4 entry missing");
        }
        let old_pdpt_phys = old_pml4e & ADDRESS_MASK;
        let old_pdpt = table_ptr(hhdm, old_pdpt_phys);
        let new_pdpt = table_ptr(hhdm, user_pdpt_phys);
        unsafe { core::ptr::copy_nonoverlapping(old_pdpt, new_pdpt, 512) };

        let old_pdpte = unsafe { core::ptr::read_volatile(old_pdpt.add(USER_PDPT_INDEX)) };
        if old_pdpte & 1 == 0 || old_pdpte & (1 << 7) != 0 {
            let _ = crate::physmem::free_page(user_pd_phys);
            let _ = crate::physmem::free_page(user_pdpt_phys);
            let _ = crate::physmem::free_page(root_phys);
            return Err("active user PDPT entry is absent or a 1 GiB page");
        }
        let old_pd = table_ptr(hhdm, old_pdpte & ADDRESS_MASK);
        let new_pd = table_ptr(hhdm, user_pd_phys);
        unsafe { core::ptr::copy_nonoverlapping(old_pd, new_pd, 512) };

        let first_pd_index = ((USER_BASE >> 21) & 0x1ff) as usize;
        let page_count = ((USER_END - USER_BASE) / HUGE_SIZE) as usize;
        for index in first_pd_index..first_pd_index + page_count {
            unsafe { core::ptr::write_volatile(new_pd.add(index), 0) };
        }
        unsafe {
            core::ptr::write_volatile(
                new_pdpt.add(USER_PDPT_INDEX),
                user_pd_phys | (old_pdpte & !ADDRESS_MASK) | 0x7,
            );
            core::ptr::write_volatile(
                new_root.add(USER_PML4_INDEX),
                user_pdpt_phys | (old_pml4e & !ADDRESS_MASK) | 0x7,
            );
        }

        Ok(Self {
            root_phys,
            user_pdpt_phys,
            user_pd_phys,
            user_pts: [0; USER_PD_INDEX],
        })
    }

    pub fn root_physical(&self) -> u64 {
        self.root_phys
    }

    /// Load a bounded x86_64 ET_EXEC ELF into this address space. This handles
    /// PT_LOAD copies and zero-fill only; dynamic relocations/interpreters are
    /// deliberately a separate loader stage.
    pub fn load_elf64(&mut self, image: &[u8]) -> Result<LoadedElf, &'static str> {
        if image.get(0..7) != Some(b"\x7fELF\x02\x01\x01")
            || read_u16(image, 16) != Some(2)
            || read_u16(image, 18) != Some(62)
            || read_u32(image, 20) != Some(1)
            || read_u16(image, 52).unwrap_or(0) < 64
            || read_u16(image, 54) != Some(56)
        {
            return Err("unsupported or malformed ELF64 executable header");
        }
        let entry = read_u64(image, 24).ok_or("ELF entry is truncated")?;
        let phoff = usize::try_from(read_u64(image, 32).ok_or("ELF phoff is truncated")?)
            .map_err(|_| "ELF program header offset is too large")?;
        let phnum = read_u16(image, 56).ok_or("ELF phnum is truncated")? as usize;
        if phnum == 0 || phnum > 32 {
            return Err("ELF program header count is outside the supported bound");
        }
        let phbytes = phnum.checked_mul(56).ok_or("ELF phdr size overflow")?;
        let phend = phoff
            .checked_add(phbytes)
            .ok_or("ELF phdr range overflow")?;
        if phoff < 64 || phend > image.len() {
            return Err("ELF program header table is truncated");
        }

        let mut segments = [LoadSegment {
            offset: 0,
            virtual_address: 0,
            file_size: 0,
            memory_size: 0,
            flags: 0,
        }; 32];
        let mut segment_count = 0usize;
        let mut total_pages = 0usize;
        let mut entry_executable = false;
        for index in 0..phnum {
            let header = phoff + index * 56;
            if read_u32(image, header) != Some(1) {
                continue;
            }
            let flags = read_u32(image, header + 4).ok_or("ELF segment flags are truncated")?;
            let offset = usize::try_from(
                read_u64(image, header + 8).ok_or("ELF segment offset is truncated")?,
            )
            .map_err(|_| "ELF segment offset is too large")?;
            let virtual_address =
                read_u64(image, header + 16).ok_or("ELF segment VA is truncated")?;
            let file_size =
                usize::try_from(read_u64(image, header + 32).ok_or("ELF filesz is truncated")?)
                    .map_err(|_| "ELF filesz is too large")?;
            let memory_size =
                usize::try_from(read_u64(image, header + 40).ok_or("ELF memsz is truncated")?)
                    .map_err(|_| "ELF memsz is too large")?;
            let alignment = read_u64(image, header + 48).ok_or("ELF alignment is truncated")?;
            if file_size > memory_size || flags & !7 != 0 || flags & 3 == 3 {
                return Err("ELF segment violates size or W^X limits");
            }
            if alignment > 1
                && (!alignment.is_power_of_two()
                    || offset as u64 % alignment != virtual_address % alignment)
            {
                return Err("ELF segment alignment is invalid");
            }
            let file_end = offset
                .checked_add(file_size)
                .ok_or("ELF segment file range overflow")?;
            let memory_end = virtual_address
                .checked_add(memory_size as u64)
                .ok_or("ELF segment memory range overflow")?;
            if file_end > image.len()
                || virtual_address < USER_BASE
                || memory_end > USER_END
                || memory_end <= virtual_address
            {
                return Err("ELF segment escapes the user image window");
            }
            if flags & 1 != 0 && entry >= virtual_address && entry < memory_end {
                entry_executable = true;
            }
            let page_start = virtual_address & !(PAGE_SIZE - 1);
            let page_end = memory_end
                .checked_add(PAGE_SIZE - 1)
                .ok_or("ELF page range overflow")?
                & !(PAGE_SIZE - 1);
            let pages = ((page_end - page_start) / PAGE_SIZE) as usize;
            total_pages = total_pages
                .checked_add(pages)
                .ok_or("ELF page count overflow")?;
            if total_pages > 4096 {
                return Err("ELF exceeds the 16 MiB mapping limit");
            }
            for previous in &segments[..segment_count] {
                let prev_end = previous.virtual_address + previous.memory_size as u64;
                let prev_start_page = previous.virtual_address & !(PAGE_SIZE - 1);
                let prev_end_page = (prev_end + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
                if page_start < prev_end_page && prev_start_page < page_end {
                    return Err("overlapping ELF load pages are not supported");
                }
            }
            segments[segment_count] = LoadSegment {
                offset,
                virtual_address,
                file_size,
                memory_size,
                flags,
            };
            segment_count += 1;
        }
        if segment_count == 0 || !entry_executable {
            return Err("ELF has no loadable executable entry segment");
        }

        let hhdm = hhdm()?;
        for segment in &segments[..segment_count] {
            let page_start = segment.virtual_address & !(PAGE_SIZE - 1);
            let memory_end = segment.virtual_address + segment.memory_size as u64;
            let page_end = (memory_end + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
            let mut page_va = page_start;
            while page_va < page_end {
                self.map_user_page(
                    page_va,
                    UserPageFlags {
                        writable: segment.flags & 2 != 0,
                        executable: segment.flags & 1 != 0,
                    },
                )?;
                page_va += PAGE_SIZE;
            }

            let mut copied = 0usize;
            while copied < segment.file_size {
                let address = segment.virtual_address + copied as u64;
                let page_va = address & !(PAGE_SIZE - 1);
                let page_offset = (address & (PAGE_SIZE - 1)) as usize;
                let count = (PAGE_SIZE as usize - page_offset).min(segment.file_size - copied);
                let physical = self
                    .user_page_physical(page_va)?
                    .ok_or("ELF loader lost a mapped frame")?;
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        image.as_ptr().add(segment.offset + copied),
                        (hhdm + physical + page_offset as u64) as *mut u8,
                        count,
                    );
                }
                copied += count;
            }
        }
        Ok(LoadedElf {
            entry,
            load_segments: segment_count,
            mapped_pages: total_pages,
        })
    }

    /// Install a present, writable user 2 MiB frame in the reserved window.
    /// The caller must own the complete frame.
    pub fn map_user_2m(
        &mut self,
        virtual_address: u64,
        physical_address: u64,
    ) -> Result<(), &'static str> {
        if virtual_address < USER_BASE
            || virtual_address >= USER_END
            || virtual_address & (HUGE_SIZE - 1) != 0
            || physical_address & (HUGE_SIZE - 1) != 0
        {
            return Err("user mapping is outside the aligned reserved window");
        }
        let hhdm = hhdm()?;
        let pd = table_ptr(hhdm, self.user_pd_phys);
        let index = ((virtual_address >> 21) & 0x1ff) as usize;
        let relative = index - ((USER_BASE >> 21) & 0x1ff) as usize;
        if self.user_pts[relative] != 0
            || unsafe { core::ptr::read_volatile(pd.add(index)) } & 1 != 0
        {
            return Err("user mapping already exists");
        }
        unsafe { core::ptr::write_volatile(pd.add(index), physical_address | 0x87) };
        if self.root_is_active() {
            unsafe {
                core::arch::asm!(
                    "invlpg [{}]",
                    in(reg) virtual_address,
                    options(nostack, preserves_flags)
                );
            }
        }
        Ok(())
    }

    /// Allocate, zero, and map one private 4 KiB user page. Returns the
    /// physical frame so the caller can account for backing ownership.
    pub fn map_user_page(
        &mut self,
        virtual_address: u64,
        flags: UserPageFlags,
    ) -> Result<u64, &'static str> {
        if virtual_address < USER_BASE
            || virtual_address >= USER_END
            || virtual_address & (PAGE_SIZE - 1) != 0
        {
            return Err("user page is outside the aligned reserved window");
        }
        if !flags.executable && !crate::cpu::nx_enabled() {
            return Err("NX is unavailable; refusing a non-executable page");
        }
        let pd_index = ((virtual_address >> 21) & 0x1ff) as usize;
        let pt_index = ((virtual_address >> 12) & 0x1ff) as usize;
        let relative_pd = pd_index - ((USER_BASE >> 21) & 0x1ff) as usize;
        let hhdm = hhdm()?;
        let pd = table_ptr(hhdm, self.user_pd_phys);
        let pde = unsafe { core::ptr::read_volatile(pd.add(pd_index)) };
        if pde & 1 != 0 && pde & (1 << 7) != 0 {
            return Err("a huge user mapping already occupies this range");
        }

        let page_phys = crate::physmem::allocate_page().ok_or("no physical page for user data")?;
        zero_page(hhdm, page_phys);
        let pt_phys = if self.user_pts[relative_pd] == 0 {
            match crate::physmem::allocate_page() {
                Some(table) => {
                    zero_page(hhdm, table);
                    self.user_pts[relative_pd] = table;
                    unsafe { core::ptr::write_volatile(pd.add(pd_index), table | 0x7) };
                    table
                }
                None => {
                    let _ = crate::physmem::free_page(page_phys);
                    return Err("no physical page for user page table");
                }
            }
        } else {
            self.user_pts[relative_pd]
        };
        let pt = table_ptr(hhdm, pt_phys);
        let old = unsafe { core::ptr::read_volatile(pt.add(pt_index)) };
        if old & 1 != 0 {
            let _ = crate::physmem::free_page(page_phys);
            return Err("user page is already mapped");
        }
        let mut entry = page_phys | 0x5; // present + user
        if flags.writable {
            entry |= 0x2;
        }
        if !flags.executable {
            entry |= 1 << 63;
        }
        unsafe { core::ptr::write_volatile(pt.add(pt_index), entry) };
        if self.root_is_active() {
            unsafe {
                core::arch::asm!(
                    "invlpg [{}]",
                    in(reg) virtual_address,
                    options(nostack, preserves_flags)
                );
            }
        }
        Ok(page_phys)
    }

    pub fn user_page_physical(&self, virtual_address: u64) -> Result<Option<u64>, &'static str> {
        if virtual_address < USER_BASE
            || virtual_address >= USER_END
            || virtual_address & (PAGE_SIZE - 1) != 0
        {
            return Err("user page query is outside the aligned reserved window");
        }
        let pd_index = ((virtual_address >> 21) & 0x1ff) as usize;
        let pt_index = ((virtual_address >> 12) & 0x1ff) as usize;
        let relative_pd = pd_index - ((USER_BASE >> 21) & 0x1ff) as usize;
        let pt_phys = self.user_pts[relative_pd];
        if pt_phys == 0 {
            return Ok(None);
        }
        let pt = table_ptr(hhdm()?, pt_phys);
        let entry = unsafe { core::ptr::read_volatile(pt.add(pt_index)) };
        Ok((entry & 1 != 0).then_some(entry & ADDRESS_MASK))
    }

    pub fn user_page_flags(
        &self,
        virtual_address: u64,
    ) -> Result<Option<UserPageFlags>, &'static str> {
        if virtual_address < USER_BASE
            || virtual_address >= USER_END
            || virtual_address & (PAGE_SIZE - 1) != 0
        {
            return Err("user page flag query is outside the aligned reserved window");
        }
        let pd_index = ((virtual_address >> 21) & 0x1ff) as usize;
        let pt_index = ((virtual_address >> 12) & 0x1ff) as usize;
        let relative_pd = pd_index - ((USER_BASE >> 21) & 0x1ff) as usize;
        let pt_phys = self.user_pts[relative_pd];
        if pt_phys == 0 {
            return Ok(None);
        }
        let pt = table_ptr(hhdm()?, pt_phys);
        let entry = unsafe { core::ptr::read_volatile(pt.add(pt_index)) };
        Ok((entry & 1 != 0).then_some(UserPageFlags {
            writable: entry & 0x2 != 0,
            executable: entry & (1 << 63) == 0,
        }))
    }

    pub fn unmap_user_page(&mut self, virtual_address: u64) -> Result<u64, &'static str> {
        let physical = self
            .user_page_physical(virtual_address)?
            .ok_or("user page is not mapped")?;
        let pd_index = ((virtual_address >> 21) & 0x1ff) as usize;
        let pt_index = ((virtual_address >> 12) & 0x1ff) as usize;
        let relative_pd = pd_index - ((USER_BASE >> 21) & 0x1ff) as usize;
        let pt = table_ptr(hhdm()?, self.user_pts[relative_pd]);
        unsafe { core::ptr::write_volatile(pt.add(pt_index), 0) };
        if self.root_is_active() {
            unsafe {
                core::arch::asm!("invlpg [{}]", in(reg) virtual_address, options(nostack, preserves_flags));
            }
        }
        if !crate::physmem::free_page(physical) {
            return Err("could not return unmapped user frame");
        }
        Ok(physical)
    }

    fn root_is_active(&self) -> bool {
        let current: u64;
        unsafe {
            core::arch::asm!("mov {}, cr3", out(reg) current, options(nomem, nostack, preserves_flags));
        }
        current & ADDRESS_MASK == self.root_phys
    }

    pub fn user_mapping_present(&self, virtual_address: u64) -> Result<bool, &'static str> {
        if !(USER_BASE..USER_END).contains(&virtual_address) {
            return Err("address is outside the reserved user window");
        }
        let hhdm = hhdm()?;
        let pd = table_ptr(hhdm, self.user_pd_phys);
        let index = ((virtual_address >> 21) & 0x1ff) as usize;
        Ok(unsafe { core::ptr::read_volatile(pd.add(index)) & 1 != 0 })
    }

    /// Activate this address space. The caller must keep the object alive
    /// until another root has been activated.
    pub unsafe fn activate(&self) {
        core::arch::asm!("mov cr3, {}", in(reg) self.root_phys, options(nostack, preserves_flags));
    }

    /// Free owned user frames and page tables incrementally. Successfully
    /// freed entries are cleared so a later retry can resume after an error.
    pub fn release(&mut self) -> Result<(), &'static str> {
        if self.root_is_active() {
            return Err("cannot release the active address space");
        }
        let hhdm = hhdm()?;
        for index in 0..self.user_pts.len() {
            let pt_phys = self.user_pts[index];
            if pt_phys == 0 {
                continue;
            }
            let pt = table_ptr(hhdm, pt_phys);
            for index in 0..512usize {
                let entry_ptr = unsafe { pt.add(index) };
                let entry = unsafe { core::ptr::read_volatile(entry_ptr) };
                if entry & 1 != 0 {
                    if !crate::physmem::free_page(entry & ADDRESS_MASK) {
                        return Err("could not return a user frame");
                    }
                    unsafe { core::ptr::write_volatile(entry_ptr, 0) };
                }
            }
            if !crate::physmem::free_page(pt_phys) {
                return Err("could not return a user page table");
            }
            self.user_pts[index] = 0;
        }
        if self.user_pd_phys != 0 {
            if !crate::physmem::free_page(self.user_pd_phys) {
                return Err("could not return the user page directory");
            }
            self.user_pd_phys = 0;
        }
        if self.user_pdpt_phys != 0 {
            if !crate::physmem::free_page(self.user_pdpt_phys) {
                return Err("could not return the user PDPT");
            }
            self.user_pdpt_phys = 0;
        }
        if self.root_phys != 0 {
            if !crate::physmem::free_page(self.root_phys) {
                return Err("could not return the PML4 root");
            }
            self.root_phys = 0;
        }
        Ok(())
    }
}
