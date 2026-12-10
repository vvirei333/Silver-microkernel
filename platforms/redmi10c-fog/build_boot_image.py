#!/usr/bin/env python3
"""Build an Android boot image v3 for the fog/rain bring-up.

The bootloader on the Redmi 10C accepts a v3 image with an empty ramdisk
(the same shape as the historical mkbootimg outputs in out/). This avoids a
host mkbootimg dependency on Windows and keeps the image reproducible.
"""

from __future__ import annotations

import argparse
import struct
from pathlib import Path

PAGE = 4096
HEADER_SIZE = 1580


def pad(data: bytes, page: int = PAGE) -> bytes:
    return data + b"\0" * ((-len(data)) % page)


def build(kernel: bytes, cmdline: str) -> bytes:
    if len(kernel) < 0x40 or kernel[0x38:0x3C] != b"ARM\x64":
        raise SystemExit("kernel does not carry the arm64 Image header magic")
    if len(cmdline.encode()) >= 1536:
        raise SystemExit("cmdline is too long")
    header = struct.pack(
        "<8sIIII4II1536s",
        b"ANDROID!",
        len(kernel),
        0,  # empty ramdisk
        0,  # os_version
        HEADER_SIZE,
        0,
        0,
        0,
        0,
        3,  # header_version
        cmdline.encode(),
    )
    assert len(header) == HEADER_SIZE, len(header)
    # Android boot image v3 places the kernel at the first page boundary after
    # the fixed header, not immediately after the 1580 header bytes. ABL reads
    # the kernel there; a header+kernel concatenation silently hangs at the
    # boot logo because the bytes at 0x1000 are not an arm64 Image.
    return pad(pad(header) + kernel)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kernel", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--cmdline", default="console=ttyMSM0,115200n8")
    args = parser.parse_args()

    image = build(args.kernel.read_bytes(), args.cmdline)
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_bytes(image)
    print(f"built {args.output} ({len(image)} bytes, kernel {args.kernel.stat().st_size})")


if __name__ == "__main__":
    main()
