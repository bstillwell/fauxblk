#!/bin/bash
# A zone reset racing a write to the same zone. The drive takes the two in
# some order, and its backing file has to follow that order: either the
# write lands and the reset then drops it, or the reset goes first and the
# write fails on the write pointer. The zone reads back as zeroes both ways.
# Data left behind means the reset's hole punch overtook the write.
#
# The writes are durable ones (FUA), the slow kind on the backing file, so
# the punch has every chance to get ahead.

. "$(dirname "$0")/lib.sh"
require_cmd python3 blkzone

PROFILE=${1:-generic-smr-hm}
ROUNDS=${ROUNDS:-300}
start_drive smr "$PROFILE" --capacity 64GB
first_seq=$(blkzone report "$DEV" | awk '/SEQ_WRITE_REQUIRED/ {sub(",","",$2); print $2; exit}')
echo "profile $PROFILE on $DEV, racing in the zone at sector $first_seq"

python3 - "$DEV" "$((first_seq * 512))" "$ROUNDS" <<'PY'
import fcntl, mmap, os, random, struct, sys, threading, time

dev, zone, rounds = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
BLKRESETZONE = 0x40101283  # _IOW(0x12, 131, struct blk_zone_range)
HEAD, BODY = 4096, 1 << 20
fd = os.open(dev, os.O_RDWR | os.O_DIRECT)
zone_sectors = int(open(f"/sys/block/{os.path.basename(dev)}/queue/chunk_sectors").read())

def buf(size, fill):
    m = mmap.mmap(-1, size)  # page aligned, for O_DIRECT
    m.write(bytes([fill]) * size)
    return m

def reset():
    fcntl.ioctl(fd, BLKRESETZONE, struct.pack("QQ", zone // 512, zone_sectors))

head, body, back = buf(HEAD, 0x5a), buf(BODY, 0xa5), buf(HEAD + BODY, 0)
zeroes = bytes(HEAD + BODY)
landed = lost = 0
for i in range(rounds):
    reset()
    os.pwritev(fd, [head], zone)
    go = threading.Barrier(2)
    result = {}

    def write():
        go.wait()
        try:
            os.pwritev(fd, [body], zone + HEAD, os.RWF_DSYNC)
            result["write"] = True
        except OSError:
            result["write"] = False  # the reset got there first

    def racing_reset(delay):
        go.wait()
        time.sleep(delay)
        reset()

    threads = [threading.Thread(target=write),
               threading.Thread(target=racing_reset, args=(random.choice([0, random.uniform(0, 0.0005)]),))]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    landed += result["write"]
    lost += not result["write"]
    os.preadv(fd, [back], zone)
    if back[:] != zeroes:
        at = next(n for n, b in enumerate(back[:]) if b)
        sys.exit(f"FAIL: round {i}: data at byte {at} of a zone that was just reset "
                 f"(write {'landed' if result['write'] else 'failed'})")
print(f"{rounds} rounds: the write beat the reset in {landed}, lost to it in {lost}; "
      "the zone read back as zeroes every time")
PY
