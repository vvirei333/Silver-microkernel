#!/usr/bin/env bash
# Out-of-band VM supervisor ("recovery that does not care about the hang").
#
# The guest writes a heartbeat mark (0xEE) into the last sectors of its disk
# image. This script runs on Android/adb, reads the mark independently of the
# guest, and if the sequence stops advancing it kills crosvm with SIGKILL and
# relaunches it with a recovery request written into the reserved sector.
#
# A hung vCPU, a dead scheduler or a wedged GPU cannot block this: it only
# reads the disk file and signals the host process.
#
# Usage:
#   vm-watchdog.sh START_SCRIPT IMAGE [TIMEOUT_SECONDS] [POLL_SECONDS]
#
# Environment:
#   RECOVERY_ACTION=repair|check   what the guest should do (default repair)
#   RECOVERY_SIG=<128 hex>         Ed25519 signature over the 18-byte request;
#                                  required unless the guest is a recovery-dev
#                                  build. The private key never reaches the guest.
#   RECOVERY_NONCE=<u64>           replay/ordering nonce (default: unix time)
#
# START_SCRIPT is the on-device script that launches crosvm; it is expected to
# read the recovery flag before booting.

set -u

START_SCRIPT=${1:-/data/local/tmp/silver/start-vm-sink.sh}
IMAGE=${2:-/data/local/tmp/silver/denial.img}
TIMEOUT=${3:-20}
POLL=${4:-5}
SERIAL=${SERIAL:-HA2C7R5Q}

ADB="adb -s ${SERIAL}"
# The last 32 sectors are reserved (see kernel/boot/recovery.rs):
#   total-32      recovery request / report
#   total-31..-30 report text
#   total-29      superblock backup
#   total-28      backup SHA-256
#   total-16..-1  boot progress journal
JOURNAL_BASE=4194288
RECOVERY_BASE=4194272
REPORT_BASE=${RECOVERY_BASE}
HEARTBEAT_OFFSET=$(( JOURNAL_BASE * 512 ))

root() {
  ${ADB} shell "/debug_ramdisk/su -c '$*'"
}

read_heartbeat() {
  # The 16-sector journal is small; pull it and pick the newest 0xEE mark.
  ${ADB} exec-out "/debug_ramdisk/su -c 'dd if=${IMAGE} bs=512 skip=${JOURNAL_BASE} count=16 2>/dev/null'" \
    | python3 -c '
import sys, struct
data = sys.stdin.buffer.read()
best = -1
for i in range(0, len(data) - 511, 512):
    block = data[i:i+512]
    if block[:8] == b"SILVERDB":
        seq = struct.unpack("<Q", block[9:17])[0]
        if block[8] == 0xEE and seq > best:
            best = seq
print(best)
' 2>/dev/null || echo -1
}

# Signed request: magic "SILVERRC" + version + kind + nonce + Ed25519.
# Production builds must set RECOVERY_SIG (128 hex chars). A development
# image built with `recovery-dev` accepts an unsigned request.
request_recovery() {
  local action=${RECOVERY_ACTION:-repair}
  local kind=1
  [ "${action}" = "check" ] && kind=2
  local nonce=${RECOVERY_NONCE:-$(date +%s)}
  local blob
  blob=$(python3 - "$nonce" "${RECOVERY_SIG:-}" "$kind" <<'PY'
import struct, sys
nonce = int(sys.argv[1]); sig = sys.argv[2]; kind = int(sys.argv[3])
out = bytearray(b"SILVERRC")
out += bytes([1, kind])                  # version, kind: 1 repair, 2 check
out += struct.pack("<Q", nonce & 0xFFFFFFFFFFFFFFFF)
if sig:
    out += bytes.fromhex(sig)            # Ed25519 over the 18 bytes above
out += b"\0" * (512 - len(out))
sys.stdout.buffer.write(out)
PY
)
  printf '%s' "$blob" | ${ADB} shell "/debug_ramdisk/su -c 'dd of=${IMAGE} bs=512 seek=${RECOVERY_BASE} conv=notrunc 2>/dev/null'"
}

read_report() {
  ${ADB} exec-out "/debug_ramdisk/su -c 'dd if=${IMAGE} bs=512 skip=${REPORT_BASE} count=3 2>/dev/null'" \
    | python3 -c '
import sys, hashlib
data = sys.stdin.buffer.read()
if len(data) < 42 or data[:8] != b"SILVERRP":
    sys.exit(0)
text = data[42:].rstrip(b"\0").decode("utf-8", "replace")
print("--- recovery report ---")
print(text)
print("-----------------------")
'
}

kill_vm() {
  root "for p in \$(pidof crosvm); do kill -9 \$p; done"
}

launch() {
  root "nohup sh ${START_SCRIPT} >/dev/null 2>&1 &"
}

last=-2
stale=0
echo "watchdog: image=${IMAGE} timeout=${TIMEOUT}s poll=${POLL}s"
while true; do
  now=$(read_heartbeat)
  if [ "${now}" = "${last}" ] || [ "${now}" -lt 0 ] 2>/dev/null; then
    stale=$((stale + POLL))
  else
    stale=0
    last=${now}
  fi
  if [ ${stale} -ge ${TIMEOUT} ]; then
    echo "watchdog: heartbeat stalled (seq=${last}) -> ${RECOVERY_ACTION:-repair}"
    request_recovery
    kill_vm
    sleep 2
    launch
    sleep 8
    read_report
    stale=0
    last=-2
  fi
  sleep ${POLL}
done
