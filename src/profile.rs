//! Drive profiles.
//!
//! A profile describes one drive model: what it reports about itself
//! (identity), how big it is and how it lays out sectors (geometry), and the
//! numbers the performance model uses. Profiles ship as TOML files under
//! `profiles/` and are compiled into the binary; users can also point at their
//! own file.

use std::fmt;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::size::{Capacity, idema_lba_count};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DriveClass {
    /// Conventional (CMR or device-managed SMR) SATA hard drive.
    Hdd,
    /// Host-managed SMR SATA hard drive.
    SmrHm,
    /// NVMe SSD.
    Nvme,
}

impl DriveClass {
    pub fn is_rotational(self) -> bool {
        matches!(self, DriveClass::Hdd | DriveClass::SmrHm)
    }
}

impl fmt::Display for DriveClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DriveClass::Hdd => "hdd",
            DriveClass::SmrHm => "smr-hm",
            DriveClass::Nvme => "nvme",
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub name: String,
    pub class: DriveClass,
    #[serde(default)]
    pub description: String,
    pub identity: Identity,
    pub geometry: Geometry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hdd: Option<HddPerf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zoned: Option<ZonedParams>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nvme: Option<NvmePerf>,
    #[serde(default)]
    pub health: Health,
}

/// How the drive copes with media errors.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Health {
    /// Spare sectors available for reallocation.
    pub spare_sectors: u64,
    /// How long the drive retries an unreadable sector before giving up.
    /// NAS and enterprise drives cap this (ERC/TLER, typically 7s); desktop
    /// drives can keep at it much longer.
    pub error_recovery_ms: u64,
    /// Extra time to read a marginal sector that eventually succeeds.
    pub marginal_read_ms: u64,
    /// Rated write endurance in TB written (SSDs), for wear reporting.
    pub endurance_tbw: f64,
}

