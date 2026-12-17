//! Expose a [`Drive`] as /dev/ublkbN.

use std::fs::File;
use std::mem::ManuallyDrop;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::FileExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use libublk::ctrl::{UblkCtrl, UblkCtrlBuilder};
use libublk::io::{UblkDev, UblkIOCtx, UblkQueue};
use libublk::ops::{RawOp, TgtFd};
use libublk::{BufDesc, UblkError, UblkFlags, UblkRuntime, ops, sys};

use crate::drive::{BackingOp, Drive, IoOp, IoReq, Prepared};
use crate::profile::DriveClass;
use crate::zones::BLK_ZONE_SIZE;

const IO_BUF_BYTES: u32 = 1 << 20;

/// Set when shutting down, so requests parked on a long emulated delay
/// (a hang, slow error recovery) finish now instead of holding up the
/// device teardown.
static STOPPING: AtomicBool = AtomicBool::new(false);
const SLEEP_SLICE: Duration = Duration::from_millis(250);

/// Where every queue ring has the drive's files registered, as returned by
/// `add_fd` when the target was set up.
#[derive(Debug, Clone, Copy)]
struct Files {
    /// The backing file.
    data: u16,
    /// The backing file again, opened O_DSYNC, for FUA writes.
    dsync: u16,
}

/// How many times a backing op that says "try again" (EAGAIN) or was
/// interrupted (EINTR) is retried before the request fails with EIO.
const RETRIES: u32 = 4;

pub struct UblkOptions {
    /// Requested device id, -1 to let the kernel pick.
    pub id: i32,
}

/// Run the drive until the ublk device is stopped (e.g. by a signal handler
/// calling [`stop`]). `started` is called with the device id once
/// /dev/ublkbN exists.
pub fn run(
    drive: Arc<Drive>,
    opts: &UblkOptions,
    started: impl FnOnce(i32) + Send + Sync + 'static,
) -> Result<()> {
    let (class, nr_queues, depth) = {
        let st = drive.state();
        let class = st.profile.class;
        match class {
            // One actuator, so one queue. NCQ depth is 32 on SATA.
            DriveClass::Hdd | DriveClass::SmrHm => (class, 1, 32),
            DriveClass::Nvme => {
                let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
                (class, cpus.min(4) as u16, 128)
            }
        }
    };
    let name = drive.state().name.clone();

    // Data moves with pread/pwrite on the ublk char device rather than
    // through shared buffers. Zoned devices require that, and it keeps a
    // single I/O path for every drive type.
    let mut ctrl_flags = sys::UBLK_F_USER_COPY as u64;
    if class == DriveClass::SmrHm {
        ctrl_flags |= sys::UBLK_F_ZONED as u64;
    }

    let ctrl = UblkCtrlBuilder::default()
        .name("fauxblk")
        .id(opts.id)
        .nr_queues(nr_queues)
        .depth(depth)
        .io_buf_bytes(IO_BUF_BYTES)
        .ctrl_flags(ctrl_flags)
        .dev_flags(UblkFlags::UBLK_DEV_F_ADD_DEV)
        .build()
        .context("creating ublk device (is ublk_drv loaded?)")?;

    let files = Arc::new(OnceLock::new());
    let tgt_files = files.clone();
    let tgt_drive = drive.clone();
    let tgt_init = move |dev: &mut UblkDev| {
        set_params(dev, &tgt_drive);
        // The drive owns both handles and outlives the device, so the fd
        // numbers stay theirs for as long as the rings use them.
        let backing = tgt_drive.backing();
        let data = dev.tgt.add_fd(backing.file().as_raw_fd())?;
        let dsync = dev.tgt.add_fd(backing.dsync_file().as_raw_fd())?;
        tgt_files
            .set(Files { data, dsync })
            .expect("the target is set up once");
        dev.set_target_json(
            serde_json::json!({ "fauxblk": { "name": name, "class": class.to_string() } }),
        );
        Ok(())
    };

    let q_drive = drive.clone();
    let q_fn = move |qid: u16, dev: &Arc<UblkDev>| {
        let files = *files.get().expect("target set up before its queues");
        queue_loop(qid, dev, q_drive.clone(), files)
    };
    let on_start = move |ctrl: &UblkCtrl| started(ctrl.dev_info().dev_id as i32);

    ctrl.run_target(tgt_init, q_fn, on_start)
        .context("running ublk target")?;
    Ok(())
}

