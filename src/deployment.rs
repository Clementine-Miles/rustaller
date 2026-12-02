//! Private, bounded host-to-Live deployment facts. No login secrets belong here.
use crate::fsutil::effective_uid;
use crate::host::sources::GentooStage3;
use crate::model::BootMode;
use std::fs::{self, File};
use std::io::{self, Read};
use std::net::IpAddr;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

const MAGIC: &[u8] = b"RDEPLOY\0\x02\0";
const MAX_SIZE: usize = 128 * 1024;
const MAX_FIELD: usize = 8192;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DiskIdentity {
    pub device: String,
    pub size_bytes: u64,
    pub serial: String,
    pub wwn: String,
    pub partition_table_id: String,
    pub namespace_id: String,
    pub topology: String,
    pub logical_sector_size: u32,
    /// Source-kernel device number and sequence. The sequence may be zero on
    /// older source kernels. These values are meaningful within one boot.
    pub kernel_stamp: (u64, u64),
    /// Partition number, start, and length in the kernel's 512-byte units.
    pub partitions: Vec<(u32, u64, u64)>,
}

impl DiskIdentity {
    pub fn has_device_identifier(&self) -> bool {
        !self.serial.is_empty() || !self.wwn.is_empty() || !self.namespace_id.is_empty()
    }

    pub fn has_binding(&self) -> bool {
        self.has_device_identifier()
            || (!self.topology.is_empty()
                && crate::shared::storage::valid_uuid(&self.partition_table_id)
                && self
                    .partition_table_id
                    .bytes()
                    .any(|b| b.is_ascii_hexdigit() && b != b'0'))
    }

    pub fn same_physical_disk(&self, found: &Self) -> bool {
        self.has_binding()
            && self.size_bytes == found.size_bytes
            && self.logical_sector_size == found.logical_sector_size
            && self.partitions == found.partitions
            && self.topology_matches(found)
            && self.serial_matches(found)
            && (self.partition_table_id.is_empty()
                || self
                    .partition_table_id
                    .eq_ignore_ascii_case(&found.partition_table_id))
    }

    pub(crate) fn topology_matches(&self, found: &Self) -> bool {
        self.topology.is_empty() || self.topology == found.topology
    }

    /// Treat a collision on the entire expected device-identifier set as
    /// ambiguous even when mutable partition data would disambiguate it.
    pub(crate) fn serial_matches(&self, found: &Self) -> bool {
        (self.serial.is_empty() || self.serial == found.serial)
            && (self.wwn.is_empty() || self.wwn.eq_ignore_ascii_case(&found.wwn))
            && (self.namespace_id.is_empty() || self.namespace_id == found.namespace_id)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NetworkInterface {
    pub name: String,
    pub mac: String,
    pub ipv4_addresses: Vec<String>,
    pub ipv4_gateway: Option<String>,
    pub ipv6_addresses: Vec<String>,
    pub ipv6_gateway: Option<String>,
    pub dhcp4: bool,
    pub dhcp6: bool,
    pub accept_ra: bool,
}

pub fn valid_interface_name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 15
        && value != "lo"
        && (value.as_bytes()[0].is_ascii_alphanumeric() || value.starts_with('_'))
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
}

/// Native parsing rejects shorthand IPv4, octal, scopes, ports and injection.
pub fn parse_interface_address(value: &str, v6: bool) -> Result<(IpAddr, u8), DeploymentError> {
    let fail = DeploymentError::Invalid;
    let (address, prefix) = value
        .split_once('/')
        .ok_or_else(|| fail("interface address requires CIDR"))?;
    let address = address
        .parse::<IpAddr>()
        .map_err(|_| fail("interface IP address"))?;
    let bits = prefix.parse::<u8>().map_err(|_| fail("interface prefix"))?;
    if !valid_unicast(address, v6) || bits > if v6 { 128 } else { 32 } || bits.to_string() != prefix
    {
        return Err(fail("interface address/prefix"));
    }
    Ok((address, bits))
}

pub(crate) fn valid_unicast(address: IpAddr, v6: bool) -> bool {
    address.is_ipv6() == v6
        && !address.is_unspecified()
        && !address.is_loopback()
        && !address.is_multicast()
        && match address {
            IpAddr::V4(ip) => !ip.is_broadcast(),
            IpAddr::V6(ip) => ip.to_ipv4_mapped().is_none(),
        }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeploymentManifest {
    pub disk: DiskIdentity,
    pub boot_mode: BootMode,
    /// Exact source confirmation for this installation plan. Empty in an
    /// inspection-only inventory.
    pub authorization: String,
    /// Official Alpine repository branch, for example v3.24.
    pub alpine_branch: String,
    pub debian_codename: String,
    pub gentoo_stage3: Option<GentooStage3>,
    pub network: Vec<NetworkInterface>,
}

#[derive(Debug)]
pub enum DeploymentError {
    Invalid(&'static str),
    Filesystem(io::Error),
}
impl std::fmt::Display for DeploymentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(reason) => write!(f, "Invalid deployment manifest: {reason}"),
            Self::Filesystem(error) => write!(f, "Cannot access deployment manifest: {error}"),
        }
    }
}
impl std::error::Error for DeploymentError {}
impl From<io::Error> for DeploymentError {
    fn from(error: io::Error) -> Self {
        Self::Filesystem(error)
    }
}

