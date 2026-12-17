//! Validate field and metric names with one lookup per name.
//!
//! Validation rejects a field or metric name only when its catalog says the name doesn't exist;
//! [`NameChecker::check`] builds that catalog from the names a document uses
//! (`struct_ql::validate::catalog_lookups`):
//!
//! - **One lookup per name**: does any row of the last 7 days carry this key? A metric name's lookup
//!   counts its points in each metric table, so it gets the type the listing gives it. Lookups run
//!   on one thread with small blocks ([`lookup_settings`]).
//! - **Within 2 seconds** ([`NAME_CHECK_SECONDS`]): a name whose lookup hasn't answered by then goes
//!   unchecked (`pending`), and the document runs anyway; the answer's `namesUnchecked` says which
//!   names, why and what to do. The lookup keeps running within its own ClickHouse limit, and its
//!   answer is kept, so the next query uses it. At most [`MAX_LOOKUPS_IN_FLIGHT`] lookups run at
//!   once in a server; a name beyond them is unchecked (`busy`) rather than queued.
//! - **Kept** per name for 5 minutes, found or missing, at most [`LOOKUP_CACHE_ENTRIES`] answers
//!   (the least recently used goes first). A lookup ClickHouse refused for capacity is not kept, so
//!   the next query asks again; one that failed otherwise (a ClickHouse limit, its own timeout
//!   included) stays unchecked for those 5 minutes.
//! - **Did-you-mean**: only when a name is missing, from the catalog's known names
//!   ([`super::ConditionCatalog::known`]) for that name's signal, within what is left of the 2
//!   seconds. A read that doesn't answer in time runs on and fills the catalog's cache. Those keys
//!   exist, so they are accepted too; they never reject a name.
//!
//! - **Typed Observation records** are not in the maps a lookup reads. An attribute name of traces
//!   or logs that the installation's Observation encodings give typed records exists: the encodings
//!   are read beside the lookups, within the same 2 seconds, unless every attribute is already
//!   found, by the one read of them the catalog shares between concurrent checks and its own
//!   callers ([`super::ConditionCatalog::shared_typed_names`]). When they aren't read in time
//!   (`pending`) or can't be (`error`), a name missing from today's maps goes unchecked rather than
//!   rejected.
//!
//! Left out, and why: the hosted checker admits at most 16 encodings reads at once across its
//! accounts, so a check can find none could start (`busy`); one installation has one at a time.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::{BoxFuture, FutureExt, Shared};
use serde::Serialize;
use struct_ql::contract::Signal;
use struct_ql::fields::KnownFields;
use struct_ql::interfaces::{MetricType, TelemetryCatalog};
use struct_ql::validate::{LookupKind, NameLookup};
use struct_ql::{ParamValue, ReadRequest, Row, RowValue, SettingValue};
use tokio::time::Instant;

use super::known::{catalog_settings, TypedNames, CACHE_SECONDS};
use super::{ConditionCatalog, TelemetryReader};

/// How long a check waits for its lookups (`name_checks.NAME_CHECK_SECONDS`).
pub const NAME_CHECK_SECONDS: f64 = 2.0;
/// A lookup's own ClickHouse cap, also once nobody waits for it (`name_checks.LOOKUP_SECONDS`).
const LOOKUP_SECONDS: i64 = 10;
/// The 7 days validation has always known (`name_checks.LOOKUP_LOOKBACK_SECONDS`).
const LOOKUP_LOOKBACK_SECONDS: i128 = 604_800;
/// The most lookup answers kept (`name_checks.LOOKUP_CACHE_ENTRIES`).
pub const LOOKUP_CACHE_ENTRIES: usize = 4_096;
/// The most lookups running at once; a name beyond them is unchecked (`busy`).
pub const MAX_LOOKUPS_IN_FLIGHT: usize = 64;
const SINCE: &str = "now() - toIntervalSecond({lookback:UInt32})";
/// An exponential histogram answers as its own type, then as `histogram`.
const METRIC_TABLES: [(&str, &str); 4] = [
    ("metrics_gauge", "'gauge'"),
    (
        "metrics_sum",
        "if(any(IsMonotonic), 'counter', 'updown_counter')",
    ),
    ("metrics_histogram", "'histogram'"),
    ("metrics_exponential_histogram", "'exponential_histogram'"),
];
/// `name_checks.UNCHECKED_HINT`.
pub const UNCHECKED_HINT: &str = "Struct couldn't check these names against the telemetry, so a misspelled one would read as no data: confirm them with describe_telemetry before trusting an empty result. A pending or busy name is checked again by the next query (a pending lookup may have answered by then); one whose lookup failed, a ClickHouse timeout included, is checked again after 5 minutes.";

