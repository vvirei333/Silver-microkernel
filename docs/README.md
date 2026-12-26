# Silver microkernel documentation

Everything in this directory describes the **kernel**: mechanisms, invariants,
verification and design decisions. Source and behaviour are the truth; a
document that disagrees with a boot log is a bug in the document.

Distribution-level documentation (install, userspace, board notes, Android
bring-up, release notes) lives in the
[WerewolfOS](https://github.com/vvirei333/WerewolfOS) repository.

## Start here

| If you want to… | Read |
|---|---|
| understand the shape of the kernel | [ARCHITECTURE.md](ARCHITECTURE.md) — layers, boot chain, kernel layout |
| work on the kernel | [KERNEL.md](KERNEL.md) — memory, scheduler, IPC, exceptions |
| work on the Linux ABI | [LINUX_ABI.md](LINUX_ABI.md) — what runs, what is missing |
| work on the filesystem | [FILESYSTEMS.md](FILESYSTEMS.md) — SFS, RamFs, synthetic `/proc`/`/sys`/`/dev` |
| work on drivers | [DRIVER_MODEL.md](DRIVER_MODEL.md) — driver/device model and its deviations |
| understand a decision | [DESIGN_DECISIONS.md](DESIGN_DECISIONS.md) — decisions with reasons, including superseded ones |
| work on the x86_64 PC track | [X86_64.md](X86_64.md) — Limine/UEFI QEMU boot, storage, `silverd` init, experimental Linux shim and blockers |
| restructure to arch/ + kernel/ | [ARCH_MAP.md](ARCH_MAP.md) — dependency map, target homes, migration order |
| read the boot/IPC/capability rules | [SECURITY.md](SECURITY.md) |
| check SMP status | [SMP_STATUS.md](SMP_STATUS.md) |
| read the filesystem format | [SFS2_DESIGN.md](SFS2_DESIGN.md) |
| see the XNU comparison | [ARCHITECTURE_XNU_LAYOUT.md](ARCHITECTURE_XNU_LAYOUT.md), [VECTOR.md](VECTOR.md) |
| work on power management | [POWER.md](POWER.md) |
| audit a milestone | [audit/](audit/) — snapshots and per-milestone reviews |

## Reproducing what the documents claim

| Claim | Command |
|---|---|
| host-side unit tests | `cargo test --lib` |
| standalone kernel build | `make kernel` |
| x86_64 PC boot in QEMU | `scripts/run-qemu-x86.sh --test` |
| x86_64 Limine/UEFI + Alpine QEMU boot | `scripts/run-limine-x86.sh --run` |
| SMP scheduler probes | `FEATURES=no_std,smp-selftest make kernel`, boot with `-smp 4` |
| filesystem structure | `scripts/sfs_fsck.py disk.img` |

`archive/` is not in this tree; superseded material is in WerewolfOS.
