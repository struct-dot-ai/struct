//! Requests Struct sends for an installation's own checks and scrapes, such as a synthetic
//! monitor's request or a metric scrape: [`JobHttp`].
//!
//! Each kind of job has a [`JobHttp`] of its own, made from its own settings: the networks it may
//! reach although they are not public, and the certificate authorities it trusts besides the
//! bundled public ones. No kind inherits another's, nor the webhook sender's.
//!
//! - **Where.** `http://` and `https://` addresses without a user name or password. A host name is
//!   resolved with the caller's resolver, and every address it resolves to must be public or in the
//!   job's networks: one that is not refuses the request, and so does an empty answer. Some places
//!   are never reached, whatever the networks allow: `localhost` and the cloud metadata names
//!   [`crate::destination`] refuses, link-local addresses (where cloud metadata services answer), a
//!   few metadata addresses outside them, and unspecified, broadcast and multicast addresses. An
//!   IPv4-mapped or NAT64 (`64:ff9b::/96`) address is judged as the IPv4 address it carries too.
//! - **The dial.** Every send checks the address again, and its connection goes only to the
//!   addresses that check allowed: the client resolves the checked name to those and refuses any
//!   other. No proxy from the environment, no redirects followed (a 3xx is returned as it is), no
//!   retries, no kept connections and no decompression: the caller reads the body within its own
//!   limits. HTTP/1.1.
//! - **Errors.** A [`JobError`], with fixed text and a stable kind: never the address, a host, a
//!   header or a transport error's own words, which can quote them.
//! - **Logs.** While a request is made, connected and sent, what the HTTP client and its TLS send
//!   to `tracing` reaches no subscriber. Their `log` records go the same way where a bridge passes
//!   them to `tracing`, as the server's does. Their debug and trace lines name the host, the port
//!   and the addresses. The lookup, the connection's own task and the caller's reading of the
//!   answer are outside this and log as before.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use reqwest::header::HeaderMap;
use reqwest::Method;
use tracing::instrument::WithSubscriber as _;
use tracing::level_filters::LevelFilter;
use tracing::span;
use url::{Host, Url};

use crate::destination::{self, Network, Resolve};

/// The longest address a job is sent to, in bytes.
pub const MAX_URL_BYTES: usize = 8192;

/// IPv4 networks never reached, whatever the job's networks allow.
const BLOCKED_V4: [(Ipv4Addr, u8); 7] = [
    // "This network": 0.0.0.0 reaches the host itself.
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    // Link-local, where cloud metadata services answer.
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    // Cloud metadata and host services outside link-local.
    (Ipv4Addr::new(100, 100, 100, 200), 32),
    (Ipv4Addr::new(168, 63, 129, 16), 32),
    (Ipv4Addr::new(192, 0, 0, 192), 32),
    // Multicast and broadcast.
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    (Ipv4Addr::BROADCAST, 32),
];

/// IPv6 networks never reached, whatever the job's networks allow.
const BLOCKED_V6: [(Ipv6Addr, u8); 5] = [
    (Ipv6Addr::UNSPECIFIED, 128),
    // Link-local.
    (Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10),
    // Multicast.
    (Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0), 8),
    // Cloud metadata services.
    (Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254), 128),
    (Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0023), 128),
];

/// Why a job's request was refused or failed. The text is fixed for each kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobError {
    /// Not an `http://` or `https://` URL with a host, or one that can't be read.
    Url,
    /// A user name or password in the address.
    UserInfo,
    /// A name or address Struct never sends to, whatever the networks allow.
    Blocked,
    /// An address that is not public and that none of the job's networks holds.
    Disallowed,
    /// The host name could not be resolved.
    Dns,
    /// The host name resolved to no address.
    NoAddresses,
    /// A method other than GET or HEAD.
    Method,
    /// A header that would set the request's host, framing or connection.
    Header,
    /// The request did not finish in time.
    Timeout,
    /// The connection could not be made.
    Connect,
    /// The connection's TLS failed: a certificate not trusted, or not for the host.
    Tls,
    /// Any other failure of the request.
    Transport,
}

impl JobError {
    /// A stable word for the kind: `url`, `blocked`, `disallowed`, `dns`, `method`, `header`,
    /// `timeout`, `connect`, `tls` or `transport`.
    pub fn kind(&self) -> &'static str {
        match self {
            JobError::Url | JobError::UserInfo => "url",
            JobError::Blocked => "blocked",
            JobError::Disallowed => "disallowed",
            JobError::Dns | JobError::NoAddresses => "dns",
            JobError::Method => "method",
            JobError::Header => "header",
            JobError::Timeout => "timeout",
            JobError::Connect => "connect",
            JobError::Tls => "tls",
            JobError::Transport => "transport",
        }
    }
}

