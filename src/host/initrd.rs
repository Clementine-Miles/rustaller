use crate::command::{
    CommandError, CommandInput, CommandRunner, CommandSpec, OutputMode, run_pipeline_checked,
};
use crate::model::InstallPlan;
use crate::plan_file::{PlanFileError, PrivatePlanFile};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const START_MARKER: &str = "# BEGIN RUSTALLER initrd network worker";
const END_MARKER: &str = "# END RUSTALLER initrd network worker";

// alpine-base runtime dependencies, excluding alpine-conf's setup tools which
// conflict with Arch's signed arch-install-scripts cmd:genfstab provider.
pub(super) const ARCH_LIVE_BASE_PACKAGES: &[&str] = &[
    "alpine-baselayout",
    "alpine-release",
    "apk-tools",
    "busybox",
    "busybox-mdev-openrc",
    "busybox-openrc",
    "busybox-suid",
    "musl-utils",
    "openrc",
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InitrdError {
    ConfigureIpAnchorNotUnique,
    DhcpHandoffAnchorNotUnique,
    BasePackageAnchorNotUnique,
    AlreadyPatched,
    WorkerVersionMismatch,
    InvalidWorker,
    UnsafeStagingPath,
    InitScriptNotRegular,
    ArchiveNotRegular,
    EmptyArchive,
    CommandStart(String),
    CommandExecution(String),
    CommandFailed {
        program: String,
        status: Option<i32>,
    },
    Filesystem(String),
    Plan(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InitrdPayloadPaths {
    pub worker: PathBuf,
    pub plan: PathBuf,
}

impl fmt::Display for InitrdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ConfigureIpAnchorNotUnique => {
                f.write_str("Alpine initrd configure_ip() anchor is missing or ambiguous")
            }
            Self::DhcpHandoffAnchorNotUnique => f.write_str(
                "Alpine initrd switch_root lease handoff anchor is missing or ambiguous",
            ),
            Self::BasePackageAnchorNotUnique => {
                f.write_str("Alpine initrd base package anchor is missing or ambiguous")
            }
            Self::AlreadyPatched => {
                f.write_str("Alpine initrd already contains the Rust network hook")
            }
            Self::WorkerVersionMismatch => {
                f.write_str("Embedded worker does not match the initrd runtime version")
            }
            Self::InvalidWorker => f.write_str("Embedded worker is not an x86_64 ELF executable"),
            Self::UnsafeStagingPath => {
                f.write_str("Initrd staging root/configs must be real directories, not symlinks")
            }
            Self::InitScriptNotRegular => f.write_str("Alpine initrd /init must be a regular file"),
            Self::ArchiveNotRegular => f.write_str("Alpine initrd archive must be a regular file"),
            Self::EmptyArchive => f.write_str("Alpine initrd archive output is empty"),
            Self::CommandStart(error) => write!(f, "Cannot start initrd archive command: {error}"),
            Self::CommandExecution(error) => write!(f, "Initrd archive execution stopped: {error}"),
            Self::CommandFailed { program, status } => {
                write!(
                    f,
                    "Initrd archive command {program} failed with status {status:?}"
                )
            }
            Self::Filesystem(error) => write!(f, "Cannot stage Alpine initrd payload: {error}"),
            Self::Plan(error) => write!(f, "Cannot stage private install plan: {error}"),
        }
    }
}

impl std::error::Error for InitrdError {}

impl From<PlanFileError> for InitrdError {
    fn from(error: PlanFileError) -> Self {
        Self::Plan(error.to_string())
    }
}

impl From<io::Error> for InitrdError {
    fn from(error: io::Error) -> Self {
        Self::Filesystem(error.to_string())
    }
}

impl From<CommandError> for InitrdError {
    fn from(error: CommandError) -> Self {
        match error {
            CommandError::Start { .. } => Self::CommandStart(error.to_string()),
            CommandError::Execution { .. } => Self::CommandExecution(error.to_string()),
            CommandError::Failed { program, status } => Self::CommandFailed {
                program: program.to_string_lossy().into_owned(),
                status,
            },
        }
    }
}

pub fn unpack_initrd<R: CommandRunner>(
    runner: &mut R,
    archive: &Path,
    staging: &Path,
) -> Result<(), InitrdError> {
    let archive_metadata = fs::symlink_metadata(archive)?;
    if !archive_metadata.file_type().is_file() || archive_metadata.len() == 0 {
        return Err(InitrdError::ArchiveNotRegular);
    }
    if fs::symlink_metadata(staging).is_ok() {
        return Err(InitrdError::UnsafeStagingPath);
    }
    fs::create_dir(staging)?;
    if let Err(error) = fs::set_permissions(staging, fs::Permissions::from_mode(0o700)) {
        let _ = fs::remove_dir_all(staging);
        return Err(InitrdError::Filesystem(error.to_string()));
    }
    let commands = [
        CommandSpec::new("zcat", [archive.as_os_str()])
            .phase("alpine-initrd-unpack")
            .cwd(staging)
            .stdin(CommandInput::Null)
            .stdout_mode(OutputMode::Stream)
            .stderr_mode(OutputMode::Stream),
        CommandSpec::new("cpio", ["-idm"])
            .phase("alpine-initrd-unpack")
            .cwd(staging)
            .stdin(CommandInput::Null)
            .stdout_mode(OutputMode::Stream)
            .stderr_mode(OutputMode::Stream),
    ];
    if let Err(error) = run_pipeline_checked(runner, &commands) {
        let _ = fs::remove_dir_all(staging);
        return Err(error.into());
    }
    Ok(())
}

