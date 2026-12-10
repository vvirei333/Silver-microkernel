#!/bin/bash
# Conservative lean profile for a no-GMS crDroid/AOSP tablet.
# Usage: tools/android-lean.sh [serial]
# Every change is reversible with: adb shell pm enable <package>
set -u
ADB=(adb)
[ -n "${1:-}" ] && ADB=(adb -s "$1")
say() { "${ADB[@]}" "$@"; }
disable=(
  com.android.printspooler
  com.android.dreams.basic
  com.android.dreams.phototable
  com.android.wallpaper.livepicker
  com.android.wallpaperbackup
  com.android.egg
  com.android.traceur
  com.android.bookmarkprovider
  com.android.stk
  com.android.cellbroadcastreceiver
)
for p in "${disable[@]}"; do
  if say shell pm disable-user --user 0 "$p" >/dev/null 2>&1; then
    echo "disabled $p"
  else
    echo "skip     $p"
  fi
done
# Modest, reversible UI trim; 1.0 restores stock.
say shell settings put global window_animation_scale 0.5
say shell settings put global transition_animation_scale 0.5
say shell settings put global animator_duration_scale 0.5
echo "lean profile applied"
