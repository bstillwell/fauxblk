//! Drive self-tests (SMART short/extended, NVMe device self-test).
//!
//! A test runs in the background against the drive's defect list: the
//! extended test sweeps the whole surface at media speed and stops at the
//! first unreadable sector it reaches; the short test checks the pending
//! list, which is what makes real drives fail short tests once they have
//! pending sectors.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::fault::{Defect, FaultState, Geom};

pub const LOG_LEN: usize = 21;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TestKind {
    Short,
    Extended,
}

/// Outcome codes, as used in the ATA self-test execution status (and
/// mapped onto NVMe results by the NVMe side).
pub const STATUS_OK: u8 = 0x0;
pub const STATUS_ABORTED: u8 = 0x1;
pub const STATUS_READ_FAILURE: u8 = 0x7;
pub const STATUS_IN_PROGRESS: u8 = 0xf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfTestRecord {
    pub kind: TestKind,
    pub status: u8,
    /// Remaining work in 10% steps when the test stopped.
    pub remaining_tenths: u8,
    pub power_on_hours: u32,
    pub failing_lba: Option<u64>,
}

pub struct Running {
    pub kind: TestKind,
    started: Instant,
    duration: Duration,
}

impl Running {
    pub fn new(kind: TestKind, duration: Duration, now: Instant) -> Running {
        Running {
            kind,
            started: now,
            duration,
        }
    }

    fn fraction(&self, now: Instant) -> f64 {
        let d = self.duration.as_secs_f64();
        if d <= 0.0 {
            return 1.0;
        }
        (now.saturating_duration_since(self.started).as_secs_f64() / d).min(1.0)
    }

    /// Remaining work in 10% steps, rounded up the way drives report it.
    pub fn remaining_tenths(&self, now: Instant) -> u8 {
        ((1.0 - self.fraction(now)) * 10.0).ceil().clamp(0.0, 9.0) as u8
    }

    /// Check progress. Returns a finished record once the test is over.
    pub fn poll(
        &self,
        now: Instant,
        faults: &FaultState,
        g: &Geom,
        poh_hours: u32,
    ) -> Option<SelfTestRecord> {
        let frac = self.fraction(now);
        let unreadable = |d: &&Defect| matches!(d, Defect::Pending | Defect::Bad);
        let failed = match self.kind {
            TestKind::Extended => {
                let reached = (g.sectors as f64 * frac) as u64;
                faults
                    .defects
                    .iter()
                    .find(|(p, d)| unreadable(d) && g.first_lba(**p) < reached)
                    .map(|(p, _)| g.first_lba(*p))
            }
            TestKind::Short if frac >= 1.0 => faults
                .defects
                .iter()
                .find(|(_, d)| unreadable(d))
                .map(|(p, _)| g.first_lba(*p)),
            TestKind::Short => None,
        };
        if let Some(lba) = failed {
            let remaining = ((1.0 - lba as f64 / g.sectors as f64) * 10.0)
                .ceil()
                .clamp(0.0, 9.0) as u8;
            return Some(SelfTestRecord {
                kind: self.kind,
                status: STATUS_READ_FAILURE,
                remaining_tenths: if self.kind == TestKind::Short {
                    9
                } else {
                    remaining
                },
                power_on_hours: poh_hours,
                failing_lba: Some(lba),
            });
        }
        (frac >= 1.0).then_some(SelfTestRecord {
            kind: self.kind,
            status: STATUS_OK,
            remaining_tenths: 0,
            power_on_hours: poh_hours,
            failing_lba: None,
        })
    }

    pub fn aborted(&self, now: Instant, poh_hours: u32) -> SelfTestRecord {
        SelfTestRecord {
            kind: self.kind,
            status: STATUS_ABORTED,
            remaining_tenths: self.remaining_tenths(now),
            power_on_hours: poh_hours,
            failing_lba: None,
        }
    }
}

pub fn push_record(log: &mut VecDeque<SelfTestRecord>, r: SelfTestRecord) {
    log.push_back(r);
    while log.len() > LOG_LEN {
        log.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geom() -> Geom {
        Geom {
            logical: 512,
            physical: 4096,
            sectors: 1_000_000,
        }
    }

    #[test]
    fn extended_test_stops_at_first_bad_sector() {
        let g = geom();
        let mut f = FaultState::default();
        f.add_defects(&g, Defect::Pending, 600_000, 1);
        let t0 = Instant::now();
        let r = Running::new(TestKind::Extended, Duration::from_secs(100), t0);
        assert!(r.poll(t0 + Duration::from_secs(50), &f, &g, 1).is_none());
        assert_eq!(r.remaining_tenths(t0 + Duration::from_secs(50)), 5);
        let done = r.poll(t0 + Duration::from_secs(61), &f, &g, 1).unwrap();
        assert_eq!(done.status, STATUS_READ_FAILURE);
        assert_eq!(done.failing_lba, Some(600_000));
        assert_eq!(done.remaining_tenths, 4);
    }

    #[test]
    fn short_test_checks_pending_list() {
        let g = geom();
        let mut f = FaultState::default();
        let t0 = Instant::now();
        let r = Running::new(TestKind::Short, Duration::from_secs(60), t0);
        assert_eq!(
            r.poll(t0 + Duration::from_secs(61), &f, &g, 2)
                .unwrap()
                .status,
            STATUS_OK
        );
        f.add_defects(&g, Defect::Marginal, 10, 1);
        assert_eq!(
            r.poll(t0 + Duration::from_secs(61), &f, &g, 2)
                .unwrap()
                .status,
            STATUS_OK
        );
        f.add_defects(&g, Defect::Bad, 999_000, 1);
        let done = r.poll(t0 + Duration::from_secs(61), &f, &g, 2).unwrap();
        assert_eq!(done.failing_lba, Some(999_000));
    }

    #[test]
    fn log_keeps_the_latest() {
        let mut log = VecDeque::new();
        let t0 = Instant::now();
        let r = Running::new(TestKind::Short, Duration::ZERO, t0);
        for h in 0..30 {
            push_record(&mut log, r.aborted(t0, h));
        }
        assert_eq!(log.len(), LOG_LEN);
        assert_eq!(log.back().unwrap().power_on_hours, 29);
    }
}
