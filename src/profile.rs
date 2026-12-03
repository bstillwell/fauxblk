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
                if self.nvme.is_none() {
                    bail!("nvme profile needs an [nvme] section");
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
        } else if self.zoned.is_some() {
            bail!("[zoned] is only valid for smr-hm profiles");
        }
        Ok(())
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
    "smr/generic-smr-hm.toml",
    "nvme/generic-nvme.toml",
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
    fn class_sections_are_checked() {
        let mut p = Profile::find("generic-nvme").unwrap();
        p.hdd = Profile::find("generic-hdd").unwrap().hdd;
        assert!(p.validate().is_err());
    }
}
