# silverboot — universal kernel loader

Status: skeleton, 2026-12-07. Separate from the kernel on purpose: the loader
must be able to load *different* kernels and profiles without carrying the
kernel's internals.

## Why a separate loader

- The kernel stays clean: no menu, no input, no storage code.
- One loader can boot `bare`, `toolbox` and `full` WerewolfOS, and later a
  recovery kernel or a test kernel.
- The loader is the place for the USB log bridge, because it is alive before
  the kernel and after a panic.

## Boot ABI

The loader follows the **Linux arm64 Image** protocol, so it can be started by
`fastboot boot`, QEMU `-kernel`, UEFI or another loader:

- entry: `x0 = physical DTB`, MMU off, caches off;
- the loader prints its menu, chooses an entry, loads the payload, sets
  `x0 = DTB` again and branches to the payload's entry.

## Image container

All payloads live in one file after the loader. Offsets are relative to the
container start; the loader finds it at the linker symbol `__images_start`.

```
Header (16 bytes)
  u8  magic[8]  = "SBLD0001"
  u32 count
  u32 reserved

Entry (64 bytes, `count` of them)
  u8  name[32]
  u64 offset        # relative to container start
  u64 size
  u64 load_pa       # 0 = payload is relocatable, keep in place
  u32 kind          # 0 = kernel Image, 1 = initrd/SFS, 2 = data
  u32 flags         # bit0 = default entry
```

`tools/mkcontainer.py` packs the loader and the payloads into one raw image.
`tools/mkbootimg.py` wraps the result into an Android boot image for
`fastboot boot` (RAM-only; it never flashes).

## Menu

```
silverboot 0.1
 1) Silver bare kernel        (console only)
 2) Silver toolbox            (shell + tools)
 3) WerewolfOS full           (SFS + Denial)
 r) recovery shell
Select [3] (5s):
```

Input priority: UART characters → volume keys from the board manifest → timeout
default. The menu is plain text, 80×25 on the framebuffer or the serial line.

## Log bridge

The loader keeps a 64 KiB ring of everything it prints and everything the
kernel wrote to the shared ring. Three transports, in order of arrival:

1. UART (always).
2. ramoops/pstore: copy the ring into the reserved `ramoops` node before reset;
   Android's pstore shows it after reboot.
3. USB CDC-ACM: DWC3 gadget (`0x0a600000` on Y700), so the host sees
   `/dev/ttyACM*` with the live log. This is the P3 milestone and lives in
   `src/usb/`.

## Board manifest

Facts the device tree cannot give: menu key GPIOs, default entry, timeout,
framebuffer preference. Example: `configs/legion-y700-kirby.toml`.

## Build

```bash
rustup target add aarch64-unknown-none
cargo build --release --target aarch64-unknown-none
python3 tools/mkcontainer.py \
    --loader target/aarch64-unknown-none/release/silverboot \
    --add bare=kernel-bare.img --add toolbox=kernel-toolbox.img \
    --add full=kernel-full.img --out silverboot.img
```

## Phases

| Phase | Deliverable |
|---|---|
| P0 | FDT → UART, text menu, container parse, jump to a payload |
| P1 | volume-key input, framebuffer console, ramoops ring dump |
| P2 | load payloads from a FAT partition / UFS instead of the container |
| P3 | USB CDC-ACM log bridge |
