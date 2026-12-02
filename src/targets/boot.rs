//! Installation and maintenance of native Linux boot generations on UUID-bound FAT32.
//! Both firmware paths consume the same versioned TOML and verified artifacts.
use super::packages::BootDriverPolicy;
use crate::command::{CommandInput, CommandRunner, CommandSpec, capture_checked};
use crate::model::{BootMode, Target};
use crate::shared::configure::{validate_planned_file, validate_root, write_config};
use crate::shared::storage::DiskLayout;
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};
pub(super) type Result<T> = std::result::Result<T, String>;
pub const VERSION: &str = "1";
const BIOS_STATE: &str = "RUSTALLER-BOOT-1-BIOS";
const NATIVE_EFI_STATE: &str = "RUSTALLER-BOOT-1-EFI";
const BACKUP_CONFIG: &str = "rustaller/boot.toml.previous";
const NATIVE_CONFIG: &str = "rustaller/boot.toml";
const WORKER: &str = "usr/local/libexec/rustaller-boot-update";
fn cmd(program: &str, args: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>) -> CommandSpec {
    CommandSpec::new(program, args)
        .phase("target-boot")
        .stdin(CommandInput::Null)
}
/// Stage only artifacts embedded and checked by the release build. The Live
/// system never needs a C toolchain or a network fetch to install a loader.
pub fn prepare(mode: BootMode, work: &Path) -> Result<()> {
    use crate::boot_artifacts as assets;
    validate_root(work).map_err(|e| e.to_string())?;
    if !assets::UPDATE.starts_with(b"\x7fELF")
        || !assets::UPDATE
            .windows(crate::RUNTIME_VERSION.len())
            .any(|v| v == crate::RUNTIME_VERSION.as_bytes())
    {
        return Err("matching release boot-update helper missing".into());
    }
    match mode {
        BootMode::Efi => {
            let path = work.join("BOOTX64.EFI");
            stage(&path, assets::UEFI, 0o600)?;
            super::install::verify_efi_loader(&path).map_err(|e| e.to_string())
        }
        BootMode::Bios => {
            super::bios::validate_stages(assets::BIOS_MBR, assets::BIOS_STAGE)?;
            stage(&work.join("bios-mbr.bin"), assets::BIOS_MBR, 0o600)?;
            stage(&work.join("bios-stage2.bin"), assets::BIOS_STAGE, 0o600)
        }
    }
}
fn stage(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    if bytes.is_empty() {
        return Err("release boot artifact missing".into());
    }
    write_config::<crate::shared::configure::ConfigurationError>(path, bytes, mode)
        .map_err(|e| e.to_string())
}
pub fn install(
    runner: &mut impl CommandRunner,
    root: &Path,
    layout: &DiskLayout,
    work: &Path,
    uuid: &str,
    boot_uuid: &str,
) -> Result<()> {
    validate_root(root).map_err(|e| e.to_string())?;
    if !crate::shared::storage::valid_uuid(uuid) || !crate::shared::storage::valid_uuid(boot_uuid) {
        return Err("invalid root UUID".into());
    }
    verify_mount(runner, root, boot_uuid)?;
    let state_version = match layout.boot_mode() {
        BootMode::Efi => {
            fat_replace(
                &root.join("boot/EFI/BOOT/BOOTX64.EFI"),
                &fs::read(work.join("BOOTX64.EFI")).map_err(|e| e.to_string())?,
            )?;
            NATIVE_EFI_STATE
        }
        BootMode::Bios => {
            super::bios::install(layout, work)?;
            BIOS_STATE
        }
    };
    let state = format!(
        "{state_version}\n{uuid}\n{}\n{boot_uuid}\n",
        layout.root_filesystem().as_str()
    );
    write_config::<crate::shared::configure::ConfigurationError>(
        &root.join("etc/rustaller/boot-state"),
        state.as_bytes(),
        0o600,
    )
    .map_err(|e| e.to_string())?;
    install_hooks(root, layout.target(), crate::boot_artifacts::UPDATE)?;
    refresh_inner(runner, root, true)
}
pub fn install_hooks(root: &Path, target: Target, worker: &[u8]) -> Result<()> {
    validate_root(root).map_err(|e| e.to_string())?;
    if !worker
        .windows(crate::RUNTIME_VERSION.len())
        .any(|v| v == crate::RUNTIME_VERSION.as_bytes())
    {
        return Err("incompatible boot refresh worker".into());
    }
    let links: &[&str] = match target {
        Target::Debian => &[
            "etc/kernel/preinst.d/zz-rustaller-boot-check",
            "etc/kernel/prerm.d/zz-rustaller-boot-check",
            "etc/initramfs-tools/hooks/zz-rustaller-boot-check",
            "etc/kernel/postinst.d/zz-rustaller-boot",
            "etc/kernel/postrm.d/zz-rustaller-boot",
            "etc/initramfs/post-update.d/zz-rustaller-boot",
        ],
        Target::Alpine => &["etc/apk/commit_hooks.d/zz-rustaller-boot"],
        Target::Gentoo => &[
            "etc/kernel/preinst.d/zz-rustaller-boot-check",
            "etc/kernel/postinst.d/zz-rustaller-boot",
        ],
        Target::Arch => &["etc/initcpio/post/zz-rustaller-boot"],
        Target::Reset => return Err("installation target required".into()),
    };
    write_config::<crate::shared::configure::ConfigurationError>(&root.join(WORKER), worker, 0o755)
        .map_err(|e| e.to_string())?;
    for name in links {
        let path = root.join(name);
        validate_planned_file(&path).map_err(|e| e.to_string())?;
        crate::shared::configure::ensure_parent(&path).map_err(|e| e.to_string())?;
        if *name == "etc/initramfs-tools/hooks/zz-rustaller-boot-check" {
            // initramfs-tools runs `sh -n` before accepting hooks. An ELF
            // symlink is rejected as shell syntax and silently skipped.
            write_config::<crate::shared::configure::ConfigurationError>(
                &path,
                b"#!/bin/sh\ncase \"${1:-}\" in prereqs) exit 0 ;; esac\nexec /usr/local/libexec/rustaller-boot-update check\n",
                0o755,
            ).map_err(|e| e.to_string())?;
        } else {
            symlink(format!("/{WORKER}"), &path).map_err(|e| e.to_string())?;
        }
    }
    install_generator_guards(root, target)?;
    if target == Target::Arch {
        write_config::<crate::shared::configure::ConfigurationError>(&root.join("etc/pacman.d/hooks/00-rustaller-boot-mount.hook"), b"[Trigger]\nOperation=Install\nOperation=Upgrade\nOperation=Remove\nType=Path\nTarget=boot/*\nTarget=usr/lib/modules/*\n[Action]\nDescription=Verify Rustaller FAT32 boot mount\nWhen=PreTransaction\nExec=/usr/local/libexec/rustaller-boot-update check\nAbortOnFail\n", 0o644).map_err(|e|e.to_string())?;
        write_config::<crate::shared::configure::ConfigurationError>(&root.join("etc/pacman.d/hooks/zz-rustaller-boot.hook"),b"[Trigger]\nOperation=Install\nOperation=Upgrade\nOperation=Remove\nType=Path\nTarget=boot/*\nTarget=usr/lib/modules/*/pkgbase\nTarget=usr/lib/initcpio/*\n[Action]\nDescription=Refresh Linux boot generations\nWhen=PostTransaction\nExec=/usr/local/libexec/rustaller-boot-update refresh\n",0o644).map_err(|e|e.to_string())?;
    }
    Ok(())
}
/// Native generators source these configuration files before touching output.
/// Keep the distribution configuration and add only a bounded managed block.
fn install_generator_guards(root: &Path, target: Target) -> Result<()> {
    const CHECK: &str = "/usr/local/libexec/rustaller-boot-update check || exit 1\n";
    let (relative, mut guard) = match target {
        Target::Arch => (
            "etc/mkinitcpio.conf",
            format!(
                "{CHECK}rustaller_hooks=()\nfor rustaller_hook in \"${{HOOKS[@]}}\"; do\n  if [[ \"$rustaller_hook\" != autodetect ]]; then\n    rustaller_hooks+=(\"$rustaller_hook\")\n  fi\ndone\nHOOKS=(\"${{rustaller_hooks[@]}}\")\nunset rustaller_hooks rustaller_hook\n"
            ),
        ),
        // Build-only package configuration is sourced before output is touched.
        // Do not use initramfs.conf/conf.d: mkinitramfs copies those into the
        // image and /init sources them without the installed Rust worker.
        Target::Debian => (
            "usr/share/initramfs-tools/conf-hooks.d/00-rustaller-mount",
            CHECK.to_owned(),
        ),
        Target::Gentoo => (
            "etc/dracut.conf.d/00-rustaller-mount.conf",
            CHECK.to_owned(),
        ),
        Target::Alpine => (
            "etc/mkinitfs/mkinitfs.conf",
            format!(
                "{CHECK}if [ -z \"${{list_features:-}}${{list_sources:-}}${{DEBUG_KMOD:-}}\" ]; then\n trap 'rustaller_status=$?; if [ \"$rustaller_status\" -eq 0 ]; then /usr/local/libexec/rustaller-boot-update refresh || exit 1; fi; exit \"$rustaller_status\"' EXIT\nfi\n"
            ),
        ),
        _ => return Ok(()),
    };
    guard.insert_str(
        0,
        "# Require the recorded FAT32 /boot before native output writes.\n",
    );
    let path = root.join(relative);
    validate_planned_file(&path).map_err(|e| e.to_string())?;
    let original = match crate::shared::configure::read_config(&path) {
        Ok(text) => text,
        Err(crate::shared::configure::ConfigurationError::Filesystem(e))
            if e.kind() == std::io::ErrorKind::NotFound =>
        {
            String::new()
        }
        Err(e) => return Err(e.to_string()),
    };
    let text = crate::shared::configure::replace_managed_block(
        &original,
        &guard,
        "# BEGIN rustaller boot guard",
        "# END rustaller boot guard",
        false,
    )
    .map_err(|e| e.to_string())?;
    write_config::<crate::shared::configure::ConfigurationError>(&path, text.as_bytes(), 0o644)
        .map_err(|e| e.to_string())?;
    if target == Target::Gentoo {
        // dracut has no stable post-output hook. Preserve the packaged binary.
        // Explicit/unknown output arguments may refer to installkernel staging;
        // defer those to installkernel postinst or an explicit worker refresh.
        write_config::<crate::shared::configure::ConfigurationError>(
            &root.join("usr/local/sbin/dracut"),
            br#"#!/bin/sh
/usr/local/libexec/rustaller-boot-update check || exit 1
rustaller_refresh=yes
for rustaller_arg in "$@"; do
 case "$rustaller_arg" in
  -f|--force|--regenerate-all|-H|--hostonly|-N|--no-hostonly|-v|--verbose|-q|--quiet) ;;
  *) rustaller_refresh=no ;;
 esac
done
/usr/bin/dracut "$@"
rustaller_status=$?
[ "$rustaller_status" -eq 0 ] || exit "$rustaller_status"
if [ "$rustaller_refresh" = yes ]; then
 exec /usr/local/libexec/rustaller-boot-update refresh
fi
exit 0
"#,
            0o755,
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}
pub fn hook_action(args: &[String]) -> bool {
    !args.iter().any(|v| v == "pre-commit")
}
fn regular(root: &Path, path: &Path) -> Result<Vec<u8>> {
    let (resolved, size) = checked_source(root, path)?;
    if size > 4 * 1024 * 1024 {
        return Err("oversized boot metadata".into());
    }
    fs::read(resolved).map_err(|e| e.to_string())
}
fn kernel_order(a: &str, b: &str) -> std::cmp::Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    while !a.is_empty() && !b.is_empty() {
        let ordering = if a[0].is_ascii_digit() && b[0].is_ascii_digit() {
            let na = a.iter().take_while(|v| v.is_ascii_digit()).count();
            let nb = b.iter().take_while(|v| v.is_ascii_digit()).count();
            let (x, y) = (&a[..na], &b[..nb]);
            let mut x = x;
            let mut y = y;
            while x.len() > 1 && x[0] == b'0' {
                x = &x[1..];
            }
            while y.len() > 1 && y[0] == b'0' {
                y = &y[1..];
            }
            let result = x.len().cmp(&y.len()).then(x.cmp(y));
            a = &a[na..];
            b = &b[nb..];
            result
        } else {
            let result = a[0].cmp(&b[0]);
            a = &a[1..];
            b = &b[1..];
            result
        };
        if ordering != std::cmp::Ordering::Equal {
            return ordering;
        }
    }
    a.len().cmp(&b.len())
}
fn safe_boot_path(path: &str) -> bool {
    !path.is_empty()
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._+-".contains(&b))
        && path
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != "..")
}
/// Verify the exact mounted filesystem before any native package or Rustaller
/// boot writes. A directory named /boot on the root filesystem is never enough.
pub fn verify_mount(runner: &mut impl CommandRunner, root: &Path, boot_uuid: &str) -> Result<()> {
    if !crate::shared::storage::valid_uuid(boot_uuid) {
        return Err("invalid FAT UUID".into());
    }
    let boot = root.join("boot");
    validate_planned_file(&boot.join(".rustaller-mount-check")).map_err(|e| e.to_string())?;
    let mount = capture_checked(
        runner,
        &cmd(
            "findmnt",
            [
                "-nro",
                "FSTYPE,TARGET,UUID,FSROOT,SOURCE",
                "--mountpoint",
                boot.to_str().ok_or("invalid boot root")?,
            ],
        ),
    )
    .map_err(|e| e.to_string())?;
    let mount = String::from_utf8(mount).map_err(|_| "invalid mount facts")?;
    let mut words = mount.split_whitespace();
    if words.next() != Some("vfat")
        || words.next() != boot.to_str()
        || !words
            .next()
            .is_some_and(|v| v.eq_ignore_ascii_case(boot_uuid))
        || words.next() != Some("/")
    {
        return Err("FAT32 /boot must be mounted with its recorded UUID before boot writes".into());
    }
    let source = words.next().ok_or("missing FAT device")?;
    if words.next().is_some()
        || !source.strip_prefix("/dev/").is_some_and(|n| {
            !n.is_empty()
                && n.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
        })
    {
        return Err("invalid FAT partition source".into());
    }
    // Linux exposes FAT12/16/32 under the same vfat mount type. Read the
    // partition boot sector without opening it for writes or following a label.
    let sector = capture_checked(
        runner,
        &cmd(
            "dd",
            [format!("if={source}"), "bs=512".into(), "count=1".into()],
        ),
    )
    .map_err(|e| e.to_string())?;
    if sector.len() != 512
        || sector[510..] != [0x55, 0xaa]
        || sector[17..19] != [0, 0]
        || sector[22..24] != [0, 0]
        || sector[36..40] == [0; 4]
        || u32::from_le_bytes(sector[44..48].try_into().unwrap()) < 2
    {
        return Err("mounted /boot partition has no FAT32 boot record".into());
    }
    let serial = u32::from_le_bytes(sector[67..71].try_into().unwrap());
    if !format!("{:04X}-{:04X}", serial >> 16, serial & 0xffff).eq_ignore_ascii_case(boot_uuid) {
        return Err("FAT32 boot record does not match recorded UUID".into());
    }
    Ok(())
}