impl DeploymentManifest {
    pub fn validate(&self) -> Result<(), DeploymentError> {
        self.validate_inventory()?;
        let fail = DeploymentError::Invalid;
        if !valid_branch(&self.alpine_branch) {
            return Err(fail("Alpine repository branch"));
        }
        if !self.debian_codename.is_empty()
            && !self.debian_codename.bytes().all(|b| b.is_ascii_lowercase())
        {
            return Err(fail("Debian stable codename"));
        }
        if let Some(stage) = &self.gentoo_stage3 {
            stage
                .validate()
                .map_err(|_| fail("Gentoo source is not the official nomultilib OpenRC stage3"))?;
        }
        Ok(())
    }

    /// Offline facts alone cannot authorize a deployment: `validate` also
    /// requires authenticated-source identities before encoding or installation.
    pub fn validate_inventory(&self) -> Result<(), DeploymentError> {
        let fail = DeploymentError::Invalid;
        if !self.disk.device.starts_with("/dev/")
            || self.disk.device[5..].is_empty()
            || !self.disk.device[5..]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            || self.disk.size_bytes < 1024 * 1024 * 1024
        {
            return Err(fail("whole-disk identity/size"));
        }
        for value in [
            &self.disk.serial,
            &self.disk.wwn,
            &self.disk.partition_table_id,
            &self.disk.namespace_id,
            &self.disk.topology,
        ] {
            if value.len() > 256 || value.chars().any(char::is_control) {
                return Err(fail("disk identity value"));
            }
        }
        if !self.disk.has_binding() {
            return Err(fail(
                "disk needs a serial, WWN, NVMe namespace ID, or matching stable topology and partition-table ID",
            ));
        }
        if !matches!(self.disk.logical_sector_size, 512 | 4096)
            || self.disk.partitions.len() > 256
            || self
                .disk
                .partitions
                .windows(2)
                .any(|pair| pair[0].0 >= pair[1].0)
            || self.disk.partitions.iter().any(|&(number, start, len)| {
                number == 0
                    || len == 0
                    || start
                        .checked_add(len)
                        .is_none_or(|end| end > self.disk.size_bytes / 512)
            })
            || self.authorization.len() > 256
            || self.authorization.chars().any(char::is_control)
        {
            return Err(fail("disk geometry or authorization"));
        }
        if self.network.is_empty() || self.network.len() > 16 {
            return Err(fail("network interface count"));
        }
        for v6 in [false, true] {
            if self
                .network
                .iter()
                .filter(|nic| {
                    if v6 {
                        nic.ipv6_gateway.is_some()
                    } else {
                        nic.ipv4_gateway.is_some()
                    }
                })
                .count()
                > 1
            {
                return Err(fail("multiple default gateways in one address family"));
            }
        }
        for (index, nic) in self.network.iter().enumerate() {
            if !valid_interface_name(&nic.name)
                || self.network[..index]
                    .iter()
                    .any(|old| old.name == nic.name || old.mac.eq_ignore_ascii_case(&nic.mac))
            {
                return Err(fail("network interface identity"));
            }
            if !crate::worker::initrd_network::valid_mac(&nic.mac) {
                return Err(fail("network MAC address"));
            }
            for (v6, addresses, gateway) in [
                (false, &nic.ipv4_addresses, &nic.ipv4_gateway),
                (true, &nic.ipv6_addresses, &nic.ipv6_gateway),
            ] {
                if addresses.len() > 16 {
                    return Err(fail("too many interface addresses"));
                }
                let mut seen = Vec::new();
                for value in addresses {
                    let (address, _) = parse_interface_address(value, v6)?;
                    // An address with a different spelling or prefix still
                    // identifies the same local endpoint.
                    if seen.contains(&address) {
                        return Err(fail("invalid/duplicate interface address"));
                    }
                    seen.push(address);
                }
                if let Some(gateway) = gateway {
                    let address = gateway.parse::<IpAddr>().map_err(|_| fail("gateway IP"))?;
                    if !valid_unicast(address, v6) {
                        return Err(fail("gateway address family"));
                    }
                    if addresses.is_empty()
                        && !if v6 {
                            nic.dhcp6 || nic.accept_ra
                        } else {
                            nic.dhcp4
                        }
                    {
                        return Err(fail("gateway without an address source"));
                    }
                }
            }
            if nic.ipv4_addresses.is_empty()
                && nic.ipv6_addresses.is_empty()
                && !nic.dhcp4
                && !nic.dhcp6
                && !nic.accept_ra
            {
                return Err(fail("interface has no network configuration"));
            }
        }
        Ok(())
    }
}

