# Denial WM on WerewolfOS

> Status: IMPLEMENTED (QEMU) — the stock engine scans out a 1280x832 frame
> (2.32-2.36% non-black) and injected input changes the UI (381 px). Remaining:
> frame pacing, screencopy and the seat fd-broker for apps.
> Denial is a standalone Wayland compositor project (denialwm/denial), not a
> theme or a shell over another compositor, and is unrelated to Phosh.

## Upstream sync (2026-12-05)

`build/denial-git` was updated from v0.6.11 (`b6e03a69`) to v0.6.13
(`d3b7e65b`, 25 commits). What changed for this port:

- **Engine ABI is now `3.47.5.denial3`** (per-output frames and scene-change
  reports). A Flutter bundle built against the previous engine is rejected;
  the shell must be rebuilt with the matching denial engine and SDK.
- **Direct scanout is on by default.** It probes overlay/primary planes,
  `IN_FORMATS` and `TEST_ONLY` commits. Silver's KMS path currently exposes
  only the primary plane, so the boot-session scripts set
  `DENIAL_PLANES=off` and compose every frame. `observe` is the next step
  once the plane contract is implemented; failures are also supposed to
  degrade to composition on their own.
- **Settings and Welcome moved to GPUI/Vulkan**, replacing the Flutter
  Settings app. They are not needed for the first shell frame; the image also
  needs the Vulkan loader only for Settings.
- New `frame-demand` crate and reworked refresh-rate switching
  (no-modeset rate changes for fullscreen content). Our one-CRTC KMS path
  ignores it until the output scheduler can query seamless rates.
- The local iOS 6 palette (`ShellColorScheme.ios6`) was re-applied on top of
  the new tree; it is the only local modification.

## What Denial is

deniald is a Wayland compositor (Smithay) with an **embedded Flutter engine**
for its UI. The UI is an AOT Dart bundle (`libapp.so`) driven by the
engine's threads; the compositor side is Rust. Denial ships its own Flutter
engine fork (denialwm/flutter, branch `denial/3.47.5`).

## How it talks to Silver

```
deniald (Linux task, glibc)
 ├─ Smithay DRM backend ──► kernel DRM/KMS (drm.rs, virtio-gpu)
 │    atomic commits, fencing props, syncobjs, dumb buffers
 ├─ EGL/GLES ──► Mesa llvmpipe ──► GBM ──► kernel udmabuf + DMA-BUF sync files
 ├─ Wayland frontend (wayland-1) ──► kernel AF_UNIX + SCM_RIGHTS
 ├─ libseat/seatd ──► kernel AF_UNIX listener
 ├─ Flutter engine threads ──► clone/futex/epoll/timerfd semantics
 └─ evdev/libinput ──► /dev/input (not wired yet, PLANNED)
```

Kernel UAPI implemented for this stack (all IMPLEMENTED, verified by
deniald reaching each stage):

- DRM modesetting + atomic commits (TEST_ONLY and real), plane
  IN_FENCE_FD / CRTC OUT_FENCE_PTR properties, page-flip events, syncobj
  family, DRM_CAP_SYNCOBJ.
- udmabuf controller: UDMABUF_CREATE over memfds (modern ioctl number),
  DMA_BUF_IOCTL_EXPORT_SYNC_FILE (signalled eventfd-backed fence fds) —
  the chain llvmpipe needs for EGL_ANDROID_native_fence_sync.
- glibc-level compatibility: ENOTTY/EBADF isatty semantics, STATX_MNT_ID +
  fdinfo, signalfd, logind-absent paths (a libsystemd shim is staged into
  the image; see DESIGN_DECISIONS.md).

## Boot path

`tools/build_glibc_denial.py` stages one SFS image with the Alpine boot
chain, the Debian arm64 glibc runtime, the denial release packages and the
engine; `boot-session` runs seatd, then
`deniald --flutter-bundle /usr/lib/denial/flutter --wayland --no-xwayland
--software-rendering`. Software rendering (llvmpipe, LP_NUM_THREADS=1) is
deliberate for QEMU; the same UAPI path serves real GPUs later.

## Current stop (see STATUS.md)

The engine session starts (display/raster/io threads alive, idle in futex
waits) but the first frame is not produced: no DRM atomic commit is issued
after engine start, and scanout buffers stay black. The external
`/sfs/wl-client` probe now completes the Wayland registry handshake and
receives the global list, but deniald then stops dispatching it: the event
loop spins level-triggered on the listener and client sockets without reading
the follow-up bind/shm-pool messages. This dispatch livelock is the current
suspect for the missing frame clock.

## 0.6.14 bring-up findings (2026-12-06)

The 0.6.14 image now runs the **unmodified** Flutter engine: DRM/KMS, EGL
(llvmpipe), atomic TEST_ONLY, output pools, ICU, the engine threads and the
frame scheduler all start. The first real frame is on scanout.

The earlier ICU abort (`U_INVALID_FORMAT_ERROR`) was a kernel address-space
bug, not bad data and not the engine:

- The generic `mmap` window contains `USER_MMIO_VA` (`0x8000_0000`), but
  device/DMA mappings live outside `mmap_regions`. First-fit placed
  `icudtl.dat` at `0x801D_1000`, directly on a scanout PTE, so ICU read
  `ff000000…` framebuffer pixels.
