//! Shared package planning and native package-manager policies.
use crate::command::{CommandError, CommandRunner, run_checked};
use crate::config::{InstallProfile, RootFilesystem};
use crate::model::{BootMode, InstallPlan, PlanError, Target};
use crate::postinstall::ConfigurationPlan;
use crate::shared::configure::{
    ConfigFile, publish_files, read_config, replace_managed_block, validate_planned_file,
};
use crate::shared::configure::{ConfigurationError, validate_root};
use crate::worker::live::ValidatedLivePlan;
use std::path::Path;

const BEGIN: &str = "# BEGIN rustaller minimal packages";
const END: &str = "# END rustaller minimal packages";

pub fn configuration_for_plan(
    plan: &InstallPlan,
    target: Target,
) -> Result<ConfigurationPlan, PlanError> {
    if plan.target != target || plan.hold == Some(1) {
        return Err(PlanError::UnexpectedOption("automatic-install"));
    }
    plan.validate()?;
    let mut configuration = plan
        .post_install
        .prepare(target)
        .map_err(PlanError::PostInstall)?;
    configuration
        .extra_packages
        .extend_from_slice(plan.system.tool_packages(target));
    Ok(configuration)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RootfsMethod {
    AlpineApk,
    DebianMinbase,
    ArchPacstrap,
    GentooNomultilibStage3,
}

#[derive(Debug, Eq, PartialEq)]
pub struct ProfilePackagePlan {
    pub method: RootfsMethod,
    pub bootstrap_packages: Vec<String>,
    pub later_packages: Vec<String>,
    pub strip_docs: bool,
    pub clear_package_cache: bool,
}

pub fn package_plan(
    plan: &InstallPlan,
    boot_mode: BootMode,
    firmware_packages: &[String],
) -> Result<ProfilePackagePlan, PlanError> {
    if !plan.target.is_automatic() {
        return Err(PlanError::UnexpectedOption("automatic-install"));
    }
    let configuration = configuration_for_plan(plan, plan.target)?;
    if plan
        .force_boot_mode
        .is_some_and(|expected| expected != boot_mode)
    {
        return Err(PlanError::UnexpectedOption(
            "force-boot-mode does not match detected firmware",
        ));
    }
    let (method, mut bootstrap_packages, mut later_packages) = match plan.target {
        Target::Alpine => {
            let base = [
                "alpine-base",
                "openssh",
                "ca-certificates",
                "dhcpcd",
                "ifupdown-ng",
                // Boot refresh requires the real util-linux mount inspector.
                "findmnt",
                plan.system.root_filesystem.maintenance_package(),
            ]
            .map(str::to_owned)
            .to_vec();
            let mut later = vec![configuration.kernel.to_owned(), "dosfstools".to_owned()];
            later.extend(firmware_packages.iter().cloned());
            if plan.system.swap.size_mib.is_some() {
                // util-linux swapon provides --show for post-boot diagnostics.
                later.push("util-linux-misc".into());
            }
            if plan.account_name() != "root" {
                later.push("sudo".into());
            }
            (RootfsMethod::AlpineApk, base, later)
        }
        Target::Debian => (
            RootfsMethod::DebianMinbase,
            vec![],
            super::debian::apt_package_list_for_plan(plan, firmware_packages)?,
        ),
        Target::Arch => {
            let base = pacstrap_packages(
                plan.system.root_filesystem,
                plan.account_name(),
                firmware_packages,
            );
            (
                RootfsMethod::ArchPacstrap,
                base,
                vec![configuration.kernel.into(), "mkinitcpio".into()],
            )
        }
        Target::Gentoo => (
            RootfsMethod::GentooNomultilibStage3,
            vec![],
            emerge_package_set_for_plan(plan, firmware_packages)?,
        ),
        _ => unreachable!(),
    };
    if matches!(plan.target, Target::Alpine | Target::Arch) {
        for package in configuration.extra_packages {
            if !later_packages.iter().any(|old| old == package)
                && !bootstrap_packages.iter().any(|old| old == package)
            {
                later_packages.push(package.into());
            }
        }
    }
    // Reporting duplicate requirements is misleading; preserve the first order.
    let mut seen = std::collections::BTreeSet::new();
    bootstrap_packages.retain(|package| seen.insert(package.clone()));
    later_packages.retain(|package| seen.insert(package.clone()));
    Ok(ProfilePackagePlan {
        method,
        bootstrap_packages,
        later_packages,
        strip_docs: plan.system.strip_docs(),
        clear_package_cache: plan.system.clear_package_cache(),
    })
}

pub fn pacstrap_packages(
    root_filesystem: RootFilesystem,
    username: &str,
    firmware_packages: &[String],
) -> Vec<String> {
    let mut packages = vec![
        "base".into(),
        "archlinux-keyring".into(),
        "ca-certificates".into(),
        "gnupg".into(),
        "dosfstools".into(),
        "openssh".into(),
        root_filesystem.maintenance_package().into(),
    ];
    if username != "root" {
        packages.push("sudo".into());
    }
    packages.extend(firmware_packages.iter().cloned());
    packages
}

/// Resolve fixed APK and Portage dependencies before changing target packages.
pub fn verify_kernel_available<R: CommandRunner>(
    runner: &mut R,
    root: &Path,
    plan: &InstallPlan,
) -> Result<(), KernelAvailabilityError> {
    let configuration =
        configuration_for_plan(plan, plan.target).map_err(KernelAvailabilityError::Plan)?;
    let mut args = vec![root.as_os_str().to_owned()];
    let native: Vec<&str> = match plan.target {
        Target::Alpine => vec![
            "apk",
            "add",
            "--simulate",
            "--no-cache",
            configuration.kernel,
        ],
        Target::Gentoo => vec![
            "emerge",
            "--pretend",
            "--getbinpkg",
            "--usepkg",
            "--noreplace",
            configuration.kernel,
            "sys-kernel/dracut",
            "sys-kernel/installkernel",
        ],
        _ => {
            return Err(KernelAvailabilityError::Plan(PlanError::UnexpectedOption(
                "automatic-install",
            )));
        }
    };
    args.extend(native.into_iter().map(Into::into));
    run_checked(
        runner,
        &crate::command::target_command("chroot", args, "target-kernel-availability")
            .env("LC_ALL", "C"),
    )
    .map_err(KernelAvailabilityError::Command)
}

#[derive(Debug)]
pub enum KernelAvailabilityError {
    Plan(PlanError),
    Command(CommandError),
}
impl std::fmt::Display for KernelAvailabilityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Plan(error) => error.fmt(f),
            Self::Command(error) => write!(
                f,
                "Selected target kernel package or dependencies are unavailable: {error}"
            ),
        }
    }
}
impl std::error::Error for KernelAvailabilityError {}

