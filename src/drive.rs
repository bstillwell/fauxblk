//! A running drive: backing file plus state, and the request path that the
//! ublk queues call into. Everything here is platform independent so the
//! behaviour can be unit tested without a kernel.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use rand::Rng;

use crate::backing::Backing;
use crate::fault::{Defect, Fault, Geom, Verdict};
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
    /// Faults that don't survive a restart.
    hang_until: Mutex<Option<Instant>>,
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
        let zones = state.profile.zoned.as_ref().map(|zp| {
            let mut t = ZoneTable::new(zp, state.size_bytes());
            if let Some(snap) = &state.zones {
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
            hang_until: Mutex::new(None),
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
        let data = {
            let mut last = self.last_tick.lock().unwrap();
            let elapsed = last.elapsed();
            let geom = self.geom();
            let mut st = self.state();
            if snap.is_some() {
                st.zones = snap;
            }
            st.faults.age_over(&geom, elapsed.as_secs());
            st.counters.power_on_secs += elapsed.as_secs();
            // keep the sub-second remainder for next time
            *last = Instant::now() - std::time::Duration::from_nanos(elapsed.subsec_nanos() as u64);
            st.to_json()?
        };
        DriveState::write_json(&self.sidecar, &data)
    }

    /// Service one request. `buf` is the data for writes and receives data
    /// for reads; it must be at least `req.len` bytes for those ops.
    pub fn submit(&self, req: &IoReq, buf: &mut [u8]) -> IoDone {
        let now = Instant::now();
        let hang = self.hang_until.lock().unwrap().filter(|&t| t > now);
        let verdict = self.check_faults(req);
        let fault_delay = verdict.delay();
        let finish = |t: Instant| hang.map_or(t, |h| t.max(h)) + fault_delay;
        if let Verdict::Fail(errno, _) = verdict {
            return IoDone {
                result: -errno,
                complete_at: finish(now),
                append_offset: None,
            };
        }
        match self.do_io(req, buf) {
            Ok(at) => {
                // The model only needs to know where the head goes; an
                // append is just a write once we know its offset.
                let mut timed = *req;
                timed.offset = at;
                if req.op == IoOp::ZoneAppend {
                    timed.op = IoOp::Write;
                }
                let done = self.model.lock().unwrap().submit(&timed, now);
                IoDone {
                    result: req.len as i32,
                    complete_at: finish(done),
                    append_offset: (req.op == IoOp::ZoneAppend).then_some(at),
                }
            }
            Err(e) => IoDone {
                result: -e,
                complete_at: finish(now),
                append_offset: None,
            },
        }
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
            // data lands; close enough for fault purposes.
            IoOp::Write | IoOp::ZoneAppend => st.faults.check_write(&geom, &health, off, len, poh),
            _ => st.faults.check_other(),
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

    /// Do the data side of a request. Returns the offset it actually
    /// touched (which differs from the request for zone appends) or a
    /// positive errno.
    fn do_io(&self, req: &IoReq, buf: &mut [u8]) -> Result<u64, i32> {
        let len = req.len as usize;
        let lbs = self.state().profile.geometry.logical_block_size as u64;
        // A flush has no range; the kernel sends it with sector -1, which
        // only looks aligned on 512-byte drives.
        if req.op != IoOp::Flush
            && (!req.offset.is_multiple_of(lbs) || !(req.len as u64).is_multiple_of(lbs))
        {
            return Err(libc::EINVAL);
        }
        let mut at = req.offset;
        match req.op {
            IoOp::Read => {
                self.backing
                    .read_at(&mut buf[..len], req.offset)
                    .map_err(errno)?;
                let mut st = self.state();
                st.counters.sectors_read += req.len as u64 / 512;
                st.counters.read_commands += 1;
            }
            IoOp::Write | IoOp::ZoneAppend => {
                // Hold the zone lock across the write so the pointer and the
                // data can't get out of step.
                let mut zones = self.zones();
                if let Some(z) = zones.as_mut() {
                    at = z
                        .write(req.offset, req.len as u64, req.op == IoOp::ZoneAppend)
                        .map_err(|e| -e)?;
                } else if req.op == IoOp::ZoneAppend {
                    return Err(libc::EOPNOTSUPP);
                }
                self.backing.write_at(&buf[..len], at).map_err(errno)?;
                if req.fua {
                    self.backing.sync().map_err(errno)?;
                }
                drop(zones);
                let mut st = self.state();
                st.counters.sectors_written += req.len as u64 / 512;
                st.counters.write_commands += 1;
            }
            IoOp::Flush => self.backing.sync().map_err(errno)?,
            IoOp::Discard | IoOp::WriteZeroes => {
                self.backing
                    .punch_hole(req.offset, req.len as u64)
                    .map_err(errno)?;
            }
            IoOp::ZoneOpen
            | IoOp::ZoneClose
            | IoOp::ZoneFinish
            | IoOp::ZoneReset
            | IoOp::ZoneResetAll => {
                let mut zones = self.zones().ok_or(libc::EOPNOTSUPP)?;
                let drop_ranges = match req.op {
                    IoOp::ZoneOpen => zones.open(req.offset).map(|_| vec![]),
                    IoOp::ZoneClose => zones.close(req.offset).map(|_| vec![]),
                    IoOp::ZoneFinish => zones.finish(req.offset).map(|_| vec![]),
                    IoOp::ZoneReset => zones.reset(req.offset).map(|r| r.into_iter().collect()),
                    _ => Ok(zones.reset_all()),
                }
                .map_err(|e| -e)?;
                for (off, len) in drop_ranges {
                    self.backing.punch_hole(off, len).map_err(errno)?;
                }
            }
        }
        Ok(at)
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
