//! One HTTP attempt to Struct, with `ureq` over `rustls` and the `ring` provider: no OpenSSL, so
//! nothing here can clash with the host's own TLS.
//!
//! **Proxy and trust are the host's.** On CPython the configuration poller resolves them with
//! `requests`' own functions on every poll and hands them over as a [`Routing`] set. Building a
//! set's client is the only place `ureq` looks at the environment (its default configuration
//! reads the proxy variables, which [`Routing::client`] then overrides), so it runs on a host
//! thread where the host's own environment writes cannot race the read (CPython: the poller's
//! thread, with the interpreter lock held, so Python's `os.environ` writes cannot). A sender
//! thread never builds a client or reads proxy or trust variables (name resolution still reads
//! the C library's own, such as `RES_OPTIONS`). The user agent is the host's too.
//!
//! **One pool per routing set.** Every attempt uses the set current when it starts. A sender drops
//! its old client before its next attempt on a newer set; an attempt already in flight finishes
//! on its old set. The old pool closes when its last owner drops it, so an idle sender may keep
//! that pool until it gets another batch or shuts down.
#![forbid(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceResponse;
use prost::Message;
use ureq::http::{HeaderName, HeaderValue, Uri};
use ureq::tls::{parse_pem, Certificate, PemItem, RootCerts, TlsConfig, TlsProvider};
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::time::Duration as Wait;
use ureq::unversioned::transport::{
    Buffers, ConnectProxyConnector, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout,
    RustlsConnector, ShutdownHandle, Transport,
};

use super::host_trust::HostTrust;
use super::retry::CONNECT_TIMEOUT;
use crate::delivery_socket::DeliverySocket;

/// A reply's body is read up to this, for OTLP's partial-success count; past it the count is
/// unknown, and the records count as accepted with a note.
const MAX_RESPONSE_BYTES: u64 = 64 << 10;
/// How long a set's idle connection may wait for its next batch.
const MAX_IDLE_AGE: Duration = Duration::from_secs(90);
/// The user agent this crate's tests send.
#[cfg(test)]
pub const TEST_USER_AGENT: &str = "struct-delivery-core-test";
/// Ingest's compact Observation batch route.
pub const COMPACT: &str = "application/octet-stream";

/// Why an attempt failed. A bounded set: it labels the export self-metric (`error.type`) and the
/// failure reason the configuration request reports, so it never carries a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// An HTTP answer outside 2xx.
    Status(u16),
    /// The request can never be sent: a bad URL or header.
    InvalidRequest,
    /// The routing set's client could not be built: no trust roots for HTTPS, an invalid proxy,
    /// or a SOCKS proxy (never used).
    Setup,
    DnsFailed,
    ConnectTimeout,
    /// The whole attempt ran past its timeout after connecting.
    RequestTimeout,
    ConnectionRefused,
    ConnectionReset,
    /// The server's certificate does not chain to a trusted root.
    TlsUntrusted,
    /// The certificate is not for the host connected to.
    TlsNameMismatch,
    Tls,
    Proxy,
    Protocol,
    Io,
    Other,
}

impl Reason {
    /// The `error.type` the export self-metric already uses for the same failure in today's
    /// Python sender (`export._export_error_type`), so a dashboard keeps one vocabulary.
    pub fn metric(self) -> String {
        let name = match self {
            Self::Status(code) => return code.to_string(),
            Self::InvalidRequest | Self::Setup => "invalid_request",
            Self::DnsFailed => "requests.exceptions.ConnectionError",
            Self::ConnectTimeout => "requests.exceptions.ConnectTimeout",
            Self::RequestTimeout => "requests.exceptions.ReadTimeout",
            // `requests` wraps a refused or reset connection, a protocol error and any other
            // socket error in its `ConnectionError`, so today's sender reports that name.
            Self::ConnectionRefused | Self::ConnectionReset | Self::Protocol | Self::Io => {
                "requests.exceptions.ConnectionError"
            }
            Self::TlsUntrusted | Self::TlsNameMismatch | Self::Tls => {
                "requests.exceptions.SSLError"
            }
            Self::Proxy => "requests.exceptions.ProxyError",
            Self::Other => "other",
        };
        name.to_owned()
    }

    /// A finer name, for the configuration request's last failure: a wrong CA and a host-name
    /// mismatch are told apart here (a dead proxy and a dead receiver still are not).
    pub fn code(self) -> String {
        let name = match self {
            Self::Status(code) => return format!("http_{code}"),
            Self::InvalidRequest => "invalid_request",
            Self::Setup => "setup",
            Self::DnsFailed => "dns",
            Self::ConnectTimeout => "connect_timeout",
            Self::RequestTimeout => "request_timeout",
            Self::ConnectionRefused => "connection_refused",
            Self::ConnectionReset => "connection_reset",
            Self::TlsUntrusted => "tls_untrusted",
            Self::TlsNameMismatch => "tls_name_mismatch",
            Self::Tls => "tls",
            Self::Proxy => "proxy",
            Self::Protocol => "protocol",
            Self::Io => "io",
            Self::Other => "other",
        };
        name.to_owned()
    }
}

/// What one attempt came to.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Answer {
    /// 2xx. `rejected` is OTLP's partial-success count, `None` when the reply couldn't be read.
    Accepted { rejected: Option<u64> },
    /// Worth another attempt after backoff: 429, 502, 503, 504, or a transport failure.
    /// `maybe_delivered`: the request may have reached the server, so "not acknowledged" does not
    /// prove "not stored".
    Retryable {
        retry_after: Option<f64>,
        maybe_delivered: bool,
        reason: Reason,
    },
    /// Final: no attempt will do better.
    Rejected { reason: Reason },
    /// The batch's send gate refused it just before its first write: nothing of it was sent,
    /// and it settles `retired` at once.
    Withdrawn,
}

/// Where a batch goes: the URL and Struct's headers (the key among them). Checked when built, so
/// a request can always be assembled from it.
#[derive(Clone)]
pub struct Route {
    uri: Uri,
    headers: Vec<(HeaderName, HeaderValue)>,
    content_type: &'static str,
}

impl Route {
    /// `None` when the URL or a header can never be sent. `content_type` is the body's: the
    /// compact route's `application/octet-stream` (`COMPACT`).
    pub fn new(
        url: &str,
        headers: &[(String, String)],
        content_type: &'static str,
    ) -> Option<Self> {
        let uri: Uri = url.parse().ok()?;
        // No credentials in the URL: `requests` percent-decodes them into its own Basic header
        // and `ureq` would send them as written, so such an endpoint is refused
        // (`configure_delivery` answers false).
        if !matches!(uri.scheme_str(), Some("http" | "https"))
            || uri.host().is_none()
            || !explicit_port_is_valid(&uri)
            || uri
                .authority()
                .is_some_and(|authority| authority.as_str().contains('@'))
        {
            return None;
        }
        let headers = headers
            .iter()
            .map(|(name, value)| {
                Some((
                    HeaderName::from_bytes(name.as_bytes()).ok()?,
                    HeaderValue::from_str(value).ok()?,
                ))
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            uri,
            headers,
            content_type,
        })
    }
}

/// A port written in the URL must be a number from 1 to 65535, as `requests` requires; `ureq`
/// would otherwise drop a malformed one (`:99999`, `:abc`) and use the scheme's default. An empty
/// one (`host:`) means the default, as in `requests`. Port 0, which `requests` would replace with
/// the default and `ureq` would try to connect to, is refused.
fn explicit_port_is_valid(uri: &Uri) -> bool {
    let Some(authority) = uri.authority() else {
        return false;
    };
    let host_port = authority.as_str().rsplit('@').next().unwrap_or_default();
    let port = match host_port.strip_prefix('[') {
        Some(bracketed) => match bracketed.split_once(']') {
            Some((_, "")) => None,
            Some((_, after)) => match after.strip_prefix(':') {
                Some(port) => Some(port),
                None => return false,
            },
            None => return false,
        },
        None => host_port.split_once(':').map(|(_, port)| port),
    };
    match port {
        None | Some("") => true,
        Some(port) => {
            port.bytes().all(|byte| byte.is_ascii_digit())
                && port.parse::<u16>().is_ok_and(|port| port > 0)
        }
    }
}

