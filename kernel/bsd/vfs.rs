//! Mount-aware in-memory file tree and per-task file descriptors.
//!
//! The tree is a table of mounts. Index 0 is the root filesystem (`/`); every
//! other entry is a backend mounted at an absolute point. Path resolution
//! picks the **longest** matching mount point, so nested mounts shadow their
//! parent, and forwards the suffix to that backend. A backend only implements
//! node operations on paths relative to its own root — it never sees the
//! global mount table, which is what keeps new filesystems out of the VFS
//! dispatch code.
//!
//! Relative paths resolve from the calling task's cwd. Handles store absolute
//! normalized paths, so later chdir calls and directory Vec growth are safe.
//! Open handles and cwds pin a mount: `umount` refuses while either exists
//! under the point, so a backend is never dropped out from under a live path.

use alloc::{boxed::Box, string::String, vec::Vec};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::{console, interrupts, smp};

pub const MAX_NAME_LEN: usize = 256;
pub const MAX_PATH_LEN: usize = 191;
pub const OPEN_WRITE: u64 = 1;
pub const OPEN_APPEND: u64 = 2;

/// Per-descriptor rights, Capsicum-style: an open starts with the rights its
/// access mode implies, and SYS_CAP_RIGHTS_LIMIT may only clear bits. Every
/// fd operation checks the mask, so a task in capability mode cannot turn an
/// already-open descriptor into a different capability.
pub const FD_READ: u32 = 1 << 0;
pub const FD_WRITE: u32 = 1 << 1;
pub const FD_SEEK: u32 = 1 << 2;
pub const FD_FSTAT: u32 = 1 << 3;
pub const FD_READDIR: u32 = 1 << 4;
/// May be used as the directory base of a future *at call. Kept on directory
/// descriptors even though the native ABI has no openat yet.
pub const FD_LOOKUP: u32 = 1 << 5;
pub const FD_TRUNCATE: u32 = 1 << 6;
pub const FD_ALL: u32 =
    FD_READ | FD_WRITE | FD_SEEK | FD_FSTAT | FD_READDIR | FD_LOOKUP | FD_TRUNCATE;

fn file_rights(writable: bool) -> u32 {
    FD_READ | FD_SEEK | FD_FSTAT | if writable { FD_WRITE | FD_TRUNCATE } else { 0 }
}

const fn dir_rights() -> u32 {
    FD_READDIR | FD_LOOKUP | FD_FSTAT
}
/// `DirEntry::kind` and `vfs::fd_kind` values (shared with the on-disk SFS).
pub const FD_KIND_FILE: u64 = 1;
pub const FD_KIND_DIR: u64 = 2;

/// Hard cap for a single file. The SFS block tree holds about 1 GiB (direct,
/// single, double and triple indirect). The Alpine `phosh`/`phoc` closure
/// ships `libLLVM` (~170 MiB) and `libwebkitgtk` (~70 MiB), so the format cap
/// is 256 MiB. Whole-file reads are bounded separately (`EXEC_FILE_LIMIT`);
/// exec and `mmap` stream the file in chunks.
pub const MAX_FILE_BYTES: usize = 256 * 1024 * 1024;
/// System-wide budget for file payload **capacity**, summed over every RamFs
/// backend. Accounting the logical length was not enough: `Vec` growth keeps
/// spare capacity, so several backends could hold far more memory than
/// `MAX_VFS_BYTES` while all lengths summed below it.
pub const MAX_VFS_BYTES: usize = 8 * 1024 * 1024;
/// Payload capacity reserved by all live RamFs backends. Kept in one place so
/// a second mount cannot get a fresh per-backend allowance.
static VFS_PAYLOAD_BYTES: AtomicUsize = AtomicUsize::new(0);

fn payload_used() -> usize {
    VFS_PAYLOAD_BYTES.load(Ordering::Acquire)
}

/// Reserves `delta` more payload bytes if the system-wide budget allows it.
fn payload_try_grow(delta: usize) -> bool {
    if delta == 0 {
        return true;
    }
    let mut used = payload_used();
    loop {
        let Some(next) = used.checked_add(delta) else {
            return false;
        };
        if next > MAX_VFS_BYTES {
            return false;
        }
        match VFS_PAYLOAD_BYTES.compare_exchange_weak(
            used,
            next,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(actual) => used = actual,
        }
    }
}

/// Releases `delta` payload bytes after a file is truncated, removed, or its
/// backend is dropped.
fn payload_shrink(delta: usize) {
    if delta == 0 {
        return;
    }
    let mut used = payload_used();
    loop {
        let next = used.saturating_sub(delta);
        match VFS_PAYLOAD_BYTES.compare_exchange_weak(
            used,
            next,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return,
            Err(actual) => used = actual,
        }
    }
}

/// Applies a capacity change to the shared budget. Shrinking always succeeds;
/// growing fails before any caller state is modified when the budget is full.
fn payload_resize(old_capacity: usize, new_capacity: usize) -> bool {
    if new_capacity >= old_capacity {
        payload_try_grow(new_capacity - old_capacity)
    } else {
        payload_shrink(old_capacity - new_capacity);
        true
    }
}

/// Capacity to allocate when a file grows to `new_len`. A bounded
/// power-of-two target keeps reallocation logarithmic while still accounting
/// the real allocation rather than the logical length.
fn capacity_target(new_len: usize) -> Option<usize> {
    if new_len == 0 {
        return Some(0);
    }
    let target = new_len.next_power_of_two().min(MAX_FILE_BYTES);
    if target < new_len {
        None
    } else {
        Some(target)
    }
}
/// Upper bound on directory entries, so `read_dir` and directory growth stay
/// bounded regardless of how many files a task creates.
pub const MAX_DIR_ENTRIES: usize = 256;
/// Upper bound on nodes in one RamFs backend (files + directories).
pub const MAX_VFS_NODES: usize = 2048;
/// Per-task open-handle limit.
pub const MAX_OPEN_FILES_PER_TASK: usize = 32;
/// Global open-handle limit across all tasks; each handle also owns a path
/// String, so per-task limits alone are not enough to bound kernel memory.
pub const MAX_OPEN_FILES: usize = 128;
/// Upper bound on the global mount table (SILVERD is the only writer, but the
/// table itself is kernel memory and should still be finite).
pub const MAX_MOUNTS: usize = 16;

#[derive(Copy, Clone)]
#[repr(C)]
pub struct DirEntry {
    pub name: [u8; MAX_NAME_LEN],
    pub name_len: u64,
    pub kind: u64,
}

/// What `open` needs to know about a path: kind and size.
///
/// It exists so one backend lookup can answer both questions. Asking
/// `is_directory` and then `len` walks the path twice, which on SFS means
/// re-reading the same directory blocks (measured: the largest single part of
/// `fs open+close` after the cache fix).
#[derive(Copy, Clone, Default)]
pub struct Metadata {
    pub directory: bool,
    pub size: usize,
}

/// A filesystem backend. Every path is normalized and **relative to this
/// backend's root** (`""` is the root itself); the VFS mount layer has already
/// stripped the mount-point prefix. Implementations never see the mount table.
pub trait FileSystem {
    fn create_file(&mut self, path: &str) -> Result<(), ()>;
    fn make_directory(&mut self, path: &str) -> Result<(), ()>;
    fn remove_file(&mut self, path: &str) -> Result<(), ()>;
    fn remove_directory(&mut self, path: &str) -> Result<(), ()>;
    fn rename(&mut self, source: &str, destination: &str) -> Result<(), ()>;
    /// Replaces `destination` with `source`, releasing the old destination.
    fn replace(&mut self, source: &str, destination: &str) -> Result<(), ()> {
        let _ = (source, destination);
        Err(())
    }
    fn is_directory(&self, path: &str) -> Result<bool, ()>;
    /// Kind and size of `path` in one lookup. The default keeps every backend
    /// correct (two calls); backends that resolve a path in one walk override
    /// it so `open` pays one walk instead of two.
    fn metadata(&self, path: &str) -> Result<Metadata, ()> {
        Ok(Metadata {
            directory: self.is_directory(path)?,
            size: self.len(path)?,
        })
    }
    fn read_dir(&self, path: &str) -> Result<Vec<DirEntry>, ()>;
    /// Reads at most `limit` bytes starting at `offset` (clamped to EOF).
    fn read_at(&self, path: &str, offset: usize, limit: usize) -> Result<Vec<u8>, ()>;
    /// Writes `bytes` at `offset` (or EOF when `append`). Returns
    /// `(written, new_offset)`.
    fn write_at(
        &mut self,
        path: &str,
        offset: usize,
        bytes: &[u8],
        append: bool,
    ) -> Result<(usize, usize), ()>;
    /// Resizes `path` to `length` bytes, zero-filling a growth and freeing
    /// storage on a shrink. Backends that cannot resize return `Err` without
    /// changing the file.
    fn truncate(&mut self, path: &str, length: usize) -> Result<(), ()> {
        let _ = (path, length);
        Err(())
    }
    fn len(&self, path: &str) -> Result<usize, ()>;
    /// Reads a symlink's target without following the final component.
    fn read_link(&self, path: &str) -> Result<String, ()> {
        let _ = path;
        Err(())
    }
    /// Kind of the final component without following it: 1 file, 2 dir,
    /// 3 symlink.
    fn lstat_kind(&self, path: &str) -> Result<u64, ()> {
        let _ = path;
        Err(())
    }
    /// Size of the final component without following a symlink.
    fn link_len(&self, path: &str) -> Result<usize, ()> {
        let _ = path;
        Err(())
    }
    /// Bootstrap-only whole-file write (initramfs seeding).
    fn seed_file(&mut self, path: &str, contents: &[u8]) -> Result<(), ()>;
    /// Whether this backend can account resources for quota checks.
    fn usage_supported(&self) -> bool {
        false
    }
    /// Resources owned by `path` and everything below it, for quota checks.
    /// Backends that cannot account precisely return `None`; callers must
    /// treat that as "quota unknown" and fail closed where a quota applies.
    fn usage(&self, path: &str) -> Option<FsUsage> {
        let _ = path;
        None
    }
}

