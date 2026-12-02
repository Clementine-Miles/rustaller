//! Authenticated host preparation and init-aware kexec handoff.
//! All mutations require a disk-identity-bound confirmation. Tests use only mocks.
use super::{disk, initrd, lifecycle, preflight, sources};
use crate::command::{
    CommandError, CommandInput, CommandOutput, CommandRunner, CommandSpec, OutputMode,
    PipelineOutput, run_checked,
};
use crate::deployment::{DeploymentManifest, DiskIdentity, write_manifest};
use crate::model::{BootMode, InstallPlan, PlanError, Target};
use crate::shared::configure::{public_key_check, valid_public_key};
use crate::worker::initrd_network::{ProxyEndpoint, stage_dns_seed};
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};

/// Published by https://alpinelinux.org/downloads/ and its /keys/ncopa.asc link.
pub const ALPINE_RELEASE_FINGERPRINT: &str = "0482D84022F52DF1C4E7CD43293ACD0907D9495A";
const ALPINE_RELEASE_KEY: &[u8] = include_bytes!("alpine-release.asc");
pub(super) const MAX_TEXT: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostInit {
    Systemd,
    OpenRcInit,
}

pub struct HostDeployment {
    pub manifest: DeploymentManifest,
    pub confirmation: String,
    pub init: HostInit,
    pub alpine: sources::AlpineNetboot,
}

pub struct PreparedHandoff {
    workspace: PathBuf,
    kernel: PathBuf,
    initrd: PathBuf,
    cmdline: String,
    disk: DiskIdentity,
    init: HostInit,
    boot_mode: BootMode,
}
impl PreparedHandoff {
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }
    pub fn kernel(&self) -> &Path {
        &self.kernel
    }
    pub fn initrd(&self) -> &Path {
        &self.initrd
    }
    pub fn command_line(&self) -> &str {
        &self.cmdline
    }
}

#[derive(Debug)]
pub enum HandoffError {
    Invalid(&'static str),
    Plan(PlanError),
    Filesystem(io::Error),
    Command(CommandError),
    MissingTool(&'static str),
    Preflight(preflight::PreflightError),
    Kexec(preflight::KexecError),
    ArmedImage(Box<HandoffError>),
    Lifecycle(lifecycle::LifecycleError),
}
impl fmt::Display for HandoffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(reason) => write!(f, "Cannot prepare installer handoff: {reason}"),
            Self::Plan(error) => error.fmt(f),
            Self::Filesystem(error) => write!(f, "Installer staging failed: {error}"),
            Self::Command(error) => error.fmt(f),
            Self::Lifecycle(error) => error.fmt(f),
            Self::Preflight(error) => error.fmt(f),
            Self::Kexec(error) => error.fmt(f),
            Self::ArmedImage(error) => write!(
                f,
                "{error}; the kexec slot could not be unloaded or verified empty. Inspect the source console before another kexec request"
            ),
            Self::MissingTool(tool) => write!(f, "Required host tool is unavailable: {tool}"),
        }
    }
}
impl std::error::Error for HandoffError {}
impl From<io::Error> for HandoffError {
    fn from(error: io::Error) -> Self {
        Self::Filesystem(error)
    }
}
impl From<CommandError> for HandoffError {
    fn from(error: CommandError) -> Self {
        Self::Command(error)
    }
}
impl From<lifecycle::LifecycleError> for HandoffError {
    fn from(error: lifecycle::LifecycleError) -> Self {
        Self::Lifecycle(error)
    }
}

/// Offline disk/network inspection. Resource fields are deliberately empty:
/// this value cannot be encoded or used as an installation deployment.
pub fn inspect_inventory<R: CommandRunner>(
    runner: &mut R,
    plan: &InstallPlan,
) -> Result<DeploymentManifest, HandoffError> {
    let mut bounded = crate::command::InspectionRunner(runner);
    let runner = &mut bounded;
    plan.validate()
        .map_err(|_| HandoffError::Invalid("invalid installation plan"))?;
    preflight::collect_host_facts(runner, plan.target).map_err(HandoffError::Preflight)?;
    let boot_mode =
        preflight::validate_source_boot(Path::new("/")).map_err(HandoffError::Invalid)?;
    validate_boot_mode(plan, boot_mode)?;
    let roots = disk::discover_root_disks(runner)
        .map_err(|_| HandoffError::Invalid("cannot bind a unique source root disk"))?;
    let selected = plan
        .target_disk
        .as_deref()
        .map(|path| path.strip_prefix("/dev/").unwrap_or(path));
    let name = disk::select_root_disk(&roots, selected)
        .map_err(|_| HandoffError::Invalid("select one whole source root disk explicitly"))?;
    let device = format!("/dev/{name}");
    disk::validate_target_disk_path(Path::new(&device))
        .map_err(|_| HandoffError::Invalid("selected disk is not a block device"))?;
    let manifest = DeploymentManifest {
        disk: read_disk_identity(runner, &device)?,
        boot_mode,
        authorization: String::new(),
        alpine_branch: String::new(),
        debian_codename: String::new(),
        gentoo_stage3: None,
        network: network_for_plan(runner, plan)?,
    };
    manifest
        .validate_inventory()
        .map_err(|_| HandoffError::Invalid("unsupported disk or network inventory"))?;
    if plan.hold != Some(1) {
        crate::shared::storage::validate_disk_geometry(runner, &manifest.disk.device, boot_mode)
            .map_err(|_| HandoffError::Invalid("unsupported disk geometry"))?;
        crate::shared::storage::planned_partition_sizes(
            boot_mode,
            manifest.disk.size_bytes,
            plan.system.boot_size_mib.unwrap_or(512),
            plan.system.root_size_mib,
        )
        .map_err(|_| HandoffError::Invalid("disk too small for planned partitions"))?;
        crate::shared::network::validate_inventory_network_policy(plan, &manifest).map_err(
            |_| HandoffError::Invalid("incompatible inherited network and target policy"),
        )?;
    }
    Ok(manifest)
}