/// One routing set as the host resolved it (CPython: Python, with `requests`): the proxy for Struct's URL (`NO_PROXY` already
/// applied, credentials in the URL) and the trusted roots: the CA file or directory `requests`
/// would use and the operating system's store.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Routing {
    pub proxy: Option<String>,
    pub ca_files: Vec<String>,
    pub ca_dirs: Vec<String>,
}

/// A routing set's client: its pool. `Err` keeps why it could not be built; every attempt on it
/// then fails as `Setup`, retried, so a fixed environment is picked up at the next poll.
pub struct Client {
    agent: Result<ureq::Agent, ()>,
    /// Whether attempts go through a proxy: a failure setting one up is the proxy's.
    proxied: bool,
}

/// The certificates in PEM `bundles` (other PEM items are skipped), for a host that reads its trust
/// files itself (Ruby). CPU only, in proportion to the bytes given.
pub fn roots_from_pem<B: AsRef<[u8]>>(bundles: &[B]) -> Vec<Certificate<'static>> {
    let mut certs = Vec::new();
    for pem in bundles {
        for item in parse_pem(pem.as_ref()) {
            if let Ok(PemItem::Certificate(cert)) = item {
                certs.push(cert.to_owned());
            }
        }
    }
    certs
}

impl Routing {
    /// The trust roots, read from disk. Runs with the host's lock released (CPython: the GIL).
    pub fn roots(&self) -> Vec<Certificate<'static>> {
        let mut pems = Vec::new();
        for path in &self.ca_files {
            if let Ok(bytes) = std::fs::read(path) {
                pems.push(bytes);
            }
        }
        for dir in &self.ca_dirs {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if let Ok(bytes) = std::fs::read(entry.path()) {
                    pems.push(bytes);
                }
            }
        }
        roots_from_pem(&pems)
    }

    /// Builds this set's client from `roots`, sending `user_agent` on every request (CPython:
    /// `struct-sdk-python-native`). Call where the host's own writes to the environment can't
    /// run at the same time (CPython: with the interpreter lock held): `ureq`'s default
    /// configuration reads the proxy variables.
    pub fn client(
        &self,
        roots: Vec<Certificate<'static>>,
        https: bool,
        user_agent: &str,
    ) -> Client {
        Client {
            agent: self.agent(roots, https, user_agent),
            proxied: self.proxy.is_some(),
        }
    }

    fn agent(
        &self,
        roots: Vec<Certificate<'static>>,
        https: bool,
        user_agent: &str,
    ) -> Result<ureq::Agent, ()> {
        let mut tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            // Passed explicitly: this provider is always the one used, and no process-wide default
            // provider is installed (`ureq` still looks one up, which installs nothing).
            .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()));
        if https && roots.is_empty() {
            return Err(());
        }
        // Always these roots, never `ureq`'s default (its bundled roots are not built in): an
        // `http://` endpoint behind an `https://` proxy still has a trust store to check against.
        tls = tls.root_certs(RootCerts::Specific(Arc::new(roots)));
        let config = ureq::Agent::config_builder()
            .tls_config(tls.build())
            .proxy(self.connect_proxy()?)
            .http_status_as_error(false)
            // No redirect is followed: a 3xx comes back as an answer, which `classify` refuses.
            .max_redirects(0)
            .max_idle_connections(2)
            .max_idle_connections_per_host(2)
            .max_idle_age(MAX_IDLE_AGE)
            .user_agent(user_agent)
            .accept_encoding("identity")
            .build();
        // `ureq`'s own chain, with `Bounded` over every connection it makes: the proxy's too,
        // since a CONNECT proxy is reached through this same chain.
        let connector =
            ().chain(ConnectProxyConnector::default())
                .chain(Clamped(DeadlineTcp))
                .chain(Bounded)
                .chain(RustlsConnector::default())
                .chain(Written);
        Ok(ureq::Agent::with_parts(config, connector, BoundedResolver))
    }

    fn connect_proxy(&self) -> Result<Option<ureq::Proxy>, ()> {
        let Some(url) = &self.proxy else {
            return Ok(None);
        };
        let proxy = ureq::Proxy::new(url).map_err(|_| ())?;
        // Only a CONNECT proxy: `ureq` opens a SOCKS proxy with its own transport, which gives each
        // partial write its whole timeout again. A malformed port would use the default.
        if !matches!(
            proxy.protocol(),
            ureq::ProxyProtocol::Http | ureq::ProxyProtocol::Https
        ) || !explicit_port_is_valid(proxy.uri())
        {
            return Err(());
        }
        Ok(Some(proxy))
    }

    /// A client whose server chains `trust`'s host judges (Ruby: with Net::HTTP's OpenSSL),
    /// either directly or after CONNECT through a plain HTTP proxy.
    pub fn host_trusted_client(&self, trust: Arc<HostTrust>, user_agent: &str) -> Client {
        Client {
            agent: self.host_trusted_agent(trust, user_agent),
            proxied: self.proxy.is_some(),
        }
    }

    fn host_trusted_agent(
        &self,
        trust: Arc<HostTrust>,
        user_agent: &str,
    ) -> Result<ureq::Agent, ()> {
        let proxy = self.connect_proxy()?;
        if proxy
            .as_ref()
            .is_some_and(|p| p.protocol() != ureq::ProxyProtocol::Http)
        {
            return Err(());
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls = super::host_trust::config(Arc::clone(&trust), Arc::clone(&provider)).ok_or(())?;
        let config = ureq::Agent::config_builder()
            .tls_config(
                TlsConfig::builder()
                    .provider(TlsProvider::Rustls)
                    .unversioned_rustls_crypto_provider(provider)
                    .build(),
            )
            .proxy(proxy)
            .http_status_as_error(false)
            .max_redirects(0)
            .max_idle_connections(2)
            .max_idle_connections_per_host(2)
            .max_idle_age(MAX_IDLE_AGE)
            .user_agent(user_agent)
            .accept_encoding("identity")
            .build();
        let connector =
            ().chain(ConnectProxyConnector::default())
                .chain(Clamped(DeadlineTcp))
                .chain(Bounded)
                .chain(super::host_trust::Tls { config: tls, trust })
                .chain(Written);
        Ok(ureq::Agent::with_parts(config, connector, BoundedResolver))
    }
}

thread_local! {
    /// The sender thread's current attempt, for the length of one request (`Attempt`): when it
    /// must end, when its connecting must end, whether a request was written to the receiver,
    /// and the flag shutdown reads for that.
    static ATTEMPT_ENDS: Cell<Option<Instant>> = const { Cell::new(None) };
    static CONNECT_ENDS: Cell<Option<Instant>> = const { Cell::new(None) };
    static CONNECTED: Cell<bool> = const { Cell::new(false) };
    static WIRE: RefCell<Option<Arc<Wire>>> = const { RefCell::new(None) };
    /// The batch's send gate, asked before the attempt's first write to the receiver.
    static GATE: RefCell<Option<super::SendGate>> = const { RefCell::new(None) };
    /// The attempt's own URI: a connection to a proxy, or a tunnel still being set up through
    /// one, is not a connection to it.
    static TARGET: RefCell<String> = const { RefCell::new(String::new()) };
    /// A name lookup failed in this attempt (the receiver's or a proxy's): a plain I/O error
    /// before connecting is then the lookup's, not the proxy's.
    static LOOKUP_FAILED: Cell<bool> = const { Cell::new(false) };
    /// The batch's send gate refused it just before the first write: nothing was sent.
    static WITHDRAWN: Cell<bool> = const { Cell::new(false) };
    /// A wait on the host (`host_wait`) ended at the attempt's end, not the host's answer.
    static CUT: Cell<bool> = const { Cell::new(false) };
}

