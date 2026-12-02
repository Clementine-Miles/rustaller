//! Installation resource estimates and checks that run before disk erasure.
use crate::command::{CommandError, CommandRunner, CommandSpec, capture_checked};
use crate::config::RootFilesystem;
use crate::model::{BootMode, InstallPlan, Target};
use crate::shared::storage::{PartitionRole, StorageError, planned_partition_sizes};
use std::fmt;
use std::fs;
use std::path::Path;

const MIB: u64 = 1024 * 1024;
// Keep enough headroom for the Live kernel and the existing recovery services
// to keep running while a package transaction is active.
const RECOVERY_RESERVE: u64 = 64 * MIB;
pub(crate) const SWAPFILE_FREE_RESERVE_MIB: u64 = 512;

#[derive(Debug)]
pub enum ResourceError {
    Geometry(StorageError),
    Command(CommandError),
    Inventory(&'static str),
    Overflow,
    Insufficient {
        category: &'static str,
        needed: u64,
        available: u64,
        estimate: bool,
    },
}

impl fmt::Display for ResourceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Geometry(error) => error.fmt(f),
            Self::Command(error) => error.fmt(f),
            Self::Inventory(category) => write!(f, "Cannot determine {category}"),
            Self::Overflow => f.write_str("Installation resource calculation overflowed"),
            Self::Insufficient {
                category,
                needed,
                available,
                estimate,
            } => {
                let allowance = if *estimate {
                    "estimated need"
                } else {
                    "required"
                };
                write!(
                    f,
                    "Insufficient {category} ({allowance}: {} MiB, available: {} MiB)",
                    needed.div_ceil(MIB),
                    available / MIB
                )
            }
        }
    }
}

impl std::error::Error for ResourceError {}

fn require(
    category: &'static str,
    needed: u64,
    available: u64,
    estimate: bool,
) -> Result<(), ResourceError> {
    if available >= needed {
        return Ok(());
    }
    Err(ResourceError::Insufficient {
        category,
        needed,
        available,
        estimate,
    })
}

fn sum(values: &[u64]) -> Result<u64, ResourceError> {
    values
        .iter()
        .try_fold(0u64, |total, value| total.checked_add(*value))
        .ok_or(ResourceError::Overflow)
}

