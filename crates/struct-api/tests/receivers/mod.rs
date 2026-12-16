//! Stand-in receivers for a notification group's test, in the test's own process: a webhook
//! receiver over HTTPS, with a certificate authority made for the test, and Slack's Web API over
//! plain HTTP. Test requests stay on this machine.
//!
//! Receiver behavior:
//!
//! - The webhook receiver is `https://receiver.example.com/<path>`: the name resolves to 127.0.0.1
//!   here, which the installation allows, and the sender's port is the stand-in's. By its path,
//!   without the query, `/hook` answers 200, `/broken` 500, `/gone` 410, anything else 404.
//!   `https://closed.example.com/<path>` resolves the same way, to a port nothing listens on.
//! - Slack's bot token is [`SLACK_TOKEN`]. Channel `C0RECEIVER` takes the message; `C0MISSING1` is
//!   not found; `C0LIMITED1` is rate limited (429); `C0HTMLPAGE` answers a 502 page that is not
//!   JSON; `C0SLOWSLOW` answers after ten seconds; any other channel is not found.
//! - Each send has an [`ATTEMPT_TIMEOUT`] deadline. Test pages link to [`WEB_URL`].

#![allow(dead_code)]

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair, SanType};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::json;
use struct_api::group_tests::{GroupTestSender, GroupTests, NotifyGroupTestSender};
use struct_api::store::monitoring::{
    MemoryMonitorStore, Monitoring, Network, SaveChecks, TableResolver,
};
use struct_notify::slack::Message;
use struct_notify::{Delivery, Outcome, Slack, SlackSettings, Webhook, WebhookSettings};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;

/// The webhook receiver's name.
pub const RECEIVER_HOST: &str = "receiver.example.com";
/// A name that resolves like the receiver's, sent to a port nothing listens on.
pub const CLOSED_HOST: &str = "closed.example.com";
/// The bot token Slack's stand-in takes.
pub const SLACK_TOKEN: &str = "xoxb-receiver-test";
/// How long each send of a case may take.
pub const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(3);
/// The web app a test page links to.
pub const WEB_URL: &str = "https://struct.example.com";

/// A request a stand-in received.
#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub path: String,
    /// In the order they arrived.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// How a stand-in answers.
struct Reply {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
    headers: Vec<(&'static str, &'static str)>,
    after: Duration,
}

impl Reply {
    fn json(status: u16, value: serde_json::Value) -> Reply {
        Reply {
            status,
            content_type: "application/json; charset=utf-8",
            body: value.to_string().into_bytes(),
            headers: Vec::new(),
            after: Duration::ZERO,
        }
    }

    fn text(status: u16, content_type: &'static str, body: &str) -> Reply {
        Reply {
            status,
            content_type,
            body: body.as_bytes().to_vec(),
            headers: Vec::new(),
            after: Duration::ZERO,
        }
    }
}

type Answer = fn(&Request) -> Reply;

/// A running stand-in.
pub struct StandIn {
    pub address: SocketAddr,
    received: Arc<Mutex<Vec<Request>>>,
}

impl StandIn {
    async fn start(tls: Option<Arc<rustls::ServerConfig>>, answer: Answer) -> StandIn {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let received = Arc::new(Mutex::new(Vec::new()));
        let acceptor = tls.map(tokio_rustls::TlsAcceptor::from);
        let kept = Arc::clone(&received);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let received = Arc::clone(&kept);
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    match acceptor {
                        Some(acceptor) => {
                            if let Ok(stream) = acceptor.accept(stream).await {
                                serve(stream, &received, answer).await;
                            }
                        }
                        None => serve(stream, &received, answer).await,
                    }
                });
            }
        });
        StandIn { address, received }
    }

    pub fn port(&self) -> u16 {
        self.address.port()
    }

    /// Every request so far, in the order they arrived.
    pub fn received(&self) -> Vec<Request> {
        self.received.lock().unwrap().clone()
    }
}

