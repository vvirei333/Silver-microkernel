# arch/aarch64 — current homes (migration in progress)

This directory will become the AArch64 architecture backend (boot stub,
exception vectors, MMU, context switch, GIC/timer glue). Per
`docs/ARCH_MAP.md` the move is gradual — one directory at a time, both
builds green after each step — so today the code still lives at:

| Target home | Current home |
|---|---|
| `arch/aarch64/boot/` | `kernel/boot/` (`asm.rs`, `mod.rs`, milestone wiring) |
| `arch/aarch64/mmu/` | `kernel/mach/mmu/` |
| `arch/aarch64/cpu/` (switch, SMP, atomics) | `kernel/mach/scheduler/switch.rs`, `kernel/mach/smp.rs`, `kernel/mach/lse.rs`, `kernel/platform/cache.rs`, `kernel/platform/timer.rs` |
| `arch/aarch64/interrupts/` | `kernel/platform/interrupts.rs`, `drivers/irq/gic*.rs`, `kernel/mach/exceptions.rs` |

Nothing here compiles yet; this README pins the target layout so moves
land in reviewed steps instead of a big-bang restructure. The x86_64 side
already lives in `../x86_64/` as a working crate and is being split into
`boot/cpu/interrupts/mmu` modules the same way.
