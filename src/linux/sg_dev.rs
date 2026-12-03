//! SG_IO on the CUSE companion device, so smartctl can talk to SATA
//! drives. Takes apart the sg_io_hdr the caller passed, runs the CDB and
//! fills the header, data and sense buffers back in.

use std::sync::Arc;
use std::time::Instant;

use super::cuse::{IoctlHandler, IoctlReply, u32_at, u64_at};
use crate::drive::Drive;
use crate::proto::Ident;
use crate::proto::scsi::{self, ScsiResult};

const SG_IO: u32 = 0x2285;
const SG_GET_VERSION_NUM: u32 = 0x2282;
const SG_VERSION: i32 = 30527;

/// sizeof(struct sg_io_hdr) on 64-bit.
const HDR: usize = 88;

const SG_DXFER_TO_DEV: i32 = -2;
const SG_DXFER_FROM_DEV: i32 = -3;
const SG_DXFER_TO_FROM_DEV: i32 = -4;
const DRIVER_SENSE: u16 = 0x08;
const SG_INFO_CHECK: u32 = 0x1;

pub struct SgDevice {
    drive: Arc<Drive>,
}

impl SgDevice {
    pub fn new(drive: Arc<Drive>) -> SgDevice {
        SgDevice { drive }
    }

    fn run(&self, cdb: &[u8], data_out: &[u8], data_in_len: usize) -> ScsiResult {
        let id = Ident::from_state(&self.drive.state());
        let _ = data_out;
        scsi::execute(&id, cdb, data_in_len)
    }
}

struct Hdr {
    direction: i32,
    cmd_len: usize,
    mx_sb_len: usize,
    iovec_count: u16,
    dxfer_len: usize,
    dxferp: u64,
    cmdp: u64,
    sbp: u64,
}

impl Hdr {
    fn parse(b: &[u8]) -> Option<Hdr> {
        if b.len() < HDR || b[0] != b'S' {
            return None;
        }
        Some(Hdr {
            direction: u32_at(b, 4) as i32,
            cmd_len: b[8] as usize,
            mx_sb_len: b[9] as usize,
            iovec_count: u16::from_ne_bytes([b[10], b[11]]),
            dxfer_len: u32_at(b, 12) as usize,
            dxferp: u64_at(b, 16),
            cmdp: u64_at(b, 24),
            sbp: u64_at(b, 32),
        })
    }

    fn data_out(&self) -> bool {
        self.direction == SG_DXFER_TO_DEV && self.dxfer_len > 0
    }

    fn data_in(&self) -> bool {
        matches!(self.direction, SG_DXFER_FROM_DEV | SG_DXFER_TO_FROM_DEV) && self.dxfer_len > 0
    }
}

impl IoctlHandler for SgDevice {
    fn ioctl(&self, cmd: u32, arg: u64, input: &[u8], out_size: u32) -> IoctlReply {
        match cmd {
            SG_GET_VERSION_NUM if out_size == 0 => IoctlReply::Retry {
                input: vec![],
                output: vec![(arg, 4)],
            },
            SG_GET_VERSION_NUM => IoctlReply::Done {
                result: 0,
                output: SG_VERSION.to_ne_bytes().to_vec(),
            },
            SG_IO => self.sg_io(arg, input, out_size),
            _ => IoctlReply::Error(libc::ENOTTY),
        }
    }
}

impl SgDevice {
    fn sg_io(&self, arg: u64, input: &[u8], out_size: u32) -> IoctlReply {
        // Round 1: fetch the header.
        if input.is_empty() {
            return IoctlReply::Retry {
                input: vec![(arg, HDR as u64)],
                output: vec![],
            };
        }
        let Some(h) = Hdr::parse(input) else {
            return IoctlReply::Error(libc::EINVAL);
        };
        if h.iovec_count != 0 || h.cmd_len == 0 || h.cmd_len > 16 {
            return IoctlReply::Error(libc::EINVAL);
        }
        // Round 2: fetch the CDB and any outgoing data, and say where the
        // results go.
        if out_size == 0 {
            let mut inp = vec![(arg, HDR as u64), (h.cmdp, h.cmd_len as u64)];
            if h.data_out() {
                inp.push((h.dxferp, h.dxfer_len as u64));
            }
            let mut out = vec![(arg, HDR as u64)];
            if h.data_in() {
                out.push((h.dxferp, h.dxfer_len as u64));
            }
            if h.mx_sb_len > 0 {
                out.push((h.sbp, h.mx_sb_len as u64));
            }
            return IoctlReply::Retry {
                input: inp,
                output: out,
            };
        }
        // Round 3: run it.
        let Some(cdb) = input.get(HDR..HDR + h.cmd_len) else {
            return IoctlReply::Error(libc::EINVAL);
        };
        let data_out = if h.data_out() {
            &input[HDR + h.cmd_len..]
        } else {
            &[][..]
        };
        let start = Instant::now();
        let data_in_len = if h.data_in() { h.dxfer_len } else { 0 };
        let r = self.run(cdb, data_out, data_in_len);

        let mut hdr = input[..HDR].to_vec();
        let sb_len = r.sense.len().min(h.mx_sb_len);
        hdr[64] = r.status;
        hdr[65] = r.status >> 1;
        hdr[66] = 0;
        hdr[67] = sb_len as u8;
        hdr[68..70].copy_from_slice(&0u16.to_ne_bytes());
        let driver_status = if sb_len > 0 { DRIVER_SENSE } else { 0 };
        hdr[70..72].copy_from_slice(&driver_status.to_ne_bytes());
        let resid = (data_in_len - r.data.len().min(data_in_len)) as i32;
        hdr[72..76].copy_from_slice(&resid.to_ne_bytes());
        hdr[76..80].copy_from_slice(&(start.elapsed().as_millis() as u32).to_ne_bytes());
        let info = if r.status != 0 { SG_INFO_CHECK } else { 0 };
        hdr[80..84].copy_from_slice(&info.to_ne_bytes());

        let mut output = hdr;
        if h.data_in() {
            let mut data = r.data;
            data.resize(h.dxfer_len, 0);
            output.extend_from_slice(&data);
        }
        if h.mx_sb_len > 0 {
            let mut sense = r.sense;
            sense.resize(h.mx_sb_len, 0);
            output.extend_from_slice(&sense);
        }
        IoctlReply::Done { result: 0, output }
    }
}
