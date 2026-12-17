//! Synthetic monitors: a request Struct sends on a schedule to check that an endpoint answers as it
//! should, each run stored as metric points, and an ordinary monitor that alerts on failed runs.
//!
//! - [definitions](self): what a synthetic monitor is and the checks a definition must pass
//!   before it is stored ([check_url], [check_headers], [check_statuses]).
//! - [attempt]: one attempt, through the installation's outbound guard for synthetic monitors
//!   ([struct_notify::outbound::JobHttp]), following redirects itself.
//! - [run](run()): an attempt, and one more when it fails.
//! - [otlp]: a run as one OTLP metrics request.
//! - [alert]: the condition of the monitor a synthetic monitor owns.
//! - [store]: where synthetic monitors are kept, and how a run is claimed and recorded.
//! - [rounds]: the schedule: which are due, and one run of each, claimed, recorded and written.
//!
//! The same behaviour as Struct Cloud's synthetic monitors, for one installation: no workspace,
//! and runs made from one location, [LOCATION]. A host that keeps synthetic monitors for others
//! gives [Synthetics] its own [HeaderSealer], location and [Wording].

pub mod alert;
pub mod attempt;
mod certificate;
pub mod otlp;
pub mod rounds;
pub mod store;

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use struct_credentials::Credentials;
use struct_notify::destination::Resolve;
use struct_notify::outbound::{JobHttp, Origin};

use crate::store::telemetry::MetricWriter;
use attempt::Attempt;
use store::SyntheticStore;

/// How many synthetic monitors an installation may have.
pub const MAX_MONITORS: usize = 50;
/// The methods a synthetic monitor may send.
pub const METHODS: [&str; 2] = ["GET", "HEAD"];
/// How often a synthetic monitor may run, in seconds.
pub const INTERVALS: [i64; 4] = [60, 300, 900, 3600];
/// The longest one attempt may take, in seconds, and what it takes when none is given.
pub const MAX_TIMEOUT_SECONDS: i64 = 20;
pub const DEFAULT_TIMEOUT_SECONDS: i64 = 10;
/// How many redirects one attempt follows.
pub const MAX_REDIRECTS: usize = 5;
/// How much of a body is read. A text the body must contain is looked for in this much of it.
pub const MAX_BODY_BYTES: usize = 1024 * 1024;
pub const MAX_URL_LENGTH: usize = 2000;
pub const MAX_HEADERS: usize = 20;
pub const MAX_HEADER_VALUE_LENGTH: usize = 2048;
/// Who every request says sent it. A synthetic monitor's own headers can't replace it.
pub const USER_AGENT: &str = "Struct-Synthetic-Monitor/1 (+https://struct.ai)";
/// How long after a failed attempt the second one is made.
pub const RETRY_PAUSE: Duration = Duration::from_secs(2);
/// Where this installation's runs are made from, on every point they store.
pub const LOCATION: &str = "self-hosted";
/// What a stored header value reads as. Sent back in an update, it keeps the stored value.
pub const MASK: &str = "********";
/// What a synthetic monitor's sealed headers are sealed as, for its own id.
pub const HEADERS_PURPOSE: &str = "synthetic.headers";
/// The most a run on request may take: two attempts of the longest timeout and the pause.
pub const REQUESTED_RUN: Duration =
    Duration::from_secs(2 * MAX_TIMEOUT_SECONDS as u64 + RETRY_PAUSE.as_secs());

const URL_MESSAGE: &str = "A synthetic monitor's URL must be a public HTTP(S) endpoint without \
     embedded credentials or a fragment. A query string is allowed.";

/// Why a definition can't be stored or sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// It breaks a rule a run needs; the text says which, and never repeats a header's name or
    /// value (`invalid_synthetic_monitor`).
    Invalid(String),
    /// The URL is not a public HTTP(S) endpoint (`unsafe_synthetic_monitor_url`).
    UnsafeUrl,
}

impl Refusal {
    pub fn code(&self) -> &'static str {
        match self {
            Refusal::Invalid(_) => "invalid_synthetic_monitor",
            Refusal::UnsafeUrl => "unsafe_synthetic_monitor_url",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Refusal::Invalid(message) => message,
            Refusal::UnsafeUrl => URL_MESSAGE,
        }
    }
}

/// What a pass is. A run fails when any of these does not hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assertions {
    /// Exact codes (`200`) and classes (`2xx`).
    pub statuses: Vec<String>,
    pub max_duration_ms: Option<i64>,
    pub body_contains: Option<String>,
}

impl Default for Assertions {
    fn default() -> Self {
        Assertions {
            statuses: vec!["2xx".to_owned()],
            max_duration_ms: None,
            body_contains: None,
        }
    }
}

