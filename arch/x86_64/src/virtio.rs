//! Modern virtio PCI discovery.
//!
//! This stage only identifies virtio-blk and records its PCI capabilities. It
//! does not touch device status, queue memory, BAR contents, or DMA. The next
//! transport stage will use these records only after the PCI broker grants the
//! device to the virtio service.

use crate::pci::{pci_read32, PciDevice, PCI_DEVICES, PCI_DEVICE_COUNT};
use crate::pci_broker;
use crate::serial::{write_hex, write_str, write_u64};

const VIRTIO_VENDOR: u16 = 0x1af4;
const VIRTIO_BLK_DEVICE: u16 = 0x1042;
const VIRTIO_GPU_DEVICE: u16 = 0x1050;
const PCI_STATUS: u8 = 0x06;
const PCI_CAP_PTR: u8 = 0x34;
const PCI_CAP_VENDOR: u8 = 0x09;

#[derive(Clone, Copy)]
struct VirtioCapability {
    cfg_type: u8,
    bar: u8,
    offset: u32,
    length: u32,
    notify_multiplier: u32,
}

const EMPTY_CAP: VirtioCapability = VirtioCapability {
    cfg_type: 0,
    bar: 0xff,
    offset: 0,
    length: 0,
    notify_multiplier: 0,
};

fn bdf_parts(bdf: u16) -> (u8, u8, u8) {
    (
        ((bdf >> 8) & 0xff) as u8,
        ((bdf >> 3) & 0x1f) as u8,
        (bdf & 7) as u8,
    )
}

fn config_byte(bus: u8, dev: u8, func: u8, offset: u8) -> u8 {
    let word = pci_read32(bus, dev, func, offset & !3);
    (word >> ((offset & 3) * 8)) as u8
}

fn config_u32(bus: u8, dev: u8, func: u8, offset: u8) -> u32 {
    pci_read32(bus, dev, func, offset)
}

fn capabilities(device: PciDevice) -> ([VirtioCapability; 8], u8) {
    let (bus, dev, func) = bdf_parts(device.bdf);
    if config_byte(bus, dev, func, PCI_STATUS) & 0x10 == 0 {
        return ([EMPTY_CAP; 8], 0);
    }
    let mut pointer = config_byte(bus, dev, func, PCI_CAP_PTR) & 0xfc;
    let mut found = [EMPTY_CAP; 8];
    let mut count = 0u8;
    let mut steps = 0;
    while pointer >= 0x40 && steps < 48 {
        let cap_id = config_byte(bus, dev, func, pointer);
        let next = config_byte(bus, dev, func, pointer + 1) & 0xfc;
        if cap_id == PCI_CAP_VENDOR {
            let length = config_byte(bus, dev, func, pointer + 2);
            let cfg_type = config_byte(bus, dev, func, pointer + 3);
            if length >= 16 && count < 8 {
                found[count as usize] = VirtioCapability {
                    cfg_type,
                    bar: config_byte(bus, dev, func, pointer + 4),
                    offset: config_u32(bus, dev, func, pointer + 8),
                    length: config_u32(bus, dev, func, pointer + 12),
                    notify_multiplier: if cfg_type == 2 {
                        config_u32(bus, dev, func, pointer + 16)
                    } else {
                        0
                    },
                };
                count += 1;
            }
        }
        if next == 0 || next == pointer {
            break;
        }
        pointer = next;
        steps += 1;
    }
    (found, count)
}

fn capability_address(device: PciDevice, cap: VirtioCapability) -> Option<*mut u8> {
    if cap.bar >= device.bar_count || cap.bar >= 6 || cap.length == 0 {
        return None;
    }
    let bar = device.bars[cap.bar as usize];
    if bar.value == 0 || bar.io || cap.offset as u64 > u64::MAX - bar.value {
        return None;
    }
    let bar_offset = bar.value & 0x1f_ffff;
    let end = bar_offset
        .checked_add(cap.offset as u64)?
        .checked_add(cap.length as u64)?;
    // The inventory contains the assigned BAR base but deliberately does not
    // claim a guessed BAR size. The capability offset is safe only if it fits
    // in the BAR resource reported by firmware/QEMU; this early transport has
    // no BAR remapping or sizing authority.
    if end > 0x20_0000 {
        return None;
    }
    #[cfg(silver_limine)]
    {
        let window = crate::map_pci_mmio_2m(bar.value & !0x1f_ffff).ok()?;
        return Some((window + bar_offset + cap.offset as u64) as *mut u8);
    }
    #[cfg(not(silver_limine))]
    None
}

