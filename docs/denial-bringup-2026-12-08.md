# Denial bring-up log — 2026-12-08 (evening)

Companion to `block-fix-2026-12-08.md`. This covers the work after the block
fix and what now blocks the first Denial frame.

## 1. The block deadline was firing immediately

`CNTFRQ_EL0` reads as **0 under Gunyah**. The timer module already falls back
to 19.2 MHz, but the new virtio-blk deadline read the register directly:

    let frequency = read CNTFRQ_EL0;      // 0
    deadline = cntpct + frequency / 5;    // == now

Every request therefore timed out on its first poll. Boot "passed" the small
reads only because seed/mount data was partly cached, then stalled as soon as
a fresh read was needed.

Fix: `timer::counter_hz()` publishes the same 19.2 MHz fallback `timer::init`
uses; the block driver takes its deadline from that.

## 2. `used.idx` is not a usable completion signal on this Gunyah build

Waiting for the used-ring index stalled requests forever: the guest never
observes the index update, even though the device has finished. This matches
the earlier note in the driver.

What does land reliably is the **DMA'd status byte**. The driver now uses the
per-descriptor-triplet status slot only (`request + 16 + head/3`), polls it
with a 200 ms `CNTPCT` deadline, and never looks at `used.idx`.

With that:
- `seed_apps`, SFS mounts and the ELF loader complete on boots where they used
  to stall.
- The loader reaches `ELF path=/sfs/sbin/init`, resolves the symlink, and
  starts reading the program image.
- No recovery storm (`STALLED` stays 0 while progress is being made).

## 3. Console / serial behaviour

- Product images are `fog-quiet`: kernel `console::write_str` is discarded by
  design. Only direct `ns16550` markers and EL0 `write()`/`sys_print` survive.
- EL0 output is routed through the Howler IPC sink. It works, but the UART
  sometimes stops mid-line and crosvm stops draining the serial file. The
  guest keeps running (host CPU time grows), so this is an output-path stall,
  not a kernel hang. Do not trust "serial ended" as "guest died".
- `--serial type=file` and `type=stdout` both show the same mid-line stop.

## 4. Host RAM inspection — useful but dangerous

The crosvm guest-RAM memfd is visible from the host:

    /proc/<crosvm>/maps -> memfd:crosvm_guest  (506 MB, file offset 0x600000)
    guest PA 0x80600000 == file offset 0x600000
    guest PA X          == file offset X - 0x80000000

Reading it (`od -j ... /proc/<pid>/fd/6`) worked well enough to confirm
`REQUESTS`, `INTERVAL_TICKS` and a boot stage counter. But **every session in
which the memfd was read ended with the tablet hard-resetting**, including one
during a single VM run. Reaction: stop using host memfd reads on the live
tablet until Gunyah sharing is understood. The technique is kept here only as
a future option for a disposable/unprotected VM.

## 5. Where the boot stops now

After a fresh reboot, the last observed stage was **inside `seed_apps()`**
(stage 4 of the mount block). Earlier boots complete `seed_apps` in seconds;
on others it never returns. The block layer is not reporting `STALLED`, and
`REQUESTS` advances before the stall, so this is either:

- one uncommon read in a bundle that the device never completes (status byte
  never lands), or
- a ramfs allocation loop in `seed_apps` on that boot.

Next: add `ns16550` markers inside `seed_apps` (per bundle) and inside the SFS
read that follows, so the failing file is named. Do **not** re-read the guest
memfd.

## 6. Image state

- `build/vanillamicrokernel.img`, `build/microkernelfull.img`,
  `build/WerewolfOS.img` rebuilt from cleaned sources (no debug markers).
- `build/werewolf-alpine-glibc-denial.img` has the original `boot-session`
  restored (the sleep-300 diagnostic script is gone).
- `build/WerewolfOS.img` md5 `32bf8c28...` was the last image on the tablet.

## 7. Rules learned

- Never combine `--pmem` with `--block`.
- One VM start per shell; `kill -9` leaks Gunyah labels, cleared only by a
  tablet reboot.
- Reboot, then `insmod gunyah-kvcalloc-gki-6.1.ko` and
  `gunyah-host-share-gki-6.1.ko`, then `ulimit -l unlimited`,
  `DROIDVM_SHIM_PARCEL_MB=512`.
- Serial can lie. Prefer a second signal (VNC frame, host CPU time) before
  concluding the guest is dead.

---

## 8. Later session: the real remaining crash

After cleaning all temporary markers, the product build reaches
`WEREWOLF: starting Denial session...` and then faults while loading the
Linux init image. The guest prints, repeatedly:

    EXC kind=0000000000000000 esr=0000000086000006
        elr=ffff000080601a00 far=ffff000080601a00

