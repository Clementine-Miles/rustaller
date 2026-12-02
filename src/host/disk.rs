use crate::command::{CommandInput, CommandRunner, CommandSpec, OutputMode};
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

#[derive(Debug)]
pub enum DiskError {
    Command(io::Error),
    CommandFailed {
        program: &'static str,
        status: Option<i32>,
    },
    RootDeviceNotFound,
    InvalidLsblkOutput,
    NoRootDisks,
    AmbiguousRootDisks(Vec<String>),
    InvalidDiskSelection(String),
    InvalidDiskDevice(PathBuf),
    InvalidPartitionTableId,
}

impl fmt::Display for DiskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Command(error) => write!(f, "Disk discovery command failed to start: {error}"),
            Self::CommandFailed { program, status } => {
                write!(
                    f,
                    "Disk discovery command {program} failed with status {status:?}"
                )
            }
            Self::RootDeviceNotFound => f.write_str("Cannot determine the root filesystem device"),
            Self::InvalidLsblkOutput => f.write_str("Cannot parse lsblk disk inventory"),
            Self::NoRootDisks => f.write_str("No physical disk found for the root filesystem"),
            Self::AmbiguousRootDisks(disks) => {
                write!(
                    f,
                    "Root filesystem spans multiple disks: {}",
                    disks.join(", ")
                )
            }
            Self::InvalidDiskSelection(disk) => write!(f, "Invalid root disk selection: {disk}"),
            Self::InvalidDiskDevice(path) => {
                write!(
                    f,
                    "Target disk is not a block device under /dev: {}",
                    path.display()
                )
            }
            Self::InvalidPartitionTableId => {
                f.write_str("Disk partition-table identifier is invalid")
            }
        }
    }
}

impl std::error::Error for DiskError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct KernelDisk {
    device: PathBuf,
    block: KernelBlock,
    sequence: Option<u64>,
    pub(crate) size_bytes: u64,
    pub(crate) logical_sector_size: u32,
    pub(crate) read_only: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct KernelBlock {
    pub(crate) dev: u64,
    pub(crate) sysfs: PathBuf,
}

impl KernelBlock {
    pub(crate) fn read(path: &Path) -> io::Result<Self> {
        let node = fs::symlink_metadata(path)?;
        if !node.file_type().is_block_device() {
            return Err(io::Error::other(
                "expected a direct kernel block-device node",
            ));
        }
        let dev = node.rdev();
        let number = device_number(dev);
        let sysfs = fs::canonicalize(Path::new("/sys/dev/block").join(&number))?;
        let name = path
            .file_name()
            .ok_or_else(|| io::Error::other("block node name missing"))?;
        if !sysfs.starts_with("/sys/devices")
            || sysfs.file_name() != Some(name)
            || fs::read_to_string(sysfs.join("dev"))?.trim() != number
        {
            return Err(io::Error::other(
                "device node does not match its kernel block object",
            ));
        }
        Ok(Self { dev, sysfs })
    }

    pub(crate) fn verify_no_holders(&self) -> io::Result<()> {
        if fs::read_dir(self.sysfs.join("holders"))?.next().is_some() {
            return Err(io::Error::other("target device has active block holders"));
        }
        Ok(())
    }
}

/// Linux dev_t uses discontiguous major and minor fields.
pub(crate) fn device_number(device: u64) -> String {
    let major = ((device >> 8) & 0xfff) | ((device >> 32) & 0xffff_f000);
    let minor = (device & 0xff) | ((device >> 12) & 0xffff_ff00);
    format!("{major}:{minor}")
}

impl KernelDisk {
    pub(crate) fn read(device: &Path) -> io::Result<Self> {
        let block = KernelBlock::read(device)?;
        if block.sysfs.join("partition").try_exists()? {
            return Err(io::Error::other("target block device is a partition"));
        }
        let size_bytes = read_sysfs_number::<u64>(&block.sysfs.join("size"))?
            .checked_mul(512)
            .ok_or_else(|| io::Error::other("kernel disk capacity overflow"))?;
        let logical_sector_size = read_sysfs_number(&block.sysfs.join("queue/logical_block_size"))?;
        let read_only = match read_sysfs_number::<u8>(&block.sysfs.join("ro"))? {
            0 => false,
            1 => true,
            _ => return Err(io::Error::other("invalid kernel block read-only flag")),
        };
        let sequence = match read_sysfs_number(&block.sysfs.join("diskseq")) {
            Ok(sequence) if sequence != 0 => Some(sequence),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
            Ok(_) => return Err(io::Error::other("invalid kernel block disk sequence")),
        };
        Ok(Self {
            device: device.to_owned(),
            block,
            sequence,
            size_bytes,
            logical_sector_size,
            read_only,
        })
    }

