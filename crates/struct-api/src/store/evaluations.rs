//! Each monitor's latest stored check, as the evaluator writes it (`monitor_evaluation_outcomes`),
//! read without running one: what `POST /monitors/evaluations/latest/query` answers from.
//!
//! A read is one consistent snapshot (in PostgreSQL, a read-only repeatable-read transaction) of
//! three bounded steps, as the hosted API reads it:
//!
//! 1. [`EvaluationRead::headers`]: the monitors, each with its latest outcome's headline and what
//!    the outcome's service projection says about the services asked for. A monitor's outcome
//!    counts only while the monitor is on and the outcome was written for its current definition
//!    (the same `evaluation_revision`).
//! 2. [`EvaluationRead::scope_positions`]: for the monitors shown, where their groups sit in the
//!    outcome, by service.
//! 3. [`EvaluationRead::groups_at_positions`]: the groups of the page, and no others.
//!
//! None of them reads a monitor's whole list of groups. The projection (`service_projection`) is
//! written with each outcome: `{"generation": [2, check_at µs, completed_at µs, revision],
//! "scopes": {scope: [[position, ...], [[absent position, absent since µs], ...]]},
//! "limited_scopes": {limitation: [scope, ...]}, "unscoped_limitations": [limitation, ...]}`, where a
//! scope is a service's name as JSON text (`"\"checkout\""`), [`MISSING_SERVICE`] or
//! [`EMPTY_SERVICE`], and absent groups' positions start at [`ABSENT_POSITION`].

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{Map, Value};

use super::StoreError;

/// The projection layout this read understands.
pub const PROJECTION_VERSION: i64 = 2;
/// Absent groups' positions start here; current groups' positions are their index.
pub const ABSENT_POSITION: i64 = 1000;
/// The scope of groups without a `service.name` dimension.
pub const MISSING_SERVICE: &str = "-";
/// The scope of groups whose `service.name` is empty.
pub const EMPTY_SERVICE: &str = "?";
/// The most monitors a read with a service filter looks at; a read past it says so.
pub const MAX_MONITORS: usize = 500;
/// The source types an inventory lists. A monitor of another (retired) type is read only by id.
pub const READABLE_SOURCE_TYPES: [&str; 2] = ["condition", "template"];

/// What the first step reads.
#[derive(Debug, Clone, Copy)]
pub struct HeaderRead<'a> {
    /// What absent groups' expiry is measured against.
    pub read_at: DateTime<Utc>,
    /// One monitor, live, of any source type: its groups are paged.
    pub monitor_id: Option<&'a str>,
    /// For an inventory without services: monitors after this id.
    pub after: Option<&'a str>,
    /// For an inventory without services: the page size. One more is read, to tell whether there
    /// are more.
    pub limit: usize,
    /// The services asked for, each as JSON text (`"\"checkout\""`), sorted. With no monitor id,
    /// the inventory reads every live monitor that is on, up to [`MAX_MONITORS`].
    pub service_keys: &'a [String],
}

/// One monitor and its latest outcome's headline: a row of the first step.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MonitorHeader {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub source_type: String,
    pub source_config: Value,
    pub cadence_seconds: i64,
    pub evaluation_window_seconds: i64,
    pub threshold: Value,
    pub group_by_keys: Value,
    pub group_expiry_seconds: i64,
    /// The monitor's definition revision, as text.
    pub evaluation_revision: Option<String>,
    // The latest outcome, when the monitor is on and it was written for this revision.
    pub check_at: Option<DateTime<Utc>>,
    pub evaluated_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub last_success_at: Option<DateTime<Utc>>,
    /// `evaluated`, `no_data` or `error`; `None` without an outcome.
    pub status: Option<String>,
    pub limitations: Option<Value>,
    pub absent_overflow_at: Option<DateTime<Utc>>,
    /// The projection was written for this outcome and holds its scopes.
    pub projection_available: bool,
    /// A service asked for has a current group, or an absent one not yet expired.
    pub exact_match: bool,
    /// A service asked for has an expired absent group.
    pub exact_expired: bool,
    /// Groups without a `service.name`, current or absent and not expired.
    pub missing_service: bool,
    /// Groups with an empty `service.name`, current or absent and not expired.
    pub empty_service: bool,
    /// Groups without a service, or with an empty one, absent and expired.
    pub unscoped_expired: bool,
    // With services asked for and the projection available: the limitations of the scopes.
    pub exact_limitations: Option<Value>,
    pub missing_service_limitations: Option<Value>,
    pub empty_service_limitations: Option<Value>,
    pub unscoped_limitations: Option<Value>,
}

