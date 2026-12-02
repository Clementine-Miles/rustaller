//! BusyBox owns DHCP protocol timing; Rust owns the lease's kernel and DNS state.
use super::{
    AddressFamily, InitrdNetworkError, checked, configure_ipv6, parse_resolver, probe,
    read_dns_seed, read_live_network_inputs, reject_wireless, requires_live_ipv6,
    resolve_live_link, valid_mac,
};
use crate::command::CommandRunner;
use crate::config::DnsMode;
use crate::deployment::{
    DeploymentManifest, NetworkInterface, parse_interface_address, valid_unicast,
};
use crate::fsutil::atomic_replace;
use crate::model::InstallPlan;
use std::env;
use std::fs::{self, OpenOptions};
use std::io;
use std::net::{IpAddr, Ipv4Addr};
use std::os::unix::fs::{OpenOptionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const LEASES: &str = "configs/live-leases";
const DHCP4_HOOK: &str = "/configs/live-dhcp4-event";
const DHCP6_HOOK: &str = "/configs/live-dhcp6-event";
pub(super) const MAC_ENV: &str = "RUSTALLER_DHCP_MAC";
const ROUTE_PROTOCOL: &str = "16";
const ROUTE_METRIC: &str = "42000";

pub(super) fn client(family: AddressFamily) -> &'static str {
    if family.ipv6() { "udhcpc6" } else { "udhcpc" }
}

pub(super) fn hook(family: AddressFamily) -> &'static str {
    if family.ipv6() {
        DHCP6_HOOK
    } else {
        DHCP4_HOOK
    }
}

fn family_arg(family: AddressFamily) -> &'static str {
    if family.ipv6() { "6" } else { "4" }
}

fn address_family(value: &str) -> Result<AddressFamily, InitrdNetworkError> {
    match value {
        "4" => Ok(AddressFamily::Ipv4),
        "6" => Ok(AddressFamily::Ipv6),
        _ => Err(InitrdNetworkError::InvalidInput),
    }
}

pub(crate) fn stage_dhcp_hooks(root: &Path) -> io::Result<()> {
    for family in [AddressFamily::Ipv4, AddressFamily::Ipv6] {
        let script = format!(
            "#!/bin/sh\nexec /rustaller-worker live-dhcp-event {} \"$1\"\n",
            family_arg(family)
        );
        atomic_replace(
            &root.join(hook(family).trim_start_matches('/')),
            script.as_bytes(),
            0o700,
        )?;
    }
    fs::create_dir(root.join(LEASES))?;
    fs::set_permissions(
        root.join(LEASES),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )?;
    Ok(())
}

pub(crate) fn stage_live_dhcp(
    root: &Path,
    plan: &InstallPlan,
    manifest: &DeploymentManifest,
) -> io::Result<Vec<String>> {
    let mut services = Vec::new();
    for nic in &manifest.network {
        for family in [AddressFamily::Ipv4, AddressFamily::Ipv6] {
            if !dhcp_requested(plan, nic, family) {
                continue;
            }
            let mac = nic.mac.to_ascii_lowercase();
            if !valid_mac(&mac) {
                return Err(io::Error::other("invalid Live DHCP MAC"));
            }
            let name = format!(
                "rustaller-dhcp{}-{}",
                family_arg(family),
                mac.replace(':', "")
            );
            let service = format!(
                "#!/sbin/openrc-run\ndescription=\"Rustaller Live DHCPv{} lease for {}\"\n                 command=/rustaller-worker\ncommand_args=\"live-dhcp-client {} {}\"\n                 supervisor=supervise-daemon\nrespawn_delay=5\nrespawn_max=0\n                 output_log=/var/log/rustaller-network.log\nerror_log=/var/log/rustaller-network.log\n                 depend() {{\n    need modloop\n}}\n",
                family_arg(family),
                mac,
                family_arg(family),
                mac
            );
            atomic_replace(
                &root.join("etc/init.d").join(&name),
                service.as_bytes(),
                0o755,
            )?;
            symlink(
                format!("/etc/init.d/{name}"),
                root.join("etc/runlevels/default").join(&name),
            )?;
            services.push(name);
        }
    }
    if !services.is_empty() {
        stage_dhcp_hooks(root)?;
    }
    Ok(services)
}

fn dhcp_requested(plan: &InstallPlan, nic: &NetworkInterface, family: AddressFamily) -> bool {
    match family {
        AddressFamily::Ipv4 => nic.dhcp4,
        AddressFamily::Ipv6 => {
            nic.dhcp6
                && requires_live_ipv6(
                    nic,
                    plan.system.network.ipv6,
                    plan.system.explicit_network.is_some(),
                )
        }
    }
}

