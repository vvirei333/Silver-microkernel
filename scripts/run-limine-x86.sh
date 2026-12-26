#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMAGE="${LIMINE_IMAGE:-$ROOT/target/silver-limine-x86_64.img}"
VARS="${LIMINE_VARS:-$ROOT/target/limine-vars.fd}"
VIRTIO_DISK="${SILVER_X86_VIRTIO_DISK:-$ROOT/target/virtio-blk-test.raw}"
KERNEL="$ROOT/arch/x86_64/target/x86_64-unknown-none/release/silver_x86_limine"
ROOTFS_MODULE="${SILVER_X86_ROOTFS_MODULE:-$ROOT/../WerewolfOS/build/pc-alpine-x86_64/werewolf-pc-alpine-x86_64.tar}"

[[ -x /usr/bin/limine ]] || { echo "missing limine" >&2; exit 1; }
[[ -r /usr/share/limine/BOOTX64.EFI ]] || { echo "missing Limine BOOTX64.EFI" >&2; exit 1; }
if [[ "${SILVER_X86_LIMINE_REBUILD:-1}" == 1 ]]; then
    (cd "$ROOT" && SILVER_X86_LIMINE=1 RUSTFLAGS='-C relocation-model=static' \
      cargo build --release --target x86_64-unknown-none \
      --manifest-path arch/x86_64/Cargo.toml)
    cp "$ROOT/arch/x86_64/target/x86_64-unknown-none/release/silver_x86_boot" "$KERNEL"
fi
[[ -r "$KERNEL" ]] || { echo "build x86 kernel first: $KERNEL" >&2; exit 1; }
[[ -r "$ROOTFS_MODULE" ]] || { echo "missing PC rootfs module: $ROOTFS_MODULE" >&2; exit 1; }
if [[ ! -e "$VIRTIO_DISK" ]]; then
    truncate -s 64M "$VIRTIO_DISK"
fi

mkdir -p "$ROOT/target"
rm -f "$IMAGE"
truncate -s 64M "$IMAGE"
mkfs.fat -F 32 -n SILVER "$IMAGE" >/dev/null
WORK="$(mktemp -d /tmp/silver-limine.XXXXXX)"
trap 'rm -rf "$WORK"' EXIT
mkdir -p "$WORK/EFI/BOOT" "$WORK/boot"
cp /usr/share/limine/BOOTX64.EFI "$WORK/EFI/BOOT/BOOTX64.EFI"
cp "$ROOT/limine.conf" "$WORK/limine.conf"
cp "$KERNEL" "$WORK/boot/silver_x86_limine"
cp "$ROOTFS_MODULE" "$WORK/boot/werewolf-pc-alpine-x86_64.tar"
mcopy -i "$IMAGE" -s "$WORK"/* ::/ >/dev/null
cp /usr/share/edk2/x64/OVMF_VARS.4m.fd "$VARS"
echo "limine_image=$IMAGE"
echo "kernel=$KERNEL"
echo "bootloader=/EFI/BOOT/BOOTX64.EFI"
echo "config=/limine.conf"
echo "status=ready for OVMF"

if [[ "${1:-}" == "--run" ]]; then
    exec qemu-system-x86_64 -machine q35,accel=kvm:tcg -m 256M \
        -drive if=pflash,format=raw,readonly=on,file=/usr/share/edk2/x64/OVMF_CODE.4m.fd \
        -drive if=pflash,format=raw,file="$VARS" \
        -drive format=raw,file="$IMAGE" \
        -drive if=none,id=virtio_test,format=raw,file="$VIRTIO_DISK" \
        -device virtio-blk-pci,drive=virtio_test,disable-legacy=on \
        -display none -serial stdio -monitor none -no-reboot
fi
