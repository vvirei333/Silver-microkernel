# SFS1 stabilization -> SFS2

## Why

SFS1 is the read-mostly on-disk filesystem the kernel boots from. The current
failures are below SFS1 (virtio-blk request completion) but they expose the
places where SFS1 has no recovery story:

- `verify_image` is skipped on crosvm because a full scan through polled
  virtio-blk takes hours. A corrupt image therefore boots until it faults.
- A single stalled block request used to set a global `STALLED` flag and make
  every later read fail for the rest of the boot.
- The block cache is a 512-entry direct-mapped cache. Correct, but metadata is
  evicted by sequential file data, so an exec read re-reads metadata often.
- Reads re-resolve the whole path per `read_at` call.

## SFS1 stabilization work

1. **Self-healing block layer.** On a request timeout, reset the virtio-blk
   device, rebuild the queue and retry the request once. Never leave the
   filesystem permanently read-only because of one lost doorbell.
2. **Bounded waits.** Completion is detected from the virtio status byte
   (always DMA'd) instead of the used index (sometimes not visible under
   Gunyah), with a periodic doorbell re-kick and a short timeout.
3. **Metadata-first verification.** On mount, verify the superblock, inode
   table and bitmap (fast: tens of blocks) on every platform. Full data
   verification stays an explicit `fsck` operation, not a boot requirement.
4. **Error accounting.** Count block recoveries and SFS read failures; expose
   them via `sfsinfo`/`dmesg` so a flaky transport is visible instead of
   silently slow.
5. **Cache policy.** Keep the direct-mapped cache low-memory, but let metadata
   blocks win over data: metadata reads use a small reserved partition of the
   cache, or hash to a separate slot range.
6. **Read handles.** A `Reader` that remembers the last inode and block list
   removes repeated path resolution during one file load (the Linux ELF
   loader is the main caller).

## SFS2 (future)

SFS2 is a new on-disk format, versioned so SFS1 images still mount read-only.

- **4 KiB blocks / extents.** Fewer virtio requests per file, no indirect
  pointer chains for multi-megabyte binaries.
- **Checksummed metadata.** CRC32C per metadata block and per inode, with a
  generation number, so corruption is detected at read time.
- **Copy-on-write + shadow superblock.** An update is a new tree published by
  one block write; a crash yields either the old or the new tree, never a mix.
- **Atomic directory operations.** A rename replaces a directory entry and is
  committed by the same shadow root, matching POSIX expectation.
- **Inline small files and symlink targets** to keep tiny files in the inode.
- **Content-addressed package store** above the filesystem (Redox-style):
  packages are immutable roots keyed by hash, and `/sfs/apps/<name>` is a
  symlink into the store. Rollback is a root pointer swap.
- **Launch cache** (iOS dyld shared cache / XNU prebinding): the boot
  preloader maps the init executable and shared libraries once; every later
  launch reuses the mapped pages instead of streaming from virtio-blk.

The migration is one-way and explicit: SFS2 mounts SFS1 read-only, never
rewrites it in place.