/// Exec is intentional: OpenRC supervises and stops the native foreground
/// client directly and re-resolves the authorized MAC on each restart.
pub fn run_dhcp_interface<R: CommandRunner>(
    runner: &mut R,
    family: &str,
    mac: &str,
) -> Result<(), InitrdNetworkError> {
    let family = address_family(family)?;
    let root = Path::new("/");
    let (plan, manifest) = read_live_network_inputs()?;
    let nic = manifest
        .network
        .iter()
        .find(|nic| nic.mac.eq_ignore_ascii_case(mac))
        .filter(|nic| dhcp_requested(&plan, nic, family))
        .ok_or(InitrdNetworkError::InvalidInput)?;
    let links = probe(runner, ["-o", "link"])?;
    let link = crate::worker::firstboot::resolve_link(&links, mac)?;
    resolve_live_link(root, &link, mac)?;
    reject_wireless(root, &link.name)?;
    if let Some(mtu) = plan.system.network.mtu {
        checked(
            runner,
            "ip",
            ["link", "set", "dev", &link.name, "mtu", &mtu.to_string()],
            "live-dhcp-mtu",
        )?;
    }
    configure_ipv6(
        root,
        &link.name,
        &plan.system.network,
        nic,
        requires_live_ipv6(
            nic,
            plan.system.network.ipv6,
            plan.system.explicit_network.is_some(),
        ),
        plan.system.explicit_network.is_some(),
    )?;
    checked(
        runner,
        "ip",
        ["link", "set", "dev", &link.name, "up"],
        "live-dhcp-link-up",
    )?;
    let pidfile = format!(
        "/run/rustaller-dhcp{}-{}.pid",
        family_arg(family),
        mac.replace(':', "")
    );
    let mut command = Command::new("/bin/busybox");
    command.args([
        client(family),
        "-f",
        "-S",
        "-A",
        "5",
        "-i",
        &link.name,
        "-p",
        &pidfile,
        "-s",
        hook(family),
    ]);
    if family == AddressFamily::Ipv4 {
        command.args(["-O", "staticroutes"]);
    }
    Err(InitrdNetworkError::Command(
        command.env(MAC_ENV, mac).stdin(Stdio::null()).exec(),
    ))
}

#[derive(Debug, Eq, PartialEq)]
struct LeaseRoute {
    destination: String,
    gateway: Ipv4Addr,
}

#[derive(Debug, Eq, PartialEq)]
struct Lease {
    ifindex: u32,
    address: String,
    routes: Vec<LeaseRoute>,
    expires: u64,
    resolver: String,
}

impl Lease {
    fn read(path: &Path) -> io::Result<Option<Self>> {
        let text = match super::read_bounded_resolver(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let (state, resolver) = text
            .split_once("\n\n")
            .ok_or_else(|| io::Error::other("invalid DHCP lease state"))?;
        let mut lines = state.lines();
        let fields: Vec<_> = lines
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .collect();
        let [ifindex, address, expires] = fields.as_slice() else {
            return Err(io::Error::other("incomplete DHCP lease state"));
        };
        let routes = parse_ipv4_routes("", &lines.collect::<Vec<_>>().join(" "), true)?;
        Ok(Some(Self {
            ifindex: ifindex.parse().map_err(io::Error::other)?,
            address: (*address).to_owned(),
            routes,
            expires: expires.parse().map_err(io::Error::other)?,
            resolver: resolver.to_owned(),
        }))
    }

    fn write(&self, path: &Path) -> io::Result<()> {
        use std::fmt::Write as _;
        let mut state = format!("{} {} {}\n", self.ifindex, self.address, self.expires);
        for route in &self.routes {
            writeln!(&mut state, "{} {}", route.destination, route.gateway).unwrap();
        }
        state.push('\n');
        state.push_str(&self.resolver);
        atomic_replace(path, state.as_bytes(), 0o600)
    }
}

fn lease_path(root: &Path, mac: &str, family: AddressFamily) -> PathBuf {
    root.join(LEASES).join(format!(
        "{}-{}",
        mac.to_ascii_lowercase().replace(':', ""),
        family_arg(family)
    ))
}

fn bootstrap_path(path: &Path) -> PathBuf {
    path.with_extension("bootstrap")
}

pub(super) fn wait_for_live_leases(
    root: &Path,
    plan: &InstallPlan,
    manifest: &DeploymentManifest,
    links: &[super::super::firstboot::Link],
) -> Result<(), InitrdNetworkError> {
    let required: Vec<_> = manifest
        .network
        .iter()
        .zip(links)
        .flat_map(|(nic, link)| {
            [AddressFamily::Ipv4, AddressFamily::Ipv6]
                .into_iter()
                .filter(|&family| {
                    dhcp_requested(plan, nic, family) && (!family.ipv6() || !nic.accept_ra)
                })
                .map(|family| {
                    (
                        lease_path(root, &nic.mac, family),
                        &link.name,
                        link.index,
                        family,
                    )
                })
        })
        .collect();
    let deadline = Instant::now() + Duration::from_secs(15);
    for (path, name, index, family) in required {
        loop {
            let now = uptime(root)?;
            if Lease::read(&path)?
                .is_some_and(|lease| lease.ifindex == index && lease.expires > now)
            {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::other(format!(
                    "supervised DHCPv{} has no current lease for {name}; inspect the Live network service and /var/log/rustaller-network.log",
                    family_arg(family),
                )).into());
            }
            std::thread::sleep(remaining.min(Duration::from_millis(250)));
        }
    }
    Ok(())
}

