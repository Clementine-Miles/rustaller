use crate::command::{CommandInput, CommandRunner, CommandSpec, OutputMode};
use crate::fsutil::replace_config as atomic_replace;
use crate::shared::configure::{validate_planned_file, validate_planned_parent, write_config};
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const LINK_DEADLINE: Duration = Duration::from_secs(15);
const LINK_SAMPLE_INTERVAL: Duration = Duration::from_millis(500);
const LINK_STABLE_FOR: Duration = Duration::from_secs(1);
const FIX_READY: &str = "run/rustaller-firstboot-network-ready";

#[derive(Debug)]
pub enum FirstbootError {
    Command(io::Error),
    CommandFailed {
        name: &'static str,
        status: Option<i32>,
    },
    LinkTimeout(String),
    WorkerVersionMismatch,
    Filesystem(io::Error),
}

impl fmt::Display for FirstbootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Command(error) => write!(f, "Firstboot command failed to start: {error}"),
            Self::CommandFailed { name, status } => {
                write!(f, "Firstboot command {name} failed with status {status:?}")
            }
            Self::LinkTimeout(reason) => {
                write!(f, "Timed out resolving Alpine interfaces: {reason}")
            }
            Self::WorkerVersionMismatch => {
                f.write_str("Refusing to install a worker with an incompatible runtime version")
            }
            Self::Filesystem(error) => write!(f, "Firstboot network configuration failed: {error}"),
        }
    }
}

impl std::error::Error for FirstbootError {}

impl From<io::Error> for FirstbootError {
    fn from(error: io::Error) -> Self {
        Self::Filesystem(error)
    }
}
impl From<crate::shared::configure::ConfigurationError> for FirstbootError {
    fn from(error: crate::shared::configure::ConfigurationError) -> Self {
        Self::Filesystem(io::Error::other(error))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Link {
    pub(crate) index: u32,
    pub(crate) name: String,
    pub(crate) up: bool,
    pub(crate) carrier: bool,
}

fn ip_links<R: CommandRunner>(runner: &mut R, timeout: Duration) -> Result<String, FirstbootError> {
    let command = CommandSpec::new("ip", ["-o", "link"])
        .phase("firstboot-nic-lookup")
        .inspection_limits()
        .deadline(timeout.min(Duration::from_secs(2)));
    let output = runner.run(&command).map_err(FirstbootError::Command)?;
    if output.status != Some(0) {
        return Err(FirstbootError::CommandFailed {
            name: "ip",
            status: output.status,
        });
    }
    String::from_utf8(output.stdout).map_err(|_| io::Error::other("invalid NIC inventory").into())
}

fn wait_for_stable_links<R: CommandRunner>(
    runner: &mut R,
    macs: &[String],
    deadline: Instant,
) -> Result<Vec<Link>, FirstbootError> {
    let mut stable_since = Instant::now();
    let mut previous: Vec<Link> = Vec::new();
    let mut reason = "no interface inventory was available".to_owned();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(FirstbootError::LinkTimeout(reason));
        }
        let links = ip_links(runner, remaining)?;
        let now = Instant::now();
        reason = match resolve_links(&links, macs) {
            Ok(current) => {
                if previous.len() != current.len()
                    || previous
                        .iter()
                        .zip(&current)
                        .any(|(old, new)| old.index != new.index || old.name != new.name)
                {
                    stable_since = now;
                } else if now <= deadline && now.duration_since(stable_since) >= LINK_STABLE_FOR {
                    return Ok(current);
                }
                previous = current;
                "planned interface identities are still changing".to_owned()
            }
            Err(error) => {
                previous.clear();
                error.to_string()
            }
        };
        if now >= deadline {
            return Err(FirstbootError::LinkTimeout(reason));
        }
        std::thread::sleep(LINK_SAMPLE_INTERVAL.min(deadline - now));
    }
}

pub fn run_firstboot<R: CommandRunner>(runner: &mut R, root: &Path) -> Result<(), FirstbootError> {
    let (path, input, macs) = read_network_configuration(root)?;
    let links = wait_for_stable_links(runner, &macs, Instant::now() + LINK_DEADLINE)?;
    for link in &links {
        if !link.up {
            eprintln!(
                "{} is administratively down; OpenRC networking will bring it up",
                link.name
            );
        } else if !link.carrier {
            eprintln!(
                "{} is up without carrier; OpenRC networking will configure it",
                link.name
            );
        }
    }
    publish_fixes(&path, &input, &macs, &links)?;
    crate::fsutil::atomic_replace(&root.join(FIX_READY), b"ready\n", 0o600)?;
    Ok(())
}

pub fn render_firstboot_service() -> &'static str {
    OPENRC_FIRSTBOOT_SERVICE
}

