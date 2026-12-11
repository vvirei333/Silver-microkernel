#!/system/bin/sh
# Interactive Silver VM launcher (8260 serial, stdin from a FIFO).
#
# crosvm's `type=stdout,stdin` routes guest UART output to stdout and guest
# keyboard input from stdin. A FIFO keeps stdin open across launches: the
# launcher holds it O_RDWR (`exec 3<>`) so crosvm never observes EOF, and a
# caller sends keys with `printf ... > $DIR/cin`.
#
#   sh run-interactive.sh            # start (detached by the caller)
#   printf 'help\r' > $DIR/cin       # send a line
#   tail -f $DIR/serial.log          # watch output
set -eu

D=${SILVER_DIR:-/data/local/tmp/silver}
KERNEL=${KERNEL:-$D/silver.img}
DISK=${DISK:-}
MEM_MB=${MEM_MB:-512}
CROSVM=${CROSVM:-$D/usr/bin/crosvm}
CROSVM_LIBS=${CROSVM_LIBS:-$D/usr/lib}

pkill -f crosvm 2>/dev/null || true
sleep 1
rm -f "$D/cin" "$D/vm.log" "$D/serial.log"
mkfifo "$D/cin"

# Gunyah counts lent memory against RLIMIT_MEMLOCK.
ulimit -l unlimited 2>/dev/null || ulimit -l 8388608 2>/dev/null || true
export LD_LIBRARY_PATH="$CROSVM_LIBS"

# Android 6.1 Gunyah needs /dev/gunyah_share for GH_SHARE_BLOB and the host
# lend path; without it crosvm's shim fails right after GH_VM_START. The
# out-of-tree module does not survive a reboot, so load the staged copies.
if [ ! -e /dev/gunyah_share ]; then
    for dir in "$D/usr/lib/modules/android14-6.1" "$D/modules"; do
        [ -d "$dir" ] || continue
        for ko in "$dir"/*.ko; do
            [ -e "$ko" ] || continue
            insmod "$ko" 2>/dev/null || true
        done
    done
fi
export DROIDVM_SHIM_PARCEL_MB=${DROIDVM_SHIM_PARCEL_MB:-512}

BLOCK=""
if [ -n "$DISK" ]; then
    [ -r "$DISK" ] || { echo "run-interactive: disk not found at $DISK" >&2; exit 1; }
    BLOCK="--block path=$DISK,ro=false"
fi

# Hold the FIFO read-write for the lifetime of the VM so stdin never hits EOF.
exec 3<>"$D/cin"
GDB_FLAG=""
CPUS="${CPUS:-2}"
if [ -n "${GDB:-}" ]; then
    # crosvm's gdb stub supports a single vCPU only.
    GDB_FLAG="--gdb $GDB"
    CPUS=1
fi
exec "$CROSVM" run --disable-sandbox --mem "$MEM_MB" --cpus "$CPUS" $BLOCK $GDB_FLAG \
    --hypervisor gunyah \
    --protected-vm-pseudo-unprotected \
    --hugepages --prepare-lend-mthp-mode single \
    --serial "type=stdout,stdin,hardware=serial,num=1,console" \
    "$KERNEL" <&3 >"$D/serial.log" 2>"$D/vm.log"
