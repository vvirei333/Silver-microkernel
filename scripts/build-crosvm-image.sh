#!/usr/bin/env bash
# Build the Silver arm64 Image for the crosvm + Gunyah guest on the Y700.
#
# The payload is loaded at 0x80600000 inside the shim's DRAM window, which
# starts at 0x80000000. These are *link-time* values: without them the image
# links at the fog default 0x40080000 and the boot stub correctly parks after
# the placement check (marker 'B') because the actual PC does not match.
set -euo pipefail

cd "$(dirname "$0")/.."

FEATURES=${FEATURES:-no_std,crosvm,kirby}
LINK_PA=${SILVER_LINK_PA:-0x80600000}
DRAM_BASE=${SILVER_DRAM_BASE:-0x80000000}
OUT=${OUT:-silver.img}
TARGET=aarch64-unknown-none
BIN="target/$TARGET/release/silver_microkernel"

SILVER_LINK_PA="$LINK_PA" SILVER_DRAM_BASE="$DRAM_BASE" \
    cargo build --release --target "$TARGET" \
    --no-default-features --features "$FEATURES"

if command -v aarch64-linux-gnu-objcopy >/dev/null 2>&1; then
    OBJCOPY=aarch64-linux-gnu-objcopy
elif command -v llvm-objcopy >/dev/null 2>&1; then
    OBJCOPY=llvm-objcopy
else
    OBJCOPY=objcopy
fi
"$OBJCOPY" -O binary "$BIN" "$OUT"

# Refuse to hand out an image whose link address is not the crosvm payload slot.
if command -v aarch64-linux-gnu-objdump >/dev/null 2>&1; then
    lma=$(aarch64-linux-gnu-objdump -h "$BIN" | awk '/\.text/ {print $5; exit}')
    echo "link PA: 0x$lma (expected ${LINK_PA#0x})"
    if [ "$((16#${lma#0x}))" != "$((LINK_PA))" ]; then
        echo "error: .text LMA does not match SILVER_LINK_PA" >&2
        exit 1
    fi
fi

echo "built $OUT ($(stat -c%s "$OUT") bytes) for crosvm/Gunyah"