/// Why a read stopped.
#[derive(Debug, Clone, PartialEq)]
pub enum ReadError {
    /// It ran out of time: the answer says the scan was limited.
    TimedOut,
    Failed(StoreError),
}

impl From<StoreError> for ReadError {
    fn from(error: StoreError) -> Self {
        ReadError::Failed(error)
    }
}

/// Where latest outcomes are read from.
#[async_trait]
pub trait EvaluationStore: Send + Sync + 'static {
    /// Start a read of one snapshot. It ends when the read is dropped.
    async fn begin(&self) -> Result<Box<dyn EvaluationRead>, ReadError>;
}

/// The steps of one read, on one snapshot.
#[async_trait]
pub trait EvaluationRead: Send {
    /// The monitors and their outcomes' headlines, by id; and whether a read with services found
    /// more than [`MAX_MONITORS`] monitors that are on.
    async fn headers(
        &mut self,
        read: &HeaderRead<'_>,
    ) -> Result<(Vec<MonitorHeader>, bool), ReadError>;

    /// Each monitor's projection scopes (an object): all of them, or with services asked for, only
    /// theirs and [`MISSING_SERVICE`] and [`EMPTY_SERVICE`]. A monitor without an outcome is left
    /// out.
    async fn scope_positions(
        &mut self,
        monitor_ids: &[String],
        service_keys: &[String],
    ) -> Result<BTreeMap<String, Value>, ReadError>;

    /// The group at each `(monitor id, position)`, as its outcome stores it. A position the
    /// outcome does not hold is left out.
    async fn groups_at_positions(
        &mut self,
        positions: &[(String, i64)],
    ) -> Result<BTreeMap<(String, i64), Value>, ReadError>;
}

/// A monitor's columns the read uses.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredMonitor {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub source_type: String,
    pub source_config: Value,
    pub evaluation_window_seconds: i64,
    pub cadence_seconds: i64,
    pub threshold: Value,
    pub group_by_keys: Value,
    pub group_expiry_seconds: i64,
    pub evaluation_revision: Option<String>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// A monitor's latest outcome, as the evaluator writes it.
#[derive(Debug, Clone, PartialEq)]
pub struct StoredOutcome {
    pub monitor_id: String,
    pub evaluation_revision: Option<String>,
    pub check_at: DateTime<Utc>,
    pub evaluated_at: Option<DateTime<Utc>>,
    pub completed_at: DateTime<Utc>,
    pub status: String,
    pub limitations: Value,
    pub last_success_at: Option<DateTime<Utc>>,
    pub groups: Value,
    pub absent_groups: Value,
    pub absent_overflow_at: Option<DateTime<Utc>>,
    pub service_projection: Option<Value>,
}

#[derive(Debug, Clone, Default)]
struct Snapshot {
    monitors: BTreeMap<String, StoredMonitor>,
    outcomes: BTreeMap<String, StoredOutcome>,
}

/// Latest outcomes in memory, for tests and recorded cases. A read works on a copy taken when it
/// begins, as a repeatable-read transaction does.
#[derive(Default)]
pub struct MemoryEvaluationStore {
    inner: Mutex<Snapshot>,
}

impl MemoryEvaluationStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, Snapshot> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn put_monitor(&self, monitor: StoredMonitor) {
        self.guard().monitors.insert(monitor.id.clone(), monitor);
    }

    pub fn put_outcome(&self, outcome: StoredOutcome) {
        self.guard()
            .outcomes
            .insert(outcome.monitor_id.clone(), outcome);
    }

    /// The store a recorded case names: its `monitors` and `monitorEvaluationOutcomes` rows,
    /// columns in camelCase, times in RFC 3339. Other tables are not this store's.
    pub fn for_cases(stored: &Value) -> Result<MemoryEvaluationStore, String> {
        let store = MemoryEvaluationStore::new();
        let Value::Object(tables) = stored else {
            return Ok(store);
        };
        for (table, rows) in tables {
            if table != "monitors" && table != "monitorEvaluationOutcomes" {
                continue;
            }
            let rows = rows
                .as_array()
                .ok_or_else(|| format!("stored.{table} must be a list"))?;
            for row in rows {
                let row = Row::new(table, row)?;
                if table == "monitors" {
                    store.put_monitor(row.monitor()?);
                } else {
                    store.put_outcome(row.outcome()?);
                }
            }
        }
        Ok(store)
    }
}

