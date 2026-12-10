#!/bin/sh
# Builds the freestanding Android property shim used by the bionic probe.
set -eu
root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
out=${1:-$root/build/bionic/libsilverprop.so}
clang --target=aarch64-linux-gnu -ffreestanding -fno-builtin -fPIC -nostdlib \
    -fuse-ld=lld -shared -Wl,-soname,libsilverprop.so \
    -o "$out" "$root/scripts/bionic/silverprop.c"
echo "silverprop: $out"
