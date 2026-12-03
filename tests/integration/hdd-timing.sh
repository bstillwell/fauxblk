#!/bin/bash
# Check an HDD profile slows down towards the inner tracks and that random
# I/O looks like a spinning disk.

. "$(dirname "$0")/lib.sh"

PROFILE=${1:-generic-hdd}
start_drive hdd "$PROFILE"
echo "profile $PROFILE on $DEV"

for pct in 0 50 95; do
    echo "seq read 1M @ ${pct}%: $(fio_bw "$DEV" read 1M "${pct}%" 5) MB/s"
done
echo "seq write 1M @ 0%: $(fio_bw "$DEV" write 1M 0 5) MB/s"
echo "rand read 4k qd1:  $(fio_iops "$DEV" randread 4k 10 --iodepth=1) IOPS"
echo "rand read 4k qd32: $(fio_iops "$DEV" randread 4k 10 --iodepth=32) IOPS"
