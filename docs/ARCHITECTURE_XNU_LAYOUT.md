# XNU-like layout for Silver — proposal

Status: **PROPOSAL**, 2026-12-04. No code has been moved. This document maps
XNU's *shape* onto Silver without turning Silver into a second POSIX kernel.

## Goal

Make the tree and the interfaces read like XNU — Mach core, BSD/POSIX
personality, IOKit-style driver services, libkern, platform — while keeping
the current microkernel guarantees and the working Linux ABI.

Non-goal: copying XNU code, merging everything into one monolithic kernel, or
writing a second POSIX kernel. Silver stays a microkernel; POSIX is a
**personality**, not the kernel's identity.

## XNU → Silver mapping

| XNU layer | Role | Silver today | Target |
|---|---|---|---|
| Mach | tasks, threads, ports, IPC, VM, scheduler | `src/scheduler`, `src/ipc`, `src/capability`, `src/mm` | `kernel/mach/` |
| BSD | POSIX syscalls, VFS, sockets, process model | `src/linux_abi`, SFS/VFS, net_server | `kernel/bsd/` + `posix/` personality |
| IOKit | driver matching, services, user clients, power | `DRIVER_MODEL.md`, capability-gated driver tasks | `kernel/iokit/` |
| libkern | alloc, collections, printf, crypto helpers | utility modules inside `src/` | `kernel/libkern/` |
| platform | ARM64, GIC, timers, UART, PCI | `src/platform`-style modules | `kernel/platform/` |
| libSystem / launchd | userspace POSIX + init | Howl, silverd, glibc stack | WerewolfOS `os/userspace` (libsystem, launchd) |

## Proposed tree (target, not a big-bang move)

```
kernel/
  mach/        task, thread, port, ipc, vm, sched
  bsd/         posix syscall personality, vfs, sockets, process, signals
  iokit/       device matching, services, user clients, power
  libkern/     alloc, collections, printf, checksum
  platform/    arm64, gic, timer, uart, pci, virtio
  conf/        platform configs and feature gates
# userspace/ is distribution content and lives in WerewolfOS os/userspace:
#   libsystem/     POSIX/Darwin-compatible shims over Silver IPC
#   posix_server/  optional userspace personality host
#   launchd/       silverd (native init)
#   drivers/       user-space driver tasks
tests/
  mach/  bsd/  iokit/  linux-abi/
```

The current `src/` stays the working tree until each boundary has an interface
and tests; this is a refactor plan, not a directory rename today.

## POSIX strategy (the important part)

Silver's native ABI stays IPC/ports. POSIX is added as a **personality layer**:

```
app (POSIX / libc)
   │  libSystem
   ▼
posix personality (kernel/bsd or userspace posix_server)
   │  fd ↔ port/handle mapping, fork/exec/wait, signals, VFS, sockets
   ▼
mach core: task, thread, port, memory object, scheduler
```

* **fd is a handle**, not a kernel-global integer: a small per-task table maps
  fd → capability/port. `dup`, `SCM_RIGHTS` and `fork` become handle
  operations.
* **Linux ABI stays** as a second personality (`src/linux_abi`), because the
  Android personality/glibc stack depends on it. Native POSIX and Linux ABI share the same
  mach core and VFS; only the syscall surface differs.
* **VFS/sockets live in the BSD layer**, not in the microkernel core. SFS,
  RamFs, procfs/sysfs are backends behind the VFS interface.