/// A wait on the host stops at `limit` or the attempt's end. Certificate trust is part of
/// connecting; the first-write fence runs after the connection is ready, even from the pool.
pub(crate) fn host_wait(limit: Duration, connecting: bool) -> Duration {
    let ends = match (
        ATTEMPT_ENDS.get(),
        if connecting { CONNECT_ENDS.get() } else { None },
    ) {
        (Some(attempt), Some(connect)) => Some(attempt.min(connect)),
        (attempt, connect) => attempt.or(connect),
    };
    ends.map_or(limit, |ends| {
        limit.min(ends.saturating_duration_since(Instant::now()))
    })
}

/// Called when a wait on the host went unanswered: if the attempt's end, not the host, ended it,
/// the attempt fails as a timeout rather than a refusal (`cut`).
pub(crate) fn host_wait_lapsed(limit: Duration, connecting: bool) {
    if host_wait(limit, connecting).is_zero() && ATTEMPT_ENDS.get().is_some() {
        CUT.set(true);
    }
}

/// Whether the attempt's end cut a wait on the host short since the attempt began; clears it.
pub(crate) fn cut() -> bool {
    CUT.replace(false)
}

/// A held batch's delivery state, shared by its sender's HTTP layer and shutdown: nothing of it
/// written, some of its request written (or an earlier attempt may have arrived), or given up at
/// shutdown, either before any was written or after (then counted as possibly delivered, once).
/// Once given up, every later buffer write of it is refused; one already in progress keeps its
/// timeout.
#[derive(Debug, Default)]
pub struct Wire(AtomicU8);

const IDLE: u8 = 0;
const WRITTEN: u8 = 1;
const ABANDONED: u8 = 2;
/// Given up at shutdown after some of it was written: shutdown counted it as possibly
/// delivered, so nothing counts it again and no write of it starts later.
const COUNTED: u8 = 3;

impl Wire {
    /// Before a write of the request: false if shutdown gave the batch up.
    fn mark_written(&self) -> bool {
        matches!(
            self.0
                .compare_exchange(IDLE, WRITTEN, Ordering::AcqRel, Ordering::Acquire),
            Ok(_) | Err(WRITTEN)
        )
    }

    /// Between attempts: whether the batch may have arrived. A batch given up stays given up.
    pub fn set_maybe(&self, maybe: bool) {
        let state = if maybe { WRITTEN } else { IDLE };
        let mut now = self.0.load(Ordering::Acquire);
        while now != ABANDONED && now != COUNTED {
            match self
                .0
                .compare_exchange_weak(now, state, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return,
                Err(seen) => now = seen,
            }
        }
    }

    #[cfg(test)]
    pub fn is_written(&self) -> bool {
        self.0.load(Ordering::Acquire) == WRITTEN
    }

    /// At shutdown's deadline: gives the batch up, so no write of it starts later. True, once, if
    /// some of it may have arrived: shutdown counts it then, and nothing counts it again.
    pub fn abandon(&self) -> bool {
        let mut now = self.0.load(Ordering::Acquire);
        loop {
            let next = match now {
                IDLE => ABANDONED,
                WRITTEN => COUNTED,
                _ => return false,
            };
            match self
                .0
                .compare_exchange(now, next, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return next == COUNTED,
                Err(seen) => now = seen,
            }
        }
    }
}

/// One request on this thread.
struct Attempt;

impl Attempt {
    fn begin(
        target: &Uri,
        timeout: Duration,
        connect: Duration,
        wire: Option<&Arc<Wire>>,
        gate: Option<&super::SendGate>,
    ) -> Self {
        let now = Instant::now();
        ATTEMPT_ENDS.set(Some(now.checked_add(timeout).unwrap_or(now)));
        CONNECT_ENDS.set(Some(now.checked_add(connect).unwrap_or(now)));
        CONNECTED.set(false);
        LOOKUP_FAILED.set(false);
        WITHDRAWN.set(false);
        CUT.set(false);
        WIRE.set(wire.cloned());
        GATE.set(gate.cloned());
        TARGET.with_borrow_mut(|held| {
            held.clear();
            held.push_str(&target.to_string());
        });
        Self
    }

    /// Whether any of the HTTP request was written to the receiver itself (directly, or
    /// through a tunnel a proxy accepted), on a new connection or one reused from the pool. A
    /// failure before that sent nothing; a TLS handshake or a proxy's `CONNECT` is not a request.
    fn connected(&self) -> bool {
        CONNECTED.get()
    }

    /// Whether the batch's send gate refused it before its first write.
    fn withdrawn(&self) -> bool {
        WITHDRAWN.get()
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        ATTEMPT_ENDS.set(None);
        CONNECT_ENDS.set(None);
        WIRE.set(None);
        GATE.set(None);
    }
}

/// Holds every read and write of a connection to the attempt's absolute end, and, until the
/// connection to the receiver is set up, to the end of connecting. `ureq` gives each read of a
/// CONNECT proxy's answer (and of a TLS handshake) the same relative timeout again, so a peer
/// that trickles bytes could otherwise hold a sender far past either limit. It sits below TLS,
/// so the handshake and a proxy's own connection are held too.
#[derive(Debug)]
struct Bounded;

impl<In: Transport> Connector<In> for Bounded {
    type Out = BoundedTransport<In>;

    fn connect(
        &self,
        _details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        Ok(chained.map(BoundedTransport))
    }
}

#[derive(Debug)]
struct BoundedTransport<T>(T);

/// `timeout`, or what is left of the attempt, or of connecting while that lasts, if sooner.
/// The reason stays `ureq`'s, so a cut while connecting reads as a connect timeout.
fn bounded(timeout: NextTimeout) -> Result<NextTimeout, ureq::Error> {
    let ends = match (ATTEMPT_ENDS.get(), CONNECT_ENDS.get()) {
        (Some(attempt), Some(connect)) => Some(attempt.min(connect)),
        (attempt, connect) => attempt.or(connect),
    };
    let Some(ends) = ends else {
        return Ok(timeout);
    };
    let left = ends.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(ureq::Error::Timeout(timeout.reason));
    }
    let sooner = match timeout.after {
        Wait::Exact(after) => left < after,
        Wait::NotHappening => true,
    };
    let mut timeout = timeout;
    if sooner {
        timeout.after = Wait::Exact(left);
    }
    Ok(timeout)
}

impl<T: Transport> Transport for BoundedTransport<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.0.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.0.transmit_output(amount, bounded(timeout)?)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.0.await_input(bounded(timeout)?)
    }

    fn is_open(&mut self) -> bool {
        self.0.is_open()
    }

    fn is_tls(&self) -> bool {
        self.0.is_tls()
    }
}

/// `timeout`, cut to what is left of connecting, for the steps before a socket exists (the
/// lookup of a proxy's name and the TCP connect, to a proxy or the receiver): `ureq` hands a
/// nested proxy connection its original relative timeout.
fn connecting(timeout: NextTimeout) -> Result<NextTimeout, ureq::Error> {
    let Some(ends) = CONNECT_ENDS.get() else {
        return Ok(timeout);
    };
    let left = ends.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(ureq::Error::Timeout(timeout.reason));
    }
    let mut timeout = timeout;
    if match timeout.after {
        Wait::Exact(after) => left < after,
        Wait::NotHappening => true,
    } {
        timeout.after = Wait::Exact(left);
    }
    Ok(timeout)
}

