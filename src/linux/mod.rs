//! Linux-only glue: the ublk block device and the CUSE companion devices
//! that management tools talk to.

pub mod cuse;
pub mod nvme_dev;
pub mod sg_dev;
pub mod ublk;

use std::sync::Arc;

use anyhow::Result;

use crate::drive::Drive;
use crate::profile::DriveClass;

/// Create the management device for a drive: /dev/fauxsgN for SATA drives
/// (use `smartctl -d sat`) or /dev/fauxnvmeN for NVMe. Returns its path.
pub fn spawn_mgmt_device(drive: Arc<Drive>, index: i32) -> Result<String> {
    let class = drive.state().profile.class;
    let name = match class {
        DriveClass::Hdd | DriveClass::SmrHm => {
            let name = format!("fauxsg{index}");
            cuse::spawn(&name, Arc::new(sg_dev::SgDevice::new(drive)))?;
            name
        }
        DriveClass::Nvme => {
            let name = format!("fauxnvme{index}");
            cuse::spawn(&name, Arc::new(nvme_dev::NvmeDevice::new(drive)))?;
            name
        }
    };
    Ok(format!("/dev/{name}"))
}
