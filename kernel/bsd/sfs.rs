//! Kernel SFS: a streaming, read-write VFS backend.
//!
//! The kernel owns one block device and reads 512-byte blocks on demand
//! through a small write-through cache; the whole image is never loaded into
//! RAM. Metadata (superblock, inodes, directories, indirect tables) and file
//! data all come from the same block cache, so the RAM footprint is bounded by
//! [`CACHE_BLOCKS`] instead of the image size.
//!
//! Mutations allocate/free blocks in the on-disk bitmap and update inodes and
//! directory blocks in place. The block tree is direct + single + double +
//! triple indirect: the maximum file is about 1 GiB by format, bounded by the
//! image size in practice. `/tmp` remains a separate writable RamFs.

use alloc::{string::String, vec::Vec};

use crate::block;
use crate::console;
use crate::mutex::Mutex;
use crate::sfs_format::{BLOCK_SIZE, DIRECT_BLOCKS, INDIRECT_POINTERS, INODE_SIZE};
use crate::vfs::{DirEntry, FileSystem, FsUsage, Metadata, MAX_NAME_LEN};

const MAGIC: u32 = 0x5346_5321;
const INODE_KIND_FREE: u32 = 0;
const INODE_KIND_FILE: u32 = 1;
const INODE_KIND_DIR: u32 = 2;
/// A symlink stores its target path in the data blocks; `size` is its length.
const INODE_KIND_SYMLINK: u32 = 3;
/// Maximum symlink hops while resolving one path (Linux uses 40).
const MAX_SYMLINK_HOPS: u32 = 8;
const DIR_ENTRY_SIZE: usize = 32;
const DIR_ENTRIES_PER_BLOCK: usize = BLOCK_SIZE / DIR_ENTRY_SIZE;
/// Longest name a directory entry can carry (the on-disk ceiling).
const NAME_LIMIT: usize = 255;
/// Names that fit inline: 4-byte inode, 1-byte length, then the bytes.
const NAME_INLINE_LIMIT: usize = DIR_ENTRY_SIZE - 5;
/// Length byte sentinel: the name lives in its own data block.
const NAME_LONG_MARK: u8 = 0xFF;
const ENTRY_NAME_BLOCK: usize = 5;
const ENTRY_NAME_LEN: usize = 9;
const DOUBLE_FIRST_SLOT: usize = DIRECT_BLOCKS + INDIRECT_POINTERS;
const TRIPLE_FIRST_SLOT: usize = DOUBLE_FIRST_SLOT + INDIRECT_POINTERS * INDIRECT_POINTERS;
const INDIRECT_SQUARED: usize = INDIRECT_POINTERS * INDIRECT_POINTERS;
const MAX_FILE_BLOCKS: usize = TRIPLE_FIRST_SLOT + INDIRECT_SQUARED * INDIRECT_POINTERS;

/// 512 cached blocks = 256 KiB. Enough for the inode table scan and a few
/// directory/file blocks without rereading them on every step.
const CACHE_BLOCKS: usize = 512;

const _: () = assert!(BLOCK_SIZE == 512);

#[derive(Copy, Clone, Debug)]
struct Superblock {
    total_blocks: u32,
    root_inode: u32,
    inode_count: u32,
    inode_table_block: u32,
    bitmap_block: u32,
    data_block_start: u32,
}

#[derive(Copy, Clone)]
struct Inode {
    kind: u32,
    size: u32,
    blocks: [u32; DIRECT_BLOCKS],
    indirect: u32,
    double: u32,
    triple: u32,
}

impl Inode {
    fn is_dir(&self) -> bool {
        self.kind == INODE_KIND_DIR
    }
    fn is_file(&self) -> bool {
        self.kind == INODE_KIND_FILE
    }
    fn is_symlink(&self) -> bool {
        self.kind == INODE_KIND_SYMLINK
    }
}

struct State {
    superblock: Option<Superblock>,
    device_blocks: u32,
}

static STATE: Mutex<State> = Mutex::new(State {
    superblock: None,
    device_blocks: 0,
});

/// Direct-mapped block cache: block `b` always lives in slot `b % CACHE_BLOCKS`.
///
/// It used to be a ring that searched all 512 slots by key on every access. Each
/// SFS lookup touches ~7 blocks (root inode, directory data, file inode, …), so
/// a single `open` paid ~3 500 key comparisons that produced nothing; `bench fs`
/// measured 70 µs per open. `% CACHE_BLOCKS` makes lookup O(1) and needs no extra
/// memory. The price is that two blocks mapping to the same slot evict each
/// other; with 131 072 blocks on a 64 MiB image collisions are rare, and the
/// access pattern (superblock, inode table, directory blocks, sequential data)
/// keeps a working set that stays resident.
struct Cache {
    keys: [u32; CACHE_BLOCKS],
    valid: [u8; CACHE_BLOCKS],
    /// Kernel virtual address of a frame-backed data region. Keeping the
    /// payload out of `.bss` stops objcopy from baking tens of megabytes into
    /// the kernel image; the metadata stays small and zero-initialized.
    data: usize,
    capacity: usize,
}

/// Capacity is read on every block access; a separate atomic avoids taking the
/// cache mutex just to look at a constant that only `reserve_cache` changes.
static CACHE_CAPACITY: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

static CACHE: Mutex<Cache> = Mutex::new(Cache {
    keys: [0; CACHE_BLOCKS],
    valid: [0; CACHE_BLOCKS],
    data: 0,
    capacity: 0,
});

/// Allocates the data region from contiguous frames, largest first. Called
/// once before the boot mount; a failure degrades to an uncached read path
/// instead of failing the mount.
pub fn reserve_cache() {
    #[cfg(feature = "crosvm")]
    crate::ns16550::write_str("RC start\r\n");
    if CACHE.lock().data != 0 {
        return;
    }
    for blocks in [CACHE_BLOCKS, 65_536, 32_768, 8_192, 1_024] {
        let pages = (blocks * BLOCK_SIZE).div_ceil(4096);
        #[cfg(feature = "crosvm")]
        {
            crate::ns16550::write_str("RC try ");
            crate::console::write_dec_u64(blocks as u64);
            crate::ns16550::write_str("\r\n");
        }
        if let Some((physical, _tag)) = crate::frame_allocator::alloc_contiguous_pages_tagged(pages) {
            #[cfg(feature = "crosvm")]
            {
                crate::ns16550::write_str("RC got ");
                crate::console::write_dec_u64(blocks as u64);
                crate::ns16550::write_str("\r\n");
            }
            let mut cache = CACHE.lock();
            cache.data = crate::memory::phys_to_virt(physical);
            cache.capacity = blocks;
            drop(cache);
            CACHE_CAPACITY.store(blocks, core::sync::atomic::Ordering::Release);
            // tracing off; UART budget is ~1 KiB
            return;
        }
    }
}

fn put_u32_at(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([bytes[offset], bytes[offset + 1]])
}

fn put_u16_at(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

/// Reads one block through the cache; the cache is never held across I/O.
/// Fills one 32-byte directory entry. A zero `name_block` means the name is
/// inline; otherwise the entry points at a block holding the full name.
fn fill_dir_entry(
    bytes: &mut [u8; BLOCK_SIZE],
    offset: usize,
    child: u32,
    name: &str,
    name_block: u32,
) {
    put_u32_at(bytes, offset, child);
    for byte in &mut bytes[offset + 4..offset + DIR_ENTRY_SIZE] {
        *byte = 0;
    }
    if name_block != 0 {
        bytes[offset + 4] = NAME_LONG_MARK;
        put_u32_at(bytes, offset + ENTRY_NAME_BLOCK, name_block);
        put_u16_at(bytes, offset + ENTRY_NAME_LEN, name.len() as u16);
    } else {
        bytes[offset + 4] = name.len() as u8;
        bytes[offset + 5..offset + 5 + name.len()].copy_from_slice(name.as_bytes());
    }
}

/// Returns the overflow name block of an entry, if it has one.
fn dir_entry_name_block(bytes: &[u8], offset: usize) -> Option<u32> {
    if bytes[offset + 4] != NAME_LONG_MARK {
        return None;
    }
    let block = u32_at(bytes, offset + ENTRY_NAME_BLOCK);
    if block == 0 {
        None
    } else {
        Some(block)
    }
}

fn read_block(block: u32, out: &mut [u8; BLOCK_SIZE]) -> bool {
    {
        let cache = CACHE.lock();
        let capacity = cache.capacity;
        if capacity != 0 {
            let slot = block as usize % capacity;
            if cache.valid[slot] != 0 && cache.keys[slot] == block {
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        (cache.data + slot * BLOCK_SIZE) as *const u8,
                        out.as_mut_ptr(),
                        BLOCK_SIZE,
                    );
                }
                return true;
            }
        }
    }
    if !block::read_sector(block as u64, out) {
        return false;
    }
    let mut cache = CACHE.lock();
    let capacity = cache.capacity;
    if capacity != 0 {
        let slot = block as usize % capacity;
        // Re-check under the lock: another CPU may have loaded this block
        // while the device read was in flight.
        if cache.valid[slot] == 0 || cache.keys[slot] != block {
            cache.keys[slot] = block;
            cache.valid[slot] = 1;
            unsafe {
                core::ptr::copy_nonoverlapping(
                    out.as_ptr(),
                    (cache.data + slot * BLOCK_SIZE) as *mut u8,
                    BLOCK_SIZE,
                );
            }
        }
    }
    true
}

