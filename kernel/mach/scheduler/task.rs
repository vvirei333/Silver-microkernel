//! Task data types and the per-task address-space/ledger methods.
//!
//! Split out of `scheduler/mod.rs` (`REFACTOR.md` step 2). The type graph is
//! the stable part of the scheduler: `Task` and everything it embeds move
//! together, and `impl Task` — the `brk`/`mmap`/region bookkeeping that used
//! to live at the bottom of the file — moves with them.
//!
//! Visibility: fields and inherent methods that `scheduler/mod.rs` reads are
//! `pub(super)`, i.e. visible inside the scheduler module and nowhere else.
//! That is the minimum a data move needs; nothing becomes `pub(crate)`.

use super::*;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum TaskState {
    Ready,
    Running,
    Sleeping(u64),
    Blocked,
    BlockedUntil(u64),
    Stopped,
    /// Suspended by memory/power policy (Jetsam-style). Unlike `Stopped`, which
    /// is a console/debugger hand-off, `Frozen` is a policy decision: the task
    /// keeps every resource but is never dispatched until thawed. `resume_state`
    /// remembers what it was doing so a thaw is lossless.
    Frozen,
    Dead,
    /// Terminated, executable resources already released; the small record
    /// survives only until a permitted wait consumes its exit status.
    Zombie,
}

#[repr(C, align(16))]
pub struct TaskContext {
    pub(super) registers: [u64; 12],
    pub(super) stack_pointer: u64,
    pub(super) user_stack_pointer: u64,
    pub(super) elr: u64,
    /// User TLS (TPIDR_EL0). Kernel per-CPU state lives in TPIDR_EL1.
    pub(super) tls: u64,
}

impl TaskContext {
    pub(super) const fn zero() -> Self {
        Self {
            registers: [0; 12],
            stack_pointer: 0,
            user_stack_pointer: 0,
            elr: 0,
            tls: 0,
        }
    }
}

#[derive(Copy, Clone)]
#[repr(C)]
pub struct TaskInfo {
    pub id: u64,
    pub state: u64,
    pub program: u64,
    pub argument: u64,
}

/// One anonymous mapping installed by `SYS_MMAP`. Kept sorted by
/// Ownership handle for a true `MAP_SHARED` memory-file window. The frames
/// belong to the memfd, so unmapping this region must not free them; holding
/// the handle keeps the memfd (and its frames) alive while a mapping exists.
#[derive(Clone, Default)]
pub(super) struct SharedMapping {
    #[cfg(feature = "linux-abi")]
    pub(super) owner: Option<crate::linux_fd::MappedFile>,
}

impl SharedMapping {
    pub(super) fn is_some(&self) -> bool {
        #[cfg(feature = "linux-abi")]
        {
            self.owner.is_some()
        }
        #[cfg(not(feature = "linux-abi"))]
        {
            false
        }
    }
}

/// One refcounted page object for a lazy mapping.  Until `fork` the owning
/// region mutates it directly; after `fork` the same object is shared by
/// every child and pages broken by a write live in the region's private
/// `pages` map.  The object frees its frames only when the last mapping
/// drops it, so a child can outlive the parent that populated it.
pub(super) struct VmObject {
    /// Unique per object, so a write-back snapshot cannot be mistaken for a
    /// later object created for the same path.
    pub(super) id: u64,
    pub(super) pages: BTreeMap<u32, (usize, u32)>,
    /// Absolute file pages written through a writable `MAP_SHARED` region
    /// and not yet written back to SFS. `msync`, `munmap` and teardown clear
    /// entries after a successful write.
    pub(super) dirty: BTreeSet<u32>,
    /// Sticky once any shared mapping references this object. A normal write
    /// may then update a clean cached page in place instead of dropping the
    /// cache, while a purely private cache is invalidated to preserve its
    /// snapshot.
    pub(super) shared: bool,
    /// Per-page mutation counter. A normal `write` that updates a cached page
    /// bumps it, so an older write-back snapshot cannot overwrite newer data.
    pub(super) versions: BTreeMap<u32, u64>,
    next_version: u64,
}

static NEXT_VM_OBJECT_ID: AtomicU64 = AtomicU64::new(1);

impl VmObject {
    pub(super) fn new() -> Self {
        Self {
            id: NEXT_VM_OBJECT_ID.fetch_add(1, Ordering::Relaxed).max(1),
            pages: BTreeMap::new(),
            dirty: BTreeSet::new(),
            shared: false,
            versions: BTreeMap::new(),
            next_version: 1,
        }
    }

    fn next_page_version(&mut self) -> u64 {
        let version = self.next_version;
        self.next_version = self.next_version.wrapping_add(1).max(1);
        version
    }

    fn page_count_range(&self, start: u32, end: u32) -> usize {
        self.pages.range(start..end).count()
    }
}

impl Drop for VmObject {
    fn drop(&mut self) {
        for &(page, generation) in self.pages.values() {
            if !frame_allocator::free_page_tagged(page, generation) {
                console::write_str("VM: object release refused page 0x");
                console::write_hex_u64(page as u64);
                console::write_str(" - leaked\r\n");
            }
        }
    }
}

/// A `VmObject` for one VFS path. The cache holds a strong reference so a
/// later mapping reuses faulted pages after the previous mapping is gone.
/// Both the entry count and the cached page count are bounded; the oldest
/// entry is dropped first, and a dropped entry still has to wait for its
/// live mappings before its frames can return to the allocator.
struct FileObjectEntry {
    path: String,
    object: Arc<crate::smp::SpinLock<VmObject>>,
    last_used: u64,
}

const FILE_OBJECT_CACHE_LEN: usize = 64;
/// Soft budget for pages retained without a mapping. A single live mapping
/// can still fault more pages than this because its frames stay mapped; the
/// budget is rechecked every 64 new file pages and on the next lookup.
const FILE_OBJECT_CACHE_PAGES: usize = 8192;

static FILE_OBJECTS: crate::smp::SpinLock<Vec<FileObjectEntry>> =
    crate::smp::SpinLock::new(Vec::new());

/// Whether the cache still owns `base`. The weak-to-strong change means the
/// cache adds its own `Arc`, so `strong_count() == 1` no longer identifies
/// the last mapping; shadow reclaim must exclude the cache reference.
fn file_cache_holds(base: &Arc<crate::smp::SpinLock<VmObject>>) -> bool {
    let cache = FILE_OBJECTS.lock();
    cache.iter().any(|entry| Arc::ptr_eq(&entry.object, base))
}

fn file_cache_page_count(cache: &[FileObjectEntry]) -> usize {
    cache
        .iter()
        .map(|entry| entry.object.lock().pages.len())
        .sum()
}

fn evict_file_cache_with(
    cache: &mut Vec<FileObjectEntry>,
    entries: usize,
    pages: usize,
) -> Vec<FileObjectEntry> {
    let mut evicted = Vec::new();
    while cache.len() > entries || file_cache_page_count(cache) > pages {
        // Never drop unflushed shared-file data. A dirty entry with a live
        // mapping will become clean on `msync` or teardown; until then the
        // cache may exceed its soft budget.
        let Some(index) = cache
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.object.lock().dirty.is_empty())
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(index, _)| index)
        else {
            break;
        };
        evicted.push(cache.remove(index));
    }
    evicted
}

fn evict_file_cache(cache: &mut Vec<FileObjectEntry>) -> Vec<FileObjectEntry> {
    evict_file_cache_with(cache, FILE_OBJECT_CACHE_LEN, FILE_OBJECT_CACHE_PAGES)
}

/// Applies the page budget while file faults grow an object. Checking every
/// 64 pages bounds the overshoot without taking the cache lock on each fault.
fn note_file_cache_page() {
    static TICK: AtomicUsize = AtomicUsize::new(0);
    if TICK.fetch_add(1, Ordering::Relaxed) % 64 == 0 {
        let mut cache = FILE_OBJECTS.lock();
        let evicted = evict_file_cache(&mut cache);
        drop(cache);
        drop(evicted);
    }
}

fn file_vm_object(path: &str) -> Arc<crate::smp::SpinLock<VmObject>> {
    let mut cache = FILE_OBJECTS.lock();
    let tick = cache
        .iter()
        .map(|entry| entry.last_used)
        .max()
        .unwrap_or(0)
        .wrapping_add(1);
    if let Some(entry) = cache.iter_mut().find(|entry| entry.path == path) {
        entry.last_used = tick;
        return Arc::clone(&entry.object);
    }
    let object = Arc::new(crate::smp::SpinLock::new(VmObject::new()));
    cache.push(FileObjectEntry {
        path: String::from(path),
        object: Arc::clone(&object),
        last_used: tick,
    });
    let evicted = evict_file_cache(&mut cache);
    drop(cache);
    drop(evicted);
    object
}

/// Applies an ordinary `write`/`pwrite` to every cached page of `path`.
/// Without this, a live `MAP_SHARED` mapping keeps stale bytes and its later
/// write-back can overwrite the newer file contents. Pages are updated in
/// place; bytes that fall outside an already cached page are left to the
/// backend and are read on the next fault.
pub(crate) fn file_cache_write_through(path: &str, offset: usize, bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let mut cache = FILE_OBJECTS.lock();
    let tick = cache
        .iter()
        .map(|entry| entry.last_used)
        .max()
        .unwrap_or(0)
        .wrapping_add(1);
    let mut updated = false;
    for entry in cache.iter_mut().filter(|entry| entry.path == path) {
        entry.last_used = tick;
        let mut object = entry.object.lock();
        // A purely private cache may be a MAP_PRIVATE snapshot and has to be
        // dropped so the next mapping reads the new file contents. A shared
        // object stays cached: update every page the write touches in place
        // so live mappings see it, and keep any dirty write-back pending.
        if !object.shared && object.dirty.is_empty() {
            continue;
        }
        let mut position = 0usize;
        while position < bytes.len() {
            let absolute = offset.saturating_add(position);
            let key = (absolute / PAGE_SIZE) as u32;
            let within = absolute % PAGE_SIZE;
            let take = (PAGE_SIZE - within).min(bytes.len() - position);
            if let Some(&(page, _generation)) = object.pages.get(&key) {
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        bytes.as_ptr().add(position),
                        (phys_to_virt(page) as *mut u8).add(within),
                        take,
                    );
                }
                let version = object.next_page_version();
                object.versions.insert(key, version);
            }
            position += take;
        }
        updated = true;
    }
    updated
}

/// Whether a write-back snapshot still describes the live cached page.
/// The caller holds the VFS lock, so a normal write cannot update the page
/// between this check and the backend write it guards.
pub(crate) fn file_cache_writeback_allowed(
    path: &str,
    object_id: u64,
    first_page: u32,
    versions: &[u64],
) -> bool {
    let cache = FILE_OBJECTS.lock();
    let Some(entry) = cache.iter().find(|entry| entry.path == path) else {
        return false;
    };
    let object = entry.object.lock();
    if object.id != object_id {
        return false;
    }
    versions.iter().enumerate().all(|(slot, expected)| {
        let key = first_page.wrapping_add(slot as u32);
        object.versions.get(&key).copied().unwrap_or(0) == *expected
    })
}

/// Drops the cache entry for `path` after a VFS mutation. Mappings that
/// already hold the object keep their snapshot; the next `mmap` reads the new
/// file contents into a fresh object instead of reusing stale pages.
pub(crate) fn invalidate_file_cache(path: &str) {
    let mut cache = FILE_OBJECTS.lock();
    let mut removed = Vec::new();
    let mut index = 0;
    while index < cache.len() {
        if cache[index].path == path {
            removed.push(cache.remove(index));
        } else {
            index += 1;
        }
    }
    drop(cache);
    drop(removed);
}

/// Boot proof that the cache's two limits evict the oldest entry. The page
/// case uses three two-page objects and a four-page budget; the entry case
/// uses five empty objects and a three-entry limit.
pub(super) fn run_file_cache_eviction_selftest() -> bool {
    let mut cache = Vec::new();
    for (index, name) in ["f0", "f1", "f2"].iter().enumerate() {
        let mut object = VmObject::new();
        for page_index in 0..2 {
            let Some(frame) = frame_allocator::alloc_user_page_tagged() else {
                drop(cache);
                return false;
            };
            object.pages.insert((index * 2 + page_index) as u32, frame);
        }
        cache.push(FileObjectEntry {
            path: String::from(*name),
            object: Arc::new(crate::smp::SpinLock::new(object)),
            last_used: index as u64,
        });
    }
    let evicted = evict_file_cache_with(&mut cache, 8, 4);
    let pages_ok = cache.len() == 2
        && file_cache_page_count(&cache) == 4
        && evicted.len() == 1
        && evicted[0].path == "f0";
    drop(evicted);
    drop(cache);

    let mut entries = Vec::new();
    for (index, name) in ["e0", "e1", "e2", "e3", "e4"].iter().enumerate() {
        entries.push(FileObjectEntry {
            path: String::from(*name),
            object: Arc::new(crate::smp::SpinLock::new(VmObject::new())),
            last_used: index as u64,
        });
    }
    let evicted = evict_file_cache_with(&mut entries, 3, usize::MAX);
    let entries_ok = entries.len() == 3
        && evicted.len() == 2
        && evicted[0].path == "e0"
        && evicted[1].path == "e1";
    drop(evicted);
    drop(entries);

    // A dirty entry is never evicted: the oldest clean object goes first,
    // and the dirty pages stay available for a later write-back.
    let mut dirty = Vec::new();
    for (index, name) in ["d0", "d1", "d2"].iter().enumerate() {
        let mut object = VmObject::new();
        for page_index in 0..2 {
            let Some(frame) = frame_allocator::alloc_user_page_tagged() else {
                drop(dirty);
                return false;
            };
            let key = (index * 2 + page_index) as u32;
            object.pages.insert(key, frame);
            if index == 0 {
                object.dirty.insert(key);
            }
        }
        dirty.push(FileObjectEntry {
            path: String::from(*name),
            object: Arc::new(crate::smp::SpinLock::new(object)),
            last_used: index as u64,
        });
    }
    let evicted = evict_file_cache_with(&mut dirty, 8, 4);
    let dirty_ok = dirty.len() == 2
        && evicted.len() == 1
        && evicted[0].path == "d1"
        && dirty[0].path == "d0"
        && !dirty[0].object.lock().dirty.is_empty()
        && file_cache_page_count(&dirty) == 4;
    drop(evicted);
    drop(dirty);

    // A normal write updates a cached page in place and invalidates only the
    // older write-back snapshot, not the whole cache entry.
    let coherent_ok = {
        let object = file_vm_object("cache-coherence");
        let Some((page, generation)) = frame_allocator::alloc_user_page_tagged() else {
            return false;
        };
        unsafe {
            core::ptr::write_bytes(phys_to_virt(page) as *mut u8, 0, PAGE_SIZE);
        }
        let (id, version) = {
            let mut state = object.lock();
            state.pages.insert(0, (page, generation));
            state.dirty.insert(0);
            let version = state.next_page_version();
            state.versions.insert(0, version);
            (state.id, version)
        };
        let before = file_cache_writeback_allowed("cache-coherence", id, 0, &[version]);
        file_cache_write_through("cache-coherence", 1, b"AB");
        let content_ok = unsafe {
            let data = core::slice::from_raw_parts(phys_to_virt(page) as *const u8, 3);
            data[0] == 0 && data[1] == b'A' && data[2] == b'B'
        };
        let after = file_cache_writeback_allowed("cache-coherence", id, 0, &[version]);
        invalidate_file_cache("cache-coherence");
        drop(object);
        before && !after && content_ok
    };
    let ok = pages_ok && entries_ok && dirty_ok && coherent_ok;
    {
        crate::console::write_str(if ok {
            "FILE CACHE EVICT PASS (pages=4 entries=3)\r\n"
        } else {
            "FILE CACHE EVICT FAIL\r\n"
        });
    }
    ok
}

