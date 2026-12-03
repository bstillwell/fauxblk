//! NVMe SSD timing.
//!
//! Each direction is a pipeline with a fixed per-request latency in front of
//! it. A request finishes no sooner than its latency allows, and no sooner
//! than the pipeline can push it through given the drive's IOPS and
//! bandwidth limits. At QD1 latency dominates; at depth the limits do.
//!
//! On top of that:
//! - consumer drives write into an SLC cache whose size depends on how full
//!   the drive is. Once it's used up, writes drop to the native TLC/QLC
//!   speed until the drive gets idle time to fold it back.
//! - DRAM-less drives keep part of the mapping table in host memory, so
//!   random reads spread over a large span pay for mapping lookups.
//! - sustained load heats the controller, and past a threshold the drive
//!   throttles.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::{MediaModel, secs};
use crate::drive::{IoOp, IoReq};
use crate::profile::{NvmePerf, SlcCache, Thermal};

const GIB: f64 = (1u64 << 30) as f64;
/// Extra latency for a read whose mapping isn't in the HMB.
const MAP_MISS: f64 = 35e-6;
/// Size of the LBA region one MiB of HMB covers.
const MAP_REGION: u64 = 1 << 30;
/// Idle gap before the drive starts folding its SLC cache.
const IDLE_BEFORE_FOLD: f64 = 0.05;

pub struct NvmeModel {
    read_lat: f64,
    write_lat: f64,
    read_rate: f64,
    write_rate: f64,
    read_iops: f64,
    write_iops: f64,
    plp: bool,

    read_free: Instant,
    write_free: Instant,

    slc: Option<Slc>,
    hmb: Option<Hmb>,
    thermal: Option<ThermalState>,
}

struct Slc {
    cfg: SlcCache,
    /// Bytes currently sitting in SLC waiting to be folded.
    used: f64,
    utilization: f64,
}

impl Slc {
    fn capacity(&self) -> f64 {
        let c = &self.cfg;
        let gib = c.static_gib + (c.dynamic_gib - c.static_gib) * (1.0 - self.utilization);
        gib * GIB
    }
}

struct Hmb {
    regions: usize,
    /// Most recently used first.
    lru: VecDeque<u64>,
}

impl Hmb {
    /// Touch the mapping for `offset`; true if it had to be fetched.
    fn miss(&mut self, offset: u64) -> bool {
        let region = offset / MAP_REGION;
        if let Some(pos) = self.lru.iter().position(|&r| r == region) {
            self.lru.remove(pos);
            self.lru.push_front(region);
            return false;
        }
        self.lru.push_front(region);
        self.lru.truncate(self.regions);
        true
    }
}

struct ThermalState {
    cfg: Thermal,
    temp: f64,
    last: Instant,
    busy: f64,
    throttled: bool,
}

impl ThermalState {
    fn update(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        if dt < 0.1 {
            return;
        }
        let load = (self.busy / dt).clamp(0.0, 1.0);
        let target = self.cfg.idle_c + (self.cfg.load_c - self.cfg.idle_c) * load;
        self.temp += (target - self.temp) * (1.0 - (-dt / self.cfg.tau_secs).exp());
        self.busy = 0.0;
        self.last = now;
        if self.temp >= self.cfg.throttle_c {
            self.throttled = true;
        } else if self.temp < self.cfg.throttle_c - 3.0 {
            self.throttled = false;
        }
    }
}

impl NvmeModel {
    pub fn new(p: &NvmePerf, now: Instant) -> NvmeModel {
        NvmeModel {
            read_lat: p.read_latency_us / 1e6,
            write_lat: p.write_latency_us / 1e6,
            read_rate: p.seq_read_mbps * 1e6,
            write_rate: p.seq_write_mbps * 1e6,
            read_iops: p.rand_read_iops as f64,
            write_iops: p.rand_write_iops as f64,
            plp: p.plp,
            read_free: now,
            write_free: now,
            slc: p.slc_cache.clone().map(|cfg| Slc {
                cfg,
                used: 0.0,
                utilization: 0.0,
            }),
            hmb: (!p.dram).then(|| Hmb {
                regions: p.hmb_mib.max(1) as usize,
                lru: VecDeque::new(),
            }),
            thermal: p.thermal.clone().map(|cfg| ThermalState {
                temp: cfg.idle_c,
                cfg,
                last: now,
                busy: 0.0,
                throttled: false,
            }),
        }
    }

    fn throttle(&self) -> f64 {
        match &self.thermal {
            Some(t) if t.throttled => 1.0 / t.cfg.throttle_factor,
            _ => 1.0,
        }
    }

    fn read(&mut self, req: &IoReq, now: Instant) -> Instant {
        let len = req.len as f64;
        let mut lat = self.read_lat + len / self.read_rate;
        if let Some(h) = &mut self.hmb
            && h.miss(req.offset)
        {
            lat += MAP_MISS;
        }
        let cost = (1.0 / self.read_iops).max(len / self.read_rate) * self.throttle();
        self.read_free = self.read_free.max(now) + secs(cost);
        if let Some(t) = &mut self.thermal {
            t.busy += cost;
        }
        (now + secs(lat)).max(self.read_free)
    }