#[async_trait]
impl EvaluationStore for MemoryEvaluationStore {
    async fn begin(&self) -> Result<Box<dyn EvaluationRead>, ReadError> {
        Ok(Box::new(MemoryRead(self.guard().clone())))
    }
}

struct MemoryRead(Snapshot);

#[async_trait]
impl EvaluationRead for MemoryRead {
    async fn headers(
        &mut self,
        read: &HeaderRead<'_>,
    ) -> Result<(Vec<MonitorHeader>, bool), ReadError> {
        let selected = read.monitor_id.is_none() && !read.service_keys.is_empty();
        // Live monitors by id (`ORDER BY id`).
        let mut monitors: Vec<&StoredMonitor> = self
            .0
            .monitors
            .values()
            .filter(|m| m.deleted_at.is_none())
            .collect();
        match read.monitor_id {
            Some(id) => monitors.retain(|m| m.id == id),
            None => {
                monitors.retain(|m| READABLE_SOURCE_TYPES.contains(&m.source_type.as_str()));
                if selected {
                    monitors.retain(|m| m.enabled);
                    monitors.truncate(MAX_MONITORS + 1);
                } else {
                    if let Some(after) = read.after {
                        monitors.retain(|m| m.id.as_str() > after);
                    }
                    monitors.truncate(read.limit + 1);
                }
            }
        }
        let candidates = monitors.len();
        if selected {
            monitors.truncate(MAX_MONITORS);
        }
        let read_us = read.read_at.timestamp_micros();
        let rows: Vec<MonitorHeader> = monitors
            .into_iter()
            .map(|monitor| self.header(monitor, read_us, read.service_keys))
            .collect();
        let scan_limited = selected && !rows.is_empty() && candidates > MAX_MONITORS;
        Ok((rows, scan_limited))
    }

    async fn scope_positions(
        &mut self,
        monitor_ids: &[String],
        service_keys: &[String],
    ) -> Result<BTreeMap<String, Value>, ReadError> {
        let mut found = BTreeMap::new();
        for id in monitor_ids {
            let Some(outcome) = self.0.outcomes.get(id) else {
                continue;
            };
            let scopes = projection(outcome).and_then(|p| p.get("scopes"));
            let scopes = match (scopes, service_keys.is_empty()) {
                (Some(scopes), true) => scopes.clone(),
                (Some(Value::Object(scopes)), false) => {
                    let wanted = service_keys
                        .iter()
                        .map(String::as_str)
                        .chain([MISSING_SERVICE, EMPTY_SERVICE]);
                    let mut subset = Map::new();
                    for key in wanted {
                        if let Some(value) = scopes.get(key) {
                            subset.insert(key.to_owned(), value.clone());
                        }
                    }
                    Value::Object(subset)
                }
                _ => Value::Null,
            };
            found.insert(id.clone(), scopes);
        }
        Ok(found)
    }

    async fn groups_at_positions(
        &mut self,
        positions: &[(String, i64)],
    ) -> Result<BTreeMap<(String, i64), Value>, ReadError> {
        let mut found = BTreeMap::new();
        for (id, position) in positions {
            let Some(outcome) = self.0.outcomes.get(id) else {
                continue;
            };
            let (list, index) = if *position < ABSENT_POSITION {
                (&outcome.groups, *position)
            } else {
                (&outcome.absent_groups, *position - ABSENT_POSITION)
            };
            let value = usize::try_from(index)
                .ok()
                .and_then(|index| list.as_array()?.get(index));
            if let Some(value) = value.filter(|v| !v.is_null()) {
                found.insert((id.clone(), *position), value.clone());
            }
        }
        Ok(found)
    }
}

