#!/bin/sh
# Builds the freestanding Android property shim used by the bionic probe.
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
out=${1:-$root/build/bionic/libsilverprop.so}
clang --target=aarch64-linux-gnu -ffreestanding -fno-builtin -fPIC -nostdlib \
    -fuse-ld=lld -shared -Wl,-soname,libsilverprop.so \
    -o "$out" "$root/scripts/bionic/silverprop.c"
clang --target=aarch64-linux-gnu -ffreestanding -fno-builtin -fPIC -nostdlib \
    -fuse-ld=lld -shared -Wl,-soname,libsilverlog.so \
    -o "${out%/*}/libsilverlog.so" "$root/scripts/bionic/silverlog.c"
echo "silverprop: $out"
boot=${out%/*}/libsilverboot.so
# Link against libbinder on purpose: the preload must initialise the same
# libbinder instance the executable later uses. Asking for it here makes the
# dynamic linker load (and reuse) that instance in the preload's namespace.
clang++ --target=aarch64-linux-gnu -ffreestanding -fno-exceptions -fno-rtti \
    -fno-threadsafe-statics -fPIC -nostdlib -fuse-ld=lld -shared \
    -Wl,-soname,libsilverboot.so -Wl,--no-as-needed \
    -L"$root/build/bionic" -l:libbinder.so \
    -o "$boot" "$root/scripts/bionic/silverboot.cc"
echo "silverboot: $boot"
