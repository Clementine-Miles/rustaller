use std::collections::{BTreeMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_DEADLINE: Duration = Duration::from_secs(30 * 60);
const DEFAULT_CAPTURE_LIMIT: usize = 4 * 1024 * 1024;
const CHECK_INTERVAL: Duration = Duration::from_millis(10);
const CANCEL_INTERVAL: Duration = Duration::from_millis(100);
const TERMINATION_GRACE: Duration = Duration::from_millis(500);

/// Common native Live defaults. Callers retain distro-specific environment,
/// errors and retries.
pub(crate) fn live_command<I, S>(program: &str, args: I, phase: &str) -> CommandSpec
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    CommandSpec::new(program, args)
        .phase(phase)
        .cwd("/")
        .stdin(CommandInput::Null)
        .stdout_mode(OutputMode::Stream)
        .stderr_mode(OutputMode::Stream)
}

/// Target adapters share tool lookup and offline service policy; each adapter
/// still selects its own locale and package-manager environment.
pub(crate) fn target_command<I, S>(program: &str, args: I, phase: &str) -> CommandSpec
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    live_command(program, args, phase)
        .env(
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        )
        .env("SYSTEMD_OFFLINE", "1")
}

#[derive(Clone, Eq, PartialEq)]
pub enum CommandInput {
    Inherit,
    Null,
    Bytes(Vec<u8>),
}

impl std::fmt::Debug for CommandInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Inherit => f.write_str("Inherit"),
            Self::Null => f.write_str("Null"),
            Self::Bytes(bytes) => write!(f, "Bytes([REDACTED; {} bytes])", bytes.len()),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputMode {
    /// Inherit the parent's descriptor, including its terminal properties.
    Stream,
    Capture,
    Discard,
}

/// A cheap cancellation check that can be shared across commands and
/// pipelines. Return true if the operation should stop.
#[derive(Clone)]
pub struct Cancellation(Arc<dyn Fn() -> io::Result<bool> + Send + Sync>);

impl Cancellation {
    pub fn new(check: impl Fn() -> io::Result<bool> + Send + Sync + 'static) -> Self {
        Self(Arc::new(check))
    }

    fn check(&self) -> io::Result<()> {
        if (self.0)()? {
            return Err(ExecutionFailure::Cancelled.into());
        }
        Ok(())
    }
}