pub fn emerge_package_set_for_plan(
    plan: &InstallPlan,
    firmware_packages: &[String],
) -> Result<Vec<String>, PlanError> {
    let configuration = configuration_for_plan(plan, Target::Gentoo)?;
    let mut packages = [
        configuration.kernel,
        "sys-fs/dosfstools",
        "sys-apps/openrc",
        "net-misc/netifrc",
        "net-misc/dhcpcd",
        "net-dns/openresolv",
        "sys-kernel/dracut",
        "sys-kernel/installkernel",
        "net-misc/openssh",
        "app-misc/ca-certificates",
    ]
    .map(str::to_owned)
    .to_vec();
    packages.push(format!(
        "sys-fs/{}",
        plan.system.root_filesystem.maintenance_package()
    ));
    if plan.system.profile == InstallProfile::Standard {
        packages.push("sys-block/io-scheduler-udev-rules".into());
    }
    if plan.account_name() != "root" {
        packages.push("app-admin/sudo".into());
    }
    packages.extend(firmware_packages.iter().cloned());
    packages.extend(configuration.extra_packages.into_iter().map(str::to_owned));
    Ok(packages)
}

/// Check the actual native boot inputs against the drivers of the resolved
/// Live guest. Boot-critical loadable modules and their dependencies must
/// also appear in the matching initramfs. Network and FAT drivers can load
/// from the target after the root filesystem is mounted.
pub(super) fn verify_boot_driver_support(
    runner: &mut impl CommandRunner,
    root: &Path,
    target: Target,
    filesystem: &str,
    devices: &crate::worker::devices::ResolvedLiveDevices,
) -> Result<(), String> {
    use std::collections::BTreeSet;
    validate_root(root).map_err(|error| error.to_string())?;
    if !matches!(filesystem, "xfs" | "ext4") {
        return Err("unsupported target root filesystem".into());
    }
    let mut early = devices.storage_drivers.clone();
    early.insert(filesystem.into());
    let mut late = BTreeSet::from(["vfat".to_owned()]);
    for (_, drivers) in &devices.network {
        late.extend(drivers.iter().cloned());
    }
    let policy = BootDriverPolicy {
        target,
        early,
        late,
    };
    for (image, release) in super::boot::native_pairs(root)? {
        policy.verify(runner, root, &image, &release)?;
    }
    let groups = [&policy.early, &policy.late]
        .map(|names| names.iter().cloned().collect::<Vec<_>>().join(" "));
    let text = format!(
        "RUSTALLER-BOOT-DRIVERS-1\n{target}\n{}\n{}\n",
        groups[0], groups[1]
    );
    crate::shared::configure::write_config::<ConfigurationError>(
        &root.join(BOOT_DRIVERS),
        text.as_bytes(),
        0o600,
    )
    .map_err(|error| error.to_string())
}

