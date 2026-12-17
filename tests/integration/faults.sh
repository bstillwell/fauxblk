#!/bin/bash
# Inject faults into a running drive and check the host sees them.

. "$(dirname "$0")/lib.sh"
require_cmd blkdiscard

export FAUXBLK_RUN_DIR=$WORK/run
start_drive hdd generic-hdd --capacity 100GB
echo "drive on $DEV"
fb() { "$FAUXBLK" "$@"; }

# pending sector: read fails after the drive's retry time
fb inject hdd pending --lba 20000
start=$(date +%s.%N)
if dd if="$DEV" of=/dev/null bs=4096 skip=2500 count=1 iflag=direct status=none 2>/dev/null; then
    echo "FAIL: read of pending sector succeeded"; exit 1
fi
echo "read of pending sector failed after $(echo "$(date +%s.%N) - $start" | bc | cut -c1-4)s"

# rewriting it reallocates
dd if=/dev/zero of="$DEV" bs=4096 seek=2500 count=1 oflag=direct status=none
dd if="$DEV" of=/dev/null bs=4096 skip=2500 count=1 iflag=direct status=none
echo "rewrite + reread OK"

# silent bit-rot: data changes, no error
head -c 4096 /dev/urandom > "$WORK/blk"
dd if="$WORK/blk" of="$DEV" bs=4096 seek=5000 count=1 oflag=direct status=none
fb inject hdd bitrot --lba 40000 --bits 4
dd if="$DEV" of="$WORK/back" bs=4096 skip=5000 count=1 iflag=direct status=none
if cmp -s "$WORK/blk" "$WORK/back"; then
    echo "FAIL: bitrot didn't change the data"; exit 1
fi
echo "silent bitrot: read succeeded, $(cmp -l "$WORK/blk" "$WORK/back" | wc -l) byte(s) differ"

# latency spikes
fb inject hdd latency --ms 200 --probability 1
start=$(date +%s%N)
dd if="$DEV" of=/dev/null bs=4096 skip=9000 count=1 iflag=direct status=none
echo "read with 200ms latency fault took $(( ($(date +%s%N) - start) / 1000000 ))ms"
fb clear hdd latency

# dead drive
fb inject hdd die
if dd if="$DEV" of=/dev/null bs=4096 count=1 iflag=direct status=none 2>/dev/null; then
    echo "FAIL: dead drive returned data"; exit 1
fi
echo "dead drive fails I/O"
fb clear hdd die

# read-only: discard and write-zeroes are refused like writes, and the data
# survives. Only NVMe drives advertise discard; over 6 GB the kernel sends
# requests of nearly 4 GiB, far past the 1 MiB I/O buffer.
start_drive nvme generic-nvme --capacity 6GB
head -c 1M /dev/urandom > "$WORK/ro"
dd if="$WORK/ro" of="$DEV" bs=1M count=1 oflag=direct status=none
fb inject nvme read-only
if blkdiscard "$DEV" 2>/dev/null; then
    echo "FAIL: blkdiscard succeeded on a read-only drive"; exit 1
fi
if blkdiscard -z "$DEV" 2>/dev/null; then
    echo "FAIL: blkdiscard -z succeeded on a read-only drive"; exit 1
fi
dd if="$DEV" of="$WORK/ro-back" bs=1M count=1 iflag=direct status=none
if ! cmp -s "$WORK/ro" "$WORK/ro-back"; then
    echo "FAIL: read-only drive lost data to blkdiscard"; exit 1
fi
echo "read-only drive refuses blkdiscard and blkdiscard -z"
fb clear nvme read-only

fb status hdd
