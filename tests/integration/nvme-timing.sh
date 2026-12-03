#!/bin/bash
# Latency, IOPS and the SLC write cliff for an NVMe profile.

. "$(dirname "$0")/lib.sh"

# The emulated drive can't outrun the disk under the backing file, so by
# default shrink the SLC cache and post-cache speed enough for the cliff to
# show up on ordinary hardware. Pass "" as the second arg to use the profile
# as-is.
PROFILE=${1:-generic-nvme}
OVERRIDES=${2-"--set nvme.slc_cache.static_gib=2 --set nvme.slc_cache.dynamic_gib=10 --set nvme.slc_cache.post_cache_mbps=300"}
# shellcheck disable=SC2086
start_drive nvme "$PROFILE" $OVERRIDES
echo "profile $PROFILE on $DEV"

echo "rand read 4k qd1:   $(fio_iops "$DEV" randread 4k 5 --iodepth=1) IOPS"
echo "rand read 4k qd128: $(fio_iops "$DEV" randread 4k 5 --iodepth=32 --numjobs=4 --group_reporting) IOPS"
echo "seq read 1M qd32:   $(fio_bw "$DEV" read 1M 0 5 --iodepth=32) MB/s"

# Long sequential write with a per-second log so the cliff is visible.
SECS=${SECS:-30}
fio --name=cliff --filename="$DEV" --direct=1 --ioengine=libaio --rw=write \
    --bs=1M --iodepth=32 --time_based --runtime="$SECS" \
    --write_bw_log="$WORK/cliff" --log_avg_msec=1000 >/dev/null 2>&1
echo "seq write 1M qd32, MB/s per second:"
awk -F, '{printf "%d ", $2/1000}' "$WORK"/cliff_bw.*.log
echo
