#!/bin/sh
# Short commands for building and booting Silver.
#
#   scripts/dev.sh build [qemu|vm|linux]   release build of one profile
#   scripts/dev.sh test                    host tests + both kernel builds
#   scripts/dev.sh image [path]            Gunyah VM image (default silver-vm.img)
#   scripts/dev.sh qemu [plain|linux]      boot QEMU (linux profile by default)
#
# Profiles:
#   qemu       no_std console OS
#   vm         Gunyah VM + Android personality (legacy feature set)
#   linux      Linux ABI (run foreign ELFs from /sfs)
#   android    Android userland, host/QEMU placement
#   android-vm Android userland, Gunyah/CrosVM placement
#
# `android` and `android-vm` differ ONLY in where the image is placed: the
# feature list is identical, so the same userland runs the same way on the
# tablet and in QEMU. Neither enables `smp`: both machines boot one vCPU.
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

target=aarch64-unknown-none
elf=target/$target/release/silver_microkernel
profile=${2:-qemu}

build() {
    case "$1" in
        qemu)
            cargo build --release --target "$target" \
                --no-default-features --features no_std
            ;;
        vm)
            SILVER_LINK_PA=0x80600000 SILVER_DRAM_BASE=0x80000000 \
                SILVER_KERNEL_VIRT_BASE=0 \
                cargo build --release --target "$target" \
                --no-default-features --features no_std,gunyah-vm,android-personality,linux-abi,binder-probe
            ;;
        linux)
            cargo build --release --target "$target" \
                --no-default-features --features no_std,linux-abi
            ;;
        android)
            cargo build --release --target "$target" \
                --no-default-features \
                --features no_std,android-personality,linux-abi,binder-probe,bionic-probe
            ;;
        android-vm)
            SILVER_LINK_PA=0x80600000 SILVER_DRAM_BASE=0x80000000 \
                SILVER_KERNEL_VIRT_BASE=0 \
                cargo build --release --target "$target" \
                --no-default-features \
                --features no_std,gunyah-vm,android-personality,linux-abi,binder-probe,bionic-probe
            ;;
        *)
            echo "dev.sh: unknown profile '$1' (qemu|vm|linux|android|android-vm)" >&2
            exit 1
            ;;
    esac
}

run_qemu() {
    build "${1:-qemu}"
    qemu-system-aarch64 \
        -machine virt -cpu cortex-a72 -smp 1 -m 1024M \
        -kernel "$elf" \
        -drive file=disk.img,format=raw,if=none,id=hd \
        -device virtio-blk-pci,drive=hd \
        -display none -serial mon:stdio
}

case "${1:-help}" in
    build)
        build "$profile"
        ;;
    test)
        (cd userspace/android-proto && cargo test)
        build qemu
        build linux
        ;;
    image)
        out=${2:-silver-vm.img}
        build android-vm
        python3 scripts/make_image.py \
            --dram-base 0x80600000 --elf "$elf" --out "$out"
        echo "image: $out"
        ;;
    qemu)
        # The plain profile boots the native console; the linux profile is
        # needed for `linuxrun`, so it is the useful default.
        run_qemu "${2:-linux}"
        ;;
    help|*)
        cat <<'USAGE'
dev.sh build [qemu|vm|linux|android|android-vm]
                               release build of one profile
dev.sh test                    host tests + both kernel builds
dev.sh image [path]            Gunyah VM image (default silver-vm.img)
dev.sh qemu [plain|linux|android]
                               boot QEMU (linux profile by default)
USAGE
        ;;
esac
