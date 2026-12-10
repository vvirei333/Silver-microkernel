#!/usr/bin/env bash
# Manual recovery entry point.
#
#   recovery.sh check    inspect and report, change nothing
#   recovery.sh repair   verify the request, restore a broken superblock
#   recovery.sh report   print the last report without booting
#   recovery.sh heartbeat  show the newest heartbeat/stage mark
#
# The guest side is kernel/boot/recovery.rs. A request is accepted only when
# its Ed25519 signature verifies with the compile-time bundle key (or when the
# guest is an explicit recovery-dev image). This script is safe to run against
# a hung VM: it only writes 512 bytes and signals crosvm.
set -u
SERIAL=${SERIAL:-HA2C7R5Q}
IMAGE=${IMAGE:-/data/local/tmp/silver/denial.img}
START=${START:-/data/local/tmp/silver/start-vm-sink.sh}
BASE=4194272
JOURNAL=4194288
ADB="adb -s ${SERIAL}"

root() { ${ADB} shell "/debug_ramdisk/su -c '$*'"; }

case "${1:-report}" in
  report)
    ${ADB} exec-out "/debug_ramdisk/su -c 'dd if=${IMAGE} bs=512 skip=${BASE} count=3 2>/dev/null'" \
      | python3 -c '
import sys
d=sys.stdin.buffer.read()
if d[:8]!=b"SILVERRP": raise SystemExit("no report yet (magic %r)" % d[:8])
print(d[42:].split(b"\0")[0].decode("utf-8","replace"))'
    ;;
  heartbeat)
    ${ADB} exec-out "/debug_ramdisk/su -c 'dd if=${IMAGE} bs=512 skip=${JOURNAL} count=16 2>/dev/null'" \
      | python3 -c '
import sys,struct
d=sys.stdin.buffer.read(); rows=[]
for i in range(0,len(d)-511,512):
    b=d[i:i+512]
    if b[:8]==b"SILVERDB": rows.append((struct.unpack("<Q",b[9:17])[0],b[8]))
rows.sort()
for s,c in rows[-8:]: print("seq",s,"code 0x%02x"%c)'
    ;;
  check|repair)
    kind=1; [ "$1" = check ] && kind=2
    python3 - "$kind" "${RECOVERY_SIG:-}" "${RECOVERY_NONCE:-$(date +%s)}" > /tmp/recovery.req <<'PY'
import struct,sys
kind=int(sys.argv[1]); sig=sys.argv[2]; nonce=int(sys.argv[3])
b=bytearray(b"SILVERRC"); b+=bytes([1,kind]); b+=struct.pack("<Q",nonce)
if sig: b+=bytes.fromhex(sig)
b+=b"\0"*(512-len(b)); sys.stdout.buffer.write(b)
PY
    ${ADB} push /tmp/recovery.req /data/local/tmp/silver/recovery.req >/dev/null
    root "dd if=/data/local/tmp/silver/recovery.req of=${IMAGE} bs=512 seek=${BASE} conv=notrunc 2>/dev/null"
    root "for p in \$(pidof crosvm); do kill -9 \$p; done"
    sleep 2
    root "nohup sh ${START} >/dev/null 2>&1 &"
    sleep 25
    IMAGE=${IMAGE} SERIAL=${SERIAL} "$0" report
    ;;
  *) echo "usage: $0 check|repair|report|heartbeat"; exit 1;;
esac