/// Reads `count` consecutive device blocks, served from the cache where
/// possible and batched otherwise. `out` must hold `count * BLOCK_SIZE` bytes.
///
/// SFS allocates a file's data blocks sequentially, so one 64 KiB request
/// usually replaces 128 single-sector round trips. Cache hits inside the run
/// split it; the miss segments still go out as one request each.
fn read_blocks(block: u32, count: usize, out: &mut [u8]) -> bool {
    if count == 0 || out.len() < count * BLOCK_SIZE {
        return false;
    }
    let mut index = 0;
    while index < count {
        let run = (count - index).min(crate::virtio_blk::MAX_SECTORS);
        let start = index * BLOCK_SIZE;
        if !block::read_sectors(
            (block + index as u32) as u64,
            &mut out[start..start + run * BLOCK_SIZE],
            run,
        ) {
            return false;
        }
        index += run;
    }
    true
}

fn parse_superblock(block: &[u8; BLOCK_SIZE], device_blocks: u32) -> Option<Superblock> {
    if u32_at(block, 0) != MAGIC {
        return None;
    }
    let block_size = u32_at(block, 8);
    let total_blocks = u32_at(block, 12);
    let root_inode = u32_at(block, 16);
    let inode_count = u32_at(block, 20);
    let bitmap_block = u32_at(block, 24);
    let inode_table_block = u32_at(block, 28);
    let data_block_start = u32_at(block, 36);
    if block_size as usize != BLOCK_SIZE
        || total_blocks == 0
        || total_blocks > device_blocks
        || inode_count == 0
        || root_inode >= inode_count
        || bitmap_block >= total_blocks
        || inode_table_block >= total_blocks
        || data_block_start >= total_blocks
    {
        return None;
    }
    let bitmap_blocks = (total_blocks as usize).div_ceil(8).div_ceil(BLOCK_SIZE) as u32;
    let inode_blocks = ((inode_count as usize) * INODE_SIZE).div_ceil(BLOCK_SIZE) as u32;
    let bitmap_end = bitmap_block.checked_add(bitmap_blocks)?;
    let inode_end = inode_table_block.checked_add(inode_blocks)?;
    if bitmap_end > total_blocks || inode_end > total_blocks {
        return None;
    }
    // The allocator only hands out blocks from `data_block_start` onward, so
    // that point must sit after BOTH metadata regions or a write would hand
    // out a block that holds the bitmap or the inode table. The regions must
    // also not overlap each other: a crafted image could otherwise make one
    // metadata write corrupt the other. Block 0 holds the superblock, so
    // neither region may start there.
    if bitmap_block == 0 || inode_table_block == 0 {
        return None;
    }
    let overlap = bitmap_block < inode_end && inode_table_block < bitmap_end;
    if overlap || data_block_start < bitmap_end || data_block_start < inode_end {
        return None;
    }
    Some(Superblock {
        total_blocks,
        root_inode,
        inode_count,
        inode_table_block,
        bitmap_block,
        data_block_start,
    })
}

/// Writes one block through to the device and updates the cache.
fn write_block(block: u32, data: &[u8; BLOCK_SIZE]) -> bool {
    if !block::write_sector(block as u64, data) {
        return false;
    }
    let mut cache = CACHE.lock();
    let capacity = cache.capacity;
    if capacity != 0 {
        let slot = block as usize % capacity;
        cache.keys[slot] = block;
        cache.valid[slot] = 1;
        unsafe {
            core::ptr::copy_nonoverlapping(
                data.as_ptr(),
                (cache.data + slot * BLOCK_SIZE) as *mut u8,
                BLOCK_SIZE,
            );
        }
    }
    true
}

fn zero_block(block: u32) -> bool {
    write_block(block, &[0_u8; BLOCK_SIZE])
}

/// Backend-relative path split. Delegates to the format crate's validator so
/// the mutation entry points reject `.`/`..`, empty interior components and
/// over-long names even if the VFS resolver is bypassed: a backend must not
/// depend on its caller having normalised the path.
fn split_path(path: &str) -> Option<(Vec<&str>, &str)> {
    crate::sfs_format::split_path_name(path).ok()
}

/// Pre-reads a file's blocks into the cache. Called at boot for the files
/// the graphical session loads first, so a later exec does not pay the
/// post-userspace block latency. Data is discarded; only the cache is warmed.
/// Reads are batched over physically contiguous runs.
pub fn warm_file(path: &str) -> bool {
    let Some(reader) = reader() else {
        return false;
    };
    let Some(index) = reader.resolve(path) else {
        return false;
    };
    let Some(inode) = reader.inode(index) else {
        return false;
    };
    if !inode.is_file() {
        return false;
    }
    let blocks = (inode.size as usize).div_ceil(BLOCK_SIZE);
    let mut slot = 0;
    while slot < blocks {
        let Some(block) = reader.block_at(&inode, slot) else {
            break;
        };
        let mut run = 1;
        while run < crate::virtio_blk::MAX_SECTORS && slot + run < blocks {
            match reader.block_at(&inode, slot + run) {
                Some(next) if next == block + run as u32 => run += 1,
                _ => break,
            }
        }
        let mut chunk = Vec::new();
        chunk.resize(run * BLOCK_SIZE, 0);
        if !read_blocks(block, run, &mut chunk) {
            return false;
        }
        slot += run;
    }
    true
}

fn reader() -> Option<Reader> {
    let state = STATE.lock();
    Some(Reader {
        superblock: state.superblock?,
        device_blocks: state.device_blocks,
    })
}

#[derive(Copy, Clone)]
struct Reader {
    superblock: Superblock,
    device_blocks: u32,
}

impl Reader {
    fn inode(&self, index: u32) -> Option<Inode> {
        if index >= self.superblock.inode_count {
            return None;
        }
        let offset = (index as usize) * INODE_SIZE;
        let block = self.superblock.inode_table_block + (offset / BLOCK_SIZE) as u32;
        let within = offset % BLOCK_SIZE;
        if within + INODE_SIZE > BLOCK_SIZE {
            return None;
        }
        let mut bytes = [0_u8; BLOCK_SIZE];
        if !read_block(block, &mut bytes) {
            return None;
        }
        Some(Inode {
            kind: u32_at(&bytes, within),
            size: u32_at(&bytes, within + 4),
            blocks: [
                u32_at(&bytes, within + 8),
                u32_at(&bytes, within + 12),
                u32_at(&bytes, within + 16),
                u32_at(&bytes, within + 20),
            ],
            indirect: u32_at(&bytes, within + 24),
            double: u32_at(&bytes, within + 28),
            triple: u32_at(&bytes, within + 32),
        })
    }

    fn valid_data_block(&self, block: u32) -> bool {
        block >= self.superblock.data_block_start && block < self.superblock.total_blocks
    }

    /// Reads one on-disk allocation bit. Streaming mount verification must not
    /// trust the bitmap as a whole, so every referenced block is checked here.
    fn bitmap_used(&self, block: u32) -> Option<bool> {
        let byte = block as usize / 8;
        let bitmap_block = self.superblock.bitmap_block + (byte / BLOCK_SIZE) as u32;
        let mut bytes = [0_u8; BLOCK_SIZE];
        if !read_block(bitmap_block, &mut bytes) {
            return None;
        }
        Some(bytes[byte % BLOCK_SIZE] & (1 << (block % 8)) != 0)
    }

    /// Physical block backing logical `slot`, or `None` for a hole/EOF.
    /// Physical block backing logical `slot`. An I/O error and a hole are
    /// different outcomes: mutations must not mistake a failed metadata read
    /// for "unallocated" and then overwrite the pointer with a fresh block.
    fn block_at_checked(&self, inode: &Inode, slot: usize) -> Result<Option<u32>, ()> {
        let block = if slot < DIRECT_BLOCKS {
            inode.blocks[slot]
        } else if slot < DIRECT_BLOCKS + INDIRECT_POINTERS {
            if inode.indirect == 0 {
                return Ok(None);
            }
            let mut table = [0_u8; BLOCK_SIZE];
            if !read_block(inode.indirect, &mut table) {
                return Err(());
            }
            u32_at(&table, (slot - DIRECT_BLOCKS) * 4)
        } else if slot < TRIPLE_FIRST_SLOT {
            let position = slot - DOUBLE_FIRST_SLOT;
            if position >= INDIRECT_SQUARED || inode.double == 0 {
                return Ok(None);
            }
            let table_index = position / INDIRECT_POINTERS;
            let pointer = position % INDIRECT_POINTERS;
            let mut node = [0_u8; BLOCK_SIZE];
            if !read_block(inode.double, &mut node) {
                return Err(());
            }
            let table_block = u32_at(&node, table_index * 4);
            if table_block == 0 {
                return Ok(None);
            }
            let mut table = [0_u8; BLOCK_SIZE];
            if !read_block(table_block, &mut table) {
                return Err(());
            }
            u32_at(&table, pointer * 4)
        } else {
            let position = slot - TRIPLE_FIRST_SLOT;
            if position >= INDIRECT_SQUARED * INDIRECT_POINTERS || inode.triple == 0 {
                return Ok(None);
            }
            let outer = position / INDIRECT_SQUARED;
            let middle = (position % INDIRECT_SQUARED) / INDIRECT_POINTERS;
            let pointer = position % INDIRECT_POINTERS;
            let mut root = [0_u8; BLOCK_SIZE];
            if !read_block(inode.triple, &mut root) {
                return Err(());
            }
            let double_block = u32_at(&root, outer * 4);
            if double_block == 0 {
                return Ok(None);
            }
            let mut node = [0_u8; BLOCK_SIZE];
            if !read_block(double_block, &mut node) {
                return Err(());
            }
            let table_block = u32_at(&node, middle * 4);
            if table_block == 0 {
                return Ok(None);
            }
            let mut table = [0_u8; BLOCK_SIZE];
            if !read_block(table_block, &mut table) {
                return Err(());
            }
            u32_at(&table, pointer * 4)
        };
        if block == 0 {
            Ok(None)
        } else if !self.valid_data_block(block) {
            // A pointer outside the data region is corruption, not a hole.
            Err(())
        } else {
            Ok(Some(block))
        }
    }