/// Installation discovery. Downloads only bounded release metadata into memory.
pub fn discover<R: CommandRunner>(
    runner: &mut R,
    plan: &InstallPlan,
) -> Result<HostDeployment, HandoffError> {
    plan.validate()
        .map_err(|_| HandoffError::Invalid("invalid installation plan"))?;
    if !plan.target.is_automatic() {
        return Err(HandoffError::Invalid(
            "kexec handoff requires an automatic target or Alpine rescue",
        ));
    }
    preflight::collect_host_facts(runner, plan.target).map_err(HandoffError::Preflight)?;
    let boot_mode =
        preflight::validate_source_boot(Path::new("/")).map_err(HandoffError::Invalid)?;
    validate_boot_mode(plan, boot_mode)?;
    let init_path = fs::read_link("/proc/1/exe")?;
    let init = detect_init(&init_path)?;
    for tool in [
        "curl",
        "gpg",
        "tar",
        "gzip",
        "zcat",
        "cpio",
        "kexec",
        "ip",
        "lsblk",
        "blkid",
        "sha256sum",
        "ssh-keygen",
    ] {
        if !program_available(tool) {
            return Err(HandoffError::MissingTool(tool));
        }
    }
    if !program_available(match init {
        HostInit::Systemd => "systemctl",
        HostInit::OpenRcInit => "openrc-shutdown",
    }) {
        return Err(HandoffError::Invalid(
            "native init shutdown tool is missing",
        ));
    }
    let disabled = read_text(Path::new("/proc/sys/kernel/kexec_load_disabled"))?;
    let lockdown = match read_text(Path::new("/sys/kernel/security/lockdown")) {
        Ok(text) => Some(text),
        Err(HandoffError::Filesystem(error)) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let kernel_config = running_kernel_config(runner)?;
    preflight::validate_one_reboot_support(&kernel_config, &disabled, lockdown.as_deref(), true)
        .map_err(HandoffError::Kexec)?;
    let roots = disk::discover_root_disks(runner)
        .map_err(|_| HandoffError::Invalid("cannot bind a unique source root disk"))?;
    let selected = plan
        .target_disk
        .as_deref()
        .map(|path| path.strip_prefix("/dev/").unwrap_or(path));
    let name = disk::select_root_disk(&roots, selected)
        .map_err(|_| HandoffError::Invalid("select one whole source root disk explicitly"))?;
    let device = format!("/dev/{name}");
    disk::validate_target_disk_path(Path::new(&device))
        .map_err(|_| HandoffError::Invalid("selected disk is not a block device"))?;
    let identity = read_disk_identity(runner, &device)?;
    if !identity.has_binding() {
        return Err(HandoffError::Invalid(
            "target disk needs a device identifier or a stable controller slot with a partition-table ID",
        ));
    }
    crate::shared::storage::validate_disk_geometry(runner, &device, boot_mode).map_err(|_| {
        HandoffError::Invalid(
            "disk is read-only or its logical sector size is unsupported for this firmware",
        )
    })?;
    if plan.hold != Some(1) {
        crate::shared::storage::planned_partition_sizes(
            boot_mode,
            identity.size_bytes,
            plan.system.boot_size_mib.unwrap_or(512),
            plan.system.root_size_mib,
        )
        .map_err(|_| {
            HandoffError::Invalid("disk is too small for the planned FAT32 and root partitions")
        })?;
    }
    let network = network_for_plan(runner, plan)?;
    let alpine =
        sources::parse_alpine_netboot(&fetch_text(runner, sources::ALPINE_RELEASES_URL)?, "x86_64")
            .map_err(|_| HandoffError::Invalid("invalid official Alpine netboot metadata"))?;
    let debian_codename = if plan.target == Target::Debian && plan.hold != Some(1) {
        match sources::parse_debian_release_metadata(&fetch_text(
            runner,
            sources::DEBIAN_RELEASE_URL,
        )?)
        .map_err(|_| HandoffError::Invalid("invalid Debian stable metadata"))?
        {
            sources::StableRelease::Debian { codename, .. } => codename,
            _ => unreachable!(),
        }
    } else {
        String::new()
    };
    let gentoo_stage3 = if plan.target == Target::Gentoo && plan.hold != Some(1) {
        Some(
            sources::parse_gentoo_stage3(
                &fetch_text(runner, sources::GENTOO_STAGE3_INDEX_URL)?,
                "x86_64",
            )
            .map_err(|_| {
                HandoffError::Invalid("invalid official Gentoo nomultilib OpenRC stage3 metadata")
            })?,
        )
    } else {
        None
    };
    let manifest = DeploymentManifest {
        disk: identity,
        boot_mode,
        authorization: String::new(),
        alpine_branch: alpine.branch.clone(),
        debian_codename,
        gentoo_stage3,
        network,
    };
    manifest
        .validate()
        .map_err(|_| HandoffError::Invalid("unsupported disk or network inventory"))?;
    if plan.hold != Some(1) {
        crate::shared::network::validate_network_policy(plan, &manifest).map_err(|_| {
            HandoffError::Invalid("incompatible inherited network and target policy")
        })?;
    }
    let confirmation = confirmation_for_plan(runner, plan, &manifest)?;
    Ok(HostDeployment {
        manifest,
        confirmation,
        init,
        alpine,
    })
}

pub fn detect_init(executable: &Path) -> Result<HostInit, HandoffError> {
    match executable.file_name().and_then(OsStr::to_str) {
        Some("systemd") => Ok(HostInit::Systemd),
        Some("openrc-init") => Ok(HostInit::OpenRcInit),
        _ => Err(HandoffError::Invalid(
            "one-reboot handoff currently requires systemd or openrc-init PID 1; BusyBox/SysV shutdown has no verified kexec adapter",
        )),
    }
}

pub fn confirmation_for_plan<R: CommandRunner>(
    runner: &mut R,
    plan: &InstallPlan,
    manifest: &DeploymentManifest,
) -> Result<String, HandoffError> {
    let disk = &manifest.disk;
    let action = if plan.hold == Some(1) {
        "RESCUE"
    } else if disk.has_device_identifier() {
        "ERASE"
    } else {
        "ERASE-TOPOLOGY"
    };
    // Normalize host-resolved fields that do not affect disk authorization.
    // Include optional FRP use without transmitting its configuration.
    let mut normalized = plan.clone();
    normalized.target_disk = Some(disk.device.clone());
    normalized.post_install.hostname = None;
    normalized.ssh_keys.clear();
    let frp = normalized.frpc_config.take().is_some();
    let mut input = crate::codec::encode_plan(&normalized)
        .map_err(|_| HandoffError::Invalid("cannot encode disk authorization plan"))?;
    input.extend_from_slice(b"rustaller disk authorization v2\0");
    input.push(u8::from(frp));
    input.push(u8::from(manifest.boot_mode == BootMode::Efi));
    for part in [
        &disk.device,
        &disk.serial,
        &disk.wwn,
        &disk.namespace_id,
        &disk.topology,
        &disk.partition_table_id,
    ] {
        input.extend_from_slice(&(part.len() as u32).to_le_bytes());
        input.extend_from_slice(part.as_bytes());
    }
    input.extend_from_slice(&disk.size_bytes.to_le_bytes());
    input.extend_from_slice(&disk.logical_sector_size.to_le_bytes());
    input.extend_from_slice(&disk.kernel_stamp.0.to_le_bytes());
    input.extend_from_slice(&disk.kernel_stamp.1.to_le_bytes());
    for &(number, start, len) in &disk.partitions {
        input.extend_from_slice(&number.to_le_bytes());
        input.extend_from_slice(&start.to_le_bytes());
        input.extend_from_slice(&len.to_le_bytes());
    }
    let output = capture(
        runner,
        &spec("sha256sum", ["-"], "disk-authorization").stdin(CommandInput::Bytes(input)),
    )?;
    let digest = output
        .trim_end()
        .strip_suffix("  -")
        .filter(|value| value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or(HandoffError::Invalid("invalid disk authorization digest"))?;
    Ok(format!("{action} {} {digest}", disk.device))
}

fn validate_boot_mode(plan: &InstallPlan, running: BootMode) -> Result<(), HandoffError> {
    if plan.force_boot_mode.is_some_and(|mode| mode != running) {
        return Err(HandoffError::Invalid(
            "one-reboot installation cannot change the running BIOS/UEFI firmware mode",
        ));
    }
    Ok(())
}

pub fn read_disk_identity<R: CommandRunner>(
    runner: &mut R,
    device: &str,
) -> Result<DiskIdentity, HandoffError> {
    Ok(observe_disk(runner, device)?.0)
}

pub(crate) fn observe_disk<R: CommandRunner>(
    runner: &mut R,
    device: &str,
) -> Result<(DiskIdentity, disk::KernelDisk), HandoffError> {
    if !valid_device(device) {
        return Err(HandoffError::Invalid("unsafe disk device path"));
    }
    let kernel = disk::KernelDisk::read(Path::new(device))?;
    let partitions = kernel.partitions()?;
    let sysfs = kernel.sysfs_path();
    let properties = capture(
        runner,
        &spec(
            "lsblk",
            ["-dnbPo", "SIZE,SERIAL,WWN", "--", device],
            "handoff-disk-identity",
        ),
    )?;
    let [size, mut serial, wwn] = parse_disk_properties(&properties)?;
    let partition_table_id = probe_partition_table_id(runner, device)?;
    let wwid = disk::read_sysfs_identifier(&sysfs.join("wwid"))?;
    let nsid = disk::read_sysfs_identifier(&sysfs.join("nsid"))?;
    let namespace_id = if !nsid.is_empty()
        && ["eui.", "uuid.", "nguid.", "naa."]
            .iter()
            .any(|prefix| wwid.starts_with(prefix))
    {
        normalize_hardware_id(&wwid)
    } else {
        String::new()
    };
    // Prefer values common to udev and mdev boots. Virtio and SATA expose
    // serial in different attributes and older virtio kernels may omit it.
    for key in ["serial", "device/serial"] {
        let native = disk::read_sysfs_identifier(&sysfs.join(key))?;
        if !native.is_empty() {
            serial = native;
            break;
        }
    }
    if kernel != disk::KernelDisk::read(Path::new(device))?
        || partitions != kernel.partitions()?
        || size.parse::<u64>().ok() != Some(kernel.size_bytes)
    {
        return Err(HandoffError::Invalid(
            "kernel disk inventory changed during observation",
        ));
    }
    let identity = DiskIdentity {
        device: device.into(),
        size_bytes: kernel.size_bytes,
        serial: usable_serial(serial),
        wwn: if !nsid.is_empty() {
            // A controller serial can describe multiple NVMe namespaces.
            // Use a real namespace identifier and the namespace topology.
            String::new()
        } else if wwid.starts_with("naa.") || wwid.starts_with("eui.") {
            normalize_hardware_id(&wwid)
        } else {
            normalize_hardware_id(&wwn)
        },
        partition_table_id,
        namespace_id,
        topology: disk::stable_topology(sysfs, &nsid),
        logical_sector_size: kernel.logical_sector_size,
        kernel_stamp: kernel.stamp(),
        partitions,
    };
    // Native NVMe serial is a controller identifier. It cannot authorize a
    // particular namespace by itself even if only one happens to be visible.
    let identity = if !nsid.is_empty() && identity.namespace_id.is_empty() {
        DiskIdentity {
            serial: String::new(),
            ..identity
        }
    } else {
        identity
    };
    Ok((identity, kernel))
}

fn probe_partition_table_id<R: CommandRunner>(
    runner: &mut R,
    device: &str,
) -> Result<String, HandoffError> {
    // Probe the disk directly. The udev or blkid cache may hold an ID from a
    // previous instance of this Linux device name.
    let command = spec(
        "blkid",
        ["-p", "-s", "PTUUID", "-o", "value", "--", device],
        "disk-probe-partition-table-id",
    )
    .stdout_mode(OutputMode::Capture)
    .stderr_mode(OutputMode::Discard);
    let output = runner.run(&command)?;
    if matches!(output.status, Some(0 | 2)) && output.stdout.is_empty() {
        return Ok(String::new());
    }
    let id = std::str::from_utf8(&output.stdout)
        .map_err(|_| HandoffError::Invalid("invalid probed partition-table ID"))?
        .trim_end_matches('\n');
    if output.status != Some(0) || !crate::shared::storage::valid_uuid(id) {
        return Err(HandoffError::Invalid(
            "ambiguous or invalid probed partition-table ID",
        ));
    }
    Ok(id.to_owned())
}

fn parse_disk_properties(text: &str) -> Result<[String; 3], HandoffError> {
    let fail = || HandoffError::Invalid("malformed whole-disk identity from lsblk");
    let mut rest = text.trim_end_matches('\n');
    let mut values = [String::new(), String::new(), String::new()];
    for (index, (field, value)) in ["SIZE=", "SERIAL=", "WWN="]
        .into_iter()
        .zip(&mut values)
        .enumerate()
    {
        let quoted = rest
            .strip_prefix(field)
            .and_then(|value| value.strip_prefix('"'))
            .ok_or_else(fail)?;
        let (raw, tail) = quoted.split_once('"').ok_or_else(fail)?;
        let mut decoded = Vec::with_capacity(raw.len());
        let mut bytes = raw.as_bytes().iter().copied();
        while let Some(byte) = bytes.next() {
            if byte != b'\\' {
                decoded.push(byte);
                continue;
            }
            let hex = |b: u8| char::from(b).to_digit(16).map(|n| n as u8);
            if bytes.next() != Some(b'x') {
                return Err(fail());
            }
            let high = bytes.next().and_then(hex).ok_or_else(fail)?;
            let low = bytes.next().and_then(hex).ok_or_else(fail)?;
            decoded.push((high << 4) | low);
        }
        let decoded = String::from_utf8(decoded).map_err(|_| fail())?;
        if decoded.len() > 256 || decoded.chars().any(char::is_control) {
            return Err(fail());
        }
        *value = decoded.trim().to_owned();
        rest = if index == 2 {
            tail
        } else {
            tail.strip_prefix(' ').ok_or_else(fail)?
        };
    }
    if !rest.is_empty() {
        return Err(fail());
    }
    Ok(values)
}

fn usable_serial(value: String) -> String {
    if value.eq_ignore_ascii_case("unknown")
        || value.eq_ignore_ascii_case("none")
        || value.eq_ignore_ascii_case("n/a")
        || value.bytes().all(|b| b == b'0')
    {
        String::new()
    } else {
        value
    }
}

fn normalize_hardware_id(value: &str) -> String {
    let value = value.to_ascii_lowercase();
    let id = ["0x", "naa.", "eui.", "nguid.", "uuid."]
        .iter()
        .find_map(|prefix| value.strip_prefix(prefix))
        .unwrap_or(&value);
    if id.len() >= 16
        && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
        && id.bytes().any(|b| b.is_ascii_hexdigit() && b != b'0')
    {
        id.into()
    } else {
        String::new()
    }
}

pub use super::network::{collect_network, parse_addresses, parse_default_gateway};

fn network_for_plan<R: CommandRunner>(
    runner: &mut R,
    plan: &InstallPlan,
) -> Result<Vec<crate::deployment::NetworkInterface>, HandoffError> {
    match &plan.system.explicit_network {
        Some(explicit) => super::network::collect_explicit_network(runner, explicit),
        None => collect_network(runner),
    }
}

/// Prepare only after exact disk confirmation; failures leave boot state unchanged.
pub fn prepare<R: CommandRunner>(
    runner: &mut R,
    plan: &InstallPlan,
    deployment: &HostDeployment,
    confirmation: &str,
    worker: &[u8],
) -> Result<PreparedHandoff, HandoffError> {
    plan.validate_install_credentials()
        .map_err(HandoffError::Plan)?;
    deployment
        .manifest
        .validate()
        .map_err(|_| HandoffError::Invalid("invalid deployment inventory"))?;
    validate_boot_mode(plan, deployment.manifest.boot_mode)?;
    validate_selected_source(deployment)?;
    if !plan.target.is_automatic() {
        return Err(HandoffError::Invalid(
            "automatic target or Alpine rescue required",
        ));
    }
    if confirmation != deployment.confirmation
        || confirmation != confirmation_for_plan(runner, plan, &deployment.manifest)?
    {
        return Err(HandoffError::Invalid(
            "handoff confirmation does not match this action and device identity",
        ));
    }
    if plan.ssh_keys.iter().any(|key| !valid_public_key(key)) {
        return Err(HandoffError::Invalid(
            "SSH public-key sources must be resolved before handoff",
        ));
    }
    if read_disk_identity(runner, &deployment.manifest.disk.device)? != deployment.manifest.disk {
        return Err(HandoffError::Invalid(
            "disk identity changed after confirmation",
        ));
    }
    for key in &plan.ssh_keys {
        verify_public_key(runner, key)?;
    }
    let operation = lifecycle::Preparation::begin()?;
    let outcome = (|| {
        let mut runner = lifecycle::CancelAware(&operation, runner);
        let prepared = prepare_owned(
            &mut runner,
            plan,
            deployment,
            &operation.workspace(),
            worker,
        )?;
        operation.finish()?;
        Ok(prepared)
    })();
    if outcome.is_err() {
        operation.discard()?;
    }
    outcome
}

fn prepare_owned<R: CommandRunner>(
    runner: &mut R,
    plan: &InstallPlan,
    deployment: &HostDeployment,
    workspace: &Path,
    worker: &[u8],
) -> Result<PreparedHandoff, HandoffError> {
    let transport = Transport::from_environment()?;
    prepare_with_transport(runner, plan, deployment, workspace, worker, &transport)
}

fn prepare_with_transport<R: CommandRunner>(
    runner: &mut R,
    plan: &InstallPlan,
    deployment: &HostDeployment,
    workspace: &Path,
    worker: &[u8],
    transport: &Transport,
) -> Result<PreparedHandoff, HandoffError> {
    let archive = workspace.join(&deployment.alpine.filename);
    download(runner, &deployment.alpine.url, &archive, 1024 * 1024 * 1024)?;
    let signature = workspace.join("alpine-netboot.asc");
    download(
        runner,
        &deployment.alpine.signature_url,
        &signature,
        32 * 1024,
    )?;
    verify_alpine_archive(
        runner,
        workspace,
        &archive,
        &signature,
        &deployment.alpine.sha256,
    )?;
    let extracted = workspace.join("netboot");
    fs::create_dir(&extracted)?;
    // The verified Alpine Live kernel is independent of target-specific policy.
    let kernel_member = "boot/vmlinuz-virt";
    let initrd_member = "boot/initramfs-virt";
    let modloop_member = "boot/modloop-virt";
    run_checked(
        runner,
        &spec(
            "tar",
            [
                OsStr::new("-xzf"),
                archive.as_os_str(),
                "--no-same-owner".as_ref(),
                "-C".as_ref(),
                extracted.as_os_str(),
                kernel_member.as_ref(),
                initrd_member.as_ref(),
                modloop_member.as_ref(),
            ],
            "handoff-extract-verified-netboot",
        ),
    )?;
    let kernel = extracted.join(kernel_member);
    let original_initrd = extracted.join(initrd_member);
    let modloop = extracted.join(modloop_member);
    for path in [&kernel, &original_initrd, &modloop] {
        validate_payload(path)?;
    }
    let mut resolved = plan.clone();
    resolved.target_disk = Some(deployment.manifest.disk.device.clone());
    let overlay = workspace.join("overlay");
    fs::create_dir(&overlay)?;
    for path in ["configs", "etc/apk", "etc/init.d", "etc/runlevels/default"] {
        fs::create_dir_all(overlay.join(path))?;
    }
    transport.stage(&overlay)?;
    if !transport.environment.is_empty() {
        fs::create_dir(overlay.join("etc/conf.d"))?;
        private_file(
            &overlay.join("etc/conf.d/rustaller"),
            transport.environment.as_bytes(),
            0o600,
        )?;
    }
    if let Some(source) = &plan.frpc_config {
        let contents = source_text(runner, workspace, "frpc-source", source)?;
        private_file(
            &overlay.join("configs/frpc.toml"),
            contents.as_bytes(),
            0o600,
        )?;
        resolved.frpc_config = Some("/configs/frpc.toml".into());
    }
    initrd::install_worker_and_plan(&overlay, &resolved, worker)
        .map_err(|_| HandoffError::Invalid("cannot stage matching worker and private plan"))?;
    let mut authorized = deployment.manifest.clone();
    authorized
        .authorization
        .clone_from(&deployment.confirmation);
    write_manifest(&overlay.join("configs/deployment.manifest"), &authorized)
        .map_err(|_| HandoffError::Invalid("cannot stage deployment manifest"))?;
    fs::copy(&modloop, overlay.join("modloop-virt"))?;
    private_file(&overlay.join("etc/.default_boot_services"), b"", 0o600)?;
    // A provider's attached cidata disk must not inject tiny-cloud services or
    // configuration into the private installer environment.
    private_file(&overlay.join("etc/tiny-cloud.disabled"), b"", 0o600)?;
    // This private RAM boot has an independent recovery shell on local
    // consoles. Installed systems keep their native authenticated gettys.
    private_file(&overlay.join("etc/inittab"), LIVE_INITTAB.as_bytes(), 0o644)?;
    let live_world = live_package_world(&resolved);
    private_file(&overlay.join("etc/apk/world"), live_world.as_bytes(), 0o644)?;
    let repos = format!(
        "{}/{}/main\n{}/{}/community\n",
        sources::ALPINE_ARCHIVE,
        deployment.alpine.branch,
        sources::ALPINE_ARCHIVE,
        deployment.alpine.branch
    );
    private_file(
        &overlay.join("etc/apk/repositories"),
        repos.as_bytes(),
        0o644,
    )?;
    private_file(
        &overlay.join("etc/init.d/rustaller"),
        LIVE_SERVICE.as_bytes(),
        0o755,
    )?;
    private_file(
        &overlay.join("etc/init.d/modloop"),
        LIVE_MODULE_SERVICE.as_bytes(),
        0o755,
    )?;
    symlink(
        "/etc/init.d/rustaller",
        overlay.join("etc/runlevels/default/rustaller"),
    )?;
    let overlay_archive = workspace.join("rustaller.apkovl.tar.gz");
    run_checked(
        runner,
        &spec(
            "tar",
            [
                OsStr::new("-czf"),
                overlay_archive.as_os_str(),
                "--numeric-owner".as_ref(),
                "--owner=0".as_ref(),
                "--group=0".as_ref(),
                "-C".as_ref(),
                overlay.as_os_str(),
                ".".as_ref(),
            ],
            "handoff-pack-private-overlay",
        ),
    )?;
    fs::set_permissions(&overlay_archive, fs::Permissions::from_mode(0o600))?;
    let initrd_root = workspace.join("initrd-root");
    let mut checked = CheckedPipelines(runner);
    initrd::unpack_initrd(&mut checked, &original_initrd, &initrd_root)
        .map_err(|_| HandoffError::Invalid("verified initrd could not be unpacked"))?;
    initrd::stage_alpine_initrd(&initrd_root, &resolved, worker)
        .map_err(|_| HandoffError::Invalid("unsupported Alpine initrd network anchor"))?;
    write_manifest(
        &initrd_root.join("configs/deployment.manifest"),
        &authorized,
    )
    .map_err(|_| HandoffError::Invalid("cannot stage initrd deployment manifest"))?;
    if resolved.system.dns.mode == crate::config::DnsMode::Auto {
        stage_dns_seed(&initrd_root, &resolved.system.network)?;
    }
    transport.stage(&initrd_root)?;
    if !transport.environment.is_empty() {
        let init_path = initrd_root.join("init");
        let contents = read_text(&init_path)?;
        let (shebang, remainder) = contents.split_once('\n').ok_or(HandoffError::Invalid(
            "Alpine initrd init lacks its interpreter line",
        ))?;
        if !shebang.starts_with("#!") {
            return Err(HandoffError::Invalid(
                "Alpine initrd init lacks its interpreter line",
            ));
        }
        let script = format!(
            "{shebang}\n# rustaller private transport settings; never placed on the kernel command line\n. /configs/transport.env\n{remainder}"
        );
        crate::fsutil::atomic_replace(&init_path, script.as_bytes(), 0o755)?;
    }
    fs::copy(
        &overlay_archive,
        initrd_root.join("rustaller.apkovl.tar.gz"),
    )?;
    fs::set_permissions(
        initrd_root.join("rustaller.apkovl.tar.gz"),
        fs::Permissions::from_mode(0o600),
    )?;
    let prepared_initrd = workspace.join("initramfs-rustaller");
    initrd::repack_initrd(&mut checked, &initrd_root, &prepared_initrd)
        .map_err(|_| HandoffError::Invalid("prepared initrd pipeline failed"))?;
    fs::set_permissions(&prepared_initrd, fs::Permissions::from_mode(0o600))?;
    validate_payload(&prepared_initrd)?;
    let cmdline = format!(
        "alpine_repo={}/{}/main apkovl=/rustaller.apkovl.tar.gz modloop=/modloop-virt rustaller_live=1 console=tty0 console=ttyS0,115200n8 modules=loop,squashfs",
        sources::ALPINE_ARCHIVE,
        deployment.alpine.branch
    );
    Ok(PreparedHandoff {
        workspace: workspace.to_owned(),
        kernel,
        initrd: prepared_initrd,
        cmdline,
        disk: deployment.manifest.disk.clone(),
        init: deployment.init,
        boot_mode: deployment.manifest.boot_mode,
    })
}

const LIVE_SERVICE: &str = "#!/sbin/openrc-run\nname=\"rustaller Live installer\"\ndescription=\"Install the identity-bound target from the private Rust plan\"\ncommand=/rustaller-worker\ncommand_args=\"live-install /configs/install.plan /configs/deployment.manifest\"\ncommand_background=yes\npidfile=/run/rustaller-installer.pid\noutput_log=/var/log/rustaller.log\nerror_log=/var/log/rustaller.log\ndepend() {\n    need modloop\n}\n";
const LIVE_MODULE_SERVICE: &str = "#!/sbin/openrc-run\nname=\"verified rustaller Live modules\"\ndepend() {\n    before hwdrivers modules\n}\nstart() {\n    /rustaller-worker live-modules\n}\n";
const LIVE_INITTAB: &str = "::sysinit:/sbin/openrc sysinit\n::sysinit:/sbin/openrc boot\n::wait:/sbin/openrc default\ntty1::respawn:/bin/ash -l\nttyS0::respawn:/bin/ash -l\n::ctrlaltdel:/sbin/reboot\n::shutdown:/sbin/openrc shutdown\n";

fn live_package_world(plan: &InstallPlan) -> String {
    // Alpine 3.24 util-linux is an empty compatibility metapackage. The Live
    // guard runs findmnt/lsblk before it can install any further prerequisites.
    // alpine-conf and arch-install-scripts both provide cmd:genfstab. Arch's
    // private Live needs Alpine's runtime, not its setup scripts. Use the
    // alpine-base runtime dependencies without alpine-conf for this target;
    // APK still authenticates and resolves every package normally.
    let base = if plan.target == Target::Arch {
        format!("{}\n", initrd::ARCH_LIVE_BASE_PACKAGES.join("\n"))
    } else {
        "alpine-base\n".to_owned()
    };
    let mut world = format!(
        "{base}ca-certificates\ncurl\ngnupg\nopenssh\nfindmnt\nlsblk\nblkid\nmount\numount\nutil-linux-misc\n"
    );
    if plan.account_name() != "root" {
        world.push_str("sudo\n");
    }
    world
}

/// Load using kexec_file_load, verify loaded state, then ask PID 1 to shut down
/// services and execute the loaded kernel. Rust never installs a GRUB fallback
/// or requests a legacy load. Native PID 1 may restart the original OS if the
/// actual kexec syscall fails; one final firmware reboot describes success.
pub fn execute<R: CommandRunner>(
    runner: &mut R,
    prepared: &PreparedHandoff,
) -> Result<(), HandoffError> {
    if preflight::validate_source_boot(Path::new("/")).map_err(HandoffError::Invalid)?
        != prepared.boot_mode
    {
        return Err(HandoffError::Invalid(
            "firmware mode changed during preparation",
        ));
    }
    validate_payload(&prepared.kernel)?;
    validate_payload(&prepared.initrd)?;
    if read_disk_identity(runner, &prepared.disk.device)? != prepared.disk {
        return Err(HandoffError::Invalid("disk identity changed before kexec"));
    }
    crate::shared::storage::validate_disk_geometry(
        runner,
        &prepared.disk.device,
        prepared.boot_mode,
    )
    .map_err(|_| HandoffError::Invalid("disk geometry or write access changed before kexec"))?;
    let memory = read_text(Path::new("/proc/meminfo"))?;
    let available = memory
        .lines()
        .find_map(|line| {
            line.strip_prefix("MemAvailable:")
                .and_then(|line| line.split_whitespace().next())
                .and_then(|number| number.parse::<u64>().ok())
        })
        .ok_or(HandoffError::Invalid(
            "cannot establish kexec memory headroom",
        ))?
        * 1024;
    let required = fs::metadata(&prepared.kernel)?
        .len()
        .saturating_add(fs::metadata(&prepared.initrd)?.len())
        .saturating_add(64 * 1024 * 1024);
    if available < required {
        return Err(HandoffError::Invalid(
            "not enough available RAM to load verified kernel/initrd safely",
        ));
    }
    let current_init = detect_init(&fs::read_link("/proc/1/exe")?)?;
    if current_init != prepared.init {
        return Err(HandoffError::Invalid("PID 1 changed during preparation"));
    }
    if current_init == HostInit::OpenRcInit
        && !fs::metadata("/run/openrc/init.fifo")
            .is_ok_and(|metadata| metadata.file_type().is_fifo())
    {
        return Err(HandoffError::Invalid(
            "openrc-init command FIFO is unavailable",
        ));
    }
    let operation = lifecycle::Handoff::begin(&prepared.workspace)?;
    let result = execute_with_facts(runner, prepared, available, current_init);
    if result.is_err() && !matches!(result, Err(HandoffError::ArmedImage(_))) {
        operation.disarmed()?;
    }
    result
}

fn execute_with_facts<R: CommandRunner>(
    runner: &mut R,
    prepared: &PreparedHandoff,
    available: u64,
    current_init: HostInit,
) -> Result<(), HandoffError> {
    let required = fs::metadata(&prepared.kernel)?
        .len()
        .saturating_add(fs::metadata(&prepared.initrd)?.len())
        .saturating_add(64 * 1024 * 1024);
    if available < required || current_init != prepared.init {
        return Err(HandoffError::Invalid("kexec execution facts changed"));
    }
    let prior = capture(
        runner,
        &spec(
            "cat",
            ["/sys/kernel/kexec_loaded"],
            "handoff-check-existing-kernel",
        ),
    )?;
    if prior.trim() != "0" {
        return Err(HandoffError::Invalid(
            "a kexec image is already loaded; refusing to replace another operation",
        ));
    }
    let mut args = vec![
        OsStr::new("-s").to_owned(),
        "-l".into(),
        prepared.kernel.as_os_str().to_owned(),
    ];
    args.push(format!("--initrd={}", prepared.initrd.display()).into());
    args.push(format!("--append={}", prepared.cmdline).into());
    if let Err(error) = run_checked(runner, &spec("kexec", args, "handoff-kexec-file-load")) {
        // The helper can be interrupted after the syscall. A failed exit
        // status alone does not establish an empty kernel slot.
        let state = capture(
            runner,
            &spec(
                "cat",
                ["/sys/kernel/kexec_loaded"],
                "handoff-check-failed-load",
            ),
        );
        if state.is_ok_and(|value| value.trim() == "0") {
            return Err(error.into());
        }
        return Err(HandoffError::ArmedImage(Box::new(error.into())));
    }
    let handoff = (|| {
        let loaded = capture(
            runner,
            &spec(
                "cat",
                ["/sys/kernel/kexec_loaded"],
                "handoff-check-loaded-kernel",
            ),
        )?;
        if loaded.trim() != "1" {
            return Err(HandoffError::Invalid(
                "kernel did not report a loaded kexec image",
            ));
        }
        let shutdown = match prepared.init {
            HostInit::Systemd => spec("systemctl", ["kexec"], "handoff-init-kexec"),
            HostInit::OpenRcInit => {
                spec("openrc-shutdown", ["--kexec", "now"], "handoff-init-kexec")
            }
        };
        run_checked(runner, &shutdown)?;
        Ok(())
    })();
    if let Err(error) = handoff {
        if run_checked(
            runner,
            &spec("kexec", ["-s", "-u"], "handoff-unload-owned-kernel"),
        )
        .is_err()
        {
            return Err(HandoffError::ArmedImage(Box::new(error)));
        }
        return Err(error);
    }
    Ok(())
}

fn validate_selected_source(deployment: &HostDeployment) -> Result<(), HandoffError> {
    let source = &deployment.alpine;
    let parts: Vec<_> = source.version.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()))
        || source.branch != format!("v{}.{}", parts[0], parts[1])
        || source.branch != deployment.manifest.alpine_branch
        || source.filename != format!("alpine-netboot-{}-x86_64.tar.gz", source.version)
        || source.url
            != format!(
                "{}/{}/releases/x86_64/{}",
                sources::ALPINE_ARCHIVE,
                source.branch,
                source.filename
            )
        || source.signature_url != format!("{}.asc", source.url)
        || source.checksum_url != format!("{}.sha256", source.url)
        || source.sha256.len() != 64
        || !source.sha256.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(HandoffError::Invalid(
            "netboot source identity differs from official metadata",
        ));
    }
    Ok(())
}