* **Userspace POSIX server is optional.** Start in-kernel for speed and test
  coverage (like today's Linux ABI); move file/network policy into
  `posix_server` only where isolation pays for the IPC cost.
* Do not duplicate process/signal/VFS code between the two personalities:
  implement once in `bsd/`, expose two syscall tables.

## Process and VM roadmap (XNU/Mach inspiration)

The goal is the observable quality of XNU's task and VM model, not source
compatibility with Darwin. Silver already has per-task address spaces, ASIDs,
lazy anonymous/file-backed mappings, `fork`/`exec`/`wait`, and per-task frame
ledgers. The Linux ABI's current fork path copies memory; do not describe it as
copy-on-write until page-table and ownership behavior prove that claim.

1. **Measure the baseline.** Record fork latency, resident pages before/after
   fork, first-write latency, page-fault cost, and teardown time for small and
   large address spaces. Keep the existing eager-copy behavior as the control.
2. **Add fork COW behind a feature gate.** Share immutable physical frames,
   mark private writable mappings read-only+COW in both address spaces, and
   copy only on a write fault. Keep shared mappings genuinely shared. Refcounts
   and reverse/owner accounting must prevent freeing a frame while any task or
   DMA lease can still reach it. A failed fork rolls every permission change
   back before resuming the parent.
3. **Prove isolation and failure handling.** Test parent/child write
   separation, read-only sharing, concurrent faults, fork failure halfway
   through, child exit, exec replacement, and task teardown. Check W^X,
   zero-fill, guard pages, and stale-TLB/ASID invalidation on every path.
4. **Optimize after correctness.** Measure page-table walk/cache behavior,
   allocator contention, and fault latency before adding per-CPU page caches,
   batching, or reclamation heuristics. Any compression or memory-pressure
   daemon stays optional and outside the mechanism layer until swap/storage is
   crash-safe.

This gives us a practical XNU lesson: virtual memory is an object and lifetime
model shared by processes, mappings, and I/O—not just an allocator. We will
borrow public architectural ideas and validate them against Silver's own
capability and DMA rules. Local iOS firmware images are evidence for hardware
bring-up only; they are not treated as source or implementation references.

## IOKit-shaped driver model

Keep Silver's rule: drivers are EL0 tasks with capability-gated MMIO/IRQ/DMA.
Add the XNU-shaped surface:

* `IOService` registry: match by compatible string / PCI ID / DTB node.
* `IOUserClient`: a capability-checked channel from an app to a driver.
* `IOKit` power/interrupt/DMA objects as handles; the kernel only mediates.
* Migrate virtio-net first (already a driver task), then gpu/blk, keeping the
  Linux DRM UAPI translation in-kernel as documented in `DRIVER_MODEL.md`.

## Migration phases

0. **This document + interface boundaries.** No code moved; add `kernel/`
   design notes and tests that pin current behaviour.
1. **mach/**: extract scheduler, IPC, capabilities, VM behind stable
   `Task`/`Thread`/`Port`/`MemoryObject` interfaces. Existing self-tests must
   pass unchanged.
2. **bsd/posix**: syscall table + fd→port mapping + fork/exec/wait/signals;
   run the native POSIX tests and the existing `tests/linux` suite.
3. **iokit/**: device registry and user-client API; move virtio-net onto it;
   then gpu/blk with UAPI shims.
4. **libsystem**: expose POSIX/Darwin shims to native apps; Android personality continues
   to use the Linux ABI path.
5. **Optional posix_server**: measure IPC cost; move only services that
   benefit.

Each phase is behind a feature flag, keeps the release gate
(`scripts/release_smoke.py`) green, and adds a test that fails if the boundary
is violated.

## Borrow the idea, not the code

No kernel is cloned. Each idea below is reimplemented behind a Silver interface,
with a test or benchmark that proves it helps; if it does not beat the current
baseline, it is dropped.

| Source | Idea worth taking | Silver adaptation | What is *not* copied |
|---|---|---|---|
| seL4 | capability-only access, minimal TCB, no kernel heap on the fast path, user-level drivers | capabilities on every object, fail-closed policy, EL0 driver tasks | formal proof (not yet), synchronous-IPC-only design |
| Mach / XNU | ports, task/thread, bootstrap, IOUserClient | port IPC + handle table + IOService registry | monolithic BSD inside the kernel, giant kernel image |
| QNX | message passing, priority inheritance, resource managers | IPC channels + PI mutexes, driver resource managers | per-message copy on every path |
| Linux | EEVDF-style scheduling, per-CPU caches, RCU-like epochs, VFS ABI discipline | scheduler and allocator ideas, Linux ABI personality | monolithic driver model, GPL code |
| FreeBSD | VFS name cache, network-stack layering, jails | name cache, capability-scoped "jails" | whole BSD kernel |
| Fuchsia / Zircon | handle rights, channels, component manifests, user drivers | rights on handles, component configs, driver tasks | global VFS namespace as the kernel ABI |
| Windows NT | object manager, handle tables, async I/O completion | handle rights + async completion objects | registry/object-manager bloat |
| Plan 9 | per-process namespaces | optional namespace per task | everything-is-a-file dogma |

### Rules

1. **Measure first.** Every borrowed mechanism lands with a benchmark
   (IPC round-trip, syscall, context switch, fault latency) or a security test
   (fault containment, capability leak, W^X).
2. **License-clean.** Reimplement from the idea; vendor no foreign kernel code.
3. **Minimal core.** The microkernel keeps only mechanisms; policies and
   personalities live above it.
4. **Drop what loses.** A clever idea that costs more than the baseline is
   removed, not preserved for symmetry.
5. **Hardware security when available.** PAC/BTI, PAN/UAO, W^X, guard pages and
   zeroed allocations are enabled per platform; absence is reported, not
   assumed.

## Guardrails

* No BSD/XNU source is vendored; this is an interface/layout adaptation.
* The microkernel core never depends on POSIX policy.
* Linux ABI and native POSIX share one VFS/process implementation.
* No big-bang directory move: interfaces first, files second.
* Every claim in `STATUS.md` keeps its verification level; a layout is not a
  capability.