/// A connector that opens a TCP connection, to the receiver or to a CONNECT proxy, with its
/// timeout cut to what is left of connecting.
#[derive(Debug, Default)]
struct Clamped<C>(C);

impl<In: Transport, C: Connector<In>> Connector<In> for Clamped<C> {
    type Out = C::Out;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        if chained.is_some() {
            return self.0.connect(details, chained);
        }
        let clamped = ConnectionDetails {
            uri: details.uri,
            addrs: details.addrs.clone(),
            config: details.config,
            request_level: details.request_level,
            resolver: details.resolver,
            now: details.now,
            timeout: connecting(details.timeout)?,
            current_time: details.current_time.clone(),
            run_connector: details.run_connector.clone(),
            register_shutdown: details.register_shutdown.clone(),
        };
        self.0.connect(&clamped, chained)
    }
}

/// A plain TCP connection, as `ureq`'s own `TcpConnector` makes one, whose every read and write
/// is held to the timeout it was given in all. `ureq`'s transport sets a socket timeout once and
/// then writes in a loop, so a receiver that drains slowly gets that timeout again after each
/// partial write and can hold a sender past its attempt; here each write gets only what is
/// left. No SOCKS proxy is used (`Routing::client` refuses one).
#[derive(Debug, Default)]
struct DeadlineTcp;

impl<In: Transport> Connector<In> for DeadlineTcp {
    type Out = Either<In, DeadlineTcpTransport>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        // A connection an earlier connector already made stands for this one.
        if chained.is_some() {
            return Ok(chained.map(Either::A));
        }
        let stream = Arc::new(connect_any(details)?);
        let weak = Arc::downgrade(&stream);
        let handle: std::sync::Weak<dyn ShutdownHandle> = weak;
        (details.register_shutdown)(handle)?;
        let config = details.config;
        Ok(Some(Either::B(DeadlineTcpTransport {
            stream,
            buffers: LazyBuffers::new(config.input_buffer_size(), config.output_buffer_size()),
        })))
    }
}

/// Tries each resolved address in turn, as `ureq` does, moving on after a refusal or an
/// unreachable address. The connect timeout is shared out as `ureq` shares it: each address gets
/// twice the next one's time, so the first of `k` left gets `2^(k-1) / (2^k - 1)` of what is left.
fn connect_any(details: &ConnectionDetails) -> Result<DeliverySocket, ureq::Error> {
    use std::io::ErrorKind;
    const MIN_PER_ADDRESS: Duration = Duration::from_millis(10);
    let ends = match details.timeout.after {
        Wait::Exact(after) => Instant::now().checked_add(after),
        Wait::NotHappening => None,
    };
    let mut last = None;
    let total = details.addrs.len();
    for (tried, address) in details.addrs.iter().enumerate() {
        let per_address = match ends {
            Some(ends) => {
                let left = ends.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Err(ureq::Error::Timeout(details.timeout.reason));
                }
                let remaining = u32::try_from(total.saturating_sub(tried))
                    .unwrap_or(u32::MAX)
                    .clamp(1, 32);
                let half = 1_u128 << remaining.saturating_sub(1);
                let whole = (1_u128 << remaining).saturating_sub(1).max(1);
                let share = left
                    .as_nanos()
                    .saturating_mul(half)
                    .checked_div(whole)
                    .and_then(|nanos| u64::try_from(nanos).ok())
                    .map_or(left, Duration::from_nanos);
                Some(share.max(MIN_PER_ADDRESS).min(left))
            }
            None => None,
        };
        let connected = crate::delivery_socket::connect(address, per_address);
        match connected {
            Ok(stream) => {
                if details.config.no_delay() {
                    stream.set_nodelay(true)?;
                }
                return Ok(stream);
            }
            Err(error)
                if matches!(
                    error.kind(),
                    ErrorKind::ConnectionRefused
                        | ErrorKind::HostUnreachable
                        | ErrorKind::NetworkUnreachable
                        | ErrorKind::NetworkDown
                        | ErrorKind::AddrNotAvailable
                ) =>
            {
                last = Some(ureq::Error::Io(error));
            }
            Err(error) if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                last = Some(ureq::Error::Timeout(ureq::Timeout::Connect));
            }
            Err(error) => return Err(error.into()),
        }
    }
    Err(last.unwrap_or_else(|| {
        ureq::Error::Io(std::io::Error::new(
            ErrorKind::ConnectionRefused,
            "Connection refused",
        ))
    }))
}

#[derive(Debug)]
struct DeadlineTcpTransport {
    /// Shared (weakly) with the agent's shutdown handle, as `ureq`'s own transport does.
    stream: Arc<DeliverySocket>,
    buffers: LazyBuffers,
}

/// When an I/O step given `timeout` must end; `None` if it has no limit.
fn ends_after(timeout: &NextTimeout) -> Option<Instant> {
    match timeout.after {
        Wait::Exact(after) => Instant::now().checked_add(after),
        Wait::NotHappening => None,
    }
}

/// What is left until `ends`, or the step's timeout once nothing is.
fn left_until(
    ends: Option<Instant>,
    timeout: &NextTimeout,
) -> Result<Option<Duration>, ureq::Error> {
    let Some(ends) = ends else {
        return Ok(None);
    };
    let left = ends.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(ureq::Error::Timeout(timeout.reason));
    }
    Ok(Some(left))
}

/// Sets a socket timeout. macOS can refuse a change once the peer has closed with data unread;
/// the I/O that follows then reports what happened, as in `ureq`.
fn set_timeout(set: std::io::Result<()>) -> Result<(), ureq::Error> {
    match set {
        Err(error)
            if cfg!(target_os = "macos") && error.kind() == std::io::ErrorKind::InvalidInput =>
        {
            Ok(())
        }
        other => Ok(other?),
    }
}

/// A read or write error: a socket timeout is the step's timeout.
fn io_error(error: std::io::Error, timeout: &NextTimeout) -> ureq::Error {
    match error.kind() {
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
            ureq::Error::Timeout(timeout.reason)
        }
        _ => error.into(),
    }
}

impl Transport for DeadlineTcpTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        use std::io::Write;
        let timeout = timeout.for_write();
        let ends = ends_after(&timeout);
        let mut sent = 0_usize;
        while sent < amount {
            let left = left_until(ends, &timeout)?;
            set_timeout(self.stream.set_write_timeout(left))?;
            let Some(output) = self.buffers.output().get(sent..amount) else {
                return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput).into());
            };
            match (&**self.stream).write(output) {
                Ok(0) => return Err(std::io::Error::from(std::io::ErrorKind::WriteZero).into()),
                Ok(written) => sent = sent.saturating_add(written),
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(io_error(error, &timeout)),
            }
        }
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        use std::io::Read;
        let timeout = timeout.for_read();
        let ends = ends_after(&timeout);
        loop {
            let left = left_until(ends, &timeout)?;
            set_timeout(self.stream.set_read_timeout(left))?;
            let input = self.buffers.input_append_buf();
            match (&**self.stream).read(input) {
                Ok(read) => {
                    self.buffers.input_appended(read);
                    return Ok(read > 0);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(io_error(error, &timeout)),
            }
        }
    }

    /// Whether a pooled connection can be used again: nothing unasked-for waiting and not
    /// closed, as `ureq` checks.
    fn is_open(&mut self) -> bool {
        use std::io::Read;
        if self.stream.set_nonblocking(true).is_err() {
            return false;
        }
        let mut byte = [0_u8; 1];
        let open = matches!(
            (&**self.stream).read(&mut byte),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
        );
        open && self.stream.set_nonblocking(false).is_ok()
    }
}

/// The last layer, above TLS: what passes through it is the HTTP request itself. Marks the
/// attempt connected (connecting is over) and, on its first write, written.
#[derive(Debug)]
struct Written;