/// `virtual_address` so the first-fit allocator can scan in a single pass.
#[derive(Clone)]
pub(super) struct MmapRegion {
    pub(super) virtual_address: usize,
    pub(super) page_count: usize,
    pub(super) physical_start: usize,
    pub(super) generation: u32,
    /// `PROT_*` the mapping was created with; `fork` must reuse it.
    pub(super) prot: u64,
    /// Set for a `MAP_SHARED` memfd window: the frames are memfd-owned.
    pub(super) shared: SharedMapping,
    /// File-backed `MAP_PRIVATE` pages are allocated one frame at a time (a
    /// library segment is far larger than the contiguous allocator can still
    /// find after a few hundred mappings). Empty for anonymous and shared
    /// regions, whose frames are one contiguous run in `physical_start`.
    pub(super) frames: Vec<(usize, u32)>,
    /// Anonymous reservation whose frames are allocated on first touch.
    /// Linux hands out large `PROT_NONE` reservations (glibc's 128 MiB
    /// `new_heap` probe) expecting no memory to be committed; an eager
    /// allocator answers `ENOMEM` and glibc retries forever.
    pub(super) lazy: bool,
    /// Private pages of a lazy region, keyed by page offset. Before `fork`
    /// the shared object holds every faulted page and this map is empty; a
    /// write after `fork` puts a broken page here instead of mutating the
    /// object the child still maps.
    pub(super) pages: BTreeMap<u32, (usize, u32)>,
    /// Backing object for a lazy mapping. The same object is referenced by
    /// every `fork` child, so it must outlive any one address space.
    pub(super) base: Option<Arc<crate::smp::SpinLock<VmObject>>>,
    /// Bias from this region's offset to a key in `base`. A split region
    /// keeps the object's original offsets so both halves can share it.
    pub(super) base_bias: u32,
    /// Object-page offsets whose frame this task has charged to its ledger.
    /// A cached file page may already exist because another task faulted it
    /// first; that page is visible here but not charged until this region maps
    /// it. Teardown releases only these charges, never every visible object
    /// page.
    pub(super) charged_base: BTreeSet<u32>,
    /// Pages broken out of an anonymous contiguous run by copy-on-write,
    /// keyed by page offset. The base run stays owned as a whole; these are
    /// additional private frames, so one write never copies its neighbours.
    pub(super) cow_pages: BTreeMap<u32, (usize, u32)>,
    /// Set when this region was forked. A later `mprotect` that adds write
    /// must leave the PTE read-only, otherwise it would write straight into
    /// frames the parent and child still share.
    pub(super) cow_shared: bool,
    /// File-backed lazy region: `(path, byte offset of the mapping inside the
    /// file)`. Pages are read from the file on first touch, so mapping a
    /// 160 MiB library costs only the pages the program actually executes.
    /// The SFS image is immutable, so a path is a stable reference even after
    /// the client closes the descriptor; a file removed from a writable mount
    /// turns the fault into a task kill instead of a stale read.
    pub(super) file: Option<(alloc::string::String, usize)>,
    /// `MAP_SHARED` file region. Stores write the cached object page and mark
    /// it dirty instead of copying a private frame; `msync`, `munmap` and
    /// teardown write dirty pages back to the file.
    pub(super) file_shared: bool,
    /// The shared file was opened writable, so a later `mprotect` may add
    /// `PROT_WRITE`. Linux refuses to add write to a shared mapping of a
    /// read-only file; recording it at `mmap` time enforces the same rule.
    pub(super) file_may_write: bool,
}

impl MmapRegion {
    fn base_key_range(&self, start: u32, count: u32) -> (u32, u32) {
        let first = self.base_bias.saturating_add(start);
        (first, first.saturating_add(count))
    }

    fn base_page_count_range(&self, start: u32, count: u32) -> usize {
        let Some(base) = &self.base else {
            return 0;
        };
        let (first, last) = self.base_key_range(start, count);
        base.lock().page_count_range(first, last)
    }

    /// Region-relative offsets of every object page in this region's range.
    /// `fork` charges the child for all of them, so the child's charged set
    /// starts with the full visible set rather than the parent's subset.
    pub(super) fn base_offsets(&self) -> BTreeSet<u32> {
        let mut offsets = BTreeSet::new();
        let Some(base) = &self.base else {
            return offsets;
        };
        let (first, last) = self.base_key_range(0, self.page_count as u32);
        let object = base.lock();
        for key in object.pages.range(first..last).map(|(&key, _)| key) {
            offsets.insert(key - first);
        }
        offsets
    }

    /// Pages resident in this region: shared object pages plus private
    /// overrides. Used for fork quota accounting and teardown.
    pub(super) fn resident_pages(&self) -> usize {
        self.pages.len() + self.base_page_count_range(0, self.page_count as u32)
    }

    /// Drops object pages that a private override already covers when this
    /// region is the last user of the object. The PTE points at the override,
    /// so nobody can observe the stale object page; removing it keeps a
    /// long-lived parent from retaining one dead frame per written page after
    /// its children exit. Returns how many task charges were released.
    fn prune_shadowed_base(&mut self) -> usize {
        let Some(base) = &self.base else {
            return 0;
        };
        // The strong cache contributes one reference. A region is the last
        // mapping when it is the only owner, or when only this region and the
        // cache still hold the object.
        let strong = Arc::strong_count(base);
        let last_mapping = strong == 1 || (strong == 2 && file_cache_holds(base));
        if self.pages.is_empty() || !last_mapping {
            return 0;
        }
        let (first, last) = self.base_key_range(0, self.page_count as u32);
        let mut removed = Vec::new();
        {
            let mut object = base.lock();
            let keys: Vec<u32> = object
                .pages
                .range(first..last)
                .filter(|(&key, _)| self.pages.contains_key(&(key - first)))
                .map(|(&key, _)| key)
                .collect();
            for key in keys {
                if let Some(frame) = object.pages.remove(&key) {
                    removed.push((key - first, frame));
                }
            }
        }
        let mut released = 0;
        for (offset, (page, generation)) in removed {
            if self.charged_base.remove(&offset) {
                released += 1;
            }
            if !frame_allocator::free_page_tagged(page, generation) {
                console::write_str("VM: shadow release refused page 0x");
                console::write_hex_u64(page as u64);
                console::write_str(" - leaked\r\n");
            }
        }
        released
    }

    /// Writes dirty shared-file pages in `[start, start + count)` back to
    /// `file`. The dirty bit stays set unless `clear` is requested, because a
    /// PTE that was already writable can take another store without a fault;
    /// sticky bits make the next `msync` or teardown write it again. Page data
    /// is copied under the object lock; the block-device write itself runs
    /// without holding it.
    pub(super) fn flush_dirty_range(&self, start: u32, count: u32, clear: bool) -> bool {
        if !self.file_shared {
            return true;
        }
        let (Some(base), Some((path, _))) = (&self.base, &self.file) else {
            return true;
        };
        let (first, last) = self.base_key_range(start, count);
        let (object_id, keys): (u64, Vec<(u32, u64)>) = {
            let object = base.lock();
            (
                object.id,
                object
                    .pages
                    .range(first..last)
                    .filter(|(&key, _)| object.dirty.contains(&key))
                    .map(|(&key, _)| (key, object.versions.get(&key).copied().unwrap_or(0)))
                    .collect(),
            )
        };
        // Batch adjacent pages into one `write_path_at`, up to 64 KiB. A
        // single shared mapping often dirties a long run, and one block-layer
        // request per page made `msync` needlessly chatty. A hole or a
        // disappeared page falls back to the per-page path.
        const MAX_WRITE_BACK_PAGES: usize = 16;
        let mut index = 0;
        while index < keys.len() {
            let first = keys[index].0;
            let mut end = index + 1;
            while end < keys.len()
                && keys[end].0 == keys[end - 1].0 + 1
                && end - index < MAX_WRITE_BACK_PAGES
            {
                end += 1;
            }
            let group = &keys[index..end];
            let group_versions: Vec<u64> = group.iter().map(|&(_, version)| version).collect();
            let mut buffer = alloc::vec![0_u8; group.len() * PAGE_SIZE];
            let mut present = true;
            {
                let object = base.lock();
                for (slot, (key, _version)) in group.iter().enumerate() {
                    let Some(&(page, _generation)) = object.pages.get(key) else {
                        present = false;
                        break;
                    };
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            phys_to_virt(page) as *const u8,
                            buffer.as_mut_ptr().add(slot * PAGE_SIZE),
                            PAGE_SIZE,
                        );
                    }
                }
            }
            if !present {
                // Rare: keep the old one-page semantics rather than writing
                // zeros for the missing slot.
                if !flush_dirty_page(base, path, first, clear) {
                    return false;
                }
                index += 1;
                continue;
            }
            let offset = first as usize * PAGE_SIZE;
            if crate::vfs::write_path_at_checked(
                path,
                offset,
                &buffer,
                object_id,
                first,
                &group_versions,
            ) != Ok(buffer.len())
            {
                let mut object = base.lock();
                for (key, _version) in group {
                    if object.pages.contains_key(key) {
                        object.dirty.insert(*key);
                    }
                }
                return false;
            }
            let unchanged = {
                let object = base.lock();
                group.iter().all(|&(key, version)| {
                    object.versions.get(&key).copied().unwrap_or(0) == version
                })
            };
            if !unchanged {
                // A normal write raced this batch and made at least one
                // snapshot stale. The checked VFS call may have skipped the
                // whole group, so finish every page individually; pages the
                // batch already wrote are simply written again.
                for &(key, _version) in group {
                    if !flush_dirty_page(base, path, key, clear) {
                        return false;
                    }
                }
                index = end;
                continue;
            }
            if clear {
                let mut object = base.lock();
                for (key, _version) in group {
                    if object.pages.contains_key(key) {
                        object.dirty.remove(key);
                    }
                }
            }
            index = end;
        }
        true
    }

    /// Frees the private pages with offsets in `[start, start + count)` and
    /// returns how many task charges were released. Shared object pages are
    /// freed only when this region is the last reference; otherwise the
    /// frame stays alive for the other mappings. Only offsets recorded in
    /// `charged_base` return a ledger credit, because a cached page may have
    /// been loaded by another task and never charged here.
    pub(super) fn free_pages_range(&mut self, start: u32, count: u32) -> usize {
        if self.file_shared {
            // Sticky dirty bits keep a later store through an already-writable
            // PTE covered. Only clear them when this is the last mapping of
            // the object (cache Arc plus this region), so no writer remains.
            let clear = self
                .base
                .as_ref()
                .map(|base| Arc::strong_count(base) <= 2)
                .unwrap_or(true);
            let _ = self.flush_dirty_range(start, count, clear);
        }
        let end = start.saturating_add(count);
        let keys: Vec<u32> = self.pages.range(start..end).map(|(&key, _)| key).collect();
        let mut released = 0;
        for key in keys {
            if let Some((page, generation)) = self.pages.remove(&key) {
                let _ = frame_allocator::free_page_tagged(page, generation);
                released += 1;
            }
        }
        let charged: Vec<u32> = self.charged_base.range(start..end).copied().collect();
        for key in charged {
            if self.charged_base.remove(&key) {
                released += 1;
            }
        }
        let Some(base) = &self.base else {
            return released;
        };
        let (first, last) = self.base_key_range(start, count);
        let base_pages = base.lock().page_count_range(first, last);
        if base_pages > 0 && Arc::strong_count(base) == 1 {
            let mut removed = Vec::with_capacity(base_pages);
            {
                let mut object = base.lock();
                let keys: Vec<u32> = object
                    .pages
                    .range(first..last)
                    .map(|(&key, _)| key)
                    .collect();
                for key in keys {
                    if let Some(frame) = object.pages.remove(&key) {
                        removed.push(frame);
                    }
                }
            }
            for (page, generation) in removed {
                let _ = frame_allocator::free_page_tagged(page, generation);
            }
        }
        released
    }

    /// Splits off the pages at or above `at` into a new map keyed from zero.
    pub(super) fn take_pages_from(&mut self, at: u32) -> BTreeMap<u32, (usize, u32)> {
        let keys: Vec<u32> = self.pages.range(at..).map(|(&key, _)| key).collect();
        let mut tail = BTreeMap::new();
        for key in keys {
            if let Some(value) = self.pages.remove(&key) {
                tail.insert(key - at, value);
            }
        }
        tail
    }

    /// Splits off charged object offsets at or above `at`, keyed from zero.
    pub(super) fn take_charged_from(&mut self, at: u32) -> BTreeSet<u32> {
        let keys: Vec<u32> = self.charged_base.range(at..).copied().collect();
        let mut tail = BTreeSet::new();
        for key in keys {
            if self.charged_base.remove(&key) {
                tail.insert(key - at);
            }
        }
        tail
    }

    /// Removes and returns the private COW frames with offsets in
    /// `[start, start + count)`.
    pub(super) fn remove_cow_range(&mut self, start: u32, count: u32) -> Vec<(usize, u32)> {
        let end = start.saturating_add(count);
        let keys: Vec<u32> = self
            .cow_pages
            .range(start..end)
            .map(|(&key, _)| key)
            .collect();
        let mut removed = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(frame) = self.cow_pages.remove(&key) {
                removed.push(frame);
            }
        }
        removed
    }

    /// Splits off the private COW frames at or above `at`, keyed from zero.
    pub(super) fn take_cow_from(&mut self, at: u32) -> BTreeMap<u32, (usize, u32)> {
        let keys: Vec<u32> = self.cow_pages.range(at..).map(|(&key, _)| key).collect();
        let mut tail = BTreeMap::new();
        for key in keys {
            if let Some(value) = self.cow_pages.remove(&key) {
                tail.insert(key - at, value);
            }
        }
        tail
    }

    /// Physical frame backing `offset`, including a private COW override.
    pub(super) fn page_physical(&self, offset: u32) -> Option<usize> {
        if self.lazy {
            if let Some(&(page, _)) = self.pages.get(&offset) {
                return Some(page);
            }
            let base = self.base.as_ref()?;
            let key = self.base_bias.saturating_add(offset);
            return base.lock().pages.get(&key).map(|&(page, _)| page);
        }
        if !self.frames.is_empty() {
            return self.frames.get(offset as usize).map(|&(page, _)| page);
        }
        if let Some(&(page, _)) = self.cow_pages.get(&offset) {
            return Some(page);
        }
        let index = offset as usize;
        if index >= self.page_count {
            return None;
        }
        Some(self.physical_start + index * PAGE_SIZE)
    }
}

/// Syscall ABI a task is running on.
///
/// `Native` is the Silver ABI (`x8` = `SYS_*`). `Linux` is the AArch64 Linux
/// ABI: `x8` carries a Linux syscall number and the kernel translates it. The
/// personality is fixed when the task is spawned from its ELF image; it is not
/// switchable by the task itself.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Personality {
    Native,
    #[cfg(feature = "linux-abi")]
    Linux,
}

/// Upper bound on a task's anonymous mappings. The virtual window allows far
/// more entries than the 128 MiB DRAM can back; this cap bounds the metadata
/// Vec itself, not just the frames. Android personality's Flutter/Mesa process fragments
/// its window past 4096 entries during startup (fontconfig + GL caches), so
/// leave headroom while keeping the metadata bounded to a few MiB.
pub(super) const MAX_MMAP_REGIONS: usize = 16384;

/// Per-task cap on mapping bytes. The mmap window is ~1 GiB but DRAM is
/// shared by every task, so one EL0 task must not be able to claim the whole
/// machine and starve the scheduler, IPC and the kernel heap. The GTK3
/// library set is ~80 MiB of segments; 160 MiB leaves room for its heap while
/// the global frame reserve stays the last line of defence.
// A large value because lazily reserved ranges (glibc's 128 MiB heap probe)
// count toward it while committing no frames. The real bound on memory is the
// per-task frame ledger, charged one page at a time. Mesa/LLVM reserves
// ~193 MiB of sparse JIT/Gallium arenas per GPU context (compositor +
// transfer worker), which needs more than the historical 1 GiB now that the
// user VA window reaches 0xF0000000.
pub(super) const MAX_MMAP_BYTES_PER_TASK: usize = 64 * 1024 * 1024 * 1024;

/// How a task left the system: a normal exit code or a terminating signal.
///
/// The native wait ABI exposes only `code`; the Linux ABI converts a signal
/// into the low seven bits of a wait status so `WIFSIGNALED`/`WTERMSIG` work.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ExitStatus {
    pub code: u64,
    pub signal: Option<u8>,
}

impl ExitStatus {
    pub fn exited(code: u64) -> Self {
        Self { code, signal: None }
    }
}

