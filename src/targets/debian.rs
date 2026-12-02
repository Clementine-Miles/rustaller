use crate::command::{
    CommandError, CommandInput, CommandRunner, CommandSpec, OutputMode, run_checked,
};
use crate::fsutil::replace_config as atomic_replace;
use crate::host::sources::{DEBIAN_ARCHIVE as DEFAULT_ARCHIVE, DEBIAN_SECURITY_ARCHIVE};
use crate::model::{InstallPlan, PlanError, Target};
use crate::postinstall::required_kernel;
use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::Path;
use std::time::Duration;

const ARCHIVE_KEYRING: &str = "/usr/share/keyrings/debian-archive-keyring.gpg";

#[derive(Debug)]
pub enum DebianError {
    InvalidCodename,
    InvalidArchive,
    UnavailableKernel,
    MissingPackages(Vec<String>),
    Command(CommandError),
    Filesystem(io::Error),
}

impl fmt::Display for DebianError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCodename => f.write_str("Invalid Debian stable codename."),
            Self::InvalidArchive => f.write_str("Invalid Debian archive URL."),
            Self::UnavailableKernel => f.write_str("Selected Debian kernel package or initramfs dependencies are unavailable in this release."),
            Self::MissingPackages(packages) => write!(f, "Authenticated Debian base archive lacks required amd64 packages: {}", packages.join(", ")),
            Self::Command(error) => write!(f, "Debian: {error}"),
            Self::Filesystem(error) => write!(f, "Debian configuration write failed: {error}"),
        }
    }
}

impl std::error::Error for DebianError {}

pub fn validate_codename(codename: &str) -> Result<(), DebianError> {
    if !codename.is_empty() && codename.bytes().all(|byte| byte.is_ascii_lowercase()) {
        Ok(())
    } else {
        Err(DebianError::InvalidCodename)
    }
}

fn validate_archive(archive: &str) -> Result<(), DebianError> {
    if archive.len() > "https://".len()
        && archive.starts_with("https://")
        && archive
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._~:/-".contains(&byte))
    {
        Ok(())
    } else {
        Err(DebianError::InvalidArchive)
    }
}

pub fn apt_sources_text(codename: &str, archive: Option<&str>) -> Result<String, DebianError> {
    validate_codename(codename)?;
    let archive = archive.unwrap_or(DEFAULT_ARCHIVE);
    validate_archive(archive)?;
    Ok(format!(
        "# Debian stable repositories\ndeb {archive} {codename} main contrib non-free non-free-firmware\ndeb {archive} {codename}-updates main contrib non-free non-free-firmware\ndeb {DEBIAN_SECURITY_ARCHIVE} {codename}-security main contrib non-free non-free-firmware\n"
    ))
}

pub fn write_apt_sources(
    root: &Path,
    codename: &str,
    archive: Option<&str>,
) -> Result<(), DebianError> {
    let contents = apt_sources_text(codename, archive)?;
    let apt = root.join("etc/apt");
    let sources = apt.join("sources.list");
    fs::create_dir_all(apt.join("sources.list.d")).map_err(DebianError::Filesystem)?;
    atomic_replace(&sources, contents.as_bytes()).map_err(DebianError::Filesystem)?;
    remove_if_exists(&apt.join("sources.list.d/debian.sources")).map_err(DebianError::Filesystem)
}

pub fn apt_package_list_for_plan(
    plan: &InstallPlan,
    firmware_packages: &[String],
) -> Result<Vec<String>, PlanError> {
    let configuration = super::packages::configuration_for_plan(plan, Target::Debian)?;
    let mut packages = vec![
        "ca-certificates".to_owned(),
        "systemd-sysv".to_owned(),
        "systemd-resolved".to_owned(),
        "openssh-server".to_owned(),
        plan.system.root_filesystem.maintenance_package().to_owned(),
        configuration.kernel.to_owned(),
        "dosfstools".to_owned(),
        "initramfs-tools".to_owned(),
        "iproute2".to_owned(),
    ];
    if plan.account_name() != "root" {
        packages.push("sudo".to_owned());
    }
    packages.extend(firmware_packages.iter().cloned());
    packages.extend(configuration.extra_packages.into_iter().map(str::to_owned));
    Ok(packages)
}

