//! NVMe admin commands, as issued by nvme-cli through the passthrough
//! ioctl.

use super::{Action, Ident, put_str};
use crate::fault::{ErrorKind, ErrorRecord};
use crate::selftest::{self, SelfTestRecord, TestKind};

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

/// Health and history as the NVMe logs report them.
#[derive(Debug, Clone, Default)]
pub struct Health {
    pub temperature_k: u16,
    pub temp_warning: bool,
    pub available_spare: u8,
    pub percentage_used: u8,
    pub reliability_degraded: bool,
    pub read_only: bool,
    pub sectors_read: u64,
    pub sectors_written: u64,
    pub read_commands: u64,
    pub write_commands: u64,
    pub power_cycles: u64,
    pub power_on_hours: u64,
    pub unsafe_shutdowns: u64,
    pub media_errors: u64,
    pub error_count: u64,
    /// Oldest first.
    pub errors: Vec<ErrorRecord>,
    /// Oldest first.
    pub selftests: Vec<SelfTestRecord>,
    /// Running self-test and its remaining work in 10% steps.
    pub running: Option<(TestKind, u8)>,
    pub volatile_cache: bool,
}

pub const SPARE_THRESHOLD: u8 = 10;
const SCT_COMMAND_SPECIFIC: u16 = 1;
const SC_SELFTEST_IN_PROGRESS: u16 = 0x1d;
const SC_FEATURE_NOT_SAVEABLE: u16 = 0x0d;

pub fn execute(id: &Ident, h: &Health, cmd: &AdminCmd) -> (AdminResult, Action) {
    let (mut r, action) = match cmd.opcode {
        0x02 => (get_log_page(id, h, cmd), Action::None),
        0x06 => (identify(id, cmd), Action::None),
        0x09 => (set_features(cmd), Action::None),
        0x0a => (get_features(id, h, cmd), Action::None),
        0x14 => self_test(h, cmd),
        _ => (AdminResult::error(SC_INVALID_OPCODE), Action::None),
    };
    r.data.truncate(cmd.data_len as usize);
    (r, action)
}

fn status(sct: u16, sc: u16) -> AdminResult {
    AdminResult::error((sct << 8) | sc)
}

fn get_log_page(id: &Ident, h: &Health, cmd: &AdminCmd) -> AdminResult {
    let lid = (cmd.cdw10 & 0xff) as u8;
    let numd = ((cmd.cdw10 >> 16) | ((cmd.cdw11 & 0xffff) << 16)) as usize + 1;
    let offset = (cmd.cdw12 as u64 | (cmd.cdw13 as u64) << 32) as usize;
    let page = match lid {
        0x01 => error_log(h),
        0x02 => smart_log(h),
        0x03 => fw_slot_log(id),
        0x05 => effects_log(),
        0x06 => selftest_log(h),
        _ => return AdminResult::error(SC_INVALID_FIELD),
    };
    if offset > page.len() {
        return AdminResult::error(SC_INVALID_FIELD);
    }
    let mut d: Vec<u8> = page[offset..].to_vec();
    d.resize(numd * 4, 0);
    AdminResult::ok(d)
}

fn put_u128(d: &mut [u8], off: usize, v: u64) {
    d[off..off + 16].copy_from_slice(&(v as u128).to_le_bytes());
}

/// Data units are thousands of 512-byte units, rounded up.
fn data_units(sectors: u64) -> u64 {
    sectors.div_ceil(1000)
}

pub fn smart_log(h: &Health) -> Vec<u8> {
    let mut d = vec![0u8; 512];
    let mut warn = 0u8;
    if h.available_spare < SPARE_THRESHOLD {
        warn |= 0x01;
    }
    if h.temp_warning {
        warn |= 0x02;
    }
    if h.reliability_degraded {
        warn |= 0x04;
    }
    if h.read_only {
        warn |= 0x08;
    }
    d[0] = warn;
    d[1..3].copy_from_slice(&h.temperature_k.to_le_bytes());
    d[3] = h.available_spare;
    d[4] = SPARE_THRESHOLD;
    d[5] = h.percentage_used;
    put_u128(&mut d, 32, data_units(h.sectors_read));
    put_u128(&mut d, 48, data_units(h.sectors_written));
    put_u128(&mut d, 64, h.read_commands);
    put_u128(&mut d, 80, h.write_commands);
    put_u128(&mut d, 96, (h.read_commands + h.write_commands) / 600_000);
    put_u128(&mut d, 112, h.power_cycles);
    put_u128(&mut d, 128, h.power_on_hours);
    put_u128(&mut d, 144, h.unsafe_shutdowns);
    put_u128(&mut d, 160, h.media_errors);
    put_u128(&mut d, 176, h.error_count);
    d[200..202].copy_from_slice(&h.temperature_k.to_le_bytes());
    d
}

