#!/usr/bin/env bash
# Inventory reproducible UEFI test prerequisites without changing the current
# Multiboot boot chain. The EFI loader is a later stage.
set -euo pipefail

OVMF_CODE="${OVMF_CODE:-/usr/share/edk2/x64/OVMF_CODE.4m.fd}"
OVMF_VARS="${OVMF_VARS:-/usr/share/edk2/x64/OVMF_VARS.4m.fd}"

command -v qemu-system-x86_64 >/dev/null || {
    echo "missing qemu-system-x86_64" >&2
    exit 1
}
[[ -r "$OVMF_CODE" ]] || { echo "missing OVMF code: $OVMF_CODE" >&2; exit 1; }
[[ -r "$OVMF_VARS" ]] || { echo "missing OVMF vars: $OVMF_VARS" >&2; exit 1; }

echo "uefi_firmware=available"
echo "ovmf_code=$OVMF_CODE"
echo "ovmf_vars=$OVMF_VARS"
echo "boot_contract=kernel/platform/uefi_boot.rs"
echo "status=EFI loader not installed; Multiboot remains the active boot path"