fn uptime(root: &Path) -> io::Result<u64> {
    fs::read_to_string(root.join("proc/uptime"))?
        .split_once('.')
        .and_then(|(seconds, _)| seconds.parse().ok())
        .ok_or_else(|| io::Error::other("could not read Live lease clock"))
}

fn prefix_from_mask(value: &str) -> Option<u32> {
    let mask = u32::from(value.parse::<Ipv4Addr>().ok()?);
    let prefix = mask.leading_ones();
    (mask.count_ones() == prefix).then_some(prefix)
}

fn parse_ipv4_routes(
    router: &str,
    classless: &str,
    allow_default: bool,
) -> io::Result<Vec<LeaseRoute>> {
    let gateway = |value: &str| {
        value
            .parse::<Ipv4Addr>()
            .ok()
            .filter(|ip| valid_unicast(IpAddr::V4(*ip), false))
    };
    if classless.is_empty() {
        return Ok(router
            .split_whitespace()
            .filter_map(gateway)
            .find(|_| allow_default)
            .map(|gateway| LeaseRoute {
                destination: "0.0.0.0/0".to_owned(),
                gateway,
            })
            .into_iter()
            .collect());
    }
    // RFC 3442 gives classless routes precedence over the separate Router option.
    let fields: Vec<_> = classless.split_whitespace().take(65).collect();
    let (pairs, remainder) = fields.as_chunks::<2>();
    if fields.len() > 64 || !remainder.is_empty() {
        return Err(io::Error::other("invalid DHCPv4 classless route list"));
    }
    let mut routes = Vec::<LeaseRoute>::new();
    for pair in pairs {
        let destination = pair[0]
            .split_once('/')
            .and_then(|(address, prefix)| {
                let prefix = prefix.parse::<u8>().ok().filter(|prefix| *prefix <= 32)?;
                let address = address.parse::<Ipv4Addr>().ok()?;
                let mask = u32::MAX.checked_shl(u32::from(32 - prefix)).unwrap_or(0);
                Some(format!(
                    "{}/{prefix}",
                    Ipv4Addr::from(u32::from(address) & mask)
                ))
            })
            .ok_or_else(|| io::Error::other("invalid DHCPv4 classless route destination"))?;
        if (!allow_default && destination == "0.0.0.0/0")
            || routes.iter().any(|route| route.destination == destination)
        {
            continue;
        }
        if let Some(gateway) = gateway(pair[1]) {
            routes.push(LeaseRoute {
                destination,
                gateway,
            });
        }
    }
    Ok(routes)
}