    pub(crate) fn sysfs_path(&self) -> &Path {
        &self.block.sysfs
    }

    pub(crate) fn stamp(&self) -> (u64, u64) {
        (self.block.dev, self.sequence.unwrap_or(0))
    }

    pub(crate) fn require_live_sequence(&self) -> io::Result<()> {
        self.sequence
            .ok_or_else(|| io::Error::other("Live kernel did not export a disk sequence"))
            .map(|_| ())
    }

    pub(crate) fn verify(&self) -> io::Result<()> {
        if Self::read(&self.device)? != *self || self.read_only {
            return Err(io::Error::other(
                "bound kernel disk changed or became read-only",
            ));
        }
        Ok(())
    }

    pub(crate) fn open_bios_disk(&self) -> io::Result<fs::File> {
        self.verify()?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(0x20000) // O_NOFOLLOW
            .open(&self.device)?;
        self.verify_open_file(&file)?;
        Ok(file)
    }

    /// Linux checks exclusive block claims across namespaces. Close this
    /// probe before the native partitioning tools open the same disk.
    pub(crate) fn verify_idle(&self) -> io::Result<()> {
        self.verify()?;
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(0x20000 | 0x80) // O_NOFOLLOW | O_EXCL
            .open(&self.device)?;
        self.verify_open_file(&file)
    }

    fn verify_open_file(&self, file: &fs::File) -> io::Result<()> {
        let metadata = file.metadata()?;
        let mut sequence = 0u64;
        // Linux BLKGETDISKSEQ, _IOR(0x12, 128, __u64). Check the opened
        // device itself before using its fd for the BIOS write.
        unsafe extern "C" {
            fn ioctl(fd: std::ffi::c_int, request: std::ffi::c_ulong, ...) -> std::ffi::c_int;
        }
        if unsafe { ioctl(file.as_raw_fd(), 0x8008_1280, &mut sequence as *mut u64) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if !metadata.file_type().is_block_device()
            || metadata.rdev() != self.block.dev
            || Some(sequence) != self.sequence
        {
            return Err(io::Error::other(
                "opened kernel block device is no longer bound",
            ));
        }
        Ok(())
    }

    pub(crate) fn partitions(&self) -> io::Result<Vec<(u32, u64, u64)>> {
        let mut partitions = Vec::new();
        for entry in fs::read_dir(self.sysfs_path())? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Some(geometry) = partition_geometry(&entry.path())? else {
                continue;
            };
            partitions.push(geometry);
            if partitions.len() > 256 {
                return Err(io::Error::other("too many partitions in kernel inventory"));
            }
        }
        partitions.sort_unstable();
        Ok(partitions)
    }

    pub(crate) fn verify_no_holders(&self) -> io::Result<()> {
        self.block.verify_no_holders()
    }
}

pub(crate) fn read_sysfs_identifier(path: &Path) -> io::Result<String> {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(error),
    };
    let value = raw.trim();
    if raw.lines().count() > 1 || value.len() > 256 || value.chars().any(char::is_control) {
        return Err(io::Error::other("invalid sysfs disk identity attribute"));
    }
    Ok(value.to_owned())
}

