use std::fmt;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkerAction {
    Reset,
    LiveModules,
    FirstbootFix,
    CachyosFirstboot,
    CleanupOpenRc,
    InitrdNetwork,
    LiveDhcpClient { family: String, mac: String },
    LiveDhcpEvent { family: String, event: String },
    LiveInstall { plan: String, manifest: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerArgsError(pub Vec<String>);

impl fmt::Display for WorkerArgsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid worker arguments: {}", self.0.join(" "))
    }
}

impl std::error::Error for WorkerArgsError {}

pub fn parse_worker_args<I, S>(args: I) -> Result<Option<WorkerAction>, WorkerArgsError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let args: Vec<String> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_owned())
        .collect();
    match args.as_slice() {
        [] => Ok(None),
        [command] if command == "--help" || command == "-h" => Ok(None),
        [command] if command == "reset" => Ok(Some(WorkerAction::Reset)),
        [command] if command == "live-modules" => Ok(Some(WorkerAction::LiveModules)),
        [command] if command == "firstboot-fix" => Ok(Some(WorkerAction::FirstbootFix)),
        [command] if command == "cachyos-firstboot" => Ok(Some(WorkerAction::CachyosFirstboot)),
        [command] if command == "cleanup-openrc" => Ok(Some(WorkerAction::CleanupOpenRc)),
        [command, plan, manifest]
            if command == "live-install"
                && valid_private_path(plan)
                && valid_private_path(manifest)
                && plan != manifest =>
        {
            Ok(Some(WorkerAction::LiveInstall {
                plan: plan.clone(),
                manifest: manifest.clone(),
            }))
        }
        [command] if command == "initrd-network" => Ok(Some(WorkerAction::InitrdNetwork)),
        [command, family, mac]
            if command == "live-dhcp-client"
                && matches!(family.as_str(), "4" | "6")
                && super::initrd_network::valid_mac(mac) =>
        {
            Ok(Some(WorkerAction::LiveDhcpClient {
                family: family.clone(),
                mac: mac.clone(),
            }))
        }
        [command, family, event]
            if command == "live-dhcp-event"
                && matches!(family.as_str(), "4" | "6")
                && matches!(
                    event.as_str(),
                    "bound" | "renew" | "deconfig" | "nak" | "leasefail"
                ) =>
        {
            Ok(Some(WorkerAction::LiveDhcpEvent {
                family: family.clone(),
                event: event.clone(),
            }))
        }
        _ => Err(WorkerArgsError(args)),
    }
}

fn valid_private_path(path: &str) -> bool {
    let path = std::path::Path::new(path);
    path.is_absolute()
        && path.file_name().is_some()
        && path.as_os_str().len() <= 4096
        && !path
            .as_os_str()
            .to_string_lossy()
            .chars()
            .any(char::is_control)
        && !path.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
}
