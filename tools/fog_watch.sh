#!/usr/bin/env bash
# Capture a RAM-only fog boot and collect the next Android boot's pstore logs.
# This script never flashes or writes a boot/system partition.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
IMAGE="${1:-$ROOT/redmi10c_poc/out/boot-reset-log.img}"
OUT="${2:-$ROOT/redmi10c_poc/logs}"
ADB="${ADB:-adb}"
FASTBOOT="${FASTBOOT:-fastboot}"
mkdir -p "$OUT"

wait_device() {
    local tool="$1" pattern="$2" timeout="$3" start
    start="$(date +%s)"
    while (( $(date +%s) - start < timeout )); do
        if "$tool" devices -l 2>/dev/null | rg -q "$pattern"; then return 0; fi
        sleep 1
    done
    return 1
}

if [[ ! -s "$IMAGE" ]]; then
    echo "Missing boot image: $IMAGE" >&2
    exit 2
fi

if "$ADB" devices -l | rg -q '\sdevice\s'; then
    "$ADB" reboot bootloader
elif ! "$FASTBOOT" devices -l | rg -q '\sfastboot\s'; then
    echo "Connect the phone with USB debugging enabled or in fastboot mode." >&2
    exit 3
fi

if ! wait_device "$FASTBOOT" '\sfastboot\s' 45; then
    echo "Phone did not appear in fastboot; no image was sent." >&2
    exit 4
fi

"$FASTBOOT" boot "$IMAGE"
printf 'RAM boot started: %s\n' "$IMAGE"

if ! wait_device "$ADB" '\sdevice\s' 210; then
    echo "Android did not return within 210 seconds; check the phone screen." >&2
    exit 5
fi

stamp="$(date -u +%Y%m%dT%H%M%SZ)"
"$ADB" shell getprop ro.product.device > "$OUT/$stamp.device.txt" 2>&1 || true
"$ADB" logcat -b all -d > "$OUT/$stamp.logcat.txt" 2>&1 || true
"$ADB" shell 'for f in /sys/fs/pstore/* /proc/last_kmsg; do [ -r "$f" ] && { echo "===== $f ====="; cat "$f"; }; done' \
    > "$OUT/$stamp.pstore.txt" 2>&1 || true
echo "Captured logs under $OUT/$stamp.*"
echo "If pstore is permission-denied, enable root adb or collect it from a rooted Android shell."
