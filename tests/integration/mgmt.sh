#!/bin/bash
# smartctl and nvme-cli against the management devices, before and after
# some injected damage.

. "$(dirname "$0")/lib.sh"

export FAUXBLK_RUN_DIR=$WORK/run

mgmt_dev() { grep -o '/dev/faux[a-z]*[0-9]*' "$WORK/$1.log" | head -1; }

start_drive hdd "${HDD_PROFILE:-seagate-exos-x18}"
"$FAUXBLK" inject hdd pending --lba 1000000 >/dev/null
dd if="$DEV" of=/dev/null bs=4096 skip=125000 count=1 iflag=direct status=none 2>/dev/null || true
SG=$(mgmt_dev hdd)
echo "== smartctl on $SG"
# smartctl's exit status flags things like a non-empty error log
(smartctl -i -H -A -l error -d sat "$SG" || true) |
    grep -E "Model|Serial|Capacity|overall|Pending|Uncorrect|Error Count|UNC at"

start_drive nvme "${NVME_PROFILE:-samsung-990-pro}"
"$FAUXBLK" inject nvme wear --percent-used 97 --available-spare 4 >/dev/null
NV=$(mgmt_dev nvme)
echo "== nvme-cli on $NV"
nvme id-ctrl "$NV" | grep -E "^(mn|sn|fr) "
nvme smart-log "$NV" | grep -E "critical_warning|available_spare[[:space:]]|percentage_used|^temperature"
