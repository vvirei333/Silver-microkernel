#!/usr/bin/env python3
"""Inspect a live Android device tree for the fog bring-up (read-only).

Accepts either a flattened DTB (`/sys/firmware/fdt`) or the directory view
(`/proc/device-tree`). Prints exactly the resources Silver binds at boot:

  * panel: the `cont_splash`/`splash` reservation and the DSI panel geometry;
  * touch: the `focaltech,...` node and its reset/IRQ/VDD GPIOs;
  * bus: the `spi-gpio` pins, when the tree has one;
  * pinctrl: `reg`/`reg-names` and whether the SM6115 tile layout applies;
  * watchdog: the node Silver may clear.

No device access, no writes. Usage:

    adb pull /sys/firmware/fdt /tmp/fog.dtb && tools/fog_dt_probe.py /tmp/fog.dtb
    adb pull /proc/device-tree /tmp/fog-dt && tools/fog_dt_probe.py /tmp/fog-dt
"""

from __future__ import annotations

import struct
import sys
from pathlib import Path

FDT_MAGIC = 0xD00DFEED
FDT_BEGIN_NODE = 1
FDT_END_NODE = 2
FDT_PROP = 3
FDT_NOP = 4
FDT_END = 9


class Node:
    def __init__(self, name: str, parent: "Node | None" = None):
        self.name = name
        self.parent = parent
        self.props: dict[str, bytes] = {}
        self.children: list[Node] = []

    @property
    def path(self) -> str:
        if self.parent is None:
            return "/"
        prefix = self.parent.path
        return f"{prefix.rstrip('/')}/{self.name}"

    def walk(self):
        yield self
        for child in self.children:
            yield from child.walk()


def parse_dtb(data: bytes, path: str = "<dtb>") -> Node:
    if len(data) < 40 or struct.unpack_from(">I", data, 0)[0] != FDT_MAGIC:
        raise SystemExit(f"{path}: not a DTB")
    off_struct, off_strings = struct.unpack_from(">II", data, 8)
    size_struct, size_strings = struct.unpack_from(">II", data, 32)
    strings = data[off_strings : off_strings + size_strings]
    root = Node("")
    stack = [root]
    offset = off_struct
    end = off_struct + size_struct
    while offset + 4 <= end:
        token = struct.unpack_from(">I", data, offset)[0]
        offset += 4
        if token == FDT_BEGIN_NODE:
            nul = data.index(b"\0", offset, end)
            name = data[offset:nul].decode("utf-8", "replace")
            offset = (nul + 1 + 3) & ~3
            node = Node(name or "/", stack[-1])
            stack[-1].children.append(node)
            stack.append(node)
        elif token == FDT_END_NODE:
            stack.pop()
        elif token == FDT_PROP:
            length, name_off = struct.unpack_from(">II", data, offset)
            offset += 8
            value = data[offset : offset + length]
            offset = (offset + length + 3) & ~3
            nul = strings.index(b"\0", name_off)
            name = strings[name_off:nul].decode("utf-8", "replace")
            stack[-1].props[name] = value
        elif token in (FDT_NOP,):
            pass
        elif token == FDT_END:
            break
        else:
            raise SystemExit(f"{path}: bad token {token:#x} at {offset - 4:#x}")
    return root


def parse_fs(path: Path) -> Node:
    root = Node("")

    def read_prop(file: Path) -> bytes:
        return file.read_bytes()

    def load(directory: Path, parent: Node):
        for entry in sorted(directory.iterdir()):
            name = entry.name
            if name.startswith("#"):
                continue
            if entry.is_file() and not name.startswith("name"):
                parent.props[name] = read_prop(entry)
            elif entry.is_dir():
                child = Node(name, parent)
                parent.children.append(child)
                load(entry, child)

    load(path, root)
    return root


def strings(value: bytes) -> list[str]:
    return [part.decode("utf-8", "replace") for part in value.split(b"\0") if part]


def be32(value: bytes, offset: int) -> int:
    return struct.unpack_from(">I", value, offset)[0]