impl PartialEq for Cancellation {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for Cancellation {}

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static INTERRUPT_SCOPE: Mutex<()> = Mutex::new(());

/// Convert worker interrupts to a cancellation request while an install is
/// active. The handler only records a flag, leaving termination and cleanup
/// to the normal install flow.
pub(crate) struct CommandInterrupts {
    previous_term: libc::sigaction,
    previous_int: libc::sigaction,
    _scope: MutexGuard<'static, ()>,
}

extern "C" fn record_interrupt(_: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

impl CommandInterrupts {
    pub(crate) fn install() -> io::Result<Self> {
        let scope = INTERRUPT_SCOPE
            .try_lock()
            .map_err(|_| io::Error::other("command interrupt handler is already active"))?;
        INTERRUPTED.store(false, Ordering::Relaxed);
        // SAFETY: sigaction accepts initialized storage, and the installed
        // handler only writes a lock-free atomic flag.
        let (previous_term, previous_int) = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = record_interrupt as *const () as libc::sighandler_t;
            action.sa_flags = libc::SA_RESTART;
            libc::sigemptyset(&mut action.sa_mask);
            let mut previous_term = std::mem::zeroed();
            let mut previous_int = std::mem::zeroed();
            if libc::sigaction(libc::SIGTERM, &action, &mut previous_term) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::sigaction(libc::SIGINT, &action, &mut previous_int) != 0 {
                let error = io::Error::last_os_error();
                libc::sigaction(libc::SIGTERM, &previous_term, std::ptr::null_mut());
                return Err(error);
            }
            (previous_term, previous_int)
        };
        Ok(Self {
            previous_term,
            previous_int,
            _scope: scope,
        })
    }

    pub(crate) fn requested(&self) -> bool {
        INTERRUPTED.load(Ordering::Relaxed)
    }

    pub(crate) fn cancellation(&self) -> Cancellation {
        Cancellation::new(|| Ok(INTERRUPTED.load(Ordering::Relaxed)))
    }
}

impl Drop for CommandInterrupts {
    fn drop(&mut self) {
        // SAFETY: these are the dispositions captured for the same signals.
        unsafe {
            libc::sigaction(libc::SIGINT, &self.previous_int, std::ptr::null_mut());
            libc::sigaction(libc::SIGTERM, &self.previous_term, std::ptr::null_mut());
        }
    }
}

#[derive(Clone)]
struct FileOutput(Arc<File>);

impl PartialEq for FileOutput {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for FileOutput {}

#[derive(Clone, Eq, PartialEq)]
pub struct CommandSpec {
    pub phase: String,
    pub program: OsString,
    pub args: Vec<OsString>,
    pub cwd: Option<PathBuf>,
    pub env: BTreeMap<OsString, OsString>,
    pub stdin: CommandInput,
    pub stdout_mode: OutputMode,
    pub stderr_mode: OutputMode,
    // Only the target swapfile allocator can grant this exact mkswap invocation.
    target_swapfile: Option<PathBuf>,
    inspection_limits: bool,
    deadline: Duration,
    idle_timeout: Option<Duration>,
    capture_limit: usize,
    cancellation: Vec<Cancellation>,
    stdout_file: Option<FileOutput>,
    foreground_terminal: bool,
}

impl CommandSpec {
    pub fn new<I, S>(program: impl AsRef<OsStr>, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Self {
            phase: String::new(),
            program: program.as_ref().to_owned(),
            args: args
                .into_iter()
                .map(|arg| arg.as_ref().to_owned())
                .collect(),
            cwd: None,
            env: BTreeMap::new(),
            stdin: CommandInput::Inherit,
            stdout_mode: OutputMode::Stream,
            stderr_mode: OutputMode::Stream,
            target_swapfile: None,
            inspection_limits: false,
            deadline: DEFAULT_DEADLINE,
            idle_timeout: None,
            capture_limit: DEFAULT_CAPTURE_LIMIT,
            cancellation: Vec::new(),
            stdout_file: None,
            foreground_terminal: false,
        }
    }

    pub fn phase(mut self, phase: impl Into<String>) -> Self {
        self.phase = phase.into();
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.env
            .insert(key.as_ref().to_owned(), value.as_ref().to_owned());
        self
    }

    pub fn stdin(mut self, input: CommandInput) -> Self {
        self.stdin = input;
        self
    }

    pub fn stdout_mode(mut self, mode: OutputMode) -> Self {
        self.stdout_mode = mode;
        self.stdout_file = None;
        self
    }

    pub fn stderr_mode(mut self, mode: OutputMode) -> Self {
        self.stderr_mode = mode;
        self
    }

    pub fn deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline;
        self
    }

    /// Require activity on captured output or piped stdin within this period.
    /// Directly inherited terminal output is intentionally unobserved.
    pub fn idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = Some(timeout);
        self
    }

    /// Maximum combined bytes of captured stdout and stderr for an invocation.
    pub fn capture_limit(mut self, bytes: usize) -> Self {
        self.capture_limit = bytes;
        self
    }

    pub fn cancel_with(mut self, cancellation: &Cancellation) -> Self {
        self.cancellation.push(cancellation.clone());
        self
    }

    /// Stream stdout directly into an already opened regular file. The
    /// descriptor is duplicated so no pathname needs to be reopened.
    pub fn stdout_file(mut self, file: &File) -> io::Result<Self> {
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "command output requires a regular file",
            ));
        }
        self.stdout_file = Some(FileOutput(Arc::new(file.try_clone()?)));
        self.stdout_mode = OutputMode::Stream;
        Ok(self)
    }

    /// Keep a trusted interactive utility in the caller's foreground process
    /// group so it can prompt on /dev/tty. Only that child can be signaled.
    pub(crate) fn foreground_terminal(mut self) -> Self {
        self.foreground_terminal = true;
        self
    }

    /// Optional diagnostics must never inherit terminal input, stream private
    /// output, allocate unbounded buffers, or delay the installer indefinitely.
    pub fn inspection_limits(mut self) -> Self {
        self.inspection_limits = true;
        self.deadline = Duration::from_secs(2);
        self.idle_timeout = None;
        self.capture_limit = 64 * 1024;
        self.foreground_terminal = false;
        self.stdin = CommandInput::Null;
        self.stdout_mode = OutputMode::Capture;
        self.stdout_file = None;
        self.stderr_mode = OutputMode::Discard;
        self
    }

    pub(crate) fn format_target_swapfile(path: &std::path::Path) -> Self {
        let mut spec = Self::new("mkswap", [OsStr::new("--"), path.as_os_str()])
            .phase("target-swapfile-format")
            .cwd("/")
            .stdin(CommandInput::Null);
        spec.target_swapfile = Some(path.to_owned());
        spec
    }
}