async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    received: &Mutex<Vec<Request>>,
    answer: Answer,
) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or_default().split(' ');
    let method = request_line.next().unwrap_or_default().to_owned();
    let path = request_line.next().unwrap_or_default().to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_owned(), value.trim().to_owned()))
        .collect();
    let length: usize = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse().ok())
        .unwrap_or(0);
    let mut body = buffer[head_end + 4..].to_vec();
    while body.len() < length {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => body.extend_from_slice(&chunk[..read]),
        }
    }
    let request = Request {
        method,
        path,
        headers,
        body,
    };
    received.lock().unwrap().push(request.clone());
    let reply = answer(&request);
    if !reply.after.is_zero() {
        tokio::time::sleep(reply.after).await;
    }
    let mut out = format!(
        "HTTP/1.1 {} Stand-in\r\nContent-Type: {}\r\nContent-Length: {}\r\n",
        reply.status,
        reply.content_type,
        reply.body.len()
    );
    for (name, value) in &reply.headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    out.push_str("Connection: close\r\n\r\n");
    let mut bytes = out.into_bytes();
    bytes.extend_from_slice(&reply.body);
    if stream.write_all(&bytes).await.is_ok() {
        let _ = stream.flush().await;
        let _ = stream.shutdown().await;
    }
}

/// The webhook receiver: by path, without the query.
fn webhook_receiver(request: &Request) -> Reply {
    match request.path.split('?').next().unwrap_or_default() {
        "/hook" => Reply::text(200, "text/plain", "ok"),
        "/broken" => Reply::text(500, "text/plain", "broken"),
        "/gone" => Reply::text(410, "text/plain", "gone"),
        _ => Reply::text(404, "text/plain", "no such hook"),
    }
}

/// Slack's Web API: by the token, then the channel posted to.
fn slack_api(request: &Request) -> Reply {
    if request.path != "/api/chat.postMessage" {
        return Reply::json(404, json!({"ok": false, "error": "unknown_method"}));
    }
    match request.header("Authorization") {
        Some(value) if value == format!("Bearer {SLACK_TOKEN}") => {}
        Some(_) => return Reply::json(200, json!({"ok": false, "error": "invalid_auth"})),
        None => return Reply::json(200, json!({"ok": false, "error": "not_authed"})),
    }
    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap_or_default();
    match body["channel"].as_str().unwrap_or_default() {
        "C0RECEIVER" => Reply::json(
            200,
            json!({"ok": true, "channel": "C0RECEIVER", "ts": "1764720000.000100"}),
        ),
        "C0LIMITED1" => Reply {
            headers: vec![("Retry-After", "30")],
            ..Reply::json(429, json!({"ok": false, "error": "ratelimited"}))
        },
        "C0HTMLPAGE" => Reply::text(
            502,
            "text/html",
            "<html><body><h1>502 Bad Gateway</h1></body></html>",
        ),
        "C0SLOWSLOW" => Reply {
            after: Duration::from_secs(10),
            ..Reply::json(
                200,
                json!({"ok": true, "channel": "C0SLOWSLOW", "ts": "1764720000.000200"}),
            )
        },
        _ => Reply::json(200, json!({"ok": false, "error": "channel_not_found"})),
    }
}

/// A certificate authority made for one run, and the webhook receiver's certificate it signed.
pub struct Authority {
    pub pem: String,
    leaf: CertificateDer<'static>,
    key: Vec<u8>,
}

impl Authority {
    fn new() -> Authority {
        let authority_key = KeyPair::generate().unwrap();
        let mut authority = CertificateParams::new(Vec::<String>::new()).unwrap();
        authority.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        authority
            .distinguished_name
            .push(DnType::CommonName, "stand-in authority");
        let authority = authority.self_signed(&authority_key).unwrap();
        let leaf_key = KeyPair::generate().unwrap();
        let mut leaf = CertificateParams::new(vec![RECEIVER_HOST.to_owned()]).unwrap();
        leaf.subject_alt_names
            .push(SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        let leaf = leaf
            .signed_by(&leaf_key, &authority, &authority_key)
            .unwrap();
        Authority {
            pem: authority.pem(),
            leaf: leaf.der().clone(),
            key: leaf_key.serialize_der(),
        }
    }

    fn server_config(&self) -> Arc<rustls::ServerConfig> {
        // The ring provider the client side uses too; post-quantum key exchange doesn't matter to
        // a stand-in.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![self.leaf.clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key.clone())),
            )
            .unwrap();
        Arc::new(config)
    }
}

