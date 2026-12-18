//! [`TelemetryReader`] over ClickHouse, with `struct-telemetry`'s client.

use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use struct_telemetry::{ClickHouse, Error};
use tokio::time::Instant;

use struct_ql::pyfmt::float_repr;
use struct_ql::{ReadRequest, ReadSummary, Row, SettingValue};

use std::sync::Arc;
use std::time::Duration;

use struct_ql::compile::observation::ObservationCatalog;
use struct_ql::scope::ReadScope;

use super::arrivals::{
    coverage_read, event_arrivals_read, max_execution_time, metric_arrivals_read,
    typed_event_arrivals_read, Read, ARRIVAL_SIGNALS, EVENT_READ_BUDGET,
};
use super::room::{
    answer_by_leaving, at_login_query_cap, random_jitter, with_room, Jitter, DEFAULT_ROOM_WAIT,
};
use super::rows::{typed_rows, OUTPUT_SETTINGS};
use super::{
    bound, refused_for_capacity, refused_text, Arrival, QueryReadError, ReadError, TelemetryReader,
};

/// What the hosted API's client sends with every read besides the read's own settings: times in
/// parameters read in any common form, and a read stopped in ClickHouse when its caller stops
/// waiting for it.
const CLIENT_SETTINGS: [(&str, &str); 2] = [
    ("date_time_input_format", "best_effort"),
    ("cancel_http_readonly_queries_on_client_close", "1"),
];

/// What `struct-telemetry`'s client sends of its own: `wait_end_of_query` with every statement, so
/// that an error comes back as an error and not inside an answer already begun, and with the rows
/// it reads itself (the services' reads) integers of 64 bits as numbers, which those rows are read
/// as.
const CLIENT_OWN: [&str; 2] = [
    "wait_end_of_query",
    "output_format_json_quote_64bit_integers",
];

/// Why a reader may not be built to send `name` with every read ([`ClickHouseTelemetry::scoped`]),
/// if it may not: the reader or its client sends it to read the answers, which another value would
/// break; or it names the scope's database or a read's parameter.
fn reserved(name: &str) -> Option<&'static str> {
    if CLIENT_OWN.contains(&name) {
        Some("the ClickHouse client sends it itself")
    } else if OUTPUT_SETTINGS.iter().any(|(output, _)| *output == name) {
        Some("the reader reads the answers by it")
    } else if name == "database" {
        Some("the read scope names the database")
    } else if name.starts_with("param_") {
        Some("it names a read's parameter")
    } else {
        None
    }
}

/// ClickHouse's default `max_query_size`, the most bytes of a statement it parses: what the reader
/// checks against while it can't learn the value its login reads with ([`QuerySize`]).
const DEFAULT_MAX_QUERY_SIZE: usize = 262_144;
/// How long the reader checks against the default after it failed to learn its login's
/// `max_query_size`, before it asks again.
const QUERY_SIZE_RETRY: Duration = Duration::from_secs(60);
/// What asks ClickHouse the `max_query_size` it applies to the reader's login: its user's and
/// settings profile's value, or the server's default, under the settings the reader sends.
const QUERY_SIZE_READ: &str = "SELECT getSetting('max_query_size') AS size";

/// What the reader has learned of the `max_query_size` ClickHouse applies to its reads.
#[derive(Clone, Copy, Debug)]
enum QuerySize {
    Unasked,
    Known(usize),
    /// The ask failed at this time: the default is used until [`QUERY_SIZE_RETRY`] has passed.
    Failed(Instant),
}

#[derive(Deserialize)]
struct QuerySizeRow {
    size: u64,
}
/// What an estimate of a statement puts before it ([`super::estimate`]): a statement sent is kept
/// short enough for its estimate to be sent too.
const ESTIMATE_PREFIX: &str = "EXPLAIN ESTIMATE ";

