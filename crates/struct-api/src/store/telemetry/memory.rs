//! Telemetry in memory, for tests and conformance cases.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{Map, Value};

use struct_monitors::named_sets::{parse_date, NamedSetTimeline};
use struct_ql::scope::ReadScope;
use struct_ql::{ParamValue, Row};

use super::arrivals::Read;
use super::rows::typed_rows;
use super::{
    refused_for_capacity, refused_text, Arrival, QueryReadError, ReadError, TelemetryReader,
};

/// One read a case answers: the statement, its parameters as they are bound and, when stored, its
/// settings as they are sent; and ClickHouse's answer in `JSONCompactEachRowWithNamesAndTypes`, or
/// its error.
#[derive(Debug, Clone)]
struct StoredRead {
    sql: String,
    parameters: Vec<(String, String)>,
    settings: Option<Vec<(String, String)>>,
    answer: Result<String, (Option<u32>, String)>,
}

/// A read a query run asked for: its statement, parameters and settings as they are sent.
pub type AskedRead = (String, Vec<(String, String)>, Vec<(String, String)>);

/// One stored record: its service and its own timestamp.
#[derive(Debug, Clone)]
struct Record {
    service: String,
    at: DateTime<Utc>,
}

#[derive(Debug, Default)]
struct Stored {
    spans: Vec<Record>,
    logs: Vec<Record>,
    points: Vec<Record>,
    failure: Option<ReadError>,
    reads: Vec<StoredRead>,
    asked: Vec<AskedRead>,
}

/// Spans, log records and metric points, answered as [`super::ClickHouseTelemetry`]'s reads
/// answer for the same records when every metric point is read raw (the hourly rollup has not
/// run).
#[derive(Debug, Default)]
pub struct MemoryTelemetry {
    stored: Mutex<Stored>,
    /// One installation's tables in the database a case names; [`DEFAULT_SCOPE`] until one does.
    scope: OnceLock<ReadScope>,
    /// The named sets a stored read's parameter is matched with the members of
    /// ([`MemoryTelemetry::with_named_sets`]); none until then.
    named_sets: Vec<Arc<NamedSetTimeline>>,
}

/// The scope of a case that names no database: one installation's tables in `default`.
static DEFAULT_SCOPE: LazyLock<ReadScope> = LazyLock::new(|| ReadScope::single("default"));

fn time(text: &str, at: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(text)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| format!("stored.telemetry.{at}: {text}: {e}"))
}

fn records(stored: &Value, key: &str, time_key: &str) -> Result<Vec<Record>, String> {
    let Some(rows) = stored.get(key) else {
        return Ok(Vec::new());
    };
    rows.as_array()
        .ok_or_else(|| format!("stored.telemetry.{key} must be a list"))?
        .iter()
        .map(|row| {
            let service = row
                .get("serviceName")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("stored.telemetry.{key}: each row has a serviceName"))?;
            let at = row
                .get(time_key)
                .and_then(Value::as_str)
                .ok_or_else(|| format!("stored.telemetry.{key}: each row has a {time_key}"))?;
            Ok(Record {
                service: service.to_owned(),
                at: time(at, key)?,
            })
        })
        .collect()
}

impl MemoryTelemetry {
    /// This store, matching a stored read's named-set parameter with the members `timelines` hold
    /// ([`named_set_text`]). Given before [`Self::load`].
    pub fn with_named_sets(mut self, timelines: Vec<Arc<NamedSetTimeline>>) -> MemoryTelemetry {
        self.named_sets = timelines;
        self
    }

