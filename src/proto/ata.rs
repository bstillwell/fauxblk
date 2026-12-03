//! ATA commands for SATA drives: IDENTIFY DEVICE, SMART and the general
//! purpose logs. Layouts follow ACS-4.

use super::{Ident, put_str};
use crate::fault::{ErrorKind, ErrorRecord};
use crate::profile::DriveClass;
use crate::selftest::{SelfTestRecord, TestKind};

/// An ATA command as delivered by ATA PASS-THROUGH.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AtaCmd {
    pub command: u8,
    pub features: u16,
    pub count: u16,
    pub lba: u64,
    pub device: u8,
}

/// ATA output registers plus any data read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AtaResult {
    pub status: u8,
    pub error: u8,
    pub count: u16,
    pub lba: u64,
    pub device: u8,
    pub data: Vec<u8>,
}

pub const ST_DRDY: u8 = 0x40;
pub const ST_ERR: u8 = 0x01;
pub const ER_ABRT: u8 = 0x04;
const ER_UNC: u8 = 0x40;

impl AtaResult {
    fn ok(data: Vec<u8>) -> AtaResult {
        AtaResult {
            status: ST_DRDY,
            data,
            ..Default::default()
        }
    }

    pub fn abort() -> AtaResult {
        AtaResult {
            status: ST_DRDY | ST_ERR,
            error: ER_ABRT,
            ..Default::default()
        }
    }

    pub fn failed(&self) -> bool {
        self.status & ST_ERR != 0
    }
}

/// What the drive should do as a result of a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    StartSelfTest(TestKind),
    AbortSelfTest,
    SetSmart(bool),
}

/// Drive health as SMART sees it.
#[derive(Debug, Clone, Default)]
pub struct Health {
    pub power_on_secs: u64,
    pub power_cycles: u64,
    pub temperature_c: u8,
    pub reallocated: u64,
    pub reallocation_events: u64,
    pub pending: u64,
    pub reported_uncorrect: u64,
    pub corrected: u64,
    pub sectors_read: u64,
    pub sectors_written: u64,
    pub spare_sectors: u64,
    pub smart_enabled: bool,
    pub write_cache: bool,
    /// Oldest first.
    pub errors: Vec<ErrorRecord>,
    pub total_errors: u64,
    /// Oldest first.
    pub selftests: Vec<SelfTestRecord>,
    /// Self-test execution status byte (SMART data offset 363).
    pub selftest_status: u8,
    pub short_test_minutes: u16,
    pub extended_test_minutes: u16,
}

impl Health {
    fn poh_hours(&self) -> u64 {
        self.power_on_secs / 3600
    }
}

const SMART_LBA_SIG: u64 = 0xc24f00;

pub fn execute(id: &Ident, h: &Health, cmd: &AtaCmd) -> (AtaResult, Action) {
    match cmd.command {
        0xec => (AtaResult::ok(identify(id, h)), Action::None),
        0xb0 => smart(id, h, cmd),
        0x2f | 0x47 => (read_log_ext(h, cmd), Action::None),
        0xe5 => {
            // CHECK POWER MODE: active
            let mut r = AtaResult::ok(Vec::new());
            r.count = 0xff;
            (r, Action::None)
        }
        0xe7 | 0xea | 0x00 => (AtaResult::ok(Vec::new()), Action::None), // FLUSH CACHE (EXT), NOP
        _ => (AtaResult::abort(), Action::None),
    }
}

fn set_word(d: &mut [u8], w: usize, v: u16) {
    d[w * 2..w * 2 + 2].copy_from_slice(&v.to_le_bytes());
}

/// ATA strings put the first character of each pair in the high byte.
fn set_ata_str(d: &mut [u8], first_word: usize, words: usize, s: &str) {
    let mut tmp = vec![0u8; words * 2];
    put_str(&mut tmp, s);
    for i in 0..words {
        d[(first_word + i) * 2] = tmp[i * 2 + 1];
        d[(first_word + i) * 2 + 1] = tmp[i * 2];
    }
}

/// Make the 512-byte structure sum to zero with a checksum in the last byte.
fn checksum(d: &mut [u8]) {
    let sum = d[..511].iter().fold(0u8, |a, &b| a.wrapping_add(b));
    d[511] = 0u8.wrapping_sub(sum);
}

