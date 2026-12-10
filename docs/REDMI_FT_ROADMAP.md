# WerewolfOS on Redmi 10C — FastTrack

This track brings the Silver kernel and WerewolfOS to the Redmi 10C (`rain`,
SM6225). Each FT release is a small, reproducible device milestone. A stage is
complete only when its acceptance checks pass on the phone and its evidence is
saved with the build. QEMU results remain useful but do not count as Redmi
hardware evidence.

## Working rules

- Boot new kernels and OS images with `fastboot boot` while possible. This loads
  into RAM and leaves Android partitions untouched.
- Keep the general kernel device-tree-driven. Board-specific values belong in
  explicit compatible data or logged fallback profiles, never in shared OS
  policy.
- Preserve the known-good Android boot and the exact inputs for every tested
  image. Record image hashes, device/slot, build features and results.
- Close one test loop at a time: build, boot, observe, collect logs, update the
  diagnosis, then build the next candidate.
- A persistent installation is a later milestone, after the boot chain,
  storage map, recovery path and rollback image are documented and checked.

## FT 0 — RAM boot baseline — IN PROGRESS

**Goal:** repeatably boot the Silver kernel from fastboot and return to Android.

**Current evidence:** Redmi 10C `rain` (`220333QNY`), bootloader reports
`unlocked: yes`, slot `a`. WerewolfOS 1.0.3 reaches Howl on the panel. The
diagnostic image's PSCI reset returns to Android. RAM-only image:
`redmi10c_poc/out/boot-reset-log.img`. The latest build hash is
`5128746b4f36899db428e24f82f4ee927b4200919f03bb98ddcb9e6babdd7c6d`; it was
accepted by `fastboot boot` and returned to Android. Android's unrooted shell
cannot read `/sys/fs/pstore`, so the new NVT ramoops summary is not yet
retrievable through ADB.

**Accept when:** three consecutive builds boot, show a complete boot log, and
return to Android without manual recovery. USB capture records the build hash
and whatever Android permits from logcat/pstore.

## FT 1.0 — Android personality lockscreen on Redmi 10C and QEMU — TARGET

**Goal:** show the real Android personality lockscreen on the Redmi 10C panel and in QEMU.
This is the first visible OS milestone and takes priority over touch and
storage work. QEMU and Redmi are separate acceptance targets; passing one does
not imply the other passed.

**QEMU status:** QEMU virt boots with 1024 MiB RAM, mounts the 2 GiB Android personality
SFS and reports about 978 MiB free. The DRM probe opens `card0`, and the VT
ioctls succeed. With virgl, Silver reports `renderD128`; Android personality creates an EGL
GLES context on `virgl (NVIDIA GeForce GTX 1650)`. The current transfer setup
then stops safely with `destination cannot export EGL native fences`. No
lockscreen frame is claimed yet. The builder now selects the render node when
available and otherwise uses software rendering; it starts Android personality locked.
Current QEMU image hash:
`e4e253dbd731781a52a272b2664ce809e71a54ddb14560655012551bc31e612d`.

The virgl path needs an explicit completion contract all the way into KMS.
When a driver exports a native sync-file, Android personality preserves that asynchronous
path. When it cannot, the transfer worker can report completion only after a
bounded EGL wait; the frame broker receives no fabricated fd and is notified
after that wait. Silver exposes DRM `IN_FENCE_FD` where the plane supports it.
The new path still needs an AArch64 QEMU runtime check before it is considered
validated.

