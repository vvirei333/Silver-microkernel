# Silver and WerewolfOS — project vision

## Direction

Silver and WerewolfOS are developed together toward an operating system that
is **safe, fast, and free software**. Silver remains a microkernel: keep the
mechanism small, isolate services and drivers, and make access explicit.
WerewolfOS supplies the native system, userspace, storage, and mobile
experience. The first full userspace target is an Android 16 personality in
EL0; the Linux ABI remains available for Debian/glibc stacks.

## Design references

- **XNU/Mach:** task and thread model, ports, virtual-memory objects, and the
  way processes share memory. Borrow architectural ideas; do not copy XNU code
  or treat downloaded iOS firmware as source.
- **ZFS and Btrfs:** use their useful filesystem ideas as design references
  for SFS2: checksummed metadata/data, copy-on-write updates, atomic root
  changes, snapshots, reflinks, and scrub. SFS2 remains a design until its
  on-disk format and recovery behavior are implemented and verified.
- **Other kernels and ports:** study public interfaces and behavior, then
  implement behind Silver's own capability, ownership, and license rules.

## What “safe, fast, free” means here

- **Safe:** memory and device ownership are explicit; failures stop before
  uncertain buffers or storage are reused; writes have bounded scope and a
  recovery path; unsupported behavior is reported instead of guessed.
- **Fast:** keep hot paths small, use asynchronous work where it helps, and
  measure process startup, memory faults, storage, rendering, and scheduling
  before choosing optimizations.
- **Free:** use an auditable, redistributable software stack with clear
  licenses; keep proprietary firmware artifacts out of the implementation.

## Development path

1. Boot the Android 16 personality to its launcher in QEMU, then move the same
   stack onto the tablet. Each target needs saved logs and visual evidence.
2. Use QEMU and RAM-only `fastboot boot` as repeatable test loops. The Redmi is
   an experimental stand; preserve a known recovery path and keep persistent
   storage writes behind explicit, verified milestones.
3. Grow the OS beyond a demo: reliable process and memory management, a native
   userspace, SFS/rootfs, device storage access, and reusable drivers.
4. Establish compatibility and recovery checks before calling a build stable
   or attempting a persistent installation.

The detailed hardware gates are in [REDMI_FT_ROADMAP.md](REDMI_FT_ROADMAP.md),
the memory/process architecture is in
[ARCHITECTURE_XNU_LAYOUT.md](ARCHITECTURE_XNU_LAYOUT.md), and the SFS2 format
plan is in [SFS2_DESIGN.md](SFS2_DESIGN.md). These documents distinguish
implemented behavior from goals and experiments.
