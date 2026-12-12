#!/usr/bin/env python3
"""Builds a consistent **GSI** Android SFS image for the Silver Linux ABI.

The previous image mixed the Lenovo device's `/system/lib64` and framework
jars (built for the Snapdragon ARMv8.2 baseline) with GSI pieces. This script
takes one coherent closure instead: the crDroid GSI's `/system` plus the GSI
APEX payloads (ART, runtime, i18n, tzdata, conscrypt). A GSI is compiled for
a generic arm64 baseline, so it also runs on QEMU's cortex-a72.

The GSI ships no prebuilt boot image (a user build compiles one at first
boot), so the launcher asks ART to initialise **without an image** in
interpreter mode and with a GC that does not need userfaultfd.

Usage:
  build_gsi_image.py --gsi <gsi-root/system> \
      --art <extracted com.android.art root> \
      --apex-dir <dir with com.android.*/root> \
      --out android-gsi.img [--size-mib 768]

The apex roots are directory trees extracted from each `.apex`
(`apex_payload.img` via debugfs). Guest `/apex/<name>/...` is stored as the
image's `<name>/...`, because the kernel mounts the same SFS root at /system
and /apex.
"""
import argparse
import mmap
import os
import struct
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import sfs_inject as S

BLOCK = 512
MAGIC = 0x53465321
INODE_SIZE = 64

LD_CONFIG = """\
# Single merged namespace for the image-less GSI bring-up. Everything the
# runtime needs lives under /system or /apex; isolation is added later.
dir.system = /system/bin
dir.system = /system/xbin
dir.system.lib = /system/lib64
dir.system.lib = /apex/com.android.runtime/lib64/bionic

[system]
namespace.default.isolated = false
namespace.default.visible = true
namespace.default.search.paths = /system/lib64
namespace.default.search.paths += /system/lib64/hw
namespace.default.search.paths += /system/lib64/drm
namespace.default.search.paths += /apex/com.android.runtime/lib64/bionic
namespace.default.search.paths += /apex/com.android.art/lib64
namespace.default.search.paths += /apex/com.android.i18n/lib64
namespace.default.search.paths += /apex/com.android.conscrypt/lib64
namespace.default.search.paths += /apex/com.android.tzdata/lib64
namespace.default.search.paths += /apex/com.android.os.statsd/lib64
namespace.default.search.paths += /apex/com.android.profiling/lib64
namespace.default.search.paths += /apex/com.android.adbd/lib64
namespace.default.permitted.paths = /system/lib64
namespace.default.permitted.paths += /system/framework
namespace.default.permitted.paths += /system/etc
namespace.default.permitted.paths += /apex
namespace.default.permitted.paths += /data
"""

BOOTCLASSPATH = [
    "/apex/com.android.art/javalib/core-oj.jar",
    "/apex/com.android.art/javalib/core-libart.jar",
    "/apex/com.android.art/javalib/okhttp.jar",
    "/apex/com.android.art/javalib/bouncycastle.jar",
    "/apex/com.android.art/javalib/apache-xml.jar",
    "/apex/com.android.conscrypt/javalib/conscrypt.jar",
    "/apex/com.android.i18n/javalib/core-icu4j.jar",
    "/system/framework/framework.jar",
    "/system/framework/framework-graphics.jar",
    "/system/framework/framework-location.jar",
    "/system/framework/framework-ondeviceintelligence-platform.jar",
    "/system/framework/ext.jar",
    "/system/framework/telephony-common.jar",
    "/system/framework/voip-common.jar",
    "/system/framework/ims-common.jar",
]

ZYGOTE_SH = """\
#!/system/bin/sh
# Launch zygote from the image-less GSI closure.
export ANDROID_ROOT=/system
export ANDROID_DATA=/data
export LD_LIBRARY_PATH=/system/lib64:/apex/com.android.runtime/lib64/bionic:/apex/com.android.art/lib64:/apex/com.android.i18n/lib64:/apex/com.android.conscrypt/lib64:/apex/com.android.tzdata/lib64
export BOOTCLASSPATH="{bootclasspath}"
exec /system/bin/app_process64 -Xzygote \\
    -Ximage:/system/framework/arm64/boot.art -XjdwpProvider:none -Xgc:MS \\
    /system/bin --zygote --nice-name=zygote64 "$@"
"""