/// `name_checks.LOOKUP_SETTINGS`: the catalog's limits, 10 seconds, one thread, small blocks.
pub fn lookup_settings() -> Vec<(String, SettingValue)> {
    let mut settings = catalog_settings();
    for (name, value) in [
        ("max_execution_time", SettingValue::Int(LOOKUP_SECONDS)),
        ("max_threads", SettingValue::Int(1)),
        ("max_block_size", SettingValue::Int(1_024)),
    ] {
        match settings.iter_mut().find(|(k, _)| k == name) {
            Some(slot) => slot.1 = value,
            None => settings.push((name.to_owned(), value)),
        }
    }
    settings
}

/// Why a name couldn't be checked (`name_checks.Reason`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// Not answered within the budget; still running, its answer serves the next query.
    Pending,
    /// No capacity to look it up; the next query asks again.
    Busy,
    Timeout,
    Memory,
    BytesRead,
    Error,
}

/// One name that couldn't be checked (`name_checks.UncheckedName`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UncheckedName {
    pub signal: &'static str,
    /// As a document writes it: the key, `resource.<key>`, or the metric's name.
    pub name: String,
    pub reason: Reason,
}

/// What validation checks the document's names against, and the names it couldn't check
/// (`name_checks.NameCheck`).
#[derive(Clone, Debug, PartialEq)]
pub struct NameCheck {
    pub catalog: TelemetryCatalog,
    pub unchecked: Vec<UncheckedName>,
}

/// The answer's `namesUnchecked` (`name_checks.names_unchecked_json`): which names, why, and what to
/// do.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NamesUnchecked {
    pub names: Vec<UncheckedName>,
    pub hint: &'static str,
}

impl NamesUnchecked {
    pub fn of(unchecked: &[UncheckedName]) -> NamesUnchecked {
        NamesUnchecked {
            names: unchecked.to_vec(),
            hint: UNCHECKED_HINT,
        }
    }
}

/// One lookup's answer: whether the name exists (and a metric's type), or why it is unchecked.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Answer {
    Found {
        exists: bool,
        metric_type: Option<MetricType>,
    },
    Unchecked(Reason),
}

type Lookup = Shared<BoxFuture<'static, Answer>>;

/// An attribute of a signal with typed Observation records (`name_checks._typed_signal`): events
/// and spans; metrics have none.
fn typed_signal(lookup: &NameLookup) -> bool {
    lookup.kind == LookupKind::Attribute && matches!(lookup.signal, Signal::Traces | Signal::Logs)
}

/// The encodings' names, or why a name missing from today's maps stays unchecked
/// (`name_checks._typed`): `pending` while they are still being read, `error` when they couldn't
/// be.
fn typed_names(discovery: &TypedNames) -> Result<BTreeMap<Signal, BTreeSet<String>>, Reason> {
    match discovery.peek() {
        None => {
            tracing::info!(
                "Condition name check: Observation encodings not read within the budget"
            );
            Err(Reason::Pending)
        }
        Some(Err(class)) => {
            tracing::warn!(%class, "Condition name check: Observation encodings unavailable");
            Err(Reason::Error)
        }
        Some(Ok(names)) => Ok(names.clone()),
    }
}

/// The lookups running now, the answers kept, and the catalog suggestions come from.
pub struct NameChecker {
    reader: Arc<dyn TelemetryReader>,
    catalog: Arc<ConditionCatalog>,
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    /// Kept answers, least recently used first.
    cache: Vec<(NameLookup, Instant, Answer)>,
    /// The lookups running now.
    reading: HashMap<NameLookup, Lookup>,
}

