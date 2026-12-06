# Roadmap

This is a plan, not a statement of completion. Every phase below is measured
against the code; see STATUS.md for the honest current state. No dates are
promised — the project advances when a milestone is verified, not on a
calendar.

## Phase 1 — Kernel Foundation — IMPLEMENTED (hardening ongoing)

Done and verified by boot self-tests (fail closed):

- AArch64 MMU with ASIDs, per-task address spaces, page-table registry.
- SMP scheduler (up to 8 PEs), IPI reschedule, work stealing.
- IPC channels, capability-based access, EL0 fault containment + teardown.
- Fail-closed policy layers (memory, IRQ, scheduling, cache, watchdog).
- Frame allocator with per-task ledgers; DMA windows and leases.
- GICv3/v2, timers, watchdog, UART consoles (PL011, GENI).
- Boot metrics, relocatable image, gdb stub (optional feature).

Open hardening items: crash-consistent SFS writes, and the driver-process
split for gpu/blk. The 2026-11-22 lazy-fill map failure was root-caused and
fixed in `6846e49`.

## Phase 2 — Native Console / IoT — IMPLEMENTED (core), gaps open

Done: silverd, Howl, Scout, net_server (DHCP/DNS/TCP/TLS), Unix toolbox,
dynamic ELF loader, SFS + fsck, bundles with integrity.

Done (2026-11-23): `bench` (cycle-accurate fast-path timings at EL0), atomic
console handoff for foreground commands, O(1) SFS block cache, allocation-free
SFS path walk, one backend lookup per `open` (`FileSystem::metadata`),
scheduler yield that resumes a runnable task instead of parking the CPU until
the next tick, `spawn`/`bg` with text arguments plus in-shell reaping, a shell
that blocks on its mailbox instead of polling, and atomic console lines.
Numbers in [STATUS.md](STATUS.md).

Done: `silverd` supervises its fixed five-service tree with bounded restart
backoff, dependency-aware pair restarts and zombie reaping.

Done (2026-11-23, release track 1.0.3): versioned release bundle
(`scripts/make_release.sh` -> `MANIFEST` + `SHA256SUMS` + tarball), a release
gate that boots the packaged artifacts (`scripts/release_smoke.py`), and
[docs/INSTALL.md](../docs/INSTALL.md) with the QEMU quickstart plus an honest
board status/port checklist. Raspberry Pi 4/5 are *not supported*: the
`Bcm2712` platform, tree-derived UART/GIC/timer bases, PSCI conduit and a
generic SDHCI block path exist in software, but no board serial log exists.
Persistence of SFS writes across a reboot is verified
(write -> reboot -> read -> `scripts/sfs_fsck.py` clean), so the remaining
filesystem gap is crash consistency, not persistence.

Open: in-OS package manager (PLANNED), a configurable service registry beyond
the fixed tree (PLANNED), real RamFs (PARTIALLY), crash-consistent SFS writes
(PLANNED).

## Phase 3 — Linux Compatibility — PARTIALLY IMPLEMENTED (active)

Done: ELF + shebang exec, clone/fork/exec/wait, mmap family with lazy
file-backed fills, fd tables + poll/epoll/timerfd/eventfd/signalfd, futex,
signals, AF_UNIX + SCM_RIGHTS, memfd/seals, procfs/sysfs subsets, DRM
atomic/syncobj/udmabuf UAPI, glibc + GLib + Mesa stacks verified.

Open: evdev input, errno sweeps, ioctl coverage gaps as they surface,
io_uring (not started). The MMU lazy-fill bug is fixed; no open MMU issue is
known.

## Phase 4 — Mobile Environment (Denial WM) — PARTIALLY IMPLEMENTED (current focus)

Done: image builders (Alpine + Debian arm64 staging), OpenRC boot chain,
seatd handoff, deniald boots through portal → Wayland frontend → GPU
transfer → engine session start.

Current: first rendered desktop frame. The external `/sfs/wl-client` now
completes the registry handshake and receives the global list; deniald then
stops dispatching the client and spins level-triggered on its sockets. Split
work:

1. Explain the post-handshake epoll/eventfd dispatch livelock.
2. Engine: Denial's KMS frame-clock wake path (why runner threads idle).
3. Verify an atomic commit for a client buffer, then the first frame.
4. Then: input (evdev `/dev/input` + udev glue for libinput), screen
   capture client, desktop services.

## Phase 5 — Beyond QEMU (later)

- Persistent writable SFS is done; devfs-style enumeration remains.
- Driver-process split for gpu/blk.
- First physical board target: **Raspberry Pi 5 (BCM2712)** — a console image
  needs only the debug UART, so the ladder is P0 boot log → P1 timer/GIC →
  P2 console userspace from RAM → P3 root filesystem on the board → P4 power.
  See [PI5.md](PI5.md). The P0–P3 software paths are in the tree; none has a
  board serial log, so no hardware milestone is claimed.
- Hardware bring-up resumes after the QEMU desktop milestone: the Redmi 10C
  (`fog`, SM6225) port is PARKED, its kernel-side platform support
  (`platform.rs`, `fog.rs`, GENI UART, simplefb) already merged behind
  feature flags. The Legion Y700 tablet target is abandoned.
- RISC-V: considered, not started, no claims.

## Redmi 10C hardware track — FT roadmap

The Redmi 10C (`rain`, SM6225) is now the active hardware validation target.
Its incremental device milestones and acceptance checks are tracked in
[`REDMI_FT_ROADMAP.md`](REDMI_FT_ROADMAP.md). The FT stages start with
repeatable RAM boot and reusable DT-based device discovery, continue through
touch and read-only SFS/rootfs, then WerewolfOS console and Denial, and end
with a recoverable stable device release. Persistent partition changes are
deferred until the earlier RAM milestones and recovery procedure are proven.

This changes the Redmi status above from parked to active bring-up; completion
claims remain tied to saved hardware evidence for each FT stage.

The shared product principles and long-term direction are summarized in
[`PROJECT_VISION.md`](PROJECT_VISION.md).

SFS development will keep the current SFS1 boot format compatible while
designing SFS2 around checksummed copy-on-write metadata, atomic root updates,
snapshots, reflinks and offline scrub. The staged design and validation ladder
are in [`SFS2_DESIGN.md`](SFS2_DESIGN.md); SFS2 writes remain later than the
RAM-rootfs and read-only device-storage milestones.

## Explicitly not on the roadmap

- Gaming/Steam compatibility: no plans this cycle.
- Any promise of device support, performance or compatibility that is not
  backed by a verified milestone.
