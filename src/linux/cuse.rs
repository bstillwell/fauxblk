//! A minimal CUSE (character device in userspace) server.
//!
//! Management tools talk to drives through ioctls: SG_IO for smartctl,
//! NVME_IOCTL_ADMIN_CMD for nvme-cli. ublk block devices can't carry those,
//! so each drive also gets a character device served from here. Only what
//! those tools need is implemented: open, release and ioctl, including the
//! "unrestricted" ioctl retry dance that lets us follow pointers inside the
//! ioctl argument.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::sync::Arc;

use anyhow::{Context, Result};

const FUSE_KERNEL_VERSION: u32 = 7;
const FUSE_KERNEL_MINOR_VERSION: u32 = 31;

const FUSE_OPEN: u32 = 14;
const FUSE_READ: u32 = 15;
const FUSE_WRITE: u32 = 16;
const FUSE_RELEASE: u32 = 18;
const FUSE_FLUSH: u32 = 25;
const FUSE_INTERRUPT: u32 = 36;
const FUSE_DESTROY: u32 = 38;
const FUSE_IOCTL: u32 = 39;
const CUSE_INIT: u32 = 4096;

const CUSE_UNRESTRICTED_IOCTL: u32 = 1 << 0;
const FOPEN_DIRECT_IO: u32 = 1 << 0;
const FUSE_IOCTL_RETRY: u32 = 1 << 2;
const FUSE_IOCTL_32BIT: u32 = 1 << 3;

const IN_HEADER: usize = 40;
const OUT_HEADER: usize = 16;
const MAX_WRITE: u32 = 128 * 1024;

/// What an ioctl handler wants to happen next.
pub enum IoctlReply {
    /// Ask the kernel to fetch these (address, length) ranges from the
    /// caller and call us again, with room to write back to `output`.
    Retry {
        input: Vec<(u64, u64)>,
        output: Vec<(u64, u64)>,
    },
    /// Finished: return `result` from ioctl() and scatter `output` over the
    /// output ranges from the last retry.
    Done { result: i32, output: Vec<u8> },
    /// Fail with this (positive) errno.
    Error(i32),
}

pub trait IoctlHandler: Send + Sync + 'static {
    /// Handle one round of an ioctl. `input` is the concatenation of the
    /// input ranges requested by the previous `Retry` (empty on the first
    /// call) and `out_size` the total size of its output ranges.
    fn ioctl(&self, cmd: u32, arg: u64, input: &[u8], out_size: u32) -> IoctlReply;
}

/// Create /dev/`name` and serve it on a background thread. The device goes
/// away when the process exits.
pub fn spawn(name: &str, handler: Arc<dyn IoctlHandler>) -> Result<()> {
    let dev = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/cuse")
        .context("opening /dev/cuse (is the cuse module loaded?)")?;
    let name = name.to_string();
    std::thread::Builder::new()
        .name(format!("cuse-{name}"))
        .spawn(move || {
            if let Err(e) = serve(dev, &name, handler) {
                log::error!("/dev/{name}: {e:#}");
            }
        })?;
    Ok(())
}