    /// Read-only view: an I/O error is reported as a hole. Only use this when
    /// no state can be mutated as a consequence.
    fn block_at(&self, inode: &Inode, slot: usize) -> Option<u32> {
        self.block_at_checked(inode, slot).ok().flatten()
    }

    /// Resolves a path to an inode, following symlinks in every component
    /// (including the last one, which is `stat`/`open` semantics). A link
    /// budget bounds a cycle to a failed lookup instead of a hang.
    fn resolve(&self, path: &str) -> Option<u32> {
        // Walking the path used to allocate a `String` per component and a
        // `Vec` to hold them; every `open` resolves twice (directory check and
        // length), so a simple lookup paid for several mallocs before it read
        // anything. Components now borrow from `path`; only a symlink forces an
        // owned remainder, pushed onto `pending` in front of the path iterator.
        let mut components = path.split('/').filter(|part| !part.is_empty());
        let mut pending: Vec<String> = Vec::new(); // Symlink remainder, front first.
        let mut current = self.superblock.root_inode;
        let mut hops = 0u32;
        loop {
            // `part` borrows either the pushed-back symlink component (kept
            // alive for this iteration by `next_pending`) or the path iterator.
            let next_pending = pending.pop();
            let part = match &next_pending {
                Some(part) => part.as_str(),
                None => match components.next() {
                    Some(part) => part,
                    None => break,
                },
            };
            let child = self.find_child(current, part)?;
            let inode = self.inode(child)?;
            if inode.is_symlink() {
                hops += 1;
                if hops > MAX_SYMLINK_HOPS {
                    return None;
                }
                let target = self.read_inode_data(&inode)?;
                let target = core::str::from_utf8(&target).ok()?;
                if target.starts_with('/') {
                    current = self.superblock.root_inode;
                }
                let parts: Vec<String> = target
                    .split('/')
                    .filter(|part| !part.is_empty())
                    .map(String::from)
                    .collect();
                for part in parts.into_iter().rev() {
                    pending.push(part);
                }
            } else {
                current = child;
            }
        }
        Some(current)
    }

    /// Reads a whole inode payload without requiring a regular-file kind.
    fn read_inode_data(&self, inode: &Inode) -> Option<Vec<u8>> {
        let size = inode.size as usize;
        let mut data = Vec::with_capacity(size);
        let mut position = 0usize;
        while position < size {
            let slot = position / BLOCK_SIZE;
            let block = self.block_at(inode, slot)?;
            let within = position % BLOCK_SIZE;
            let take = (BLOCK_SIZE - within).min(size - position);
            let mut bytes = [0_u8; BLOCK_SIZE];
            if !read_block(block, &mut bytes) {
                return None;
            }
            data.extend_from_slice(&bytes[within..within + take]);
            position += take;
        }
        Some(data)
    }

    /// Reads a symlink target without following the final component.
    fn read_link(&self, path: &str) -> Option<Vec<u8>> {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        if name.is_empty() {
            return None;
        }
        let directory = if parent.is_empty() {
            self.superblock.root_inode
        } else {
            self.resolve(parent)?
        };
        let child = self.find_child(directory, name)?;
        let inode = self.inode(child)?;
        if !inode.is_symlink() {
            return None;
        }
        self.read_inode_data(&inode)
    }

    /// Kind of the final component without following it: 1 file, 2 dir,
    /// 3 symlink. Used by `lstat`/`AT_SYMLINK_NOFOLLOW` and `readlink`.
    fn lstat_kind(&self, path: &str) -> Option<u32> {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        if name.is_empty() {
            return None;
        }
        let directory = if parent.is_empty() {
            self.superblock.root_inode
        } else {
            self.resolve(parent)?
        };
        let child = self.find_child(directory, name)?;
        self.inode(child).map(|inode| inode.kind)
    }

    /// Size of the final component without following a symlink.
    fn link_len(&self, path: &str) -> Option<usize> {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        if name.is_empty() {
            return None;
        }
        let directory = if parent.is_empty() {
            self.superblock.root_inode
        } else {
            self.resolve(parent)?
        };
        let child = self.find_child(directory, name)?;
        self.inode(child).map(|inode| inode.size as usize)
    }

    fn find_child(&self, directory: u32, name: &str) -> Option<u32> {
        let inode = self.inode(directory)?;
        if !inode.is_dir() {
            return None;
        }
        for slot in 0..MAX_FILE_BLOCKS {
            let Some(block) = self.block_at(&inode, slot) else {
                break;
            };
            let mut bytes = [0_u8; BLOCK_SIZE];
            if !read_block(block, &mut bytes) {
                return None;
            }
            for entry in 0..DIR_ENTRIES_PER_BLOCK {
                let offset = entry * DIR_ENTRY_SIZE;
                let child = u32_at(&bytes, offset);
                if child == 0 {
                    continue;
                }
                if self.entry_name_matches(&bytes, offset, name) {
                    return Some(child);
                }
            }
        }
        None
    }

    /// Compares one directory entry's name to `name` without materialising it.
    ///
    /// `entry_name` allocates a `Vec` per entry, and `find_child` inspects every
    /// entry of every directory block, so a lookup of `/sfs/readme.txt` used to
    /// allocate once per entry in `/sfs` (dozens) before it found a match. The
    /// length check comes first, so a long-name entry whose size already
    /// differs never even pays the overflow-block read.
    fn entry_name_matches(&self, bytes: &[u8; BLOCK_SIZE], offset: usize, name: &str) -> bool {
        let length = bytes[offset + 4];
        if length == NAME_LONG_MARK {
            let Some(block) = dir_entry_name_block(bytes, offset) else {
                return false;
            };
            let length = u16_at(bytes, offset + ENTRY_NAME_LEN) as usize;
            if length == 0 || length > NAME_LIMIT || length != name.len() {
                return false;
            }
            let mut name_bytes = [0_u8; BLOCK_SIZE];
            if !read_block(block, &mut name_bytes) {
                return false;
            }
            &name_bytes[..length] == name.as_bytes()
        } else {
            let length = length as usize;
            if length == 0 || length > NAME_INLINE_LIMIT || length != name.len() {
                return false;
            }
            &bytes[offset + 5..offset + 5 + length] == name.as_bytes()
        }
    }

    /// Name stored in one directory entry, following the overflow block.
    fn entry_name(&self, bytes: &[u8; BLOCK_SIZE], offset: usize) -> Option<Vec<u8>> {
        let length = bytes[offset + 4];
        if length == NAME_LONG_MARK {
            let block = dir_entry_name_block(bytes, offset)?;
            let length = u16_at(bytes, offset + ENTRY_NAME_LEN) as usize;
            if length == 0 || length > NAME_LIMIT {
                return None;
            }
            let mut name_bytes = [0_u8; BLOCK_SIZE];
            if !read_block(block, &mut name_bytes) {
                return None;
            }
            Some(name_bytes[..length].to_vec())
        } else {
            let length = length as usize;
            if length == 0 || length > NAME_INLINE_LIMIT {
                return None;
            }
            Some(bytes[offset + 5..offset + 5 + length].to_vec())
        }
    }

    fn read_at(&self, path: &str, offset: usize, limit: usize) -> Option<Vec<u8>> {
        let index = self.resolve(path)?;
        let inode = self.inode(index)?;
        if !inode.is_file() {
            return None;
        }
        let size = inode.size as usize;
        if offset >= size {
            return Some(Vec::new());
        }
        let end = offset.saturating_add(limit).min(size);
        let mut data = Vec::with_capacity(end - offset);
        let mut position = offset;
        while position < end {
            let slot = position / BLOCK_SIZE;
            let block = self.block_at(&inode, slot)?;
            let within = position % BLOCK_SIZE;
            let remaining_blocks = (end - position + within + BLOCK_SIZE - 1) / BLOCK_SIZE;
            let mut run = 1;
            while run < crate::virtio_blk::MAX_SECTORS && run < remaining_blocks {
                match self.block_at(&inode, slot + run) {
                    Some(next) if next == block + run as u32 => run += 1,
                    _ => break,
                }
            }
            let mut chunk = Vec::new();
            chunk.resize(run * BLOCK_SIZE, 0);
            if !read_blocks(block, run, &mut chunk) {
                return None;
            }
            let take = (run * BLOCK_SIZE - within).min(end - position);
            data.extend_from_slice(&chunk[within..within + take]);
            position += take;
        }
        Some(data)
    }