const BOOT_DRIVERS: &str = "etc/rustaller/boot-drivers";

pub(super) struct BootDriverPolicy {
    target: Target,
    early: std::collections::BTreeSet<String>,
    late: std::collections::BTreeSet<String>,
}

impl BootDriverPolicy {
    pub(super) fn read(root: &Path) -> Result<Option<Self>, String> {
        let path = root.join(BOOT_DRIVERS);
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.to_string()),
            Ok(metadata) if metadata.is_file() && metadata.len() <= 16 * 1024 => {}
            Ok(_) => return Err("invalid Rustaller boot driver policy file".into()),
        }
        let text = read_config(&path).map_err(|e| e.to_string())?;
        let lines: Vec<_> = text.lines().collect();
        let ["RUSTALLER-BOOT-DRIVERS-1", target, early, late] = lines.as_slice() else {
            return Err("invalid Rustaller boot driver policy".into());
        };
        let target = match *target {
            "Alpine" => Target::Alpine,
            "Arch" => Target::Arch,
            "Debian" => Target::Debian,
            "Gentoo" => Target::Gentoo,
            _ => return Err("unsupported boot driver policy target".into()),
        };
        let names = |value: &str| {
            value
                .split_ascii_whitespace()
                .map(|name| {
                    if name.len() > 128
                        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    {
                        return Err("invalid driver in Rustaller boot driver policy".into());
                    }
                    Ok(name.to_owned())
                })
                .collect::<Result<std::collections::BTreeSet<_>, String>>()
        };
        let early = names(early)?;
        let late = names(late)?;
        if early.is_empty() || !late.contains("vfat") {
            return Err("incomplete Rustaller boot driver policy".into());
        }
        Ok(Some(Self {
            target,
            early,
            late,
        }))
    }

    pub(super) fn verify(
        &self,
        runner: &mut impl CommandRunner,
        root: &Path,
        image: &Path,
        release: &str,
    ) -> Result<(), String> {
        let early_modules = self.verify_modules(root, release)?;
        if !early_modules.is_empty() {
            let listing = initramfs_listing(runner, root, self.target, image)?;
            let contents = initramfs_modules(&listing, release);
            if let Some(missing) = early_modules.difference(&contents).next() {
                return Err(format!(
                    "native initramfs for kernel {release} lacks boot-critical module {missing}"
                ));
            }
        }
        Ok(())
    }

    pub(super) fn verify_modules(
        &self,
        root: &Path,
        release: &str,
    ) -> Result<std::collections::BTreeSet<String>, String> {
        let early = verify_module_tree(root, release, &self.early)?;
        verify_module_tree(root, release, &self.late)?;
        Ok(early)
    }
}