impl std::fmt::Debug for CommandSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let env_keys: Vec<&OsStr> = self.env.keys().map(OsString::as_os_str).collect();
        f.debug_struct("CommandSpec")
            .field("phase", &self.phase)
            .field("program", &self.program)
            .field("args", &"[REDACTED]")
            .field("cwd", &self.cwd)
            .field("env_keys", &env_keys)
            .field("stdin", &self.stdin)
            .field("stdout_mode", &self.stdout_mode)
            .field("stderr_mode", &self.stderr_mode)
            .field("deadline", &self.deadline)
            .field("idle_timeout", &self.idle_timeout)
            .field("capture_limit", &self.capture_limit)
            .field("stdout_file", &self.stdout_file.is_some())
            .finish()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommandOutput {
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CommandOutput {
    pub fn new(status: Option<i32>, stdout: Vec<u8>, stderr: Vec<u8>) -> Self {
        Self {
            status,
            stdout,
            stderr,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PipelineOutput {
    pub statuses: Vec<Option<i32>>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

pub trait CommandRunner {
    fn run(&mut self, command: &CommandSpec) -> io::Result<CommandOutput>;
    fn run_pipeline(&mut self, commands: &[CommandSpec]) -> io::Result<PipelineOutput>;
}

/// Apply one lifecycle probe to all commands in a preparation phase.
pub(crate) struct CancellableRunner<'a, R> {
    runner: &'a mut R,
    cancellation: Cancellation,
}

impl<'a, R> CancellableRunner<'a, R> {
    pub(crate) fn new(runner: &'a mut R, cancellation: Cancellation) -> Self {
        Self {
            runner,
            cancellation,
        }
    }
}

impl<R: CommandRunner> CommandRunner for CancellableRunner<'_, R> {
    fn run(&mut self, command: &CommandSpec) -> io::Result<CommandOutput> {
        self.cancellation.check()?;
        self.runner
            .run(&command.clone().cancel_with(&self.cancellation))
    }

    fn run_pipeline(&mut self, commands: &[CommandSpec]) -> io::Result<PipelineOutput> {
        self.cancellation.check()?;
        let commands = commands
            .iter()
            .cloned()
            .map(|command| command.cancel_with(&self.cancellation))
            .collect::<Vec<_>>();
        self.runner.run_pipeline(&commands)
    }
}

/// Apply diagnostic limits even when reusing strict inventory collectors.
pub struct InspectionRunner<'a, R>(pub &'a mut R);

impl<R: CommandRunner> CommandRunner for InspectionRunner<'_, R> {
    fn run(&mut self, command: &CommandSpec) -> io::Result<CommandOutput> {
        self.0.run(&command.clone().inspection_limits())
    }
    fn run_pipeline(&mut self, _: &[CommandSpec]) -> io::Result<PipelineOutput> {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "inspection pipelines are unsupported",
        ))
    }
}

#[derive(Debug)]
pub enum CommandError {
    Start {
        program: OsString,
        error: io::Error,
    },
    Execution {
        program: OsString,
        error: io::Error,
    },
    Failed {
        program: OsString,
        status: Option<i32>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionFailure {
    Deadline,
    IdleTimeout,
    Cancelled,
    CaptureLimit { bytes: usize },
    CaptureAllocation,
}

impl std::fmt::Display for ExecutionFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Deadline => f.write_str("execution deadline exceeded"),
            Self::IdleTimeout => f.write_str("command I/O idle timeout exceeded"),
            Self::Cancelled => f.write_str("operation cancelled"),
            Self::CaptureLimit { bytes } => write!(f, "captured output exceeds {bytes} bytes"),
            Self::CaptureAllocation => f.write_str("not enough memory to capture command output"),
        }
    }
}

