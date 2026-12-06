# Kernel security review — 2026-12-06

Scope: Silver microkernel attack surface reachable from EL0: syscall
dispatch, capabilities, Linux ABI (memory, fds, signals, sockets), DRM/input
ioctls, VFS/SFS, IPC, console and the boot/loader boundary. Read-only review
plus fixes for the issues marked **FIXED**.

Verification: `cargo test --lib` (290 tests), release build
`no_std,linux-abi,linux-abi-trace`, and the Denial/`disk.img` QEMU runs noted
per finding. This document does not claim a formal proof; it is a code review
with reproducible evidence.

## Findings

| ID | Severity | Status | Finding |
|---|---|---|---|
| K1 | High | **FIXED** | Generic `mmap` could be placed inside the MMIO/DMA window (device PTEs are not in `mmap_regions`); a file mapping then read scanout pixels instead of file data. `mmap_place` also let a region below `min_va` drag the cursor backwards, re-creating the overlap in the second window. |
| K2 | High | **FIXED** | DRM atomic commit had an unbounded `count_objs` loop and re-read the user property arrays between validation and apply (TOCTOU). |
| K3 | High | **FIXED** | `SYS_CONSOLE_SET` authorized on a spawn handle (CAP_ALL), so any task could spawn a helper and hand it the system console. |
| K4 | High | **OPEN** | Linux device nodes are world-open: `/dev/dri/card0`, `/dev/dri/renderD128`, `/dev/input/event*`, `/dev/gpufb`, `/dev/ivshmem`. Any Linux task can open them; DRM dumb/BO handles are card-global, so a client can map/scan out another client's buffers. This is keylogging, screen capture/injection and KMS takeover, not just a DoS. |
| K5 | Medium | **OPEN** | Linux console writes are not authorized: `write(1/2)` reaches the shared console for every task (`kd.write_user_output_shared`), so an app can spoof shell/kernel output. |
| K6 | Medium | **OPEN** | `linux_mount(tmpfs|ramfs)` does not require `CAP_MOUNT`; any task allowed to write a path (for example under `/tmp`) can change the global mount table. |
| K7 | Medium | **OPEN** | All Linux tasks run as uid 0 and share `/tmp`; apps can unlink/rename each other's sockets and state. The capability model is not projected into the Linux personality yet. |
| K8 | Low | **OPEN** | `SYS_TASK_LIST` exposes `program`/`argument` of every task to any native caller; no capability check. |
| K9 | Low | **PARTIAL** | Unhandled DRM ioctls return `u64::MAX`, which EL0 sees as `EPERM`; `DESTROYPROPBLOB` now returns `EINVAL` for a missing blob, but unknown requests still need an `ENOTTY` mapping. |
| K10 | Low | **OPEN** | Bundle verification reads the whole ELF (up to 8 MiB) into the kernel heap per spawn; 64 concurrent spawns can pressure the kernel allocator. |
| K11 | Medium | **PARTIAL** | `prctl(PR_SET_SECCOMP)` now returns `ENOSYS` and `GET_SECCOMP` reports disabled; `madvise` still returns success for `MADV_WIPEONFORK`/`MADV_DONTDUMP`, which it does not implement. |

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

## K4 — device node access control (open, highest priority)

`linux_fd::open` returns `Target::Drm`/`Input`/`GpuFb`/`Ivshmem` before the
SFS read-path check and without a capability check. Consequences:

- `/dev/input/event*`: read every keystroke/touch in the session.
- `/dev/gpufb`: map the scanout; read or overwrite the screen.
- `/dev/dri/card0`: KMS takeover; `dumb`/`BO` handles are global, so
  `MAP_DUMB`, `ADDFB`, `PRIME` and `VIRTGPU_MAP` can reference another
  client's buffer if the handle/PA is guessed or enumerated.
- `/dev/ivshmem`: host-shared display memory.

Proposed remediation (two layers):

1. Tag each DRM object with the creating thread group and reject
   MAP/ADDFB/PRIME/atomic use from another group; keep PRIME fds as the
   explicit sharing path.
2. Gate card0/input/gpufb/ivshmem opens on a seat/session capability (or the
   session manager passes the already-open fd via `SCM_RIGHTS`). Do not gate
   renderD128, which is the app-facing GPU node.

Both changes need a Denial regression run; do not land them without the
screendump check.

## K5 — shared console writes (open)

`write_user_output_shared` has no ownership check, unlike `SYS_PRINT`.
`Target::Console` is fd 0/1/2 for every Linux task. A real fix is a
per-session tty/console object with an owner and a write right; a short-term
mitigation is to allow writes only from the console owner or its active
console child. That would silence test binaries spawned by Howl unless the
handoff is modelled, so it is deliberately not wired yet.

## K6 — mount table (open)

`linux_mount` returns success for synthetic filesystems and mounts tmpfs/ramfs
after only a write-path check. `CAP_MOUNT` is the native rule; Linux should
check the same self-right for real mounts. Measure OpenRC first: if it mounts
tmpfs at `/run`, grant the capability to the init bundle or map that mount to
a synthetic no-op.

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

## K8–K10 — low

- `SYS_TASK_LIST` is a native observability API; require `CAP_MOUNT`/an admin
  bit or redact `argument` for unprivileged callers.
- Return `ENOTTY` for an unhandled DRM request and `EINVAL` for a missing
  blob instead of encoding both as `u64::MAX`.
- Bound concurrent bundle verification (for example a single 8 MiB scratch
  buffer) or hash the file in 64 KiB chunks instead of reading it whole.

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

1. K4 layer 1 (per-client DRM ownership) with the Denial frame regression.
2. K4 layer 2 (seat capability/gating) once seatd's fd path is modelled.
3. K5 console object, K6 mount capability, K7 per-app writable scope.
4. K8–K10 as cleanup.
