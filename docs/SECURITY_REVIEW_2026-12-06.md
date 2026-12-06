# Kernel security review — 2026-12-06

Scope: Silver microkernel attack surface reachable from EL0: syscall
dispatch, capabilities, Linux ABI (memory, fds, signals, sockets), DRM/input
ioctls, VFS/SFS, IPC, console and the boot/loader boundary. Read-only review
plus fixes for the issues marked **FIXED**.

2026-12-07 re-check: after reverting the write/truncate ownership extension
(K7 note above), the Denial frame+input regression passes again and `cargo
test --lib` is 291/291. Device-side work moved to the Redmi 10C; the Y700
fastboot session is wedged at the host transport and no new boot is claimed.

Verification: `cargo test --lib` (291 tests), release build
`no_std,linux-abi,linux-abi-trace`, and the Denial/`disk.img` QEMU runs noted
per finding. This document does not claim a formal proof; it is a code review
with reproducible evidence.

## Findings

| ID | Severity | Status | Finding |
|---|---|---|---|
| K1 | High | **FIXED** | Generic `mmap` could be placed inside the MMIO/DMA window (device PTEs are not in `mmap_regions`); a file mapping then read scanout pixels instead of file data. `mmap_place` also let a region below `min_va` drag the cursor backwards, re-creating the overlap in the second window. |
| K2 | High | **FIXED** | DRM atomic commit had an unbounded `count_objs` loop and re-read the user property arrays between validation and apply (TOCTOU). |
| K3 | High | **FIXED** | `SYS_CONSOLE_SET` authorized on a spawn handle (CAP_ALL), so any task could spawn a helper and hand it the system console. |
| K4 | High | **FIXED** | Device nodes are seat-gated: `/dev/dri/card0`, `/dev/input/event*`, `/dev/gpufb` and `/dev/ivshmem` open only for a bundle whose manifest says `seat=1`. DRM dumb buffers and GPU BOs also carry a thread-group owner, so a handle cannot be mapped or scanned out by another client. `renderD128` stays app-facing; apps receive device fds over the existing `SCM_RIGHTS` path. Syncobj handles remain global (minor). |
| K5 | Medium | **FIXED** | Console writes and `/dev/tty*` opens now require a console session. The session is granted by the foreground handoff, inherited by fork/threads and preserved by exec, so test/init output still works while an unrelated app cannot spoof the shell stream. |
| K6 | Medium | **FIXED** | `linux_mount(tmpfs|ramfs)` now requires a self `CAP_MOUNT`; synthetic `/proc`/`/sys`/... mounts remain no-ops. Denial still boots to a live frame with the check enabled. |
| K7 | Medium | **PARTIAL** | All Linux tasks still run as uid 0 and share `/tmp`, but destructive sharing is now ownership-checked: AF_UNIX pathname sockets, POSIX shm objects and RAM-VFS nodes record the creating thread group, and only that group (or `CAP_FS_WRITE`) may unlink, rename or delete them. A per-app `/tmp`, non-root uid and the writable `/sfs/etc` remain open. Write/truncate ownership was tried and reverted: deniald faulted when a shared `/tmp` file was created by a different process group. |
| K8 | Low | **FIXED** | `SYS_TASK_LIST` no longer exposes `argument` (per-instance roles/state hints) to callers without `CAP_POWER`. `id`/`state`/`program` stay available for driver discovery, which the shell, net server and Wolfser need. |
| K9 | Low | **PARTIAL** | Unknown DRM requests fall through to `ENOTTY`; a *recognised* request that fails validation still returns the `u64::MAX` sentinel, which EL0 sees as `EPERM` instead of `EINVAL`/`EFAULT`. Cosmetic errno mismatch, not a privilege boundary. |
| K10 | Low | **FIXED** | Bundle verification holds a global one-at-a-time gate and reads at most `LINUX_EXEC_LIMIT` (32 MiB), so concurrent spawns cannot each allocate a full verification buffer. A spawn that loses the race fails cleanly and can retry. |
| K11 | Medium | **PARTIAL** | `prctl(PR_SET_SECCOMP)` now returns `ENOSYS`, `GET_SECCOMP` reports disabled, and `madvise(MADV_DONTFORK|MADV_WIPEONFORK)` returns `ENOSYS` instead of pretending to protect child pages. `MADV_DONTDUMP` is still a no-op (the kernel has no core-dump path). |

## K1 — mmap vs MMIO/DMA window (fixed)