impl Default for Health {
    fn default() -> Self {
        Health {
            spare_sectors: 4096,
            error_recovery_ms: 7000,
            marginal_read_ms: 150,
            endurance_tbw: 0.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub vendor: String,
    pub model: String,
    #[serde(default)]
    pub family: String,
    pub firmware: String,
    /// Generated serials start with this and are padded out to `serial_len`
    /// with random alphanumerics.
    #[serde(default)]
    pub serial_prefix: String,
    #[serde(default = "default_serial_len")]
    pub serial_len: usize,
    /// IEEE OUI used for the WWN (SATA) or EUI-64/NGUID (NVMe).
    #[serde(default)]
    pub oui: u32,
    #[serde(default)]
    pub pci_vendor_id: u16,
    #[serde(default)]
    pub pci_subsys_vendor_id: u16,
}

fn default_serial_len() -> usize {
    8
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Geometry {
    pub capacity: Capacity,
    /// Pin an exact sector count instead of deriving it from IDEMA.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sectors: Option<u64>,
    #[serde(default = "default_lbs")]
    pub logical_block_size: u32,
    #[serde(default = "default_pbs")]
    pub physical_block_size: u32,
}

fn default_lbs() -> u32 {
    512
}

fn default_pbs() -> u32 {
    4096
}

impl Geometry {
    pub fn sectors(&self) -> u64 {
        self.sectors
            .unwrap_or_else(|| idema_lba_count(self.capacity, self.logical_block_size))
    }

    pub fn size_bytes(&self) -> u64 {
        self.sectors() * self.logical_block_size as u64
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HddPerf {
    pub rpm: u32,
    /// Sustained transfer rate at the outer diameter, MB/s.
    pub outer_mbps: f64,
    /// Sustained transfer rate at the inner diameter, MB/s.
    pub inner_mbps: f64,
    pub track_to_track_ms: f64,
    pub avg_seek_ms: f64,
    pub full_stroke_ms: f64,
    #[serde(default = "default_cache_mib")]
    pub cache_mib: u32,
    #[serde(default = "default_true")]
    pub write_cache: bool,
    /// Device-managed SMR: a persistent CMR cache in front of shingled
    /// bands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_cache: Option<MediaCache>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaCache {
    pub size_gib: f64,
    /// Shingled band size: the unit the drive rewrites when cleaning.
    #[serde(default = "default_band_mib")]
    pub band_mib: u32,
    /// How fast the drive cleans the cache back into bands while idle.
    #[serde(default = "default_clean_mbps")]
    pub clean_mbps: f64,
}

fn default_band_mib() -> u32 {
    30
}

fn default_clean_mbps() -> f64 {
    20.0
}

fn default_cache_mib() -> u32 {
    256
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ZonedParams {
    pub zone_size: Capacity,
    #[serde(default)]
    pub conventional_zones: u32,
    #[serde(default = "default_max_open")]
    pub max_open_zones: u32,
    #[serde(default)]
    pub max_active_zones: u32,
}

fn default_max_open() -> u32 {
    128
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NvmePerf {
    /// QD1 4k random read latency, microseconds.
    pub read_latency_us: f64,
    /// QD1 4k random write latency, microseconds.
    pub write_latency_us: f64,
    pub seq_read_mbps: f64,
    pub seq_write_mbps: f64,
    pub rand_read_iops: u64,
    pub rand_write_iops: u64,
    #[serde(default = "default_true")]
    pub dram: bool,
    /// Power loss protection. Enterprise drives have it; it means no
    /// volatile write cache and flushes are free.
    #[serde(default)]
    pub plp: bool,
    /// Host memory buffer for DRAM-less drives, which caches the mapping
    /// table for roughly 1GiB of LBA space per MiB.
    #[serde(default = "default_hmb_mib")]
    pub hmb_mib: u32,
    /// Consumer drives write into an SLC cache and fall off a cliff once
    /// it's full. Enterprise drives leave this out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slc_cache: Option<SlcCache>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thermal: Option<Thermal>,
}

fn default_hmb_mib() -> u32 {
    64
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlcCache {
    /// Cache that's always there, even with the drive full.
    pub static_gib: f64,
    /// Total cache when the drive is empty; shrinks linearly as it fills.
    pub dynamic_gib: f64,
    /// Sequential write speed once the cache is exhausted, MB/s.
    pub post_cache_mbps: f64,
    /// How fast the drive folds the cache back to TLC/QLC when idle, MB/s.
    pub recovery_mbps: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Thermal {
    pub idle_c: f64,
    /// Temperature the drive would settle at under sustained full load.
    pub load_c: f64,
    /// Throttling kicks in here and releases a few degrees lower.
    pub throttle_c: f64,
    /// Fraction of normal throughput while throttled.
    #[serde(default = "default_throttle_factor")]
    pub throttle_factor: f64,
    /// Thermal time constant, seconds.
    #[serde(default = "default_tau")]
    pub tau_secs: f64,
    /// Warning and critical composite temperature thresholds.
    pub warning_c: f64,
    pub critical_c: f64,
}

fn default_throttle_factor() -> f64 {
    0.5
}

fn default_tau() -> f64 {
    30.0
}

impl Profile {
    pub fn from_toml(s: &str) -> Result<Profile> {
        let p: Profile = toml::from_str(s)?;
        p.validate()?;
        Ok(p)
    }

    pub fn load_file(path: &Path) -> Result<Profile> {
        let s = std::fs::read_to_string(path)
            .with_context(|| format!("reading profile {}", path.display()))?;
        Self::from_toml(&s).with_context(|| format!("parsing profile {}", path.display()))
    }

    /// Look up a profile by builtin name, falling back to treating the
    /// argument as a path.
    pub fn find(name_or_path: &str) -> Result<Profile> {
        if let Some(p) = builtin().into_iter().find(|p| p.name == name_or_path) {
            return Ok(p);
        }
        let path = Path::new(name_or_path);
        if path.exists() {
            return Self::load_file(path);
        }
        bail!("no such profile '{name_or_path}' (see `fauxblk profiles list`)")
    }

    pub fn validate(&self) -> Result<()> {
        let g = &self.geometry;
        if !matches!(g.logical_block_size, 512 | 4096) {
            bail!("logical_block_size must be 512 or 4096");
        }
        if g.physical_block_size < g.logical_block_size || !g.physical_block_size.is_power_of_two()
        {
            bail!("physical_block_size must be a power of two >= logical_block_size");
        }
        match self.class {
            DriveClass::Hdd | DriveClass::SmrHm => {
                let Some(h) = &self.hdd else {
                    bail!("{} profile needs an [hdd] section", self.class)
                };
                if h.inner_mbps <= 0.0 || h.outer_mbps < h.inner_mbps {
                    bail!("hdd.outer_mbps must be >= inner_mbps > 0");
                }
                if h.rpm == 0 {
                    bail!("hdd.rpm must be non-zero");
                }
                if self.nvme.is_some() {
                    bail!("[nvme] section in a {} profile", self.class);
                }
            }
            DriveClass::Nvme => {
                let Some(n) = &self.nvme else {
                    bail!("nvme profile needs an [nvme] section")
                };
                if n.read_latency_us <= 0.0
                    || n.write_latency_us <= 0.0
                    || n.seq_read_mbps <= 0.0
                    || n.seq_write_mbps <= 0.0
                    || n.rand_read_iops == 0
                    || n.rand_write_iops == 0
                {
                    bail!("nvme latency, bandwidth and IOPS figures must be positive");
                }
                if let Some(c) = &n.slc_cache
                    && (c.dynamic_gib < c.static_gib || c.post_cache_mbps <= 0.0)
                {
                    bail!("nvme.slc_cache needs dynamic_gib >= static_gib and a post-cache speed");
                }
                if let Some(t) = &n.thermal
                    && !(t.idle_c < t.throttle_c && t.throttle_factor > 0.0 && t.tau_secs > 0.0)
                {
                    bail!("nvme.thermal needs idle_c < throttle_c and positive factor/tau");
                }
                if self.hdd.is_some() || self.zoned.is_some() {
                    bail!("nvme profile can't have [hdd] or [zoned] sections");
                }
            }
        }
        if self.class == DriveClass::SmrHm {
            let Some(z) = &self.zoned else {
                bail!("smr-hm profile needs a [zoned] section")
            };
            let zs = z.zone_size.bytes();
            if zs == 0 || zs % g.physical_block_size as u64 != 0 || !zs.is_power_of_two() {
                bail!("zoned.zone_size must be a power of two multiple of the block size");
            }
            let nr = g.size_bytes() / zs;
            if z.conventional_zones as u64 >= nr {
                bail!(
                    "{} conventional zones leaves no sequential zones on a {} zone drive",
                    z.conventional_zones,
                    nr
                );
            }
        } else if self.zoned.is_some() {
            bail!("[zoned] is only valid for smr-hm profiles");
        }
        Ok(())
    }

    /// Change the capacity, keeping the share of conventional zones on a
    /// zoned drive the same.
    pub fn set_capacity(&mut self, cap: Capacity) -> Result<()> {
        let old = self.geometry.size_bytes();
        self.geometry.capacity = cap;
        self.geometry.sectors = None;
        if let Some(z) = &mut self.zoned {
            let scaled =
                z.conventional_zones as f64 * self.geometry.size_bytes() as f64 / old as f64;
            z.conventional_zones = (scaled.ceil() as u32).max(1);
        }
        self.validate()
    }

    /// Apply a `dotted.key=value` override, e.g. `hdd.outer_mbps=250` or
    /// `geometry.capacity=4TB`. The value is parsed as a TOML scalar, falling
    /// back to a plain string.
    pub fn apply_override(&mut self, spec: &str) -> Result<()> {
        let (key, raw) = spec
            .split_once('=')
            .with_context(|| format!("override '{spec}' should look like key=value"))?;
        let value: toml::Value = toml::from_str::<toml::Table>(&format!("v = {raw}"))
            .ok()
            .and_then(|mut t| t.remove("v"))
            .unwrap_or_else(|| toml::Value::String(raw.to_string()));

        let mut root = toml::Value::try_from(&*self)?;
        let mut cur = &mut root;
        let parts: Vec<&str> = key.trim().split('.').collect();
        for (i, part) in parts.iter().enumerate() {
            let table = cur
                .as_table_mut()
                .with_context(|| format!("'{key}' doesn't name a profile field"))?;
            if i == parts.len() - 1 {
                table.insert(part.to_string(), value.clone());
                break;
            }
            cur = table
                .entry(part.to_string())
                .or_insert_with(|| toml::Value::Table(Default::default()));
        }
        let updated: Profile = root
            .try_into()
            .with_context(|| format!("applying override '{spec}'"))?;
        updated.validate()?;
        *self = updated;
        Ok(())
    }
}

macro_rules! builtin_profiles {
    ($($path:literal),* $(,)?) => {
        const BUILTIN_SOURCES: &[(&str, &str)] = &[
            $(($path, include_str!(concat!("../profiles/", $path)))),*
        ];
    };
}

builtin_profiles! {
    "hdd/generic-hdd.toml",
    "hdd/seagate-barracuda-2tb.toml",
    "hdd/seagate-exos-m-32tb.toml",
    "hdd/seagate-exos-x18.toml",
    "hdd/seagate-ironwolf-8tb.toml",
    "hdd/toshiba-mg09.toml",
    "hdd/wdc-red-4tb-efax.toml",
    "hdd/wdc-red-plus-8tb.toml",
    "hdd/wdc-ultrastar-hc550.toml",
    "smr/generic-smr-hm.toml",
    "smr/seagate-exos-x20z.toml",
    "smr/wdc-ultrastar-hc650.toml",
    "smr/wdc-ultrastar-hc6100.toml",
    "nvme/generic-nvme.toml",
    "nvme/crucial-p3.toml",
    "nvme/micron-7450-pro.toml",
    "nvme/samsung-990-pro.toml",
    "nvme/samsung-pm9a3.toml",
    "nvme/solidigm-d7-p5520.toml",
    "nvme/wdc-sn770.toml",
}

/// All profiles compiled into the binary.
pub fn builtin() -> Vec<Profile> {
    BUILTIN_SOURCES
        .iter()
        .map(|(path, src)| {
            Profile::from_toml(src).unwrap_or_else(|e| panic!("builtin profile {path}: {e:#}"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_parse() {
        let all = builtin();
        assert!(!all.is_empty());
        let mut names: Vec<_> = all.iter().map(|p| p.name.as_str()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), all.len(), "duplicate profile names");
    }

    #[test]
    fn override_updates_field() {
        let mut p = Profile::find("generic-hdd").unwrap();
        p.apply_override("hdd.outer_mbps=300").unwrap();
        assert_eq!(p.hdd.as_ref().unwrap().outer_mbps, 300.0);
        p.apply_override("geometry.capacity=4TB").unwrap();
        assert_eq!(p.geometry.capacity.bytes(), 4_000_000_000_000);
        p.apply_override("identity.model=MYDISK 1000").unwrap();
        assert_eq!(p.identity.model, "MYDISK 1000");
    }

    #[test]
    fn override_rejects_bad_values() {
        let mut p = Profile::find("generic-hdd").unwrap();
        assert!(p.apply_override("hdd.inner_mbps=9999").is_err());
        assert!(p.apply_override("hdd.nonsense=1").is_err());
        assert!(p.apply_override("no-equals-sign").is_err());
    }

    #[test]
    fn capacity_change_scales_conventional_zones() {
        let mut p = Profile::find("generic-smr-hm").unwrap();
        let before = p.zoned.as_ref().unwrap().conventional_zones;
        let ratio = 64e9 / p.geometry.size_bytes() as f64;
        p.set_capacity("64GB".parse().unwrap()).unwrap();
        let after = p.zoned.as_ref().unwrap().conventional_zones;
        assert_eq!(after, (before as f64 * ratio).ceil() as u32);
        assert!(p.apply_override("zoned.conventional_zones=100000").is_err());
    }

    #[test]
    fn class_sections_are_checked() {
        let mut p = Profile::find("generic-nvme").unwrap();
        p.hdd = Profile::find("generic-hdd").unwrap().hdd;
        assert!(p.validate().is_err());
    }
}
