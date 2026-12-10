# M3 audit — static pass, 2026-12-04

Scope: source review of the shipped tree while the Rust toolchain and QEMU are
not installed on the audit host. This is a **static** pass only; M2's dynamic
gates (security 6/6, 200k fuzz cases, 26/26 matrix, `cargo test --lib` 223)
are referenced from [`../M2.4/README.md`](../M2.4/README.md), not rerun here.

Not covered: `src/fts_touch.rs` (uncommitted, parked Redmi 10C work), desktop stack
userspace, hardware-only paths.

## Snapshot

```
22a6e093838543303292ceefc6ef8dfbabdb7c410f9d09080fabb981054af9bf  linux_abi/mod.rs
2f00f060b9e1c40c599992918d2a619cc3aa980bd35dbe2d6df2c1e54308f0e5  linux_abi/dispatch.rs
aed59588838a665e8e9c927eb0b9acf19257ab3dc4571755bf107c24d349c5f5  linux_abi/fs.rs
be70a2c2743fef6e12543d6c21d1cdacb69abdf9f47f513f5a2b69e4eaf27708  mmu/mod.rs
8eb2e0c777ea5f7e9b5f8406b3549225f0789dd1ec595eba2a6a326155ca87d8  pl011.rs
0b01d3c38f518a021c432374f78c50fe41068492dd2dd911a953de13989b49df  capability.rs
```

## Findings

| ID | Severity | Where | What |
|---|---|---|---|
| S1 | **Medium** | `linux_abi/mod.rs:97,107`, `linux_abi/dispatch.rs:165-205` | `TRACE_RING` and `FAIL_RING` are `static mut` arrays written from every Linux syscall under only an atomic index. Two CPUs can write the same slot concurrently; that is a Rust data race (UB) and can produce torn diagnostic records. |
| S2 | Low | `linux_abi/fs.rs:220,299,306` | `sendfile`/`copy_file_range` ignore `copy_to_user` failure for the user offset pointers. The copy succeeds and returns a byte count while the caller's offset is stale; a bad/unmapped offset pointer should be `EFAULT`, and a concurrent unmap is a TOCTOU. |
| S3 | Low (planned M3) | `scheduler/mod.rs:3450`, `capability.rs` | DMA sharing is task-lifetime only; there is no per-region revocation. This is the documented M3 hand-off (`CAP_DMA_SHARE` + revocation), not a new break, but teardown/revoke must be proven by a test. |
| S4 | Info | 84 `static mut` sites | Most are boot-only or already under a `SpinLock` (e.g. `PL011 RX_QUEUE` uses `RX_LOCK`, MMU registry uses `PAGE_TABLE_FRAMES`). Each remaining site needs a written invariant; prefer `UnsafeCell` wrappers or atomics. |
| S5 | Info | 544 `unsafe` occurrences; MMU 64, scheduler 56 | Expected for page tables/context switch, but the tree has no enforced `// SAFETY:` policy. Add a CI grep for `unsafe` without a preceding safety comment and review new sites. |
| S6 | Perf | `mmu` fault path / SFS | Lazy file-backed faults read SFS under the BKL (M2.3 gap #11). Not a boundary break; measure and move I/O outside the BKL or use a per-file lock. |
| S7 | Positive | `user_memory`, `linux_abi/fs.rs`, `linux_signal.rs` | User pointers are centralized through `copy_from_user`/`copy_to_user`; `readv`/`writev` clamp to 64 iovecs; PSTATE is sanitized on `rt_sigreturn`; the syscall path contains no `panic!` (the only one is boot-time `reloc.rs:282`). |

## Recommended verification

1. **ring_smp** — 4 CPUs hammering traced syscalls while a dump reads the ring;
   fails on torn/mixed records. Then fix S1 with a lock or per-CPU rings.
2. **sendfile_bad_offset** — pass an unmapped offset pointer; expect `EFAULT`,
   not success.
3. **munmap_toctou** — already planned in `tests/security/README.md`; covers
   the S2 class at the copy-out boundary.
4. **dma_revoke** — grant a region, revoke/exit the owner, prove the recipient
   can no longer map or read it (S3).
5. **sigreturn_pc** and **send_spam** — already planned; keep them in the M3
   gate.

## Verdict

No new trust-boundary break was found in the statically reviewed paths. S1 is
the only concurrency/UB finding and is in diagnostic code; S2 is an API
correctness issue. M3 should be considered open until S1 is fixed and the
planned dynamic probes run on the real kernel.