impl std::error::Error for ExecutionFailure {}

impl From<ExecutionFailure> for io::Error {
    fn from(failure: ExecutionFailure) -> Self {
        let kind = match failure {
            ExecutionFailure::Deadline | ExecutionFailure::IdleTimeout => io::ErrorKind::TimedOut,
            ExecutionFailure::Cancelled => io::ErrorKind::Interrupted,
            ExecutionFailure::CaptureLimit { .. } => io::ErrorKind::InvalidData,
            ExecutionFailure::CaptureAllocation => io::ErrorKind::OutOfMemory,
        };
        Self::new(kind, failure)
    }
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Start { program, error } => {
                write!(
                    f,
                    "Cannot start command {}: {error}",
                    program.to_string_lossy()
                )
            }
            Self::Execution { program, error } => {
                write!(f, "Command {}: {error}", program.to_string_lossy())
            }
            Self::Failed { program, status } => write!(
                f,
                "Command {} failed with status {status:?}",
                program.to_string_lossy()
            ),
        }
    }
}

impl std::error::Error for CommandError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Start { error, .. } | Self::Execution { error, .. } => Some(error),
            Self::Failed { .. } => None,
        }
    }
}

/// Require exit zero without changing the command's arguments or I/O policy.
pub fn run_checked<R: CommandRunner>(
    runner: &mut R,
    command: &CommandSpec,
) -> Result<(), CommandError> {
    checked_output(runner, command).map(|_| ())
}

/// Require every stage of a connected pipeline to exit successfully.
pub fn run_pipeline_checked<R: CommandRunner>(
    runner: &mut R,
    commands: &[CommandSpec],
) -> Result<PipelineOutput, CommandError> {
    let pipeline = OsString::from("pipeline");
    let invalid = |reason| CommandError::Execution {
        program: pipeline.clone(),
        error: io::Error::new(io::ErrorKind::InvalidData, reason),
    };
    if commands.is_empty() {
        return Err(invalid("no commands supplied"));
    }
    let output = runner
        .run_pipeline(commands)
        .map_err(|error| command_io_error(pipeline.clone(), error))?;
    if output.statuses.len() != commands.len() {
        return Err(invalid("incomplete pipeline status"));
    }
    if let Some((spec, &status)) = commands
        .iter()
        .zip(&output.statuses)
        .find(|(_, status)| **status != Some(0))
    {
        return Err(CommandError::Failed {
            program: spec.program.clone(),
            status,
        });
    }
    Ok(output)
}

/// Capture stdout after a successful command. Stderr, stdin, environment and
/// working directory retain the caller's policy; decoding and bounds belong to
/// the domain that consumes the bytes.
pub(crate) fn capture_checked<R: CommandRunner>(
    runner: &mut R,
    command: &CommandSpec,
) -> Result<Vec<u8>, CommandError> {
    checked_output(runner, &command.clone().stdout_mode(OutputMode::Capture))
        .map(|output| output.stdout)
}

fn checked_output<R: CommandRunner>(
    runner: &mut R,
    command: &CommandSpec,
) -> Result<CommandOutput, CommandError> {
    let output = runner
        .run(command)
        .map_err(|error| command_io_error(command.program.clone(), error))?;
    if output.status == Some(0) {
        Ok(output)
    } else {
        Err(CommandError::Failed {
            program: command.program.clone(),
            status: output.status,
        })
    }
}

fn command_io_error(program: OsString, error: io::Error) -> CommandError {
    if error
        .get_ref()
        .is_some_and(|error| error.is::<ExecutionFailure>())
    {
        CommandError::Execution { program, error }
    } else {
        CommandError::Start { program, error }
    }
}