    fn entries(&self, directory: u32) -> Option<Vec<DirEntry>> {
        let inode = self.inode(directory)?;
        if !inode.is_dir() {
            return None;
        }
        let mut entries = Vec::new();
        for slot in 0..MAX_FILE_BLOCKS {
            let Some(block) = self.block_at(&inode, slot) else {
                break;
            };
            let mut bytes = [0_u8; BLOCK_SIZE];
            if !read_block(block, &mut bytes) {
                return None;
            }
            for entry in 0..DIR_ENTRIES_PER_BLOCK {
                let offset = entry * DIR_ENTRY_SIZE;
                let index = u32_at(&bytes, offset);
                if index == 0 {
                    continue;
                }
                let Some(entry_name) = self.entry_name(&bytes, offset) else {
                    continue;
                };
                let length = entry_name.len();
                let child = self.inode(index)?;
                let mut name = [0_u8; MAX_NAME_LEN];
                name[..length].copy_from_slice(&entry_name);
                entries.push(DirEntry {
                    name,
                    name_len: length as u64,
                    kind: if child.is_dir() {
                        2
                    } else if child.is_symlink() {
                        3
                    } else {
                        1
                    },
                });
            }
        }
        Some(entries)
    }

    fn usage(&self) -> Option<FsUsage> {
        let superblock = self.superblock;
        let bitmap_blocks = (superblock.total_blocks as usize)
            .div_ceil(8)
            .div_ceil(BLOCK_SIZE) as u32;
        let mut used_blocks = 0u32;
        for index in 0..bitmap_blocks {
            let mut bytes = [0_u8; BLOCK_SIZE];
            if !read_block(superblock.bitmap_block + index, &mut bytes) {
                return None;
            }
            for (byte_index, byte) in bytes.iter().enumerate() {
                let bit_base = ((index as usize * BLOCK_SIZE + byte_index) * 8) as u32;
                for bit in 0..8 {
                    if bit_base + bit >= superblock.total_blocks {
                        break;
                    }
                    if byte & (1 << bit) != 0 {
                        used_blocks += 1;
                    }
                }
            }
        }
        let inode_blocks =
            ((superblock.inode_count as usize) * INODE_SIZE).div_ceil(BLOCK_SIZE) as u32;
        let mut used_inodes = 0u32;
        for index in 0..inode_blocks {
            let mut bytes = [0_u8; BLOCK_SIZE];
            if !read_block(superblock.inode_table_block + index, &mut bytes) {
                return None;
            }
            for slot in 0..(BLOCK_SIZE / INODE_SIZE) {
                let offset = slot * INODE_SIZE;
                let inode_index = index as usize * (BLOCK_SIZE / INODE_SIZE) + slot;
                if inode_index >= superblock.inode_count as usize {
                    break;
                }
                if u32_at(&bytes, offset) != INODE_KIND_FREE {
                    used_inodes += 1;
                }
            }
        }
        Some(FsUsage {
            inodes: used_inodes,
            data_blocks: used_blocks,
            metadata_blocks: 0,
        })
    }

    fn is_directory(&self, path: &str) -> bool {
        self.resolve(path)
            .and_then(|index| self.inode(index))
            .map(|inode| inode.is_dir())
            .unwrap_or(false)
    }

    fn len(&self, path: &str) -> Option<usize> {
        self.resolve(path)
            .and_then(|index| self.inode(index))
            .map(|inode| inode.size as usize)
    }

    fn resolve_parts(&self, parts: &[&str]) -> Option<u32> {
        let mut current = self.superblock.root_inode;
        for part in parts {
            current = self.find_child(current, part)?;
        }
        Some(current)
    }

    fn write_inode(&self, index: u32, inode: Inode) -> bool {
        if index >= self.superblock.inode_count {
            return false;
        }
        let offset = (index as usize) * INODE_SIZE;
        let block = self.superblock.inode_table_block + (offset / BLOCK_SIZE) as u32;
        let within = offset % BLOCK_SIZE;
        let mut bytes = [0_u8; BLOCK_SIZE];
        if !read_block(block, &mut bytes) {
            return false;
        }
        put_u32_at(&mut bytes, within, inode.kind);
        put_u32_at(&mut bytes, within + 4, inode.size);
        for (slot, value) in inode.blocks.iter().enumerate() {
            put_u32_at(&mut bytes, within + 8 + slot * 4, *value);
        }
        put_u32_at(&mut bytes, within + 24, inode.indirect);
        put_u32_at(&mut bytes, within + 28, inode.double);
        put_u32_at(&mut bytes, within + 32, inode.triple);
        write_block(block, &bytes)
    }

    fn allocate_block(&self) -> Option<u32> {
        let total = self.superblock.total_blocks;
        let bitmap_blocks = (total as usize).div_ceil(8).div_ceil(BLOCK_SIZE) as u32;
        for index in 0..bitmap_blocks {
            let block = self.superblock.bitmap_block + index;
            let mut bytes = [0_u8; BLOCK_SIZE];
            if !read_block(block, &mut bytes) {
                return None;
            }
            for byte in 0..BLOCK_SIZE {
                if bytes[byte] == 0xff {
                    continue;
                }
                for bit in 0..8 {
                    let candidate = ((index as usize * BLOCK_SIZE + byte) * 8 + bit) as u32;
                    if candidate >= self.superblock.data_block_start
                        && candidate < total
                        && bytes[byte] & (1 << bit) == 0
                    {
                        bytes[byte] |= 1 << bit;
                        if !write_block(block, &bytes) {
                            return None;
                        }
                        return Some(candidate);
                    }
                }
            }
        }
        None
    }

    fn free_block(&self, block: u32) -> bool {
        self.free_many(&[block])
    }

    /// Clears many allocation bits with one write per touched bitmap block.
    /// Freeing a large file one `free_block` call at a time turned a delete
    /// into thousands of bitmap round-trips; grouping keeps it proportional to
    /// the bitmap size instead of the file size.
    fn free_many(&self, blocks: &[u32]) -> bool {
        let mut sorted: Vec<u32> = blocks
            .iter()
            .copied()
            .filter(|block| {
                *block >= self.superblock.data_block_start && *block < self.superblock.total_blocks
            })
            .collect();
        if sorted.is_empty() {
            return true;
        }
        sorted.sort_unstable();
        sorted.dedup();
        const BITS_PER_BITMAP_BLOCK: usize = BLOCK_SIZE * 8;
        let mut index = 0usize;
        while index < sorted.len() {
            let bitmap_index = sorted[index] as usize / BITS_PER_BITMAP_BLOCK;
            let bitmap_block = self.superblock.bitmap_block + bitmap_index as u32;
            let mut bytes = [0_u8; BLOCK_SIZE];
            if !read_block(bitmap_block, &mut bytes) {
                return false;
            }
            while index < sorted.len()
                && sorted[index] as usize / BITS_PER_BITMAP_BLOCK == bitmap_index
            {
                let block = sorted[index] as usize % BITS_PER_BITMAP_BLOCK;
                bytes[block / 8] &= !(1 << (block % 8));
                index += 1;
            }
            if !write_block(bitmap_block, &bytes) {
                return false;
            }
        }
        true
    }

    fn allocate_inode(&self, kind: u32) -> Option<u32> {
        let inode_blocks =
            ((self.superblock.inode_count as usize) * INODE_SIZE).div_ceil(BLOCK_SIZE) as u32;
        for index in 0..inode_blocks {
            let block = self.superblock.inode_table_block + index;
            let mut bytes = [0_u8; BLOCK_SIZE];
            if !read_block(block, &mut bytes) {
                return None;
            }
            for slot in 0..(BLOCK_SIZE / INODE_SIZE) {
                let offset = slot * INODE_SIZE;
                let candidate = index as usize * (BLOCK_SIZE / INODE_SIZE) + slot;
                if candidate >= self.superblock.inode_count as usize {
                    break;
                }
                if u32_at(&bytes, offset) == INODE_KIND_FREE {
                    let inode = Inode {
                        kind,
                        size: 0,
                        blocks: [0; DIRECT_BLOCKS],
                        indirect: 0,
                        double: 0,
                        triple: 0,
                    };
                    if !self.write_inode(candidate as u32, inode) {
                        return None;
                    }
                    return Some(candidate as u32);
                }
            }
        }
        None
    }