impl Assertions {
    /// As stored: `{"statuses", "max_duration_ms", "body_contains"}`.
    pub fn stored(&self) -> Value {
        json!({
            "statuses": self.statuses,
            "max_duration_ms": self.max_duration_ms,
            "body_contains": self.body_contains,
        })
    }

    /// From what is stored; missing parts as their defaults.
    pub fn from_stored(value: &Value) -> Assertions {
        let statuses: Vec<String> = value["statuses"]
            .as_array()
            .map(|items| {
                items
                    .iter()
                    .filter_map(|s| s.as_str().map(str::to_owned))
                    .collect()
            })
            .filter(|statuses: &Vec<String>| !statuses.is_empty())
            .unwrap_or_else(|| vec!["2xx".to_owned()]);
        Assertions {
            statuses,
            max_duration_ms: value["max_duration_ms"].as_i64(),
            body_contains: value["body_contains"]
                .as_str()
                .filter(|text| !text.is_empty())
                .map(str::to_owned),
        }
    }

    /// As the routes answer it: `{"statuses", "maxDurationMs", "bodyContains"}`.
    pub fn view(&self) -> Value {
        json!({
            "statuses": self.statuses,
            "maxDurationMs": self.max_duration_ms,
            "bodyContains": self.body_contains,
        })
    }
}

/// What one attempt sends and what counts as a pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub url: String,
    pub method: http::Method,
    /// In the order they are sent.
    pub headers: Vec<(String, String)>,
    pub timeout: Duration,
    pub assertions: Assertions,
}

/// The URL as stored and requested, or [Refusal::UnsafeUrl]: an `http` or `https` URL of at
/// most [MAX_URL_LENGTH] characters, without a user name, password or fragment. Whether its
/// host is public is judged by a lookup ([Synthetics::ensure_public]) and again at every send.
pub fn check_url(url: &str) -> Result<String, Refusal> {
    if url.is_empty() || url.len() > MAX_URL_LENGTH || url.contains('#') || url.trim() != url {
        return Err(Refusal::UnsafeUrl);
    }
    Origin::of(url).map_err(|_| Refusal::UnsafeUrl)?;
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return Err(Refusal::UnsafeUrl);
    }
    Ok(url.to_owned())
}

/// Headers a synthetic monitor's caller can't send: those that set a request's host, framing or
/// connection, as the outbound guard refuses them.
fn framing_header(name: &str) -> bool {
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
            | "cookie"
    ) || name.starts_with("proxy-")
}

/// The headers as sent, or [Refusal::Invalid] saying which rule one breaks. A message says which
/// header by its place ("Header 2"), never its name or value, which are the caller's own text; it
/// names one only when the name is Struct's own (`User-Agent`, `Accept-Encoding`).
pub fn check_headers(headers: &[(String, String)]) -> Result<Vec<(String, String)>, Refusal> {
    let mut checked: Vec<(String, String)> = Vec::new();
    for (place, (name, value)) in headers.iter().enumerate() {
        let which = format!("Header {}", place + 1);
        let lower = name.to_ascii_lowercase();
        if http::HeaderName::from_bytes(name.as_bytes()).is_err() || framing_header(&lower) {
            return Err(Refusal::Invalid(format!(
                "{which} has a name that can't be used: it is not a valid HTTP field name, or it \
                 controls where a request goes or how it is framed."
            )));
        }
        let own = match lower.as_str() {
            "user-agent" => Some("User-Agent"),
            "accept-encoding" => Some("Accept-Encoding"),
            _ => None,
        };
        if let Some(own) = own {
            return Err(Refusal::Invalid(format!(
                "The {own} header is set by Struct and can't be changed."
            )));
        }
        if value.len() > MAX_HEADER_VALUE_LENGTH {
            return Err(Refusal::Invalid(format!(
                "{which} has a value that must be text of at most {MAX_HEADER_VALUE_LENGTH} \
                 characters."
            )));
        }
        let bad_char = |c: char| (c < ' ' && c != '\t') || c == '\u{7f}';
        if !value.is_ascii() || value.chars().any(bad_char) || value.trim() != value {
            return Err(Refusal::Invalid(format!(
                "{which} has a value that must be ASCII and can't hold control characters or \
                 start or end with a space."
            )));
        }
        if checked
            .iter()
            .any(|(existing, _)| existing.eq_ignore_ascii_case(name))
        {
            return Err(Refusal::Invalid(format!(
                "{which} has the same name as an earlier header."
            )));
        }
        checked.push((name.clone(), value.clone()));
    }
    if checked.len() > MAX_HEADERS {
        return Err(Refusal::Invalid(format!(
            "A synthetic monitor can send at most {MAX_HEADERS} headers."
        )));
    }
    Ok(checked)
}

