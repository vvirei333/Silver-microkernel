# Security review — 2026-12-09

## Scope and evidence

Static review of the Linux `prctl(2)` compatibility handler, followed by a
release AArch64 `no_std` build. This review does not claim a complete audit,
a runtime syscall test, or a physical-device validation.

## Finding: unsupported `prctl` options returned success

The previous handler returned zero for every option except seccomp set/get.
That made unsupported requests such as `PR_SET_NO_NEW_PRIVS` appear to succeed
without recording the state or enforcing its exec-time security contract. It
also made `PR_GET_SECCOMP` treat `arg2` as a user pointer, although Linux returns
the seccomp mode as the syscall result. Applications could therefore rely on a
security property that the kernel did not provide, or misread the query.

### Change

The handler now reports `ENOSYS` for unavailable policy-setting and process-name
operations, validates the supported value ranges, returns the implemented
disabled values for seccomp/no-new-privs/dumpability queries, and returns
`EINVAL` for unknown options. Dispatch passes all three relevant argument
registers through. This follows a fail-closed compatibility rule: a syscall
must not claim a security policy is active when no enforcement exists.

### Verification and limits

The current tree has no focused runtime `prctl` probe. The latest `cargo build --release --target aarch64-unknown-none --no-default-features --features no_std,linux-abi`
passed for the final dispatch-argument adjustment. No dedicated runtime `prctl` probe was present or run. A complete
security review still needs dedicated coverage for syscall argument validation,
capability handles, DMA ownership, and cross-task operations.