impl<In: Transport> Connector<In> for Written {
    type Out = WrittenTransport<In>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        let target = TARGET.with_borrow(|target| *target == details.uri.to_string());
        if target && chained.is_some() {
            CONNECT_ENDS.set(None);
        }
        Ok(chained.map(|transport| WrittenTransport { transport, target }))
    }
}

/// `target`: a connection to the receiver itself, not to a proxy. Kept on the connection, so one
/// reused from the pool still says so.
#[derive(Debug)]
struct WrittenTransport<T> {
    transport: T,
    target: bool,
}

impl<T: Transport> Transport for WrittenTransport<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.transport.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        if self.target {
            // The batch's host may have withdrawn it while this attempt connected: then none of
            // it is written. Asked once, before the attempt's first write.
            let refused = !CONNECTED.get()
                && GATE.with_borrow(|gate| gate.as_ref().is_some_and(|gate| !gate(true)));
            if refused && cut() {
                // The host's fence went unanswered until the attempt's end: a timeout, retried,
                // not a withdrawal.
                return Err(ureq::Error::Timeout(timeout.reason));
            }
            if refused {
                WITHDRAWN.set(true);
                return Err(ureq::Error::Io(std::io::Error::other(
                    "the batch was withdrawn before it was written",
                )));
            }
            CONNECT_ENDS.set(None);
            CONNECTED.set(true);
            // Shutdown may have given this batch up while it was still connecting: then nothing
            // more of it is written, so "not delivered" stays true.
            let allowed =
                WIRE.with_borrow(|wire| wire.as_ref().is_none_or(|wire| wire.mark_written()));
            if !allowed {
                return Err(ureq::Error::Io(std::io::Error::other(
                    "the batch was given up at shutdown",
                )));
            }
        }
        self.transport.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.transport.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.transport.is_open()
    }

    fn is_tls(&self) -> bool {
        self.transport.is_tls()
    }
}

/// How many timed name lookups may run at once in this process. `ureq` runs a timed lookup on a
/// thread of its own and leaves it behind at the timeout; a stalled resolver would then gather
/// one thread per attempt. Past this, a lookup fails at once and the batch backs off. Room for
/// both senders, a probe and one lookup still finishing after its attempt gave up.
const MAX_LOOKUPS: u64 = 4;
/// The lookups running, with the fork generation they count for, in one word so both change
/// together: the low 32 bits count, the high 32 bits hold the generation's low bits. A forked
/// child has none of its parent's lookup threads, so a word from another generation counts as
/// zero, and a lookup frees its place only in the generation it took it in.
static LOOKUPS: AtomicU64 = AtomicU64::new(0);

fn lookup_word(generation: u64, count: u64) -> u64 {
    (generation << 32) | (count & 0xFFFF_FFFF)
}

/// Takes one of `counter`'s `MAX_LOOKUPS` places for `generation`, or none if all are taken.
fn reserve_lookup(counter: &AtomicU64, generation: u64) -> bool {
    let generation = generation & 0xFFFF_FFFF;
    let mut word = counter.load(Ordering::Acquire);
    loop {
        let count = if word >> 32 == generation {
            word & 0xFFFF_FFFF
        } else {
            0
        };
        if count >= MAX_LOOKUPS {
            return false;
        }
        match counter.compare_exchange_weak(
            word,
            lookup_word(generation, count.saturating_add(1)),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return true,
            Err(seen) => word = seen,
        }
    }
}

/// Gives back a place taken in `generation`; nothing if a fork has started a new count since.
fn release_lookup(counter: &AtomicU64, generation: u64) {
    let generation = generation & 0xFFFF_FFFF;
    let mut word = counter.load(Ordering::Acquire);
    while word >> 32 == generation {
        let count = (word & 0xFFFF_FFFF).saturating_sub(1);
        match counter.compare_exchange_weak(
            word,
            lookup_word(generation, count),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return,
            Err(seen) => word = seen,
        }
    }
}

/// `ureq`'s resolver, with timed lookups bounded by `MAX_LOOKUPS`.
#[derive(Debug, Default)]
struct BoundedResolver;

impl Resolver for BoundedResolver {
    fn resolve(
        &self,
        uri: &Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let answer = Self::lookup(uri, config, timeout);
        if answer.is_err() {
            LOOKUP_FAILED.set(true);
        }
        answer
    }
}

impl BoundedResolver {
    fn lookup(
        uri: &Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        // An address needs no lookup, and a lookup with no limit needs no thread.
        let literal = uri.host().is_some_and(|host| {
            host.trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok()
        });
        // A proxy's name is looked up inside connecting, with the proxy's own relative timeout.
        let timeout = connecting(timeout)?;
        let Wait::Exact(after) = timeout.after else {
            return DefaultResolver::default().resolve(uri, config, timeout);
        };
        if literal {
            return DefaultResolver::default().resolve(uri, config, NextTimeout::default());
        }
        let generation = crate::fork::generation();
        if !reserve_lookup(&LOOKUPS, generation) {
            return Err(ureq::Error::Timeout(timeout.reason));
        }
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let (uri, config) = (uri.clone(), config.clone());
        let spawned = std::thread::Builder::new()
            .name("struct-obs-dns".into())
            .spawn(move || {
                // Gives the place back however the lookup ends, a panic included.
                struct Release(u64);
                impl Drop for Release {
                    fn drop(&mut self) {
                        release_lookup(&LOOKUPS, self.0);
                    }
                }
                let _release = Release(generation);
                crate::event_ring::block_signals();
                let answer =
                    DefaultResolver::default().resolve(&uri, &config, NextTimeout::default());
                let _ = send.send(answer);
            });
        if spawned.is_err() {
            release_lookup(&LOOKUPS, generation);
            return Err(ureq::Error::Timeout(timeout.reason));
        }
        match receive.recv_timeout(after) {
            Ok(answer) => answer,
            Err(_) => Err(ureq::Error::Timeout(timeout.reason)),
        }
    }
}

impl Client {
    /// Whether this set's client was built. One that wasn't fails every attempt as `Setup`.
    pub fn usable(&self) -> bool {
        self.agent.is_ok()
    }

    /// One attempt: POST `body` (already gzip) to `route`, taking at most `timeout` in all and
    /// `CONNECT_TIMEOUT` (or less) to connect. Never retries on its own: a request that was
    /// written and got no answer comes back `Retryable`, and the caller waits out a backoff.
    #[cfg(test)]
    pub fn send(&self, route: &Route, body: &[u8], timeout: Duration) -> Answer {
        self.send_watched(route, body, timeout, None, None)
    }

    /// `send`, setting `wire` once any of the request is written to the receiver, so shutdown
    /// can tell a batch that may have arrived from one still connecting, and writing nothing
    /// when `gate` refuses just before the first write.
    pub fn send_watched(
        &self,
        route: &Route,
        body: &[u8],
        timeout: Duration,
        wire: Option<&Arc<Wire>>,
        gate: Option<&super::SendGate>,
    ) -> Answer {
        let Ok(agent) = &self.agent else {
            return Answer::Retryable {
                retry_after: None,
                maybe_delivered: false,
                reason: Reason::Setup,
            };
        };
        let timeout = timeout.max(Duration::from_millis(1));
        // Resolving and connecting each get at most half the attempt, so a stall before the
        // request is written ends as a resolve or connect timeout (not delivered) rather than
        // the whole-attempt timeout (maybe delivered).
        let before_writing = timeout
            .checked_div(2)
            .unwrap_or(timeout)
            .min(CONNECT_TIMEOUT);
        // Connecting (resolving, the proxy's tunnel and TLS included) must end by then, however
        // the bytes trickle in.
        let attempt = Attempt::begin(&route.uri, timeout, before_writing, wire, gate);
        // The configuration first, on a URL `Route::new` checked: a request builder that already
        // failed would fill in `ureq`'s default configuration, which reads the environment.
        let mut request = agent
            .post(route.uri.clone())
            .config()
            .timeout_global(Some(timeout))
            .timeout_resolve(Some(before_writing))
            .timeout_connect(Some(before_writing))
            .build();
        for (name, value) in &route.headers {
            request = request.header(name, value);
        }
        let request = request
            .header("content-encoding", "gzip")
            .header("content-type", route.content_type);
        match request.send(body) {
            Ok(mut response) => {
                let code = response.status().as_u16();
                let retry_after = response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| super::retry::retry_after_seconds(value, unix_now()));
                // Read to the end, so the connection goes back to the pool.
                let reply = response
                    .body_mut()
                    .with_config()
                    .limit(MAX_RESPONSE_BYTES)
                    .read_to_vec();
                classify(code, retry_after, reply.ok().as_deref())
            }
            Err(_) if attempt.withdrawn() => Answer::Withdrawn,
            Err(error) => transport(&error, attempt.connected(), self.proxied),
        }
    }
}