impl fmt::Display for JobError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            JobError::Url => "the address is not an http:// or https:// URL that Struct sends to",
            JobError::UserInfo => "the address must not hold a user name or password",
            JobError::Blocked => "the address is one Struct never sends to",
            JobError::Disallowed => "the address is not public, and no allowed network holds it",
            JobError::Dns => "the host name could not be resolved",
            JobError::NoAddresses => "the host name resolved to no address",
            JobError::Method => "only GET and HEAD requests are sent",
            JobError::Header => {
                "a header that sets the request's host, framing or connection can't be sent"
            }
            JobError::Timeout => "the request did not finish in time",
            JobError::Connect => "the connection could not be made",
            JobError::Tls => "the TLS connection could not be made",
            JobError::Transport => "the request failed",
        })
    }
}

impl std::error::Error for JobError {}

/// Why a file of certificate authorities can't be used. The text names nothing in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthorityError {
    /// A PEM block in it can't be read.
    BadPem,
    /// It holds no certificate.
    NoCertificate,
    /// It holds a certificate a client can't use.
    Unusable,
}

impl fmt::Display for AuthorityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            AuthorityError::BadPem => "holds a PEM block that can't be read",
            AuthorityError::NoCertificate => "holds no PEM certificate",
            AuthorityError::Unusable => "holds a certificate that can't be used",
        })
    }
}

impl std::error::Error for AuthorityError {}

/// How one kind of job's requests go out: the networks they may reach although they are not
/// public, and the certificate authorities they trust besides the bundled public ones. The default
/// reaches public addresses only. Cloning shares the settings.
#[derive(Clone, Default)]
pub struct JobHttp {
    allowed: Arc<Vec<Network>>,
    roots: Arc<Vec<reqwest::Certificate>>,
}

impl fmt::Debug for JobHttp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobHttp")
            .field("allowed_networks", &self.allowed)
            .field("extra_authorities", &self.roots.len())
            .finish()
    }
}

/// Where an address points, as a job's requests read it: its scheme, its host and its port, the
/// scheme's own when none is written. Its `Debug` shows nothing of it.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Origin {
    scheme: String,
    host: String,
    port: u16,
}

impl Origin {
    /// The origin of `url`, refused as a job's request refuses it before any lookup.
    pub fn of(url: &str) -> Result<Origin, JobError> {
        let written = written(url)?;
        Ok(Origin {
            scheme: written.url.scheme().to_owned(),
            host: written.url.host_str().unwrap_or_default().to_owned(),
            port: written.port,
        })
    }
}

impl fmt::Debug for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Origin { .. }")
    }
}

/// An address that passed the checks that need no lookup.
struct Written {
    url: Url,
    host: Target,
    port: u16,
}

enum Target {
    Name(String),
    Address(IpAddr),
}

/// An address that passed every check, with where to connect.
struct Vetted {
    url: Url,
    /// The host name, when the address names one.
    name: Option<String>,
    addresses: Vec<SocketAddr>,
}

impl JobHttp {
    /// Requests that may also reach `allowed`, and trust the certificate authorities in the PEM
    /// text `authorities` besides the public ones. Each certificate is added as a client adds it,
    /// so one that can't be used is refused here rather than at the first request.
    pub fn new(
        allowed: Vec<Network>,
        authorities: Option<&[u8]>,
    ) -> Result<JobHttp, AuthorityError> {
        let mut roots = Vec::new();
        if let Some(pem) = authorities {
            roots =
                reqwest::Certificate::from_pem_bundle(pem).map_err(|_| AuthorityError::BadPem)?;
            if roots.is_empty() {
                return Err(AuthorityError::NoCertificate);
            }
            roots
                .iter()
                .fold(reqwest::Client::builder(), |builder, root| {
                    builder.add_root_certificate(root.clone())
                })
                .build()
                .map_err(|_| AuthorityError::Unusable)?;
        }
        Ok(JobHttp {
            allowed: Arc::new(allowed),
            roots: Arc::new(roots),
        })
    }

    /// The networks these requests may reach although they are not public.
    pub fn allowed_networks(&self) -> &[Network] {
        &self.allowed
    }

    /// How many certificate authorities these requests trust besides the public ones.
    pub fn extra_authorities(&self) -> usize {
        self.roots.len()
    }

    /// Every check a send makes before it connects, the lookup included: for a save, ahead of
    /// any request. A send checks again.
    pub async fn check(&self, url: &str, resolver: &dyn Resolve) -> Result<(), JobError> {
        self.vet(url, resolver).await.map(|_| ())
    }