/// Backend-independent resource accounting for one managed subtree.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct FsUsage {
    pub inodes: u32,
    pub data_blocks: u32,
    pub metadata_blocks: u32,
}

impl FsUsage {
    pub fn blocks(self) -> u32 {
        self.data_blocks.saturating_add(self.metadata_blocks)
    }
}

struct Node {
    name: String,
    /// Thread group that created this node (0 for boot/system entries).
    /// Removal and rename require the owner or a `CAP_FS_WRITE` task, so an
    /// app cannot delete another app's state under a shared writable tree.
    owner: u64,
    kind: NodeKind,
}

enum NodeKind {
    File(Vec<u8>),
    Directory(Vec<Node>),
}

impl Node {
    fn file(name: &str) -> Self {
        Self {
            name: String::from(name),
            owner: 0,
            kind: NodeKind::File(Vec::new()),
        }
    }

    fn directory(name: &str) -> Self {
        Self {
            name: String::from(name),
            owner: 0,
            kind: NodeKind::Directory(Vec::new()),
        }
    }
}

/// The original in-memory tree, now one backend among potentially many.
pub struct RamFs {
    root: Node,
    /// Number of non-root nodes in this backend, used to cap total metadata.
    nodes: usize,
    /// Sum of `Vec` capacities of this backend's files (actual payload).
    bytes: usize,
}

impl RamFs {
    /// Empty filesystem root, used for freshly mounted points.
    fn empty() -> Self {
        Self {
            root: Node::directory("/"),
            nodes: 0,
            bytes: 0,
        }
    }

    /// Root filesystem with the historical `/bin`, `/etc`, `/tmp`.
    fn with_defaults() -> Self {
        let mut fs = Self::empty();
        if let NodeKind::Directory(children) = &mut fs.root.kind {
            children.push(Node::directory("bin"));
            children.push(Node::directory("etc"));
            children.push(Node::directory("tmp"));
        }
        fs.nodes = 3;
        fs
    }
}

impl Drop for RamFs {
    fn drop(&mut self) {
        // Unmounting drops the backend; its bytes must not stay reserved in
        // the system-wide budget. `self.bytes` is the sum of capacities that
        // were actually committed.
        payload_shrink(self.bytes);
    }
}

/// True when the caller may remove/rename `node`: boot-created nodes are
/// unrestricted, otherwise the creator thread group or a task with
/// `CAP_FS_WRITE` (the trusted shell) must match.
fn node_owned_by_caller(node: &Node) -> bool {
    node.owner == 0
        || node.owner == crate::scheduler::current_tgid()
        || crate::scheduler::current_task_has_rights(crate::capability::CAP_FS_WRITE)
}

impl FileSystem for RamFs {
    fn create_file(&mut self, path: &str) -> Result<(), ()> {
        let components = rel_components(path)?;
        let (&name, parent) = components.split_last().ok_or(())?;
        let children = directory_mut(&mut self.root, parent)?;

        if let Some(existing) = children.iter_mut().find(|node| node.name == name) {
            return match &mut existing.kind {
                NodeKind::File(data) => {
                    let old_capacity = data.capacity();
                    // Drop the allocation, not just the length: retained
                    // capacity is heap memory and is accounted as payload.
                    *data = Vec::new();
                    payload_shrink(old_capacity);
                    self.bytes = self.bytes.saturating_sub(old_capacity);
                    Ok(())
                }
                NodeKind::Directory(_) => Err(()),
            };
        }

        if self.nodes >= MAX_VFS_NODES || children.len() >= MAX_DIR_ENTRIES {
            return Err(());
        }
        if children.try_reserve(1).is_err() {
            return Err(());
        }
        let mut node = Node::file(name);
        node.owner = crate::scheduler::current_tgid();
        children.push(node);
        self.nodes += 1;
        Ok(())
    }

    fn make_directory(&mut self, path: &str) -> Result<(), ()> {
        let components = rel_components(path)?;
        let (&name, parent) = components.split_last().ok_or(())?;
        let children = directory_mut(&mut self.root, parent)?;
        if children.iter().any(|node| node.name == name) {
            return Err(());
        }
        if self.nodes >= MAX_VFS_NODES || children.len() >= MAX_DIR_ENTRIES {
            return Err(());
        }
        if children.try_reserve(1).is_err() {
            return Err(());
        }
        let mut node = Node::directory(name);
        node.owner = crate::scheduler::current_tgid();
        children.push(node);
        self.nodes += 1;
        Ok(())
    }

    fn remove_file(&mut self, path: &str) -> Result<(), ()> {
        let components = rel_components(path)?;
        let (&name, parent) = components.split_last().ok_or(())?;
        let children = directory_mut(&mut self.root, parent)?;
        let index = children
            .iter()
            .position(|node| node.name == name)
            .ok_or(())?;
        if !matches!(children[index].kind, NodeKind::File(_)) {
            return Err(());
        }
        if !node_owned_by_caller(&children[index]) {
            return Err(());
        }
        let removed = children.remove(index);
        if let NodeKind::File(data) = removed.kind {
            let capacity = data.capacity();
            payload_shrink(capacity);
            self.bytes = self.bytes.saturating_sub(capacity);
        }
        self.nodes = self.nodes.saturating_sub(1);
        Ok(())
    }

    fn remove_directory(&mut self, path: &str) -> Result<(), ()> {
        let components = rel_components(path)?;
        let (&name, parent) = components.split_last().ok_or(())?;
        let children = directory_mut(&mut self.root, parent)?;
        let index = children
            .iter()
            .position(|node| node.name == name)
            .ok_or(())?;
        match &children[index].kind {
            NodeKind::Directory(entries) if entries.is_empty() => {}
            _ => return Err(()),
        }
        if !node_owned_by_caller(&children[index]) {
            return Err(());
        }
        children.remove(index);
        self.nodes = self.nodes.saturating_sub(1);
        Ok(())
    }

    fn rename(&mut self, source: &str, destination: &str) -> Result<(), ()> {
        let source_components = rel_components(source)?;
        let (&source_name, source_parent) = source_components.split_last().ok_or(())?;
        let destination_components = rel_components(destination)?;
        let (&destination_name, destination_parent) =
            destination_components.split_last().ok_or(())?;

        let source_node = find_node(&self.root, &source_components).ok_or(())?;
        if !node_owned_by_caller(source_node) {
            return Err(());
        }
        let is_directory = match source_node.kind {
            NodeKind::File(_) => false,
            NodeKind::Directory(_) => true,
        };
        // A directory can never move into its own subtree.
        if is_directory && crate::vfs::path_is_under(destination, source) {
            return Err(());
        }

        // Validate the complete destination before detaching the source, so
        // every expected error leaves the tree unchanged.
        {
            let children = directory_mut(&mut self.root, destination_parent)?;
            if children.iter().any(|node| node.name == destination_name)
                || children.len() >= MAX_DIR_ENTRIES
            {
                return Err(());
            }
            // Reserve before detaching the source: a failed push after the
            // removal would lose the node.
            if children.try_reserve(1).is_err() {
                return Err(());
            }
        }
        let mut node = {
            let children = directory_mut(&mut self.root, source_parent)?;
            let index = children
                .iter()
                .position(|node| node.name == source_name)
                .ok_or(())?;
            children.remove(index)
        };
        node.name = String::from(destination_name);
        directory_mut(&mut self.root, destination_parent)
            .expect("validated rename destination disappeared")
            .push(node);
        Ok(())
    }

    fn replace(&mut self, source: &str, destination: &str) -> Result<(), ()> {
        if source == destination {
            return Ok(());
        }
        let source_components = rel_components(source)?;
        let destination_components = rel_components(destination)?;
        // Validate everything that `rename` will check *before* removing the
        // destination. The old order removed the destination first, so a typo
        // or a vanished source destroyed the file that was supposed to be
        // replaced and then returned an error.
        if find_node(&self.root, &source_components).is_none() {
            return Err(());
        }
        let Some((_, destination_parent)) = destination_components.split_last() else {
            return Err(());
        };
        let _ = directory_mut(&mut self.root, destination_parent)?;
        let destination_node = find_node(&self.root, &destination_components);
        let destination_is_file = destination_node
            .map(|node| matches!(node.kind, NodeKind::File(_)))
            .unwrap_or(false);
        if destination_node.is_some() && !destination_is_file {
            // Renaming a file over a directory is refused.
            return Err(());
        }
        if destination_is_file {
            self.remove_file(destination)?;
        }
        self.rename(source, destination)
    }

    fn is_directory(&self, path: &str) -> Result<bool, ()> {
        let components = rel_components(path)?;
        match &find_node(&self.root, &components).ok_or(())?.kind {
            NodeKind::Directory(_) => Ok(true),
            NodeKind::File(_) => Ok(false),
        }
    }

    fn metadata(&self, path: &str) -> Result<Metadata, ()> {
        let components = rel_components(path)?;
        match &find_node(&self.root, &components).ok_or(())?.kind {
            NodeKind::Directory(_) => Ok(Metadata {
                directory: true,
                size: 0,
            }),
            NodeKind::File(data) => Ok(Metadata {
                directory: false,
                size: data.len(),
            }),
        }
    }