pub fn verify_alpine_archive<R: CommandRunner>(
    runner: &mut R,
    workspace: &Path,
    archive: &Path,
    signature: &Path,
    sha256: &str,
) -> Result<(), HandoffError> {
    if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(HandoffError::Invalid("invalid expected Alpine SHA256"));
    }
    let key = workspace.join("alpine-release.asc");
    private_file(&key, ALPINE_RELEASE_KEY, 0o600)?;
    let home = workspace.join("gnupg");
    DirBuilder::new().mode(0o700).create(&home)?;
    let base = vec![
        "--no-options".into(),
        "--batch".into(),
        "--no-tty".into(),
        "--no-autostart".into(),
        "--homedir".into(),
        home.as_os_str().to_owned(),
        "--no-auto-key-retrieve".into(),
    ];
    let mut inspect = base.clone();
    inspect.extend([
        "--with-colons".into(),
        "--import-options".into(),
        "show-only".into(),
        "--import".into(),
        key.as_os_str().to_owned(),
    ]);
    let public = capture(runner, &spec("gpg", inspect, "handoff-inspect-release-key"))?;
    if !pinned_primary_key(&public) {
        return Err(HandoffError::Invalid(
            "bundled Alpine release key fingerprint mismatch",
        ));
    }
    let mut import = base.clone();
    import.extend(["--import".into(), key.as_os_str().to_owned()]);
    run_checked(runner, &spec("gpg", import, "handoff-import-release-key"))?;
    let mut verify = base;
    verify.extend([
        "--status-fd".into(),
        "1".into(),
        "--verify".into(),
        signature.as_os_str().to_owned(),
        archive.as_os_str().to_owned(),
    ]);
    let status = capture(
        runner,
        &spec("gpg", verify, "handoff-verify-netboot-signature"),
    )?;
    if !valid_alpine_signature(&status) {
        return Err(HandoffError::Invalid(
            "Alpine archive signature was not made by the pinned release key",
        ));
    }
    let digest = capture(
        runner,
        &spec(
            "sha256sum",
            [OsStr::new("--"), archive.as_os_str()],
            "handoff-verify-netboot-sha256",
        ),
    )?;
    if digest
        .split_whitespace()
        .next()
        .map(|value| value.trim_start_matches('\\'))
        .is_none_or(|value| !value.eq_ignore_ascii_case(sha256))
    {
        return Err(HandoffError::Invalid("Alpine archive SHA256 mismatch"));
    }
    Ok(())
}

