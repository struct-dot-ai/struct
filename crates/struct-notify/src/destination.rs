//! Where a webhook may be sent.
//!
//! A webhook's address is written by whoever configures the receiver, and the server sends to it
//! from inside the installation's network. So, as Struct's webhooks always have:
//!
//! - only `https://` addresses, without credentials in them;
//! - never `localhost` or a cloud metadata host by name;
//! - only public addresses: every address the name resolves to is checked when the message is
//!   sent, not only when the receiver was saved, and the connection is made to exactly the
//!   addresses checked, so a DNS answer that changes in between can't point it inward.
//!
//! An address is public as the IANA special-purpose registries say, plus the shared address space
//! `100.64.0.0/10`; an IPv4-mapped IPv6 address is judged as its IPv4 address. The installer can
//! name networks of its own that webhooks may reach as well ([`Network`]), for receivers inside
//! its network. Every refusal is permanent: the address will not become safe by retrying.

use std::fmt;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::pin::Pin;
use std::str::FromStr;

use url::{Host, Url};

/// A boxed future, as the traits of this crate return.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Names never sent to, whatever they resolve to.
pub(crate) const BLOCKED_HOSTS: [&str; 5] = [
    "localhost",
    "metadata",
    "metadata.google.internal",
    "metadata.googleapis.com",
    "fd00:ec2::254",
];

/// Why a webhook address was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    /// A stable word for what failed: `bad_scheme`, `missing_hostname`, `invalid_port`,
    /// `url_userinfo_forbidden`, `blocked_literal_host`, `unsafe_ip_literal`, `unsafe_resolved_ip`,
    /// `dns_resolution_failed`, `no_dns_records` or `invalid_url`.
    pub reason: &'static str,
    /// What to tell a person. It names the host, never the path or the query.
    pub message: String,
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refused {}

fn refused(reason: &'static str, message: String) -> Refused {
    Refused { reason, message }
}

/// A network the installer lets webhooks reach although it is not public: `10.0.0.0/8`,
/// `fd00::/8`, or one address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Network {
    address: IpAddr,
    prefix: u8,
}

impl Network {
    /// Whether `address` is in this network. An IPv4-mapped IPv6 address is in an IPv4 network
    /// when its IPv4 address is.
    pub fn contains(&self, address: IpAddr) -> bool {
        let address = match self.address {
            IpAddr::V4(_) => unmapped(address),
            IpAddr::V6(_) => address,
        };
        match (self.address, address) {
            (IpAddr::V4(network), IpAddr::V4(address)) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                u32::from(network) & mask == u32::from(address) & mask
            }
            (IpAddr::V6(network), IpAddr::V6(address)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                u128::from(network) & mask == u128::from(address) & mask
            }
            _ => false,
        }
    }
}

impl FromStr for Network {
    type Err = String;

    fn from_str(text: &str) -> Result<Network, String> {
        let text = text.trim();
        let (address, prefix) = match text.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (text, None),
        };
        let address: IpAddr = address
            .parse()
            .map_err(|_| format!("{text:?} is not an IP address or network"))?;
        let longest = if address.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            None => longest,
            Some(prefix) => prefix
                .parse::<u8>()
                .ok()
                .filter(|prefix| *prefix <= longest)
                .ok_or_else(|| format!("{text:?} has a prefix length that doesn't fit"))?,
        };
        // An IPv4-mapped network (`::ffff:10.0.0.0/104`) is the IPv4 network it maps
        // (`10.0.0.0/8`), so it holds IPv4 addresses and their mapped forms alike.
        if let IpAddr::V6(v6) = address {
            if let (Some(v4), true) = (v6.to_ipv4_mapped(), prefix >= 96) {
                return Ok(Network {
                    address: IpAddr::V4(v4),
                    prefix: prefix - 96,
                });
            }
        }
        Ok(Network { address, prefix })
    }
}

impl fmt::Display for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.address, self.prefix)
    }
}

/// Resolves a host name to its addresses.
pub trait Resolve: Send + Sync {
    /// Every address `host` resolves to, in the resolver's order.
    fn lookup<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> BoxFuture<'a, std::io::Result<Vec<IpAddr>>>;
}