fn verify_module_tree(
    root: &Path,
    release: &str,
    required: &std::collections::BTreeSet<String>,
) -> Result<std::collections::BTreeSet<String>, String> {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    let modules = super::boot::module_tree(root, release)?
        .ok_or_else(|| format!("module tree or depmod metadata for kernel {release} is missing"))?;
    let read = |name: &str| -> Result<String, String> {
        let path = modules.join(name);
        let metadata = fs::symlink_metadata(&path)
            .map_err(|_| format!("missing {name} for kernel {release}"))?;
        if !metadata.is_file() || metadata.len() > 8 * 1024 * 1024 {
            return Err(format!("invalid {name} for kernel {release}"));
        }
        fs::read_to_string(path).map_err(|error| error.to_string())
    };
    let builtin = read("modules.builtin")?
        .lines()
        .filter(|line| !line.is_empty())
        .map(|path| module_name(relative_module_path(path, release)))
        .collect::<Result<BTreeSet<_>, _>>()?;
    let dependency_list = read("modules.dep")?;
    let mut by_path = BTreeMap::new();
    let mut by_name = BTreeMap::new();
    for line in dependency_list.lines().filter(|line| !line.is_empty()) {
        let (path, dependencies) = line.split_once(':').ok_or("invalid modules.dep entry")?;
        let path = relative_module_path(path, release);
        by_name.entry(module_name(path)?).or_insert(path);
        if by_path.insert(path, dependencies).is_some() {
            return Err("duplicate path in modules.dep".into());
        }
    }
    let mut paths = Vec::new();
    for name in required.difference(&builtin) {
        paths.push(
            *by_name.get(name).ok_or_else(|| {
                format!("installed kernel {release} lacks required driver {name}")
            })?,
        );
    }
    let mut checked = BTreeSet::new();
    while let Some(path) = paths.pop() {
        let name = module_name(path)?;
        if !checked.insert(name.clone()) {
            continue;
        }
        let payload = fs::canonicalize(modules.join(path))
            .map_err(|_| format!("required module {name} for kernel {release} has no payload"))?;
        if !payload.starts_with(&modules) || !payload.is_file() {
            return Err(format!("invalid payload for required module {name}"));
        }
        paths.extend(
            by_path
                .get(path)
                .ok_or("required dependency missing from modules.dep")?
                .split_whitespace()
                .map(|path| relative_module_path(path, release)),
        );
    }
    Ok(checked)
}

fn relative_module_path<'a>(path: &'a str, release: &str) -> &'a str {
    let absolute = path.strip_prefix("/usr").unwrap_or(path);
    absolute
        .strip_prefix("/lib/modules/")
        .and_then(|path| path.strip_prefix(release))
        .and_then(|path| path.strip_prefix('/'))
        .unwrap_or(path)
}

fn module_name(path: &str) -> Result<String, String> {
    let path = Path::new(path);
    if path
        .components()
        .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err("unsafe kernel module inventory path".into());
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or("invalid kernel module inventory filename")?;
    let name = name
        .strip_suffix(".xz")
        .or_else(|| name.strip_suffix(".zst"))
        .or_else(|| name.strip_suffix(".gz"))
        .unwrap_or(name);
    Ok(name
        .strip_suffix(".ko")
        .ok_or("invalid kernel module inventory extension")?
        .replace('-', "_"))
}