fn mib(value: u64) -> Result<u64, ResourceError> {
    value.checked_mul(MIB).ok_or(ResourceError::Overflow)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemorySnapshot {
    total_bytes: u64,
    available_bytes: u64,
}

impl MemorySnapshot {
    pub(crate) fn available_bytes(self) -> u64 {
        self.available_bytes
    }

    pub fn read() -> Result<Self, ResourceError> {
        let contents = fs::read_to_string("/proc/meminfo")
            .map_err(|_| ResourceError::Inventory("Linux memory from /proc/meminfo"))?;
        Self::parse(&contents)
    }

    pub fn parse(contents: &str) -> Result<Self, ResourceError> {
        let total_bytes = meminfo_bytes(contents, "MemTotal:")
            .filter(|total| *total > 0)
            .ok_or(ResourceError::Inventory("kernel-visible RAM (MemTotal)"))?;
        let available_bytes = meminfo_bytes(contents, "MemAvailable:")
            .filter(|available| *available <= total_bytes)
            .ok_or(ResourceError::Inventory("available RAM (MemAvailable)"))?;
        Ok(Self {
            total_bytes,
            available_bytes,
        })
    }
}

pub(crate) fn meminfo_bytes(contents: &str, key: &str) -> Option<u64> {
    let mut values = contents.lines().filter_map(|line| line.strip_prefix(key));
    let mut fields = values.next()?.split_ascii_whitespace();
    let amount: u64 = fields.next()?.parse().ok()?;
    if fields.next()? != "kB" || fields.next().is_some() || values.next().is_some() {
        return None;
    }
    amount.checked_mul(1024)
}

pub(crate) fn kernel_visible_floor_mib(target: Target) -> u64 {
    // A nominal-size guest can report less than its assignment in MemTotal
    // because kernel and firmware reserved ranges never enter its page pool.
    target.minimum_ram_mb().saturating_sub(68)
}

pub fn validate_kexec_memory(
    available: u64,
    kernel_size: u64,
    initrd_size: u64,
) -> Result<(), ResourceError> {
    require(
        "available source RAM for the kexec kernel, initrd and safety reserve",
        sum(&[kernel_size, initrd_size, RECOVERY_RESERVE])?,
        available,
        false,
    )
}

pub fn validate_live_memory(
    plan: &InstallPlan,
    memory: MemorySnapshot,
    pending_ram_file_bytes: u64,
) -> Result<(), ResourceError> {
    let target = if plan.hold == Some(1) {
        Target::Alpine
    } else {
        plan.target
    };
    require(
        "kernel-visible Live RAM",
        mib(kernel_visible_floor_mib(target))?,
        memory.total_bytes,
        false,
    )?;
    let transaction_mib = match target {
        Target::Alpine => 96,
        Target::Debian => 160,
        Target::Arch => 256,
        Target::Gentoo => 640,
        Target::Reset => 0,
    };
    // MemAvailable is sampled after boot and again after preparation, so the
    // loaded Live kernel, modloop and RAM workspace already affect its value.
    // Charge a staged file here only while it is still waiting to be written.
    require(
        "available Live RAM for package/extraction work and recovery",
        sum(&[
            mib(transaction_mib)?,
            RECOVERY_RESERVE,
            pending_ram_file_bytes,
        ])?,
        memory.available_bytes,
        true,
    )
}

pub(crate) fn validate_debian_probe_workspace<R: CommandRunner>(
    runner: &mut R,
    work: &Path,
) -> Result<(), ResourceError> {
    // A single amd64 main Packages index and compressed input coexist
    // briefly during authentication. Keep room for resolver work as well.
    const METADATA_BYTES: u64 = 96 * MIB;
    require(
        "available Live RAM for the Debian repository probe and recovery",
        METADATA_BYTES + 32 * MIB + RECOVERY_RESERVE,
        MemorySnapshot::read()?.available_bytes,
        true,
    )?;
    validate_live_workspace(
        runner,
        work,
        "Live workspace space for Debian repository metadata",
        METADATA_BYTES,
        true,
    )
}

pub(crate) fn validate_live_workspace<R: CommandRunner>(
    runner: &mut R,
    work: &Path,
    category: &'static str,
    needed: u64,
    estimate: bool,
) -> Result<(), ResourceError> {
    let filesystem = capture_checked(
        runner,
        &CommandSpec::new(
            "findmnt",
            [
                "-nro".as_ref(),
                "FSTYPE".as_ref(),
                "--target".as_ref(),
                work.as_os_str(),
            ],
        )
        .phase("live-check-workspace-filesystem")
        .inspection_limits(),
    )
    .map_err(ResourceError::Command)?;
    match std::str::from_utf8(&filesystem).map(str::trim) {
        Ok("tmpfs") => {}
        Ok("ramfs" | "rootfs") => return Ok(()),
        _ => {
            return Err(ResourceError::Inventory(
                "RAM-backed Live workspace filesystem",
            ));
        }
    }
    let inventory = capture_checked(
        runner,
        &CommandSpec::new("df", ["-Pk".as_ref(), "--".as_ref(), work.as_os_str()])
            .phase("live-check-workspace-capacity")
            .env("LC_ALL", "C")
            .inspection_limits(),
    )
    .map_err(ResourceError::Command)?;
    let available = std::str::from_utf8(&inventory)
        .ok()
        .and_then(|text| text.lines().nth(1))
        .and_then(|line| line.split_ascii_whitespace().nth(3))
        .and_then(|field| field.parse::<u64>().ok())
        .and_then(|kib| kib.checked_mul(1024))
        .ok_or(ResourceError::Inventory(
            "available Live workspace capacity",
        ))?;
    require(category, needed, available, estimate)
}

/// This is deliberately separate from the partition geometry floor. The Gentoo
/// unpacked tar size is measured from the authenticated XZ container in Live.
pub fn validate_storage(
    plan: &InstallPlan,
    firmware: BootMode,
    disk_bytes: u64,
    gentoo_tar_bytes: Option<u64>,
) -> Result<(), ResourceError> {
    if !plan.target.is_automatic() || plan.hold == Some(1) {
        return Ok(());
    }
    let boot_mib = plan.system.boot_size_mib.unwrap_or(512);
    let layout = planned_partition_sizes(firmware, disk_bytes, boot_mib, plan.system.root_size_mib)
        .map_err(ResourceError::Geometry)?;
    let root = layout
        .iter()
        .find(|part| part.role == PartitionRole::Root)
        .ok_or(ResourceError::Inventory("planned root partition capacity"))?;
    let root_end = match root.end_mib {
        Some(end) => mib(end)?,
        None if firmware == BootMode::Efi
            || layout
                .iter()
                .any(|part| part.role == PartitionRole::BiosBoot) =>
        {
            // Backup GPT (including the 4Kn layout) still occupies the disk tail.
            disk_bytes
                .checked_sub(20 * 1024)
                .ok_or(ResourceError::Overflow)?
        }
        None => disk_bytes,
    };
    let root_bytes = root_end
        .checked_sub(mib(root.start_mib)?)
        .ok_or(ResourceError::Overflow)?;
    // Space for extracted files including kernel modules, then for downloads,
    // metadata and temporary writes before cleanup. Gentoo also needs space
    // to unpack repository metadata and a single native build at a time.
    let (installed_mib, transaction_mib, docs_mib, generation_mib, native_generations) =
        match plan.target {
            Target::Alpine => (128, 32, 0, 48, 1),
            Target::Debian => (384, 192, 64, 72, 2),
            Target::Arch => (768, 320, 96, 112, 1),
            Target::Gentoo => (2048, 1280, 96, 92, 2),
            Target::Reset => unreachable!("automatic target"),
        };
    let installed = match (plan.target, gentoo_tar_bytes) {
        (Target::Gentoo, Some(tar_bytes)) => sum(&[tar_bytes, mib(384)?])?,
        _ => mib(installed_mib)?,
    };
    let packages = sum(&[
        installed,
        mib(if plan.system.strip_docs() {
            0
        } else {
            docs_mib
        })?,
        mib(if plan.system.with_tools { 24 } else { 0 })?,
        mib(if plan.post_install.timezone.is_some() {
            8
        } else {
            0
        })?,
        mib(if plan.frpc_config.is_some() { 32 } else { 0 })?,
    ])?;
    let transaction = mib(
        if plan.target == Target::Alpine && plan.system.keep_package_cache {
            transaction_mib + 32
        } else {
            transaction_mib
        },
    )?;
    let swap = u64::from(plan.system.swap.size_mib.unwrap_or(0));
    let reserve = if swap > 0 {
        SWAPFILE_FREE_RESERVE_MIB
    } else {
        128
    };
    let root_payload = sum(&[packages, transaction, mib(swap)?, mib(reserve)?])?;
    let fs_margin = match plan.system.root_filesystem {
        RootFilesystem::Xfs => sum(&[64 * MIB, root_payload.div_ceil(32)])?,
        RootFilesystem::Ext4 => sum(&[32 * MIB, root_payload.div_ceil(16)])?,
    };
    require(
        if swap > 0 {
            "root space for packages, transaction files, filesystem overhead and swapfile"
        } else {
            "root space for packages, transaction files and filesystem overhead"
        },
        sum(&[root_payload, fs_margin])?,
        root_bytes,
        true,
    )?;
    // An update either generates a new native image with active/previous
    // managed copies still present, or stages an incoming managed copy after
    // the native generation completed. Budget for the peak of these phases.
    // Small publication files, FAT32 overhead, cluster padding and the
    // firmware loader share the reserve.
    let boot_peak = mib(generation_mib * (native_generations + 3) + 16)?;
    require(
        "FAT32 /boot space for kernel generations",
        boot_peak,
        mib(u64::from(boot_mib))?,
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{CommandOutput, MockRunner};

    #[test]
    fn memory_uses_available_pages_and_rejects_inconsistent_inventory() {
        let low = MemorySnapshot::parse(
            "MemTotal: 1048576 kB\nMemFree: 32768 kB\nMemAvailable: 131072 kB\nSwapFree: 99999999 kB\n",
        )
        .unwrap();
        let plan = InstallPlan::new(Target::Arch);
        assert!(matches!(
            validate_live_memory(&plan, low, 0),
            Err(ResourceError::Insufficient { available, .. }) if available == 128 * MIB
        ));
        for input in [
            "MemTotal: 512000 kB\n",
            "MemTotal: 512000 kB\nMemAvailable: 1 MB\n",
            "MemTotal: 512000 kB\nMemAvailable: 600000 kB\n",
            "MemTotal: 512000 kB\nMemAvailable: 400000 kB\nMemAvailable: 400000 kB\n",
            "MemTotal: 18446744073709551615 kB\nMemAvailable: 400000 kB\n",
        ] {
            assert!(MemorySnapshot::parse(input).is_err(), "{input}");
        }
    }

    #[test]
    fn live_stage3_pending_bytes_are_only_charged_before_download() {
        let plan = InstallPlan::new(Target::Gentoo);
        let memory = MemorySnapshot {
            total_bytes: 2048 * MIB,
            available_bytes: 850 * MIB,
        };
        assert!(validate_live_memory(&plan, memory, 0).is_ok());
        assert!(validate_live_memory(&plan, memory, 256 * MIB).is_err());
    }

    #[test]
    fn tmpfs_workspace_gate_uses_available_blocks() {
        let mut runner = MockRunner::new([
            CommandOutput::new(Some(0), b"tmpfs\n".to_vec(), Vec::new()),
            CommandOutput::new(
                Some(0),
                b"Filesystem 1024-blocks Used Available Capacity Mounted on\ntmpfs 200000 150000 50000 75% /run\n"
                    .to_vec(),
                Vec::new(),
            ),
        ]);
        assert!(matches!(
            validate_live_workspace(&mut runner, Path::new("/run/work"), "probe", 96 * MIB, true),
            Err(ResourceError::Insufficient { available, estimate: true, .. }) if available == 50000 * 1024
        ));
    }

    #[test]
    fn storage_checks_explicit_root_swap_and_boot_generation_budget() {
        let disk = 8 * 1024 * MIB;
        let mut alpine = InstallPlan::new(Target::Alpine);
        alpine.system.root_size_mib = Some(512);
        assert!(validate_storage(&alpine, BootMode::Bios, disk, None).is_ok());
        alpine.system.swap.size_mib = Some(64);
        assert!(validate_storage(&alpine, BootMode::Bios, disk, None).is_err());
        assert!(
            validate_storage(&InstallPlan::new(Target::Arch), BootMode::Efi, disk, None).is_ok()
        );
        let mut arch = InstallPlan::new(Target::Arch);
        arch.system.boot_size_mib = Some(511);
        assert!(validate_storage(&arch, BootMode::Efi, disk, None).is_err());
    }

    #[test]
    fn authenticated_gentoo_size_can_invalidate_the_preview_estimate() {
        let mut plan = InstallPlan::new(Target::Gentoo);
        plan.system.root_size_mib = Some(3890);
        let disk = 8 * 1024 * MIB;
        assert!(validate_storage(&plan, BootMode::Efi, disk, None).is_ok());
        assert!(validate_storage(&plan, BootMode::Efi, disk, Some(3 * 1024 * MIB)).is_err());
    }
}