/// New installations pin the target package family without reinterpreting
/// four-line boot-state files from existing installations.
pub fn record_kernel_family(root: &Path, package: &str) -> Result<()> {
    validate_root(root).map_err(|e| e.to_string())?;
    if !known_family(package) {
        return Err("unsupported selected kernel family".into());
    }
    write_config::<crate::shared::configure::ConfigurationError>(
        &root.join("etc/rustaller/kernel-family"),
        format!("{package}\n").as_bytes(),
        0o600,
    )
    .map_err(|e| e.to_string())
}
// Includes pins written on existing installations. Target selection is owned
// by postinstall::required_kernel, independently of this on-disk contract.
const BOOT_KERNEL_FAMILIES: &[&str] = &[
    "linux",
    "linux-lts",
    "linux-virt",
    "linux-hardened",
    "linux-zen",
    "linux-cachyos",
    "linux-cachyos-server",
    "linux-image-cloud-amd64",
    "linux-image-amd64",
    "sys-kernel/gentoo-kernel-bin",
];

fn known_family(package: &str) -> bool {
    BOOT_KERNEL_FAMILIES.contains(&package)
}
fn family_matches(package: &str, version: &str) -> bool {
    match package {
        "linux-image-amd64" => version.ends_with("-amd64") && !version.ends_with("-cloud-amd64"),
        "linux-image-cloud-amd64" => version.ends_with("-cloud-amd64"),
        "linux-lts" => matches!(version, "lts" | "linux-lts"),
        "linux-virt" => version == "virt",
        "sys-kernel/gentoo-kernel-bin" => version.ends_with("-gentoo-dist-bin"),
        _ => version == package,
    }
}
struct SelectedFamily {
    package: String,
    required: bool,
}
fn selected_family(root: &Path, active: Option<&str>) -> Result<Option<SelectedFamily>> {
    let path = root.join("etc/rustaller/kernel-family");
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            let bytes = regular(root, &path)?;
            let family = std::str::from_utf8(&bytes)
                .map_err(|_| "invalid kernel family")?
                .trim();
            if !known_family(family) {
                return Err("unsupported recorded kernel family".into());
            }
            Ok(Some(SelectedFamily {
                package: family.into(),
                required: true,
            }))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let current = active
                .and_then(|text| rustaller_boot_core::Config::parse(text).ok())
                .and_then(|cfg| cfg.entry("current").and_then(|e| e.version.clone()));
            Ok(current.and_then(|version| {
                BOOT_KERNEL_FAMILIES
                    .iter()
                    .copied()
                    .find(|family| family_matches(family, &version))
                    .map(|package| SelectedFamily {
                        package: package.into(),
                        required: false,
                    })
            }))
        }
        Err(e) => Err(e.to_string()),
    }
}
fn managed_current(name: &str) -> bool {
    name == "current"
        || name
            .strip_prefix("current-")
            .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
}
fn managed_previous(name: &str) -> bool {
    name == "previous"
        || name
            .strip_prefix("previous-")
            .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
}