    fn write(&mut self, req: &IoReq, now: Instant) -> Instant {
        let len = req.len as f64;
        let mut rate = self.write_rate;

        if let Some(slc) = &mut self.slc {
            // Fold during idle time since the pipeline last went quiet.
            let idle = now.saturating_duration_since(self.write_free).as_secs_f64();
            if idle > IDLE_BEFORE_FOLD {
                slc.used =
                    (slc.used - (idle - IDLE_BEFORE_FOLD) * slc.cfg.recovery_mbps * 1e6).max(0.0);
            }
            if slc.used + len > slc.capacity() {
                rate = slc.cfg.post_cache_mbps * 1e6;
            } else {
                slc.used += len;
            }
        }

        let lat = self.write_lat + len / rate;
        let cost = (1.0 / self.write_iops).max(len / rate) * self.throttle();
        self.write_free = self.write_free.max(now) + secs(cost);
        if let Some(t) = &mut self.thermal {
            t.busy += cost;
        }
        let done = (now + secs(lat)).max(self.write_free);
        if req.fua && !self.plp {
            // Has to reach NAND rather than the volatile buffer.
            return done + secs(self.write_lat);
        }
        done
    }
}

impl MediaModel for NvmeModel {
    fn submit(&mut self, req: &IoReq, now: Instant) -> Instant {
        if let Some(t) = &mut self.thermal {
            t.update(now);
        }
        match req.op {
            IoOp::Read => self.read(req, now),
            IoOp::Write => self.write(req, now),
            IoOp::Flush if self.plp => now + Duration::from_micros(5),
            IoOp::Flush => now.max(self.write_free) + secs(self.write_lat),
            IoOp::Discard | IoOp::WriteZeroes => now + Duration::from_micros(40),
            // No zoned NVMe profiles; the drive rejects these before here.
            _ => now,
        }
    }

    fn set_utilization(&mut self, fraction: f64) {
        if let Some(slc) = &mut self.slc {
            slc.utilization = fraction.clamp(0.0, 1.0);
        }
    }

