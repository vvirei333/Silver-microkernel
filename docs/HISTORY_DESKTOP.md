# History: the parked desktop experiment

Status: **HISTORICAL**, closed 2026-12. Nothing in the current build, image
configuration or test suite depends on it.

An earlier attempt ran a Smithay-based Wayland compositor with an embedded
Flutter engine as the desktop userspace, through the Linux ABI and glibc
stack. It drove the kernel's DRM/KMS path far enough to start the engine
session, but the first frame was never reached: the compositor stopped
dispatching the Wayland client after the registry handshake.

The project direction has since moved to an **Android 16 personality**
(see [ANDROID_PERSONALITY.md](ANDROID_PERSONALITY.md)): AOSP userland in EL0
over framed IPC, delegated capabilities and shared buffers, with the kernel
staying Android-agnostic. The Linux ABI remains available for Debian/glibc
stacks; the old desktop build scripts under `tools/` are legacy artifacts.