`USER_MMIO_VA = 0x8000_0000`, window size 16 MiB. The generic mmap window
`[0x40A0_0000, 0xF000_0000)` **contains** it. `map_drm_dumb`/`map_prime`/
`map_gpufb`/`map_ivshmem` map device frames through a separate allocator and do
not record the range in `mmap_regions`, so first-fit placed `icudtl.dat` at
`0x801D_1000` on top of a scanout PTE. The ICU format check read `ff000000…`
framebuffer pixels and returned `U_INVALID_FORMAT_ERROR`.

Two fixes in `kernel/mach/scheduler/task.rs` and `src/lib.rs`:

1. Generic `mmap`/`mremap`/`MAP_FIXED` refuse the window; non-fixed placement
   tries below the window, then above it.
2. `mmap_place` skips regions whose end is at or below the cursor. Without
   this, the "above" call (min `0x8100_0000`) saw a region ending at
   `0x801D_1000` and moved the cursor backwards into the avoided window.

Evidence: `MMAPPREP … below=0x0 above=0x801D1000` before the second fix;
`mmap_place_ignores_regions_below_min_va` host test after it. This also
removes an aliasing primitive between a user mapping and device/DMA memory.

## K2 — DRM atomic commit (fixed)

`atomic_commit` looped over `atomic.count_objs` (u32, user-controlled) and
re-read `count_props`/`props`/`prop_values` in a second pass. A task could:

- pass `count_objs = 0xffff_ffff` with zero properties and keep the kernel in
  the loop for minutes, or
- change a property between validation and apply, applying a value that was
  never validated.

The function now snapshots objects/counts/properties/values once (64 objects,
256 properties), validates the snapshot, and applies the same snapshot.
Regression covered by the normal DRM test path; the bounds are visible in
`kernel/platform/drm.rs`.

## K3 — console stealing (fixed)

`SYS_CONSOLE_SET` checked only that the passed handle had
`CAP_CONSOLE_GRANT`. Every spawn handle has `CAP_ALL`, so any task could spawn
a child and make it the console owner, then use `SYS_READ`/`SYS_LOG_DUMP`
(input snooping and kernel-log access). The syscall now also requires
`current_task_can_lend_console()` (owner or self-held grant), matching the
spawn-in-one handoff.

## K4 — device node access control (partially fixed)

`linux_fd::open` returns `Target::Drm`/`Input`/`GpuFb`/`Ivshmem` before the
SFS read-path check and without a capability check. Layer 1 is now in place:

- every `Dumb` and `Bo` records the creating thread group;
- MAP_DUMB, ADDFB/ADDFB2, SETCRTC, PAGE_FLIP, atomic FB_ID, VIRTGPU_MAP,
  EXECBUFFER, transfer, GEM/PRIME export and destroy check that owner;
- an explicit GEM flink/open or PRIME export marks the object shared so the
  receiver can use the handle it was given. Only the owner may destroy it.

This stops a client from mapping or scanning out another client's buffer by
guessing a handle.

Layer 2 is now the seat. A bundle manifest may carry `seat=1`; only such a
task may open the seat devices (card0, input events, gpufb, ivshmem):

- `CAP_SEAT` is a process bit, copied by fork and thread creation, and
  **re-derived from the bundle manifest on every exec**. Exec'ing a normal app
  drops it, so a compositor cannot hand device access to a child by `exec`.
- Apps still get the already-open descriptor over the existing `SCM_RIGHTS`
  path; possession of the fd is the authority, exactly like Linux.
- The Denial image builder writes `seat=1` for `seatd`, `deniald` and the
  `drmopen` diagnostic only.

Evidence: the same evdev probe prints `input: /dev/input/event0 missing` when
run from an image without the manifest and `input ok` with it; Denial still
reaches a 1280x832 frame and input still reaches its UI with the gate on.

Still open: syncobj handles are card-global, and the legacy `GEM_OPEN` by
flink name is global by design (any client that knows the name can import it;
modern stacks use PRIME). Neither lets a client read input or take over KMS
without an fd it was given.

## K5 — shared console writes (fixed)

`write_user_output_shared` had no ownership check, unlike `SYS_PRINT`.
`Target::Console` is fd 0/1/2 for every Linux task, so any task could inject
text into the shell stream.

