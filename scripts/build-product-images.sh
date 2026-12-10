#!/usr/bin/env bash
# Build the three product images. Only these names are supported.
#
#   vanillamicrokernel.img  minimal Silver microkernel (kernel space only)
#   microkernelfull.img     Silver + toolbox: every in-kernel feature and the
#                           full userspace toolset, but no graphical session
#   WerewolfOS.img          the full OS image: splash, Denial autostart,
#                           recovery support
#
# The 2 GiB Denial root filesystem is a separate artifact (the boot menu
# attaches it as virtio-blk); these are the three kernel payloads the APK can
# load for the three boot entries.
set -euo pipefail

cd "$(dirname "$0")/.."
OUT_DIR=${OUT_DIR:-build}
mkdir -p "$OUT_DIR"

build() {
    local name=$1 features=$2
    echo "== $name ($features)"
    FEATURES=$features OUT="$OUT_DIR/$name" scripts/build-crosvm-image.sh
}

# Minimal: no optional subsystems, no graphical session.
build vanillamicrokernel.img "no_std,crosvm,kirby"

# Full microkernel + toolbox: quiet product build with the complete kernel
# feature set, but it stops at the shell instead of starting Denial.
build microkernelfull.img "no_std,crosvm,kirby,fog-quiet"

# WerewolfOS: the product boot. recovery-dev is included only so a development
# image accepts a locally generated recovery request; a release build replaces
# it with a provisioned SILVER_BUNDLE_PUBKEY and signed requests.
build WerewolfOS.img "no_std,crosvm,kirby,fog-quiet,denial-autostart,recovery-dev"

ls -l "$OUT_DIR/vanillamicrokernel.img" "$OUT_DIR/microkernelfull.img" "$OUT_DIR/WerewolfOS.img"