pub fn valid_branch(value: &str) -> bool {
    value
        .strip_prefix('v')
        .and_then(|v| v.split_once('.'))
        .is_some_and(|(a, b)| {
            !a.is_empty()
                && !b.is_empty()
                && a.bytes().all(|v| v.is_ascii_digit())
                && b.bytes().all(|v| v.is_ascii_digit())
        })
}

pub fn encode_manifest(manifest: &DeploymentManifest) -> Result<Vec<u8>, DeploymentError> {
    manifest.validate()?;
    let mut bytes = MAGIC.to_vec();
    for value in [
        &manifest.disk.device,
        &manifest.disk.serial,
        &manifest.disk.wwn,
        &manifest.disk.partition_table_id,
        &manifest.disk.namespace_id,
        &manifest.disk.topology,
    ] {
        put(&mut bytes, value)?;
    }
    bytes.extend_from_slice(&manifest.disk.size_bytes.to_le_bytes());
    bytes.extend_from_slice(&manifest.disk.logical_sector_size.to_le_bytes());
    bytes.extend_from_slice(&manifest.disk.kernel_stamp.0.to_le_bytes());
    bytes.extend_from_slice(&manifest.disk.kernel_stamp.1.to_le_bytes());
    bytes.extend_from_slice(&(manifest.disk.partitions.len() as u32).to_le_bytes());
    for &(number, start, length) in &manifest.disk.partitions {
        bytes.extend_from_slice(&number.to_le_bytes());
        bytes.extend_from_slice(&start.to_le_bytes());
        bytes.extend_from_slice(&length.to_le_bytes());
    }
    bytes.push(u8::from(manifest.boot_mode == BootMode::Efi));
    put(&mut bytes, &manifest.authorization)?;
    put(&mut bytes, &manifest.alpine_branch)?;
    put(&mut bytes, &manifest.debian_codename)?;
    bytes.push(u8::from(manifest.gentoo_stage3.is_some()));
    if let Some(stage) = &manifest.gentoo_stage3 {
        for value in [
            &stage.timestamp,
            &stage.filename,
            &stage.url,
            &stage.digests_url,
            &stage.signature_url,
        ] {
            put(&mut bytes, value)?;
        }
        bytes.extend_from_slice(&stage.size.to_le_bytes());
    }
    bytes.push(manifest.network.len() as u8);
    for nic in &manifest.network {
        put(&mut bytes, &nic.name)?;
        put(&mut bytes, &nic.mac)?;
        for addresses in [&nic.ipv4_addresses, &nic.ipv6_addresses] {
            bytes.push(addresses.len() as u8);
            for address in addresses {
                put(&mut bytes, address)?;
            }
        }
        put(&mut bytes, nic.ipv4_gateway.as_deref().unwrap_or_default())?;
        put(&mut bytes, nic.ipv6_gateway.as_deref().unwrap_or_default())?;
        bytes.extend([
            u8::from(nic.dhcp4),
            u8::from(nic.dhcp6),
            u8::from(nic.accept_ra),
        ]);
    }
    if bytes.len() > MAX_SIZE {
        return Err(DeploymentError::Invalid("oversized"));
    }
    Ok(bytes)
}
fn put(bytes: &mut Vec<u8>, value: &str) -> Result<(), DeploymentError> {
    if value.len() > MAX_FIELD {
        return Err(DeploymentError::Invalid("oversized field"));
    }
    bytes.extend_from_slice(&(value.len() as u32).to_le_bytes());
    bytes.extend_from_slice(value.as_bytes());
    Ok(())
}

