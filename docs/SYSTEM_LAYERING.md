# WerewolfOS system layering

This note adapts the useful idea from [iOS SDK Architecture](https://dev.to/binoy123/ios-sdk-architecture-3h11): define stable boundaries between layers so each component depends on a small contract. WerewolfOS keeps its own names, ABI, and implementation.

## Layers

| Layer | Owns | Contract to the next layer |
|---|---|---|
| Hardware and firmware | CPU, memory map, interrupt controller, timers, boot data | Device tree and platform interfaces |
| Silver kernel mechanisms | address spaces, scheduling, IPC, capabilities, interrupts, VFS, block and display primitives | syscall ABI and kernel object contracts |
| System ABIs | native Silver calls and Linux compatibility | stable process, file, memory, signal, and device semantics |
| OS services | init, device naming, networking, authentication, session/seat management | service IPC, sockets, files, and capability transfer |
| Device and media services | input, graphics, audio, codecs, compositor integration | documented device/service protocols |
| Shell and SDK | native tools, Wayland/Flutter shell, configuration and app-facing libraries | user-facing APIs and app packaging |
| Applications | native and Linux applications | public OS APIs only |

## Rules that protect the boundaries

1. Hardware discovery feeds platform drivers; product profiles do not select raw MMIO or grant authority.
2. Kernel mechanisms enforce permissions. UI state, profile names, and service conventions are never security checks.
3. Native and Linux ABI adapters translate into shared kernel mechanisms rather than duplicating memory, scheduling, or device policy.
4. Services receive object handles and capabilities through explicit transfer; they do not infer access from path names alone.
5. Each public ABI change has compatibility notes and a focused probe. Unsupported security operations return an error instead of false success.
6. Denial remains a userspace compositor and shell. It consumes Wayland, DRM/KMS, input, and session services through ordinary contracts.

## Adoption sequence

- Keep `docs/ARCHITECTURE.md` as the system map and `docs/SECURITY.md` as the authority model.
- For each subsystem change, identify the owning layer, public contract, and verification command in `docs/STATUS.md`.
- Split code into crates only when the boundary is real and independently buildable; avoid moving files just to imitate another SDK's directory tree.
