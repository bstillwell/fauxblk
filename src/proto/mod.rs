//! Management protocols: what smartctl and nvme-cli see. Pure functions
//! over a snapshot of the drive, so they can be tested anywhere.

use crate::profile::DriveClass;
use crate::selftest::TestKind;
use crate::state::DriveState;

pub mod ata;
pub mod nvme_admin;
pub mod sat;
pub mod scsi;

/// What the drive should do as a result of a management command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    StartSelfTest(TestKind),
    AbortSelfTest,
    SetSmart(bool),
}

/// Everything the protocol code needs to know about a drive's identity.
#[derive(Debug, Clone)]
pub struct Ident {
    pub class: DriveClass,
    pub model: String,
    pub firmware: String,
    pub serial: String,
    pub wwn: u64,
    pub oui: u32,
    pub pci_vid: u16,
    pub pci_ssvid: u16,
    pub sectors: u64,
    pub logical: u32,
    pub physical: u32,
    pub rpm: u32,
    pub dm_smr: bool,
    pub volatile_cache: bool,
    pub warning_temp_c: u16,
    pub critical_temp_c: u16,
}

impl Ident {
    pub fn from_state(st: &DriveState) -> Ident {
        let p = &st.profile;
        let id = &p.identity;
        let (volatile_cache, rpm) = match (&p.hdd, &p.nvme) {
            (Some(h), _) => (h.write_cache, h.rpm),
            (_, Some(n)) => (!n.plp, 1),
            _ => (true, 0),
        };
        let (warning_temp_c, critical_temp_c) =
            match p.nvme.as_ref().and_then(|n| n.thermal.as_ref()) {
                Some(t) => (t.warning_c as u16, t.critical_c as u16),
                None => (70, 80),
            };
        Ident {
            class: p.class,
            model: id.model.clone(),
            firmware: id.firmware.clone(),
            serial: st.serial.clone(),
            wwn: st.wwn,
            oui: id.oui,
            pci_vid: id.pci_vendor_id,
            pci_ssvid: id.pci_subsys_vendor_id,
            sectors: st.sectors,
            logical: p.geometry.logical_block_size,
            physical: p.geometry.physical_block_size,
            rpm,
            dm_smr: p.hdd.as_ref().is_some_and(|h| h.media_cache.is_some()),
            volatile_cache,
            warning_temp_c,
            critical_temp_c,
        }
    }

    pub fn size_bytes(&self) -> u64 {
        self.sectors * self.logical as u64
    }
}

/// Copy `s` into `dst`, space padded (ATA/SCSI/NVMe string fields).
pub(crate) fn put_str(dst: &mut [u8], s: &str) {
    dst.fill(b' ');
    for (d, c) in dst.iter_mut().zip(s.bytes()) {
        *d = c;
    }
}

#[cfg(test)]
pub(crate) fn test_ident(class: DriveClass) -> Ident {
    let name = match class {
        DriveClass::Hdd => "generic-hdd",
        DriveClass::SmrHm => "generic-smr-hm",
        DriveClass::Nvme => "generic-nvme",
    };
    let st = DriveState::new("t", crate::profile::Profile::find(name).unwrap());
    Ident::from_state(&st)
}
