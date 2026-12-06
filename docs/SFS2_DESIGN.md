# SFS2: integrity and snapshots

SFS2 should take the useful storage ideas from ZFS and Btrfs while staying
small enough for WerewolfOS to boot, inspect and recover. The target is a
transactional filesystem with bounded memory use, an offline image builder and
a read-only recovery path. It is not a plan to copy either filesystem's code
or on-disk format.

## First principles

- Keep SFS1 readable. New images identify their format and version explicitly;
  never reinterpret an SFS1 reserved field as SFS2 metadata.
- Preserve the current RAM/SFS boot path. The kernel can mount a SFS2 image
  read-only before it supports writes, snapshots or UFS.
- Use fixed-size blocks and checked arithmetic. Every tree height, extent,
  allocation and checksum range has a strict limit.
- Prefer simple recovery over clever repair. A failed checksum is reported
  with the affected object and block; recovery mounts the last valid root
  read-only.
- Keep user data checksums optional per file or extent. Metadata checksums
  are mandatory in SFS2.

## Feature sequence

### SFS2.0 — Format envelope and integrity

Add redundant superblock copies with generation numbers, UUID, feature bits,
block size, bounded root pointers and checksums. Add a checksum to each
metadata block and data extent. Mount validates the envelope, roots and
metadata checksums before publishing the filesystem. The offline formatter
and verifier become the reference implementations.

### SFS2.1 — Copy-on-write metadata tree

Store directory entries, inode attributes and extents in checksummed,
copy-on-write B+ trees. A mutation writes new leaf and ancestor blocks, then
atomically publishes a new root in the inactive superblock slot. The previous
root remains valid until the new generation is durable. This avoids an
in-place journal replay path and makes interruption recovery deterministic.

### SFS2.2 — Snapshots and rollback

A snapshot is a named reference to an immutable filesystem root plus a
generation and timestamp. Creating or switching roots is metadata-only.
Reclaim blocks only when no live root or snapshot references them. Add explicit
snapshot quotas and a read-only mount option before exposing deletion or
automatic pruning.

### SFS2.3 — Reflink and scrub

Add shared extents for clone/reflink, then optional content deduplication as an
offline tool. A scrub walks every reachable root, checks checksums and
reference counts, and produces a report without modifying data by default.
Repair is a separate explicit operation and initially only chooses a second
verified copy when redundancy exists.

### SFS2.4 — Bounded writes on device storage

After RAM images and read-only UFS access are proven, add writes to a dedicated
scratch target. Test power loss at each metadata publication boundary, corrupt
checksums, exhausted space and rollback. Do not direct SFS2 writes at Android
partitions.

## Proposed metadata block

Each tree node carries a magic, format version, level, item count, generation,
self block number, owner/root identifier and checksum. Children are immutable
once referenced by a published root. Leaf records use explicit little-endian
fields and length bounds; unknown mandatory feature bits fail the mount.

## Validation ladder

1. Round-trip and corruption tests for the host formatter/verifier.
2. Read-only mount of SFS1 and SFS2 images in QEMU; verify lookup, file reads,
   directory iteration and memory bounds.
3. Inject interruption after each SFS2 write and confirm mount selects either
   the old complete root or the new complete root.
4. Snapshot/reflink reference-count and reclaim tests under concurrent readers.
5. Read-only UFS discovery on Redmi, then scratch-only writes after a measured
   device map and recovery image exist.

## Commit protocol (SFS2.1)

The point of copy-on-write metadata is a single, explicit publication point.
The protocol below is normative; a write path that publishes earlier is a bug
even if the resulting tree looks consistent in RAM.

Definitions:

- Two superblock slots, `A` and `B`, each with `generation`, a checksum over
  the slot body, geometry, feature bits and one root pointer plus its level.
- Every metadata block carries `{magic, version, generation, self_block,
  owner_root, level, item_count}` and a checksum over the whole block.
- `data_block_start` and the metadata watermark are part of the validated
  geometry (see `superblock()` and `sfs_fsck.py`).

Ordered write steps:

1. **Reserve, do not reuse.** Pick free blocks from the allocation watermark
   forward. A block that is reachable from either superblock slot or from a
   snapshot is never a candidate, even if its on-disk bitmap bit is clear.
2. **Write data and leaves.** Write new data extents and new leaf nodes.
   Checksums are computed before the write. Issue a device flush/barrier.
3. **Write interior nodes bottom-up.** Each node points only at blocks written
   in an earlier step of this commit. Issue a barrier after the last interior
   node.
4. **Publish the root.** Write the inactive superblock slot with
   `generation + 1`, the new root pointer/level, and the new allocation
   watermark, then issue a final barrier. This single sector is the commit
   point: before it lands, the previous generation is the filesystem; after it
   is durable, the new generation is.
5. **Reclaim later.** Free blocks that are unreachable from any live root or
   snapshot only after step 4 is durable. Reclaim is not part of the commit and
   may be repeated safely.

The in-memory root is switched only after step 4 returns success. A failed
barrier before step 4 abandons the new tree and leaves the old root current.

## Recovery algorithm

Mount never "repairs" by guessing. It validates and selects:

1. Read both superblock slots. Reject a slot whose magic, version, geometry,
   feature mask or slot checksum is invalid.
2. Of the valid slots, walk each root with a bounded traversal: root level,
   child block ranges inside the data area, per-block checksum, and no cycles
   or overlapping children. The newest root that passes the whole walk wins.
3. If the newest root fails, fall back to the older slot only when its walk
   succeeds. Never mount a newer generation with a failed checksum.
4. Rebuild the free list by marking every block reachable from every live root
   and snapshot. On-disk free counters are advisory after an unclean shutdown.
5. A block is torn if its checksum fails. Report `(root, level, block)` and
   continue the walk only if the parent has another verified copy; otherwise
   the generation is rejected.

Cross-generation invariants:

- No block referenced by a published root is handed out again.
- Every referenced metadata block checksum matches its recorded generation.
- Allocation watermarks and generation numbers are monotonic and 64-bit.
- There is at most one writer; readers hold an epoch so reclaim cannot free a
  block a reader is walking.

## Crash-injection ladder

Each boundary gets a test that interrupts the write path (host simulator or
QEMU block device) and asserts the mount result:

| Interrupt after | Required result |
|---|---|
| data writes, before leaves | old root mounts; new blocks are garbage but unreferenced |
| leaves, before interiors | old root mounts; no reachable torn block |
| interiors, before superblock | old root mounts; no reachable torn block |
| partial superblock sector | old root mounts; partial slot rejected by checksum |
| full superblock, before reclaim | new root mounts; old-generation blocks stay allocated |
| reclaim in progress | new root mounts; free-list rebuild recovers missing bits |

Every case must also assert: no block double-allocated, no reachable block
lost, and a repeated mount is byte-identical in its selected generation.

## Current SFS1 boundary

SFS1 is a flat superblock + bitmap + inode table + block-pointer format with
512-byte blocks. It updates metadata in place, so it is not crash-consistent;
the SFS2 commit protocol above is the replacement, not an incremental patch.

SFS1 stays the boot/release format until SFS2.0 can mount existing images and
the host tools can verify both generations. SFS2 work must not block
RAM-rootfs, memory allocator or read-only storage milestones.

SFS1 parsing is still hardened against hostile images: the kernel, the host
model and `sfs_fsck.py` all verify that the bitmap and inode table do not
overlap and that `data_block_start` lies after both, so the allocator can
never hand out a metadata block as file data.
