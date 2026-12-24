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

/// ClickHouse's code for a statement it can't parse, which is also how it refuses one longer than
/// the `max_query_size` it applies to the login.
const SYNTAX_ERROR: u32 = 62;
/// How ClickHouse's message begins when a statement was longer than its `max_query_size`.
const QUERY_SIZE_EXCEEDED: &str = "Max query size exceeded";
/// What a read ClickHouse refused as too long fails with, for the reader to say what to change.
const TOO_LARGE: &str = "ClickHouse refused this read's statement as longer than the \
     max_query_size it applies to the telemetry reader's login; filter the query to fewer \
     Observation events or spans, select fewer attributes, or raise max_query_size for that login";

/// Whether ClickHouse refused a statement as longer than its `max_query_size`: its syntax error
/// code with the message it gives that refusal, so other syntax errors keep their own text.
fn too_large(code: Option<u32>, message: &str) -> bool {
    code == Some(SYNTAX_ERROR) && message.contains(QUERY_SIZE_EXCEEDED)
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
                    if too_large(code, &message) {
                        ReadError::Failed(TOO_LARGE.into())
                    } else if refused_for_capacity(code, &message) {
                        ReadError::Busy(text)
                    } else {
                        ReadError::Failed(text)
                    }
                }
                other => ReadError::Failed(other.to_string()),
            })
    }

    /// The bytes of the statement [`TelemetryReader::query_bound`] sends ClickHouse for `read`, as
    /// its `max_query_size` counts them: with the answer's format, and after large array
    /// parameters move into the request body. Nothing is sent. Refused as that read is, for a read
    /// compiled for another share of the tables.
    pub fn statement_bytes(&self, read: &Read) -> Result<usize, String> {
        let parameters = parameter_names(read);
        let pairs = self.pairs(read, &OUTPUT_SETTINGS, &parameters)?;
        Ok(ClickHouse::text_bytes(&summarized_sql(&read.sql), &pairs))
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
        let sql = summarized_sql(&read.sql);
        // A refusal's name is the one the client read from ClickHouse's whole answer, before its
        // message was cut; what a log line says of it is that code and name.
        let (answer, summary) = self
            .sent(|| self.client.text_summarized(&sql, &pairs))
            .await
            .map_err(|error| match error {
                Error::Server { code, message, .. } if too_large(code, &message) => {
                    QueryReadError::other("QueryTooLarge", TOO_LARGE)
                }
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

/// What [`ClickHouseTelemetry::summarized`] sends for `sql`: the statement, its answer asked for
/// with names and types.
fn summarized_sql(sql: &str) -> String {
    format!("{sql}\nFORMAT JSONCompactEachRowWithNamesAndTypes")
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
    fn only_clickhouse_s_query_size_refusal_reads_as_a_statement_too_large() {
        let refused =
            "Code: 62. DB::Exception: Max query size exceeded (can be increased with the \
                       `max_query_size` setting): Syntax error: failed at position 262145. \
                       (SYNTAX_ERROR) (version 26.6.8.7 (official build))";
        assert!(too_large(Some(62), refused));
        let syntax = "Code: 62. DB::Exception: Syntax error: failed at position 8 (end of query): \
                      Expected one of: ... (SYNTAX_ERROR)";
        assert!(!too_large(Some(62), syntax));
        assert!(!too_large(None, refused));
        assert!(!too_large(Some(159), refused));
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
        let named = "span.name = 'charge' AND customer.tier = 'pro'";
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
            ("traces", "p99(duration)", named, None, true, percentile),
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
            (
                "logs",
                "sum(order.amount_cents)",
                completed,
                None,
                true,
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
                    let encoding = if signal == "logs" {
                        r#"{"kind":"event","event_name":"checkout.completed","fields":[{"name":"order.amount_cents","type":"int"}]}"#
                    } else {
                        r#"{"kind":"span","definition_id":"def_checkout","output_id":"out_charge","span_name":{"literal":"charge"},"span_kind":"server","fields":[{"name":"customer.tier","type":"string"}],"version":1}"#
                    };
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
                let name_first = mixed && filter == named;
                assert_eq!(
                    read.sql.contains(" FROM logs WHERE EventName = {p")
                        || read.sql.contains(" FROM traces WHERE SpanName = {p"),
                    name_first
                );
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
    fn only_a_required_nonempty_name_equality_is_tested_first_and_every_placeholder_is_bound() {
        use struct_ql::contract::QueryDoc;
        use struct_ql::results::{QueryAnswer, QueryOptions, QueryReply, QueryRun, QueryStep};
        use struct_ql::{TextParser, Timestamp};

        let event = r#"{"kind":"event","event_name":"checkout.completed","fields":[{"name":"order.amount_cents","type":"int"}]}"#;
        let span = r#"{"kind":"span","definition_id":"def_checkout","output_id":"out_charge","span_name":{"literal":"charge"},"span_kind":"server","fields":[{"name":"customer.tier","type":"string"}],"version":1}"#;
        let now = Timestamp::parse_iso("2026-10-28T12:00:00Z").unwrap();
        for (signal, filter, first) in [
            ("logs", "log.event_name = 'checkout.completed'", false),
            (
                "logs",
                "order.amount_cents >= 1 AND log.event_name = 'checkout.completed'",
                false,
            ),
            (
                "logs",
                "log.event_name = 'checkout.completed' OR order.amount_cents >= 1",
                false,
            ),
            ("logs", "log.event_name != 'checkout.completed'", false),
            ("logs", "order.amount_cents >= 1", false),
            ("logs", "log.event_name = ''", false),
            (
                "traces",
                "span.name = 'charge' AND customer.tier = 'pro'",
                true,
            ),
            (
                "traces",
                "span.name = 'charge' OR customer.tier = 'pro'",
                false,
            ),
            ("traces", "customer.tier = 'pro'", false),
            ("traces", "span.name != 'charge'", false),
            ("traces", "span.name = 'charge'", true),
            ("traces", "span.name = ''", false),
            (
                "traces",
                "span.name = 'charge' OR span.name = 'refund'",
                false,
            ),
            ("traces", "#op = 'pay'", false),
            ("traces", "#op = 'pay' AND span.name = 'charge'", true),
        ] {
            for group_by in [serde_json::json!([]), serde_json::json!(["service.name"])] {
                let mut doc = serde_json::json!({
                    "kind": "query", "version": "struct-condition/1", "result": "scalar",
                    "range": {"last": "15m"},
                    "queries": [{"name":"A", "signal":signal, "filter":filter, "aggregation":"count()",
                        "groupBy":group_by}]
                });
                if filter.contains("#op") {
                    doc["derived"] = serde_json::json!([{"name": "#op", "signal": "traces",
                        "field": "span.name", "kind": "map", "values": {"charge": "pay"},
                        "default": "other"}]);
                }
                let doc = QueryDoc::from_text(&doc.to_string()).unwrap();
                let options = QueryOptions {
                    encodings: true,
                    ..QueryOptions::default()
                };
                let scope = ReadScope::single("default");
                let mut run =
                    QueryRun::new(doc, now, scope, "local", options, TextParser::shared());
                run.start();
                run.resume(QueryAnswer::Reply(QueryReply::EncodingVersion(1)));
                let encoding = if signal == "logs" { event } else { span };
                let step = run.resume(QueryAnswer::Reply(QueryReply::Encodings(vec![(
                    "ab".repeat(32),
                    encoding.into(),
                )])));
                let QueryStep::NeedRead(request) = step else {
                    panic!("{step:?}")
                };
                let read = bound(&request);
                let case = format!("{signal} {filter} {group_by}");
                let typed = read.sql.contains("UNION ALL");
                assert_eq!(
                    read.sql.contains(" FROM logs WHERE EventName = {p")
                        || read.sql.contains(" FROM traces WHERE SpanName = {p"),
                    first,
                    "{case}: {}",
                    read.sql
                );
                for (at, _) in read.sql.match_indices("{p") {
                    let name = &read.sql[at + 1..at + read.sql[at..].find(':').unwrap()];
                    assert!(
                        read.parameters.iter().any(|(n, _)| n == name),
                        "{case}: {name} is unbound"
                    );
                }
                assert_eq!(
                    read.settings
                        .iter()
                        .filter(|(n, v)| n == "allow_reorder_prewhere_conditions" && v == "0")
                        .count(),
                    usize::from(typed && signal == "traces"),
                    "{case}"
                );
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
