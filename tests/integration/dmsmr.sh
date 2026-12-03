#!/bin/bash
# Device-managed SMR: random writes are quick until the media cache fills,
# then fall off a cliff. Shrinks the cache so this doesn't take all day.

. "$(dirname "$0")/lib.sh"

PROFILE=${1:-seagate-barracuda-2tb}
start_drive dmsmr "$PROFILE" --set hdd.media_cache.size_gib=2
echo "profile $PROFILE on $DEV (media cache shrunk to 2GiB)"
fio --name=rw --filename="$DEV" --direct=1 --ioengine=libaio --rw=randwrite \
    --bs=64k --iodepth=4 --time_based --runtime="${SECS:-60}" --randrepeat=0 \
    --write_bw_log="$WORK/rw" --log_avg_msec=2000 >/dev/null 2>&1
echo "random 64k write, MB/s every 2s:"
awk -F, '{printf "%.1f ", $2/1000}' "$WORK"/rw_bw.*.log
echo