/// The operating system's resolver.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemResolver;

impl Resolve for SystemResolver {
    fn lookup<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> BoxFuture<'a, std::io::Result<Vec<IpAddr>>> {
        Box::pin(async move {
            let found = tokio::net::lookup_host((host, port)).await?;
            Ok(found.map(|address| address.ip()).collect())
        })
    }
}

/// A webhook address that passed the checks, with the addresses to connect to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checked {
    pub url: Url,
    /// The host name, when the address names one rather than an IP address.
    pub domain: Option<String>,
    /// Where to connect: every address the name resolved to, each checked.
    pub addresses: Vec<IpAddr>,
}

/// The checks that need no DNS, as a receiver is saved: `https://`, a host, a valid port, no
/// credentials, not a blocked name, not a non-public IP address (unless the installer allows it).
pub fn check_written(url: &str, allowed: &[Network]) -> Result<Url, Refused> {
    check_parts(url, allowed).map(|(url, _)| url)
}

/// Every check, as a message is sent: [`check_written`], then the name resolved and every address
/// it resolves to checked.
pub async fn check(
    url: &str,
    allowed: &[Network],
    resolver: &dyn Resolve,
) -> Result<Checked, Refused> {
    let (url, host) = check_parts(url, allowed)?;
    let domain = match host {
        HostKind::Address(address) => {
            return Ok(Checked {
                url,
                domain: None,
                addresses: vec![address],
            })
        }
        HostKind::Domain(domain) => domain,
    };
    let port = url.port_or_known_default().unwrap_or(443);
    let found = resolver.lookup(&domain, port).await.map_err(|error| {
        refused(
            "dns_resolution_failed",
            format!("webhook URL host {domain:?} could not be resolved: {error}"),
        )
    })?;
    let mut addresses: Vec<IpAddr> = Vec::new();
    for address in found {
        if !addresses.contains(&address) {
            addresses.push(address);
        }
    }
    for address in &addresses {
        if !is_allowed(*address, allowed) {
            return Err(refused(
                "unsafe_resolved_ip",
                format!(
                    "webhook URL host {domain:?} resolves to non-public IP {address} ({})",
                    describe(*address)
                ),
            ));
        }
    }
    if addresses.is_empty() {
        return Err(refused(
            "no_dns_records",
            format!("webhook URL host {domain:?} returned no usable A/AAAA records"),
        ));
    }
    Ok(Checked {
        url,
        domain: Some(domain),
        addresses,
    })
}

enum HostKind {
    Domain(String),
    Address(IpAddr),
}