pub struct Task {
    pub id: u64,
    /// Linux `prctl(PR_SET_NAME)` name, kept for fault-dump forensics.
    pub name: [u8; 16],
    pub name_len: u8,
    pub state: TaskState,
    pub(super) resume_state: Option<TaskState>,
    pub program: u64,
    pub argument: u64,
    /// Syscall ABI this task entered userspace on.
    pub(super) personality: Personality,
    /// Capsicum-style capability mode. Once set, path-based syscalls are
    /// refused; only already-open descriptors and their rights remain.
    pub(super) cap_mode: bool,
    pub cap_table: capability::CapTable,
    /// Path prefix this task may write under, taken from the bundle manifest.
    /// Only meaningful when the task has no global `CAP_FS_WRITE`.
    pub(super) fs_write_prefix: Option<String>,
    /// Read-only subtree a Linux task may resolve. `None` means unrestricted
    /// (native tasks); Linux tasks default to `/sfs`.
    pub(super) read_prefix: Option<String>,
    /// Optional `(block limit, inode limit)` for the write prefix. `None`
    /// means no per-bundle quota; trusted tasks are never limited.
    pub(super) fs_quota: Option<(u32, u32)>,
    pub bound_irq: Option<u32>,
    /// Kernel address of the saved EL0 register bank while a Linux syscall is
    /// in progress (0 when not inside one). Diagnostics only.
    pub user_frame: u64,
    /// Most recent EL0 PC observed on an IRQ from user mode (diagnostic).
    pub(super) last_user_pc: u64,
    pub(super) irq_from_el0: bool,
    pub(super) syscall_count: u64,
    pub(super) lse_traps: u64,
    pub(super) last_sc_nr: u64,
    pub(super) last_sc_x0: u64,
    pub(super) last_sc_x1: u64,
    pub(super) irq_pending: bool,
    pub(super) arguments: Vec<u8>,
    /// Parent PID recorded at spawn. Reparented to the live reaper when the
    /// parent dies, so an orphan is never left pointing at a dead PID.
    pub(super) ppid: Option<u64>,
    /// Exit status written by exit/kill and consumed exactly once by wait.
    pub(super) exit_status: Option<ExitStatus>,
    /// Set when the executable resources (stacks, image, address space, DMA,
    /// heap, cwd, argv/envp) have been released. A `Zombie` only keeps this
    /// metadata; `wait` removes the record.
    pub(super) resources_released: bool,
    /// Versioned argv/envp delivered on the initial user stack.
    pub(super) argv: Vec<Vec<u8>>,
    pub(super) envp: Vec<Vec<u8>>,
    pub(super) cwd: String,
    pub(super) owns_console: bool,
    /// True only for per-CPU idle tasks. Kept explicit because AP idle tasks
    /// are spawned after the boot tasks to preserve SCOUT_ID and the other
    /// spawn-order identities.
    pub(super) is_idle: bool,
    /// Dispatch class (0 high, 1 normal, 2 low). Kernel-only: userspace tasks
    /// are always Normal, and aging lives in the ready queue, not here.
    pub(super) priority: u8,
    pub context: TaskContext,
    /// Saved vector register file (q0-q31, FPCR, FPSR). The exception
    /// trampolines keep the live copy in `PerCpu::fp` while this task runs;
    /// `schedule` swaps it here on a context switch.
    pub fp: smp::FpState,
    pub stack: MemoryRegion,
    pub user_stack: MemoryRegion,
    pub ttbr0: usize,
    pub(super) user_image: Option<LoadedImage>,
    /// A foreign (Linux ABI) image, mapped at its own virtual addresses.
    pub(super) linux_image: Option<LinuxImage>,
    /// `(physical page, allocation generation)` for every `brk` page. The
    /// tag makes a stale teardown free fail instead of releasing a frame that
    /// was already recycled.
    pub(super) heap_pages: Vec<(usize, u32)>,
    pub(super) user_stack_generation: u32,
    /// Stack pages broken out of the shared run by copy-on-write, keyed by page
    /// offset. The base run remains owned as a whole, so these are additional
    /// private frames (see `release_stack`).
    pub(super) user_stack_cow: BTreeMap<u32, (usize, u32)>,
    pub(super) private_page: usize,
    pub(super) private_page_generation: u32,
    /// Root token for `ttbr0`: the only proof that teardown still owns this
    /// address space. A stale token is refused by the page-table registry.
    pub(super) space_token: TableToken,
    /// False for a `CLONE_VM` thread: the address space belongs to the leader
    /// and must survive this task's exit.
    pub(super) owns_space: bool,
    /// Thread-group id. `getpid` returns it; `gettid` returns `id`.
    pub(super) tgid: u64,
    /// Per-task Linux credentials set through setresuid/setresgid. They are
    /// not an authorization model: EL0/AOSP decides which ids to drop to and
    /// the kernel only stores and reports them (binder sender_euid, getuid,
    /// stat ownership checks).
    pub(super) uid: u32,
    pub(super) gid: u32,
    /// Linux PID 1 view: an init process must report `getpid() == 1`, or
    /// BusyBox init refuses to run. Set only for a task spawned from a
    /// program named `init`; its children report `1` as their parent.
    pub(super) pid_one: bool,
    pub(super) is_thread: bool,
    /// `CLONE_CHILD_CLEARTID`: clear this word and futex-wake it on exit.
    pub(super) clear_child_tid: Option<u64>,
    /// `set_robust_list`: user pointer to `struct robust_list_head` (24 bytes
    /// on AArch64), owned by this thread. Cleared when the thread dies, forks
    /// or execs; the exit/reap paths walk it to mark owned mutexes
    /// `FUTEX_OWNER_DIED` and wake one waiter.
    pub(super) robust_list: Option<u64>,
    pub(super) dma_pages: Vec<(usize, usize, u32)>,
    pub(super) mmap_regions: Vec<MmapRegion>,
    /// Sum of `mmap_regions` spans, bounded by [`MAX_MMAP_BYTES_PER_TASK`].
    /// Kept separately so the quota check is O(1), not a walk per request.
    pub(super) mmap_bytes: usize,
    /// Per-process bump arena for synthetic binder reply parcels. One large
    /// lazy mapping per 16 MiB replaces one anonymous mapping per binder
    /// reply (which leaked thousands of VMAs into /proc/maps and slowed
    /// every mmap placement scan).
    pub(super) binder_arena_base: usize,
    pub(super) binder_arena_used: usize,
    /// Cached RX page with `mov x8, #139; svc #0`, used as the return address
    /// when a signal disposition has no SA_RESTORER. It lives in
    /// `mmap_regions`, so ordinary teardown frees it.
    pub(super) signal_trampoline: Option<usize>,
    /// Frames this task has charged to its ledger: every frame it can pin,
    /// including the fixed address-space tables, stacks, image, heap, mmap and
    /// DMA. Bounded by `mem_policy::task_frame_limit`; the global user-frame
    /// reserve is the second, machine-wide bound.
    pub(super) mem_frames: usize,
    pub(super) program_break: usize,
    pub(super) waiting_on: Option<WaitLink>,
    pub(super) owned_mutexes: Vec<*mut mutex::MutexState>,
    /// CPU currently executing this task; `Some` exactly while the task is
    /// in `Running` state. Guarded by the kernel lock.
    pub(super) running_on: Option<usize>,
}

/// Writes one dirty page back to its file. Used when a batch run has a hole
/// (a page disappeared between the dirty snapshot and the copy), so the
/// caller must not write a zero-filled slot over a live page.
fn flush_dirty_page(
    base: &Arc<crate::smp::SpinLock<VmObject>>,
    path: &str,
    key: u32,
    clear: bool,
) -> bool {
    let mut object = base.lock();
    let Some(&(page, _generation)) = object.pages.get(&key) else {
        object.dirty.remove(&key);
        return true;
    };
    let object_id = object.id;
    let version = object.versions.get(&key).copied().unwrap_or(0);
    let mut buffer = alloc::vec![0_u8; PAGE_SIZE];
    unsafe {
        core::ptr::copy_nonoverlapping(
            phys_to_virt(page) as *const u8,
            buffer.as_mut_ptr(),
            PAGE_SIZE,
        );
    }
    drop(object);
    let offset = key as usize * PAGE_SIZE;
    if crate::vfs::write_path_at_checked(path, offset, &buffer, object_id, key, &[version])
        != Ok(PAGE_SIZE)
    {
        let mut object = base.lock();
        if object.pages.contains_key(&key) {
            object.dirty.insert(key);
        }
        return false;
    }
    if clear {
        base.lock().dirty.remove(&key);
    }
    true
}

impl Task {
    pub(super) fn new(
        id: u64,
        entry: Option<extern "C" fn() -> !>,
        user: Option<(u64, u64)>,
        image: Option<LoadedImage>,
        linux_image: Option<LinuxImage>,
        arguments: Vec<u8>,
        argv: Vec<Vec<u8>>,
        envp: Vec<Vec<u8>>,
        ppid: Option<u64>,
        fs_write_prefix: Option<String>,
        fs_quota: Option<(u32, u32)>,
        personality: Personality,
    ) -> Option<Self> {
        // Build the argv/envp stack image before allocating anything: a
        // malformed or oversized argument list must fail without leaking.
        let mut argv_block = if argv.is_empty() && envp.is_empty() {
            None
        } else {
            if user.is_none() {
                return None;
            }
            // Linux wants the same argc/argv/envp prefix plus auxv. The values
            // are derivable from the loaded image, so a foreign ELF starts with
            // a stack its libc understands.
            #[cfg(feature = "linux-abi")]
            let linux_auxv: Vec<(u64, u64)> = match personality {
                #[cfg(feature = "linux-abi")]
                Personality::Linux => linux_image
                    .as_ref()
                    .map(|image| linux_auxv(AuxvImage::linux(image)))
                    .or_else(|| {
                        image
                            .as_ref()
                            .map(|image| linux_auxv(AuxvImage::native(image)))
                    })
                    .unwrap_or_default(),
                Personality::Native => Vec::new(),
            };
            Some(match personality {
                Personality::Native => silver_microkernel::build_argv_envp(
                    &argv,
                    &envp,
                    mmu::USER_STACK_VA + mmu::USER_STACK_SIZE,
                    mmu::USER_STACK_SIZE - 1024,
                )?,
                #[cfg(feature = "linux-abi")]
                Personality::Linux => silver_microkernel::build_linux_stack(
                    &argv,
                    &envp,
                    &linux_auxv,
                    mmu::USER_STACK_VA + mmu::USER_STACK_SIZE,
                    mmu::USER_STACK_SIZE - 1024,
                )?,
            })
        };
        // `build_linux_stack` reserves the first 16 bytes for AT_RANDOM. The
        // host-test builder is deterministic; the real kernel replaces those
        // bytes with CSPRNG output here. Native stacks have no such prefix.
        #[cfg(feature = "linux-abi")]
        if personality == Personality::Linux {
            if let Some(block) = argv_block.as_mut() {
                if block.block.len() >= 16 {
                    crate::entropy::fill(&mut block.block[..16]);
                }
            }
        }
        if argv_block.is_none() && !(argv.is_empty() && envp.is_empty()) {
            crate::console::write_str("TASK: argv/envp stack failed\r\n");
            return None;
        }
        // Charge the fixed footprint before allocating anything: the image
        // pages already exist (RAII releases them if this returns None), and
        // every other frame is allocated below. Page tables beyond the fixed
        // space are not charged separately (at most one L3 per 2 MiB).
        #[cfg(feature = "linux-abi")]
        let image_frames = image.as_ref().map_or(0, |image| image.page_count)
            + linux_image.as_ref().map_or(0, |image| image.page_count());
        #[cfg(not(feature = "linux-abi"))]
        let image_frames = image.as_ref().map_or(0, |image| image.page_count);
        let ledger_frames = TASK_STACK_PAGES
            + mmu::SPACE_TABLE_FRAMES
            + 1 // private page
            + if user.is_some() {
                TASK_USER_STACK_PAGES + image_frames
            } else {
                0
            };
        if !mem_policy::task_charge_ok(0, ledger_frames, task_frame_limit()) {
            crate::console::write_str("TASK: frame ledger refused\r\n");
            return None;
        }

        let Some(stack_start) = kernel_stack::alloc() else {
            crate::console::write_str("TASK: kernel stack alloc failed\r\n");
            return None;
        };

        let (user_stack, user_stack_generation) = if user.is_some() {
            let Some((user_start, generation)) =
                frame_allocator::alloc_user_contiguous_pages_tagged(TASK_USER_STACK_PAGES)
            else {
                kernel_stack::free(stack_start);
                return None;
            };
            (
                MemoryRegion::new(user_start, user_start + TASK_USER_STACK_SIZE),
                generation,
            )
        } else {
            (MemoryRegion::new(0, 0), 0)
        };

        let Some((private_page, private_page_generation)) =
            frame_allocator::alloc_user_page_tagged()
        else {
            if !user_stack.is_empty() {
                frame_allocator::free_contiguous_pages_tagged(
                    user_stack.start,
                    TASK_USER_STACK_PAGES,
                    user_stack_generation,
                );
            }
            kernel_stack::free(stack_start);
            return None;
        };

        let user_image = image;

        let Some((ttbr0, space_token)) =
            mmu::create_task_space(private_page, user_stack.start, user_image.as_ref(), false)
        else {
            if let Some(image) = &user_image {
                image.release();
            }
            #[cfg(feature = "linux-abi")]
            if let Some(image) = &linux_image {
                image.release();
            }
            frame_allocator::free_page_tagged(private_page, private_page_generation);
            if !user_stack.is_empty() {
                frame_allocator::free_contiguous_pages_tagged(
                    user_stack.start,
                    TASK_USER_STACK_PAGES,
                    user_stack_generation,
                );
            }
            kernel_stack::free(stack_start);
            return None;
        };

        // A Linux image is mapped at its own p_vaddr after the base space
        // exists; the loader cannot do it earlier because the space root is
        // created here. `destroy_task_space` also frees the private page.
        #[cfg(feature = "linux-abi")]
        if let Some(image) = &linux_image {
            if !mmu::install_linux_image(ttbr0, image) {
                crate::console::write_str("TASK: install_linux_image failed\r\n");
                mmu::destroy_task_space(
                    space_token,
                    private_page,
                    private_page_generation,
                    mmu::asid_of(ttbr0),
                );
                if let Some(image) = &user_image {
                    image.release();
                }
                image.release();
                if !user_stack.is_empty() {
                    frame_allocator::free_contiguous_pages_tagged(
                        user_stack.start,
                        TASK_USER_STACK_PAGES,
                        user_stack_generation,
                    );
                }
                kernel_stack::free(stack_start);
                return None;
            }
        }

        // Publish the argv/envp block on the freshly mapped user stack before
        // the task can run. The stack VA range is backed by `user_stack`, so
        // the physical page behind a stack VA is `user_stack.start + offset`.
        let user_stack_pointer = if let Some(layout) = &argv_block {
            let offset = mmu::USER_STACK_SIZE - layout.block.len();
            let destination = phys_to_virt(user_stack.start + offset) as *mut u8;
            unsafe {
                core::ptr::copy_nonoverlapping(
                    layout.block.as_ptr(),
                    destination,
                    layout.block.len(),
                );
            }
            layout.sp as u64
        } else if user.is_some() {
            (mmu::USER_STACK_VA + mmu::USER_STACK_SIZE) as u64
        } else {
            0
        };

        let stack = MemoryRegion::new(stack_start, stack_start + TASK_STACK_SIZE);
        let mut context = TaskContext::zero();
        #[cfg(feature = "linux-abi")]
        let linux_entry_va = linux_image.as_ref().map(|image| image.entry as u64);
        #[cfg(not(feature = "linux-abi"))]
        let linux_entry_va: Option<u64> = None;
        context.registers[0] = if let Some(image) = &user_image {
            image.entry as u64
        } else if let Some(linux_entry) = linux_entry_va {
            linux_entry
        } else {
            entry.expect("kernel task entry is required") as usize as u64
        };
        context.registers[1] = user.map_or(0, |(_, argument)| argument);
        context.elr = if user.is_some() {
            silver_user_bootstrap as *const () as usize as u64
        } else {
            entry.expect("kernel task entry is required") as usize as u64
        };
        context.stack_pointer = phys_to_virt(stack.end) as u64;
        context.user_stack_pointer = user_stack_pointer;

        let mut cap_table = capability::CapTable::new();
        if let Some((program, _)) = user {
            if let Some(rights) = initial_self_rights(program) {
                cap_table.insert(id, rights);
            }
            // Device MMIO is not ambient: each built-in driver gets exactly
            // the range the DT/platform assigned to it, as a self capability
            // with a region. `map_phys` requires this for non-DMA addresses.
            if let Some(range) = crate::driver_resources::mmio_range(program) {
                cap_table.insert_region(id, capability::CAP_MMIO, Some((range.base, range.size)));
            }
            // The IRQ grant is node-scoped too: `(intid, 1)`. The QEMU UART
            // gets 33; a DT-bound UART gets whatever its `interrupts` says.
            if let Some(intid) = crate::driver_resources::irq(program) {
                cap_table.insert_region(id, capability::CAP_IRQ, Some((u64::from(intid), 1)));
            }
        }

        #[cfg(feature = "linux-abi")]
        let pid_one = personality == Personality::Linux
            && argv
                .first()
                .map(|argument| {
                    let name = argument
                        .rsplit(|byte| *byte == b'/')
                        .next()
                        .unwrap_or(argument);
                    name == b"init"
                })
                .unwrap_or(false);
        #[cfg(not(feature = "linux-abi"))]
        let pid_one = false;
        #[cfg(feature = "linux-abi")]
        let read_prefix = match personality {
            Personality::Linux => Some(String::from("/sfs")),
            Personality::Native => None,
        };
        #[cfg(not(feature = "linux-abi"))]
        let read_prefix: Option<String> = {
            let _ = personality;
            None
        };
        Some(Self {
            fs_write_prefix,
            fs_quota,
            read_prefix,
            owns_space: true,
            tgid: id,
            uid: 1000,
            gid: 1000,
            pid_one,
            is_thread: false,
            clear_child_tid: None,
            robust_list: None,
            id,
            name: [0; 16],
            name_len: 0,
            state: TaskState::Ready,
            resume_state: None,
            is_idle: false,
            priority: sched_policy::PRIORITY_NORMAL,
            program: user.map_or(u64::MAX, |(program, _)| program),
            argument: user.map_or(0, |(_, argument)| argument),
            personality,
            cap_mode: false,
            cap_table,
            bound_irq: None,
            user_frame: 0,
            last_user_pc: 0,
            irq_from_el0: false,
            syscall_count: 0,
            lse_traps: 0,
            last_sc_nr: 0,
            last_sc_x0: 0,
            last_sc_x1: 0,
            irq_pending: false,
            arguments,
            ppid,
            exit_status: None,
            resources_released: false,
            argv,
            envp,
            cwd: match personality {
                #[cfg(feature = "linux-abi")]
                Personality::Linux => String::from("/sfs"),
                Personality::Native => String::from("/"),
            },
            owns_console: cfg!(feature = "demo-tasks"),
            context,
            fp: smp::FpState::zero(),
            stack,
            user_stack,
            user_stack_generation,
            user_stack_cow: BTreeMap::new(),
            private_page,
            private_page_generation,
            space_token,
            ttbr0,
            user_image,
            linux_image,
            heap_pages: Vec::new(),
            dma_pages: Vec::new(),
            mmap_regions: Vec::new(),
            mmap_bytes: 0,
            binder_arena_base: 0,
            binder_arena_used: 0,
            signal_trampoline: None,
            mem_frames: ledger_frames,
            program_break: mmu::USER_HEAP_VA,
            waiting_on: None,
            owned_mutexes: Vec::new(),
            running_on: None,
        })
    }

