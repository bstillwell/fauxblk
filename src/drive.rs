//! A running drive: backing file plus state, and the request path that the
//! ublk queues call into. Everything here is platform independent so the
//! behaviour can be unit tested without a kernel.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use rand::Rng;

use crate::backing::Backing;
use crate::fault::{Defect, Fault, Geom, Verdict};
use crate::fence::{Turn, ZoneFence};
use crate::lateness::{Lateness, LatenessStats};
use crate::model::{self, MediaModel};
use crate::proto::nvme_admin;
use crate::proto::{Action, ata};
use crate::selftest::{self, Running, TestKind};
use crate::state::{DriveState, sidecar_path};
use crate::zones::ZoneTable;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoOp {
    Read,
    Write,
    Flush,
    Discard,
    WriteZeroes,
    ZoneAppend,
    ZoneOpen,
    ZoneClose,
    ZoneFinish,
    ZoneReset,
    ZoneResetAll,
}

impl IoOp {
    /// Whether the request carries data through the I/O buffer.
    pub fn moves_data(self) -> bool {
        matches!(self, IoOp::Read | IoOp::Write | IoOp::ZoneAppend)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct IoReq {
    pub op: IoOp,
    /// Byte offset into the drive.
    pub offset: u64,
    /// Length in bytes.
    pub len: u32,
    pub fua: bool,
}

/// Result of a request: bytes transferred or a negative errno, and the
/// moment the drive would have finished it.
#[derive(Debug, Clone, Copy)]
pub struct IoDone {
    pub result: i32,
    pub complete_at: Instant,
    /// For zone appends, the byte offset the data landed at.
    pub append_offset: Option<u64>,
}

/// The backing-file work a request needs. The drive decides it; the
/// frontend runs it, as blocking calls or as async ops, then hands the
/// outcome to [`Drive::complete`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackingOp {
    None,
    /// Read `len` bytes at `offset` into the start of the request buffer.
    Read {
        offset: u64,
        len: usize,
    },
    /// Write the start of the request buffer; `dsync` for FUA writes,
    /// which must be durable before they complete. Those go through the
    /// backing file's O_DSYNC handle, which makes only that write durable.
    Write {
        offset: u64,
        len: usize,
        dsync: bool,
    },
    /// Make everything written so far durable.
    Sync,
    /// Deallocate these (offset, length) ranges.
    Punch(Vec<(u64, u64)>),
}

/// A request the drive has accepted and modeled, waiting on its backing
/// work. From [`Drive::prepare`], for [`Drive::complete`].
#[derive(Debug)]
pub struct Prepared {
    /// What to do to the backing file.
    pub op: BackingOp,
    /// Set when the drive failed the request itself; `op` is then `None`.
    failed: Option<i32>,
    /// When the drive finishes it if the backing work succeeds.
    ok_at: Instant,
    /// When it fails, here or on the host: hang and fault delays only.
    err_at: Instant,
    kind: IoOp,
    len: u32,
    append_offset: Option<u64>,
    /// Its place among its zone's writes and resets, held until the
    /// backing work is done.
    turn: Option<Turn>,
}

impl Prepared {
    /// Wait until the backing work may start: a zone reset's punch runs
    /// after the writes accepted before it, and before those accepted
    /// after it. Everything else is ready at once.
    pub async fn turn(&self) {
        if let Some(turn) = &self.turn {
            turn.wait().await;
        }
    }
}

pub struct Drive {
    backing: Backing,
    path: PathBuf,
    sidecar: PathBuf,
    state: Mutex<DriveState>,
    /// When power-on time was last folded into the counters.
    last_tick: Mutex<Instant>,
    /// Held for a whole save, so two saves can't land out of order. Nothing
    /// on the request path takes it.
    save_lock: Mutex<()>,
    model: Mutex<Box<dyn MediaModel>>,
    zones: Option<Mutex<ZoneTable>>,
    /// Orders each zone's hole punches against its writes.
    fence: Arc<ZoneFence>,
    /// Faults that don't survive a restart.
    hang_until: Mutex<Option<Instant>>,
    /// How far requests finish past their modeled time. Runtime only.
    lateness: Lateness,
    selftest: Mutex<Option<Running>>,
    selftest_speedup: f64,
    attached: Mutex<Option<Attached>>,
}

/// The devices a running drive is exposed through.
#[derive(Debug, Clone)]
pub struct Attached {
    pub ublk_id: i32,
    pub mgmt_dev: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DriveOptions {
    /// Emulate media timing. Off completes everything as fast as the
    /// backing file allows, which is handy for filling a drive.
    pub timing: bool,
    /// Run self-tests this many times faster than the real drive would.
    pub selftest_speedup: f64,
}

impl Default for DriveOptions {
    fn default() -> Self {
        DriveOptions {
            timing: true,
            selftest_speedup: 1.0,
        }
    }
}

impl Drive {
    pub fn open(backing_path: &Path) -> Result<Drive> {
        Self::open_with(backing_path, &DriveOptions::default())
    }

    pub fn open_with(backing_path: &Path, opts: &DriveOptions) -> Result<Drive> {
        let sidecar = sidecar_path(backing_path);
        let mut state = DriveState::load(&sidecar)?;
        let backing = Backing::open(backing_path, state.size_bytes())?;
        state.counters.power_cycles += 1;
        if !state.counters.clean {
            state.counters.unsafe_shutdowns += 1;
        }
        state.counters.clean = false;
        state.save(&sidecar)?;
        let mut model: Box<dyn MediaModel> = if opts.timing {
            model::for_profile(&state.profile, state.size_bytes())
        } else {
            Box::new(model::Instantaneous)
        };
        model.set_utilization(utilization(&backing));
        // The zone table is the live copy from here on; save() snapshots
        // it afresh, so the state needn't carry (and clone) a stale one.
        let saved_zones = state.zones.take();
        let zones = state.profile.zoned.as_ref().map(|zp| {
            let mut t = ZoneTable::new(zp, state.size_bytes());
            if let Some(snap) = &saved_zones {
                t.restore(snap);
            }
            Mutex::new(t)
        });
        Ok(Drive {
            backing,
            path: backing_path.to_path_buf(),
            sidecar,
            state: Mutex::new(state),
            last_tick: Mutex::new(Instant::now()),
            save_lock: Mutex::new(()),
            model: Mutex::new(model),
            zones,
            fence: Arc::default(),
            hang_until: Mutex::new(None),
            lateness: Lateness::default(),
            selftest: Mutex::new(None),
            selftest_speedup: opts.selftest_speedup.max(1e-3),
            attached: Mutex::new(None),
        })
    }

    /// The backing file this drive was opened from.
    pub fn backing_path(&self) -> &Path {
        &self.path
    }

    pub fn set_attached(&self, a: Attached) {
        *self.attached.lock().unwrap() = Some(a);
    }

    pub fn attached(&self) -> Option<Attached> {
        self.attached.lock().unwrap().clone()
    }

    pub fn state(&self) -> std::sync::MutexGuard<'_, DriveState> {
        self.state.lock().unwrap()
    }

    pub fn backing(&self) -> &Backing {
        &self.backing
    }

    pub fn geom(&self) -> Geom {
        let st = self.state();
        Geom {
            logical: st.profile.geometry.logical_block_size,
            physical: st.profile.geometry.physical_block_size,
            sectors: st.sectors,
        }
    }