unsafe fn mmio_read8(base: *mut u8, offset: usize) -> u8 {
    core::ptr::read_volatile(base.add(offset))
}
unsafe fn mmio_read16(base: *mut u8, offset: usize) -> u16 {
    core::ptr::read_volatile(base.add(offset) as *const u16)
}
unsafe fn mmio_read32(base: *mut u8, offset: usize) -> u32 {
    core::ptr::read_volatile(base.add(offset) as *const u32)
}
unsafe fn mmio_read64(base: *mut u8, offset: usize) -> u64 {
    core::ptr::read_volatile(base.add(offset) as *const u64)
}
unsafe fn mmio_write8(base: *mut u8, offset: usize, value: u8) {
    core::ptr::write_volatile(base.add(offset), value);
}
unsafe fn mmio_write16(base: *mut u8, offset: usize, value: u16) {
    core::ptr::write_volatile(base.add(offset) as *mut u16, value);
}
unsafe fn mmio_write32(base: *mut u8, offset: usize, value: u32) {
    core::ptr::write_volatile(base.add(offset) as *mut u32, value);
}
unsafe fn mmio_write64(base: *mut u8, offset: usize, value: u64) {
    core::ptr::write_volatile(base.add(offset) as *mut u64, value);
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VirtqDesc {
    address: u64,
    length: u32,
    flags: u16,
    next: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VirtqAvail {
    flags: u16,
    index: u16,
    ring: [u16; 16],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VirtqUsedElem {
    id: u32,
    length: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VirtqUsed {
    flags: u16,
    index: u16,
    ring: [VirtqUsedElem; 16],
}

#[repr(C, align(4096))]
struct VirtqMemory {
    descriptors: [VirtqDesc; 16],
    available: VirtqAvail,
    _padding: [u8; 4096 - (16 * 16 + 4 + 32)],
    used: VirtqUsed,
}

const EMPTY_DESC: VirtqDesc = VirtqDesc {
    address: 0,
    length: 0,
    flags: 0,
    next: 0,
};
const EMPTY_USED: VirtqUsedElem = VirtqUsedElem { id: 0, length: 0 };
static mut VIRTQ_MEMORY: VirtqMemory = VirtqMemory {
    descriptors: [EMPTY_DESC; 16],
    available: VirtqAvail {
        flags: 0,
        index: 0,
        ring: [0; 16],
    },
    _padding: [0; 4096 - (16 * 16 + 4 + 32)],
    used: VirtqUsed {
        flags: 0,
        index: 0,
        ring: [EMPTY_USED; 16],
    },
};

static mut VIRTQ_READY: bool = false;
static mut VIRTIO_COMMON: usize = 0;
static mut VIRTIO_NOTIFY: usize = 0;
static mut VIRTIO_NOTIFY_MULTIPLIER: u32 = 0;
static mut VIRTIO_DEVICE_BDF: u16 = 0xffff;
static mut VIRTIO_SECTOR_COUNT: u64 = 0;

#[repr(C, align(512))]
struct BlockRequest {
    header: [u8; 16],
    data: [u8; 512],
    status: u8,
}

static mut BLOCK_REQUEST: BlockRequest = BlockRequest {
    header: [0; 16],
    data: [0; 512],
    status: 0xff,
};

const VIRTIO_STATUS_ACKNOWLEDGE: u8 = 1;
const VIRTIO_STATUS_DRIVER: u8 = 2;
const VIRTIO_STATUS_FEATURES_OK: u8 = 8;
const VIRTIO_STATUS_FAILED: u8 = 128;
const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const DESC_NEXT: u16 = 1;
const DESC_WRITE: u16 = 2;
const REQUEST_TIMEOUT: usize = 2_000_000;

fn physical_range(address: u64) -> u64 {
    crate::rootfs_virtual_to_physical(address)
}

unsafe fn submit_sector(notify: *mut u8, device: PciDevice, write: bool, sector: u64) -> bool {
    if !VIRTQ_READY {
        return false;
    }
    let request_virtual = core::ptr::addr_of_mut!(BLOCK_REQUEST) as u64;
    let request_phys = physical_range(request_virtual);
    if request_phys == 0 || request_phys >> 32 != 0 {
        write_str("virtio-blk: request physical address invalid\r\n");
        return false;
    }
    core::ptr::write_volatile(
        core::ptr::addr_of_mut!(BLOCK_REQUEST.header) as *mut [u8; 16],
        {
            let mut header = [0u8; 16];
            let operation = if write {
                VIRTIO_BLK_T_OUT
            } else {
                VIRTIO_BLK_T_IN
            };
            header[0..4].copy_from_slice(&operation.to_le_bytes());
            header[8..16].copy_from_slice(&sector.to_le_bytes());
            header
        },
    );
    core::ptr::write_volatile(core::ptr::addr_of_mut!(BLOCK_REQUEST.status), 0xff);
    if !write {
        core::ptr::write_bytes(
            core::ptr::addr_of_mut!(BLOCK_REQUEST.data) as *mut u8,
            0,
            512,
        );
    }

    let header_phys = request_phys + core::mem::offset_of!(BlockRequest, header) as u64;
    let data_phys = request_phys + core::mem::offset_of!(BlockRequest, data) as u64;
    let status_phys = request_phys + core::mem::offset_of!(BlockRequest, status) as u64;
    VIRTQ_MEMORY.descriptors[0] = VirtqDesc {
        address: header_phys,
        length: 16,
        flags: DESC_NEXT,
        next: 1,
    };
    VIRTQ_MEMORY.descriptors[1] = VirtqDesc {
        address: data_phys,
        length: 512,
        flags: DESC_NEXT | if write { 0 } else { DESC_WRITE },
        next: 2,
    };
    VIRTQ_MEMORY.descriptors[2] = VirtqDesc {
        address: status_phys,
        length: 1,
        flags: DESC_WRITE,
        next: 0,
    };
    let available_index = VIRTQ_MEMORY.available.index;
    VIRTQ_MEMORY.available.ring[(available_index as usize) % 16] = 0;
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::Release);
    VIRTQ_MEMORY.available.index = available_index.wrapping_add(1);
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::Release);
    mmio_write16(notify, 0, 0);

    let mut completed = false;
    for _ in 0..REQUEST_TIMEOUT {
        core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::Acquire);
        if VIRTQ_MEMORY.used.index == available_index.wrapping_add(1) {
            completed = true;
            break;
        }
        core::hint::spin_loop();
    }
    if !completed {
        write_str("virtio-blk: read timeout\r\n");
        return false;
    }
    let status = BLOCK_REQUEST.status;
    if status != 0 {
        write_str("virtio-blk: read failed status=");
        write_u64(status as u64);
        write_str("\r\n");
        return false;
    }
    write_str(if write {
        "virtio-blk: write"
    } else {
        "virtio-blk: read"
    });
    write_str(" sector=");
    write_u64(sector);
    write_str(" bytes=512 first=");
    for byte in BLOCK_REQUEST.data[..16].iter() {
        write_hex(*byte as u64);
        write_str(" ");
    }
    write_str("\r\n");
    let _ = device;
    true
}

fn init_device(device: PciDevice, caps: &[VirtioCapability]) -> bool {
    let Some(token) = pci_broker::claim(device.bdf, 0x5649_5254_424c_4b01) else {
        write_str("virtio-blk: broker claim denied\r\n");
        return false;
    };
    let common = caps.iter().find(|cap| cap.cfg_type == 1).copied();
    let Some(common) = common else {
        write_str("virtio-blk: common config missing\r\n");
        return false;
    };
    let Some(base) = capability_address(device, common) else {
        write_str("virtio-blk: common config address invalid\r\n");
        return false;
    };
    unsafe {
        // The device is claimed before this first MMIO access. Reset is the
        // only allowed initial state transition in this transport stage.
        mmio_write8(base, 0x14, 0);
        let mut status = mmio_read8(base, 0x14);
        if status != 0 {
            write_str("virtio-blk: reset failed status=");
            write_u64(status as u64);
            write_str("\r\n");
            let _ = pci_broker::release(device.bdf, 0x5649_5254_424c_4b01, token);
            return false;
        }
        status = VIRTIO_STATUS_ACKNOWLEDGE | VIRTIO_STATUS_DRIVER;
        mmio_write8(base, 0x14, status);

        // Do not enable any device features yet. This is the conservative
        // intersection for the transport smoke test; block feature selection
        // comes with the request layer.
        mmio_write32(base, 0x08, 0);
        mmio_write32(base, 0x0c, 0);
        mmio_write8(base, 0x14, status | VIRTIO_STATUS_FEATURES_OK);
        status = mmio_read8(base, 0x14);
        if status & VIRTIO_STATUS_FEATURES_OK == 0 {
            write_str("virtio-blk: FEATURES_OK rejected status=");
            write_u64(status as u64);
            write_str("\r\n");
            mmio_write8(base, 0x14, status | VIRTIO_STATUS_FAILED);
            let _ = pci_broker::release(device.bdf, 0x5649_5254_424c_4b01, token);
            return false;
        }
        mmio_write16(base, 0x16, 0);
        let queue_max = mmio_read16(base, 0x18);
        if queue_max == 0 {
            write_str("virtio-blk: queue 0 unavailable\r\n");
            mmio_write8(base, 0x14, status | VIRTIO_STATUS_FAILED);
            let _ = pci_broker::release(device.bdf, 0x5649_5254_424c_4b01, token);
            return false;
        }
        let queue_size = queue_max.min(16);
        mmio_write16(base, 0x18, queue_size);

        // Reset software-visible ring indices before publishing a fresh queue.
        VIRTQ_MEMORY.available.flags = 0;
        VIRTQ_MEMORY.available.index = 0;
        VIRTQ_MEMORY.used.flags = 0;
        VIRTQ_MEMORY.used.index = 0;
        for entry in VIRTQ_MEMORY.used.ring.iter_mut() {
            *entry = EMPTY_USED;
        }

        // The ring lives in kernel-owned static memory. These are physical
        // addresses, intentionally not HHDM or higher-half virtual addresses.
        let queue_virtual = core::ptr::addr_of_mut!(VIRTQ_MEMORY) as u64;
        let queue_phys = crate::rootfs_virtual_to_physical(queue_virtual);
        let desc_phys = queue_phys + core::mem::offset_of!(VirtqMemory, descriptors) as u64;
        let avail_phys = queue_phys + core::mem::offset_of!(VirtqMemory, available) as u64;
        let used_phys = queue_phys + core::mem::offset_of!(VirtqMemory, used) as u64;
        if queue_phys == 0 || desc_phys >> 32 != 0 || avail_phys >> 32 != 0 || used_phys >> 32 != 0
        {
            write_str("virtio-blk: queue physical address invalid\r\n");
            mmio_write8(base, 0x14, status | VIRTIO_STATUS_FAILED);
            let _ = pci_broker::release(device.bdf, 0x5649_5254_424c_4b01, token);
            return false;
        }
        mmio_write64(base, 0x20, desc_phys);
        mmio_write64(base, 0x28, avail_phys);
        mmio_write64(base, 0x30, used_phys);
        mmio_write16(base, 0x1c, 1);
        if mmio_read16(base, 0x1c) == 0 {
            write_str("virtio-blk: queue enable rejected\r\n");
            mmio_write8(base, 0x14, status | VIRTIO_STATUS_FAILED);
            let _ = pci_broker::release(device.bdf, 0x5649_5254_424c_4b01, token);
            return false;
        }
        mmio_write8(base, 0x14, status | 4);
        status = mmio_read8(base, 0x14);
        if status & 4 == 0 {
            write_str("virtio-blk: DRIVER_OK rejected status=");
            write_u64(status as u64);
            write_str("\r\n");
            mmio_write8(base, 0x14, status | VIRTIO_STATUS_FAILED);
            let _ = pci_broker::release(device.bdf, 0x5649_5254_424c_4b01, token);
            return false;
        }
        VIRTIO_COMMON = base as usize;
        if let Some(notify_cap) = caps.iter().find(|cap| cap.cfg_type == 2).copied() {
            if let Some(notify_base) = capability_address(device, notify_cap) {
                let queue_notify_off = mmio_read16(base, 0x1e) as u64;
                let notify_offset =
                    queue_notify_off.saturating_mul(notify_cap.notify_multiplier as u64);
                if notify_offset >= notify_cap.length as u64 {
                    write_str("virtio-blk: notify offset outside capability\r\n");
                    mmio_write8(base, 0x14, status | VIRTIO_STATUS_FAILED);
                    let _ = pci_broker::release(device.bdf, 0x5649_5254_424c_4b01, token);
                    return false;
                }
                VIRTIO_NOTIFY = notify_base.add(notify_offset as usize) as usize;
                VIRTIO_NOTIFY_MULTIPLIER = notify_cap.notify_multiplier;
            }
        }
        VIRTIO_DEVICE_BDF = device.bdf;
        VIRTQ_READY = true;
        write_str("virtio-blk: transport initialized queue0_max=");
        write_u64(queue_max as u64);
        write_str(" queue_size=");
        write_u64(queue_size as u64);
        write_str(" status=");
        write_u64(status as u64);
        write_str(" dma=kernel-static\r\n");
    }
    true
}

fn find_device() -> Option<(PciDevice, [VirtioCapability; 8], u8)> {
    let count = unsafe { PCI_DEVICE_COUNT };
    for index in 0..count {
        let device = unsafe { PCI_DEVICES[index] };
        if device.vendor == VIRTIO_VENDOR && device.device == VIRTIO_BLK_DEVICE {
            let (caps, cap_count) = capabilities(device);
            return Some((device, caps, cap_count));
        }
    }
    None
}

fn ensure_ready(device: PciDevice, caps: &[VirtioCapability]) -> bool {
    if unsafe { VIRTQ_READY && VIRTIO_DEVICE_BDF == device.bdf } {
        return true;
    }
    init_device(device, caps)
}

unsafe fn request_sector(
    device: PciDevice,
    caps: &[VirtioCapability],
    write: bool,
    sector: u64,
    data: &mut [u8; 512],
) -> bool {
    if !ensure_ready(device, caps) {
        return false;
    }
    if write {
        BLOCK_REQUEST.data.copy_from_slice(data);
    }
    let notify = VIRTIO_NOTIFY as *mut u8;
    if notify.is_null() {
        return false;
    }
    let ok = submit_sector(notify, device, write, sector);
    if ok && !write {
        data.copy_from_slice(&BLOCK_REQUEST.data);
    }
    ok
}

pub(crate) fn sector_count() -> u64 {
    let Some((device, caps, cap_count)) = find_device() else {
        return 0;
    };
    let caps = &caps[..cap_count as usize];
    if !ensure_ready(device, caps) {
        return 0;
    }
    let Some(device_cap) = caps.iter().find(|cap| cap.cfg_type == 4).copied() else {
        return 0;
    };
    let Some(base) = capability_address(device, device_cap) else {
        return 0;
    };
    let capacity = unsafe { mmio_read64(base, 0) };
    unsafe {
        VIRTIO_SECTOR_COUNT = capacity;
    }
    capacity
}

pub(crate) fn report_capacity() {
    let sectors = sector_count();
    if sectors == 0 {
        write_str("virtio-blk: capacity unavailable\r\n");
        return;
    }
    write_str("virtio-blk: capacity_sectors=");
    write_u64(sectors);
    write_str(" bytes=");
    write_u64(sectors.saturating_mul(512));
    write_str("\r\n");
}

pub(crate) fn probe_sfs() {
    let capacity = sector_count();
    if capacity == 0 {
        write_str("sfs: block capacity unavailable\r\n");
        return;
    }
    let mut sector = [0u8; 512];
    if !read_sector(0, &mut sector) {
        write_str("sfs: superblock read failed\r\n");
        return;
    }
    let word = |offset: usize| -> u32 {
        u32::from_le_bytes([
            sector[offset],
            sector[offset + 1],
            sector[offset + 2],
            sector[offset + 3],
        ])
    };
    let magic = word(0);
    let block_size = word(8);
    let total_blocks = word(12);
    let root_inode = word(16);
    let inode_count = word(20);
    let bitmap_block = word(24);
    let inode_table_block = word(28);
    let data_block_start = word(36);
    if magic != 0x5346_5321
        || block_size != 512
        || total_blocks == 0
        || total_blocks as u64 > capacity
        || root_inode >= inode_count
        || bitmap_block >= total_blocks
        || inode_table_block >= total_blocks
        || data_block_start >= total_blocks
    {
        write_str("sfs: invalid superblock\r\n");
        return;
    }
    write_str("sfs: superblock ok blocks=");
    write_u64(total_blocks as u64);
    write_str(" root_inode=");
    write_u64(root_inode as u64);
    write_str(" inode_count=");
    write_u64(inode_count as u64);
    write_str(" data_start=");
    write_u64(data_block_start as u64);
    write_str("\r\n");
}

pub(crate) fn probe_sfs_root() {
    let capacity = sector_count();
    if capacity == 0 {
        write_str("sfs: block capacity unavailable\r\n");
        return;
    }

    let mut superblock = [0u8; 512];
    if !read_sector(0, &mut superblock) {
        write_str("sfs: superblock read failed\r\n");
        return;
    }
    let word = |bytes: &[u8; 512], offset: usize| -> u32 {
        u32::from_le_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ])
    };
    if word(&superblock, 0) != 0x5346_5321 || word(&superblock, 8) != 512 {
        write_str("sfs: invalid superblock\r\n");
        return;
    }
    let root_inode = word(&superblock, 16);
    let inode_count = word(&superblock, 20);
    let inode_table_block = word(&superblock, 28);
    let total_blocks = word(&superblock, 12);
    if root_inode >= inode_count
        || inode_table_block >= total_blocks
        || inode_table_block as u64 >= capacity
    {
        write_str("sfs: root inode metadata invalid\r\n");
        return;
    }

    let inode_sector = inode_table_block as u64 + (root_inode as u64 * 64 / 512);
    let inode_offset = (root_inode as usize * 64) % 512;
    let mut inode_block = [0u8; 512];
    if !read_sector(inode_sector, &mut inode_block) {
        write_str("sfs: root inode read failed\r\n");
        return;
    }
    let kind = u32::from_le_bytes([
        inode_block[inode_offset],
        inode_block[inode_offset + 1],
        inode_block[inode_offset + 2],
        inode_block[inode_offset + 3],
    ]);
    let size = u32::from_le_bytes([
        inode_block[inode_offset + 4],
        inode_block[inode_offset + 5],
        inode_block[inode_offset + 6],
        inode_block[inode_offset + 7],
    ]);
    if kind != 2 {
        write_str("sfs: root inode is not a directory kind=");
        write_u64(kind as u64);
        write_str("\r\n");
        return;
    }
    write_str("sfs: root inode ok kind=directory size=");
    write_u64(size as u64);
    write_str(" sector=");
    write_u64(inode_sector);
    write_str("\r\n");
}