pub(crate) fn partition_geometry(sysfs: &Path) -> io::Result<Option<(u32, u64, u64)>> {
    let number = match read_sysfs_number(&sysfs.join("partition")) {
        Ok(number) => number,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let start = read_sysfs_number(&sysfs.join("start"))?;
    let size = read_sysfs_number(&sysfs.join("size"))?;
    Ok(Some((number, start, size)))
}

fn read_sysfs_number<T: std::str::FromStr>(path: &Path) -> io::Result<T> {
    fs::read_to_string(path)?
        .trim()
        .parse()
        .map_err(|_| io::Error::other("invalid kernel block geometry attribute"))
}

/// Record a PCI-backed storage endpoint with the controller's local address.
/// Linux-assigned virtio, NVMe-controller and SCSI host indices are omitted.
pub(crate) fn stable_topology(sysfs: &Path, namespace: &str) -> String {
    let parts: Vec<_> = sysfs.iter().filter_map(OsStr::to_str).collect();
    let Some(root) = parts.iter().position(|part| pci_root(part)) else {
        return String::new();
    };
    let Some(last) = parts[root + 1..]
        .iter()
        .position(|part| !pci_function(part))
    else {
        return String::new();
    };
    let end = root + last + 1;
    if end == root + 1 {
        return String::new();
    }
    let local = match &parts[end..] {
        [virtio, "block", _] if indexed(virtio, "virtio") => "virtio-blk".into(),
        ["nvme", controller, _]
            if indexed(controller, "nvme") && namespace.parse::<u32>().is_ok_and(|id| id != 0) =>
        {
            format!("nvme:{namespace}")
        }
        [_, .., address, "block", _] => {
            let fields: Vec<_> = address.split(':').collect();
            if fields.len() != 4 || fields.iter().any(|part| part.parse::<u32>().is_err()) {
                return String::new();
            }
            // SATA port numbers and optional virtio-SCSI products are
            // subordinate to the PCI function. Use channel/target/LUN only
            // when the controller has a single unambiguous host in sysfs.
            let parent = Path::new("/sys/devices").join(parts[root..end].join("/"));
            let hosts = count_scsi_hosts(&parent);
            if hosts != Some(1) {
                return String::new();
            }
            format!("scsi:{}", fields[1..].join(":"))
        }
        _ => return String::new(),
    };
    format!("{}/{local}", parts[root..end].join("/"))
}

fn count_scsi_hosts(pci: &Path) -> Option<usize> {
    let mut count = 0;
    for entry in fs::read_dir(pci).ok()? {
        let entry = entry.ok()?;
        let name = entry.file_name();
        let name = name.to_str()?;
        if indexed(name, "host") {
            count += 1;
        } else if indexed(name, "virtio") || indexed(name, "ata") {
            count += count_scsi_hosts(&entry.path())?;
        }
    }
    Some(count)
}

fn indexed(value: &str, prefix: &str) -> bool {
    value
        .strip_prefix(prefix)
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn pci_root(value: &str) -> bool {
    value
        .strip_prefix("pci")
        .and_then(|value| value.split_once(':'))
        .is_some_and(|(domain, bus)| hex(domain, 4) && hex(bus, 2))
}

fn pci_function(value: &str) -> bool {
    let mut parts = value.split([':', '.']);
    matches!((parts.next(), parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(domain), Some(bus), Some(slot), Some(function), None)
        if hex(domain, 4) && hex(bus, 2) && hex(slot, 2) && hex(function, 1))
}

#[cfg(test)]
mod binding_tests {
    use super::*;

    #[test]
    fn topology_discards_linux_enumeration_and_distinguishes_ports() {
        let slot = |suffix: &str| PathBuf::from("/sys/devices/pci0000:00").join(suffix);
        let original = slot("0000:00:04.0/virtio2/block/vda");
        let renamed = slot("0000:00:04.0/virtio7/block/vdb");
        let different = slot("0000:00:05.0/virtio2/block/vda");
        assert_eq!(
            stable_topology(&original, ""),
            "pci0000:00/0000:00:04.0/virtio-blk"
        );
        assert_eq!(
            stable_topology(&original, ""),
            stable_topology(&renamed, "")
        );
        assert_ne!(
            stable_topology(&original, ""),
            stable_topology(&different, "")
        );
        assert!(stable_topology(Path::new("/sys/devices/virtual/block/loop0"), "").is_empty());

        let disk = slot("0000:00:09.0/nvme/nvme2/nvme2n1");
        assert_eq!(
            stable_topology(&disk, "3"),
            "pci0000:00/0000:00:09.0/nvme:3"
        );
        assert!(stable_topology(&disk, "").is_empty());
    }
}

pub fn validate_target_disk_path(path: &Path) -> Result<(), DiskError> {
    let under_dev = path.is_absolute()
        && path.components().next() == Some(Component::RootDir)
        && path.components().nth(1) == Some(Component::Normal(OsStr::new("dev")))
        && path
            .components()
            .all(|component| !matches!(component, Component::ParentDir | Component::CurDir));
    if !under_dev
        || !fs::metadata(path)
            .map(|metadata| metadata.file_type().is_block_device())
            .unwrap_or(false)
    {
        return Err(DiskError::InvalidDiskDevice(path.to_owned()));
    }
    Ok(())
}

pub fn parse_root_device(mount_output: &str) -> Option<&str> {
    mount_output.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let device = fields.next()?;
        (fields.next()? == "on" && fields.next()? == "/").then_some(device)
    })
}