/// Ask a running device to shut down; [`run`] returns once its queues exit.
pub fn stop(dev_id: i32) -> Result<()> {
    STOPPING.store(true, Ordering::SeqCst);
    UblkCtrl::new_simple(dev_id)?.kill_dev()?;
    Ok(())
}

fn set_params(dev: &mut UblkDev, drive: &Drive) {
    let st = drive.state();
    let p = &st.profile;
    let size = st.size_bytes();
    let lbs_shift = p.geometry.logical_block_size.trailing_zeros() as u8;
    let pbs_shift = p.geometry.physical_block_size.trailing_zeros() as u8;

    let mut attrs = 0;
    let mut types = sys::UBLK_PARAM_TYPE_BASIC;
    let mut discard = sys::ublk_param_discard::default();
    let mut zoned = sys::ublk_param_zoned::default();
    let mut chunk_sectors = 0;
    match p.class {
        DriveClass::Hdd | DriveClass::SmrHm => {
            attrs |= sys::UBLK_ATTR_ROTATIONAL;
            if p.hdd.as_ref().is_some_and(|h| h.write_cache) {
                attrs |= sys::UBLK_ATTR_VOLATILE_CACHE | sys::UBLK_ATTR_FUA;
            }
        }
        DriveClass::Nvme => {
            if !p.nvme.as_ref().is_some_and(|n| n.plp) {
                attrs |= sys::UBLK_ATTR_VOLATILE_CACHE | sys::UBLK_ATTR_FUA;
            }
            types |= sys::UBLK_PARAM_TYPE_DISCARD;
            discard = sys::ublk_param_discard {
                discard_granularity: p.geometry.physical_block_size,
                max_discard_sectors: u32::MAX >> 9,
                max_write_zeroes_sectors: u32::MAX >> 9,
                max_discard_segments: 1,
                ..Default::default()
            };
        }
    }

    drop(st);
    if let Some(z) = drive.zones() {
        types |= sys::UBLK_PARAM_TYPE_ZONED;
        chunk_sectors = (z.zone_bytes() >> 9) as u32;
        zoned = sys::ublk_param_zoned {
            max_open_zones: z.max_open(),
            max_active_zones: z.max_active(),
            max_zone_append_sectors: dev.dev_info().max_io_buf_bytes >> 9,
            ..Default::default()
        };
    }

    dev.tgt.dev_size = size;
    dev.tgt.params = sys::ublk_params {
        types,
        basic: sys::ublk_param_basic {
            attrs,
            logical_bs_shift: lbs_shift,
            physical_bs_shift: pbs_shift,
            io_min_shift: pbs_shift,
            io_opt_shift: pbs_shift,
            max_sectors: dev.dev_info().max_io_buf_bytes >> 9,
            chunk_sectors,
            dev_sectors: size >> 9,
            ..Default::default()
        },
        discard,
        zoned,
        ..Default::default()
    };
}

/// One task per tag on libublk's per-queue runtime, which also drives the
/// queue's io_uring.
fn queue_loop(qid: u16, dev: &Arc<UblkDev>, drive: Arc<Drive>, files: Files) {
    let res = UblkRuntime::run_io_tasks(dev, qid, move |q, tag| {
        let drive = drive.clone();
        async move {
            match io_task(&q, tag, &drive, files).await {
                Err(UblkError::QueueIsDown) | Ok(()) => {}
                Err(e) => log::error!("queue {qid} tag {tag}: {e}"),
            }
            Ok(())
        }
    });
    if let Err(e) = res {
        log::error!("queue {qid}: {e}");
    }
}

async fn io_task(q: &UblkQueue, tag: u16, drive: &Drive, files: Files) -> Result<(), UblkError> {
    // This tag's buffer. Backing-file ops read into and write from it by
    // raw pointer; see transfer() for why that's sound.
    let mut buf = vec![0u8; q.dev().dev_info().max_io_buf_bytes as usize];
    // User copy: no buffer to register, data moves through the char device.
    q.submit_io_prep_cmd(tag, BufDesc::Slice(&[])).await?;
    loop {
        let (res, append_lba) = handle_io(q, tag, &mut buf, drive, files).await;
        let desc = match append_lba {
            Some(lba) => BufDesc::ZonedAppendLba(lba),
            None => BufDesc::Slice(&[]),
        };
        q.submit_io_commit_cmd(tag, desc, res).await?;
    }
}