fn check_parts(url: &str, allowed: &[Network]) -> Result<(Url, HostKind), Refused> {
    let url = url.trim();
    let scheme = scheme_of(url);
    if scheme != "https" {
        return Err(refused(
            "bad_scheme",
            format!("webhook URL must use https:// (got scheme {scheme:?})"),
        ));
    }
    // The authority as written: credentials are refused even when empty (`https://@host`).
    let rest = &url[scheme.len() + 1..];
    let authority = rest
        .strip_prefix("//")
        .map(|rest| rest.split(['/', '?', '#']).next().unwrap_or(""))
        .unwrap_or("");
    let parsed = Url::parse(url).map_err(|error| match error {
        url::ParseError::InvalidPort => refused(
            "invalid_port",
            "webhook URL port is not a valid port number".into(),
        ),
        url::ParseError::EmptyHost => refused(
            "missing_hostname",
            "webhook URL must include a hostname".into(),
        ),
        other => refused("invalid_url", format!("webhook URL can't be read: {other}")),
    })?;
    if authority.is_empty() {
        return Err(refused(
            "missing_hostname",
            "webhook URL must include a hostname".into(),
        ));
    }
    if authority.contains('@') {
        return Err(refused(
            "url_userinfo_forbidden",
            "webhook URL must not embed credentials (user:pass@); use the secret instead".into(),
        ));
    }
    let host = match parsed.host() {
        Some(Host::Domain(domain)) => HostKind::Domain(domain.to_ascii_lowercase()),
        Some(Host::Ipv4(address)) => HostKind::Address(IpAddr::V4(address)),
        Some(Host::Ipv6(address)) => HostKind::Address(IpAddr::V6(address)),
        None => {
            return Err(refused(
                "missing_hostname",
                "webhook URL must include a hostname".into(),
            ))
        }
    };
    match &host {
        HostKind::Domain(domain) => {
            if domain.is_empty() {
                return Err(refused(
                    "missing_hostname",
                    "webhook URL must include a hostname".into(),
                ));
            }
            if BLOCKED_HOSTS.contains(&domain.as_str()) {
                return Err(refused(
                    "blocked_literal_host",
                    format!("webhook URL host {domain:?} is on the blocklist"),
                ));
            }
        }
        HostKind::Address(address) => {
            if BLOCKED_HOSTS.contains(&address.to_string().as_str()) {
                return Err(refused(
                    "blocked_literal_host",
                    format!(
                        "webhook URL host {:?} is on the blocklist",
                        address.to_string()
                    ),
                ));
            }
            if !is_allowed(*address, allowed) {
                return Err(refused(
                    "unsafe_ip_literal",
                    format!(
                        "webhook URL host {:?} resolves to a non-public IP ({})",
                        address.to_string(),
                        describe(*address)
                    ),
                ));
            }
        }
    }
    Ok((parsed, host))
}

/// The scheme as written, in lower case; empty when there is none.
pub(crate) fn scheme_of(url: &str) -> String {
    let Some((scheme, _)) = url.split_once(':') else {
        return String::new();
    };
    let valid = scheme
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "+-.".contains(character));
    if valid {
        scheme.to_ascii_lowercase()
    } else {
        String::new()
    }
}

/// Whether a webhook may connect to `address`: it is public, or in a network the installer named.
pub fn is_allowed(address: IpAddr, allowed: &[Network]) -> bool {
    is_public(address) || allowed.iter().any(|network| network.contains(address))
}

/// Whether `address` is public.
pub fn is_public(address: IpAddr) -> bool {
    match unmapped(address) {
        IpAddr::V4(address) => is_public_v4(address),
        IpAddr::V6(address) => is_public_v6(address),
    }
}

/// The IPv4 address an IPv4-mapped IPv6 address (`::ffff:a.b.c.d`) stands for; others unchanged.
fn unmapped(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => address,
        },
        v4 => v4,
    }
}

/// IPv4 blocks that are not globally reachable (IANA's special-purpose registry).
const NOT_GLOBAL_V4: [(u32, u8); 14] = [
    (0x0000_0000, 8),  // 0.0.0.0/8
    (0x0a00_0000, 8),  // 10.0.0.0/8
    (0x7f00_0000, 8),  // 127.0.0.0/8
    (0xa9fe_0000, 16), // 169.254.0.0/16
    (0xac10_0000, 12), // 172.16.0.0/12
    (0xc000_0000, 24), // 192.0.0.0/24
    (0xc000_00aa, 31), // 192.0.0.170/31
    (0xc000_0200, 24), // 192.0.2.0/24
    (0xc0a8_0000, 16), // 192.168.0.0/16
    (0xc612_0000, 15), // 198.18.0.0/15
    (0xc633_6400, 24), // 198.51.100.0/24
    (0xcb00_7100, 24), // 203.0.113.0/24
    (0xf000_0000, 4),  // 240.0.0.0/4
    (0xffff_ffff, 32), // 255.255.255.255/32
];
/// Globally reachable addresses inside those blocks.
const GLOBAL_V4: [(u32, u8); 2] = [
    (0xc000_0009, 32), // 192.0.0.9/32
    (0xc000_000a, 32), // 192.0.0.10/32
];

fn in_v4(address: Ipv4Addr, (network, prefix): (u32, u8)) -> bool {
    let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
    u32::from(address) & mask == network & mask
}