def cells(value: bytes, count: int | None = None) -> list[int]:
    if count is None:
        count = len(value) // 4
    return [be32(value, index * 4) for index in range(min(count, len(value) // 4))]


def reg_entries(value: bytes, address_cells: int, size_cells: int) -> list[tuple[int, int]]:
    entry = (address_cells + size_cells) * 4
    result = []
    for offset in range(0, len(value) - entry + 1, entry):
        a = int.from_bytes(value[offset : offset + address_cells * 4], "big")
        s = int.from_bytes(
            value[offset + address_cells * 4 : offset + entry], "big"
        )
        result.append((a, s))
    return result


def parent_cells(node: Node) -> tuple[int, int]:
    parent = node.parent
    if parent is None:
        return (2, 2)
    return (
        be32(parent.props.get("#address-cells", b"\0\0\0\2"), 0),
        be32(parent.props.get("#size-cells", b"\0\0\0\2"), 0),
    )


def fmt_reg(node: Node) -> str:
    value = node.props.get("reg")
    if value is None:
        return "-"
    a, s = parent_cells(node)
    return ", ".join(f"0x{start:x}+0x{size:x}" for start, size in reg_entries(value, a, s))


def gpio_ref(value: bytes) -> str:
    raw = cells(value)
    if len(raw) < 2:
        return "?"
    return f"pin={raw[1]} flags=0x{raw[2]:x}" if len(raw) >= 3 else f"pin={raw[1]}"


def main() -> None:
    if len(sys.argv) != 2:
        raise SystemExit(__doc__)
    source = Path(sys.argv[1])
    root = parse_fs(source) if source.is_dir() else parse_dtb(source.read_bytes(), str(source))

    model = strings(root.props.get("model", b"?"))[0]
    compat = strings(root.props.get("compatible", b"?"))
    print(f"model: {model}")
    print(f"compatible: {compat}")

    print("\nreserved-memory:")
    for node in root.walk():
        if node.parent and node.parent.path == "/reserved-memory":
            print(f"  /{node.name:<32} {fmt_reg(node)}")

    print("\npanels (qcom,mdss-dsi-panel-width/height):")
    for node in root.walk():
        width = node.props.get("qcom,mdss-dsi-panel-width")
        height = node.props.get("qcom,mdss-dsi-panel-height")
        if width or height:
            print(
                f"  {node.path:<60} "
                f"width={be32(width, 0) if width else '?'} "
                f"height={be32(height, 0) if height else '?'}"
            )

    print("\ntouch nodes:")
    for node in root.walk():
        names = strings(node.props.get("compatible", b""))
        if any("focaltech" in name or "ft8006" in name for name in names):
            print(f"  path: {node.path}")
            print(f"  compatible: {names}")
            print(f"  reg: {fmt_reg(node)}")
            for prop, value in sorted(node.props.items()):
                if "gpio" in prop and not prop.endswith("-names"):
                    print(f"  {prop}: {gpio_ref(value)}")
            for prop in ("focaltech,display-coords", "status"):
                if prop in node.props:
                    print(f"  {prop}: {cells(node.props[prop])}")

    print("\nspi-gpio buses:")
    for node in root.walk():
        names = strings(node.props.get("compatible", b""))
        if any("spi-gpio" in name for name in names):
            print(f"  path: {node.path}")
            for prop in ("sck-gpios", "sclk-gpios", "mosi-gpios", "miso-gpios", "cs-gpios"):
                if prop in node.props:
                    print(f"  {prop}: {gpio_ref(node.props[prop])}")

    print("\npinctrl (tlmm):")
    for node in root.walk():
        names = strings(node.props.get("compatible", b""))
        if any(
            "tlmm" in name or ("pinctrl" in name and "lpass" not in name)
            for name in names
        ) and any(name.startswith("qcom,") for name in names):
            print(f"  path: {node.path}")
            print(f"  compatible: {names}")
            print(f"  reg: {fmt_reg(node)}")
            print(f"  reg-names: {strings(node.props.get('reg-names', b''))}")

    print("\nwatchdog nodes:")
    for node in root.walk():
        names = strings(node.props.get("compatible", b""))
        if node.name.startswith("watchdog") or any(
            "watchdog" in name or "wdt" in name for name in names
        ):
            print(f"  {node.path:<60} {fmt_reg(node)}")


if __name__ == "__main__":
    main()