impl State {
    fn cached(&mut self, lookup: &NameLookup) -> Option<Answer> {
        let at = self.cache.iter().position(|(l, _, _)| l == lookup)?;
        if self.cache[at].1.elapsed() > CACHE_SECONDS {
            self.cache.remove(at);
            return None;
        }
        let entry = self.cache.remove(at);
        let answer = entry.2.clone();
        self.cache.push(entry);
        Some(answer)
    }

    fn store(&mut self, lookup: NameLookup, answer: Answer) {
        self.cache.retain(|(l, _, _)| *l != lookup);
        self.cache.push((lookup, Instant::now(), answer));
        while self.cache.len() > LOOKUP_CACHE_ENTRIES {
            self.cache.remove(0);
        }
    }
}

impl std::fmt::Debug for NameChecker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NameChecker").finish_non_exhaustive()
    }
}

impl NameChecker {
    pub fn new(reader: Arc<dyn TelemetryReader>, catalog: Arc<ConditionCatalog>) -> NameChecker {
        NameChecker {
            reader,
            catalog,
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    /// Each name's answer within `budget`, as the catalog validation checks the document against
    /// (`NameChecker.check`).
    pub async fn check(&self, lookups: &BTreeSet<NameLookup>, budget: Duration) -> NameCheck {
        let started = Instant::now();
        let wanted: Vec<NameLookup> = lookups.iter().cloned().collect();
        let mut answers: Vec<(NameLookup, Answer)> = Vec::new();
        let mut reading: Vec<(NameLookup, Lookup)> = Vec::new();
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            for lookup in &wanted {
                if let Some(answer) = state.cached(lookup) {
                    answers.push((lookup.clone(), answer));
                } else if let Some(running) = state.reading.get(lookup) {
                    reading.push((lookup.clone(), running.clone()));
                } else if state.reading.len() < MAX_LOOKUPS_IN_FLIGHT {
                    let running = self.start(lookup.clone());
                    state.reading.insert(lookup.clone(), running.clone());
                    reading.push((lookup.clone(), running));
                } else {
                    // No lookup started: the next query asks again.
                    answers.push((lookup.clone(), Answer::Unchecked(Reason::Busy)));
                }
            }
        }
        // A name one of the installation's Observation encodings has exists, whether or not
        // today's maps hold it: the encodings are read beside the lookups, within the same budget,
        // unless every attribute is already found.
        let needs_typed = wanted.iter().any(|lookup| {
            typed_signal(lookup)
                && !answers.iter().any(|(l, answer)| {
                    l == lookup && matches!(answer, Answer::Found { exists: true, .. })
                })
        });
        let discovery: Vec<TypedNames> = if needs_typed {
            vec![self.catalog.shared_typed_names()]
        } else {
            Vec::new()
        };
        let futures: Vec<Lookup> = reading.iter().map(|(_, f)| f.clone()).collect();
        tokio::join!(within(futures, budget), within(discovery.clone(), budget));
        for (lookup, future) in reading {
            let answer = future
                .peek()
                .cloned()
                .unwrap_or(Answer::Unchecked(Reason::Pending));
            answers.push((lookup, answer));
        }
        if let Some(discovery) = discovery.first() {
            let typed = typed_names(discovery);
            for (lookup, answer) in answers.iter_mut() {
                if !typed_signal(lookup) {
                    continue;
                }
                match &typed {
                    Ok(names) => {
                        let named = names
                            .get(&lookup.signal)
                            .is_some_and(|names| lookup.keys.iter().any(|key| names.contains(key)));
                        if named {
                            *answer = Answer::Found {
                                exists: true,
                                metric_type: None,
                            };
                        }
                    }
                    // Absent from today's maps proves nothing about typed records the encodings
                    // would have named.
                    Err(reason) => {
                        if matches!(answer, Answer::Found { exists: false, .. }) {
                            *answer = Answer::Unchecked(*reason);
                        }
                    }
                }
            }
        }
        let answer_of = |lookup: &NameLookup| {
            answers
                .iter()
                .find(|(l, _)| l == lookup)
                .map(|(_, a)| a.clone())
                .unwrap_or(Answer::Unchecked(Reason::Error))
        };
        let mut missing: BTreeSet<&'static str> = BTreeSet::new();
        for lookup in &wanted {
            if let Answer::Found { exists: false, .. } = answer_of(lookup) {
                missing.insert(lookup.signal.as_str());
            }
        }
        let suggestions = if missing.is_empty() {
            None
        } else {
            let left = budget.saturating_sub(started.elapsed());
            self.suggested(&missing, left).await
        };
        let check = assemble(&wanted, &answer_of, suggestions.as_ref());
        if !check.unchecked.is_empty() {
            let reasons: BTreeSet<&str> = check
                .unchecked
                .iter()
                .map(|u| reason_text(u.reason))
                .collect();
            tracing::info!(
                "Condition name check: {} of {} names unchecked ({})",
                check.unchecked.len(),
                wanted.len(),
                reasons.into_iter().collect::<Vec<_>>().join(", ")
            );
        }
        check
    }

    /// Start a lookup that runs to its end whoever waits for it, keeps its answer, and leaves the
    /// running lookups when it ends (`NameChecker._read`, `_lookup`).
    fn start(&self, lookup: NameLookup) -> Lookup {
        let reader = self.reader.clone();
        let state = self.state.clone();
        let key = lookup.clone();
        // Left running for the next query and the cache after its caller has gone: tried once at
        // the login's query cap ([`super::room::advisory`]).
        let task = tokio::spawn(super::room::advisory(async move {
            let request = lookup_request(&key);
            let answer = match reader.query(&request).await {
                Ok(rows) => answer(&key, &rows),
                Err(failure) => {
                    let reason = if failure.busy {
                        Reason::Busy
                    } else {
                        failure_reason(&failure.error.message)
                    };
                    tracing::warn!(
                        name = %key.written(),
                        reason = reason_text(reason),
                        error = %failure.logged,
                        "Condition name check: a name is unavailable"
                    );
                    Answer::Unchecked(reason)
                }
            };
            let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
            // A capacity refusal is asked again by the next query.
            if answer != Answer::Unchecked(Reason::Busy) {
                state.store(key.clone(), answer.clone());
            }
            state.reading.remove(&key);
            answer
        }));
        let shared: BoxFuture<'static, Answer> =
            Box::pin(async move { task.await.unwrap_or(Answer::Unchecked(Reason::Error)) });
        shared.shared()
    }

    /// Keys and metrics to suggest for missing names: each signal the catalog answers in `left`
    /// (`NameChecker._suggested`). One read per signal, so a slow signal never costs another its
    /// suggestions; a read still running after `left` is left to finish and fill the catalog.
    async fn suggested(
        &self,
        signals: &BTreeSet<&'static str>,
        left: Duration,
    ) -> Option<TelemetryCatalog> {
        let tasks: Vec<_> = signals
            .iter()
            .filter_map(|signal| Signal::parse(signal))
            .map(|signal| {
                let catalog = self.catalog.clone();
                let task = tokio::spawn(async move { catalog.known(&[signal]).await });
                let shared: BoxFuture<'static, Option<TelemetryCatalog>> =
                    Box::pin(async move { task.await.ok() });
                shared.shared()
            })
            .collect();
        within(tasks.clone(), left).await;
        let mut fields: BTreeMap<Signal, KnownFields> = BTreeMap::new();
        let mut metric_types: BTreeMap<String, MetricType> = BTreeMap::new();
        for task in tasks {
            if let Some(Some(answer)) = task.peek() {
                fields.extend(answer.fields.clone());
                metric_types.extend(answer.metric_types.clone().unwrap_or_default());
            }
        }
        if fields.is_empty() && metric_types.is_empty() {
            return None;
        }
        Some(TelemetryCatalog {
            fields,
            metric_types: Some(metric_types),
            unchecked_metrics: BTreeSet::new(),
        })
    }
}

/// Wait for `futures` for at most `left`; never stop them (`NameChecker._within`).
async fn within<T: Clone>(futures: Vec<Shared<BoxFuture<'static, T>>>, left: Duration) {
    if futures.iter().all(|f| f.peek().is_some()) || left.is_zero() {
        return;
    }
    let _ = tokio::time::timeout(left, futures_util::future::join_all(futures)).await;
}

pub(crate) fn reason_text(reason: Reason) -> &'static str {
    match reason {
        Reason::Pending => "pending",
        Reason::Busy => "busy",
        Reason::Timeout => "timeout",
        Reason::Memory => "memory",
        Reason::BytesRead => "bytes_read",
        Reason::Error => "error",
    }
}

