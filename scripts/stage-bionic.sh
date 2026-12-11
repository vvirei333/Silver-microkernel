#!/bin/sh
# Stage the bionic runtime used by the opt-in `bionic-probe` image.
#
#   SERIAL=HA2C7R5Q scripts/stage-bionic.sh
#
# Pulls the GSI's linker, `service` and the library closure into build/bionic.
# The image embeds them into /system and can then try an unmodified AOSP
# libbinder client. Nothing here is committed: build/bionic is git-ignored.
set -eu
SERIAL=${SERIAL:-$(adb devices | awk 'NR>1 && $2=="device" {print $1; exit}')}
[ -n "$SERIAL" ] || { echo "stage-bionic: no device" >&2; exit 1; }
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
OUT=$ROOT/build/bionic
mkdir -p "$OUT"

pull() {
    path=$1
    name=$(basename "$path")
    adb -s "$SERIAL" exec-out "su -c 'cat $path'" > "$OUT/$name" 2>/dev/null || true
    if [ "$(wc -c < "$OUT/$name")" -lt 1000 ]; then
        rm -f "$OUT/$name"
        echo "stage-bionic: missing $path" >&2
    fi
}

# Main executables and interpreter.
pull /system/bin/service
pull /system/bin/servicemanager
pull /apex/com.android.runtime/bin/linker64
# Direct dependencies of `service`, `servicemanager` and `libbinder`.
for lib in \
    libc.so libm.so libdl.so libdl_android.so libc++.so libstdc++.so \
    libutils.so libcutils.so liblog.so libbase.so libbinder.so \
    libapexsupport.so libvndksupport.so libvintf.so libtinyxml2.so libz.so \
    libselinux.so libperfetto_c.so libpcre2.so libpackagelistparser.so; do
    if [ -e "/system/lib64/$lib" ]; then :; fi
    pull "/system/lib64/$lib"
done
# `ld-android.so` is the linker's own soname; provide it as a copy.
[ -e "$OUT/linker64" ] && cp "$OUT/linker64" "$OUT/ld-android.so"

echo "stage-bionic: $(find "$OUT" -maxdepth 1 -type f | wc -l) files in $OUT"