pub fn repack_initrd<R: CommandRunner>(
    runner: &mut R,
    staging: &Path,
    archive: &Path,
) -> Result<(), InitrdError> {
    ensure_real_directory(staging, false)?;
    if fs::symlink_metadata(archive).is_ok_and(|metadata| !metadata.file_type().is_file()) {
        return Err(InitrdError::ArchiveNotRegular);
    }
    // The repacked archive contains the private deployment plan. Keep the
    // temporary file private and publish only a nonempty, complete pipeline.
    crate::fsutil::atomic_write(archive, 0o600, |file| {
        let spec = |program: &str, args: &[&str]| {
            CommandSpec::new(program, args)
                .phase("alpine-initrd-repack")
                .cwd(staging)
                .stdin(CommandInput::Null)
        };
        let commands = [
            spec("find", &["."]),
            spec("cpio", &["--quiet", "-o", "-H", "newc", "-R", "0:0"]),
            spec("gzip", &["-1"]).stdout_file(file)?,
        ];
        run_pipeline_checked(runner, &commands)?;
        if file.metadata()?.len() == 0 {
            return Err(InitrdError::EmptyArchive);
        }
        Ok(())
    })
}

pub fn stage_alpine_initrd(
    initrd_root: &Path,
    plan: &InstallPlan,
    worker_elf: &[u8],
) -> Result<InitrdPayloadPaths, InitrdError> {
    ensure_real_directory(initrd_root, false)?;
    let init_path = initrd_root.join("init");
    let metadata = fs::symlink_metadata(&init_path)?;
    if !metadata.file_type().is_file() {
        return Err(InitrdError::InitScriptNotRegular);
    }
    let mode = metadata.permissions().mode() & 0o777;
    let source = fs::read_to_string(&init_path)?;
    let mut patched = inject_network_bootstrap(&source)?;
    if plan.target == crate::model::Target::Arch {
        patched = inject_arch_live_base(&patched)?;
    }
    let payload = install_worker_and_plan(initrd_root, plan, worker_elf)?;
    atomic_replace(&init_path, patched.as_bytes(), mode)?;
    Ok(payload)
}

pub fn install_worker_and_plan(
    initrd_root: &Path,
    plan: &InstallPlan,
    worker_elf: &[u8],
) -> Result<InitrdPayloadPaths, InitrdError> {
    if !is_x86_64_elf(worker_elf) {
        return Err(InitrdError::InvalidWorker);
    }
    if !worker_elf
        .windows(crate::RUNTIME_VERSION.len())
        .any(|window| window == crate::RUNTIME_VERSION.as_bytes())
    {
        return Err(InitrdError::WorkerVersionMismatch);
    }

    ensure_real_directory(initrd_root, false)?;
    let configs_dir = initrd_root.join("configs");
    ensure_real_directory(&configs_dir, true)?;
    let worker_path = initrd_root.join("rustaller-worker");
    let plan_path = configs_dir.join("install.plan");
    write_worker(&worker_path, worker_elf)?;
    let mut plan_file = match PrivatePlanFile::create(&plan_path, plan) {
        Ok(file) => file,
        Err(error) => {
            let _ = fs::remove_file(&worker_path);
            return Err(InitrdError::Plan(error.to_string()));
        }
    };
    plan_file.persist();
    Ok(InitrdPayloadPaths {
        worker: worker_path,
        plan: plan_path,
    })
}

fn atomic_replace(path: &Path, bytes: &[u8], mode: u32) -> Result<(), InitrdError> {
    crate::fsutil::atomic_replace(path, bytes, mode).map_err(Into::into)
}

fn ensure_real_directory(path: &Path, create: bool) -> Result<(), InitrdError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => Ok(()),
        Ok(_) => Err(InitrdError::UnsafeStagingPath),
        Err(error) if create && error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(path)?;
            Ok(())
        }
        Err(error) => Err(InitrdError::Filesystem(error.to_string())),
    }
}

