#!/usr/bin/env python3
"""Assert that a QEMU screendump contains real UI, not an all-black buffer.

    tools/check_frame.py /tmp/screen.ppm --min-percent 2

Accepts binary PPM (P6) as produced by the QEMU monitor `screendump` command.
Prints pixel statistics and exits 1 when the non-black ratio or the colour
count is below the requested floor, so a frame regression fails a script
instead of being judged by eye.
"""
import argparse
import sys


def read_ppm(path: str) -> tuple[int, int, bytes]:
    with open(path, "rb") as handle:
        magic = handle.readline().strip()
        if magic != b"P6":
            raise ValueError(f"{path}: expected binary PPM (P6), got {magic!r}")
        line = handle.readline()
        while line.startswith(b"#"):
            line = handle.readline()
        width, height = (int(piece) for piece in line.split())
        maxval = int(handle.readline())
        if maxval != 255:
            raise ValueError(f"{path}: only 8-bit PPM is supported (maxval {maxval})")
        data = handle.read()
    expected = width * height * 3
    if len(data) != expected:
        raise ValueError(f"{path}: expected {expected} pixel bytes, got {len(data)}")
    return width, height, data


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("image")
    parser.add_argument("--min-percent", type=float, default=2.0,
                        help="minimum non-black pixel percentage (default 2.0)")
    parser.add_argument("--min-colors", type=int, default=16,
                        help="minimum distinct RGB colours (default 16)")
    args = parser.parse_args()

    width, height, data = read_ppm(args.image)
    total = width * height
    non_black = 0
    colors = set()
    min_x = width
    min_y = height
    max_x = -1
    max_y = -1
    for index in range(total):
        pixel = data[index * 3:index * 3 + 3]
        if pixel == b"\x00\x00\x00":
            continue
        non_black += 1
        colors.add(pixel)
        x = index % width
        y = index // width
        min_x = min(min_x, x)
        max_x = max(max_x, x)
        min_y = min(min_y, y)
        max_y = max(max_y, y)

    percent = 100.0 * non_black / total if total else 0.0
    print(f"{args.image}: {width}x{height}, non-black {non_black}/{total} "
          f"({percent:.2f}%), colours {len(colors)}")
    if non_black:
        print(f"  content bbox x {min_x}..{max_x}, y {min_y}..{max_y}")
    ok = percent >= args.min_percent and len(colors) >= args.min_colors
    print("FRAME", "OK" if ok else "BLANK")
    return 0 if ok else 1


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError) as error:
        print(f"check_frame: {error}", file=sys.stderr)
        sys.exit(2)