pub(crate) fn probe_sfs_metadata() {
    let capacity = sector_count();
    if capacity == 0 {
        write_str("sfs: block capacity unavailable\r\n");
        return;
    }
    let mut superblock = [0u8; 512];
    if !read_sector(0, &mut superblock) {
        write_str("sfs: superblock read failed\r\n");
        return;
    }
    let word = |offset: usize| -> u32 {
        u32::from_le_bytes([
            superblock[offset],
            superblock[offset + 1],
            superblock[offset + 2],
            superblock[offset + 3],
        ])
    };
    if word(0) != 0x5346_5321 || word(8) != 512 {
        write_str("sfs: invalid superblock\r\n");
        return;
    }
    let total_blocks = word(12);
    let bitmap_block = word(24);
    let inode_table_block = word(28);
    let data_block_start = word(36);
    if total_blocks == 0
        || total_blocks as u64 > capacity
        || bitmap_block as u64 >= capacity
        || inode_table_block >= total_blocks
        || data_block_start >= total_blocks
    {
        write_str("sfs: metadata bounds invalid\r\n");
        return;
    }

    let bitmap_bytes = (total_blocks as usize).div_ceil(8);
    let bitmap_sectors = bitmap_bytes.div_ceil(512);
    let mut occupied = 0u32;
    let mut bitmap = [0u8; 512];
    for sector_index in 0..bitmap_sectors {
        if !read_sector(bitmap_block as u64 + sector_index as u64, &mut bitmap) {
            write_str("sfs: bitmap read failed sector=");
            write_u64(bitmap_block as u64 + sector_index as u64);
            write_str("\r\n");
            return;
        }
        let begin = sector_index * 512;
        let end = core::cmp::min(begin + 512, bitmap_bytes);
        for byte in &bitmap[..end - begin] {
            occupied = occupied.saturating_add(byte.count_ones());
        }
    }

    let expected_metadata = data_block_start;
    if occupied < expected_metadata {
        write_str("sfs: bitmap misses metadata occupied=");
        write_u64(occupied as u64);
        write_str(" expected_at_least=");
        write_u64(expected_metadata as u64);
        write_str("\r\n");
        return;
    }
    write_str("sfs: metadata ok bitmap_block=");
    write_u64(bitmap_block as u64);
    write_str(" occupied_blocks=");
    write_u64(occupied as u64);
    write_str(" data_start=");
    write_u64(data_block_start as u64);
    write_str("\r\n");
}

