#!/usr/bin/env python3
"""Boot the Denial image with virtio keyboard/tablet and prove input reaches it.

    tools/denial_input_probe.py --image build/werewolf-alpine-glibc-denial.img

The script waits for the Denial frame scheduler, captures a screendump, injects
a few keys and a tablet click through the QEMU monitor/QMP, captures a second
screendump and reports how many pixels changed. A nonzero diff is the first
evidence that the compositor consumed an input event; the run also prints the
device list the kernel exposed.

Read-only with respect to the image (`-snapshot`); screenshots are written next
to the requested paths.
"""
import argparse
import socket
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_KERNEL = ROOT / "target/aarch64-unknown-none/release/silver_microkernel"
DEFAULT_IMAGE = ROOT / "build/werewolf-alpine-glibc-denial.img"


def connect(port: int, timeout: float = 60.0) -> socket.socket:
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        try:
            sock = socket.create_connection(("127.0.0.1", port), timeout=2)
            sock.settimeout(0.3)
            return sock
        except OSError as error:
            last = error
            time.sleep(0.2)
    raise SystemExit(f"cannot connect to port {port}: {last}")


def drain(sock: socket.socket) -> None:
    try:
        sock.recv(65536)
    except socket.timeout:
        pass


def monitor_command(sock: socket.socket, command: bytes) -> None:
    sock.sendall(command + b"\n")
    time.sleep(0.2)


def screendump(sock: socket.socket, path: Path) -> None:
    monitor_command(sock, b'screendump "' + str(path).encode() + b'"')
    deadline = time.time() + 15
    while time.time() < deadline:
        if path.exists() and path.stat().st_size > 0:
            time.sleep(0.3)
            break
        time.sleep(0.1)


def read_ppm(path: Path):
    with open(path, "rb") as handle:
        if handle.readline().strip() != b"P6":
            raise SystemExit(f"{path}: not a binary PPM")
        line = handle.readline()
        while line.startswith(b"#"):
            line = handle.readline()
        width, height = (int(piece) for piece in line.split())
        handle.readline()
        return width, height, handle.read()


def non_black(path: Path, minimum: int = 1000) -> bool:
    try:
        _, _, data = read_ppm(path)
    except (OSError, SystemExit):
        return False
    return sum(1 for i in range(0, len(data), 3) if data[i:i + 3] != b"\x00\x00\x00") >= minimum