/// The webhook receiver and Slack's stand-in, running.
pub struct Receivers {
    pub authority: Authority,
    pub webhook: StandIn,
    pub slack: StandIn,
    /// A port of 127.0.0.1 that was free a moment ago: nothing listens on it.
    pub closed_port: u16,
}

impl Receivers {
    pub async fn start() -> Receivers {
        let authority = Authority::new();
        let webhook = StandIn::start(Some(authority.server_config()), webhook_receiver).await;
        let slack = StandIn::start(None, slack_api).await;
        let closed_port = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        Receivers {
            authority,
            webhook,
            slack,
            closed_port,
        }
    }

    /// An installation whose webhooks may reach loopback and whose resolver knows the stand-ins'
    /// names, besides the names the cases use.
    pub fn installation(&self) -> Monitoring {
        let mut resolver = TableResolver::for_cases();
        for name in [RECEIVER_HOST, CLOSED_HOST] {
            resolver
                .answers
                .insert(name.to_owned(), Ok(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]));
        }
        Monitoring {
            store: Arc::new(MemoryMonitorStore::new()),
            resolver: Arc::new(resolver),
            webhook_networks: vec![Network::parse("127.0.0.1/32").unwrap()],
            save_checks: SaveChecks::Pass,
        }
    }

    /// The senders that installation would build, trusting the stand-in authority, with Slack's API
    /// at the stand-in: struct-notify's, with the given settings' timeouts.
    pub fn sender(&self, webhook: WebhookSettings, slack: SlackSettings) -> NotifyGroupTestSender {
        NotifyGroupTestSender::new(
            &self.installation(),
            WebhookSettings {
                extra_roots_pem: vec![self.authority.pem.clone().into_bytes()],
                ..webhook
            },
            SlackSettings {
                api_base: format!("http://127.0.0.1:{}/api/", self.slack.port()),
                ..slack
            },
        )
        .unwrap()
    }

    /// What the cases are sent with: [`Receivers::sender`] with the senders' own timeouts, routed
    /// to the stand-ins, each send bounded by [`ATTEMPT_TIMEOUT`].
    pub fn group_tests(&self) -> GroupTests {
        let sender = self.sender(WebhookSettings::default(), SlackSettings::default());
        GroupTests {
            sender: Arc::new(self.routed(sender)),
            web_url: Some(WEB_URL.to_owned()),
            attempt_timeout: ATTEMPT_TIMEOUT,
        }
    }

    /// `sender`, with webhooks to the stand-ins' names sent to their ports.
    pub fn routed(&self, sender: NotifyGroupTestSender) -> ToStandIns {
        ToStandIns {
            inner: sender,
            ports: vec![
                (RECEIVER_HOST, self.webhook.port()),
                (CLOSED_HOST, self.closed_port),
            ],
        }
    }
}

/// struct-notify's senders, with a webhook to a stand-in's name sent to its port: a case names the
/// receiver without a port, as the hosted route saw it, and its answer shows that name.
pub struct ToStandIns {
    pub inner: NotifyGroupTestSender,
    pub ports: Vec<(&'static str, u16)>,
}

#[async_trait]
impl GroupTestSender for ToStandIns {
    async fn webhook(&self, delivery: &Delivery, webhook: &Webhook) -> Outcome {
        let mut routed = webhook.clone();
        for (name, port) in &self.ports {
            routed.url = routed.url.replacen(
                &format!("https://{name}/"),
                &format!("https://{name}:{port}/"),
                1,
            );
        }
        self.inner.webhook(delivery, &routed).await
    }

    async fn slack(&self, slack: &Slack, message: &Message) -> Outcome {
        self.inner.slack(slack, message).await
    }
}