    /// Store what a case names: `{"spans": [{"serviceName", "timestamp"}], "logs": [{"serviceName",
    /// "timestamp"}], "metricPoints": [{"serviceName", "time"}], "failure": {"code", "message"},
    /// "reads": [{"sql", "parameters": [[name, text]], "answer"} or {"sql", "parameters",
    /// "failure": {"code", "message"}}], "database"}`, times in RFC 3339. A `failure` fails every
    /// services read with that ClickHouse error; `reads` answer a query document's reads, each
    /// matched by its statement, its parameters and, when a read stores them (`"settings": [[name,
    /// text]]`), its settings; `database` is the one the reads read (`default` when none is named).
    /// A parameter that holds a named set's members is stored by what it is, `[name, {"namedSet",
    /// "on", "membership"}]` ([`named_set_text`]), and matched with the members of the named sets
    /// this store was given ([`Self::with_named_sets`]).
    pub fn load(&self, stored: &Value) -> Result<(), String> {
        let object = stored
            .as_object()
            .ok_or("stored.telemetry must be an object")?;
        if let Some(key) = object.keys().find(|key| {
            ![
                "spans",
                "logs",
                "metricPoints",
                "failure",
                "reads",
                "database",
            ]
            .contains(&key.as_str())
        }) {
            return Err(format!("stored.telemetry.{key}: not something stored here"));
        }
        let failure = match object.get("failure") {
            None => None,
            Some(failure) => {
                let code = failure
                    .get("code")
                    .and_then(Value::as_u64)
                    .map(|code| code as u32);
                let message = failure
                    .get("message")
                    .and_then(Value::as_str)
                    .ok_or("stored.telemetry.failure has a message")?
                    .to_owned();
                // What the ClickHouse reader gives for this refusal ([`refused_text`]).
                let text = refused_text(code, struct_telemetry::client::exception_name(&message));
                Some(if refused_for_capacity(code, &message) {
                    ReadError::Busy(text)
                } else {
                    ReadError::Failed(text)
                })
            }
        };
        let mut guard = self.stored.lock().unwrap_or_else(|e| e.into_inner());
        guard.spans.extend(records(stored, "spans", "timestamp")?);
        guard.logs.extend(records(stored, "logs", "timestamp")?);
        guard
            .points
            .extend(records(stored, "metricPoints", "time")?);
        guard.failure = failure;
        if let Some(database) = object.get("database") {
            let name = database
                .as_str()
                .ok_or("stored.telemetry.database is a name")?;
            if self.scope.set(ReadScope::single(name)).is_err() {
                return Err("stored.telemetry.database is named once".into());
            }
        }
        for read in object
            .get("reads")
            .map(|reads| {
                reads
                    .as_array()
                    .ok_or("stored.telemetry.reads must be a list")
            })
            .transpose()?
            .into_iter()
            .flatten()
        {
            guard.reads.push(stored_read(read, &self.named_sets)?);
        }
        Ok(())
    }
}

