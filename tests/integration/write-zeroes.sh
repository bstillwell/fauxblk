#!/bin/bash
# Write-zeroes must leave the whole device reading back as zeroes. NVMe drives
# advertise write-zeroes, which fauxblk turns into a hole punch in the backing
# file; HDDs don't, so the kernel falls back to writing zero pages.
#
# The NVMe drive is bigger than 4 GiB, so the kernel splits the zeroing into
# requests of nearly 4 GiB: far past the 1 MiB I/O buffer, and past i32::MAX
# bytes.

. "$(dirname "$0")/lib.sh"
require_cmd fio blkdiscard

# first_block_is_zero: does the device's first 4k read back as zeroes?
first_block_is_zero() {
    dd if="$DEV" bs=4096 count=1 iflag=direct status=none | cmp -s -n 4096 - /dev/zero
}

for d in "nvme generic-nvme --capacity 6GB" "hdd generic-hdd --capacity 2GB"; do
    # shellcheck disable=SC2086 # split the drive spec into words
    start_drive $d
    label=${d%% *}
    bytes=$(blockdev --getsize64 "$DEV")
    fio --name=fill --filename="$DEV" --direct=1 --ioengine=libaio --rw=write \
        --bs=1M --iodepth=16 --size="$bytes" >/dev/null 2>&1 ||
        { echo "FAIL: $label: filling the device failed" >&2; exit 1; }
    if first_block_is_zero; then
        echo "FAIL: $label: device still reads zeroes after filling it" >&2
        exit 1
    fi
    blkdiscard -z "$DEV"
    if ! dd if="$DEV" bs=1M iflag=direct status=none | cmp -s -n "$bytes" - /dev/zero; then
        echo "FAIL: $label: non-zero data after write-zeroes" >&2
        exit 1
    fi
    echo "$label: $bytes bytes read back as zeroes after blkdiscard -z"
done
