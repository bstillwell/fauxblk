#!/bin/bash
# Host-managed SMR: zone reporting, write pointer rules, resets, and
# write pointers surviving a restart.

. "$(dirname "$0")/lib.sh"

PROFILE=${1:-generic-smr-hm}
start_drive smr "$PROFILE" --capacity 64GB
name=$(basename "$DEV")
echo "profile $PROFILE on $DEV"
echo "zoned=$(cat /sys/block/$name/queue/zoned) nr_zones=$(cat /sys/block/$name/queue/nr_zones)" \
    "chunk=$(cat /sys/block/$name/queue/chunk_sectors) max_open=$(cat /sys/block/$name/queue/max_open_zones)"
blkzone report -c 2 "$DEV"
first_seq=$(blkzone report "$DEV" | awk '/SEQ_WRITE_REQUIRED/ {sub(",","",$2); print $2; exit}')
zsec=$(cat /sys/block/$name/queue/chunk_sectors)
echo "first sequential zone at sector $first_seq"

dd if=/dev/urandom of="$DEV" bs=1M count=4 seek=$((first_seq / 2048)) oflag=direct status=none
blkzone report -o "$first_seq" -c 1 "$DEV"

if dd if=/dev/zero of="$DEV" bs=1M count=1 seek=$((first_seq / 2048)) oflag=direct status=none 2>/dev/null; then
    echo "FAIL: rewrite behind the write pointer succeeded"
    exit 1
fi
echo "rewrite behind the write pointer rejected, as it should be"

# HM-SMR profiles are 4Kn, which once made every flush fail
python3 -c 'import os,sys; fd=os.open(sys.argv[1], os.O_RDWR); os.fdatasync(fd)' "$DEV"
echo "flush ok"

blkzone finish -o $((first_seq + zsec)) -c "$zsec" "$DEV"
blkzone report -o $((first_seq + zsec)) -c 1 "$DEV"

# restart and check the write pointer is still there
kill -TERM "${PIDS[0]}"; wait "${PIDS[0]}" || true; PIDS=()
"$FAUXBLK" run "$WORK/smr.img" >"$WORK/smr.log" 2>&1 &
PIDS+=($!)
sleep 1; udevadm settle
DEV=$(grep -o '/dev/ublkb[0-9]*' "$WORK/smr.log" | head -1)
echo "after restart:"
blkzone report -o "$first_seq" -c 2 "$DEV"

blkzone reset -o "$first_seq" -c "$zsec" "$DEV"
blkzone report -o "$first_seq" -c 1 "$DEV"

echo -n "fio zbd sequential write: "
fio --name=zbd --filename="$DEV" --direct=1 --ioengine=libaio --zonemode=zbd \
    --rw=write --bs=1M --iodepth=8 --size=4G --offset=$((first_seq * 512)) \
    --output-format=json 2>/dev/null |
    python3 -c 'import json,sys; j=json.load(sys.stdin)["jobs"][0]; print("%.0f MB/s, error=%d" % (j["write"]["bw_bytes"]/1e6, j["error"]))'