fn write_worker(path: &Path, worker_elf: &[u8]) -> Result<(), InitrdError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(path)
        .map_err(|error| InitrdError::Filesystem(error.to_string()))?;
    let result = (|| {
        file.write_all(worker_elf)?;
        file.set_permissions(fs::Permissions::from_mode(0o700))?;
        file.sync_all()
    })();
    if let Err(error) = result {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(InitrdError::Filesystem(error.to_string()));
    }
    Ok(())
}

fn is_x86_64_elf(bytes: &[u8]) -> bool {
    bytes.len() >= 20
        && &bytes[..4] == b"\x7fELF"
        && bytes[4] == 2
        && bytes[5] == 1
        && bytes[18] == 0x3e
        && bytes[19] == 0
}

pub fn inject_network_bootstrap(init_script: &str) -> Result<String, InitrdError> {
    if init_script.contains(START_MARKER) || init_script.contains(END_MARKER) {
        return Err(InitrdError::AlreadyPatched);
    }
    let anchors: Vec<&str> = init_script
        .lines()
        .filter(|line| line.contains("configure_ip()"))
        .collect();
    if anchors.len() != 1 {
        return Err(InitrdError::ConfigureIpAnchorNotUnique);
    }

    let hook = format!(
        "        {START_MARKER}\n        [ -z \"$RUSTALLER_NETWORK_ATTEMPTED\" ] || return\n        RUSTALLER_NETWORK_ATTEMPTED=1\n        depmod\n        [ -d /sys/module/ipv6 ] || modprobe ipv6\n        /rustaller-worker initrd-network && MAC_ADDRESS=1\n        return\n        {END_MARKER}\n"
    );
    let mut output = String::with_capacity(init_script.len() + hook.len());
    let mut inserted = false;
    for line in init_script.split_inclusive('\n') {
        output.push_str(line);
        if !inserted && line.trim_end_matches('\n').contains("configure_ip()") {
            if !line.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(&hook);
            inserted = true;
        }
    }
    if !inserted {
        return Err(InitrdError::ConfigureIpAnchorNotUnique);
    }
    Ok(output)
}

pub fn stage_dhcp_handoff(initrd_root: &Path) -> Result<(), InitrdError> {
    // Alpine's diskless path has unpacked the private apkovl here. Transfer
    // only Rustaller's lease state, before switch_root removes the old root.
    const ANCHOR: &str = "# setup bootchart for switch_root\n";
    const MARKER: &str = "# Rustaller Live DHCP bootstrap lease handoff";
    let init = initrd_root.join("init");
    let source = fs::read_to_string(&init)?;
    if source.contains(MARKER) {
        return Err(InitrdError::AlreadyPatched);
    }
    if source.matches(ANCHOR).count() != 1 {
        return Err(InitrdError::DhcpHandoffAnchorNotUnique);
    }
    let patched = source.replace(ANCHOR, concat!(
        "# Rustaller Live DHCP bootstrap lease handoff\n",
        "for lease in /configs/live-leases/[0-9a-f]*; do\n",
        "    [ -f \"$lease\" ] || continue\n",
        "    cp -p \"$lease\" \"$sysroot/configs/live-leases/${lease##*/}.bootstrap\" || echo 'Rustaller: unable to copy bootstrap lease state' >&2\n",
        "done\n\n",
        "# setup bootchart for switch_root\n",
    ));
    atomic_replace(
        &init,
        patched.as_bytes(),
        fs::metadata(&init)?.permissions().mode() & 0o777,
    )
}

fn inject_arch_live_base(source: &str) -> Result<String, InitrdError> {
    // Stock Alpine adds alpine-base even when an apkovl supplies its own world.
    // Replace only that known assignment in the publisher-verified initrd.
    const ANCHOR: &str = "pkgs=\"$pkgs alpine-base\"";
    if source.lines().filter(|line| *line == ANCHOR).count() != 1 {
        return Err(InitrdError::BasePackageAnchorNotUnique);
    }
    Ok(source
        .lines()
        .map(|line| {
            if line == ANCHOR {
                format!("pkgs=\"$pkgs {}\"", ARCH_LIVE_BASE_PACKAGES.join(" "))
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n")
}

#[cfg(test)]
mod arch_live_tests {
    use super::*;
    #[test]
    fn arch_base_patch_keeps_openrc_and_rejects_unknown_or_ambiguous_initrds() {
        let source = "#!/bin/sh\npkgs=\"$pkgs alpine-base\"\n# copy keys\n";
        let patched = inject_arch_live_base(source).unwrap();
        assert!(!patched.contains("alpine-base\""));
        assert!(!patched.contains("alpine-conf"));
        assert!(patched.contains("busybox-mdev-openrc"));
        assert!(patched.contains("musl-utils openrc\"\n# copy keys"));
        assert!(inject_arch_live_base("#!/bin/sh\n").is_err());
        assert!(inject_arch_live_base(&format!("{source}{source}")).is_err());
        assert!(inject_arch_live_base(&patched).is_err());
    }
}