pub fn install_firstboot_service<R: CommandRunner>(
    runner: &mut R,
    root: &Path,
    worker_elf: &[u8],
) -> Result<(), FirstbootError> {
    if worker_elf.is_empty() {
        return Err(FirstbootError::Filesystem(io::Error::new(
            io::ErrorKind::InvalidData,
            "refusing to install an empty worker binary",
        )));
    }
    if !worker_elf
        .windows(crate::RUNTIME_VERSION.len())
        .any(|window| window == crate::RUNTIME_VERSION.as_bytes())
    {
        return Err(FirstbootError::WorkerVersionMismatch);
    }
    let worker = root.join("usr/local/bin/rustaller-worker");
    validate_planned_file(&worker)?;
    validate_planned_file(&root.join("etc/init.d/fix-eth-name"))?;
    write_config::<FirstbootError>(&worker, worker_elf, 0o755)?;

    write_config::<FirstbootError>(
        &root.join("etc/init.d/fix-eth-name"),
        render_firstboot_service().as_bytes(),
        0o755,
    )?;
    let command_args = [
        root.as_os_str().to_owned(),
        OsString::from("rc-update"),
        OsString::from("add"),
        OsString::from("fix-eth-name"),
        OsString::from("boot"),
    ];
    let command = CommandSpec::new("chroot", command_args)
        .phase("install-firstboot-service")
        .stdin(CommandInput::Null)
        .stdout_mode(OutputMode::Stream)
        .stderr_mode(OutputMode::Stream);
    let output = runner.run(&command).map_err(FirstbootError::Command)?;
    if output.status != Some(0) {
        return Err(FirstbootError::CommandFailed {
            name: "rc-update",
            status: output.status,
        });
    }

    Ok(())
}

pub fn cleanup_firstboot<R: CommandRunner>(
    runner: &mut R,
    root: &Path,
) -> Result<(), FirstbootError> {
    if !root.join(FIX_READY).is_file() {
        return Err(
            io::Error::other("first-boot network configuration has not been published").into(),
        );
    }
    let command = CommandSpec::new("rc-update", ["del", "fix-eth-name", "boot"])
        .phase("firstboot-cleanup-openrc")
        .inspection_limits();
    let output = runner.run(&command).map_err(FirstbootError::Command)?;
    if output.status != Some(0) {
        return Err(FirstbootError::CommandFailed {
            name: "rc-update",
            status: output.status,
        });
    }
    remove_if_exists(&root.join(FIX_READY))?;
    remove_if_exists(&root.join("etc/init.d/fix-eth-name"))?;
    remove_if_exists(&root.join("usr/local/bin/rustaller-worker"))
        .map_err(FirstbootError::Filesystem)
}

pub fn apply_network_fixes<R: CommandRunner>(runner: &mut R, root: &Path) -> io::Result<()> {
    let links = ip_links(runner, Duration::from_secs(2)).map_err(io::Error::other)?;
    apply_network_fixes_from_links(root, &links)
}

pub fn apply_network_fixes_from_links(root: &Path, ip_link_output: &str) -> io::Result<()> {
    let (path, input, macs) = read_network_configuration(root)?;
    let links = resolve_links(ip_link_output, &macs)?;
    publish_fixes(&path, &input, &macs, &links)
}

pub fn lookup_ethx_by_mac<R: CommandRunner>(
    runner: &mut R,
    mac: &str,
    include_master: bool,
) -> io::Result<Option<String>> {
    let links = ip_links(runner, Duration::from_secs(2)).map_err(io::Error::other)?;
    let names = eth_names_by_mac(&links, mac, include_master);
    if names.len() > 1 {
        return Err(io::Error::other("ambiguous NIC MAC identity"));
    }
    Ok(names.into_iter().next())
}

pub fn eth_names_by_mac(ip_link_output: &str, mac: &str, include_master: bool) -> Vec<String> {
    links_by_mac(ip_link_output, mac, include_master)
        .map(|link| link.name)
        .collect()
}

fn links_by_mac<'a>(
    ip_link_output: &'a str,
    mac: &'a str,
    include_master: bool,
) -> impl Iterator<Item = Link> + 'a {
    ip_link_output.lines().filter_map(move |line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        let matches = fields
            .windows(2)
            .any(|pair| pair[0] == "link/ether" && pair[1].eq_ignore_ascii_case(mac));
        if !matches || fields.contains(&"master") != include_master {
            return None;
        }
        let index = fields.first()?.strip_suffix(':')?.parse().ok()?;
        let name = fields.get(1)?.strip_suffix(':')?.split('@').next()?;
        if !crate::deployment::valid_interface_name(name) {
            return None;
        }
        let flags = fields.get(2)?.strip_prefix('<')?.strip_suffix('>')?;
        Some(Link {
            index,
            name: name.to_owned(),
            up: flags.split(',').any(|flag| flag == "UP"),
            carrier: flags.split(',').any(|flag| flag == "LOWER_UP"),
        })
    })
}