pub fn pinned_primary_key(colons: &str) -> bool {
    let mut primary = false;
    let mut found = None;
    let mut count = 0;
    for line in colons.lines() {
        let fields: Vec<_> = line.split(':').collect();
        match fields.first().copied() {
            Some("pub") => {
                primary = true;
                count += 1;
            }
            Some("sub") => primary = false,
            Some("fpr") if primary => {
                if found
                    .replace(fields.get(9).copied().unwrap_or_default())
                    .is_some()
                {
                    return false;
                }
                primary = false;
            }
            _ => {}
        }
    }
    count == 1 && found == Some(ALPINE_RELEASE_FINGERPRINT)
}
pub fn valid_alpine_signature(status: &str) -> bool {
    let mut valid = false;
    for line in status.lines() {
        let Some(line) = line.strip_prefix("[GNUPG:] ") else {
            continue;
        };
        let fields: Vec<_> = line.split_whitespace().collect();
        match fields.first().copied() {
            Some("BADSIG" | "ERRSIG" | "EXPSIG" | "EXPKEYSIG" | "REVKEYSIG" | "NO_PUBKEY") => {
                return false;
            }
            Some("VALIDSIG") => {
                if valid
                    || !(fields.get(1) == Some(&ALPINE_RELEASE_FINGERPRINT)
                        || fields.last() == Some(&ALPINE_RELEASE_FINGERPRINT))
                {
                    return false;
                }
                valid = true;
            }
            _ => {}
        }
    }
    valid
}

