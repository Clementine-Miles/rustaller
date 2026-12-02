//! Identity-bound Alpine Live entry. Never call this on the source host.
//! There is exactly one final reboot, and only after a verified target install.
use crate::command::{
    CancellableRunner, CommandError, CommandInterrupts, CommandRunner, CommandSpec, OutputMode,
    run_checked,
};
use crate::deployment::{DeploymentError, DeploymentManifest, DiskIdentity, read_manifest};
use crate::fsutil::effective_uid;
use crate::host::disk::{KernelBlock, KernelDisk, device_number, partition_geometry};
use crate::host::handoff::{confirmation_for_plan, observe_disk};
use crate::host::lifecycle::{LifecycleError, LiveBoundary};
use crate::plan_file::PrivatePlanFile;
use crate::shared::resources::{self, MemorySnapshot, ResourceError};
use crate::shared::storage::{DiskLayout, PartitionEnvironment, create_partitions};
use crate::targets::install::{self, InstallError};
use crate::worker::live::{LivePreflightError, ValidatedLivePlan, validate_live_plan_for_runtime};
use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstallOutcome {
    Rescue,
    Held,
    Installed,
}
#[derive(Debug)]
pub enum LiveInstallError {
    Invalid(&'static str),
    Filesystem(io::Error),
    Deployment(DeploymentError),
    Authorization(crate::host::handoff::HandoffError),
    Devices(String),
    Preflight(LivePreflightError),
    Network(super::initrd_network::InitrdNetworkError),
    Command(CommandError),
    Target(InstallError),
    Resources(ResourceError),
    Storage(crate::shared::storage::StorageError),
    Lifecycle(LifecycleError),
}
impl std::fmt::Display for LiveInstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(reason) => write!(f, "Live installation stopped: {reason}"),
            Self::Filesystem(e) => write!(f, "Live installation filesystem error: {e}"),
            Self::Deployment(e) => e.fmt(f),
            Self::Authorization(e) => e.fmt(f),
            Self::Devices(error) => write!(f, "Live device resolution failed: {error}"),
            Self::Preflight(e) => e.fmt(f),
            Self::Network(e) => e.fmt(f),
            Self::Command(e) => e.fmt(f),
            Self::Target(e) => e.fmt(f),
            Self::Resources(e) => e.fmt(f),
            Self::Storage(e) => e.fmt(f),
            Self::Lifecycle(e) => e.fmt(f),
        }
    }
}
impl std::error::Error for LiveInstallError {}
impl From<io::Error> for LiveInstallError {
    fn from(e: io::Error) -> Self {
        Self::Filesystem(e)
    }
}
impl From<DeploymentError> for LiveInstallError {
    fn from(e: DeploymentError) -> Self {
        Self::Deployment(e)
    }
}
impl From<LivePreflightError> for LiveInstallError {
    fn from(e: LivePreflightError) -> Self {
        Self::Preflight(e)
    }
}
impl From<CommandError> for LiveInstallError {
    fn from(e: CommandError) -> Self {
        Self::Command(e)
    }
}
impl From<InstallError> for LiveInstallError {
    fn from(e: InstallError) -> Self {
        Self::Target(e)
    }
}
impl From<ResourceError> for LiveInstallError {
    fn from(error: ResourceError) -> Self {
        Self::Resources(error)
    }
}
impl From<crate::shared::storage::StorageError> for LiveInstallError {
    fn from(e: crate::shared::storage::StorageError) -> Self {
        Self::Storage(e)
    }
}
impl From<LifecycleError> for LiveInstallError {
    fn from(e: LifecycleError) -> Self {
        Self::Lifecycle(e)
    }
}