/// Authenticate the selected base archive with the same keyring and native
/// release script as bootstrap, without downloading or unpacking any debs.
/// debootstrap's resolver is narrower than the target's eventual APT solver.
pub(super) fn prepare_packages(
    runner: &mut impl CommandRunner,
    work: &Path,
    codename: &str,
    packages: &[String],
) -> Result<(), DebianError> {
    let directory = work.join("debian-index-check");
    fs::create_dir(&directory).map_err(DebianError::Filesystem)?;
    let result = (|| {
        bootstrap_checked(runner, &directory, work, codename, Some(packages))?;
        let lists = directory.join("var/lib/apt/lists");
        let mut missing = packages
            .iter()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>();
        for entry in fs::read_dir(lists).map_err(DebianError::Filesystem)? {
            let entry = entry.map_err(DebianError::Filesystem)?;
            if !entry.file_name().to_string_lossy().ends_with("_Packages")
                || !entry
                    .file_type()
                    .map_err(DebianError::Filesystem)?
                    .is_file()
            {
                continue;
            }
            let input = fs::File::open(entry.path()).map_err(DebianError::Filesystem)?;
            for line in BufReader::new(input).lines() {
                let line = line.map_err(DebianError::Filesystem)?;
                if let Some(package) = line.strip_prefix("Package: ") {
                    missing.remove(package);
                }
            }
        }
        if missing.is_empty() {
            Ok(())
        } else {
            Err(DebianError::MissingPackages(missing.into_iter().collect()))
        }
    })();
    let cleanup = fs::remove_dir_all(&directory).map_err(DebianError::Filesystem);
    result.and(cleanup)
}

pub(super) fn bootstrap_checked(
    runner: &mut impl CommandRunner,
    root: &Path,
    work: &Path,
    codename: &str,
    probe: Option<&[String]>,
) -> Result<(), DebianError> {
    validate_codename(codename)?;
    if !Path::new(ARCHIVE_KEYRING).is_file() {
        return Err(DebianError::Filesystem(io::Error::other(
            "authenticated Debian archive keyring is missing",
        )));
    }
    let mut args = vec![
        "--arch=amd64".into(),
        "--variant=minbase".into(),
        "--force-check-gpg".into(),
        format!("--keyring={ARCHIVE_KEYRING}").into(),
    ];
    if let Some(packages) = probe {
        args.extend([
            "--print-debs".into(),
            "--keep-debootstrap-dir".into(),
            format!("--include={}", packages.join(",")).into(),
        ]);
    } else {
        args.push("--include=ca-certificates".into());
    }
    args.extend([
        codename.into(),
        root.as_os_str().to_owned(),
        DEFAULT_ARCHIVE.into(),
    ]);
    let phase = if probe.is_some() {
        "debian-prewipe-authenticate-and-resolve-base-archive"
    } else {
        "debian-verified-minbase"
    };
    let deadline = if probe.is_some() { 10 * 60 } else { 2 * 3600 };
    let mut bootstrap =
        super::install::command("debootstrap", args, phase).deadline(Duration::from_secs(deadline));
    if Path::new(super::install::LIVE_TRANSPORT_CA).is_file() {
        let wgetrc = work.join("debootstrap-wgetrc");
        crate::fsutil::atomic_replace(
            &wgetrc,
            format!("ca_certificate = {}\n", super::install::LIVE_TRANSPORT_CA).as_bytes(),
            0o600,
        )?;
        bootstrap = bootstrap.env("WGETRC", wgetrc);
    }
    run_checked(runner, &bootstrap).map_err(DebianError::Command)
}

impl From<io::Error> for DebianError {
    fn from(error: io::Error) -> Self {
        Self::Filesystem(error)
    }
}

/// Configure native Debian kernel and initramfs scripts for regular files on
/// FAT32. Preserve unrelated settings; enforce one unambiguous assignment.
pub fn configure_fat32_boot(root: &Path) -> Result<(), DebianError> {
    use crate::shared::configure::{read_config, validate_planned_file, validate_root};
    validate_root(root)
        .map_err(|_| DebianError::Filesystem(io::Error::other("invalid target root")))?;
    let path = root.join("etc/kernel-img.conf");
    validate_planned_file(&path)
        .map_err(|_| DebianError::Filesystem(io::Error::other("unsafe kernel-img.conf")))?;
    let existing = read_config(&path)
        .map_err(|_| DebianError::Filesystem(io::Error::other("invalid kernel-img.conf")))?;
    let mut contents = existing
        .lines()
        .filter(|line| {
            *line != "# Rustaller: FAT32 /boot uses versioned regular files."
                && !line
                    .split_once('=')
                    .is_some_and(|(key, _)| matches!(key.trim(), "do_symlinks" | "link_in_boot"))
        })
        .collect::<Vec<_>>()
        .join("\n");
    if !contents.is_empty() {
        contents.push('\n');
    }
    contents.push_str("# Rustaller: FAT32 /boot uses versioned regular files.\ndo_symlinks = no\nlink_in_boot = no\n");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(DebianError::Filesystem)?;
    }
    atomic_replace(&path, contents.as_bytes()).map_err(DebianError::Filesystem)
}