    fn read_dir(&self, path: &str) -> Result<Vec<DirEntry>, ()> {
        let components = rel_components(path)?;
        let node = find_node(&self.root, &components).ok_or(())?;
        let children = match &node.kind {
            NodeKind::Directory(children) => children,
            NodeKind::File(_) => return Err(()),
        };
        Ok(children
            .iter()
            .take(MAX_DIR_ENTRIES)
            .map(|node| {
                let mut entry = DirEntry {
                    name: [0; MAX_NAME_LEN],
                    name_len: node.name.len() as u64,
                    kind: match node.kind {
                        NodeKind::File(_) => 1,
                        NodeKind::Directory(_) => 2,
                    },
                };
                entry.name[..node.name.len()].copy_from_slice(node.name.as_bytes());
                entry
            })
            .collect())
    }

    fn read_at(&self, path: &str, offset: usize, limit: usize) -> Result<Vec<u8>, ()> {
        let components = rel_components(path)?;
        let data = match &find_node(&self.root, &components).ok_or(())?.kind {
            NodeKind::File(data) => data,
            NodeKind::Directory(_) => return Err(()),
        };
        let start = offset.min(data.len());
        let count = limit.min(data.len() - start);
        Ok(data[start..start + count].to_vec())
    }

    fn write_at(
        &mut self,
        path: &str,
        offset: usize,
        bytes: &[u8],
        append: bool,
    ) -> Result<(usize, usize), ()> {
        let components = rel_components(path)?;
        let data = match &mut find_node_mut(&mut self.root, &components).ok_or(())?.kind {
            NodeKind::File(data) => data,
            NodeKind::Directory(_) => return Err(()),
        };
        // O_APPEND semantics: every write starts at the current EOF, even if
        // another handle extended the file after this one was opened.
        let offset = if append { data.len() } else { offset };
        let Some(new_len) = offset.checked_add(bytes.len()) else {
            return Err(());
        };
        if new_len > MAX_FILE_BYTES {
            return Err(());
        }
        let old_len = data.len();
        let old_capacity = data.capacity();
        if new_len <= old_capacity && offset <= old_len {
            // The write fits in already-accounted capacity: no allocation and
            // therefore no budget change.
            let remaining = old_len - offset;
            if bytes.len() <= remaining {
                data[offset..offset + bytes.len()].copy_from_slice(bytes);
            } else {
                if remaining != 0 {
                    data[offset..].copy_from_slice(&bytes[..remaining]);
                }
                data.extend_from_slice(&bytes[remaining..]);
            }
        } else {
            // Growing (or writing past EOF, which Linux allows and zero-fills):
            // build the replacement allocation first, validate the *actual*
            // capacity against the shared budget, and only then swap. A full
            // budget leaves the file and both counters untouched.
            let Some(target) = capacity_target(new_len) else {
                return Err(());
            };
            let mut grown = Vec::new();
            if grown.try_reserve_exact(target).is_err() {
                return Err(());
            }
            let new_capacity = grown.capacity();
            if !payload_resize(old_capacity, new_capacity) {
                return Err(());
            }
            grown.extend_from_slice(&data[..old_len]);
            if offset > old_len {
                grown.resize(offset, 0);
            }
            grown.extend_from_slice(bytes);
            *data = grown;
            self.bytes = self
                .bytes
                .saturating_sub(old_capacity)
                .saturating_add(new_capacity);
        }
        Ok((bytes.len(), offset + bytes.len()))
    }

    fn truncate(&mut self, path: &str, length: usize) -> Result<(), ()> {
        if length > MAX_FILE_BYTES {
            return Err(());
        }
        let components = rel_components(path)?;
        let data = match &mut find_node_mut(&mut self.root, &components).ok_or(())?.kind {
            NodeKind::File(data) => data,
            NodeKind::Directory(_) => return Err(()),
        };
        let old_len = data.len();
        if length == old_len {
            return Ok(());
        }
        if length < old_len {
            if length == 0 {
                // O_TRUNC/`ftruncate(fd, 0)` must return the payload budget,
                // not just the logical bytes: a repeated truncate of a large
                // scratch file would otherwise keep its whole capacity.
                let old_capacity = data.capacity();
                *data = Vec::new();
                payload_resize(old_capacity, 0);
                self.bytes = self.bytes.saturating_sub(old_capacity);
                return Ok(());
            }
            // Keep the existing allocation: it is already accounted for and
            // a later grow can reuse it without touching the shared budget.
            data.truncate(length);
            return Ok(());
        }
        let old_capacity = data.capacity();
        if old_capacity >= length {
            data.resize(length, 0);
            return Ok(());
        }
        let Some(target) = capacity_target(length) else {
            return Err(());
        };
        let mut grown = Vec::new();
        if grown.try_reserve_exact(target).is_err() {
            return Err(());
        }
        let new_capacity = grown.capacity();
        if !payload_resize(old_capacity, new_capacity) {
            return Err(());
        }
        grown.extend_from_slice(data);
        grown.resize(length, 0);
        *data = grown;
        self.bytes = self
            .bytes
            .saturating_sub(old_capacity)
            .saturating_add(new_capacity);
        Ok(())
    }

    fn len(&self, path: &str) -> Result<usize, ()> {
        let components = rel_components(path)?;
        match &find_node(&self.root, &components).ok_or(())?.kind {
            NodeKind::File(data) => Ok(data.len()),
            NodeKind::Directory(_) => Err(()),
        }
    }

    fn seed_file(&mut self, path: &str, contents: &[u8]) -> Result<(), ()> {
        if contents.len() > MAX_FILE_BYTES {
            return Err(());
        }
        let components = rel_components(path)?;
        let (&name, parent) = components.split_last().ok_or(())?;
        let children = directory_mut(&mut self.root, parent)?;
        if let Some(existing) = children.iter_mut().find(|node| node.name == name) {
            return match &mut existing.kind {
                NodeKind::File(data) => {
                    let old_capacity = data.capacity();
                    let mut replacement = Vec::new();
                    if !contents.is_empty()
                        && replacement.try_reserve_exact(contents.len()).is_err()
                    {
                        return Err(());
                    }
                    let new_capacity = replacement.capacity();
                    if !payload_resize(old_capacity, new_capacity) {
                        return Err(());
                    }
                    replacement.extend_from_slice(contents);
                    *data = replacement;
                    self.bytes = self
                        .bytes
                        .saturating_sub(old_capacity)
                        .saturating_add(new_capacity);
                    Ok(())
                }
                NodeKind::Directory(_) => Err(()),
            };
        }
        if self.nodes >= MAX_VFS_NODES || children.len() >= MAX_DIR_ENTRIES {
            return Err(());
        }
        if children.try_reserve(1).is_err() {
            return Err(());
        }
        let mut node = Node::file(name);
        let mut data = Vec::new();
        if !contents.is_empty() && data.try_reserve_exact(contents.len()).is_err() {
            return Err(());
        }
        let capacity = data.capacity();
        if !payload_resize(0, capacity) {
            return Err(());
        }
        data.extend_from_slice(contents);
        if let NodeKind::File(slot) = &mut node.kind {
            *slot = data;
        }
        children.push(node);
        self.nodes += 1;
        self.bytes = self.bytes.saturating_add(capacity);
        Ok(())
    }
}

struct Mount {
    point: String,
    fs: Box<dyn FileSystem>,
}

struct OpenFile {
    owner: u64,
    fd: u64,
    path: String,
    offset: usize,
    writable: bool,
    append: bool,
    /// Capsicum-style rights for this descriptor. Only ever cleared after open.
    rights: u32,
    /// Opened with `open_dir`: `read`/`write` are refused, `getdents` walks it.
    directory: bool,
}

impl Clone for OpenFile {
    fn clone(&self) -> Self {
        Self {
            owner: self.owner,
            fd: self.fd,
            path: self.path.clone(),
            offset: self.offset,
            writable: self.writable,
            append: self.append,
            rights: self.rights,
            directory: self.directory,
        }
    }
}

struct Vfs {
    /// Index 0 is the root mount (`/`) and is never removed.
    mounts: Vec<Mount>,
    open_files: Vec<OpenFile>,
}

struct SharedVfs(UnsafeCell<Option<Vfs>>);

unsafe impl Sync for SharedVfs {}

static VFS: SharedVfs = SharedVfs(UnsafeCell::new(None));

impl Vfs {
    fn new() -> Self {
        let mut mounts = Vec::new();
        mounts.push(Mount {
            point: String::from("/"),
            fs: Box::new(RamFs::with_defaults()),
        });
        Self {
            mounts,
            open_files: Vec::new(),
        }
    }

    /// Resolves an absolute normalized path to `(mount index, suffix)`.
    /// The root mount always matches, so this cannot fail.
    fn resolve(&self, path: &str) -> (usize, String) {
        let points: Vec<&str> = self
            .mounts
            .iter()
            .map(|mount| mount.point.as_str())
            .collect();
        match mount_match(&points, path) {
            Some((index, relative)) => (index, String::from(relative)),
            // Unreachable while the root mount exists; fail closed to the root.
            None => (0, String::from(path.trim_start_matches('/'))),
        }
    }

    fn create_file(&mut self, cwd: &str, path: &str) -> Result<(), ()> {
        let resolved = resolve_path(cwd, path)?;
        let (mount, relative) = self.resolve(&resolved);
        let result = self.mounts[mount].fs.create_file(&relative);
        if result.is_ok() {
            crate::scheduler::invalidate_file_cache(&resolved);
        }
        result
    }

    fn make_directory(&mut self, cwd: &str, path: &str) -> Result<(), ()> {
        let resolved = resolve_path(cwd, path)?;
        let (mount, relative) = self.resolve(&resolved);
        self.mounts[mount].fs.make_directory(&relative)
    }