fn stored_read(read: &Value, named_sets: &[Arc<NamedSetTimeline>]) -> Result<StoredRead, String> {
    let text = |value: Option<&Value>, what: &str| {
        value
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("stored.telemetry.reads: each read has a {what}"))
    };
    let pairs = |key: &str| {
        read.get(key)
            .and_then(Value::as_array)
            .map(|pairs| {
                pairs
                    .iter()
                    .map(|pair| match pair.as_array().map(Vec::as_slice) {
                        Some([Value::String(name), Value::String(value)]) => {
                            Ok((name.clone(), value.clone()))
                        }
                        Some([Value::String(name), set @ Value::Object(_)])
                            if key == "parameters" =>
                        {
                            Ok((name.clone(), named_set_text(name, set, named_sets)?))
                        }
                        _ => Err(format!(
                            "stored.telemetry.reads: each of {key} is [name, text]{}",
                            if key == "parameters" {
                                " or [name, {named set}]"
                            } else {
                                ""
                            }
                        )),
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()
    };
    let parameters = pairs("parameters")?.unwrap_or_default();
    let settings = pairs("settings")?;
    let answer = match read.get("failure") {
        Some(failure) => Err((
            failure
                .get("code")
                .and_then(Value::as_u64)
                .map(|c| c as u32),
            text(failure.get("message"), "failure message")?,
        )),
        None => Ok(text(read.get("answer"), "answer")?),
    };
    Ok(StoredRead {
        sql: text(read.get("sql"), "sql")?,
        parameters,
        settings,
        answer,
    })
}

/// The text a stored parameter that holds a named set's members is matched with: the members
/// `timelines` hold on the date the read was recorded, bound as this server binds a list.
///
/// The recorders store such a parameter by what it is, not by its list: `{"namedSet": <name>,
/// "on": "<YYYY-MM-DD>", "membership": {<value>: <bool>, ...}}`, the set the hosted check read and
/// the UTC date it read it for. A model catalog update changes the members on past dates too, and
/// the recorded answer depends on the members only through the values the compared field takes in
/// the table the read reads: `membership` holds each of those values and whether it was a member
/// when the read was recorded. The case holds while they keep their membership; once one of them
/// has joined or left the set, the recorded answer may not be the hosted one any more, and the case
/// refuses to load, naming the value.
fn named_set_text(
    parameter: &str,
    set: &Value,
    timelines: &[Arc<NamedSetTimeline>],
) -> Result<String, String> {
    let at = format!("stored.telemetry.reads: the parameter {parameter}");
    let name = set
        .get("namedSet")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{at} names no namedSet"))?;
    let on = set
        .get("on")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{at} has no date (on)"))?;
    let day = parse_date(on).ok_or_else(|| format!("{at}: on is not a date: {on}"))?;
    let membership = set
        .get("membership")
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{at} has no membership"))?;
    let timeline = timelines
        .iter()
        .find(|timeline| timeline.name == name)
        .ok_or_else(|| format!("{at}: this build holds no members of the named set {name}"))?;
    let members = timeline.members_on(day).map_err(|outside| {
        format!(
            "{at}: this build holds the members of {name} from {} through {}, not on {on}",
            outside.scanned.0, outside.scanned.1
        )
    })?;
    let moved = moved(membership, members).map_err(|problem| format!("{at}: {problem}"))?;
    if !moved.is_empty() {
        return Err(format!(
            "{at} holds the members of {name} on {on}, and since the read was recorded {}: its \
             recorded answer may not be the hosted one any more; record the case again (its \
             recorder's --only)",
            moved.join(", ")
        ));
    }
    Ok(super::bind_text(&ParamValue::Array(
        members.iter().cloned().map(ParamValue::Str).collect(),
    )))
}

/// What keeps `members` from standing for the members a read was recorded with: each value of
/// `membership` that has joined or left them, or that there are none. A recorded read always held
/// some, and ClickHouse plans a read of no members differently: `has([], field)` is false before any
/// row is read, so even its row estimate changes.
fn moved(membership: &Map<String, Value>, members: &[String]) -> Result<Vec<String>, String> {
    if members.is_empty() {
        return Ok(vec!["it has no members any more".into()]);
    }
    let mut moved = Vec::new();
    for (value, was) in membership {
        let was = was
            .as_bool()
            .ok_or_else(|| format!("the membership of {value:?} is not true or false"))?;
        if members.contains(value) != was {
            moved.push(format!(
                "{value:?} has {} it",
                if was { "left" } else { "joined" }
            ));
        }
    }
    Ok(moved)
}

/// Per service, the newest time and the count of the records `keep` keeps, the first `limit` + 1
/// services by name.
fn per_service(
    records: &[Record],
    signal: &'static str,
    limit: usize,
    keep: impl Fn(&Record) -> bool,
) -> Vec<Arrival> {
    let mut services: BTreeMap<&str, (DateTime<Utc>, u64)> = BTreeMap::new();
    for record in records.iter().filter(|record| keep(record)) {
        let entry = services
            .entry(record.service.as_str())
            .or_insert((record.at, 0));
        entry.0 = entry.0.max(record.at);
        entry.1 += 1;
    }
    services
        .into_iter()
        .take(limit + 1)
        .map(|(service, (last_seen_at, count))| Arrival {
            service_name: service.to_owned(),
            signal,
            last_seen_at,
            count,
        })
        .collect()
}

#[async_trait]
impl TelemetryReader for MemoryTelemetry {
    async fn service_arrivals(
        &self,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        let stored = self.stored.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(failure) = &stored.failure {
            return Err(failure.clone());
        }
        let window = |record: &Record| since <= record.at && record.at < until;
        let mut arrivals = per_service(&stored.spans, "traces", limit, window);
        arrivals.extend(per_service(&stored.logs, "logs", limit, window));
        arrivals.extend(per_service(&stored.points, "metrics", limit, |record| {
            record.at >= since
        }));
        Ok(arrivals)
    }

    async fn query_bound(&self, asked: &Read) -> Result<Vec<Row>, QueryReadError> {
        let (parameters, settings) = (&asked.parameters, &asked.settings);
        let mut stored = self.stored.lock().unwrap_or_else(|e| e.into_inner());
        stored
            .asked
            .push((asked.sql.clone(), parameters.clone(), settings.clone()));
        let read = stored
            .reads
            .iter()
            .find(|read| {
                read.sql == asked.sql
                    && read.parameters == *parameters
                    && read.settings.as_ref().is_none_or(|kept| kept == settings)
            })
            .ok_or_else(|| {
                QueryReadError::other(
                    "DatabaseError",
                    format!(
                        "no stored answer for {} with {parameters:?} and {settings:?}",
                        asked.sql
                    ),
                )
            })?;
        match &read.answer {
            Ok(answer) => typed_rows(answer)
                .map_err(|message| QueryReadError::other("DatabaseError", message)),
            Err((code, message)) => Err(QueryReadError::server(*code, message)),
        }
    }

    /// One installation's tables in the database a case names (`default` when it names none).
    fn scope(&self) -> &ReadScope {
        self.scope.get().unwrap_or(&DEFAULT_SCOPE)
    }
}

impl MemoryTelemetry {
    /// Every read a query run asked for, in order: statement, bound parameters, settings.
    pub fn asked(&self) -> Vec<AskedRead> {
        self.stored
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .asked
            .clone()
    }

    /// Every read it holds, in the order stored, in the form [`Self::asked`] gives a read: a named
    /// set's parameter as the members it is matched with, and no settings when none are stored.
    pub fn held(&self) -> Vec<AskedRead> {
        self.stored
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .reads
            .iter()
            .map(|read| {
                (
                    read.sql.clone(),
                    read.parameters.clone(),
                    read.settings.clone().unwrap_or_default(),
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SQL: &str = "SELECT count() AS value FROM traces \
                       WHERE has({p0:Array(String)}, SpanAttributes['gen_ai.request.model'])";

    /// A timeline of the one set the language knows, with members of its own: Struct holds no
    /// set's members.
    fn given() -> Vec<Arc<NamedSetTimeline>> {
        let timeline = NamedSetTimeline::from_json(
            r#"{"schema": "named-set-timeline/1", "name": "deprecated_models",
                "scanned": {"from": "2026-01-01", "through": "2026-12-31"},
                "changes": [{"from": "2026-01-01", "members": ["model-a", "model-b", "model-c"]}]}"#,
        )
        .unwrap();
        vec![Arc::new(timeline)]
    }

    /// The members of `deprecated_models` the store is given on 2026-12-03.
    fn members() -> Vec<String> {
        given()[0]
            .members_on(parse_date("2026-12-03").unwrap())
            .unwrap()
            .to_vec()
    }

    /// A store given [`given`]'s timeline whose one read keeps its parameter as `set` names it.
    fn stored(set: Value) -> Result<MemoryTelemetry, String> {
        stored_in(MemoryTelemetry::default().with_named_sets(given()), set)
    }

    fn stored_in(telemetry: MemoryTelemetry, set: Value) -> Result<MemoryTelemetry, String> {
        telemetry.load(&json!({"reads": [{
            "sql": SQL,
            "parameters": [["p0", set]],
            "answer": "[\"value\"]\n[\"UInt64\"]\n[\"3\"]\n",
        }]}))?;
        Ok(telemetry)
    }

    fn asked(members: &[String]) -> Read {
        let list = members.iter().cloned().map(ParamValue::Str).collect();
        Read {
            sql: SQL.into(),
            parameters: vec![(
                "p0".into(),
                super::super::bind_text(&ParamValue::Array(list)),
            )],
            settings: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_named_set_is_matched_with_the_members_the_store_was_given_on_its_date() {
        let members = members();
        let telemetry = stored(json!({
            "namedSet": "deprecated_models",
            "on": "2026-12-03",
            "membership": {(members[0].clone()): true, "not a model": false},
        }))
        .unwrap();
        assert_eq!(
            telemetry.query_bound(&asked(&members)).await.unwrap().len(),
            1
        );
        // Any other list is another read: one member fewer finds no stored answer.
        let other = telemetry.query_bound(&asked(&members[1..])).await;
        assert!(other.is_err(), "{other:?}");
    }

    #[test]
    fn a_value_that_joined_or_left_the_set_since_the_recording_refuses_the_case() {
        let member = members()[0].clone();
        let refused = stored(json!({
            "namedSet": "deprecated_models",
            "on": "2026-12-03",
            "membership": {(member.clone()): false, "not a model": true, "": false},
        }))
        .err()
        .unwrap();
        assert!(
            refused.contains(&format!("{member:?} has joined it"))
                && refused.contains("\"not a model\" has left it")
                && !refused.contains("\"\" has")
                && refused.contains("record the case again"),
            "{refused}"
        );
    }

    #[test]
    fn only_a_value_the_read_compares_or_an_empty_set_moves_the_recorded_answer() {
        let membership = json!({"gpt-4o": true, "": false});
        let membership = membership.as_object().unwrap();
        let members = |list: &[&str]| list.iter().map(|m| m.to_string()).collect::<Vec<_>>();
        // Members no compared value is come and go freely.
        assert!(moved(membership, &members(&["gpt-4o", "new-model"]))
            .unwrap()
            .is_empty());
        assert!(moved(membership, &members(&["a", "gpt-4o", "z"]))
            .unwrap()
            .is_empty());
        assert_eq!(
            moved(membership, &members(&["new-model"])).unwrap(),
            ["\"gpt-4o\" has left it"]
        );
        assert_eq!(
            moved(membership, &members(&["", "gpt-4o"])).unwrap(),
            ["\"\" has joined it"]
        );
        assert_eq!(
            moved(membership, &[]).unwrap(),
            ["it has no members any more"]
        );
    }

    #[test]
    fn a_set_or_a_date_this_build_holds_no_members_for_refuses_the_case() {
        let refused = |set: Value| stored(set).err().unwrap();
        let outside = refused(json!({
            "namedSet": "deprecated_models", "on": "2025-12-31", "membership": {},
        }));
        assert!(outside.ends_with(", not on 2025-12-31"), "{outside}");
        let unknown = refused(json!({"namedSet": "nope", "on": "2026-12-03", "membership": {}}));
        assert!(
            unknown.ends_with("holds no members of the named set nope"),
            "{unknown}"
        );
        let undated = refused(json!({"namedSet": "deprecated_models", "membership": {}}));
        assert!(undated.ends_with("has no date (on)"), "{undated}");
        // A store given no timeline holds no set's members.
        let ungiven = stored_in(
            MemoryTelemetry::default(),
            json!({"namedSet": "deprecated_models", "on": "2026-12-03", "membership": {}}),
        )
        .err()
        .unwrap();
        assert!(
            ungiven.ends_with("holds no members of the named set deprecated_models"),
            "{ungiven}"
        );
    }
}
