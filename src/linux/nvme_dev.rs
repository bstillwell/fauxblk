//! NVMe passthrough ioctls on the CUSE companion device, for nvme-cli.

use std::sync::Arc;

use super::cuse::{IoctlHandler, IoctlReply, u32_at, u64_at};
use crate::drive::Drive;
use crate::proto::Ident;
use crate::proto::nvme_admin::{self, AdminCmd, NSID};

const NVME_IOCTL_ID: u32 = 0x4e40;
const NVME_IOCTL_ADMIN_CMD: u32 = 0xc048_4e41;
const NVME_IOCTL_RESET: u32 = 0x4e44;
const NVME_IOCTL_SUBSYS_RESET: u32 = 0x4e45;
const NVME_IOCTL_RESCAN: u32 = 0x4e46;
const NVME_IOCTL_ADMIN64_CMD: u32 = 0xc050_4e47;

pub struct NvmeDevice {
    drive: Arc<Drive>,
}

impl NvmeDevice {
    pub fn new(drive: Arc<Drive>) -> NvmeDevice {
        NvmeDevice { drive }
    }

    fn admin(&self, arg: u64, input: &[u8], out_size: u32, size: usize) -> IoctlReply {
        if input.is_empty() {
            return IoctlReply::Retry {
                input: vec![(arg, size as u64)],
                output: vec![],
            };
        }
        if input.len() < size {
            return IoctlReply::Error(libc::EINVAL);
        }
        let cmd = AdminCmd {
            opcode: input[0],
            nsid: u32_at(input, 4),
            cdw10: u32_at(input, 40),
            cdw11: u32_at(input, 44),
            cdw12: u32_at(input, 48),
            cdw13: u32_at(input, 52),
            cdw14: u32_at(input, 56),
            cdw15: u32_at(input, 60),
            data_len: u32_at(input, 36),
        };
        let addr = u64_at(input, 24);
        // Bits 1:0 of the opcode give the data direction.
        let to_ctrl = cmd.opcode & 1 != 0 && cmd.data_len > 0;
        let from_ctrl = cmd.opcode & 2 != 0 && cmd.data_len > 0;
        if out_size == 0 {
            let mut inp = vec![(arg, size as u64)];
            if to_ctrl {
                inp.push((addr, cmd.data_len as u64));
            }
            let mut out = vec![(arg, size as u64)];
            if from_ctrl {
                out.push((addr, cmd.data_len as u64));
            }
            return IoctlReply::Retry {
                input: inp,
                output: out,
            };
        }

        let id = Ident::from_state(&self.drive.state());
        let health = self.drive.nvme_health();
        let (r, action) = nvme_admin::execute(&id, &health, &cmd);
        self.drive.apply(action);

        let mut output = input[..size].to_vec();
        if size == 80 {
            output[72..80].copy_from_slice(&(r.dw0 as u64).to_ne_bytes());
        } else {
            output[68..72].copy_from_slice(&r.dw0.to_ne_bytes());
        }
        if from_ctrl {
            let mut data = r.data;
            data.resize(cmd.data_len as usize, 0);
            output.extend_from_slice(&data);
        }
        IoctlReply::Done {
            result: r.status as i32,
            output,
        }
    }
}

impl IoctlHandler for NvmeDevice {
    fn ioctl(&self, cmd: u32, arg: u64, input: &[u8], out_size: u32) -> IoctlReply {
        match cmd {
            NVME_IOCTL_ID => IoctlReply::Done {
                result: NSID as i32,
                output: vec![],
            },
            NVME_IOCTL_ADMIN_CMD => self.admin(arg, input, out_size, 72),
            NVME_IOCTL_ADMIN64_CMD => self.admin(arg, input, out_size, 80),
            NVME_IOCTL_RESET | NVME_IOCTL_SUBSYS_RESET | NVME_IOCTL_RESCAN => IoctlReply::Done {
                result: 0,
                output: vec![],
            },
            _ => IoctlReply::Error(libc::ENOTTY),
        }
    }
}