/// Resolve and validate credentials before the CLI authorizes a handoff.
/// Only supported public-key lines leave this function.
pub fn resolve_public_keys<R: CommandRunner>(
    runner: &mut R,
    sources: &[String],
) -> Result<Vec<String>, HandoffError> {
    let mut result = Vec::new();
    let mut seen = BTreeSet::new();
    for source in sources {
        let text = if source.trim_start().starts_with("ssh-")
            || source.trim_start().starts_with("ecdsa-")
            || source.trim_start().starts_with("sk-")
        {
            source.clone()
        } else if let Some(user) = source.strip_prefix("github:") {
            fetch_public_keys(runner, &account_key_url("https://github.com", user)?)?
        } else if let Some(user) = source.strip_prefix("gitlab:") {
            fetch_public_keys(runner, &account_key_url("https://gitlab.com", user)?)?
        } else if source.starts_with("https://") {
            fetch_public_keys(runner, source)?
        } else {
            read_public_key_file(Path::new(source))?
        };
        let mut found = false;
        for line in text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
        {
            if !valid_public_key(line) {
                return Err(HandoffError::Invalid(
                    "SSH source contains an unsupported public-key line",
                ));
            }
            found = true;
            if seen.insert(line.to_owned()) {
                if result.len() == 128 {
                    return Err(HandoffError::Invalid(
                        "SSH sources contain more than 128 unique keys",
                    ));
                }
                verify_public_key(runner, line)?;
                result.push(line.to_owned());
            }
        }
        if !found {
            return Err(HandoffError::Invalid("SSH source contains no public keys"));
        }
    }
    if result.is_empty() {
        return Err(HandoffError::Invalid(
            "at least one SSH public key is required",
        ));
    }
    Ok(result)
}

