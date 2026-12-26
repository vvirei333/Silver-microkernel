//! x86 kernel storage/VFS bridge.
//!
//! This keeps the x86 bring-up independent from the AArch64 block driver while
//! exposing the same read-only SFS1 lookup boundary to the boot path. Device
//! access remains in `virtio`; this module only understands filesystem blocks.

use crate::serial::{write_hex, write_str, write_u64};

const BLOCK_SIZE: usize = 512;
const SFS_MAGIC: u32 = 0x5346_5321;
const INODE_SIZE: usize = 64;
const DIR_ENTRY_SIZE: usize = 32;
const INODE_FILE: u32 = 1;
const INODE_DIR: u32 = 2;

#[derive(Clone, Copy)]
struct Mount {
    total_blocks: u32,
    root_inode: u32,
    inode_count: u32,
    inode_table_block: u32,
    data_block_start: u32,
}

static mut MOUNT: Option<Mount> = None;

fn word(bytes: &[u8; BLOCK_SIZE], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset], bytes[offset + 1], bytes[offset + 2], bytes[offset + 3],
    ])
}

fn read_block(block: u32, out: &mut [u8; BLOCK_SIZE]) -> bool {
    crate::virtio::read_sector(block as u64, out)
}

fn inode(mount: Mount, number: u32, out: &mut [u8; BLOCK_SIZE]) -> Option<usize> {
    if number >= mount.inode_count {
        return None;
    }
    let byte = number as usize * INODE_SIZE;
    let sector = mount.inode_table_block.checked_add((byte / BLOCK_SIZE) as u32)?;
    if sector >= mount.total_blocks {
        return None;
    }
    if !read_block(sector, out) {
        return None;
    }
    Some(byte % BLOCK_SIZE)
}

fn valid_data_block(mount: Mount, block: u32) -> bool {
    block >= mount.data_block_start && block < mount.total_blocks
}

/// Mounts SFS1 from the verified kernel block device and publishes the mount
/// only after all superblock bounds have passed validation.
pub(crate) fn mount() -> bool {
    let capacity = crate::virtio::sector_count();
    if capacity == 0 {
        write_str("storage: no block device\r\n");
        return false;
    }
    let mut bytes = [0u8; BLOCK_SIZE];
    if !read_block(0, &mut bytes) {
        write_str("storage: SFS superblock read failed\r\n");
        return false;
    }
    let mount = Mount {
        total_blocks: word(&bytes, 12),
        root_inode: word(&bytes, 16),
        inode_count: word(&bytes, 20),
        inode_table_block: word(&bytes, 28),
        data_block_start: word(&bytes, 36),
    };
    let valid = word(&bytes, 0) == SFS_MAGIC
        && word(&bytes, 8) == BLOCK_SIZE as u32
        && mount.total_blocks != 0
        && mount.total_blocks as u64 <= capacity
        && mount.root_inode < mount.inode_count
        && mount.inode_table_block < mount.total_blocks
        && mount.data_block_start < mount.total_blocks;
    if !valid {
        write_str("storage: invalid SFS superblock\r\n");
        return false;
    }
    unsafe { MOUNT = Some(mount); }
    write_str("storage: SFS1 mounted blocks=");
    write_u64(mount.total_blocks as u64);
    write_str(" root_inode=");
    write_u64(mount.root_inode as u64);
    write_str("\r\n");
    true
}

/// Resolves one root directory entry and reads its first data block. This is
/// the first x86 VFS read boundary used during boot and is deliberately
/// read-only until the full cache/writeback policy is connected.
pub(crate) fn boot_lookup(name: &[u8]) -> bool {
    let Some(mount) = (unsafe { MOUNT }) else { return false };
    let mut root = [0u8; BLOCK_SIZE];
    let Some(offset) = inode(mount, mount.root_inode, &mut root) else { return false };
    if word(&root, offset) != INODE_DIR {
        return false;
    }
    let directory_block = word(&root, offset + 8);
    if !valid_data_block(mount, directory_block) {
        return false;
    }
    let mut directory = [0u8; BLOCK_SIZE];
    if !read_block(directory_block, &mut directory) {
        return false;
    }
    for entry in 0..(BLOCK_SIZE / DIR_ENTRY_SIZE) {
        let at = entry * DIR_ENTRY_SIZE;
        let child = word(&directory, at);
        let length = directory[at + 4] as usize;
        if child == 0 || length == 0 || length > 27 || length != name.len() {
            continue;
        }
        if &directory[at + 5..at + 5 + length] != name {
            continue;
        }
        let mut child_inode = [0u8; BLOCK_SIZE];
        let Some(child_offset) = inode(mount, child, &mut child_inode) else { return false };
        if word(&child_inode, child_offset) != INODE_FILE {
            return false;
        }
        let size = word(&child_inode, child_offset + 4);
        let data_block = word(&child_inode, child_offset + 8);
        if size == 0 || size > BLOCK_SIZE as u32 || !valid_data_block(mount, data_block) {
            return false;
        }
        let mut data = [0u8; BLOCK_SIZE];
        if !read_block(data_block, &mut data) {
            return false;
        }
        write_str("storage: VFS read /hello.txt size=");
        write_u64(size as u64);
        write_str(" first=");
        for byte in &data[..core::cmp::min(size as usize, 16)] {
            write_hex(*byte as u64);
            write_str(" ");
        }
        write_str("\r\n");
        return true;
    }
    false
}

pub(crate) fn boot_mount_and_probe() {
    if mount() {
        if !boot_lookup(b"hello.txt") {
            write_str("storage: VFS boot lookup failed\r\n");
        }
    }
}
