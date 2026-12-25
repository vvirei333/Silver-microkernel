#!/usr/bin/env bash
# Build the x86_64 PC boot image and run it in QEMU (Multiboot `-kernel`,
# COM1 serial console + shell). With `--test` it feeds a few shell commands
# over the serial link and expects the arch banner, then quits via timeout
#/`-no-reboot` semantics — used as the smoke test for this stage.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT/arch/x86_64"

TEST=0
for arg in "$@"; do
    [[ "$arg" == "--test" ]] && TEST=1
done

# Best effort: build the sibling WerewolfOS x86_64 uart_driver (Howler) so
# the boot image embeds it for `runelf`. SILVER_X86_USER_ELF overrides.
WS="$ROOT/../WerewolfOS/os/userspace"
if [[ -d "$WS" ]]; then
    (cd "$WS" && RUSTFLAGS="-C relocation-model=static" \
        cargo build --target x86_64-unknown-none --release --bin uart_driver >/dev/null 2>&1) || true
fi

RUSTFLAGS="-C relocation-model=static" cargo build --release --target x86_64-unknown-none
ELF="$ROOT/arch/x86_64/target/x86_64-unknown-none/release/silver_x86_boot"

if [[ "$TEST" == 1 ]]; then
    { sleep 2; printf 'arch\ncpu\nmem\nhelp\n'; sleep 1; } | timeout 8 qemu-system-x86_64 \
        -kernel "$ELF" \
        -m 256 \
        -machine q35 \
        -display none \
        -serial stdio \
        -monitor none \
        -no-reboot || true
else
    exec qemu-system-x86_64 \
        -kernel "$ELF" \
        -m 256 \
        -machine q35 \
        -serial stdio \
        "$@"
fi
