# Android personality on Silver

Status: **SKELETON**, 2026-12-09. The kernel is unchanged and contains no
Android code. What exists is an EL0 service manager and a framed protocol; it
registers with Scout as `android.servicemanager`. Target Android is **AOSP 16
(API 36)**, the same userspace generation as the stock ZUXOS build.

## Principle

Silver is the mechanism layer. Android is a **personality**: one userspace
world among several, exactly like XNU hosts Darwin without XNU containing
Darwin's frameworks. The kernel may implement generic primitives that Android
happens to need (IPC endpoints, shared memory objects, fences, resource
groups); it must not grow an `#ifdef ANDROID` or a Zygote-shaped special case.

```
AOSP 16 userspace (bionic, servicemanager, zygote, ART, SurfaceFlinger)
        │  framed IPC / later shared buffers + handle rights
android_init (EL0, this skeleton)
        │  native Silver ABI: send / receive / register / lookup / cap_grant
Silver microkernel (mach core: tasks, threads, mailboxes, frames, caps)
```

## What is implemented now

- `userspace/android-proto` — `no_std`, host-tested framing: 32-byte frames,
  16-byte header, 16-byte chunk, transaction ids, in-order reassembly,
  fail-closed on gaps/oversize/foreign transactions.
- `userspace/src/android/mod.rs` — `ServiceManager` (register / lookup /
  unregister) and `Client` (request/reply with timeout).
- `userspace/src/bin/android_init.rs` — registers with the native name server
  and runs the manager. Supervised by `silverd` when the `android-personality`
  feature is on.
- Shared-buffer transactions (`Kind::TransactShared`): the client allocates a
  DMA run, grants it with `SYS_DMA_GRANT_SELF`, and the service maps it with
  `SYS_MAP_PHYS`. The phase-2 probe checks a 4 KiB buffer by checksum.
- Capability transactions (`Kind::TransactHandle`): the caller names the
  target task and rights; the service resolves the delegated capability in
  its own table with `SYS_CAP_FIND`. The capability id never crosses the wire,
  and an undelegated right is refused with `EPERM` (phase-3 probe covers both
  the positive and negative case).
- Binder-lite wire types (`android-proto::binder`): `BC_*`/`BR_*` commands,
  a 24-byte transaction header (code, flags, sender, data/offset sizes) and
  `(member, target)` offset pairs, host-tested. This is the bytes a
  `libbinder`-shaped caller will place inside a framed transaction; the
  kernel never parses them. Oneway calls are delivered without a reply, and a
  dead target produces `BR_DEAD_REPLY` (a oneway call is dropped).
- Shared-memory heap (`Kind::AllocBuffer`): the manager owns one fixed DMA
  pool and is the only personality task with `CAP_MMIO`. Clients lease a
  block, map it, and the manager re-leases the same range to the destination
  service when a shared transaction names it. The kernel now accepts a
  target-scoped `CAP_DMA_SHARE` lease as sufficient authority to map that
  range; `CAP_MMIO` remains required for allocating/owning DMA and for plain
  device mappings.
- Kernel wiring: program id 22 and feature-gated embedding only. No syscall,
  no scheduler, and no memory-management change.

`Transact` deliberately returns `ENOSYS`: a transaction that crosses a third
task needs a handle table with rights and a reply relay. Shipping the name
registry first keeps the seam honest.

## Kernel/Android boundary

| Android expectation | Silver mechanism | Where it belongs |
|---|---|---|
| binder nodes, refs, transactions | mailbox IPC + transaction framing | EL0 service (`android_init`, later `binder` task) |
| binder object handle | capability (`SYS_CAP_GRANT`) | kernel mechanism, EL0 policy |
| ashmem / memfd | shared memory object | kernel VM object, EL0 allocator service |
| dma-buf heaps | exported buffer object | kernel VM/IO, EL0 heap service |
| sync fences | generic fence/timeline object | kernel object, EL0 users |
| property, logd, tombstoned | ordinary services | EL0 |
| SELinux policy | generic MAC hook (LSM-shaped) | kernel hook, EL0 policy store |
| lowmemorykiller, wakelocks | resource-pressure and power hooks | kernel mechanism, EL0 policy |
| /proc, sysfs, cgroups | introspection + resource groups | BSD layer + EL0 |

AOSP accepts this shape because every row above is a **contract**, not a
syscall name. The personality translates contracts to Silver objects; the
kernel never learns what a "binder node" is.

## Guardrails: stay a microkernel

Android is the largest test of the personality model, so the kernel must not
grow into a second Linux:

- **No Android code in the kernel.** No binder driver, no ashmem/ion shim, no
  `#ifdef ANDROID`. The kernel exposes generic objects; binder, heaps and
  policies live in EL0.
- **Mechanism only.** Nodes, handles and rights are EL0 bookkeeping; the
  kernel checks capabilities, never Android semantics.
- **Capability-only authority.** No ambient root. Every mapping, DMA range,
  IRQ and device window is an explicit, revocable grant.