/// An outcome's projection, when it is an object (`jsonb_to_record` of it).
fn projection(outcome: &StoredOutcome) -> Option<&Map<String, Value>> {
    outcome.service_projection.as_ref()?.as_object()
}

/// A JSON number equal to `expected`, as jsonb compares numbers.
fn number_is(value: &Value, expected: i64) -> bool {
    match value {
        Value::Number(n) => match n.as_i64() {
            Some(i) => i == expected,
            None => n.as_f64() == Some(expected as f64),
        },
        _ => false,
    }
}

/// Whether the projection was written for this outcome: its generation is `[2, check_at µs,
/// completed_at µs, revision]`.
fn generation_matches(generation: &Value, outcome: &StoredOutcome) -> bool {
    let Some(items) = generation.as_array() else {
        return false;
    };
    let revision = match &outcome.evaluation_revision {
        Some(revision) => Value::String(revision.clone()),
        None => Value::Null,
    };
    items.len() == 4
        && number_is(&items[0], PROJECTION_VERSION)
        && number_is(&items[1], outcome.check_at.timestamp_micros())
        && number_is(&items[2], outcome.completed_at.timestamp_micros())
        && items[3] == revision
}

/// `(entry ->> 1)::bigint` of an absent entry `[position, since µs]`.
fn absent_since(entry: Option<&Value>) -> Option<i64> {
    match entry?.as_array()?.get(1)? {
        Value::Number(n) => n.as_i64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

/// A scope's entry: `[current positions, absent entries]`.
fn bucket<'a>(scopes: Option<&'a Map<String, Value>>, key: &str) -> Option<&'a Vec<Value>> {
    scopes?.get(key)?.as_array()
}

/// A scope has a current group, or its newest absent group is not yet expired.
fn scope_live(scopes: Option<&Map<String, Value>>, key: &str, cutoff: i64) -> bool {
    let Some(bucket) = bucket(scopes, key) else {
        return false;
    };
    let current = bucket
        .first()
        .and_then(Value::as_array)
        .is_some_and(|positions| !positions.is_empty());
    let newest = bucket
        .get(1)
        .and_then(Value::as_array)
        .and_then(|absent| absent_since(absent.first()));
    current || newest.is_some_and(|since| since > cutoff)
}

/// A scope's oldest absent group has expired.
fn scope_expired(scopes: Option<&Map<String, Value>>, key: &str, cutoff: i64) -> bool {
    bucket(scopes, key)
        .and_then(|bucket| bucket.get(1))
        .and_then(Value::as_array)
        .and_then(|absent| absent_since(absent.last()))
        .is_some_and(|since| since <= cutoff)
}

/// The limitations whose scopes include one of `keys`, or `None` when none does.
fn limitations_of(limited: Option<&Value>, keys: &[&str]) -> Option<Value> {
    let found: Vec<Value> = limited?
        .as_object()?
        .iter()
        .filter(|(_, scopes)| {
            scopes.as_array().is_some_and(|scopes| {
                scopes
                    .iter()
                    .any(|s| s.as_str().is_some_and(|s| keys.contains(&s)))
            })
        })
        .map(|(code, _)| Value::String(code.clone()))
        .collect();
    (!found.is_empty()).then_some(Value::Array(found))
}

