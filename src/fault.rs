//! Injected faults and the error history they leave behind.
//!
//! Media defects are tracked per physical sector, the unit a real drive
//! reallocates. They're persisted with the rest of the drive state, so a
//! bad sector stays bad across restarts until it's rewritten and remapped,
//! just like on real hardware.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use rand::Rng;
use serde::{Deserialize, Serialize};

use crate::profile::Health;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Defect {
    /// Unreadable until rewritten; a write reallocates it.
    Pending,
    /// Reads succeed after extra retries.
    Marginal,
    /// Unreadable and can't be reallocated: writes fail too.
    Bad,
}

/// A fault to inject, as sent over the control socket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Fault {
    /// `count` physical sectors starting at the one holding `lba`.
    Defect {
        defect: Defect,
        lba: u64,
        #[serde(default = "one")]
        count: u64,
    },
    /// Flip bits in the stored data. Silent rot returns bad data with no
    /// error; detected rot fails ECC and turns into a pending sector.
    Bitrot {
        lba: u64,
        #[serde(default = "one")]
        count: u64,
        #[serde(default = "one")]
        bits: u64,
        #[serde(default)]
        detected: bool,
    },
    /// Add `ms` to a random fraction of requests.
    Latency { ms: u64, probability: f64 },
    /// Stop completing I/O for a while.
    Hang { secs: u64 },
    /// Fail every request.
    Die,
    /// Refuse writes (NVMe media read-only).
    ReadOnly,
    /// Set NVMe wear: percentage used and remaining spare.
    Wear {
        percent_used: u8,
        #[serde(default)]
        available_spare: Option<u8>,
    },
    /// Grow new pending sectors over time.
    Aging {
        #[serde(default)]
        per_tb_read: f64,
        #[serde(default)]
        per_hour: f64,
    },
}