fn read_offer(
    family: AddressFamily,
    ifindex: u32,
    now: u64,
    allow_default: bool,
) -> io::Result<(Lease, u32)> {
    let value = |name| env::var(name).unwrap_or_default();
    let address = if family.ipv6() {
        format!("{}/128", value("ipv6"))
    } else {
        let mask = value("subnet");
        let prefix = if mask.is_empty() {
            32
        } else {
            prefix_from_mask(&mask).ok_or_else(|| io::Error::other("invalid DHCPv4 subnet mask"))?
        };
        format!("{}/{prefix}", value("ip"))
    };
    parse_interface_address(&address, family.ipv6()).map_err(io::Error::other)?;
    // BusyBox v4 uses one hour when its server omitted option 51. The v6
    // client provides the valid IA_NA address lifetime with the lease event.
    let offered_lifetime = value("lease");
    let lifetime = if !family.ipv6() && offered_lifetime.is_empty() {
        Some(3600)
    } else {
        offered_lifetime.parse::<u32>().ok()
    }
    .filter(|seconds| *seconds > 0)
    .map(|seconds| seconds.min(i32::MAX as u32))
    .ok_or_else(|| io::Error::other("DHCP offer has no positive lease lifetime"))?;
    let expires = now
        .checked_add(u64::from(lifetime))
        .ok_or_else(|| io::Error::other("DHCP lease expiration overflow"))?;
    let routes = if family.ipv6() {
        vec![]
    } else {
        parse_ipv4_routes(&value("router"), &value("staticroutes"), allow_default)?
    };
    let search = value("search");
    let domain = if search.is_empty() {
        value("domain")
    } else {
        search
    };
    let mut resolver = String::new();
    if !domain.is_empty() && !domain.chars().any(char::is_control) {
        resolver.push_str(&format!("search {domain}\n"));
    }
    for ip in value("dns")
        .split_whitespace()
        .filter_map(|ip| ip.parse::<IpAddr>().ok())
    {
        if ip.is_ipv6() == family.ipv6() {
            resolver.push_str(&format!("nameserver {ip}\n"));
        }
    }
    let resolver = parse_resolver(&resolver)
        .and_then(|dns| dns.resolv_conf().ok().flatten())
        .unwrap_or_default();
    Ok((
        Lease {
            ifindex,
            address,
            routes,
            expires,
            resolver,
        },
        lifetime,
    ))
}

fn replace_resolver(
    root: &Path,
    plan: &InstallPlan,
    manifest: &DeploymentManifest,
    now: u64,
) -> Result<(), InitrdNetworkError> {
    if plan.system.dns.mode == DnsMode::Static {
        return Ok(());
    }
    let mut contents = String::new();
    for nic in &manifest.network {
        for family in [AddressFamily::Ipv4, AddressFamily::Ipv6] {
            let path = lease_path(root, &nic.mac, family);
            if dhcp_requested(plan, nic, family)
                && let Some(lease) = Lease::read(&path)?.or(Lease::read(&bootstrap_path(&path))?)
                && lease.expires > now
            {
                contents.push_str(&lease.resolver);
            }
        }
    }
    let dns = match parse_resolver(&contents) {
        Some(dns) => Some(dns),
        None => read_dns_seed(root)?,
    };
    let contents = dns
        .and_then(|dns| dns.resolv_conf().ok().flatten())
        .unwrap_or_default();
    atomic_replace(&root.join("etc/resolv.conf"), contents.as_bytes(), 0o644)?;
    Ok(())
}

fn route<R: CommandRunner>(
    runner: &mut R,
    operation: &str,
    interface: &str,
    route: &LeaseRoute,
) -> Result<(), InitrdNetworkError> {
    checked(
        runner,
        "ip",
        [
            "-4",
            "route",
            operation,
            &route.destination,
            "via",
            &route.gateway.to_string(),
            "dev",
            interface,
            "onlink",
            "metric",
            ROUTE_METRIC,
            "proto",
            ROUTE_PROTOCOL,
        ],
        "live-dhcp-lease-route",
    )
}