fn verify_public_key<R: CommandRunner>(runner: &mut R, key: &str) -> Result<(), HandoffError> {
    run_checked(
        runner,
        &public_key_check(key, "handoff-validate-public-key"),
    )
    .map_err(|_| HandoffError::Invalid("ssh-keygen could not validate an SSH public key"))?;
    Ok(())
}

fn read_public_key_file(path: &Path) -> Result<String, HandoffError> {
    let invalid = || HandoffError::Invalid("cannot read a bounded absolute SSH public-key file");
    if !path.is_absolute()
        || !fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_TEXT as u64)
    {
        return Err(invalid());
    }
    // The named path can change after stat. Opening with Linux O_NONBLOCK
    // prevents a substituted FIFO from blocking before the descriptor check.
    const O_NONBLOCK: i32 = 0o4000;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NONBLOCK)
        .open(path)
        .map_err(|_| invalid())?;
    let metadata = file.metadata().map_err(|_| invalid())?;
    if !metadata.is_file() || metadata.len() > MAX_TEXT as u64 {
        return Err(invalid());
    }
    let mut source = BufReader::with_capacity(256, file.take((MAX_TEXT + 1) as u64));
    let mut text = String::new();
    // A PEM/OpenSSH header is recognizable before the rest of the file is read.
    // This also rejects an accidentally supplied private key after comments.
    let mut line = String::new();
    while source.read_line(&mut line).map_err(|_| invalid())? > 0 {
        if line.contains("PRIVATE KEY") || line.starts_with("openssh-key-v1") {
            return Err(HandoffError::Invalid(
                "private keys cannot be used as SSH public keys",
            ));
        }
        text.push_str(&line);
        line.clear();
    }
    if text.len() > MAX_TEXT {
        return Err(invalid());
    }
    Ok(text)
}

fn fetch_public_keys<R: CommandRunner>(runner: &mut R, url: &str) -> Result<String, HandoffError> {
    validate_https(url)?;
    let command = spec(
        "curl",
        [
            "--disable",
            "--fail",
            "--silent",
            "--location",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--connect-timeout",
            "15",
            "--max-time",
            "60",
            "--max-filesize",
            "1048576",
            "--config",
            "-",
        ],
        "handoff-fetch-public-keys",
    )
    .stdin(CommandInput::Bytes(curl_url_configuration(url)))
    .stderr_mode(OutputMode::Capture);
    let text = capture(runner, &command)?;
    if text.len() > MAX_TEXT {
        return Err(HandoffError::Invalid(
            "SSH public-key response exceeds its limit",
        ));
    }
    Ok(text)
}

fn account_key_url(base: &str, user: &str) -> Result<String, HandoffError> {
    if user.is_empty()
        || user.len() > 255
        || !user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(HandoffError::Invalid(
            "invalid SSH public-key account source",
        ));
    }
    Ok(format!("{base}/{user}.keys"))
}
fn source_text<R: CommandRunner>(
    runner: &mut R,
    workspace: &Path,
    name: &str,
    source: &str,
) -> Result<String, HandoffError> {
    let path = if source.starts_with("https://") {
        let path = workspace.join(name);
        download(runner, source, &path, MAX_TEXT as u64)?;
        path
    } else {
        let path = PathBuf::from(source);
        if !path.is_absolute() {
            return Err(HandoffError::Invalid(
                "configuration/public-key files must be absolute paths or HTTPS URLs",
            ));
        }
        path
    };
    let text = read_text(&path)?;
    if text.contains("PRIVATE KEY") || text.starts_with("openssh-key-v1") {
        let mut bytes = text.into_bytes();
        bytes.fill(0);
        return Err(HandoffError::Invalid(
            "private keys must not enter an installation plan",
        ));
    }
    Ok(text)
}

