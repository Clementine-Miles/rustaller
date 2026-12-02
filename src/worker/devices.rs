//! Driver requirements derived from devices verified in the running Live kernel.
use super::initrd_network::ResolvedLiveInterface;
use super::install::ResolvedLiveDisk;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;

pub(crate) struct ResolvedLiveDevices {
    pub disk: ResolvedLiveDisk,
    pub storage_drivers: BTreeSet<String>,
    pub network: Vec<(ResolvedLiveInterface, BTreeSet<String>)>,
}

impl ResolvedLiveDevices {
    pub fn discover(
        disk: ResolvedLiveDisk,
        interfaces: Vec<ResolvedLiveInterface>,
    ) -> Result<Self, String> {
        let storage_drivers = driver_chain(disk.sysfs_path()).map_err(|error| {
            format!(
                "cannot resolve Live storage drivers for {}: {error}",
                disk.device
            )
        })?;
        if storage_drivers.len() == 1 && storage_drivers.contains("sd_mod") {
            return Err(format!(
                "no controller driver found behind Live SCSI disk {}",
                disk.device
            ));
        }
        let mut network = Vec::with_capacity(interfaces.len());
        for interface in interfaces {
            let drivers = driver_chain(&interface.sysfs_path).map_err(|error| {
                format!(
                    "cannot resolve Live network drivers for {} ({}): {error}",
                    interface.name, interface.mac
                )
            })?;
            network.push((interface, drivers));
        }
        Ok(Self {
            disk,
            storage_drivers,
            network,
        })
    }
}

fn driver_chain(device: &Path) -> io::Result<BTreeSet<String>> {
    let device = fs::canonicalize(device)?;
    let root = Path::new("/sys/devices");
    if !device.starts_with(root) || device.starts_with(root.join("virtual")) {
        return Err(io::Error::other(
            "no physical or hypervisor device in sysfs",
        ));
    }
    let mut modules = BTreeSet::new();
    for parent in device.ancestors().take_while(|path| *path != root) {
        let driver = match fs::canonicalize(parent.join("driver")) {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let Some(driver_name) = driver.file_name().and_then(|part| part.to_str()) else {
            return Err(io::Error::other("invalid Live driver name"));
        };
        // These PCI core bindings describe bridge/fabric services rather than
        // the guest device's storage or network transport.
        if matches!(driver_name, "pcieport" | "pci_bus") {
            continue;
        }
        let name = match fs::canonicalize(parent.join("driver/module")) {
            Ok(path) => path
                .file_name()
                .and_then(|part| part.to_str())
                .map(str::to_owned)
                .ok_or_else(|| io::Error::other("invalid Live module name"))?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Built-in Live drivers may omit their module link. Their
                // driver binding still establishes what the target must have.
                match driver_name {
                    "sd" => "sd_mod",
                    "vbd" => "xen_blkfront",
                    "vif" => "xen_netfront",
                    "vmbus" => "hv_vmbus",
                    "hv_pci" => "pci_hyperv",
                    _ => driver_name,
                }
                .replace('-', "_")
            }
            Err(error) => return Err(error),
        };
        if !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            return Err(io::Error::other("invalid Live module name"));
        }
        modules.insert(name);
    }
    if modules.is_empty() {
        return Err(io::Error::other("no bound driver in sysfs device lineage"));
    }
    Ok(modules)
}