pub fn identify(id: &Ident, h: &Health) -> Vec<u8> {
    let mut d = vec![0u8; 512];
    set_word(&mut d, 0, 0x0040);
    set_word(&mut d, 1, 16383);
    set_word(&mut d, 2, 0xc837);
    set_word(&mut d, 3, 16);
    set_word(&mut d, 6, 63);
    set_ata_str(&mut d, 10, 10, &id.serial);
    set_ata_str(&mut d, 23, 4, &id.firmware);
    set_ata_str(&mut d, 27, 20, &id.model);
    set_word(&mut d, 47, 0x8010);
    set_word(&mut d, 49, 0x2f00);
    set_word(&mut d, 50, 0x4000);
    set_word(&mut d, 53, 0x0007);
    set_word(&mut d, 59, 0x0110);
    let lba28 = id.sectors.min(0x0fff_ffff) as u32;
    set_word(&mut d, 60, lba28 as u16);
    set_word(&mut d, 61, (lba28 >> 16) as u16);
    set_word(&mut d, 63, 0x0007);
    set_word(&mut d, 64, 0x0003);
    for w in 65..=68 {
        set_word(&mut d, w, 120);
    }
    set_word(&mut d, 75, 31); // NCQ depth - 1
    set_word(&mut d, 76, 0x010e); // NCQ, SATA 1.5/3/6 Gb/s
    set_word(&mut d, 77, 0x0006); // running at 6 Gb/s
    set_word(&mut d, 78, 0x004c);
    set_word(&mut d, 79, 0x0040);
    set_word(&mut d, 80, 0x0fe0); // ATA8-ACS through ACS-4
    // SMART, power management, write cache, look-ahead, buffers, NOP
    set_word(&mut d, 82, 0x7069);
    set_word(&mut d, 83, 0x7400); // 48-bit, flush cache (ext)
    set_word(&mut d, 84, 0x4123); // SMART error log, self-test, GPL, WWN
    let mut en82 = 0x7048u16;
    if h.smart_enabled {
        en82 |= 0x0001;
    }
    if h.write_cache {
        en82 |= 0x0020;
    }
    set_word(&mut d, 85, en82);
    set_word(&mut d, 86, 0xb400);
    set_word(&mut d, 87, 0x4123);
    set_word(&mut d, 88, 0x407f); // UDMA 6
    for (i, w) in (100..104).enumerate() {
        set_word(&mut d, w, (id.sectors >> (16 * i)) as u16);
    }
    let per_phys = id.physical / id.logical;
    let mut w106 = 0x4000u16;
    if per_phys > 1 {
        w106 |= 0x2000 | per_phys.trailing_zeros() as u16;
    }
    if id.logical > 512 {
        w106 |= 0x1000;
        let words = id.logical / 2;
        set_word(&mut d, 117, words as u16);
        set_word(&mut d, 118, (words >> 16) as u16);
    }
    set_word(&mut d, 106, w106);
    for i in 0..4 {
        set_word(&mut d, 108 + i, (id.wwn >> (48 - 16 * i)) as u16);
    }
    set_word(&mut d, 119, 0x4020); // READ LOG DMA EXT
    set_word(&mut d, 120, 0x4020);
    set_word(&mut d, 168, 0x0002); // 3.5"
    let rate = if id.class == DriveClass::Nvme {
        1
    } else {
        id.rpm as u16
    };
    set_word(&mut d, 217, rate);
    set_word(&mut d, 222, 0x11ff); // SATA 3.3
    d[510] = 0xa5;
    checksum(&mut d);
    d
}