- `mmap_place` then moved the cursor backwards when a region ended below the
  requested window, so the new "place above the MMIO window" call landed back
  inside it.

Both are fixed in `kernel/mach/scheduler/task.rs` and `src/lib.rs`; the loader
now maps `icudtl.dat` at `0x8121_0000` and ICU accepts it. `SYS_PRINT`/file
reads of the same file were always correct, which is why `test-icu` and
`icuprobe` passed while the engine failed.

Evidence: stock engine boot log reaches
`started Rust Flutter embedder …`, `shell animation start`, and a QEMU
`screendump` at 1280x832 has 25 094 non-black pixels (2.36%) and 928 colours
(`docs/denial-first-frame.png`). No engine patch is shipped or needed anymore.

Input is wired end to end: with `virtio-keyboard-pci` + `virtio-tablet-pci`,
deniald opens `event0`/`event1`, and injecting digits plus an upward swipe
after the libinput backend is up (about 30 s after the frame marker) changes a
24x28 region at the bottom centre of the screenshot (381 pixels). The same
Denial image passes the standalone evdev probe (`input ok`), so QEMU injection
and the kernel input path are both proven; longer swipe/key sequences are the
next UI test.

The devices are seat-gated (`CAP_SEAT`): `card0`, the input event nodes,
`/dev/gpufb` and `/dev/ivshmem` only open for a bundle whose manifest says
`seat=1`. The Denial image builder writes that manifest for `seatd`,
`deniald` and the `drmopen` diagnostic; apps receive device fds over
`SCM_RIGHTS` instead, and `renderD128` stays open to every client. With the
gate on, Denial still scans out the same frame and input still reaches the UI;
without the manifest the evdev probe reports `event0 missing`.

Package note: the aarch64 0.6.14 engine tarball ships an `icudtl.dat` whose
SHA-256 differs from its own manifest (`325a8606…`); the x86_64 package from
the same release carries the manifest-correct file. The image builder uses the
verified copy, but the ICU failure was the kernel mapping bug above.

## Layers Denial brings to the table

| Layer | Role |
|---|---|
| Wayland frontend | clients, surfaces, buffers via shm/dmabuf |
| Compositor core | scene graph, output topology, damage |
| Flutter runtime | engine host, platform channels, texture registry |
| Authentication | PAM/logind-absent fallbacks, lock screen |
| Portals/services | portal IPC, notification server, settings |

These run as part of deniald; WerewolfOS treats Denial as a regular Linux desktop stack.

## 2026-12-08 — crosvm/Gunyah (Lenovo Y700) bring-up status

Canonical detail: `silver-kernel-hist/docs/denial-bringup-2026-12-08.md` and
`silver-kernel-hist/docs/block-fix-2026-12-08.md`. This is the cross-project
summary.

### virtio-blk
- `CNTFRQ_EL0` is **0 under Gunyah**. All deadline math must use
  `timer::counter_hz()` (19.2 MHz fallback); reading the register directly
  made every request time out on its first poll.
- The used-ring index is **not reliably visible** to the guest. Completion is
  the DMA'd per-descriptor-triplet status byte, polled with a 200 ms counter
  deadline.
- Per-poll `dc ivac` was removed (the shared guest-RAM blob is assumed
  coherent); one data invalidate remains on successful reads.
- Request errors **fail-stop**: an in-place device reset can block on an MMIO
  read with IRQs disabled. The `DEVICE_LOCK` spin is bounded.
- `MAX_SECTORS = 128` (64 KiB batching).

### Denial on the Y700
- `WerewolfOS.img` boots to `WEREWOLF: starting Denial session...` in seconds;
  the kernel colour-bar test pattern is visible over VNC.
- The Linux init image load then stalls intermittently, and some boots take an
  EL1 instruction abort at `exception_vectors+0x200`
  (ESR `0x8600000x`; one captured frame: task 2, SPSR EL1h with DAIF masked,
  empty argv). This is not yet a userspace-only failure.
- **No first Denial frame in the Y700 crosvm/Gunyah path.** QEMU has a
  separate lock-screen capture (2026-12-09); the device init-load stall and
  instruction abort remain unresolved.

### Host safety
- Do **not** read the crosvm guest memfd (`/proc/<pid>/fd/6`): every session
  that did ended with a tablet hard reset.
- One VM start per boot. Reboot to clear Gunyah label leaks, then
  `insmod gunyah-kvcalloc-gki-6.1.ko` and `gunyah-host-share-gki-6.1.ko`,
  `ulimit -l unlimited`, `DROIDVM_SHIM_PARCEL_MB=512`.
- Never combine `--pmem` with `--block` on the same image.


## 2026-12-09 — QEMU first-frame recheck

A fresh `-snapshot` run reached `shell animation start` and produced the
1280x832 Denial lock screen (`Welcome back / enter your password to unlock`).
The frame contains visible rendered content and confirms Flutter/Denial
scanout in QEMU. The bundled keyboard and tablet devices enumerated, but the
probe's injected key and upward swipe changed no pixels in this run. Input is
therefore **not confirmed by this recheck**; earlier successful input evidence
above remains a separate run and must not be conflated with this capture.

The artifact and serial log are retained under
`build/denial/audit-20261209/`. This proves a lock-screen frame only: password
entry, unlock, and the post-unlock home screen remain unverified. It is a QEMU
result, not a physical Y700 result; the crosvm/Gunyah init-load stall remains
separate and unresolved.