    /// Power-on time including the stretch since the last save.
    pub fn power_on_secs(&self) -> u64 {
        let since = self.last_tick.lock().unwrap().elapsed().as_secs();
        self.state().counters.power_on_secs + since
    }

    pub fn temperature_c(&self) -> Option<f64> {
        self.model.lock().unwrap().temperature_c(Instant::now())
    }

    pub fn zones(&self) -> Option<std::sync::MutexGuard<'_, ZoneTable>> {
        self.zones.as_ref().map(|z| z.lock().unwrap())
    }

    /// Fill `out` with `struct blk_zone` records, see [`ZoneTable::report`].
    pub fn report_zones(&self, offset: u64, out: &mut [u8]) -> usize {
        self.zones().map_or(0, |z| z.report(offset, out))
    }

    /// Final save on the way down; marks the shutdown as clean.
    pub fn close(&self) -> Result<()> {
        self.state().counters.clean = true;
        self.save()
    }

    /// Fold elapsed power-on time into the counters and write the sidecar.
    /// Also a convenient moment to tell the model how full the drive is.
    ///
    /// Only the in-memory snapshot happens under the drive's locks; the
    /// write and fsync run with nothing held that the request path takes.
    pub fn save(&self) -> Result<()> {
        let _saving = self.save_lock.lock().unwrap();
        // fstat before taking the model lock, not under it
        let used = utilization(&self.backing);
        self.model.lock().unwrap().set_utilization(used);
        self.poll_selftest();
        let snap = self.zones().map(|z| z.snapshot());
        let mut copy = {
            let mut last = self.last_tick.lock().unwrap();
            let elapsed = last.elapsed();
            let geom = self.geom();
            let mut st = self.state();
            st.faults.age_over(&geom, elapsed.as_secs());
            st.counters.power_on_secs += elapsed.as_secs();
            // keep the sub-second remainder for next time
            *last = Instant::now() - std::time::Duration::from_nanos(elapsed.subsec_nanos() as u64);
            st.clone()
        };
        // Serialize with no lock held that requests take: a big zoned
        // drive has over 100k zones to write out.
        copy.zones = snap;
        DriveState::write_json(&self.sidecar, &copy.to_json()?)
    }

    /// Service one request with blocking backing-file I/O. `buf` is the
    /// data for writes and receives data for reads; it must be at least
    /// `req.len` bytes for those ops.
    pub fn submit(&self, req: &IoReq, buf: &mut [u8]) -> IoDone {
        let p = self.prepare(req, Instant::now());
        let host = self.perform(&p, buf);
        self.complete(p, host)
    }

    /// Accept a request that arrived at `now`: check faults and the
    /// request itself, move the zone's write pointer, and run the timing
    /// model. Call in arrival order; the backing work may then run and
    /// finish in any order.
    ///
    /// The model sees the request here, before its data lands, so a host
    /// failure afterwards still counts against head position, caches and
    /// bands, much as a real drive spends the time on a failed command.
    pub fn prepare(&self, req: &IoReq, now: Instant) -> Prepared {
        let hang = self.hang_until.lock().unwrap().filter(|&t| t > now);
        let verdict = self.check_faults(req);
        let fault_delay = verdict.delay();
        let finish = |t: Instant| hang.map_or(t, |h| t.max(h)) + fault_delay;
        let mut p = Prepared {
            op: BackingOp::None,
            failed: None,
            ok_at: finish(now),
            err_at: finish(now),
            kind: req.op,
            len: req.len,
            append_offset: None,
            turn: None,
        };
        if let Verdict::Fail(errno, _) = verdict {
            p.failed = Some(errno);
            return p;
        }
        match self.plan_io(req) {
            Ok((op, at, turn)) => {
                p.turn = turn;
                // The model only needs to know where the head goes; an
                // append is just a write once we know its offset.
                let mut timed = *req;
                timed.offset = at;
                if req.op == IoOp::ZoneAppend {
                    timed.op = IoOp::Write;
                    p.append_offset = Some(at);
                }
                let done = self.model.lock().unwrap().submit(&timed, now);
                p.op = op;
                p.ok_at = finish(done);
            }
            Err(e) => p.failed = Some(e),
        }
        p
    }

    /// Run a prepared request's backing work with blocking calls on the
    /// backing file, once it's the request's turn. Returns a positive errno
    /// on failure.
    pub fn perform(&self, p: &Prepared, buf: &mut [u8]) -> Result<(), i32> {
        if let Some(turn) = &p.turn {
            turn.wait_blocking();
        }
        match &p.op {
            BackingOp::None => Ok(()),
            BackingOp::Read { offset, len } => self.backing.read_at(&mut buf[..*len], *offset),
            BackingOp::Write { offset, len, dsync } if *dsync => {
                self.backing.write_at_dsync(&buf[..*len], *offset)
            }
            BackingOp::Write { offset, len, .. } => self.backing.write_at(&buf[..*len], *offset),
            BackingOp::Sync => self.backing.sync(),
            BackingOp::Punch(ranges) => ranges
                .iter()
                .try_for_each(|&(off, len)| self.backing.punch_hole(off, len)),
        }
        .map_err(errno)
    }

    /// Finish a prepared request once its backing work is done: `host` is
    /// that work's outcome, a positive errno on failure. Counts it and says
    /// what to tell the kernel, and when.
    pub fn complete(&self, mut p: Prepared, host: Result<(), i32>) -> IoDone {
        // The backing work is over, so whatever queued behind it in its
        // zone can go.
        drop(p.turn.take());
        if let Some(e) = p.failed.or(host.err()) {
            return IoDone {
                result: -e,
                complete_at: p.err_at,
                append_offset: None,
            };
        }
        let sectors = p.len as u64 / 512;
        match p.kind {
            IoOp::Read => {
                let mut st = self.state();
                st.counters.sectors_read += sectors;
                st.counters.read_commands += 1;
            }
            IoOp::Write | IoOp::ZoneAppend => {
                let mut st = self.state();
                st.counters.sectors_written += sectors;
                st.counters.write_commands += 1;
            }
            _ => {}
        }
        IoDone {
            // Bytes moved, for the ops that move data; those fit in the
            // I/O buffer. A discard's length can pass i32::MAX, and a
            // negative result reads as an error.
            result: if p.kind.moves_data() { p.len as i32 } else { 0 },
            complete_at: p.ok_at,
            append_offset: p.append_offset,
        }
    }

    /// Note that a request [`complete`](Self::complete) said would finish
    /// at `due` reached the host at `at`.
    pub fn record_completion(&self, due: Instant, at: Instant) {
        self.lateness.record(due, at);
    }

    /// How far requests have finished past their modeled time since the
    /// daemon started.
    pub fn lateness(&self) -> LatenessStats {
        self.lateness.stats()
    }

