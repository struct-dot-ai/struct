//! Execute Struct QL reads ([`struct_ql::ReadRequest`]) over ClickHouse's HTTP interface.
//!
//! - **The login and scope.** The monitor login is used when set, otherwise the shared login.
//!   Each reader has an explicit [`ReadScope`]. Reads apply its settings and `readonly = 1` before
//!   admission ([`scoped_read_settings`]). One installation reads its configured database.
//! - **The request** is clickhouse-connect's, parameter for parameter ([`request`]): server-side
//!   parameters, Struct QL's settings in its order, `<sql>\n FORMAT Native`.
//! - **The answer** is decoded from Native ([`native`]) into the values the Python reader hands Struct QL.
//!   Its size is bounded as the Python reader's is: Struct QL caps rows (1,001 a batch of new rows,
//!   `max_result_rows` 5,000, or 100,000 for a history read), not bytes, and neither reader sends
//!   `max_result_bytes`; what stops a read of large rows is the query's own `max_memory_usage`
//!   (500 MB). On ClickHouse 25.8 that leaves about
//!   127 MiB for a batch of 1,001 rows and over 300 MiB for 5,000 groups of large keys. An answer is
//!   read whole and then decoded, so it takes about twice its size at its peak; in a replica's 2 GiB,
//!   14 maximal batches at once fit and 16 do not. Admission does not count answer bytes.
//! - **A failure** reads as the Python reader's, and carries its class ([`failure`]).
//! - **Admission and the budget.** Each read takes one of the process's 16 monitor places
//!   ([`admission`]) and runs under the check's 60-second budget ([`budget`]): `max_execution_time` is
//!   capped at the time left, and a read still running when the budget ends is stopped.
//! - **Connections.** Each attempt then takes one of the reader's 12 connections ([`connections`]),
//!   waiting at most until the connect deadline (10 to 11 s) as the Python reader's aiohttp pool does,
//!   and gets 60 s (`sock_read`) for its answer once it is sent.
//! - **Cancellation.** A read whose future is dropped (the check cancelled, or its budget gone) drops
//!   its HTTP connection. Every read is read-only and sent with
//!   `cancel_http_readonly_queries_on_client_close = 1`, so ClickHouse stops the query (code 394), as
//!   it does for the Python reader since #5271; nothing else is sent (a `KILL QUERY` would be refused
//!   to the read logins, code 497).
//!
//! No PostgreSQL is involved.

pub mod admission;
pub mod budget;
pub mod connections;
pub mod failure;
pub mod native;
pub mod request;
pub mod transport;

#[cfg(test)]
mod stalls;
#[cfg(test)]
mod tests;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use struct_monitors::words::Words;
use struct_ql::scope::ReadScope;
use struct_ql::{ReadOutcome, ReadRequest, Row, SettingValue};

pub use admission::Admission;
pub use budget::CheckBudget;
pub use connections::Connections;
pub use failure::{FailureClass, ReadFailure};
pub use request::ClientSettings;
pub use transport::Transport;

use transport::{Incoming, NoAnswer, Outgoing};

/// Every request's own HTTP limit (`_HTTP_TIMEOUT_SECONDS`: the 30 s server cap plus 30 s to drain), from
/// when it is sent: aiohttp's `sock_read`.
pub const HTTP_TIMEOUT_SECONDS: u64 = 60;
/// `connect_timeout`: aiohttp's `connect` (a connection from the pool or newly made) and `sock_connect`.
pub const CONNECT_TIMEOUT_SECONDS: u64 = 10;
/// Attempts at one read when ClickHouse answers 429, 503 or 504, or the server closes the connection
/// (clickhouse-connect's `query_retries` 2, plus the first).
pub const ATTEMPTS: u32 = 3;
const RETRY_STATUSES: [u16; 3] = [429, 503, 504];
/// The settings clickhouse-connect's start-up reads (it reads them all) to decide what it sends.
const CLIENT_SETTING_NAMES: [&str; 6] = [
    "date_time_input_format",
    "cast_string_to_dynamic_use_inference",
    "cancel_http_readonly_queries_on_client_close",
    "enable_http_compression",
    "send_progress_in_http_headers",
    "http_headers_progress_interval_ms",
];