fn initramfs_modules(listing: &str, release: &str) -> std::collections::BTreeSet<String> {
    let expected = format!("lib/modules/{release}/");
    listing
        .split_whitespace()
        .filter_map(|word| {
            let word = word
                .strip_prefix("./")
                .unwrap_or(word)
                .trim_start_matches('/');
            let file = word
                .strip_prefix("usr/")
                .unwrap_or(word)
                .strip_prefix(&expected)?;
            module_name(file).ok()
        })
        .collect()
}

fn initramfs_listing(
    runner: &mut impl CommandRunner,
    root: &Path,
    target: Target,
    image: &Path,
) -> Result<String, String> {
    use crate::command::{CommandSpec, OutputMode, capture_checked, run_pipeline_checked};
    let canonical_root = std::fs::canonicalize(root).map_err(|error| error.to_string())?;
    let in_target = Path::new("/").join(
        image
            .strip_prefix(&canonical_root)
            .map_err(|_| "initramfs path escapes target root")?,
    );
    let listing = if target == Target::Alpine {
        use std::io::Read;
        let mut magic = [0u8; 6];
        std::fs::File::open(image)
            .and_then(|mut file| file.read_exact(&mut magic))
            .map_err(|error| {
                format!("cannot read native initramfs {}: {error}", image.display())
            })?;
        let (decoder, flags): (&str, &[&str]) = match magic {
            [0x1f, 0x8b, ..] => ("gzip", &["-dc"]),
            [0xfd, b'7', b'z', b'X', b'Z', 0x00] => ("xzcat", &[]),
            [0x28, 0xb5, 0x2f, 0xfd, ..] => ("zstd", &["-dc"]),
            [0x04, 0x22, 0x4d, 0x18, ..] | [0x02, 0x21, 0x4c, 0x18, ..] => ("lz4", &["-dc"]),
            [b'0', b'7', b'0', b'7', b'0', b'1' | b'2'] => ("cat", &[]),
            _ => {
                return Err(format!(
                    "unsupported native Alpine initramfs format in {}",
                    image.display()
                ));
            }
        };
        run_pipeline_checked(
            runner,
            &[
                super::install::command(
                    decoder,
                    flags
                        .iter()
                        .map(std::ffi::OsStr::new)
                        .chain(std::iter::once(image.as_os_str())),
                    "alpine-read-native-initramfs",
                ),
                super::install::command("cpio", ["-it"], "alpine-list-native-initramfs")
                    .capture_limit(4 * 1024 * 1024)
                    .stdout_mode(OutputMode::Capture)
                    .stderr_mode(OutputMode::Capture),
            ],
        )
        .map(|output| output.stdout)
    } else {
        let tool = match target {
            Target::Debian => "lsinitramfs",
            Target::Arch => "lsinitcpio",
            Target::Gentoo => "lsinitrd",
            _ => return Err("unsupported initramfs inspection target".into()),
        };
        let mut args = Vec::new();
        let program = if root == Path::new("/") {
            tool
        } else {
            args.extend([root.as_os_str(), tool.as_ref()]);
            "chroot"
        };
        if target == Target::Arch {
            args.push("-l".as_ref());
        }
        args.push(in_target.as_os_str());
        let spec: CommandSpec = super::install::command(program, args, "list-native-initramfs")
            .capture_limit(4 * 1024 * 1024);
        capture_checked(runner, &spec)
    }
    .map_err(|error| {
        format!(
            "cannot inspect native initramfs {}: {error}",
            image.display()
        )
    })?;
    String::from_utf8(listing).map_err(|_| "invalid native initramfs inventory".into())
}

pub const PRESERVED_ROOTS: &[&str] = &[
    "boot",
    "lib/modules",
    "usr/lib/modules",
    "etc/ssl",
    "usr/share/zoneinfo",
    "usr/share/licenses",
    "usr/share/common-licenses",
    "var/lib/dpkg",
    "var/lib/pacman/local",
    "lib/apk/db",
    "var/db/pkg",
    "var/db/repos",
];

#[derive(Debug, Default, Eq, PartialEq)]
pub struct CleanupPlan {
    pub documentation_roots: Vec<&'static str>,
    pub package_cache_roots: Vec<&'static str>,
}