pub fn decode_manifest(bytes: &[u8]) -> Result<DeploymentManifest, DeploymentError> {
    if bytes.len() > MAX_SIZE || !bytes.starts_with(MAGIC) {
        return Err(DeploymentError::Invalid("header/version/size"));
    }
    let mut r = Reader {
        bytes: &bytes[MAGIC.len()..],
    };
    let device = r.string()?;
    let serial = r.string()?;
    let wwn = r.string()?;
    let partition_table_id = r.string()?;
    let namespace_id = r.string()?;
    let topology = r.string()?;
    let size_bytes = r.u64()?;
    let logical_sector_size = r.u32()?;
    let kernel_stamp = (r.u64()?, r.u64()?);
    let partition_count = r.u32()?;
    if partition_count > 256 {
        return Err(DeploymentError::Invalid("disk partition count"));
    }
    let mut partitions = Vec::with_capacity(partition_count as usize);
    for _ in 0..partition_count {
        partitions.push((r.u32()?, r.u64()?, r.u64()?));
    }
    let boot_mode = if r.boolean()? {
        BootMode::Efi
    } else {
        BootMode::Bios
    };
    let authorization = r.string()?;
    let alpine_branch = r.string()?;
    let debian_codename = r.string()?;
    let gentoo_stage3 = if r.boolean()? {
        Some(GentooStage3 {
            timestamp: r.string()?,
            filename: r.string()?,
            url: r.string()?,
            digests_url: r.string()?,
            signature_url: r.string()?,
            size: r.u64()?,
        })
    } else {
        None
    };
    let count = r.u8()?;
    if count > 16 {
        return Err(DeploymentError::Invalid("interface count"));
    }
    let mut network = Vec::new();
    for _ in 0..count {
        let name = r.string()?;
        let mac = r.string()?;
        let mut sets = Vec::new();
        for _ in 0..2 {
            let count = r.u8()?;
            if count > 16 {
                return Err(DeploymentError::Invalid("address count"));
            }
            let mut addresses = Vec::new();
            for _ in 0..count {
                addresses.push(r.string()?);
            }
            sets.push(addresses);
        }
        let ipv4_gateway = r.string()?;
        let ipv6_gateway = r.string()?;
        network.push(NetworkInterface {
            name,
            mac,
            ipv4_addresses: sets.remove(0),
            ipv6_addresses: sets.remove(0),
            ipv4_gateway: (!ipv4_gateway.is_empty()).then_some(ipv4_gateway),
            ipv6_gateway: (!ipv6_gateway.is_empty()).then_some(ipv6_gateway),
            dhcp4: r.boolean()?,
            dhcp6: r.boolean()?,
            accept_ra: r.boolean()?,
        });
    }
    if !r.bytes.is_empty() {
        return Err(DeploymentError::Invalid("trailing data"));
    }
    let manifest = DeploymentManifest {
        disk: DiskIdentity {
            device,
            size_bytes,
            serial,
            wwn,
            partition_table_id,
            namespace_id,
            topology,
            logical_sector_size,
            kernel_stamp,
            partitions,
        },
        boot_mode,
        authorization,
        alpine_branch,
        debian_codename,
        gentoo_stage3,
        network,
    };
    manifest.validate()?;
    Ok(manifest)
}
struct Reader<'a> {
    bytes: &'a [u8],
}
impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8], DeploymentError> {
        if n > self.bytes.len() {
            return Err(DeploymentError::Invalid("truncated"));
        }
        let (a, b) = self.bytes.split_at(n);
        self.bytes = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, DeploymentError> {
        Ok(self.take(1)?[0])
    }
    fn boolean(&mut self) -> Result<bool, DeploymentError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(DeploymentError::Invalid("boolean tag")),
        }
    }
    fn u64(&mut self) -> Result<u64, DeploymentError> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().expect("eight bytes"),
        ))
    }
    fn u32(&mut self) -> Result<u32, DeploymentError> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("four bytes"),
        ))
    }
    fn string(&mut self) -> Result<String, DeploymentError> {
        let n = u32::from_le_bytes(self.take(4)?.try_into().expect("four bytes")) as usize;
        if n > MAX_FIELD {
            return Err(DeploymentError::Invalid("field size"));
        }
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| DeploymentError::Invalid("UTF-8"))
    }
}

pub fn write_manifest(path: &Path, manifest: &DeploymentManifest) -> Result<(), DeploymentError> {
    crate::shared::configure::validate_planned_file(path)
        .map_err(|_| DeploymentError::Invalid("unsafe file path"))?;
    crate::fsutil::atomic_replace(path, &encode_manifest(manifest)?, 0o600)?;
    Ok(())
}
pub fn read_manifest(path: &Path) -> Result<DeploymentManifest, DeploymentError> {
    crate::shared::configure::validate_planned_file(path)
        .map_err(|_| DeploymentError::Invalid("unsafe file path"))?;
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file()
        || metadata.permissions().mode() & 0o077 != 0
        || metadata.len() > MAX_SIZE as u64
        || metadata.nlink() != 1
        || metadata.uid() != effective_uid()
    {
        return Err(DeploymentError::Invalid(
            "private caller-owned regular file required",
        ));
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take((MAX_SIZE + 1) as u64)
        .read_to_end(&mut bytes)?;
    decode_manifest(&bytes)
}