pub(crate) fn probe_sfs_file() {
    let capacity = sector_count();
    if capacity == 0 {
        write_str("sfs: block capacity unavailable\r\n");
        return;
    }
    let mut superblock = [0u8; 512];
    if !read_sector(0, &mut superblock)
        || u32::from_le_bytes([superblock[0], superblock[1], superblock[2], superblock[3]])
            != 0x5346_5321
    {
        write_str("sfs: invalid superblock\r\n");
        return;
    }
    let inode_table = u32::from_le_bytes([
        superblock[28],
        superblock[29],
        superblock[30],
        superblock[31],
    ]);
    let mut root_sector = [0u8; 512];
    if !read_sector(inode_table as u64, &mut root_sector) {
        write_str("sfs: root inode read failed\r\n");
        return;
    }
    let root_block = u32::from_le_bytes([
        root_sector[8],
        root_sector[9],
        root_sector[10],
        root_sector[11],
    ]);
    if root_block == 0 || root_block as u64 >= capacity {
        write_str("sfs: root directory block missing\r\n");
        return;
    }
    let mut directory = [0u8; 512];
    if !read_sector(root_block as u64, &mut directory) {
        write_str("sfs: directory read failed\r\n");
        return;
    }
    let child = u32::from_le_bytes([directory[0], directory[1], directory[2], directory[3]]);
    let name_len = directory[4] as usize;
    if child == 0 || name_len == 0 || name_len > 27 {
        write_str("sfs: directory entry missing\r\n");
        return;
    }
    let name = &directory[5..5 + name_len];
    let inode_byte = child as usize * 64;
    let inode_sector = inode_table as u64 + (inode_byte / 512) as u64;
    let inode_offset = inode_byte % 512;
    let mut inode = [0u8; 512];
    if !read_sector(inode_sector, &mut inode) {
        write_str("sfs: file inode read failed\r\n");
        return;
    }
    let kind = u32::from_le_bytes([
        inode[inode_offset],
        inode[inode_offset + 1],
        inode[inode_offset + 2],
        inode[inode_offset + 3],
    ]);
    let size = u32::from_le_bytes([
        inode[inode_offset + 4],
        inode[inode_offset + 5],
        inode[inode_offset + 6],
        inode[inode_offset + 7],
    ]) as usize;
    let data_block = u32::from_le_bytes([
        inode[inode_offset + 8],
        inode[inode_offset + 9],
        inode[inode_offset + 10],
        inode[inode_offset + 11],
    ]);
    if kind != 1 || data_block == 0 || data_block as u64 >= capacity || size == 0 || size > 512 {
        write_str("sfs: file inode invalid\r\n");
        return;
    }
    let mut data = [0u8; 512];
    if !read_sector(data_block as u64, &mut data) {
        write_str("sfs: file data read failed\r\n");
        return;
    }
    write_str("sfs: file ok name=");
    for byte in name {
        write_str(core::str::from_utf8(core::slice::from_ref(byte)).unwrap_or("?"));
    }
    write_str(" size=");
    write_u64(size as u64);
    write_str(" first=");
    for byte in &data[..core::cmp::min(size, 16)] {
        write_hex(*byte as u64);
        write_str(" ");
    }
    write_str("\r\n");
}

