# Shared helpers for the integration scripts. Run them as root on a box with
# ublk_drv loaded, from the repo root, after `cargo build --release`.

set -euo pipefail

FAUXBLK=${FAUXBLK:-target/release/fauxblk}
WORK=$(mktemp -d /var/tmp/fauxblk-test.XXXXXX)
PIDS=()

cleanup() {
    for pid in "${PIDS[@]}"; do
        kill -TERM "$pid" 2>/dev/null || true
    done
    for pid in "${PIDS[@]}"; do
        wait "$pid" 2>/dev/null || true
    done
    rm -rf "$WORK"
}
trap cleanup EXIT

# require_cmd CMD...: skip the script (exit 4, as kselftest does) unless
# every CMD is installed.
require_cmd() {
    local c
    for c in "$@"; do
        if ! command -v "$c" >/dev/null; then
            echo "SKIP: $(basename "$0") needs $c" >&2
            exit 4
        fi
    done
}

# start_drive NAME PROFILE [create args...] -> sets DEV to /dev/ublkbN
start_drive() {
    local name=$1 profile=$2
    shift 2
    "$FAUXBLK" create -p "$profile" "$@" "$WORK/$name.img" >/dev/null
    "$FAUXBLK" run "$WORK/$name.img" >"$WORK/$name.log" 2>&1 &
    PIDS+=($!)
    for _ in $(seq 50); do
        if grep -q "is up as" "$WORK/$name.log"; then
            DEV=$(grep -o '/dev/ublkb[0-9]*' "$WORK/$name.log" | head -1)
            udevadm settle
            return 0
        fi
        sleep 0.1
    done
    cat "$WORK/$name.log" >&2
    echo "drive $name didn't come up" >&2
    return 1
}

# fio_json EXPR: evaluate EXPR with j bound to the first job in fio's JSON
# output on stdin. fio sometimes prints notices before the JSON, so skip
# ahead to the first brace.
fio_json() {
    python3 -c 'import json,sys; t=sys.stdin.read(); j=json.loads(t[t.index("{"):])["jobs"][0]; print(eval(sys.argv[1]))' "$1"
}

# fio_bw DEV RW BS OFFSET SECONDS [extra fio args...] -> prints MB/s
fio_bw() {
    local dev=$1 rw=$2 bs=$3 off=$4 secs=$5
    shift 5
    fio --name=t --filename="$dev" --direct=1 --ioengine=libaio --rw="$rw" \
        --bs="$bs" --offset="$off" --time_based --runtime="$secs" \
        --output-format=json "$@" 2>/dev/null |
        fio_json 'round((j["read"]["bw_bytes"]+j["write"]["bw_bytes"])/1e6,1)'
}

# fio_iops DEV RW BS SECONDS [extra fio args...] -> prints IOPS
fio_iops() {
    local dev=$1 rw=$2 bs=$3 secs=$4
    shift 4
    fio --name=t --filename="$dev" --direct=1 --ioengine=libaio --rw="$rw" \
        --bs="$bs" --time_based --runtime="$secs" --randrepeat=0 \
        --output-format=json "$@" 2>/dev/null |
        fio_json 'round(j["read"]["iops"]+j["write"]["iops"])'
}
