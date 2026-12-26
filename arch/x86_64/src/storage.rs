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
const INODE_SYMLINK: u32 = 3;
const DIRECT_BLOCKS: usize = 4;
const POINTERS_PER_BLOCK: usize = BLOCK_SIZE / 4;

#[derive(Clone, Copy)]
struct Mount {
    total_blocks: u32,
    root_inode: u32,
    inode_count: u32,
    bitmap_block: u32,
    inode_table_block: u32,
    data_block_start: u32,
}

static mut MOUNT: Option<Mount> = None;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FileMetadata {
    pub inode: u32,
    pub kind: u32,
    pub size: u32,
}

fn word(bytes: &[u8; BLOCK_SIZE], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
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
    let sector = mount
        .inode_table_block
        .checked_add((byte / BLOCK_SIZE) as u32)?;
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

fn pointer(bytes: &[u8; BLOCK_SIZE], index: usize) -> u32 {
    let at = index * 4;
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn file_block(
    mount: Mount,
    inode_bytes: &[u8; BLOCK_SIZE],
    inode_offset: usize,
    slot: usize,
) -> Option<u32> {
    if slot < DIRECT_BLOCKS {
        return Some(word(inode_bytes, inode_offset + 8 + slot * 4));
    }
    let single = word(inode_bytes, inode_offset + 24);
    let double = word(inode_bytes, inode_offset + 28);
    let triple = word(inode_bytes, inode_offset + 32);
    let slot = slot - DIRECT_BLOCKS;
    let mut table = [0u8; BLOCK_SIZE];
    if slot < POINTERS_PER_BLOCK {
        if !valid_data_block(mount, single) || !read_block(single, &mut table) {
            return None;
        }
        return Some(pointer(&table, slot));
    }
    let slot = slot - POINTERS_PER_BLOCK;
    if slot < POINTERS_PER_BLOCK * POINTERS_PER_BLOCK {
        if !valid_data_block(mount, double) || !read_block(double, &mut table) {
            return None;
        }
        let child = pointer(&table, slot / POINTERS_PER_BLOCK);
        if !valid_data_block(mount, child) || !read_block(child, &mut table) {
            return None;
        }
        return Some(pointer(&table, slot % POINTERS_PER_BLOCK));
    }
    let slot = slot - POINTERS_PER_BLOCK * POINTERS_PER_BLOCK;
    if slot >= POINTERS_PER_BLOCK.pow(3)
        || !valid_data_block(mount, triple)
        || !read_block(triple, &mut table)
    {
        return None;
    }
    let outer = pointer(&table, slot / (POINTERS_PER_BLOCK * POINTERS_PER_BLOCK));
    if !valid_data_block(mount, outer) || !read_block(outer, &mut table) {
        return None;
    }
    let middle = pointer(&table, (slot / POINTERS_PER_BLOCK) % POINTERS_PER_BLOCK);
    if !valid_data_block(mount, middle) || !read_block(middle, &mut table) {
        return None;
    }
    Some(pointer(&table, slot % POINTERS_PER_BLOCK))
}

/// Read a byte range from a mounted regular-file or symlink inode, including
/// direct, single-, double- and triple-indirect block trees.
pub(crate) fn read_inode_range(number: u32, offset: u64, out: &mut [u8]) -> Option<usize> {
    let mount = unsafe { MOUNT }?;
    let mut bytes = [0u8; BLOCK_SIZE];
    let inode_offset = inode(mount, number, &mut bytes)?;
    let kind = word(&bytes, inode_offset);
    if kind != INODE_FILE && kind != INODE_SYMLINK {
        return None;
    }
    let size = word(&bytes, inode_offset + 4) as u64;
    if offset >= size || out.is_empty() {
        return Some(0);
    }
    let count = out.len().min((size - offset) as usize);
    let mut done = 0;
    while done < count {
        let pos = offset as usize + done;
        let slot = pos / BLOCK_SIZE;
        let within = pos % BLOCK_SIZE;
        let block = file_block(mount, &bytes, inode_offset, slot)?;
        if !valid_data_block(mount, block) {
            return None;
        }
        let mut data = [0u8; BLOCK_SIZE];
        if !read_block(block, &mut data) {
            return None;
        }
        let n = (BLOCK_SIZE - within).min(count - done);
        out[done..done + n].copy_from_slice(&data[within..within + n]);
        done += n;
    }
    Some(done)
}

fn lookup_child(mount: Mount, parent: u32, name: &[u8]) -> Option<u32> {
    let mut inode_bytes = [0u8; BLOCK_SIZE];
    let at = inode(mount, parent, &mut inode_bytes)?;
    if word(&inode_bytes, at) != INODE_DIR {
        return None;
    }
    let size = word(&inode_bytes, at + 4) as usize;
    for entry_index in 0..size.div_ceil(DIR_ENTRY_SIZE) {
        let block_slot = entry_index / (BLOCK_SIZE / DIR_ENTRY_SIZE);
        let entry_offset = entry_index % (BLOCK_SIZE / DIR_ENTRY_SIZE) * DIR_ENTRY_SIZE;
        let block = file_block(mount, &inode_bytes, at, block_slot)?;
        if !valid_data_block(mount, block) {
            return None;
        }
        let mut dir = [0u8; BLOCK_SIZE];
        if !read_block(block, &mut dir) {
            return None;
        }
        let child = word(&dir, entry_offset);
        let marker = dir[entry_offset + 4];
        let (entry_name, entry_len) = if marker == 0xff {
            let name_block = word(&dir, entry_offset + 9);
            let name_len =
                u16::from_le_bytes([dir[entry_offset + 13], dir[entry_offset + 14]]) as usize;
            if name_len == 0 || name_len > 255 || !valid_data_block(mount, name_block) {
                continue;
            }
            let mut long_name = [0u8; BLOCK_SIZE];
            if !read_block(name_block, &mut long_name) {
                return None;
            }
            if child != 0 && name_len == name.len() && &long_name[..name_len] == name {
                return Some(child);
            }
            continue;
        } else {
            (entry_offset + 5, marker as usize)
        };
        if child != 0 && entry_len == name.len() && &dir[entry_name..entry_name + entry_len] == name
        {
            return Some(child);
        }
    }
    None
}

fn resolve_path(mount: Mount, path: &[u8]) -> Option<u32> {
    let mut current = mount.root_inode;
    for component in path
        .split(|byte| *byte == b'/')
        .filter(|part| !part.is_empty())
    {
        if component == b"." {
            continue;
        }
        if component == b".." {
            return None;
        }
        current = lookup_child(mount, current, component)?;
    }
    Some(current)
}

pub(crate) fn metadata(path: &[u8]) -> Option<FileMetadata> {
    let mount = unsafe { MOUNT }?;
    let number = resolve_path(mount, path)?;
    let mut bytes = [0u8; BLOCK_SIZE];
    let at = inode(mount, number, &mut bytes)?;
    Some(FileMetadata {
        inode: number,
        kind: word(&bytes, at),
        size: word(&bytes, at + 4),
    })
}

/// Walk one directory without allocating. The callback runs synchronously and
/// receives each name, inode number, and kind while the bounded scratch block
/// is valid. Returns the number of entries or `None` for a bad path/read.
pub(crate) fn for_each_dir_entry(
    path: &[u8],
    mut visit: impl FnMut(&[u8], u32, u32),
) -> Option<usize> {
    let mount = unsafe { MOUNT }?;
    let number = resolve_path(mount, path)?;
    let mut node = [0u8; BLOCK_SIZE];
    let at = inode(mount, number, &mut node)?;
    if word(&node, at) != INODE_DIR {
        return None;
    }
    let size = word(&node, at + 4) as usize;
    let entries = size.div_ceil(DIR_ENTRY_SIZE);
    let mut count = 0;
    let mut names = [0u8; BLOCK_SIZE];
    for index in 0..entries {
        let slot = index / (BLOCK_SIZE / DIR_ENTRY_SIZE);
        let off = index % (BLOCK_SIZE / DIR_ENTRY_SIZE) * DIR_ENTRY_SIZE;
        let block = file_block(mount, &node, at, slot)?;
        if !valid_data_block(mount, block) {
            return None;
        }
        let mut dir = [0u8; BLOCK_SIZE];
        if !read_block(block, &mut dir) {
            return None;
        }
        let child = word(&dir, off);
        if child == 0 {
            continue;
        }
        let name_len = dir[off + 4] as usize;
        let name: &[u8] = if name_len == 0xff {
            let name_block = word(&dir, off + 9);
            let len = u16::from_le_bytes([dir[off + 13], dir[off + 14]]) as usize;
            if len == 0
                || len > 255
                || !valid_data_block(mount, name_block)
                || !read_block(name_block, &mut names)
            {
                return None;
            }
            &names[..len]
        } else {
            if name_len == 0 || name_len > 27 {
                return None;
            }
            &dir[off + 5..off + 5 + name_len]
        };
        let mut child_data = [0u8; BLOCK_SIZE];
        let child_off = inode(mount, child, &mut child_data)?;
        visit(name, child, word(&child_data, child_off));
        count += 1;
    }
    Some(count)
}

/// Resolve an absolute SFS1 path through directories and read a file range.
pub(crate) fn read_path_range(path: &[u8], offset: u64, out: &mut [u8]) -> Option<usize> {
    let mount = unsafe { MOUNT }?;
    let current = resolve_path(mount, path)?;
    read_inode_range(current, offset, out)
}

/// In-place write within the current file size. This is the SFS1 write-through
/// primitive; allocation, create/truncate and crash consistency remain higher
/// layers and are deliberately not implied by this operation.
pub(crate) fn write_inode_range(number: u32, offset: u64, input: &[u8]) -> Option<usize> {
    let mount = unsafe { MOUNT }?;
    let mut bytes = [0u8; BLOCK_SIZE];
    let at = inode(mount, number, &mut bytes)?;
    if word(&bytes, at) != INODE_FILE {
        return None;
    }
    let size = word(&bytes, at + 4) as u64;
    let end = offset.checked_add(input.len() as u64)?;
    if end > size {
        return None;
    }
    let mut done = 0;
    while done < input.len() {
        let pos = offset as usize + done;
        let block = file_block(mount, &bytes, at, pos / BLOCK_SIZE)?;
        if !valid_data_block(mount, block) {
            return None;
        }
        let mut data = [0u8; BLOCK_SIZE];
        if !read_block(block, &mut data) {
            return None;
        }
        let within = pos % BLOCK_SIZE;
        let n = (BLOCK_SIZE - within).min(input.len() - done);
        data[within..within + n].copy_from_slice(&input[done..done + n]);
        if !crate::virtio::write_sector(block as u64, &data) {
            return None;
        }
        done += n;
    }
    Some(done)
}

pub(crate) fn write_path_range(path: &[u8], offset: u64, input: &[u8]) -> Option<usize> {
    let mount = unsafe { MOUNT }?;
    let mut current = mount.root_inode;
    for component in path
        .split(|byte| *byte == b'/')
        .filter(|part| !part.is_empty())
    {
        if component == b"." {
            continue;
        }
        if component == b".." {
            return None;
        }
        current = lookup_child(mount, current, component)?;
    }
    write_inode_range(current, offset, input)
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
        bitmap_block: word(&bytes, 24),
        inode_table_block: word(&bytes, 28),
        data_block_start: word(&bytes, 36),
    };
    let bitmap_blocks = (mount.total_blocks as usize).div_ceil(BLOCK_SIZE * 8);
    let inode_blocks = (mount.inode_count as usize * INODE_SIZE).div_ceil(BLOCK_SIZE);
    let bitmap_end = (mount.bitmap_block as usize).checked_add(bitmap_blocks);
    let inode_end = (mount.inode_table_block as usize).checked_add(inode_blocks);
    let valid = word(&bytes, 0) == SFS_MAGIC
        && word(&bytes, 8) == BLOCK_SIZE as u32
        && mount.total_blocks != 0
        && mount.total_blocks as u64 <= capacity
        && mount.root_inode < mount.inode_count
        && mount.bitmap_block < mount.total_blocks
        && mount.inode_table_block < mount.total_blocks
        && mount.data_block_start < mount.total_blocks;
    let geometry_valid = bitmap_end.is_some_and(|end| end <= mount.data_block_start as usize)
        && inode_end.is_some_and(|end| end <= mount.data_block_start as usize)
        && bitmap_end.zip(inode_end).is_some_and(|(be, ie)| {
            be <= mount.inode_table_block as usize || ie <= mount.bitmap_block as usize
        });
    if !valid || !geometry_valid {
        write_str("storage: invalid SFS superblock\r\n");
        return false;
    }
    // Refuse to mount if any block occupied by the superblock/bitmap/inode
    // table is marked free; a future allocator would otherwise overwrite it.
    let metadata_end = core::cmp::max(
        mount.inode_table_block as usize + inode_blocks,
        mount.bitmap_block as usize + bitmap_blocks,
    );
    let mut cached_sector = u32::MAX;
    let mut bitmap = [0u8; BLOCK_SIZE];
    for block in 0..metadata_end {
        let bitmap_byte = block / 8;
        let bitmap_sector = mount.bitmap_block as usize + bitmap_byte / BLOCK_SIZE;
        if bitmap_sector >= mount.total_blocks as usize {
            write_str("storage: bitmap outside volume block=");
            write_u64(block as u64);
            write_str("\r\n");
            return false;
        }
        if cached_sector != bitmap_sector as u32 {
            if !read_block(bitmap_sector as u32, &mut bitmap) {
                write_str("storage: bitmap read failed block=");
                write_u64(bitmap_sector as u64);
                write_str("\r\n");
                return false;
            }
            cached_sector = bitmap_sector as u32;
        }
        if bitmap[bitmap_byte % BLOCK_SIZE] & (1 << (block % 8)) == 0 {
            write_str("storage: SFS metadata bitmap invalid block=");
            write_u64(block as u64);
            write_str("\r\n");
            return false;
        }
    }
    let mut root = [0u8; BLOCK_SIZE];
    let Some(root_at) = inode(mount, mount.root_inode, &mut root) else {
        write_str("storage: root inode unreadable\r\n");
        return false;
    };
    if word(&root, root_at) != INODE_DIR {
        write_str("storage: root inode is not a directory\r\n");
        return false;
    }
    unsafe {
        MOUNT = Some(mount);
    }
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
    let Some(mount) = (unsafe { MOUNT }) else {
        return false;
    };
    let mut root = [0u8; BLOCK_SIZE];
    let Some(offset) = inode(mount, mount.root_inode, &mut root) else {
        return false;
    };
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
        let Some(child_offset) = inode(mount, child, &mut child_inode) else {
            return false;
        };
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
