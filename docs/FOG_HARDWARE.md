# Xiaomi Redmi 10C (fog / SM6225): free-driver sources and route

Status: research note, 2026-11-30. No hardware claim is made by this file.

## What the free-software stack actually proves

The postmarketOS wiki page for `xiaomi-fog` reports a working GNOME Mobile
session on this phone: Adreno 610, 720x1650 panel, UFS 2.2. That proves the
panel, GPU and storage can be driven by free software, but it does **not**
mean a mainline DRM/KMS stack is ready for Android personality:

- `device/archived/device-xiaomi-fog` depends on `linux-xiaomi-fog` 4.19,
  a downstream Android kernel, not on mainline.
- The wiki itself says only GNOME/GNOME Mobile work and that restarting the
  display server fails.
- `device/archived/linux-postmarketos-qcom-sm6225` is a 6.1 fork
  (`TQMatvey/linux-sm6225`, commit `849f3f4`). Its `sm6225.dtsi` contains
  CPU, GCC, RPM and UFS nodes, but **no GPU or MDSS/DSI nodes**, so it cannot
  light the panel as-is.
- The fork's `v6.1_sm6225_ufs-bringup` branch ends with the commit message
  `UFS still doesn't works`.

Conclusion: the working GNOME result comes from the downstream 4.19 tree.
It is useful for register addresses and panel data, not as a drop-in Android personality
kernel.

## Local source checkouts

- `build/nura-pmaports` - sparse clone of
  `https://gitlab.nura.eco/nura/pmaports` (main, `05768bd`):
  `device/archived/device-xiaomi-fog/`, `linux-xiaomi-fog/`,
  `linux-postmarketos-qcom-sm6225/`.
- `build/fog-kernel-src` - `SourceLab081/A14-fog` at `1e353e0`; DTS only.
- `build/linux-sm6225-src` - `TQMatvey/linux-sm6225` at `0eea27c`; DTS and
  selected driver trees.
- `build/denial-git` - latest `denialwm/denial` (`b6e03a6`), docs and
  compositor source for behavior reference.

## Hardware values confirmed from the downstream DTS

| Block | Address | Notes |
| --- | --- | --- |
| GPU (KGSL/a6xx) | `0x0590_0000` | A610, chip id `0x06010000` |
| GPU SMMU | `0x059a_0000` | `qcom,kgsl-smmu-v2` |
| MDSS/SDE top | `0x05e0_0000` | `qcom,sde-kms`, IRQ SPI 186 |
| DSI0 controller | `0x05e9_4000` | `qcom,dsi-ctrl-hw-v2.4` |
| cont_splash | `0x5c00_0000` | 720x1650 ARGB8888, already painted by Silver |
| UFS host | `0x0480_4000` | `qcom,sm6125-ufshc`, UFS 2.x |
| UFS PHY | `0x0480_7000` | `qcom,sm6115-qmp-ufs-phy` |

### Read back from the live unit's sysfs (2026-11-30)

Measured on `a7c48a2` while Android was running (`/sys/devices/platform/soc`
and `/proc/interrupts`), so these are facts for this phone, not DTS readings:

| Block | Node / IRQ | Address |
| --- | --- | --- |
| TLMM pinctrl | `400000.pinctrl` | **`0x0040_0000`** |
| QUPv3 SE0 SPI (touch) | `4a80000.spi`, driver `fts_ts`, `spi0.0` | `0x04A8_0000` |
| QUPv3 wrapper SE | `4ac0000.qcom,qupv3_0_geni_se` | `0x04AC_0000` |
| GENI UART (secondary) | `4a8c000.qcom,qup_uart` | `0x04A8_C000` |
| GENI UART (debug console) | `4a90000.qcom,qup_uart` | `0x04A9_0000` |
| APSS timer | `f120000.timer` | `0x0F12_0000` |
| GCC | `1400000.clock-controller` | `0x0140_0000` |
| MDSS/SDE | `5e00000.qcom,mdss_mdp` | `0x05E0_0000` |
| DSI0 ctrl / PHY / PLL | `5e94000` / `5e94400` / `5e94900` | |
| Adreno KGSL | `5900000.qcom,kgsl-3d0` | `0x0590_0000` |
| USB3 DWC3 | `4e00000.dwc3` | (from `androidboot.usbcontroller`) |

Touch: `spi0.0` on `spi@4a80000` is bound to `fts_ts` even though the node is
named `novatek@0`; `getevent` reports `ABS_MT_POSITION_X 0..719`,
`ABS_MT_POSITION_Y 0..1649`, so the panel is 720x1650. Its interrupt is
`msmgpio 80 Edge fts_ts` (`/proc/interrupts`: 210), and the SPI GENI line is
`spi_geni` at mpm-gic 359 / Linux IRQ 144. The reset line is not exposed to
sysfs, so `GPIO_RESET = 86` is still an inference from the Xiaomi `fog`
family, not a measurement.

