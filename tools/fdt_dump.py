"""Extract and dump FDT blobs out of a Qualcomm dtb.img / dtbo.img.

Usage:
    python tools/fdt_dump.py FILE [--grep TEXT] [--list]

The Qualcomm images are either a bare FDT, a table of FDT offsets, or a
concatenation of FDTs, so the tool does not trust the container header: it
scans for the FDT magic and follows each header's own total size.
"""

import struct
import sys

FDT_MAGIC = b"\xd0\x0d\xfe\xed"


def be32(buf, off):
    return struct.unpack_from(">I", buf, off)[0]


class Node:
    def __init__(self, name, parent):
        self.name = name
        self.parent = parent
        self.props = {}
        self.children = []

    @property
    def path(self):
        parts = []
        node = self
        while node is not None and node.name:
            parts.append(node.name)
            node = node.parent
        return "/" + "/".join(reversed(parts))


def parse_fdt(blob):
    off_struct = be32(blob, 8)
    off_strings = be32(blob, 12)
    size_strings = be32(blob, 32)
    strings = blob[off_strings:off_strings + size_strings]
    root = Node("", None)
    stack = [root]
    pos = off_struct
    while True:
        token = be32(blob, pos)
        pos += 4
        if token == 1:  # FDT_BEGIN_NODE
            end = blob.index(b"\0", pos)
            name = blob[pos:end].decode("utf-8", "replace")
            pos = (end + 4) & ~3
            node = Node(name, stack[-1])
            stack[-1].children.append(node)
            stack.append(node)
        elif token == 2:  # FDT_END_NODE
            stack.pop()
        elif token == 3:  # FDT_PROP
            length = be32(blob, pos)
            nameoff = be32(blob, pos + 4)
            pos += 8
            data = blob[pos:pos + length]
            pos = (pos + length + 3) & ~3
            end = strings.index(b"\0", nameoff)
            name = strings[nameoff:end].decode("utf-8", "replace")
            stack[-1].props[name] = data
        elif token == 4:  # FDT_NOP
            continue
        elif token == 9:  # FDT_END
            break
        else:
            raise ValueError("bad token %d at %d" % (token, pos - 4))
    # The struct block opens with the unnamed real root; the pseudo-root only
    # exists to simplify parsing.
    while not root.props and len(root.children) == 1:
        root = root.children[0]
    return root


def render(data):
    if len(data) and data[-1:] == b"\0" and b"\0" not in data[:-1]:
        return '"%s"' % data[:-1].decode("utf-8", "replace")
    cells = [be32(data, i) for i in range(0, len(data) - len(data) % 4, 4)]
    if len(cells) * 4 == len(data) and cells and len(cells) <= 8:
        return "<" + " ".join("0x%x" % c for c in cells) + ">"
    return data.hex()


def walk(node):
    yield node
    for child in node.children:
        yield from walk(child)


def main():
    path = sys.argv[1]
    grep = None
    if "--grep" in sys.argv:
        grep = sys.argv[sys.argv.index("--grep") + 1].lower()
    only_list = "--list" in sys.argv
    model = None
    if "--model" in sys.argv:
        model = sys.argv[sys.argv.index("--model") + 1].lower()
    blob = open(path, "rb").read()

    starts = []
    index = blob.find(FDT_MAGIC)
    while index >= 0:
        starts.append(index)
        index = blob.find(FDT_MAGIC, index + 4)

    if not starts:
        print("no FDT found")
        return 1

    trees = []
    for start in starts:
        total = be32(blob, start + 4)
        if total < 64 or start + total > len(blob):
            continue
        try:
            trees.append((start, total, parse_fdt(blob[start:start + total])))
        except Exception as error:  # noqa: BLE001 - diagnostic tool
            print("blob at %#x unparsable: %s" % (start, error))

    print("%d FDT(s)" % len(trees))
    for start, total, root in trees:
        model_text = root.props.get("model", b"").rstrip(b"\0").decode("utf-8", "replace")
        if model and model not in model_text.lower():
            continue
        compatible = root.props.get("compatible", b"")
        print("\n=== %#x  %d bytes\n    model %s\n    compatible %s" % (
            start, total, render(root.props.get("model", b"")), render(compatible)))
        if only_list:
            continue
        for node in walk(root):
            text = " ".join([node.path] + [k for k in node.props])
            if grep and grep not in text.lower():
                continue
            print("\n%s {" % node.path)
            for key, value in node.props.items():
                shown = render(value)
                if len(shown) > 400:
                    shown = shown[:400] + "..."
                print("    %s = %s;" % (key, shown))
    return 0


if __name__ == "__main__":
    sys.exit(main())
