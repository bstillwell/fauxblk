# fauxblk

Drive emulator using [ublk](https://docs.kernel.org/block/ublk.html).

fauxblk presents emulated SATA hard drives, SMR drives and NVMe SSDs to
Linux as real block devices, each backed by a sparse file. The point is to
behave like the physical drive, not just store bytes:

- **HDDs** are faster on the outer tracks than the inner ones, pay for
  seeks and rotational latency, stream sequential reads through read-ahead
  and buffer writes in a write-back cache. Random I/O gets a modest boost
  from NCQ at queue depth.
- **Device-managed SMR** drives absorb random writes in a media cache and
  fall off a cliff once it's full.
- **Host-managed SMR** drives show up as zoned block devices and enforce
  write pointers, open/active zone limits and resets.
- **NVMe** drives have per-command latency, IOPS and bandwidth limits.
  Consumer models have an SLC cache cliff (much worse on QLC) and DRAM-less
  mapping misses. Enterprise models stay flat and have power loss
  protection. Everything heats up and throttles under sustained load.

Faults can be injected into a running drive: pending, marginal and bad
sectors, silent or detected bit-rot, latency spikes, hangs, a dead drive,
read-only mode, wear and gradual aging. They show up the way they would on
real hardware. Reads fail after the drive's retry time, rewrites reallocate
sectors until the spares run out, and SMART and the NVMe health log keep
score.

`smartctl` works against SATA drives and `nvme-cli` against NVMe drives.

## Requirements

- Linux 6.6 or newer (zoned ublk needs 6.6) with `ublk_drv` and `cuse`
  loaded
- root, for ublk and CUSE
- Rust 1.88 or newer to build, plus clang/libclang for the ublk bindings

```
sudo modprobe ublk_drv cuse
cargo build --release
```

The portable parts (profiles, timing models, protocol handling) build and
test on any Unix with `cargo test`.

## Installing on Ubuntu/Debian

CI builds a `.deb` for every push. It's attached to each tagged release
and available as the `fauxblk-deb` artifact on other runs. It installs on
Ubuntu 22.04 or newer, as long as the running kernel is 6.6 or later. To
build one yourself:

```
cargo install cargo-deb
cargo deb                    # target/debian/fauxblk_<version>_amd64.deb
sudo apt install ./target/debian/fauxblk_*.deb
```

The package loads `ublk_drv` and `cuse` at boot and ships a systemd
template unit. `fauxblk@NAME` serves `/var/lib/fauxblk/NAME.img`, and
`/etc/fauxblk/NAME.conf` can pass extra `run` options (see
`/usr/share/doc/fauxblk/examples/drive.conf`):

```
sudo fauxblk create -p seagate-exos-x18 /var/lib/fauxblk/hdd0.img
sudo systemctl enable --now fauxblk@hdd0
sudo fauxblk status hdd0
```

Removing the package stops running drives but leaves the images in
`/var/lib/fauxblk`.

## Quick start

```
fauxblk profiles list

# an 18TB Exos and a 990 PRO, each in a sparse file
fauxblk create -p seagate-exos-x18 /var/lib/fauxblk/hdd0.img
fauxblk create -p samsung-990-pro  /var/lib/fauxblk/nvme0.img

# serve them (each in its own terminal, or under systemd)
sudo fauxblk run /var/lib/fauxblk/hdd0.img
sudo fauxblk run /var/lib/fauxblk/nvme0.img
```

`run` logs which devices it created: the block device `/dev/ublkbN` and a
management device. That's `/dev/fauxsgN` for SATA drives and
`/dev/fauxnvmeN` for NVMe, with the same N.

```
sudo smartctl -a -d sat /dev/fauxsg0
sudo nvme smart-log /dev/fauxnvme1
sudo blkzone report /dev/ublkb2      # host-managed SMR
```

Useful `create` options:

- `--capacity 4TB` resizes a profile. Zoned profiles keep their share of
  conventional zones.
- `--set key=value` overrides any profile field, e.g.
  `--set hdd.outer_mbps=250` or `--set nvme.slc_cache.dynamic_gib=50`.

Useful `run` options:

- `--no-timing` turns timing emulation off, e.g. while filling a drive.
- `--selftest-speedup N` makes self-tests finish N times faster. A real
  extended test on an 18TB drive takes about a day.

## Managing drives

```
sudo fauxblk list                  # running drives and their devices
sudo fauxblk list --all            # plus stopped ones in /var/lib/fauxblk
sudo fauxblk stop hdd0             # shut down cleanly, like Ctrl-C
sudo fauxblk remove hdd0           # delete the image and its state
sudo fauxblk remove --force hdd0   # stop it first if it's running
```

`remove` asks before deleting anything. `--yes` skips the question.
Drives can be named, or given by image path if they live outside
`/var/lib/fauxblk` (or pass `--dir`). For drives run by the
`fauxblk@NAME` unit, `systemctl stop`/`disable` works too. `fauxblk stop`
stops the unit, but it doesn't disable it.

## Injecting faults

Talk to a running drive by name (or backing file path):

```
sudo fauxblk inject hdd0 pending --lba 123456789          # unreadable until rewritten
sudo fauxblk inject hdd0 marginal --lba 5000 --count 8     # slow but readable
sudo fauxblk inject hdd0 bad --lba 9000                    # can't be read or remapped
sudo fauxblk inject hdd0 bitrot --lba 40000 --bits 4       # silent corruption
sudo fauxblk inject hdd0 bitrot --lba 40000 --detected     # ECC catches it -> pending
sudo fauxblk inject hdd0 latency --ms 200 --probability 0.01
sudo fauxblk inject hdd0 hang --secs 60
sudo fauxblk inject hdd0 die
sudo fauxblk inject hdd0 aging --per-tb-read 2 --per-hour 0.5
sudo fauxblk inject nvme0 read-only
sudo fauxblk inject nvme0 wear --percent-used 97 --available-spare 4

sudo fauxblk status hdd0
sudo fauxblk clear hdd0 [kind]
```

LBAs are in the drive's logical blocks. Defects cover whole physical
sectors, so on a 512e drive one defect spans 8 LBAs. Defects, error history,
reallocations and wear live in the drive's sidecar file and survive
restarts, so they behave like permanent damage. A hang only lasts until the
drive restarts.

The control socket is `/run/fauxblk/<name>.sock` (override the directory
with `FAUXBLK_RUN_DIR`). It speaks one JSON object per line if you'd rather
script it directly:

```
echo '{"cmd":"inject","fault":{"kind":"defect","defect":"pending","lba":1000}}' |
    sudo socat - UNIX-CONNECT:/run/fauxblk/hdd0.sock
```

## Profiles

Profiles are TOML files under `profiles/`, compiled into the binary. Use
`fauxblk profiles show <name>` to print one, or pass a path to `--profile` to
use your own.

| class | profiles |
|---|---|
| HDD (CMR) | Seagate Exos M 32TB, Seagate Exos X18, WD Ultrastar HC550, Toshiba MG09, Seagate IronWolf 8TB, WD Red Plus 8TB |
| HDD (DM-SMR) | Seagate BarraCuda 2TB, WD Red 4TB EFAX |
| HM-SMR | WD Ultrastar HC650, WD Ultrastar HC6100, Seagate Exos X20z |
| NVMe consumer | Samsung 990 PRO, WD Black SN770, Crucial P3 |
| NVMe enterprise | Micron 7450 PRO, Samsung PM9A3, Solidigm D7-P5520 |

There's also a `generic-*` profile for each class. Numbers come from vendor
datasheets and published reviews where they exist. Seek times, inner track
rates, cache sizes and the like often aren't published, so those are
educated guesses, and each file says which is which. Identity strings match
what real units report, so smartctl's drive database recognises them.

A profile has these sections:

- `[identity]`: model, firmware, serial pattern, OUI, PCI IDs
- `[geometry]`: capacity, sector sizes
- `[hdd]` (plus `[hdd.media_cache]` for DM-SMR), `[zoned]` or `[nvme]`
  (plus `[nvme.slc_cache]` and `[nvme.thermal]`): the timing model
- `[health]`: spare sectors, error recovery time, endurance

## How it fits together

```
          fio, filesystems...             smartctl -d sat   nvme-cli
                  |                              |              |
             /dev/ublkbN                    /dev/fauxsgN  /dev/fauxnvmeN
                  |  ublk (io_uring)             |   CUSE       |
                  v                              v              v
   +----------------------------------------------------------------------+
   | Drive:  zone rules -> fault checks -> sparse file -> timing model   |
   |         SMART / NVMe health, self-tests, sidecar state             |
   +----------------------------------------------------------------------+
                  ^
            control socket  <-  fauxblk inject / status / clear
```

ublk only carries block I/O. It can't pass SG_IO or NVMe admin ioctls back
to userspace, so management tools talk to a separate character device that
fauxblk serves through CUSE from the same drive state.

Completion times come from the timing model and are enforced with io_uring
timeouts, so latency is real wall-clock latency.

## Limitations

- Pass the management device to tools explicitly. `nvme list` and
  `smartctl --scan` walk sysfs and real device names, so they won't find
  fauxblk drives. smartctl needs `-d sat`.
- fauxblk can slow I/O down but can't make it faster than the storage under
  the backing file. Emulating a fast NVMe drive on a file on a SATA SSD tops
  out at the SATA SSD's speed once the page cache fills. Put backing files
  on something faster than what you're emulating.
- Very high IOPS (hundreds of thousands) are limited by the emulator's own
  CPU cost.
- The management devices only support 64-bit callers.
- Write pointers and counters are saved every minute and on clean shutdown.
  A `kill -9` can lose the last minute of zone state.
- Zone resets don't fence writes to the same zone. A write still in flight
  when the zone is reset can land afterwards: a real drive would fail it,
  fauxblk completes it, and its data reads back from beyond the write
  pointer. A write issued while the reset is still running can be wiped by
  it. The kernel leaves ordering resets and writes to the host. Since Linux
  6.19 it fails ordinary writes to the zone start until the reset
  completes, but zone appends, and all writes on older kernels, get
  through. A host that waits for its resets sees neither race.
- Until libublk 0.5.1, each queue thread counts as blocked on I/O while
  idle (iowait, vmstat's `b` column, /proc/pressure/io) and wakes once a
  second.

## Tests

```
cargo test                              # unit tests, any OS
sudo tests/integration/hdd-timing.sh    # Linux: needs ublk_drv, fio
sudo tests/integration/nvme-timing.sh
sudo tests/integration/smr-zones.sh
sudo tests/integration/dmsmr.sh
sudo tests/integration/faults.sh
sudo tests/integration/mgmt.sh          # needs smartmontools, nvme-cli
sudo tests/integration/manage.sh        # list, stop, remove
sudo tests/integration/data-verify.sh   # checksummed fio on every drive class
sudo tests/integration/write-zeroes.sh  # blkdiscard -z reads back as zeroes
sudo tests/integration/stop-hang.sh     # stop doesn't wait out a hang fault
```

The integration scripts take a profile name as their first argument.

## License

GPL-2.0