/// `name_checks._reason` for a failure that wasn't a capacity refusal: a ClickHouse limit by its
/// code, else `error`.
fn failure_reason(message: &str) -> Reason {
    for (code, reason) in [
        ("159", Reason::Timeout),
        ("241", Reason::Memory),
        ("307", Reason::BytesRead),
    ] {
        if message.contains(&format!("Code: {code}."))
            || message.contains(&format!("code: {code},"))
        {
            return reason;
        }
    }
    Reason::Error
}

fn lookup_request(lookup: &NameLookup) -> ReadRequest {
    let (sql, parameters) = lookup_sql(lookup);
    let mut settings = lookup_settings();
    if lookup.kind != LookupKind::Metric {
        // Rewriting mapContains to a keys subcolumn through the views leaves ClickHouse
        // unable to match the mapKeys bloom index, so a missing key reads the entire map.
        settings.push((
            "optimize_functions_to_subcolumns".into(),
            SettingValue::Int(0),
        ));
    }
    // Match the hosted trace attribute probe. The prefetched pool can allocate
    // buffers across parts before LIMIT 1 sees its first wide SpanAttributes row.
    if lookup.signal == Signal::Traces && lookup.kind == LookupKind::Attribute {
        for name in [
            "allow_prefetched_read_pool_for_remote_filesystem",
            "allow_prefetched_read_pool_for_local_filesystem",
        ] {
            settings.push((name.into(), SettingValue::Int(0)));
        }
    }
    ReadRequest {
        sql,
        parameters,
        settings,
    }
}