pub fn cleanup_plan(plan: &ValidatedLivePlan) -> Result<CleanupPlan, ConfigurationError> {
    let plan = plan.plan();
    if plan.hold == Some(1) {
        return Err(ConfigurationError::RescuePlan);
    }
    plan.system
        .validate(plan.target, plan.hold)
        .map_err(ConfigurationError::SystemConfig)?;
    let documentation_roots = if plan.system.strip_docs() {
        vec![
            "usr/share/doc",
            "usr/share/man",
            "usr/share/info",
            "usr/share/locale",
        ]
    } else {
        vec![]
    };
    let package_cache_roots = if plan.system.clear_package_cache() {
        match plan.target {
            Target::Alpine => vec!["var/cache/apk"],
            Target::Debian => vec!["var/cache/apt/archives", "var/lib/apt/lists"],
            Target::Arch => vec!["var/cache/pacman/pkg"],
            Target::Gentoo => vec!["var/cache/distfiles", "var/cache/binpkgs"],
            _ => unreachable!("validated automatic plan"),
        }
    } else {
        vec![]
    };
    Ok(CleanupPlan {
        documentation_roots,
        package_cache_roots,
    })
}

/// Stage target policy before subsequent package installation. Returned cleanup
/// roots are advisory input to a future safe cleanup stage, never rm -rf inputs.
pub fn apply_package_policy(
    root: &Path,
    plan: &ValidatedLivePlan,
) -> Result<CleanupPlan, ConfigurationError> {
    let cleanup = cleanup_plan(plan)?;
    validate_root(root)?;
    let plan = plan.plan();
    if plan.system.profile != InstallProfile::Minimal {
        return Ok(cleanup);
    }
    let strip = plan.system.strip_docs();
    let mut files = Vec::new();
    match plan.target {
        Target::Debian => {
            let path = root.join("etc/dpkg/dpkg.cfg.d/99-rustaller-minimal");
            validate_planned_file(&path)?;
            let contents = if strip {
                "# rustaller minimal; retain copyright and locale aliases\npath-exclude=/usr/share/doc/*\npath-include=/usr/share/doc/*/copyright\npath-exclude=/usr/share/man/*\npath-exclude=/usr/share/info/*\npath-exclude=/usr/share/locale/*\npath-include=/usr/share/locale/locale.alias\n"
            } else {
                "# rustaller: documentation filtering disabled\n"
            };
            files.push(ConfigFile {
                path,
                contents: contents.as_bytes().to_vec(),
            });
        }
        Target::Arch => {
            let path = root.join("etc/pacman.conf");
            validate_planned_file(&path)?;
            let contents = arch_policy(&read_config(&path)?, strip)?;
            files.push(ConfigFile {
                path,
                contents: contents.into_bytes(),
            });
        }
        Target::Gentoo => {
            let path = root.join("etc/portage/make.conf");
            validate_planned_file(&path)?;
            let body = if strip {
                "FEATURES=\"${FEATURES} nodoc noman noinfo\"\n"
            } else {
                ""
            };
            let contents = replace_managed_block(&read_config(&path)?, body, BEGIN, END, false)?;
            if !contents.is_empty() {
                files.push(ConfigFile {
                    path,
                    contents: contents.into_bytes(),
                });
            }
        }
        Target::Alpine => {} // Alpine docs/translations are separately selected packages.
        _ => unreachable!("validated automatic plan"),
    }
    publish_files(files)?;
    Ok(cleanup)
}

