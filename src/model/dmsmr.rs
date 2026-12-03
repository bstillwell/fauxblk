//! Device-managed SMR: what's inside drives like the WD Red EFAX and
//! Seagate's 2TB BarraCuda.
//!
//! Shingled tracks overlap, so data can only be rewritten a whole band at a
//! time. To hide that, the drive keeps a persistent cache of conventional
//! tracks. Random writes are appended there quickly; sequential streams go
//! straight to the bands. Once the cache fills, every incoming write has to
//! wait for a band to be read, merged and rewritten. With writes scattered
//! over many bands each rewrite frees very little cache, which is why these
//! drives collapse under sustained random writes (and why they made such a
//! mess of ZFS resilvers). Given idle time, the drive cleans the cache in
//! the background.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use super::hdd::HddModel;
use super::{MediaModel, secs};
use crate::drive::{IoOp, IoReq};
use crate::profile::{HddPerf, MediaCache};

const IDLE_BEFORE_CLEAN: f64 = 1.0;
/// Writes at least this big that continue the previous one are treated as
/// a sequential stream and bypass the cache.
const STREAM_MIN: u32 = 128 * 1024;

pub struct DmSmrModel {
    hdd: HddModel,
    cache_bytes: f64,
    band: u64,
    clean_rate: f64,
    /// Average media rate, for band rewrite cost.
    rate: f64,
    used: f64,
    /// Bands with data in the cache, oldest first, plus a set for lookups.
    dirty_order: VecDeque<u64>,
    dirty_bands: HashSet<u64>,
    append: u64,
    last_write_end: u64,
}

impl DmSmrModel {
    pub fn new(hdd: HddModel, p: &HddPerf, mc: &MediaCache, _size: u64) -> DmSmrModel {
        DmSmrModel {
            hdd,
            cache_bytes: mc.size_gib * (1u64 << 30) as f64,
            band: mc.band_mib as u64 * (1 << 20),
            clean_rate: mc.clean_mbps * 1e6,
            rate: (p.outer_mbps + p.inner_mbps) / 2.0 * 1e6,
            used: 0.0,
            dirty_order: VecDeque::new(),
            dirty_bands: HashSet::new(),
            append: 0,
            last_write_end: u64::MAX,
        }
    }

    /// Fraction of the media cache holding data waiting to be cleaned.
    pub fn cache_fill(&self) -> f64 {
        self.used / self.cache_bytes
    }

    /// Clean one band: frees whatever share of the cache belongs to it.
    fn clean_one(&mut self) -> f64 {
        let Some(b) = self.dirty_order.pop_front() else {
            self.used = 0.0;
            return 0.0;
        };
        let freed = self.used / self.dirty_bands.len() as f64;
        self.dirty_bands.remove(&b);
        self.used = (self.used - freed).max(0.0);
        freed
    }

    fn clean_while_idle(&mut self, now: Instant) {
        let idle = now
            .saturating_duration_since(self.hdd.media_free())
            .as_secs_f64();
        if idle <= IDLE_BEFORE_CLEAN || self.used <= 0.0 {
            return;
        }
        let mut budget = (idle - IDLE_BEFORE_CLEAN) * self.clean_rate;
        while budget > 0.0 && self.used > 0.0 {
            budget -= self.clean_one().max(self.band as f64 / 64.0);
        }
    }

    fn band_rewrite(&self) -> Duration {
        // read the band, merge, write it back, plus a couple of seeks
        secs(2.0 * self.band as f64 / self.rate + 0.03)
    }
}

impl MediaModel for DmSmrModel {
    fn submit(&mut self, req: &IoReq, now: Instant) -> Instant {
        if req.op != IoOp::Write {
            return self.hdd.submit(req, now);
        }
        self.clean_while_idle(now);
        let len = req.len as u64;
        let streaming = req.offset == self.last_write_end && req.len >= STREAM_MIN;
        self.last_write_end = req.offset + len;
        if streaming {
            return self.hdd.submit(req, now);
        }

        // Make room by cleaning bands until this write fits.
        while self.used + len as f64 > self.cache_bytes && self.used > 0.0 {
            let d = self.band_rewrite();
            self.hdd.occupy(now, d);
            self.clean_one();
        }
        self.used += len as f64;
        let band = req.offset / self.band;
        if self.dirty_bands.insert(band) {
            self.dirty_order.push_back(band);
        }

        // The write itself is a sequential append to the cache region at
        // the outer edge of the platters.
        let mut cached = *req;
        cached.offset = self.append;
        self.append = (self.append + len) % self.cache_bytes as u64;
        self.hdd.submit(&cached, now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::Profile;
    use rand::{Rng, SeedableRng};

    fn model(cache_gib: f64) -> (DmSmrModel, u64, Instant) {
        let p = Profile::find("generic-hdd").unwrap();
        let h = p.hdd.clone().unwrap();
        let mc = MediaCache {
            size_gib: cache_gib,
            band_mib: 30,
            clean_mbps: 50.0,
        };
        let size = p.geometry.size_bytes();
        let t0 = Instant::now();
        (
            DmSmrModel::new(HddModel::new(&h, size, t0), &h, &mc, size),
            size,
            t0,
        )
    }

    fn w(offset: u64, len: u32) -> IoReq {
        IoReq {
            op: IoOp::Write,
            offset,
            len,
            fua: false,
        }
    }

    /// QD1 random 64k writes for `n` requests, returning MB/s.
    fn random_writes(
        m: &mut DmSmrModel,
        size: u64,
        n: usize,
        t: &mut Instant,
        rng: &mut impl Rng,
    ) -> f64 {
        let start = *t;
        for _ in 0..n {
            let off = rng.random_range(0..size / 65536) * 65536;
            *t = m.submit(&w(off, 65536), *t);
        }
        n as f64 * 65536.0 / (*t - start).as_secs_f64() / 1e6
    }

    #[test]
    fn random_writes_fast_until_cache_fills_then_collapse() {
        let (mut m, size, t0) = model(1.0);
        let mut rng = rand::rngs::StdRng::seed_from_u64(9);
        let mut t = t0;
        // 512MiB into a 1GiB cache: appends, so better than CMR random writes
        let before = random_writes(&mut m, size, 8192, &mut t, &mut rng);
        assert!(before > 30.0, "while caching {before} MB/s");
        // fill it and keep going
        random_writes(&mut m, size, 16384, &mut t, &mut rng);
        let after = random_writes(&mut m, size, 2000, &mut t, &mut rng);
        assert!(after < 1.0, "after the cache filled {after} MB/s");
        assert!(m.cache_fill() > 0.9);
    }

    #[test]
    fn sequential_streams_bypass_the_cache() {
        let (mut m, _, t0) = model(1.0);
        let mut t = t0;
        for i in 0..4000u64 {
            t = m.submit(&w(i << 20, 1 << 20), t);
        }
        assert!(m.cache_fill() < 0.01);
        let mbps = 4000.0 * (1 << 20) as f64 / (t - t0).as_secs_f64() / 1e6;
        assert!(mbps > 200.0, "{mbps}");
    }

    #[test]
    fn idle_time_cleans_the_cache() {
        let (mut m, size, t0) = model(1.0);
        let mut rng = rand::rngs::StdRng::seed_from_u64(3);
        let mut t = t0;
        random_writes(&mut m, size, 8192, &mut t, &mut rng);
        let full = m.cache_fill();
        // an hour off is plenty at 50MB/s
        m.submit(&w(0, 4096), t + Duration::from_secs(3600));
        assert!(
            m.cache_fill() < full / 10.0,
            "{} -> {}",
            full,
            m.cache_fill()
        );
    }
}
