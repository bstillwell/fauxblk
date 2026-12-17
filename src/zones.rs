//! Zone state for host-managed SMR drives.
//!
//! Follows the ZBC/ZAC zone model the block layer expects: sequential write
//! required zones with a write pointer, a few conventional zones at the
//! start, and limits on how many zones can be open or active at once.
//! Errors are negative errnos chosen so the block layer maps them to the
//! matching zone status (e.g. -ETOOMANYREFS -> BLK_STS_ZONE_OPEN_RESOURCE).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::profile::ZonedParams;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ZoneCond {
    NotWp,
    Empty,
    ImplicitOpen,
    ExplicitOpen,
    Closed,
    Full,
    ReadOnly,
    Offline,
}

impl ZoneCond {
    /// Value used in `struct blk_zone`.
    fn blk_cond(self) -> u8 {
        match self {
            ZoneCond::NotWp => 0x0,
            ZoneCond::Empty => 0x1,
            ZoneCond::ImplicitOpen => 0x2,
            ZoneCond::ExplicitOpen => 0x3,
            ZoneCond::Closed => 0x4,
            ZoneCond::ReadOnly => 0xd,
            ZoneCond::Full => 0xe,
            ZoneCond::Offline => 0xf,
        }
    }

    fn is_open(self) -> bool {
        matches!(self, ZoneCond::ImplicitOpen | ZoneCond::ExplicitOpen)
    }

    fn is_active(self) -> bool {
        self.is_open() || self == ZoneCond::Closed
    }
}

#[derive(Debug, Clone, Copy)]
struct Zone {
    cond: ZoneCond,
    /// Write pointer, in bytes from the start of the zone.
    wp: u64,
}

/// What gets persisted: only zones that aren't empty.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ZoneSnapshot {
    pub zones: BTreeMap<u32, (ZoneCond, u64)>,
}

/// Size of `struct blk_zone`.
pub const BLK_ZONE_SIZE: usize = 64;

pub struct ZoneTable {
    zone_bytes: u64,
    conventional: u32,
    max_open: u32,
    max_active: u32,
    zones: Vec<Zone>,
}

const EIO: i32 = -libc::EIO;
const EINVAL: i32 = -libc::EINVAL;
const OPEN_RESOURCE: i32 = -libc::ETOOMANYREFS;
const ACTIVE_RESOURCE: i32 = -libc::EOVERFLOW;

impl ZoneTable {
    pub fn new(p: &ZonedParams, size_bytes: u64) -> ZoneTable {
        let zone_bytes = p.zone_size.bytes();
        let nr = size_bytes.div_ceil(zone_bytes) as u32;
        let conventional = p.conventional_zones.min(nr);
        let zones = (0..nr)
            .map(|i| Zone {
                cond: if i < conventional {
                    ZoneCond::NotWp
                } else {
                    ZoneCond::Empty
                },
                wp: 0,
            })
            .collect();
        ZoneTable {
            zone_bytes,
            conventional,
            max_open: p.max_open_zones,
            max_active: p.max_active_zones,
            zones,
        }
    }

    /// Restore from a snapshot. Open zones come back closed, as they would
    /// after a power cycle.
    pub fn restore(&mut self, snap: &ZoneSnapshot) {
        for (&idx, &(cond, wp)) in &snap.zones {
            if let Some(z) = self.zones.get_mut(idx as usize)
                && idx >= self.conventional
            {
                z.wp = wp.min(self.zone_bytes);
                z.cond = if cond.is_open() {
                    ZoneCond::Closed
                } else {
                    cond
                };
            }
        }
    }

    pub fn snapshot(&self) -> ZoneSnapshot {
        let zones = self
            .zones
            .iter()
            .enumerate()
            .filter(|(_, z)| !matches!(z.cond, ZoneCond::NotWp | ZoneCond::Empty))
            .map(|(i, z)| (i as u32, (z.cond, z.wp)))
            .collect();
        ZoneSnapshot { zones }
    }

    pub fn zone_bytes(&self) -> u64 {
        self.zone_bytes
    }

    pub fn nr_zones(&self) -> u32 {
        self.zones.len() as u32
    }

    pub fn max_open(&self) -> u32 {
        self.max_open
    }

    pub fn max_active(&self) -> u32 {
        self.max_active
    }