impl MemoryRead {
    fn header(&self, monitor: &StoredMonitor, read_us: i64, keys: &[String]) -> MonitorHeader {
        let outcome = self.0.outcomes.get(&monitor.id).filter(|outcome| {
            monitor.enabled && outcome.evaluation_revision == monitor.evaluation_revision
        });
        let projection = outcome.and_then(projection);
        let scopes = projection.and_then(|p| p.get("scopes"));
        let available = match (
            outcome,
            projection.and_then(|p| p.get("generation")),
            scopes,
        ) {
            (Some(outcome), Some(generation), Some(scopes)) => {
                scopes.is_object() && generation_matches(generation, outcome)
            }
            _ => false,
        };
        let scopes = scopes.and_then(Value::as_object);
        let cutoff = read_us - monitor.group_expiry_seconds * 1_000_000;
        let exact = available
            && keys.iter().any(|key| {
                scopes.is_some_and(|s| s.contains_key(key)) && scope_live(scopes, key, cutoff)
            });
        let exact_expired = available
            && keys.iter().any(|key| {
                scopes.is_some_and(|s| s.contains_key(key)) && scope_expired(scopes, key, cutoff)
            });
        let limited = projection.and_then(|p| p.get("limited_scopes"));
        let with_keys = !keys.is_empty() && available;
        let keys_text: Vec<&str> = keys.iter().map(String::as_str).collect();
        MonitorHeader {
            id: monitor.id.clone(),
            name: monitor.name.clone(),
            enabled: monitor.enabled,
            source_type: monitor.source_type.clone(),
            source_config: monitor.source_config.clone(),
            cadence_seconds: monitor.cadence_seconds,
            evaluation_window_seconds: monitor.evaluation_window_seconds,
            threshold: monitor.threshold.clone(),
            group_by_keys: monitor.group_by_keys.clone(),
            group_expiry_seconds: monitor.group_expiry_seconds,
            evaluation_revision: monitor.evaluation_revision.clone(),
            check_at: outcome.map(|o| o.check_at),
            evaluated_at: outcome.and_then(|o| o.evaluated_at),
            completed_at: outcome.map(|o| o.completed_at),
            last_success_at: outcome.and_then(|o| o.last_success_at),
            status: outcome.map(|o| o.status.clone()),
            limitations: outcome.map(|o| o.limitations.clone()),
            absent_overflow_at: outcome.and_then(|o| o.absent_overflow_at),
            projection_available: available,
            exact_match: exact,
            exact_expired,
            missing_service: available && scope_live(scopes, MISSING_SERVICE, cutoff),
            empty_service: available && scope_live(scopes, EMPTY_SERVICE, cutoff),
            unscoped_expired: available
                && (scope_expired(scopes, MISSING_SERVICE, cutoff)
                    || scope_expired(scopes, EMPTY_SERVICE, cutoff)),
            exact_limitations: with_keys
                .then(|| limitations_of(limited, &keys_text))
                .flatten(),
            missing_service_limitations: with_keys
                .then(|| limitations_of(limited, &[MISSING_SERVICE]))
                .flatten(),
            empty_service_limitations: with_keys
                .then(|| limitations_of(limited, &[EMPTY_SERVICE]))
                .flatten(),
            unscoped_limitations: with_keys
                .then(|| {
                    projection
                        .and_then(|p| p.get("unscoped_limitations"))
                        .cloned()
                })
                .flatten(),
        }
    }
}

/// One row of a recorded case, read column by column.
struct Row<'a> {
    table: &'a str,
    columns: &'a Map<String, Value>,
}