fn serve(mut dev: File, name: &str, handler: Arc<dyn IoctlHandler>) -> Result<()> {
    let mut buf = vec![0u8; MAX_WRITE as usize + 4096];
    loop {
        let n = match dev.read(&mut buf) {
            Ok(n) => n,
            Err(e) if e.raw_os_error() == Some(libc::ENODEV) => return Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) =>
            {
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        if n < IN_HEADER {
            continue;
        }
        let opcode = u32_at(&buf, 4);
        let unique = u64_at(&buf, 8);
        let body = &buf[IN_HEADER..n];
        let reply = match opcode {
            CUSE_INIT => {
                let reply = init_reply(body, name);
                log::info!("serving /dev/{name}");
                Ok(reply)
            }
            FUSE_OPEN => {
                let mut out = vec![0u8; 16];
                out[8..12].copy_from_slice(&FOPEN_DIRECT_IO.to_ne_bytes());
                Ok(out)
            }
            FUSE_RELEASE | FUSE_FLUSH => Ok(Vec::new()),
            FUSE_IOCTL => ioctl(body, &*handler),
            FUSE_READ | FUSE_WRITE => Err(libc::EINVAL),
            FUSE_INTERRUPT => continue,
            FUSE_DESTROY => return Ok(()),
            _ => Err(libc::ENOSYS),
        };
        write_reply(&mut dev, unique, reply)?;
    }
}

fn init_reply(body: &[u8], name: &str) -> Vec<u8> {
    let kernel_minor = if body.len() >= 8 { u32_at(body, 4) } else { 0 };
    let mut out = vec![0u8; 72]; // sizeof(struct cuse_init_out)
    out[0..4].copy_from_slice(&FUSE_KERNEL_VERSION.to_ne_bytes());
    out[4..8].copy_from_slice(&FUSE_KERNEL_MINOR_VERSION.min(kernel_minor).to_ne_bytes());
    out[12..16].copy_from_slice(&CUSE_UNRESTRICTED_IOCTL.to_ne_bytes());
    out[16..20].copy_from_slice(&MAX_WRITE.to_ne_bytes()); // max_read
    out[20..24].copy_from_slice(&MAX_WRITE.to_ne_bytes()); // max_write
    // dev_major/minor 0: let the kernel pick
    out.extend_from_slice(format!("DEVNAME={name}\0").as_bytes());
    out
}

fn ioctl(body: &[u8], handler: &dyn IoctlHandler) -> Result<Vec<u8>, i32> {
    if body.len() < 32 {
        return Err(libc::EINVAL);
    }
    let flags = u32_at(body, 8);
    let cmd = u32_at(body, 12);
    let arg = u64_at(body, 16);
    let in_size = u32_at(body, 24) as usize;
    let out_size = u32_at(body, 28);
    if flags & FUSE_IOCTL_32BIT != 0 {
        // pointer layouts below assume a 64-bit caller
        return Err(libc::ENOTTY);
    }
    let input = body.get(32..32 + in_size).ok_or(libc::EINVAL)?;
    match handler.ioctl(cmd, arg, input, out_size) {
        IoctlReply::Error(e) => Err(e),
        IoctlReply::Retry { input, output } => {
            let mut out = vec![0u8; 16];
            out[4..8].copy_from_slice(&FUSE_IOCTL_RETRY.to_ne_bytes());
            out[8..12].copy_from_slice(&(input.len() as u32).to_ne_bytes());
            out[12..16].copy_from_slice(&(output.len() as u32).to_ne_bytes());
            for (base, len) in input.iter().chain(output.iter()) {
                out.extend_from_slice(&base.to_ne_bytes());
                out.extend_from_slice(&len.to_ne_bytes());
            }
            Ok(out)
        }
        IoctlReply::Done { result, output } => {
            if output.len() > out_size as usize {
                log::error!(
                    "ioctl {cmd:#x}: reply of {} bytes exceeds {out_size}",
                    output.len()
                );
                return Err(libc::EIO);
            }
            let mut out = vec![0u8; 16];
            out[0..4].copy_from_slice(&result.to_ne_bytes());
            out.extend_from_slice(&output);
            Ok(out)
        }
    }
}

fn write_reply(dev: &mut File, unique: u64, reply: Result<Vec<u8>, i32>) -> io::Result<()> {
    let (error, body) = match reply {
        Ok(b) => (0i32, b),
        Err(e) => (-e, Vec::new()),
    };
    let mut msg = Vec::with_capacity(OUT_HEADER + body.len());
    msg.extend_from_slice(&((OUT_HEADER + body.len()) as u32).to_ne_bytes());
    msg.extend_from_slice(&error.to_ne_bytes());
    msg.extend_from_slice(&unique.to_ne_bytes());
    msg.extend_from_slice(&body);
    match dev.write(&msg) {
        Ok(_) => Ok(()),
        // the request was interrupted and has gone away
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(()),
        Err(e) => Err(e),
    }
}

pub(crate) fn u32_at(b: &[u8], off: usize) -> u32 {
    u32::from_ne_bytes(b[off..off + 4].try_into().unwrap())
}

pub(crate) fn u64_at(b: &[u8], off: usize) -> u64 {
    u64::from_ne_bytes(b[off..off + 8].try_into().unwrap())
}