    /// How long a self-test takes on the real drive, in minutes.
    pub fn selftest_minutes(&self, kind: TestKind) -> u16 {
        let st = self.state();
        let p = &st.profile;
        match kind {
            TestKind::Short => {
                if p.class.is_rotational() {
                    2
                } else {
                    1
                }
            }
            TestKind::Extended => {
                let mbps = match (&p.hdd, &p.nvme) {
                    (Some(h), _) => (h.outer_mbps + h.inner_mbps) / 2.0,
                    (_, Some(n)) => n.seq_read_mbps / 4.0,
                    _ => 100.0,
                };
                let mins = st.size_bytes() as f64 / (mbps * 1e6) / 60.0;
                (mins.ceil() as u64).clamp(1, u16::MAX as u64) as u16
            }
        }
    }

    pub fn start_selftest(&self, kind: TestKind) -> bool {
        let mut cur = self.selftest.lock().unwrap();
        if cur.is_some() {
            return false;
        }
        let real = Duration::from_secs(self.selftest_minutes(kind) as u64 * 60);
        let scaled = real.div_f64(self.selftest_speedup);
        log::info!("starting {kind:?} self-test, {:.0?}", scaled);
        *cur = Some(Running::new(kind, scaled, Instant::now()));
        true
    }

    pub fn abort_selftest(&self) {
        let poh = (self.power_on_secs() / 3600) as u32;
        if let Some(r) = self.selftest.lock().unwrap().take() {
            let rec = r.aborted(Instant::now(), poh);
            selftest::push_record(&mut self.state().selftests, rec);
        }
    }

    /// Move a running self-test along, logging it if it has finished.
    /// Returns the current test and its progress, if one is running.
    pub fn poll_selftest(&self) -> Option<(TestKind, u8)> {
        let now = Instant::now();
        let geom = self.geom();
        let poh = (self.power_on_secs() / 3600) as u32;
        let mut cur = self.selftest.lock().unwrap();
        let r = cur.as_ref()?;
        let done = {
            let st = self.state();
            r.poll(now, &st.faults, &geom, poh)
        };
        match done {
            Some(rec) => {
                log::info!(
                    "{:?} self-test finished with status {:#x}",
                    rec.kind,
                    rec.status
                );
                selftest::push_record(&mut self.state().selftests, rec);
                *cur = None;
                None
            }
            None => Some((r.kind, r.remaining_tenths(now))),
        }
    }

    /// The SMART self-test execution status byte.
    pub fn selftest_status(&self) -> u8 {
        if let Some((_, remaining)) = self.poll_selftest() {
            return (selftest::STATUS_IN_PROGRESS << 4) | remaining;
        }
        match self.state().selftests.back() {
            Some(r) => (r.status << 4) | r.remaining_tenths,
            None => 0,
        }
    }

    /// Snapshot of what SMART reports.
    pub fn ata_health(&self) -> ata::Health {
        let selftest_status = self.selftest_status();
        let short = self.selftest_minutes(TestKind::Short);
        let extended = self.selftest_minutes(TestKind::Extended);
        let poh = self.power_on_secs();
        let temp = self.temperature_c().unwrap_or(38.0);
        let st = self.state();
        let f = &st.faults;
        ata::Health {
            power_on_secs: poh,
            power_cycles: st.counters.power_cycles,
            temperature_c: temp.round().clamp(0.0, 255.0) as u8,
            reallocated: f.counters.reallocated,
            reallocation_events: f.counters.reallocation_events,
            pending: f.pending(),
            reported_uncorrect: f.counters.reported_uncorrect,
            corrected: f.counters.corrected,
            sectors_read: st.counters.sectors_read,
            sectors_written: st.counters.sectors_written,
            spare_sectors: st.profile.health.spare_sectors,
            smart_enabled: st.smart_enabled,
            write_cache: st.profile.hdd.as_ref().is_none_or(|h| h.write_cache),
            errors: f.error_log.iter().cloned().collect(),
            total_errors: f.counters.logged,
            selftests: st.selftests.iter().cloned().collect(),
            selftest_status,
            short_test_minutes: short,
            extended_test_minutes: extended,
        }
    }

    /// Snapshot of what the NVMe health and self-test logs report.
    pub fn nvme_health(&self) -> nvme_admin::Health {
        let running = self.poll_selftest();
        let poh = self.power_on_secs();
        let temp = self.temperature_c().unwrap_or(38.0);
        let st = self.state();
        let f = &st.faults;
        let h = &st.profile.health;
        let spare = match f.wear {
            Some((_, Some(s))) => s,
            _ => (100 - (100 * f.counters.reallocated / h.spare_sectors.max(1)).min(100)) as u8,
        };
        let used = match f.wear {
            Some((u, _)) => u,
            None if h.endurance_tbw > 0.0 => {
                let tb = st.counters.sectors_written as f64 * 512.0 / 1e12;
                (tb / h.endurance_tbw * 100.0).floor().min(255.0) as u8
            }
            None => 0,
        };
        let thermal = st.profile.nvme.as_ref().and_then(|n| n.thermal.as_ref());
        nvme_admin::Health {
            temperature_k: (temp.round() as i64 + 273).clamp(0, u16::MAX as i64) as u16,
            temp_warning: thermal.is_some_and(|t| temp >= t.warning_c),
            available_spare: spare,
            percentage_used: used,
            reliability_degraded: f.dead || f.counters.reallocated >= h.spare_sectors,
            read_only: f.read_only,
            sectors_read: st.counters.sectors_read,
            sectors_written: st.counters.sectors_written,
            read_commands: st.counters.read_commands,
            write_commands: st.counters.write_commands,
            power_cycles: st.counters.power_cycles,
            power_on_hours: poh / 3600,
            unsafe_shutdowns: st.counters.unsafe_shutdowns,
            media_errors: f.counters.reported_uncorrect,
            error_count: f.counters.logged,
            errors: f.error_log.iter().cloned().collect(),
            selftests: st.selftests.iter().cloned().collect(),
            running,
            volatile_cache: !st.profile.nvme.as_ref().is_some_and(|n| n.plp),
        }
    }

    /// Carry out what a management command asked for.
    pub fn apply(&self, action: Action) {
        match action {
            Action::None => {}
            Action::StartSelfTest(kind) => {
                self.start_selftest(kind);
            }
            Action::AbortSelfTest => self.abort_selftest(),
            Action::SetSmart(on) => self.state().smart_enabled = on,
        }
    }

    fn check_faults(&self, req: &IoReq) -> Verdict {
        let geom = self.geom();
        let poh = self.power_on_secs();
        let mut st = self.state();
        let health = st.profile.health.clone();
        let (off, len) = (req.offset, req.len as u64);
        match req.op {
            IoOp::Read => st.faults.check_read(&geom, &health, off, len, poh),
            // For appends this checks the zone start rather than where the
            // data lands; close enough for fault purposes. Discard and
            // write-zeroes overwrite the range like a write does, so a
            // read-only drive refuses them and they reallocate pending
            // sectors, just as the kernel's fallback writes would.
            IoOp::Write | IoOp::ZoneAppend | IoOp::Discard | IoOp::WriteZeroes => {
                st.faults.check_write(&geom, &health, off, len, poh)
            }
            IoOp::ZoneReset | IoOp::ZoneResetAll | IoOp::ZoneFinish => {
                st.faults.check_zone_change()
            }
            IoOp::Flush | IoOp::ZoneOpen | IoOp::ZoneClose => st.faults.check_other(),
        }
    }