pub fn run_from_files<R: CommandRunner>(
    runner: &mut R,
    plan_path: &Path,
    manifest_path: &Path,
) -> Result<InstallOutcome, LiveInstallError> {
    // Validate runtime provenance before opening the private installation plan.
    if effective_uid() != 0 {
        return Err(LiveInstallError::Invalid("root is required"));
    }
    if !Path::new("/etc/alpine-release").is_file() {
        return Err(LiveInstallError::Invalid(
            "the installer must run from verified Alpine Live",
        ));
    }
    let command_line = fs::read_to_string("/proc/cmdline")?;
    if !command_line
        .split_whitespace()
        .any(|arg| arg == "rustaller_live=1")
    {
        return Err(LiveInstallError::Invalid(
            "missing private kexec Live boot marker",
        ));
    }
    let filesystem = capture(
        runner,
        "findmnt",
        ["-nro", "FSTYPE", "--target", "/"],
        "live-verify-memory-root",
    )?;
    validate_live_root(filesystem.trim())?;
    let architecture = capture(runner, "uname", ["-m"], "live-verify-architecture")?;
    let mut plan_file = PrivatePlanFile::open(plan_path).map_err(LivePreflightError::from)?;
    let plan = plan_file.read().map_err(LivePreflightError::from)?;
    plan_file.persist();
    let manifest = read_manifest(manifest_path)?;
    if manifest.authorization.is_empty()
        || confirmation_for_plan(runner, &plan, &manifest)
            .map_err(LiveInstallError::Authorization)?
            != manifest.authorization
    {
        return Err(LiveInstallError::Invalid(
            "private plan does not match the source installation authorization",
        ));
    }
    let plan = validate_live_plan_for_runtime(plan, architecture.trim(), crate::RUNTIME_VERSION)?;
    install::validate_install_options(&plan, &manifest)?;
    let interrupts = CommandInterrupts::install()?;
    let signal_cancellation = interrupts.cancellation();
    let boundary = LiveBoundary::open()?;
    let ready = boundary.begin()?;
    announce(&format!(
        "RUSTALLER_LIVE_START target={} firmware={}",
        plan.plan().target,
        manifest.boot_mode.as_str()
    ));
    // openssh is in the verified overlay APK world, so recovery must become
    // available before any long package/stage3 download can fail.
    install::start_recovery_ssh(runner, &plan)?;
    if !ready || cancel_if_interrupted(&boundary, &interrupts)? {
        announce("Installation cancelled in Alpine Live. The disk was left intact.");
        return Ok(InstallOutcome::Rescue);
    }
    resources::validate_live_memory(plan.plan(), MemorySnapshot::read()?, 0)?;
    let work = Path::new("/run/rustaller");
    DirBuilder::new().mode(0o700).create(work)?;
    let _lock = InstallLock::create(work)?;
    let preparation = {
        let mut interruptible = CancellableRunner::new(runner, signal_cancellation.clone());
        let mut preparatory = boundary.preparation_runner(&mut interruptible);
        install::prepare(&mut preparatory, &plan, &manifest, work)
    };
    if cancel_if_interrupted(&boundary, &interrupts)? {
        announce("Installation preparation cancelled. The disk was left intact.");
        return Ok(InstallOutcome::Rescue);
    }
    let assets = preparation?;
    install::start_live_services(runner, &plan)?;
    if plan.plan().hold == Some(1) {
        announce("Alpine Live rescue is ready. No disk changes were made.");
        return Ok(InstallOutcome::Rescue);
    }
    let interfaces = super::initrd_network::verify_live_network(runner, plan.plan(), &manifest)
        .map_err(LiveInstallError::Network)?;
    let disk = select_bound_disk(runner, &manifest.disk)?;
    let devices = super::devices::ResolvedLiveDevices::discover(disk, interfaces)
        .map_err(LiveInstallError::Devices)?;
    let disk = &devices.disk;
    verify_unmounted_disk(runner, disk)?;
    crate::host::preflight::validate_virtualization(Path::new("/"))
        .map_err(LiveInstallError::Invalid)?;
    let firmware = crate::host::preflight::inspect_firmware(Path::new("/"))
        .map_err(LiveInstallError::Invalid)?;
    if firmware != manifest.boot_mode {
        return Err(LiveInstallError::Invalid(
            "firmware mode changed across kexec",
        ));
    }
    // Rebind only after every supplied stable identity and the byte size match.
    let mut rebound = plan.plan().clone();
    rebound.target_disk = Some(disk.device.clone());
    let rebound =
        validate_live_plan_for_runtime(rebound, architecture.trim(), crate::RUNTIME_VERSION)?;
    install::validate_install_options(&rebound, &manifest)?;
    resources::validate_storage(
        rebound.plan(),
        firmware,
        disk.size_bytes,
        assets.gentoo_tar_bytes(),
    )?;
    resources::validate_live_memory(rebound.plan(), MemorySnapshot::read()?, 0)?;
    let root = Path::new("/os");
    match fs::symlink_metadata(root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
        Ok(_) => {
            return Err(LiveInstallError::Invalid(
                "the target mount directory already exists",
            ));
        }
    }
    let name = disk
        .device
        .strip_prefix("/dev/")
        .ok_or(LiveInstallError::Invalid("invalid bound whole-disk path"))?;
    let layout =
        DiskLayout::new(&rebound, name, manifest.boot_mode, disk.size_bytes)?.bind(&disk.kernel)?;
    let environment = PartitionEnvironment {
        has_partprobe: program_exists("partprobe"),
        has_partx: program_exists("partx"),
        device_links: Path::new("/dev/disk")
            .is_dir()
            .then(|| PathBuf::from("/dev/disk")),
    };
    // Repeat the complete candidate selection and check that the selected
    // gendisk, its partition geometry and its usage have not changed.
    if select_bound_disk(runner, &manifest.disk)? != *disk {
        return Err(LiveInstallError::Invalid(
            "target disk identity changed before partitioning",
        ));
    }
    verify_unmounted_disk(runner, disk)?;
    crate::shared::storage::validate_disk_geometry(runner, &disk.device, firmware)?;
    if disk.kernel.partitions()? != disk.partitions {
        return Err(LiveInstallError::Invalid(
            "target partition geometry changed before erasure",
        ));
    }
    disk.kernel.verify_idle()?;
    if cancel_if_interrupted(&boundary, &interrupts)? || !boundary.start_erasure()? {
        announce("Installation cancelled before the disk erasure boundary.");
        return Ok(InstallOutcome::Rescue);
    }
    let mut mount_attempted = false;
    let result = (|| -> Result<(), LiveInstallError> {
        let mut installing = CancellableRunner::new(runner, signal_cancellation.clone());
        create_partitions(&mut installing, &layout, &environment)?;
        mount_attempted = true;
        crate::shared::storage::mount_target(&mut installing, &layout, root)?;
        install_mounted(
            &mut installing,
            root,
            &rebound,
            &manifest,
            &assets,
            &layout,
            &devices,
        )
    })();
    if let Err(error) = result {
        // Cleanup must run outside the cancelled command scope.
        let mdev = command(
            "rc-service",
            ["-q", "mdev", "start"],
            "live-recover-device-events",
        )
        .deadline(Duration::from_secs(10));
        if let Err(restart_error) = run_checked(runner, &mdev) {
            eprintln!("rustaller-worker: cannot restore Live device events: {restart_error}");
        }
        if mount_attempted && let Err(unmount_error) = unmount_target(runner, root) {
            eprintln!("rustaller-worker: target cleanup failed: {unmount_error}");
        }
        if interrupts.requested() {
            announce(
                "Installation interrupted after entering the disk erasure phase. Alpine Live recovery remains available.",
            );
        } else {
            announce(
                "Installation failed. Alpine Live and recovery SSH remain running. No final reboot was requested.",
            );
        }
        return Err(error);
    }
    unmount_target(runner, root)?;
    let mut finishing = CancellableRunner::new(runner, signal_cancellation);
    checked(&mut finishing, "sync", [] as [&str; 0], "live-final-sync")?;
    boundary.installed()?;
    announce(&format!(
        "RUSTALLER_INSTALL_COMPLETE target={} firmware={}",
        rebound.plan().target,
        layout.boot_mode().as_str()
    ));
    if rebound.plan().hold == Some(2) {
        announce("Installation verified. Reboot manually to enter the new system.");
        return Ok(InstallOutcome::Held);
    }
    checked(
        &mut finishing,
        "reboot",
        [] as [&str; 0],
        "live-one-final-reboot",
    )?;
    Ok(InstallOutcome::Installed)
}