/// Which login reads run as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Login {
    /// `CLICKHOUSE_MONITOR_USERNAME`: the monitor workload's own login.
    Monitor,
    /// `CLICKHOUSE_USERNAME`, when the monitor login isn't set.
    Shared,
}

/// Where and as whom the reader reads (the Python server's names).
#[derive(Clone)]
pub struct Settings {
    pub host: String,
    pub port: u16,
    pub database: String,
    pub username: String,
    pub password: String,
    pub login: Login,
    pub secure: bool,
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database", &self.database)
            .field("username", &self.username)
            .field("login", &self.login)
            .field("secure", &self.secure)
            .finish_non_exhaustive()
    }
}

impl Settings {
    /// `CLICKHOUSE_HOST`, `CLICKHOUSE_PORT` (8443), `CLICKHOUSE_DATABASE` (`default`),
    /// `CLICKHOUSE_USERNAME` and `CLICKHOUSE_PASSWORD`, and the monitor login's pair
    /// `CLICKHOUSE_MONITOR_USERNAME` / `CLICKHOUSE_MONITOR_PASSWORD`: both or neither.
    pub fn from_env() -> Result<Settings, String> {
        Settings::from_vars(|name| std::env::var(name).ok())
    }

    pub fn from_vars(get: impl Fn(&str) -> Option<String>) -> Result<Settings, String> {
        let required = |name: &str| {
            get(name)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("{name} must be set"))
        };
        let host = required("CLICKHOUSE_HOST")?;
        let port = match get("CLICKHOUSE_PORT").map(|value| value.trim().to_string()) {
            None => 8443,
            Some(text) if text.is_empty() => 8443,
            Some(text) => text
                .parse::<u16>()
                .map_err(|_| format!("CLICKHOUSE_PORT must be a port number, not {text:?}"))?,
        };
        let database = get("CLICKHOUSE_DATABASE")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "default".into());
        let shared_user = required("CLICKHOUSE_USERNAME")?;
        let shared_password = get("CLICKHOUSE_PASSWORD")
            .ok_or_else(|| "CLICKHOUSE_PASSWORD must be set".to_string())?;
        let monitor_user = get("CLICKHOUSE_MONITOR_USERNAME")
            .map(|value| value.trim().to_string())
            .unwrap_or_default();
        let monitor_password = get("CLICKHOUSE_MONITOR_PASSWORD").unwrap_or_default();
        let (username, password, login) = match (monitor_user.is_empty(), monitor_password.is_empty()) {
            (true, true) => (shared_user, shared_password, Login::Shared),
            (false, false) => (monitor_user, monitor_password, Login::Monitor),
            _ => {
                return Err(
                    "ClickHouse monitor login is half set: set both its username and password, or neither"
                        .into(),
                )
            }
        };
        let secure = uses_tls(&host, port);
        Ok(Settings {
            host,
            port,
            database,
            username,
            password,
            login,
            secure,
        })
    }

    /// The client's `scheme://host:port`, as clickhouse-connect names it in its errors.
    pub fn url(&self) -> String {
        let scheme = if self.secure { "https" } else { "http" };
        format!("{scheme}://{}:{}", self.host, self.port)
    }
}

/// `uses_tls`: ClickHouse Cloud (`*.clickhouse.cloud`) and port 8443 are TLS; anything else is plain.
pub fn uses_tls(host: &str, port: u16) -> bool {
    let normalized = host.trim().to_lowercase();
    let normalized = normalized.trim_end_matches('.');
    normalized == "clickhouse.cloud" || normalized.ends_with(".clickhouse.cloud") || port == 8443
}

/// What ClickHouse said a successful read read (`X-ClickHouse-Summary`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadSummary {
    pub read_rows: u64,
    pub read_bytes: u64,
    pub elapsed_ns: u64,
}