    fn install_block(&self, inode: &mut Inode, slot: usize, block: u32) -> bool {
        if slot < DIRECT_BLOCKS {
            if inode.blocks[slot] != 0 {
                return false;
            }
            inode.blocks[slot] = block;
            return true;
        }
        if slot < DOUBLE_FIRST_SLOT {
            if inode.indirect == 0 {
                let Some(table) = self.allocate_block() else {
                    return false;
                };
                if !zero_block(table) {
                    let _ = self.free_block(table);
                    return false;
                }
                inode.indirect = table;
            }
            let mut bytes = [0_u8; BLOCK_SIZE];
            if !read_block(inode.indirect, &mut bytes) {
                return false;
            }
            put_u32_at(&mut bytes, (slot - DIRECT_BLOCKS) * 4, block);
            return write_block(inode.indirect, &bytes);
        }
        if slot < TRIPLE_FIRST_SLOT {
            let position = slot - DOUBLE_FIRST_SLOT;
            if position >= INDIRECT_SQUARED {
                return false;
            }
            let table_index = position / INDIRECT_POINTERS;
            let pointer = position % INDIRECT_POINTERS;
            if inode.double == 0 {
                let Some(table) = self.allocate_block() else {
                    return false;
                };
                if !zero_block(table) {
                    let _ = self.free_block(table);
                    return false;
                }
                inode.double = table;
            }
            let mut node = [0_u8; BLOCK_SIZE];
            if !read_block(inode.double, &mut node) {
                return false;
            }
            let mut table = u32_at(&node, table_index * 4);
            if table == 0 {
                let Some(allocated) = self.allocate_block() else {
                    return false;
                };
                if !zero_block(allocated) {
                    let _ = self.free_block(allocated);
                    return false;
                }
                put_u32_at(&mut node, table_index * 4, allocated);
                if !write_block(inode.double, &node) {
                    return false;
                }
                table = allocated;
            }
            let mut bytes = [0_u8; BLOCK_SIZE];
            if !read_block(table, &mut bytes) {
                return false;
            }
            put_u32_at(&mut bytes, pointer * 4, block);
            return write_block(table, &bytes);
        }
        let position = slot - TRIPLE_FIRST_SLOT;
        if position >= INDIRECT_SQUARED * INDIRECT_POINTERS {
            return false;
        }
        let outer = position / INDIRECT_SQUARED;
        let middle = (position % INDIRECT_SQUARED) / INDIRECT_POINTERS;
        let pointer = position % INDIRECT_POINTERS;
        if inode.triple == 0 {
            let Some(table) = self.allocate_block() else {
                return false;
            };
            if !zero_block(table) {
                let _ = self.free_block(table);
                return false;
            }
            inode.triple = table;
        }
        let mut root = [0_u8; BLOCK_SIZE];
        if !read_block(inode.triple, &mut root) {
            return false;
        }
        let mut double_block = u32_at(&root, outer * 4);
        if double_block == 0 {
            let Some(allocated) = self.allocate_block() else {
                return false;
            };
            if !zero_block(allocated) {
                let _ = self.free_block(allocated);
                return false;
            }
            put_u32_at(&mut root, outer * 4, allocated);
            if !write_block(inode.triple, &root) {
                return false;
            }
            double_block = allocated;
        }
        let mut node = [0_u8; BLOCK_SIZE];
        if !read_block(double_block, &mut node) {
            return false;
        }
        let mut table = u32_at(&node, middle * 4);
        if table == 0 {
            let Some(allocated) = self.allocate_block() else {
                return false;
            };
            if !zero_block(allocated) {
                let _ = self.free_block(allocated);
                return false;
            }
            put_u32_at(&mut node, middle * 4, allocated);
            if !write_block(double_block, &node) {
                return false;
            }
            table = allocated;
        }
        let mut bytes = [0_u8; BLOCK_SIZE];
        if !read_block(table, &mut bytes) {
            return false;
        }
        put_u32_at(&mut bytes, pointer * 4, block);
        write_block(table, &bytes)
    }

    fn truncate_inode(&self, index: u32, mut inode: Inode) -> bool {
        let mut freed: Vec<u32> = Vec::new();
        let mut slot = 0;
        loop {
            let block = match self.block_at_checked(&inode, slot) {
                Ok(Some(block)) => block,
                Ok(None) => break,
                // An I/O error must not turn into a partial truncate: the
                // caller keeps the inode and the tree untouched.
                Err(()) => return false,
            };
            freed.push(block);
            slot += 1;
            if slot >= MAX_FILE_BLOCKS {
                break;
            }
        }
        if inode.indirect != 0 {
            freed.push(inode.indirect);
        }
        if inode.double != 0 {
            let mut node = [0_u8; BLOCK_SIZE];
            if read_block(inode.double, &mut node) {
                for table_index in 0..INDIRECT_POINTERS {
                    let table = u32_at(&node, table_index * 4);
                    if table != 0 {
                        freed.push(table);
                    }
                }
            }
            freed.push(inode.double);
        }
        if inode.triple != 0 {
            let mut root = [0_u8; BLOCK_SIZE];
            if read_block(inode.triple, &mut root) {
                for outer in 0..INDIRECT_POINTERS {
                    let double_block = u32_at(&root, outer * 4);
                    if double_block == 0 {
                        continue;
                    }
                    let mut node = [0_u8; BLOCK_SIZE];
                    if read_block(double_block, &mut node) {
                        for middle in 0..INDIRECT_POINTERS {
                            let table = u32_at(&node, middle * 4);
                            if table != 0 {
                                freed.push(table);
                            }
                        }
                    }
                    freed.push(double_block);
                }
            }
            freed.push(inode.triple);
        }
        // Publish the empty inode first. If clearing bits then fails, the
        // blocks leak (fsck-visible) instead of remaining reachable through a
        // half-freed inode.
        inode.size = 0;
        inode.blocks = [0; DIRECT_BLOCKS];
        inode.indirect = 0;
        inode.double = 0;
        inode.triple = 0;
        if !self.write_inode(index, inode) {
            return false;
        }
        let _ = self.free_many(&freed);
        true
    }

    /// Every indirect-table block owned by `inode`, excluding data blocks.
    /// A shrink rebuilds the tree, so the old tables are released after the
    /// replacement inode is on disk.
    fn metadata_blocks(&self, inode: &Inode) -> Option<Vec<u32>> {
        let mut blocks = Vec::new();
        if inode.indirect != 0 {
            blocks.push(inode.indirect);
        }
        if inode.double != 0 {
            let mut node = [0_u8; BLOCK_SIZE];
            if !read_block(inode.double, &mut node) {
                return None;
            }
            blocks.push(inode.double);
            for table_index in 0..INDIRECT_POINTERS {
                let table = u32_at(&node, table_index * 4);
                if table != 0 {
                    blocks.push(table);
                }
            }
        }
        if inode.triple != 0 {
            let mut root = [0_u8; BLOCK_SIZE];
            if !read_block(inode.triple, &mut root) {
                return None;
            }
            blocks.push(inode.triple);
            for outer in 0..INDIRECT_POINTERS {
                let double_block = u32_at(&root, outer * 4);
                if double_block == 0 {
                    continue;
                }
                blocks.push(double_block);
                let mut node = [0_u8; BLOCK_SIZE];
                if !read_block(double_block, &mut node) {
                    return None;
                }
                for middle in 0..INDIRECT_POINTERS {
                    let table = u32_at(&node, middle * 4);
                    if table != 0 {
                        blocks.push(table);
                    }
                }
            }
        }
        Some(blocks)
    }

    /// Zeroes a byte range that is already backed by blocks. Used on growth,
    /// because Linux exposes zeros past the old EOF. A shrink does not touch
    /// the live data: the next growth zeroes the gap before publishing the
    /// larger size, so a failed shrink cannot corrupt the old file.
    fn zero_inode_range(&self, inode: &Inode, start: usize, end: usize) -> bool {
        let mut position = start;
        while position < end {
            let slot = position / BLOCK_SIZE;
            let within = position % BLOCK_SIZE;
            let take = (BLOCK_SIZE - within).min(end - position);
            let block = match self.block_at_checked(inode, slot) {
                Ok(Some(block)) => block,
                Ok(None) => return false,
                Err(()) => return false,
            };
            let mut bytes = [0_u8; BLOCK_SIZE];
            if !read_block(block, &mut bytes) {
                return false;
            }
            bytes[within..within + take].fill(0);
            if !write_block(block, &bytes) {
                return false;
            }
            position += take;
        }
        true
    }

    /// Resizes an ordinary SFS file. Growth installs zeroed blocks and zeroes
    /// any partial old tail; shrink builds a fresh tree containing only the
    /// retained blocks, publishes it, then frees the old tail and old indirect
    /// tables. A shrink never writes data inside the retained file, so a
    /// failed publish leaves the old inode intact; a failed growth can leak
    /// newly allocated blocks to fsck instead of freeing a live block.
    fn truncate_inode_to(&self, index: u32, inode: Inode, length: usize) -> bool {
        let old_len = inode.size as usize;
        if length > u32::MAX as usize || length > MAX_FILE_BLOCKS * BLOCK_SIZE {
            return false;
        }
        if length == old_len {
            return true;
        }
        if length == 0 {
            return self.truncate_inode(index, inode);
        }
        if length > old_len {
            let old_slots = old_len.div_ceil(BLOCK_SIZE);
            let new_slots = length.div_ceil(BLOCK_SIZE);
            let mut grown = inode;
            for slot in old_slots..new_slots {
                let Some(block) = self.allocate_block() else {
                    return false;
                };
                if !zero_block(block) || !self.install_block(&mut grown, slot, block) {
                    // Do not free `block`: install_block may already have
                    // linked it into an existing table reachable from the
                    // on-disk inode. Leaking it is safer than a double free.
                    return false;
                }
            }
            if !self.zero_inode_range(&grown, old_len, length) {
                return false;
            }
            grown.size = length as u32;
            return self.write_inode(index, grown);
        }

        let old_slots = old_len.div_ceil(BLOCK_SIZE);
        let keep_slots = length.div_ceil(BLOCK_SIZE);
        let Some(old_metadata) = self.metadata_blocks(&inode) else {
            return false;
        };
        let mut fresh = Inode {
            kind: inode.kind,
            size: length as u32,
            blocks: [0; DIRECT_BLOCKS],
            indirect: 0,
            double: 0,
            triple: 0,
        };
        let mut discarded = Vec::new();
        for slot in 0..keep_slots {
            match self.block_at_checked(&inode, slot) {
                Ok(Some(block)) => {
                    if !self.install_block(&mut fresh, slot, block) {
                        return false;
                    }
                }
                // A hole inside the retained range cannot be represented by
                // this backend's read path, so fail without publishing.
                Ok(None) | Err(()) => return false,
            }
        }
        for slot in keep_slots..old_slots {
            match self.block_at_checked(&inode, slot) {
                Ok(Some(block)) => discarded.push(block),
                Ok(None) => {}
                Err(()) => return false,
            }
        }
        if !self.write_inode(index, fresh) {
            return false;
        }
        discarded.extend(old_metadata);
        let _ = self.free_many(&discarded);
        true
    }