/// Preserve the Shell retry wrapper's spawn-error statuses.
pub(crate) fn shell_attempt<R: CommandRunner>(
    runner: &mut R,
    command: &CommandSpec,
) -> io::Result<CommandOutput> {
    match runner.run(command) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            Ok(CommandOutput::new(Some(126), Vec::new(), Vec::new()))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Ok(CommandOutput::new(Some(127), Vec::new(), Vec::new()))
        }
        result => result,
    }
}

/// Guard source/Live swap state; only the allocator's exact inactive-file
/// mkswap invocation has a private permit. swapon/swapoff remain forbidden.
pub struct SwapSafeRunner<R> {
    inner: R,
}

impl<R> SwapSafeRunner<R> {
    pub fn new(inner: R) -> Self {
        Self { inner }
    }

    pub fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: CommandRunner> CommandRunner for SwapSafeRunner<R> {
    fn run(&mut self, command: &CommandSpec) -> io::Result<CommandOutput> {
        reject_swap_mutation(command)?;
        self.inner.run(command)
    }

    fn run_pipeline(&mut self, commands: &[CommandSpec]) -> io::Result<PipelineOutput> {
        for command in commands {
            reject_swap_mutation(command)?;
        }
        self.inner.run_pipeline(commands)
    }
}

fn reject_swap_mutation(command: &CommandSpec) -> io::Result<()> {
    if let Some(path) = &command.target_swapfile
        && command.program == "mkswap"
        && command.args == [OsString::from("--"), path.as_os_str().to_owned()]
        && command.phase == "target-swapfile-format"
    {
        return Ok(());
    }
    let forbidden = ["swapon", "swapoff", "mkswap"];
    let candidates = std::iter::once(command.program.as_os_str())
        .chain(command.args.iter().map(OsString::as_os_str));
    if candidates.into_iter().any(|candidate| {
        let candidate = candidate.to_string_lossy();
        let basename = candidate.rsplit('/').next().unwrap_or(&candidate);
        forbidden.contains(&basename)
    }) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "swap mutation is forbidden in installer phase {}",
                command.phase
            ),
        ));
    }
    Ok(())
}

#[derive(Default)]
pub struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn run(&mut self, spec: &CommandSpec) -> io::Result<CommandOutput> {
        let output = run_processes(std::slice::from_ref(spec))?;
        Ok(CommandOutput::new(
            output.statuses[0],
            output.stdout,
            output.stderr,
        ))
    }

    fn run_pipeline(&mut self, specs: &[CommandSpec]) -> io::Result<PipelineOutput> {
        if specs
            .iter()
            .any(|spec| spec.inspection_limits || spec.foreground_terminal)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "inspection and foreground commands cannot run in a pipeline",
            ));
        }
        run_processes(specs)
    }
}