impl ReadSummary {
    fn parse(header: &str) -> Option<ReadSummary> {
        let value: serde_json::Value = serde_json::from_str(header).ok()?;
        let number = |key: &str| -> Option<u64> {
            match value.get(key)? {
                serde_json::Value::String(text) => text.parse().ok(),
                serde_json::Value::Number(number) => number.as_u64(),
                _ => None,
            }
        };
        Some(ReadSummary {
            read_rows: number("read_rows")?,
            read_bytes: number("read_bytes")?,
            elapsed_ns: number("elapsed_ns").unwrap_or(0),
        })
    }
}

/// One read's result.
#[derive(Clone, Debug, PartialEq)]
pub struct Read {
    /// The `query_id` it was sent with (`None`: never sent).
    pub query_id: Option<String>,
    pub result: Result<Answered, ReadFailure>,
}

/// A read that came back with rows.
#[derive(Clone, Debug, PartialEq)]
pub struct Answered {
    pub rows: Vec<Row>,
    pub summary: Option<ReadSummary>,
}

impl Read {
    fn failed(query_id: Option<String>, failure: ReadFailure) -> Read {
        Read {
            query_id,
            result: Err(failure),
        }
    }

    /// What Struct QL takes.
    pub fn into_outcome(self) -> ReadOutcome {
        match self.result {
            Ok(answered) => ReadOutcome::Rows(answered.rows),
            Err(failure) => ReadOutcome::Failed(failure.error),
        }
    }

    /// The failure's class, if it failed.
    pub fn class(&self) -> Option<FailureClass> {
        self.result.as_ref().err().map(|failure| failure.class)
    }
}

/// The reader: one HTTP client for one login with its connections, and the process's admission.
pub struct Reader {
    transport: Arc<dyn Transport>,
    connections: Arc<Connections>,
    settings: Settings,
    /// `scheme://host:port`, as clickhouse-connect names it in a server error.
    url: String,
    /// `scheme://host:port/`, where requests go.
    endpoint: String,
    client: ClientSettings,
    admission: Arc<Admission>,
    server_version: String,
    scope: ReadScope,
    words: Words,
}

impl Reader {
    /// Sign in and read what the login may change, as clickhouse-connect's start-up does: a wrong
    /// login fails here, at boot, not at the first check.
    pub async fn connect(
        settings: Settings,
        admission: Arc<Admission>,
        scope: ReadScope,
    ) -> Result<Reader, String> {
        Reader::new(
            settings,
            admission,
            ClientSettings::python_defaults(),
            scope,
        )?
        .start_up()
        .await
    }

    /// The same, its TLS trusting `roots` as well as the bundled web roots, and not
    /// `SSL_CERT_FILE`'s ([`transport::Http::trusting`]): for a caller that names its own
    /// certificate authorities.
    pub async fn connect_trusting(
        settings: Settings,
        admission: Arc<Admission>,
        roots: &[reqwest::Certificate],
        scope: ReadScope,
    ) -> Result<Reader, String> {
        let http = transport::Http::trusting(roots)?;
        Reader::with_transport(
            settings,
            admission,
            ClientSettings::python_defaults(),
            Arc::new(http),
            Connections::python_defaults(),
            scope,
        )
        .start_up()
        .await
    }

