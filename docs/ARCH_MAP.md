# Architecture map: one kernel, two architectures

Silver is **one microkernel with two architecture backends**, not two
projects in one repository. The agreed target shape:

```text
arch/
  aarch64/    boot stub, exception vectors, MMU, context switch, GIC/timer glue
  x86_64/     boot stub, IDT, paging, APIC/PIC, UEFI loader (later)
kernel/
  mach/ bsd/ libkern/ conf/     shared kernel logic (scheduler core, IPC,
                                capabilities, VFS/SFS, ELF, Linux ABI)
  platform/
    common/                     console/display/PCI traits and shared code
    aarch64/                    board files (fog/ossi), FDT platform glue
    x86_64/                     PC board glue (PCI hosts, ACPI hand-off)
drivers/                        shared where hardware is shared (virtio …)
```

Rules that come with the shape:

- Shared kernel logic is written **once**. Architecture mechanisms
  (context switch, page tables, traps, timers) are per-arch modules behind
  it. Platform facts (which board, which UART base) are per-platform data.
- A driver shared by both architectures stays shared; only its barrier /
  MMIO-access shims are per-arch. PCI in particular needs no second
  implementation unless the access mechanism differs.
- Moves are gradual: **one module per commit**, no behaviour change in a
  move commit, and both builds green after every step
  (`cargo test --lib` + `aarch64-unknown-none` build + the x86_64 QEMU
  smoke test). A big-bang restructure is explicitly not the plan.

## Where things are today

The AArch64 kernel is one binary whose `src/main.rs` pulls in 72 modules
by `#[path]` from `kernel/`, `drivers/` and `src/`. `src/lib.rs` compiles
the host-testable subset of the same files (board/arch identity, policies,
FDT/PCI parsers, SFS format, spawn-arg and mmap-placement logic, …) for
`cargo test --lib`. The x86_64 early boot is a **separate crate** in
`arch/x86_64/` (own `Cargo.toml`, zero dependencies) that shares exactly
one file with the AArch64 tree: `kernel/platform/arch.rs` (architecture /
form-factor detection), included by `#[path]`.

## Classification of the current tree

### Arch-bound core (system registers / privileged asm)

Target home: `arch/aarch64/…` (x86_64 equivalents are being written in the
x86 crate, not copied).

| File(s) | Contents |
|---|---|
| `kernel/boot/asm.rs`, `kernel/boot/mod.rs` | entry stub, hand-over record, exception vectors, SVC/IRQ trampolines |
| `kernel/mach/mmu/{mod,kernel,user,table}.rs` | stage-1 tables, ASID, user access |
| `kernel/mach/exceptions.rs`, `kernel/mach/lse.rs` | fault dispatch, atomics |
| `kernel/mach/scheduler/switch.rs`, `kernel/mach/scheduler/mod.rs` | context switch asm |
| `kernel/mach/smp.rs` | TPIDR_EL1 per-CPU state, SGIs |
| `kernel/mach/user_memory.rs` | TTBR-based user copy |
| `kernel/platform/cache.rs`, `kernel/platform/timer.rs` | DC CIVAC loops, CNTPCT/CNTFRQ |
| `kernel/platform/platform.rs`, `kernel/platform/interrupts.rs` | MIDR_EL1 detection, timer IRQ glue |
| `drivers/irq/gic.rs`, `drivers/irq/gicv3.rs` | GICv2/v3 MMIO + asm barriers |
| `src/panic.rs` | `wfe` park |

x86_64 counterparts today (in `arch/x86_64/`): `src/boot.rs` (Multiboot
stub, paging, test programs), the IDT/PIC/APIC/PS2 code and the
`syscall`/`sysret` entry in `src/main.rs`.

### Thin-asm portables (asm is only a barrier/fence/atomics shim)

These are shared drivers; the asm is a handful of `dmb`/`dsb` calls. They
move to `drivers/` unchanged once each arch provides the barrier primitive
behind a tiny trait — no per-arch driver copies.