The TLMM address matters: an earlier touch build used `0x0400_0000`, which no
peripheral answers on this SoC. The kernel maps `0..1 GiB` as Device memory, so
the read did not fault — it simply never completed, stalling the CPU. That
stopped the timer interrupt too, which is why the auto-reset never fired and
the unit needed the power key.

Clock gate reference (matches mainline `gcc-sm6115.c`, verified against the
live GCC at `0x0140_0000`): `0x1f148`/`0x1f14c` are the
`qupv3_wrap0_s0_clk_src` CMD/CFG pair, and `0x7900c` bits 6,7,8,9,10 enable
`wrap_0_m_ahb`, `wrap_0_s_ahb`, `wrap0_core`, `wrap0_core_2x` and
`wrap0_s0`.

These are downstream register locations. Mainline names/bindings differ;
treat them as board documentation, not as an ABI.

## License and architecture constraint

Silver is MIT. Linux MSM/Adreno/UFS drivers are GPL-2.0. The project policy
(see `docs/archive/MASTER_PLAN.md`) forbids copying Linux drivers into the
kernel and forbids using Linux as a VM. Therefore:

- do not vendor or transliterate GPL driver code;
- use the sources and freedreno UAPI only as behavioral/register reference;
- write Silver-owned drivers and keep the MIT boundary clean.

## Recommended route to a real Android personality frame

1. **First frame without porting the display controller.** The bootloader
   leaves the panel scanning `cont_splash`; Silver already writes text there.
   A small Silver-owned DRM/KMS device on `/dev/dri/card0` now uses that
   window as its primary scanout (`src/display.rs`). Android personality can run with
   `--software-rendering` (Mesa llvmpipe), and a commit is a row copy into the
   window. This proves the Android personality session on real glass without SDE/DSI or
   Adreno.
2. **Storage before a full rootfs.** Prefer the microSD path (SDHCI) over UFS
   for the first persistent Android personality rootfs; UFS needs PHY, ICE and power-domain
   work and is the riskier bring-up.
3. **Input.** Add the touch controller and volume/power keys through the
   existing evdev ABI.
4. **Adreno 610.** Only after 1-3: own a6xx command submission, MMU and
   GEM/DRM uAPI; validate every command stream. This is the long pole, not a
   prerequisite for the first Android personality frame.
5. **Android personality version.** The current image carries 0.6.7. Latest 0.6.9 adds
   Vulkan composition and `DENIAL_NO_VULKAN`; keep software rendering until
   a Silver GPU driver exists.

## QEMU Android personality bring-up (2026-11-30)

The earlier `Failed to open device: Resource temporarily unavailable` abort
was not a DRM kernel bug. A minimal guest probe showed that
`open(/dev/dri/card0, O_RDWR|O_NONBLOCK)` and the VT ioctls all succeed.
The actual failures were:

1. seatd canonicalizes the path before opening it. glibc `realpath` calls
   `readlink` on each component; the synthetic `/dev/dri/card0` answered
   `ENOENT` instead of `EINVAL`, so seatd reported
   `Could not canonicalize path /dev/dri/card0`.
   Fix: `linux_readlinkat` now returns `EINVAL` for every synthetic `/dev`
   node, which is the correct answer for a real character device and lets
   `realpath` keep the path unchanged (`src/linux_abi/fs.rs`).
2. Android personality defaults to a `/dev/dri/by-path/...` alias that has no canonical
   SFS entry. The QEMU harness now passes `--device /dev/dri/card0`.
3. Android personality writes settings/shortcuts under `$HOME`; the default root is
   read-only. The harness launches it with `HOME=/tmp`,
   `XDG_CONFIG_HOME=/tmp/.config`, and `XDG_RUNTIME_DIR=/tmp`.

With those three changes the session reaches:

- `Wayland frontend listening wayland-1`
- `scene imported output-local scanout` with `XR24`
- `WL-CLIENT end (0)` from the external shm client

That is QEMU/virtio-gpu progress, not real-hardware proof. The hardware route
above is unchanged; the first real panel frame still needs a userspace storage
path and input.

## cont_splash KMS backend (2026-11-30)

`src/display.rs` is now the one runtime display backend:

- QEMU: virtio-gpu 2D resource, as before.
- Redmi `fog`: the live `cont_splash` window at `0x5C00_0000`, 720x1650,
  stride 720, ARGB8888. `drm::present` copies the dumb buffer row by row and
  cleans it to the point of coherency; there is no SDE/DSI or Adreno driver.
- `/dev/dri/card0`, its synthetic stat, and DRM sysfs now exist when either
  backend is available, not only when virtio-gpu initialized. `renderD128`
  remains virtio-only because there is no 3D engine behind the fog panel.

A standalone static Linux probe, `tests/linux/drmkms.c` (built with bundled
Zig as `build/drmkms`), proves the path without Android personality. On QEMU it reports:

