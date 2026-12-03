//! Hard drive timing.
//!
//! Zoned bit recording means every track holds data at roughly the same
//! linear density, so outer tracks hold more and pass under the head faster.
//! With the transfer rate proportional to radius and capacity growing with
//! the area swept, an LBA fraction `f` sits at normalised radius
//! `r = sqrt(1 - f(1 - k²))` where `k = inner/outer` rate.
//!
//! On top of that: a seek curve fitted to the datasheet's track-to-track,
//! average and full-stroke times, rotational latency from where the platter
//! actually is, a read-ahead buffer that lets sequential reads stream at
//! media speed, a write-back cache, and a crude NCQ benefit at queue depth.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::{Inflight, MediaModel, secs};
use crate::drive::{IoOp, IoReq};
use crate::profile::HddPerf;

/// SATA 6Gb/s after 8b/10b and protocol overhead.
const IFACE_BYTES_PER_SEC: f64 = 550e6;
/// Firmware command processing.
const CMD_OVERHEAD: f64 = 30e-6;
/// Extra settle time for writes, which need tighter tracking than reads.
const WRITE_SETTLE: f64 = 0.4e-3;

pub struct HddModel {
    size: f64,
    outer_rate: f64,
    k: f64,
    rps: f64,
    tracks: f64,
    t2t: f64,
    seek_a: f64,
    seek_b: f64,
    write_cache: bool,
    cache_bytes: u64,
    readahead: u64,
    epoch: Instant,

    /// When the actuator finishes everything it has been given.
    media_free: Instant,
    /// Stroke position (0 = outer, 1 = inner) after the last media op.
    head_x: f64,
    prefetch: Option<Prefetch>,
    /// Dirty data in the write cache: when each chunk reaches the platter.
    dirty: VecDeque<(Instant, u64)>,
    dirty_bytes: u64,
    inflight: Inflight,
}

/// Read-ahead state: after a read the drive keeps streaming data into its
/// buffer from `anchor` onwards until something else needs the head.
#[derive(Clone, Copy)]
struct Prefetch {
    /// Start of the data still held in the buffer.
    seg_start: u64,
    /// Media position `anchor` was reached at time `anchor_t`.
    anchor: u64,
    anchor_t: Instant,
    /// How far the host has read; the buffer only runs so far ahead of it.
    consumed: u64,
}

impl HddModel {
    pub fn new(p: &HddPerf, size_bytes: u64, epoch: Instant) -> HddModel {
        let outer_rate = p.outer_mbps * 1e6;
        let k = (p.inner_mbps / p.outer_mbps).clamp(0.05, 1.0);
        let rps = p.rpm as f64 / 60.0;
        let size = size_bytes as f64;
        let outer_track = outer_rate / rps;
        let tracks = (2.0 * size / (outer_track * (1.0 + k))).max(1.0);

        // seek(d) = t2t + a*sqrt(d) + b*d, with seek(1) = full stroke and the
        // mean over random start/end points (E[sqrt d] = 8/15, E[d] = 1/3)
        // equal to the datasheet average.
        let t2t = p.track_to_track_ms / 1e3;
        let full = p.full_stroke_ms / 1e3 - t2t;
        let avg = p.avg_seek_ms / 1e3 - t2t;
        let seek_a = (5.0 * (avg - full / 3.0)).clamp(0.0, full);
        let seek_b = full - seek_a;

        let cache_bytes = p.cache_mib as u64 * (1 << 20);
        HddModel {
            size,
            outer_rate,
            k,
            rps,
            tracks,
            t2t,
            seek_a,
            seek_b,
            write_cache: p.write_cache,
            cache_bytes,
            readahead: (cache_bytes / 4).max(1 << 20),
            epoch,
            media_free: epoch,
            head_x: 0.0,
            prefetch: None,
            dirty: VecDeque::new(),
            dirty_bytes: 0,
            inflight: Inflight::default(),
        }
    }

    fn radius(&self, offset: u64) -> f64 {
        let f = (offset as f64 / self.size).clamp(0.0, 1.0);
        (1.0 - f * (1.0 - self.k * self.k)).sqrt()
    }

    /// Sustained media transfer rate at a byte offset, bytes/sec.
    pub fn rate_at(&self, offset: u64) -> f64 {
        self.outer_rate * self.radius(offset)
    }