/// Why the statement of `bytes` that `sql` is sent as, with `pairs`, is not sent: more than the
/// `max_query_size` `pairs` gives ClickHouse, which wins as ClickHouse applies it, or else
/// `login`'s, the value ClickHouse applies to the reader's login, once a statement that isn't an
/// estimate has room for its estimate's prefix. The text holds no value of the read.
fn too_long(sql: &str, bytes: usize, pairs: &[(&str, &str)], login: usize) -> Option<String> {
    let limit = pairs
        .iter()
        .rev()
        .find(|(name, _)| *name == "max_query_size")
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(login);
    let estimate = if sql.starts_with(ESTIMATE_PREFIX) {
        0
    } else {
        ESTIMATE_PREFIX.len()
    };
    if bytes.saturating_add(estimate) <= limit {
        return None;
    }
    let counted = if estimate == 0 {
        String::new()
    } else {
        format!(" with the {estimate} bytes its estimate adds")
    };
    Some(format!(
        "the statement for this read would be {bytes} bytes, past the {limit} bytes ClickHouse \
         accepts (max_query_size){counted}; filter the query to fewer Observation events or \
         spans, select fewer attributes, or raise the max_query_size ClickHouse applies to the \
         telemetry reader's login"
    ))
}

/// What the services list's reads leave of their 30 seconds ([`EVENT_READ_BUDGET`]) for the read
/// itself once a wait for room is over: they wait the hosted service's 20 seconds and no longer,
/// whatever the reader's wait, so a login still full then answers busy before those 30 seconds end
/// (a wait the budget ended would fail instead).
const SERVICES_READ_LEAVES: Duration = Duration::from_secs(10);

/// Telemetry read from one ClickHouse database, through its views, in one read scope.
#[derive(Clone)]
pub struct ClickHouseTelemetry {
    client: ClickHouse,
    /// Where the reads go and what they keep to; its database is the one the views are read in.
    scope: ReadScope,
    /// Sent last with every read, each name once: the settings the reader was built with, then the
    /// scope's share setting when it has one.
    fixed: Vec<(String, String)>,
    /// How long a read someone waits on may wait for room at its login's query cap ([`super::room`]).
    room_wait: Duration,
    /// How each pause of that wait is drawn.
    jitter: Jitter,
    /// The `max_query_size` ClickHouse applies to the reader's login, once learned; clones share it.
    query_size: Arc<std::sync::Mutex<QuerySize>>,
}

impl std::fmt::Debug for ClickHouseTelemetry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClickHouseTelemetry")
            .field("client", &self.client)
            .field("scope", &self.scope)
            .field("fixed", &self.fixed)
            .field("room_wait", &self.room_wait)
            .finish_non_exhaustive()
    }
}

impl ClickHouseTelemetry {
    /// Read the views of `database`, the database `struct-telemetry`'s runner keeps at its head:
    /// one installation's tables ([`ReadScope::single`]), with no settings besides the reader's own.
    pub fn new(client: ClickHouse, database: impl Into<String>) -> ClickHouseTelemetry {
        ClickHouseTelemetry {
            client,
            scope: ReadScope::single(database),
            fixed: Vec::new(),
            room_wait: DEFAULT_ROOM_WAIT,
            jitter: random_jitter(),
            query_size: Arc::new(std::sync::Mutex::new(QuerySize::Unasked)),
        }
    }

    /// This reader, with a read someone waits on waiting up to `wait` for room when ClickHouse
    /// refuses it at its login's query cap ([`super::room`]); zero answers it busy at once. A reader waits
    /// [`DEFAULT_ROOM_WAIT`] unless given another.
    pub fn with_room_wait(mut self, wait: Duration) -> ClickHouseTelemetry {
        self.room_wait = wait;
        self
    }

    /// How long a read someone waits on may wait for room at its login's query cap.
    pub fn room_wait(&self) -> Duration {
        self.room_wait
    }