    fn remove_file(&mut self, cwd: &str, path: &str) -> Result<(), ()> {
        let resolved = resolve_path(cwd, path)?;
        if self.open_files.iter().any(|file| file.path == resolved) {
            return Err(());
        }
        let (mount, relative) = self.resolve(&resolved);
        let result = self.mounts[mount].fs.remove_file(&relative);
        if result.is_ok() {
            crate::scheduler::invalidate_file_cache(&resolved);
        }
        result
    }

    fn remove_directory(
        &mut self,
        cwd: &str,
        path: &str,
        in_use: impl FnOnce(&str) -> bool,
    ) -> Result<(), ()> {
        let resolved = resolve_path(cwd, path)?;
        if self
            .mounts
            .iter()
            .any(|mount| mount.point != "/" && crate::vfs::path_is_under(&mount.point, &resolved))
        {
            return Err(());
        }
        if in_use(&resolved) {
            return Err(());
        }
        let (mount, relative) = self.resolve(&resolved);
        self.mounts[mount].fs.remove_directory(&relative)
    }

    fn rename(
        &mut self,
        cwd: &str,
        source: &str,
        destination: &str,
        in_use: impl FnOnce(&str) -> bool,
    ) -> Result<(), ()> {
        let source = resolve_path(cwd, source)?;
        let destination = resolve_path(cwd, destination)?;
        if source == destination {
            return Err(());
        }
        let (source_mount, source_relative) = self.resolve(&source);
        let (destination_mount, destination_relative) = self.resolve(&destination);
        // Cross-device rename is not supported (EXDEV).
        if source_mount != destination_mount {
            return Err(());
        }
        let is_directory = self.mounts[source_mount]
            .fs
            .is_directory(&source_relative)?;
        // Never rename a mount point itself, and never move a directory that
        // contains a mount point: otherwise the mount stays registered under
        // the old path and becomes unreachable (or aliases the new tree).
        if self.mounts.iter().any(|mount| {
            mount.point == source
                || mount.point == destination
                || (is_directory && crate::vfs::path_is_under(&mount.point, &source))
                || (is_directory && crate::vfs::path_is_under(&mount.point, &destination))
        }) {
            return Err(());
        }
        if is_directory && crate::vfs::path_is_under(&destination, &source) {
            return Err(());
        }
        // Handles contain absolute paths. Reject renaming an open file or any
        // directory containing one instead of leaving a stale handle behind.
        if self
            .open_files
            .iter()
            .any(|file| crate::vfs::path_is_under(&file.path, &source))
        {
            return Err(());
        }
        if is_directory && in_use(&source) {
            return Err(());
        }

        let result = self.mounts[source_mount]
            .fs
            .rename(&source_relative, &destination_relative);
        if result.is_ok() {
            crate::scheduler::invalidate_file_cache(&source);
            crate::scheduler::invalidate_file_cache(&destination);
        }
        result
    }

    /// Replaces a file's contents with another file, atomically at the inode
    /// level. Both names must be writable by the caller; open handles and mount
    /// points pin the operation exactly like `rename`.
    fn replace(&mut self, cwd: &str, source: &str, destination: &str) -> Result<(), ()> {
        let source = resolve_path(cwd, source)?;
        let destination = resolve_path(cwd, destination)?;
        if source == destination {
            return Ok(());
        }
        let (source_mount, source_relative) = self.resolve(&source);
        let (destination_mount, destination_relative) = self.resolve(&destination);
        if source_mount != destination_mount {
            return Err(());
        }
        if self
            .mounts
            .iter()
            .any(|mount| mount.point == source || mount.point == destination)
        {
            return Err(());
        }
        if self
            .open_files
            .iter()
            .any(|file| file.path == source || file.path == destination)
        {
            return Err(());
        }
        let result = self.mounts[source_mount]
            .fs
            .replace(&source_relative, &destination_relative);
        if result.is_ok() {
            crate::scheduler::invalidate_file_cache(&source);
            crate::scheduler::invalidate_file_cache(&destination);
        }
        result
    }

    fn open(&mut self, owner: u64, cwd: &str, path: &str, flags: u64) -> Result<u64, ()> {
        // A rejected open returns Err to the caller; it must not print. The old
        // VFSDBG lines echoed the resolved path to the shared console on every
        // failure, which any task could trigger (console noise + path leak).
        if flags & !(OPEN_WRITE | OPEN_APPEND) != 0
            || (flags & OPEN_APPEND != 0 && flags & OPEN_WRITE == 0)
        {
            return Err(());
        }
        let resolved = resolve_path(cwd, path)?;
        let (mount, relative) = self.resolve(&resolved);
        // Kind and size in one backend walk. Opening a path that does not exist
        // must fail here: the metadata probe is what distinguishes ENOENT from
        // a bookkeeping entry that only fails on the first read (EBADF).
        let metadata = self.mounts[mount].fs.metadata(&relative)?;
        if metadata.directory {
            return Err(());
        }
        let length = metadata.size;
        let append = flags & OPEN_APPEND != 0;
        let offset = if append { length } else { 0 };

        if self
            .open_files
            .iter()
            .filter(|file| file.owner == owner)
            .count()
            >= MAX_OPEN_FILES_PER_TASK
            || self.open_files.len() >= MAX_OPEN_FILES
        {
            return Err(());
        }

        let mut fd = 3_u64;
        while self
            .open_files
            .iter()
            .any(|file| file.owner == owner && file.fd == fd)
        {
            fd = fd.checked_add(1).ok_or(())?;
        }
        self.open_files.push(OpenFile {
            owner,
            fd,
            path: resolved,
            offset,
            writable: flags & OPEN_WRITE != 0,
            append,
            rights: file_rights(flags & OPEN_WRITE != 0),
            directory: false,
        });
        Ok(fd)
    }

    /// Opens a directory for `getdents`. Directories have no data stream, so
    /// `offset` is the number of entries already returned.
    fn open_dir(&mut self, owner: u64, cwd: &str, path: &str) -> Result<u64, ()> {
        let resolved = resolve_path(cwd, path)?;
        let (mount, relative) = self.resolve(&resolved);
        if !self.mounts[mount].fs.is_directory(&relative)? {
            return Err(());
        }
        if self
            .open_files
            .iter()
            .filter(|file| file.owner == owner)
            .count()
            >= MAX_OPEN_FILES_PER_TASK
            || self.open_files.len() >= MAX_OPEN_FILES
        {
            return Err(());
        }
        let mut fd = 3_u64;
        while self
            .open_files
            .iter()
            .any(|file| file.owner == owner && file.fd == fd)
        {
            fd = fd.checked_add(1).ok_or(())?;
        }
        self.open_files.push(OpenFile {
            owner,
            fd,
            path: resolved,
            offset: 0,
            writable: false,
            append: false,
            rights: dir_rights(),
            directory: true,
        });
        Ok(fd)
    }

    fn close(&mut self, owner: u64, fd: u64) -> Result<(), ()> {
        let index = self
            .open_files
            .iter()
            .position(|file| file.owner == owner && file.fd == fd)
            .ok_or(())?;
        self.open_files.remove(index);
        Ok(())
    }

    fn close_task(&mut self, owner: u64) {
        self.open_files.retain(|file| file.owner != owner);
    }

    fn open_count(&self, owner: u64) -> usize {
        self.open_files
            .iter()
            .filter(|file| file.owner == owner)
            .count()
    }

    fn open_total(&self) -> usize {
        self.open_files.len()
    }

    /// Duplicates every descriptor of `parent` for `child` (`fork`). The fd
    /// numbers and offsets are preserved, so the Linux fd table can map the
    /// child's entries one-to-one. All-or-nothing: capacity is checked before
    /// any clone is inserted.
    #[cfg(feature = "linux-abi")]
    fn dup_owner(&mut self, parent: u64, child: u64) -> bool {
        let clones: Vec<OpenFile> = self
            .open_files
            .iter()
            .filter(|file| file.owner == parent)
            .map(|file| {
                let mut clone = file.clone();
                clone.owner = child;
                clone
            })
            .collect();
        if clones.is_empty() {
            return true;
        }
        if self.open_files.len() + clones.len() > MAX_OPEN_FILES {
            return false;
        }
        self.open_files.extend(clones);
        true
    }

    /// Reads at the descriptor's current offset and commits the new offset
    /// only after `consume` succeeded. A copyout fault or a short/error path
    /// therefore leaves the descriptor unchanged, so the caller can retry the
    /// exact same bytes.
    fn read_with<F>(&mut self, owner: u64, fd: u64, limit: usize, consume: F) -> Result<usize, ()>
    where
        F: FnOnce(&[u8]) -> Result<(), ()>,
    {
        let index = self.require_right(owner, fd, FD_READ)?;
        if self.open_files[index].directory {
            return Err(());
        }
        let path = self.open_files[index].path.clone();
        let offset = self.open_files[index].offset;
        let (mount, relative) = self.resolve(&path);
        let data = self.mounts[mount].fs.read_at(&relative, offset, limit)?;
        // The visible side effect (copy_to_user) is part of the transaction:
        // any failure returns before the offset is touched.
        consume(&data)?;
        let new_offset = offset.checked_add(data.len()).ok_or(())?;
        self.open_files[index].offset = new_offset;
        Ok(data.len())
    }

    /// Reads at an explicit offset without moving the file description's
    /// position. `mmap` uses this to fill a file-backed region while leaving
    /// the fd's own read cursor alone.
    fn pread_with<F>(
        &mut self,
        owner: u64,
        fd: u64,
        offset: usize,
        limit: usize,
        consume: F,
    ) -> Result<usize, ()>
    where
        F: FnOnce(&[u8]) -> Result<(), ()>,
    {
        let index = self.require_right(owner, fd, FD_READ | FD_SEEK)?;
        if self.open_files[index].directory {
            return Err(());
        }
        let path = self.open_files[index].path.clone();
        let (mount, relative) = self.resolve(&path);
        let data = self.mounts[mount].fs.read_at(&relative, offset, limit)?;
        consume(&data)?;
        Ok(data.len())
    }