/// A fixed allowlist of inherited native network-client settings. This is
/// private environment data, never a kernel argument or executable hook.
#[derive(Default)]
struct Transport {
    environment: String,
    ca: Option<Vec<u8>>,
}
impl Transport {
    fn from_environment() -> Result<Self, HandoffError> {
        Self::from_settings(optional_environment)
    }
    fn from_settings(
        mut get: impl FnMut(&str) -> Result<Option<String>, HandoffError>,
    ) -> Result<Self, HandoffError> {
        let mut values = Vec::new();
        for (lower, upper) in [
            ("http_proxy", "HTTP_PROXY"),
            ("https_proxy", "HTTPS_PROXY"),
            ("no_proxy", "NO_PROXY"),
        ] {
            let low = get(lower)?;
            let high = get(upper)?;
            if let Some(value) = low.as_ref().or(high.as_ref()) {
                if lower != "no_proxy" {
                    validate_proxy(value)?;
                }
                values.push((lower, value.clone()));
            }
            if let Some(value) = high.as_ref().or(low.as_ref()) {
                if upper != "NO_PROXY" {
                    validate_proxy(value)?;
                }
                values.push((upper, value.clone()));
            }
        }
        let has_proxy = values
            .iter()
            .any(|(name, _)| *name != "no_proxy" && *name != "NO_PROXY");
        if !has_proxy && get("ALL_PROXY")?.or(get("all_proxy")?).is_some() {
            return Err(HandoffError::Invalid(
                "Alpine Live requires an explicit HTTP/HTTPS proxy; ALL_PROXY alone is unsupported",
            ));
        }
        let mut explicit_ca = None;
        for name in ["SSL_CERT_FILE", "SSL_CA_CERT_FILE", "CURL_CA_BUNDLE"] {
            if let Some(path) = get(name)? {
                explicit_ca = Some(PathBuf::from(path));
                break;
            }
        }
        let ca = if explicit_ca.is_some() || has_proxy {
            let path =
                explicit_ca.unwrap_or_else(|| PathBuf::from("/etc/ssl/certs/ca-certificates.crt"));
            if !path.is_absolute() {
                return Err(HandoffError::Invalid(
                    "transport CA must use an absolute certificate-bundle path",
                ));
            }
            let text = read_text(&path)?;
            if !text.contains("-----BEGIN CERTIFICATE-----")
                || !text.contains("-----END CERTIFICATE-----")
                || text.contains("PRIVATE KEY")
            {
                return Err(HandoffError::Invalid(
                    "transport CA input must contain only a public PEM certificate bundle",
                ));
            }
            for name in ["SSL_CERT_FILE", "SSL_CA_CERT_FILE", "CURL_CA_BUNDLE"] {
                values.push((name, "/configs/transport-ca.pem".into()));
            }
            Some(text.into_bytes())
        } else {
            None
        };
        let environment = values
            .into_iter()
            .map(|(name, value)| format!("export {name}={}\n", shell_quote(&value)))
            .collect();
        Ok(Self { environment, ca })
    }
    fn stage(&self, root: &Path) -> Result<(), HandoffError> {
        if self.environment.is_empty() {
            return Ok(());
        }
        let directory = root.join("configs");
        match fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Ok(_) => {
                return Err(HandoffError::Invalid(
                    "transport configuration directory is unsafe",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                DirBuilder::new().mode(0o700).create(&directory)?
            }
            Err(error) => return Err(error.into()),
        }
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        private_file(
            &directory.join("transport.env"),
            self.environment.as_bytes(),
            0o600,
        )?;
        if let Some(ca) = &self.ca {
            private_file(&directory.join("transport-ca.pem"), ca, 0o600)?;
        }
        Ok(())
    }
}
fn optional_environment(name: &str) -> Result<Option<String>, HandoffError> {
    let value = match std::env::var(name) {
        Ok(value) if !value.is_empty() => value,
        Ok(_) | Err(std::env::VarError::NotPresent) => return Ok(None),
        Err(_) => {
            return Err(HandoffError::Invalid(
                "transport setting is not valid UTF-8",
            ));
        }
    };
    if value.len() > 8192 || value.chars().any(char::is_control) {
        return Err(HandoffError::Invalid("invalid transport environment value"));
    }
    Ok(Some(value))
}
fn validate_proxy(value: &str) -> Result<(), HandoffError> {
    ProxyEndpoint::parse(value).map(|_|()).map_err(|_|HandoffError::Invalid("transport proxy must identify a reachable HTTP/HTTPS host outside the current loopback stack"))
}
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
fn running_kernel_config<R: CommandRunner>(runner: &mut R) -> Result<String, HandoffError> {
    if Path::new("/proc/config.gz").is_file() {
        return capture(
            runner,
            &spec("zcat", ["/proc/config.gz"], "handoff-running-kernel-config"),
        );
    }
    let release = capture(
        runner,
        &spec("uname", ["-r"], "handoff-running-kernel-version"),
    )?;
    if release.trim().is_empty()
        || !release
            .trim()
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
    {
        return Err(HandoffError::Invalid("unsafe running kernel version"));
    }
    read_text(&Path::new("/boot").join(format!("config-{}", release.trim())))
}
fn fetch_text<R: CommandRunner>(runner: &mut R, url: &str) -> Result<String, HandoffError> {
    validate_https(url)?;
    capture(
        runner,
        &spec(
            "curl",
            [
                "--disable",
                "--fail",
                "--silent",
                "--show-error",
                "--location",
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--connect-timeout",
                "15",
                "--max-time",
                "60",
                "--max-filesize",
                "1048576",
                url,
            ],
            "handoff-release-metadata",
        ),
    )
}
fn download<R: CommandRunner>(
    runner: &mut R,
    url: &str,
    path: &Path,
    limit: u64,
) -> Result<(), HandoffError> {
    validate_https(url)?;
    if fs::symlink_metadata(path).is_ok() {
        return Err(HandoffError::Invalid("download destination already exists"));
    }
    let mut args: Vec<_> = [
        "--disable",
        "--fail",
        "--silent",
        "--show-error",
        "--location",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--connect-timeout",
        "15",
        "--max-time",
        "1800",
        "--retry",
        "2",
        "--max-filesize",
    ]
    .map(Into::into)
    .to_vec();
    args.extend([
        limit.to_string().into(),
        "--output".into(),
        path.as_os_str().to_owned(),
        "--config".into(),
        "-".into(),
    ]);
    // User-selected key/frpc URLs can carry private path/query tokens. Keep
    // them off process argv as well as redacted diagnostics.
    run_checked(
        runner,
        &spec("curl", args, "handoff-https-download")
            .stdin(CommandInput::Bytes(curl_url_configuration(url)))
            .stderr_mode(OutputMode::Capture),
    )?;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > limit {
        return Err(HandoffError::Invalid(
            "downloaded payload is empty, oversized or not a regular file",
        ));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}
fn curl_url_configuration(url: &str) -> Vec<u8> {
    format!(
        "url = \"{}\"\n",
        url.replace('\\', "\\\\").replace('"', "\\\"")
    )
    .into_bytes()
}
fn validate_https(url: &str) -> Result<(), HandoffError> {
    let Some(value) = url.strip_prefix("https://") else {
        return Err(HandoffError::Invalid("downloads require HTTPS"));
    };
    let host = value.split('/').next().unwrap_or_default();
    if host.is_empty()
        || host.contains('@')
        || url.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(HandoffError::Invalid("unsafe HTTPS URL"));
    }
    Ok(())
}
fn read_text(path: &Path) -> Result<String, HandoffError> {
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() || metadata.len() > MAX_TEXT as u64 {
        return Err(HandoffError::Invalid(
            "oversized or nonregular configuration input",
        ));
    }
    let mut text = String::new();
    File::open(path)?
        .take((MAX_TEXT + 1) as u64)
        .read_to_string(&mut text)?;
    if text.len() > MAX_TEXT || text.contains('\0') {
        return Err(HandoffError::Invalid("invalid bounded configuration text"));
    }
    Ok(text)
}
fn private_file(path: &Path, bytes: &[u8], mode: u32) -> Result<(), HandoffError> {
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(mode)
        .open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}
fn validate_payload(path: &Path) -> Result<(), HandoffError> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(HandoffError::Invalid(
            "verified payload is missing or not regular",
        ));
    }
    Ok(())
}
fn valid_device(device: &str) -> bool {
    device.strip_prefix("/dev/").is_some_and(|name| {
        !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
    })
}
fn program_available(program: &str) -> bool {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).any(|directory| {
        fs::metadata(directory.join(program))
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    })
}
pub(super) fn spec<I, S>(program: &str, args: I, phase: &str) -> CommandSpec
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    CommandSpec::new(program, args)
        .phase(phase)
        .stdin(CommandInput::Null)
        .stdout_mode(OutputMode::Stream)
        .stderr_mode(OutputMode::Stream)
}
pub(super) fn capture<R: CommandRunner>(
    runner: &mut R,
    command: &CommandSpec,
) -> Result<String, HandoffError> {
    let command = command
        .clone()
        .stdout_mode(OutputMode::Capture)
        .stderr_mode(OutputMode::Capture);
    let bytes = crate::command::capture_checked(runner, &command)?;
    if bytes.len() > MAX_TEXT {
        return Err(HandoffError::Invalid("oversized command output"));
    }
    String::from_utf8(bytes).map_err(|_| HandoffError::Invalid("command returned invalid UTF-8"))
}
struct CheckedPipelines<'a, R>(&'a mut R);
impl<R: CommandRunner> CommandRunner for CheckedPipelines<'_, R> {
    fn run(&mut self, spec: &CommandSpec) -> io::Result<CommandOutput> {
        self.0.run(spec)
    }
    fn run_pipeline(&mut self, commands: &[CommandSpec]) -> io::Result<PipelineOutput> {
        let output = self.0.run_pipeline(commands)?;
        if output.statuses.len() != commands.len()
            || output.statuses.iter().any(|status| *status != Some(0))
        {
            return Err(io::Error::other("installer archive pipeline failed"));
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::MockRunner;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Scratch(PathBuf);
    impl Scratch {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "rustaller-handoff-internal-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            DirBuilder::new().mode(0o700).create(&path).unwrap();
            Self(path)
        }
        fn prepared(&self, init: HostInit) -> PreparedHandoff {
            let kernel = self.0.join("kernel");
            let initrd = self.0.join("private-initrd");
            fs::write(&kernel, b"kernel-fixture").unwrap();
            fs::write(&initrd, b"private-plan-fixture").unwrap();
            PreparedHandoff {
                workspace: self.0.clone(),
                kernel,
                initrd,
                cmdline: "rustaller_live=1 console=ttyS0".into(),
                disk: DiskIdentity {
                    device: "/dev/vda".into(),
                    size_bytes: 8 * 1024_u64.pow(3),
                    serial: "test-disk".into(),
                    wwn: String::new(),
                    partition_table_id: "01234567".into(),
                    namespace_id: String::new(),
                    topology: String::new(),
                    logical_sector_size: 512,
                    kernel_stamp: (0, 0),
                    partitions: vec![],
                },
                init,
                boot_mode: BootMode::Bios,
            }
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn out(status: i32, text: &str) -> CommandOutput {
        CommandOutput::new(Some(status), text.as_bytes().to_vec(), vec![])
    }

    #[test]
    fn preexisting_loaded_image_is_never_replaced_or_unloaded() {
        let scratch = Scratch::new();
        let prepared = scratch.prepared(HostInit::Systemd);
        let mut runner = MockRunner::new([out(0, "1\n")]);
        assert!(
            execute_with_facts(&mut runner, &prepared, 1024_u64.pow(3), HostInit::Systemd).is_err()
        );
        assert_eq!(runner.calls().len(), 1);
        assert_eq!(runner.calls()[0].program, "cat");
    }
    #[test]
    fn live_overlay_world_installs_real_storage_guards_before_worker_start() {
        let mut plan = InstallPlan::new(Target::Alpine);
        let world = live_package_world(&plan);
        for package in [
            "findmnt",
            "lsblk",
            "blkid",
            "mount",
            "umount",
            "util-linux-misc",
        ] {
            assert!(world.lines().any(|line| line == package));
        }
        assert!(!world.lines().any(|line| line == "util-linux"));
        assert!(world.lines().any(|line| line == "sudo"));
        plan.username = Some("root".into());
        assert!(!live_package_world(&plan).lines().any(|line| line == "sudo"));
    }
    #[test]
    fn arch_live_world_keeps_runtime_without_conflicting_alpine_setup_tools() {
        let world = live_package_world(&InstallPlan::new(Target::Arch));
        for package in [
            "alpine-baselayout",
            "alpine-release",
            "apk-tools",
            "busybox",
            "busybox-mdev-openrc",
            "busybox-openrc",
            "busybox-suid",
            "musl-utils",
            "openrc",
        ] {
            assert!(world.lines().any(|line| line == package));
        }
        assert!(
            !world
                .lines()
                .any(|line| matches!(line, "alpine-base" | "alpine-conf"))
        );
        for target in [Target::Alpine, Target::Debian, Target::Gentoo] {
            assert!(
                live_package_world(&InstallPlan::new(target))
                    .lines()
                    .any(|line| line == "alpine-base")
            );
        }
    }

    #[test]
    fn native_kexec_handoff_checks_loaded_state_and_preserves_init_adapter() {
        for init in [HostInit::Systemd, HostInit::OpenRcInit] {
            let scratch = Scratch::new();
            let prepared = scratch.prepared(init);
            let mut runner =
                MockRunner::new([out(0, "0\n"), out(0, ""), out(0, "1\n"), out(0, "")]);
            execute_with_facts(&mut runner, &prepared, 1024_u64.pow(3), init).unwrap();
            assert_eq!(runner.calls().len(), 4);
            assert_eq!(runner.calls()[1].program, "kexec");
            assert_eq!(&runner.calls()[1].args[..2], ["-s", "-l"]);
            assert!(
                runner.calls()[1]
                    .args
                    .iter()
                    .any(|arg| arg == "--append=rustaller_live=1 console=ttyS0")
            );
            let command = &runner.calls()[3];
            match init {
                HostInit::Systemd => {
                    assert_eq!(command.program, "systemctl");
                    assert_eq!(command.args, ["kexec"]);
                }
                HostInit::OpenRcInit => {
                    assert_eq!(command.program, "openrc-shutdown");
                    assert_eq!(command.args, ["--kexec", "now"]);
                }
            }
            assert!(
                !runner
                    .calls()
                    .iter()
                    .any(|call| call.program == "reboot" || call.program == "grub-reboot")
            );
        }
    }
    #[test]
    fn every_failure_after_our_load_attempts_file_syscall_unload() {
        for outputs in [
            vec![out(0, "0\n"), out(0, ""), out(0, "0\n"), out(0, "")],
            vec![out(0, "0\n"), out(0, ""), out(1, ""), out(0, "")],
            vec![
                out(0, "0\n"),
                out(0, ""),
                out(0, "1\n"),
                out(1, ""),
                out(0, ""),
            ],
        ] {
            let scratch = Scratch::new();
            let prepared = scratch.prepared(HostInit::Systemd);
            let mut runner = MockRunner::new(outputs);
            assert!(
                execute_with_facts(&mut runner, &prepared, 1024_u64.pow(3), HostInit::Systemd)
                    .is_err()
            );
            let last = runner.calls().last().unwrap();
            assert_eq!(last.program, "kexec");
            assert_eq!(last.args, ["-s", "-u"]);
        }
    }
    #[test]
    fn load_failure_does_not_unload_or_request_shutdown_and_cleanup_failure_is_explicit() {
        let scratch = Scratch::new();
        let prepared = scratch.prepared(HostInit::Systemd);
        let mut runner = MockRunner::new([out(0, "0\n"), out(1, ""), out(0, "0\n")]);
        assert!(
            execute_with_facts(&mut runner, &prepared, 1024_u64.pow(3), HostInit::Systemd).is_err()
        );
        assert_eq!(runner.calls().len(), 3);
        let mut runner = MockRunner::new([out(0, "0\n"), out(1, ""), out(0, "1\n")]);
        assert!(matches!(
            execute_with_facts(&mut runner, &prepared, 1024_u64.pow(3), HostInit::Systemd),
            Err(HandoffError::ArmedImage(_))
        ));
        assert_eq!(runner.calls().len(), 3);
        assert_eq!(runner.calls()[2].program, "cat");
        let mut runner = MockRunner::new([
            out(0, "0\n"),
            out(0, ""),
            out(0, "1\n"),
            out(1, ""),
            out(1, ""),
        ]);
        let error = execute_with_facts(&mut runner, &prepared, 1024_u64.pow(3), HostInit::Systemd)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("could not be unloaded"));
        let mut empty = MockRunner::empty();
        assert!(execute_with_facts(&mut empty, &prepared, 1, HostInit::Systemd).is_err());
        assert!(
            execute_with_facts(&mut empty, &prepared, 1024_u64.pow(3), HostInit::OpenRcInit)
                .is_err()
        );
        assert!(empty.calls().is_empty());
    }
    #[test]
    fn archive_wrapper_rejects_failure_in_any_pipeline_stage() {
        let mut runner =
            MockRunner::new([out(9, ""), out(0, ""), out(0, "compressed-but-invalid")]);
        let mut checked = CheckedPipelines(&mut runner);
        let commands = [
            spec("find", ["."], "test-only"),
            spec("cpio", ["-o"], "test-only"),
            spec("gzip", ["-c"], "test-only"),
        ];
        assert!(checked.run_pipeline(&commands).is_err());
    }
    #[test]
    fn private_transport_is_allowlisted_quoted_and_staged_without_changing_command_line() {
        let scratch = Scratch::new();
        let ca = scratch.0.join("public-ca.pem");
        fs::write(
            &ca,
            "-----BEGIN CERTIFICATE-----\npublic-test-fixture\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let settings = BTreeMap::from([
            (
                "HTTPS_PROXY",
                "http://user:pa'ss@proxy.example:8080".to_owned(),
            ),
            ("SSL_CERT_FILE", ca.to_string_lossy().into_owned()),
            ("NO_PROXY", "localhost,127.0.0.1".to_owned()),
        ]);
        let transport = Transport::from_settings(|name| Ok(settings.get(name).cloned())).unwrap();
        assert!(
            transport
                .environment
                .contains("export HTTPS_PROXY='http://user:pa'\\''ss@proxy.example:8080'")
        );
        assert!(transport.environment.contains("export https_proxy="));
        assert!(
            transport
                .environment
                .contains("export SSL_CA_CERT_FILE='/configs/transport-ca.pem'")
        );
        assert!(!transport.environment.contains("PATH="));
        let root = scratch.0.join("staged");
        fs::create_dir(&root).unwrap();
        transport.stage(&root).unwrap();
        assert_eq!(
            fs::metadata(root.join("configs"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        for name in ["transport.env", "transport-ca.pem"] {
            assert_eq!(
                fs::metadata(root.join("configs").join(name))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        let other = scratch.0.join("unsafe-root");
        fs::create_dir(&other).unwrap();
        symlink(&root, other.join("configs")).unwrap();
        assert!(transport.stage(&other).is_err());
        assert!(
            Transport::from_settings(|name| Ok(
                (name == "ALL_PROXY").then(|| "socks5://proxy.example:1080".into())
            ))
            .is_err()
        );
    }
    #[test]
    fn downloaded_source_tokens_are_stdin_configuration_and_not_process_arguments() {
        struct FileDownload {
            output: PathBuf,
            call: Option<CommandSpec>,
        }
        impl CommandRunner for FileDownload {
            fn run(&mut self, spec: &CommandSpec) -> io::Result<CommandOutput> {
                self.call = Some(spec.clone());
                fs::write(&self.output, b"test-payload")?;
                Ok(out(0, ""))
            }
            fn run_pipeline(&mut self, _: &[CommandSpec]) -> io::Result<PipelineOutput> {
                panic!("no download pipeline")
            }
        }
        let scratch = Scratch::new();
        let path = scratch.0.join("download");
        let mut runner = FileDownload {
            output: path.clone(),
            call: None,
        };
        download(
            &mut runner,
            "https://keys.example/PRIVATE-URL-SENTINEL?token=secret",
            &path,
            1024,
        )
        .unwrap();
        let command = runner.call.unwrap();
        assert_eq!(command.program, "curl");
        assert!(
            !command
                .args
                .iter()
                .any(|arg| arg.to_string_lossy().contains("PRIVATE-URL-SENTINEL"))
        );
        let CommandInput::Bytes(input) = &command.stdin else {
            panic!("private curl config")
        };
        assert!(String::from_utf8_lossy(input).contains("PRIVATE-URL-SENTINEL"));
        assert!(!format!("{command:?}").contains("PRIVATE-URL-SENTINEL"));
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
