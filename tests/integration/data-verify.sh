#!/bin/bash
# Data integrity on every drive class: checksum-verified random I/O, plain,
# with FUA writes (--sync=1) and with an fdatasync after every write. Catches
# silent corruption from a wrong length or offset anywhere in the I/O path.

. "$(dirname "$0")/lib.sh"
require_cmd fio blkzone

SIZE=${SIZE:-256M}

# fio_verify LABEL MODE [fio args...]: write blocks of 4k-1M carrying crc32c
# headers at queue depth 32, verifying while writing and again at the end.
fio_verify() {
    local label=$1 mode=$2
    shift 2
    # shellcheck disable=SC2086 # MODE is empty or one option
    if ! fio --name=verify --filename="$DEV" --direct=1 --ioengine=libaio \
        --iodepth=32 --bsrange=4k-1m --randrepeat=0 --verify=crc32c \
        --verify_fatal=1 --verify_backlog=64 --do_verify=1 \
        $mode "$@" >"$WORK/fio.log" 2>&1; then
        cat "$WORK/fio.log" >&2
        echo "FAIL: $label ${mode:-plain}: data didn't verify" >&2
        exit 1
    fi
    echo "$label ${mode:-plain}: verified"
}

MODES=("" "--sync=1" "--fdatasync=1")

for d in "hdd generic-hdd --capacity 64GB" \
    "dmsmr seagate-barracuda-2tb --set hdd.media_cache.size_gib=2" \
    "nvme generic-nvme --capacity 64GB"; do
    # shellcheck disable=SC2086 # split the drive spec into words
    start_drive $d
    for mode in "${MODES[@]}"; do
        fio_verify "${d%% *}" "$mode" --rw=randwrite --size="$SIZE"
    done
done

# Host-managed SMR: random writes to the conventional zones, sequential
# writes through the sequential ones, resetting them between runs.
start_drive smr generic-smr-hm --capacity 64GB
first_seq=$(blkzone report "$DEV" | awk '/SEQ_WRITE_REQUIRED/ { print $2; exit }' | tr -d ,)
conv_bytes=$((first_seq * 512))
[ "$conv_bytes" -gt 0 ] || { echo "FAIL: no conventional zones on $DEV" >&2; exit 1; }
for mode in "${MODES[@]}"; do
    fio_verify "smr conventional" "$mode" --rw=randwrite --offset=0 --size="$conv_bytes"
    blkzone reset -o "$first_seq" -c 4 "$DEV"
    fio_verify "smr sequential" "$mode" --zonemode=zbd --rw=write \
        --offset="$conv_bytes" --size="$SIZE"
done
