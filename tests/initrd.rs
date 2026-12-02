mod support;
use rustaller::codec::decode_plan;
use rustaller::host::initrd::{
    InitrdError, inject_network_bootstrap, install_worker_and_plan, repack_initrd,
    stage_alpine_initrd, stage_dhcp_handoff, unpack_initrd,
};
use rustaller::model::{InstallPlan, Target};
use std::fs;
use std::os::unix::fs::PermissionsExt;

use crate::support::Scratch;

#[test]
fn dhcp_handoff_patches_the_diskless_switch_root_once() {
    let scratch = Scratch::new("initrd-live-dhcp-handoff");
    scratch.write(
        "init",
        "#!/bin/sh\n# setup bootchart for switch_root\nexec switch_root\n",
    );
    stage_dhcp_handoff(&scratch.0).unwrap();
    let patched = scratch.read("init");
    assert!(patched.contains("$sysroot/configs/live-leases/${lease##*/}.bootstrap"));
    assert!(patched.find("cp -p").unwrap() < patched.find("exec switch_root").unwrap());
    assert_eq!(
        stage_dhcp_handoff(&scratch.0),
        Err(InitrdError::AlreadyPatched)
    );
    assert_eq!(scratch.read("init"), patched);
}

fn automatic_plan() -> InstallPlan {
    let mut plan = InstallPlan::new(Target::Alpine);
    plan.ssh_keys.push(crate::support::PUBLIC_KEY.into());
    plan
}

fn worker_elf_header() -> Vec<u8> {
    let mut worker = vec![0; 64];
    worker[..4].copy_from_slice(b"\x7fELF");
    worker[4] = 2;
    worker[5] = 1;
    worker[6] = 1;
    worker[18..20].copy_from_slice(&[0x3e, 0]);
    worker
}

fn worker_bytes() -> Vec<u8> {
    let mut worker = worker_elf_header();
    worker.extend_from_slice(rustaller::RUNTIME_VERSION.as_bytes());
    worker
}

