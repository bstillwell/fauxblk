//! NVMe admin commands, as issued by nvme-cli through the passthrough
//! ioctl.

use super::{Ident, put_str};

/// The fields of an admin command we care about.
#[derive(Debug, Clone, Copy, Default)]
pub struct AdminCmd {
    pub opcode: u8,
    pub nsid: u32,
    pub cdw10: u32,
    pub cdw11: u32,
    pub cdw12: u32,
    pub cdw13: u32,
    pub cdw14: u32,
    pub cdw15: u32,
    pub data_len: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdminResult {
    /// Status field as the kernel hands it back: (SCT << 8) | SC, plus DNR.
    pub status: u16,
    /// Completion dword 0.
    pub dw0: u32,
    pub data: Vec<u8>,
}

pub const SC_INVALID_OPCODE: u16 = 0x01;
pub const SC_INVALID_FIELD: u16 = 0x02;
pub const SC_INVALID_NS: u16 = 0x0b;
const DNR: u16 = 0x4000;

impl AdminResult {
    pub fn ok(data: Vec<u8>) -> AdminResult {
        AdminResult {
            status: 0,
            dw0: 0,
            data,
        }
    }

    pub fn error(sc: u16) -> AdminResult {
        AdminResult {
            status: DNR | sc,
            ..Default::default()
        }
    }
}

pub const NSID: u32 = 1;

pub fn execute(id: &Ident, cmd: &AdminCmd) -> AdminResult {
    let mut r = match cmd.opcode {
        0x06 => identify(id, cmd),
        _ => AdminResult::error(SC_INVALID_OPCODE),
    };
    r.data.truncate(cmd.data_len as usize);
    r
}

pub fn identify(id: &Ident, cmd: &AdminCmd) -> AdminResult {
    let cns = cmd.cdw10 & 0xff;
    match cns {
        0x00 => {
            if cmd.nsid != NSID {
                return AdminResult::error(SC_INVALID_NS);
            }
            AdminResult::ok(identify_ns(id))
        }
        0x01 => AdminResult::ok(identify_ctrl(id)),
        0x02 => {
            let mut d = vec![0u8; 4096];
            if cmd.nsid < NSID {
                d[0..4].copy_from_slice(&NSID.to_le_bytes());
            }
            AdminResult::ok(d)
        }
        0x03 => {
            if cmd.nsid != NSID {
                return AdminResult::error(SC_INVALID_NS);
            }
            let mut d = vec![0u8; 4096];
            d[0] = 1; // EUI-64
            d[1] = 8;
            d[4..12].copy_from_slice(&eui64(id));
            d[12] = 2; // NGUID
            d[13] = 16;
            d[16..32].copy_from_slice(&nguid(id));
            AdminResult::ok(d)
        }
        _ => AdminResult::error(SC_INVALID_FIELD),
    }
}

fn eui64(id: &Ident) -> [u8; 8] {
    let mut e = [0u8; 8];
    e[0..3].copy_from_slice(&id.oui.to_be_bytes()[1..]);
    e[3..].copy_from_slice(&id.wwn.to_be_bytes()[3..]);
    e
}

fn nguid(id: &Ident) -> [u8; 16] {
    let mut g = [0u8; 16];
    g[0..8].copy_from_slice(&id.wwn.to_be_bytes());
    g[8..].copy_from_slice(&eui64(id));
    g
}

fn kelvin(c: u16) -> u16 {
    c + 273
}

pub fn identify_ctrl(id: &Ident) -> Vec<u8> {
    let mut d = vec![0u8; 4096];
    d[0..2].copy_from_slice(&id.pci_vid.to_le_bytes());
    d[2..4].copy_from_slice(&id.pci_ssvid.to_le_bytes());
    put_str(&mut d[4..24], &id.serial);
    put_str(&mut d[24..64], &id.model);
    put_str(&mut d[64..72], &id.firmware);
    d[72] = 2; // recommended arbitration burst
    let oui = id.oui.to_le_bytes();
    d[73..76].copy_from_slice(&oui[..3]);
    d[77] = 9; // MDTS: 2MiB with 4k pages
    d[78..80].copy_from_slice(&1u16.to_le_bytes()); // controller id
    d[80..84].copy_from_slice(&0x0001_0400u32.to_le_bytes()); // NVMe 1.4
    d[111] = 1; // I/O controller
    d[256..258].copy_from_slice(&(1u16 << 4).to_le_bytes()); // OACS: self-test
    d[258] = 3; // abort command limit
    d[259] = 3; // async event request limit
    d[260] = 0x02; // one firmware slot
    d[261] = 0x07; // LPA: per-ns SMART, command effects, extended data
    d[262] = 63; // error log entries - 1
    d[266..268].copy_from_slice(&kelvin(id.warning_temp_c).to_le_bytes());
    d[268..270].copy_from_slice(&kelvin(id.critical_temp_c).to_le_bytes());
    let cap = id.size_bytes() as u128;
    d[280..296].copy_from_slice(&cap.to_le_bytes());
    d[316] = 1; // one self-test at a time
    d[512] = 0x66; // SQ entry size
    d[513] = 0x44; // CQ entry size
    d[516..520].copy_from_slice(&1u32.to_le_bytes()); // number of namespaces
    // ONCS: dataset management, write zeroes, save/select in features
    d[520..522].copy_from_slice(&((1u16 << 2) | (1 << 3) | (1 << 4)).to_le_bytes());
    d[525] = if id.volatile_cache { 0x07 } else { 0x06 };
    let nqn = format!(
        "nqn.2014-08.org.nvmexpress:{:04x}{:04x}{}{}",
        id.pci_vid, id.pci_ssvid, id.serial, id.model
    );
    let n = nqn.len().min(255);
    d[768..768 + n].copy_from_slice(&nqn.as_bytes()[..n]);
    // power state 0: 8.5W
    d[2048..2050].copy_from_slice(&850u16.to_le_bytes());
    d
}

pub fn identify_ns(id: &Ident) -> Vec<u8> {
    let mut d = vec![0u8; 4096];
    d[0..8].copy_from_slice(&id.sectors.to_le_bytes());
    d[8..16].copy_from_slice(&id.sectors.to_le_bytes());
    d[16..24].copy_from_slice(&id.sectors.to_le_bytes());
    d[24] = 0x04; // NSFEAT: deallocated blocks error reporting
    d[25] = 0; // one LBA format
    d[33] = 0x09; // DLFEAT: deallocated reads as zeroes, write zeroes deallocates
    let pbs_lbas = (id.physical / id.logical) as u16 - 1;
    d[64..66].copy_from_slice(&pbs_lbas.to_le_bytes()); // NPWG
    d[104..120].copy_from_slice(&nguid(id));
    d[120..128].copy_from_slice(&eui64(id));
    d[130] = id.logical.trailing_zeros() as u8; // LBAF0 LBADS
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::DriveClass;
    use crate::proto::test_ident;

    fn cmd(cns: u32, nsid: u32) -> AdminCmd {
        AdminCmd {
            opcode: 0x06,
            nsid,
            cdw10: cns,
            data_len: 4096,
            ..Default::default()
        }
    }

    #[test]
    fn identify_controller_fields() {
        let id = test_ident(DriveClass::Nvme);
        let r = identify(&id, &cmd(1, 0));
        assert_eq!(r.status, 0);
        let d = &r.data;
        assert_eq!(&d[24..41], b"FAUX NVMe SSD 2TB");
        assert_eq!(d[41], b' ');
        assert_eq!(&d[4..4 + id.serial.len()], id.serial.as_bytes());
        assert_eq!(u16::from_le_bytes([d[266], d[267]]), 82 + 273);
        assert_eq!(
            u128::from_le_bytes(d[280..296].try_into().unwrap()),
            id.size_bytes() as u128
        );
        assert_eq!(u32::from_le_bytes(d[516..520].try_into().unwrap()), 1);
    }

    #[test]
    fn identify_namespace_fields() {
        let id = test_ident(DriveClass::Nvme);
        let d = identify(&id, &cmd(0, 1)).data;
        assert_eq!(u64::from_le_bytes(d[0..8].try_into().unwrap()), id.sectors);
        assert_eq!(d[130], 9);
        assert_eq!(identify(&id, &cmd(0, 2)).status, DNR | SC_INVALID_NS);
    }

    #[test]
    fn namespace_list_and_descriptors() {
        let id = test_ident(DriveClass::Nvme);
        let d = identify(&id, &cmd(2, 0)).data;
        assert_eq!(&d[0..8], &[1, 0, 0, 0, 0, 0, 0, 0]);
        let d = identify(&id, &cmd(2, 1)).data;
        assert!(d.iter().all(|&b| b == 0));
        let d = identify(&id, &cmd(3, 1)).data;
        assert_eq!((d[0], d[1], d[12], d[13]), (1, 8, 2, 16));
        assert_eq!(&d[4..7], &id.oui.to_be_bytes()[1..]);
    }

    #[test]
    fn unknown_cns() {
        let id = test_ident(DriveClass::Nvme);
        assert_eq!(identify(&id, &cmd(0x1f, 0)).status, DNR | SC_INVALID_FIELD);
    }
}
