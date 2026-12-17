//! Persistent per-drive state, kept in a JSON sidecar next to the backing
//! file. This is what makes a drive "the same drive" across restarts: its
//! serial number, the resolved profile it was created with, and (later) its
//! wear and defect history.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use rand::Rng;
use serde::{Deserialize, Serialize};

use crate::fault::FaultState;
use crate::profile::Profile;
use crate::selftest::SelfTestRecord;
use crate::zones::ZoneSnapshot;

const STATE_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriveState {
    pub version: u32,
    pub name: String,
    pub serial: String,
    pub wwn: u64,
    pub created: u64,
    pub sectors: u64,
    pub profile: Profile,
    #[serde(default)]
    pub counters: Counters,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zones: Option<ZoneSnapshot>,
    #[serde(default)]
    pub faults: FaultState,
    #[serde(default = "yes")]
    pub smart_enabled: bool,
    #[serde(default)]
    pub selftests: VecDeque<SelfTestRecord>,
}

fn yes() -> bool {
    true
}

/// Lifetime counters. These feed SMART / the NVMe health log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Counters {
    pub power_on_secs: u64,
    pub power_cycles: u64,
    pub sectors_read: u64,
    pub sectors_written: u64,
    #[serde(default)]
    pub read_commands: u64,
    #[serde(default)]
    pub write_commands: u64,
    /// Times the drive was opened without having been shut down cleanly.
    #[serde(default)]
    pub unsafe_shutdowns: u64,
    /// Cleared while the drive is running, set again on a clean shutdown.
    #[serde(default = "yes")]
    pub clean: bool,
}

impl Default for Counters {
    fn default() -> Self {
        Counters {
            power_on_secs: 0,
            power_cycles: 0,
            sectors_read: 0,
            sectors_written: 0,
            read_commands: 0,
            write_commands: 0,
            unsafe_shutdowns: 0,
            clean: true,
        }
    }
}

impl DriveState {
    pub fn new(name: &str, profile: Profile) -> DriveState {
        let mut rng = rand::rng();
        let serial = gen_serial(
            &mut rng,
            &profile.identity.serial_prefix,
            profile.identity.serial_len,
        );
        // NAA 5: 4 bit NAA, 24 bit OUI, 36 bit vendor specific
        let wwn = (5u64 << 60)
            | ((profile.identity.oui as u64 & 0xff_ffff) << 36)
            | (rng.random::<u64>() & 0xf_ffff_ffff);
        DriveState {
            version: STATE_VERSION,
            name: name.to_string(),
            serial,
            wwn,
            created: now_secs(),
            sectors: usable_sectors(&profile),
            profile,
            counters: Counters::default(),
            zones: None,
            faults: FaultState::default(),
            smart_enabled: true,
            selftests: VecDeque::new(),
        }
    }

    pub fn size_bytes(&self) -> u64 {
        self.sectors * self.profile.geometry.logical_block_size as u64
    }

    pub fn load(path: &Path) -> Result<DriveState> {
        let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let st: DriveState =
            serde_json::from_slice(&data).with_context(|| format!("parsing {}", path.display()))?;
        if st.version > STATE_VERSION {
            bail!(
                "{} was written by a newer fauxblk (state version {})",
                path.display(),
                st.version
            );
        }
        Ok(st)
    }

    /// Write atomically: a crash mid-save leaves the old state intact.
    pub fn save(&self, path: &Path) -> Result<()> {
        Self::write_json(path, &self.to_json()?)
    }

    /// The sidecar's contents. No I/O, so it's fine to call under a lock.
    pub fn to_json(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec_pretty(self)?)
    }

    /// Atomically replace the sidecar at `path` with `data` from
    /// [`DriveState::to_json`].
    pub fn write_json(path: &Path, data: &[u8]) -> Result<()> {
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, data).with_context(|| format!("writing {}", tmp.display()))?;
        let f = std::fs::File::open(&tmp)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
            .with_context(|| format!("renaming {} into place", tmp.display()))?;
        Ok(())
    }
}

/// Zoned drives expose a whole number of zones, like real HM-SMR drives do.
fn usable_sectors(p: &Profile) -> u64 {
    let sectors = p.geometry.sectors();
    match &p.zoned {
        Some(z) => {
            let per_zone = z.zone_size.bytes() / p.geometry.logical_block_size as u64;
            sectors - sectors % per_zone
        }
        None => sectors,
    }
}

/// `disk.img` -> `disk.img.fauxblk.json`
pub fn sidecar_path(backing: &Path) -> PathBuf {
    let mut s = backing.as_os_str().to_owned();
    s.push(".fauxblk.json");
    PathBuf::from(s)
}

fn gen_serial(rng: &mut impl Rng, prefix: &str, len: usize) -> String {
    const CHARS: &[u8] = b"0123456789ABCDEFGHJKLMNPQRSTUVWXYZ";
    let mut s = prefix.to_string();
    while s.len() < len {
        s.push(CHARS[rng.random_range(0..CHARS.len())] as char);
    }
    s
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = sidecar_path(&dir.path().join("d.img"));
        let mut st = DriveState::new("d", Profile::find("generic-hdd").unwrap());
        st.counters.power_cycles = 3;
        st.save(&path).unwrap();
        let back = DriveState::load(&path).unwrap();
        assert_eq!(back.serial, st.serial);
        assert_eq!(back.wwn, st.wwn);
        assert_eq!(back.counters.power_cycles, 3);
        assert_eq!(back.size_bytes(), st.size_bytes());
    }

    #[test]
    fn serial_and_wwn_shape() {
        let st = DriveState::new("d", Profile::find("generic-hdd").unwrap());
        assert_eq!(st.serial.len(), 12);
        assert!(st.serial.starts_with("FXH"));
        assert_eq!(st.wwn >> 60, 5);
        assert_eq!((st.wwn >> 36) & 0xff_ffff, 0x0afa0b);
    }

    #[test]
    fn sidecar_name() {
        assert_eq!(
            sidecar_path(Path::new("/x/disk.img")),
            PathBuf::from("/x/disk.img.fauxblk.json")
        );
    }
}