- **Compile-out.** `android-personality` is optional: with the feature off the
  kernel boots the console image and contains none of the personality code.
- **Measured, not asserted.** Each phase lands with numbers: IPC round-trip,
  shared-buffer switch, EL0 fault cost, idle RAM and boot time. A phase that
  cannot show its cost does not merge.
- **Fail closed.** Oversized payloads, unknown commands, foreign transactions
  and undelegated rights are refused, not clamped or guessed.
- **Size budget review.** Kernel growth is reviewed per phase; a helper that
  only one personality needs belongs in EL0.

### Baseline (QEMU TCG, 1 vCPU, 2026-12-10)

Recorded with the shell's `bench all` so later phases can be compared. These
are emulation numbers, not hardware; they bound regressions, not the product.

| Operation | ns/op | ops/s |
|---|---:|---:|
| syscall (`SYS_WHOAMI`) | 3321 | 301k |
| scheduler yield | 5416 | 185k |
| fs open+close (ram) | 13167 | 76k |
| vm warm touch (1 MiB) | 30 | 33.2M |
| memcpy 64 KiB | 257768 | 3.9k (242 MiB/s) |

Hardware numbers (tablet, KVM-backed QEMU) remain UNPROVEN and are reported
separately when measured.

## Lean shell policy

The product shell is AOSP 16 without GMS. "Lean" means no redundant services,
not a stripped-down unusable tablet:

- **Launcher:** one minimal launcher. No Pixel Launcher, no live wallpapers,
  no recommendation feeds.
- **Apps:** one app per job (Files, Gallery, Camera, Browser, Settings). No
  duplicate suites and no vendor store.
- **Services:** print spooler, screensavers, wallpapers backup, traceur and
  other unused system apps are disabled per user 0; telephony stays only if
  the SKU actually has a modem.
- **Keep working:** Wi-Fi, Bluetooth, display/120 Hz, audio, camera, stylus,
  split-screen/desktop mode. These are acceptance items, not optional.
- **Budget:** idle `system_server` + SystemUI + launcher should stay well
  under 1 GiB PSS on the tablet; measure before/after every debloat change.

`tools/android-lean.sh` is the conservative starting list; it only disables
apps that cannot break boot, and every removal is reversible with
`pm enable`.

## Security stance

"AOSP 16 as secure as XNU" is achievable but not automatic. It needs, in
order of value:

1. verified boot chain and a signed system image (Silver capability model
   makes ambient root unnecessary, which is a genuine advantage over Android
   on Linux);
2. SELinux (or an equivalent MAC) enabled and enforcing, per-domain, with
   `neverallow`-style compile-time policy checks;
3. per-process sandbox: no ambient file descriptors, explicit handle rights,
   seccomp-BPF equivalent at the personality boundary;
4. hardware mitigations: PAC/BTI, PAN/UAO, W^X, zeroed frames, guard pages,
   and MTE when the platform exposes it;
5. crash containment and a userspace watchdog instead of a single monolithic
   `init`.

The skeleton only proves point 3's shape (handles are explicit capabilities).
The rest stays on the roadmap and must be reported as unproven until tested.

## `/dev/binder` transport skeleton

The Linux ABI exposes `/dev/binder` (and `/dev/binderfs/binder`) as a synthetic
character device, but only as a *transport*:

- `BINDER_VERSION` reports protocol 8;
- `BINDER_SET_MAX_THREADS`, `BINDER_SET_CONTEXT_MGR` and `BINDER_THREAD_EXIT`
  are validated and accepted;
- `BINDER_WRITE_READ` validates the 48-byte `binder_write_read`, caps both
  buffers, and updates `write_consumed`/`read_consumed`.

The kernel deliberately does not parse commands, own handles or deliver
transactions. That contract is the seam for an EL0 broker built on
`android_proto::broker`: the same uapi bytes it already parses in host tests
will arrive through this device. Until the broker attaches, a write buffer is
consumed with no read events, which keeps a probing `libbinder` from spinning
and keeps binder semantics out of the microkernel.

### Embedded bridge probe

The `binder-probe` feature builds `tests/linux/binder.c` with the available
AArch64 GCC and seeds it as `/bin/linux-binder`; `binder` in Howl runs it. It
checks `BINDER_VERSION`, submits a real `BC_TRANSACTION` to handle 0 and
verifies the `getService("android.echo")` reply. In the identity VM profile the
probe is linked at `0x4000_0000` because slot 0 carries the kernel's MMIO
identity mapping, so a Linux ELF at `0x0040_0000` cannot be installed there.
The full path reports `BINDER BRIDGE PASS` inside the Gunyah VM without a disk.

### bionic runtime (`bionic-probe`)

