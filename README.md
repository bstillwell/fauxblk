# fauxblk

Drive emulator using [ublk](https://docs.kernel.org/block/ublk.html).

fauxblk presents emulated SATA hard drives, host-managed SMR drives and NVMe
SSDs to Linux as real block devices. Each drive is backed by a sparse file and
tries to behave like the physical model it's pretending to be: an HDD is
quicker on its outer tracks than its inner ones, a consumer NVMe drive falls
off a cliff once its SLC cache is full, and so on. Failures such as bad
sectors and bit-rot can be injected while the drive is running.

This is a work in progress.

## Building

```
cargo build --release
```

Running drives needs Linux 6.6 or newer with the `ublk_drv` module loaded.
Everything else (profiles, the timing models, protocol handling) builds and
tests on any Unix.

## Usage

```
# see what drive models are available
fauxblk profiles list

# create an 8TB drive backed by a sparse file
fauxblk create --profile generic-hdd /var/lib/fauxblk/hdd0.img

# override profile values at creation time
fauxblk create --profile generic-nvme --capacity 1TB \
    --set nvme.read_latency_us=90 /var/lib/fauxblk/nvme0.img

fauxblk info /var/lib/fauxblk/hdd0.img

# serve it as /dev/ublkbN until interrupted (needs root and ublk_drv)
sudo modprobe ublk_drv
sudo fauxblk run /var/lib/fauxblk/hdd0.img
```

Drive state (serial number, the profile the drive was created with, wear
counters) is kept next to the backing file in `<file>.fauxblk.json`.

## Timing accuracy

fauxblk slows I/O down to match the drive it's emulating, but it can't make
anything faster than the storage under the backing file. Emulating a fast
NVMe drive on a file that lives on a SATA SSD will top out at the SATA SSD's
speed once the page cache fills. Put backing files on something quicker than
the drive you're emulating, or use `--no-timing` when you just need the data
path (e.g. to prefill a drive).

## Profiles

Profiles are TOML files under `profiles/` and are compiled into the binary.
`fauxblk profiles show <name>` prints one; pass a path to `--profile` to use
your own.

## License

GPL-2.0