    /// Read the views of `scope`'s database, with every statement compiled in `scope`
    /// ([`TelemetryReader::scope`]), and send `settings`, each a name and its value as text, with
    /// every read, after everything the reader sends of its own. When the scope keeps to a share of
    /// the tables, its setting ([`ReadScope::settings`]) is sent last too, so every read carries it,
    /// not only the reads compiled in the scope; it replaces a setting of `settings` with its name.
    ///
    /// A fixed setting is sent once, with its fixed value: a setting the reader would otherwise send
    /// under its name (the hosted client's, the read's own) is left out of its place. The settings
    /// the answers are read by are the reader's own, and so are the database and the reads'
    /// parameters: settings that name `wait_end_of_query` or
    /// `output_format_json_quote_64bit_integers` (the ClickHouse client sends them itself), one of
    /// [`OUTPUT_SETTINGS`], `database` or a `param_` name are refused, and no reader is built. A
    /// read whose own settings give the share's setting another value was compiled for another
    /// share, and is refused before anything is sent.
    pub fn scoped(
        client: ClickHouse,
        scope: ReadScope,
        settings: Vec<(String, String)>,
    ) -> Result<ClickHouseTelemetry, String> {
        let share = scope
            .share
            .iter()
            .map(|share| (share.setting.clone(), share.value.clone()));
        let mut fixed: Vec<(String, String)> = Vec::new();
        for (name, value) in settings.into_iter().chain(share) {
            if let Some(why) = reserved(&name) {
                return Err(format!(
                    "the telemetry reader can't send {name} with every read: {why}"
                ));
            }
            fixed.retain(|(kept, _)| *kept != name);
            fixed.push((name, value));
        }
        Ok(ClickHouseTelemetry {
            client,
            scope,
            fixed,
            room_wait: DEFAULT_ROOM_WAIT,
            jitter: random_jitter(),
            query_size: Arc::new(std::sync::Mutex::new(QuerySize::Unasked)),
        })
    }