pub(crate) fn read_sector(sector: u64, data: &mut [u8; 512]) -> bool {
    let Some((device, caps, cap_count)) = find_device() else {
        return false;
    };
    let caps = &caps[..cap_count as usize];
    unsafe { request_sector(device, caps, false, sector, data) }
}

pub(crate) fn write_sector(sector: u64, data: &[u8; 512]) -> bool {
    let Some((device, caps, cap_count)) = find_device() else {
        return false;
    };
    let caps = &caps[..cap_count as usize];
    let mut copy = *data;
    unsafe { request_sector(device, caps, true, sector, &mut copy) }
}

pub(crate) fn discover() {
    let count = unsafe { PCI_DEVICE_COUNT };
    let mut found = 0u64;
    for index in 0..count {
        let device = unsafe { PCI_DEVICES[index] };
        if device.vendor == VIRTIO_VENDOR && device.device == VIRTIO_GPU_DEVICE {
            write_str("virtio-gpu: PCI function present bdf=");
            write_hex(device.bdf as u64);
            write_str(" (no GPU queues yet)\r\n");
            continue;
        }
        if device.vendor != VIRTIO_VENDOR || device.device != VIRTIO_BLK_DEVICE {
            continue;
        }
        let (caps, cap_count) = capabilities(device);
        write_str("virtio-blk: bdf=");
        write_hex(device.bdf as u64);
        write_str(" modern_caps=");
        write_u64(cap_count as u64);
        write_str("\r\n");
        for cap in caps.iter().take(cap_count as usize) {
            write_str("  cap type=");
            write_u64(cap.cfg_type as u64);
            write_str(" bar=");
            write_u64(cap.bar as u64);
            write_str(" offset=");
            write_hex(cap.offset as u64);
            write_str(" length=");
            write_hex(cap.length as u64);
            write_str("\r\n");
        }
        let has_common = caps[..cap_count as usize]
            .iter()
            .any(|cap| cap.cfg_type == 1);
        let has_notify = caps[..cap_count as usize]
            .iter()
            .any(|cap| cap.cfg_type == 2);
        let has_device = caps[..cap_count as usize]
            .iter()
            .any(|cap| cap.cfg_type == 4);
        write_str("virtio-blk: modern transport=");
        write_str(if has_common && has_notify && has_device {
            "available"
        } else {
            "incomplete"
        });
        write_str(" ownership=pending broker_claim\r\n");
        found += 1;
    }
    if found == 0 {
        write_str("virtio-blk: no modern PCI device found\r\n");
    }
}