    /// [`Reader::connect`]'s statements, run by this reader.
    async fn start_up(self) -> Result<Reader, String> {
        let mut reader = self;
        let version = reader
            .command("SELECT version(), timezone() FORMAT TabSeparated", &[])
            .await?;
        reader.server_version = version.split('\t').next().unwrap_or("").trim().to_string();
        let names = CLIENT_SETTING_NAMES
            .iter()
            .map(|name| format!("'{name}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let rows = reader
            .command(
                &format!(
                    "SELECT name, value, readonly FROM system.settings WHERE name IN ({names}) FORMAT TabSeparated"
                ),
                &[],
            )
            .await?;
        let probe = reader
            .raw(
                "SELECT 1 AS check\n FORMAT Native",
                &[(
                    "client_protocol_version".to_string(),
                    native::PROTOCOL_VERSION.to_string(),
                )],
            )
            .await;
        let protocol =
            matches!(&probe, Ok(body) if body.get(8..16) == Some(b"\x01\x01\x05check".as_slice()));
        reader.client = client_settings(&rows, protocol);
        if !reader
            .client
            .leading
            .iter()
            .any(|(name, _)| name == "cancel_http_readonly_queries_on_client_close")
        {
            tracing::warn!(
                "monitor_evaluator.clickhouse_cancel_unavailable user={}: the login may not set \
                 cancel_http_readonly_queries_on_client_close, so a cancelled read runs on to its own limit",
                reader.settings.username
            );
        }
        tracing::info!(
            "ClickHouse reader ready: {}:{}/{} as {} ({} login); server {}; protocol {}",
            reader.settings.host,
            reader.settings.port,
            reader.settings.database,
            reader.settings.username,
            match reader.settings.login {
                Login::Monitor => "monitor",
                Login::Shared => "shared",
            },
            reader.server_version,
            reader.client.protocol_version.unwrap_or(0)
        );
        Ok(reader)
    }

    /// A reader that sends `client` on every read, without the start-up's statements (tests, and a
    /// caller that has run them): reqwest's client, with the Python reader's 12 connections.
    pub fn new(
        settings: Settings,
        admission: Arc<Admission>,
        client: ClientSettings,
        scope: ReadScope,
    ) -> Result<Reader, String> {
        let http = transport::Http::new()?;
        Ok(Reader::with_transport(
            settings,
            admission,
            client,
            Arc::new(http),
            Connections::python_defaults(),
            scope,
        ))
    }

    /// The same over `transport` and `connections` (a scripted ClickHouse, in the tests).
    pub fn with_transport(
        settings: Settings,
        admission: Arc<Admission>,
        client: ClientSettings,
        transport: Arc<dyn Transport>,
        connections: Arc<Connections>,
        scope: ReadScope,
    ) -> Reader {
        let url = settings.url();
        Reader {
            transport,
            connections,
            endpoint: format!("{url}/"),
            url,
            settings,
            client,
            admission,
            server_version: String::new(),
            scope,
            words: Words::default(),
        }
    }

    /// This reader, its failures' texts naming the share of the tables as `words` say.
    pub fn with_words(mut self, words: Words) -> Reader {
        self.words = words;
        self
    }

    pub fn server_version(&self) -> &str {
        &self.server_version
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    pub fn client_settings(&self) -> &ClientSettings {
        &self.client
    }

    /// The reader's connections.
    pub fn connections(&self) -> &Arc<Connections> {
        &self.connections
    }

    /// A start-up statement's answer as text, or the error as the Python client would raise it.
    async fn command(&self, sql: &str, extra: &[(String, String)]) -> Result<String, String> {
        let body = self.raw(sql, extra).await?;
        Ok(String::from_utf8_lossy(&body).into_owned())
    }

    async fn raw(&self, sql: &str, extra: &[(String, String)]) -> Result<Vec<u8>, String> {
        let mut query = vec![("database".to_string(), self.settings.database.clone())];
        query.extend(extra.iter().cloned());
        let _connection = self
            .connections
            .acquire()
            .await
            .map_err(|_| self.connection_timed_out(&query))?;
        let outgoing = Outgoing {
            url: &self.endpoint,
            username: &self.settings.username,
            password: &self.settings.password,
            query: &query,
            content_type: "text/plain; charset=utf-8",
            query_id: None,
            body: sql.as_bytes(),
        };
        let limit = tokio::time::Instant::now() + Duration::from_secs(HTTP_TIMEOUT_SECONDS);
        let response = match tokio::time::timeout_at(limit, self.transport.send(outgoing)).await {
            Err(_) => return Err(failure::READ_TIMEOUT_TEXT.into()),
            Ok(Err(no_answer)) if no_answer.connect_timed_out => {
                return Err(self.connection_timed_out(&query))
            }
            Ok(Err(no_answer)) => return Err(failure::network_error_text(&no_answer.text)),
            Ok(Ok(response)) => response,
        };
        let status = response.status();
        let code = response.header("x-clickhouse-exception-code");
        let body = match tokio::time::timeout_at(limit, response.body()).await {
            Err(_) => return Err(failure::READ_TIMEOUT_TEXT.into()),
            Ok(Err(no_answer)) => return Err(failure::network_error_text(&no_answer.text)),
            Ok(Ok(body)) => body,
        };
        if (200..300).contains(&status) && code.is_none() {
            Ok(body)
        } else {
            Err(failure::server_error_text(
                status,
                code.as_deref(),
                &body,
                &self.url,
            ))
        }
    }

    /// aiohttp's `ConnectionTimeoutError` for a request with `query` (its URL as aiohttp names it).
    fn connection_timed_out(&self, query: &[(String, String)]) -> String {
        failure::connection_timeout_text(&request::python_url(&self.settings, &self.client, query))
    }

    /// One of Struct QL's reads for `context_key`'s check, under its `budget`.
    pub async fn read(
        &self,
        context_key: &str,
        request: &ReadRequest,
        budget: &CheckBudget,
    ) -> Read {
        InstallationReader {
            reader: self,
            context_key,
        }
        .read(request, budget)
        .await
    }
}

struct InstallationReader<'a> {
    reader: &'a Reader,
    context_key: &'a str,
}

impl InstallationReader<'_> {
    async fn read(&self, request: &ReadRequest, budget: &CheckBudget) -> Read {
        let settings = match self.settings(request, budget) {
            Ok(settings) => settings,
            Err(failure) => return Read::failed(None, failure),
        };
        let query_id = uuid::Uuid::new_v4().to_string();
        let sending = AtomicBool::new(false);
        let spent = |sent: bool| Read {
            query_id: sent.then(|| query_id.clone()),
            result: Err(ReadFailure::new(
                budget.spent().message,
                "ConditionTimeBudgetError",
                sent,
            )),
        };
        let work = async {
            let place = match self.admit().await {
                Ok(place) => place,
                Err(failure) => return Read::failed(None, failure),
            };
            let read = self
                .reader
                .send(request, &settings, &query_id, &sending)
                .await;
            drop(place);
            read
        };
        match tokio::time::timeout_at(budget.ends_at(), work).await {
            // Stopped mid-flight (its connection closed, so ClickHouse stops the query), or while it waited
            // for a place or a connection.
            Err(_) => spent(sending.load(Ordering::Relaxed)),
            // A result finished after the budget is not used.
            Ok(read) if budget.check().is_err() => spent(read.query_id.is_some()),
            Ok(read) => read,
        }
    }

    fn settings(
        &self,
        request: &ReadRequest,
        budget: &CheckBudget,
    ) -> Result<Vec<(String, String)>, ReadFailure> {
        scoped_read_settings(&self.reader.scope, &request.settings, budget)
    }

    async fn admit(&self) -> Result<admission::Place, ReadFailure> {
        self.reader
            .admission
            .admit(self.context_key)
            .await
            .map_err(|busy| {
                ReadFailure::new(
                    failure::capacity_busy_text(
                        self.reader.words,
                        self.context_key,
                        busy.waited_seconds,
                    ),
                    "QueryCapacityBusy",
                    false,
                )
            })
    }
}

impl Reader {
    /// The read's attempts: each with a connection of its own, and 60 s from when it is sent.
    async fn send(
        &self,
        request: &ReadRequest,
        settings: &[(String, String)],
        query_id: &str,
        sending: &AtomicBool,
    ) -> Read {
        let boundary = uuid::Uuid::new_v4().simple().to_string();
        let http = request::build(
            &self.client,
            &self.settings.database,
            &request.sql,
            &request.parameters,
            settings,
            query_id,
            &boundary,
        );
        let block_info = self.client.protocol_version.is_some();
        let failed = |message: String, type_name: &str| {
            let sent = sending.load(Ordering::Relaxed);
            Read::failed(
                sent.then(|| query_id.to_string()),
                ReadFailure::new(message, type_name, sent),
            )
        };
        let mut attempt: u32 = 0;
        loop {
            attempt += 1;
            // aiohttp's connector: a connection free now, or one given back before the connect deadline.
            let Ok(connection) = self.connections.acquire().await else {
                return failed(self.connection_timed_out(&http.query), "OperationalError");
            };
            let outgoing = Outgoing {
                url: &self.endpoint,
                username: &self.settings.username,
                password: &self.settings.password,
                query: &http.query,
                content_type: &http.content_type,
                query_id: Some(query_id),
                body: &http.body,
            };
            let limit = tokio::time::Instant::now() + Duration::from_secs(HTTP_TIMEOUT_SECONDS);
            let send = transport::track_send(self.transport.send(outgoing), sending);
            let response: Box<dyn Incoming> = match tokio::time::timeout_at(limit, send).await {
                // `sock_read`: nothing came back within the client's 60 s.
                Err(_) => return failed(failure::READ_TIMEOUT_TEXT.into(), "OperationalError"),
                Ok(Err(NoAnswer {
                    connect_timed_out: true,
                    ..
                })) => {
                    // A new connection not made in time: aiohttp's ConnectionTimeoutError as well.
                    return failed(self.connection_timed_out(&http.query), "OperationalError");
                }
                Ok(Err(no_answer)) => {
                    if attempt < ATTEMPTS && no_answer.closed {
                        drop(connection);
                        tokio::time::sleep(Duration::from_secs_f64(0.1 * f64::from(attempt))).await;
                        continue;
                    }
                    return failed(
                        failure::network_error_text(&no_answer.text),
                        "OperationalError",
                    );
                }
                Ok(Ok(response)) => response,
            };
            let status = response.status();
            let code = response.header("x-clickhouse-exception-code");
            if (200..300).contains(&status) && code.is_none() {
                let summary = response
                    .header("x-clickhouse-summary")
                    .as_deref()
                    .and_then(ReadSummary::parse);
                return match tokio::time::timeout_at(limit, response.body()).await {
                    Err(_) => failed(failure::READ_TIMEOUT_TEXT.into(), "OperationalError"),
                    Ok(Err(no_answer)) => failed(
                        failure::network_error_text(&no_answer.text),
                        "OperationalError",
                    ),
                    Ok(Ok(body)) => match native::decode(&body, block_info) {
                        Ok(decoded) => Read {
                            query_id: Some(query_id.to_string()),
                            result: Ok(Answered {
                                rows: decoded.rows,
                                summary,
                            }),
                        },
                        Err(error) => failed(
                            format!("the reader could not decode ClickHouse's answer: {error}"),
                            "DecodeError",
                        ),
                    },
                };
            }
            let retried = RETRY_STATUSES.contains(&status);
            if retried && attempt < ATTEMPTS {
                drop(response);
                drop(connection);
                tokio::time::sleep(Duration::from_secs_f64(0.1 * f64::from(attempt))).await;
                continue;
            }
            // clickhouse-connect reads the body for its message, or goes without one.
            let body = match tokio::time::timeout_at(limit, response.body()).await {
                Ok(Ok(body)) => body,
                _ => Vec::new(),
            };
            let text = failure::server_error_text(status, code.as_deref(), &body, &self.url);
            return failed(
                text,
                if retried {
                    "OperationalError"
                } else {
                    "DatabaseError"
                },
            );
        }
    }
}

/// What clickhouse-connect's start-up decides to send, from the login's `system.settings` rows
/// (`name\tvalue\treadonly`) and whether the protocol probe answered with block info.
pub fn client_settings(rows: &str, protocol: bool) -> ClientSettings {
    // (is_set, is_writable) as `setting_status` reads them; a setting not listed is neither.
    let status = |name: &str| -> (bool, bool) {
        rows.lines()
            .filter_map(|line| {
                let mut fields = line.split('\t');
                Some((fields.next()?, fields.next()?, fields.next()?))
            })
            .find(|(row_name, _, _)| *row_name == name)
            .map(|(_, value, readonly)| (value != "0", readonly.trim() != "1"))
            .unwrap_or((false, false))
    };
    let mut leading = Vec::new();
    if status("date_time_input_format").1 {
        leading.push((
            "date_time_input_format".to_string(),
            "best_effort".to_string(),
        ));
    }
    if status("cast_string_to_dynamic_use_inference").1 {
        leading.push((
            "cast_string_to_dynamic_use_inference".to_string(),
            "1".to_string(),
        ));
    }
    let cancel = status("cancel_http_readonly_queries_on_client_close");
    if cancel.1 && !cancel.0 {
        leading.push((
            "cancel_http_readonly_queries_on_client_close".to_string(),
            "1".to_string(),
        ));
    }
    let mut trailing = Vec::new();
    let progress = status("send_progress_in_http_headers");
    if progress.1 && !progress.0 {
        trailing.push(("send_progress_in_http_headers".to_string(), "1".to_string()));
    }
    if (progress.0 || progress.1) && status("http_headers_progress_interval_ms").1 {
        // min(120000, max(10000, (send_receive_timeout - 5) * 1000)) with the 60 s timeout.
        trailing.push((
            "http_headers_progress_interval_ms".to_string(),
            "55000".to_string(),
        ));
    }
    // `send_comp_setting`: Python asks for compressed answers (its default `compress=True` always finds
    // an encoding) unless the login has it on already or may not change it.
    let compression = status("enable_http_compression");
    ClientSettings {
        leading,
        protocol_version: protocol.then_some(native::PROTOCOL_VERSION),
        trailing,
        compression: compression.1 && !compression.0,
    }
}

/// The settings a read is sent with in `scope`, the reader's own: the
/// read's, `max_execution_time` capped by the budget, and `readonly = 1`; and, when the scope has a
/// share, the share's setting, a read that names another value for it refused. One installation's
/// scope has no share: nothing more is sent or required.
pub fn scoped_read_settings(
    scope: &ReadScope,
    settings: &[(String, SettingValue)],
    budget: &CheckBudget,
) -> Result<Vec<(String, String)>, ReadFailure> {
    if let Some(share) = &scope.share {
        let expected = SettingValue::Str(share.value.clone());
        if let Some((_, value)) = settings
            .iter()
            .find(|(name, value)| *name == share.setting && *value != expected)
        {
            return Err(ReadFailure::new(
                format!(
                    "the reader refused a read whose {} is {value:?}, not its scope's {}",
                    share.setting, share.value
                ),
                "ScopeRefused",
                false,
            ));
        }
    }
    let mut capped = budget
        .cap(settings)
        .map_err(|spent| ReadFailure::new(spent.message, "ConditionTimeBudgetError", false))?;
    match capped.iter_mut().find(|(name, _)| name == "readonly") {
        Some(slot) => slot.1 = "1".into(),
        None => capped.push(("readonly".into(), "1".into())),
    }
    if let Some(share) = &scope.share {
        if !capped.iter().any(|(name, _)| *name == share.setting) {
            capped.push((share.setting.clone(), share.value.clone()));
        }
    }
    Ok(capped)
}

/// A transport error and its causes, without the URL (which holds the read's parameters).
pub fn describe(error: reqwest::Error) -> String {
    use std::error::Error as _;
    let error = error.without_url();
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.ends_with(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

/// The server closed a kept-alive connection (aiohttp's `ServerDisconnectedError` and remote-close
/// errors), which clickhouse-connect retries; never a refused connection or a timeout.
pub fn server_closed_the_connection(error: &reqwest::Error) -> bool {
    use std::error::Error as _;
    if error.is_connect() || error.is_timeout() {
        return false;
    }
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(hyper) = cause.downcast_ref::<hyper::Error>() {
            if hyper.is_incomplete_message() || hyper.is_closed() {
                return true;
            }
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            if matches!(
                io.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
            ) {
                return true;
            }
        }
        source = cause.source();
    }
    false
}