    /// Charges `count` frames to this task's ledger. All-or-nothing: the
    /// counter is untouched on refusal.
    pub(super) fn charge_frames(&mut self, count: usize) -> bool {
        if !mem_policy::task_charge_ok(self.mem_frames, count, task_frame_limit()) {
            return false;
        }
        // `task_charge_ok` already proved `mem_frames + count` cannot overflow.
        self.mem_frames += count;
        true
    }

    pub(super) fn release_frames(&mut self, count: usize) {
        self.mem_frames = self.mem_frames.saturating_sub(count);
    }

    pub(super) fn change_program_break(&mut self, requested: usize) -> Option<usize> {
        if requested == 0 {
            return Some(self.program_break);
        }
        if (self.user_image.is_none() && self.linux_image.is_none())
            || requested < mmu::USER_HEAP_VA
            || requested > mmu::USER_HEAP_VA + mmu::USER_HEAP_MAX_SIZE
        {
            return None;
        }

        let target_pages = (requested - mmu::USER_HEAP_VA).div_ceil(PAGE_SIZE);
        let original_pages = self.heap_pages.len();
        if target_pages > original_pages {
            // Allocate the whole growth first and publish it as one batch:
            // hundreds of pages used to pay a full table clean plus
            // `dsb`/`tlbi` each. On any failure every freshly allocated frame
            // is returned and the address space is untouched.
            let growth = target_pages - original_pages;
            if !self.charge_frames(growth) {
                return None;
            }
            let mut frames: Vec<usize> = Vec::with_capacity(growth);
            let mut generations: Vec<u32> = Vec::with_capacity(growth);
            for _ in 0..growth {
                let Some((frame, generation)) = frame_allocator::alloc_user_page_tagged() else {
                    for (&frame, &generation) in frames.iter().zip(generations.iter()) {
                        frame_allocator::free_page_tagged(frame, generation);
                    }
                    self.release_frames(growth);
                    return None;
                };
                frames.push(frame);
                generations.push(generation);
            }
            if !mmu::map_user_heap_pages(self.ttbr0, original_pages, &frames) {
                for (&frame, &generation) in frames.iter().zip(generations.iter()) {
                    frame_allocator::free_page_tagged(frame, generation);
                }
                self.release_frames(growth);
                return None;
            }
            self.heap_pages
                .extend(frames.into_iter().zip(generations.into_iter()));
        }

        self.truncate_heap(target_pages);
        self.program_break = requested;
        Some(requested)
    }

    pub(super) fn truncate_heap(&mut self, target_pages: usize) {
        let before = self.heap_pages.len();
        while self.heap_pages.len() > target_pages {
            let index = self.heap_pages.len() - 1;
            let mapped = mmu::unmap_user_heap_page(self.ttbr0, index)
                .expect("tracked user heap mapping is missing");
            let tracked = self.heap_pages.pop().unwrap();
            debug_assert_eq!(mapped, tracked.0);
            frame_allocator::free_page_tagged(mapped, tracked.1);
        }
        self.release_frames(before.saturating_sub(self.heap_pages.len()));
    }

    /// True when no existing `mmap` region overlaps `[address, address+length)`.
    /// `MAP_FIXED_NOREPLACE` uses this before `mmap_prepare` would replace the
    /// range like `MAP_FIXED`.
    pub(super) fn range_is_free(&self, address: usize, length: usize) -> bool {
        let Some(end) = address.checked_add(length) else {
            return false;
        };
        // The kernel-provided stack is not an mmap region. Without this check a
        // hint near the stack top (ART maps boot jars just below it) is
        // considered free and the file mapping replaces the live stack pages;
        // bionic then reads jar bytes as frame slots and faults in libdexfile.
        if address < mmu::USER_STACK_VA + mmu::USER_STACK_SIZE && end > mmu::USER_STACK_GUARD_VA {
            return false;
        }
        self.mmap_regions.iter().all(|region| {
            let region_end = region
                .virtual_address
                .saturating_add(region.page_count.saturating_mul(PAGE_SIZE));
            region_end <= address || region.virtual_address >= end
        })
    }

    /// Validates a mapping request and reserves its virtual span, frame
    /// budget and bookkeeping slot. Shared by the contiguous (anonymous /
    /// memfd) path and the per-page file path.
    pub(super) fn mmap_prepare(
        &mut self,
        length: usize,
        prot: u64,
        fixed: Option<usize>,
        lazy: bool,
    ) -> Option<(usize, usize, usize)> {
        // W^X: a single mapping must never be writable and executable at the
        // same time. Validate before placement, frame allocation, PTE
        // publication or `mmap_regions` bookkeeping, so a rejected request
        // leaves no state behind.
        if mmu::wx_enforced() && prot & mmu::PROT_WRITE != 0 && prot & mmu::PROT_EXEC != 0 {
            return None;
        }

        let (virtual_address, page_count) = match fixed {
            Some(address) => {
                let page_count = length.div_ceil(PAGE_SIZE);
                if page_count == 0 || page_count > mmu::USER_MMAP_MAX_PAGES {
                    return None;
                }
                if address % PAGE_SIZE != 0 || address < mmu::USER_MAP_VA_MIN {
                    return None;
                }
                let span = page_count.checked_mul(PAGE_SIZE)?;
                let end = address.checked_add(span)?;
                if end > mmu::USER_MMAP_MAX_VA {
                    return None;
                }
                // `MAP_FIXED` over the running stack cannot be supported: the
                // task would resume on file bytes. Reject even though Linux
                // technically allows replacing the mapping.
                if address < mmu::USER_STACK_VA + mmu::USER_STACK_SIZE
                    && end > mmu::USER_STACK_GUARD_VA
                {
                    crate::console::write_str("MMAP FIXED-STACK reject va=0x");
                    crate::console::write_hex_u64(address as u64);
                    crate::console::write_str(" len=0x");
                    crate::console::write_hex_u64(span as u64);
                    crate::console::write_str("\r\n");
                    return None;
                }
                // Linux `MAP_FIXED` replaces whatever was mapped in the range.
                // The dynamic loader relies on this after reserving a whole
                // library span with `PROT_NONE` and mapping each segment over
                // it. A range that is already free is equally valid; failure
                // here must not reject the mapping.
                let _ = self.munmap_range(address, span);
                (address, page_count)
            }
            None => silver_microkernel::mmap_place(
                length,
                mmu::USER_MMAP_VA,
                mmu::USER_MMAP_MAX_VA,
                PAGE_SIZE,
                self.mmap_regions
                    .iter()
                    .map(|region| (region.virtual_address, region.page_count)),
            )?,
        };

        if virtual_address >= 0xEF00_0000 && virtual_address < 0xF100_0000 {
            crate::console::write_str("MMAP NEARSTACK va=0x");
            crate::console::write_hex_u64(virtual_address as u64);
            crate::console::write_str(" fixed=");
            crate::console::write_dec_u64(fixed.is_some() as u64);
            crate::console::write_str(" len=0x");
            crate::console::write_hex_u64(length as u64);
            crate::console::write_str("\r\n");
        }
        if self.mmap_regions.len() >= MAX_MMAP_REGIONS {
            return None;
        }
        let span = page_count.checked_mul(PAGE_SIZE)?;

        // Per-task memory quota: reject before any frame or PTE is touched, so
        // a refused request leaves no state behind.
        if !silver_microkernel::mmap_quota_ok(self.mmap_bytes, span, MAX_MMAP_BYTES_PER_TASK) {
            return None;
        }

        // Charge the data pages before the frame allocation. Page tables added
        // beyond the fixed space cost at most one L3 per 2 MiB (0.2%), which
        // the flat `SPACE_TABLE_FRAMES` charge covers for budgeting purposes.
        // A lazy mapping commits nothing here: each page is charged when it
        // faults in, so an untouched 128 MiB reservation costs only its VA.
        if !lazy && !self.charge_frames(page_count) {
            return None;
        }
        Some((virtual_address, page_count, span))
    }

