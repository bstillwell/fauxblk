//! SCSI/ATA Translation: unwrap ATA PASS-THROUGH CDBs, run the ATA
//! command, and wrap the result back up the way libata does, including the
//! ATA Status Return sense descriptor smartctl reads registers from.

use super::ata::{self, Action, AtaCmd, AtaResult, Health};
use super::scsi::{self, ABORTED_COMMAND, CHECK_CONDITION, RECOVERED_ERROR, ScsiResult};
use super::{Ident, put_str};

/// Run a CDB against a SATA drive.
pub fn execute(id: &Ident, h: &Health, cdb: &[u8], allocation: usize) -> (ScsiResult, Action) {
    let mut res = match cdb.first() {
        Some(0x85) | Some(0xa1) => passthrough(id, h, cdb),
        Some(0x12) if cdb.len() >= 3 && cdb[1] & 1 == 1 && cdb[2] == 0x89 => {
            (ScsiResult::good(ata_info_vpd(id, h)), Action::None)
        }
        Some(0x12) if cdb.len() >= 3 && cdb[1] & 1 == 1 && cdb[2] == 0x00 => {
            let mut r = scsi::execute(id, cdb, usize::MAX);
            add_vpd_89(&mut r.data);
            (r, Action::None)
        }
        _ => (scsi::execute(id, cdb, usize::MAX), Action::None),
    };
    res.0.data.truncate(allocation);
    res
}

fn add_vpd_89(d: &mut Vec<u8>) {
    if d.len() < 4 {
        return;
    }
    let pos = d[4..]
        .iter()
        .position(|&p| p > 0x89)
        .map_or(d.len(), |i| i + 4);
    d.insert(pos, 0x89);
    let len = (d.len() - 4) as u16;
    d[2..4].copy_from_slice(&len.to_be_bytes());
}

/// VPD page 0x89, ATA Information: carries the IDENTIFY data.
fn ata_info_vpd(id: &Ident, h: &Health) -> Vec<u8> {
    let mut d = vec![0u8; 572];
    d[1] = 0x89;
    d[2..4].copy_from_slice(&568u16.to_be_bytes());
    put_str(&mut d[8..16], "linux");
    put_str(&mut d[16..32], "libata");
    put_str(&mut d[32..36], "3.00");
    d[36] = 0x34; // device signature
    d[37] = 0x00;
    d[38] = 0x00;
    d[39] = 0x01;
    d[56] = 0xec;
    d[60..572].copy_from_slice(&ata::identify(id, h));
    d
}

fn passthrough(id: &Ident, h: &Health, cdb: &[u8]) -> (ScsiResult, Action) {
    let Some((cmd, ck_cond)) = parse(cdb) else {
        return (ScsiResult::invalid_field(), Action::None);
    };
    let (r, action) = ata::execute(id, h, &cmd);
    (wrap(cmd, &r, ck_cond), action)
}

/// Decode ATA PASS-THROUGH(16) or (12).
pub fn parse(cdb: &[u8]) -> Option<(AtaCmd, bool)> {
    let (cmd, flags) = match cdb[0] {
        0x85 if cdb.len() >= 16 => {
            let ext = cdb[1] & 1 != 0;
            let hi = |b: u8| if ext { b as u64 } else { 0 };
            let c = AtaCmd {
                features: u16::from_be_bytes([hi(cdb[3]) as u8, cdb[4]]),
                count: u16::from_be_bytes([hi(cdb[5]) as u8, cdb[6]]),
                lba: cdb[8] as u64
                    | (cdb[10] as u64) << 8
                    | (cdb[12] as u64) << 16
                    | hi(cdb[7]) << 24
                    | hi(cdb[9]) << 32
                    | hi(cdb[11]) << 40,
                device: cdb[13],
                command: cdb[14],
            };
            (c, cdb[2])
        }
        0xa1 if cdb.len() >= 12 => {
            let c = AtaCmd {
                features: cdb[3] as u16,
                count: cdb[4] as u16,
                lba: cdb[5] as u64 | (cdb[6] as u64) << 8 | (cdb[7] as u64) << 16,
                device: cdb[8],
                command: cdb[9],
            };
            (c, cdb[2])
        }
        _ => return None,
    };
    Some((cmd, flags & 0x20 != 0))
}