pub fn parse_root_disk_names(lsblk_output: &str) -> Result<Vec<String>, DiskError> {
    let mut names = Vec::new();
    for line in lsblk_output.lines().filter(|line| !line.trim().is_empty()) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 6 {
            return Err(DiskError::InvalidLsblkOutput);
        }
        if fields[5] == "disk" {
            let name = fields[0];
            if !valid_disk_name(name) {
                return Err(DiskError::InvalidLsblkOutput);
            }
            names.push(name.to_owned());
        }
    }
    names.sort_unstable();
    names.dedup();
    Ok(names)
}

pub fn select_root_disk(
    candidates: &[String],
    selected: Option<&str>,
) -> Result<String, DiskError> {
    if candidates.is_empty() {
        return Err(DiskError::NoRootDisks);
    }
    if let Some(selected) = selected {
        if candidates.iter().any(|candidate| candidate == selected) {
            return Ok(selected.to_owned());
        }
        return Err(DiskError::InvalidDiskSelection(selected.to_owned()));
    }
    match candidates {
        [only] => Ok(only.clone()),
        _ => Err(DiskError::AmbiguousRootDisks(candidates.to_vec())),
    }
}

pub fn parse_partition_table_id(fdisk_output: &str) -> Result<String, DiskError> {
    let identifiers: Vec<&str> = fdisk_output
        .lines()
        .filter(|line| line.contains("Disk identifier"))
        .filter_map(|line| line.split_whitespace().last())
        .collect();
    if identifiers.len() != 1 {
        return Err(DiskError::InvalidPartitionTableId);
    }
    let identifier = identifiers[0]
        .strip_prefix("0x")
        .or_else(|| identifiers[0].strip_prefix("0X"))
        .unwrap_or(identifiers[0]);
    let valid_mbr =
        identifier.len() == 8 && identifier.bytes().all(|byte| byte.is_ascii_hexdigit());
    let valid_gpt = identifier.len() == 36
        && identifier.bytes().enumerate().all(|(index, byte)| {
            if [8, 13, 18, 23].contains(&index) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        });
    if valid_mbr || valid_gpt {
        Ok(identifier.to_owned())
    } else {
        Err(DiskError::InvalidPartitionTableId)
    }
}

pub fn discover_root_disks<R: CommandRunner>(runner: &mut R) -> Result<Vec<String>, DiskError> {
    let mount = run_capture(
        runner,
        "mount",
        std::iter::empty::<&str>(),
        "host-root-device",
    )?;
    let mount = String::from_utf8(mount).map_err(|_| DiskError::RootDeviceNotFound)?;
    let root_device = parse_root_device(&mount).ok_or(DiskError::RootDeviceNotFound)?;
    let lsblk = run_capture(
        runner,
        "lsblk",
        ["-rn", "--inverse", root_device],
        "host-root-disks",
    )?;
    let lsblk = String::from_utf8(lsblk).map_err(|_| DiskError::InvalidLsblkOutput)?;
    let disks = parse_root_disk_names(&lsblk)?;
    if disks.is_empty() {
        return Err(DiskError::NoRootDisks);
    }
    Ok(disks)
}

pub fn read_partition_table_id<R: CommandRunner>(
    runner: &mut R,
    disk_path: &str,
) -> Result<String, DiskError> {
    let output = run_capture(runner, "fdisk", ["-l", disk_path], "host-disk-identifier")?;
    let output = String::from_utf8(output).map_err(|_| DiskError::InvalidPartitionTableId)?;
    parse_partition_table_id(&output)
}

fn run_capture<R, I, S>(
    runner: &mut R,
    program: &'static str,
    args: I,
    phase: &'static str,
) -> Result<Vec<u8>, DiskError>
where
    R: CommandRunner,
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let command = CommandSpec::new(program, args)
        .phase(phase)
        .stdin(CommandInput::Null)
        .stdout_mode(OutputMode::Capture)
        .stderr_mode(OutputMode::Stream);
    let output = runner.run(&command).map_err(DiskError::Command)?;
    if output.status == Some(0) {
        Ok(output.stdout)
    } else {
        Err(DiskError::CommandFailed {
            program,
            status: output.status,
        })
    }
}

fn valid_disk_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}
