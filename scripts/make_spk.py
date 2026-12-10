#!/usr/bin/env python3
"""Pack a directory tree into a Silver package (.spk).

Format (little-endian), designed for streaming installs on the guest:

    magic   4  b"SPK1"
    version 2  = 1
    flags   2  = 0
    count   4  number of entries
    entry..:
        name_len 2
        kind     1   0 file, 1 executable, 2 symlink
        reserved 1
        size     8   payload bytes
        name     name_len bytes, "/"-separated, relative, no "." or ".."
        payload  size bytes (symlink: target path)
    crc32   4  CRC-32 of every byte before this field

The guest streams entries in order, so installing never holds the whole
package in memory. Names are validated on both sides; the CRC catches a
truncated or corrupted download before any file is executed.

Usage:
    make_spk.py OUT.spk ROOT_DIR EXEC_REL_PATH [--name NAME]
"""
import os
import struct
import sys
import zlib

MAGIC = b"SPK1"
VERSION = 1
MAX_NAME = 255


def fail(message):
    sys.stderr.write("make_spk: %s\n" % message)
    raise SystemExit(1)


def walk(root):
    """Yields (relative_path, kind, payload_or_None) in stable order."""
    for base, dirs, files in os.walk(root, followlinks=False):
        dirs.sort()
        files.sort()
        rel_base = os.path.relpath(base, root)
        rel_base = "" if rel_base == "." else rel_base.replace(os.sep, "/")
        # Directories are implicit on install; only files and symlinks matter.
        for name in files:
            full = os.path.join(base, name)
            rel = (rel_base + "/" + name).lstrip("/")
            if os.path.islink(full):
                yield rel, 2, os.readlink(full).encode()
            else:
                with open(full, "rb") as handle:
                    yield rel, 0, handle.read()


def main():
    if len(sys.argv) < 4:
        fail(__doc__)
    out, root, exec_rel = sys.argv[1], sys.argv[2], sys.argv[3]
    if not os.path.isdir(root):
        fail("root is not a directory: %s" % root)
    exec_rel = exec_rel.replace(os.sep, "/").lstrip("/")

    entries = []
    seen = set()
    total = 0
    for rel, kind, payload in walk(root):
        parts = rel.split("/")
        if any(part in ("", ".", "..") for part in parts):
            fail("unsafe path: %r" % rel)
        if len(rel) > MAX_NAME:
            fail("name too long: %r" % rel)
        if rel in seen:
            fail("duplicate entry: %r" % rel)
        seen.add(rel)
        if rel == exec_rel:
            kind = 1
        entries.append((rel, kind, payload))
        total += len(payload)

    if exec_rel and exec_rel not in seen:
        fail("exec entry not found in root: %s" % exec_rel)
    if not entries:
        fail("nothing to pack")

    blob = bytearray()
    blob += MAGIC
    blob += struct.pack("<HHI", VERSION, 0, len(entries))
    for rel, kind, payload in entries:
        name = rel.encode()
        blob += struct.pack("<HBBQ", len(name), kind, 0, len(payload))
        blob += name
        blob += payload
    blob += struct.pack("<I", zlib.crc32(bytes(blob)) & 0xFFFFFFFF)

    with open(out, "wb") as handle:
        handle.write(blob)
    print(
        "packed %d entries, %d payload bytes, %d total -> %s"
        % (len(entries), total, len(blob), out)
    )


if __name__ == "__main__":
    main()