    /// Allocates and maps `length` bytes into the task's TTBR0. Anonymous
    /// mappings pass `fixed = None`; file-backed mappings may request an exact
    /// address (Linux `MAP_FIXED`) and pass the file bytes to copy into the
    /// freshly allocated frames.
    pub(super) fn mmap_region(
        &mut self,
        length: usize,
        prot: u64,
        fixed: Option<usize>,
        contents: Option<&[u8]>,
        shared: Option<(usize, SharedMapping)>,
        lazy: bool,
        shared_object: bool,
    ) -> Option<usize> {
        let (virtual_address, page_count, span) = self.mmap_prepare(length, prot, fixed, lazy)?;
        if lazy {
            let region = MmapRegion {
                virtual_address,
                page_count,
                physical_start: 0,
                generation: 0,
                prot,
                shared: SharedMapping::default(),
                frames: Vec::new(),
                lazy: true,
                pages: BTreeMap::new(),
                base: Some(Arc::new(crate::smp::SpinLock::new(VmObject::new()))),
                base_bias: 0,
                charged_base: BTreeSet::new(),
                cow_pages: BTreeMap::new(),
                cow_shared: false,
                file: None,
                file_shared: shared_object,
                file_may_write: shared_object,
            };
            let position = self
                .mmap_regions
                .iter()
                .position(|existing| existing.virtual_address > virtual_address)
                .unwrap_or(self.mmap_regions.len());
            self.mmap_regions.insert(position, region);
            self.mmap_bytes += span;
            return Some(virtual_address);
        }
        let (physical_start, generation, owner) = match shared {
            // Frames already owned by a memfd: map them where they are and
            // keep the lifetime handle. They must never be freed here.
            Some((physical_start, owner)) => (physical_start, 0u32, owner),
            None => {
                let (physical_start, generation) =
                    match frame_allocator::alloc_user_contiguous_pages_tagged(page_count) {
                        Some(pair) => pair,
                        None => {
                            self.release_frames(page_count);
                            return None;
                        }
                    };
                (physical_start, generation, SharedMapping::default())
            }
        };
        let mapped = if owner.is_some() {
            mmu::map_shared_writable_pages_at(
                self.ttbr0,
                virtual_address,
                physical_start,
                page_count,
                prot,
            )
        } else {
            mmu::map_user_pages_at(
                self.ttbr0,
                virtual_address,
                physical_start,
                page_count,
                prot,
            )
        };
        if !mapped {
            if !owner.is_some() {
                frame_allocator::free_contiguous_pages_tagged(
                    physical_start,
                    page_count,
                    generation,
                );
            }
            self.release_frames(page_count);
            return None;
        }
        // The mapping is zeroed by `map_user_pages_at`; copy only the file
        // bytes that exist. A shared window already holds the memfd's bytes.
        if let Some(bytes) = contents {
            if !owner.is_some() {
                let count = bytes.len().min(span);
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        bytes.as_ptr(),
                        phys_to_virt(physical_start) as *mut u8,
                        count,
                    );
                }
            }
        }

        #[cfg(feature = "gdb-stub")]
        {
            let watch_page = crate::debug::soft_page() as usize;
            let end = virtual_address + page_count * crate::memory::PAGE_SIZE;
            if crate::debug::soft_armed() && watch_page >= virtual_address && watch_page < end {
                let physical = physical_start + (watch_page - virtual_address);
                let _ = mmu::map_user_pages_at(
                    self.ttbr0,
                    watch_page,
                    physical,
                    1,
                    prot & !mmu::PROT_WRITE,
                );
            }
        }
        let region = MmapRegion {
            virtual_address,
            page_count,
            physical_start,
            generation,
            prot,
            shared: owner,
            frames: Vec::new(),
            lazy: false,
            pages: BTreeMap::new(),
            base: None,
            base_bias: 0,
            charged_base: BTreeSet::new(),
            cow_pages: BTreeMap::new(),
            cow_shared: false,
            file: None,
            file_shared: false,
            file_may_write: false,
        };
        let position = self
            .mmap_regions
            .iter()
            .position(|existing| existing.virtual_address > virtual_address)
            .unwrap_or(self.mmap_regions.len());
        self.mmap_regions.insert(position, region);
        self.mmap_bytes += span;
        Some(virtual_address)
    }

    /// Maps a file-backed `MAP_PRIVATE` range one frame per page. `fill` is
    /// called with the mapping-relative offset and a zeroed page buffer; it
    /// returns `false` to abort (an I/O error must not publish a half image).
    /// Reserves address space for a file mapping; each page is read from
    /// `path` when it faults. A library segment is typically 100+ MiB while
    /// only a fraction is executed, and an eager copy cost 15 MB/s through
    /// the block device.
    pub(super) fn mmap_file_lazy(
        &mut self,
        length: usize,
        prot: u64,
        fixed: Option<usize>,
        path: alloc::string::String,
        file_offset: usize,
        shared: bool,
        may_write: bool,
    ) -> Option<usize> {
        if file_offset % PAGE_SIZE != 0 {
            return None;
        }
        let file_page = file_offset / PAGE_SIZE;
        if file_page > u32::MAX as usize {
            return None;
        }
        let (virtual_address, page_count, span) = self.mmap_prepare(length, prot, fixed, true)?;
        // The object is keyed by absolute file page, not mapping-relative
        // page: two mappings of the same file at different offsets then share
        // the cached pages they overlap. `base_bias` shifts a region offset
        // into that file-page space and already survives `munmap` splits.
        let base = file_vm_object(&path);
        if shared {
            base.lock().shared = true;
        }
        let region = MmapRegion {
            virtual_address,
            page_count,
            physical_start: 0,
            generation: 0,
            prot,
            shared: SharedMapping::default(),
            frames: Vec::new(),
            lazy: true,
            pages: BTreeMap::new(),
            base: Some(base),
            base_bias: file_page as u32,
            charged_base: BTreeSet::new(),
            cow_pages: BTreeMap::new(),
            cow_shared: false,
            file: Some((path, file_offset)),
            file_shared: shared,
            file_may_write: may_write,
        };
        let position = self
            .mmap_regions
            .iter()
            .position(|existing| existing.virtual_address > virtual_address)
            .unwrap_or(self.mmap_regions.len());
        self.mmap_regions.insert(position, region);
        self.mmap_bytes += span;
        Some(virtual_address)
    }

    pub(super) fn mmap_file_paged<F>(
        &mut self,
        length: usize,
        prot: u64,
        fixed: Option<usize>,
        mut fill: F,
    ) -> Option<usize>
    where
        F: FnMut(usize, &mut [u8]) -> bool,
    {
        let (virtual_address, page_count, span) = self.mmap_prepare(length, prot, fixed, false)?;
        let mut frames: Vec<(usize, u32)> = Vec::new();
        if frames.try_reserve(page_count).is_err() {
            self.release_frames(page_count);
            return None;
        }
        // Read the file in runs instead of page by page: every `fill` call
        // turns into an SFS read, and a library segment like libLLVM (163 MiB)
        // is 40k pages. Page-sized reads made the mapping take fifteen
        // seconds because the block cache (256 KiB) never had a chance to
        // help; 64 KiB runs cut the number of file reads by sixteen.
        const BATCH_PAGES: usize = 16;
        let mut buffer = alloc::vec![0_u8; PAGE_SIZE * BATCH_PAGES];
        let mut index = 0usize;
        while index < page_count {
            let batch = (page_count - index).min(BATCH_PAGES);
            let bytes = batch * PAGE_SIZE;
            for byte in buffer[..bytes].iter_mut() {
                *byte = 0;
            }
            if !fill(index * PAGE_SIZE, &mut buffer[..bytes]) {
                self.abort_paged_mapping(virtual_address, index, &mut frames, page_count);
                return None;
            }
            for slot in 0..batch {
                let Some((physical, generation)) = frame_allocator::alloc_user_page_tagged() else {
                    self.abort_paged_mapping(
                        virtual_address,
                        index + slot,
                        &mut frames,
                        page_count,
                    );
                    return None;
                };
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        buffer[slot * PAGE_SIZE..].as_ptr(),
                        phys_to_virt(physical) as *mut u8,
                        PAGE_SIZE,
                    );
                }
                if !mmu::map_user_page_at(
                    self.ttbr0,
                    virtual_address + (index + slot) * PAGE_SIZE,
                    physical,
                    prot,
                ) {
                    let _ = frame_allocator::free_page_tagged(physical, generation);
                    self.abort_paged_mapping(
                        virtual_address,
                        index + slot,
                        &mut frames,
                        page_count,
                    );
                    return None;
                }
                frames.push((physical, generation));
            }
            index += batch;
        }
        let region = MmapRegion {
            virtual_address,
            page_count,
            physical_start: 0,
            generation: 0,
            prot,
            shared: SharedMapping::default(),
            frames,
            lazy: false,
            pages: BTreeMap::new(),
            base: None,
            base_bias: 0,
            charged_base: BTreeSet::new(),
            cow_pages: BTreeMap::new(),
            cow_shared: false,
            file: None,
            file_shared: false,
            file_may_write: false,
        };
        let position = self
            .mmap_regions
            .iter()
            .position(|existing| existing.virtual_address > virtual_address)
            .unwrap_or(self.mmap_regions.len());
        self.mmap_regions.insert(position, region);
        self.mmap_bytes += span;
        Some(virtual_address)
    }

    /// Rolls back the already-published prefix of a paged file mapping.
    pub(super) fn abort_paged_mapping(
        &mut self,
        virtual_address: usize,
        mapped: usize,
        frames: &mut Vec<(usize, u32)>,
        charged: usize,
    ) {
        if mapped > 0 && !mmu::unmap_user_pages_at(self.ttbr0, virtual_address, mapped) {
            MMAP_LEAKED_FRAMES.fetch_add(mapped, Ordering::Relaxed);
            console::write_str("MMAP LEAK: rollback could not unmap range 0x");
            console::write_hex_u64(virtual_address as u64);
            console::write_str("\r\n");
        }
        for (page, generation) in frames.drain(..) {
            let _ = frame_allocator::free_page_tagged(page, generation);
        }
        self.release_frames(charged);
    }

    pub(super) fn mmap_anonymous(&mut self, length: usize, prot: u64) -> Option<usize> {
        self.mmap_region(length, prot, None, None, None, false, false)
    }

    pub(super) fn mmap_file(
        &mut self,
        length: usize,
        prot: u64,
        fixed: Option<usize>,
        contents: &[u8],
    ) -> Option<usize> {
        self.mmap_region(length, prot, fixed, Some(contents), None, false, false)
    }

    /// Maps a memfd `MAP_SHARED` window over frames owned by the memfd.
    #[cfg(feature = "linux-abi")]
    pub(super) fn mmap_shared_file(
        &mut self,
        length: usize,
        prot: u64,
        fixed: Option<usize>,
        physical_start: usize,
        owner: crate::linux_fd::MappedFile,
    ) -> Option<usize> {
        self.mmap_region(
            length,
            prot,
            fixed,
            None,
            Some((physical_start, SharedMapping { owner: Some(owner) })),
            false,
            false,
        )
    }

    /// Returns an RX page containing `mov x8, #139; svc #0`, the user trampoline
    /// used when a `sigaction` has no `SA_RESTORER`. It is created once per
    /// task and cached in `signal_trampoline`; because it is an ordinary mmap
    /// region, fork copies it and teardown frees its frame.
    #[cfg(feature = "linux-abi")]
    pub(super) fn signal_trampoline(&mut self) -> Option<usize> {
        if let Some(address) = self.signal_trampoline {
            return Some(address);
        }
        // mov x8, #139 (rt_sigreturn); svc #0; brk #0.
        const CODE: [u8; 12] = [
            0x68, 0x11, 0x80, 0xd2, 0x01, 0x00, 0x00, 0xd4, 0x00, 0x00, 0x20, 0xd4,
        ];
        let address = self.mmap_region(
            PAGE_SIZE,
            mmu::PROT_EXEC,
            None,
            Some(&CODE),
            None,
            false,
            false,
        )?;
        self.signal_trampoline = Some(address);
        Some(address)
    }

    /// Backs one page of a lazy anonymous region. `esr` decides whether a
    /// write is permitted; untouched pages are zero-filled.
    #[cfg(feature = "linux-abi")]
    /// Makes the watched page writable again so an unrelated store in the
    /// same page can complete (the page-level software watch is one-shot).
    #[cfg(feature = "gdb-stub")]
    pub(super) fn allow_watch_page(&mut self, page: usize) -> bool {
        let ttbr0 = self.ttbr0;
        for region in &self.mmap_regions {
            let start = region.virtual_address;
            let end = start + region.page_count * crate::memory::PAGE_SIZE;
            if page < start || page >= end {
                continue;
            }
            let offset = ((page - start) / crate::memory::PAGE_SIZE) as u32;
            let Some(physical) = region.page_physical(offset) else {
                return false;
            };
            return mmu::map_user_page_at(ttbr0, page, physical, region.prot);
        }
        false
    }

    /// Log-mode variant: lets the store through and remembers the mapping so
    /// the next SVC re-protects the watched page (see `debug::reprotect_soft_page`).
    #[cfg(feature = "gdb-stub")]
    pub(super) fn allow_watch_page_logged(&mut self, page: usize) -> bool {
        let ttbr0 = self.ttbr0;
        for region in &self.mmap_regions {
            let start = region.virtual_address;
            let end = start + region.page_count * crate::memory::PAGE_SIZE;
            if page < start || page >= end {
                continue;
            }
            let offset = ((page - start) / crate::memory::PAGE_SIZE) as u32;
            let Some(physical) = region.page_physical(offset) else {
                return false;
            };
            crate::debug::request_reprotect(
                ttbr0 as u64,
                page as u64,
                physical as u64,
                region.prot as u64,
            );
            return mmu::map_user_page_at(ttbr0, page, physical, region.prot);
        }
        // Private Linux image run pages (already COWed to `Data`): the same
        // allow/re-protect dance works on the task's own frame. A still-COW
        // page must not be shared-written, so it falls through to the normal
        // copy path, which re-protects the page itself.
        let writable = mmu::PROT_READ | mmu::PROT_WRITE;
        #[cfg(feature = "linux-abi")]
        if let Some(image) = self.linux_image.as_ref() {
            for run in &image.runs {
                if page < run.virtual_address
                    || page >= run.virtual_address + run.page_count * PAGE_SIZE
                {
                    continue;
                }
                let index = (page - run.virtual_address) / PAGE_SIZE;
                if run.kinds[index] != crate::elf::PageKind::Data {
                    return false;
                }
                let physical = run.physical_start + (page - run.virtual_address);
                crate::debug::request_reprotect(
                    ttbr0 as u64,
                    page as u64,
                    physical as u64,
                    writable,
                );
                return mmu::map_user_page_at(ttbr0, page, physical, writable);
            }
        }
        false
    }

    pub(super) fn lazy_page_fault(&mut self, index: usize, page: usize, esr: u64) -> bool {
        const WNR: u64 = 1 << 6;
        macro_rules! lazy_fail {
            ($reason:expr) => {{
                {
                    static DIAG: core::sync::atomic::AtomicUsize =
                        core::sync::atomic::AtomicUsize::new(0);
                    if DIAG.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 16 {
                        let mut line = crate::console::Line::new();
                        line.str("LAZYFAIL task=").dec(crate::scheduler::current_task_id());
                        line.str(" page=0x").hex_u64(page as u64);
                        line.str(" reason=").str(core::str::from_utf8($reason).unwrap_or("?"));
                        line.str(" frames=").dec(self.mem_frames as u64);
                        line.str(" bytes=").dec(self.mmap_bytes as u64);
                        line.str(" regions=").dec(self.mmap_regions.len() as u64);
                        line.emit();
                    }
                }
                crate::scheduler::lazy_fail_record(
                    page,
                    $reason,
                    self.mem_frames,
                    self.mmap_bytes,
                    self.mmap_regions.len(),
                );
                if &$reason[..] == b"alloc" {
                    crate::scheduler::mmap_ring_dump(crate::scheduler::current_task_id());
                }
                return false;
            }};
        }
        let prot = self.mmap_regions[index].prot;
        let write = esr & WNR != 0;
        if page == 0x0200_0000 {
            crate::console::write_str("LPF task=");
            crate::console::write_dec_u64(crate::scheduler::current_task_id());
            crate::console::write_str(" ttbr0=0x");
            crate::console::write_hex_u64(self.ttbr0 as u64);
            crate::console::write_str(" pte=0x");
            crate::console::write_hex_u64(mmu::debug_user_pte(self.ttbr0, page));
            crate::console::write_str(" prot=0x");
            crate::console::write_hex_u64(prot);
            crate::console::write_str(" write=");
            crate::console::write_dec_u64(if write { 1 } else { 0 });
            crate::console::write_str("\r\n");
        }
        if prot == 0 || (write && prot & mmu::PROT_WRITE == 0) {
            lazy_fail!(b"no-prot");
        }
        let offset = ((page - self.mmap_regions[index].virtual_address) / PAGE_SIZE) as u32;
        if write
            && (self.mmap_regions[index].cow_shared
                || (self.mmap_regions[index].file.is_some()
                    && !self.mmap_regions[index].file_shared))
        {
            // A fork (or a shared file object) may have left object pages
            // that this region has already overridden. Once this region is
            // the last user, drop those dead frames before handling the new
            // fault instead of keeping them until mapping teardown.
            let pruned = self.mmap_regions[index].prune_shadowed_base();
            if pruned > 0 {
                self.release_frames(pruned);
            }
        }
        let base = self.mmap_regions[index].base.clone();
        let key = self.mmap_regions[index].base_bias.saturating_add(offset);
        let file_backed = self.mmap_regions[index].file.is_some();
        let file_shared = self.mmap_regions[index].file_shared;
        // A private file object may be shared by another mapping or process,
        // so its pages are cached read-only and a store breaks one page out.
        // A writable `MAP_SHARED` file instead updates the object page and
        // marks it dirty for write-back.
        let cow = self.mmap_regions[index].cow_shared || (file_backed && !file_shared);
        let object_page = base
            .as_ref()
            .and_then(|base| base.lock().pages.get(&key).copied());
        if let Some((old_physical, old_generation)) =
            self.mmap_regions[index].pages.get(&offset).copied()
        {
            // A private override is already mapped. Reads are satisfied; a
            // store after fork must replace it with a fresh private frame,
            // or the PTE would stay read-only and fault forever.
            if !write || !self.mmap_regions[index].cow_shared {
                // A moved region keeps its frame in `pages` while the PTE is
                // gone, and a protection change can leave a live PTE without
                // write access. Either way publish the frame again with the
                // region's current protection instead of assuming the old
                // descriptor is still correct.
                let mapped = if mmu::user_page_is_mapped(self.ttbr0, page) {
                    mmu::remap_user_pages_at(self.ttbr0, page, old_physical, 1, prot)
                } else {
                    mmu::map_user_page_at(self.ttbr0, page, old_physical, prot)
                };
                if !mapped {
                    lazy_fail!(b"map");
                }
                return true;
            }
            let was_mapped = mmu::user_page_is_mapped(self.ttbr0, page);
            let Some((physical, generation)) = frame_allocator::alloc_user_page_tagged() else {
                lazy_fail!(b"alloc");
            };
            unsafe {
                core::ptr::copy_nonoverlapping(
                    phys_to_virt(old_physical) as *const u8,
                    phys_to_virt(physical) as *mut u8,
                    PAGE_SIZE,
                );
            }
            let mapped = if was_mapped {
                mmu::remap_user_pages_at(self.ttbr0, page, physical, 1, prot)
            } else {
                mmu::map_user_page_at(self.ttbr0, page, physical, prot)
            };
            if !mapped {
                frame_allocator::free_page_tagged(physical, generation);
                lazy_fail!(b"map");
            }
            // Replacing an override is ledger-neutral: the old frame was
            // already charged to this region and no fork child references it
            // after the remap.
            let _ = frame_allocator::free_page_tagged(old_physical, old_generation);
            self.mmap_regions[index]
                .pages
                .insert(offset, (physical, generation));
            #[cfg(feature = "gdb-stub")]
            if crate::debug::soft_page_is(page as u64) {
                let _ = mmu::map_user_page_at(self.ttbr0, page, physical, prot & !mmu::PROT_WRITE);
            }
            return true;
        }
        if let Some((old_physical, _old_generation)) = object_page {
            if !write {
                // A file object can already hold this page while this
                // address space has never mapped it: another process faulted
                // it first. Map the cached frame here; a store still COWs.
                let map_prot = if cow || file_shared {
                    prot & !mmu::PROT_WRITE
                } else {
                    prot
                };
                // A protection change can leave a live PTE that no longer
                // grants the access that faulted (PROT_NONE, read-only after
                // mprotect). Publish the cached frame again with the region's
                // current protection instead of trusting the old descriptor.
                if mmu::user_page_is_mapped(self.ttbr0, page) {
                    if !mmu::remap_user_pages_at(self.ttbr0, page, old_physical, 1, map_prot) {
                        lazy_fail!(b"map");
                    }
                } else {
                    let charged = file_backed && self.charge_frames(1);
                    if file_backed && !charged {
                        lazy_fail!(b"charge");
                    }
                    if !mmu::map_user_page_at(self.ttbr0, page, old_physical, map_prot) {
                        if charged {
                            self.release_frames(1);
                        }
                        lazy_fail!(b"map");
                    }
                    if charged {
                        self.mmap_regions[index].charged_base.insert(offset);
                    }
                }
                return true;
            }
            if file_shared {
                // Writable `MAP_SHARED`: publish the object page instead of
                // copying it, and remember that it needs write-back. The PTE
                // is read-only after a read fault, so this branch upgrades
                // it on the first store.
                let was_mapped = mmu::user_page_is_mapped(self.ttbr0, page);
                let charged = if was_mapped {
                    false
                } else if self.charge_frames(1) {
                    true
                } else {
                    lazy_fail!(b"charge");
                };
                let mapped = if was_mapped {
                    mmu::remap_user_pages_at(self.ttbr0, page, old_physical, 1, prot)
                } else {
                    mmu::map_user_page_at(self.ttbr0, page, old_physical, prot)
                };
                if !mapped {
                    if charged {
                        self.release_frames(1);
                    }
                    lazy_fail!(b"map");
                }
                if charged {
                    self.mmap_regions[index].charged_base.insert(offset);
                }
                if let Some(base) = &base {
                    base.lock().dirty.insert(key);
                }
                return true;
            }
            if !cow {
                // Anonymous pre-fork mapping: this is the only user. The PTE
                // is normally already writable, but a mremap move drops it
                // while the page object keeps the frame, so restore it.
                if !mmu::user_page_is_mapped(self.ttbr0, page)
                    && !mmu::map_user_page_at(self.ttbr0, page, old_physical, prot)
                {
                    lazy_fail!(b"map");
                }
                return true;
            }
            if !self.charge_frames(1) {
                lazy_fail!(b"charge");
            }
            let Some((physical, generation)) = frame_allocator::alloc_user_page_tagged() else {
                self.release_frames(1);
                lazy_fail!(b"alloc");
            };
            unsafe {
                core::ptr::copy_nonoverlapping(
                    phys_to_virt(old_physical) as *const u8,
                    phys_to_virt(physical) as *mut u8,
                    PAGE_SIZE,
                );
            }
            // The object page is normally mapped read-only, but a cached
            // file page can be written before this address space ever read
            // it. Replace a live PTE, or create one if it is still absent.
            let was_mapped = mmu::user_page_is_mapped(self.ttbr0, page);
            let mapped = if was_mapped {
                mmu::remap_user_pages_at(self.ttbr0, page, physical, 1, prot)
            } else {
                mmu::map_user_page_at(self.ttbr0, page, physical, prot)
            };
            if !mapped {
                frame_allocator::free_page_tagged(physical, generation);
                self.release_frames(1);
                lazy_fail!(b"map");
            }
            self.mmap_regions[index]
                .pages
                .insert(offset, (physical, generation));
            #[cfg(feature = "gdb-stub")]
            if crate::debug::soft_page_is(page as u64) {
                let _ = mmu::map_user_page_at(self.ttbr0, page, physical, prot & !mmu::PROT_WRITE);
            }
            return true;
        }
        let source = self.mmap_regions[index].file.clone();
        if !self.charge_frames(1) {
            lazy_fail!(b"charge");
        }
        let Some((physical, generation)) = frame_allocator::alloc_user_page_tagged() else {
            self.release_frames(1);
            lazy_fail!(b"alloc");
        };
        unsafe {
            core::ptr::write_bytes(phys_to_virt(physical) as *mut u8, 0, PAGE_SIZE);
        }
        if let Some((path, file_offset)) = source {
            // The faulting thread waits for one page of disk I/O; that is the
            // price of not copying an unused library into frames. VFS reads
            // are polled and take the VFS lock, which no path holds while
            // waiting for the scheduler lock.
            let start = file_offset + offset as usize * PAGE_SIZE;
            match crate::vfs::read_path_at(&path, start, PAGE_SIZE) {
                Ok(bytes) => {
                    let count = bytes.len().min(PAGE_SIZE);
                    unsafe {
                        core::ptr::copy_nonoverlapping(
                            bytes.as_ptr(),
                            phys_to_virt(physical) as *mut u8,
                            count,
                        );
                    }
                }
                Err(()) => {
                    // Mapping zeros would silently turn an I/O error into an
                    // empty page; fail the access instead.
                    let _ = frame_allocator::free_page_tagged(physical, generation);
                    self.release_frames(1);
                    lazy_fail!(b"io");
                }
            }
        }
        // A file page read is cached in the shared object and mapped
        // read-only; only a private override becomes writable. Anonymous
        // pages after fork keep their existing all-private behaviour. A
        // writable shared file page is the one object page that is mapped
        // writable without a copy and marked dirty.
        let private_target = if file_backed && !file_shared {
            write
        } else {
            self.mmap_regions[index].cow_shared
        };
        let map_prot = if file_shared {
            if write {
                prot
            } else {
                prot & !mmu::PROT_WRITE
            }
        } else if !private_target && cow {
            prot & !mmu::PROT_WRITE
        } else {
            prot
        };
        // A permission fault can arrive for a page whose PTE already exists
        // (the initial stack is mapped before ART's own thread stacks are
        // registered). Replace that descriptor instead of refusing the map.
        let was_mapped = mmu::user_page_is_mapped(self.ttbr0, page);
        let mapped = if was_mapped {
            mmu::remap_user_pages_at(self.ttbr0, page, physical, 1, map_prot)
        } else {
            mmu::map_user_page_at(self.ttbr0, page, physical, map_prot)
        };
        if !mapped {
            frame_allocator::free_page_tagged(physical, generation);
            self.release_frames(1);
            lazy_fail!(b"map");
        }
        #[cfg(feature = "gdb-stub")]
        if crate::debug::soft_page_is(page as u64) {
            let _ = mmu::map_user_page_at(self.ttbr0, page, physical, prot & !mmu::PROT_WRITE);
        }
        if private_target || base.is_none() {
            self.mmap_regions[index]
                .pages
                .insert(offset, (physical, generation));
        } else if let Some(base) = base {
            {
                let mut object = base.lock();
                if file_shared && write {
                    object.dirty.insert(key);
                }
                object.pages.insert(key, (physical, generation));
                let version = object.next_page_version();
                object.versions.insert(key, version);
            }
            self.mmap_regions[index].charged_base.insert(offset);
            if file_backed {
                note_file_cache_page();
            }
        }
        let index2 = LAZY_OK_INDEX.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        unsafe {
            let ring = core::ptr::addr_of_mut!(LAZY_OK);
            (*ring)[index2 % LAZY_OK_LEN] =
                [page as u64, prot, physical as u64, current_task_id(), 0, 0];
        }
        true
    }

    /// Bring-up diagnostic for an instruction permission fault: show every
    /// region covering `address`, the expected file-cache key, whether the
    /// object holds it, and the live PTE / physical address.
    fn debug_exec_fault(&self, address: usize, esr: u64, elr: u64) {
        let page = address & !(PAGE_SIZE - 1);
        crate::console::write_str("EXECDIAG task=");
        crate::console::write_dec_u64(crate::scheduler::current_task_id());
        crate::console::write_str(" tgid=");
        crate::console::write_dec_u64(crate::scheduler::current_tgid());
        crate::console::write_str(" esr=0x");
        crate::console::write_hex_u64(esr);
        crate::console::write_str(" elr=0x");
        crate::console::write_hex_u64(elr as u64);
        crate::console::write_str(" page=0x");
        crate::console::write_hex_u64(page as u64);
        crate::console::write_str(" pte=0x");
        crate::console::write_hex_u64(mmu::debug_user_pte(self.ttbr0, page));
        crate::console::write_str(" pa=");
        match mmu::user_physical_address(self.ttbr0, page) {
            Some(pa) => crate::console::write_hex_u64(pa as u64),
            None => crate::console::write_str("none"),
        }
        crate::console::write_str("\r\n");
        for region in &self.mmap_regions {
            let start = region.virtual_address;
            let end = start + region.page_count * PAGE_SIZE;
            if page < start || page >= end {
                continue;
            }
            let offset = ((page - start) / PAGE_SIZE) as u32;
            let key = region.base_bias.saturating_add(offset);
            crate::console::write_str("  REG va=0x");
            crate::console::write_hex_u64(start as u64);
            crate::console::write_str(" pages=");
            crate::console::write_dec_u64(region.page_count as u64);
            crate::console::write_str(" prot=0x");
            crate::console::write_hex_u64(region.prot);
            crate::console::write_str(" lazy=");
            crate::console::write_dec_u64(if region.lazy { 1 } else { 0 });
            crate::console::write_str(" bias=");
            crate::console::write_dec_u64(region.base_bias as u64);
            crate::console::write_str(" off=");
            crate::console::write_dec_u64(offset as u64);
            crate::console::write_str(" key=");
            crate::console::write_dec_u64(key as u64);
            crate::console::write_str(" file=");
            if let Some((path, foff)) = &region.file {
                crate::console::write_str(path);
                crate::console::write_str(" foff=0x");
                crate::console::write_hex_u64(*foff as u64);
            } else {
                crate::console::write_str("none");
            }
            if let Some(base) = &region.base {
                let object = base.lock();
                crate::console::write_str(" obj_has=");
                if let Some(&(pa, _)) = object.pages.get(&key) {
                    crate::console::write_dec_u64(1);
                    crate::console::write_str(" obj_pa=0x");
                    crate::console::write_hex_u64(pa as u64);
                } else {
                    crate::console::write_dec_u64(0);
                }
                crate::console::write_str(" nearby=");
                let mut shown = 0;
                for (&k, &(pa, _)) in object.pages.range(key.saturating_sub(3)..=key.saturating_add(3)) {
                    crate::console::write_str(" ");
                    crate::console::write_dec_u64(k as u64);
                    crate::console::write_str(":0x");
                    crate::console::write_hex_u64(pa as u64);
                    shown += 1;
                    if shown >= 7 {
                        break;
                    }
                }
            }
            crate::console::write_str("\r\n");
        }
    }

    /// Handles a write to a page shared by `fork`. Image and stack pages are
    /// copied one at a time into a private override frame; a writable mapping
    /// that is still shared as one contiguous run is copied whole. A write to
    /// a genuinely read-only page returns `false`, which the fault path turns
    /// into the normal task kill.
    #[cfg(feature = "linux-abi")]
    pub(super) fn cow_fault(&mut self, address: usize, esr: u64) -> bool {
        const WNR: u64 = 1 << 6;
        cow_reason_set(b"enter");
        if self.ttbr0 == 0 {
            cow_reason_set(b"no-ttbr0");
            return false;
        }
        // Kernel-initiated copies can pass a kernel VA (a corrupted user
        // register fed the fault dump's `copy_from_user`, for example). A
        // page-table walk on such an address indexes far past the L2 table
        // and faults inside the fault handler itself. Linux images may live
        // well below DRAM_BASE (the loader honours the ELF's own bias), so
        // only the kernel VA range is rejected here.
        if (address as u64) >= (1_u64 << 48) {
            return false;
        }
        let page = address & !(PAGE_SIZE - 1);
        let ttbr0 = self.ttbr0;
        #[cfg(feature = "gdb-stub")]
        if esr & WNR != 0 && crate::debug::soft_page_is(page as u64) {
            if crate::debug::fault_context_valid() {
                if crate::debug::soft_contains(address as u64) {
                    if crate::debug::log_mode() {
                        crate::debug::log_soft_hit(true);
                        if self.allow_watch_page_logged(page) {
                            return true;
                        }
                        // Not a pre-mapped page (still-COW image run, stack):
                        // fall through to the normal handling below, which
                        // copies the page and re-protects it in log mode.
                    } else {
                        crate::debug::note_soft_hit();
                        return false;
                    }
                } else if crate::debug::log_mode() {
                    crate::debug::log_soft_hit(false);
                    if self.allow_watch_page_logged(page) {
                        return true;
                    }
                }
            } else {
                // A kernel-initiated copy (memfd window, fork) cannot report
                // a user PC; let it through without disturbing the watch.
                if crate::debug::log_mode() {
                    if self.allow_watch_page_logged(page) {
                        return true;
                    }
                }
            }
            // Another field in the same page: let the store through. The
            // target field keeps its watch only if it was written first; a
            // fine-grained watch needs hardware support.
            if !crate::debug::log_mode() {
                return self.allow_watch_page(page);
            }
        }

        // A lazily reserved anonymous page backs itself on first access,
        // read or write. This is how a large `PROT_NONE` reservation from
        // glibc becomes a usable heap after `mprotect`.
        if let Some(index) = self.mmap_regions.iter().position(|region| {
            region.lazy
                && page >= region.virtual_address
                && page < region.virtual_address + region.page_count * PAGE_SIZE
        }) {
            if (esr >> 26) & 0x3f == 0x20
                && esr & WNR == 0
                && self.mmap_regions[index].prot & mmu::PROT_EXEC == 0
            {
                static EXEC_DIAG_LAZY: core::sync::atomic::AtomicUsize =
                    core::sync::atomic::AtomicUsize::new(0);
                if EXEC_DIAG_LAZY.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 12 {
                    self.debug_exec_fault(address, esr, 0);
                }
                cow_reason_set(b"lazy-no-exec");
                return false;
            }
            return self.lazy_page_fault(index, page, esr);
        }

        if esr & WNR == 0 {
            cow_reason_set(b"read-fault-no-handler");
            let class = (esr >> 26) & 0x3f;
            if class == 0x20 {
                static EXEC_DIAG: core::sync::atomic::AtomicUsize =
                    core::sync::atomic::AtomicUsize::new(0);
                if EXEC_DIAG.fetch_add(1, core::sync::atomic::Ordering::Relaxed) < 12 {
                    self.debug_exec_fault(address, esr, 0);
                }
            }
            return false;
        }

        // Image and stack COW copy exactly one page: the original run (and
        // its reference) stays intact, and the private page is recorded as an
        // override. This keeps a 1 MiB data segment from being copied on the
        // first write to a single byte.
        let mut image_page = None;
        if let Some(image) = self.linux_image.as_ref() {
            if let Some(run_index) = image.runs.iter().position(|run| {
                page >= run.virtual_address
                    && page < run.virtual_address + run.page_count * PAGE_SIZE
            }) {
                let run = &image.runs[run_index];
                let index = (page - run.virtual_address) / PAGE_SIZE;
                if !matches!(
                    run.kinds[index],
                    crate::elf::PageKind::Cow | crate::elf::PageKind::Data
                ) {
                    cow_reason_set(b"img refuse-kind");
                    return false;
                }
                let key = index as u32;
                let old_override = run.cow_pages.get(&key).copied();
                let old_physical = old_override
                    .map(|(page, _)| page)
                    .unwrap_or(run.physical_start + index * PAGE_SIZE);
                image_page = Some((run_index, index, key, old_override, old_physical));
            }
        }
        if let Some((run_index, index, key, old_override, old_physical)) = image_page {
            // Replacing an earlier private page is a net-zero ledger change;
            // the first break adds one frame because the shared run keeps its
            // original page.
            let charged = old_override.is_none();
            if charged && !self.charge_frames(1) {
                cow_reason_set(b"img charge-fail");
                return false;
            }
            let Some((new_physical, new_generation)) = frame_allocator::alloc_user_page_tagged()
            else {
                if charged {
                    self.release_frames(1);
                }
                cow_reason_set(b"img copy-fail");
                return false;
            };
            unsafe {
                core::ptr::copy_nonoverlapping(
                    phys_to_virt(old_physical) as *const u8,
                    phys_to_virt(new_physical) as *mut u8,
                    PAGE_SIZE,
                );
            }
            if !mmu::remap_user_pages_at(
                ttbr0,
                page,
                new_physical,
                1,
                mmu::PROT_READ | mmu::PROT_WRITE,
            ) {
                cow_reason_set(b"img remap-fail");
                frame_allocator::free_page_tagged(new_physical, new_generation);
                if charged {
                    self.release_frames(1);
                }
                return false;
            }
            if let Some((old_page, generation)) = old_override {
                let _ = frame_allocator::free_page_tagged(old_page, generation);
            }
            let image = self.linux_image.as_mut().expect("image checked above");
            let run = &mut image.runs[run_index];
            run.cow_pages.insert(key, (new_physical, new_generation));
            run.kinds[index] = crate::elf::PageKind::Data;
            // Log mode: the just-remapped page is writable; put the watch
            // back on the single faulting page so the next write logs and
            // the SVC hook re-protects it again.
            #[cfg(feature = "gdb-stub")]
            if crate::debug::log_mode()
                && crate::debug::fault_context_valid()
                && crate::debug::soft_page_is(page as u64)
            {
                let writable = mmu::PROT_READ | mmu::PROT_WRITE;
                let _ =
                    mmu::map_user_page_at(ttbr0, page, new_physical, writable & !mmu::PROT_WRITE);
                crate::debug::request_reprotect(
                    ttbr0 as u64,
                    page as u64,
                    new_physical as u64,
                    writable,
                );
            }
            return true;
        }

        if page >= mmu::USER_STACK_VA && page < mmu::USER_STACK_VA + TASK_USER_STACK_SIZE {
            let key = ((page - mmu::USER_STACK_VA) / PAGE_SIZE) as u32;
            let old_override = self.user_stack_cow.get(&key).copied();
            let old_physical = old_override
                .map(|(old_page, _)| old_page)
                .unwrap_or(self.user_stack.start + key as usize * PAGE_SIZE);
            let charged = old_override.is_none();
            if charged && !self.charge_frames(1) {
                return false;
            }
            let Some((new_physical, new_generation)) = frame_allocator::alloc_user_page_tagged()
            else {
                if charged {
                    self.release_frames(1);
                }
                return false;
            };
            unsafe {
                core::ptr::copy_nonoverlapping(
                    phys_to_virt(old_physical) as *const u8,
                    phys_to_virt(new_physical) as *mut u8,
                    PAGE_SIZE,
                );
            }
            if !mmu::remap_user_pages_at(ttbr0, page, new_physical, 1, mmu::PROT_WRITE) {
                frame_allocator::free_page_tagged(new_physical, new_generation);
                if charged {
                    self.release_frames(1);
                }
                return false;
            }
            if let Some((old_page, generation)) = old_override {
                let _ = frame_allocator::free_page_tagged(old_page, generation);
            }
            self.user_stack_cow
                .insert(key, (new_physical, new_generation));
            return true;
        }

        if page == mmu::PRIVATE_WINDOW_VA {
            let old_physical = self.private_page;
            let old_generation = self.private_page_generation;
            let Some((new_physical, new_generation)) =
                cow_copy_run(old_physical, 1, old_generation)
            else {
                return false;
            };
            if !mmu::remap_private_page(ttbr0, new_physical) {
                frame_allocator::free_contiguous_pages_tagged(new_physical, 1, new_generation);
                return false;
            }
            frame_allocator::free_contiguous_pages_tagged(old_physical, 1, old_generation);
            self.private_page = new_physical;
            self.private_page_generation = new_generation;
            return true;
        }

        if page >= mmu::USER_HEAP_VA {
            let index = (page - mmu::USER_HEAP_VA) / PAGE_SIZE;
            if index < self.heap_pages.len() {
                let (old_physical, old_generation) = self.heap_pages[index];
                let Some((new_physical, new_generation)) =
                    cow_copy_run(old_physical, 1, old_generation)
                else {
                    return false;
                };
                if !mmu::remap_user_pages_at(
                    ttbr0,
                    mmu::USER_HEAP_VA + index * PAGE_SIZE,
                    new_physical,
                    1,
                    mmu::PROT_WRITE,
                ) {
                    frame_allocator::free_contiguous_pages_tagged(new_physical, 1, new_generation);
                    return false;
                }
                frame_allocator::free_contiguous_pages_tagged(old_physical, 1, old_generation);
                self.heap_pages[index] = (new_physical, new_generation);
                return true;
            }
        }

        if let Some(region_index) = self.mmap_regions.iter().position(|region| {
            page >= region.virtual_address
                && page < region.virtual_address + region.page_count * PAGE_SIZE
        }) {
            let region = &self.mmap_regions[region_index];
            // A MAP_SHARED window owns no frames: a write fault means the
            // window was made read-only, and Linux kills the task instead of
            // silently breaking the sharing contract.
            if region.shared.is_some() || region.prot & mmu::PROT_WRITE == 0 {
                return false;
            }
            if !region.frames.is_empty() {
                let page_index = (page - region.virtual_address) / PAGE_SIZE;
                let prot = region.prot;
                let (old_physical, old_generation) = region.frames[page_index];
                let Some((new_physical, new_generation)) =
                    cow_copy_run(old_physical, 1, old_generation)
                else {
                    return false;
                };
                // The slot is already mapped (read-only); `map_user_page_at`
                // refuses existing mappings, so re-point it instead.
                if !mmu::remap_user_pages_at(ttbr0, page, new_physical, 1, prot) {
                    frame_allocator::free_page_tagged(new_physical, new_generation);
                    return false;
                }
                frame_allocator::free_page_tagged(old_physical, old_generation);
                self.mmap_regions[region_index].frames[page_index] = (new_physical, new_generation);
                return true;
            }
            let page_index = (page - region.virtual_address) / PAGE_SIZE;
            let key = page_index as u32;
            let prot = region.prot;
            let old_override = region.cow_pages.get(&key).copied();
            let old_physical = old_override
                .map(|(page, _)| page)
                .unwrap_or(region.physical_start + page_index * PAGE_SIZE);
            let charged = old_override.is_none();
            if charged && !self.charge_frames(1) {
                cow_reason_set(b"mmap charge-fail");
                return false;
            }
            let Some((new_physical, new_generation)) = frame_allocator::alloc_user_page_tagged()
            else {
                if charged {
                    self.release_frames(1);
                }
                cow_reason_set(b"mmap copy-fail");
                return false;
            };
            unsafe {
                core::ptr::copy_nonoverlapping(
                    phys_to_virt(old_physical) as *const u8,
                    phys_to_virt(new_physical) as *mut u8,
                    PAGE_SIZE,
                );
            }
            if !mmu::remap_user_pages_at(ttbr0, page, new_physical, 1, prot) {
                frame_allocator::free_page_tagged(new_physical, new_generation);
                if charged {
                    self.release_frames(1);
                }
                cow_reason_set(b"mmap remap-fail");
                return false;
            }
            if let Some((old_page, old_generation)) = old_override {
                let _ = frame_allocator::free_page_tagged(old_page, old_generation);
            }
            self.mmap_regions[region_index]
                .cow_pages
                .insert(key, (new_physical, new_generation));
            return true;
        }

        false
    }

    /// Unmaps any page-aligned range, even when it spans several mappings or
    /// holes. Used by `munmap(2)` and by `MAP_FIXED` replacement.
    /// Linux `mremap` with `MREMAP_FIXED|MREMAP_MAYMOVE` and an unchanged
    /// size. The bionic CFI shadow writer builds a temporary anonymous run,
    /// fills it, then moves it over the reserved PROT_NONE shadow. Only an
    /// eager anonymous region is accepted: its frames are one contiguous run,
    /// so the move is an unmap + remap of the same physical pages (no copy, no
    /// zeroing). Everything else fails closed.
    #[cfg(feature = "linux-abi")]
    /// `mremap(2)`. The range may be split into several adjacent regions:
    /// libc's atexit array is one mapping that `mprotect` splits per page
    /// (the current entry writable, the rest read-only), and Linux still
    /// moves the whole span. A fixed destination may resize a lazy range;
    /// growing extends its last region, shrinking unmaps the tail.
    pub(super) fn mremap_fixed(
        &mut self,
        old_address: usize,
        old_size: usize,
        new_size: usize,
        new_address: usize,
    ) -> bool {
        if old_size == 0
            || new_size == 0
            || old_size % PAGE_SIZE != 0
            || new_size % PAGE_SIZE != 0
            || old_address % PAGE_SIZE != 0
            || new_address % PAGE_SIZE != 0
        {
            return false;
        }
        let old_end = match old_address.checked_add(old_size) {
            Some(end) => end,
            None => return false,
        };
        // Collect the contiguous run of regions that exactly covers the range.
        let mut run: Vec<usize> = Vec::new();
        let mut covered = old_address;
        for (index, region) in self.mmap_regions.iter().enumerate() {
            let start = region.virtual_address;
            let length = region.page_count * PAGE_SIZE;
            if start == covered {
                run.push(index);
                covered = match start.checked_add(length) {
                    Some(end) => end,
                    None => return false,
                };
                if covered >= old_end {
                    break;
                }
            } else if start > covered {
                return false;
            }
        }
        if covered != old_end || run.is_empty() {
            return false;
        }
        let all_lazy = run.iter().all(|index| self.mmap_regions[*index].lazy);
        if old_size != new_size && !all_lazy {
            return false;
        }
        if new_address == old_address {
            if new_size == old_size {
                return true;
            }
            if new_size > old_size {
                let delta = new_size - old_size;
                if !crate::scheduler::mmap_range_is_free(old_end, delta) {
                    return false;
                }
                let last = *run.last().expect("run is not empty");
                self.mmap_regions[last].page_count += delta / PAGE_SIZE;
                return true;
            }
            let tail = old_address + new_size;
            let _ = self.munmap_range(tail, old_size - new_size);
            return true;
        }
        // The destination range may be any mapping. Unmap it *before*
        // capturing indices: munmap_range can split/insert regions below the
        // source and shift every index in the list. (bionic's CFI ShadowWrite
        // moves a temporary buffer over a slice of the PROT_NONE shadow; it
        // was hitting exactly this and corrupting unrelated mmap regions.)
        let Some(new_end) = new_address.checked_add(new_size) else {
            return false;
        };
        if new_address < mmu::USER_MAP_VA_MIN || new_end > mmu::USER_MMAP_MAX_VA {
            return false;
        }
        if old_address < new_end && new_address < old_end {
            return false;
        }
        if !self.munmap_range(new_address, new_size) {
            return false;
        }
        // Recompute the source run after the destination unmap mutated the
        // region table.
        let mut run: Vec<usize> = Vec::new();
        let mut covered = old_address;
        for (index, region) in self.mmap_regions.iter().enumerate() {
            let start = region.virtual_address;
            let length = region.page_count * PAGE_SIZE;
            if start == covered {
                run.push(index);
                covered = match start.checked_add(length) {
                    Some(end) => end,
                    None => return false,
                };
                if covered >= old_end {
                    break;
                }
            } else if start > covered {
                return false;
            }
        }
        if covered != old_end || run.is_empty() {
            return false;
        }
        if run.iter().any(|index| !self.mmap_regions[*index].lazy) {
            return false;
        }
        if !all_lazy {
            // A single contiguous eager mapping: move its frames as one run.
            if run.len() != 1 {
                return false;
            }
            let index = run[0];
            let region = &self.mmap_regions[index];
            if region.shared.is_some() || !region.frames.is_empty() || region.physical_start == 0 {
                return false;
            }
            let physical = region.physical_start;
            let prot = region.prot;
            let page_count = region.page_count;
            if !mmu::unmap_user_pages_at(self.ttbr0, old_address, page_count) {
                return false;
            }
            if !mmu::map_shared_writable_pages_at(
                self.ttbr0,
                new_address,
                physical,
                page_count,
                prot,
            ) {
                return false;
            }
            let region = &mut self.mmap_regions[index];
            region.virtual_address = new_address;
            region.page_count = new_size / PAGE_SIZE;
            self.mmap_regions.sort_by_key(|region| region.virtual_address);
            return true;
        }
        // Snapshot each region's private frames (their offsets are relative to
        // that region, so moving every region by the same delta keeps them).
        // No region-table mutation happens below, so the collected indices stay
        // valid until the final sort.
        let last_start = self.mmap_regions[*run.last().expect("run is not empty")].virtual_address;
        let mut moves = Vec::new();
        for &index in &run {
            let region = &self.mmap_regions[index];
            let start = region.virtual_address;
            let length = region.page_count;
            let prot = region.prot;
            let private: Vec<(u32, usize)> = region
                .pages
                .iter()
                .map(|(offset, (frame, _))| (*offset, *frame))
                .collect();
            if !mmu::unmap_user_pages_at_lenient(self.ttbr0, start, length) {
                return false;
            }
            moves.push((index, start, length, private, prot));
        }
        for (index, old_start, old_pages, private, prot) in moves {
            let shift = old_start - old_address;
            let region = &mut self.mmap_regions[index];
            region.virtual_address = new_address + shift;
            if new_size > old_size && old_start == last_start {
                region.page_count += (new_size - old_size) / PAGE_SIZE;
            }
            let start = region.virtual_address;
            let _ = old_pages;
            for (offset, frame) in private {
                if !mmu::map_shared_writable_pages_at(
                    self.ttbr0,
                    start + offset as usize * PAGE_SIZE,
                    frame,
                    1,
                    prot,
                ) {
                    return false;
                }
            }
        }
        self.mmap_regions.sort_by_key(|region| region.virtual_address);
        true
    }

    pub(super) fn munmap_range(&mut self, address: usize, length: usize) -> bool {
        let page_count = length.div_ceil(PAGE_SIZE);
        // Same user-controlled bound as `mmap_region`: an absurd length must
        // be rejected up front, before the unmap loop walks pages.
        if page_count == 0 || page_count > mmu::USER_MMAP_MAX_PAGES || address % PAGE_SIZE != 0 {
            return false;
        }
        let Some(span) = page_count.checked_mul(PAGE_SIZE) else {
            return false;
        };
        let Some(end) = address.checked_add(span) else {
            return false;
        };
        if address < mmu::USER_MAP_VA_MIN || end > mmu::USER_MMAP_MAX_VA {
            return false;
        }

        // Walk backwards: removing or inserting a region only shifts entries
        // above the current index, and those were already processed.
        let mut index = self.mmap_regions.len();
        while index > 0 {
            index -= 1;
            let region_start = self.mmap_regions[index].virtual_address;
            let region_end = region_start + self.mmap_regions[index].page_count * PAGE_SIZE;
            let inter_start = address.max(region_start);
            let inter_end = end.min(region_end);
            if inter_start >= inter_end {
                continue;
            }
            let start_page = (inter_start - region_start) / PAGE_SIZE;
            let count = (inter_end - inter_start) / PAGE_SIZE;
            let physical_start = self.mmap_regions[index].physical_start;
            let generation = self.mmap_regions[index].generation;
            let prot = self.mmap_regions[index].prot;
            let region_pages = self.mmap_regions[index].page_count;
            let shared = self.mmap_regions[index].shared.is_some();
            let left = start_page;
            let right = region_pages - start_page - count;
            // A middle range needs one extra bookkeeping slot. Refuse before
            // any PTE or frame is touched, so a full table leaves the mapping
            // intact.
            if left > 0 && right > 0 && self.mmap_regions.len() >= MAX_MMAP_REGIONS {
                return false;
            }
            let paged = !self.mmap_regions[index].frames.is_empty();
            let lazy = self.mmap_regions[index].lazy;
            let removed_physical = physical_start + start_page * PAGE_SIZE;

            // Fail closed: `unmap_user_pages_at` is all-or-nothing, so on
            // failure nothing was unmapped and the region stays tracked. A
            // lazy region has holes and uses the lenient walk.
            let unmapped = if lazy {
                mmu::unmap_user_pages_at_lenient(self.ttbr0, inter_start, count)
            } else {
                mmu::unmap_user_pages_at(self.ttbr0, inter_start, count)
            };
            if !unmapped {
                MMAP_LEAKED_FRAMES.fetch_add(count, Ordering::Relaxed);
                console::write_str("MMAP LEAK: range 0x");
                console::write_hex_u64(if lazy {
                    inter_start as u64
                } else {
                    removed_physical as u64
                });
                console::write_str(" left mapped after refused unmap (");
                console::write_dec_u64(count as u64);
                console::write_str(" pages)\r\n");
                return false;
            }
            let removed_cow =
                self.mmap_regions[index].remove_cow_range(start_page as u32, count as u32);
            let removed_cow_count = removed_cow.len();
            for (page, frame_generation) in removed_cow {
                if !frame_allocator::free_page_tagged(page, frame_generation) {
                    console::write_str("MMAP: allocator refused COW page 0x");
                    console::write_hex_u64(page as u64);
                    console::write_str(" - leaked\r\n");
                }
            }
            if lazy {
                // Only touched pages were ever charged; release exactly the
                // frames inside the removed range.
                let freed =
                    self.mmap_regions[index].free_pages_range(start_page as u32, count as u32);
                self.release_frames(freed);
            } else if paged {
                // One frame at a time: that is how a file-backed segment was
                // allocated in the first place.
                let removed: Vec<(usize, u32)> = self.mmap_regions[index]
                    .frames
                    .drain(start_page..start_page + count)
                    .collect();
                for (page, frame_generation) in removed {
                    if !frame_allocator::free_page_tagged(page, frame_generation) {
                        console::write_str("MMAP: allocator refused page 0x");
                        console::write_hex_u64(page as u64);
                        console::write_str(" - leaked\r\n");
                    }
                }
            } else if !shared
                && !frame_allocator::free_contiguous_pages_tagged(
                    removed_physical,
                    count,
                    generation,
                )
            {
                // Free only the removed slice of the original contiguous run;
                // every page in it shares the run's generation. A shared memfd
                // window leaves its frames to the memfd object.
                console::write_str("MMAP: allocator refused run 0x");
                console::write_hex_u64(removed_physical as u64);
                console::write_str(" - leaked\r\n");
            }

            match (left > 0, right > 0) {
                (false, false) => {
                    self.mmap_regions.remove(index);
                }
                (true, false) => {
                    let region = &mut self.mmap_regions[index];
                    region.page_count = left;
                    region.prot = prot;
                }
                (false, true) => {
                    let region = &mut self.mmap_regions[index];
                    region.virtual_address = inter_end;
                    region.page_count = right;
                    region.prot = prot;
                    if lazy {
                        // Page offsets are relative to the region start.
                        let shift = (start_page + count) as u32;
                        let pages = core::mem::take(&mut region.pages);
                        for (key, value) in pages {
                            region.pages.insert(key - shift, value);
                        }
                        let charged = core::mem::take(&mut region.charged_base);
                        for key in charged {
                            region.charged_base.insert(key - shift);
                        }
                        region.base_bias = region.base_bias.saturating_add(shift);
                        if let Some((_, file_offset)) = region.file.as_mut() {
                            *file_offset += shift as usize * PAGE_SIZE;
                        }
                    } else if !paged {
                        region.physical_start = removed_physical + count * PAGE_SIZE;
                        // Override offsets are relative to the region start.
                        let shift = count as u32;
                        let cow_pages = core::mem::take(&mut region.cow_pages);
                        for (key, value) in cow_pages {
                            region.cow_pages.insert(key - shift, value);
                        }
                    }
                }
                (true, true) => {
                    let mut tail = self.mmap_regions[index].clone();
                    tail.virtual_address = inter_end;
                    tail.page_count = right;
                    tail.prot = prot;
                    if lazy {
                        let tail_start = (start_page + count) as u32;
                        tail.pages = self.mmap_regions[index].take_pages_from(tail_start);
                        tail.charged_base = self.mmap_regions[index].take_charged_from(tail_start);
                        tail.base_bias = tail.base_bias.saturating_add(tail_start);
                        if let Some((_, file_offset)) = tail.file.as_mut() {
                            *file_offset += tail_start as usize * PAGE_SIZE;
                        }
                    } else if paged {
                        // The drain above left left+right frames; split the
                        // tail off after the retained prefix.
                        tail.frames = self.mmap_regions[index].frames.split_off(start_page);
                    } else {
                        tail.physical_start = removed_physical + count * PAGE_SIZE;
                        let tail_start = (start_page + count) as u32;
                        let cow_pages = core::mem::take(&mut self.mmap_regions[index].cow_pages);
                        tail.cow_pages.clear();
                        for (key, value) in cow_pages {
                            if key >= tail_start {
                                tail.cow_pages.insert(key - tail_start, value);
                            } else {
                                self.mmap_regions[index].cow_pages.insert(key, value);
                            }
                        }
                    }
                    self.mmap_regions[index].page_count = left;
                    self.mmap_regions.insert(index + 1, tail);
                }
            }
            self.mmap_bytes = self.mmap_bytes.saturating_sub(count * PAGE_SIZE);
            if !lazy {
                self.release_frames(count + removed_cow_count);
            }
        }
        true
    }

    /// `madvise(MADV_DONTNEED/FREE)` on an anonymous lazy region: drop the
    /// frames but keep the reservation, so a later touch faults in a fresh
    /// zero page. ART's concurrent-copying region space releases reclaimed
    /// chunks this way; ignoring it made the heap charge grow to gigabytes.
    pub(super) fn discard_range(&mut self, address: usize, length: usize) -> bool {
        let page_count = length.div_ceil(PAGE_SIZE);
        if page_count == 0 || address % PAGE_SIZE != 0 {
            return false;
        }
        let Some(span) = page_count.checked_mul(PAGE_SIZE) else {
            return false;
        };
        let Some(end) = address.checked_add(span) else {
            return false;
        };
        let mut index = self.mmap_regions.len();
        while index > 0 {
            index -= 1;
            let (inter_start, start_page, count) = {
                let region = &self.mmap_regions[index];
                if !region.lazy {
                    continue;
                }
                let region_end = region.virtual_address + region.page_count * PAGE_SIZE;
                let inter_start = address.max(region.virtual_address);
                let inter_end = end.min(region_end);
                if inter_start >= inter_end {
                    continue;
                }
                (
                    inter_start,
                    ((inter_start - region.virtual_address) / PAGE_SIZE) as u32,
                    ((inter_end - inter_start) / PAGE_SIZE) as u32,
                )
            };
            if count == 0 {
                continue;
            }
            if !mmu::unmap_user_pages_at_lenient(self.ttbr0, inter_start, count as usize) {
                continue;
            }
            let freed = {
                let region = &mut self.mmap_regions[index];
                let mut freed = region.free_pages_range(start_page, count);
                for (page, generation) in region.remove_cow_range(start_page, count) {
                    let _ = frame_allocator::free_page_tagged(page, generation);
                    freed += 1;
                }
                freed
            };
            self.release_frames(freed);
        }
        true
    }

    pub(super) fn munmap(&mut self, address: usize, length: usize) -> bool {
        self.munmap_range(address, length)
    }

    /// Flushes dirty pages of every writable shared file mapping that
    /// intersects `[address, address + length)`. Returns false for a hole or
    /// a failed write-back; `msync(2)` turns that into `EINVAL`.
    pub(super) fn msync_range(&self, address: usize, length: usize) -> bool {
        if address % PAGE_SIZE != 0 {
            return false;
        }
        if length == 0 {
            return true;
        }
        let Some(span) = length
            .checked_add(PAGE_SIZE - 1)
            .map(|v| v & !(PAGE_SIZE - 1))
        else {
            return false;
        };
        let Some(end) = address.checked_add(span) else {
            return false;
        };
        let mut cursor = address;
        while cursor < end {
            let Some(region) = self.mmap_regions.iter().find(|region| {
                let region_end = region.virtual_address + region.page_count * PAGE_SIZE;
                cursor >= region.virtual_address && cursor < region_end
            }) else {
                return false;
            };
            let region_end = region.virtual_address + region.page_count * PAGE_SIZE;
            let inter_end = region_end.min(end);
            let start_page = ((cursor - region.virtual_address) / PAGE_SIZE) as u32;
            let count = ((inter_end - cursor) / PAGE_SIZE) as u32;
            if region.file_shared && !region.flush_dirty_range(start_page, count, false) {
                return false;
            }
            cursor = inter_end;
        }
        true
    }

    /// Changes protections on an already-mapped range. `mprotect(2)` may cover
    /// several adjacent regions, so the range is split at its boundaries and
    /// every fully covered region records the new `prot` for `fork`.
    pub(super) fn mprotect_range(&mut self, address: usize, length: usize, prot: u64) -> bool {

        if mmu::wx_enforced() && prot & mmu::PROT_WRITE != 0 && prot & mmu::PROT_EXEC != 0 {
            return false;
        }
        let page_count = length.div_ceil(PAGE_SIZE);
        if page_count == 0 || page_count > mmu::USER_MMAP_MAX_PAGES || address % PAGE_SIZE != 0 {
            return false;
        }
        let Some(span) = page_count.checked_mul(PAGE_SIZE) else {
            return false;
        };
        let Some(end) = address.checked_add(span) else {
            return false;
        };

        // Loaded ELF segments (the main image and its interpreter) are not
        // mmap regions, but a real loader still calls mprotect for RELRO and
        // for read-only text. Protect the mapped pages directly; unmapped
        // holes are skipped leniently instead of failing the whole call.
        // A range that is below the kernel's mmap window can still be an
        // explicit mapping (ART's JIT cache is reserved near 3.4 GiB). Only a
        // range that no region covers is an ELF image and needs the lenient
        // page-table walk.
        let mut range_is_region = true;
        let mut probe = address;
        while probe < end {
            let mut next = 0;
            for region in &self.mmap_regions {
                let region_end = region.virtual_address + region.page_count * PAGE_SIZE;
                if probe >= region.virtual_address && probe < region_end {
                    next = region_end;
                    break;
                }
            }
            if next == 0 {
                range_is_region = false;
                break;
            }
            probe = next.min(end);
        }
        if !(address >= mmu::USER_MMAP_VA && end <= mmu::USER_MMAP_MAX_VA) && !range_is_region {
            let pages = length.div_ceil(PAGE_SIZE);
            return mmu::protect_user_pages_at_lenient(self.ttbr0, address, pages, prot);
        }

        // Anonymous/file-backed mappings use the region list so `fork` and
        // `munmap` see the updated protection.
        {
            // Loaded ELF segments can fall inside the numeric mmap window
            // without being mmap regions. If any page is not covered by a
            // region, treat the call as a protection change on the image and
            // walk the page tables directly.
            let mut covered = true;
            let mut probe = address;
            while probe < end {
                let mut next = 0;
                for region in &self.mmap_regions {
                    let region_end = region.virtual_address + region.page_count * PAGE_SIZE;
                    if probe >= region.virtual_address && probe < region_end {
                        next = region_end;
                        break;
                    }
                }
                if next == 0 {
                    covered = false;
                    break;
                }
                probe = next.min(end);
            }
            if !covered {
                // Loaded ELF segments and their relocations: split at the range
                // boundaries, update every region inside it so a later write
                // fault sees the new protection, then protect existing pages.
                let _ = self.split_region_at(address);
                let _ = self.split_region_at(end);
                for region in &mut self.mmap_regions {
                    let region_end = region.virtual_address + region.page_count * PAGE_SIZE;
                    if region.virtual_address >= address && region_end <= end {
                        region.prot = prot;
                    }
                }
                let pages = length.div_ceil(PAGE_SIZE);
                return mmu::protect_user_pages_at_lenient(self.ttbr0, address, pages, prot);
            }
            let mut cursor = address;
            while cursor < end {
                let mut next = 0;
                for region in &self.mmap_regions {
                    let region_end = region.virtual_address + region.page_count * PAGE_SIZE;
                    if cursor >= region.virtual_address && cursor < region_end {
                        next = region_end;
                        break;
                    }
                }
                if next == 0 {
                    return false;
                }
                cursor = next.min(end);
            }
            // Only a boundary strictly inside a region needs a split. Most
            // `mprotect` calls are page-aligned with an existing region and
            // need none, so do not reserve two slots unconditionally: with a
            // full table that would reject a no-op protection change.
            let mut splits = 0;
            for boundary in [address, end] {
                if self.mmap_regions.iter().any(|region| {
                    let region_end = region.virtual_address + region.page_count * PAGE_SIZE;
                    region.virtual_address < boundary && boundary < region_end
                }) {
                    splits += 1;
                }
            }
            if self.mmap_regions.len() + splits > MAX_MMAP_REGIONS {
                return false;
            }
            if !self.split_region_at(address) || !self.split_region_at(end) {
                return false;
            }
            for region in &mut self.mmap_regions {
                let region_end = region.virtual_address + region.page_count * PAGE_SIZE;
                if region.virtual_address < address || region_end > end {
                    continue;
                }
                if prot & mmu::PROT_WRITE != 0 && region.file_shared && !region.file_may_write {
                    // A shared mapping of a file opened read-only cannot
                    // gain write later, just as Linux refuses VM_MAYWRITE.
                    return false;
                }
                // Once a region is shared with a child, granting write
                // through mprotect must not bypass COW: record the writable
                // protection for future fork/prot queries, but leave the
                // PTE read-only so the next store still copies one page.
                // Other regions in the same call (notably a shared memfd)
                // keep the protection the caller asked for.
                let pte_prot = if prot & mmu::PROT_WRITE != 0
                    && (region.cow_shared || region.file.is_some() || region.file_shared)
                {
                    prot & !mmu::PROT_WRITE
                } else {
                    prot
                };
                // Lazy reservations may not have a frame behind every page
                // yet; a lenient walk records the protection for the mapped
                // ones.
                if !mmu::protect_user_pages_at_lenient(
                    self.ttbr0,
                    region.virtual_address,
                    region.page_count,
                    pte_prot,
                ) {
                    return false;
                }
                region.prot = prot;
            }
            return true;
        }

        // The main executable and its interpreter live below the mmap window
        // (MAIN_BIAS/INTERP_BIAS). glibc calls mprotect on the main binary's
        // RELRO immediately after relocation, so that range must work too.
        #[cfg(feature = "linux-abi")]
        {
            let ttbr0 = self.ttbr0;
            let Some(image) = self.linux_image.as_mut() else {
                return false;
            };
            let mut cursor = address;
            while cursor < end {
                let mut next = 0;
                for run in &image.runs {
                    let run_end = run.virtual_address + run.page_count * PAGE_SIZE;
                    if cursor >= run.virtual_address && cursor < run_end {
                        next = run_end;
                        break;
                    }
                }
                if next == 0 {
                    return false;
                }
                cursor = next.min(end);
            }
            // A writable image run may still be the shared side of a fork.
            // Granting write must keep the PTE read-only, or the store would
            // land in the child's frame too. `cow_shared` remembers this even
            // after another mprotect removes write again.
            let has_cow = image.runs.iter().any(|run| {
                let run_end = run.virtual_address + run.page_count * PAGE_SIZE;
                run.cow_shared && run.virtual_address < end && address < run_end
            });
            let pte_prot = if prot & mmu::PROT_WRITE != 0 && has_cow {
                prot & !mmu::PROT_WRITE
            } else {
                prot
            };
            if !mmu::protect_user_pages_at(ttbr0, address, page_count, pte_prot) {
                return false;
            }
            // Keep `kinds` in sync so `fork` restores the final protections.
            let kind = if prot & mmu::PROT_EXEC != 0 {
                crate::elf::PageKind::Text
            } else if prot & mmu::PROT_WRITE != 0 {
                crate::elf::PageKind::Data
            } else {
                crate::elf::PageKind::ReadOnly
            };
            for run in &mut image.runs {
                let run_start = run.virtual_address;
                let run_end = run_start + run.page_count * PAGE_SIZE;
                let inter_start = address.max(run_start);
                let inter_end = end.min(run_end);
                if inter_start >= inter_end {
                    continue;
                }
                let first = (inter_start - run_start) / PAGE_SIZE;
                let last = (inter_end - run_start) / PAGE_SIZE;
                for slot in &mut run.kinds[first..last] {
                    *slot = kind;
                }
            }
            true
        }
        #[cfg(not(feature = "linux-abi"))]
        {
            let _ = (address, end, page_count);
            false
        }
    }

    pub(super) fn split_region_at(&mut self, address: usize) -> bool {
        let Some(index) = self.mmap_regions.iter().position(|region| {
            let end = region.virtual_address + region.page_count * PAGE_SIZE;
            region.virtual_address < address && address < end
        }) else {
            return true;
        };
        if self.mmap_regions.len() >= MAX_MMAP_REGIONS {
            return false;
        }
        let offset_pages = (address - self.mmap_regions[index].virtual_address) / PAGE_SIZE;
        let mut tail = self.mmap_regions[index].clone();
        tail.virtual_address = address;
        tail.page_count = self.mmap_regions[index].page_count - offset_pages;
        if tail.lazy {
            tail.pages = self.mmap_regions[index].take_pages_from(offset_pages as u32);
            tail.charged_base = self.mmap_regions[index].take_charged_from(offset_pages as u32);
            // The object keeps the original offsets; the tail's page 0 is
            // `offset_pages` further into it.
            tail.base_bias = tail.base_bias.saturating_add(offset_pages as u32);
            // A file-backed region reads page `n` at `file_offset + n * PAGE`.
            // The tail's page 0 is `offset_pages` further into the file.
            if let Some((_, file_offset)) = tail.file.as_mut() {
                *file_offset += offset_pages * PAGE_SIZE;
            }
        } else if tail.frames.is_empty() {
            tail.physical_start =
                self.mmap_regions[index].physical_start + offset_pages * PAGE_SIZE;
            tail.cow_pages = self.mmap_regions[index].take_cow_from(offset_pages as u32);
        } else {
            tail.frames = tail.frames.split_off(offset_pages);
            self.mmap_regions[index].frames.truncate(offset_pages);
        }
        self.mmap_regions[index].page_count = offset_pages;
        self.mmap_regions.insert(index + 1, tail);
        true
    }

    pub(super) fn release_mutexes(&mut self) -> Vec<u64> {
        let mut wake = Vec::new();
        for state in self.owned_mutexes.drain(..) {
            if let Some(waiter) = unsafe { mutex::release_owner(state, self.id) } {
                wake.push(waiter);
            }
        }
        wake
    }

    pub(super) fn release_stack(&mut self) {
        if self.resources_released {
            return;
        }
        if !kernel_stack::free(self.stack.start) {
            console::write_str("STACK: kernel stack release refused for 0x");
            console::write_hex_u64(self.stack.start as u64);
            console::write_str(" - leaked\r\n");
        }
        // A page broken out of the stack by COW is an extra frame; the base
        // run still owns its original page.
        for (_, (page, generation)) in core::mem::take(&mut self.user_stack_cow) {
            if !frame_allocator::free_page_tagged(page, generation) {
                console::write_str("STACK: COW page release refused for 0x");
                console::write_hex_u64(page as u64);
                console::write_str(" - leaked\r\n");
            }
        }
        if !self.user_stack.is_empty()
            && !frame_allocator::free_contiguous_pages_tagged(
                self.user_stack.start,
                TASK_USER_STACK_PAGES,
                self.user_stack_generation,
            )
        {
            console::write_str("STACK: user stack release refused for 0x");
            console::write_hex_u64(self.user_stack.start as u64);
            console::write_str(" - leaked\r\n");
        }
    }

    /// Tears the task's address space down. `dma_revokes` carries the revoke
    /// results collected in `reap_dead_tasks` (before any teardown): a range
    /// is released only when its scan proved `safe_to_free`; otherwise the
    /// frames are deliberately leaked (see `DMA_LEAKED_FRAMES`) rather than
    /// handed back while a foreign mapping might still reference them.
    ///
    /// Quiescence precondition: `safe_to_free` is a CPU-mapping proof. It does
    /// not prove that the device stopped DMA. The kernel therefore hands a
    /// provably-unmapped range to the DMA quarantine (see
    /// [`DMA_QUARANTINE_EPOCHS`]) instead of freeing it at once, which gives
    /// an armed queue a bounded drain window; a driver that owns a device must
    /// still stop the queue (or reset it and observe completion) before it
    /// exits, and a full quarantine falls back to the leak policy.
    ///
    /// Guarded by `resources_released`/`ttbr0`: a zombie has already run this
    /// once, and calling it again with `ttbr0 == 0` would dereference zero.
    pub(super) fn release_space(&mut self, dma_revokes: &[(usize, usize, mmu::RevokeResult)]) {
        if !self.owns_space || self.resources_released || self.ttbr0 == 0 {
            return;
        }
        // Take ownership so the release logic has exactly one source of truth
        // and can also be reused by `execve` for a superseded address space.
        let resources = SpaceResources {
            ttbr0: self.ttbr0,
            space_token: self.space_token,
            private_page: self.private_page,
            private_page_generation: self.private_page_generation,
            mmap_regions: core::mem::take(&mut self.mmap_regions),
            heap_pages: core::mem::take(&mut self.heap_pages),
            dma_pages: core::mem::take(&mut self.dma_pages),
            user_image: self.user_image.take(),
            #[cfg(feature = "linux-abi")]
            linux_image: self.linux_image.take(),
        };
        self.signal_trampoline = None;
        release_space_resources(&resources, dma_revokes);
    }

    /// Drops the last executable-resource references after teardown. The
    /// zombie keeps only what `wait` needs (PID, PPID, exit status); clearing
    /// the fields makes a second teardown a no-op (see the guards above).
    pub(super) fn clear_resources(&mut self) {
        self.stack = MemoryRegion::new(0, 0);
        self.user_stack = MemoryRegion::new(0, 0);
        self.user_stack_generation = 0;
        self.user_stack_cow.clear();
        self.private_page = 0;
        self.private_page_generation = 0;
        self.space_token = TableToken::empty();
        self.ttbr0 = 0;
        self.user_image = None;
        self.linux_image = None;
        self.heap_pages.clear();
        self.dma_pages.clear();
        self.mmap_regions.clear();
        self.mmap_bytes = 0;
        // The ledger is only meaningful while the task can allocate; a zombie
        // keeps metadata only, so drop the stale charge with the resources.
        self.mem_frames = 0;
        self.arguments = Vec::new();
        self.argv.clear();
        self.envp.clear();
        self.cwd = String::from("/");
        self.resume_state = None;
        self.waiting_on = None;
        self.context = TaskContext::zero();
        self.fp = smp::FpState::zero();
        self.resources_released = true;
    }
}