    /// Reads a file range without an open descriptor. A file-backed lazy
    /// mapping needs this: the client may close the descriptor right after
    /// `mmap`, while the pages are still read on demand.
    fn read_path_at(&mut self, path: &str, offset: usize, limit: usize) -> Result<Vec<u8>, ()> {
        let (mount, relative) = self.resolve(path);
        self.mounts[mount].fs.read_at(&relative, offset, limit)
    }

    /// Writes one page back from the file cache without touching an open
    /// descriptor or invalidating the cache. `msync` and mapping teardown
    /// use this path; a regular `write` instead updates cached pages through
    /// `file_cache_write_through` so a live mapping stays coherent.
    fn write_path_at(&mut self, path: &str, offset: usize, bytes: &[u8]) -> Result<usize, ()> {
        let (mount, relative) = self.resolve(path);
        let (written, _) = self.mounts[mount]
            .fs
            .write_at(&relative, offset, bytes, false)?;
        Ok(written)
    }

    /// Write-back variant that first checks whether an ordinary write has
    /// superseded this snapshot. The check and the backend write both run
    /// under the VFS lock, so a newer `write`/`pwrite` either completes first
    /// (and makes the snapshot stale) or waits until this write finishes.
    fn write_path_at_checked(
        &mut self,
        path: &str,
        offset: usize,
        bytes: &[u8],
        object_id: u64,
        first_page: u32,
        versions: &[u64],
    ) -> Result<usize, ()> {
        if !crate::scheduler::file_cache_writeback_allowed(path, object_id, first_page, versions) {
            return Ok(bytes.len());
        }
        self.write_path_at(path, offset, bytes)
    }

    fn write(&mut self, owner: u64, fd: u64, bytes: &[u8]) -> Result<usize, ()> {
        let index = self.require_right(owner, fd, FD_WRITE)?;
        if !self.open_files[index].writable {
            return Err(());
        }
        let path = self.open_files[index].path.clone();
        let offset = self.open_files[index].offset;
        let append = self.open_files[index].append;
        let (mount, relative) = self.resolve(&path);
        let (written, new_offset) = self.mounts[mount]
            .fs
            .write_at(&relative, offset, bytes, append)?;
        self.open_files[index].offset = new_offset;
        let start = if append {
            new_offset.saturating_sub(written)
        } else {
            offset
        };
        let coherent = crate::scheduler::file_cache_write_through(
            &path,
            start,
            &bytes[..written.min(bytes.len())],
        );
        if !coherent {
            crate::scheduler::invalidate_file_cache(&path);
        }
        Ok(written)
    }

    /// Truncate an existing writable file without changing its open offset.
    fn truncate_zero(&mut self, owner: u64, fd: u64) -> Result<(), ()> {
        self.truncate_to(owner, fd, 0)
    }

    /// Resize an open writable file without changing its offset. The backend
    /// zero-fills growth and frees storage on a shrink; the file cache entry
    /// is dropped afterwards so a later mapping reads the new contents.
    fn truncate_to(&mut self, owner: u64, fd: u64, length: u64) -> Result<(), ()> {
        let index = self.require_right(owner, fd, FD_WRITE | FD_TRUNCATE)?;
        if !self.open_files[index].writable || self.open_files[index].directory {
            return Err(());
        }
        let path = self.open_files[index].path.clone();
        let (mount, relative) = self.resolve(&path);
        let result = self.mounts[mount].fs.truncate(&relative, length as usize);
        if result.is_ok() {
            crate::scheduler::invalidate_file_cache(&path);
        }
        result
    }

    /// Positional write (`pwrite`): writes at `offset` without moving the
    /// descriptor's offset. Offsets past EOF extend the file with zeros, which
    /// is what dconf's one-byte `pwrite` into a fresh file needs.
    fn pwrite(&mut self, owner: u64, fd: u64, offset: u64, bytes: &[u8]) -> Result<usize, ()> {
        let index = self.require_right(owner, fd, FD_WRITE | FD_SEEK)?;
        if !self.open_files[index].writable {
            return Err(());
        }
        let path = self.open_files[index].path.clone();
        let append = self.open_files[index].append;
        let (mount, relative) = self.resolve(&path);
        let (written, new_offset) =
            self.mounts[mount]
                .fs
                .write_at(&relative, offset as usize, bytes, append)?;
        let start = if append {
            new_offset.saturating_sub(written)
        } else {
            offset as usize
        };
        let coherent = crate::scheduler::file_cache_write_through(
            &path,
            start,
            &bytes[..written.min(bytes.len())],
        );
        if !coherent {
            crate::scheduler::invalidate_file_cache(&path);
        }
        Ok(written)
    }

    /// `lseek(2)` on a plain file. Directories are not seekable in this VFS.
    fn lseek(&mut self, owner: u64, fd: u64, offset: i64, whence: u64) -> Result<u64, ()> {
        let index = self.require_right(owner, fd, FD_SEEK)?;
        if self.open_files[index].directory {
            return Err(());
        }
        let path = self.open_files[index].path.clone();
        let (mount, relative) = self.resolve(&path);
        let size = self.mounts[mount].fs.len(&relative)? as i64;
        let current = self.open_files[index].offset as i64;
        let base = match whence {
            0 => 0,
            1 => current,
            2 => size,
            _ => return Err(()),
        };
        let new_offset = base.checked_add(offset).ok_or(())?;
        if new_offset < 0 {
            return Err(());
        }
        self.open_files[index].offset = new_offset as usize;
        Ok(new_offset as u64)
    }

    fn fd_index(&self, owner: u64, fd: u64) -> Result<usize, ()> {
        self.open_files
            .iter()
            .position(|file| file.owner == owner && file.fd == fd)
            .ok_or(())
    }

    /// Finds a descriptor and proves it carries every right in `need`.
    fn require_right(&self, owner: u64, fd: u64, need: u32) -> Result<usize, ()> {
        let index = self.fd_index(owner, fd)?;
        if self.open_files[index].rights & need != need {
            return Err(());
        }
        Ok(index)
    }

    fn fd_rights(&self, owner: u64, fd: u64) -> Option<u32> {
        let index = self.fd_index(owner, fd).ok()?;
        Some(self.open_files[index].rights)
    }

    /// Capsicum-style reduction: the mask can only clear bits, never set one.
    fn limit_fd_rights(&mut self, owner: u64, fd: u64, mask: u32) -> Result<u32, ()> {
        if mask & !FD_ALL != 0 {
            return Err(());
        }
        let index = self.fd_index(owner, fd)?;
        self.open_files[index].rights &= mask;
        Ok(self.open_files[index].rights)
    }

    /// Size of an open file, or `0` for a directory.
    fn fd_len(&self, owner: u64, fd: u64) -> Result<usize, ()> {
        let index = self.require_right(owner, fd, FD_FSTAT)?;
        if self.open_files[index].directory {
            return Ok(0);
        }
        let path = self.open_files[index].path.clone();
        let (mount, relative) = self.resolve(&path);
        self.mounts[mount].fs.len(&relative)
    }

    fn fd_kind(&self, owner: u64, fd: u64) -> Option<u64> {
        let index = self.fd_index(owner, fd).ok()?;
        if self.open_files[index].rights & FD_FSTAT == 0 {
            return None;
        }
        Some(if self.open_files[index].directory {
            FD_KIND_DIR
        } else {
            FD_KIND_FILE
        })
    }

    fn fd_path(&self, owner: u64, fd: u64) -> Option<String> {
        let index = self.fd_index(owner, fd).ok()?;
        if self.open_files[index].rights & FD_FSTAT == 0 {
            return None;
        }
        Some(self.open_files[index].path.clone())
    }

    /// Returns up to `max` directory entries starting at the descriptor's
    /// current index, plus that start index. The offset is not advanced; the
    /// caller advances by exactly the number it serialized into its buffer.
    fn dir_entries_from_fd(
        &self,
        owner: u64,
        fd: u64,
        max: usize,
    ) -> Result<(Vec<DirEntry>, usize), ()> {
        let index = self.require_right(owner, fd, FD_READDIR)?;
        if !self.open_files[index].directory {
            return Err(());
        }
        let path = self.open_files[index].path.clone();
        let (mount, relative) = self.resolve(&path);
        let entries = self.mounts[mount].fs.read_dir(&relative)?;
        let start = self.open_files[index].offset.min(entries.len());
        let end = (start + max).min(entries.len());
        Ok((entries[start..end].to_vec(), start))
    }

    fn advance_dir_fd(&mut self, owner: u64, fd: u64, count: usize) -> Result<(), ()> {
        let index = self.require_right(owner, fd, FD_READDIR)?;
        let new_offset = self.open_files[index].offset.checked_add(count).ok_or(())?;
        self.open_files[index].offset = new_offset;
        Ok(())
    }

    fn resolve_directory(&self, cwd: &str, path: &str) -> Result<String, ()> {
        let resolved = resolve_path(cwd, path)?;
        let (mount, relative) = self.resolve(&resolved);
        if self.mounts[mount].fs.is_directory(&relative)? {
            Ok(resolved)
        } else {
            Err(())
        }
    }

    fn read_dir(&self, cwd: &str, path: &str) -> Result<Vec<DirEntry>, ()> {
        let resolved = resolve_path(cwd, path)?;
        let (mount, relative) = self.resolve(&resolved);
        self.mounts[mount].fs.read_dir(&relative)
    }

