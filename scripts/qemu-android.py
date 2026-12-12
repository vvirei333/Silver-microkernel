#!/usr/bin/env python3
"""Boot the Android image under QEMU and drive zygote from the serial console.

The kernel is the host/QEMU build of the *same* Android profile used on the
tablet (see scripts/dev.sh: `android` / `android-vm`), so what runs here is
what runs there. The only difference is placement (DRAM base and the Gunyah
identity profile).
"""
import os, pty, select, subprocess, signal, sys, time

S = os.environ.get("SILVER_ROOT", os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
WD = "/tmp/silver-qemu"
KERNEL = os.environ.get(
    "KERNEL",
    "/tmp/silver-qemu-target/aarch64-unknown-none/release/silver_microkernel",
)
IMAGE = os.environ.get("SILVER_IMAGE", "/run/media/silver/New Volume/My Projects/silver-artifacts/files/android3.img")
LOG = "/tmp/silver-qemu-serial.log"

os.makedirs(WD, exist_ok=True)
os.system(f"pkill -9 -f 'qemu-system-aarch64.*{WD}' 2>/dev/null")
time.sleep(0.5)
img = os.path.join(WD, "disk.img")
if os.path.lexists(img):
    os.unlink(img)
os.symlink(IMAGE, img)

cmd = [
    "qemu-system-aarch64",
    "-machine", "virt", "-cpu", "cortex-a72", "-smp", "1", "-m", "1024M",
    "-kernel", KERNEL,
    "-drive", "file=disk.img,format=raw,if=none,id=hd",
    "-device", "virtio-blk-pci,drive=hd",
    "-display", "none",
    "-serial", "mon:stdio",
    "-no-reboot",
]

master, slave = pty.openpty()
logf = open(LOG, "wb", buffering=0)
p = subprocess.Popen(cmd, cwd=WD, stdin=slave, stdout=slave, stderr=slave,
                     start_new_session=True, close_fds=True)
os.close(slave)
os.set_blocking(master, False)

buf = bytearray()

def pump(timeout=0.5):
    end = time.time() + timeout
    while time.time() < end:
        r, _, _ = select.select([master], [], [], max(0, end - time.time()))
        if not r:
            break
        try:
            chunk = os.read(master, 65536)
        except OSError:
            return False
        if not chunk:
            return False
        buf.extend(chunk)
        logf.write(chunk)
        end = time.time() + 0.2
    return True

def text():
    return buf.decode("utf-8", "replace")

def wait_for(needle, timeout):
    end = time.time() + timeout
    while time.time() < end:
        pump(0.5)
        if needle in text():
            return True
        if p.poll() is not None:
            return False
    return False

try:
    if not wait_for("howl>", 120):
        print("NO PROMPT")
        print(text()[-2000:])
        sys.exit(2)
    print("PROMPT OK")
    time.sleep(0.5)
    command = os.environ.get("ZYGOTE_CMD", "linuxrun /system/bin/app_process64 /system/bin --zygote")
    os.write(master, (command + "\r").encode())
    print("ZYGOTE SENT")
    wait_for("EXIT: task=11", int(os.environ.get("RUN_SECONDS", "150")))
    pump(2)
    lines = text().splitlines()
    print("\n".join(lines[-60:]))
finally:
    for sig in (signal.SIGTERM, signal.SIGKILL):
        try:
            os.killpg(p.pid, sig)
        except Exception:
            pass
        time.sleep(0.5)
    os.close(master)
    logf.close()
