#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MemoryRegion {
    pub start: usize,
    pub end: usize,
}

impl MemoryRegion {
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }

    pub const fn size(self) -> usize {
        self.end - self.start
    }

    pub const fn is_empty(self) -> bool {
        self.start >= self.end
    }

    pub const fn contains(self, address: usize) -> bool {
        address >= self.start && address < self.end
    }
}

pub const PAGE_SIZE: usize = 4096;

/// QEMU `virt`: DRAM starts at 0x4000_0000. The bring-up profile maps three
/// gigabytes: the GSI's system_server charges close to a gigabyte of frames
/// while starting bootstrap services (ART heap, boot image, native
/// allocator), which leaves no room under a 1 GiB window. `kernel::init`
/// installs a second 1 GiB L2 table for the high gigabyte when DRAM_SIZE
/// exceeds 1 GiB.
#[cfg(all(not(feature = "fog"), not(feature = "gunyah-vm")))]
pub const DRAM_BASE: usize = 0x4000_0000;
#[cfg(all(not(feature = "fog"), not(feature = "gunyah-vm")))]
pub const DRAM_SIZE: usize = 3 * 1024 * 1024 * 1024;

/// crosvm/Gunyah pseudo-unprotected VM profile.
#[cfg(feature = "gunyah-vm")]
pub const DRAM_BASE: usize = 0x8000_0000;
#[cfg(feature = "gunyah-vm")]
pub const DRAM_SIZE: usize = 0x2000_0000;

/// Redmi 10C (SM6225 "khaje"): DRAM starts at 0x4000_0000. The boot-page
/// tables map exactly one gigabyte there, which covers the complete first DDR
/// bank on every fog-family variant (the bank is ~991 MiB). The actual live
/// map and every reservation are read from the FDT at boot; this constant is
/// only the *mapped* window, never a claim about free memory.
#[cfg(all(feature = "fog", not(feature = "gunyah-vm")))]
pub const DRAM_BASE: usize = 0x4000_0000;
#[cfg(all(feature = "fog", not(feature = "gunyah-vm")))]
pub const DRAM_SIZE: usize = 0x4000_0000;
pub const DRAM_END: usize = DRAM_BASE + DRAM_SIZE;
pub const DRAM: MemoryRegion = MemoryRegion::new(DRAM_BASE, DRAM_END);

/// The frame-allocator window selected from the live FDT. Fog starts with an
/// empty window: `current()` then reports an invalid map and the boot path
/// stops instead of handing out an unverified range. `fog::probe` sets it
/// only after proving the range is RAM and intersects no reservation.
#[cfg(feature = "fog")]
static mut FOG_AVAILABLE: (usize, usize) = (0, 0);

#[cfg(feature = "fog")]
pub fn set_fog_available(start: usize, end: usize) {
    unsafe {
        FOG_AVAILABLE = (start, end);
    }
}

#[cfg(feature = "fog")]
pub fn fog_available() -> MemoryRegion {
    let (start, end) = unsafe { FOG_AVAILABLE };
    MemoryRegion::new(start, end)
}

/// Link-time base of the kernel's high-half alias. Physical address `p` is
/// available to EL1 at `KERNEL_VIRT_BASE + p` through TTBR1_EL1.
/// The canonical 48-bit high half starts at `0xFFFF_8000_0000_0000`
/// (L0 index `0x100`). `0xFFFF_0000_...` is *not* canonical for `T1SZ=16`;
/// QEMU and some bare-metal boots tolerate it, but the Gunyah stage-1 walker
/// in a pseudo-unprotected VM rejects a non-canonical VA, so the VM profile
/// uses the architecturally canonical base.
#[cfg(feature = "gunyah-vm")]
pub const KERNEL_VIRT_BASE: usize = 0;
#[cfg(not(feature = "gunyah-vm"))]
pub const KERNEL_VIRT_BASE: usize = 0xFFFF_0000_0000_0000;

pub const fn phys_to_virt(physical: usize) -> usize {
    KERNEL_VIRT_BASE + physical
}

pub const fn virt_to_phys(virtual_address: usize) -> usize {
    virtual_address - KERNEL_VIRT_BASE
}

extern "C" {
    static __kernel_start: u8;
    static __kernel_end: u8;
    static __stack_bottom: u8;
    static __stack_top: u8;
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct MemoryMap {
    pub dram: MemoryRegion,
    pub kernel_image: MemoryRegion,
    pub kernel_stack: MemoryRegion,
    pub available: MemoryRegion,
}

pub fn current() -> MemoryMap {
    let (kernel_start, kernel_end, stack_bottom, stack_top) = unsafe {
        (
            virt_to_phys(&__kernel_start as *const u8 as usize),
            virt_to_phys(&__kernel_end as *const u8 as usize),
            virt_to_phys(&__stack_bottom as *const u8 as usize),
            virt_to_phys(&__stack_top as *const u8 as usize),
        )
    };

    let kernel_image = MemoryRegion::new(kernel_start, kernel_end);
    let kernel_stack = MemoryRegion::new(stack_bottom, stack_top);

    // QEMU: DRAM is one contiguous bank, so everything after the image is free.
    // Fog: the live FDT proves the allocator window before it is used.
    #[cfg(feature = "fog")]
    let available = fog_available();
    #[cfg(not(feature = "fog"))]
    let available = MemoryRegion::new(kernel_image.end, DRAM.end);
    MemoryMap {
        dram: DRAM,
        kernel_image,
        kernel_stack,
        available,
    }
}

impl MemoryMap {
    pub fn is_valid(&self) -> bool {
        !self.kernel_image.is_empty()
            && !self.kernel_stack.is_empty()
            && !self.available.is_empty()
            && self.dram.contains(self.kernel_image.start)
            && self.kernel_image.end <= self.dram.end
            && self.kernel_stack.start >= self.kernel_image.start
            && self.kernel_stack.end <= self.kernel_image.end
            && self.available.start >= self.kernel_image.end
            && self.available.end <= self.dram.end
            && self.dram.contains(self.available.start)
            && self.available.start % PAGE_SIZE == 0
            && self.available.size() <= self.dram.size()
    }
}