    /// Returns the entire contents of a file, resolved by path. Used by the
    /// dynamic ELF loader, which needs the whole image in one buffer. The
    /// length is checked before the read so an oversized file cannot force an
    /// unbounded allocation.
    fn read_file(&self, cwd: &str, path: &str) -> Result<Vec<u8>, ()> {
        let resolved = resolve_path(cwd, path)?;
        let (mount, relative) = self.resolve(&resolved);
        if self.mounts[mount].fs.len(&relative)? > MAX_FILE_BYTES {
            return Err(());
        }
        self.mounts[mount].fs.read_at(&relative, 0, MAX_FILE_BYTES)
    }

    /// Length lookup used by the syscall layer to reject an oversized `run`
    /// target before any file data is copied into kernel memory.
    fn file_len(&self, cwd: &str, path: &str) -> Result<usize, ()> {
        let resolved = resolve_path(cwd, path)?;
        let (mount, relative) = self.resolve(&resolved);
        self.mounts[mount].fs.len(&relative)
    }

    fn read_link(&self, cwd: &str, path: &str) -> Result<String, ()> {
        let resolved = resolve_path(cwd, path)?;
        let (mount, relative) = self.resolve(&resolved);
        self.mounts[mount].fs.read_link(&relative)
    }

    fn lstat_kind(&self, cwd: &str, path: &str) -> Result<u64, ()> {
        let resolved = resolve_path(cwd, path)?;
        let (mount, relative) = self.resolve(&resolved);
        self.mounts[mount].fs.lstat_kind(&relative)
    }

    fn link_len(&self, cwd: &str, path: &str) -> Result<usize, ()> {
        let resolved = resolve_path(cwd, path)?;
        let (mount, relative) = self.resolve(&resolved);
        self.mounts[mount].fs.link_len(&relative)
    }

    /// Resource accounting for the backend that owns `path`.
    fn usage(&self, cwd: &str, path: &str) -> Option<FsUsage> {
        let resolved = resolve_path(cwd, path).ok()?;
        let (mount, relative) = self.resolve(&resolved);
        let fs = &self.mounts[mount].fs;
        if !fs.usage_supported() {
            return None;
        }
        if let Some(usage) = fs.usage(&relative) {
            return Some(usage);
        }
        // A quota prefix may not exist yet: the app is allowed to create it.
        // Treat it as empty only when its parent is an existing directory; a
        // missing parent or a backend error still fails closed.
        let parent = relative.rfind('/').map_or("", |index| &relative[..index]);
        fs.is_directory(parent).ok()?.then(FsUsage::default)
    }

    /// Creates (or overwrites) a file at `path` with `contents`. Bootstrap-only:
    /// the dynamic loader needs an executable in the tree before any program
    /// can write files into it.
    fn seed_file(&mut self, cwd: &str, path: &str, contents: &[u8]) -> Result<(), ()> {
        let resolved = resolve_path(cwd, path)?;
        let (mount, relative) = self.resolve(&resolved);
        let result = self.mounts[mount].fs.seed_file(&relative, contents);
        if result.is_ok() {
            crate::scheduler::invalidate_file_cache(&resolved);
        }
        result
    }

    /// Mounts a new empty backend at `target`.
    ///
    /// `target` must already be a directory in the current tree, exactly one
    /// mount may occupy a point, and only the in-kernel `ramfs` backend is
    /// registered today. Unknown filesystem names fail closed (like ENODEV).
    fn mount(
        &mut self,
        cwd: &str,
        target: &str,
        fstype: &str,
        _source: &str,
        flags: u64,
        in_use: impl FnOnce(&str) -> bool,
    ) -> Result<(), ()> {
        if flags != 0 {
            return Err(());
        }
        if self.mounts.len() >= MAX_MOUNTS {
            return Err(());
        }
        let point = resolve_path(cwd, target)?;
        if point == "/" || self.mounts.iter().any(|mount| mount.point == point) {
            return Err(());
        }
        // The mount point must resolve to an existing directory in the tree
        // the mount is about to shadow.
        let (mount, relative) = self.resolve(&point);
        if !self.mounts[mount].fs.is_directory(&relative)? {
            return Err(());
        }
        // Handles and cwds store absolute paths: mounting over a live path
        // would silently retarget them into the new backend, so refuse.
        if self
            .open_files
            .iter()
            .any(|file| path_is_under(&file.path, &point))
            || in_use(&point)
        {
            return Err(());
        }
        let fs: Box<dyn FileSystem> = match fstype {
            "ramfs" => Box::new(RamFs::empty()),
            "sfs" => Box::new(crate::sfs::Sfs),
            _ => return Err(()),
        };
        self.mounts.push(Mount { point, fs });
        Ok(())
    }

    /// Unmounts the backend at `target`.
    ///
    /// Refuses while the point has child mounts, open files or a live cwd
    /// underneath it — the backend's memory must never outlive a path that
    /// still resolves into it.
    fn umount(
        &mut self,
        cwd: &str,
        target: &str,
        in_use: impl FnOnce(&str) -> bool,
    ) -> Result<(), ()> {
        let point = resolve_path(cwd, target)?;
        if point == "/" {
            return Err(());
        }
        let Some(index) = self.mounts.iter().position(|mount| mount.point == point) else {
            return Err(());
        };
        // Nested mounts keep the parent pinned (EBUSY).
        if self
            .mounts
            .iter()
            .any(|mount| mount.point != point && crate::vfs::path_is_under(&mount.point, &point))
        {
            return Err(());
        }
        if self
            .open_files
            .iter()
            .any(|file| crate::vfs::path_is_under(&file.path, &point))
        {
            return Err(());
        }
        if in_use(&point) {
            return Err(());
        }
        self.mounts.remove(index);
        Ok(())
    }
}

pub fn init() {
    unsafe { *VFS.0.get() = Some(Vfs::new()) };
}

pub fn create(cwd: &str, path: &str) -> Result<(), ()> {
    with_vfs(|vfs| vfs.create_file(cwd, path))
}

pub fn mkdir(cwd: &str, path: &str) -> Result<(), ()> {
    with_vfs(|vfs| vfs.make_directory(cwd, path))
}

/// Removes a closed file. Open handles keep path-based files alive until
/// closed; Unix-style unlink-while-open is intentionally not implemented.
pub fn unlink(cwd: &str, path: &str) -> Result<(), ()> {
    with_vfs(|vfs| vfs.remove_file(cwd, path))
}

/// Removes an empty directory only if no live task uses it as cwd or below it.
pub fn rmdir(cwd: &str, path: &str, in_use: impl FnOnce(&str) -> bool) -> Result<(), ()> {
    with_vfs(|vfs| vfs.remove_directory(cwd, path, in_use))
}

/// Renames without replacing an existing node. Open files and directories
/// used as a live task's cwd stay pinned while handles/cwds are path-based.
pub fn rename(
    cwd: &str,
    source: &str,
    destination: &str,
    in_use: impl FnOnce(&str) -> bool,
) -> Result<(), ()> {
    with_vfs(|vfs| vfs.rename(cwd, source, destination, in_use))
}

pub fn replace(cwd: &str, source: &str, destination: &str) -> Result<(), ()> {
    with_vfs(|vfs| vfs.replace(cwd, source, destination))
}

pub fn open(owner: u64, cwd: &str, path: &str, flags: u64) -> Result<u64, ()> {
    with_vfs(|vfs| vfs.open(owner, cwd, path, flags))
}

pub fn close(owner: u64, fd: u64) -> Result<(), ()> {
    with_vfs(|vfs| vfs.close(owner, fd))
}

pub fn close_task(owner: u64) {
    let saved = interrupts::save_and_disable_irq();
    if let Some(vfs) = vfs_slot() {
        vfs.close_task(owner);
    }
    interrupts::restore_irq(saved);
}

pub fn fd_rights(owner: u64, fd: u64) -> Option<u32> {
    with_vfs(|vfs| vfs.fd_rights(owner, fd))
}

/// Clears every right not in `mask`; returns the resulting mask. Unknown bits
/// in the request are refused rather than silently ignored.
pub fn limit_fd_rights(owner: u64, fd: u64, mask: u32) -> Result<u32, ()> {
    with_vfs(|vfs| vfs.limit_fd_rights(owner, fd, mask))
}

pub fn open_count(owner: u64) -> usize {
    with_vfs(|vfs| vfs.open_count(owner))
}

pub fn open_total() -> usize {
    with_vfs(|vfs| vfs.open_total())
}

/// Duplicates the open descriptors of one task for another (`fork`).
#[cfg(feature = "linux-abi")]
pub fn dup_owner(parent: u64, child: u64) -> bool {
    with_vfs(|vfs| vfs.dup_owner(parent, child))
}

/// Transactional read: `consume` (the copyout) runs under the VFS lock and the
/// descriptor offset advances only when it returns `Ok`. Keeping the check,
/// copy and offset update in one critical section removes the read/advance
/// race as well as the EFAULT offset loss.
pub fn read_with<F>(owner: u64, fd: u64, limit: usize, consume: F) -> Result<usize, ()>
where
    F: FnOnce(&[u8]) -> Result<(), ()>,
{
    with_vfs(|vfs| vfs.read_with(owner, fd, limit, consume))
}

/// Positional read: does not advance the fd offset. Used by file-backed
/// `mmap`, which may map several segments of one file.
pub fn pread_with<F>(
    owner: u64,
    fd: u64,
    offset: usize,
    limit: usize,
    consume: F,
) -> Result<usize, ()>
where
    F: FnOnce(&[u8]) -> Result<(), ()>,
{
    with_vfs(|vfs| vfs.pread_with(owner, fd, offset, limit, consume))
}

pub fn read_path_at(path: &str, offset: usize, limit: usize) -> Result<Vec<u8>, ()> {
    with_vfs(|vfs| vfs.read_path_at(path, offset, limit))
}