**Current implementation experiment:** the local Android personality clone now carries a
`GpuCompletion::{SyncFile, Complete}` result through the transfer worker and
frame broker. `Complete` is emitted only after a bounded EGL wait (or the
producer's existing `glFinish`) proves completion; KMS is notified only after
the worker callback. The cross aarch64 image was built with the patched
`deniald`:
`build/werewolf-alpine-glibc-denial-aarch64-syncfallback.img`
(sha256 `1c6e9db40d0b8fafaa3bdd1dee111058d5f2fafaba7e7d89f9d9e66875f50a7a`).

**Repeat run 2026-12-05 (QEMU virt, 1024 MiB, kernel
`99cba3c48be219978f13f700488dc4b3de939e9a70ba0e501484e322f5629033`,
`linuxrun /sfs/sbin/init`):**

- virgl (`-device virtio-gpu-gl-pci -display egl-headless`): the
  native-fence fallback works (`destination lacks EGL native-fence export;
  bounded worker waits will be used`). The next failure is
  `ADDFB2 failed for GBM scanout ... Operation not permitted` — the card-node
  `ADDFB2` only resolves dumb handles, not virtgpu render-node handles. The
  PRIME fall-through from the card handler to `render_ioctl` was added, but
  ADDFB2 still needs a virtgpu-handle path. Serial log:
  `build/denial-ft10-syncfallback.log`.
- software 2D (`-device virtio-gpu-pci`, no render node): Android personality reaches
  `locked=true`, enables the native output pipelines and starts the shell
  animation, then `deniald` dies in a guest page fault / thread exhaustion.
  Raising `MAX_TASKS` from 64 to 256 removed the `DartWorker` EAGAIN; the
  remaining output is in `build/denial-ft10-soft-capture.log`.
- QEMU `screendump` captures the VNC display, but the guest never presents a
  frame: the 12 s / 28 s / 44 s captures are identical black frames. No
  lockscreen frame is claimed.

**Redmi status:** Silver's RAM boot reaches WerewolfOS/Howl and paints the
bootloader's `cont_splash` framebuffer. The current kernel image is
`no_std,fog`; it does not include Linux ABI or Android personality. A RAM-only rootfs and
Linux ABI launch path must be assembled for the phone before a Android personality image
can be attempted. Keep using `fastboot boot`; no partition write is needed.

**Accept when:** the Android personality lockscreen is visibly rendered on both the Redmi
panel and QEMU; save photos or framebuffer captures, complete logs, image
hashes, exact build features and QEMU launch command for each. The QEMU result
is useful for development but does not substitute for Redmi evidence.

## FT 1.1 — Device-tree and diagnostics — IN PROGRESS

**Goal:** make board discovery and early diagnostics reliable and reusable
across compatible Qualcomm devices.

**Current evidence:** the live tree binds the touch node at
`/soc/spi@4a80000/novatek@0`; panel and GENI clock setup are reached. The
current photo shows SPI command timeouts while probing the controller. SPI
packing was checked against Linux's GENI packing formula; the current values
match MSB-first 8-bit SPI and are not the suspected fault.

**Accept when:** the selected profile, controller compatible, SPI parent,
clock state, pins, reset and IRQ are all logged; malformed/missing properties
fail safely; the same code has no Redmi-only assumptions outside its explicit
fallback profile. Save raw boot evidence and image hash.

## FT 2 — Touch input — BLOCKED ON GENI SPI

**Goal:** bring up the Novatek NT36525B with a reusable GENI SPI transport and
publish normal absolute input events.

**Current state:** the controller is Novatek NT36525B on QUPv3 SE0
(`spi@4a80000`), not the FocalTech part earlier notes assumed. A DT-bound
`src/nvt_touch.rs` now owns GENI SPI, the SE/GCC bases, TLMM west base, reset
and IRQ. The first hardware boot showed the RCG command bit was waited on
backwards (`rcg=0`), no reset GPIO was parsed, and the SE was looked up by the
first `geni-spi` node instead of the touch node's parent; all three are fixed
and the next RAM boot is pending. The earlier FTS bit-bang path is kept only
as reference and is no longer compiled.

**Accept when:** controller firmware information is read successfully, the
driver logs `touch ready`, and repeated taps/swipes produce correctly scaled
coordinates and press/release events. Verify orientation at all four panel
corners. Keep the transport and Novatek protocol separate from OSK/evdev.

## FT 2 — RAM and storage subsystems

**Goal:** develop real memory management and storage support so WerewolfOS
boots its own userspace from RAM and can access device storage independently
of Android. Treat this as a core OS milestone, alongside Android personality's visible
lockscreen target.

**Order:** prove physical memory discovery/reservation and allocator bounds;
deliver a read-only SFS root in the RAM boot image; then enumerate and read UFS
partitions without modifying them. Add a dedicated scratch area only after
partition boundaries, recovery and power-loss behavior are known.

**Accept when:** kernel reports the FDT memory map and reserved ranges, mounts
SFS from a RAM-delivered root, starts Howl/core services without Android
userspace, and repeatedly reads a UFS block range with bounds checks. Any
storage write gets a separately documented scratch target and recovery path.

## FT 3 — WerewolfOS console release

**Goal:** package a coherent native WerewolfOS image for the phone: kernel,
rootfs, shell, service supervisor, input and basic device information.

**Accept when:** cold RAM boots reach the console, the touchscreen controls
the shell/OSK, health checks pass, and a packaged release reproduces the same
result on three boots. Publish image manifest, hashes, known limits and
recovery instructions.

## FT 4 — Android personality desktop and stable release

**Goal:** start Android personality on the phone's boot framebuffer with software rendering,
then connect touchscreen input through evdev/libinput.

**Dependencies:** matching Android personality 0.6.13 packages and Flutter ABI
`3.47.5.denial3`; rebuilt Flutter shell bundle; Linux ABI; SFS/rootfs boot;
working KMS presentation and touch input. The existing builder still points
at 0.6.7 packages, and no matching 0.6.13 arm64 package or Flutter engine
artifact is currently staged.

**Accept when:** a real Android personality frame is visible on the Redmi panel, touch
operates the shell, reboot/reset still returns to Android, and logs show a
clean compositor session.

**Android personality on foreign kernels:** the StarryOS DRM atomic probe is a useful
reference for the KMS contract Android personality needs: enumerate the primary plane,
allocate a dumb framebuffer, verify `TEST_ONLY` leaves state untouched,
commit and wait for page-flip completion, then query `GETPLANE`/`GETCRTC` and
confirm they report the committed framebuffer and mode. Silver already has
atomic commit and plane query paths; use this sequence as a focused
acceptance check before diagnosing Android personality's own first-frame path. See
[`StarryOS DRM atomic probe`](https://github.com/rcore-os/tgoskits/tree/dev/test-suit/starryos/qemu/standard/system/devices/drm-test-drm-atomic/src/main.c)
and the [StarryOS Weston/ffplay notes](https://github.com/rcore-os/tgoskits/tree/dev/apps/starry/ffplay).

## FT 5 — Stable device release

**Goal:** produce a named, reproducible WerewolfOS release for Redmi 10C.

**Accept when:** clean RAM boots pass the release matrix; if a persistent
install is later attempted, recovery/rollback is demonstrated first. Storage
writes are bounded and recoverable; touch/display/input, sleep/reset and
repeated boots are verified; artifacts are checksummed and accompanied by
supported hardware/ROM versions and known limitations.

## Current next actions

1. Keep the Android personality native-fence safety check. Implement or select a transfer
   path that can prove producer and destination completion on virgl and the
   Redmi display backend; rerun the lockscreen and KMS atomic probes. Do not
   publish buffers whose GPU completion is unknown.
2. Design a RAM boot contract for kernel + rootfs/SFS delivery; document
   physical memory map, image placement and reserved regions before extending
   the boot image format.
3. Refresh Android personality packages/Flutter bundle to 0.6.13 / ABI
   `3.47.5.denial3`; current builders still reference 0.6.7 artifacts.
4. Build read-only UFS discovery/access after the RAM-root filesystem boots;
   keep all experiments bounded to known regions.
5. Keep GENI SPI and touch work moving in parallel after the first-frame path
   is repeatable; touch is not a prerequisite for displaying the lockscreen.