def compare(before: Path, after: Path) -> int:
    w1, h1, a = read_ppm(before)
    w2, h2, b = read_ppm(after)
    if (w1, h1) != (w2, h2) or len(a) != len(b):
        print(f"size changed: {w1}x{h1} -> {w2}x{h2}", flush=True)
        return 0
    changed = sum(1 for i in range(0, len(a), 3) if a[i:i + 3] != b[i:i + 3])
    total = w1 * h1
    print(f"frame {w1}x{h1}: changed {changed}/{total} pixels "
          f"({100.0 * changed / total:.3f}%)", flush=True)
    return changed


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--image", type=Path, default=DEFAULT_IMAGE)
    parser.add_argument("--kernel", type=Path, default=DEFAULT_KERNEL)
    parser.add_argument("--memory", default="1024M")
    parser.add_argument("--serial-port", type=int, default=4580)
    parser.add_argument("--monitor-port", type=int, default=4581)
    parser.add_argument("--qmp-port", type=int, default=4583)
    parser.add_argument("--timeout", type=float, default=220.0)
    parser.add_argument("--min-diff", type=int, default=100)
    parser.add_argument("--settle", type=float, default=30.0,
                        help="minimum seconds to wait after the frame marker")
    parser.add_argument("--input-timeout", type=float, default=75.0,
                        help="max seconds to wait for deniald's input stack")
    parser.add_argument("--before", type=Path, default=Path("/tmp/opencode/denial-input-before.ppm"))
    parser.add_argument("--after", type=Path, default=Path("/tmp/opencode/denial-input-after.ppm"))
    parser.add_argument("--serial-log", type=Path,
                        help="write the full serial capture here")
    args = parser.parse_args()

    for path in (args.before, args.after):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.unlink(missing_ok=True)

    command = [
        "qemu-system-aarch64", "-machine", "virt", "-cpu", "cortex-a72",
        "-smp", "4", "-m", args.memory,
        "-kernel", str(args.kernel),
        "-drive", f"file={args.image},format=raw,if=none,id=hd",
        "-device", "virtio-blk-pci,drive=hd",
        "-device", "virtio-gpu-pci",
        "-device", "virtio-keyboard-pci",
        "-device", "virtio-tablet-pci",
        "-display", "none",
        "-monitor", f"tcp:127.0.0.1:{args.monitor_port},server=on,wait=off",
        "-qmp", f"tcp:127.0.0.1:{args.qmp_port},server=on,wait=off",
        "-serial", f"tcp:127.0.0.1:{args.serial_port},server=on,wait=off",
        "-snapshot",
    ]
    process = subprocess.Popen(command, stdout=subprocess.DEVNULL,
                               stderr=subprocess.DEVNULL)
    log = bytearray()
    try:
        serial = connect(args.serial_port, timeout=args.timeout)
        deadline = time.time() + args.timeout
        while time.time() < deadline and b"howl>" not in log:
            try:
                log.extend(serial.recv(65536))
            except socket.timeout:
                pass
        if b"howl>" not in log:
            print("BOOT FAILED")
            print(log.decode("utf-8", "replace")[-4000:])
            return 1
        serial.sendall(b"linuxrun /sfs/sbin/init\n")

        # The frame scheduler line is printed once the compositor has a
        # surface; the UI is on screen a moment later.
        marker = b"shell animation start"
        deadline = time.time() + args.timeout
        while time.time() < deadline and marker not in log:
            try:
                log.extend(serial.recv(65536))
            except socket.timeout:
                pass
        if marker not in log:
            print("UI MARKER MISSING (no frame scheduler)")
            print(log.decode("utf-8", "replace")[-4000:])
            return 1
        print("UI marker hit", flush=True)
        # The frame marker can precede libinput startup by tens of seconds.
        # Wait for the compositor's keyboard backend, bounded, so a slow boot
        # is not mistaken for "input does not work". Always keep the minimum
        # settle too.
        marker_time = time.time()
        while time.time() - marker_time < args.input_timeout:
            if b"keyboard" in log and time.time() - marker_time >= args.settle:
                break
            try:
                log.extend(serial.recv(65536))
            except socket.timeout:
                pass
        # Give the seat one more scheduling pass to register the devices.
        time.sleep(3.0)
        print(f"input wait {time.time() - marker_time:.0f}s", flush=True)

        monitor = connect(args.monitor_port)
        time.sleep(0.3)
        # bubble the banner
        drain(monitor)
        screendump(monitor, args.before)
        # llvmpipe needs time for the first real frame; a blank "before" would
        # turn the later UI appearance into a false input diff.
        for _ in range(12):
            if non_black(args.before):
                break
            time.sleep(2.0)
            screendump(monitor, args.before)
        if not non_black(args.before):
            print("FRAME STILL BLANK BEFORE INPUT", flush=True)

        # Keyboard: digits are the most likely lock-screen action.
        for key in (b"1", b"2", b"3"):
            monitor.sendall(b"sendkey " + key + b"\n")
            time.sleep(0.25)
        # Tablet: absolute click near the middle (virtio-tablet range 0..32767).
        qmp = connect(args.qmp_port)
        qmp.settimeout(2)
        drain(qmp)
        qmp.sendall(b'{"execute":"qmp_capabilities"}\n')
        time.sleep(0.2)
        drain(qmp)
        # Swipe up from the bottom: a lock screen commonly reveals the PIN
        # pad on this gesture; a static tap in the middle may hit nothing.
        qmp.sendall(
            b'{"execute":"input-send-event","arguments":{"events":['
            b'{"type":"abs","data":{"axis":"x","value":16000}},'
            b'{"type":"abs","data":{"axis":"y","value":30000}},'
            b'{"type":"btn","data":{"button":"left","down":true}}]}}\n'
        )
        time.sleep(0.2)
        drain(qmp)
        for y in (26000, 22000, 18000, 14000, 10000, 7000):
            qmp.sendall(
                b'{"execute":"input-send-event","arguments":{"events":['
                b'{"type":"abs","data":{"axis":"x","value":16000}},'
                b'{"type":"abs","data":{"axis":"y","value":'
                + str(y).encode() + b'}}]}}\n'
            )
            time.sleep(0.15)
            drain(qmp)
        qmp.sendall(
            b'{"execute":"input-send-event","arguments":{"events":['
            b'{"type":"btn","data":{"button":"left","down":false}}]}}\n'
        )
        time.sleep(0.2)
        drain(qmp)
        time.sleep(4.0)
        screendump(monitor, args.after)

        if args.serial_log is not None:
            args.serial_log.parent.mkdir(parents=True, exist_ok=True)
            args.serial_log.write_bytes(bytes(log))
        changed = compare(args.before, args.after)
        print("screenshots:", args.before, args.after, flush=True)
        ok = changed >= args.min_diff
        print("INPUT", "REACHED UI" if ok else "NO VISIBLE CHANGE")
        return 0 if ok else 1
    finally:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()


if __name__ == "__main__":
    sys.exit(main())