    /// Stroke position of a byte offset, 0 at the outer edge, 1 inner.
    fn stroke(&self, offset: u64) -> f64 {
        if self.k >= 1.0 {
            return (offset as f64 / self.size).clamp(0.0, 1.0);
        }
        (1.0 - self.radius(offset)) / (1.0 - self.k)
    }

    /// Time for `len` bytes from `offset` to pass under the head. Derived
    /// from track position rather than a single rate so the platter angle
    /// at the end lines up exactly with the start of the next sector.
    fn transfer_time(&self, offset: u64, len: u64) -> f64 {
        let turns = (self.stroke(offset + len) - self.stroke(offset)) * self.tracks;
        turns / self.rps
    }

    fn seek_time(&self, from_x: f64, to_x: f64) -> f64 {
        let d = (to_x - from_x).abs();
        if d * self.tracks < 1.0 {
            return 0.0;
        }
        self.t2t + self.seek_a * d.sqrt() + self.seek_b * d
    }

    /// How long until `offset` comes round under the head, from time `t`.
    fn rotational_wait(&self, offset: u64, t: Instant) -> f64 {
        let target = (self.stroke(offset) * self.tracks).fract();
        let now = (t.saturating_duration_since(self.epoch).as_secs_f64() * self.rps).fract();
        let mut frac = target - now;
        // A hair behind means float rounding on a contiguous transfer, not a
        // missed revolution.
        if frac < -1e-6 {
            frac += 1.0;
        }
        frac.max(0.0) / self.rps
    }

    fn ncq_factor(qd: usize) -> f64 {
        // With more commands queued the drive can pick the one that's
        // cheapest to reach next. Roughly 3x the random IOPS at QD32.
        1.0 / (1.0 + 0.4 * (qd as f64).log2())
    }

    /// Schedule a media access and return when it finishes.
    fn media_access(
        &mut self,
        offset: u64,
        len: u64,
        write: bool,
        ready: Instant,
        qd: usize,
    ) -> Instant {
        let start = ready.max(self.media_free);
        let to_x = self.stroke(offset);
        let seek = self.seek_time(self.head_x, to_x);
        let settle = if write && seek > 0.0 {
            WRITE_SETTLE
        } else {
            0.0
        };
        let after_seek = start + secs(seek + settle);
        let rot = self.rotational_wait(offset, after_seek);
        let positioning = if qd > 1 {
            (seek + settle + rot) * Self::ncq_factor(qd)
        } else {
            seek + settle + rot
        };
        let done = start + secs(positioning + self.transfer_time(offset, len));
        self.media_free = done;
        self.head_x = self.stroke(offset + len);
        done
    }

    /// Keep the actuator busy for `extra` beyond whatever it's doing.
    pub fn occupy(&mut self, now: Instant, extra: Duration) {
        self.media_free = self.media_free.max(now) + extra;
        self.prefetch = None;
    }

    /// When the actuator runs out of queued work.
    pub fn media_free(&self) -> Instant {
        self.media_free
    }

    fn read(&mut self, req: &IoReq, now: Instant, qd: usize) -> Instant {
        let off = req.offset;
        let len = req.len as u64;
        let end = off + len;
        let host_xfer = secs(len as f64 / IFACE_BYTES_PER_SEC + CMD_OVERHEAD);

        if let Some(pf) = self.prefetch
            && off >= pf.seg_start
            && end <= pf.consumed + self.readahead
            && off <= pf.anchor.max(pf.consumed)
        {
            // Sequential (or re-read) hit in the read-ahead stream. The data
            // is ready when the media stream reaches `end`.
            let avail = if end <= pf.anchor {
                pf.anchor_t
            } else {
                pf.anchor_t + secs(self.transfer_time(pf.anchor, end - pf.anchor))
            };
            let done = (now + host_xfer).max(avail + secs(CMD_OVERHEAD));
            let mut pf = pf;
            pf.consumed = pf.consumed.max(end);
            if end > pf.anchor {
                pf.anchor = end;
                pf.anchor_t = avail;
                self.media_free = self.media_free.max(avail);
                self.head_x = self.stroke(end);
            }
            if pf.consumed - pf.seg_start > self.readahead {
                pf.seg_start = pf.consumed - self.readahead;
            }
            self.prefetch = Some(pf);
            return done;
        }

        let media_done = self.media_access(off, len, false, now + secs(CMD_OVERHEAD), qd);
        self.prefetch = Some(Prefetch {
            seg_start: off,
            anchor: end,
            anchor_t: media_done,
            consumed: end,
        });
        media_done + secs(CMD_OVERHEAD)
    }