fn run_processes(specs: &[CommandSpec]) -> io::Result<PipelineOutput> {
    let first = specs.first().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot run an empty process pipeline",
        )
    })?;
    let last = specs.last().expect("nonempty pipeline");
    if specs[..specs.len() - 1]
        .iter()
        .any(|spec| spec.stdout_file.is_some())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "only the final pipeline stage can write to a file",
        ));
    }

    let deadline = specs.iter().map(|spec| spec.deadline).min().unwrap();
    let idle_timeout = specs.iter().filter_map(|spec| spec.idle_timeout).min();
    let capture_limit = specs.iter().map(|spec| spec.capture_limit).min().unwrap();
    let cancellation = specs
        .iter()
        .flat_map(|spec| &spec.cancellation)
        .collect::<Vec<_>>();
    check_cancellation(&cancellation)?;
    let input = match &first.stdin {
        CommandInput::Bytes(bytes) => bytes.as_slice(),
        CommandInput::Inherit | CommandInput::Null => &[],
    };
    if idle_timeout.is_some()
        && input.is_empty()
        && last.stdout_mode != OutputMode::Capture
        && specs
            .iter()
            .all(|spec| spec.stderr_mode != OutputMode::Capture)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "command idle timeout requires captured output or piped input",
        ));
    }

    let started = Instant::now();
    let mut processes = Processes::default();
    let mut previous_stdout: Option<ChildStdout> = None;
    let mut stdin = None;
    let mut stdout = Capture::default();
    let mut stderr = Vec::with_capacity(specs.len());
    for (index, spec) in specs.iter().enumerate() {
        let is_last = index + 1 == specs.len();
        let mut command = Command::new(&spec.program);
        command.args(&spec.args).envs(&spec.env);
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        command.stdin(if index == 0 {
            match first.stdin {
                CommandInput::Inherit => Stdio::inherit(),
                CommandInput::Null => Stdio::null(),
                CommandInput::Bytes(_) => Stdio::piped(),
            }
        } else {
            Stdio::from(
                previous_stdout
                    .take()
                    .ok_or_else(|| io::Error::other("pipeline stdout was not connected"))?,
            )
        });
        command.stdout(if !is_last {
            Stdio::piped()
        } else if let Some(file) = &spec.stdout_file {
            Stdio::from(file.0.try_clone()?)
        } else {
            to_stdio(spec.stdout_mode)
        });
        command.stderr(to_stdio(spec.stderr_mode));

        let grouped = !spec.foreground_terminal;
        if grouped {
            // Give each stage a private group. A fast first stage can exit
            // before later stages spawn, so they cannot share its group.
            command.process_group(0);
        }
        let child = command.spawn()?;
        let child = processes.push(child, grouped);
        if index == 0 {
            stdin = child.stdin.take();
            if let Some(pipe) = &stdin {
                set_nonblocking(pipe)?;
            }
        }
        if is_last {
            stdout = Capture::new(child.stdout.take())?;
        } else {
            previous_stdout = child.stdout.take();
        }
        stderr.push(Capture::new(child.stderr.take())?);
    }

    let mut input = input;
    let mut capture = CaptureBudget {
        remaining: capture_limit,
        limit: capture_limit,
    };
    let mut last_activity = started;
    let mut last_cancel_check = started;
    loop {
        let now = Instant::now();
        if now.duration_since(last_cancel_check) >= CANCEL_INTERVAL {
            check_cancellation(&cancellation)?;
            last_cancel_check = now;
        }
        if now.duration_since(started) >= deadline {
            return Err(ExecutionFailure::Deadline.into());
        }

        let mut progress = feed_stdin(&mut stdin, &mut input)?;
        progress |= drain_captures(&mut stdout, &mut stderr, &mut capture)?;
        if processes.all_exited()? {
            break;
        }
        if progress {
            last_activity = now;
        } else if idle_timeout.is_some_and(|limit| now.duration_since(last_activity) >= limit) {
            return Err(ExecutionFailure::IdleTimeout.into());
        } else {
            thread::sleep(CHECK_INTERVAL);
        }
    }

    while drain_captures(&mut stdout, &mut stderr, &mut capture)? {}
    let statuses = processes.reap_exited()?;
    let mut stderr = stderr.into_iter().map(|pipe| pipe.bytes);
    let mut errors = stderr.next().unwrap_or_default();
    for mut output in stderr {
        errors
            .try_reserve(output.len())
            .map_err(|_| ExecutionFailure::CaptureAllocation)?;
        errors.append(&mut output);
    }
    Ok(PipelineOutput {
        statuses,
        stdout: stdout.bytes,
        stderr: errors,
    })
}

fn to_stdio(mode: OutputMode) -> Stdio {
    match mode {
        // Preserve terminal detection and native streaming backpressure.
        OutputMode::Stream => Stdio::inherit(),
        OutputMode::Capture => Stdio::piped(),
        OutputMode::Discard => Stdio::null(),
    }
}

fn check_cancellation(checks: &[&Cancellation]) -> io::Result<()> {
    // A lifecycle runner attaches the same probe to each stage.
    for (index, check) in checks.iter().enumerate() {
        if !checks[..index].contains(check) {
            check.check()?;
        }
    }
    Ok(())
}

struct OwnedChild {
    child: Child,
    grouped: bool,
    exited: bool,
}

impl OwnedChild {
    fn signal(&mut self, signal: libc::c_int) {
        let pid = self.child.id() as libc::pid_t;
        let target = if self.grouped {
            -pid
        } else if self.exited {
            return;
        } else {
            pid
        };
        // SAFETY: the child PID is still reserved until we reap it.
        if unsafe { libc::kill(target, signal) } != 0 && signal == libc::SIGKILL {
            let _ = self.child.kill();
        }
    }
}

