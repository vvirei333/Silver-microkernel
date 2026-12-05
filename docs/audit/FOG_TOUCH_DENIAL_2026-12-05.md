# Redmi 10C: touch driver and Denial-on-hardware review (2026-12-05)

Scope: the in-kernel FocalTech touch path, the panel/KMS path, and what Denial
needs to reach the glass on a real `fog` unit. This is a source review plus the
changes made in this pass; hardware claims are only made after a boot log.

## Touch: from board constants to a DT-bound driver

Before this pass `src/fts_touch.rs` hard-coded the whole board: TLMM window
`0x0040_0000`, WEST offset `0x0010_0000`, pins 0..3, IRQ 80, reset 86, VDD 84,
watchdog `0x0F01_7000`, and 720x1650 coordinates. That is the opposite of a
driver: another SM6225 board with the same controller but different wiring
would have needed a source edit.

The driver now binds from the live device tree, in two passes over
`Fdt::walk_events` (the new generic walker in `src/fdt.rs`):

| Resource | Tree source | Fallback (logged) |
|---|---|---|
| touch node | `compatible` contains `focaltech,...` / `ft8006` | none → no probe |
| SPI bus | `spi-gpio` node: `sck-gpios`, `mosi-gpios`, `miso-gpios`, `cs-gpios` | measured bit-bang pins 0/1/2/3 |
| IRQ/reset/VDD GPIO | touch node `*-gpio(s)` properties by name (`irq`, `reset`, `vdd`/`avdd`) | 80 / 86 / 84 |
| pin controller | `compatible` contains `qcom,...tlmm`/`pinctrl`, `reg` + `reg-names` (west/south/east) | built-in SM6225 tile layout |
| watchdog | node name/compatible `watchdog`/`wdt`, `reg` | no write at all |
| axis limits | `focaltech,display-coords`, else resolved panel size | 719x1649 |

Details that matter:

- **Pin banks.** SM6115 has three pinctrl tiles (west/south/east). Mainline
  exposes them as named `reg` entries; the vendor 4.19 tree exposes one window
  and expects the SoC tile table. Both are handled, and the 2/2 vs 1/1 cell
  layouts are decoded by length. A single `pin * 0x1000` formula is only used
  for a genuinely single-tile controller.
- **The fallback is explicit.** If the tree omits `spi-gpio` (the vendor tree
  does; the working transport is bit-bang) the driver prints
  `TOUCH: no spi-gpio node, using measured bit-bang pins` and continues. No
  silent board assumption.
- **No watchdog write without a node.** The old code always cleared
  `0x0F01_7000`; that is a board address. The driver now only clears the
  watchdog its own DT node names, and says so when there is none.
- **SMP safety.** Idle tasks on more than one CPU can call `poll`. The shared
  TX/RX buffers and the bit-banged bus are now serialised by an atomic bus
  lock; a second caller skips the poll instead of corrupting a transfer.
- **evdev.** On a successful firmware start the controller is registered as a
  kernel-owned evdev node (`fts_ts`) with `EV_ABS`/`ABS_X`/`ABS_Y`,
  `EV_KEY`/`BTN_TOUCH` and `INPUT_PROP_DIRECT`. Press/move/release are pushed
  as normal 24-byte `input_event` records, so libinput/Denial can use it
  without a special kernel API. This reuses the existing virtio-input plumbing
  (`src/virtio_input.rs`), now with a `virtual_device` source.

Not claimed: the controller IRQ is still polled from the IRQ GPIO level; no
TLMM per-pin interrupt and no GIC INTID binding yet. That is fine for a
bring-up and for a 60-120 Hz idle poll, but it is not the final driver shape.

## Panel/KMS

`src/simplefb.rs` gained `from_fdt`:

- a portable `simple-framebuffer` node (`reg`, `width`, `height`, `stride`), or
- the Qualcomm shape: `/reserved-memory` node named `cont_splash*`/`splash*`
  for the base, plus `qcom,mdss-dsi-panel-width`/`-height` for the geometry.

`src/display.rs` no longer asks `is_fog()`: the presence of a resolved panel is
the backend decision, and `drm.rs` presents through it. The built-in
720x1650 `FOG_PANEL` is now only a logged fallback when the tree has no
framebuffer. Geometry is rejected if it does not fit the splash reservation or
is outside sane bounds.

## Denial on the real phone: what is actually blocking

The display and input halves are ready enough for a first frame. The blockers
are elsewhere:

1. **No block device on `fog`.** `block::init` only knows SDHCI and
   virtio-blk; the Redmi uses UFS 2.2. Without a block device `sfs::load()`
   fails, there is no Debian/glibc rootfs, and no `deniald`. This is the real
   blocker, not graphics.
2. **The current fog image has no Linux ABI.** `redmi10c_poc/
   build_boot_image.sh` builds `no_std,fog`; Denial needs `linux-abi` compiled
   in as well.
3. **Rootfs delivery for a RAM-only boot.** `fastboot boot` can carry a
   ramdisk (the builder currently writes an empty one), but the kernel does not
   parse an initrd. Options, cheapest first:
   - teach the boot path to mount an SFS image from a ramdisk;
   - add a read-only UFS driver and put the SFS image on `userdata`;
   - embed a minimal rootfs in the kernel image (only for a tiny probe, not
     Denial).
4. **GPU**: Denial must start with `--software-rendering` (llvmpipe) on the
   Adreno 610; there is no MSM/Adreno KMS or GPU driver in Silver. The
   `cont_splash` backend is dumb-buffer copy-out, which is what llvmpipe needs.
5. **Compositor accounting**: the boot is RAM-only, so every page used by the
   rootfs/engine counts against the 4 GiB phone; measure the frame budget
   before calling it usable.

## Boot procedure used for bring-up

```bash
./redmi10c_poc/build_boot_image.sh --autoreset --ramlog
# -> redmi10c_poc/out/boot-reset-log.img
adb reboot bootloader
fastboot boot redmi10c_poc/out/boot-reset-log.img
```

`--autoreset` arms the PSCI `SYSTEM_RESET` dead-man switch (150 s, extended to
120 s once touch answers) so a RAM-only boot returns to Android without a
power-key hold. `--ramlog` mirrors milestones into the live ramoops `pmsg`
zone; after the reset Android exposes it under `/sys/fs/pstore/`, and the panel
console is the immediate visual proof.

## Tests added

Host tests (`cargo test --lib`, 284 passed) cover the new generic walker, the
splash reservation lookup, and both framebuffer descriptions. Factory-reset
(hardware) checks still pending:

- touch node path and resolved pins appear in the ramlog;
- first contact coordinates match the panel orientation;
- `/dev/input/event0` exists and `EVIOCGABS` reports the panel max;
- one Denial frame with software rendering, once a rootfs path exists.