    /// Apply a fault. Persistent ones are saved straight away.
    pub fn inject(&self, fault: &Fault) -> Result<String> {
        let g = self.geom();
        let check_lba = |lba: u64, count: u64| -> Result<()> {
            if lba >= g.sectors || count == 0 {
                bail!("lba {lba} is outside the drive ({} sectors)", g.sectors);
            }
            Ok(())
        };
        let msg = match fault {
            Fault::Defect { defect, lba, count } => {
                check_lba(*lba, *count)?;
                self.state().faults.add_defects(&g, *defect, *lba, *count);
                format!("{count} {defect:?} sector(s) at lba {lba}").to_lowercase()
            }
            Fault::Bitrot {
                lba,
                count,
                bits,
                detected,
            } => {
                check_lba(*lba, *count)?;
                if *detected {
                    self.state()
                        .faults
                        .add_defects(&g, Defect::Pending, *lba, *count);
                    format!("{count} sector(s) at lba {lba} now fail ECC")
                } else {
                    self.flip_bits(&g, *lba, *count, *bits)?;
                    format!("flipped {bits} bit(s) in each of {count} sector(s) at lba {lba}")
                }
            }
            Fault::Latency { ms, probability } => {
                self.state().faults.latency = Some((*ms, *probability));
                format!("adding {ms}ms to {:.1}% of requests", probability * 100.0)
            }
            Fault::Hang { secs } => {
                *self.hang_until.lock().unwrap() =
                    Some(Instant::now() + Duration::from_secs(*secs));
                format!("not completing I/O for {secs}s")
            }
            Fault::Die => {
                self.state().faults.dead = true;
                "drive is dead".into()
            }
            Fault::ReadOnly => {
                self.state().faults.read_only = true;
                "drive is read-only".into()
            }
            Fault::Wear {
                percent_used,
                available_spare,
            } => {
                self.state().faults.wear = Some((*percent_used, *available_spare));
                format!("wear set to {percent_used}% used")
            }
            Fault::Aging {
                per_tb_read,
                per_hour,
            } => {
                self.state().faults.aging = Some((*per_tb_read, *per_hour));
                format!("aging: {per_tb_read} new defects/TB read, {per_hour}/hour")
            }
        };
        self.save()?;
        Ok(msg)
    }

    pub fn clear_faults(&self, kind: Option<&str>) -> Result<()> {
        if kind.is_none() || kind == Some("hang") || kind == Some("all") {
            *self.hang_until.lock().unwrap() = None;
        }
        if kind != Some("hang") {
            self.state()
                .faults
                .clear(kind)
                .map_err(anyhow::Error::msg)?;
        }
        self.save()
    }

    /// Silent corruption: change the stored bytes behind the drive's back.
    fn flip_bits(&self, g: &Geom, lba: u64, count: u64, bits: u64) -> Result<()> {
        let pbs = g.physical as u64;
        let first = lba * g.logical as u64 / pbs;
        let mut rng = rand::rng();
        let mut sector = vec![0u8; pbs as usize];
        for p in first..first + count {
            let off = p * pbs;
            if off >= self.backing.size() {
                break;
            }
            self.backing.read_at(&mut sector, off)?;
            for _ in 0..bits {
                let bit = rng.random_range(0..pbs * 8);
                sector[(bit / 8) as usize] ^= 1 << (bit % 8);
            }
            self.backing.write_at(&sector, off)?;
        }
        Ok(())
    }

    /// Check a request against the drive's geometry and zones, and work
    /// out its backing-file work. Moves write pointers and changes zone
    /// states as it goes. Returns the work and the offset the request
    /// really touches (which differs from the request for zone appends),
    /// or a positive errno.
    fn plan_io(&self, req: &IoReq) -> Result<(BackingOp, u64, Option<Turn>), i32> {
        let len = req.len as usize;
        let lbs = self.state().profile.geometry.logical_block_size as u64;
        // A flush has no range; the kernel sends it with sector -1, which
        // only looks aligned on 512-byte drives.
        if req.op != IoOp::Flush
            && (!req.offset.is_multiple_of(lbs) || !(req.len as u64).is_multiple_of(lbs))
        {
            return Err(libc::EINVAL);
        }
        let in_range = || match req.offset.checked_add(req.len as u64) {
            Some(end) if end <= self.backing.size() => Ok(()),
            _ => Err(libc::EIO),
        };
        let op = match req.op {
            IoOp::Read => {
                in_range()?;
                BackingOp::Read {
                    offset: req.offset,
                    len,
                }
            }
            IoOp::Write | IoOp::ZoneAppend => {
                in_range()?;
                // The pointer moves now and the data lands later, so
                // appends queued behind this one get their own offsets.
                // The write joins its zone's queue under the zone lock,
                // which keeps it in step with any reset: see below.
                let mut zones = self.zones();
                let (at, turn) = match zones.as_mut() {
                    Some(z) => {
                        let at = z
                            .write(req.offset, req.len as u64, req.op == IoOp::ZoneAppend)
                            .map_err(|e| -e)?;
                        let zone = at / z.zone_bytes();
                        (at, Some(self.fence.join(vec![zone], false)))
                    }
                    None if req.op == IoOp::ZoneAppend => return Err(libc::EOPNOTSUPP),
                    None => (req.offset, None),
                };
                let op = BackingOp::Write {
                    offset: at,
                    len,
                    dsync: req.fua,
                };
                return Ok((op, at, turn));
            }
            IoOp::Flush => BackingOp::Sync,
            IoOp::Discard | IoOp::WriteZeroes => {
                in_range()?;
                BackingOp::Punch(vec![(req.offset, req.len as u64)])
            }
            IoOp::ZoneOpen
            | IoOp::ZoneClose
            | IoOp::ZoneFinish
            | IoOp::ZoneReset
            | IoOp::ZoneResetAll => {
                // A reset empties the zone now; its data goes when the hole
                // punch lands, later. Left to run in any order, the punch
                // would go wrong against writes to the same zone both ways
                // round:
                // - a write accepted before the reset could land after the
                //   punch, and read back from beyond the write pointer;
                // - a write accepted after it could land before the punch,
                //   which would then zero data the drive has acknowledged.
                // The kernel doesn't rule either out. blk-zoned leaves it
                // to the host not to reset a zone with writes in flight,
                // and while it has, since 6.19, failed regular writes to
                // the zone start until the reset completes, native zone
                // appends skip that check.
                // So the punch takes the zones it empties exclusively, in
                // the queue the writes join: it waits for the writes
                // accepted before it, and holds back those accepted after.
                let mut zones = self.zones().ok_or(libc::EOPNOTSUPP)?;
                let drop_ranges = match req.op {
                    IoOp::ZoneOpen => zones.open(req.offset).map(|_| vec![]),
                    IoOp::ZoneClose => zones.close(req.offset).map(|_| vec![]),
                    IoOp::ZoneFinish => zones.finish(req.offset).map(|_| vec![]),
                    IoOp::ZoneReset => zones.reset(req.offset).map(|r| r.into_iter().collect()),
                    _ => Ok(zones.reset_all()),
                }
                .map_err(|e| -e)?;
                if drop_ranges.is_empty() {
                    BackingOp::None
                } else {
                    let zb = zones.zone_bytes();
                    let emptied = drop_ranges.iter().map(|&(off, _)| off / zb).collect();
                    let turn = self.fence.join(emptied, true);
                    return Ok((BackingOp::Punch(drop_ranges), req.offset, Some(turn)));
                }
            }
        };
        Ok((op, req.offset, None))
    }
}