```
KMS card=0 crtcs=1 connectors=1 320x200..1280x800
KMS mode=1280x800 1280x800 clock=65000
KMS dumb handle=1 pitch=5120 size=4096000
KMS SETCRTC ok fb=1
KMS flip 1 ... KMS flip 20
KMS DONE
EXIT: ... status=0
```

The static musl build must issue `SYS_ioctl` directly: musl declares
`ioctl(int, int, ...)`, which sign-extends DRM's `0xC0...` request numbers.

For hardware, the opt-in `fog-drm-test` feature embeds that probe at
`/bin/drmkms`; Howl runs it once at startup and leaves the test card on the
panel. The diagnostic image arms a five-minute PSCI reset so an unattended
boot returns to Android. It renders `SILVER`, `CONT_SPLASH`, `720X1650`, and
`KMS OK`, then walks a marker bar through 20 flips.

```powershell
cargo build --release --target aarch64-unknown-none --no-default-features `
  --features no_std,linux-abi,fog,fog-drm-test
```

A photo or the exact on-screen lines is still required before claiming the
real panel path is proven. The next blockers for an actual Android personality session are
storage (rootfs), input, and then a real GPU driver.

## Live platform and SDHCI on the Redmi (2026-11-30)

The Redmi 10C boot log now names the SoC from the live tree instead of
reporting `UNKNOWN`:

```text
SILVER SOC OK VENDOR=QCOM CHIP=SM6225 PLATFORM=KHAJE
SILVER KIND=FOG MIDR=0x51FF8014
```

`khaje` is the SM6225 family codename, so `board::soc_from_compatible` maps it
to `SM6225`; an unrelated unknown codename still stays `UNKNOWN`. Howl's
`fastfetch` asks `SYS_PLATFORM_INFO` instead of hardcoding `QEMU / ARM64` and
prints `PLATFORM: QCOM SM6225 (KHAJE)`.

The Qualcomm GCC and SDCC2 path is live on the panel:

```text
SDHCI: GCC base=0x1400000
SDHCI: GCC sdcc2_ahb_clk on
SDHCI: GCC sdcc2_apps_clk on
SDHCI: base=0x4784000 variant=MSM version=0x7202 caps=0x3629C8B2
```

Two bugs were fixed to get there: the `qcom,khaje-gcc` compatible was missing,
so the branch clocks stayed off (`VERSION=0x0 CAPS=0x0`), and the SDCC2 window
is now selected explicitly instead of taking SDCC1 (`0x4744000`, eMMC) first.
The GCC registers must be reached through `phys_to_virt`; writing the physical
address after `mmu::init` removed the low identity alias caused a data abort at
`FAR=0x141e008`.

No microSD card was present during this boot (`DISK (/SFS): UNAVAILABLE`), so
card identification and sector I/O are still unproven. The controller itself
reports a sane version and capabilities, and both SDCC2 branch clocks are on.

The `fog-auto-reset` image was also measured on hardware: a 30 s arm returned
to Android after about 89 s wall-clock time including the normal Android boot.
A panic in an auto-reset image now waits five seconds and tries the same PSCI
reset, so a failed diagnostic boot no longer needs a power-key hold.
## The touch pins, from the real device tree (2026-11-30)

`device_xiaomi_fog-kernel` publishes the phone's `dtb.img`/`dtbo.img`, and the
`FOG KHAJE IDP nopmi` entry in the overlay confirms the wiring the driver had
guessed only from `/proc/interrupts`:

```text
qupv3_se0_spi: spi@4a80000          reg = <0x4a80000 0x4000>
  novatek@0                         compatible novatek,NVT-ts-spi, focaltech,fts
    reset-gpio  <&tlmm 86 0>        irq-gpio    <&tlmm 80 0x2001>
    spi-max-frequency 9600000       display-coords 0 0 719 1649
qupv3_se0_spi_active  pins gpio0..gpio3, function "qup0", drive 6, bias-disable
tlmm: pinctrl@400000              reg = <0x400000 0xc00000>
```

So `TLMM_BASE = 0x0040_0000`, `GPIO_IRQ = 80` and `GPIO_RESET = 86` are right,
and the SE0 window is `0x4a80000+0x4000`. The numbering that matters is that
the driver's own pin work is what kills the board:

```text
STEP 4  baseline wait 6s                survived
STEP 5  reading pin0 ctl = 0x3          survived
STEP 6  writing pin0                    reset within seconds
```

Reads from TLMM are fine, a single `GPIO_CFG(0)` store is fatal, and the
watchdog is not involved (`WDT_EN=0`, `WDT_BITE=0x7fff`, `WDT_STATUS=0`).
The reset is not this kernel's panic path either: `PANIC` would stay painted on
the top band, and the band never showed it.

Because `fastboot boot` is a *warm* boot out of Android, the pads are already
muxed to `qup0` and the controller is already powered, so the bring-up no
longer writes TLMM at all: it reads the pin configuration for the log, then
votes the SE0 clocks, re-inits GENI in FIFO mode and probes. The only remaining
store is a reset pulse on GPIO 86, and that one has its own step number.