pub(crate) fn transport_init() {
    let count = unsafe { PCI_DEVICE_COUNT };
    for index in 0..count {
        let device = unsafe { PCI_DEVICES[index] };
        if device.vendor != VIRTIO_VENDOR || device.device != VIRTIO_BLK_DEVICE {
            continue;
        }
        let (caps, cap_count) = capabilities(device);
        if cap_count == 0 {
            write_str("virtio-blk: modern capabilities unavailable\r\n");
            return;
        }
        let _ = init_device(device, &caps[..cap_count as usize]);
        return;
    }
    write_str("virtio-blk: no device for transport\r\n");
}

pub(crate) fn read_sector_zero() {
    let count = unsafe { PCI_DEVICE_COUNT };
    for index in 0..count {
        let device = unsafe { PCI_DEVICES[index] };
        if device.vendor != VIRTIO_VENDOR || device.device != VIRTIO_BLK_DEVICE {
            continue;
        }
        let (caps, cap_count) = capabilities(device);
        let caps = &caps[..cap_count as usize];
        let already_ready = unsafe { VIRTQ_READY && VIRTIO_DEVICE_BDF == device.bdf };
        if !already_ready && !init_device(device, caps) {
            return;
        }
        let Some(common_cap) = caps.iter().find(|cap| cap.cfg_type == 1).copied() else {
            return;
        };
        let Some(notify_cap) = caps.iter().find(|cap| cap.cfg_type == 2).copied() else {
            write_str("virtio-blk: notify capability missing\r\n");
            return;
        };
        let Some(common) = capability_address(device, common_cap) else {
            write_str("virtio-blk: common mapping missing\r\n");
            return;
        };
        let Some(notify_base) = capability_address(device, notify_cap) else {
            write_str("virtio-blk: notify mapping missing\r\n");
            return;
        };
        unsafe {
            VIRTIO_COMMON = common as usize;
            VIRTIO_NOTIFY = notify_base as usize;
            VIRTIO_NOTIFY_MULTIPLIER = notify_cap.notify_multiplier;
            VIRTIO_DEVICE_BDF = device.bdf;
        }
        unsafe {
            // Modern transport requires queue_notify_off * multiplier. Queue
            // 0 is selected by init_device and its offset is device supplied.
            let queue_notify_off = mmio_read16(common, 0x1e) as u64;
            let notify_offset =
                queue_notify_off.saturating_mul(notify_cap.notify_multiplier as u64);
            if notify_offset >= notify_cap.length as u64 {
                write_str("virtio-blk: notify offset outside capability\r\n");
                return;
            }
            let notify = notify_base.add(notify_offset as usize);
            let _ = submit_sector(notify, device, false, 0);
        }
        return;
    }
    write_str("virtio-blk: no device for read\r\n");
}