struct BootState {
    firmware: BootMode,
    uuid: String,
    filesystem: String,
    boot_uuid: String,
}

fn read_state(root: &Path) -> Result<BootState> {
    let bytes = regular(root, &root.join("etc/rustaller/boot-state"))?;
    let text = std::str::from_utf8(&bytes).map_err(|_| "invalid boot state")?;
    let lines: Vec<_> = text.lines().collect();
    if lines.len() != 4
        || !crate::shared::storage::valid_uuid(lines[1])
        // Previous installations may still update Btrfs boot generations.
        || !matches!(lines[2], "xfs" | "ext4" | "btrfs")
        || !crate::shared::storage::valid_uuid(lines[3])
    {
        return Err("invalid boot state".into());
    }
    let firmware = match lines[0] {
        NATIVE_EFI_STATE => BootMode::Efi,
        BIOS_STATE => BootMode::Bios,
        _ => {
            return Err(
                "unsupported boot state; existing installations require their matching helper"
                    .into(),
            );
        }
    };
    Ok(BootState {
        firmware,
        uuid: lines[1].into(),
        filesystem: lines[2].into(),
        boot_uuid: lines[3].into(),
    })
}

/// Package pre-transaction and initramfs hooks use the same recorded identity.
pub fn check(runner: &mut impl CommandRunner, root: &Path) -> Result<()> {
    verify_mount(runner, root, &read_state(root)?.boot_uuid)
}
pub fn refresh(runner: &mut impl CommandRunner, root: &Path) -> Result<()> {
    refresh_inner(runner, root, false)
}
fn refresh_inner(runner: &mut impl CommandRunner, root: &Path, installing: bool) -> Result<()> {
    let state = read_state(root)?;
    verify_mount(runner, root, &state.boot_uuid)?;
    verify_loaders(root, state.firmware)?;
    let _lock = refresh_lock(root)?;
    let boot = root.join("boot");
    let primary = validated_config(&boot, NATIVE_CONFIG, state.firmware)?;
    let recovery = validated_config(&boot, BACKUP_CONFIG, state.firmware)?;
    let active_toml = primary.as_ref().or(recovery.as_ref()).map(|(text, _)| text);
    if active_toml.is_none() && !installing {
        return Err("boot.toml and its recovery copy are missing".into());
    }
    let mut family = selected_family(root, active_toml.map(String::as_str))?;
    cleanup_temporaries(&boot)?;
    if boot.join("rustaller").is_dir() {
        cleanup_temporaries(&boot.join("rustaller"))?;
    }
    let mut pairs = Vec::new();
    let mut unavailable = Vec::new();
    let driver_policy = if installing {
        // Target installation verified the same native files before setup.
        None
    } else {
        BootDriverPolicy::read(root)?
    };
    for pair in discover_native_pairs(root)? {
        let release = kernel_release(&pair.1.0)?;
        if module_tree(root, &release)?.is_some() {
            pairs.push(pair);
        } else {
            unavailable.push(release);
        }
    }
    if pairs.is_empty() {
        return Err(format!(
            "native kernels have no matching installed module tree and depmod metadata: {}",
            unavailable.join(", ")
        ));
    }
    if let Some(selected) = &family {
        pairs.sort_by(|a, b| {
            family_matches(&selected.package, &b.0)
                .cmp(&family_matches(&selected.package, &a.0))
                .then_with(|| kernel_order(&b.0, &a.0))
        });
        if !pairs
            .first()
            .is_some_and(|p| family_matches(&selected.package, &p.0))
        {
            if selected.required {
                return Err("selected kernel family has no complete native kernel/initramfs pair; old boot policy retained".into());
            }
            // Legacy installations never recorded a package selection. If its
            // inferred family was removed, retain their historical behavior.
            family = None;
        }
    }
    let mut microcode = Vec::new();
    for name in ["intel-ucode.img", "amd-ucode.img"] {
        let path = boot.join(name);
        match fs::symlink_metadata(&path) {
            Ok(_) => microcode.push(checked_source(&boot, &path)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    for (_, kernel, initrd) in &pairs {
        verify_payloads(
            &kernel.0,
            state.firmware,
            0, // The final configuration is checked with the actual command line.
            microcode
                .iter()
                .map(|v| v.1)
                .chain(std::iter::once(initrd.1)),
        )?;
    }
    // Flat native files are the only sources: never traverse our generation
    // directories, even though both sources and destinations now live on FAT.
    let reuse = reusable_sources(&boot, active_toml.map(String::as_str), &pairs, &microcode)?;
    let needed = pairs
        .iter()
        .flat_map(|(_, k, i)| [k, i])
        .chain(&microcode)
        .filter(|source| !reuse.contains_key(&source.0))
        .try_fold(0u64, |total, source| total.checked_add(source.1))
        .ok_or("incoming boot generation size overflow")?;
    prune_old_generations(root, state.firmware)?;
    if let Some((active, cfg)) = &primary
        && active.lines().any(is_integrity_record)
        && unchanged(&boot, active, &pairs, &microcode)?
        && root_identity(active, &state)?
        && cfg
            .entries
            .iter()
            .filter(|entry| managed_current(&entry.name) || managed_previous(&entry.name))
            .try_fold(true, |supported, entry| {
                recovery_modules(root, &boot, entry, driver_policy.as_ref())
                    .map(|available| supported && available)
            })?
        && let Some((_, backup)) = &recovery
        && recovery_modules(root, &boot, backup.default_entry(), driver_policy.as_ref())?
    {
        return Ok(());
    }
    let capacity = capture_checked(runner, &cmd("df", ["-Pk", boot.to_str().unwrap()]))
        .map_err(|e| e.to_string())?;
    let available = String::from_utf8_lossy(&capacity)
        .lines()
        .last()
        .and_then(|v| v.split_whitespace().nth(3))
        .and_then(|v| v.parse::<u64>().ok())
        .and_then(|v| v.checked_mul(1024))
        .ok_or("cannot establish FAT free space")?;
    // Existing native files and BOTH referenced generations remain allocated.
    // Require the complete new generation plus metadata/recovery reserve.
    let required = needed
        .checked_add(1024 * 1024)
        .ok_or("FAT32 capacity calculation overflow")?;
    if available < required {
        return Err(format!(
            "FAT32 /boot needs {required} bytes for the incoming generation and recovery reserve, with {available} bytes available. Free space or enlarge /boot."
        ));
    }
    let generation = format!(
        "rustaller-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|e| e.to_string())?
            .as_nanos()
    );
    let mut modules = Vec::new();
    for (i, (source, size)) in microcode.iter().enumerate() {
        let path = format!("{generation}/microcode-{i}");
        if let Some(saved) = reuse.get(source) {
            modules.push(saved.clone());
        } else {
            copy_generation(source, &boot.join(&path), *size)?;
            modules.push(path);
        }
    }
    let mut entries = Vec::new();
    for (i, (version, kernel, initrd)) in pairs.into_iter().enumerate() {
        let k = match reuse.get(&kernel.0) {
            Some(path) => path.clone(),
            None => {
                let path = format!("{generation}/kernel-{i}");
                copy_generation(&kernel.0, &boot.join(&path), kernel.1)?;
                path
            }
        };
        let init = match reuse.get(&initrd.0) {
            Some(path) => path.clone(),
            None => {
                let path = format!("{generation}/initrd-{i}");
                copy_generation(&initrd.0, &boot.join(&path), initrd.1)?;
                path
            }
        };
        // Check the exact images being published, including an old immutable
        // image reused by byte comparison.
        if let Some(policy) = &driver_policy {
            let release = kernel_release(&boot.join(&k))?;
            policy.verify(runner, root, &boot.join(&init), &release)?;
        }
        entries.push((version, k, init));
    }
    publish_toml(
        root,
        &state,
        primary.as_ref().or(recovery.as_ref()),
        recovery.as_ref(),
        &entries,
        &modules,
        family.as_ref().map(|f| f.package.as_str()),
    )?;
    prune_old_generations(root, state.firmware)
}

pub fn verify(root: &Path) -> Result<()> {
    let state = read_state(root)?;
    let policy = BootDriverPolicy::read(root)?;
    let boot = root.join("boot");
    let (text, cfg) = validated_config(&boot, NATIVE_CONFIG, state.firmware)?
        .ok_or("active boot.toml missing")?;
    if !root_identity(&text, &state)? {
        return Err("boot.toml root identity differs from recorded install state".into());
    }
    for entry in &cfg.entries {
        if (managed_current(&entry.name) || managed_previous(&entry.name))
            && !recovery_modules(root, &boot, entry, policy.as_ref())?
        {
            return Err(format!(
                "entry {} has no matching installed module tree",
                entry.name
            ));
        }
    }
    if let Some((text, recovery)) = validated_config(&boot, BACKUP_CONFIG, state.firmware)?
        && (!root_identity(&text, &state)?
            || !recovery_modules(root, &boot, recovery.default_entry(), policy.as_ref())?)
    {
        return Err("recovery configuration has no matching root or module tree".into());
    }
    verify_loaders(root, state.firmware)
}
fn config_text(boot: &Path, name: &str) -> Result<Option<String>> {
    let path = boot.join(name);
    validate_planned_file(&path).map_err(|e| e.to_string())?;
    match fs::metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.to_string()),
        Ok(m) if m.len() <= rustaller_boot_core::MAX_CONFIG_BYTES as u64 => {
            fs::read_to_string(path)
                .map(Some)
                .map_err(|e| e.to_string())
        }
        Ok(_) => Err("boot configuration exceeds 32 KiB".into()),
    }
}

fn validate_toml(boot: &Path, text: &str, mode: BootMode) -> Result<rustaller_boot_core::Config> {
    let cfg = rustaller_boot_core::Config::parse(text).map_err(|e| e.to_string())?;
    let cmdline_len = cfg.cmdline().map_err(|e| e.to_string())?.len();
    for entry in &cfg.entries {
        let check = || {
            let kernel = checked_source(boot, &boot.join(&entry.kernel[1..]))?;
            let sizes = entry
                .initrds
                .iter()
                .map(|path| checked_source(boot, &boot.join(&path[1..])).map(|v| v.1))
                .collect::<Result<Vec<_>>>()?;
            verify_payloads(&kernel.0, mode, cmdline_len, sizes)
        };
        check().map_err(|e| format!("boot entry {}: {e}", entry.name))?;
    }
    Ok(cfg)
}

fn validated_config(boot: &Path, path: &str, mode: BootMode) -> Result<Option<BootDocument>> {
    let Some(text) = config_text(boot, path)? else {
        return Ok(None);
    };
    let cfg = validate_toml(boot, &text, mode)?;
    verify_integrity(boot, &text, &cfg)?;
    Ok(Some((text, cfg)))
}

type Source = (PathBuf, u64);
type KernelPair = (String, Source, Source);

/// Return the native initramfs paths together with the release embedded in
/// each matching kernel. Native file names can identify a package family only.
pub fn native_pairs(root: &Path) -> Result<Vec<(PathBuf, String)>> {
    discover_native_pairs(root)?
        .into_iter()
        .map(|(_, (kernel, _), (initrd, _))| Ok((initrd, kernel_release(&kernel)?)))
        .collect()
}

fn discover_native_pairs(root: &Path) -> Result<Vec<KernelPair>> {
    let boot = root.join("boot");
    let mut pairs = Vec::new();
    for entry in fs::read_dir(&boot).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let Some(version) = name.to_str().and_then(|name| name.strip_prefix("vmlinuz-")) else {
            continue;
        };
        if version.ends_with(".old") {
            continue;
        }
        if !safe_boot_path(version) || version.contains('/') {
            return Err("unsafe kernel release name".into());
        }
        let initrd = [
            format!("initrd.img-{version}"),
            format!("initramfs-{version}.img"),
            format!("initramfs-{version}"),
        ]
        .into_iter()
        .map(|p| boot.join(p))
        .find(|p| p.is_file())
        .ok_or_else(|| format!("kernel vmlinuz-{version} has no matching initramfs"))?;
        pairs.push((
            version.to_owned(),
            checked_source(&boot, &entry.path())?,
            checked_source(&boot, &initrd)?,
        ));
    }
    if pairs.is_empty() || pairs.len() > 8 {
        return Err("require 1-8 complete native kernel/initramfs pairs".into());
    }
    pairs.sort_by(|a, b| kernel_order(&b.0, &a.0));
    Ok(pairs)
}