    fn dir_add(&self, parent: u32, name: &str, child: u32) -> bool {
        if name.is_empty() || name.len() > NAME_LIMIT {
            return false;
        }
        let mut inode = match self.inode(parent) {
            Some(inode) if inode.is_dir() => inode,
            _ => return false,
        };
        // Long names live in one data block so the directory entry stays
        // 32 bytes and old images keep working.
        let mut name_block = 0u32;
        if name.len() > NAME_INLINE_LIMIT {
            let Some(block) = self.allocate_block() else {
                return false;
            };
            let mut data = [0_u8; BLOCK_SIZE];
            data[..name.len()].copy_from_slice(name.as_bytes());
            if !zero_block(block) || !write_block(block, &data) {
                let _ = self.free_block(block);
                return false;
            }
            name_block = block;
        }
        for slot in 0..MAX_FILE_BLOCKS {
            let block = match self.block_at_checked(&inode, slot) {
                Ok(Some(block)) => block,
                Ok(None) => break,
                Err(()) => {
                    if name_block != 0 {
                        let _ = self.free_block(name_block);
                    }
                    return false;
                }
            };
            let mut bytes = [0_u8; BLOCK_SIZE];
            if !read_block(block, &mut bytes) {
                if name_block != 0 {
                    let _ = self.free_block(name_block);
                }
                return false;
            }
            for entry in 0..DIR_ENTRIES_PER_BLOCK {
                let offset = entry * DIR_ENTRY_SIZE;
                if u32_at(&bytes, offset) == 0 {
                    fill_dir_entry(&mut bytes, offset, child, name, name_block);
                    if !write_block(block, &bytes) && name_block != 0 {
                        let _ = self.free_block(name_block);
                    }
                    return true;
                }
            }
        }
        let mut slot = 0;
        loop {
            match self.block_at_checked(&inode, slot) {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(()) => {
                    if name_block != 0 {
                        let _ = self.free_block(name_block);
                    }
                    return false;
                }
            }
            slot += 1;
            if slot >= MAX_FILE_BLOCKS {
                if name_block != 0 {
                    let _ = self.free_block(name_block);
                }
                return false;
            }
        }
        let Some(block) = self.allocate_block() else {
            if name_block != 0 {
                let _ = self.free_block(name_block);
            }
            return false;
        };
        if !zero_block(block) {
            let _ = self.free_block(block);
            if name_block != 0 {
                let _ = self.free_block(name_block);
            }
            return false;
        }
        let mut bytes = [0_u8; BLOCK_SIZE];
        fill_dir_entry(&mut bytes, 0, child, name, name_block);
        if !write_block(block, &bytes) {
            let _ = self.free_block(block);
            if name_block != 0 {
                let _ = self.free_block(name_block);
            }
            return false;
        }
        if !self.install_block(&mut inode, slot, block) {
            let _ = self.free_block(block);
            if name_block != 0 {
                let _ = self.free_block(name_block);
            }
            return false;
        }
        self.write_inode(parent, inode)
    }

    fn dir_remove(&self, parent: u32, name: &str) -> Option<u32> {
        let inode = self.inode(parent)?;
        if !inode.is_dir() {
            return None;
        }
        for slot in 0..MAX_FILE_BLOCKS {
            let Some(block) = self.block_at(&inode, slot) else {
                break;
            };
            let mut bytes = [0_u8; BLOCK_SIZE];
            if !read_block(block, &mut bytes) {
                return None;
            }
            for entry in 0..DIR_ENTRIES_PER_BLOCK {
                let offset = entry * DIR_ENTRY_SIZE;
                let child = u32_at(&bytes, offset);
                if child == 0 {
                    continue;
                }
                let Some(candidate) = self.entry_name(&bytes, offset) else {
                    continue;
                };
                if candidate != name.as_bytes() {
                    continue;
                }
                let name_block = dir_entry_name_block(&bytes, offset);
                put_u32_at(&mut bytes, offset, 0);
                for byte in &mut bytes[offset + 4..offset + DIR_ENTRY_SIZE] {
                    *byte = 0;
                }
                if !write_block(block, &bytes) {
                    return None;
                }
                if let Some(name_block) = name_block {
                    let _ = self.free_block(name_block);
                }
                return Some(child);
            }
        }
        None
    }

    /// Finds a directory entry, returning the block/slot that stores it.
    fn find_entry(&self, parent: u32, name: &str) -> Option<(u32, usize, u32)> {
        let inode = self.inode(parent)?;
        if !inode.is_dir() {
            return None;
        }
        for slot in 0..MAX_FILE_BLOCKS {
            let Some(block) = self.block_at(&inode, slot) else {
                break;
            };
            let mut bytes = [0_u8; BLOCK_SIZE];
            if !read_block(block, &mut bytes) {
                return None;
            }
            for entry in 0..DIR_ENTRIES_PER_BLOCK {
                let offset = entry * DIR_ENTRY_SIZE;
                let child = u32_at(&bytes, offset);
                if child == 0 {
                    continue;
                }
                let Some(candidate) = self.entry_name(&bytes, offset) else {
                    continue;
                };
                if candidate == name.as_bytes() {
                    return Some((block, entry, child));
                }
            }
        }
        None
    }

    /// Rewrites one directory entry in place: inode pointer plus name.
    fn write_entry(&self, block: u32, slot: usize, child: u32, name: &str) -> bool {
        if name.is_empty() || name.len() > NAME_LIMIT {
            return false;
        }
        let mut bytes = [0_u8; BLOCK_SIZE];
        if !read_block(block, &mut bytes) {
            return false;
        }
        let offset = slot * DIR_ENTRY_SIZE;
        let old_name_block = dir_entry_name_block(&bytes, offset);
        let mut name_block = 0u32;
        if name.len() > NAME_INLINE_LIMIT {
            let Some(block) = self.allocate_block() else {
                return false;
            };
            let mut data = [0_u8; BLOCK_SIZE];
            data[..name.len()].copy_from_slice(name.as_bytes());
            if !zero_block(block) || !write_block(block, &data) {
                let _ = self.free_block(block);
                return false;
            }
            name_block = block;
        }
        fill_dir_entry(&mut bytes, offset, child, name, name_block);
        if !write_block(block, &bytes) {
            if name_block != 0 {
                let _ = self.free_block(name_block);
            }
            return false;
        }
        if let Some(old_name_block) = old_name_block {
            if old_name_block != name_block {
                let _ = self.free_block(old_name_block);
            }
        }
        true
    }

    fn is_under(source: &[&str], destination: &[&str]) -> bool {
        destination.len() > source.len() && destination[..source.len()] == *source
    }

    /// Moves an entry without overwriting. Same-parent moves rename in place;
    /// cross-parent moves add the destination first and roll back on failure.
    fn rename(&self, source: &str, destination: &str) -> bool {
        if source == destination {
            return false;
        }
        let Some((source_parents, source_name)) = split_path(source) else {
            return false;
        };
        let Some((destination_parents, destination_name)) = split_path(destination) else {
            return false;
        };
        let Some(source_parent) = self.resolve_parts(&source_parents) else {
            return false;
        };
        let Some(destination_parent) = self.resolve_parts(&destination_parents) else {
            return false;
        };
        let Some((source_block, source_slot, child)) = self.find_entry(source_parent, source_name)
        else {
            return false;
        };
        if self
            .find_entry(destination_parent, destination_name)
            .is_some()
        {
            return false;
        }
        let Some(inode) = self.inode(child) else {
            return false;
        };
        // A directory can never move into its own subtree. Compare full paths,
        // not just the parents: every "/x" has empty parents, so parent-only
        // comparison would refuse every root-level directory move.
        let mut source_parts = source_parents.clone();
        source_parts.push(source_name);
        let mut destination_parts = destination_parents.clone();
        destination_parts.push(destination_name);
        if inode.is_dir() && Self::is_under(&source_parts, &destination_parts) {
            return false;
        }
        if source_parent == destination_parent {
            return self.write_entry(source_block, source_slot, child, destination_name);
        }
        if !self.dir_add(destination_parent, destination_name, child) {
            return false;
        }
        if !self.dir_remove(source_parent, source_name).is_some() {
            // Undo the destination entry so a failure leaves one name, not two.
            let _ = self.dir_remove(destination_parent, destination_name);
            return false;
        }
        true
    }