    /// What one read sends besides its statement, in order: the client's settings, the database,
    /// the read's own settings (a client's or read's setting the reader fixes left out), the
    /// default block size for attribute aggregates, `output` (settings that change only how values
    /// are written in the answer), the read's parameters
    /// (`param_<name>`, named in `parameters`), then the fixed settings, which name neither the
    /// database, an `output` setting nor a parameter ([`ClickHouseTelemetry::scoped`]). Refused when
    /// the read's own settings name the scope's share with another value.
    fn pairs<'a>(
        &'a self,
        read: &'a Read,
        output: &[(&'a str, &'a str)],
        parameters: &'a [(String, &'a str)],
    ) -> Result<Vec<(&'a str, &'a str)>, String> {
        if let Some(share) = &self.scope.share {
            if let Some((_, value)) = read
                .settings
                .iter()
                .find(|(name, value)| *name == share.setting && *value != share.value)
            {
                tracing::error!(
                    setting = %share.setting,
                    "a telemetry read compiled for another share of the tables was refused"
                );
                return Err(format!(
                    "the reader refused a read whose {} is {value:?}, not its scope's {:?}",
                    share.setting, share.value
                ));
            }
        }
        let unfixed = |name: &str| !self.fixed.iter().any(|(fixed, _)| fixed == name);
        let mut pairs: Vec<(&str, &str)> = CLIENT_SETTINGS
            .iter()
            .copied()
            .filter(|(name, _)| unfixed(name))
            .collect();
        pairs.push(("database", self.scope.database.as_str()));
        pairs.extend(
            read.settings
                .iter()
                .filter(|(name, _)| unfixed(name))
                .map(|(name, value)| (name.as_str(), value.as_str())),
        );
        if let Some(size) =
            struct_ql::compile::raw::attribute_aggregate_block_size(&read.sql, &read.settings)
        {
            if unfixed("max_block_size") {
                pairs.push(("max_block_size", size));
            }
        }
        pairs.extend(output.iter().copied());
        pairs.extend(
            parameters
                .iter()
                .map(|(name, value)| (name.as_str(), *value)),
        );
        pairs.extend(
            self.fixed
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        );
        Ok(pairs)
    }

    /// The `max_query_size` ClickHouse applies to this reader's reads when a read sends none of
    /// its own. It is asked of ClickHouse ([`QUERY_SIZE_READ`]) with the settings the reader
    /// sends, so a value set on its login's user or settings profile counts, the first time a
    /// statement is past the default, and kept for the reader and its clones. When the ask fails,
    /// the reader checks against ClickHouse's default ([`DEFAULT_MAX_QUERY_SIZE`]), or the
    /// `max_query_size` its own settings send, which wins anyway, and asks again after
    /// [`QUERY_SIZE_RETRY`]; the read goes on either way.
    async fn login_query_size(&self) -> usize {
        let now = Instant::now();
        match *self.query_size.lock().unwrap_or_else(|e| e.into_inner()) {
            QuerySize::Known(size) => return size,
            QuerySize::Failed(at) if now.duration_since(at) < QUERY_SIZE_RETRY => {
                return DEFAULT_MAX_QUERY_SIZE
            }
            _ => {}
        }
        let read = Read {
            sql: QUERY_SIZE_READ.into(),
            parameters: Vec::new(),
            settings: Vec::new(),
        };
        let asked = match self.pairs(&read, &[], &[]) {
            Ok(pairs) => self
                .client
                .rows::<QuerySizeRow>(&read.sql, &pairs)
                .await
                .ok()
                .and_then(|rows| rows.first().map(|row| row.size))
                .and_then(|size| usize::try_from(size).ok()),
            Err(_) => None,
        };
        let learned = match asked {
            Some(size) => QuerySize::Known(size),
            None => {
                tracing::warn!(
                    "the telemetry reader could not read its login's max_query_size; it checks \
                     statements against ClickHouse's default"
                );
                QuerySize::Failed(now)
            }
        };
        *self.query_size.lock().unwrap_or_else(|e| e.into_inner()) = learned;
        match learned {
            QuerySize::Known(size) => size,
            _ => DEFAULT_MAX_QUERY_SIZE,
        }
    }

    /// Why the statement of `bytes` that `sql` is sent as, with `pairs`, is not sent
    /// ([`too_long`]). A statement within ClickHouse's default needs no more; past it, unless the
    /// read sends a `max_query_size` of its own, the reader's login's value decides
    /// ([`ClickHouseTelemetry::login_query_size`]), so a reader asks ClickHouse only once a
    /// statement is that long.
    async fn refusal(&self, sql: &str, bytes: usize, pairs: &[(&str, &str)]) -> Option<String> {
        let past_default = too_long(sql, bytes, pairs, DEFAULT_MAX_QUERY_SIZE)?;
        if pairs.iter().any(|(name, _)| *name == "max_query_size") {
            return Some(past_default);
        }
        too_long(sql, bytes, pairs, self.login_query_size().await)
    }

    /// Run one statement and read its rows. `output` adds settings that change only how values are
    /// written in the answer.
    async fn rows<T: DeserializeOwned>(
        &self,
        read: &Read,
        output: &[(&str, &str)],
    ) -> Result<Vec<T>, ReadError> {
        let parameters = parameter_names(read);
        let pairs = self
            .pairs(read, output, &parameters)
            .map_err(ReadError::Failed)?;
        let bytes = ClickHouse::rows_bytes(&read.sql, &pairs);
        if let Some(why) = self.refusal(&read.sql, bytes, &pairs).await {
            return Err(ReadError::Failed(why));
        }
        // A failure's text holds no value of the read: a refusal's is its code and name, and the
        // client's own texts leave out the URL, the statement and the rows.
        self.sent(|| self.client.rows(&read.sql, &pairs))
            .await
            .map_err(|error| match error {
                Error::Server {
                    code,
                    name,
                    message,
                    ..
                } => {
                    let text = refused_text(code, name.as_deref());
                    if refused_for_capacity(code, &message) {
                        ReadError::Busy(text)
                    } else {
                        ReadError::Failed(text)
                    }
                }
                other => ReadError::Failed(other.to_string()),
            })
    }

    /// One statement's rows, typed as the hosted API's client returns them, and what ClickHouse said
    /// it read (its `X-ClickHouse-Summary`, final with `wait_end_of_query`), when it said.
    async fn summarized(
        &self,
        read: &Read,
    ) -> Result<(Vec<Row>, Option<ReadSummary>), QueryReadError> {
        let parameters = parameter_names(read);
        let pairs = self
            .pairs(read, &OUTPUT_SETTINGS, &parameters)
            .map_err(|refused| QueryReadError::other("ScopeRefused", refused))?;
        let sql = format!("{}\nFORMAT JSONCompactEachRowWithNamesAndTypes", read.sql);
        let bytes = ClickHouse::text_bytes(&sql, &pairs);
        if let Some(why) = self.refusal(&sql, bytes, &pairs).await {
            return Err(QueryReadError::other("QueryTooLarge", why));
        }
        // A refusal's name is the one the client read from ClickHouse's whole answer, before its
        // message was cut; what a log line says of it is that code and name.
        let (answer, summary) = self
            .sent(|| self.client.text_summarized(&sql, &pairs))
            .await
            .map_err(|error| match error {
                Error::Server {
                    code,
                    name,
                    message,
                    ..
                } => QueryReadError::refused(code, name.as_deref(), &message),
                Error::Transport(message) => QueryReadError::other("OperationalError", message),
                Error::Decode(message) => QueryReadError::other("DatabaseError", message),
            })?;
        let rows = typed_rows(&answer)
            .map_err(|message| QueryReadError::other("DatabaseError", message))?;
        let summary = summary.map(|s| ReadSummary {
            read_rows: s.read_rows,
            read_bytes: s.read_bytes,
            elapsed_ns: s.elapsed_ns,
        });
        Ok((rows, summary))
    }

    /// One read's answer from `send`, sent again while ClickHouse refuses it at its login's query
    /// cap and its wait for room lasts ([`super::room`]).
    async fn sent<T, F, Fut>(&self, send: F) -> Result<T, Error>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T, Error>>,
    {
        let refused = |error: &Error| match error {
            Error::Server { code, message, .. } => at_login_query_cap(*code, message),
            _ => false,
        };
        with_room(self.room_wait, &self.jitter, refused, send).await
    }

    /// One signal's statement, with the typed Observation records of `observations` when given,
    /// sent with the time left of the reads' budget, and stopped when the budget runs out.
    async fn event_arrivals(
        &self,
        signal: struct_ql::contract::Signal,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
        limit: usize,
        observations: Option<&ObservationCatalog>,
        deadline: Instant,
    ) -> Result<Vec<Arrival>, ReadError> {
        let past_budget = || {
            ReadError::Failed(format!(
                "the services read ran past its {} s budget",
                EVENT_READ_BUDGET.as_secs()
            ))
        };
        let left = deadline.saturating_duration_since(Instant::now());
        let cap = max_execution_time(left).ok_or_else(past_budget)?;
        let read = match observations {
            None => event_arrivals_read(signal, since, until, limit, cap),
            Some(observations) => {
                // Typed records carry what the scope stamps them with: nothing, for one
                // installation.
                let stamp = self.scope.stamp();
                let stamped;
                let observations = if observations.stamp == stamp {
                    observations
                } else {
                    stamped = observations.with_stamp(stamp);
                    &stamped
                };
                typed_event_arrivals_read(signal, since, until, limit, cap, observations)
                    .map_err(ReadError::Failed)?
            }
        };
        let rows: Vec<EventRow> = tokio::time::timeout(left, self.rows(&read, &[]))
            .await
            .map_err(|_| past_budget())??;
        rows.into_iter()
            .map(|row| {
                Ok(Arrival {
                    service_name: row.service,
                    signal: signal.as_str(),
                    last_seen_at: Utc.timestamp_micros(row.last_us).single().ok_or_else(|| {
                        ReadError::Failed("the column last_us is not a time".into())
                    })?,
                    count: row.n,
                })
            })
            .collect()
    }

    /// The metrics' statement, after reading how far the hourly rollup reaches.
    async fn metric_arrivals(
        &self,
        since: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        // ISO output writes every time as UTC, whatever the server's time zone; the values and
        // the statements are unchanged.
        let iso = [("date_time_output_format", "iso")];
        let coverage: Vec<CoverageRow> = self.rows(&coverage_read(), &iso).await?;
        let covered = match coverage
            .into_iter()
            .next()
            .and_then(|row| row.covered_until)
        {
            Some(text) => Some(clickhouse_time("covered_until", &text)?),
            None => None,
        };
        let rows: Vec<MetricRow> = self
            .rows(&metric_arrivals_read(since, covered, limit), &iso)
            .await?;
        rows.into_iter()
            .map(|row| {
                Ok(Arrival {
                    service_name: row.service,
                    signal: "metrics",
                    last_seen_at: clickhouse_time("newest", &row.newest)?,
                    count: row.points,
                })
            })
            .collect()
    }
}