Decode:
- ESR `0x86000006`: EC = 0x21, **instruction abort from a lower EL**,
  ISS = 6 (translation fault, level 2).
- ELR = FAR = `0xffff000080601a00`, which is
  `exception_vectors + 0x200` (the "Current EL with SPx, synchronous" slot)
  in the kernel image (`__kernel_start = 0xffff000080600000`).

So an EL0 task ends up executing a kernel virtual address (the vector table)
and faults; the handler prints, but the fault repeats instead of halting.
This is the actual reason the screen stays black: the kernel never reaches
deniald.

What is already ruled out:
- Not the block deadline: `CNTFRQ_EL0 = 0` was fixed with `counter_hz()`.
- Not `used.idx` completion: status-byte completion is in place.
- Not the serial link alone: disk marks (`SILVERDB` in the last 16 sectors)
  independently showed the last block request was in flight / just
  completed, so the guest really was stalled/crashed, not only UART loss.
- Not cache maintenance: removing `dc ivac`/`dsb` from the poll path moved the
  stall but did not remove the crash; maintenance is restored.
- Not request size: stalls happened both with 16-sector and 128-sector
  batches.

Likely area: the EL0 exception return / saved context after `exec`, or the
user entry/stack mapping for the PIE init. The next probe must dump the saved
frame (SPSR, SP_EL0, x0..x30) at the *first* exception and then halt, instead
of re-entering the vector.

## 9. Safe diagnostics from now on

- UART is not trustworthy near failures.
- Do **not** read `/proc/<crosvm>/fd/6` (guest memfd): repeated host resets.
- Use the `SILVERDB` disk-mark ring: write a small code per stage, then read
  the last 16 sectors of `denial.img` with `dd` (safe while the VM runs).
- Halt on the first kernel fault; a repeated EXC hides the original frame.

## 10. Hang narrowed (but not finally fixed)

The boot reaches `WEREWOLF` and then stops with no further serial output.
Experiments and what they rule out:

1. **Status poll cache maintenance.** Removing `dc ivac` from the poll
   (reading the DMA'd byte directly) did not remove the stop.
2. **`recover()` reset.** Recovery is now skipped on a failed request
   (fail-stop instead of an in-place reset) — a reset begins with an MMIO
   read that can block forever if the transport is the wedged part. The stop
   remained.
3. **Device lock.** The `DEVICE_LOCK` spin is now bounded (10M); the stop
   remained.
4. **Console/IPC backpressure.** EL0 output now writes straight to the UART
   instead of the Howler IPC mailbox; the stop remained.
5. **GPU/DRM.** The colour bars appear with `--gpu`; without GPU the stop is
   the same.
6. **Serial sink vs file.** `type=sink` lets the kernel reach the GPU
   colour-bar test; `type=file` stops at `WEREWOLF`. That difference may be
   output pressure, not the root cause.
7. **Idle log dump.** A kernel idle-loop hook that replays
   `/tmp/{openrc-sysinit,seatd,deniald}.log` never fired, which suggests the
   CPU is not reaching the idle task (IRQs off or a task spinning in kernel)
   rather than deniald merely blocking.

The intermittent EL1 fault (ESR 0x8600000x at ELR = `exception_vectors+0x200`)
is a separate/derived failure. One captured frame: task id 2, SPSR
`0x620003c5` (EL1h, DAIF masked), SP_EL0 `0x13003fea0`, empty argv. That is a
kernel-mode context that tried to fetch the vector page; it points at a
context/TLB or stack problem rather than a userspace bug.

Current code state after this session:
- status-byte completion, no per-poll `dc ivac` (coherent shared blob assumed);
- one data invalidate on successful reads;
- fail-stop on request error, bounded device-lock spin;
- direct EL0 console writes (no IPC sink);
- first-fault latch + frame fields in `silver_handle_exception`;
- `MAX_SECTORS = 128`, cache maintenance in `clean`/`invalidate` (not called
  from the status poll).

Next probes:
- Audit every `save_and_disable_irq` section that can block/yield (SFS cache
  mutex, VFS mutex, block request). The timer sampler produced no samples
  after the spawn, so look for a path that leaves IRQs masked.
- Check whether the idle task is actually reached after `WEREWOLF` (a
  heartbeat written to the SILVERDB ring would answer this without UART).
- If the fault frame is captured again, print VBAR/TTBR1/SCTLR and `AT S1E1R`
  for ELR (the run that had those prints did not reproduce the fault).