Each task now carries `console_session`: set when it is spawned with the
foreground console handoff, inherited by fork and `CLONE_THREAD`, and preserved
by exec. `write(1/2)` and `open("/dev/tty*")` require it (the fd-table owner is
checked, so worker threads share the leader's session). Tests, init and
deniald still print because they descend from the foreground `linuxrun`;
an unrelated app spawned without the handoff gets `EPERM`/`EACCES`.

Verified by a full Denial boot: console logging, scanout and input all still
work, and `linuxrun` tests still print their markers.

## K6 — mount table (fixed)

`linux_mount` now requires a self `CAP_MOUNT` for tmpfs/ramfs/empty, matching
the native `SYS_MOUNT` rule; synthetic `/proc`, `/sys`, `devtmpfs`, ... stay
successful no-ops. Verified by a full Denial boot to a 1280x832 frame: OpenRC
tolerates the denied real mounts because the directories already exist.

## K7 — Linux identity and `/tmp` (open)

Every Linux task is uid/gid 0 (`linux_setuid` accepts only 0). `/tmp` is
shared and writable; apps can unlink each other's sockets, logs and state.
The fix is a per-bundle identity or a per-app writable subtree
(`fs_write_prefix` already exists for bundles) plus a private `/tmp` mapping.
This is a design task, not a one-line syscall change.

## K11 — ABI success lies

`dispatch` maps `SYS_PRCTL` to `0` and `madvise` to `0` for every option. A
process that calls `prctl(PR_SET_SECCOMP, …)` is told seccomp is installed;
`madvise(MADV_WIPEONFORK)` is told the child pages will be wiped. Neither is
true. Return `ENOSYS`/`EINVAL` for the options the kernel does not implement,
and only claim success for harmless metadata calls (`PR_SET_NAME`,
`PR_SET_DUMPABLE`, `PR_SET_PDEATHSIG`). This is an honesty fix, not a new
mechanism; it needs the Denial/glibc call sites checked first because some
libraries ignore the error and some abort.

## K7 — per-app identity and writable scope (partially fixed)

Every Linux task runs as uid 0 and the writable prefixes (`/tmp`,
`/sfs/run`, `/sfs/var`, `/sfs/etc`, `/sfs/tmp`) are global. A real fix needs
a manifest-declared app identity and a per-app writable namespace, which
changes the Wayland rendezvous (`XDG_RUNTIME_DIR`), so it is a design task.

The destructive part is closed without changing paths:

- a pathname `AF_UNIX` socket records the binding thread group; `unlink`
  removes it only for that group or a `CAP_FS_WRITE` task (the compositor's
  Wayland socket cannot be unlinked by an app);
- POSIX shm objects record their creator; `shm_unlink` requires the creator
  or `CAP_FS_WRITE`;
- RAM-VFS nodes record the creating thread group; `remove_file`,
  `remove_directory` and `rename` require the owner or `CAP_FS_WRITE`.

An attempt to extend the check to `create_file` (O_TRUNC), `write_at` and
`truncate` made deniald fault immediately (`0xEB150`) because Flutter/Denial
legitimately writes files created by a different process group under the
shared `/tmp`. It was reverted and the frame+input regression re-run
successfully.

Still open: `getuid` is 0 for every app, `/sfs/etc` is writable (root-equivalent
on this image), SFS has no per-file owner, and a shared `/tmp` file can still be
overwritten by path. Those need the identity/namespace work above.

## K8–K10 — low

- `SYS_TASK_LIST` is a native observability API; `argument` is now redacted
  for callers without `CAP_POWER`, while `id`/`state`/`program` remain for
  driver discovery.
- Map recognised-but-failed DRM requests to `EINVAL`/`EFAULT` instead of the
  `u64::MAX` sentinel (`EPERM`). Unknown requests already reach `ENOTTY`.
- Bundle verification now holds a single global gate; chunked hashing would
  remove even the one 32 MiB buffer.

## Verified-good areas

- `SIGKILL` cannot be ignored; `may_signal` has no ambient "any Linux task"
  rule (self, group, parent/child, CAP_KILL only).
- Signal return validates PSTATE (`M[4:0]` must be EL0t) and masks
  SS/IL/BTYPE/PAN; a crafted `rt_sigframe` cannot enter EL1.
- `SCM_RIGHTS` control length/offset arithmetic is checked and forward-only;
  descriptors carry kernel targets and rights, not raw numbers.
- IPC mailboxes are bounded (256 total, 64 per sender); `brk` is bounded to
  the heap window and charged before mapping; DMA grants are region-scoped;
  `map_phys` needs CAP_MMIO plus a range capability for foreign DMA.
- W^X is enforced at scheduler and MMU level; PAN is on; user copies use
  `ldtrb`/`sttrb` and page-walk validation.
- Capability grants only flow to self or a direct child, global rights only
  from a self-capability, and DMA-share rights cannot be delegated by a
  generic handle.

## Suggested order

1. K7: per-app writable scope/identity in the Linux personality (all Linux
   tasks are still uid 0 and share `/tmp`).
2. K9 cleanup: precise DRM errno mapping.
3. Then return to the device track (Y700 RAM-only boot).