/// Each of `read`'s parameters under the name ClickHouse reads it by, `param_<name>`.
fn parameter_names(read: &Read) -> Vec<(String, &str)> {
    read.parameters
        .iter()
        .map(|(name, value)| (format!("param_{name}"), value.as_str()))
        .collect()
}

/// A setting's value as the hosted API's client sends it.
pub(super) fn setting_text(value: &SettingValue) -> String {
    match value {
        SettingValue::Int(number) => number.to_string(),
        SettingValue::Str(text) => text.clone(),
        SettingValue::Float(number) => float_repr(*number),
    }
}

#[derive(Deserialize)]
struct EventRow {
    service: String,
    last_us: i64,
    n: u64,
}

#[derive(Deserialize)]
struct CoverageRow {
    covered_until: Option<String>,
}

#[derive(Deserialize)]
struct MetricRow {
    service: String,
    newest: String,
    points: u64,
}

/// A time ClickHouse wrote with `date_time_output_format=iso` in `column`, to the microsecond:
/// digits past the sixth are dropped, as the hosted API's client drops them. A text that is not
/// one is named by its column, not quoted.
fn clickhouse_time(column: &str, text: &str) -> Result<DateTime<Utc>, ReadError> {
    let unreadable = || {
        ReadError::Failed(format!(
            "the column {column} is not a time ClickHouse writes"
        ))
    };
    let body = text.strip_suffix('Z').ok_or_else(unreadable)?;
    let (whole, fraction) = match body.split_once('.') {
        Some((whole, fraction)) => (whole, fraction),
        None => (body, ""),
    };
    if !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return Err(unreadable());
    }
    let micros: String = fraction.chars().chain("000000".chars()).take(6).collect();
    let at = NaiveDateTime::parse_from_str(&format!("{whole}.{micros}"), "%Y-%m-%dT%H:%M:%S%.6f")
        .map_err(|_| unreadable())?;
    Ok(Utc.from_utc_datetime(&at))
}

