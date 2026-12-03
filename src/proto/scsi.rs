//! The SCSI side of a SATA drive as Linux presents it (libata's SAT layer):
//! INQUIRY says "ATA", and everything interesting goes through ATA
//! PASS-THROUGH.

use super::{Ident, put_str};
use crate::profile::DriveClass;

pub const GOOD: u8 = 0x00;
pub const CHECK_CONDITION: u8 = 0x02;

pub const NO_SENSE: u8 = 0x0;
pub const RECOVERED_ERROR: u8 = 0x1;
pub const NOT_READY: u8 = 0x2;
pub const MEDIUM_ERROR: u8 = 0x3;
pub const ILLEGAL_REQUEST: u8 = 0x5;
pub const ABORTED_COMMAND: u8 = 0xb;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScsiResult {
    pub status: u8,
    pub sense: Vec<u8>,
    pub data: Vec<u8>,
}

impl ScsiResult {
    pub fn good(data: Vec<u8>) -> ScsiResult {
        ScsiResult {
            status: GOOD,
            sense: Vec::new(),
            data,
        }
    }

    pub fn check(key: u8, asc: u8, ascq: u8) -> ScsiResult {
        ScsiResult {
            status: CHECK_CONDITION,
            sense: fixed_sense(key, asc, ascq),
            data: Vec::new(),
        }
    }

    pub fn invalid_opcode() -> ScsiResult {
        Self::check(ILLEGAL_REQUEST, 0x20, 0x00)
    }

    pub fn invalid_field() -> ScsiResult {
        Self::check(ILLEGAL_REQUEST, 0x24, 0x00)
    }
}

pub fn fixed_sense(key: u8, asc: u8, ascq: u8) -> Vec<u8> {
    let mut s = vec![0u8; 18];
    s[0] = 0x70;
    s[2] = key;
    s[7] = 10;
    s[12] = asc;
    s[13] = ascq;
    s
}

/// Handle the non-ATA commands. `allocation` is how much data the caller
/// can take; results are truncated to it.
pub fn execute(id: &Ident, cdb: &[u8], allocation: usize) -> ScsiResult {
    let Some(&op) = cdb.first() else {
        return ScsiResult::invalid_opcode();
    };
    let mut r = match op {
        0x00 => ScsiResult::good(Vec::new()), // TEST UNIT READY
        0x03 => ScsiResult::good(fixed_sense(NO_SENSE, 0, 0)), // REQUEST SENSE
        0x12 => inquiry(id, cdb),
        0x25 => read_capacity10(id),
        0x9e if cdb.get(1).map(|b| b & 0x1f) == Some(0x10) => read_capacity16(id),
        _ => ScsiResult::invalid_opcode(),
    };
    r.data.truncate(allocation);
    r
}

fn inquiry(id: &Ident, cdb: &[u8]) -> ScsiResult {
    if cdb.len() < 6 {
        return ScsiResult::invalid_field();
    }
    let evpd = cdb[1] & 1 != 0;
    let page = cdb[2];
    if !evpd {
        if page != 0 {
            return ScsiResult::invalid_field();
        }
        return ScsiResult::good(standard_inquiry(id));
    }
    match vpd_page(id, page) {
        Some(d) => ScsiResult::good(d),
        None => ScsiResult::invalid_field(),
    }
}

fn peripheral_type(id: &Ident) -> u8 {
    if id.class == DriveClass::SmrHm {
        0x14
    } else {
        0x00
    }
}

fn standard_inquiry(id: &Ident) -> Vec<u8> {
    let mut d = vec![0u8; 96];
    d[0] = peripheral_type(id);
    d[2] = 0x07; // SPC-5
    d[3] = 0x02;
    d[4] = (d.len() - 5) as u8;
    put_str(&mut d[8..16], "ATA");
    put_str(&mut d[16..32], &id.model);
    let fw = id.firmware.trim();
    put_str(&mut d[32..36], &fw[fw.len().saturating_sub(4)..]);
    d
}

/// VPD pages we support.
pub const VPD_PAGES: &[u8] = &[0x00, 0x80, 0x83, 0xb1];