/// Writes a file range by path without invalidating the page cache.
/// Write-back that is abandoned when an ordinary write has already updated
/// the cached page. The caller holds no cache lock while the VFS lock is
/// taken, so this cannot invert the cache-to-VFS order used by `write`.
pub fn write_path_at_checked(
    path: &str,
    offset: usize,
    bytes: &[u8],
    object_id: u64,
    first_page: u32,
    versions: &[u64],
) -> Result<usize, ()> {
    with_vfs(|vfs| vfs.write_path_at_checked(path, offset, bytes, object_id, first_page, versions))
}

pub fn write(owner: u64, fd: u64, bytes: &[u8]) -> Result<usize, ()> {
    with_vfs(|vfs| vfs.write(owner, fd, bytes))
}

/// Truncate a writable open file to zero without changing its offset.
pub fn truncate_zero(owner: u64, fd: u64) -> Result<(), ()> {
    with_vfs(|vfs| vfs.truncate_zero(owner, fd))
}

/// Resizes an open writable file to `length` bytes (Linux `ftruncate`).
pub fn truncate_to(owner: u64, fd: u64, length: u64) -> Result<(), ()> {
    with_vfs(|vfs| vfs.truncate_to(owner, fd, length))
}

/// Positional write that does not move the descriptor offset.
pub fn pwrite(owner: u64, fd: u64, offset: u64, bytes: &[u8]) -> Result<usize, ()> {
    with_vfs(|vfs| vfs.pwrite(owner, fd, offset, bytes))
}

pub fn read_dir(cwd: &str, path: &str) -> Result<Vec<DirEntry>, ()> {
    with_vfs(|vfs| vfs.read_dir(cwd, path))
}

/// Opens a directory so `getdents` can walk it.
pub fn open_dir(owner: u64, cwd: &str, path: &str) -> Result<u64, ()> {
    with_vfs(|vfs| vfs.open_dir(owner, cwd, path))
}

pub fn lseek(owner: u64, fd: u64, offset: i64, whence: u64) -> Result<u64, ()> {
    with_vfs(|vfs| vfs.lseek(owner, fd, offset, whence))
}

pub fn fd_len(owner: u64, fd: u64) -> Result<usize, ()> {
    with_vfs(|vfs| vfs.fd_len(owner, fd))
}

pub fn fd_kind(owner: u64, fd: u64) -> Option<u64> {
    with_vfs(|vfs| vfs.fd_kind(owner, fd))
}

pub fn fd_path(owner: u64, fd: u64) -> Option<String> {
    with_vfs(|vfs| vfs.fd_path(owner, fd))
}

pub fn dir_entries_from_fd(owner: u64, fd: u64, max: usize) -> Result<(Vec<DirEntry>, usize), ()> {
    with_vfs(|vfs| vfs.dir_entries_from_fd(owner, fd, max))
}

pub fn advance_dir_fd(owner: u64, fd: u64, count: usize) -> Result<(), ()> {
    with_vfs(|vfs| vfs.advance_dir_fd(owner, fd, count))
}

/// Reads a whole file by path (dynamic ELF loader). Rejects files larger than
/// [`MAX_FILE_BYTES`] before allocating the read buffer.
pub fn read_file(cwd: &str, path: &str) -> Result<Vec<u8>, ()> {
    with_vfs(|vfs| vfs.read_file(cwd, path))
}

/// Returns a file's contents, allowing a caller-specific bound larger than the
/// general [`MAX_FILE_BYTES`] policy. The read is still bounded by `limit` and
/// by the file's real length, so the allocation is exactly the file size. Used
/// by the Linux ABI loader, where a static libc binary is larger than the
/// in-memory VFS cap but only read once and immediately freed.
pub fn read_file_limit(cwd: &str, path: &str, limit: usize) -> Result<Vec<u8>, ()> {
    with_vfs(|vfs| {
        let resolved = resolve_path(cwd, path)?;
        let (mount, relative) = vfs.resolve(&resolved);
        let length = vfs.mounts[mount].fs.len(&relative)?;
        if length > limit {
            return Err(());
        }
        vfs.mounts[mount].fs.read_at(&relative, 0, length)
    })
}

/// Reads a bounded range without materialising the whole file. Used by the
/// streaming Linux ELF loader, which copies segment bytes into their final
/// frames as it parses them.
pub fn read_at(cwd: &str, path: &str, offset: usize, limit: usize) -> Result<Vec<u8>, ()> {
    with_vfs(|vfs| {
        let resolved = resolve_path(cwd, path)?;
        let (mount, relative) = vfs.resolve(&resolved);
        vfs.mounts[mount].fs.read_at(&relative, offset, limit)
    })
}

/// Returns a file's length without reading it. Used to reject an oversized
/// `SYS_SPAWN_PATH` target before kernel memory is allocated.
pub fn file_len(cwd: &str, path: &str) -> Result<usize, ()> {
    with_vfs(|vfs| vfs.file_len(cwd, path))
}

/// Reads a symlink target without following it (Linux `readlink`).
pub fn read_link(cwd: &str, path: &str) -> Result<String, ()> {
    with_vfs(|vfs| vfs.read_link(cwd, path))
}

/// Kind of the final component without following a symlink: 1 file, 2 dir,
/// 3 symlink. Used by `lstat`/`AT_SYMLINK_NOFOLLOW`.
pub fn lstat_kind(cwd: &str, path: &str) -> Result<u64, ()> {
    with_vfs(|vfs| vfs.lstat_kind(cwd, path))
}

/// Size of a symlink's target string (without following it).
pub fn link_len(cwd: &str, path: &str) -> Result<usize, ()> {
    with_vfs(|vfs| vfs.link_len(cwd, path))
}

/// Resource usage of `path` in whichever backend owns it. `None` means the
/// backend cannot account for that subtree.
pub fn usage(cwd: &str, path: &str) -> Option<FsUsage> {
    with_vfs(|vfs| vfs.usage(cwd, path))
}

/// Seeds a bootstrap file into the tree (initramfs-style, boot-time only).
pub fn seed_file(cwd: &str, path: &str, contents: &[u8]) -> Result<(), ()> {
    with_vfs(|vfs| vfs.seed_file(cwd, path, contents))
}

pub fn resolve_directory(cwd: &str, path: &str) -> Result<String, ()> {
    with_vfs(|vfs| vfs.resolve_directory(cwd, path))
}

/// Normalizes `path` against `cwd` without touching the filesystem. Used by
/// security checks that must authorize the same absolute path the backend will
/// later see (a raw `..` must not bypass a prefix check).
pub fn resolve(cwd: &str, path: &str) -> Result<String, ()> {
    resolve_path(cwd, path)
}

/// Mounts a `ramfs` backend at `target`. `source` is accepted for ABI
/// forward-compatibility and ignored by the in-memory backend.
pub fn mount(
    cwd: &str,
    target: &str,
    fstype: &str,
    source: &str,
    flags: u64,
    in_use: impl FnOnce(&str) -> bool,
) -> Result<(), ()> {
    with_vfs(|vfs| vfs.mount(cwd, target, fstype, source, flags, in_use))
}

/// Unmounts the backend at `target`; refuses while it is still in use.
pub fn umount(cwd: &str, target: &str, in_use: impl FnOnce(&str) -> bool) -> Result<(), ()> {
    with_vfs(|vfs| vfs.umount(cwd, target, in_use))
}

/// Serializes every VFS entry point across CPUs.
///
/// Masking IRQs only protects the *local* PE: two CPUs issuing filesystem
/// syscalls would otherwise mutate the shared SFS image buffer and the single
/// virtio request slot concurrently. `SpinLock::lock` disables IRQs as well and
/// restores DAIF when the guard drops, so it replaces the manual mask.
///
/// Lock order: BKL -> `VFS_LOCK`. Nothing inside a VFS backend takes the BKL,
/// and no interrupt handler enters the VFS, so the order is acyclic.
static VFS_LOCK: smp::SpinLock<()> = smp::SpinLock::new(());

fn with_vfs<T>(call: impl FnOnce(&mut Vfs) -> T) -> T {
    let _guard = VFS_LOCK.lock();
    call(vfs_slot().expect("VFS is not initialized"))
}

fn vfs_slot() -> Option<&'static mut Vfs> {
    unsafe { &mut *VFS.0.get() }.as_mut()
}

fn resolve_path(cwd: &str, path: &str) -> Result<String, ()> {
    if path.is_empty() {
        return Err(());
    }
    let mut parts = if path.starts_with('/') {
        Vec::new()
    } else {
        components(cwd).ok_or(())?
    };
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            name if name.len() < MAX_NAME_LEN => parts.push(name),
            _ => return Err(()),
        }
    }

    let mut resolved = String::from("/");
    for (index, component) in parts.iter().enumerate() {
        if index != 0 {
            resolved.push('/');
        }
        resolved.push_str(component);
    }
    if resolved.len() > MAX_PATH_LEN {
        return Err(());
    }
    Ok(resolved)
}

fn components(path: &str) -> Option<Vec<&str>> {
    if path.is_empty() {
        return None;
    }
    let mut result = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                result.pop();
            }
            name if name.len() < MAX_NAME_LEN => result.push(name),
            _ => return None,
        }
    }
    Some(result)
}

/// Components of a backend-relative path: no leading slash, no `..` (the VFS
/// resolver already normalized the absolute path). `""` is the backend root.
fn rel_components(path: &str) -> Result<Vec<&str>, ()> {
    let mut result = Vec::new();
    for component in path.split('/') {
        match component {
            "" | "." => {}
            ".." => return Err(()),
            name if name.len() < MAX_NAME_LEN => result.push(name),
            _ => return Err(()),
        }
    }
    if !result.is_empty() && result.iter().map(|name| name.len() + 1).sum::<usize>() > MAX_PATH_LEN
    {
        return Err(());
    }
    Ok(result)
}