    /// Send one GET or HEAD request to `url` with `headers`, checked and pinned to the addresses
    /// the check allowed, and return its answer as it is: a redirect is not followed. `timeout`
    /// holds everything from this call to the end of the answer's body: the lookup, the
    /// connection, the answer and the caller's read of the body.
    pub async fn send(
        &self,
        method: Method,
        url: &str,
        headers: HeaderMap,
        timeout: Duration,
        resolver: &dyn Resolve,
    ) -> Result<reqwest::Response, JobError> {
        let started = Instant::now();
        if method != Method::GET && method != Method::HEAD {
            return Err(JobError::Method);
        }
        if headers.keys().any(|name| refused_header(name.as_str())) {
            return Err(JobError::Header);
        }
        let vetted = tokio::time::timeout(timeout, self.vet(url, resolver))
            .await
            .map_err(|_| JobError::Timeout)??;
        let https = vetted.url.scheme() == "https";
        // The HTTP client and its TLS name where a request goes in their debug and trace lines.
        // What they send to `tracing` while this one is made and sent goes to `UNLOGGED`.
        async move {
            let client = self.client(&vetted)?;
            let request = client.request(method, vetted.url).headers(headers);
            // What is left once the request is made holds the rest: the connection, the answer
            // and its body. None left, and nothing is sent.
            let left = timeout.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Err(JobError::Timeout);
            }
            request
                .timeout(left)
                .send()
                .await
                .map_err(|error| classify(&error, https))
        }
        .with_subscriber(UNLOGGED.clone())
        .await
    }

    async fn vet(&self, url: &str, resolver: &dyn Resolve) -> Result<Vetted, JobError> {
        let written = written(url)?;
        let (name, addresses) = match written.host {
            Target::Address(address) => {
                judge(address, &self.allowed)?;
                (None, vec![address])
            }
            Target::Name(name) => {
                let bare = name.strip_suffix('.').unwrap_or(&name);
                if destination::BLOCKED_HOSTS.contains(&bare) || bare.ends_with(".localhost") {
                    return Err(JobError::Blocked);
                }
                let found = resolver
                    .lookup(&name, written.port)
                    .await
                    .map_err(|_| JobError::Dns)?;
                let mut addresses: Vec<IpAddr> = Vec::new();
                for address in found {
                    if !addresses.contains(&address) {
                        addresses.push(address);
                    }
                }
                if addresses.is_empty() {
                    return Err(JobError::NoAddresses);
                }
                // Every address must pass: a place never reached is named first, then one outside
                // the job's networks.
                let judged: Vec<Result<(), JobError>> = addresses
                    .iter()
                    .map(|address| judge(*address, &self.allowed))
                    .collect();
                if judged.contains(&Err(JobError::Blocked)) {
                    return Err(JobError::Blocked);
                }
                judged.into_iter().collect::<Result<(), JobError>>()?;
                (Some(name), addresses)
            }
        };
        Ok(Vetted {
            url: written.url,
            name,
            addresses: addresses
                .into_iter()
                .map(|address| SocketAddr::new(address, written.port))
                .collect(),
        })
    }

    /// A client for one request, which reaches only `vetted`'s addresses.
    fn client(&self, vetted: &Vetted) -> Result<reqwest::Client, JobError> {
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .pool_max_idle_per_host(0)
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .referer(false)
            .http1_only()
            // The server's certificate, on the answer (`reqwest::tls::TlsInfo`), for a caller that
            // reports how long it stays valid.
            .tls_info(true)
            .dns_resolver(Arc::new(Pinned {
                name: vetted.name.clone(),
                addresses: vetted.addresses.clone(),
            }));
        for root in self.roots.iter() {
            builder = builder.add_root_certificate(root.clone());
        }
        builder.build().map_err(|_| JobError::Transport)
    }
}

/// The `tracing` dispatch a request is made and sent under. It is registered like any other, so
/// when a request is the first to reach a call site, tracing asks the process's subscriber about it
/// too. `Dispatch::none()` is not registered: tracing would ask only it, and keep its "never" for
/// that call site's later lines, whoever writes them.
static UNLOGGED: LazyLock<tracing::Dispatch> = LazyLock::new(|| tracing::Dispatch::new(Unlogged));

/// Takes no span and no event. Its level hint is off, so the highest level the process enables
/// stays what its own subscriber sets.
struct Unlogged;

impl tracing::Subscriber for Unlogged {
    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::OFF)
    }

    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        false
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}

    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}

    fn event(&self, _: &tracing::Event<'_>) {}

    fn enter(&self, _: &span::Id) {}

    fn exit(&self, _: &span::Id) {}
}

