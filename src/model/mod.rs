//! Media timing models. Given a request and the time it arrived, a model
//! says when the drive would have completed it.

use std::time::{Duration, Instant};

use crate::drive::IoReq;
use crate::profile::{DriveClass, Profile};

pub mod dmsmr;
pub mod hdd;
pub mod nvme;

pub trait MediaModel: Send {
    /// Account for `req` arriving at `now` and return when it completes.
    fn submit(&mut self, req: &IoReq, now: Instant) -> Instant;

    /// Tell the model how full the drive is (0.0 to 1.0).
    fn set_utilization(&mut self, _fraction: f64) {}

    /// Current temperature, for models that track one.
    fn temperature_c(&mut self, _now: Instant) -> Option<f64> {
        None
    }
}

/// Completes everything immediately. Used for classes without a model yet
/// and for `--no-timing` runs.
pub struct Instantaneous;

impl MediaModel for Instantaneous {
    fn submit(&mut self, _req: &IoReq, now: Instant) -> Instant {
        now
    }
}

pub fn for_profile(p: &Profile, size_bytes: u64) -> Box<dyn MediaModel> {
    match p.class {
        DriveClass::Hdd | DriveClass::SmrHm => {
            let h = p.hdd.as_ref().expect("validated hdd profile");
            let model = hdd::HddModel::new(h, size_bytes, Instant::now());
            match &h.media_cache {
                Some(mc) => Box::new(dmsmr::DmSmrModel::new(model, h, mc, size_bytes)),
                None => Box::new(model),
            }
        }
        DriveClass::Nvme => {
            let n = p.nvme.as_ref().expect("validated nvme profile");
            Box::new(nvme::NvmeModel::new(n, Instant::now()))
        }
    }
}

pub(crate) fn secs(s: f64) -> Duration {
    Duration::from_secs_f64(s.max(0.0))
}

/// Tracks in-flight requests so a model can tell how deep the queue is.
#[derive(Default)]
pub(crate) struct Inflight {
    done_at: Vec<Instant>,
}

impl Inflight {
    /// Queue depth as seen by a new request arriving at `now`, including it.
    pub fn depth(&mut self, now: Instant) -> usize {
        self.done_at.retain(|&t| t > now);
        self.done_at.len() + 1
    }

    pub fn push(&mut self, done: Instant) {
        self.done_at.push(done);
    }
}