`drivers/block/{virtio_blk,sdhci}.rs`, `drivers/char/virtio_rng.rs`,
`drivers/display/virtio_gpu.rs`, `drivers/input/virtio_input.rs`,
`kernel/libkern/entropy.rs` (register read), `kernel/mach/scheduler/
selftest.rs`, `kernel/platform/{boot_metrics,console,pm,ram_log}.rs`
(console/timer reads), `kernel/bsd/linux_signal.rs`,
`kernel/bsd/linux_abi/process.rs`, `kernel/libkern/debug.rs`.

### Pure shared kernel logic (no asm, host-tested where it matters)

`kernel/mach/{allocator,capability,channel,condvar,ipc,memory,mutex,
port,semaphore,wait_queue,frame_allocator,kernel_stack}.rs`,
`kernel/bsd/{vfs,sfs,sfs_format,elf,elf_loader,bundle,bundle_sig,
sysfs,procfs,block}.rs`, `kernel/bsd/linux_abi/{mod,dispatch,fs,ipc,
memory,cap}.rs`, `kernel/libkern/{log,phys_range,reloc,robust,sha256,
table_registry}.rs`, `kernel/conf/*.rs` (policies),
`kernel/platform/{board,fdt,pci,simplefb,sdhci_protocol,s3910_report,
display}.rs` (pure parsers/geometry; the host-testable subset is listed
in `src/lib.rs`), `kernel/iokit/{devices,driver_resources}.rs`.

### Platform/board-bound (data, not mechanism)

`kernel/platform/fog.rs` + `fog_validate.rs` (Redmi 10C / SM6225 bring-up;
the validator is called from the boot stub's relocation path, so it moves
with `arch/aarch64/boot`), `kernel/platform/seed.rs` (image seeding
policy), `kernel/boot/{mod,console,interrupts,mem,selftest,start}.rs`
(boot-milestone wiring for the AArch64 boards).

## x86_64 crate today → target homes

| Current (`arch/x86_64/src/`) | Target |
|---|---|
| `boot.rs` (split out in `fa0919b`) | `arch/x86_64/boot/` |
| `main.rs`: CPUID/SIMD | `arch/x86_64/cpu/` |
| `main.rs`: GDT/TSS/IDT/PIC/APIC/PS2 install + handlers | `arch/x86_64/interrupts/` |
| `main.rs`: `set_user_range`, pool-window paging | `arch/x86_64/mmu/` |
| `main.rs`: COM1 16550 | `drivers/serial/ns16550.rs` (shared with AArch64 QEMU) |
| `main.rs`: PCI scan/BAR probe | `kernel/platform/x86_64/pci.rs` (mechanism `drivers/pci` later) |
| `main.rs`: shell + `kmain` | `arch/x86_64/boot/` shell glue, shrinks as kernel/ grows |
| `main.rs`: Silver dispatch + Linux shim | `kernel/bsd/linux_abi` (x86_64 syscall table) + native dispatch |
| `main.rs`: ELF loader + Linux stack | `kernel/bsd/elf_loader.rs` shared path |

## Migration order

1. **This map** — inventory and target homes, no code moved.
2. **x86_64 crate internal split**, one module per commit
   (`boot.rs` done; next: serial, cpu, interrupts, pci, syscall, elf),
   QEMU regression (`arch/usertest/runelf/linuxtest`) after each.
3. **`arch/aarch64/` skeleton** — README pointers to current homes; no
   file moves in the AArch64 tree until step 5.
4. **Barrier/timer/console traits** in `kernel/platform/common/` so the
   thin-asm drivers compile for both arches from one source.
5. **AArch64 file moves**, one directory at a time (`boot` → `mmu` →
   `scheduler/switch` → `interrupts`), updating `#[path]` lists in
   `src/main.rs`/`src/lib.rs`; both builds + QEMU `virt` boot per step.
6. **Merge the x86_64 boot crate into the kernel binary** once a shared
   scheduler/IPC path exists (the x86_64 context switch is the long pole);
   until then the two binaries share only `arch.rs` and the userspace ELFs.

The WerewolfOS `kernel/` submodule copy is synced after each landed step
(separate commit there), never mid-step.