/// `name_checks._lookup_sql`: one name's lookup and its parameters.
fn lookup_sql(lookup: &NameLookup) -> (String, Vec<(String, ParamValue)>) {
    let mut parameters = vec![(
        "lookback".to_owned(),
        ParamValue::Int(LOOKUP_LOOKBACK_SECONDS),
    )];
    if lookup.kind == LookupKind::Metric {
        parameters.push((
            "metric".into(),
            ParamValue::Str(lookup.keys.first().cloned().unwrap_or_default()),
        ));
        let sql = METRIC_TABLES
            .iter()
            .map(|(table, kind)| {
                format!(
                    "SELECT {kind} AS type, count() AS points FROM {table} WHERE TimeUnix >= {SINCE} \
                     AND MetricName = {{metric:String}}"
                )
            })
            .collect::<Vec<_>>()
            .join(" UNION ALL ");
        return (sql, parameters);
    }
    parameters.extend(
        lookup
            .keys
            .iter()
            .enumerate()
            .map(|(i, key)| (format!("k{i}"), ParamValue::Str(key.clone()))),
    );
    let column = match (lookup.kind, lookup.signal) {
        (LookupKind::Resource, _) => "ResourceAttributes",
        (_, Signal::Traces) => "SpanAttributes",
        (_, Signal::Logs) => "LogAttributes",
        (_, Signal::Metrics) => "Attributes",
    };
    let present = (0..lookup.keys.len())
        .map(|i| format!("mapContains({column}, {{k{i}:String}})"))
        .collect::<Vec<_>>()
        .join(" OR ");
    if lookup.signal == Signal::Metrics {
        let reads = METRIC_TABLES
            .iter()
            .map(|(table, _)| {
                format!("(SELECT 1 FROM {table} WHERE TimeUnix >= {SINCE} AND ({present}) LIMIT 1)")
            })
            .collect::<Vec<_>>()
            .join(" UNION ALL ");
        return (
            format!("SELECT count() AS found FROM ({reads})"),
            parameters,
        );
    }
    let mut bounds = vec![format!("Timestamp >= {SINCE}")];
    if lookup.signal == Signal::Logs {
        bounds.push(format!("TimestampTime >= toDateTime({SINCE})"));
    }
    let today = format!(
        "SELECT 1 FROM {} WHERE {} AND ({present}) LIMIT 1",
        lookup.signal.as_str(),
        bounds.join(" AND ")
    );
    if lookup.kind == LookupKind::Resource {
        let typed = format!(
            "SELECT 1 FROM obs_resources WHERE LastSeen >= {SINCE} AND ({present}) LIMIT 1"
        );
        return (
            format!("SELECT count() AS found FROM (({today}) UNION ALL ({typed}))"),
            parameters,
        );
    }
    (
        format!("SELECT count() AS found FROM ({today})"),
        parameters,
    )
}

