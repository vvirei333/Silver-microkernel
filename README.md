<p align="center">
  <img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-334155?style=flat-square">
  <img alt="Language: Rust no_std" src="https://img.shields.io/badge/Rust-no__std-b7410e?style=flat-square&logo=rust&logoColor=white">
  <img alt="Architecture: AArch64" src="https://img.shields.io/badge/arch-AArch64-475569?style=flat-square">
  <img alt="Target: Android 16" src="https://img.shields.io/badge/target-Android%2016-3ddc84?style=flat-square&logo=android&logoColor=white">
  <img alt="Status: experimental" src="https://img.shields.io/badge/status-experimental-d97706?style=flat-square">
</p>

<h1 align="center">Silver Microkernel</h1>

<p align="center"><em>A capability-based AArch64 microkernel in Rust, with an optional Linux ABI.</em></p>

**Silver** is a bare-metal AArch64 microkernel. This repository is the
**kernel only**, kept clean the way the Linux tree is: no userspace, no
bootloader, no board images and no distribution policy.

The **distribution** lives in
[WerewolfOS](https://github.com/vvirei333/WerewolfOS): EL0 userspace and
services, the bootloader, board data, image builders, Android/GSI bring-up and
OS documentation. WerewolfOS consumes this repository as a pinned submodule
(`kernel/`). The Android host app is the separate
[SilverAPK](https://github.com/vvirei333/SilverAPK) repository.

## What is in this tree

| Path | Contents |
|---|---|
| `kernel/mach/` | scheduler, address spaces, IPC, capabilities, exceptions, SMP |
| `kernel/bsd/` | SFS filesystem, VFS, ELF loader, Linux ABI and signal layer |
| `kernel/platform/`, `kernel/iokit/` | platform glue, console, timers, interrupt controllers |
| `drivers/` | virtio, SDHCI, display, input and board drivers |
| `src/` | the `no_std` kernel binary and boot hand-off |
| `tests/` | host unit tests and the Linux-ABI EL0 fixtures |
| `scripts/` | kernel build, SFS formatting/injection and bundle signing |
| `docs/` | kernel design, security and audit documents |

Everything else — `userspace/`, `third_party/`, `platforms/`, `bootloader/`,
`assets/`, OS image scripts and OS docs — is distribution content and lives in
WerewolfOS under `os/`, `platforms/`, `bootloader/` and `docs/`.

## Build

```sh
# host-side unit tests
cargo test --lib

# standalone kernel, AArch64
cargo build --release --target aarch64-unknown-none \
    --no-default-features --features no_std

# kernel + tests, convenience wrapper
scripts/build.sh kernel release
```

The kernel builds **standalone**; without a payload it embeds empty EL0
placeholders and expects the distribution image to provide `init`. To embed
the console services, `silverd`, the shell and the Android personality stubs,
point the build at the distribution userspace:

```sh
SILVER_USERSPACE_DIR=../WerewolfOS/os/userspace \
    cargo build --release --target aarch64-unknown-none \
    --no-default-features --features no_std,android-personality,linux-abi
```

A sibling `../WerewolfOS/os/userspace` (or the `os/userspace` next to a
`kernel/` submodule) is discovered automatically. The distribution also passes
`SILVER_LINK_PA`, `SILVER_DRAM_BASE` and `SILVER_KERNEL_VIRT_BASE` for board
placement; none of them are required for a generic build.

## Features

| Feature | Meaning |
|---|---|
| `smp` | opt-in AP bring-up (QEMU only today) |
| `linux-abi` | foreign ELF loading, Linux syscall personality, `linuxrun` |
| `android-personality` | embeds and supervises the EL0 Android service manager |
| `binder-probe` | freestanding `/dev/binder` probe in `/bin` |
| `bionic-probe` | legacy bionic runtime seed (distribution images replace it) |
| `gunyah-vm` | crosvm/Gunyah identity-mapped placement |
| `fog` | Redmi 10C board profile |

## Documentation

- [docs/KERNEL.md](docs/KERNEL.md) — kernel design and invariants
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — architecture overview
- [docs/LINUX_ABI.md](docs/LINUX_ABI.md) — the Linux compatibility layer
- [docs/SFS2_DESIGN.md](docs/SFS2_DESIGN.md) — storage format
- [docs/SECURITY.md](docs/SECURITY.md) — threat model and capability rules
- [docs/audit/](docs/audit/) — milestone audits and snapshots
- [docs/SMP_STATUS.md](docs/SMP_STATUS.md) — current SMP verification status

OS-level documentation (install, userspace, Android bring-up, board notes) is
in WerewolfOS.

## License

The original source in this repository is licensed under MIT; see [LICENSE](LICENSE).
Files in `third_party/` retain their own licenses and notices, and the OS/GSI
distribution material is maintained separately in WerewolfOS. Implementing a
Linux-compatible ABI does not mean this repository contains Linux kernel source
or grants/replaces any Linux kernel license. See
[WerewolfOS third-party notices](https://github.com/vvirei333/WerewolfOS/blob/main/THIRD_PARTY_NOTICES.md)
for the Android 16 crDroid GSI and kernel-source boundary.