#[test]
fn unpacks_initrd_with_zcat_and_cpio_in_the_isolated_staging_directory() {
    let scratch = Scratch::new("initrd");
    let archive = scratch.0.join("source-initrd");
    let staging = scratch.0.join("stage");
    fs::write(&archive, b"compressed fixture").unwrap();
    let mut runner = rustaller::command::MockRunner::new([
        rustaller::command::CommandOutput::new(Some(0), Vec::new(), Vec::new()),
        rustaller::command::CommandOutput::new(Some(0), Vec::new(), Vec::new()),
    ]);
    unpack_initrd(&mut runner, &archive, &staging).unwrap();
    assert!(staging.is_dir());
    assert_eq!(
        fs::metadata(&staging).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(runner.calls()[0].program, "zcat");
    assert_eq!(runner.calls()[0].args, [archive.as_os_str()]);
    assert_eq!(runner.calls()[0].cwd.as_deref(), Some(staging.as_path()));
    assert_eq!(runner.calls()[1].program, "cpio");
    assert_eq!(runner.calls()[1].args, ["-idm"]);
    assert_eq!(runner.calls()[1].cwd.as_deref(), Some(staging.as_path()));
}

#[test]
fn initrd_unpack_reports_the_extractor_status() {
    let scratch = Scratch::new("initrd");
    let archive = scratch.0.join("source-initrd");
    let staging = scratch.0.join("stage");
    fs::write(&archive, b"compressed fixture").unwrap();
    let mut runner = rustaller::command::MockRunner::new([
        rustaller::command::CommandOutput::new(Some(141), Vec::new(), Vec::new()),
        rustaller::command::CommandOutput::new(Some(0), Vec::new(), Vec::new()),
    ]);
    assert_eq!(
        unpack_initrd(&mut runner, &archive, &staging),
        Err(InitrdError::CommandFailed {
            program: "zcat".into(),
            status: Some(141)
        })
    );
    assert!(!staging.exists());
}

#[test]
fn failed_unpack_removes_only_its_new_staging_directory() {
    let scratch = Scratch::new("initrd");
    let archive = scratch.0.join("source-initrd");
    let staging = scratch.0.join("stage");
    fs::write(&archive, b"compressed fixture").unwrap();
    let mut runner = rustaller::command::MockRunner::new([
        rustaller::command::CommandOutput::new(Some(0), Vec::new(), Vec::new()),
        rustaller::command::CommandOutput::new(Some(2), Vec::new(), b"bad archive".to_vec()),
    ]);
    assert!(unpack_initrd(&mut runner, &archive, &staging).is_err());
    assert!(!staging.exists());
}

#[test]
fn repacks_initrd_with_native_archive_tools_and_atomic_output() {
    let scratch = Scratch::new("initrd");
    let staging = scratch.0.join("stage");
    fs::create_dir(&staging).unwrap();
    let archive = scratch.0.join("repacked-initrd");
    let mut runner = rustaller::command::MockRunner::new([
        rustaller::command::CommandOutput::new(Some(0), b"./init\n".to_vec(), Vec::new()),
        rustaller::command::CommandOutput::new(Some(0), Vec::new(), Vec::new()),
        rustaller::command::CommandOutput::new(Some(0), b"gzip-output".to_vec(), Vec::new()),
    ]);
    repack_initrd(&mut runner, &staging, &archive).unwrap();
    assert_eq!(fs::read(&archive).unwrap(), b"gzip-output");
    assert_eq!(
        fs::metadata(&archive).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(runner.calls()[0].program, "find");
    assert_eq!(runner.calls()[0].args, ["."]);
    assert_eq!(runner.calls()[1].program, "cpio");
    assert_eq!(
        runner.calls()[1].args,
        ["--quiet", "-o", "-H", "newc", "-R", "0:0"]
    );
    assert_eq!(runner.calls()[2].program, "gzip");
    assert_eq!(runner.calls()[2].args, ["-1"]);
    assert!(
        runner
            .calls()
            .iter()
            .all(|call| call.cwd.as_deref() == Some(staging.as_path()))
    );
}

#[test]
fn failed_repack_preserves_the_previous_initrd_archive() {
    let scratch = Scratch::new("initrd");
    let staging = scratch.0.join("stage");
    fs::create_dir(&staging).unwrap();
    let archive = scratch.0.join("rustaller-initrd");
    fs::write(&archive, b"previous archive").unwrap();
    let mut runner = rustaller::command::MockRunner::new([
        rustaller::command::CommandOutput::new(Some(0), Vec::new(), Vec::new()),
        rustaller::command::CommandOutput::new(Some(1), Vec::new(), Vec::new()),
        rustaller::command::CommandOutput::new(Some(0), b"partial output".to_vec(), Vec::new()),
    ]);
    assert!(repack_initrd(&mut runner, &staging, &archive).is_err());
    assert_eq!(fs::read(&archive).unwrap(), b"previous archive");
}

#[test]
fn stages_network_hook_worker_and_private_plan_as_one_alpine_initrd_payload() {
    let scratch = Scratch::new("initrd");
    fs::write(
        scratch.0.join("init"),
        "#!/bin/sh\nconfigure_ip() {\n    setup_dhcp\n}\nexec switch_root\n",
    )
    .unwrap();
    let paths = stage_alpine_initrd(&scratch.0, &automatic_plan(), &worker_bytes()).unwrap();
    assert!(
        fs::read_to_string(scratch.0.join("init"))
            .unwrap()
            .contains("/rustaller-worker initrd-network && MAC_ADDRESS=1")
    );
    assert_eq!(fs::read(paths.worker).unwrap(), worker_bytes());
    assert!(paths.plan.is_file());
}

#[test]
fn invalid_init_script_prevents_any_payload_from_being_staged() {
    let scratch = Scratch::new("initrd");
    fs::write(scratch.0.join("init"), "no configure function\n").unwrap();
    assert!(matches!(
        stage_alpine_initrd(&scratch.0, &automatic_plan(), &worker_bytes()),
        Err(InitrdError::ConfigureIpAnchorNotUnique)
    ));
    assert!(!scratch.0.join("rustaller-worker").exists());
    assert!(!scratch.0.join("configs/install.plan").exists());
}

#[test]
fn initrd_payload_installs_matching_worker_and_private_versioned_plan() {
    let scratch = Scratch::new("initrd");
    let paths = install_worker_and_plan(&scratch.0, &automatic_plan(), &worker_bytes()).unwrap();
    assert_eq!(paths.worker, scratch.0.join("rustaller-worker"));
    assert_eq!(paths.plan, scratch.0.join("configs/install.plan"));
    assert_eq!(fs::read(&paths.worker).unwrap(), worker_bytes());
    assert_eq!(
        fs::metadata(&paths.worker).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&paths.plan).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let decoded = decode_plan(&fs::read(&paths.plan).unwrap()).unwrap();
    assert_eq!(decoded.target, Target::Alpine);
    assert_eq!(decoded.ssh_keys, [crate::support::PUBLIC_KEY]);
}

#[test]
fn initrd_payload_rejects_worker_version_mismatch_before_creating_any_files() {
    let scratch = Scratch::new("initrd");
    let error =
        install_worker_and_plan(&scratch.0, &automatic_plan(), &worker_elf_header()).unwrap_err();
    assert_eq!(error, InitrdError::WorkerVersionMismatch);
    assert!(!scratch.0.join("rustaller-worker").exists());
    assert!(!scratch.0.join("configs/install.plan").exists());
}

#[test]
fn initrd_payload_rejects_a_symlinked_configs_directory() {
    let scratch = Scratch::new("initrd");
    let outside = scratch.0.join("outside");
    let staging = scratch.0.join("staging");
    fs::create_dir(&outside).unwrap();
    fs::create_dir(&staging).unwrap();
    std::os::unix::fs::symlink(&outside, staging.join("configs")).unwrap();
    assert!(install_worker_and_plan(&staging, &automatic_plan(), &worker_bytes()).is_err());
    assert!(!outside.join("install.plan").exists());
    assert!(!staging.join("rustaller-worker").exists());
}

#[test]
fn initrd_payload_refuses_to_replace_an_existing_worker_file() {
    let scratch = Scratch::new("initrd");
    let worker = scratch.0.join("rustaller-worker");
    fs::write(&worker, b"preserve existing worker").unwrap();
    assert!(install_worker_and_plan(&scratch.0, &automatic_plan(), &worker_bytes()).is_err());
    assert_eq!(fs::read(&worker).unwrap(), b"preserve existing worker");
    assert!(!scratch.0.join("configs/install.plan").exists());
}

#[test]
fn alpine_init_network_hook_attempts_the_private_plan_once() {
    let source = "#!/bin/sh\nconfigure_ip() {\n    setup_dhcp\n}\nexec switch_root\n";
    assert_eq!(
        inject_network_bootstrap(source).unwrap(),
        concat!(
            "#!/bin/sh\n",
            "configure_ip() {\n",
            "        # BEGIN RUSTALLER initrd network worker\n",
            "        [ -z \"$RUSTALLER_NETWORK_ATTEMPTED\" ] || return\n",
            "        RUSTALLER_NETWORK_ATTEMPTED=1\n",
            "        depmod\n",
            "        [ -d /sys/module/ipv6 ] || modprobe ipv6\n",
            "        /rustaller-worker initrd-network && MAC_ADDRESS=1\n",
            "        return\n",
            "        # END RUSTALLER initrd network worker\n",
            "    setup_dhcp\n",
            "}\n",
            "exec switch_root\n"
        )
    );
}

#[test]
fn alpine_init_patch_fails_closed_if_anchor_is_missing_ambiguous_or_already_patched() {
    assert!(matches!(
        inject_network_bootstrap("echo no network function\n"),
        Err(InitrdError::ConfigureIpAnchorNotUnique)
    ));
    assert!(matches!(
        inject_network_bootstrap("configure_ip() {\n}\nconfigure_ip() {\n}\n"),
        Err(InitrdError::ConfigureIpAnchorNotUnique)
    ));
    let patched = inject_network_bootstrap("configure_ip() {\n}\n").unwrap();
    assert!(matches!(
        inject_network_bootstrap(&patched),
        Err(InitrdError::AlreadyPatched)
    ));
}