fn one() -> u64 {
    1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ErrorKind {
    /// Uncorrectable read.
    Unc,
    /// Write failed, nowhere to reallocate.
    WriteFault,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorRecord {
    pub lba: u64,
    pub kind: ErrorKind,
    pub power_on_secs: u64,
}

/// Lifetime error counters, the raw material for SMART attributes and the
/// NVMe health log.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ErrorCounters {
    pub reallocated: u64,
    pub reallocation_events: u64,
    pub reported_uncorrect: u64,
    pub corrected: u64,
    pub write_faults: u64,
    /// Total errors ever logged; the log itself only keeps the latest.
    pub logged: u64,
}

const ERROR_LOG_LEN: usize = 64;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FaultState {
    /// Keyed by physical sector index.
    #[serde(default)]
    pub defects: BTreeMap<u64, Defect>,
    #[serde(default)]
    pub counters: ErrorCounters,
    #[serde(default)]
    pub error_log: VecDeque<ErrorRecord>,
    #[serde(default)]
    pub dead: bool,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency: Option<(u64, f64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wear: Option<(u8, Option<u8>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aging: Option<(f64, f64)>,
}

/// What the fault layer decided about a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Carry on, adding this much time.
    Proceed(Duration),
    /// Fail with this errno after this much time.
    Fail(i32, Duration),
}

impl Verdict {
    pub fn delay(self) -> Duration {
        match self {
            Verdict::Proceed(d) | Verdict::Fail(_, d) => d,
        }
    }
}

/// Converts between logical blocks and the physical sectors defects live in.
#[derive(Debug, Clone, Copy)]
pub struct Geom {
    pub logical: u32,
    pub physical: u32,
    pub sectors: u64,
}

impl Geom {
    fn per_phys(&self) -> u64 {
        (self.physical / self.logical) as u64
    }

    fn phys_of(&self, lba: u64) -> u64 {
        lba / self.per_phys()
    }

    pub fn first_lba(&self, phys: u64) -> u64 {
        phys * self.per_phys()
    }

    fn phys_range(&self, offset: u64, len: u64) -> (u64, u64) {
        let first = offset / self.physical as u64;
        let last = (offset + len.max(1) - 1) / self.physical as u64;
        (first, last)
    }
}

impl FaultState {
    pub fn pending(&self) -> u64 {
        self.defects
            .values()
            .filter(|d| matches!(d, Defect::Pending | Defect::Bad))
            .count() as u64
    }

    pub fn add_defects(&mut self, g: &Geom, defect: Defect, lba: u64, count: u64) {
        let first = g.phys_of(lba);
        for p in first..first + count {
            if g.first_lba(p) < g.sectors {
                self.defects.insert(p, defect);
            }
        }
    }

    fn log(&mut self, lba: u64, kind: ErrorKind, power_on_secs: u64) {
        self.counters.logged += 1;
        self.error_log.push_back(ErrorRecord {
            lba,
            kind,
            power_on_secs,
        });
        while self.error_log.len() > ERROR_LOG_LEN {
            self.error_log.pop_front();
        }
    }

    /// Decide what happens to a read of `len` bytes at `offset`.
    pub fn check_read(&mut self, g: &Geom, h: &Health, offset: u64, len: u64, poh: u64) -> Verdict {
        if self.dead {
            return Verdict::Fail(libc::EIO, Duration::ZERO);
        }
        let (first, last) = g.phys_range(offset, len);
        let mut extra = Duration::ZERO;
        let mut failed = None;
        for (&p, &d) in self.defects.range(first..=last) {
            match d {
                Defect::Marginal => {
                    self.counters.corrected += 1;
                    extra += Duration::from_millis(h.marginal_read_ms);
                }
                Defect::Pending | Defect::Bad => {
                    failed = Some(p);
                    break;
                }
            }
        }
        if let Some(p) = failed {
            let lba = g.first_lba(p).max(offset / g.logical as u64);
            self.counters.reported_uncorrect += 1;
            self.log(lba, ErrorKind::Unc, poh);
            return Verdict::Fail(
                libc::EIO,
                extra + Duration::from_millis(h.error_recovery_ms),
            );
        }
        extra += self.latency_spike();
        self.age_on_read(g, offset, len);
        Verdict::Proceed(extra)
    }

    /// Decide what happens to a write; rewriting a pending sector
    /// reallocates it if there's a spare.
    pub fn check_write(
        &mut self,
        g: &Geom,
        h: &Health,
        offset: u64,
        len: u64,
        poh: u64,
    ) -> Verdict {
        if self.dead {
            return Verdict::Fail(libc::EIO, Duration::ZERO);
        }
        if self.read_only {
            return Verdict::Fail(libc::EIO, Duration::ZERO);
        }
        let (first, last) = g.phys_range(offset, len);
        let hits: Vec<(u64, Defect)> = self
            .defects
            .range(first..=last)
            .map(|(&p, &d)| (p, d))
            .collect();
        let mut extra = Duration::ZERO;
        let mut remapped = 0u64;
        for (p, d) in hits {
            let can_remap = self.counters.reallocated < h.spare_sectors;
            if d == Defect::Bad || !can_remap {
                self.counters.write_faults += 1;
                self.log(g.first_lba(p), ErrorKind::WriteFault, poh);
                return Verdict::Fail(
                    libc::EIO,
                    extra + Duration::from_millis(h.error_recovery_ms / 4),
                );
            }
            // Pending or marginal: write, verify, move to a spare.
            self.defects.remove(&p);
            self.counters.reallocated += 1;
            self.counters.reallocation_events += 1;
            remapped += 1;
        }
        if remapped > 0 {
            // Write, verify, then move to a spare: about one extra pass over
            // the track, plus a little per sector.
            extra += Duration::from_millis(15 + remapped - 1);
        }
        extra += self.latency_spike();
        Verdict::Proceed(extra)
    }

    /// Faults for requests that leave the data alone (flushes, zone open
    /// and close).
    pub fn check_other(&mut self) -> Verdict {
        if self.dead {
            Verdict::Fail(libc::EIO, Duration::ZERO)
        } else {
            Verdict::Proceed(Duration::ZERO)
        }
    }

    /// Faults for zone resets and finishes: they write no data but change
    /// what reads return, so a read-only drive refuses them.
    pub fn check_zone_change(&self) -> Verdict {
        if self.dead || self.read_only {
            Verdict::Fail(libc::EIO, Duration::ZERO)
        } else {
            Verdict::Proceed(Duration::ZERO)
        }
    }

    fn latency_spike(&self) -> Duration {
        match self.latency {
            Some((ms, p)) if rand::rng().random_bool(p.clamp(0.0, 1.0)) => {
                Duration::from_millis(ms)
            }
            _ => Duration::ZERO,
        }
    }

    fn age_on_read(&mut self, g: &Geom, offset: u64, len: u64) {
        let Some((per_tb, _)) = self.aging else {
            return;
        };
        let p = per_tb * len as f64 / 1e12;
        let mut rng = rand::rng();
        if p > 0.0 && rng.random_bool(p.min(1.0)) {
            let (first, last) = g.phys_range(offset, len);
            let at = rng.random_range(first..=last);
            self.defects.entry(at).or_insert(Defect::Pending);
        }
    }

    /// Grow defects for elapsed power-on time.
    pub fn age_over(&mut self, g: &Geom, elapsed_secs: u64) {
        let Some((_, per_hour)) = self.aging else {
            return;
        };
        let expected = per_hour * elapsed_secs as f64 / 3600.0;
        let mut rng = rand::rng();
        let mut n = expected.floor() as u64;
        if rng.random_bool(expected.fract()) {
            n += 1;
        }
        let phys = g.phys_of(g.sectors);
        for _ in 0..n {
            let at = rng.random_range(0..phys.max(1));
            self.defects.entry(at).or_insert(Defect::Pending);
        }
    }

    /// Clear faults of one kind, or everything with `None`. Error history
    /// and reallocations are permanent, like on a real drive.
    pub fn clear(&mut self, kind: Option<&str>) -> Result<(), String> {
        match kind {
            None | Some("all") => {
                self.defects.clear();
                self.dead = false;
                self.read_only = false;
                self.latency = None;
                self.aging = None;
                self.wear = None;
            }
            Some("defects") => self.defects.clear(),
            Some("die") => self.dead = false,
            Some("read-only") => self.read_only = false,
            Some("latency") => self.latency = None,
            Some("aging") => self.aging = None,
            Some("wear") => self.wear = None,
            Some(k) => return Err(format!("unknown fault kind '{k}'")),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn geom() -> Geom {
        Geom {
            logical: 512,
            physical: 4096,
            sectors: 1 << 20,
        }
    }

    fn health() -> Health {
        Health {
            spare_sectors: 2,
            error_recovery_ms: 7000,
            marginal_read_ms: 100,
            endurance_tbw: 0.0,
        }
    }

    #[test]
    fn pending_sector_fails_reads_until_rewritten() {
        let g = geom();
        let h = health();
        let mut f = FaultState::default();
        f.add_defects(&g, Defect::Pending, 1003, 1);
        // lba 1003 is in physical sector 125 (lbas 1000-1007)
        assert_eq!(f.pending(), 1);
        assert_eq!(
            f.check_read(&g, &h, 0, 4096, 0),
            Verdict::Proceed(Duration::ZERO)
        );
        let v = f.check_read(&g, &h, 1000 * 512, 8192, 42);
        assert_eq!(v, Verdict::Fail(libc::EIO, Duration::from_secs(7)));
        assert_eq!(f.counters.reported_uncorrect, 1);
        assert_eq!(f.error_log[0].lba, 1000);
        assert_eq!(f.error_log[0].power_on_secs, 42);

        assert!(matches!(
            f.check_write(&g, &h, 1000 * 512, 4096, 0),
            Verdict::Proceed(_)
        ));
        assert_eq!(f.pending(), 0);
        assert_eq!(f.counters.reallocated, 1);
        assert!(matches!(
            f.check_read(&g, &h, 1000 * 512, 4096, 0),
            Verdict::Proceed(_)
        ));
    }

    #[test]
    fn error_lba_is_within_the_request() {
        let g = geom();
        let mut f = FaultState::default();
        f.add_defects(&g, Defect::Pending, 1000, 1);
        f.check_read(&g, &health(), 1004 * 512, 512, 0);
        assert_eq!(f.error_log[0].lba, 1004);
    }

    #[test]
    fn spares_run_out() {
        let g = geom();
        let h = health();
        let mut f = FaultState::default();
        f.add_defects(&g, Defect::Pending, 0, 3);
        for i in 0..2 {
            assert!(matches!(
                f.check_write(&g, &h, i * 4096, 4096, 0),
                Verdict::Proceed(_)
            ));
        }
        assert!(matches!(
            f.check_write(&g, &h, 2 * 4096, 4096, 0),
            Verdict::Fail(libc::EIO, _)
        ));
        assert_eq!(f.counters.reallocated, 2);
        assert_eq!(f.counters.write_faults, 1);
        assert_eq!(f.pending(), 1);
    }

    #[test]
    fn bad_sectors_fail_writes_and_marginal_ones_are_slow() {
        let g = geom();
        let h = health();
        let mut f = FaultState::default();
        f.add_defects(&g, Defect::Bad, 80, 1);
        f.add_defects(&g, Defect::Marginal, 160, 2);
        assert!(matches!(
            f.check_write(&g, &h, 80 * 512, 512, 0),
            Verdict::Fail(..)
        ));
        let v = f.check_read(&g, &h, 160 * 512, 8192, 0);
        assert_eq!(v, Verdict::Proceed(Duration::from_millis(200)));
        assert_eq!(f.counters.corrected, 2);
    }

    #[test]
    fn dead_and_read_only() {
        let g = geom();
        let h = health();
        let mut f = FaultState {
            read_only: true,
            ..Default::default()
        };
        assert!(matches!(
            f.check_read(&g, &h, 0, 512, 0),
            Verdict::Proceed(_)
        ));
        assert!(matches!(
            f.check_write(&g, &h, 0, 512, 0),
            Verdict::Fail(..)
        ));
        f.dead = true;
        assert!(matches!(f.check_read(&g, &h, 0, 512, 0), Verdict::Fail(..)));
        assert!(matches!(f.check_other(), Verdict::Fail(..)));
        f.clear(None).unwrap();
        assert!(matches!(
            f.check_write(&g, &h, 0, 512, 0),
            Verdict::Proceed(_)
        ));
        assert!(f.clear(Some("bogus")).is_err());
    }

    #[test]
    fn aging_grows_defects() {
        let g = geom();
        let mut f = FaultState {
            aging: Some((0.0, 10.0)),
            ..Default::default()
        };
        f.age_over(&g, 3600);
        assert_eq!(f.defects.len(), 10);
    }

    #[test]
    fn error_log_is_bounded() {
        let g = geom();
        let h = health();
        let mut f = FaultState::default();
        f.add_defects(&g, Defect::Bad, 0, 1);
        for _ in 0..100 {
            f.check_read(&g, &h, 0, 512, 0);
        }
        assert_eq!(f.error_log.len(), ERROR_LOG_LEN);
        assert_eq!(f.counters.logged, 100);
    }

    #[test]
    fn faults_round_trip_as_json() {
        let j = r#"{"kind":"defect","defect":"pending","lba":1234,"count":8}"#;
        let f: Fault = serde_json::from_str(j).unwrap();
        assert!(matches!(
            f,
            Fault::Defect {
                defect: Defect::Pending,
                lba: 1234,
                count: 8
            }
        ));
        let j = r#"{"kind":"bitrot","lba":99}"#;
        let f: Fault = serde_json::from_str(j).unwrap();
        assert!(matches!(
            f,
            Fault::Bitrot {
                bits: 1,
                detected: false,
                ..
            }
        ));
    }
}