fn cancel_if_interrupted(
    boundary: &LiveBoundary,
    interrupts: &CommandInterrupts,
) -> Result<bool, LifecycleError> {
    if interrupts.requested() {
        boundary.cancel()?;
    }
    boundary.is_cancelled()
}

/// Commit the cancellation before checking the old disk, so the installer
/// cannot race a manual inspection to the destructive boundary.
pub fn cancel_live<R: CommandRunner>(runner: &mut R) -> Result<&'static str, LifecycleError> {
    LiveBoundary::open()?.cancel()?;
    let verified = (|| -> Result<(), LiveInstallError> {
        let manifest = read_manifest(Path::new("/configs/deployment.manifest"))?;
        if manifest.disk.partition_table_id.is_empty() {
            return Err(LiveInstallError::Invalid(
                "the source had no recorded partition table ID",
            ));
        }
        let disk = select_bound_disk(runner, &manifest.disk)?;
        verify_unmounted_disk(runner, &disk)?;
        let firmware = crate::host::preflight::inspect_firmware(Path::new("/"))
            .map_err(LiveInstallError::Invalid)?;
        if firmware != manifest.boot_mode {
            return Err(LiveInstallError::Invalid("source firmware mode changed"));
        }
        Ok(())
    })();
    if verified.is_err() {
        return Err(LifecycleError::Unsafe(
            "Alpine Live cancellation recorded. The original disk, partition table and firmware could not all be verified. Check the original boot path at the console before rebooting.",
        ));
    }
    Ok(
        "Alpine Live installation cancelled before disk erasure. The original disk, partition table ID and firmware mode match. Verify the original firmware boot path at the console and reboot manually to return.",
    )
}