pub(crate) fn resolve_link(output: &str, mac: &str) -> io::Result<Link> {
    let mut matches = links_by_mac(output, mac, false);
    let link = matches
        .next()
        .ok_or_else(|| io::Error::other(format!("planned MAC {mac} is absent")))?;
    if matches.next().is_some() {
        return Err(io::Error::other(format!(
            "planned MAC {mac} matches multiple interfaces"
        )));
    }
    Ok(link)
}

fn resolve_links(output: &str, macs: &[String]) -> io::Result<Vec<Link>> {
    if macs.is_empty() {
        return Err(io::Error::other("no planned network interfaces"));
    }
    macs.iter().map(|mac| resolve_link(output, mac)).collect()
}

pub fn rewrite_ifupdown<F>(input: &str, mut get_ethx_by_mac: F) -> Vec<u8>
where
    F: FnMut(&str) -> Option<String>,
{
    rewrite_ifupdown_fallible(input, |mac| Ok(get_ethx_by_mac(mac)))
        .expect("the public ifupdown resolver is infallible")
}

fn rewrite_ifupdown_fallible<F>(input: &str, mut get_ethx_by_mac: F) -> io::Result<Vec<u8>>
where
    F: FnMut(&str) -> io::Result<Option<String>>,
{
    let mut current_eth = None;
    let mut output = String::new();

    for line in input.lines() {
        let mut line = line.to_owned();
        if let Some(mac) = line.strip_prefix("# mac ") {
            current_eth = get_ethx_by_mac(mac)?;
            output.push_str(&line);
            output.push('\n');
            continue;
        }

        if let Some(eth) = current_eth.as_deref() {
            if line.starts_with("iface ")
                || line.starts_with("auto ")
                || line.starts_with("allow-hotplug ")
            {
                let mut fields: Vec<&str> = line.split_whitespace().collect();
                if fields.len() >= 2 {
                    fields[1] = eth;
                    line = fields.join(" ");
                }
            } else if line.starts_with("    post-up ip ")
                && let Some((before, after)) = line.split_once(" dev ")
            {
                let suffix = after
                    .find(char::is_whitespace)
                    .map_or("", |index| &after[index..]);
                line = format!("{before} dev {eth}{suffix}");
            }
        }

        output.push_str(&line);
        output.push('\n');
    }
    Ok(output.into_bytes())
}

fn read_network_configuration(root: &Path) -> io::Result<(PathBuf, String, Vec<String>)> {
    let interfaces = root.join("etc/network/interfaces");
    validate_planned_file(&interfaces).map_err(io::Error::other)?;

    let input = fs::read_to_string(&interfaces)?;
    let mut macs = Vec::new();
    for mac in input.lines().filter_map(|line| line.strip_prefix("# mac ")) {
        let mac = mac.to_ascii_lowercase();
        if !super::initrd_network::valid_mac(&mac) || macs.contains(&mac) {
            return Err(io::Error::other(
                "invalid or repeated MAC in generated Alpine interfaces file",
            ));
        }
        macs.push(mac);
    }
    if macs.is_empty() {
        return Err(io::Error::other(
            "generated Alpine interfaces file has no planned MAC addresses",
        ));
    }
    Ok((interfaces, input, macs))
}

fn publish_fixes(
    interfaces: &Path,
    input: &str,
    macs: &[String],
    links: &[Link],
) -> io::Result<()> {
    let output = rewrite_ifupdown_fallible(input, |mac| {
        macs.iter()
            .zip(links)
            .find(|(planned, _)| planned.eq_ignore_ascii_case(mac))
            .map(|(_, link)| Some(link.name.clone()))
            .ok_or_else(|| io::Error::other("planned interface MAC is missing"))
    })?;
    atomic_replace(interfaces, &output)
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    validate_planned_parent(path).map_err(io::Error::other)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

const OPENRC_FIRSTBOOT_SERVICE: &str = "#!/sbin/openrc-run\ndescription=\"Resolve Alpine network interface names by MAC\"\n\ndepend() {\n    need localmount\n    after bootmisc hwdrivers modules dev-settle\n    before net networking dhcpcd\n}\n\nstart() {\n    /usr/local/bin/rustaller-worker firstboot-fix\n}\n\nstart_post() {\n    /usr/local/bin/rustaller-worker cleanup-openrc\n}\n";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::{CommandOutput, MockRunner};

    #[test]
    fn a_present_but_unsettled_interface_cannot_exceed_the_deadline() {
        let mut runner = MockRunner::new([CommandOutput::new(
            Some(0),
            b"3: eth0: <UP> link/ether 00:11:22:33:44:55\n".to_vec(),
            vec![],
        )]);
        let result = wait_for_stable_links(
            &mut runner,
            &["00:11:22:33:44:55".into()],
            Instant::now() + Duration::from_millis(20),
        );
        assert!(matches!(result, Err(FirstbootError::LinkTimeout(_))));
    }
}