impl Client {
    /// Whether `route` answers at all: one GET, any HTTP status counts (the route only takes
    /// POST, so a reachable ingest answers 405). The start probe; never retried.
    pub fn probe(&self, route: &Route) -> Result<(), Reason> {
        let Ok(agent) = &self.agent else {
            return Err(Reason::Setup);
        };
        let limit = super::retry::CONNECT_TIMEOUT.saturating_mul(2);
        let attempt = Attempt::begin(&route.uri, limit, CONNECT_TIMEOUT, None, None);
        let request = agent
            .get(route.uri.clone())
            .config()
            .timeout_global(Some(limit))
            .timeout_resolve(Some(CONNECT_TIMEOUT))
            .timeout_connect(Some(CONNECT_TIMEOUT))
            .build();
        match request.call() {
            Ok(mut response) => {
                let _ = response
                    .body_mut()
                    .with_config()
                    .limit(MAX_RESPONSE_BYTES)
                    .read_to_vec();
                Ok(())
            }
            Err(error) => Err(match transport(&error, attempt.connected(), self.proxied) {
                Answer::Retryable { reason, .. } | Answer::Rejected { reason } => reason,
                Answer::Accepted { .. } | Answer::Withdrawn => Reason::Other,
            }),
        }
    }
}

/// Seconds since 1970 on the wall clock, for an HTTP-date `Retry-After`.
fn unix_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

/// An HTTP answer, as OTLP/HTTP defines retryable: 429, 502, 503 and 504; every other non-2xx is
/// final. A gateway's error does not prove its upstream dropped the request: ingest answers 502
/// when the collector times out, and the collector may still store it.
pub fn classify(code: u16, retry_after: Option<f64>, reply: Option<&[u8]>) -> Answer {
    if (200..300).contains(&code) {
        let rejected = match reply {
            None => None,
            Some([]) => Some(0),
            Some(bytes) => ExportLogsServiceResponse::decode(bytes).ok().map(|answer| {
                answer.partial_success.map_or(0, |partial| {
                    u64::try_from(partial.rejected_log_records).unwrap_or(0)
                })
            }),
        };
        return Answer::Accepted { rejected };
    }
    if matches!(code, 429 | 502 | 503 | 504) {
        return Answer::Retryable {
            retry_after,
            maybe_delivered: matches!(code, 502 | 504),
            reason: Reason::Status(code),
        };
    }
    Answer::Rejected {
        reason: Reason::Status(code),
    }
}

/// A failure before any answer. Whatever happened before the request could be written was
/// certainly not delivered; anything later may have been. `proxied`: the attempt went through
/// a proxy, so a failure setting up the connection that was not a lookup is the proxy's.
fn transport(error: &ureq::Error, connected: bool, proxied: bool) -> Answer {
    use std::io::ErrorKind;
    use ureq::{Error, Timeout};
    let (reason, maybe_delivered) = match error {
        // No connection was ever made: nothing was sent. The resolver reports a failed lookup
        // as a plain I/O error, and so can a proxy's refusal, so they are told apart
        // by stage, not by kind.
        Error::Io(io) if !connected => {
            match io
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<rustls::Error>())
            {
                // TLS to an `https://` proxy that failed: named as TLS, still not delivered.
                Some(tls) => (tls_reason(tls).0, false),
                None => match io.kind() {
                    ErrorKind::ConnectionRefused
                    | ErrorKind::AddrNotAvailable
                    | ErrorKind::NetworkUnreachable
                    | ErrorKind::HostUnreachable
                    | ErrorKind::PermissionDenied => (Reason::ConnectionRefused, false),
                    ErrorKind::ConnectionReset
                    | ErrorKind::ConnectionAborted
                    | ErrorKind::BrokenPipe
                    | ErrorKind::UnexpectedEof => (Reason::ConnectionReset, false),
                    ErrorKind::TimedOut => (Reason::ConnectTimeout, false),
                    // A failed name lookup comes back as a plain I/O error...
                    _ if LOOKUP_FAILED.get() => (Reason::DnsFailed, false),
                    // ...and so can a proxy's refusal or a malformed reply.
                    _ if proxied => (Reason::Proxy, false),
                    _ => (Reason::Io, false),
                },
            }
        }
        Error::Timeout(Timeout::Resolve) => (Reason::DnsFailed, false),
        Error::Timeout(_) if !connected => (Reason::ConnectTimeout, false),
        Error::Http(_) | Error::BadUri(_) | Error::RequireHttpsOnly(_) => {
            return Answer::Rejected {
                reason: Reason::InvalidRequest,
            }
        }
        Error::HostNotFound => (Reason::DnsFailed, false),
        Error::Timeout(Timeout::Connect) => (Reason::ConnectTimeout, false),
        Error::Timeout(_) => (Reason::RequestTimeout, true),
        Error::ConnectionFailed => (Reason::ConnectionRefused, false),
        Error::InvalidProxyUrl | Error::ConnectProxyFailed(_) => (Reason::Proxy, false),
        Error::Io(io)
            if io
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<rustls::Error>())
                .is_some() =>
        {
            match io
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<rustls::Error>())
            {
                Some(tls) => tls_reason(tls),
                None => (Reason::Tls, true),
            }
        }
        Error::Io(io) => match io.kind() {
            ErrorKind::ConnectionRefused
            | ErrorKind::AddrNotAvailable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::HostUnreachable => (Reason::ConnectionRefused, false),
            ErrorKind::TimedOut => (Reason::RequestTimeout, true),
            ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::UnexpectedEof => (Reason::ConnectionReset, true),
            _ => (Reason::Io, true),
        },
        Error::Rustls(tls) => tls_reason(tls),
        Error::Tls(_) | Error::TlsRequired => (Reason::Tls, false),
        Error::Protocol(_) | Error::LargeResponseHeader(..) => (Reason::Protocol, true),
        _ => (Reason::Other, true),
    };
    Answer::Retryable {
        retry_after: None,
        // Nothing reaches the receiver before a connection to it exists, whatever failed: a
        // proxy that answered its CONNECT with garbage, say.
        maybe_delivered: maybe_delivered && connected,
        reason,
    }
}