    fn temperature_c(&mut self, now: Instant) -> Option<f64> {
        let t = self.thermal.as_mut()?;
        t.update(now);
        Some(t.temp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::Profile;

    const MIB: u32 = 1 << 20;

    fn perf() -> NvmePerf {
        Profile::find("generic-nvme").unwrap().nvme.unwrap()
    }

    fn req(op: IoOp, offset: u64, len: u32) -> IoReq {
        IoReq {
            op,
            offset,
            len,
            fua: false,
        }
    }

    /// Keep `qd` requests in flight, returning (ops/sec, bytes/sec).
    fn run(
        m: &mut NvmeModel,
        op: IoOp,
        len: u32,
        qd: usize,
        n: usize,
        t0: Instant,
        random: bool,
    ) -> (f64, f64) {
        let mut off = 0u64;
        let mut next = |i: usize| {
            if random {
                (i as u64).wrapping_mul(0x9e3779b97f4a7c15) % (1 << 40) / len as u64 * len as u64
            } else {
                off += len as u64;
                off - len as u64
            }
        };
        let mut done: Vec<Instant> = (0..qd)
            .map(|i| m.submit(&req(op, next(i), len), t0))
            .collect();
        for i in qd..n {
            done.sort();
            let t = done.remove(0);
            done.push(m.submit(&req(op, next(i), len), t));
        }
        let secs = (*done.iter().max().unwrap() - t0).as_secs_f64();
        (n as f64 / secs, n as f64 * len as f64 / secs)
    }

    #[test]
    fn qd1_latency_matches_profile() {
        let p = perf();
        let t0 = Instant::now();
        let mut m = NvmeModel::new(&p, t0);
        let (iops, _) = run(&mut m, IoOp::Read, 4096, 1, 10_000, t0, true);
        let lat_us = 1e6 / iops;
        assert!(
            (lat_us - p.read_latency_us).abs() < p.read_latency_us * 0.1,
            "{lat_us}us"
        );
    }

    #[test]
    fn deep_queues_hit_iops_and_bandwidth_limits() {
        let p = perf();
        let t0 = Instant::now();
        let mut m = NvmeModel::new(&p, t0);
        let (iops, _) = run(&mut m, IoOp::Read, 4096, 128, 200_000, t0, true);
        assert!(
            iops > p.rand_read_iops as f64 * 0.95 && iops <= p.rand_read_iops as f64 * 1.01,
            "{iops}"
        );

        let t1 = t0 + Duration::from_secs(10);
        let mut m = NvmeModel::new(&p, t1);
        let (_, bw) = run(&mut m, IoOp::Read, MIB, 32, 5000, t1, false);
        assert!(
            (bw / 1e6 - p.seq_read_mbps).abs() < p.seq_read_mbps * 0.05,
            "{bw}"
        );
    }

    #[test]
    fn slc_cache_cliff_and_recovery() {
        let mut p = perf();
        p.thermal = None;
        let slc = p.slc_cache.clone().unwrap();
        let t0 = Instant::now();
        let mut m = NvmeModel::new(&p, t0);

        // Write 1.5x the cache sequentially and time each half.
        let total = (slc.dynamic_gib * 1.5 * GIB) as u64;
        let mut t = t0;
        let mut off = 0;
        let mut fast_end = None;
        while off < total {
            t = m.submit(&req(IoOp::Write, off, MIB), t);
            off += MIB as u64;
            if fast_end.is_none() && off as f64 >= slc.dynamic_gib * GIB {
                fast_end = Some((t, off));
            }
        }
        let (tf, of) = fast_end.unwrap();
        let fast = of as f64 / (tf - t0).as_secs_f64() / 1e6;
        let slow = (off - of) as f64 / (t - tf).as_secs_f64() / 1e6;
        assert!(fast > p.seq_write_mbps * 0.5, "in-cache {fast} MB/s");
        assert!(
            (slow - slc.post_cache_mbps).abs() < slc.post_cache_mbps * 0.1,
            "post-cache {slow} MB/s"
        );

        // After a long rest the cache is back.
        let rested = t + Duration::from_secs(3600);
        let d = m.submit(&req(IoOp::Write, 0, MIB), rested);
        assert!(d - rested < Duration::from_micros(400), "{:?}", d - rested);
    }

    #[test]
    fn enterprise_drive_has_no_cliff() {
        let mut p = perf();
        p.slc_cache = None;
        p.thermal = None;
        p.plp = true;
        let t0 = Instant::now();
        let mut m = NvmeModel::new(&p, t0);
        let (_, bw) = run(&mut m, IoOp::Write, MIB, 32, 400_000, t0, false);
        assert!(
            (bw / 1e6 - p.seq_write_mbps).abs() < p.seq_write_mbps * 0.05,
            "{bw}"
        );
        let f = m.submit(&req(IoOp::Flush, 0, 0), t0);
        assert!(f - t0 < Duration::from_micros(10));
    }

    #[test]
    fn full_drive_has_smaller_cache() {
        let mut p = perf();
        p.thermal = None;
        let slc = p.slc_cache.clone().unwrap();
        let t0 = Instant::now();
        let mut m = NvmeModel::new(&p, t0);
        m.set_utilization(1.0);
        let mut t = t0;
        let n = ((slc.static_gib + 4.0) * 1024.0) as u64;
        for i in 0..n {
            t = m.submit(&req(IoOp::Write, i * MIB as u64, MIB), t);
        }
        // the last few GiB went at post-cache speed
        let tail = m.submit(&req(IoOp::Write, n * MIB as u64, MIB), t) - t;
        assert!(tail.as_secs_f64() > 0.9 * MIB as f64 / (slc.post_cache_mbps * 1e6));
    }

    #[test]
    fn dramless_pays_for_wide_random_reads() {
        let mut p = perf();
        let t0 = Instant::now();
        let mut with_dram = NvmeModel::new(&p, t0);
        p.dram = false;
        let mut dramless = NvmeModel::new(&p, t0);
        let (a, _) = run(&mut with_dram, IoOp::Read, 4096, 1, 5000, t0, true);
        let (b, _) = run(&mut dramless, IoOp::Read, 4096, 1, 5000, t0, true);
        assert!(b < a * 0.8, "dram {a} vs dramless {b}");

        // ...but a small working set fits in the HMB
        let mut dramless = NvmeModel::new(&p, t0);
        let mut t = t0;
        for i in 0..5000u64 {
            t = dramless.submit(&req(IoOp::Read, (i * 7919 % 4096) * 4096, 4096), t);
        }
        let iops = 5000.0 / (t - t0).as_secs_f64();
        assert!(iops > a * 0.95, "{iops} vs {a}");
    }

    #[test]
    fn sustained_load_heats_and_throttles() {
        let p = perf();
        let th = p.thermal.clone().unwrap();
        let t0 = Instant::now();
        let mut m = NvmeModel::new(&p, t0);
        assert_eq!(m.temperature_c(t0), Some(th.idle_c));
        let mut t = t0;
        let mut off = 0u64;
        // ~5 minutes of saturating reads, keeping the pipeline full
        while t - t0 < Duration::from_secs(300) {
            m.submit(&req(IoOp::Read, off % (1 << 40), MIB), t);
            t = m.read_free;
            off += MIB as u64;
        }
        let temp = m.temperature_c(t).unwrap();
        assert!(temp > th.throttle_c - 3.0, "temp {temp}");
        // throttled reads take longer
        let a = m.submit(&req(IoOp::Read, 0, MIB), t + Duration::from_millis(1));
        assert!(a - t > secs(1.5 * MIB as f64 / (p.seq_read_mbps * 1e6)));
        // and it cools down when left alone
        let cool = m.temperature_c(t + Duration::from_secs(600)).unwrap();
        assert!(cool < th.idle_c + 2.0, "cooled to {cool}");
    }
}
