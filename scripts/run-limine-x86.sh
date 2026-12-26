#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMAGE="${LIMINE_IMAGE:-$ROOT/target/silver-limine-x86_64.img}"
VARS="${LIMINE_VARS:-$ROOT/target/limine-vars.fd}"
VIRTIO_DISK="${SILVER_X86_VIRTIO_DISK:-$ROOT/target/virtio-blk-test.raw}"
KERNEL="$ROOT/arch/x86_64/target/x86_64-unknown-none/release/silver_x86_limine"
ROOTFS_MODULE="${SILVER_X86_ROOTFS_MODULE:-$ROOT/../WerewolfOS/build/pc-alpine-x86_64/werewolf-pc-alpine-x86_64.tar}"
BOOT_MODE="${SILVER_X86_BOOT_MODE:-silver}"

case "$BOOT_MODE" in
    silver|alpine-init|recovery) ;;
    *) echo "SILVER_X86_BOOT_MODE must be silver, alpine-init, or recovery" >&2; exit 1 ;;
esac

[[ -x /usr/bin/limine ]] || { echo "missing limine" >&2; exit 1; }
[[ -r /usr/share/limine/BOOTX64.EFI ]] || { echo "missing Limine BOOTX64.EFI" >&2; exit 1; }
if [[ "${SILVER_X86_LIMINE_REBUILD:-1}" == 1 ]]; then
    CARGO_FEATURES=()
    if [[ "${SILVER_X86_LINUX_TRACE:-0}" == 1 ]]; then
        CARGO_FEATURES+=(--features linux-trace)
    fi
    (cd "$ROOT" && SILVER_X86_LIMINE=1 RUSTFLAGS='-C relocation-model=static' \
      cargo build --release --target x86_64-unknown-none \
      --manifest-path arch/x86_64/Cargo.toml "${CARGO_FEATURES[@]}")
    cp "$ROOT/arch/x86_64/target/x86_64-unknown-none/release/silver_x86_boot" "$KERNEL"
fi
[[ -r "$KERNEL" ]] || { echo "build x86 kernel first: $KERNEL" >&2; exit 1; }
[[ -r "$ROOTFS_MODULE" ]] || { echo "missing PC rootfs module: $ROOTFS_MODULE" >&2; exit 1; }
ROOTFS_BYTES="$(stat -c %s "$ROOTFS_MODULE")"
KERNEL_BYTES="$(stat -c %s "$KERNEL")"
REQUIRED_MIB=$(( (ROOTFS_BYTES + KERNEL_BYTES + 32 * 1024 * 1024 + 1024 * 1024 - 1) / (1024 * 1024) ))
IMAGE_MIB="${LIMINE_ESP_MIB:-$(( REQUIRED_MIB > 128 ? REQUIRED_MIB : 128 ))}"
if [[ ! "$IMAGE_MIB" =~ ^[0-9]+$ ]] || (( IMAGE_MIB < REQUIRED_MIB )); then
    echo "LIMINE_ESP_MIB must be an integer >= $REQUIRED_MIB for kernel+rootfs modules" >&2
    exit 1
fi
if [[ ! -e "$VIRTIO_DISK" ]]; then
    truncate -s 64M "$VIRTIO_DISK"
fi

mkdir -p "$ROOT/target"
rm -f "$IMAGE"
truncate -s "${IMAGE_MIB}M" "$IMAGE"
mkfs.fat -F 32 -n SILVER "$IMAGE" >/dev/null
WORK="$(mktemp -d /tmp/silver-limine.XXXXXX)"
trap 'rm -rf "$WORK"' EXIT
mkdir -p "$WORK/EFI/BOOT" "$WORK/boot"
cp /usr/share/limine/BOOTX64.EFI "$WORK/EFI/BOOT/BOOTX64.EFI"
sed -E "s/(cmdline: werewolf\\.mode=)[a-z-]+/\\1$BOOT_MODE/" \
    "$ROOT/limine.conf" > "$WORK/limine.conf"
cp "$KERNEL" "$WORK/boot/silver_x86_limine"
cp "$ROOTFS_MODULE" "$WORK/boot/werewolf-pc-alpine-x86_64.tar"
mcopy -i "$IMAGE" -s "$WORK"/* ::/ >/dev/null
sha256sum "$IMAGE" > "$IMAGE.sha256"
cp /usr/share/edk2/x64/OVMF_VARS.4m.fd "$VARS"
echo "limine_image=$IMAGE"
echo "limine_image_sha256=$(cut -d' ' -f1 "$IMAGE.sha256")"
echo "kernel=$KERNEL"
echo "bootloader=/EFI/BOOT/BOOTX64.EFI"
echo "config=/limine.conf"
echo "boot_mode=$BOOT_MODE"
echo "esp_size_mib=$IMAGE_MIB"
echo "status=ready for OVMF"

if [[ "${1:-}" == "--run" || "${1:-}" == "--desktop-vm" ]]; then
    QEMU_RAM="${SILVER_X86_QEMU_RAM:-1G}"
    QEMU_DISPLAY=(-display none)
    QEMU_DEVICES=()
    if [[ "${1:-}" == "--desktop-vm" ]]; then
        QEMU_RAM=8G
        QEMU_DISPLAY=(-display gtk)
        QEMU_DEVICES=(-device virtio-vga -device virtio-keyboard-pci -device virtio-mouse-pci)
    fi
    exec qemu-system-x86_64 -machine q35,accel=kvm:tcg -m "$QEMU_RAM" \
        -drive if=pflash,format=raw,readonly=on,file=/usr/share/edk2/x64/OVMF_CODE.4m.fd \
        -drive if=pflash,format=raw,file="$VARS" \
        -drive format=raw,file="$IMAGE" \
        -drive if=none,id=virtio_test,format=raw,file="$VIRTIO_DISK" \
        -device virtio-blk-pci,drive=virtio_test,disable-legacy=on \
        "${QEMU_DEVICES[@]}" "${QEMU_DISPLAY[@]}" -serial stdio -monitor none -no-reboot
fi
