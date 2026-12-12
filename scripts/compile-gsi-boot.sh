#!/bin/bash
# Compiles the GSI boot image on an Android device (this is a *host-side*
# step: it needs the GSI dex2oat plus its libs pushed to /data/local/tmp/gsi,
# and a property shim that reports ro.dalvik.vm.enable_uffd_gc=false).
#
# Why the shim: this kernel has no userfaultfd. ART's arm64 build uses the
# read barrier (gUseReadBarrier=true) when UFFD GC is unavailable, but the
# GSI's dex2oat compiles with concurrent-copying=false unless it sees the
# property as false. Preloading libsilverprop (built from
# scripts/bionic/silverprop.c with the UFFD property false) makes dex2oat
# emit concurrent-copying=true, which is what the runtime validates.
#
# The output files are pulled to the host and installed by
# scripts/build_gsi_image.py --boot-image-dir.
set -eu

J=/data/local/tmp/gsi/jars
O=/data/local/tmp/gsi/out
D=/data/local/tmp/gsi
mkdir -p "$O"
rm -f "$O"/*

export LD_LIBRARY_PATH="$D/lib64:/system/lib64:/apex/com.android.runtime/lib64/bionic"
export LD_CONFIG_FILE="$D/ld.config.txt"
export LD_PRELOAD="$D/libsilverprop-false.so"

exec "$D/bin/dex2oat64" \
  --image="$O/boot.art" \
  --base=0x60000000 \
  --oat-file="$O/boot.oat" \
  --dex-file="$J/core-oj.jar" --dex-location=/apex/com.android.art/javalib/core-oj.jar \
  --dex-file="$J/core-libart.jar" --dex-location=/apex/com.android.art/javalib/core-libart.jar \
  --dex-file="$J/okhttp.jar" --dex-location=/apex/com.android.art/javalib/okhttp.jar \
  --dex-file="$J/bouncycastle.jar" --dex-location=/apex/com.android.art/javalib/bouncycastle.jar \
  --dex-file="$J/apache-xml.jar" --dex-location=/apex/com.android.art/javalib/apache-xml.jar \
  --dex-file="$J/conscrypt.jar" --dex-location=/apex/com.android.conscrypt/javalib/conscrypt.jar \
  --dex-file="$J/core-icu4j.jar" --dex-location=/apex/com.android.i18n/javalib/core-icu4j.jar \
  --dex-file="$J/framework.jar" --dex-location=/system/framework/framework.jar \
  --dex-file="$J/framework-graphics.jar" --dex-location=/system/framework/framework-graphics.jar \
  --dex-file="$J/framework-location.jar" --dex-location=/system/framework/framework-location.jar \
  --dex-file="$J/framework-ondeviceintelligence-platform.jar" --dex-location=/system/framework/framework-ondeviceintelligence-platform.jar \
  --dex-file="$J/ext.jar" --dex-location=/system/framework/ext.jar \
  --dex-file="$J/telephony-common.jar" --dex-location=/system/framework/telephony-common.jar \
  --dex-file="$J/voip-common.jar" --dex-location=/system/framework/voip-common.jar \
  --dex-file="$J/ims-common.jar" --dex-location=/system/framework/ims-common.jar \
  --instruction-set=arm64 \
  --instruction-set-variant=generic \
  --instruction-set-features=default \
  --compiler-filter=speed \
  --runtime-arg -Xmx512m \
  --android-root=/system