pub fn run_dhcp_event<R: CommandRunner>(
    runner: &mut R,
    family: &str,
    event: &str,
) -> Result<(), InitrdNetworkError> {
    let family = address_family(family)?;
    let root = Path::new("/");
    let (plan, manifest) = read_live_network_inputs()?;
    let expected = env::var(MAC_ENV).map_err(|_| InitrdNetworkError::InvalidInput)?;
    let name = env::var("interface").map_err(|_| InitrdNetworkError::InvalidInput)?;
    let nic = manifest
        .network
        .iter()
        .find(|nic| nic.mac.eq_ignore_ascii_case(&expected))
        .filter(|nic| dhcp_requested(&plan, nic, family))
        .ok_or(InitrdNetworkError::InvalidInput)?;
    let links = probe(runner, ["-o", "link"])?;
    let link = crate::worker::firstboot::resolve_link(&links, &nic.mac)?;
    if name != link.name {
        return Err(InitrdNetworkError::Configuration(
            "DHCP event interface no longer matches its authorized MAC",
        ));
    }
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(root.join(LEASES).join(".lock"))?;
    lock.lock()?;
    resolve_live_link(root, &link, &nic.mac)?;
    let path = lease_path(root, &nic.mac, family);
    let bootstrap_path = bootstrap_path(&path);
    let live = Lease::read(&path)?;
    let bootstrap = Lease::read(&bootstrap_path)?;
    let old = live.as_ref().or(bootstrap.as_ref());
    let now = uptime(root)?;
    let old_bound = old.filter(|old| old.ifindex == link.index);

    if matches!(event, "bound" | "renew") {
        let allow_default = nic.ipv4_gateway.is_some() || plan.system.explicit_network.is_some();
        let (lease, lifetime) = read_offer(family, link.index, now, allow_default)?;
        let lifetime = lifetime.to_string();
        checked(
            runner,
            "ip",
            [
                family.flag(),
                "addr",
                "replace",
                &lease.address,
                "dev",
                &name,
                "valid_lft",
                &lifetime,
                "preferred_lft",
                &lifetime,
            ],
            "live-dhcp-lease-address",
        )?;
        let old_routes = old_bound.map_or(&[][..], |old| old.routes.as_slice());
        let mut installed = Vec::new();
        let publish = (|| {
            for new_route in &lease.routes {
                route(runner, "replace", &name, new_route)?;
                installed.push(new_route);
            }
            lease.write(&path)?;
            Ok::<_, InitrdNetworkError>(())
        })();
        if let Err(error) = publish {
            for installed in installed {
                if let Some(previous) = old_routes
                    .iter()
                    .find(|old| old.destination == installed.destination)
                {
                    let _ = route(runner, "replace", &name, previous);
                } else {
                    let _ = route(runner, "del", &name, installed);
                }
            }
            if !old_bound.is_some_and(|old| old.address == lease.address) {
                let _ = checked(
                    runner,
                    "ip",
                    [family.flag(), "addr", "del", &lease.address, "dev", &name],
                    "live-dhcp-remove-unpublished-address",
                );
            }
            return Err(error);
        }
        for old_route in old_routes {
            if !lease
                .routes
                .iter()
                .any(|route| route.destination == old_route.destination)
                && let Err(error) = route(runner, "del", &name, old_route)
            {
                eprintln!("cannot remove superseded Live DHCP route on {name}: {error}");
            }
        }
        if bootstrap.is_some() {
            fs::remove_file(&bootstrap_path)?;
        }
        if let Some(old) = old_bound.filter(|old| old.address != lease.address) {
            // The kernel may already have expired this exact address.
            let _ = checked(
                runner,
                "ip",
                [family.flag(), "addr", "del", &old.address, "dev", &name],
                "live-dhcp-old-address",
            );
        }
    } else if event == "nak"
        || (event == "deconfig" && live.is_some())
        || old.is_some_and(|old| old.expires <= now)
    {
        if let Some(old) = old_bound {
            let _ = checked(
                runner,
                "ip",
                [family.flag(), "addr", "del", &old.address, "dev", &name],
                "live-dhcp-expired-address",
            );
            for expired_route in &old.routes {
                if let Err(error) = route(runner, "del", &name, expired_route) {
                    eprintln!("cannot remove expired Live DHCP route on {name}: {error}");
                }
            }
        }
        if live.is_some() {
            fs::remove_file(&path)?;
        }
        if bootstrap.is_some() {
            fs::remove_file(&bootstrap_path)?;
        }
    } else if !matches!(event, "leasefail" | "deconfig") {
        return Err(InitrdNetworkError::InvalidInput);
    }
    replace_resolver(root, &plan, &manifest, now)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lease_subnet_and_default_options_follow_native_protocol_rules() {
        assert_eq!(prefix_from_mask("255.255.254.0"), Some(23));
        assert_eq!(prefix_from_mask("255.0.255.0"), None);
        let router = "192.0.2.1";
        assert_eq!(
            parse_ipv4_routes(router, "", true).unwrap()[0].gateway,
            Ipv4Addr::new(192, 0, 2, 1)
        );
        assert!(parse_ipv4_routes(router, "", false).unwrap().is_empty());
        let routes = parse_ipv4_routes(
            router,
            "192.0.2.9/24 198.51.100.1 0.0.0.0/0 198.51.100.2",
            false,
        )
        .unwrap();
        assert_eq!(
            routes,
            [LeaseRoute {
                destination: "192.0.2.0/24".to_owned(),
                gateway: Ipv4Addr::new(198, 51, 100, 1)
            }]
        );
        assert!(parse_ipv4_routes(router, "192.0.2.0/24", true).is_err());
    }
}
