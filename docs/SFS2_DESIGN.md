# SFS2: integrity and snapshots

SFS2 should take the useful storage ideas from ZFS and Btrfs while staying
small enough for WerewolfOS to boot, inspect and recover. The target is a
transactional filesystem with bounded memory use, an offline image builder and
a read-only recovery path. It is not a plan to copy either filesystem's code
or on-disk format.

## First principles

- Keep SFS1 readable. New images identify their format and version explicitly;
  never reinterpret an SFS1 reserved field as SFS2 metadata.
- SFS2 implementation is gated on the PC milestone: the complete Alpine
  userspace and graphical desktop stack must boot on both the QEMU VM profile
  and the target x86 PC while using SFS1. Do not start a format migration to
  SFS2 to work around missing graphics, device, or Linux-personality support.
- Before opening the SFS2 gate, x86 SFS1 must support the existing format's
  complete read/write and directory semantics, including long names, symlinks,
  and direct/single/double/triple-indirect block trees. Existing images remain
  readable throughout the transition.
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

## Current SFS1 boundary

SFS1 is a flat superblock + bitmap + inode table + block-pointer format with
512-byte blocks. It remains the boot/release format through the PC Alpine and
graphics milestone. After that gate, SFS2.0 must mount existing images and the
host tools must verify both generations before SFS2 can replace SFS1 as the
release format. SFS2 work must not block RAM-rootfs, memory allocator or
read-only storage milestones.

Project sequencing gate: finish the full Alpine + graphics milestone on VM and
physical PC using SFS1 first. Only then begin SFS2.0 and preserve SFS1 image
mount/read compatibility as part of the SFS2 validation ladder.
