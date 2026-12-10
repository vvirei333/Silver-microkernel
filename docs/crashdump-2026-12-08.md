# Crash dump report — 2026-12-08 02:04 UTC+3

## Device
- Lenovo Legion Y700 tablet, model TB321FU (ADB `HA2C7R5Q`), SoC family
  "pineapple"/"cliffs" (SM8550). The `TB321FU` strings inside `rawdump` are
  therefore this tablet's own, not foreign data: the dump is genuine.

## What the host says
- The tablet (Lenovo Legion Y700) hard-reset while crosvm was starting the guest with
  `--pmem path=/data/local/tmp/silver/denial.img,ro=true` added to the
  normal `--block` line.
- `ro.boot.bootreason = reboot`, `sys.boot.reason = reboot`,
  `persist.sys.boot.reason.history = reboot,1796684706 / reboot,shell,...`.
- `/sys/fs/pstore` is empty; no kernel panic was captured by pstore.
- Guest serial file was 0 bytes: the guest never printed anything, so crosvm
  died before or during early guest bring-up.
- Dump partitions were read:
  - `/dev/block/sda15` (`pstoredump`, 128 MiB) → empty of any signature.
  - `/dev/block/sda14` (`rawdump`, 256 MiB) → host log fragments.
- Saved on the phone as `/data/local/tmp/silver/{pstoredump,rawdump}.bin`
  and pulled to `/tmp/crashdump/rawdump.bin` (256 MiB).

## The only relevant evidence in rawdump
```
gh_rsc_mgr hypervisor:qcom,resource-manager-rpc@...:
    RM rejected message 51000015. Error: 11
gunyah_share: crosvm is gone but the RM still refuses label=525824 (-22)
    — leaving it to VM teardown
[drm:sde_vm_mem_release_notification_handler:43]
    mem release notification for tag: 0 0
```
This appears in the *post-reset* boot log (~3.29 s), i.e. the new boot found a
Gunyah VM/label leaked by the previous, hard-reset session and cleaned it up.
No guest-side `WEREWOLF`, `SILVERDB`, `virtio-pmem` or panic signatures are
present in the dump: the previous guest never produced output.

## Interpretation
- `--pmem` is not a drop-in extra on this Gunyah/crosvm build together with a
  `--block` device backed by the same 2 GiB file. crosvm exited almost
  immediately; the leaked Gunyah resource (label 525824) then blocked normal
  VM teardown and the host (tablet) ended in a hard reset (PS_HOLD/watchdog), which
  wipes pstore.
- The earlier block-throttling investigation is therefore not the cause of
  this reset; this reset is a host/Gunyah resource-management failure.

## Files
- `/tmp/crashdump/rawdump.bin` — pulled raw dump.
- Phone: `/data/local/tmp/silver/rawdump.bin`,
  `/data/local/tmp/silver/pstoredump.bin`.
- Guest last-known state: SILVERDB ring still shows seq 38 code 0x46 from the
  previous non-pmem boot; `serial-guest.log` (02:04) is 0 bytes.

## Next steps (no --pmem until proven safe)
1. Keep the product boot on the working virtio-blk path.
2. Fix throughput there: batch multi-sector reads (one request for 64 KiB
   instead of 128 sectors) and cache triple/double indirect tables; this
   removes the ~2 ms/512 B round trip without a new device model.
3. Add a persistent guest crash journal (panic code + last N log bytes into
   reserved disk sectors) so a Gunyah reset still leaves a dump the host can
   read; pstore does not survive this failure mode.
4. If virtio-pmem is retried, use it *instead of* `--block` for the root
   (not both on the same file) and verify crosvm/Gunyah teardown first.