fn smart(id: &Ident, h: &Health, cmd: &AtaCmd) -> (AtaResult, Action) {
    if cmd.lba & 0xffff00 != SMART_LBA_SIG {
        return (AtaResult::abort(), Action::None);
    }
    let sub = (cmd.features & 0xff) as u8;
    if !h.smart_enabled && !matches!(sub, 0xd8 | 0xda) {
        return (AtaResult::abort(), Action::None);
    }
    let log_addr = (cmd.lba & 0xff) as u8;
    let r = match sub {
        0xd0 => AtaResult::ok(smart_data(id, h)),
        0xd1 => AtaResult::ok(smart_thresholds(id)),
        0xd5 => match smart_log(h, log_addr) {
            Some(d) => AtaResult::ok(d),
            None => AtaResult::abort(),
        },
        0xd2 | 0xdb => AtaResult::ok(Vec::new()), // autosave, auto offline
        0xd8 => return (AtaResult::ok(Vec::new()), Action::SetSmart(true)),
        0xd9 => return (AtaResult::ok(Vec::new()), Action::SetSmart(false)),
        0xda => {
            let mut r = AtaResult::ok(Vec::new());
            r.lba = if threshold_exceeded(id, h) {
                0x2cf400
            } else {
                SMART_LBA_SIG
            };
            r
        }
        0xd4 => {
            let action = match log_addr {
                0x01 | 0x81 => Action::StartSelfTest(TestKind::Short),
                0x02 | 0x82 => Action::StartSelfTest(TestKind::Extended),
                0x7f => Action::AbortSelfTest,
                0x00 => Action::None,
                _ => return (AtaResult::abort(), Action::None),
            };
            return (AtaResult::ok(Vec::new()), action);
        }
        _ => AtaResult::abort(),
    };
    (r, Action::None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Style {
    Seagate,
    Hgst,
    Toshiba,
    WdConsumer,
    Generic,
}

fn style(id: &Ident) -> Style {
    let m = id.model.as_str();
    if m.starts_with("ST") {
        Style::Seagate
    } else if m.starts_with("TOSHIBA") {
        Style::Toshiba
    } else if m.starts_with("WDC  W") || m.starts_with("HGST") {
        Style::Hgst
    } else if m.starts_with("WDC WD") {
        Style::WdConsumer
    } else {
        Style::Generic
    }
}

struct Attr {
    id: u8,
    flags: u16,
    value: u8,
    worst: u8,
    raw: u64,
    threshold: u8,
}

const PREFAIL: u16 = 0x0001;

fn attributes(id: &Ident, h: &Health) -> Vec<Attr> {
    let s = style(id);
    let poh = h.poh_hours();
    let cycles = h.power_cycles.max(1);
    let realloc_value = 100u64
        .saturating_sub(99 * h.reallocated / h.spare_sectors.max(1))
        .max(1) as u8;
    let realloc_thresh = if s == Style::Seagate { 10 } else { 5 };
    let temp = h.temperature_c;
    let a = |id, flags, value, raw, threshold| Attr {
        id,
        flags,
        value,
        worst: value,
        raw,
        threshold,
    };
    let reads = h.sectors_read / 8 + 1;
    // Seagate packs an error count into the top 16 bits of the raw value
    // and an operation count into the low 32.
    let seagate_rate = |errors: u64, ops: u64| (errors << 32) | (ops & 0xffff_ffff);

    let mut v = vec![match s {
        Style::Seagate => a(1, 0x000f, 80, seagate_rate(h.reported_uncorrect, reads), 44),
        _ => a(1, 0x000b, 100, h.reported_uncorrect, 16),
    }];
    if matches!(s, Style::Hgst | Style::Toshiba) {
        v.push(a(2, 0x0005, 100, 0, 54));
    }
    v.push(a(3, 0x0003, 95, 0, 1));
    v.push(a(4, 0x0032, 100, cycles, 20));
    v.push(a(5, 0x0033, realloc_value, h.reallocated, realloc_thresh));
    v.push(match s {
        Style::Seagate => a(7, 0x000f, 80, seagate_rate(0, reads * 3), 45),
        _ => a(7, 0x000b, 100, 0, 67),
    });
    if matches!(s, Style::Hgst | Style::Toshiba) {
        v.push(a(8, 0x0005, 100, 0, 20));
    }
    v.push(a(9, 0x0032, (100 - (poh / 876).min(99)) as u8, poh, 0));
    v.push(a(10, 0x0013, 100, 0, 97));
    if s == Style::WdConsumer {
        v.push(a(11, 0x0032, 100, 0, 0));
    }
    v.push(a(12, 0x0032, 100, cycles, 20));
    if s == Style::Seagate {
        v.push(a(
            187,
            0x0032,
            (100u64.saturating_sub(h.reported_uncorrect)).max(1) as u8,
            h.reported_uncorrect,
            0,
        ));
        v.push(a(188, 0x0032, 100, 0, 0));
        v.push(a(
            190,
            0x0022,
            100 - temp,
            temp as u64 | ((temp as u64 + 6) << 16 | 22 << 24),
            40,
        ));
    }
    v.push(a(192, 0x0032, 100, cycles - 1, 0));
    v.push(a(193, 0x0032, 100, cycles * 4, 0));
    v.push(a(
        194,
        0x0022,
        temp,
        temp as u64 | (20 << 16) | ((temp as u64 + 6) << 32),
        0,
    ));
    if s == Style::Seagate {
        v.push(a(195, 0x001a, 80, seagate_rate(0, h.corrected + reads), 0));
    } else if s != Style::Generic {
        v.push(a(196, 0x0032, realloc_value, h.reallocation_events, 0));
    }
    v.push(a(197, 0x0012, 100, h.pending, 0));
    v.push(a(198, 0x0010, 100, h.pending, 0));
    v.push(a(199, 0x003e, 200, 0, 0));
    if s == Style::WdConsumer {
        v.push(a(200, 0x0008, 100, 0, 0));
    }
    if matches!(s, Style::Seagate | Style::Toshiba) {
        v.push(a(241, 0x0000, 100, h.sectors_written, 0));
        v.push(a(242, 0x0000, 100, h.sectors_read, 0));
    }
    v
}

fn threshold_exceeded(id: &Ident, h: &Health) -> bool {
    attributes(id, h)
        .iter()
        .any(|a| a.flags & PREFAIL != 0 && a.threshold > 0 && a.value <= a.threshold)
}

pub fn smart_data(id: &Ident, h: &Health) -> Vec<u8> {
    let mut d = vec![0u8; 512];
    d[0..2].copy_from_slice(&0x0010u16.to_le_bytes());
    for (i, a) in attributes(id, h).iter().take(30).enumerate() {
        let e = &mut d[2 + i * 12..14 + i * 12];
        e[0] = a.id;
        e[1..3].copy_from_slice(&a.flags.to_le_bytes());
        e[3] = a.value;
        e[4] = a.worst;
        e[5..11].copy_from_slice(&a.raw.to_le_bytes()[..6]);
    }
    d[362] = 0x82; // offline collection completed, auto offline on
    d[363] = h.selftest_status;
    d[364..366].copy_from_slice(&600u16.to_le_bytes());
    d[367] = 0x1b; // offline immediate, auto offline, scanning, self-tests
    d[368..370].copy_from_slice(&0x0003u16.to_le_bytes());
    d[370] = 0x01; // error logging
    d[372] = h.short_test_minutes.min(255) as u8;
    if h.extended_test_minutes >= 255 {
        d[373] = 0xff;
        d[375..377].copy_from_slice(&h.extended_test_minutes.to_le_bytes());
    } else {
        d[373] = h.extended_test_minutes as u8;
    }
    checksum(&mut d);
    d
}

pub fn smart_thresholds(id: &Ident) -> Vec<u8> {
    let mut d = vec![0u8; 512];
    d[0..2].copy_from_slice(&0x0010u16.to_le_bytes());
    for (i, a) in attributes(id, &Health::default())
        .iter()
        .take(30)
        .enumerate()
    {
        d[2 + i * 12] = a.id;
        d[3 + i * 12] = a.threshold;
    }
    checksum(&mut d);
    d
}

const SMART_LOGS: &[(u8, u16)] = &[(0x01, 1), (0x06, 1)];
const GP_LOGS: &[(u8, u16)] = &[(0x03, 1), (0x07, 1)];

fn log_directory(logs: &[(u8, u16)]) -> Vec<u8> {
    let mut d = vec![0u8; 512];
    d[0..2].copy_from_slice(&1u16.to_le_bytes());
    for &(addr, pages) in logs {
        d[addr as usize * 2..addr as usize * 2 + 2].copy_from_slice(&pages.to_le_bytes());
    }
    d
}

fn smart_log(h: &Health, addr: u8) -> Option<Vec<u8>> {
    match addr {
        0x00 => Some(log_directory(SMART_LOGS)),
        0x01 => Some(summary_error_log(h)),
        0x06 => Some(selftest_log(h)),
        _ => None,
    }
}

fn read_log_ext(h: &Health, cmd: &AtaCmd) -> AtaResult {
    let addr = (cmd.lba & 0xff) as u8;
    let page = (cmd.lba >> 8) & 0xffff;
    if page != 0 || cmd.count != 1 {
        return AtaResult::abort();
    }
    match addr {
        0x00 => AtaResult::ok(log_directory(GP_LOGS)),
        0x03 => AtaResult::ok(ext_error_log(h)),
        0x07 => AtaResult::ok(ext_selftest_log(h)),
        _ => AtaResult::abort(),
    }
}

/// Command and error register values for a logged error.
fn error_regs(e: &ErrorRecord) -> (u8, u8, u8) {
    match e.kind {
        ErrorKind::Unc => (0x60, ER_UNC, 0x41), // READ FPDMA QUEUED
        ErrorKind::WriteFault => (0x61, ER_ABRT, 0x51), // WRITE FPDMA QUEUED
    }
}

fn summary_error_log(h: &Health) -> Vec<u8> {
    let mut d = vec![0u8; 512];
    d[0] = 1;
    let recent: Vec<_> = h.errors.iter().rev().take(5).collect();
    if !recent.is_empty() {
        d[1] = 1;
    }
    // entry 1 is the most recent, then the circular buffer wraps backwards
    for (i, e) in recent.iter().enumerate() {
        let slot = (5 - i) % 5;
        let base = 2 + slot * 90;
        let (cmd, err, status) = error_regs(e);
        let ms = (e.power_on_secs * 1000) as u32;
        let lba = e.lba;
        // last command before the error
        let c = &mut d[base + 48..base + 60];
        c[1] = 0x08; // features: sector count for FPDMA
        c[2] = 0x08;
        c[3] = lba as u8;
        c[4] = (lba >> 8) as u8;
        c[5] = (lba >> 16) as u8;
        c[6] = 0x40 | ((lba >> 24) & 0x0f) as u8;
        c[7] = cmd;
        c[8..12].copy_from_slice(&ms.to_le_bytes());
        let ed = &mut d[base + 60..base + 90];
        ed[1] = err;
        ed[3] = lba as u8;
        ed[4] = (lba >> 8) as u8;
        ed[5] = (lba >> 16) as u8;
        ed[6] = 0x40 | ((lba >> 24) & 0x0f) as u8;
        ed[7] = status;
        ed[27] = 0x03; // state: active or idle
        ed[28..30].copy_from_slice(&((e.power_on_secs / 3600) as u16).to_le_bytes());
    }
    // with entries written in reverse, the newest sits in slot 0 (index 1)
    d[452..454].copy_from_slice(&(h.total_errors.min(0xffff) as u16).to_le_bytes());
    checksum(&mut d);
    d
}

fn ext_error_log(h: &Health) -> Vec<u8> {
    let mut d = vec![0u8; 512];
    d[0] = 1;
    let recent: Vec<_> = h.errors.iter().rev().take(4).collect();
    if !recent.is_empty() {
        d[2..4].copy_from_slice(&1u16.to_le_bytes());
    }
    for (i, e) in recent.iter().enumerate() {
        let slot = (4 - i) % 4;
        let base = 4 + slot * 124;
        let (cmd, err, status) = error_regs(e);
        let lba = e.lba.to_le_bytes();
        let c = &mut d[base + 72..base + 90];
        c[1] = 0x08;
        c[3] = 0x08;
        c[5] = lba[0];
        c[6] = lba[3];
        c[7] = lba[1];
        c[8] = lba[4];
        c[9] = lba[2];
        c[10] = lba[5];
        c[11] = 0x40;
        c[12] = cmd;
        c[14..18].copy_from_slice(&((e.power_on_secs * 1000) as u32).to_le_bytes());
        let ed = &mut d[base + 90..base + 124];
        ed[1] = err;
        ed[4] = lba[0];
        ed[5] = lba[3];
        ed[6] = lba[1];
        ed[7] = lba[4];
        ed[8] = lba[2];
        ed[9] = lba[5];
        ed[10] = 0x40;
        ed[11] = status;
        ed[31] = 0x03;
        ed[32..34].copy_from_slice(&((e.power_on_secs / 3600) as u16).to_le_bytes());
    }
    d[500..502].copy_from_slice(&(h.total_errors.min(0xffff) as u16).to_le_bytes());
    checksum(&mut d);
    d
}

fn test_number(r: &SelfTestRecord) -> u8 {
    match r.kind {
        TestKind::Short => 0x01,
        TestKind::Extended => 0x02,
    }
}

fn status_byte(r: &SelfTestRecord) -> u8 {
    (r.status << 4) | (r.remaining_tenths & 0x0f)
}

fn selftest_log(h: &Health) -> Vec<u8> {
    let mut d = vec![0u8; 512];
    d[0..2].copy_from_slice(&1u16.to_le_bytes());
    for (i, r) in h.selftests.iter().rev().take(21).rev().enumerate() {
        let e = &mut d[2 + i * 24..26 + i * 24];
        e[0] = test_number(r);
        e[1] = status_byte(r);
        e[2..4].copy_from_slice(&(r.power_on_hours.min(0xffff) as u16).to_le_bytes());
        let lba = r
            .failing_lba
            .map_or(0xffff_ffff, |l| l.min(0xffff_fffe) as u32);
        e[5..9].copy_from_slice(&lba.to_le_bytes());
    }
    d[508] = h.selftests.len().min(21) as u8;
    checksum(&mut d);
    d
}

fn ext_selftest_log(h: &Health) -> Vec<u8> {
    let mut d = vec![0u8; 512];
    d[0] = 1;
    let entries: Vec<_> = h.selftests.iter().rev().take(19).rev().collect();
    for (i, r) in entries.iter().enumerate() {
        let e = &mut d[4 + i * 26..30 + i * 26];
        e[0] = test_number(r);
        e[1] = status_byte(r);
        e[2..4].copy_from_slice(&(r.power_on_hours.min(0xffff) as u16).to_le_bytes());
        let lba = r.failing_lba.unwrap_or(0xffff_ffff_ffff);
        e[5..11].copy_from_slice(&lba.to_le_bytes()[..6]);
    }
    d[2..4].copy_from_slice(&(entries.len() as u16).to_le_bytes());
    checksum(&mut d);
    d
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::test_ident;

    fn health() -> Health {
        Health {
            power_on_secs: 1234 * 3600,
            power_cycles: 7,
            temperature_c: 38,
            spare_sectors: 100,
            smart_enabled: true,
            write_cache: true,
            short_test_minutes: 2,
            extended_test_minutes: 1500,
            ..Default::default()
        }
    }

    fn smart_cmd(sub: u8, log: u8) -> AtaCmd {
        AtaCmd {
            command: 0xb0,
            features: sub as u16,
            count: 1,
            lba: SMART_LBA_SIG | log as u64,
            device: 0,
        }
    }

    fn sums_to_zero(d: &[u8]) -> bool {
        d.iter().fold(0u8, |a, &b| a.wrapping_add(b)) == 0
    }

    fn word(d: &[u8], w: usize) -> u16 {
        u16::from_le_bytes([d[w * 2], d[w * 2 + 1]])
    }

    #[test]
    fn identify_layout() {
        let id = test_ident(DriveClass::Hdd);
        let d = identify(&id, &health());
        assert_eq!(d.len(), 512);
        assert!(sums_to_zero(&d));
        assert_eq!(d[510], 0xa5);
        // "FAUX HDD 8TB" byte-swapped per word
        assert_eq!(&d[54..58], b"AFXU");
        let lba48 = (0..4).fold(0u64, |a, i| a | (word(&d, 100 + i) as u64) << (16 * i));
        assert_eq!(lba48, id.sectors);
        assert_eq!(word(&d, 106), 0x6003);
        assert_eq!(word(&d, 217), 7200);
        assert_eq!(word(&d, 85) & 1, 1);
        let wwn = (0..4).fold(0u64, |a, i| (a << 16) | word(&d, 108 + i) as u64);
        assert_eq!(wwn, id.wwn);
    }

    #[test]
    fn identify_4kn() {
        let id = test_ident(DriveClass::SmrHm);
        let d = identify(&id, &health());
        assert_eq!(word(&d, 106), 0x5000);
        assert_eq!(word(&d, 117), 2048);
    }

    #[test]
    fn smart_data_and_thresholds() {
        let id = test_ident(DriveClass::Hdd);
        let mut h = health();
        h.pending = 3;
        let (r, _) = execute(&id, &h, &smart_cmd(0xd0, 0));
        let d = r.data;
        assert!(sums_to_zero(&d));
        let attr = |n: u8| {
            (0..30)
                .map(|i| &d[2 + i * 12..14 + i * 12])
                .find(|e| e[0] == n)
                .unwrap()
        };
        assert_eq!(attr(9)[5..7], 1234u16.to_le_bytes());
        assert_eq!(attr(197)[5], 3);
        assert_eq!(attr(194)[5], 38);
        assert_eq!(d[373], 0xff);
        assert_eq!(u16::from_le_bytes([d[375], d[376]]), 1500);

        let (t, _) = execute(&id, &h, &smart_cmd(0xd1, 0));
        assert!(sums_to_zero(&t.data));
        assert_eq!(t.data[2], 1);
    }

    #[test]
    fn return_status_flips_when_spares_are_used_up() {
        let id = test_ident(DriveClass::Hdd);
        let mut h = health();
        let (r, _) = execute(&id, &h, &smart_cmd(0xda, 0));
        assert_eq!(r.lba, SMART_LBA_SIG);
        h.reallocated = 96;
        let (r, _) = execute(&id, &h, &smart_cmd(0xda, 0));
        assert_eq!(r.lba, 0x2cf400);
    }

    #[test]
    fn smart_needs_the_signature_and_being_enabled() {
        let id = test_ident(DriveClass::Hdd);
        let mut h = health();
        let mut c = smart_cmd(0xd0, 0);
        c.lba = 0;
        assert!(execute(&id, &h, &c).0.failed());
        h.smart_enabled = false;
        assert!(execute(&id, &h, &smart_cmd(0xd0, 0)).0.failed());
        assert_eq!(
            execute(&id, &h, &smart_cmd(0xd8, 0)).1,
            Action::SetSmart(true)
        );
    }

    #[test]
    fn error_logs_show_latest_error() {
        let id = test_ident(DriveClass::Hdd);
        let mut h = health();
        h.errors = vec![
            ErrorRecord {
                lba: 0x1234,
                kind: ErrorKind::Unc,
                power_on_secs: 3600,
            },
            ErrorRecord {
                lba: 0x01_2345_6789,
                kind: ErrorKind::Unc,
                power_on_secs: 7200,
            },
        ];
        h.total_errors = 2;
        let d = execute(&id, &h, &smart_cmd(0xd5, 0x01)).0.data;
        assert!(sums_to_zero(&d));
        assert_eq!(d[1], 1);
        // newest in entry 1: error register UNC, low LBA bits
        assert_eq!(d[2 + 61], ER_UNC);
        assert_eq!(d[2 + 63], 0x89);
        assert_eq!(u16::from_le_bytes([d[452], d[453]]), 2);

        let c = AtaCmd {
            command: 0x2f,
            count: 1,
            lba: 0x03,
            ..Default::default()
        };
        let d = execute(&id, &h, &c).0.data;
        assert!(sums_to_zero(&d));
        let ed = &d[4 + 90..4 + 124];
        let lba = [ed[4], ed[6], ed[8], ed[5], ed[7], ed[9]];
        assert_eq!(&lba, &0x01_2345_6789u64.to_le_bytes()[..6]);
    }

    #[test]
    fn selftest_execution_and_log() {
        let id = test_ident(DriveClass::Hdd);
        let mut h = health();
        assert_eq!(
            execute(&id, &h, &smart_cmd(0xd4, 0x02)).1,
            Action::StartSelfTest(TestKind::Extended)
        );
        assert_eq!(
            execute(&id, &h, &smart_cmd(0xd4, 0x7f)).1,
            Action::AbortSelfTest
        );
        h.selftests = vec![SelfTestRecord {
            kind: TestKind::Short,
            status: 7,
            remaining_tenths: 9,
            power_on_hours: 1200,
            failing_lba: Some(4096),
        }];
        let d = execute(&id, &h, &smart_cmd(0xd5, 0x06)).0.data;
        assert!(sums_to_zero(&d));
        assert_eq!((d[2], d[3]), (0x01, 0x79));
        assert_eq!(u32::from_le_bytes(d[7..11].try_into().unwrap()), 4096);
        assert_eq!(d[508], 1);
    }

    #[test]
    fn vendor_attribute_sets() {
        let mut id = test_ident(DriveClass::Hdd);
        id.model = "ST18000NM000J-2TV103".into();
        let ids: Vec<u8> = attributes(&id, &health()).iter().map(|a| a.id).collect();
        assert!(ids.contains(&187) && ids.contains(&195) && !ids.contains(&2));
        id.model = "WDC  WUH721818ALE6L4".into();
        let ids: Vec<u8> = attributes(&id, &health()).iter().map(|a| a.id).collect();
        assert!(ids.contains(&2) && ids.contains(&196) && !ids.contains(&187));
    }
}