/// The accepted statuses as stored: exact codes (`200`) and classes (`2xx`), lowercased, each
/// once.
pub fn check_statuses(statuses: &[String]) -> Result<Vec<String>, Refusal> {
    if statuses.is_empty() {
        return Err(Refusal::Invalid(
            "Give at least one accepted status, such as 2xx or 200.".to_owned(),
        ));
    }
    let mut checked: Vec<String> = Vec::new();
    for status in statuses {
        let text = status.trim().to_ascii_lowercase();
        let bytes = text.as_bytes();
        let valid = bytes.len() == 3
            && (b'1'..=b'5').contains(&bytes[0])
            && ((bytes[1].is_ascii_digit() && bytes[2].is_ascii_digit())
                || (bytes[1] == b'x' && bytes[2] == b'x'));
        if !valid {
            return Err(Refusal::Invalid(format!(
                "Status {} is not a status: use a code such as 200 or a class such as 2xx.",
                checked.len() + 1
            )));
        }
        if !checked.contains(&text) {
            checked.push(text);
        }
    }
    Ok(checked)
}

/// Whether `code` is one of `statuses`.
pub fn status_matches(code: u16, statuses: &[String]) -> bool {
    let code = code.to_string();
    statuses.iter().any(|status| {
        *status == code || (status.ends_with("xx") && status.as_bytes()[0] == code.as_bytes()[0])
    })
}

/// A checked definition: its URL, its headers in the order they are sent, and its assertions.
pub type Checked = (String, Vec<(String, String)>, Assertions);

/// A whole definition, checked: what can be stored and sent.
pub fn check_definition(
    url: &str,
    method: &str,
    headers: &[(String, String)],
    assertions: &Assertions,
) -> Result<Checked, Refusal> {
    let url = check_url(url)?;
    let headers = check_headers(headers)?;
    let statuses = check_statuses(&assertions.statuses)?;
    if method == "HEAD" && assertions.body_contains.is_some() {
        return Err(Refusal::Invalid(
            "A HEAD request has no body to look in: use GET, or leave the text out.".to_owned(),
        ));
    }
    Ok((
        url,
        headers,
        Assertions {
            statuses,
            ..assertions.clone()
        },
    ))
}

/// How one run went: the attempt it stores, and how many attempts it took.
#[derive(Debug, Clone, PartialEq)]
pub struct RunResult {
    pub attempt: Attempt,
    /// 1, or 2 when the first attempt failed.
    pub attempts: u32,
}

/// One run: an attempt, and one more after [RETRY_PAUSE] when the first fails. The second
/// attempt is the run's result, whichever way it goes.
pub async fn run(http: &JobHttp, resolver: &dyn Resolve, request: &Request) -> RunResult {
    run_with_pause(http, resolver, request, RETRY_PAUSE).await
}

pub(crate) async fn run_with_pause(
    http: &JobHttp,
    resolver: &dyn Resolve,
    request: &Request,
    pause: Duration,
) -> RunResult {
    let first = attempt::send(http, resolver, request).await;
    if first.passed {
        return RunResult {
            attempt: first,
            attempts: 1,
        };
    }
    tokio::time::sleep(pause).await;
    RunResult {
        attempt: attempt::send(http, resolver, request).await,
        attempts: 2,
    }
}

/// Seals a synthetic monitor's headers where they are stored and opens them to send a request.
/// Errors never hold a header's value or the stored text.
pub trait HeaderSealer: Send + Sync + 'static {
    /// `headers`, never empty, sealed for the synthetic monitor `id`; a refusal says why in words
    /// for the caller.
    fn seal(&self, id: &str, headers: &[(String, String)]) -> Result<String, Refusal>;
    /// The headers sealed for `id`, in the order they were sent; words for the log otherwise.
    fn open(&self, id: &str, sealed: &str) -> Result<Vec<(String, String)>, String>;
}

/// The installation's key (`STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE`): the headers as JSON pairs,
/// sealed for [HEADERS_PURPOSE] and the synthetic monitor's id.
impl HeaderSealer for Credentials {
    fn seal(&self, id: &str, headers: &[(String, String)]) -> Result<String, Refusal> {
        let text = Value::Array(
            headers
                .iter()
                .map(|(name, value)| json!([name, value]))
                .collect(),
        )
        .to_string();
        Credentials::seal(self, HEADERS_PURPOSE, id, &text).map_err(|error| match error {
            struct_credentials::SecretError::Unconfigured => Refusal::Invalid(
                "Headers are stored sealed, and this server has no key to seal them with: \
                 set STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE, or leave the headers out."
                    .to_owned(),
            ),
            _ => Refusal::Invalid(
                "The headers can't be stored: together they are too long.".to_owned(),
            ),
        })
    }