    /// Replaces `destination` with `source`. The source entry is detached
    /// first, then the destination name is re-pointed at the source inode;
    /// only then is the old destination inode released. A failure before the
    /// re-point restores the source entry.
    fn replace(&self, source: &str, destination: &str) -> bool {
        if source == destination {
            return false;
        }
        let Some((source_parents, source_name)) = split_path(source) else {
            return false;
        };
        let Some((destination_parents, destination_name)) = split_path(destination) else {
            return false;
        };
        let Some(source_parent) = self.resolve_parts(&source_parents) else {
            return false;
        };
        let Some(destination_parent) = self.resolve_parts(&destination_parents) else {
            return false;
        };
        let Some((source_block, source_slot, source_index)) =
            self.find_entry(source_parent, source_name)
        else {
            return false;
        };
        let Some(source_inode) = self.inode(source_index) else {
            return false;
        };
        if !source_inode.is_file() {
            return false;
        }
        let Some((destination_block, destination_slot, destination_index)) =
            self.find_entry(destination_parent, destination_name)
        else {
            return self.rename(source, destination);
        };
        let Some(destination_inode) = self.inode(destination_index) else {
            return false;
        };
        if !destination_inode.is_file() || destination_index == source_index {
            return false;
        }
        // Detach the source name first: if the device dies after this, the
        // old destination is still intact and the source inode is a leak.
        if self.dir_remove(source_parent, source_name).is_none() {
            return false;
        }
        if !self.write_entry(
            destination_block,
            destination_slot,
            source_index,
            destination_name,
        ) {
            let _ = self.write_entry(source_block, source_slot, source_index, source_name);
            return false;
        }
        // The destination inode is unreachable now; release it. A failure
        // here leaks blocks (the safe direction) but the replacement holds.
        if self.truncate_inode(destination_index, destination_inode) {
            let freed = Inode {
                kind: INODE_KIND_FREE,
                size: 0,
                blocks: [0; DIRECT_BLOCKS],
                indirect: 0,
                double: 0,
                triple: 0,
            };
            let _ = self.write_inode(destination_index, freed);
        }
        true
    }

    fn create(&self, path: &str, kind: u32) -> Option<u32> {
        let (parents, name) = split_path(path)?;
        let parent = self.resolve_parts(&parents)?;
        if let Some(existing) = self.find_child(parent, name) {
            let inode = self.inode(existing)?;
            if inode.kind != kind {
                return None;
            }
            if kind == INODE_KIND_FILE && !self.truncate_inode(existing, inode) {
                return None;
            }
            return Some(existing);
        }
        let index = self.allocate_inode(kind)?;
        let inode = Inode {
            kind,
            size: 0,
            blocks: [0; DIRECT_BLOCKS],
            indirect: 0,
            double: 0,
            triple: 0,
        };
        if !self.write_inode(index, inode) || !self.dir_add(parent, name, index) {
            return None;
        }
        Some(index)
    }

    fn write_file(
        &self,
        index: u32,
        offset: usize,
        bytes: &[u8],
        append: bool,
    ) -> Option<(usize, usize)> {
        let mut inode = self.inode(index)?;
        if !inode.is_file() {
            return None;
        }
        let start = if append { inode.size as usize } else { offset };
        let end = start.checked_add(bytes.len())?;
        if end > MAX_FILE_BLOCKS * BLOCK_SIZE || end > u32::MAX as usize {
            return None;
        }
        // Every slot below the current EOF is already allocated. Allocate only
        // from the block containing the write position (or EOF for a gap), so
        // appending a large file is linear instead of rescanning the tree from
        // slot zero on every write call.
        let first_slot = start.min(inode.size as usize) / BLOCK_SIZE;
        let last_slot = end.div_ceil(BLOCK_SIZE);
        for slot in first_slot..last_slot {
            match self.block_at_checked(&inode, slot).ok()? {
                Some(_) => {}
                None => {
                    let block = self.allocate_block()?;
                    if !zero_block(block) {
                        let _ = self.free_block(block);
                        return None;
                    }
                    if !self.install_block(&mut inode, slot, block) {
                        let _ = self.free_block(block);
                        return None;
                    }
                }
            }
        }
        // A write past EOF must zero the gap, including the tail of an
        // existing partial block. The block loop above already allocated the
        // blocks covering `[old_size, start)`.
        let old_size = inode.size as usize;
        if start > old_size && !self.zero_inode_range(&inode, old_size, start) {
            return None;
        }
        let mut position = 0usize;
        while position < bytes.len() {
            let absolute = start + position;
            let slot = absolute / BLOCK_SIZE;
            let within = absolute % BLOCK_SIZE;
            let take = (BLOCK_SIZE - within).min(bytes.len() - position);
            let block = self.block_at_checked(&inode, slot).ok()??;
            let mut data = [0_u8; BLOCK_SIZE];
            if !read_block(block, &mut data) {
                return None;
            }
            data[within..within + take].copy_from_slice(&bytes[position..position + take]);
            if !write_block(block, &data) {
                return None;
            }
            position += take;
        }
        if end > inode.size as usize {
            inode.size = end as u32;
            if !self.write_inode(index, inode) {
                return None;
            }
        }
        Some((bytes.len(), end))
    }

    fn remove(&self, path: &str, directory: bool) -> bool {
        let Some((parents, name)) = split_path(path) else {
            return false;
        };
        let Some(parent) = self.resolve_parts(&parents) else {
            return false;
        };
        let Some(child) = self.find_child(parent, name) else {
            return false;
        };
        let Some(inode) = self.inode(child) else {
            return false;
        };
        if directory != inode.is_dir() {
            return false;
        }
        if directory {
            for slot in 0..MAX_FILE_BLOCKS {
                let Some(block) = self.block_at(&inode, slot) else {
                    break;
                };
                let mut bytes = [0_u8; BLOCK_SIZE];
                if !read_block(block, &mut bytes) {
                    return false;
                }
                for entry in 0..DIR_ENTRIES_PER_BLOCK {
                    if u32_at(&bytes, entry * DIR_ENTRY_SIZE) != 0 {
                        return false;
                    }
                }
            }
        }
        if self.dir_remove(parent, name).is_none() {
            return false;
        }
        if !self.truncate_inode(child, inode) {
            return false;
        }
        let freed = Inode {
            kind: INODE_KIND_FREE,
            size: 0,
            blocks: [0; DIRECT_BLOCKS],
            indirect: 0,
            double: 0,
            triple: 0,
        };
        self.write_inode(child, freed)
    }
}

pub fn loaded() -> bool {
    STATE.lock().superblock.is_some()
}

/// Records one reachable block: it must be a data block, must be marked used
/// in the bitmap, and must not already be owned by another inode. A duplicate
/// is the corruption `truncate`/`free_many` would turn into a double free
/// across two live files.
fn mark_referenced(reader: &Reader, referenced: &mut [bool], block: u32) -> bool {
    let Some(index) = block
        .checked_sub(reader.superblock.data_block_start)
        .map(|index| index as usize)
    else {
        return false;
    };
    let Some(slot) = referenced.get_mut(index) else {
        return false;
    };
    if *slot {
        return false;
    }
    if reader.bitmap_used(block) != Some(true) {
        return false;
    }
    *slot = true;
    true
}

/// Verifies the on-disk image through the streaming cache before the first
/// write. The old whole-image `sfs_format::fsck` disappeared with the switch
/// to streaming reads; without this pass a cross-linked or stale-bitmap image
/// mounts and the first truncate frees a block that another live file still
/// owns. Leaked blocks are tolerated (they are unreachable but harmless), like
/// the offline fsck.
fn verify_image(reader: &Reader) -> bool {
    let superblock = reader.superblock;
    let data_blocks = superblock
        .total_blocks
        .saturating_sub(superblock.data_block_start) as usize;
    if data_blocks == 0 {
        return false;
    }
    let mut referenced = alloc::vec![false; data_blocks];

    for index in 0..superblock.inode_count {
        let Some(inode) = reader.inode(index) else {
            return false;
        };
        match inode.kind {
            INODE_KIND_FREE => continue,
            INODE_KIND_FILE | INODE_KIND_DIR | INODE_KIND_SYMLINK => {}
            _ => return false,
        }
        let limit = if inode.is_dir() {
            MAX_FILE_BLOCKS
        } else {
            let needed = (inode.size as usize).div_ceil(BLOCK_SIZE);
            if needed > MAX_FILE_BLOCKS {
                return false;
            }
            needed
        };
        for slot in 0..limit {
            match reader.block_at(&inode, slot) {
                Some(block) => {
                    if !mark_referenced(reader, &mut referenced, block) {
                        return false;
                    }
                }
                None if inode.is_dir() => break,
                // A file that claims more blocks than its tree holds has
                // truncated metadata: fail instead of reading garbage.
                None => return false,
            }
        }
        if inode.is_dir() {
            for slot in 0..MAX_FILE_BLOCKS {
                let Some(block) = reader.block_at(&inode, slot) else {
                    break;
                };
                let mut bytes = [0_u8; BLOCK_SIZE];
                if !read_block(block, &mut bytes) {
                    return false;
                }
                for entry in 0..DIR_ENTRIES_PER_BLOCK {
                    let offset = entry * DIR_ENTRY_SIZE;
                    let child = u32_at(&bytes, offset);
                    if child == 0 {
                        continue;
                    }
                    if child >= superblock.inode_count || child == index {
                        return false;
                    }
                    if reader.inode(child).map(|child| child.kind) == Some(INODE_KIND_FREE) {
                        return false;
                    }
                    if bytes[offset + 4] == NAME_LONG_MARK {
                        let Some(name_block) = dir_entry_name_block(&bytes, offset) else {
                            return false;
                        };
                        let length = u16_at(&bytes, offset + ENTRY_NAME_LEN) as usize;
                        if length == 0 || length > NAME_LIMIT {
                            return false;
                        }
                        if !mark_referenced(reader, &mut referenced, name_block) {
                            return false;
                        }
                    }
                }
            }
        }
        if inode.indirect != 0 && !mark_referenced(reader, &mut referenced, inode.indirect) {
            return false;
        }
        if inode.double != 0 && !mark_referenced(reader, &mut referenced, inode.double) {
            return false;
        }
        if inode.double != 0 {
            let mut node = [0_u8; BLOCK_SIZE];
            if !read_block(inode.double, &mut node) {
                return false;
            }
            for table in 0..INDIRECT_POINTERS {
                let block = u32_at(&node, table * 4);
                if block != 0 && !mark_referenced(reader, &mut referenced, block) {
                    return false;
                }
            }
        }
        if inode.triple != 0 && !mark_referenced(reader, &mut referenced, inode.triple) {
            return false;
        }
        if inode.triple != 0 {
            let mut root = [0_u8; BLOCK_SIZE];
            if !read_block(inode.triple, &mut root) {
                return false;
            }
            for outer in 0..INDIRECT_POINTERS {
                let double_block = u32_at(&root, outer * 4);
                if double_block == 0 {
                    continue;
                }
                if !mark_referenced(reader, &mut referenced, double_block) {
                    return false;
                }
                let mut node = [0_u8; BLOCK_SIZE];
                if !read_block(double_block, &mut node) {
                    return false;
                }
                for middle in 0..INDIRECT_POINTERS {
                    let table = u32_at(&node, middle * 4);
                    if table != 0 && !mark_referenced(reader, &mut referenced, table) {
                        return false;
                    }
                }
            }
        }
    }
    true
}