fn kernel_release(kernel: &Path) -> Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(kernel).map_err(|e| e.to_string())?;
    let mut header = [0u8; 0x210];
    file.read_exact(&mut header).map_err(|e| e.to_string())?;
    let setup_sects = match header[0x1f1] {
        0 => 4,
        count => u64::from(count),
    };
    // Linux's `kernel_version` points into real-mode setup, relative to 0x200.
    let offset = u64::from(u16::from_le_bytes([header[0x20e], header[0x20f]]));
    let offset = 0x200 + offset;
    let available = ((setup_sects + 1) * 512)
        .checked_sub(offset)
        .filter(|len| offset >= header.len() as u64 && *len != 0)
        .ok_or("invalid Linux kernel release offset")?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| e.to_string())?;
    let mut version = [0u8; 256];
    let len = available.min(version.len() as u64) as usize;
    file.read_exact(&mut version[..len])
        .map_err(|e| e.to_string())?;
    let end = version[..len]
        .iter()
        .position(|&byte| byte == 0)
        .ok_or("unterminated Linux kernel version")?;
    let release = version[..end]
        .split(|byte| byte.is_ascii_whitespace())
        .next()
        .filter(|release| !release.is_empty() && release.len() <= 128)
        .and_then(|release| std::str::from_utf8(release).ok())
        .filter(|release| {
            release.as_bytes()[0].is_ascii_digit()
                && safe_boot_path(release)
                && !release.contains('/')
        })
        .ok_or("invalid Linux kernel release")?;
    Ok(release.to_owned())
}

pub(super) fn module_tree(root: &Path, release: &str) -> Result<Option<PathBuf>> {
    if !safe_boot_path(release) || release.contains('/') {
        return Err("unsafe kernel module release".into());
    }
    for base in ["usr/lib/modules", "lib/modules"] {
        let path = root.join(base).join(release);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(format!("invalid module directory for kernel {release}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.to_string()),
        }
        let tree = match fs::canonicalize(path) {
            Ok(tree) if tree.starts_with(root) => tree,
            Ok(_) => return Err("kernel module tree escapes the target root".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.to_string()),
        };
        let metadata_present = |name| match fs::symlink_metadata(tree.join(name)) {
            Ok(metadata) => Ok(metadata.is_file() && metadata.len() <= 8 * 1024 * 1024),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e.to_string()),
        };
        if metadata_present("modules.dep")? && metadata_present("modules.builtin")? {
            return Ok(Some(tree));
        }
    }
    Ok(None)
}

fn recovery_modules(
    root: &Path,
    boot: &Path,
    entry: &rustaller_boot_core::Entry,
    policy: Option<&BootDriverPolicy>,
) -> Result<bool> {
    // Legacy and custom images can be loader-compatible without exposing a
    // verifiable release. They remain explicit custom entries when applicable.
    let Ok(release) = kernel_release(&boot.join(&entry.kernel[1..])) else {
        return Ok(false);
    };
    Ok(module_tree(root, &release)?.is_some()
        && policy.is_none_or(|policy| policy.verify_modules(root, &release).is_ok()))
}

const INTEGRITY_PREFIX: &str = "# rustaller-sha256 ";

fn is_integrity_record(line: &str) -> bool {
    line.starts_with(INTEGRITY_PREFIX)
}

fn managed_artifact(path: &str) -> bool {
    path.strip_prefix('/')
        .and_then(|path| path.split_once('/'))
        .is_some_and(|(directory, _)| managed_generation(directory))
}

fn managed_artifacts(cfg: &rustaller_boot_core::Config) -> std::collections::BTreeSet<&str> {
    cfg.entries
        .iter()
        .flat_map(|entry| {
            std::iter::once(entry.kernel.as_str()).chain(entry.initrds.iter().map(String::as_str))
        })
        .filter(|path| managed_artifact(path))
        .collect()
}