fn is_public_v4(address: Ipv4Addr) -> bool {
    let not_global = NOT_GLOBAL_V4.iter().any(|block| in_v4(address, *block))
        && !GLOBAL_V4.iter().any(|block| in_v4(address, *block));
    let shared = in_v4(address, (0x6440_0000, 10)); // 100.64.0.0/10
    let multicast = in_v4(address, (0xe000_0000, 4)); // 224.0.0.0/4
    !(not_global || shared || multicast)
}

/// IPv6 blocks that are not globally reachable (IANA's special-purpose registry).
const NOT_GLOBAL_V6: [(u128, u8); 11] = [
    (1, 128),                     // ::1/128
    (0, 128),                     // ::/128
    (0xffff_0000_0000, 96),       // ::ffff:0:0/96
    (0x0064_ff9b_0001 << 80, 48), // 64:ff9b:1::/48
    (0x0100 << 112, 64),          // 100::/64
    (0x2001 << 112, 23),          // 2001::/23
    (0x2001_0db8 << 96, 32),      // 2001:db8::/32
    (0x2002 << 112, 16),          // 2002::/16
    (0x3fff << 112, 20),          // 3fff::/20
    (0xfc00 << 112, 7),           // fc00::/7
    (0xfe80 << 112, 10),          // fe80::/10
];
/// Globally reachable addresses inside those blocks.
const GLOBAL_V6: [(u128, u8); 6] = [
    ((0x2001_0001 << 96) | 1, 128), // 2001:1::1/128
    ((0x2001_0001 << 96) | 2, 128), // 2001:1::2/128
    (0x2001_0003 << 96, 32),        // 2001:3::/32
    (0x2001_0004_0112 << 80, 48),   // 2001:4:112::/48
    (0x2001_0020 << 96, 28),        // 2001:20::/28
    (0x2001_0030 << 96, 28),        // 2001:30::/28
];
/// Blocks the IETF reserves, besides the allocated unicast and multicast space.
const RESERVED_V6: [(u128, u8); 15] = [
    (0, 8),             // ::/8
    (0x0100 << 112, 8), // 100::/8
    (0x0200 << 112, 7), // 200::/7
    (0x0400 << 112, 6), // 400::/6
    (0x0800 << 112, 5), // 800::/5
    (0x1000 << 112, 4), // 1000::/4
    (0x4000 << 112, 3), // 4000::/3
    (0x6000 << 112, 3), // 6000::/3
    (0x8000 << 112, 3), // 8000::/3
    (0xa000 << 112, 3), // a000::/3
    (0xc000 << 112, 3), // c000::/3
    (0xe000 << 112, 4), // e000::/4
    (0xf000 << 112, 5), // f000::/5
    (0xf800 << 112, 6), // f800::/6
    (0xfe00 << 112, 9), // fe00::/9
];

fn in_v6(address: Ipv6Addr, (network, prefix): (u128, u8)) -> bool {
    let mask = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
    u128::from(address) & mask == network & mask
}

fn is_public_v6(address: Ipv6Addr) -> bool {
    let not_global = NOT_GLOBAL_V6.iter().any(|block| in_v6(address, *block))
        && !GLOBAL_V6.iter().any(|block| in_v6(address, *block));
    let link_local = in_v6(address, (0xfe80 << 112, 10));
    let multicast = in_v6(address, (0xff00 << 112, 8));
    let reserved = RESERVED_V6.iter().any(|block| in_v6(address, *block));
    !(not_global || link_local || multicast || reserved)
}

/// Which kind of non-public range an address is in, for the refusal's message.
fn describe(address: IpAddr) -> &'static str {
    let address = unmapped(address);
    if address.is_loopback() {
        "loopback"
    } else if match address {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => in_v6(v6, (0xfe80 << 112, 10)),
    } {
        "link-local"
    } else if !is_public(address) && !address.is_multicast() && !address.is_unspecified() {
        "private"
    } else if address.is_multicast() {
        "multicast"
    } else if address.is_unspecified() {
        "unspecified"
    } else {
        "non-public"
    }
}

#[cfg(test)]
mod tests;