    fn index(&self, offset: u64) -> Result<usize, i32> {
        let i = (offset / self.zone_bytes) as usize;
        if i < self.zones.len() {
            Ok(i)
        } else {
            Err(EINVAL)
        }
    }

    fn count(&self, f: impl Fn(ZoneCond) -> bool) -> u32 {
        self.zones.iter().filter(|z| f(z.cond)).count() as u32
    }

    /// Make room for one more open zone, implicitly closing one if that's
    /// allowed. `exclude` is the zone about to be opened.
    fn reserve_open(&mut self, exclude: usize) -> Result<(), i32> {
        if self.max_open == 0 || self.count(ZoneCond::is_open) < self.max_open {
            return Ok(());
        }
        let victim = self
            .zones
            .iter()
            .enumerate()
            .find(|&(i, z)| i != exclude && z.cond == ZoneCond::ImplicitOpen)
            .map(|(i, _)| i);
        match victim {
            Some(i) => {
                self.zones[i].cond = ZoneCond::Closed;
                Ok(())
            }
            None => Err(OPEN_RESOURCE),
        }
    }

    fn reserve_active(&self, idx: usize) -> Result<(), i32> {
        if self.max_active == 0 || self.zones[idx].cond.is_active() {
            return Ok(());
        }
        if self.count(ZoneCond::is_active) >= self.max_active {
            return Err(ACTIVE_RESOURCE);
        }
        Ok(())
    }

    /// Validate a write (or append, where `offset` names the zone) and
    /// advance the write pointer. Returns the byte offset the data goes to.
    pub fn write(&mut self, offset: u64, len: u64, append: bool) -> Result<u64, i32> {
        let idx = self.index(offset)?;
        let zstart = idx as u64 * self.zone_bytes;
        if len == 0 {
            return Err(EINVAL);
        }
        if idx < self.conventional as usize {
            if append || offset + len > zstart + self.zone_bytes {
                return Err(EIO);
            }
            return Ok(offset);
        }
        let z = self.zones[idx];
        match z.cond {
            ZoneCond::Full | ZoneCond::ReadOnly | ZoneCond::Offline => return Err(EIO),
            _ => {}
        }
        let at = if append { zstart + z.wp } else { offset };
        if at != zstart + z.wp || z.wp + len > self.zone_bytes {
            return Err(EIO);
        }
        if !z.cond.is_open() {
            self.reserve_active(idx)?;
            self.reserve_open(idx)?;
            self.zones[idx].cond = ZoneCond::ImplicitOpen;
        }
        let z = &mut self.zones[idx];
        z.wp += len;
        if z.wp == self.zone_bytes {
            z.cond = ZoneCond::Full;
        }
        Ok(at)
    }

    fn seq_zone(&self, offset: u64) -> Result<usize, i32> {
        let idx = self.index(offset)?;
        if idx < self.conventional as usize {
            return Err(EIO);
        }
        Ok(idx)
    }

    pub fn open(&mut self, offset: u64) -> Result<(), i32> {
        let idx = self.seq_zone(offset)?;
        match self.zones[idx].cond {
            ZoneCond::ExplicitOpen | ZoneCond::Full => Ok(()),
            ZoneCond::ImplicitOpen => {
                self.zones[idx].cond = ZoneCond::ExplicitOpen;
                Ok(())
            }
            ZoneCond::Empty | ZoneCond::Closed => {
                self.reserve_active(idx)?;
                // Explicit opens never evict another explicitly opened zone.
                self.reserve_open(idx)?;
                self.zones[idx].cond = ZoneCond::ExplicitOpen;
                Ok(())
            }
            _ => Err(EIO),
        }
    }

    pub fn close(&mut self, offset: u64) -> Result<(), i32> {
        let idx = self.seq_zone(offset)?;
        let z = &mut self.zones[idx];
        match z.cond {
            ZoneCond::ImplicitOpen | ZoneCond::ExplicitOpen => {
                z.cond = if z.wp == 0 {
                    ZoneCond::Empty
                } else {
                    ZoneCond::Closed
                };
                Ok(())
            }
            ZoneCond::Empty | ZoneCond::Closed | ZoneCond::Full => Ok(()),
            _ => Err(EIO),
        }
    }

