//! Expose a [`Drive`] as /dev/ublkbN.

use std::fs::File;
use std::mem::ManuallyDrop;
use std::os::fd::FromRawFd;
use std::os::unix::fs::FileExt;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use io_uring::EnterFlags;
use io_uring::types::{SubmitArgs, Timespec};
use libublk::ctrl::{UblkCtrl, UblkCtrlBuilder};
use libublk::io::{UblkDev, UblkIOCtx, UblkQueue};
use libublk::uring_async::{
    ublk_reap_io_events_with_update_queue, ublk_submit_sqe_async, ublk_wake_task,
};
use libublk::{BufDesc, UblkError, UblkFlags, UblkUringData, sys};

use crate::drive::{Drive, IoOp, IoReq};
use crate::profile::DriveClass;
use crate::zones::BLK_ZONE_SIZE;

const IO_BUF_BYTES: u32 = 1 << 20;

/// Set when shutting down, so requests parked on a long emulated delay
/// (a hang, slow error recovery) finish now instead of holding up the
/// device teardown.
static STOPPING: AtomicBool = AtomicBool::new(false);
const SLEEP_SLICE: Duration = Duration::from_millis(250);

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

    let tgt_drive = drive.clone();
    let tgt_init = move |dev: &mut UblkDev| {
        set_params(dev, &tgt_drive);
        dev.set_target_json(
            serde_json::json!({ "fauxblk": { "name": name, "class": class.to_string() } }),
        );
        Ok(())
    };

    let q_drive = drive.clone();
    let q_fn = move |qid: u16, dev: &UblkDev| queue_loop(qid, dev, q_drive.clone());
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
            max_zone_append_sectors: dev.dev_info.max_io_buf_bytes >> 9,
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
            max_sectors: dev.dev_info.max_io_buf_bytes >> 9,
            chunk_sectors,
            dev_sectors: size >> 9,
            ..Default::default()
        },
        discard,
        zoned,
        ..Default::default()
    };
}

fn queue_loop(qid: u16, dev: &UblkDev, drive: Arc<Drive>) {
    let q = match UblkQueue::new(qid, dev) {
        Ok(q) => Rc::new(q),
        Err(e) => {
            log::error!("queue {qid}: {e}");
            return;
        }
    };
    let exe_rc = Rc::new(smol::LocalExecutor::new());
    let exe = exe_rc.clone();
    let mut tasks = Vec::new();
    for tag in q.tags() {
        let q = q.clone();
        let drive = drive.clone();
        tasks.push(exe.spawn(async move {
            match io_task(&q, tag, &drive).await {
                Err(UblkError::QueueIsDown) | Ok(()) => {}
                Err(e) => log::error!("queue {qid} tag {tag}: {e}"),
            }
        }));
    }
    smol::block_on(exe_rc.run(async move {
        let run_ops = || while exe.try_tick() {};
        let done = || tasks.iter().all(|t| t.is_finished());
        if let Err(e) = event_loop(&q, run_ops, done).await {
            log::error!("queue {qid} event loop: {e}");
        }
    }));
}

/// libublk's `wait_and_handle_io_events`, except the wait isn't counted as
/// iowait. Every tag keeps a fetch command in flight, so an idle queue
/// thread parked in io_uring_enter would otherwise show up as a task
/// blocked on I/O forever: one per queue in iowait, vmstat's `b` column and
/// /proc/pressure/io. IORING_ENTER_NO_IOWAIT (Linux 6.15) turns that off.
async fn event_loop(
    q: &UblkQueue<'_>,
    run_ops: impl Fn(),
    done: impl Fn() -> bool,
) -> Result<(), UblkError> {
    let flags = if libublk::with_task_io_ring(|r| r.params().is_feature_no_iowait()) {
        EnterFlags::NO_IOWAIT
    } else {
        EnterFlags::empty()
    };
    let idle = Timespec::new().sec(20);
    let poll = || async {
        let stopping = q.is_stopping();
        let res = libublk::with_task_io_ring_mut(|r| {
            let args = SubmitArgs::new().timespec(&idle);
            r.submitter()
                .submit_with_args_and_flags(usize::from(!stopping), &args, flags)
        });
        match res {
            _ if stopping => Err(UblkError::QueueIsDown),
            Err(e) if e.raw_os_error() == Some(libc::ETIME) => Ok(true),
            Err(e) => Err(UblkError::IOError(e)),
            Ok(_) => Ok(false),
        }
    };
    let reap = |timed_out| {
        ublk_reap_io_events_with_update_queue(q, timed_out, None, |cqe| {
            ublk_wake_task(cqe.user_data(), cqe)
        })
    };
    libublk::run_uring_tasks(poll, reap, run_ops, done).await
}

async fn io_task(q: &UblkQueue<'_>, tag: u16, drive: &Drive) -> Result<(), UblkError> {
    let mut buf = vec![0u8; q.dev.dev_info.max_io_buf_bytes as usize];
    q.submit_io_prep_cmd(tag, BufDesc::Slice(&[]), 0, None)
        .await?;
    loop {
        let (res, append_lba) = handle_io(q, tag, &mut buf, drive).await;
        let desc = match append_lba {
            Some(lba) => BufDesc::ZonedAppendLba(lba),
            None => BufDesc::Slice(&[]),
        };
        q.submit_io_commit_cmd(tag, desc, res).await?;
    }
}

/// The ublk char device, for copying request data in and out.
fn cdev(q: &UblkQueue<'_>) -> ManuallyDrop<File> {
    // SAFETY: fds[0] is /dev/ublkcN, owned by the UblkDev which outlives
    // the queue; ManuallyDrop stops us closing it.
    ManuallyDrop::new(unsafe { File::from_raw_fd(q.dev.tgt.fds[0]) })
}

async fn handle_io(
    q: &UblkQueue<'_>,
    tag: u16,
    buf: &mut [u8],
    drive: &Drive,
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
    if len > buf.len() {
        return (-libc::EINVAL, None);
    }

    if matches!(op, IoOp::Write | IoOp::ZoneAppend)
        && cdev.read_exact_at(&mut buf[..len], pos).is_err()
    {
        return (-libc::EIO, None);
    }
    let done = drive.submit(&req, buf);
    if op == IoOp::Read && done.result > 0 && cdev.write_all_at(&buf[..len], pos).is_err() {
        return (-libc::EIO, None);
    }
    sleep_until(done.complete_at).await;
    (done.result, done.append_offset.map(|off| off >> 9))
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
        let d = (when - now).min(SLEEP_SLICE);
        let ts = io_uring::types::Timespec::new()
            .sec(d.as_secs())
            .nsec(d.subsec_nanos());
        let sqe = io_uring::opcode::Timeout::new(&ts).build();
        let _ = ublk_submit_sqe_async(sqe, UblkUringData::Target as u64).await;
    }
}