impl<'a> Row<'a> {
    fn new(table: &'a str, row: &'a Value) -> Result<Row<'a>, String> {
        let columns = row
            .as_object()
            .ok_or_else(|| format!("stored.{table}: each row is an object"))?;
        Ok(Row { table, columns })
    }

    fn problem(&self, column: &str, what: &str) -> String {
        format!("stored.{}.{column}: {what}", self.table)
    }

    fn text(&self, column: &str) -> Result<String, String> {
        self.columns
            .get(column)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| self.problem(column, "a string is required"))
    }

    fn optional_text(&self, column: &str) -> Result<Option<String>, String> {
        match self.columns.get(column) {
            None | Some(Value::Null) => Ok(None),
            Some(_) => self.text(column).map(Some),
        }
    }

    fn time(&self, column: &str) -> Result<DateTime<Utc>, String> {
        let text = self.text(column)?;
        DateTime::parse_from_rfc3339(&text)
            .map(|at| at.with_timezone(&Utc))
            .map_err(|e| self.problem(column, &e.to_string()))
    }

    fn optional_time(&self, column: &str) -> Result<Option<DateTime<Utc>>, String> {
        match self.columns.get(column) {
            None | Some(Value::Null) => Ok(None),
            Some(_) => self.time(column).map(Some),
        }
    }

    fn int_or(&self, column: &str, default: i64) -> Result<i64, String> {
        match self.columns.get(column) {
            None => Ok(default),
            Some(value) => value
                .as_i64()
                .ok_or_else(|| self.problem(column, "a whole number is required")),
        }
    }

    fn json_or(&self, column: &str, default: Value) -> Value {
        self.columns.get(column).cloned().unwrap_or(default)
    }

    fn monitor(&self) -> Result<StoredMonitor, String> {
        Ok(StoredMonitor {
            id: self.text("id")?,
            name: self.text("name")?,
            enabled: match self.columns.get("enabled") {
                None => true,
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| self.problem("enabled", "true or false is required"))?,
            },
            source_type: self.text("sourceType")?,
            source_config: self.json_or("sourceConfig", Value::Object(Map::new())),
            evaluation_window_seconds: self.int_or("evaluationWindowSeconds", 300)?,
            cadence_seconds: self.int_or("cadenceSeconds", 60)?,
            threshold: self.json_or("threshold", Value::Object(Map::new())),
            group_by_keys: self.json_or("groupByKeys", Value::Array(Vec::new())),
            group_expiry_seconds: self.int_or("groupExpirySeconds", 86_400)?,
            evaluation_revision: self.optional_text("evaluationRevision")?,
            deleted_at: self.optional_time("deletedAt")?,
        })
    }

    fn outcome(&self) -> Result<StoredOutcome, String> {
        Ok(StoredOutcome {
            monitor_id: self.text("monitorId")?,
            evaluation_revision: self.optional_text("evaluationRevision")?,
            check_at: self.time("checkAt")?,
            evaluated_at: self.optional_time("evaluatedAt")?,
            completed_at: self.time("completedAt")?,
            status: self.text("status")?,
            limitations: self.json_or("limitations", Value::Array(Vec::new())),
            last_success_at: self.optional_time("lastSuccessAt")?,
            groups: self.json_or("groups", Value::Array(Vec::new())),
            absent_groups: self.json_or("absentGroups", Value::Array(Vec::new())),
            absent_overflow_at: self.optional_time("absentOverflowAt")?,
            service_projection: match self.columns.get("serviceProjection") {
                None | Some(Value::Null) => None,
                Some(value) => Some(value.clone()),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp(1_800_000_000 + seconds, 0).unwrap()
    }

    #[test]
    fn a_scope_is_live_with_a_current_group_or_a_recent_absence() {
        let scopes = json!({
            "\"a\"": [[0], []],
            "\"b\"": [[], [[1000, 500], [1001, 100]]],
            "\"c\"": [[], []],
        });
        let scopes = scopes.as_object();
        assert!(scope_live(scopes, "\"a\"", 1_000));
        assert!(scope_live(scopes, "\"b\"", 499));
        assert!(!scope_live(scopes, "\"b\"", 500));
        assert!(!scope_live(scopes, "\"c\"", 0));
        assert!(!scope_live(scopes, "\"d\"", 0));
        // Expired: the oldest absence, at or before the cutoff.
        assert!(scope_expired(scopes, "\"b\"", 100));
        assert!(!scope_expired(scopes, "\"b\"", 99));
        assert!(!scope_expired(scopes, "\"a\"", 1_000));
    }

    #[test]
    fn an_outcome_counts_only_for_the_monitors_current_revision() {
        let store = MemoryEvaluationStore::new();
        store.put_monitor(StoredMonitor {
            id: "m1".into(),
            name: "m".into(),
            enabled: true,
            source_type: "condition".into(),
            source_config: json!({}),
            evaluation_window_seconds: 300,
            cadence_seconds: 60,
            threshold: json!({}),
            group_by_keys: json!([]),
            group_expiry_seconds: 600,
            evaluation_revision: Some("r2".into()),
            deleted_at: None,
        });
        store.put_outcome(StoredOutcome {
            monitor_id: "m1".into(),
            evaluation_revision: Some("r1".into()),
            check_at: at(0),
            evaluated_at: Some(at(0)),
            completed_at: at(1),
            status: "evaluated".into(),
            limitations: json!([]),
            last_success_at: Some(at(0)),
            groups: json!([]),
            absent_groups: json!([]),
            absent_overflow_at: None,
            service_projection: None,
        });
        let mut read = futures_util::FutureExt::now_or_never(store.begin())
            .unwrap()
            .unwrap();
        let (rows, limited) = futures_util::FutureExt::now_or_never(read.headers(&HeaderRead {
            read_at: at(10),
            monitor_id: None,
            after: None,
            limit: 10,
            service_keys: &[],
        }))
        .unwrap()
        .unwrap();
        assert!(!limited);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, None);
        assert!(!rows[0].projection_available);
    }
}