fn whole(value: Option<&RowValue>) -> i128 {
    value
        .filter(|v| v.truthy())
        .and_then(|v| v.py_int().ok())
        .unwrap_or(0)
}

/// `name_checks._answer`: whether the name exists and, for a metric, the type with the most points
/// (both histogram tables one histogram; a tie going to the catalog's table order).
fn answer(lookup: &NameLookup, rows: &[Row]) -> Answer {
    if lookup.kind != LookupKind::Metric {
        let found = rows.first().map(|row| whole(row.get("found"))).unwrap_or(0);
        return Answer::Found {
            exists: found != 0,
            metric_type: None,
        };
    }
    let kind = |row: &Row| {
        row.get("type")
            .and_then(|v| v.py_str().ok())
            .unwrap_or_default()
    };
    let histogram_kinds = ["histogram", "exponential_histogram"];
    let histogram: i128 = rows
        .iter()
        .filter(|row| histogram_kinds.contains(&kind(row).as_str()))
        .map(|row| whole(row.get("points")))
        .sum();
    let mut candidates: Vec<(String, i128)> = rows
        .iter()
        .filter(|row| !histogram_kinds.contains(&kind(row).as_str()))
        .map(|row| (kind(row), whole(row.get("points"))))
        .collect();
    candidates.push(("histogram".into(), histogram));
    let order = |kind: &str| match kind {
        "gauge" => 0,
        "counter" | "updown_counter" => 1,
        "histogram" => 2,
        _ => 4,
    };
    candidates.sort_by_key(|(kind, _)| order(kind));
    let mut chosen: Option<(String, i128)> = None;
    for candidate in candidates {
        if candidate.1 > 0 && chosen.as_ref().is_none_or(|c| candidate.1 > c.1) {
            chosen = Some(candidate);
        }
    }
    Answer::Found {
        exists: chosen.is_some(),
        metric_type: chosen.and_then(|(kind, _)| MetricType::parse(&kind)),
    }
}

