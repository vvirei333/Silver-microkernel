#!/system/bin/sh
# One-word controls for the Silver VM already staged on an Android device.
#
#   scripts/vm.sh up            start crosvm with the interactive FIFO serial
#   scripts/vm.sh down          stop it
#   scripts/vm.sh log [n]       show the last n serial lines (default 40)
#   scripts/vm.sh send <text>   type one line into howl>
#   scripts/vm.sh binder        shortcut: run the /dev/binder probe
#
# Everything lives in $SILVER_DIR (default /data/local/tmp/silver), so the
# caller never has to spell out crosvm flags or serial paths.
set -eu
D=${SILVER_DIR:-/data/local/tmp/silver}

case "${1:-help}" in
    up)
        nohup setsid sh "$D/run-interactive.sh" >/dev/null 2>&1 &
        echo "vm: starting (log $D/serial.log)"
        ;;
    down)
        pkill -f crosvm 2>/dev/null || true
        echo "vm: stopped"
        ;;
    log)
        tail -n "${2:-40}" "$D/serial.log"
        ;;
    send)
        shift
        printf '%s\r' "$*" > "$D/cin"
        ;;
    binder)
        printf 'linuxrun /sfs/linux-binder\r' > "$D/cin"
        ;;
    help|*)
        cat <<'USAGE'
vm.sh up          start the interactive VM
vm.sh down        stop it
vm.sh log [n]     last n serial lines (default 40)
vm.sh send text   type one line into howl>
vm.sh binder      run the /dev/binder probe
USAGE
        ;;
esac
