//! A running drive: backing file plus state, and the request path that the
//! ublk queues call into. Everything here is platform independent so the
//! behaviour can be unit tested without a kernel.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use anyhow::Result;

use crate::backing::Backing;
use crate::model::{self, MediaModel};
use crate::state::{DriveState, sidecar_path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoOp {
    Read,
    Write,
    Flush,
    Discard,
    WriteZeroes,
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
}

pub struct Drive {
    backing: Backing,
    sidecar: PathBuf,
    state: Mutex<DriveState>,
    /// When power-on time was last folded into the counters.
    last_tick: Mutex<Instant>,
    model: Mutex<Box<dyn MediaModel>>,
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
        Ok(Drive {
            backing,
            sidecar,
            state: Mutex::new(state),
            last_tick: Mutex::new(Instant::now()),
            model: Mutex::new(model),
        })
    }

    pub fn state(&self) -> std::sync::MutexGuard<'_, DriveState> {
        self.state.lock().unwrap()
    }

    pub fn backing(&self) -> &Backing {
        &self.backing
    }

    /// Fold elapsed power-on time into the counters and write the sidecar.
    /// Also a convenient moment to tell the model how full the drive is.
    pub fn save(&self) -> Result<()> {
        self.model
            .lock()
            .unwrap()
            .set_utilization(utilization(&self.backing));
        let mut last = self.last_tick.lock().unwrap();
        let elapsed = last.elapsed();
        let mut st = self.state();
        st.counters.power_on_secs += elapsed.as_secs();
        // keep the sub-second remainder for next time
        *last = Instant::now() - std::time::Duration::from_nanos(elapsed.subsec_nanos() as u64);
        st.save(&self.sidecar)
    }

    /// Service one request. `buf` is the data for writes and receives data
    /// for reads; it must be at least `req.len` bytes for those ops.
    pub fn submit(&self, req: &IoReq, buf: &mut [u8]) -> IoDone {
        let now = Instant::now();
        let result = match self.do_io(req, buf) {
            Ok(n) => n as i32,
            Err(e) => -e.raw_os_error().unwrap_or(libc::EIO),
        };
        let complete_at = if result >= 0 {
            self.model.lock().unwrap().submit(req, now)
        } else {
            now
        };
        IoDone {
            result,
            complete_at,
        }
    }

    fn do_io(&self, req: &IoReq, buf: &mut [u8]) -> std::io::Result<u32> {
        let len = req.len as usize;
        let lbs = self.state().profile.geometry.logical_block_size as u64;
        if !req.offset.is_multiple_of(lbs) || !(req.len as u64).is_multiple_of(lbs) {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        }
        match req.op {
            IoOp::Read => {
                self.backing.read_at(&mut buf[..len], req.offset)?;
                self.state().counters.sectors_read += req.len as u64 / 512;
            }
            IoOp::Write => {
                self.backing.write_at(&buf[..len], req.offset)?;
                if req.fua {
                    self.backing.sync()?;
                }
                self.state().counters.sectors_written += req.len as u64 / 512;
            }
            IoOp::Flush => self.backing.sync()?,
            IoOp::Discard | IoOp::WriteZeroes => {
                self.backing.punch_hole(req.offset, req.len as u64)?;
            }
        }
        Ok(req.len)
    }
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
