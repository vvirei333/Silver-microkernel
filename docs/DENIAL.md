# History: the Denial WM experiment (parked)

Status: **HISTORICAL**, closed 2026-12. Nothing in the current build, image
configuration or test suite depends on it.

Denial (`denialwm/denial`) was a Smithay-based Wayland compositor with an
embedded Flutter engine. It was tried as a desktop userspace on Silver through
the Linux ABI and glibc stack, and it drove the kernel's DRM/KMS path far
enough to start the engine session. The first frame was never reached: the
compositor stopped dispatching the Wayland client after the registry
handshake, so no atomic commit followed engine start.

The project direction has since moved to an **Android 16 personality**
(see [ANDROID_PERSONALITY.md](ANDROID_PERSONALITY.md)): AOSP userland in EL0
over framed IPC, delegated capabilities and shared buffers, with the kernel
staying Android-agnostic. The Linux ABI remains available for Debian/glibc
stacks; the old Denial build scripts under `tools/` are legacy artifacts and
are not part of the current flow.