def format_image(path: str, mib: int, inodes: int) -> None:
    total_blocks = mib * 1024 * 1024 // BLOCK
    bitmap_blocks = (total_blocks + 7) // 8 // BLOCK + 1
    inode_blocks = (inodes * INODE_SIZE + BLOCK - 1) // BLOCK
    data_start = 1 + bitmap_blocks + inode_blocks
    with open(path, "wb") as handle:
        handle.truncate(total_blocks * BLOCK)
    handle = open(path, "r+b")
    data = mmap.mmap(handle.fileno(), 0)
    struct.pack_into("<I", data, 0, MAGIC)
    struct.pack_into("<I", data, 8, BLOCK)
    struct.pack_into("<I", data, 12, total_blocks)
    struct.pack_into("<I", data, 16, 0)
    struct.pack_into("<I", data, 20, inodes)
    struct.pack_into("<I", data, 24, 1)
    struct.pack_into("<I", data, 28, 1 + bitmap_blocks)
    struct.pack_into("<I", data, 36, data_start)
    root_off = (1 + bitmap_blocks) * BLOCK
    struct.pack_into("<I", data, root_off, 2)  # INODE_KIND_DIR
    for block in range(data_start):
        data[BLOCK + block // 8] |= 1 << (block % 8)
    data.flush()
    data.close()
    handle.close()


def guest_target(target: str, source_roots) -> str:
    for root in source_roots:
        if target.startswith(root + "/"):
            return "/" + target[len(root) + 1:]
        if target == root:
            return "/"
    return target


def add_tree(image, source: str, guest: str, source_roots) -> None:
    if os.path.islink(source):
        image.write_link_at(guest.strip("/"), guest_target(os.readlink(source), source_roots))
        return
    if os.path.isdir(source):
        if guest.strip("/"):
            image.mkdir(guest.strip("/"))
        for name in sorted(os.listdir(source)):
            add_tree(image, os.path.join(source, name), guest.rstrip("/") + "/" + name, source_roots)
        return
    if not os.path.isfile(source):
        return
    with open(source, "rb") as handle:
        payload = handle.read()
    image.write_file_at(guest.strip("/"), payload)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--gsi", required=True, help="gsi-root/system")
    parser.add_argument("--art", required=True, help="extracted com.android.art root")
    parser.add_argument("--apex-dir", required=True, help="contains <name>/root trees")
    parser.add_argument("--shim-dir", default="", help="libsilver*.so preload shims")
    parser.add_argument("--boot-image-dir", default="", help="dex2oat boot image output")
    parser.add_argument("--apex-info", default="", help="apex-info-list.xml matching the boot image")
    parser.add_argument("--ld-config", default="", help="linker namespace config (device ld.config.txt)")
    parser.add_argument("--out", required=True)
    parser.add_argument("--size-mib", type=int, default=1024)
    parser.add_argument("--inodes", type=int, default=16384)
    args = parser.parse_args()

    format_image(args.out, args.size_mib, args.inodes)
    image = S.Image(args.out)
    gsi = os.path.abspath(args.gsi)
    # Absolute symlinks in an extracted tree point at the extraction root
    # (``.../gsi-root/system/...``, ``.../gsi-root/apex/...``). Convert them
    # back to guest-absolute paths by stripping the tree's base directory.
    roots = [os.path.dirname(gsi)]

    tree = os.path.join(gsi, "lib64")
    add_tree(image, tree, "lib64", roots)
    add_tree(image, os.path.join(gsi, "framework"), "framework", roots)
    add_tree(image, os.path.join(gsi, "etc"), "etc", roots)
    add_tree(image, os.path.join(gsi, "usr"), "usr", roots)
    for name in ("app_process64", "sh", "toybox"):
        add_tree(image, os.path.join(gsi, "bin", name), "bin/" + name, roots)
    # The GSI's /system/bin/linker64 is a symlink to the runtime APEX. The
    # kernel's ELF loader wants a real file for PT_INTERP, so install the
    # runtime linker under that name too.
    runtime_linker = os.path.join(args.apex_dir, "com.android.runtime", "root", "bin", "linker64")
    add_tree(image, runtime_linker, "bin/linker64", roots)

    apex_roots = {
        "com.android.art": os.path.abspath(args.art),
    }
    for name in os.listdir(args.apex_dir):
        root = os.path.join(args.apex_dir, name, "root")
        if os.path.isdir(root):
            apex_roots[name] = os.path.abspath(root)
    for name, root in apex_roots.items():
        add_tree(image, root, name, [root])

    if args.ld_config:
        with open(args.ld_config, "rb") as handle:
            config = handle.read()
        image.write_file_at("etc/ld.config.txt", config)
        image.write_file_at("etc/ld.config.arm64.txt", config)
        image.write_file_at("etc/ld.config.vndk_lite.txt", config)

    if args.apex_info:
        with open(args.apex_info, "rb") as handle:
            image.write_file_at("apex-info-list.xml", handle.read())

    if args.shim_dir:
        for name in sorted(os.listdir(args.shim_dir)):
            if name.startswith("libsilver") and name.endswith(".so"):
                with open(os.path.join(args.shim_dir, name), "rb") as handle:
                    image.write_file_at("lib64/" + name, handle.read())

    # A GSI's preloaded-classes list covers every jar in its full boot class
    # path (adservices, media, wifi, ...). This closure has a smaller boot
    # class path, so preloading a class from a missing jar throws
    # NoClassDefFoundError and kills zygote. An empty list is valid: classes
    # are still resolved lazily from the image/jars.
    image.write_file_at("etc/preloaded-classes", b"")

    if args.boot_image_dir:
        for name in sorted(os.listdir(args.boot_image_dir)):
            path = os.path.join(args.boot_image_dir, name)
            if os.path.isfile(path) and name.startswith("boot"):
                with open(path, "rb") as handle:
                    payload = handle.read()
                image.write_file_at("framework/arm64/" + name, payload)
                # ART resolves a named image component relative to the image
                # directory plus the ISA directory; the device layout keeps
                # them in one directory, but the runtime also probes
                # <image_dir>/<isa>/<component>. Cover both.
                image.write_file_at("framework/arm64/arm64/" + name, payload)
    else:
        # A user-build ART refuses to initialise without a boot image and the
        # GSI ships none (a real first boot runs odrefresh). Touch the default
        # location so the runtime's "default boot image" lookup is non-empty
        # and lets -Xnoimage-dex2oat take the image-less path.
        image.write_file_at("framework/arm64/boot.art", b"")

    if not args.ld_config:
        image.write_file_at("etc/ld.config.arm64.txt", LD_CONFIG.encode())
        image.write_file_at("etc/ld.config.txt", LD_CONFIG.encode())
    image.write_file_at(
        "bin/zygote-gsi.sh",
        ZYGOTE_SH.format(bootclasspath=":".join(BOOTCLASSPATH)).encode(),
    )
    image.save()
    print(f"image: {args.out} ({args.size_mib} MiB)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