/// The checks of `url` that need no lookup.
fn written(url: &str) -> Result<Written, JobError> {
    if url.is_empty()
        || url.len() > MAX_URL_BYTES
        || url
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return Err(JobError::Url);
    }
    let scheme = destination::scheme_of(url);
    if scheme != "http" && scheme != "https" {
        return Err(JobError::Url);
    }
    // The authority as written: a user name is refused even when empty (`http://@host`).
    let authority = url[scheme.len() + 1..]
        .strip_prefix("//")
        .map(|rest| rest.split(['/', '?', '#']).next().unwrap_or(""))
        .unwrap_or("");
    if authority.contains('@') {
        return Err(JobError::UserInfo);
    }
    if authority.is_empty() {
        return Err(JobError::Url);
    }
    let parsed = Url::parse(url).map_err(|_| JobError::Url)?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(JobError::UserInfo);
    }
    let host = match parsed.host() {
        Some(Host::Domain(name)) if !name.is_empty() => Target::Name(name.to_ascii_lowercase()),
        Some(Host::Ipv4(address)) => Target::Address(IpAddr::V4(address)),
        Some(Host::Ipv6(address)) => Target::Address(IpAddr::V6(address)),
        _ => return Err(JobError::Url),
    };
    let port = match parsed.port_or_known_default() {
        Some(port) if port != 0 => port,
        _ => return Err(JobError::Url),
    };
    Ok(Written {
        url: parsed,
        host,
        port,
    })
}

/// Whether a job's request may connect to `address`.
fn judge(address: IpAddr, allowed: &[Network]) -> Result<(), JobError> {
    let carried = carried_v4(address).map(IpAddr::V4);
    let judged = carried.unwrap_or(address);
    if blocked(address) || blocked(judged) {
        return Err(JobError::Blocked);
    }
    let public = destination::is_public(judged);
    if public
        || allowed
            .iter()
            .any(|network| network.contains(address) || network.contains(judged))
    {
        Ok(())
    } else {
        Err(JobError::Disallowed)
    }
}

/// The IPv4 address an IPv4-mapped (`::ffff:a.b.c.d`) or NAT64 (`64:ff9b::a.b.c.d`) address
/// carries.
fn carried_v4(address: IpAddr) -> Option<Ipv4Addr> {
    let IpAddr::V6(v6) = address else {
        return None;
    };
    if let Some(v4) = v6.to_ipv4_mapped() {
        return Some(v4);
    }
    let segments = v6.segments();
    (segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0]).then(|| {
        let bits = u128::from(v6) as u32;
        Ipv4Addr::from(bits)
    })
}

fn blocked(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => BLOCKED_V4.iter().any(|(network, prefix)| {
            let mask = u32::MAX.checked_shl(32 - u32::from(*prefix)).unwrap_or(0);
            u32::from(v4) & mask == u32::from(*network) & mask
        }),
        IpAddr::V6(v6) => BLOCKED_V6.iter().any(|(network, prefix)| {
            let mask = u128::MAX.checked_shl(128 - u32::from(*prefix)).unwrap_or(0);
            u128::from(v6) & mask == u128::from(*network) & mask
        }),
    }
}

/// Headers a job's request never carries from its caller: they would set its host, its framing or
/// its connection.
fn refused_header(name: &str) -> bool {
    matches!(
        name,
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "upgrade"
            | "te"
            | "trailer"
            | "keep-alive"
    ) || name.starts_with("proxy-")
}

/// A failed request's kind, from what reqwest says of it, never from its words.
fn classify(error: &reqwest::Error, https: bool) -> JobError {
    if error.is_timeout() {
        JobError::Timeout
    } else if error.is_connect() {
        if https && tls_failed(error) {
            JobError::Tls
        } else {
            JobError::Connect
        }
    } else {
        JobError::Transport
    }
}

/// Whether a failed `https://` connection failed in its TLS. A connection the operating system
/// refused or could not make fails with its own error and nothing inside it; the TLS library's
/// failures (a certificate not trusted or not for the host, a handshake cut short) carry the TLS
/// error inside an I/O error.
fn tls_failed(error: &reqwest::Error) -> bool {
    let mut cause = std::error::Error::source(error);
    while let Some(current) = cause {
        if current
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.get_ref().is_some())
        {
            return true;
        }
        cause = current.source();
    }
    false
}

/// The client's resolver for one request: the checked name to the checked addresses, and nothing
/// else.
struct Pinned {
    name: Option<String>,
    addresses: Vec<SocketAddr>,
}

impl reqwest::dns::Resolve for Pinned {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let found = match &self.name {
            Some(pinned) if pinned.eq_ignore_ascii_case(name.as_str()) => {
                Some(self.addresses.clone())
            }
            _ => None,
        };
        Box::pin(async move {
            match found {
                Some(addresses) => Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs),
                None => Err("only the checked host name is resolved".into()),
            }
        })
    }
}

#[cfg(test)]
mod tests;