    fn write(&mut self, req: &IoReq, now: Instant, qd: usize) -> Instant {
        let len = req.len as u64;
        let host_xfer = secs(len as f64 / IFACE_BYTES_PER_SEC + CMD_OVERHEAD);
        let in_cache = now + host_xfer;
        // Anything else needing the head kills read-ahead.
        self.prefetch = None;
        let media_done = self.media_access(req.offset, len, true, in_cache, qd);

        if !self.write_cache || req.fua {
            return media_done + secs(CMD_OVERHEAD);
        }

        // Write-back: ack once the data is in the buffer, provided there is
        // room. If not, wait for enough to drain to the platter.
        // Media work is serialised, so chunks reach the platter in order.
        while let Some(&(t, b)) = self.dirty.front()
            && t <= now
        {
            self.dirty.pop_front();
            self.dirty_bytes -= b;
        }
        let used = self.dirty_bytes;
        let mut ack = in_cache;
        if used + len > self.cache_bytes {
            let mut need = used + len - self.cache_bytes;
            for &(t, b) in &self.dirty {
                ack = ack.max(t);
                if b >= need {
                    break;
                }
                need -= b;
            }
        }
        self.dirty.push_back((media_done, len));
        self.dirty_bytes += len;
        ack
    }
}

impl MediaModel for HddModel {
    fn submit(&mut self, req: &IoReq, now: Instant) -> Instant {
        let qd = self.inflight.depth(now);
        let done = match req.op {
            IoOp::Read => self.read(req, now, qd),
            IoOp::Write => self.write(req, now, qd),
            IoOp::Flush => {
                let d = now.max(self.media_free) + secs(CMD_OVERHEAD);
                self.dirty.clear();
                self.dirty_bytes = 0;
                d
            }
            // Zone appends arrive here already turned into writes.
            IoOp::ZoneAppend => self.write(req, now, qd),
            // Zone management only touches metadata.
            IoOp::ZoneOpen | IoOp::ZoneClose | IoOp::ZoneFinish => now + Duration::from_micros(200),
            IoOp::ZoneReset | IoOp::ZoneResetAll => now + Duration::from_millis(1),
            // Not advertised for HDDs; nothing touches the media.
            IoOp::Discard | IoOp::WriteZeroes => now + Duration::from_micros(30),
        };
        self.inflight.push(done);
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::Profile;
    use rand::{Rng, SeedableRng};

    const MIB: u32 = 1 << 20;

    fn model() -> (HddModel, HddPerf, u64, Instant) {
        let p = Profile::find("generic-hdd").unwrap();
        let h = p.hdd.clone().unwrap();
        let size = p.geometry.size_bytes();
        let t0 = Instant::now();
        (HddModel::new(&h, size, t0), h, size, t0)
    }

    fn req(op: IoOp, offset: u64, len: u32) -> IoReq {
        IoReq {
            op,
            offset,
            len,
            fua: false,
        }
    }

    /// Issue `n` back-to-back requests at QD1, returning MB/s.
    fn seq_throughput(m: &mut HddModel, op: IoOp, start: u64, n: u32, t: &mut Instant) -> f64 {
        let t_start = *t;
        let mut off = start;
        for _ in 0..n {
            *t = m.submit(&req(op, off, MIB), *t) + Duration::from_micros(10);
            off += MIB as u64;
        }
        if op == IoOp::Write {
            *t = m.submit(&req(IoOp::Flush, 0, 0), *t);
        }
        (n as f64 * MIB as f64) / (*t - t_start).as_secs_f64() / 1e6
    }

    #[test]
    fn rate_falls_from_outer_to_inner() {
        let (m, h, size, _) = model();
        assert!((m.rate_at(0) / 1e6 - h.outer_mbps).abs() < 0.01);
        assert!((m.rate_at(size) / 1e6 - h.inner_mbps).abs() < 0.01);
        let mut last = f64::MAX;
        for i in 0..=100 {
            let r = m.rate_at(size / 100 * i);
            assert!(r < last);
            last = r;
        }
        // Half the capacity sits in the outer ~third of the stroke, so the
        // midpoint rate is well above the average of outer and inner.
        assert!(m.rate_at(size / 2) / 1e6 > (h.outer_mbps + h.inner_mbps) / 2.0);
    }

    #[test]
    fn sequential_reads_stream_at_media_rate() {
        let (mut m, h, size, t0) = model();
        let mut t = t0;
        let outer = seq_throughput(&mut m, IoOp::Read, 0, 200, &mut t);
        let inner = seq_throughput(&mut m, IoOp::Read, size - 300 * MIB as u64, 200, &mut t);
        assert!(
            outer > h.outer_mbps * 0.95 && outer <= h.outer_mbps * 1.01,
            "outer {outer}"
        );
        assert!(
            inner > h.inner_mbps * 0.95 && inner <= h.inner_mbps * 1.05,
            "inner {inner}"
        );
    }

    #[test]
    fn sequential_writes_stream_with_cache() {
        let (mut m, h, _, t0) = model();
        let mut t = t0;
        let w = seq_throughput(&mut m, IoOp::Write, 0, 1000, &mut t);
        assert!(
            w > h.outer_mbps * 0.9 && w <= h.outer_mbps * 1.01,
            "write {w}"
        );
    }

    #[test]
    fn random_reads_cost_a_seek_and_half_a_turn() {
        let (mut m, h, size, t0) = model();
        let mut rng = rand::rngs::StdRng::seed_from_u64(1);
        let mut t = t0;
        let n = 2000;
        for _ in 0..n {
            let off = rng.random_range(0..size / 4096) * 4096;
            t = m.submit(&req(IoOp::Read, off, 4096), t);
        }
        let avg_ms = (t - t0).as_secs_f64() * 1e3 / n as f64;
        let half_turn = 30_000.0 / h.rpm as f64;
        let expect = h.avg_seek_ms + half_turn;
        assert!(
            (avg_ms - expect).abs() < expect * 0.15,
            "avg {avg_ms}ms, expected ~{expect}"
        );
    }

    #[test]
    fn queue_depth_helps_random_iops() {
        let (mut m, _, size, t0) = model();
        let mut rng = rand::rngs::StdRng::seed_from_u64(2);
        // keep 32 outstanding: submit a batch at once, then one per completion
        let mut done: Vec<Instant> = (0..32)
            .map(|_| {
                m.submit(
                    &req(IoOp::Read, rng.random_range(0..size / 4096) * 4096, 4096),
                    t0,
                )
            })
            .collect();
        let n = 2000;
        for _ in 0..n {
            done.sort();
            let t = done.remove(0);
            done.push(m.submit(
                &req(IoOp::Read, rng.random_range(0..size / 4096) * 4096, 4096),
                t,
            ));
        }
        let end = *done.iter().max().unwrap();
        let iops = (n + 32) as f64 / (end - t0).as_secs_f64();
        assert!(iops > 180.0 && iops < 400.0, "qd32 iops {iops}");
    }

    #[test]
    fn write_cache_acks_fast_until_full() {
        let (mut m, h, size, t0) = model();
        let mut rng = rand::rngs::StdRng::seed_from_u64(3);
        let first = m.submit(&req(IoOp::Write, 12345 * 4096, 4096), t0);
        assert!(first - t0 < Duration::from_micros(100));

        // Random 1MiB writes: the media can't keep up, so once the cache
        // fills, acks slow to the destage rate.
        let mut t = t0;
        let n = (h.cache_mib * 4) as usize;
        for _ in 0..n {
            t = m.submit(
                &req(
                    IoOp::Write,
                    rng.random_range(0..size / MIB as u64) * MIB as u64,
                    MIB,
                ),
                t,
            );
        }
        let per_write = (t - t0).as_secs_f64() / n as f64;
        assert!(
            per_write > 0.008,
            "per write {per_write}s, cache never filled?"
        );

        let flushed = m.submit(&req(IoOp::Flush, 0, 0), t);
        assert!(flushed > t);
    }

    #[test]
    fn write_through_pays_for_rotation() {
        let (_, mut h, size, t0) = model();
        h.write_cache = false;
        let mut m = HddModel::new(&h, size, t0);
        // QD1 sequential 4k writes with a little host think time each miss
        // the next sector and wait most of a revolution.
        let mut t = t0;
        for i in 0..100u64 {
            t = m.submit(&req(IoOp::Write, i * 4096, 4096), t) + Duration::from_micros(50);
        }
        let per_ms = (t - t0).as_secs_f64() * 1e3 / 100.0;
        assert!(per_ms > 6.0, "per write {per_ms}ms");
    }

    #[test]
    fn fua_waits_for_media() {
        let (mut m, _, _, t0) = model();
        let mut r = req(IoOp::Write, 1 << 30, 4096);
        r.fua = true;
        let done = m.submit(&r, t0);
        assert!(done - t0 > Duration::from_millis(1));
    }
}