pub fn install_apt_packages<R: CommandRunner>(
    runner: &mut R,
    root: &Path,
    packages: &[String],
) -> Result<(), DebianError> {
    let update = CommandSpec::new(
        "chroot",
        [
            root.as_os_str(),
            std::ffi::OsStr::new("apt-get"),
            std::ffi::OsStr::new("update"),
            std::ffi::OsStr::new("-o"),
            std::ffi::OsStr::new("APT::Update::Error-Mode=any"),
        ],
    )
    .phase("debian-apt-update")
    .env("DEBIAN_FRONTEND", "noninteractive")
    .stdin(CommandInput::Null)
    .stdout_mode(OutputMode::Stream)
    .stderr_mode(OutputMode::Stream);
    run_checked(runner, &update).map_err(DebianError::Command)?;

    // Debian's image packages otherwise maintain vmlinuz/initrd symlinks.
    // FAT32 /boot cannot represent them; versioned regular files remain the
    // authoritative package-owned inputs to Rustaller's immutable generations.
    configure_fat32_boot(root)?;
    let kernel = required_kernel(Target::Debian).unwrap();
    if packages
        .iter()
        .filter(|name| name.as_str() == kernel)
        .count()
        != 1
        || packages
            .iter()
            .any(|name| name != kernel && name.starts_with("linux-image-"))
    {
        return Err(DebianError::UnavailableKernel);
    }
    let mut args = vec![
        root.as_os_str().to_owned(),
        "apt-get".into(),
        "install".into(),
        "--no-install-recommends".into(),
    ];
    args.extend(packages.iter().map(Into::into));
    let mut simulation = args.clone();
    simulation.insert(2, "--simulate".into());
    run_checked(
        runner,
        &super::install::command("chroot", simulation, "debian-resolve-target-packages"),
    )
    .map_err(DebianError::Command)?;
    args.insert(3, "-y".into());
    let install = CommandSpec::new("chroot", args)
        .phase("debian-apt-install")
        .deadline(Duration::from_secs(2 * 3600))
        .env("DEBIAN_FRONTEND", "noninteractive")
        .stdin(CommandInput::Null)
        .stdout_mode(OutputMode::Stream)
        .stderr_mode(OutputMode::Stream);
    run_checked(runner, &install).map_err(DebianError::Command)
}

pub fn bootstrap_rootfs<R: CommandRunner>(
    runner: &mut R,
    root: &Path,
    codename: &str,
    archive: Option<&str>,
) -> Result<(), DebianError> {
    validate_codename(codename)?;
    let archive = archive.unwrap_or(DEFAULT_ARCHIVE);
    validate_archive(archive)?;
    let apk_add = CommandSpec::new("apk", ["add", "debootstrap", "debian-archive-keyring"])
        .phase("debian-bootstrap-prerequisite")
        .stdin(CommandInput::Null)
        .stdout_mode(OutputMode::Stream)
        .stderr_mode(OutputMode::Stream);
    run_checked(runner, &apk_add).map_err(DebianError::Command)?;

    let command = CommandSpec::new(
        "debootstrap",
        [
            "--arch=amd64",
            "--variant=minbase",
            "--include=ca-certificates",
            "--force-check-gpg",
            &format!("--keyring={ARCHIVE_KEYRING}"),
            codename,
        ],
    )
    .phase("debian-bootstrap")
    .deadline(Duration::from_secs(2 * 3600))
    .cwd("/")
    .stdin(CommandInput::Null)
    .stdout_mode(OutputMode::Stream)
    .stderr_mode(OutputMode::Stream);
    let mut command = command;
    command.args.push(root.as_os_str().to_owned());
    command.args.push(archive.into());
    run_checked(runner, &command).map_err(DebianError::Command)
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}