#[async_trait]
impl TelemetryReader for ClickHouseTelemetry {
    async fn service_arrivals(
        &self,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        let deadline = Instant::now() + EVENT_READ_BUDGET;
        let [traces, logs] = ARRIVAL_SIGNALS;
        let (traces, logs, metrics) = answer_by_leaving(deadline, SERVICES_READ_LEAVES, async {
            tokio::try_join!(
                self.event_arrivals(traces, since, until, limit, None, deadline),
                self.event_arrivals(logs, since, until, limit, None, deadline),
                self.metric_arrivals(since, limit),
            )
        })
        .await?;
        Ok(traces.into_iter().chain(logs).chain(metrics).collect())
    }

    async fn service_arrivals_with(
        &self,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
        limit: usize,
        observations: Arc<ObservationCatalog>,
        deadline: Instant,
    ) -> Result<Vec<Arrival>, ReadError> {
        let [traces, logs] = ARRIVAL_SIGNALS;
        let typed = Some(observations.as_ref());
        let (traces, logs, metrics) = answer_by_leaving(deadline, SERVICES_READ_LEAVES, async {
            tokio::try_join!(
                self.event_arrivals(traces, since, until, limit, typed, deadline),
                self.event_arrivals(logs, since, until, limit, typed, deadline),
                self.metric_arrivals(since, limit),
            )
        })
        .await?;
        Ok(traces.into_iter().chain(logs).chain(metrics).collect())
    }

    async fn query_bound(&self, read: &Read) -> Result<Vec<Row>, QueryReadError> {
        self.summarized(read).await.map(|(rows, _)| rows)
    }

    async fn query_summarized(
        &self,
        request: &ReadRequest,
    ) -> Result<(Vec<Row>, Option<ReadSummary>), QueryReadError> {
        self.summarized(&bound(request)).await
    }