fn error_log(h: &Health) -> Vec<u8> {
    let mut d = vec![0u8; 64 * 64];
    for (i, e) in h.errors.iter().rev().take(64).enumerate() {
        let entry = &mut d[i * 64..(i + 1) * 64];
        // error counts are unique and increasing; newest first
        let count = h.error_count - i as u64;
        entry[0..8].copy_from_slice(&count.to_le_bytes());
        entry[8..10].copy_from_slice(&1u16.to_le_bytes()); // I/O queue
        entry[10..12].copy_from_slice(&((count & 0xffff) as u16).to_le_bytes());
        let sc: u16 = match e.kind {
            ErrorKind::Unc => (2 << 8) | 0x81,        // unrecovered read error
            ErrorKind::WriteFault => (2 << 8) | 0x80, // write fault
        };
        entry[12..14].copy_from_slice(&(sc << 1).to_le_bytes());
        entry[14..16].copy_from_slice(&0xffffu16.to_le_bytes());
        entry[16..24].copy_from_slice(&e.lba.to_le_bytes());
        entry[24..28].copy_from_slice(&NSID.to_le_bytes());
    }
    d
}

fn fw_slot_log(id: &Ident) -> Vec<u8> {
    let mut d = vec![0u8; 512];
    d[0] = 0x01;
    put_str(&mut d[8..16], &id.firmware);
    d
}

fn effects_log() -> Vec<u8> {
    let mut d = vec![0u8; 4096];
    for op in [0x02u8, 0x06, 0x09, 0x0a, 0x14] {
        d[op as usize * 4] = 0x01; // command supported
    }
    for op in [0x00u8, 0x01, 0x02, 0x08, 0x09] {
        // flush, write, read, write zeroes, DSM
        let off = 1024 + op as usize * 4;
        d[off] = 0x01;
        if matches!(op, 0x01 | 0x08 | 0x09) {
            d[off] |= 0x02; // LBA content change
        }
    }
    d
}

fn selftest_code(k: TestKind) -> u8 {
    match k {
        TestKind::Short => 1,
        TestKind::Extended => 2,
    }
}

pub fn selftest_log(h: &Health) -> Vec<u8> {
    let mut d = vec![0u8; 564];
    if let Some((kind, remaining)) = h.running {
        d[0] = selftest_code(kind);
        d[1] = 100 - remaining.min(10) * 10;
    }
    for i in 0..20 {
        d[4 + i * 28] = 0x0f; // unused entry
    }
    for (i, r) in h.selftests.iter().rev().take(20).enumerate() {
        let e = &mut d[4 + i * 28..4 + (i + 1) * 28];
        let result = match r.status {
            selftest::STATUS_OK => 0x0,
            selftest::STATUS_ABORTED => 0x1,
            _ => 0x7, // failed segment
        };
        e[0] = (selftest_code(r.kind) << 4) | result;
        e[4..12].copy_from_slice(&(r.power_on_hours as u64).to_le_bytes());
        e[12..16].copy_from_slice(&NSID.to_le_bytes());
        if let Some(lba) = r.failing_lba {
            e[1] = 1; // segment
            e[2] = 0x0f; // NSID, FLBA, SCT and SC valid
            e[16..24].copy_from_slice(&lba.to_le_bytes());
            e[24] = 2; // media error
            e[25] = 0x81; // unrecovered read error
        } else {
            e[2] = 0x01;
        }
    }
    d
}

fn get_features(id: &Ident, h: &Health, cmd: &AdminCmd) -> AdminResult {
    let fid = (cmd.cdw10 & 0xff) as u8;
    let dw0 = match fid {
        0x01 | 0x02 | 0x05 | 0x08 | 0x0a | 0x0b => 0,
        0x04 => {
            // temperature threshold: over (default) or under
            if (cmd.cdw11 >> 20) & 0x3 == 1 {
                0
            } else {
                id.warning_temp_c as u32 + 273
            }
        }
        0x06 => h.volatile_cache as u32,
        0x07 => 63 | (63 << 16),
        0x0c => {
            let mut r = AdminResult::ok(vec![0u8; 256]);
            r.dw0 = 0;
            return r;
        }
        _ => return AdminResult::error(SC_INVALID_FIELD),
    };
    let mut r = AdminResult::ok(Vec::new());
    r.dw0 = dw0;
    r
}

fn set_features(cmd: &AdminCmd) -> AdminResult {
    let fid = (cmd.cdw10 & 0xff) as u8;
    let save = cmd.cdw10 >> 31 != 0;
    if save {
        return status(SCT_COMMAND_SPECIFIC, SC_FEATURE_NOT_SAVEABLE);
    }
    match fid {
        0x02 | 0x04 | 0x05 | 0x06 | 0x08 | 0x0b | 0x0c => AdminResult::ok(Vec::new()),
        _ => AdminResult::error(SC_INVALID_FIELD),
    }
}