    pub fn finish(&mut self, offset: u64) -> Result<(), i32> {
        let idx = self.seq_zone(offset)?;
        let z = &mut self.zones[idx];
        match z.cond {
            ZoneCond::ReadOnly | ZoneCond::Offline => Err(EIO),
            _ => {
                z.cond = ZoneCond::Full;
                z.wp = self.zone_bytes;
                Ok(())
            }
        }
    }

    /// Reset one zone. Returns the byte range whose data should be dropped,
    /// which the caller does after the zone is already empty.
    pub fn reset(&mut self, offset: u64) -> Result<Option<(u64, u64)>, i32> {
        let idx = self.seq_zone(offset)?;
        let z = &mut self.zones[idx];
        match z.cond {
            ZoneCond::ReadOnly | ZoneCond::Offline => Err(EIO),
            _ => {
                let written = z.wp;
                z.cond = ZoneCond::Empty;
                z.wp = 0;
                Ok((written > 0).then(|| (idx as u64 * self.zone_bytes, written)))
            }
        }
    }

    /// Reset every sequential zone, returning the ranges to drop: one per
    /// zone that holds data. As with [`Self::reset`], the caller drops
    /// them after the zones are already empty; the zone reset handling in
    /// `drive.rs` explains what that means for writes racing it.
    pub fn reset_all(&mut self) -> Vec<(u64, u64)> {
        let mut ranges = Vec::new();
        for idx in self.conventional as usize..self.zones.len() {
            if let Ok(Some(r)) = self.reset(idx as u64 * self.zone_bytes) {
                ranges.push(r);
            }
        }
        ranges
    }