    fn scope(&self) -> &ReadScope {
        &self.scope
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_statement_is_refused_past_the_query_size_clickhouse_applies_with_room_for_its_estimate() {
        const DEFAULT: usize = DEFAULT_MAX_QUERY_SIZE;
        let default: [(&str, &str); 0] = [];
        let raised = [("max_query_size", "300000")];
        let select = "SELECT 1";
        let estimate = "EXPLAIN ESTIMATE SELECT 1";
        assert_eq!(too_long(select, 262_127, &default, DEFAULT), None);
        assert_eq!(too_long(estimate, 262_144, &default, DEFAULT), None);
        assert_eq!(too_long(select, 262_145, &raised, DEFAULT), None);
        assert_eq!(too_long(select, 299_983, &raised, DEFAULT), None);
        assert_eq!(
            too_long(select, 262_128, &default, DEFAULT).unwrap(),
            "the statement for this read would be 262128 bytes, past the 262144 bytes ClickHouse \
             accepts (max_query_size) with the 17 bytes its estimate adds; filter the query to \
             fewer Observation events or spans, select fewer attributes, or raise the \
             max_query_size ClickHouse applies to the telemetry reader's login"
        );
        assert!(too_long(estimate, 262_145, &default, DEFAULT)
            .unwrap()
            .starts_with("the statement for this read would be 262145 bytes, past the 262144 bytes ClickHouse accepts (max_query_size);"));
        assert!(too_long(select, 299_984, &raised, DEFAULT).is_some());
        // The value the reader sends last is the one ClickHouse keeps.
        let twice = [("max_query_size", "100"), ("max_query_size", "300000")];
        assert_eq!(too_long(select, 299_983, &twice, DEFAULT), None);
        // The login's value counts when the reader sends none, and the reader's own wins over it.
        assert_eq!(too_long(select, 299_983, &default, 300_000), None);
        assert!(too_long(select, 299_984, &default, 300_000).is_some());
        assert!(too_long(select, 262_128, &[("max_query_size", "262144")], 300_000).is_some());
    }

    #[test]
    fn raw_and_mixed_attribute_aggregates_use_smaller_blocks_without_changing_their_limits() {
        use struct_ql::contract::QueryDoc;
        use struct_ql::results::{QueryAnswer, QueryOptions, QueryReply, QueryRun, QueryStep};
        use struct_ql::{TextParser, Timestamp};

        let client = ClickHouse::new(struct_telemetry::Connection {
            endpoint: "http://127.0.0.1:9".into(),
            user: "reader".into(),
            password: String::new(),
            timeout: Duration::from_secs(1),
        })
        .unwrap();
        let mut reader = ClickHouseTelemetry::new(client, "default");
        let now = Timestamp::parse_iso("2026-10-28T12:00:00Z").unwrap();
        let deployment_id = "6f1d2c3b-1a2b-4c3d-8e9f-0123456789ab";
        let relative = serde_json::json!({"last": "15m"});
        let absolute =
            serde_json::json!({"start": "2026-10-28T11:45:00Z", "end": "2026-10-28T12:00:00Z"});
        let deployed = serde_json::json!({"deployment": {"id": deployment_id}, "before": "15m"});
        let tier = "customer.tier = 'pro'";
        let completed = "log.event_name = 'checkout.completed'";
        let present = "customer.tier EXISTS";
        let service = "service.name = 'svc.1'";
        let map = Some("8192");
        let percentile = Some("4096");
        let p95 = Some("p95(duration) > 2");
        let nested = Some("count() >= 1 AND (p95(duration) > 2 OR p99(duration) > 3)");
        for (signal, aggregation, filter, having, mixed, block_size) in [
            ("traces", "p99(duration)", tier, None, false, percentile),
            ("traces", "p99(duration)", tier, None, true, percentile),
            ("traces", "count()", present, p95, false, percentile),
            ("traces", "count()", present, p95, true, percentile),
            ("traces", "count()", present, nested, true, percentile),
            ("traces", "p99(duration)", service, None, false, None),
            (
                "logs",
                "p99(order.amount_cents)",
                completed,
                None,
                false,
                map,
            ),
            (
                "logs",
                "sum(order.amount_cents)",
                completed,
                None,
                false,
                map,
            ),
            ("traces", "count()", present, None, false, map),
            ("logs", "count()", present, None, false, map),
            ("traces", "count()", service, None, false, None),
            ("logs", "count()", service, None, false, None),
        ] {
            for range in [&relative, &absolute, &deployed] {
                let mut doc = serde_json::json!({
                    "kind": "query", "version": "struct-condition/1", "result": "scalar", "range": range,
                    "queries": [{"name":"A", "signal":signal, "filter":filter, "aggregation":aggregation,
                        "groupBy":["service.name"]}]
                });
                if let Some(expr) = having {
                    doc["queries"][0]["having"] = expr.into();
                }
                let doc = QueryDoc::from_text(&doc.to_string()).unwrap();
                let options = QueryOptions {
                    encodings: mixed,
                    deployments: true,
                    ..QueryOptions::default()
                };
                let mut run = QueryRun::new(
                    doc,
                    now,
                    reader.scope.clone(),
                    "local",
                    options,
                    TextParser::shared(),
                );
                let mut step = run.start();
                if range == &deployed {
                    let deployment = struct_ql::deployment_range::RangeDeployment {
                        id: deployment_id.into(),
                        repository: "example/checkout".into(),
                        environment: "production".into(),
                        sha: "a1b2c3d".into(),
                        status: "success".into(),
                        deployed_at: now,
                    };
                    step = run.resume(QueryAnswer::Reply(QueryReply::Deployment(Some(deployment))));
                }
                if mixed {
                    run.resume(QueryAnswer::Reply(QueryReply::EncodingVersion(1)));
                    let encoding = r#"{"kind":"span","definition_id":"def_checkout","output_id":"out_order","span_name":{"literal":"order"},"span_kind":"server","fields":[{"name":"customer.tier","type":"string"}],"version":1}"#;
                    step = run.resume(QueryAnswer::Reply(QueryReply::Encodings(vec![(
                        "ab".repeat(32),
                        encoding.into(),
                    )])));
                }
                let QueryStep::NeedRead(request) = step else {
                    panic!("{step:?}")
                };
                let mut read = bound(&request);
                assert_eq!(read.sql.contains("UNION ALL"), mixed);
                assert_eq!(read.sql.contains("Timestamp >= {p"), range != &relative);
                assert_eq!(read.sql.contains("Timestamp < {p"), range != &relative);
                if having.is_some() {
                    assert!(read.sql.contains("HAVING"));
                    assert!(read.sql.contains("quantileExactOrNull(0.95)"));
                }
                if aggregation == "p99(duration)" {
                    assert!(read.sql.contains("quantileExactOrNull(0.99)"));
                }
                let sizes = |reader: &ClickHouseTelemetry, read: &Read| {
                    let sent = reader.pairs(read, &[], &[]).unwrap();
                    assert!(sent.contains(&("max_memory_usage", "500000000")));
                    assert!(sent.contains(&("max_bytes_to_read", "10000000000")));
                    sent.into_iter()
                        .filter(|(name, _)| *name == "max_block_size")
                        .map(|(_, v)| v.to_string())
                        .collect::<Vec<_>>()
                };
                if let Some(expected) = block_size {
                    assert_eq!(sizes(&reader, &read), [expected]);
                } else {
                    assert!(sizes(&reader, &read).is_empty());
                }
                for sql in [
                    format!("EXPLAIN ESTIMATE {}", read.sql),
                    format!("{} ORDER BY value DESC LIMIT 11", read.sql),
                    read.sql.replace("{p", "{s0p"),
                    read.sql.replacen("SELECT ", "SELECT DISTINCT ", 1),
                ] {
                    assert!(sizes(
                        &reader,
                        &Read {
                            sql,
                            ..read.clone()
                        }
                    )
                    .is_empty());
                }
                read.settings.push(("max_block_size".into(), "1024".into()));
                assert_eq!(sizes(&reader, &read), ["1024"]);
                reader.fixed.push(("max_block_size".into(), "512".into()));
                assert_eq!(sizes(&reader, &read), ["512"]);
                reader.fixed.clear();
            }
        }
    }

    #[test]
    fn clickhouse_times_are_read_to_the_microsecond() {
        let at = |text| clickhouse_time("newest", text).unwrap().to_rfc3339();
        assert_eq!(
            at("2026-12-02T00:30:15.123456789Z"),
            "2026-12-02T00:30:15.123456+00:00"
        );
        assert_eq!(at("2026-12-02T23:00:00Z"), "2026-12-02T23:00:00+00:00");
        assert_eq!(
            at("2026-12-02T23:00:00.5Z"),
            "2026-12-02T23:00:00.500+00:00"
        );
        assert_eq!(
            clickhouse_time("newest", "2026-12-02 23:00:00").unwrap_err(),
            ReadError::Failed("the column newest is not a time ClickHouse writes".into())
        );
    }
}