fn directory_mut<'a>(mut node: &'a mut Node, path: &[&str]) -> Result<&'a mut Vec<Node>, ()> {
    for &component in path {
        let children = match &mut node.kind {
            NodeKind::Directory(children) => children,
            NodeKind::File(_) => return Err(()),
        };
        node = children
            .iter_mut()
            .find(|child| child.name == component)
            .ok_or(())?;
    }
    match &mut node.kind {
        NodeKind::Directory(children) => Ok(children),
        NodeKind::File(_) => Err(()),
    }
}

fn find_node<'a>(root: &'a Node, path: &[&str]) -> Option<&'a Node> {
    let mut node = root;
    for &component in path {
        let children = match &node.kind {
            NodeKind::Directory(children) => children,
            NodeKind::File(_) => return None,
        };
        node = children.iter().find(|child| child.name == component)?;
    }
    Some(node)
}

fn find_node_mut<'a>(root: &'a mut Node, path: &[&str]) -> Option<&'a mut Node> {
    let mut node = root;
    for &component in path {
        let children = match &mut node.kind {
            NodeKind::Directory(children) => children,
            NodeKind::File(_) => return None,
        };
        node = children.iter_mut().find(|child| child.name == component)?;
    }
    Some(node)
}

// Re-export the pure helpers used above from the library crate so the bin and
// the host tests exercise the exact same matching logic.
pub use silver_microkernel::{mount_match, path_is_under};

/// Boot-time integration self-test for the mount layer. Exercises the real
/// global VFS (mount, nested mount, longest-prefix resolution, conflicts,
/// unknown filesystem, open-file pinning, unmount and compatibility of the
/// pre-existing operations). Best-effort cleanup runs even on failure.
pub fn run_self_test() {
    let mut stage = 0_u32;
    let passed = self_test_inner(&mut stage);
    // Always return the tree to its pre-test shape.
    close_task(101);
    close_task(102);
    let _ = unlink("/", "/tmp/vfs_compat");
    let _ = umount("/", "/tmp/vfs_selftest/sub", |_| false);
    let _ = umount("/", "/tmp/vfs_selftest", |_| false);
    let _ = rmdir("/", "/tmp/vfs_selftest/sub", |_| false);
    let _ = rmdir("/", "/tmp/vfs_selftest", |_| false);
    if passed {
        console::write_str("VFS SELFTEST: PASS\r\n");
    } else {
        console::write_str("VFS SELFTEST: FAIL stage=");
        console::write_dec_u64(stage as u64);
        console::write_str("\r\n");
    }
}

fn self_test_inner(stage: &mut u32) -> bool {
    *stage = 1;
    if mkdir("/", "/tmp/vfs_selftest").is_err() {
        return false;
    }
    *stage = 2;
    if mount("/", "/tmp/vfs_selftest", "ramfs", "selftest", 0, |_| false).is_err() {
        return false;
    }
    *stage = 3;
    // A second mount at the same point must be rejected.
    if mount("/", "/tmp/vfs_selftest", "ramfs", "selftest", 0, |_| false).is_ok() {
        return false;
    }
    *stage = 4;
    // Unknown filesystem must fail closed (ENODEV).
    if mount("/", "/tmp/vfs_selftest", "ext4", "selftest", 0, |_| false).is_ok() {
        return false;
    }
    *stage = 5;
    if create("/", "/tmp/vfs_selftest/file").is_err() {
        return false;
    }
    let fd = match open(0, "/", "/tmp/vfs_selftest/file", OPEN_WRITE) {
        Ok(fd) => fd,
        Err(_) => return false,
    };
    if write(0, fd, b"hello").is_err() || close(0, fd).is_err() {
        return false;
    }
    *stage = 6;
    let writable = match open(0, "/", "/tmp/vfs_selftest/file", OPEN_WRITE) {
        Ok(fd) => fd,
        Err(_) => return false,
    };
    let readonly = match open(0, "/", "/tmp/vfs_selftest/file", 0) {
        Ok(fd) => fd,
        Err(_) => return false,
    };
    if truncate_zero(0, readonly).is_ok()
        || truncate_zero(0, writable).is_err()
        || read_file("/", "/tmp/vfs_selftest/file").ok().as_deref() != Some(&[])
        || write(0, writable, b"hello").is_err()
        || close(0, writable).is_err()
        || close(0, readonly).is_err()
    {
        return false;
    }
    match read_file("/", "/tmp/vfs_selftest/file") {
        Ok(data) if data == b"hello".to_vec() => {}
        _ => return false,
    }
    *stage = 61;
    // Capsicum-lite: a read-only descriptor starts with read/seek/stat and
    // no write or truncate, can only be narrowed, and the narrowed mask is
    // enforced by every fd operation. Widening is refused, unknown bits are
    // refused, and the descriptor still works for the rights it kept.
    let capsicum_fd = match open(0, "/", "/tmp/vfs_selftest/file", 0) {
        Ok(fd) => fd,
        Err(_) => return false,
    };
    *stage = 62;
    let initial = match fd_rights(0, capsicum_fd) {
        Some(rights) => rights,
        None => return false,
    };
    if initial & (FD_READ | FD_SEEK | FD_FSTAT) != (FD_READ | FD_SEEK | FD_FSTAT)
        || initial & (FD_WRITE | FD_TRUNCATE) != 0
    {
        return false;
    }
    *stage = 63;
    let kept = FD_READ | FD_FSTAT;
    if limit_fd_rights(0, capsicum_fd, kept).ok() != Some(kept) {
        return false;
    }
    *stage = 64;
    if write(0, capsicum_fd, b"x").is_ok() {
        return false;
    }
    *stage = 65;
    if lseek(0, capsicum_fd, 0, 0).is_ok() {
        return false;
    }
    *stage = 66;
    if truncate_zero(0, capsicum_fd).is_ok() {
        return false;
    }
    *stage = 67;
    if fd_len(0, capsicum_fd).is_err() {
        return false;
    }
    *stage = 68;
    if read_with(0, capsicum_fd, 8, |_| Ok(())).is_err() {
        return false;
    }
    *stage = 69;
    if limit_fd_rights(0, capsicum_fd, FD_ALL).ok() != Some(kept)
        || fd_rights(0, capsicum_fd) != Some(kept)
    {
        return false;
    }
    *stage = 70;
    if limit_fd_rights(0, capsicum_fd, 0x8000_0000).is_ok() || close(0, capsicum_fd).is_err() {
        return false;
    }
    *stage = 7;
    // Per-task handle quota: one owner may hold at most 32 descriptors, but
    // another owner must still be able to open a descriptor. This also
    // exercises the owner check in `close_task` during cleanup above.
    let mut quota_fds = Vec::new();
    for _ in 0..MAX_OPEN_FILES_PER_TASK {
        match open(101, "/", "/tmp/vfs_selftest/file", 0) {
            Ok(fd) => quota_fds.push(fd),
            Err(_) => return false,
        }
    }
    if open(101, "/", "/tmp/vfs_selftest/file", 0).is_ok()
        || open(102, "/", "/tmp/vfs_selftest/file", 0).is_err()
    {
        return false;
    }
    for fd in quota_fds {
        if close(101, fd).is_err() {
            return false;
        }
    }
    close_task(102);
    *stage = 8;
    if mkdir("/", "/tmp/vfs_selftest/sub").is_err()
        || mount("/", "/tmp/vfs_selftest/sub", "ramfs", "selftest", 0, |_| {
            false
        })
        .is_err()
        || create("/", "/tmp/vfs_selftest/sub/nested").is_err()
    {
        return false;
    }
    *stage = 8;
    // Longest-prefix: the nested file lives in the child mount only, while
    // the parent file is still reachable through the parent mount.
    if read_file("/", "/tmp/vfs_selftest/sub/nested").is_err()
        || read_file("/", "/tmp/vfs_selftest/file").is_err()
    {
        return false;
    }
    *stage = 9;
    // A parent with a mounted child is busy.
    if umount("/", "/tmp/vfs_selftest", |_| false).is_ok() {
        return false;
    }
    *stage = 10;
    // An open handle pins its mount.
    let fd = match open(0, "/", "/tmp/vfs_selftest/sub/nested", OPEN_WRITE) {
        Ok(fd) => fd,
        Err(_) => return false,
    };
    if umount("/", "/tmp/vfs_selftest/sub", |_| false).is_ok() {
        return false;
    }
    if close(0, fd).is_err() {
        return false;
    }
    *stage = 11;
    if umount("/", "/tmp/vfs_selftest/sub", |_| false).is_err() {
        return false;
    }
    *stage = 12;
    // The shadowed directory created in the parent mount is visible again.
    if resolve_directory("/", "/tmp/vfs_selftest/sub").is_err() {
        return false;
    }
    if umount("/", "/tmp/vfs_selftest", |_| false).is_err() {
        return false;
    }
    *stage = 13;
    // The underlying root directory survives the mount, but the file that
    // lived in the now-dropped backend is gone.
    if resolve_directory("/", "/tmp/vfs_selftest").is_err()
        || read_file("/", "/tmp/vfs_selftest/file").is_ok()
    {
        return false;
    }
    // Unmounting a point with no mount must fail.
    if umount("/", "/tmp/vfs_selftest", |_| false).is_ok() {
        return false;
    }
    *stage = 14;
    // Existing operations on the root filesystem keep working.
    if create("/", "/tmp/vfs_compat").is_err()
        || read_file("/", "/tmp/vfs_compat").is_err()
        || unlink("/", "/tmp/vfs_compat").is_err()
    {
        return false;
    }
    true
}