/// Reusable for both the Live pacstrap configuration and the installed target.
/// Repositories are preserved, but repository-level signature bypasses fail closed.
pub fn arch_policy(existing: &str, strip_docs: bool) -> Result<String, ConfigurationError> {
    let mut offset = 0;
    let mut section_start = None;
    let mut section_end = existing.len();
    for line in existing.split_inclusive('\n') {
        let text = line.trim();
        if text == "[options]" {
            if section_start.is_some() {
                return Err(ConfigurationError::InvalidConfigFile);
            }
            section_start = Some(offset + line.len());
        } else if text.starts_with('[')
            && text.ends_with(']')
            && section_start.is_some()
            && section_end == existing.len()
        {
            section_end = offset;
        }
        offset += line.len();
    }
    let start = section_start.ok_or(ConfigurationError::InvalidConfigFile)?;
    let body = if strip_docs {
        "SigLevel = Required DatabaseOptional\nNoExtract = usr/share/doc/* usr/share/man/* usr/share/info/* usr/share/locale/*\nNoExtract = !usr/share/doc/*/copyright !usr/share/locale/locale.alias\n"
    } else {
        "SigLevel = Required DatabaseOptional\n"
    };
    for line in existing[section_end..].lines() {
        if let Some((key, value)) = line.split_once('=')
            && key.trim() == "SigLevel"
            && value
                .split_whitespace()
                .take_while(|s| !s.starts_with('#'))
                .any(|s| {
                    !matches!(
                        s,
                        "Required"
                            | "PackageRequired"
                            | "DatabaseRequired"
                            | "DatabaseOptional"
                            | "TrustedOnly"
                            | "PackageTrustedOnly"
                            | "DatabaseTrustedOnly"
                    )
                })
        {
            return Err(ConfigurationError::InvalidConfigFile);
        }
    }
    // Remove legacy global assignments before installing the one managed policy.
    let clean = replace_managed_block(&existing[start..section_end], "", BEGIN, END, false)?;
    let clean = clean
        .split_inclusive('\n')
        .filter(|line| {
            line.split_once('=')
                .is_none_or(|(key, _)| key.trim() != "SigLevel")
        })
        .collect::<String>();
    let options = replace_managed_block(&clean, body, BEGIN, END, false)?;
    let mut result = existing[..start].to_owned();
    if !result.ends_with('\n') {
        result.push('\n');
    }
    result.push_str(&options);
    result.push_str(&existing[section_end..]);
    Ok(result)
}

#[cfg(test)]
mod boot_driver_tests {
    use super::*;
    use crate::test_support::Scratch;
    use std::collections::BTreeSet;
    use std::fs;

    #[test]
    fn boot_drivers_require_the_matching_module_tree_and_initramfs() {
        let scratch = Scratch::new("kernel-drivers");
        let release = "6.19-test";
        let tree = scratch.0.join("lib/modules").join(release);
        let storage = "kernel/drivers/block/virtio_blk.ko.zst";
        let bus = "kernel/drivers/virtio/virtio.ko.zst";
        for path in [storage, bus] {
            fs::create_dir_all(tree.join(path).parent().unwrap()).unwrap();
        }
        fs::write(tree.join("modules.builtin"), "kernel/fs/ext4/ext4.ko\n").unwrap();
        fs::write(
            tree.join("modules.dep"),
            format!("{storage}: {bus}\n{bus}:\n"),
        )
        .unwrap();
        let early = BTreeSet::from(["ext4".into(), "virtio_blk".into()]);
        assert!(verify_module_tree(&scratch.0, release, &early).is_err());
        fs::write(tree.join(storage), "storage").unwrap();
        assert!(verify_module_tree(&scratch.0, release, &early).is_err());
        fs::write(tree.join(bus), "bus").unwrap();
        let found = verify_module_tree(&scratch.0, release, &early).unwrap();
        assert_eq!(
            found,
            BTreeSet::from(["virtio".into(), "virtio_blk".into()])
        );
        let listing = format!("usr/lib/modules/{release}/{storage}\nlib/modules/6.18-test/{bus}\n");
        assert_eq!(
            found
                .difference(&initramfs_modules(&listing, release))
                .collect::<Vec<_>>(),
            vec!["virtio"],
        );
        fs::write(tree.join("modules.dep"), "../escape.ko:\n").unwrap();
        assert!(verify_module_tree(&scratch.0, release, &early).is_err());
    }
}
