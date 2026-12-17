#!/bin/bash
# Stopping a drive in the middle of an injected hang mustn't wait the hang
# out: requests parked on an emulated delay finish at once, and the daemon
# exits within 2 seconds.

. "$(dirname "$0")/lib.sh"
require_cmd dd

export FAUXBLK_RUN_DIR=$WORK/run

start_drive hdd generic-hdd --capacity 16GB
daemon=${PIDS[-1]}
"$FAUXBLK" inject hdd hang --secs 3600

dd if="$DEV" of=/dev/null bs=4096 count=1 iflag=direct status=none 2>/dev/null &
io=$!
sleep 1 # let the read reach the drive and park on the hang
if ! kill -0 "$io" 2>/dev/null; then
    echo "FAIL: read completed during the hang" >&2
    exit 1
fi

start=$(date +%s%N)
"$FAUXBLK" stop hdd
for _ in $(seq 40); do
    kill -0 "$daemon" 2>/dev/null || break
    sleep 0.05
done
ms=$((($(date +%s%N) - start) / 1000000))
if kill -0 "$daemon" 2>/dev/null; then
    echo "FAIL: daemon still running ${ms}ms after stop" >&2
    exit 1
fi
echo "stop during a 1h hang took ${ms}ms"
[ "$ms" -lt 2000 ] || { echo "FAIL: stop took ${ms}ms" >&2; exit 1; }

# The parked read ends with the device; it may fail, but it mustn't hang.
for _ in $(seq 100); do
    kill -0 "$io" 2>/dev/null || break
    sleep 0.05
done
if kill -0 "$io" 2>/dev/null; then
    echo "FAIL: parked read still blocked 5s after the drive stopped" >&2
    exit 1
fi
