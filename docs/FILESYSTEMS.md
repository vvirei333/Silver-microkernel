# Filesystems

> Status markers follow [STATUS.md](STATUS.md).

## SFS — Silver File System — IMPLEMENTED

SFS is the native, deliberately simple filesystem of the kernel.

- **Format** (`sfs.rs`, `sfs_format.rs`): superblock, inode/bitmap/data
  regions, fixed 512-byte block addressing, single/double/triple indirect
  blocks, symlinks and hardlink-style duplicates supported by the injector.
- **Kernel side**: streaming read-write mount at boot from the selected block
  device, a bounded read cache (`cache.rs`, `cache_policy.rs`), and in-place
  metadata updates through the same cache. A block backend is required for
  writes; `/tmp` is a separate writable scratch tree.
- **Host side** (`scripts/`): `make_sfs.py` creates images;
  `sfs_inject.py` writes/unpacks trees into images (used by every image
  builder); `sfs_fsck.py` validates structure; `sfs_resize.py` grows
  images.
- **Verification**: kernel VFS self-test at boot; fsck on every image the
  builders produce.

Properties and limits: no journaling, no crash recovery guarantees, no
permissions model beyond the kernel's mount policy, files bounded by the
indirect-block tree (multi-GiB images verified). crash consistency is
PLANNED (not designed yet).

## RamFs / scratch tree — PARTIALLY IMPLEMENTED

Linux tasks expect a writable `/tmp`. The kernel serves writes to the
scratch subtree through in-kernel buffers instead of a separate in-memory
filesystem type. There is no standalone RamFs implementation; if a real
RamFs is needed (e.g. for `/run`), it is PLANNED.

## Synthetic trees — IMPLEMENTED

These are kernel-served, not stored on disk:

| Tree | Contents |
|---|---|
| `/proc` | per-task fdinfo, self/maps, self/environ, cpuinfo, sys/kernel/osrelease (subset used by glibc/GLib) |
| `/sys` | DRM device descriptions (vendor, render/card nodes) — subset needed by libdrm/Mesa |
| `/dev` | console, null, zero, full, urandom/random, tty*, dri/card0 + renderD128 (+ by-path aliases), udmabuf, ivshmem, gpufb, input (empty today) |
| `/dev/shm` | POSIX shm named objects backed by shared memfds |

## Linux view

Linux tasks see the SFS root as `/` (the kernel maps user paths onto the
mount). Alpine (boot chain) and Debian trixie (glibc runtime) trees are
staged into one SFS image by `tools/build_glibc_legacy.py`; the layout is a
normal Linux rootfs with `/lib/ld-linux-aarch64.so.1` wired to the Debian
loader.

## block devices — IMPLEMENTED (device side)

`block` owns one synchronous 512-byte device and SFS sits above it. `init`
prefers a DTB-described SDHCI controller, then a PCI SD host controller, then
virtio-blk when the tree has an ECAM host. QEMU's default boot still uses
virtio-blk; adding `-device sdhci-pci` plus a card exercises the same SDHCI
core as the board. In that QEMU setup a 64 MiB byte-addressed card (CSD v1)
and a 4 GiB block-addressed card (CSD v2) both mount SFS, sector reads and
writes use CMD17/CMD24, and a file created at the shell survives reboot.
The SDHCI path has not run on physical hardware. No partitioning. Writes are
**write-through**: the block cache
updates the image through the device on every create/write/remove, so a file
written at the shell survives a reboot (verified: `echo … > /sfs/keep.txt`,
reboot, `cat`, then `scripts/sfs_fsck.py` reports no cross-links and a
consistent bitmap). The image is the source of truth, not RAM.

What is still missing is **crash consistency**: bitmap, inode table and
directory blocks are read-modify-written in place without a journal, so an
interrupted multi-block operation (power loss mid-write) can leave an
inconsistent image. `scripts/sfs_fsck.py` is the offline check; a journal (or
copy-on-write block tree) is PLANNED.