`scripts/stage-bionic.sh` pulls the GSI's `linker64`, `service` and the library
closure into `build/bionic`; the opt-in `bionic-probe` feature embeds them under
`/system/bin` and `/system/lib64`. On the current tree the bionic linker starts,
loads every dependency including `libbinder`, passes RELRO, and scudo reserves
its ~8.6 GiB inside the sparse 512 GiB window. Tagged pointers work: `TCR_EL1`
has TBI0 and the fault path unmasks FAR before region lookup, so
`/system/bin/service list` now runs the whole runtime to completion and exits
0.

Two staging shims carry it the rest of the way, both outside the kernel IPC
architecture:

- `scripts/bionic/silverprop.c` is a freestanding `LD_PRELOAD` library that
  answers `__system_property_*`. There is no init and no property area, so
  libbinder used to block forever waiting for `servicemanager.ready`. It
  reports `servicemanager.installed=false` for now, which selects libbinder's
  no-service-manager path; flip it to `true` once a real servicemanager runs.
- `/dev/socket/logdw` is connected to a kernel log sink. liblog retries a
  missing logd without a bound, so the sink accepts the connection and drops
  records (bionic-probe images also mirror readable text to the console).

The remaining wall is the Android 16 **RPC servicemanager**. This GSI's
libbinder initialises `ProcessState` with the driver
`/dev/socket/rpc_servicemanager` and `defaultServiceManager()` waits for a
context object on that socket. `service list` therefore completes but lists no
services until either (a) the real `servicemanager` is staged (it binds that
socket and becomes the kernel context manager), or (b) an EL0 bridge speaks the
RPC binder protocol at `/dev/socket/rpc_servicemanager` and forwards to
`binderd`.

### Kernel binder transport from real libbinder

The GSI's libbinder now opens `/dev/binder` instead of falling back to the
Android 16 RPC servicemanager. Two kernel details made that possible:

- `faccessat("/dev/binder")` must report the driver present; libbinder probes
  it with `access()` before opening. Synthetic device nodes now include the
  binder family.
- The binder fd is mmap-able and the transaction buffers are materialised by
  the bridge: the write buffer's `data.ptr.buffer` parcel is inlined for the
  broker's parser, and each reply's `data.ptr.buffer` is rewritten to point at
  its copy inside the caller's read buffer. The uapi `binder_transaction_data`
  layout now matches the real 64-bit ABI (64-bit cookie, code at 16).

`service list` runs the whole runtime, performs real `BINDER_WRITE_READ`
transactions against `binderd`, prints `Found 0 services:`, and exits 0. The
external `/bin/linux-binder` probe still reports `BINDER BRIDGE PASS`. The
`silverboot` also initialises `ProcessState` with `/dev/binder`, fetches the
handle-0 context object and installs a C++ service-manager shim via
`setDefaultServiceManager`, so `defaultServiceManager()` no longer builds an
empty backend. The external probe exercises the same broker path and gets
`status=0, count=1`, so the kernel bridge and broker are sound. `service list`
still prints `Found 0 services` without issuing the AIDL transaction — the
wrapper's real AIDL manager is still empty, which is the next thing to fix.

### EL0 broker (`binderd`)

`binderd` is an ordinary supervised EL0 service. It registers as
`binder.broker`, owns a `Broker` with the AOSP context manager, and answers
requests whose payload is one `Kind::Binder` frame stream. A request carries
the client's `BINDER_WRITE_READ` write buffer; the reply carries the broker's
read buffer. Until the kernel bridge lands it also publishes `android.echo` on
handle 1, so `getService` + a transaction can be exercised end to end from a
native client.

## Staging

| Phase | Deliverable | Done when |
|---|---|---|
| 0 (now) | framing + name registry | host tests pass; `android_init` builds and registers |
| 1 | transaction relay with caller id | two EL0 tasks exchange a request/reply through the manager |
| 2 (done) | payload memory object | shared buffer through the manager's heap; 4 KiB checksum probe |
| 3 (done) | handle passing | `TransactHandle` resolves a delegated capability; undelegated rights fail with `EPERM` |
| 4 (done) | heap service | only the manager holds `CAP_MMIO`; clients map leased ranges without it |
| 4 | AOSP libbinder shim | unmodified `libbinder` client reaches a Silver-hosted service |
| 5 (wire done) | libbinder shim | binder-lite transactions, oneway and `BR_DEAD_REPLY` pass end to end; unmodified `libbinder` is next |
| 6 (shim started) | uapi codec + broker + IServiceManager | uapi in both directions, handle routing and AOSP `addService`/`getService`/`listServices` parcels are host-tested; the `/dev/binder` bridge and real `libbinder` are next |
| 6 | servicemanager + zygote bootstrap | `app_process` starts and registers |
| 6 | HAL shims (composer, input, audio, sensors) | SurfaceFlinger presents a software-composed frame |

Each phase is feature-gated and keeps the native configuration green. No phase
may add an Android branch to the kernel; if a mechanism is needed, it enters
the kernel with a generic name and a native test.

## Non-goals

- Porting a Pixel system image or a vendor blob set.
- Running Android's Linux kernel drivers unchanged.
- Making the native ABI look like binder. Binder semantics live above the
  framing, in EL0.