/// Descriptor-format sense carrying the ATA output registers.
fn ata_sense(key: u8, asc: u8, ascq: u8, r: &AtaResult) -> Vec<u8> {
    let lba = r.lba.to_le_bytes();
    let mut s = vec![0x72, key, asc, ascq, 0, 0, 0, 14];
    s.extend_from_slice(&[
        0x09,
        0x0c,
        0x01, // EXTEND
        r.error,
        (r.count >> 8) as u8,
        r.count as u8,
        lba[3],
        lba[0],
        lba[4],
        lba[1],
        lba[5],
        lba[2],
        r.device,
        r.status,
    ]);
    s
}

fn wrap(_cmd: AtaCmd, r: &AtaResult, ck_cond: bool) -> ScsiResult {
    if r.failed() {
        return ScsiResult {
            status: CHECK_CONDITION,
            sense: ata_sense(ABORTED_COMMAND, 0x00, 0x00, r),
            data: Vec::new(),
        };
    }
    if ck_cond {
        return ScsiResult {
            status: CHECK_CONDITION,
            // ATA PASS THROUGH INFORMATION AVAILABLE
            sense: ata_sense(RECOVERED_ERROR, 0x00, 0x1d, r),
            data: r.data.clone(),
        };
    }
    ScsiResult::good(r.data.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::DriveClass;
    use crate::proto::test_ident;

    fn health() -> Health {
        Health {
            smart_enabled: true,
            spare_sectors: 100,
            ..Default::default()
        }
    }

    #[test]
    fn identify_via_pass_through_16() {
        let id = test_ident(DriveClass::Hdd);
        // PIO data-in, t_dir from device, byte_block, t_length in count
        let cdb = [0x85, 0x08, 0x0e, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0xec, 0];
        let (r, _) = execute(&id, &health(), &cdb, 512);
        assert_eq!(r.status, 0);
        assert_eq!(r.data.len(), 512);
        assert_eq!(r.data[510], 0xa5);
    }

    #[test]
    fn smart_return_status_reports_registers() {
        let id = test_ident(DriveClass::Hdd);
        // SMART RETURN STATUS, non-data, ck_cond
        let cdb = [
            0x85, 0x06, 0x20, 0, 0xda, 0, 0, 0, 0, 0, 0x4f, 0, 0xc2, 0, 0xb0, 0,
        ];
        let (r, _) = execute(&id, &health(), &cdb, 0);
        assert_eq!(r.status, CHECK_CONDITION);
        assert_eq!(&r.sense[..4], &[0x72, RECOVERED_ERROR, 0x00, 0x1d]);
        let desc = &r.sense[8..];
        assert_eq!((desc[0], desc[9], desc[11]), (0x09, 0x4f, 0xc2));
    }

    #[test]
    fn twelve_byte_form_and_errors() {
        let id = test_ident(DriveClass::Hdd);
        // unsupported ATA command aborts
        let cdb = [0xa1, 0x06, 0x20, 0, 0, 0, 0, 0, 0, 0x99, 0, 0];
        let (r, _) = execute(&id, &health(), &cdb, 0);
        assert_eq!(r.sense[1], ABORTED_COMMAND);
        assert_eq!(r.sense[8 + 3], ata::ER_ABRT);
        let (c, ck) = parse(&[0xa1, 0x08, 0x2e, 0xd0, 1, 0, 0x4f, 0xc2, 0, 0xb0, 0, 0]).unwrap();
        assert!(ck);
        assert_eq!((c.command, c.features, c.lba), (0xb0, 0xd0, 0xc24f00));
    }

    #[test]
    fn vpd_89_is_listed_and_served() {
        let id = test_ident(DriveClass::Hdd);
        let (r, _) = execute(&id, &health(), &[0x12, 1, 0, 0, 255, 0], 255);
        assert!(r.data[4..].contains(&0x89));
        let (r, _) = execute(&id, &health(), &[0x12, 1, 0x89, 2, 60, 0], 600);
        assert_eq!(r.data.len(), 572);
        assert_eq!(r.data[60 + 510], 0xa5);
    }
}
