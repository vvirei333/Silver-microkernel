# WerewolfOS System Architecture

> Status: living document, English edition 2026-11-25. The superseded Russian
> console-era draft is kept at [ARCHITECTURE.ru-2026-11-20.md](archive/ARCHITECTURE.ru-2026-11-20.md).
> Implementation status markers follow [STATUS.md](STATUS.md): **IMPLEMENTED**,
> **PARTIALLY IMPLEMENTED**, **EXPERIMENTAL**, **PLANNED**.

## 1. One OS, one kernel, several userspace configurations

WerewolfOS is a single operating system built on the **Silver microkernel** —
an independent, no_std Rust kernel targeting AArch64. WerewolfOS is both the
kernel and its userspace layers, including the Linux compatibility layer:
there is no separate "guest OS" below the kernel.

The kernel deliberately knows nothing about which configuration is running.
Configurations are assembled at the image level from shared system components:

| Configuration | Userspace | Linux ABI | Status |
|---|---|---|---|
| Console / IoT | Silver native userspace (Howl, services, toolbox) | Optional | IMPLEMENTED (primary) |
| Android | AOSP 16 personality in EL0; Debian/glibc stacks via Linux ABI | Optional | IN PROGRESS |

Gaming profiles, RISC-V ports and other future directions are not covered
here; they are not being worked on and are not claimed anywhere.

## 2. Layer diagram

```mermaid
graph TB
    subgraph L4["Applications"]
        N1["Native: Howl shell, tools, bundles"]
        L1["EL0: Android services and apps, GTK/GLib tools"]
    end
    subgraph L3["System services"]
        S1["silverd (init)"]
        S2["net_server (smoltcp stack)"]
        S3["nameserver (Scout)"]
    end
    subgraph L2["Compatibility"]
        A1["Linux ABI (feature linux-abi)<br/>syscall personality, fd tables,<br/>procfs/sysfs, DRM KMS UAPI"]
    end
    subgraph L1["Silver Microkernel (no_std Rust, AArch64)"]
        K1["Scheduler + SMP + IPI"]
        K2["MMU / ASID / page tables"]
        K3["IPC channels + capabilities"]
        K4["VFS / SFS"]
        K5["IRQ + timer + watchdog"]
    end
    subgraph L0["Hardware (QEMU virt, Cortex-A72)"]
        H1["virtio-gpu / virtio-blk / virtio-net / SDHCI"]
        H2["PL011 UART, GICv3, ARM timer"]
    end
    N1 --> K3
    L1 --> A1 --> K1
    S1 --> K3
    S2 --> K4
    A1 --> K4
    K1 --> H2
    K3 --> H1
```

The Linux ABI is a kernel feature, not a second kernel: with the `linux-abi`
cargo feature disabled, none of it is linked and the image is purely native.

## 3. Core design rules

1. **The kernel depends on no distribution.** Alpine, OpenRC, Debian and the
   Android personality are image-level components. The kernel's boot chain
   (silverd init, SFS) is native and self-contained.
2. **Drivers are isolated tasks, not kernel code.** MMIO/IRQ/PCI access is
   granted through capabilities; a crashed driver does not crash the system.
   (Kernel-side plumbing IMPLEMENTED; full driver-process split for every
   device is PARTIALLY IMPLEMENTED — virtio-net/net_server already runs this
   way.)
3. **Fail closed.** Every resource the kernel hands out (frames, IRQs, DMA,
   scheduling classes) passes a policy check (`mem_policy`, `irq_policy`,
   `gicv3_policy`, `watchdog_policy`, `sched_policy`, `cache_policy`).
4. **One fault domain per task.** EL0 faults kill the task and are reaped by
   the kernel; a kernel panic is reserved for kernel bugs.
5. **No marketing claims.** Every capability is marked with its verification
   level in STATUS.md. What is not tested is not claimed.

## 4. Boot chain (QEMU `virt`)

```
QEMU -machine virt -cpu cortex-a72 -smp N
  └─ Silver kernel image (relocatable, linked per platform)
       ├─ early UART console (PL011)
       ├─ FDT parsing (memory, PCIe, SDHCI, GIC)
       ├─ frame allocator + mem reserve pass
       ├─ MMU/ASID/SMP self-tests (fail closed on mismatch)
       ├─ block probe: DTB/PCI SDHCI, then virtio-blk; virtio gpu/net
       └─ silverd (native init) spawns:
             ├─ net_server (smoltcp: DHCP/DNS/TCP/TLS)
             ├─ nameserver (Scout IPC name resolution)
             └─ Howl (shell) / native tools
       Linux ABI images boot instead via `linuxrun /sfs/sbin/init`
       (busybox + OpenRC + Debian glibc stack for Mobile).
```

## 5. Inter-component contracts

| Boundary | Mechanism | Notes |
|---|---|---|
| Kernel ↔ native task | Syscall ABI (EL0 SVC), IPC channels | Channel-based, capability-checked |
| Kernel ↔ Linux task | Linux syscall personality (`linux_abi/`) | Same kernel services, translated |
| Task ↔ task | IPC channels over named endpoints (Scout) | Owned capabilities |
| Task ↔ device | Device fds (`Target::*` in `linux_fd.rs`) / native caps | DRM, udmabuf, input planned |
| Kernel ↔ block/net HW | SDHCI or virtio-pci block in-kernel; virtio-net in a driver task plus userspace stack process | Partitioned per device |

## 6. Where the code lives

| Path | Contents |
|---|---|
| `kernel/mach/` | Scheduler, address spaces, IPC, capabilities, exceptions, SMP |
| `kernel/bsd/` | SFS/VFS, ELF loader, Linux ABI and signal layer |
| `kernel/platform/`, `kernel/iokit/` | Console, timers, interrupt controllers, platform glue |
| `drivers/` | virtio, SDHCI, display, input and board drivers |
| `src/` | The `no_std` kernel binary, vectors and boot hand-off |
| `tests/` | Host unit tests and freestanding Linux-ABI EL0 fixtures |
| `scripts/` | Kernel build, SFS formatting/injection/fsck and bundle signing |
| `tools/` | Kernel-side dump/debug utilities |
| `docs/` | This documentation set; start at [README.md](README.md) |

The distribution (EL0 userspace, bootloader, board data, image builders and OS
docs) lives in [WerewolfOS](https://github.com/vvirei333/WerewolfOS). The
kernel repository deliberately contains no userspace or board images.