/// The ublk char device, for copying request data in and out.
fn cdev(q: &UblkQueue) -> ManuallyDrop<File> {
    // SAFETY: fds()[0] is /dev/ublkcN, owned by the UblkDev which outlives
    // the queue; ManuallyDrop stops us closing it.
    ManuallyDrop::new(unsafe { File::from_raw_fd(q.dev().tgt.fds()[0]) })
}

async fn handle_io(
    q: &UblkQueue,
    tag: u16,
    buf: &mut [u8],
    drive: &Drive,
    files: Files,
) -> (i32, Option<u64>) {
    let iod = q.get_iod(tag);
    let offset = iod.start_sector << 9;
    let pos = UblkIOCtx::ublk_user_copy_pos(q.get_qid(), tag, 0);
    let cdev = cdev(q);

    let op = match iod.op_flags & 0xff {
        sys::UBLK_IO_OP_READ => IoOp::Read,
        sys::UBLK_IO_OP_WRITE => IoOp::Write,
        sys::UBLK_IO_OP_FLUSH => IoOp::Flush,
        sys::UBLK_IO_OP_DISCARD => IoOp::Discard,
        sys::UBLK_IO_OP_WRITE_ZEROES => IoOp::WriteZeroes,
        sys::UBLK_IO_OP_ZONE_APPEND => IoOp::ZoneAppend,
        sys::UBLK_IO_OP_ZONE_OPEN => IoOp::ZoneOpen,
        sys::UBLK_IO_OP_ZONE_CLOSE => IoOp::ZoneClose,
        sys::UBLK_IO_OP_ZONE_FINISH => IoOp::ZoneFinish,
        sys::UBLK_IO_OP_ZONE_RESET => IoOp::ZoneReset,
        sys::UBLK_IO_OP_ZONE_RESET_ALL => IoOp::ZoneResetAll,
        sys::UBLK_IO_OP_REPORT_ZONES => {
            // nr_sectors holds the number of zones asked for here
            let bytes = (iod.nr_sectors as usize * BLK_ZONE_SIZE).min(buf.len());
            drive.report_zones(offset, &mut buf[..bytes]);
            return match cdev.write_all_at(&buf[..bytes], pos) {
                Ok(()) => (bytes as i32, None),
                Err(_) => (-libc::EIO, None),
            };
        }
        _ => return (-libc::EOPNOTSUPP, None),
    };
    let req = IoReq {
        op,
        offset,
        len: iod.nr_sectors << 9,
        fua: iod.op_flags & sys::UBLK_IO_F_FUA != 0,
    };
    let len = req.len as usize;
    // Discards and write-zeroes carry no data and may be as large as
    // set_params allows, far beyond the buffer.
    if op.moves_data() && len > buf.len() {
        return (-libc::EINVAL, None);
    }

    if matches!(op, IoOp::Write | IoOp::ZoneAppend)
        && cdev.read_exact_at(&mut buf[..len], pos).is_err()
    {
        return (-libc::EIO, None);
    }
    // Copied in before prepare, so a failed copy never moves a write
    // pointer.
    let p = drive.prepare(&req, Instant::now());
    // A zone reset's punch and the writes around it go in the order the
    // drive accepted them; everything else goes straight away.
    p.turn().await;
    let host = run_backing(q, files, &p, buf).await;
    let done = drive.complete(p, host);
    // Copied out inside the emulated delay, so the copy isn't lateness.
    if op == IoOp::Read && done.result > 0 && cdev.write_all_at(&buf[..len], pos).is_err() {
        drive.record_completion(done.complete_at, Instant::now());
        return (-libc::EIO, None);
    }
    sleep_until(done.complete_at).await;
    drive.record_completion(done.complete_at, Instant::now());
    (done.result, done.append_offset.map(|off| off >> 9))
}