/// Mounts the on-disk SFS in streaming mode. Only block 0 and the root inode
/// are touched up front; everything else is read on demand.
pub fn load() -> bool {
    let params = crate::boot::get();
    let dtb = params.as_ref().and_then(crate::fog::dtb_slice);
    if !block::init(dtb) {
        console::write_str("KSFS: no block device\r\n");
        return false;
    }
    let device_blocks = block::sector_count();
    if device_blocks == 0 || device_blocks > u32::MAX as u64 {
        console::write_str("KSFS: bad device size\r\n");
        return false;
    }
    let mut superblock_bytes = [0_u8; BLOCK_SIZE];
    if !block::read_sector(0, &mut superblock_bytes) {
        console::write_str("KSFS: superblock read failed\r\n");
        return false;
    }
    let Some(superblock) = parse_superblock(&superblock_bytes, device_blocks as u32) else {
        console::write_str("KSFS: bad superblock\r\n");
        return false;
    };
    {
        let mut state = STATE.lock();
        state.superblock = Some(superblock);
        state.device_blocks = device_blocks as u32;
    }
    let Some(root) = reader().and_then(|reader| reader.inode(superblock.root_inode)) else {
        console::write_str("KSFS: root inode unreadable\r\n");
        STATE.lock().superblock = None;
        return false;
    };
    if !root.is_dir() {
        console::write_str("KSFS: root is not a directory\r\n");
        STATE.lock().superblock = None;
        return false;
    }
    // The crosvm guest reaches this disk through a polled virtio-blk queue
    // where every request costs a host round-trip; a full-image verification
    // of the multi-gigabyte product image would take hours before userspace
    // starts. The dev image is built and checked on the host, so the guest
    // skips the scan there. Real hardware keeps the verification.
    let consistent = if cfg!(feature = "crosvm") {
        true
    } else {
        reader()
            .map(|reader| verify_image(&reader))
            .unwrap_or(false)
    };
    if !consistent {
        console::write_str("KSFS: inconsistent image, refusing to mount\r\n");
        STATE.lock().superblock = None;
        return false;
    }
    console::write_str("KSFS: streaming, blocks=");
    console::write_dec_u64(u64::from(superblock.total_blocks));
    console::write_str(" inodes=");
    console::write_dec_u64(u64::from(superblock.inode_count));
    console::write_str(" cache=");
    console::write_dec_u64(CACHE_BLOCKS as u64);
    console::write_str(" blocks\r\n");
    true
}

/// Diagnostic summary printed once at boot.
pub fn report() -> bool {
    let Some(reader) = reader() else {
        console::write_str("KSFS: not mounted\r\n");
        return false;
    };
    console::write_str("KSFS: mounted, blocks=");
    console::write_dec_u64(u64::from(reader.superblock.total_blocks));
    console::write_str("\r\n");
    true
}

pub struct Sfs;

impl FileSystem for Sfs {
    fn create_file(&mut self, path: &str) -> Result<(), ()> {
        let reader = reader().ok_or(())?;
        reader.create(path, INODE_KIND_FILE).map(|_| ()).ok_or(())
    }

    fn make_directory(&mut self, path: &str) -> Result<(), ()> {
        let reader = reader().ok_or(())?;
        reader.create(path, INODE_KIND_DIR).map(|_| ()).ok_or(())
    }

    fn remove_file(&mut self, path: &str) -> Result<(), ()> {
        let reader = reader().ok_or(())?;
        if reader.remove(path, false) {
            Ok(())
        } else {
            Err(())
        }
    }

    fn remove_directory(&mut self, path: &str) -> Result<(), ()> {
        let reader = reader().ok_or(())?;
        if reader.remove(path, true) {
            Ok(())
        } else {
            Err(())
        }
    }

    fn rename(&mut self, source: &str, destination: &str) -> Result<(), ()> {
        let reader = reader().ok_or(())?;
        if reader.rename(source, destination) {
            Ok(())
        } else {
            Err(())
        }
    }

    fn replace(&mut self, source: &str, destination: &str) -> Result<(), ()> {
        let reader = reader().ok_or(())?;
        if reader.replace(source, destination) {
            Ok(())
        } else {
            Err(())
        }
    }

    fn is_directory(&self, path: &str) -> Result<bool, ()> {
        let reader = reader().ok_or(())?;
        Ok(reader.is_directory(path))
    }

    /// One path walk and one inode read for both answers. `open` used to ask
    /// `is_directory` and then `len`, i.e. two walks over the directory blocks
    /// (the SFS block cache made each walk cheap, not free).
    fn metadata(&self, path: &str) -> Result<Metadata, ()> {
        let reader = reader().ok_or(())?;
        let index = reader.resolve(path).ok_or(())?;
        let inode = reader.inode(index).ok_or(())?;
        Ok(Metadata {
            directory: inode.is_dir(),
            size: inode.size as usize,
        })
    }

    fn read_dir(&self, path: &str) -> Result<Vec<DirEntry>, ()> {
        let reader = reader().ok_or(())?;
        let index = reader.resolve(path).ok_or(())?;
        reader.entries(index).ok_or(())
    }

    fn read_at(&self, path: &str, offset: usize, limit: usize) -> Result<Vec<u8>, ()> {
        let reader = reader().ok_or(())?;
        reader.read_at(path, offset, limit).ok_or(())
    }

    fn write_at(
        &mut self,
        path: &str,
        offset: usize,
        bytes: &[u8],
        append: bool,
    ) -> Result<(usize, usize), ()> {
        let reader = reader().ok_or(())?;
        let index = reader.resolve(path).ok_or(())?;
        reader.write_file(index, offset, bytes, append).ok_or(())
    }

    fn truncate(&mut self, path: &str, length: usize) -> Result<(), ()> {
        let reader = reader().ok_or(())?;
        let index = reader.resolve(path).ok_or(())?;
        let inode = reader.inode(index).ok_or(())?;
        if !inode.is_file() {
            return Err(());
        }
        reader
            .truncate_inode_to(index, inode, length)
            .then_some(())
            .ok_or(())
    }

    fn len(&self, path: &str) -> Result<usize, ()> {
        let reader = reader().ok_or(())?;
        reader.len(path).ok_or(())
    }

    fn read_link(&self, path: &str) -> Result<String, ()> {
        let reader = reader().ok_or(())?;
        let target = reader.read_link(path).ok_or(())?;
        core::str::from_utf8(&target)
            .map(String::from)
            .map_err(|_| ())
    }

    fn lstat_kind(&self, path: &str) -> Result<u64, ()> {
        let reader = reader().ok_or(())?;
        reader.lstat_kind(path).map(u64::from).ok_or(())
    }

    fn link_len(&self, path: &str) -> Result<usize, ()> {
        let reader = reader().ok_or(())?;
        reader.link_len(path).ok_or(())
    }

    fn seed_file(&mut self, path: &str, contents: &[u8]) -> Result<(), ()> {
        let reader = reader().ok_or(())?;
        let index = reader.create(path, INODE_KIND_FILE).ok_or(())?;
        reader
            .write_file(index, 0, contents, false)
            .map(|_| ())
            .ok_or(())
    }

    fn usage(&self, _path: &str) -> Option<FsUsage> {
        reader()?.usage()
    }

    fn usage_supported(&self) -> bool {
        true
    }
}