/// The signed modloop is embedded in the private RAM overlay. Alpine's stock
/// modloop service searches mounted boot media and excludes /, so it cannot
/// discover this file. This entry is used only by our Live sysinit service.
pub fn prepare_live_modules<R: CommandRunner>(runner: &mut R) -> Result<(), LiveInstallError> {
    if effective_uid() != 0
        || !Path::new("/etc/alpine-release").is_file()
        || !fs::read_to_string("/proc/cmdline")?
            .split_whitespace()
            .any(|v| v == "rustaller_live=1")
    {
        return Err(LiveInstallError::Invalid(
            "module setup requires the private Alpine Live environment",
        ));
    }
    let filesystem = capture(
        runner,
        "findmnt",
        ["-nro", "FSTYPE", "--target", "/"],
        "live-modules-root",
    )?;
    validate_live_root(filesystem.trim())?;
    let payload = fs::symlink_metadata("/modloop-virt")?;
    if !payload.is_file() || payload.len() == 0 {
        return Err(LiveInstallError::Invalid(
            "verified Live module payload is missing",
        ));
    }
    let version = capture(runner, "uname", ["-r"], "live-modules-kernel")?;
    let version = version.trim();
    if version.is_empty()
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
    {
        return Err(LiveInstallError::Invalid("invalid Live kernel release"));
    }
    fs::create_dir_all("/.modloop")?;
    checked(
        runner,
        "mount",
        [
            "-t",
            "squashfs",
            "-o",
            "loop,ro",
            "/modloop-virt",
            "/.modloop",
        ],
        "live-mount-verified-modules",
    )?;
    if !Path::new("/.modloop/modules").join(version).is_dir() {
        return Err(LiveInstallError::Invalid(
            "Live kernel and verified module payload do not match",
        ));
    }
    match fs::symlink_metadata("/lib/modules") {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all("/lib/modules")?,
        Ok(_) => fs::remove_file("/lib/modules")?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    std::os::unix::fs::symlink("/.modloop/modules", "/lib/modules")?;
    fs::create_dir_all("/lib/firmware")?;
    if let Ok(entries) = fs::read_dir("/.modloop/modules/firmware") {
        for entry in entries {
            let entry = entry?;
            let destination = Path::new("/lib/firmware").join(entry.file_name());
            if fs::symlink_metadata(&destination).is_err() {
                std::os::unix::fs::symlink(entry.path(), destination)?;
            }
        }
    }
    Ok(())
}

fn install_mounted<R: CommandRunner>(
    runner: &mut R,
    root: &Path,
    plan: &ValidatedLivePlan,
    manifest: &DeploymentManifest,
    assets: &install::PreparedAssets,
    layout: &DiskLayout,
    devices: &super::devices::ResolvedLiveDevices,
) -> Result<(), LiveInstallError> {
    layout.verify_mounts(root)?;
    let root_uuid = filesystem_uuid(runner, &layout.root_partition())?;
    let efi_uuid = filesystem_uuid(runner, &layout.boot_partition())?;
    crate::targets::boot::verify_mount(runner, root, &efi_uuid)
        .map_err(|_| LiveInstallError::Invalid("target FAT32 /boot mount identity changed"))?;
    install::bootstrap(runner, root, plan, manifest, assets, layout)?;
    mount_pseudo(runner, root)?;
    install::configure(
        runner, root, plan, manifest, assets, layout, &root_uuid, &efi_uuid, devices,
    )?;
    Ok(())
}

/// Factored pure checks are used by mocks; production still establishes all
/// observations itself and does not accept a CLI bypass for these guards.
pub fn validate_live_root(filesystem: &str) -> Result<(), LiveInstallError> {
    if matches!(filesystem, "tmpfs" | "rootfs" | "ramfs") {
        Ok(())
    } else {
        Err(LiveInstallError::Invalid(
            "the running root is not an in-memory Live filesystem",
        ))
    }
}
pub fn same_physical_disk(expected: &DiskIdentity, found: &DiskIdentity) -> bool {
    expected.same_physical_disk(found)
}

#[derive(Debug, Eq, PartialEq)]
pub struct ResolvedLiveDisk {
    identity: DiskIdentity,
    kernel: KernelDisk,
}

impl ResolvedLiveDisk {
    pub fn sysfs_path(&self) -> &Path {
        self.kernel.sysfs_path()
    }
}

impl std::ops::Deref for ResolvedLiveDisk {
    type Target = DiskIdentity;

    fn deref(&self) -> &Self::Target {
        &self.identity
    }
}

pub fn select_bound_disk<R: CommandRunner>(
    runner: &mut R,
    expected: &DiskIdentity,
) -> Result<ResolvedLiveDisk, LiveInstallError> {
    if !expected.has_binding() {
        return Err(LiveInstallError::Invalid(
            "the source disk has no acceptable identity binding",
        ));
    }
    let inventory = capture(
        runner,
        "lsblk",
        ["-dnpo", "NAME,TYPE"],
        "live-enumerate-block-disks",
    )?;
    let mut matches = Vec::new();
    for line in inventory.lines() {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        if fields.len() != 2 {
            return Err(LiveInstallError::Invalid("invalid whole-disk inventory"));
        }
        if fields[1] != "disk" {
            continue;
        }
        let (identity, kernel) = observe_disk(runner, fields[0])
            .map_err(|_| LiveInstallError::Invalid("cannot read whole-disk identity"))?;
        if expected.topology_matches(&identity) && expected.serial_matches(&identity) {
            matches.push(ResolvedLiveDisk { identity, kernel });
        }
    }
    if matches.len() != 1 {
        return Err(LiveInstallError::Invalid(
            "the approved stable disk identity is missing or ambiguous",
        ));
    }
    let found = matches.remove(0);
    if !same_physical_disk(expected, &found) {
        return Err(LiveInstallError::Invalid(
            "the approved disk capacity, logical sectors or partition table changed",
        ));
    }
    found.kernel.require_live_sequence()?;
    found.kernel.verify()?;
    Ok(found)
}

fn verify_unmounted_disk<R: CommandRunner>(
    runner: &mut R,
    disk: &ResolvedLiveDisk,
) -> Result<(), LiveInstallError> {
    let device = disk.device.as_str();
    disk.kernel.verify()?;
    disk.kernel.verify_no_holders()?;
    let inventory = capture(
        runner,
        "lsblk",
        ["-nrpo", "NAME,TYPE,MOUNTPOINTS", device],
        "live-check-target-descendants",
    )?;
    let descendants = parse_unmounted_descendants(&inventory, device)?;
    let mut device_ids = vec![disk.kernel.stamp().0];
    let mut geometries = Vec::new();
    for path in descendants.iter().filter(|path| path.as_str() != device) {
        let part = KernelBlock::read(Path::new(path))?;
        if part.sysfs.parent() != Some(disk.sysfs_path()) || device_ids.contains(&part.dev) {
            return Err(LiveInstallError::Invalid(
                "target partition parent is missing or ambiguous",
            ));
        }
        part.verify_no_holders()?;
        let geometry = partition_geometry(&part.sysfs)?.ok_or(LiveInstallError::Invalid(
            "target descendant is not a kernel partition",
        ))?;
        geometries.push(geometry);
        device_ids.push(part.dev);
    }
    geometries.sort_unstable();
    if geometries != disk.partitions {
        return Err(LiveInstallError::Invalid(
            "target partition inventories disagree",
        ));
    }
    let swaps = fs::read_to_string("/proc/swaps")?;
    reject_target_swaps(&descendants, &swaps)?;
    for line in swaps.lines().skip(1) {
        let source = line
            .split_whitespace()
            .next()
            .expect("swap entry checked above");
        let path = PathBuf::from(proc_path(source)?);
        let metadata = fs::metadata(path)?;
        let dev = if metadata.file_type().is_block_device() {
            metadata.rdev()
        } else {
            metadata.dev()
        };
        if device_ids.contains(&dev) {
            return Err(LiveInstallError::Invalid(
                "target disk has active swap under an alias",
            ));
        }
    }
    let numbers: Vec<_> = device_ids.into_iter().map(device_number).collect();
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    if mountinfo.lines().any(|line| {
        line.split_whitespace()
            .nth(2)
            .is_some_and(|number| numbers.iter().any(|dev| dev == number))
            || line
                .split_once(" - ")
                .and_then(|(_, rest)| rest.split_whitespace().nth(1))
                .is_some_and(|source| descendants.iter().any(|path| path == source))
    }) {
        return Err(LiveInstallError::Invalid(
            "a target block-device descendant is still mounted",
        ));
    }
    disk.kernel.verify()?;
    Ok(())
}

fn proc_path(source: &str) -> Result<OsString, LiveInstallError> {
    let mut chars = source.bytes();
    let mut decoded = Vec::with_capacity(source.len());
    let invalid = || LiveInstallError::Invalid("invalid escaped swap inventory path");
    while let Some(byte) = chars.next() {
        if byte == b'\\' {
            let digit = |value: u8| value.checked_sub(b'0').filter(|&d| d < 8);
            let high = chars
                .next()
                .and_then(digit)
                .filter(|&d| d < 4)
                .ok_or_else(invalid)?;
            let mid = chars.next().and_then(digit).ok_or_else(invalid)?;
            let low = chars.next().and_then(digit).ok_or_else(invalid)?;
            decoded.push(high * 64 + mid * 8 + low);
        } else {
            decoded.push(byte);
        }
    }
    Ok(OsString::from_vec(decoded))
}
pub fn parse_unmounted_descendants(
    output: &str,
    device: &str,
) -> Result<Vec<String>, LiveInstallError> {
    let mut paths = Vec::new();
    let mut disk = false;
    for line in output.lines() {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        if fields.len() != 2
            || !fields[0].starts_with("/dev/")
            || !matches!(fields[1], "disk" | "part")
        {
            return Err(LiveInstallError::Invalid(
                "target contains mounts, LVM/RAID/encryption or an invalid descendant inventory",
            ));
        }
        if fields[0] == device {
            if fields[1] != "disk" || disk {
                return Err(LiveInstallError::Invalid(
                    "selected device is not a unique whole disk",
                ));
            }
            disk = true;
        }
        paths.push(fields[0].into());
    }
    if !disk {
        return Err(LiveInstallError::Invalid(
            "selected device is missing from its descendant inventory",
        ));
    }
    Ok(paths)
}
pub fn reject_target_swaps(descendants: &[String], swaps: &str) -> Result<(), LiveInstallError> {
    if !swaps
        .lines()
        .next()
        .is_some_and(|line| line.starts_with("Filename"))
    {
        return Err(LiveInstallError::Invalid(
            "cannot establish active swap inventory",
        ));
    }
    for line in swaps.lines().skip(1) {
        let source = line
            .split_whitespace()
            .next()
            .ok_or(LiveInstallError::Invalid("invalid active swap inventory"))?;
        if descendants.iter().any(|path| path == source) {
            return Err(LiveInstallError::Invalid(
                "target disk has active swap; refusing to disable or overwrite it",
            ));
        }
    }
    Ok(())
}

fn mount_pseudo<R: CommandRunner>(runner: &mut R, root: &Path) -> Result<(), LiveInstallError> {
    for name in ["dev", "proc", "sys", "run"] {
        fs::create_dir_all(root.join(name))?;
    }
    checked(
        runner,
        "mount",
        [
            OsStr::new("--rbind"),
            "/dev".as_ref(),
            root.join("dev").as_os_str(),
        ],
        "target-mount-device-tree",
    )?;
    checked(
        runner,
        "mount",
        [OsStr::new("--make-rslave"), root.join("dev").as_os_str()],
        "target-isolate-device-mounts",
    )?;
    checked(
        runner,
        "mount",
        [
            OsStr::new("-t"),
            "proc".as_ref(),
            "proc".as_ref(),
            root.join("proc").as_os_str(),
        ],
        "target-mount-proc",
    )?;
    checked(
        runner,
        "mount",
        [
            OsStr::new("-t"),
            "sysfs".as_ref(),
            "sysfs".as_ref(),
            root.join("sys").as_os_str(),
        ],
        "target-mount-sys",
    )?;
    Ok(())
}
fn unmount_target<R: CommandRunner>(runner: &mut R, root: &Path) -> Result<(), LiveInstallError> {
    for name in ["sys", "proc", "dev"] {
        let path = root.join(name);
        let path_text = path.to_string_lossy();
        let mounted = capture(
            runner,
            "findmnt",
            ["-nro", "TARGET", "--mountpoint", &path_text],
            "target-check-owned-mount",
        );
        if mounted.is_ok_and(|text| !text.trim().is_empty()) {
            checked(
                runner,
                "umount",
                [OsStr::new("--recursive"), path.as_os_str()],
                "target-unmount-owned-pseudo",
            )?;
        }
    }
    {
        let path = root.join("boot");
        let mountpoint = path.to_string_lossy();
        if capture(
            runner,
            "findmnt",
            ["-nro", "TARGET", "--mountpoint", &mountpoint],
            "target-check-owned-boot-mount",
        )
        .is_ok_and(|text| !text.trim().is_empty())
        {
            checked(runner, "umount", [path.as_os_str()], "target-unmount-boot")?;
        }
    }
    checked(runner, "umount", [root.as_os_str()], "target-unmount-root")?;
    Ok(())
}
fn filesystem_uuid<R: CommandRunner>(
    runner: &mut R,
    device: &str,
) -> Result<String, LiveInstallError> {
    let text = capture(
        runner,
        "blkid",
        ["-s", "UUID", "-o", "value", device],
        "read-new-filesystem-uuid",
    )?;
    let text = text.trim();
    if !crate::shared::storage::valid_uuid(text) {
        return Err(LiveInstallError::Invalid("new filesystem UUID is invalid"));
    }
    Ok(text.into())
}
fn checked<R, I, S>(
    runner: &mut R,
    program: &str,
    args: I,
    phase: &str,
) -> Result<(), LiveInstallError>
where
    R: CommandRunner,
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    run_checked(runner, &command(program, args, phase))?;
    Ok(())
}
fn command<I, S>(program: &str, args: I, phase: &str) -> CommandSpec
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    crate::command::live_command(program, args, phase).env("LC_ALL", "C")
}
fn capture<R, I, S>(
    runner: &mut R,
    program: &str,
    args: I,
    phase: &str,
) -> Result<String, LiveInstallError>
where
    R: CommandRunner,
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let spec = command(program, args, phase).stdout_mode(OutputMode::Capture);
    let bytes = crate::command::capture_checked(runner, &spec)?;
    String::from_utf8(bytes)
        .map_err(|_| LiveInstallError::Invalid("native inventory output is not UTF-8"))
}
fn program_exists(name: &str) -> bool {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .any(|directory| directory.join(name).is_file())
}
fn announce(message: &str) {
    println!("{message}");
    for path in ["/dev/ttyS0", "/dev/console"] {
        if fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_char_device())
            && let Ok(mut file) = OpenOptions::new().write(true).open(path)
        {
            let _ = writeln!(file, "{message}");
        }
    }
}
struct InstallLock {
    path: PathBuf,
}
impl InstallLock {
    fn create(work: &Path) -> Result<Self, LiveInstallError> {
        let path = work.join("install.lock");
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        writeln!(file, "{}", std::process::id())?;
        Ok(Self { path })
    }
}
impl Drop for InstallLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{CommandOutput, MockRunner};

    #[test]
    fn cleanup_unmounts_owned_pseudo_trees_then_fat_boot_before_root() {
        let root = Path::new("/target-rustaller-test");
        let mut responses = Vec::new();
        for name in ["sys", "proc", "dev", "boot"] {
            responses.push(CommandOutput::new(
                Some(0),
                format!("{}\n", root.join(name).display()).into_bytes(),
                vec![],
            ));
            responses.push(CommandOutput::new(Some(0), vec![], vec![]));
        }
        responses.push(CommandOutput::new(Some(0), vec![], vec![]));
        let mut runner = MockRunner::new(responses);
        unmount_target(&mut runner, root).unwrap();
        let unmounts: Vec<_> = runner
            .calls()
            .iter()
            .filter(|c| c.program == "umount")
            .collect();
        assert_eq!(unmounts.len(), 5);
        assert_eq!(unmounts[3].args, [root.join("boot").as_os_str()]);
        assert_eq!(unmounts[4].args, [root.as_os_str()]);
        assert!(unmounts[..3].iter().all(|c| c.args[0] == "--recursive"));
        assert!(
            !runner
                .calls()
                .iter()
                .any(|c| c.args.iter().any(|a| a == root.join("efi").as_os_str()))
        );
    }

    #[test]
    fn cleanup_skips_absent_boot_and_pseudo_mounts_after_bootstrap_failure() {
        let mut runner = MockRunner::new(
            [1, 1, 1, 1, 0].map(|status| CommandOutput::new(Some(status), vec![], vec![])),
        );
        unmount_target(&mut runner, Path::new("/target-rustaller-test")).unwrap();
        assert_eq!(
            runner
                .calls()
                .iter()
                .filter(|c| c.program == "umount")
                .count(),
            1
        );
        assert_eq!(runner.calls().last().unwrap().phase, "target-unmount-root");
    }
}