/// Run a prepared request's backing work through the queue's io_uring, so
/// a page-cache miss, a throttled write, a slow fdatasync or a big hole
/// punch stalls only this tag, never the queue thread. Each step waits for
/// the last, so the tag has at most one op in flight. Returns a positive
/// errno on failure.
async fn run_backing(q: &UblkQueue, files: Files, p: &Prepared, buf: &mut [u8]) -> Result<(), i32> {
    let data = q.fixed_fd(files.data);
    match p.op {
        BackingOp::Read { offset, len } => transfer(data, Dir::Read, &mut buf[..len], offset).await,
        BackingOp::Write { offset, len, dsync } => {
            // FUA: the O_DSYNC handle makes only this write durable,
            // where an fdatasync would flush everyone's dirty data.
            let file = if dsync { q.fixed_fd(files.dsync) } else { data };
            transfer(file, Dir::Write, &mut buf[..len], offset).await
        }
        BackingOp::Sync => errno_of(run_op("fdatasync", || ops::fsync(data, true)).await),
        BackingOp::Punch(ref ranges) => {
            // Discard and write-zeroes give one range, a zone reset one,
            // a reset-all one per sequential zone holding data.
            const PUNCH: i32 = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
            for &(off, len) in ranges {
                errno_of(run_op("hole punch", || ops::fallocate(data, PUNCH, off, len)).await)?;
            }
            Ok(())
        }
        BackingOp::None => Ok(()),
    }
}

/// Submit a backing op, built by `submit`, and await it, submitting it
/// again a few times if it says "try again" or was interrupted. Returns
/// its result: bytes moved or a negative errno. An op that couldn't be
/// queued on the ring is -EIO.
async fn run_op(what: &str, mut submit: impl FnMut() -> Result<RawOp, UblkError>) -> i32 {
    let mut retries = 0;
    loop {
        let res = match submit() {
            Ok(op) => op.await,
            Err(e) => {
                log::warn!("queueing backing {what}: {e}");
                return -libc::EIO;
            }
        };
        match res {
            e if e != -libc::EAGAIN && e != -libc::EINTR => return e,
            _ if retries < RETRIES => retries += 1,
            _ => return -libc::EIO,
        }
    }
}

/// A result from [`run_op`] as `Ok` or a positive errno.
fn errno_of(res: i32) -> Result<(), i32> {
    if res < 0 { Err(-res) } else { Ok(()) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dir {
    Read,
    Write,
}

impl Dir {
    fn name(self) -> &'static str {
        match self {
            Dir::Read => "read",
            Dir::Write => "write",
        }
    }
}

/// Move all of `buf` between memory and `file` at `offset` through the
/// queue's io_uring, resubmitting the rest after a short transfer. A
/// transfer that makes no progress is EIO. Returns a positive errno on
/// failure.
async fn transfer(file: TgtFd, dir: Dir, buf: &mut [u8], mut offset: u64) -> Result<(), i32> {
    let mut done = 0;
    while done < buf.len() {
        let rest = &mut buf[done..];
        // A request is at most the 1 MiB buffer.
        let len = rest.len() as u32;
        // SAFETY: the kernel uses `rest` until the op's completion is
        // reaped, which, if the future were dropped first, could be after
        // `rest` is freed. It never is:
        // 1. the queue runtime waits for every io task to finish, and an
        //    io task always awaits its op to completion;
        // 2. if the ring fails, libublk leaks the runtime and its tasks
        //    rather than freeing them;
        // 3. panics abort (see Cargo.toml), so no task unwinds mid-op.
        // `rest` is this tag's own buffer, and this is the tag's only op
        // in flight, so nothing else touches it meanwhile.
        let ptr = rest.as_mut_ptr();
        let res = run_op(dir.name(), || unsafe {
            match dir {
                Dir::Read => ops::read_at_raw(file, ptr, len, offset),
                Dir::Write => ops::write_at_raw(file, ptr, len, offset),
            }
        })
        .await;
        match res {
            n if n > 0 => {
                done += n as usize;
                offset += n as u64;
            }
            0 => return Err(libc::EIO),
            e => return Err(-e),
        }
    }
    Ok(())
}

/// Park this request on the queue's io_uring until the drive model says
/// it's finished. Using an io_uring timeout keeps everything on the one
/// event loop.
async fn sleep_until(when: Instant) {
    loop {
        let now = Instant::now();
        if when <= now || STOPPING.load(Ordering::Relaxed) {
            return;
        }
        let slept = match ops::sleep((when - now).min(SLEEP_SLICE)) {
            Ok(timer) => timer.await,
            Err(e) => Err(e),
        };
        // Retrying a broken ring would spin until `when`, which a hang
        // fault can put an hour out.
        if let Err(e) = slept {
            log::warn!("emulated delay cut short: {e}");
            return;
        }
    }
}