pub fn vpd_page(id: &Ident, page: u8) -> Option<Vec<u8>> {
    let body = match page {
        0x00 => VPD_PAGES.to_vec(),
        0x80 => id.serial.as_bytes().to_vec(),
        0x83 => {
            // NAA designator holding the WWN
            let mut b = vec![0x01, 0x03, 0x00, 0x08];
            b.extend_from_slice(&id.wwn.to_be_bytes());
            b
        }
        0xb1 => {
            let mut b = vec![0u8; 0x3c];
            let rate: u16 = if id.class == DriveClass::Nvme {
                1
            } else {
                id.rpm as u16
            };
            b[0..2].copy_from_slice(&rate.to_be_bytes());
            b[3] = 0x02; // 3.5" form factor
            b
        }
        _ => return None,
    };
    let mut d = vec![peripheral_type(id), page];
    d.extend_from_slice(&(body.len() as u16).to_be_bytes());
    d.extend_from_slice(&body);
    Some(d)
}

fn read_capacity10(id: &Ident) -> ScsiResult {
    let last = (id.sectors - 1).min(u32::MAX as u64) as u32;
    let mut d = last.to_be_bytes().to_vec();
    d.extend_from_slice(&id.logical.to_be_bytes());
    ScsiResult::good(d)
}

fn read_capacity16(id: &Ident) -> ScsiResult {
    let mut d = vec![0u8; 32];
    d[0..8].copy_from_slice(&(id.sectors - 1).to_be_bytes());
    d[8..12].copy_from_slice(&id.logical.to_be_bytes());
    if id.class == DriveClass::SmrHm {
        d[12] = 0x10; // RC BASIS: capacity of the whole device
    }
    d[13] = (id.physical / id.logical).trailing_zeros() as u8;
    ScsiResult::good(d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::test_ident;

    #[test]
    fn inquiry_looks_like_libata() {
        let id = test_ident(DriveClass::Hdd);
        let r = execute(&id, &[0x12, 0, 0, 0, 96, 0], 96);
        assert_eq!(r.status, GOOD);
        assert_eq!(&r.data[8..16], b"ATA     ");
        assert_eq!(&r.data[16..28], b"FAUX HDD 8TB");
        assert_eq!(&r.data[32..36], b"FX01");
        // short allocation truncates
        assert_eq!(execute(&id, &[0x12, 0, 0, 0, 36, 0], 36).data.len(), 36);
    }

    #[test]
    fn smr_reports_host_managed_device_type() {
        let id = test_ident(DriveClass::SmrHm);
        let r = execute(&id, &[0x12, 0, 0, 0, 96, 0], 96);
        assert_eq!(r.data[0], 0x14);
    }

    #[test]
    fn vpd_pages() {
        let id = test_ident(DriveClass::Hdd);
        let r = execute(&id, &[0x12, 1, 0x80, 0, 255, 0], 255);
        assert_eq!(&r.data[4..], id.serial.as_bytes());
        let r = execute(&id, &[0x12, 1, 0x83, 0, 255, 0], 255);
        assert_eq!(&r.data[8..16], &id.wwn.to_be_bytes());
        let r = execute(&id, &[0x12, 1, 0xb1, 0, 255, 0], 255);
        assert_eq!(u16::from_be_bytes([r.data[4], r.data[5]]), 7200);
        let r = execute(&id, &[0x12, 1, 0x42, 0, 255, 0], 255);
        assert_eq!(r.status, CHECK_CONDITION);
        assert_eq!(r.sense[2], ILLEGAL_REQUEST);
    }

    #[test]
    fn read_capacity() {
        let id = test_ident(DriveClass::Hdd);
        let r = execute(
            &id,
            &[0x9e, 0x10, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 32, 0, 0],
            32,
        );
        assert_eq!(
            u64::from_be_bytes(r.data[0..8].try_into().unwrap()),
            id.sectors - 1
        );
        assert_eq!(r.data[13], 3); // 512e: 8 logical per physical
        let r = execute(&id, &[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], 8);
        assert_eq!(&r.data[0..4], &[0xff; 4]); // too big for 10-byte form
    }

    #[test]
    fn unknown_opcode() {
        let id = test_ident(DriveClass::Hdd);
        let r = execute(&id, &[0xc0, 0, 0, 0, 0, 0], 0);
        assert_eq!(r.status, CHECK_CONDITION);
        assert_eq!((r.sense[2], r.sense[12]), (ILLEGAL_REQUEST, 0x20));
    }
}
