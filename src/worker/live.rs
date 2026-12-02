use crate::command::{CommandInput, CommandRunner, CommandSpec, OutputMode};
use crate::fsutil::effective_uid;
use crate::model::{InstallPlan, PlanError, RamError, Target, validate_host_arch, validate_ram};
use crate::plan_file::{PlanFileError, PrivatePlanFile};
use crate::shared::resources::{MemorySnapshot, validate_live_memory};
use std::fmt;
use std::io;
use std::path::Path;

pub struct ValidatedLivePlan {
    plan: InstallPlan,
}

impl ValidatedLivePlan {
    pub fn plan(&self) -> &InstallPlan {
        &self.plan
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LivePreflightError {
    InvalidPlan(PlanError),
    NonAutomaticTarget(Target),
    RootRequired,
    UnsupportedArchitecture(String),
    InsufficientRam(RamError),
    RuntimeVersionMismatch {
        expected: String,
        found: String,
    },
    PlanFile(String),
    CommandStart {
        program: &'static str,
        error: String,
    },
    CommandFailed {
        program: &'static str,
        status: Option<i32>,
    },
    InvalidCommandOutput(&'static str),
    MemoryBudget(String),
}

impl fmt::Display for LivePreflightError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPlan(error) => write!(f, "Invalid install plan: {error}"),
            Self::NonAutomaticTarget(target) => {
                write!(f, "Alpine Live worker cannot install target {target}")
            }
            Self::RootRequired => f.write_str("Alpine Live installer must run as root"),
            Self::UnsupportedArchitecture(architecture) => write!(
                f,
                "Only Linux x86_64 targets are supported (reported: {architecture})"
            ),
            Self::InsufficientRam(error) => error.fmt(f),
            Self::RuntimeVersionMismatch { expected, found } => write!(
                f,
                "Installer resource version mismatch (expected {expected}, found {found})"
            ),
            Self::PlanFile(error) => write!(f, "Cannot read private install plan: {error}"),
            Self::CommandStart { program, error } => {
                write!(f, "Cannot start Live preflight command {program}: {error}")
            }
            Self::CommandFailed { program, status } => {
                write!(
                    f,
                    "Live preflight command {program} failed with status {status:?}"
                )
            }
            Self::InvalidCommandOutput(program) => {
                write!(
                    f,
                    "Invalid text output from Live preflight command {program}"
                )
            }
            Self::MemoryBudget(error) => f.write_str(error),
        }
    }
}

impl std::error::Error for LivePreflightError {}

impl From<PlanFileError> for LivePreflightError {
    fn from(error: PlanFileError) -> Self {
        Self::PlanFile(error.to_string())
    }
}

pub fn load_and_validate_plan<R: CommandRunner>(
    runner: &mut R,
    plan_path: &Path,
    runtime_version: &str,
) -> Result<ValidatedLivePlan, LivePreflightError> {
    load_and_validate_plan_with_uid(runner, plan_path, runtime_version, effective_uid())
}

pub fn load_and_validate_plan_with_uid<R: CommandRunner>(
    runner: &mut R,
    plan_path: &Path,
    runtime_version: &str,
    effective_uid: u32,
) -> Result<ValidatedLivePlan, LivePreflightError> {
    if effective_uid != 0 {
        return Err(LivePreflightError::RootRequired);
    }
    let private_plan = PrivatePlanFile::open(plan_path)?;
    let plan = private_plan.read()?;
    plan.validate().map_err(LivePreflightError::InvalidPlan)?;
    if !plan.target.is_automatic() {
        return Err(LivePreflightError::NonAutomaticTarget(plan.target));
    }

    let architecture = run_text_command(runner, "uname", ["-m"], "live-preflight-arch")?;
    let architecture = architecture.trim();
    validate_host_arch(architecture)
        .map_err(|_| LivePreflightError::UnsupportedArchitecture(architecture.to_owned()))?;

    let memory = run_text_command(runner, "cat", ["/proc/meminfo"], "live-preflight-memory")?;
    let memory = MemorySnapshot::parse(&memory)
        .map_err(|error| LivePreflightError::MemoryBudget(error.to_string()))?;
    let plan = validate_live_plan_facts(plan, architecture, runtime_version, effective_uid)?;
    validate_live_memory(plan.plan(), memory, 0)
        .map_err(|error| LivePreflightError::MemoryBudget(error.to_string()))?;
    Ok(plan)
}

fn run_text_command<R, I, S>(
    runner: &mut R,
    program: &'static str,
    args: I,
    phase: &'static str,
) -> Result<String, LivePreflightError>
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
    let output = runner
        .run(&command)
        .map_err(|error| LivePreflightError::CommandStart {
            program,
            error: io::Error::to_string(&error),
        })?;
    if output.status != Some(0) {
        return Err(LivePreflightError::CommandFailed {
            program,
            status: output.status,
        });
    }
    String::from_utf8(output.stdout).map_err(|_| LivePreflightError::InvalidCommandOutput(program))
}

pub fn validate_live_plan(
    plan: InstallPlan,
    architecture: &str,
    memory_mb: u64,
    runtime_version: &str,
) -> Result<ValidatedLivePlan, LivePreflightError> {
    validate_live_plan_with_uid(
        plan,
        architecture,
        memory_mb,
        runtime_version,
        effective_uid(),
    )
}

pub fn validate_live_plan_with_uid(
    plan: InstallPlan,
    architecture: &str,
    memory_mb: u64,
    runtime_version: &str,
    effective_uid: u32,
) -> Result<ValidatedLivePlan, LivePreflightError> {
    let plan = validate_live_plan_facts(plan, architecture, runtime_version, effective_uid)?;
    validate_ram(plan.plan.target, memory_mb).map_err(LivePreflightError::InsufficientRam)?;
    Ok(plan)
}

pub(super) fn validate_live_plan_for_runtime(
    plan: InstallPlan,
    architecture: &str,
    runtime_version: &str,
) -> Result<ValidatedLivePlan, LivePreflightError> {
    validate_live_plan_facts(plan, architecture, runtime_version, effective_uid())
}

fn validate_live_plan_facts(
    plan: InstallPlan,
    architecture: &str,
    runtime_version: &str,
    effective_uid: u32,
) -> Result<ValidatedLivePlan, LivePreflightError> {
    plan.validate().map_err(LivePreflightError::InvalidPlan)?;
    if effective_uid != 0 {
        return Err(LivePreflightError::RootRequired);
    }
    if !plan.target.is_automatic() {
        return Err(LivePreflightError::NonAutomaticTarget(plan.target));
    }
    validate_host_arch(architecture)
        .map_err(|_| LivePreflightError::UnsupportedArchitecture(architecture.to_owned()))?;
    if runtime_version != crate::RUNTIME_VERSION {
        return Err(LivePreflightError::RuntimeVersionMismatch {
            expected: crate::RUNTIME_VERSION.to_owned(),
            found: runtime_version.to_owned(),
        });
    }
    Ok(ValidatedLivePlan { plan })
}