fn self_test(h: &Health, cmd: &AdminCmd) -> (AdminResult, Action) {
    let stc = cmd.cdw10 & 0xf;
    if stc == 0xf {
        return (AdminResult::ok(Vec::new()), Action::AbortSelfTest);
    }
    let kind = match stc {
        1 => TestKind::Short,
        2 => TestKind::Extended,
        _ => return (AdminResult::error(SC_INVALID_FIELD), Action::None),
    };
    if h.running.is_some() {
        return (
            status(SCT_COMMAND_SPECIFIC, SC_SELFTEST_IN_PROGRESS),
            Action::None,
        );
    }
    (AdminResult::ok(Vec::new()), Action::StartSelfTest(kind))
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

    fn health() -> Health {
        Health {
            temperature_k: 311,
            available_spare: 100,
            sectors_read: 2001,
            sectors_written: 1000,
            power_on_hours: 42,
            ..Default::default()
        }
    }

    fn log_cmd(lid: u32, len: u32) -> AdminCmd {
        AdminCmd {
            opcode: 0x02,
            nsid: 0xffff_ffff,
            cdw10: lid | ((len / 4 - 1) << 16),
            data_len: len,
            ..Default::default()
        }
    }

    #[test]
    fn smart_health_log() {
        let id = test_ident(DriveClass::Nvme);
        let mut h = health();
        h.available_spare = 5;
        h.read_only = true;
        let (r, _) = execute(&id, &h, &log_cmd(0x02, 512));
        let d = r.data;
        assert_eq!(d.len(), 512);
        assert_eq!(d[0], 0x09);
        assert_eq!(u16::from_le_bytes([d[1], d[2]]), 311);
        assert_eq!(d[3], 5);
        assert_eq!(u128::from_le_bytes(d[32..48].try_into().unwrap()), 3);
        assert_eq!(u128::from_le_bytes(d[48..64].try_into().unwrap()), 1);
        assert_eq!(u128::from_le_bytes(d[128..144].try_into().unwrap()), 42);
    }

    #[test]
    fn error_log_newest_first() {
        let id = test_ident(DriveClass::Nvme);
        let mut h = health();
        h.errors = vec![
            ErrorRecord {
                lba: 10,
                kind: ErrorKind::Unc,
                power_on_secs: 0,
            },
            ErrorRecord {
                lba: 20,
                kind: ErrorKind::Unc,
                power_on_secs: 0,
            },
        ];
        h.error_count = 2;
        let d = execute(&id, &h, &log_cmd(0x01, 128)).0.data;
        assert_eq!(u64::from_le_bytes(d[0..8].try_into().unwrap()), 2);
        assert_eq!(u64::from_le_bytes(d[16..24].try_into().unwrap()), 20);
        assert_eq!(u16::from_le_bytes([d[12], d[13]]) >> 1, 0x281);
        assert_eq!(
            u64::from_le_bytes(d[64 + 16..64 + 24].try_into().unwrap()),
            10
        );
    }

    #[test]
    fn selftest_command_and_log() {
        let id = test_ident(DriveClass::Nvme);
        let mut h = health();
        let st = |stc| AdminCmd {
            opcode: 0x14,
            nsid: 0xffff_ffff,
            cdw10: stc,
            ..Default::default()
        };
        assert_eq!(
            execute(&id, &h, &st(2)).1,
            Action::StartSelfTest(TestKind::Extended)
        );
        h.running = Some((TestKind::Extended, 7));
        assert_eq!(execute(&id, &h, &st(1)).0.status, DNR | 0x11d);
        assert_eq!(execute(&id, &h, &st(0xf)).1, Action::AbortSelfTest);
        h.selftests = vec![SelfTestRecord {
            kind: TestKind::Extended,
            status: selftest::STATUS_READ_FAILURE,
            remaining_tenths: 4,
            power_on_hours: 40,
            failing_lba: Some(777),
        }];
        let d = execute(&id, &h, &log_cmd(0x06, 564)).0.data;
        assert_eq!((d[0], d[1]), (2, 30));
        assert_eq!(d[4], 0x27);
        assert_eq!(u64::from_le_bytes(d[20..28].try_into().unwrap()), 777);
        assert_eq!(d[4 + 28], 0x0f);
    }

    #[test]
    fn features() {
        let id = test_ident(DriveClass::Nvme);
        let gf = |fid| AdminCmd {
            opcode: 0x0a,
            cdw10: fid,
            ..Default::default()
        };
        assert_eq!(execute(&id, &health(), &gf(0x04)).0.dw0, 82 + 273);
        assert_eq!(execute(&id, &health(), &gf(0x07)).0.dw0, 63 | 63 << 16);
        assert_eq!(
            execute(&id, &health(), &gf(0x7f)).0.status,
            DNR | SC_INVALID_FIELD
        );
    }

    #[test]
    fn log_offset_and_length() {
        let id = test_ident(DriveClass::Nvme);
        let mut c = log_cmd(0x03, 16);
        c.cdw12 = 8;
        let d = execute(&id, &health(), &c).0.data;
        assert_eq!(&d[0..8], b"FX010001");
    }

    #[test]
    fn unknown_cns() {
        let id = test_ident(DriveClass::Nvme);
        assert_eq!(identify(&id, &cmd(0x1f, 0)).status, DNR | SC_INVALID_FIELD);
    }
}