    /// Fill `out` with `struct blk_zone` records starting at the zone
    /// containing `offset`. Returns how many were written; anything after
    /// that in `out` is zeroed so the kernel sees the end of the list.
    pub fn report(&self, offset: u64, out: &mut [u8]) -> usize {
        out.fill(0);
        let Ok(first) = self.index(offset) else {
            return 0;
        };
        let zsec = self.zone_bytes >> 9;
        let mut n = 0;
        for (i, z) in self.zones.iter().enumerate().skip(first) {
            let Some(rec) = out.get_mut(n * BLK_ZONE_SIZE..(n + 1) * BLK_ZONE_SIZE) else {
                break;
            };
            let start = i as u64 * zsec;
            let wp = match z.cond {
                ZoneCond::NotWp | ZoneCond::Full => start + zsec,
                _ => start + (z.wp >> 9),
            };
            rec[0..8].copy_from_slice(&start.to_ne_bytes());
            rec[8..16].copy_from_slice(&zsec.to_ne_bytes());
            rec[16..24].copy_from_slice(&wp.to_ne_bytes());
            rec[24] = if z.cond == ZoneCond::NotWp { 1 } else { 2 };
            rec[25] = z.cond.blk_cond();
            rec[32..40].copy_from_slice(&zsec.to_ne_bytes());
            n += 1;
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::size::Capacity;

    const Z: u64 = 1 << 20;

    fn table(open: u32, active: u32) -> ZoneTable {
        let p = ZonedParams {
            zone_size: Capacity(Z),
            conventional_zones: 2,
            max_open_zones: open,
            max_active_zones: active,
        };
        ZoneTable::new(&p, 16 * Z)
    }

    #[test]
    fn sequential_writes_follow_the_pointer() {
        let mut t = table(4, 0);
        assert_eq!(t.write(2 * Z, 4096, false), Ok(2 * Z));
        assert_eq!(t.write(2 * Z + 4096, 4096, false), Ok(2 * Z + 4096));
        // rewinding or skipping ahead is not allowed
        assert_eq!(t.write(2 * Z, 4096, false), Err(EIO));
        assert_eq!(t.write(2 * Z + 65536, 4096, false), Err(EIO));
        // conventional zones take anything
        assert_eq!(t.write(Z / 2, 4096, false), Ok(Z / 2));
        assert_eq!(t.write(0, 4096, false), Ok(0));
    }

    #[test]
    fn append_returns_where_data_went_and_fills_zone() {
        let mut t = table(4, 0);
        assert_eq!(t.write(3 * Z, Z / 2, true), Ok(3 * Z));
        assert_eq!(t.write(3 * Z, Z / 2, true), Ok(3 * Z + Z / 2));
        assert_eq!(t.zones[3].cond, ZoneCond::Full);
        assert_eq!(t.write(3 * Z, 4096, true), Err(EIO));
        // can't cross into the next zone
        assert_eq!(t.write(4 * Z, Z + 4096, false), Err(EIO));
    }

    #[test]
    fn implicit_opens_evict_each_other_but_not_explicit() {
        let mut t = table(2, 0);
        t.open(2 * Z).unwrap();
        t.write(3 * Z, 4096, false).unwrap();
        // opening a third implicitly closes zone 3
        t.write(4 * Z, 4096, false).unwrap();
        assert_eq!(t.zones[3].cond, ZoneCond::Closed);
        assert_eq!(t.zones[2].cond, ZoneCond::ExplicitOpen);
        // two explicit opens use up every slot
        t.open(5 * Z).unwrap();
        assert_eq!(t.zones[4].cond, ZoneCond::Closed);
        assert_eq!(t.write(6 * Z, 4096, false), Err(OPEN_RESOURCE));
        assert_eq!(t.open(6 * Z), Err(OPEN_RESOURCE));
        t.close(2 * Z).unwrap();
        assert_eq!(t.zones[2].cond, ZoneCond::Empty);
        t.write(6 * Z, 4096, false).unwrap();
    }

    #[test]
    fn active_limit_counts_closed_zones() {
        let mut t = table(0, 2);
        t.write(2 * Z, 4096, false).unwrap();
        t.write(3 * Z, 4096, false).unwrap();
        t.close(2 * Z).unwrap();
        assert_eq!(t.write(4 * Z, 4096, false), Err(ACTIVE_RESOURCE));
        t.finish(2 * Z).unwrap();
        t.write(4 * Z, 4096, false).unwrap();
    }

    #[test]
    fn reset_and_reset_all() {
        let mut t = table(8, 0);
        t.write(2 * Z, 8192, false).unwrap();
        t.write(5 * Z, 4096, false).unwrap();
        assert_eq!(t.reset(2 * Z), Ok(Some((2 * Z, 8192))));
        assert_eq!(t.reset(2 * Z), Ok(None));
        assert_eq!(t.write(2 * Z, 4096, false), Ok(2 * Z));
        assert_eq!(t.reset(0), Err(EIO));
        let r = t.reset_all();
        assert_eq!(r, vec![(2 * Z, 4096), (5 * Z, 4096)]);
        assert!(t.zones[2..].iter().all(|z| z.cond == ZoneCond::Empty));
    }

    #[test]
    fn snapshot_restores_open_zones_as_closed() {
        let mut t = table(8, 0);
        t.write(2 * Z, 4096, false).unwrap();
        t.finish(3 * Z).unwrap();
        let snap = t.snapshot();
        assert_eq!(snap.zones.len(), 2);
        let mut back = table(8, 0);
        back.restore(&snap);
        assert_eq!(back.zones[2].cond, ZoneCond::Closed);
        assert_eq!(back.zones[2].wp, 4096);
        assert_eq!(back.zones[3].cond, ZoneCond::Full);
        assert_eq!(back.write(2 * Z + 4096, 4096, false), Ok(2 * Z + 4096));
    }

    #[test]
    fn report_layout() {
        let mut t = table(8, 0);
        t.write(2 * Z, 4096, false).unwrap();
        let mut buf = vec![0xffu8; BLK_ZONE_SIZE * 20];
        assert_eq!(t.report(Z, &mut buf), 15);
        let rec = |i: usize| &buf[i * BLK_ZONE_SIZE..(i + 1) * BLK_ZONE_SIZE];
        let u64_at = |r: &[u8], o: usize| u64::from_ne_bytes(r[o..o + 8].try_into().unwrap());
        // first record is zone 1, conventional
        assert_eq!(u64_at(rec(0), 0), Z >> 9);
        assert_eq!(rec(0)[24], 1);
        assert_eq!(rec(0)[25], 0);
        // zone 2 is implicitly open with wp 8 sectors in
        assert_eq!(u64_at(rec(1), 16), ((2 * Z) >> 9) + 8);
        assert_eq!(rec(1)[24], 2);
        assert_eq!(rec(1)[25], 2);
        assert_eq!(u64_at(rec(1), 32), Z >> 9);
        // past the last zone it's all zeroes
        assert!(rec(15).iter().all(|&b| b == 0));
    }
}