#[derive(Default)]
struct Processes(Vec<OwnedChild>);

impl Processes {
    fn push(&mut self, child: Child, grouped: bool) -> &mut Child {
        self.0.push(OwnedChild {
            child,
            grouped,
            exited: false,
        });
        &mut self.0.last_mut().expect("child was appended").child
    }

    fn all_exited(&mut self) -> io::Result<bool> {
        for process in &mut self.0 {
            if process.exited {
                continue;
            }
            // WNOWAIT preserves the group leader's PID until its group has
            // been signaled, preventing accidental signaling after PID reuse.
            // SAFETY: waitid initializes a valid siginfo_t on success.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    process.child.id(),
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if result != 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if error.raw_os_error() == Some(libc::ECHILD) {
                    // A caller reaped this child independently. Its numeric
                    // PID or process group can no longer be considered ours.
                    process.grouped = false;
                    process.exited = true;
                }
                return Err(error);
            }
            process.exited = unsafe { info.si_pid() } != 0;
            if process.exited {
                // An orphan in this group could hold a pipeline open even
                // while its next stage is still waiting for EOF.
                process.signal(libc::SIGKILL);
            }
        }
        Ok(self.0.iter().all(|process| process.exited))
    }

    fn signal(&mut self, signal: libc::c_int) {
        for process in &mut self.0 {
            process.signal(signal);
        }
    }

    fn reap_exited(&mut self) -> io::Result<Vec<Option<i32>>> {
        let mut statuses = Vec::with_capacity(self.0.len());
        let mut error = None;
        for mut process in self.0.drain(..) {
            match process.child.wait() {
                Ok(status) => statuses.push(status.code()),
                Err(failure) => {
                    error.get_or_insert(failure);
                }
            }
        }
        error.map_or(Ok(statuses), Err)
    }
}

impl Drop for Processes {
    fn drop(&mut self) {
        if self.0.is_empty() {
            return;
        }
        self.signal(libc::SIGTERM);
        thread::sleep(TERMINATION_GRACE);
        self.signal(libc::SIGKILL);
        let deadline = Instant::now() + TERMINATION_GRACE;
        while Instant::now() < deadline {
            if self.all_exited().unwrap_or(false) {
                let _ = self.reap_exited();
                return;
            }
            thread::sleep(CHECK_INTERVAL);
        }
        // A process blocked in uninterruptible kernel I/O may not respond
        // even to SIGKILL yet. Reap it when the kernel releases it without
        // extending the command deadline indefinitely.
        let children = std::mem::take(&mut self.0);
        let _ = thread::Builder::new()
            .name("rustaller-child-reaper".into())
            .spawn(move || {
                for mut process in children {
                    let _ = process.child.wait();
                }
            });
    }
}