pub(crate) fn write_sector_zero() {
    let count = unsafe { PCI_DEVICE_COUNT };
    for index in 0..count {
        let device = unsafe { PCI_DEVICES[index] };
        if device.vendor != VIRTIO_VENDOR || device.device != VIRTIO_BLK_DEVICE {
            continue;
        }
        let (caps, cap_count) = capabilities(device);
        let caps = &caps[..cap_count as usize];
        let already_ready = unsafe { VIRTQ_READY && VIRTIO_DEVICE_BDF == device.bdf };
        if !already_ready && !init_device(device, caps) {
            return;
        }
        let Some(common_cap) = caps.iter().find(|cap| cap.cfg_type == 1).copied() else {
            return;
        };
        let Some(notify_cap) = caps.iter().find(|cap| cap.cfg_type == 2).copied() else {
            return;
        };
        let Some(common) = capability_address(device, common_cap) else {
            return;
        };
        let Some(notify_base) = capability_address(device, notify_cap) else {
            return;
        };
        unsafe {
            VIRTIO_COMMON = common as usize;
            VIRTIO_NOTIFY = notify_base as usize;
            VIRTIO_NOTIFY_MULTIPLIER = notify_cap.notify_multiplier;
            VIRTIO_DEVICE_BDF = device.bdf;
        }
        unsafe {
            for (index, byte) in BLOCK_REQUEST.data.iter_mut().enumerate() {
                *byte = if index < 8 {
                    b'W'
                } else {
                    (index as u8).wrapping_mul(17)
                };
            }
            let queue_notify_off = mmio_read16(common, 0x1e) as u64;
            let notify_offset =
                queue_notify_off.saturating_mul(notify_cap.notify_multiplier as u64);
            if notify_offset >= notify_cap.length as u64 {
                write_str("virtio-blk: notify offset outside capability\r\n");
                return;
            }
            let _ = submit_sector(notify_base.add(notify_offset as usize), device, true, 0);
        }
        return;
    }
    write_str("virtio-blk: no device for write\r\n");
}
