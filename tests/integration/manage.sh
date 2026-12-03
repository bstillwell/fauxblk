#!/bin/bash
# list, stop and remove against real drives.

. "$(dirname "$0")/lib.sh"

export FAUXBLK_RUN_DIR=$WORK/run

fail() {
    echo "FAIL: $*" >&2
    exit 1
}

start_drive hdd seagate-exos-x18 -c 64GB
HDD_DEV=$DEV
start_drive nvme samsung-990-pro -c 16GB
"$FAUXBLK" create -p generic-smr-hm "$WORK/smr.img" >/dev/null

echo "== list"
"$FAUXBLK" list | tee "$WORK/list"
grep -q "^hdd .*running.*$HDD_DEV" "$WORK/list" || fail "hdd not listed"
grep -q "^nvme .*running.*/dev/fauxnvme" "$WORK/list" || fail "nvme not listed"
grep -q "^smr " "$WORK/list" && fail "stopped drive listed without --all"

echo "== list --all"
"$FAUXBLK" list --all --dir "$WORK" | tee "$WORK/list"
grep -q "^smr .*stopped" "$WORK/list" || fail "smr not listed as stopped"
[ "$(grep -c '^hdd ' "$WORK/list")" = 1 ] || fail "running drive listed twice"

echo "== stop hdd"
"$FAUXBLK" stop hdd
[ -e "$HDD_DEV" ] && fail "$HDD_DEV still there"
"$FAUXBLK" list --all --dir "$WORK" | grep -q "^hdd .*stopped" ||
    fail "hdd not stopped"

echo "== remove"
"$FAUXBLK" remove --yes nvme 2>&1 && fail "removed a running drive"
"$FAUXBLK" remove nvme --force </dev/null 2>&1 && fail "removed without --yes"
"$FAUXBLK" remove --force --yes nvme
[ -e "$WORK/nvme.img" ] && fail "nvme image left behind"
"$FAUXBLK" remove --yes --dir "$WORK" hdd
"$FAUXBLK" remove --yes "$WORK/smr.img"
ls "$WORK"/*.img "$WORK"/*.json 2>/dev/null && fail "files left behind"
[ -z "$("$FAUXBLK" list --all --dir "$WORK")" ] || fail "list not empty"

echo "ok"