fn set_nonblocking(pipe: &impl AsFd) -> io::Result<()> {
    let fd = pipe.as_fd().as_raw_fd();
    // SAFETY: fd refers to the installer side of a live pipe.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn feed_stdin(pipe: &mut Option<ChildStdin>, input: &mut &[u8]) -> io::Result<bool> {
    let Some(writer) = pipe.as_mut() else {
        return Ok(false);
    };
    if input.is_empty() {
        *pipe = None;
        return Ok(false);
    }
    match writer.write(input) {
        Ok(count) => {
            *input = &input[count..];
            if input.is_empty() {
                *pipe = None;
            }
            Ok(count != 0)
        }
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
            *pipe = None;
            Ok(false)
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

struct Capture<P> {
    pipe: Option<P>,
    bytes: Vec<u8>,
}

impl<P> Default for Capture<P> {
    fn default() -> Self {
        Self {
            pipe: None,
            bytes: Vec::new(),
        }
    }
}

struct CaptureBudget {
    remaining: usize,
    limit: usize,
}

impl<P: Read + AsFd> Capture<P> {
    fn new(pipe: Option<P>) -> io::Result<Self> {
        if let Some(pipe) = &pipe {
            set_nonblocking(pipe)?;
        }
        Ok(Self {
            pipe,
            bytes: Vec::new(),
        })
    }

    fn read(&mut self, budget: &mut CaptureBudget) -> io::Result<bool> {
        let Some(reader) = self.pipe.as_mut() else {
            return Ok(false);
        };
        let mut buffer = [0; 16 * 1024];
        match reader.read(&mut buffer) {
            Ok(0) => {
                self.pipe = None;
                Ok(false)
            }
            Ok(count) => {
                if count > budget.remaining {
                    return Err(ExecutionFailure::CaptureLimit {
                        bytes: budget.limit,
                    }
                    .into());
                }
                self.bytes
                    .try_reserve(count)
                    .map_err(|_| ExecutionFailure::CaptureAllocation)?;
                budget.remaining -= count;
                self.bytes.extend_from_slice(&buffer[..count]);
                Ok(true)
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
}

fn drain_captures(
    stdout: &mut Capture<ChildStdout>,
    stderr: &mut [Capture<ChildStderr>],
    capture: &mut CaptureBudget,
) -> io::Result<bool> {
    let mut progress = stdout.read(capture)?;
    for pipe in stderr {
        progress |= pipe.read(capture)?;
    }
    Ok(progress)
}

pub struct MockRunner {
    calls: Vec<CommandSpec>,
    responses: VecDeque<CommandOutput>,
}

impl MockRunner {
    pub fn new(outputs: impl IntoIterator<Item = CommandOutput>) -> Self {
        Self {
            calls: Vec::new(),
            responses: outputs.into_iter().collect(),
        }
    }

    pub fn empty() -> Self {
        Self::new([])
    }

    pub fn calls(&self) -> &[CommandSpec] {
        &self.calls
    }
}

impl CommandRunner for MockRunner {
    fn run(&mut self, command: &CommandSpec) -> io::Result<CommandOutput> {
        self.calls.push(command.clone());
        let mut output = self.responses.pop_front().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "no mock response configured for {}",
                    command.program.to_string_lossy()
                ),
            )
        })?;
        if let Some(file) = &command.stdout_file {
            (&*file.0).write_all(&output.stdout)?;
            output.stdout.clear();
        }
        Ok(output)
    }

    fn run_pipeline(&mut self, commands: &[CommandSpec]) -> io::Result<PipelineOutput> {
        let mut outputs = Vec::with_capacity(commands.len());
        for command in commands {
            self.calls.push(command.clone());
            let output = self.responses.pop_front().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "no mock response configured for {}",
                        command.program.to_string_lossy()
                    ),
                )
            })?;
            outputs.push(output);
        }
        let stdout = outputs
            .last_mut()
            .map_or_else(Vec::new, |output| std::mem::take(&mut output.stdout));
        let stdout = if let Some(file) = commands.last().and_then(|spec| spec.stdout_file.as_ref())
        {
            (&*file.0).write_all(&stdout)?;
            Vec::new()
        } else {
            stdout
        };
        let mut stderr = Vec::new();
        for output in &outputs {
            stderr.extend_from_slice(&output.stderr);
        }
        Ok(PipelineOutput {
            statuses: outputs.iter().map(|output| output.status).collect(),
            stdout,
            stderr,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_signal_interrupts_an_owned_command() {
        const FIXTURE: &str = "RUSTALLER_COMMAND_INTERRUPT_FIXTURE";
        if std::env::var_os(FIXTURE).is_some() {
            let interrupts = CommandInterrupts::install().unwrap();
            let cancellation = interrupts.cancellation();
            let signal = thread::spawn(|| {
                thread::sleep(Duration::from_millis(100));
                // SAFETY: the fixture signals only its own process, after installing the handler.
                assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGTERM) }, 0);
            });
            let error = SystemRunner
                .run(
                    &CommandSpec::new("sleep", ["30"])
                        .deadline(Duration::from_secs(4))
                        .cancel_with(&cancellation),
                )
                .unwrap_err();
            signal.join().unwrap();
            assert!(interrupts.requested());
            assert_eq!(
                error.get_ref().unwrap().downcast_ref(),
                Some(&ExecutionFailure::Cancelled)
            );
            return;
        }
        // The signal disposition is process-wide. Keep this fixture isolated
        // from the rest of the test harness.
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "command::tests::worker_signal_interrupts_an_owned_command",
            ])
            .env(FIXTURE, "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }
}
