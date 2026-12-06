# Denial WM on WerewolfOS

> Status: PARTIALLY IMPLEMENTED — the stack boots and drives the kernel's
> graphics path; the first rendered desktop frame is the current milestone.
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

The 0.6.14 image reaches the Flutter engine: DRM/KMS, EGL (llvmpipe), atomic
TEST_ONLY, output pools and the engine threads all start. The engine then
aborts at `fml::icu_util.cc` because `udata_setCommonData` returns non-zero.

Evidence collected so far:

- The file is present, complete and readable: `/sfs/test-icu` and
  `/sfs/icuprobe` map `/usr/lib/denial/flutter/data/icudtl.dat` through both
  raw syscalls and glibc, fault every page, and read the correct ICU header
  (`9000da27... CmnD`, formatVersion 1). A fixed-address mapping at
  `0x801D1000` reads the same bytes, so this is not a high-VA page-table bug.
- The kernel logs the faulting page content (`LAZY icudtl p0=9000DA2714000000`)
  while deniald maps the file: the address space really holds the right page.
- ICU on the host accepts the same bytes
  (`udata_setCommonData` returns `U_ZERO_ERROR`).
- The aarch64 0.6.14 engine package ships an `icudtl.dat` whose SHA-256
  (`9f48c7...`) does not match its own `manifest.json` (`325a8606...`); the
  x86_64 package from the same release carries the manifest-correct file
  (`864880` bytes). Substituting it does **not** change the in-guest failure.
- A diagnostic binary patch that makes the `IsValid` check succeed (without
  changing any data) lets the engine start and the frame scheduler begin
  (`shell animation start ... waits=20`). Frames are still not presented, and
  later deniald threads hit null pointers, so the ICU rejection is a separate
  engine-side question, not the only remaining blocker.

Do not ship the patched engine. It is a local probe to keep the graphics path
measurable while the real `udata_setCommonData` error code is obtained (the
engine is stripped; the call sits in `ICUContext::SetupICU`, and the next step
is to read `UErrorCode` at `0x44e3f8` in the 0.6.14 aarch64 build).

### First frame observed (diagnostic build)

With that bypass in place, a QEMU `screendump` at the `shell animation start`
marker contains real UI, not a black buffer (`docs/denial-first-frame.png`):

- 1280x832 PPM, 1 064 960 pixels, 24 106 non-black (2.26%), 922 unique colors;
- dominant UI colors `f7f7f8` (light text), `6b3f73` (purple shell), `1e2228`;
- content occupies x 217..1245, y 24..532, with clock/label shapes at the top
  left and a right-hand status block.

So KMS scanout, EGL/llvmpipe and the Flutter scene are connected end to end.
The remaining work is making the unmodified engine pass ICU and then wiring
input; `presented=` in the frame-scheduler log stays empty even while the
captured frame is correct, so that field is not proof of a missing frame.

## Layers Denial brings to the table

| Layer | Role |
|---|---|
| Wayland frontend | clients, surfaces, buffers via shm/dmabuf |
| Compositor core | scene graph, output topology, damage |
| Flutter runtime | engine host, platform channels, texture registry |
| Authentication | PAM/logind-absent fallbacks, lock screen |
| Portals/services | portal IPC, notification server, settings |

These run as part of deniald; WerewolfOS treats Denial exactly like any
other Linux desktop stack — no special kernel knowledge.
