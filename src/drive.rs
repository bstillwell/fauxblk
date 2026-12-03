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
    sidecar: PathBuf,
    state: Mutex<DriveState>,
    /// When power-on time was last folded into the counters.
    last_tick: Mutex<Instant>,
    model: Mutex<Box<dyn MediaModel>>,
    zones: Option<Mutex<ZoneTable>>,
    /// Faults that don't survive a restart.
    hang_until: Mutex<Option<Instant>>,
}

#[derive(Debug, Clone)]
pub struct DriveOptions {
    /// Emulate media timing. Off completes everything as fast as the
    /// backing file allows, which is handy for filling a drive.
    pub timing: bool,
}

impl Default for DriveOptions {
    fn default() -> Self {
        DriveOptions { timing: true }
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
            sidecar,
            state: Mutex::new(state),
            last_tick: Mutex::new(Instant::now()),
            model: Mutex::new(model),
            zones,
            hang_until: Mutex::new(None),
        })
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

    /// Fold elapsed power-on time into the counters and write the sidecar.
    /// Also a convenient moment to tell the model how full the drive is.
    pub fn save(&self) -> Result<()> {
        self.model
            .lock()
            .unwrap()
            .set_utilization(utilization(&self.backing));
        let snap = self.zones().map(|z| z.snapshot());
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
        st.save(&self.sidecar)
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
        if !req.offset.is_multiple_of(lbs) || !(req.len as u64).is_multiple_of(lbs) {
            return Err(libc::EINVAL);
        }
        let mut at = req.offset;
        match req.op {
            IoOp::Read => {
                self.backing
                    .read_at(&mut buf[..len], req.offset)
                    .map_err(errno)?;
                self.state().counters.sectors_read += req.len as u64 / 512;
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
                self.state().counters.sectors_written += req.len as u64 / 512;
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
    fn save_accumulates_power_on_time() {
        let dir = tempfile::tempdir().unwrap();
        let d = make_drive(dir.path(), "generic-nvme");
        *d.last_tick.lock().unwrap() -= std::time::Duration::from_secs(3600);
        d.save().unwrap();
        let back = DriveState::load(&sidecar_path(&dir.path().join("d.img"))).unwrap();
        assert_eq!(back.counters.power_on_secs, 3600);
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
        Drive::open_with(&path, &DriveOptions { timing: false }).unwrap()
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
        let d =
            Drive::open_with(&dir.path().join("smr.img"), &DriveOptions { timing: false }).unwrap();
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
        Drive::open_with(&path, &DriveOptions { timing: false }).unwrap()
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