/// A certificate is judged during the handshake, before the request is written. Any other TLS
/// failure can come after the whole request was sent.
fn tls_reason(error: &rustls::Error) -> (Reason, bool) {
    use rustls::{CertificateError, Error};
    match error {
        Error::InvalidCertificate(CertificateError::NotValidForName)
        | Error::InvalidCertificate(CertificateError::NotValidForNameContext { .. }) => {
            (Reason::TlsNameMismatch, false)
        }
        Error::InvalidCertificate(_) => (Reason::TlsUntrusted, false),
        _ => (Reason::Tls, true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_follow_otlp_http() {
        assert_eq!(
            classify(200, None, Some(b"")),
            Answer::Accepted { rejected: Some(0) }
        );
        assert_eq!(
            classify(204, None, None),
            Answer::Accepted { rejected: None }
        );
        for code in [429, 503] {
            assert_eq!(
                classify(code, Some(2.0), None),
                Answer::Retryable {
                    retry_after: Some(2.0),
                    maybe_delivered: false,
                    reason: Reason::Status(code)
                }
            );
        }
        for code in [502, 504] {
            assert!(matches!(
                classify(code, None, None),
                Answer::Retryable {
                    maybe_delivered: true,
                    ..
                }
            ));
        }
        for code in [400, 401, 403, 404, 413, 500, 501] {
            assert_eq!(
                classify(code, None, None),
                Answer::Rejected {
                    reason: Reason::Status(code)
                }
            );
        }
    }

    #[test]
    fn a_partial_success_is_read() {
        let reply = ExportLogsServiceResponse {
            partial_success: Some(
                opentelemetry_proto::tonic::collector::logs::v1::ExportLogsPartialSuccess {
                    rejected_log_records: 3,
                    error_message: String::new(),
                },
            ),
        }
        .encode_to_vec();
        assert_eq!(
            classify(200, None, Some(&reply)),
            Answer::Accepted { rejected: Some(3) }
        );
        assert_eq!(
            classify(200, None, Some(b"\xff\xff")),
            Answer::Accepted { rejected: None }
        );
    }

    #[test]
    fn a_certificate_failure_was_not_delivered_and_any_other_tls_failure_may_have_been() {
        use rustls::{AlertDescription, CertificateError, Error};
        assert_eq!(
            tls_reason(&Error::InvalidCertificate(CertificateError::UnknownIssuer)),
            (Reason::TlsUntrusted, false)
        );
        assert_eq!(
            tls_reason(&Error::InvalidCertificate(
                CertificateError::NotValidForName
            )),
            (Reason::TlsNameMismatch, false)
        );
        // An alert can arrive after the whole request was written.
        assert_eq!(
            tls_reason(&Error::AlertReceived(AlertDescription::InternalError)),
            (Reason::Tls, true)
        );
    }

    #[test]
    fn a_batch_given_up_at_shutdown_is_never_written_after() {
        // Still connecting at the deadline: given up, and no write of it starts later.
        let connecting = Wire::default();
        assert!(!connecting.abandon());
        assert!(!connecting.mark_written());
        connecting.set_maybe(true);
        assert!(!connecting.is_written());
        // Written before the deadline: it may have arrived, counted once, and never written after
        // nor counted again by a sender's panic.
        let written = Wire::default();
        assert!(written.mark_written() && written.mark_written());
        assert!(written.abandon());
        assert!(!written.abandon());
        assert!(!written.is_written());
        assert!(!written.mark_written());
        written.set_maybe(true);
        assert!(!written.is_written());
        // An earlier attempt that may have arrived counts too.
        let earlier = Wire::default();
        earlier.set_maybe(true);
        assert!(earlier.abandon());
    }

    #[test]
    fn timed_lookups_beyond_the_bound_are_refused_without_a_thread() {
        let counter = AtomicU64::new(0);
        for _ in 0..MAX_LOOKUPS {
            assert!(reserve_lookup(&counter, 1));
        }
        assert!(!reserve_lookup(&counter, 1));
        // A forked child (a new generation) starts from zero; the parent's late release of a
        // place taken before the fork changes nothing there.
        assert!(reserve_lookup(&counter, 2));
        release_lookup(&counter, 1);
        assert_eq!(counter.load(Ordering::Acquire), lookup_word(2, 1));
        release_lookup(&counter, 2);
        assert_eq!(counter.load(Ordering::Acquire), lookup_word(2, 0));
        release_lookup(&counter, 2); // Never below zero.
        assert_eq!(counter.load(Ordering::Acquire), lookup_word(2, 0));
        // A refused place fails the lookup at once as a timeout of its stage: the receiver's
        // name as `dns`, a proxy's (looked up inside connecting) as `connect_timeout`. Neither
        // sent anything; both are retried after backoff.
        for (stage, reason) in [
            (ureq::Timeout::Resolve, Reason::DnsFailed),
            (ureq::Timeout::Connect, Reason::ConnectTimeout),
        ] {
            assert_eq!(
                transport(&ureq::Error::Timeout(stage), false, true),
                Answer::Retryable {
                    retry_after: None,
                    maybe_delivered: false,
                    reason,
                }
            );
        }
    }

    #[test]
    fn concurrent_first_lookups_never_lose_a_place() {
        // Many threads take and give back places at once, the first use of a generation
        // included: the count always comes back to zero and never goes past the bound.
        let counter = Arc::new(AtomicU64::new(0));
        let peak = Arc::new(AtomicU64::new(0));
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let (counter, peak) = (Arc::clone(&counter), Arc::clone(&peak));
                std::thread::spawn(move || {
                    for _ in 0..2_000 {
                        if reserve_lookup(&counter, 7) {
                            peak.fetch_max(
                                counter.load(Ordering::Acquire) & 0xFFFF_FFFF,
                                Ordering::AcqRel,
                            );
                            release_lookup(&counter, 7);
                        }
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().expect("thread");
        }
        assert_eq!(counter.load(Ordering::Acquire), lookup_word(7, 0));
        assert!(peak.load(Ordering::Acquire) <= MAX_LOOKUPS);
    }

    #[test]
    fn a_receiver_that_drains_slowly_holds_no_write_past_the_attempt() {
        // A receiver that takes 4 KiB every 50 ms: the body would take minutes to go. Each
        // partial write gets only what is left of the attempt, so the attempt ends on time.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/v1/x", listener.local_addr().expect("address"));
        // Stopped and joined at the end, so the reader does not stay to drain what is buffered.
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reader = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let mut chunk = [0_u8; 4096];
                while !stop.load(Ordering::Acquire) {
                    match std::io::Read::read(&mut stream, &mut chunk) {
                        Ok(0) | Err(_) => return,
                        Ok(_) => std::thread::sleep(Duration::from_millis(50)),
                    }
                }
            })
        };
        let client = Routing::default().client(Vec::new(), false, TEST_USER_AGENT);
        let route = Route::new(&url, &[], COMPACT).expect("route");
        let body = vec![0_u8; 16 << 20];
        let started = Instant::now();
        let answer = client.send(&route, &body, Duration::from_millis(1200));
        let took = started.elapsed();
        // Without the per-write limit this takes at least twice the attempt.
        assert!(took < Duration::from_secs(2), "{took:?}");
        assert_eq!(
            answer,
            Answer::Retryable {
                retry_after: None,
                maybe_delivered: true,
                reason: Reason::RequestTimeout,
            }
        );
        stop.store(true, Ordering::Release);
        reader.join().expect("reader");
    }

    #[test]
    fn every_request_carries_the_hosts_user_agent() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/v1/x", listener.local_addr().expect("address"));
        let reader = std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept");
            let mut reader = std::io::BufReader::new(stream);
            let mut agents = Vec::new();
            loop {
                let mut line = String::new();
                if std::io::BufRead::read_line(&mut reader, &mut line).unwrap_or(0) == 0
                    || line == "\r\n"
                {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("user-agent") {
                        agents.push(value.trim().to_owned());
                    }
                }
            }
            let mut stream = reader.into_inner();
            let _ = std::io::Write::write_all(
                &mut stream,
                b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            );
            agents
        });
        let client = Routing::default().client(Vec::new(), false, "a-host/1.2");
        let route = Route::new(&url, &[], COMPACT).expect("route");
        let _ = client.send(&route, b"body", Duration::from_secs(5));
        assert_eq!(reader.join().expect("reader"), ["a-host/1.2"]);
    }

    #[test]
    fn only_a_well_formed_connect_proxy_builds_a_client() {
        // Only a CONNECT proxy builds a client: a set naming a SOCKS proxy fails every attempt
        // as `Setup`, so nothing goes through `ureq`'s SOCKS transport.
        for proxy in [
            "socks5://127.0.0.1:1080",
            "socks5h://u:p@127.0.0.1:1080",
            "socks4://127.0.0.1:1080",
        ] {
            let routing = Routing {
                proxy: Some(proxy.into()),
                ..Routing::default()
            };
            let client = routing.client(Vec::new(), false, TEST_USER_AGENT);
            assert!(!client.usable(), "{proxy}");
            let route = Route::new("http://127.0.0.1:9/v1/x", &[], COMPACT).expect("route");
            assert_eq!(
                client.send(&route, b"x", Duration::from_secs(5)),
                Answer::Retryable {
                    retry_after: None,
                    maybe_delivered: false,
                    reason: Reason::Setup,
                },
                "{proxy}"
            );
        }
        let routing = Routing {
            proxy: Some("http://127.0.0.1:3128".into()),
            ..Routing::default()
        };
        assert!(routing.client(Vec::new(), false, TEST_USER_AGENT).usable());
        // A proxy port that is not a number from 1 to 65535 builds no client either.
        for proxy in [
            "http://127.0.0.1:abc",
            "http://127.0.0.1:99999",
            "http://127.0.0.1:0",
        ] {
            let routing = Routing {
                proxy: Some(proxy.into()),
                ..Routing::default()
            };
            assert!(
                !routing.client(Vec::new(), false, TEST_USER_AGENT).usable(),
                "{proxy}"
            );
        }
        for proxy in [
            "http://127.0.0.1",
            "http://[::1]:3128",
            "https://proxy.example.com:",
        ] {
            let routing = Routing {
                proxy: Some(proxy.into()),
                ..Routing::default()
            };
            assert!(
                routing.client(Vec::new(), false, TEST_USER_AGENT).usable(),
                "{proxy}"
            );
        }
    }

    #[test]
    fn host_trust_allows_only_plain_http_connect_proxies() {
        for (url, allowed) in [
            ("http://127.0.0.1:3128", true),
            ("https://127.0.0.1:3128", false),
            ("socks5://127.0.0.1:1080", false),
            ("http://127.0.0.1:99999", false),
        ] {
            let routing = Routing {
                proxy: Some(url.into()),
                ..Routing::default()
            };
            let client = routing.host_trusted_client(Arc::default(), TEST_USER_AGENT);
            assert_eq!(client.usable(), allowed, "{url}");
        }
    }

    #[test]
    fn a_refused_tls_handshake_sent_no_request() {
        // Reads the ClientHello, answers a fatal alert and closes: no HTTP request ever left.
        let Some(roots) = ["/etc/ssl/cert.pem", "/etc/ssl/certs/ca-certificates.crt"]
            .iter()
            .find(|path| std::path::Path::new(path).exists())
        else {
            return;
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let hello_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&hello_seen);
        std::thread::spawn(move || {
            use std::io::{Read, Write};
            if let Ok((mut stream, _)) = listener.accept() {
                let mut hello = [0_u8; 4096];
                // A TLS handshake record: content type 22.
                if stream.read(&mut hello).is_ok_and(|n| n > 0) && hello[0] == 0x16 {
                    seen.store(true, Ordering::Release);
                }
                let _ = stream.write_all(&[0x15, 0x03, 0x03, 0x00, 0x02, 0x02, 0x28]);
            }
        });
        let routing = Routing {
            ca_files: vec![(*roots).to_owned()],
            ..Routing::default()
        };
        let client = routing.client(routing.roots(), true, TEST_USER_AGENT);
        let route = Route::new(
            &format!("https://localhost:{}/v1/x", address.port()),
            &[],
            COMPACT,
        )
        .expect("a valid route");
        let answer = client.send(&route, b"x", Duration::from_secs(5));
        assert!(
            hello_seen.load(Ordering::Acquire),
            "no ClientHello reached the receiver"
        );
        assert!(
            matches!(
                answer,
                Answer::Retryable {
                    maybe_delivered: false,
                    reason: Reason::Tls,
                    ..
                }
            ),
            "{answer:?}"
        );
    }

    #[test]
    fn a_failed_lookup_sent_nothing() {
        let client = Routing::default().client(Vec::new(), false, TEST_USER_AGENT);
        let route = Route::new("http://struct-delivery-test.invalid/v1/x", &[], COMPACT)
            .expect("a valid route");
        assert_eq!(
            client.send(&route, b"x", Duration::from_secs(5)),
            Answer::Retryable {
                retry_after: None,
                maybe_delivered: false,
                reason: Reason::DnsFailed,
            }
        );
    }

    #[test]
    fn a_route_that_can_never_be_sent_is_refused_when_built() {
        assert!(Route::new("http://127.0.0.1:1/v1/logs", &[], COMPACT).is_some());
        // A port must be a number up to 65535, as `requests` requires; none, or an empty one,
        // is the scheme's default.
        for url in [
            "http://127.0.0.1:99999/v1/logs",
            "http://127.0.0.1:abc/v1/logs",
            "http://[::1]:70000/v1/logs",
            "http://127.0.0.1:-1/v1/logs",
            "https://ingest.example.com:0/v1/logs",
            "http://u:p%40ss@collector.local:4318/v1/logs",
            "http://user@collector.local/v1/logs",
        ] {
            assert!(Route::new(url, &[], COMPACT).is_none(), "{url}");
        }
        for url in [
            "http://127.0.0.1/v1/logs",
            "http://127.0.0.1:/v1/logs",
            "https://ingest.example.com:443/v1/logs",
            "http://[::1]/v1/logs",
            "http://[::1]:8080/v1/logs",
        ] {
            assert!(Route::new(url, &[], COMPACT).is_some(), "{url}");
        }
        assert!(Route::new("not-a-url", &[], COMPACT).is_none());
        assert!(Route::new("ftp://127.0.0.1:1/x", &[], COMPACT).is_none());
        let bad = [("x-key".to_owned(), "bad\nvalue".to_owned())];
        assert!(Route::new("http://127.0.0.1:1/v1/logs", &bad, COMPACT).is_none());
        let bad = [("x key".to_owned(), "v".to_owned())];
        assert!(Route::new("http://127.0.0.1:1/v1/logs", &bad, COMPACT).is_none());
    }

    #[test]
    fn reasons_keep_todays_metric_names() {
        assert_eq!(Reason::Status(503).metric(), "503");
        assert_eq!(
            Reason::ConnectTimeout.metric(),
            "requests.exceptions.ConnectTimeout"
        );
        for reason in [
            Reason::ConnectionRefused,
            Reason::ConnectionReset,
            Reason::Protocol,
            Reason::Io,
            Reason::DnsFailed,
        ] {
            assert_eq!(reason.metric(), "requests.exceptions.ConnectionError");
        }
        assert_eq!(Reason::TlsUntrusted.code(), "tls_untrusted");
        assert_eq!(Reason::TlsNameMismatch.code(), "tls_name_mismatch");
        assert_eq!(
            Reason::TlsNameMismatch.metric(),
            "requests.exceptions.SSLError"
        );
    }

    #[test]
    fn an_https_set_with_no_roots_cannot_be_built() {
        let client = Routing::default().client(Vec::new(), true, TEST_USER_AGENT);
        let route = Route::new("https://127.0.0.1:1/v1/logs", &[], COMPACT).expect("a valid route");
        assert!(matches!(
            client.send(&route, b"", Duration::from_millis(50)),
            Answer::Retryable {
                reason: Reason::Setup,
                maybe_delivered: false,
                ..
            }
        ));
    }
}