fn errno(e: std::io::Error) -> i32 {
    e.raw_os_error().unwrap_or(libc::EIO)
}

fn utilization(b: &Backing) -> f64 {
    match b.allocated_bytes() {
        Ok(n) => n as f64 / b.size() as f64,
        Err(_) => 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::Profile;

    fn make_drive(dir: &Path, profile: &str) -> Drive {
        let path = dir.join("d.img");
        let st = DriveState::new("d", Profile::find(profile).unwrap());
        Backing::create(&path, st.size_bytes()).unwrap();
        st.save(&sidecar_path(&path)).unwrap();
        Drive::open(&path).unwrap()
    }

    #[test]
    fn read_write_and_counters() {
        let dir = tempfile::tempdir().unwrap();
        let d = make_drive(dir.path(), "generic-hdd");
        let mut buf = vec![7u8; 8192];
        let w = IoReq {
            op: IoOp::Write,
            offset: 4096,
            len: 8192,
            fua: false,
        };
        assert_eq!(d.submit(&w, &mut buf).result, 8192);
        let mut back = vec![0u8; 8192];
        let r = IoReq {
            op: IoOp::Read,
            ..w
        };
        assert_eq!(d.submit(&r, &mut back).result, 8192);
        assert_eq!(back, buf);
        let st = d.state();
        assert_eq!(st.counters.sectors_written, 16);
        assert_eq!(st.counters.sectors_read, 16);
        assert_eq!(st.counters.power_cycles, 1);
    }

    #[test]
    fn large_discards_and_write_zeroes_succeed() {
        // set_params advertises up to 4 GiB per discard or write-zeroes;
        // the byte count must not leak into the result as an i32.
        let dir = tempfile::tempdir().unwrap();
        let d = make_drive(dir.path(), "generic-nvme");
        for op in [IoOp::Discard, IoOp::WriteZeroes] {
            let big = IoReq {
                op,
                offset: 0,
                len: u32::MAX >> 9 << 9,
                fua: false,
            };
            assert_eq!(d.submit(&big, &mut []).result, 0, "{op:?}");
        }
    }

    #[test]
    fn rejects_misaligned_and_out_of_range() {
        let dir = tempfile::tempdir().unwrap();
        let d = make_drive(dir.path(), "generic-smr-hm"); // 4Kn
        let mut buf = vec![0u8; 4096];
        let bad = IoReq {
            op: IoOp::Read,
            offset: 512,
            len: 4096,
            fua: false,
        };
        assert_eq!(d.submit(&bad, &mut buf).result, -libc::EINVAL);
        let past = IoReq {
            offset: d.backing().size(),
            ..bad
        };
        assert!(d.submit(&past, &mut buf).result < 0);
    }

    #[test]
    fn flush_ignores_offset_on_4kn() {
        let dir = tempfile::tempdir().unwrap();
        let d = make_drive(dir.path(), "generic-smr-hm"); // 4Kn
        // What ublk hands us for a flush: sector (u64)-1, shifted to bytes.
        let flush = IoReq {
            op: IoOp::Flush,
            offset: u64::MAX << 9,
            len: 0,
            fua: false,
        };
        assert_eq!(d.submit(&flush, &mut []).result, 0);
    }

    #[test]
    fn save_accumulates_power_on_time() {
        let dir = tempfile::tempdir().unwrap();
        let d = make_drive(dir.path(), "generic-nvme");
        *d.last_tick.lock().unwrap() -= std::time::Duration::from_secs(3600);
        d.save().unwrap();
        let back = DriveState::load(&sidecar_path(&dir.path().join("d.img"))).unwrap();
        assert_eq!(back.counters.power_on_secs, 3600);
    }

    /// Writing and fsyncing the sidecar must not hold a lock the request
    /// path takes, or every queue of the drive stalls for the whole save.
    #[cfg(unix)]
    #[test]
    fn save_does_not_block_requests() {
        use std::io::Read;
        use std::os::unix::ffi::OsStrExt;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let d = make_drive(dir.path(), "generic-hdd");
        // Park the save in the middle of writing: opening a FIFO for
        // writing blocks until someone opens it for reading.
        let tmp = sidecar_path(&dir.path().join("d.img")).with_extension("json.tmp");
        let c = std::ffi::CString::new(tmp.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);

        let served = std::thread::scope(|s| {
            let saver = s.spawn(|| d.save());
            std::thread::sleep(Duration::from_millis(200));
            let (tx, rx) = std::sync::mpsc::channel();
            let drive = &d;
            let reader = s.spawn(move || {
                let r = IoReq {
                    op: IoOp::Read,
                    offset: 0,
                    len: 4096,
                    fua: false,
                };
                tx.send(drive.submit(&r, &mut [0u8; 4096]).result).unwrap();
            });
            let served = rx.recv_timeout(Duration::from_secs(2)).is_ok();
            // Let the save finish: drain the FIFO, then be the writer its
            // reopen-to-fsync waits for. fsync on a FIFO fails, which is fine.
            let mut sink = Vec::new();
            std::fs::File::open(&tmp)
                .unwrap()
                .read_to_end(&mut sink)
                .unwrap();
            drop(std::fs::OpenOptions::new().write(true).open(&tmp).unwrap());
            let _ = saver.join().unwrap();
            reader.join().unwrap();
            served
        });
        assert!(served, "a read waited for the sidecar save");
    }
}

#[cfg(test)]
mod zoned_tests {
    use super::*;
    use crate::profile::Profile;

    fn smr(dir: &Path) -> Drive {
        let path = dir.join("smr.img");
        let mut p = Profile::find("generic-smr-hm").unwrap();
        p.set_capacity("8GB".parse().unwrap()).unwrap();
        p.apply_override("zoned.conventional_zones=2").unwrap();
        let st = DriveState::new("smr", p);
        Backing::create(&path, st.size_bytes()).unwrap();
        st.save(&sidecar_path(&path)).unwrap();
        Drive::open_with(
            &path,
            &DriveOptions {
                timing: false,
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn req(op: IoOp, offset: u64, len: u32) -> IoReq {
        IoReq {
            op,
            offset,
            len,
            fua: false,
        }
    }

    #[test]
    fn zone_rules_apply_to_io() {
        let dir = tempfile::tempdir().unwrap();
        let d = smr(dir.path());
        let zb = d.zones().unwrap().zone_bytes();
        let mut buf = vec![1u8; 8192];
        assert_eq!(
            d.submit(&req(IoOp::Write, 2 * zb, 8192), &mut buf).result,
            8192
        );
        assert_eq!(
            d.submit(&req(IoOp::Write, 2 * zb, 8192), &mut buf).result,
            -libc::EIO
        );
        let a = d.submit(&req(IoOp::ZoneAppend, 2 * zb, 4096), &mut buf);
        assert_eq!(a.result, 4096);
        assert_eq!(a.append_offset, Some(2 * zb + 8192));

        // reset drops the data
        assert_eq!(
            d.submit(&req(IoOp::ZoneReset, 2 * zb, 0), &mut []).result,
            0
        );
        let mut back = vec![9u8; 8192];
        d.submit(&req(IoOp::Read, 2 * zb, 8192), &mut back);
        assert!(back.iter().all(|&b| b == 0));
        assert_eq!(
            d.submit(&req(IoOp::ZoneReset, 0, 0), &mut []).result,
            -libc::EIO
        );
    }

    #[test]
    fn write_pointers_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let zb;
        {
            let d = smr(dir.path());
            zb = d.zones().unwrap().zone_bytes();
            let mut buf = vec![1u8; 4096];
            d.submit(&req(IoOp::Write, 3 * zb, 4096), &mut buf);
            d.save().unwrap();
        }
        let d = Drive::open_with(
            &dir.path().join("smr.img"),
            &DriveOptions {
                timing: false,
                ..Default::default()
            },
        )
        .unwrap();
        let mut buf = vec![1u8; 4096];
        assert_eq!(
            d.submit(&req(IoOp::Write, 3 * zb, 4096), &mut buf).result,
            -libc::EIO
        );
        assert_eq!(
            d.submit(&req(IoOp::Write, 3 * zb + 4096, 4096), &mut buf)
                .result,
            4096
        );
    }

    #[test]
    fn capacity_is_whole_zones() {
        let dir = tempfile::tempdir().unwrap();
        let d = smr(dir.path());
        let zb = d.zones().unwrap().zone_bytes();
        assert_eq!(d.backing().size() % zb, 0);
    }

    #[test]
    fn zone_ops_rejected_on_conventional_drives() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hdd.img");
        let st = DriveState::new("hdd", Profile::find("generic-hdd").unwrap());
        Backing::create(&path, st.size_bytes()).unwrap();
        st.save(&sidecar_path(&path)).unwrap();
        let d = Drive::open(&path).unwrap();
        assert_eq!(
            d.submit(&req(IoOp::ZoneReset, 0, 0), &mut []).result,
            -libc::EOPNOTSUPP
        );
    }

    #[test]
    fn read_only_drive_refuses_zone_reset_and_finish() {
        let dir = tempfile::tempdir().unwrap();
        let d = smr(dir.path());
        let zb = d.zones().unwrap().zone_bytes();
        let mut data = vec![0xa5u8; 8192];
        assert_eq!(
            d.submit(&req(IoOp::Write, 2 * zb, 8192), &mut data).result,
            8192
        );
        d.inject(&Fault::ReadOnly).unwrap();
        for op in [IoOp::ZoneReset, IoOp::ZoneFinish, IoOp::ZoneResetAll] {
            assert_eq!(
                d.submit(&req(op, 2 * zb, 0), &mut []).result,
                -libc::EIO,
                "{op:?}"
            );
        }
        let mut back = vec![0u8; 8192];
        d.submit(&req(IoOp::Read, 2 * zb, 8192), &mut back);
        assert_eq!(back, data);
    }
}

#[cfg(test)]
mod fault_tests {
    use super::*;
    use crate::fault::Defect;
    use crate::profile::Profile;

    fn drive(dir: &Path) -> Drive {
        let path = dir.join("d.img");
        let st = DriveState::new("d", Profile::find("generic-hdd").unwrap());
        Backing::create(&path, st.size_bytes()).unwrap();
        st.save(&sidecar_path(&path)).unwrap();
        Drive::open_with(
            &path,
            &DriveOptions {
                timing: false,
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn req(op: IoOp, lba: u64, len: u32) -> IoReq {
        IoReq {
            op,
            offset: lba * 512,
            len,
            fua: false,
        }
    }

    #[test]
    fn pending_sector_round_trip_through_the_drive() {
        let dir = tempfile::tempdir().unwrap();
        let d = drive(dir.path());
        d.inject(&Fault::Defect {
            defect: Defect::Pending,
            lba: 2048,
            count: 1,
        })
        .unwrap();
        let mut buf = vec![0u8; 4096];
        let t = Instant::now();
        let r = d.submit(&req(IoOp::Read, 2048, 4096), &mut buf);
        assert_eq!(r.result, -libc::EIO);
        assert!(r.complete_at - t >= Duration::from_secs(7));
        assert_eq!(
            d.submit(&req(IoOp::Write, 2048, 4096), &mut buf).result,
            4096
        );
        assert_eq!(
            d.submit(&req(IoOp::Read, 2048, 4096), &mut buf).result,
            4096
        );
        let st = d.state();
        assert_eq!(st.faults.counters.reallocated, 1);
        assert_eq!(st.faults.counters.reported_uncorrect, 1);
    }

    #[test]
    fn faults_persist() {
        let dir = tempfile::tempdir().unwrap();
        {
            let d = drive(dir.path());
            d.inject(&Fault::Defect {
                defect: Defect::Bad,
                lba: 64,
                count: 2,
            })
            .unwrap();
        }
        let d = Drive::open(&dir.path().join("d.img")).unwrap();
        assert_eq!(d.state().faults.pending(), 2);
    }

    #[test]
    fn silent_bitrot_changes_data_without_errors() {
        let dir = tempfile::tempdir().unwrap();
        let d = drive(dir.path());
        let mut buf = vec![0x5au8; 4096];
        d.submit(&req(IoOp::Write, 800, 4096), &mut buf);
        d.inject(&Fault::Bitrot {
            lba: 800,
            count: 1,
            bits: 3,
            detected: false,
        })
        .unwrap();
        let mut back = vec![0u8; 4096];
        assert_eq!(
            d.submit(&req(IoOp::Read, 800, 4096), &mut back).result,
            4096
        );
        let flipped: u32 = back
            .iter()
            .zip(&buf)
            .map(|(a, b)| (a ^ b).count_ones())
            .sum();
        assert!((1..=3).contains(&flipped), "{flipped} bits differ");
    }

    #[test]
    fn hang_delays_completion_and_clears() {
        let dir = tempfile::tempdir().unwrap();
        let d = drive(dir.path());
        d.inject(&Fault::Hang { secs: 30 }).unwrap();
        let mut buf = vec![0u8; 512];
        let t = Instant::now();
        let r = d.submit(&req(IoOp::Read, 0, 512), &mut buf);
        assert!(r.complete_at - t >= Duration::from_secs(29));
        d.clear_faults(Some("hang")).unwrap();
        let r = d.submit(&req(IoOp::Read, 0, 512), &mut buf);
        assert!(r.complete_at - Instant::now() < Duration::from_secs(1));
    }

    #[test]
    fn rejects_lba_past_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let d = drive(dir.path());
        let lba = d.geom().sectors;
        assert!(
            d.inject(&Fault::Defect {
                defect: Defect::Pending,
                lba,
                count: 1
            })
            .is_err()
        );
    }

    #[test]
    fn read_only_drive_refuses_discard_and_write_zeroes() {
        let dir = tempfile::tempdir().unwrap();
        let d = drive(dir.path());
        let mut data = vec![0xa5u8; 4096];
        assert_eq!(
            d.submit(&req(IoOp::Write, 2048, 4096), &mut data).result,
            4096
        );
        d.inject(&Fault::ReadOnly).unwrap();
        for op in [IoOp::Discard, IoOp::WriteZeroes] {
            assert_eq!(
                d.submit(&req(op, 2048, 4096), &mut []).result,
                -libc::EIO,
                "{op:?}"
            );
        }
        let mut back = vec![0u8; 4096];
        d.submit(&req(IoOp::Read, 2048, 4096), &mut back);
        assert_eq!(back, data);
    }

    #[test]
    fn discard_and_write_zeroes_clear_pending_sectors() {
        let dir = tempfile::tempdir().unwrap();
        let d = drive(dir.path());
        for (op, lba) in [(IoOp::Discard, 2048), (IoOp::WriteZeroes, 4096)] {
            d.inject(&Fault::Defect {
                defect: Defect::Pending,
                lba,
                count: 1,
            })
            .unwrap();
            assert_eq!(d.submit(&req(op, lba, 8192), &mut []).result, 0, "{op:?}");
            let mut buf = vec![0u8; 4096];
            assert_eq!(
                d.submit(&req(IoOp::Read, lba, 4096), &mut buf).result,
                4096,
                "{op:?}"
            );
        }
        let st = d.state();
        assert_eq!(st.faults.pending(), 0);
        assert_eq!(st.faults.counters.reallocated, 2);
    }
}

#[cfg(test)]
mod selftest_tests {
    use super::*;
    use crate::fault::Defect;
    use crate::profile::Profile;

    #[test]
    fn extended_selftest_finds_pending_sector() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("d.img");
        let st = DriveState::new("d", Profile::find("generic-hdd").unwrap());
        Backing::create(&path, st.size_bytes()).unwrap();
        st.save(&sidecar_path(&path)).unwrap();
        let d = Drive::open_with(
            &path,
            &DriveOptions {
                timing: false,
                selftest_speedup: 1e9,
            },
        )
        .unwrap();
        d.inject(&Fault::Defect {
            defect: Defect::Pending,
            lba: 5000,
            count: 1,
        })
        .unwrap();
        d.apply(Action::StartSelfTest(TestKind::Extended));
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(d.selftest_status() >> 4, selftest::STATUS_READ_FAILURE);
        let h = d.ata_health();
        assert_eq!(h.selftests[0].failing_lba, Some(5000));
        assert!(h.extended_test_minutes > 600);
    }
}

#[cfg(test)]
mod split_tests {
    //! Requests prepared in one order and completed in another, as they are
    //! once backing-file I/O overlaps.
    use super::*;
    use crate::profile::{DriveClass, Profile};

    fn drive(dir: &Path, profile: &str, timing: bool) -> Drive {
        let path = dir.join("d.img");
        let mut p = Profile::find(profile).unwrap();
        if p.class == DriveClass::SmrHm {
            p.set_capacity("8GB".parse().unwrap()).unwrap();
            p.apply_override("zoned.conventional_zones=2").unwrap();
        }
        let st = DriveState::new("d", p);
        Backing::create(&path, st.size_bytes()).unwrap();
        st.save(&sidecar_path(&path)).unwrap();
        Drive::open_with(
            &path,
            &DriveOptions {
                timing,
                ..Default::default()
            },
        )
        .unwrap()
    }

    fn req(op: IoOp, offset: u64, len: u32) -> IoReq {
        IoReq {
            op,
            offset,
            len,
            fua: false,
        }
    }

    /// Run a prepared request's backing work and finish it.
    fn finish(d: &Drive, p: Prepared, buf: &mut [u8]) -> IoDone {
        let host = d.perform(&p, buf);
        d.complete(p, host)
    }

    #[test]
    fn zone_writes_completed_in_reverse() {
        let dir = tempfile::tempdir().unwrap();
        let d = drive(dir.path(), "generic-smr-hm", false);
        let zone = 2 * d.zones().unwrap().zone_bytes(); // first sequential zone
        let now = Instant::now();
        let first = d.prepare(&req(IoOp::Write, zone, 4096), now);
        let second = d.prepare(&req(IoOp::Write, zone + 4096, 4096), now);
        assert_eq!(finish(&d, second, &mut [2u8; 4096]).result, 4096);
        assert_eq!(finish(&d, first, &mut [1u8; 4096]).result, 4096);

        let mut back = vec![0u8; 8192];
        assert_eq!(
            d.submit(&req(IoOp::Read, zone, 8192), &mut back).result,
            8192
        );
        assert!(back[..4096].iter().all(|&b| b == 1));
        assert!(back[4096..].iter().all(|&b| b == 2));
        // the write pointer sits after both
        assert_eq!(
            d.submit(&req(IoOp::Write, zone + 8192, 4096), &mut [3u8; 4096])
                .result,
            4096
        );
    }

    #[test]
    fn concurrent_appends_get_their_own_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let d = drive(dir.path(), "generic-smr-hm", false);
        let zone = 2 * d.zones().unwrap().zone_bytes();
        let now = Instant::now();
        let prepared: Vec<_> = (0..3)
            .map(|_| d.prepare(&req(IoOp::ZoneAppend, zone, 4096), now))
            .collect();
        let mut offsets: Vec<_> = prepared
            .into_iter()
            .enumerate()
            .rev()
            .map(|(i, p)| (i, finish(&d, p, &mut [i as u8; 4096]).append_offset))
            .collect();
        offsets.sort();
        assert_eq!(
            offsets,
            vec![
                (0, Some(zone)),
                (1, Some(zone + 4096)),
                (2, Some(zone + 8192))
            ]
        );
    }

    #[test]
    fn model_sees_arrival_order() {
        let dir = tempfile::tempdir().unwrap();
        let d = drive(dir.path(), "generic-hdd", true);
        let far = d.backing().size() / 2;
        let now = Instant::now();
        let first = d.prepare(&req(IoOp::Read, 0, 4096), now);
        let second = d.prepare(&req(IoOp::Read, far, 4096), now);
        // One actuator: whatever order the host finishes them in, the
        // request that arrived first is the one the head serves first.
        let second = finish(&d, second, &mut [0u8; 4096]);
        let first = finish(&d, first, &mut [0u8; 4096]);
        assert_eq!((first.result, second.result), (4096, 4096));
        assert!(first.complete_at < second.complete_at);
    }

    #[test]
    fn counters_add_up_out_of_order() {
        let dir = tempfile::tempdir().unwrap();
        let d = drive(dir.path(), "generic-hdd", false);
        let now = Instant::now();
        let w1 = d.prepare(&req(IoOp::Write, 0, 8192), now);
        let r = d.prepare(&req(IoOp::Read, 65536, 4096), now);
        let w2 = d.prepare(&req(IoOp::Write, 8192, 4096), now);
        finish(&d, r, &mut [0u8; 4096]);
        finish(&d, w2, &mut [0u8; 4096]);
        finish(&d, w1, &mut [0u8; 8192]);
        let st = d.state();
        assert_eq!(st.counters.sectors_written, 24);
        assert_eq!(st.counters.write_commands, 2);
        assert_eq!(st.counters.sectors_read, 8);
        assert_eq!(st.counters.read_commands, 1);
    }

    #[test]
    fn host_error_after_prepare() {
        let dir = tempfile::tempdir().unwrap();
        let d = drive(dir.path(), "generic-smr-hm", true);
        let zone = 2 * d.zones().unwrap().zone_bytes();
        let now = Instant::now();
        let p = d.prepare(&req(IoOp::Write, zone, 4096), now);
        let done = d.complete(p, Err(libc::ENOSPC));
        assert_eq!(done.result, -libc::ENOSPC);
        // fails straight away rather than after the modeled write time
        assert_eq!(done.complete_at, now);
        assert_eq!(d.state().counters.write_commands, 0);
        // the drive moved its write pointer, as a real one would have
        let mut buf = [0u8; 4096];
        assert_eq!(
            d.submit(&req(IoOp::Write, zone, 4096), &mut buf).result,
            -libc::EIO
        );
        assert_eq!(
            d.submit(&req(IoOp::Write, zone + 4096, 4096), &mut buf)
                .result,
            4096
        );
    }

    /// Long enough for a backing op that nothing holds back to finish.
    const SETTLE: Duration = Duration::from_millis(50);

    #[test]
    fn reset_punches_after_writes_accepted_before_it() {
        let dir = tempfile::tempdir().unwrap();
        let d = drive(dir.path(), "generic-smr-hm", false);
        let zone = 2 * d.zones().unwrap().zone_bytes();
        let now = Instant::now();
        let write = d.prepare(&req(IoOp::Write, zone, 8192), now);
        let reset = d.prepare(&req(IoOp::ZoneReset, zone, 0), now);
        // The host gets to the reset's punch first.
        std::thread::scope(|s| {
            let punched = s.spawn(|| finish(&d, reset, &mut []).result);
            std::thread::sleep(SETTLE);
            assert_eq!(finish(&d, write, &mut [0xa5u8; 8192]).result, 8192);
            assert_eq!(punched.join().unwrap(), 0);
        });
        let mut back = [0xffu8; 8192];
        d.submit(&req(IoOp::Read, zone, 8192), &mut back);
        assert!(back.iter().all(|&b| b == 0), "the write outlived the reset");
    }

    #[test]
    fn writes_accepted_after_a_reset_land_after_its_punch() {
        let dir = tempfile::tempdir().unwrap();
        let d = drive(dir.path(), "generic-smr-hm", false);
        let zone = 2 * d.zones().unwrap().zone_bytes();
        assert_eq!(
            d.submit(&req(IoOp::Write, zone, 8192), &mut [1u8; 8192])
                .result,
            8192
        );
        let now = Instant::now();
        let reset = d.prepare(&req(IoOp::ZoneReset, zone, 0), now);
        let append = d.prepare(&req(IoOp::ZoneAppend, zone, 4096), now);
        // The host gets to the append's data first.
        std::thread::scope(|s| {
            let appended = s.spawn(|| finish(&d, append, &mut [0xa5u8; 4096]));
            std::thread::sleep(SETTLE);
            assert_eq!(finish(&d, reset, &mut []).result, 0);
            let done = appended.join().unwrap();
            assert_eq!((done.result, done.append_offset), (4096, Some(zone)));
        });
        let mut back = [0u8; 4096];
        d.submit(&req(IoOp::Read, zone, 4096), &mut back);
        assert!(
            back.iter().all(|&b| b == 0xa5),
            "the reset wiped a write the drive acknowledged"
        );
    }

    #[test]
    fn reset_all_waits_for_every_zone_it_empties() {
        let dir = tempfile::tempdir().unwrap();
        let d = drive(dir.path(), "generic-smr-hm", false);
        let zb = d.zones().unwrap().zone_bytes();
        let now = Instant::now();
        let w2 = d.prepare(&req(IoOp::Write, 2 * zb, 4096), now);
        let w3 = d.prepare(&req(IoOp::Write, 3 * zb, 4096), now);
        let reset = d.prepare(&req(IoOp::ZoneResetAll, 0, 0), now);
        std::thread::scope(|s| {
            let punched = s.spawn(|| finish(&d, reset, &mut []).result);
            std::thread::sleep(SETTLE);
            assert_eq!(finish(&d, w3, &mut [0xa5u8; 4096]).result, 4096);
            assert_eq!(finish(&d, w2, &mut [0xa5u8; 4096]).result, 4096);
            assert_eq!(punched.join().unwrap(), 0);
        });
        for zone in [2 * zb, 3 * zb] {
            let mut back = [0xffu8; 4096];
            d.submit(&req(IoOp::Read, zone, 4096), &mut back);
            assert!(back.iter().all(|&b| b == 0), "zone at {zone} kept data");
        }
    }
}

#[cfg(test)]
mod lateness_tests {
    //! Lateness: how far requests finish past the time the drive modeled.
    use super::*;
    use crate::fault::Fault;
    use crate::profile::Profile;
    use std::time::Duration;

    fn drive(dir: &Path) -> Drive {
        let path = dir.join("d.img");
        let st = DriveState::new("d", Profile::find("generic-nvme").unwrap());
        Backing::create(&path, st.size_bytes()).unwrap();
        st.save(&sidecar_path(&path)).unwrap();
        Drive::open(&path).unwrap()
    }

    fn read() -> IoReq {
        IoReq {
            op: IoOp::Read,
            offset: 0,
            len: 4096,
            fua: false,
        }
    }

    /// A frontend that waits out the modeled delay, then finishes.
    fn serve(d: &Drive, stall: Duration) {
        let done = d.submit(&read(), &mut [0u8; 4096]);
        std::thread::sleep(stall);
        std::thread::sleep(done.complete_at.saturating_duration_since(Instant::now()));
        d.record_completion(done.complete_at, Instant::now());
    }

    #[test]
    fn injected_latency_is_not_lateness() {
        let dir = tempfile::tempdir().unwrap();
        let d = drive(dir.path());
        d.inject(&Fault::Latency {
            ms: 200,
            probability: 1.0,
        })
        .unwrap();
        let start = Instant::now();
        serve(&d, Duration::ZERO);
        assert!(start.elapsed() >= Duration::from_millis(200));
        let l = d.lateness();
        assert_eq!(l.requests, 1);
        assert!(l.max_us < 50_000, "max {}us", l.max_us);
    }

    #[test]
    fn host_stalls_are_lateness() {
        let dir = tempfile::tempdir().unwrap();
        let d = drive(dir.path());
        serve(&d, Duration::ZERO);
        // a host stall well past the ~100us the model allows for a read
        serve(&d, Duration::from_millis(40));
        let l = d.lateness();
        assert_eq!(l.requests, 2);
        assert!(l.max_us >= 39_000, "max {}us", l.max_us);
        assert_eq!(l.histogram_us.iter().map(|b| b.count).sum::<u64>(), 2);
    }

    #[test]
    fn histogram_buckets_are_log2_microseconds() {
        let dir = tempfile::tempdir().unwrap();
        let d = drive(dir.path());
        let due = Instant::now();
        for us in [0, 0, 1, 3, 1_000_000] {
            d.record_completion(due, due + Duration::from_micros(us));
        }
        // early completions (a stop cuts the delay short) count as on time
        d.record_completion(due + Duration::from_secs(1), due);
        let l = d.lateness();
        assert_eq!(l.requests, 6);
        assert_eq!(l.max_us, 1_000_000);
        let got: Vec<_> = l.histogram_us.iter().map(|b| (b.lt, b.count)).collect();
        assert_eq!(
            got,
            vec![(Some(1), 3), (Some(2), 1), (Some(4), 1), (Some(1 << 20), 1)]
        );
    }
}