/// `name_checks._assemble`: the catalog validation checks against. Found and unchecked names exist,
/// missing ones don't; an unchecked name is listed as existing so validation accepts it, and
/// reported. A suggestion's keys exist too, and give missing names their did-you-mean.
fn assemble(
    lookups: &[NameLookup],
    answer_of: &dyn Fn(&NameLookup) -> Answer,
    suggestions: Option<&TelemetryCatalog>,
) -> NameCheck {
    let mut fields: BTreeMap<Signal, KnownFields> = BTreeMap::new();
    let mut metric_types: BTreeMap<String, MetricType> = BTreeMap::new();
    let mut unchecked_metrics: BTreeSet<String> = BTreeSet::new();
    let mut unchecked: Vec<UncheckedName> = Vec::new();
    let mut names_metrics = false;
    for lookup in lookups {
        let answer = answer_of(lookup);
        if let Answer::Unchecked(reason) = answer {
            unchecked.push(UncheckedName {
                signal: lookup.signal.as_str(),
                name: lookup.written(),
                reason,
            });
        }
        if lookup.kind == LookupKind::Metric {
            names_metrics = true;
            let name = lookup.keys.first().cloned().unwrap_or_default();
            match answer {
                Answer::Unchecked(_) => {
                    unchecked_metrics.insert(name);
                }
                Answer::Found {
                    exists: true,
                    metric_type: Some(kind),
                } => {
                    metric_types.insert(name, kind);
                }
                Answer::Found { .. } => {}
            }
            continue;
        }
        let known = fields.entry(lookup.signal).or_default();
        let exists = matches!(
            answer,
            Answer::Unchecked(_) | Answer::Found { exists: true, .. }
        );
        if exists {
            let keys = lookup.keys.iter().cloned();
            if lookup.kind == LookupKind::Resource {
                known.resource.extend(keys);
            } else {
                known.attributes.extend(keys);
            }
        }
    }
    if let Some(suggestions) = suggestions {
        for (signal, known) in fields.iter_mut() {
            if let Some(found) = suggestions.fields.get(signal) {
                known.attributes.extend(found.attributes.iter().cloned());
                known.resource.extend(found.resource.iter().cloned());
            }
        }
        for (name, kind) in suggestions.metric_types.iter().flatten() {
            metric_types.entry(name.clone()).or_insert(*kind);
        }
    }
    NameCheck {
        catalog: TelemetryCatalog {
            fields,
            metric_types: names_metrics.then_some(metric_types),
            unchecked_metrics,
        },
        unchecked,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup(signal: Signal, kind: LookupKind, keys: &[&str]) -> NameLookup {
        NameLookup {
            signal,
            kind,
            keys: keys.iter().map(|k| (*k).to_owned()).collect(),
        }
    }

    #[test]
    fn only_map_lookups_disable_subcolumn_rewrites() {
        let mut indexed = lookup_settings();
        indexed.push((
            "optimize_functions_to_subcolumns".into(),
            SettingValue::Int(0),
        ));
        for signal in [Signal::Traces, Signal::Logs, Signal::Metrics] {
            for kind in [LookupKind::Attribute, LookupKind::Resource] {
                let request = lookup_request(&lookup(signal, kind, &["primary", "alias"]));
                assert!(request.sql.contains(" OR mapContains("));
                let mut expected = indexed.clone();
                if signal == Signal::Traces && kind == LookupKind::Attribute {
                    expected.extend([
                        (
                            "allow_prefetched_read_pool_for_remote_filesystem".into(),
                            SettingValue::Int(0),
                        ),
                        (
                            "allow_prefetched_read_pool_for_local_filesystem".into(),
                            SettingValue::Int(0),
                        ),
                    ]);
                }
                assert_eq!(request.settings, expected);
            }
        }
        let metric = lookup_request(&lookup(
            Signal::Metrics,
            LookupKind::Metric,
            &["queue.depth"],
        ));
        assert!(!metric.sql.contains("mapContains("));
        assert_eq!(metric.settings, lookup_settings());
    }

    #[test]
    fn each_kind_of_name_is_looked_up_with_the_hosted_statement() {
        let (sql, parameters) =
            lookup_sql(&lookup(Signal::Logs, LookupKind::Attribute, &["queue"]));
        assert_eq!(sql, "SELECT count() AS found FROM (SELECT 1 FROM logs WHERE Timestamp >= now() - toIntervalSecond({lookback:UInt32}) AND TimestampTime >= toDateTime(now() - toIntervalSecond({lookback:UInt32})) AND (mapContains(LogAttributes, {k0:String})) LIMIT 1)");
        assert_eq!(
            parameters,
            vec![
                ("lookback".to_owned(), ParamValue::Int(604_800)),
                ("k0".to_owned(), ParamValue::Str("queue".into())),
            ]
        );
        let (sql, _) = lookup_sql(&lookup(
            Signal::Traces,
            LookupKind::Resource,
            &["deployment.environment.name", "deployment.environment"],
        ));
        assert_eq!(sql, "SELECT count() AS found FROM ((SELECT 1 FROM traces WHERE Timestamp >= now() - toIntervalSecond({lookback:UInt32}) AND (mapContains(ResourceAttributes, {k0:String}) OR mapContains(ResourceAttributes, {k1:String})) LIMIT 1) UNION ALL (SELECT 1 FROM obs_resources WHERE LastSeen >= now() - toIntervalSecond({lookback:UInt32}) AND (mapContains(ResourceAttributes, {k0:String}) OR mapContains(ResourceAttributes, {k1:String})) LIMIT 1))");
        let (sql, parameters) = lookup_sql(&lookup(
            Signal::Metrics,
            LookupKind::Metric,
            &["queue.depth"],
        ));
        assert!(sql.starts_with("SELECT 'gauge' AS type, count() AS points FROM metrics_gauge WHERE TimeUnix >= now() - toIntervalSecond({lookback:UInt32}) AND MetricName = {metric:String} UNION ALL SELECT if(any(IsMonotonic), 'counter', 'updown_counter') AS type"));
        assert_eq!(
            parameters[1],
            ("metric".to_owned(), ParamValue::Str("queue.depth".into()))
        );
    }

    fn row(kind: &str, points: i128) -> Row {
        Row::new(vec![
            ("type".into(), RowValue::Str(kind.into())),
            ("points".into(), RowValue::Int(points)),
        ])
    }

    #[test]
    fn a_metric_takes_the_type_with_the_most_points() {
        let metric = lookup(Signal::Metrics, LookupKind::Metric, &["m"]);
        let found = |rows: Vec<Row>| answer(&metric, &rows);
        assert_eq!(
            found(vec![
                row("updown_counter", 3),
                row("gauge", 3),
                row("histogram", 0)
            ]),
            Answer::Found {
                exists: true,
                metric_type: Some(MetricType::Gauge)
            }
        );
        assert_eq!(
            found(vec![
                row("counter", 3),
                row("histogram", 2),
                row("exponential_histogram", 2)
            ]),
            Answer::Found {
                exists: true,
                metric_type: Some(MetricType::Histogram)
            }
        );
        assert_eq!(
            found(vec![row("gauge", 0), row("counter", 0)]),
            Answer::Found {
                exists: false,
                metric_type: None
            }
        );
    }

    #[test]
    fn a_failure_is_unchecked_for_its_limit() {
        assert_eq!(
            failure_reason("Received ClickHouse exception, code: 159, server response: x"),
            Reason::Timeout
        );
        assert_eq!(
            failure_reason("Code: 241. DB::Exception: x"),
            Reason::Memory
        );
        assert_eq!(
            failure_reason("Code: 60. DB::Exception: no table"),
            Reason::Error
        );
    }

    #[test]
    fn the_catalog_lists_found_and_unchecked_names_and_the_suggestions() {
        let lookups = vec![
            lookup(Signal::Traces, LookupKind::Attribute, &["http.rout"]),
            lookup(Signal::Traces, LookupKind::Resource, &["host.name"]),
            lookup(Signal::Metrics, LookupKind::Metric, &["queue.depth"]),
            lookup(Signal::Metrics, LookupKind::Metric, &["slow.metric"]),
        ];
        let answer_of = |l: &NameLookup| match l.keys[0].as_str() {
            "http.rout" => Answer::Found {
                exists: false,
                metric_type: None,
            },
            "host.name" => Answer::Unchecked(Reason::Pending),
            "queue.depth" => Answer::Found {
                exists: true,
                metric_type: Some(MetricType::Gauge),
            },
            _ => Answer::Unchecked(Reason::Timeout),
        };
        let suggestions = TelemetryCatalog {
            fields: BTreeMap::from([(
                Signal::Traces,
                KnownFields {
                    attributes: BTreeSet::from(["http.route".to_owned()]),
                    resource: BTreeSet::new(),
                },
            )]),
            metric_types: Some(BTreeMap::from([(
                "queue.depth".to_owned(),
                MetricType::Counter,
            )])),
            unchecked_metrics: BTreeSet::new(),
        };
        let check = assemble(&lookups, &answer_of, Some(&suggestions));
        assert_eq!(
            check.catalog.fields[&Signal::Traces],
            KnownFields {
                attributes: BTreeSet::from(["http.route".to_owned()]),
                resource: BTreeSet::from(["host.name".to_owned()]),
            }
        );
        assert_eq!(
            check.catalog.metric_types,
            Some(BTreeMap::from([(
                "queue.depth".to_owned(),
                MetricType::Gauge
            )]))
        );
        assert_eq!(
            check.catalog.unchecked_metrics,
            BTreeSet::from(["slow.metric".to_owned()])
        );
        assert_eq!(
            check.unchecked,
            vec![
                UncheckedName {
                    signal: "traces",
                    name: "resource.host.name".into(),
                    reason: Reason::Pending
                },
                UncheckedName {
                    signal: "metrics",
                    name: "slow.metric".into(),
                    reason: Reason::Timeout
                },
            ]
        );
    }
}