fn artifact_digest(boot: &Path, path: &str) -> Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let (source, size) = checked_source(boot, &boot.join(&path[1..]))?;
    let mut file = fs::File::open(source)
        .map_err(|e| e.to_string())?
        .take(size + 1);
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut bytes = 0;
    loop {
        let count = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if count == 0 {
            break;
        }
        bytes += count as u64;
        hash.update(&buffer[..count]);
    }
    if bytes != size {
        return Err(format!("boot artifact changed while hashing {path}"));
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn verify_integrity(boot: &Path, text: &str, cfg: &rustaller_boot_core::Config) -> Result<()> {
    let mut records = std::collections::BTreeMap::new();
    for record in text
        .lines()
        .filter_map(|line| line.strip_prefix(INTEGRITY_PREFIX))
    {
        let (hash, path) = record
            .split_once(' ')
            .ok_or("invalid boot artifact integrity record")?;
        if hash.len() != 64
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
            || !rustaller_boot_core::valid_boot_path(path)
            || !managed_artifact(path)
            || records.insert(path, hash).is_some()
        {
            return Err("invalid or duplicate boot artifact integrity record".into());
        }
    }
    // Schema-1 configurations from older release helpers have no records.
    if records.is_empty() {
        return Ok(());
    }
    for path in managed_artifacts(cfg) {
        let expected = records
            .get(path)
            .ok_or("missing managed boot artifact integrity record")?;
        if !artifact_digest(boot, path)?.eq_ignore_ascii_case(expected) {
            return Err(format!("boot artifact checksum changed: {path}"));
        }
    }
    Ok(())
}

fn record_integrity(
    boot: &Path,
    text: &str,
    cfg: &rustaller_boot_core::Config,
    digests: &mut std::collections::BTreeMap<String, String>,
) -> Result<String> {
    use std::fmt::Write;
    let mut result = String::new();
    for line in text.lines().filter(|line| !is_integrity_record(line)) {
        writeln!(result, "{line}").expect("write to string");
    }
    for path in managed_artifacts(cfg) {
        if !digests.contains_key(path) {
            digests.insert(path.into(), artifact_digest(boot, path)?);
        }
        writeln!(result, "{INTEGRITY_PREFIX}{} {path}", digests[path]).expect("write to string");
    }
    Ok(result)
}

fn root_identity(text: &str, state: &BootState) -> Result<bool> {
    let cfg = rustaller_boot_core::Config::parse(text).map_err(|e| e.to_string())?;
    Ok(
        cfg.linux.root == format!("UUID={}", state.uuid)
            && cfg.linux.rootfstype == state.filesystem,
    )
}
/// Reuse only installer-owned immutable payloads; native flat files and custom
/// paths can be overwritten by package tools and never become stable references.
fn reusable_sources(
    boot: &Path,
    active: Option<&str>,
    pairs: &[KernelPair],
    microcode: &[Source],
) -> Result<std::collections::BTreeMap<PathBuf, String>> {
    let mut result = std::collections::BTreeMap::new();
    let Some(text) = active else {
        return Ok(result);
    };
    let cfg = rustaller_boot_core::Config::parse(text).map_err(|e| e.to_string())?;
    let mut paths = std::collections::BTreeSet::new();
    for entry in cfg.entries {
        for path in std::iter::once(entry.kernel).chain(entry.initrds) {
            if path[1..].split('/').next().is_some_and(managed_generation) {
                paths.insert(path[1..].to_owned());
            }
        }
    }
    for source in pairs.iter().flat_map(|(_, k, i)| [k, i]).chain(microcode) {
        for path in &paths {
            if equal_source(source, &boot.join(path))? {
                result.insert(source.0.clone(), path.clone());
                break;
            }
        }
    }
    Ok(result)
}
fn equal_source(source: &Source, saved: &Path) -> Result<bool> {
    use std::io::Read;
    let mut a = fs::File::open(&source.0).map_err(|e| e.to_string())?;
    let mut b = fs::File::open(saved).map_err(|e| e.to_string())?;
    if b.metadata().map_err(|e| e.to_string())?.len() != source.1 {
        return Ok(false);
    }
    let mut x = [0u8; 65536];
    let mut y = [0u8; 65536];
    loop {
        let n = a.read(&mut x).map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(b.read(&mut y[..1]).map_err(|e| e.to_string())? == 0);
        }
        b.read_exact(&mut y[..n]).map_err(|e| e.to_string())?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
    }
}
fn unchanged(boot: &Path, text: &str, pairs: &[KernelPair], microcode: &[Source]) -> Result<bool> {
    let cfg = rustaller_boot_core::Config::parse(text).map_err(|e| e.to_string())?;
    if pairs.len()
        != cfg
            .entries
            .iter()
            .filter(|e| {
                managed_current(&e.name)
                    && pairs
                        .iter()
                        .any(|(version, _, _)| e.version.as_deref() == Some(version))
            })
            .count()
    {
        return Ok(false);
    }
    for (i, (version, kernel, initrd)) in pairs.iter().enumerate() {
        let entry = if i == 0 {
            cfg.entry("current")
        } else {
            cfg.entries
                .iter()
                .find(|e| managed_current(&e.name) && e.version.as_deref() == Some(version))
        };
        let Some(entry) = entry else { return Ok(false) };
        if entry.version.as_deref() != Some(version)
            || entry.initrds.len() != microcode.len() + 1
            || !equal_source(kernel, &boot.join(&entry.kernel[1..]))?
        {
            return Ok(false);
        }
        for (src, path) in microcode
            .iter()
            .chain(std::iter::once(initrd))
            .zip(&entry.initrds)
        {
            if !equal_source(src, &boot.join(&path[1..]))? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

type BootDocument = (String, rustaller_boot_core::Config);

fn publish_toml(
    root: &Path,
    state: &BootState,
    active: Option<&BootDocument>,
    recovery: Option<&BootDocument>,
    pairs: &[(String, String, String)],
    modules: &[String],
    family: Option<&str>,
) -> Result<()> {
    use rustaller_boot_core::{Entry, create, replace_entries_for_root_and_default};
    let boot = root.join("boot");
    let policy = BootDriverPolicy::read(root)?;
    let old = active.map(|(_, cfg)| cfg);
    let mut names = std::collections::BTreeSet::from(["current".to_owned(), "previous".to_owned()]);
    let mut entries = Vec::new();
    for (i, (version, k, rd)) in pairs.iter().enumerate() {
        let name = if i == 0 {
            "current".to_owned()
        } else {
            let existing = old.and_then(|cfg| {
                cfg.entries.iter().find(|e| {
                    e.name != "current"
                        && managed_current(&e.name)
                        && e.version.as_deref() == Some(version)
                        && !names.contains(&e.name)
                })
            });
            existing.map(|e| e.name.clone()).unwrap_or_else(|| {
                (2..=16)
                    .map(|n| format!("current-{n}"))
                    .find(|n| !names.contains(n))
                    .expect("at most eight kernels")
            })
        };
        names.insert(name.clone());
        entries.push(Entry {
            name,
            version: Some(version.clone()),
            kernel: format!("/{k}"),
            initrds: modules
                .iter()
                .chain(std::iter::once(rd))
                .map(|p| format!("/{p}"))
                .collect(),
        });
    }
    let matches_family = |entry: &Entry| {
        family.is_none_or(|family| {
            entry
                .version
                .as_deref()
                .is_some_and(|v| family_matches(family, v))
        })
    };
    let selected = &entries[0];
    let same_payload = |a: &Entry, b: &Entry| a.kernel == b.kernel && a.initrds == b.initrds;
    let mut previous = None;
    let compatible_backup = recovery
        .map(|(_, cfg)| cfg)
        .filter(|cfg| old.is_some_and(|old| old.linux == cfg.linux));
    let candidates = old
        .into_iter()
        .chain(compatible_backup)
        .flat_map(|cfg| {
            cfg.entry("current")
                .into_iter()
                .chain(cfg.entry("previous"))
                .chain(
                    cfg.entries
                        .iter()
                        .filter(|entry| entry.name != "current" && managed_current(&entry.name)),
                )
        })
        .chain(entries.iter().skip(1));
    for candidate in candidates {
        if matches_family(candidate)
            && !same_payload(selected, candidate)
            && recovery_modules(root, &boot, candidate, policy.as_ref())?
        {
            previous = Some(candidate.clone());
            break;
        }
    }
    if let Some(mut previous) = previous {
        previous.name = "previous".into();
        entries.push(previous);
    }
    // Keep explicit custom entries and a user's still-valid explicit menu
    // default. Managed primary aliases alone are rotated by the updater.
    if let Some(cfg) = old {
        for entry in &cfg.entries {
            let custom = !managed_current(&entry.name) && !managed_previous(&entry.name);
            let explicit_default = entry.name == cfg.boot.default
                && !matches!(entry.name.as_str(), "current" | "previous")
                && recovery_modules(root, &boot, entry, policy.as_ref())?;
            if (custom || explicit_default) && !entries.iter().any(|e| e.name == entry.name) {
                entries.push(entry.clone());
            }
        }
    }
    let root_identity = format!("UUID={}", state.uuid);
    let text = match active {
        Some((text, cfg)) => {
            let default =
                (!entries.iter().any(|entry| entry.name == cfg.boot.default)).then_some("current");
            replace_entries_for_root_and_default(
                text,
                &entries,
                &root_identity,
                &state.filesystem,
                default,
            )
            .map_err(|e| e.to_string())?
        }
        None => create(&root_identity, &state.filesystem, &entries).map_err(|e| e.to_string())?,
    };
    let cfg = validate_toml(&boot, &text, state.firmware)?;
    let mut backup = None;
    for (old_text, old_cfg) in active
        .into_iter()
        .chain(recovery)
        .map(|doc| (&doc.0, &doc.1))
        .chain(std::iter::once((&text, &cfg)))
    {
        let mut retained = Vec::new();
        let mut available = std::collections::BTreeSet::new();
        for entry in &old_cfg.entries {
            let supported = recovery_modules(root, &boot, entry, policy.as_ref())?;
            if supported {
                available.insert(entry.name.as_str());
            }
            if supported || (!managed_current(&entry.name) && !managed_previous(&entry.name)) {
                retained.push(entry.clone());
            }
        }
        if let Some(default) = [old_cfg.boot.default.as_str(), "current", "previous"]
            .into_iter()
            .find(|name| available.contains(name))
            .or_else(|| available.into_iter().next())
        {
            // Carry one usable recovery default without accumulating older
            // fallback aliases on each successive refresh.
            retained.retain(|entry| !managed_previous(&entry.name) || entry.name == default);
            let default = if retained.iter().any(|entry| entry.name == "current") {
                default
            } else {
                // Every schema-1 document requires a current entry. Preserve
                // the selected recovery payload when its old name was previous.
                let mut current = old_cfg
                    .entry(default)
                    .ok_or("recovery default missing")?
                    .clone();
                current.name = "current".into();
                retained.push(current);
                if managed_previous(default) {
                    retained.retain(|entry| entry.name != default);
                    "current"
                } else {
                    default
                }
            };
            let saved = replace_entries_for_root_and_default(
                old_text,
                &retained,
                &root_identity,
                &state.filesystem,
                Some(default),
            )
            .map_err(|e| e.to_string())?;
            backup = Some(saved);
            break;
        }
    }
    let backup = backup.ok_or("no complete recovery configuration")?;
    let backup_cfg = validate_toml(&boot, &backup, state.firmware)?;
    let mut digests = std::collections::BTreeMap::new();
    let backup = record_integrity(&boot, &backup, &backup_cfg, &mut digests)?;
    let text = record_integrity(&boot, &text, &cfg, &mut digests)?;
    for document in [&text, &backup] {
        rustaller_boot_core::Config::parse(document).map_err(|e| e.to_string())?;
    }
    sync_directory(&boot)?;
    fat_replace(&boot.join(BACKUP_CONFIG), backup.as_bytes())?;
    fat_replace(&boot.join(NATIVE_CONFIG), text.as_bytes())
}

fn verify_loaders(root: &Path, mode: BootMode) -> Result<()> {
    match mode {
        BootMode::Bios => Ok(()), // Raw stages are read back from disk during installation.
        BootMode::Efi => super::install::verify_efi_loader(&root.join("boot/EFI/BOOT/BOOTX64.EFI"))
            .map_err(|e| e.to_string()),
    }
}
fn verify_payloads(
    path: &Path,
    mode: BootMode,
    cmdline_len: usize,
    initrd_sizes: impl IntoIterator<Item = u64>,
) -> Result<()> {
    use rustaller_boot_core::{InitrdLayout, KERNEL_HEADER_BYTES, KernelMode, verify_linux_kernel};
    use std::io::Read;
    let mut image = fs::File::open(path).map_err(|e| e.to_string())?;
    let size = image.metadata().map_err(|e| e.to_string())?.len();
    let mut header = [0u8; KERNEL_HEADER_BYTES];
    image
        .read_exact(&mut header)
        .map_err(|e| format!("cannot read Linux setup header: {e}"))?;
    let kernel = verify_linux_kernel(
        &header,
        size,
        match mode {
            BootMode::Bios => KernelMode::Bios,
            BootMode::Efi => KernelMode::Efi,
        },
        cmdline_len,
    )
    .map_err(|e| format!("{}: {e}", path.display()))?;
    let mut stream = InitrdLayout::default();
    for size in initrd_sizes {
        stream.append(size).map_err(|e| e.to_string())?;
    }
    if mode == BootMode::Bios {
        kernel
            .verify_bios_initrd(stream.size())
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}
/// FAT has no chmod, hardlinks or symlinks: create an ordinary new file with
/// mount-controlled permissions, sync its bytes, then rename and sync the dir.
fn fat_replace(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    validate_planned_file(path).map_err(|e| e.to_string())?;
    crate::shared::configure::ensure_parent(path).map_err(|e| e.to_string())?;
    let parent = path.parent().ok_or("missing FAT parent")?;
    let temporary = parent.join(format!(
        ".rustaller-{}-{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|e| e.to_string())?;
    let result = (|| {
        file.write_all(bytes).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        drop(file);
        fs::rename(&temporary, path).map_err(|e| e.to_string())?;
        sync_directory(parent)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}
fn sync_directory(path: &Path) -> Result<()> {
    fs::File::open(path)
        .and_then(|v| v.sync_all())
        .map_err(|e| e.to_string())
}
struct RefreshLock(fs::File);
impl Drop for RefreshLock {
    fn drop(&mut self) {
        // Release explicitly. A concurrent fork can briefly inherit the open
        // file description before exec closes its CLOEXEC descriptors.
        let _ = self.0.unlock();
    }
}
fn refresh_lock(root: &Path) -> Result<RefreshLock> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = root.join("etc/rustaller/boot-refresh.lock");
    validate_planned_file(&path).map_err(|e| e.to_string())?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .map_err(|e| e.to_string())?;
    file.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => "another boot refresh is running".into(),
        std::fs::TryLockError::Error(e) => format!("cannot lock boot generation: {e}"),
    })?;
    Ok(RefreshLock(file))
}
fn checked_source(root: &Path, path: &Path) -> Result<(PathBuf, u64)> {
    let path = fs::canonicalize(path).map_err(|e| e.to_string())?;
    if !path.starts_with(root) {
        return Err("boot source escapes root".into());
    }
    validate_planned_file(&path).map_err(|e| e.to_string())?;
    let n = fs::metadata(&path).map_err(|e| e.to_string())?.len();
    rustaller_boot_core::boot_payload_size(n).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((path, n))
}
fn copy_generation(source: &Path, destination: &Path, size: u64) -> Result<()> {
    use std::{
        io::{Read, Seek},
        os::unix::fs::{MetadataExt, OpenOptionsExt},
    };
    validate_planned_file(destination).map_err(|e| e.to_string())?;
    crate::shared::configure::ensure_parent(destination).map_err(|e| e.to_string())?;
    let mut input = fs::File::open(source).map_err(|e| e.to_string())?;
    let before = input.metadata().map_err(|e| e.to_string())?;
    let mut output = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(destination)
        .map_err(|e| e.to_string())?;
    let copied = std::io::copy(&mut std::io::Read::take(&mut input, size + 1), &mut output)
        .map_err(|e| e.to_string())?;
    if copied != size || input.metadata().map_err(|e| e.to_string())?.len() != size {
        return Err("kernel changed during refresh".into());
    }
    output.sync_all().map_err(|e| e.to_string())?;
    // FAT timestamps can have coarse resolution. Compare the complete source
    // again so a same-length rewrite during copy cannot silently publish torn
    // bytes merely because size and timestamps still happen to match.
    input.rewind().map_err(|e| e.to_string())?;
    let mut copied = fs::File::open(destination).map_err(|e| e.to_string())?;
    let mut left = [0u8; 65536];
    let mut right = [0u8; 65536];
    let mut remaining = size;
    while remaining > 0 {
        let n = remaining.min(left.len() as u64) as usize;
        input
            .read_exact(&mut left[..n])
            .map_err(|e| e.to_string())?;
        copied
            .read_exact(&mut right[..n])
            .map_err(|e| e.to_string())?;
        if left[..n] != right[..n] {
            return Err("boot source changed during refresh".into());
        }
        remaining -= n as u64;
    }
    let after = input.metadata().map_err(|e| e.to_string())?;
    if before.len() != after.len()
        || before.mtime() != after.mtime()
        || before.mtime_nsec() != after.mtime_nsec()
    {
        return Err("boot source changed during refresh".into());
    }
    fs::File::open(destination.parent().unwrap())
        .and_then(|v| v.sync_all())
        .map_err(|e| e.to_string())
}
fn managed_temporary(name: &str) -> bool {
    name.strip_prefix(".rustaller-")
        .and_then(|v| v.strip_suffix(".tmp"))
        .and_then(|v| v.split_once('-'))
        .is_some_and(|(pid, sequence)| {
            !pid.is_empty()
                && !sequence.is_empty()
                && pid
                    .bytes()
                    .chain(sequence.bytes())
                    .all(|v| v.is_ascii_digit())
        })
}
fn cleanup_temporaries(boot: &Path) -> Result<()> {
    for entry in fs::read_dir(boot).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if managed_temporary(&entry.file_name().to_string_lossy()) {
            validate_planned_file(&entry.path()).map_err(|e| e.to_string())?;
            fs::remove_file(entry.path()).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}
fn managed_generation(name: &str) -> bool {
    name.to_ascii_lowercase()
        .strip_prefix("rustaller-")
        .and_then(|s| s.split_once('-'))
        .is_some_and(|(pid, time)| {
            !pid.is_empty()
                && !time.is_empty()
                && pid.bytes().chain(time.bytes()).all(|v| v.is_ascii_digit())
        })
}
fn prune_old_generations(root: &Path, mode: BootMode) -> Result<()> {
    let boot = root.join("boot");
    let mut retained = std::collections::BTreeSet::new();
    for path in [NATIVE_CONFIG, BACKUP_CONFIG] {
        if let Some(text) = config_text(&boot, path)? {
            let cfg = validate_toml(&boot, &text, mode)?;
            for entry in cfg.entries {
                for path in std::iter::once(entry.kernel).chain(entry.initrds) {
                    if let Some(name) = path[1..].split('/').next() {
                        retained.insert(name.to_ascii_lowercase());
                    }
                }
            }
        }
    }
    for entry in fs::read_dir(&boot).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !managed_generation(&name) || retained.contains(&name.to_ascii_lowercase()) {
            continue;
        }
        if !entry.file_type().map_err(|e| e.to_string())?.is_dir() {
            return Err("unsafe stale boot generation".into());
        }
        let files: Vec<_> = fs::read_dir(entry.path())
            .map_err(|e| e.to_string())?
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(|e| e.to_string())?;
        for file in &files {
            let n = file.file_name();
            let n = n.to_string_lossy();
            if !managed_temporary(&n)
                && !["kernel-", "initrd-", "microcode-"].iter().any(|p| {
                    n.strip_prefix(p)
                        .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
                })
            {
                return Err("unexpected generation file; manual recovery required".into());
            }
            validate_planned_file(&file.path()).map_err(|e| e.to_string())?;
        }
        for file in files {
            fs::remove_file(file.path()).map_err(|e| e.to_string())?;
        }
        fs::remove_dir(entry.path()).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        command::{CommandOutput, MockRunner},
        test_support::Scratch,
    };
    fn kernel(d: &Scratch, path: &str, label: &str) {
        let mut bytes = vec![0u8; 4608];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[60..64].copy_from_slice(&64u32.to_le_bytes());
        bytes[64..70].copy_from_slice(b"PE\0\0\x64\x86");
        bytes[70..72].copy_from_slice(&1u16.to_le_bytes());
        bytes[84..86].copy_from_slice(&240u16.to_le_bytes());
        bytes[86..88].copy_from_slice(&2u16.to_le_bytes());
        bytes[88..90].copy_from_slice(&0x20bu16.to_le_bytes());
        bytes[104..108].copy_from_slice(&4096u32.to_le_bytes());
        bytes[132] = 1;
        bytes[144..148].copy_from_slice(&8192u32.to_le_bytes());
        bytes[148..152].copy_from_slice(&4096u32.to_le_bytes());
        bytes[156] = 10;
        bytes[340..344].copy_from_slice(&4096u32.to_le_bytes());
        bytes[344..348].copy_from_slice(&512u32.to_le_bytes());
        bytes[348..352].copy_from_slice(&4096u32.to_le_bytes());
        bytes[364..368].copy_from_slice(&0x2000_0000u32.to_le_bytes());
        bytes[0x1f1] = 7;
        bytes[0x1f4..0x1f8].copy_from_slice(&32u32.to_le_bytes());
        bytes[0x1fe..0x200].copy_from_slice(&[0x55, 0xaa]);
        bytes[0x200..0x202].copy_from_slice(&[0xeb, 0x6a]);
        bytes[0x202..0x206].copy_from_slice(b"HdrS");
        bytes[0x206..0x208].copy_from_slice(&0x20cu16.to_le_bytes());
        bytes[0x20e..0x210].copy_from_slice(&0x100u16.to_le_bytes());
        bytes[0x211] = 1;
        bytes[0x22c..0x230].copy_from_slice(&0x37ff_ffffu32.to_le_bytes());
        bytes[0x230..0x234].copy_from_slice(&0x20_0000u32.to_le_bytes());
        bytes[0x234] = 1;
        bytes[0x236] = 1;
        bytes[0x238..0x23c].copy_from_slice(&2047u32.to_le_bytes());
        bytes[0x248..0x24c].copy_from_slice(&64u32.to_le_bytes());
        bytes[0x24c..0x250].copy_from_slice(&128u32.to_le_bytes());
        bytes[0x258..0x260].copy_from_slice(&0x100_0000u64.to_le_bytes());
        bytes[0x260..0x264].copy_from_slice(&0x20_0000u32.to_le_bytes());
        bytes[0x300..0x30b].copy_from_slice(b"6.1-fixture");
        bytes.extend_from_slice(label.as_bytes());
        let path = d.0.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    fn generation_fixture() -> Scratch {
        let d = Scratch::new("boot-refine");
        kernel(&d, "boot/vmlinuz-linux", "kernel");
        kernel(&d, "boot/rustaller-1-1/kernel-0", "kernel");
        kernel(&d, "boot/EFI/BOOT/BOOTX64.EFI", "loader");
        d.write("boot/initramfs-linux.img", "initramfs");
        d.write("boot/rustaller-1-1/initrd-0", "initramfs");
        fixture_modules(&d, "6.1-fixture");
        d.write(
            "etc/rustaller/boot-state",
            "RUSTALLER-BOOT-1-EFI\n1234-abcd\nbtrfs\nabcd-5678\n",
        );
        let entry = rustaller_boot_core::Entry {
            name: "current".into(),
            version: Some("linux".into()),
            kernel: "/rustaller-1-1/kernel-0".into(),
            initrds: vec!["/rustaller-1-1/initrd-0".into()],
        };
        d.write(
            "boot/rustaller/boot.toml",
            &rustaller_boot_core::create("UUID=1234-abcd", "btrfs", &[entry]).unwrap(),
        );
        d
    }
    fn fixture_modules(d: &Scratch, release: &str) {
        d.write(
            &format!("usr/lib/modules/{release}/modules.dep"),
            "kernel/test.ko:\n",
        );
        d.write(
            &format!("usr/lib/modules/{release}/modules.builtin"),
            "kernel/builtin.ko\n",
        );
    }

    fn fixture_kernel_release(d: &Scratch, release: &str) {
        let path = d.0.join("boot/vmlinuz-linux");
        let mut bytes = fs::read(&path).unwrap();
        bytes[0x300..0x380].fill(0);
        bytes[0x300..0x300 + release.len()].copy_from_slice(release.as_bytes());
        fs::write(path, bytes).unwrap();
        fixture_modules(d, release);
    }
    fn mount_runner(d: &Scratch, free: u64) -> MockRunner {
        mount_runner_with(d, free, [])
    }
    fn mount_runner_with(
        d: &Scratch,
        free: u64,
        outputs: impl IntoIterator<Item = CommandOutput>,
    ) -> MockRunner {
        let mut sector = vec![0; 512];
        sector[510..].copy_from_slice(&[0x55, 0xaa]);
        sector[36] = 8;
        sector[44] = 2;
        sector[67..71].copy_from_slice(&0xabcd5678u32.to_le_bytes());
        MockRunner::new([
            CommandOutput::new(Some(0),format!("vfat {} abcd-5678 / /dev/vda1\n",d.0.join("boot").display()).into_bytes(),vec![]),
            CommandOutput::new(Some(0),sector,vec![]),
            CommandOutput::new(Some(0),format!("Filesystem 1024-blocks Used Available Capacity Mounted\n/dev/vda1 524288 100 {free} 1% /boot\n").into_bytes(),vec![]),
        ].into_iter().chain(outputs))
    }
    fn config(d: &Scratch) -> rustaller_boot_core::Config {
        rustaller_boot_core::Config::parse(&d.read("boot/rustaller/boot.toml")).unwrap()
    }
    #[test]
    fn package_removal_keeps_older_supported_fallback_instead_of_just_replaced_kernel() {
        let d = generation_fixture();
        d.write("boot/initramfs-linux.img", "second initramfs");
        fixture_kernel_release(&d, "6.2-fixture");
        refresh(&mut mount_runner(&d, 500000), &d.0).unwrap();
        let supported = config(&d).entry("previous").unwrap().clone();

        fs::remove_dir_all(d.0.join("usr/lib/modules/6.2-fixture")).unwrap();
        d.write("boot/initramfs-linux.img", "third initramfs");
        fixture_kernel_release(&d, "6.3-fixture");
        refresh(&mut mount_runner(&d, 500000), &d.0).unwrap();
        assert_eq!(config(&d).entry("previous"), Some(&supported));
        let backup =
            rustaller_boot_core::Config::parse(&d.read("boot/rustaller/boot.toml.previous"))
                .unwrap();
        assert_eq!(backup.default_entry().kernel, supported.kernel);
        verify(&d.0).unwrap();

        fs::remove_dir_all(d.0.join("usr/lib/modules/6.1-fixture")).unwrap();
        assert!(verify(&d.0).is_err());
        refresh(&mut mount_runner(&d, 500000), &d.0).unwrap();
        assert!(config(&d).entry("previous").is_none());
        verify(&d.0).unwrap();
    }

    #[test]
    fn checksum_detects_same_length_generation_damage() {
        let d = generation_fixture();
        refresh(&mut mount_runner(&d, 500000), &d.0).unwrap();
        let initrd = config(&d).default_entry().initrds[0].clone();
        fs::write(d.0.join("boot").join(&initrd[1..]), "damaged!!").unwrap();
        let error = verify(&d.0).unwrap_err();
        assert!(error.contains("checksum changed"), "{error}");
    }
    #[test]
    fn recorded_driver_policy_checks_the_staged_initramfs_before_publication() {
        let d = generation_fixture();
        d.write(
            "etc/rustaller/boot-drivers",
            "RUSTALLER-BOOT-DRIVERS-1\nArch\ntest\nvfat\n",
        );
        d.write(
            "usr/lib/modules/6.1-fixture/modules.builtin",
            "kernel/vfat.ko\n",
        );
        d.write(
            "usr/lib/modules/6.1-fixture/kernel/test.ko",
            "module payload",
        );
        d.write("boot/initramfs-linux.img", "regenerated initramfs");
        let active = d.read("boot/rustaller/boot.toml");
        let mut runner =
            mount_runner_with(&d, 500000, [CommandOutput::new(Some(0), vec![], vec![])]);
        let error = refresh(&mut runner, &d.0).unwrap_err();
        assert!(error.contains("lacks boot-critical module test"), "{error}");
        let inspected = runner.calls().last().unwrap();
        assert!(
            inspected
                .args
                .last()
                .unwrap()
                .to_string_lossy()
                .contains("/boot/rustaller-")
        );
        assert_eq!(d.read("boot/rustaller/boot.toml"), active);

        let modules = b"usr/lib/modules/6.1-fixture/kernel/test.ko\n".to_vec();
        let mut runner =
            mount_runner_with(&d, 500000, [CommandOutput::new(Some(0), modules, vec![])]);
        refresh(&mut runner, &d.0).unwrap();
        assert_ne!(d.read("boot/rustaller/boot.toml"), active);
    }
    #[test]
    fn selected_family_stays_current_and_unrelated_updates_preserve_previous() {
        let d = generation_fixture();
        record_kernel_family(&d.0, "linux").unwrap();
        kernel(&d, "boot/vmlinuz-linux-zen", "zen");
        d.write("boot/initramfs-linux-zen.img", "zen-initrd");
        refresh(&mut mount_runner(&d, 500000), &d.0).unwrap();
        assert_eq!(
            config(&d).entry("current").unwrap().version.as_deref(),
            Some("linux")
        );
        assert!(config(&d).entry("previous").is_none());
        d.write("boot/initramfs-linux.img", "new-initrd");
        refresh(&mut mount_runner(&d, 500000), &d.0).unwrap();
        let selected = config(&d);
        let previous = selected.entry("previous").unwrap().clone();
        assert_eq!(previous.version.as_deref(), Some("linux"));
        assert_eq!(
            selected.entry("current").unwrap().kernel,
            previous.kernel,
            "unchanged kernel reused across initrd rebuild"
        );
        d.write("boot/initramfs-linux-zen.img", "updated-zen-initrd");
        refresh(&mut mount_runner(&d, 500000), &d.0).unwrap();
        assert_eq!(config(&d).entry("previous"), Some(&previous));
        fs::remove_file(d.0.join("boot/vmlinuz-linux")).unwrap();
        let before = d.read("boot/rustaller/boot.toml");
        assert!(refresh(&mut mount_runner(&d, 500000), &d.0).is_err());
        assert_eq!(d.read("boot/rustaller/boot.toml"), before);
    }
    #[test]
    fn refresh_pins_root_identity_retains_custom_policy_and_copies_only_changed_payloads() {
        let d = generation_fixture();
        record_kernel_family(&d.0, "linux").unwrap();
        let old = d.read("boot/rustaller/boot.toml");
        let edited = old
            .replace(
                "root = \"UUID=1234-abcd\"",
                "root = \"UUID=ffff-1111\" # keep root comment",
            )
            .replace("rootfstype = \"btrfs\"", "rootfstype = \"xfs\"")
            .replace(
                "default = \"current\"",
                "default = \"rescue\" # custom default",
            )
            .replace(
                "[linux]",
                "[linux]\ncmdline_override='root=/dev/user ro' # explicit full override",
            )
            + "\n[entries.rescue] # custom entry\nkernel='/rustaller-1-1/kernel-0'\ninitrds=['/rustaller-1-1/initrd-0'] # custom initrd\n";
        d.write("boot/rustaller/boot.toml", &edited);
        assert!(verify(&d.0).is_err());
        refresh(&mut mount_runner(&d, 1025), &d.0).unwrap();
        let new = d.read("boot/rustaller/boot.toml");
        let cfg = config(&d);
        assert_eq!(cfg.linux.root, "UUID=1234-abcd");
        assert_eq!(cfg.linux.rootfstype, "btrfs");
        assert_eq!(cfg.boot.default, "rescue");
        assert_eq!(cfg.cmdline().unwrap(), "root=/dev/user ro");
        for comment in [
            "# keep root comment",
            "# custom default",
            "# explicit full override",
            "# custom entry",
            "# custom initrd",
        ] {
            assert!(new.contains(comment), "{comment}");
        }
        assert_eq!(
            cfg.entry("current").unwrap().kernel,
            "/rustaller-1-1/kernel-0"
        );
        assert_eq!(
            fs::read_dir(d.0.join("boot"))
                .unwrap()
                .filter(|e| e
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("rustaller-"))
                .count(),
            1
        );
        verify(&d.0).unwrap();
    }
    #[test]
    fn family_matching_separates_debian_cloud_and_generic_and_rejects_unknown_pins() {
        assert!(family_matches("linux-image-amd64", "6.12.1-amd64"));
        assert!(!family_matches("linux-image-amd64", "6.12.1-cloud-amd64"));
        assert!(family_matches(
            "linux-image-cloud-amd64",
            "6.12.1-cloud-amd64"
        ));
        assert!(!family_matches("linux-image-cloud-amd64", "6.12.1-amd64"));
        assert!(family_matches(
            "sys-kernel/gentoo-kernel-bin",
            "6.18.64-p1-gentoo-dist-bin",
        ));
        assert!(!family_matches(
            "sys-kernel/gentoo-kernel-bin",
            "6.18.64-p1-gentoo-dist",
        ));
        let d = generation_fixture();
        assert!(record_kernel_family(&d.0, "linux-custom").is_err());
    }
    #[test]
    fn arch_server_pin_requires_the_native_server_kernel_and_initramfs_pair() {
        let d = generation_fixture();
        record_kernel_family(&d.0, "linux-cachyos-server").unwrap();
        kernel(&d, "boot/vmlinuz-linux-cachyos", "cachyos");
        d.write("boot/initramfs-linux-cachyos.img", "cachyos-initrd");
        let before = d.read("boot/rustaller/boot.toml");
        assert!(refresh(&mut mount_runner(&d, 500000), &d.0).is_err());
        assert_eq!(d.read("boot/rustaller/boot.toml"), before);
        kernel(&d, "boot/vmlinuz-linux-cachyos-server", "cachyos-server");
        assert!(refresh(&mut mount_runner(&d, 500000), &d.0).is_err());
        assert_eq!(d.read("boot/rustaller/boot.toml"), before);
        d.write(
            "boot/initramfs-linux-cachyos-server.img",
            "cachyos-server-initrd",
        );
        refresh(&mut mount_runner(&d, 500000), &d.0).unwrap();
        assert_eq!(
            config(&d).entry("current").unwrap().version.as_deref(),
            Some("linux-cachyos-server")
        );
    }
    #[test]
    fn partial_stream_copy_cannot_publish_over_an_existing_payload() {
        let d = crate::test_support::Scratch::new("boot-copy");
        d.write("source", "kernel bytes");
        let source = d.0.join("source");
        let destination = d.0.join("new/kernel");
        assert!(copy_generation(&source, &destination, 1).is_err());
        assert!(fs::metadata(&destination).unwrap().len() <= 2);
        assert!(
            copy_generation(&source, &destination, 12).is_err(),
            "create_new never overwrites a partial generation"
        );
        assert_eq!(d.read("source"), "kernel bytes");
    }
}