    fn open(&self, id: &str, sealed: &str) -> Result<Vec<(String, String)>, String> {
        let secret = Credentials::open(self, HEADERS_PURPOSE, id, sealed)
            .map_err(|error| format!("the stored headers can't be opened: {}", error.kind()))?;
        serde_json::from_str(secret.expose())
            .map_err(|_| "the stored headers can't be read".to_owned())
    }
}

/// The words the routes answer with where the owner of the synthetic monitors is named.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Wording {
    /// The refusal of a create when [MAX_MONITORS] are kept.
    pub limit_reached: String,
}

impl Default for Wording {
    fn default() -> Self {
        Wording {
            limit_reached: format!("An installation can have {MAX_MONITORS} synthetic monitors."),
        }
    }
}

/// Everything synthetic monitors need: where they are kept, how their requests go out, how their
/// headers are sealed, where runs are made from and the words naming their owner.
#[derive(Clone)]
pub struct Synthetics {
    pub store: Arc<dyn SyntheticStore>,
    pub http: JobHttp,
    pub resolver: Arc<dyn Resolve>,
    pub headers: Arc<dyn HeaderSealer>,
    /// Where runs are made from: a new synthetic monitor's location, and a run's when its row
    /// names none. [LOCATION] unless given.
    pub location: String,
    pub wording: Wording,
    /// How long after a failed attempt the second one is made: [RETRY_PAUSE] but in tests.
    pub retry_pause: Duration,
}

impl Synthetics {
    /// Synthetic monitors kept in `store`, sent with `http` and the system's resolver, their
    /// headers sealed with `credentials`, run from [LOCATION] and worded for an installation.
    pub fn new(store: Arc<dyn SyntheticStore>, http: JobHttp, credentials: Credentials) -> Self {
        Synthetics {
            store,
            http,
            resolver: Arc::new(struct_notify::SystemResolver),
            headers: Arc::new(credentials),
            location: LOCATION.to_owned(),
            wording: Wording::default(),
            retry_pause: RETRY_PAUSE,
        }
    }

    /// These, with headers sealed and opened by `sealer`.
    pub fn with_header_sealer(mut self, sealer: Arc<dyn HeaderSealer>) -> Self {
        self.headers = sealer;
        self
    }

    /// These, with runs made from `location`.
    pub fn with_location(mut self, location: impl Into<String>) -> Self {
        self.location = location.into();
        self
    }

    /// These, answering with `wording`.
    pub fn with_wording(mut self, wording: Wording) -> Self {
        self.wording = wording;
        self
    }

    /// Kept in memory, sent to public addresses only, with no key to seal headers with.
    pub fn in_memory() -> Self {
        Synthetics::new(
            Arc::new(store::MemorySyntheticStore::new()),
            JobHttp::default(),
            Credentials::default(),
        )
    }

    /// One run of `request`.
    pub async fn run(&self, request: &Request) -> RunResult {
        run_with_pause(
            &self.http,
            self.resolver.as_ref(),
            request,
            self.retry_pause,
        )
        .await
    }

    /// Refuse, with [Refusal::UnsafeUrl], a URL the guard would never send to, as a run judges
    /// it, when it is saved. A name with no address is allowed (it may not exist yet; a run
    /// reports it as `dns`), and so is a lookup that has not answered in 5 seconds.
    pub async fn ensure_public(&self, url: &str) -> Result<(), Refusal> {
        use struct_notify::outbound::JobError;
        match tokio::time::timeout(
            Duration::from_secs(5),
            self.http.check(url, self.resolver.as_ref()),
        )
        .await
        {
            Err(_) => Ok(()),
            Ok(Ok(())) => Ok(()),
            Ok(Err(JobError::Dns | JobError::NoAddresses)) => Ok(()),
            Ok(Err(_)) => Err(Refusal::UnsafeUrl),
        }
    }

    /// `headers` sealed for the synthetic monitor `id`; none when there are none.
    pub fn seal(&self, id: &str, headers: &[(String, String)]) -> Result<Option<String>, Refusal> {
        if headers.is_empty() {
            return Ok(None);
        }
        self.headers.seal(id, headers).map(Some)
    }

    /// The headers sealed for `id`, in the order they were sent.
    pub fn open(&self, id: &str, sealed: Option<&str>) -> Result<Vec<(String, String)>, String> {
        match sealed {
            None => Ok(Vec::new()),
            Some(sealed) => self.headers.open(id, sealed),
        }
    }
}

/// Where a run's points go, with the [Synthetics] the rounds make runs of.
#[derive(Clone)]
pub struct Runner {
    pub synthetics: Synthetics,
    pub writer: Arc<dyn MetricWriter>,
}

#[cfg(test)]
mod tests;
