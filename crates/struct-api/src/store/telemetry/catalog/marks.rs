//! The rollup marks of a describe answer, as the hosted tool adds them (`with_rollup_marks`, and
//! `DescribeTelemetryTool._read` with its read of the rollup catalog): `rollup: true` on each traces
//! or logs field a rollup keeps, and a `rollup_note` that says what the mark means.
//!
//! The fields are matched against the rollups the installation's queries plan against
//! ([`Telemetry::rollup_catalog`]: three reads, kept 60 seconds), read after the listing in what is
//! left of the call's budget, less the seconds kept for the answer. With under a second left, or a
//! read that doesn't finish in it, or a catalog that holds no rollup of the signal (its read failed,
//! or no refresh has run), they are matched against the static catalog
//! ([`struct_ql::rollups::rollups`]), and the note says the installation's own catalog wasn't
//! available.

use std::collections::BTreeSet;
use std::time::Duration;

use serde_json::{Map, Value};
use struct_ql::contract::Signal;
use struct_ql::rollups::{
    rollup_aggregations, rollup_exceptions, rollup_fields, rollups, RollupSpec, ROLLUP_TIME_GAPS,
};
use struct_ql::scope::Words;
use tokio::time::Instant;

use super::CatalogError;
use crate::store::telemetry::Telemetry;

/// `_PROBE_ANSWER_SECONDS`: the seconds of a call's budget kept for its answer after an advisory
/// read.
pub const ANSWER_SECONDS: f64 = 2.0;

/// The listings whose entries are marked, in the order they are read.
const LISTS: [&str; 2] = ["standard_fields", "fields"];

/// `_estimate_seconds`, and the hosted tool's floor for its catalog read: the seconds the rollup
/// catalog may be read in when `left` seconds of the call's budget are left after the listing; None
/// under one second.
pub fn catalog_seconds(left: f64) -> Option<f64> {
    let seconds = left - ANSWER_SECONDS;
    (seconds >= 1.0).then_some(seconds)
}

/// `DescribeTelemetryTool._read` after the listing: a traces or logs answer without an `error`,
/// marked from the rollup catalog read within what is left before `deadline` (the call's budget);
/// any other answer as it is, and no read.
pub async fn marked(
    telemetry: &Telemetry,
    signal: Signal,
    out: Map<String, Value>,
    deadline: Instant,
) -> Result<Map<String, Value>, CatalogError> {
    if signal == Signal::Metrics || out.contains_key("error") {
        return Ok(out);
    }
    let left = deadline
        .saturating_duration_since(Instant::now())
        .as_secs_f64();
    let own = match catalog_seconds(left).and_then(|s| Duration::try_from_secs_f64(s).ok()) {
        None => Vec::new(),
        Some(within) => match tokio::time::timeout(within, telemetry.rollup_catalog()).await {
            Ok(catalog) => catalog,
            Err(_) => {
                tracing::warn!(
                    seconds = within.as_secs_f64(),
                    "describe_telemetry: the rollup catalog wasn't read in time"
                );
                Vec::new()
            }
        },
    };
    with_rollup_marks(out, &own, &telemetry.scope().words)
}

/// `with_rollup_marks`: a traces or logs listing or field detail with `rollup: true` on each field
/// a rollup of `own` keeps (beside its name: `name`, `rollup`, then the rest; right after `field`
/// for a detail), and `rollup_note` last. Fields are matched as the planner matches a filter field
/// or group key ([`rollup_fields`]). When `own` holds no rollup of the signal they are matched
/// against the static catalog, and the note says, in `words`, that the installation's own catalog
/// wasn't available. Anything else (metrics, an `error`) comes back as it is: no query reads a
/// metric rollup yet.
pub fn with_rollup_marks(
    out: Map<String, Value>,
    own: &[RollupSpec],
    words: &Words,
) -> Result<Map<String, Value>, CatalogError> {
    let signal = match out.get("signal").and_then(Value::as_str) {
        Some("traces") => Signal::Traces,
        Some("logs") => Signal::Logs,
        _ => return Ok(out),
    };
    if out.contains_key("error") {
        return Ok(out);
    }
    let mut specs: Vec<RollupSpec> = own.iter().filter(|s| s.signal == signal).cloned().collect();
    let from_own = !specs.is_empty();
    if !from_own {
        specs = rollups()
            .into_iter()
            .filter(|s| s.signal == signal)
            .collect();
    }
    let mut names: Vec<&str> = Vec::new();
    for key in LISTS {
        if let Some(Value::Array(entries)) = out.get(key) {
            names.extend(
                entries
                    .iter()
                    .filter_map(|f| f.get("name").and_then(Value::as_str)),
            );
        }
    }
    if let Some(field) = out.get("field").and_then(Value::as_str) {
        names.push(field);
    }
    let kept = rollup_fields(signal, names, &specs);
    let note = rollup_note(signal, &specs, from_own, words)?;
    let mut marked = Map::new();
    for (key, value) in out {
        let value = match value {
            Value::Array(entries) if LISTS.contains(&key.as_str()) => Value::Array(
                entries
                    .into_iter()
                    .map(|entry| marked_entry(entry, &kept))
                    .collect(),
            ),
            value => value,
        };
        let detail = key == "field" && value.as_str().is_some_and(|v| kept.contains(v));
        marked.insert(key, value);
        if detail {
            marked.insert("rollup".into(), Value::Bool(true));
        }
    }
    marked.insert("rollup_note".into(), Value::String(note));
    Ok(marked)
}

/// A listing's entry with `rollup: true` after its name when the rollups keep it.
fn marked_entry(entry: Value, kept: &BTreeSet<String>) -> Value {
    let Value::Object(fields) = entry else {
        return entry;
    };
    let Some(name) = fields
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| kept.contains(*name))
        .map(str::to_owned)
    else {
        return Value::Object(fields);
    };
    let mut out = Map::new();
    out.insert("name".into(), Value::String(name));
    out.insert("rollup".into(), Value::Bool(true));
    out.extend(fields);
    Value::Object(out)
}

/// The note `with_rollup_marks` adds: what the mark means, the aggregations it applies to, what
/// still reads raw rows, and, without the installation's own catalog, that it wasn't available.
fn rollup_note(
    signal: Signal,
    specs: &[RollupSpec],
    from_own: bool,
    words: &Words,
) -> Result<String, CatalogError> {
    let aggregations = rollup_aggregations(signal, specs)
        .map_err(|error| CatalogError::NotBuilt(format!("the rollup note ({error})")))?;
    let exceptions = rollup_exceptions(signal)
        .ok_or_else(|| CatalogError::NotBuilt(format!("the rollup note of {}", signal.as_str())))?;
    let mut note = format!(
        "rollup: true marks a field Struct's per-minute and hourly rollups keep. A {} that filters \
         and groups only by marked fields can read a rollup, fast at any time range, unless it uses \
         {}; {ROLLUP_TIME_GAPS} reads raw rows either way. The plan in every query answer gives \
         each query's source and, for raw rows, the reason.",
        either(&aggregations),
        either(exceptions),
    );
    if !from_own {
        note.push_str(&format!(
            " This {}'s own rollup catalog wasn't available just now, so these marks don't leave \
             out a field over its cardinality cap.",
            words.place
        ));
    }
    Ok(note)
}

/// `_either`: `a, b or c`.
fn either<S: AsRef<str>>(items: &[S]) -> String {
    let (head, last): (&[S], Option<&S>) = match items.split_last() {
        Some((last, head)) => (head, Some(last)),
        None => (items, None),
    };
    let head = head
        .iter()
        .map(AsRef::as_ref)
        .collect::<Vec<_>>()
        .join(", ");
    [head.as_str()]
        .into_iter()
        .chain(last.map(AsRef::as_ref))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" or ")
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use chrono::{DateTime, Utc};
    use serde_json::json;
    use struct_ql::scope::ReadScope;
    use struct_ql::Row;

    use super::*;
    use crate::store::telemetry::{
        typed_rows, Arrival, QueryReadError, Read, ReadError, TelemetryReader,
    };

    /// A reader of the rollup catalog alone: every refresh has computed buckets far ahead, the cap
    /// has collapsed `http.route` of the span rollups, and each read takes `delay`. It counts its
    /// reads.
    struct Catalog {
        delay: Duration,
        reads: AtomicUsize,
    }

    impl Catalog {
        fn new(delay: Duration) -> Arc<Catalog> {
            Arc::new(Catalog {
                delay,
                reads: AtomicUsize::new(0),
            })
        }

        fn reads(&self) -> usize {
            self.reads.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl TelemetryReader for Catalog {
        async fn service_arrivals(
            &self,
            _since: DateTime<Utc>,
            _until: DateTime<Utc>,
            _limit: usize,
        ) -> Result<Vec<Arrival>, ReadError> {
            Ok(Vec::new())
        }

        async fn query_bound(&self, read: &Read) -> Result<Vec<Row>, QueryReadError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            let answer = if read.sql.contains(".rollup_overflow") {
                "[\"RollupFamily\", \"Dimension\"]\n[\"String\", \"String\"]\n[\"span_metrics\", \"http.route\"]\n"
                    .to_string()
            } else if read.sql.contains(".rollup_refreshes") {
                let mut text =
                    "[\"view\", \"covered_until\"]\n[\"String\", \"Nullable(DateTime)\"]\n"
                        .to_string();
                for refresh in rollups().into_iter().filter_map(|s| s.refresh) {
                    text.push_str(&format!("[\"{refresh}\", \"2100-01-01T00:00:00Z\"]\n"));
                }
                text
            } else {
                "[\"RollupFamily\", \"Dimension\", \"Since\"]\n[\"String\", \"String\", \"DateTime('UTC')\"]\n"
                    .to_string()
            };
            typed_rows(&answer).map_err(|message| QueryReadError::other("DatabaseError", message))
        }

        fn scope(&self) -> &ReadScope {
            static SCOPE: std::sync::LazyLock<ReadScope> =
                std::sync::LazyLock::new(|| ReadScope::single("telemetry"));
            &SCOPE
        }
    }

    fn object(value: Value) -> Map<String, Value> {
        match value {
            Value::Object(map) => map,
            other => panic!("not an object: {other}"),
        }
    }

    fn marked_names(out: &Map<String, Value>) -> BTreeSet<String> {
        LISTS
            .iter()
            .filter_map(|key| out.get(*key).and_then(Value::as_array))
            .flatten()
            .filter(|f| f.get("rollup") == Some(&Value::Bool(true)))
            .filter_map(|f| f.get("name").and_then(Value::as_str))
            .map(str::to_owned)
            .collect()
    }

    fn names(texts: &[&str]) -> BTreeSet<String> {
        texts.iter().map(|t| t.to_string()).collect()
    }

    fn traces_listing(fields: &[&str]) -> Map<String, Value> {
        object(json!({
            "signal": "traces",
            "lookback": "24h",
            "standard_fields": [
                {"name": "service.name", "type": "string"},
                {"name": "duration", "type": "number", "unit": "ms"}
            ],
            "sampled_rows": 10,
            "fields": fields
                .iter()
                .map(|name| json!({"name": name, "type": "string", "share": 0.5}))
                .collect::<Vec<_>>(),
            "total": fields.len(),
        }))
    }

    fn words() -> Words {
        Words::installation()
    }

    /// The static catalog less the dimension the cap collapsed, as the cap's records leave it out
    /// of the installation's catalog: `http.route` of the span rollups.
    fn capped() -> Vec<RollupSpec> {
        rollups()
            .into_iter()
            .map(|s| RollupSpec {
                dimensions: s
                    .dimensions
                    .iter()
                    .filter(|d| {
                        !(s.family.as_deref() == Some("span_metrics") && *d == "http.route")
                    })
                    .cloned()
                    .collect(),
                ..s
            })
            .collect()
    }

    const NOTE: &str = "rollup: true marks a field Struct's per-minute and hourly rollups keep. A \
        count(), rate(), sum(duration), avg(duration), min(duration) or max(duration) that filters \
        and groups only by marked fields can read a rollup, fast at any time range, unless it uses \
        EXISTS on an attribute, an IN query(...) filter, perEntity, a having on another aggregation \
        or a time-series step that isn't whole minutes; time outside the whole buckets a rollup has \
        computed and still keeps (the latest minute or two, partial minutes at a range's edges, \
        data past its retention) reads raw rows either way. The plan in every query answer gives \
        each query's source and, for raw rows, the reason.";

    const UNAVAILABLE: &str = " This installation's own rollup catalog wasn't available just now, \
        so these marks don't leave out a field over its cardinality cap.";

    #[test]
    fn fields_are_marked_by_what_they_resolve_to_as_the_planner_matches_them() {
        let out = with_rollup_marks(
            traces_listing(&[
                "http.route",
                "attributes.http.route",
                "http.status_code",
                "resource.deployment.environment.name",
                "payment.id",
                "attributes.kind",
                "resource.service.name",
            ]),
            &rollups(),
            &words(),
        )
        .unwrap();
        assert_eq!(
            marked_names(&out),
            names(&[
                "service.name",
                "http.route",
                "attributes.http.route",
                "http.status_code",
                "resource.deployment.environment.name"
            ])
        );
        // The mark sits beside the name; everything else about the field is unchanged.
        assert_eq!(
            out["fields"][0],
            json!({"name": "http.route", "rollup": true, "type": "string", "share": 0.5})
        );
        assert_eq!(
            out["fields"][4],
            json!({"name": "payment.id", "type": "string", "share": 0.5})
        );
        assert_eq!(out["rollup_note"], json!(NOTE));
        let standard: Vec<Value> = [
            "service.name",
            "severity_number",
            "scope.name",
            "log.event_name",
            "body",
        ]
        .iter()
        .map(|name| json!({ "name": name }))
        .collect();
        let logs = with_rollup_marks(
            object(json!({
                "signal": "logs",
                "standard_fields": standard,
                "fields": [{"name": "job.name"}],
            })),
            &rollups(),
            &words(),
        )
        .unwrap();
        assert_eq!(
            marked_names(&logs),
            names(&[
                "service.name",
                "severity_number",
                "scope.name",
                "log.event_name"
            ])
        );
        let note = logs["rollup_note"].as_str().unwrap();
        assert!(note.contains(
            "A count() or rate() that filters and groups only by marked fields can read a rollup"
        ));
        assert!(note.contains(
            "unless it uses full-text search of log bodies, an IN query(...) filter, perEntity, a \
             having on another aggregation or a time-series step that isn't whole minutes; "
        ));
        assert!(note.contains(ROLLUP_TIME_GAPS));
    }

    #[test]
    fn a_field_the_cap_collapsed_is_not_marked() {
        let out = with_rollup_marks(
            traces_listing(&[
                "http.route",
                "attributes.http.route",
                "http.response.status_code",
            ]),
            &capped(),
            &words(),
        )
        .unwrap();
        assert_eq!(
            marked_names(&out),
            names(&["service.name", "http.response.status_code"])
        );
        // The installation's own catalog was used.
        assert_eq!(out["rollup_note"], json!(NOTE));
    }

    #[test]
    fn without_the_installation_s_catalog_the_marks_come_from_the_static_one_and_say_so() {
        let logs_only: Vec<RollupSpec> = rollups()
            .into_iter()
            .filter(|s| s.signal == Signal::Logs)
            .collect();
        // Nothing, or nothing of this signal.
        for unavailable in [Vec::new(), logs_only] {
            let out =
                with_rollup_marks(traces_listing(&["http.route"]), &unavailable, &words()).unwrap();
            assert_eq!(marked_names(&out), names(&["service.name", "http.route"]));
            assert_eq!(out["rollup_note"], json!(format!("{NOTE}{UNAVAILABLE}")));
        }
        // In the words the scope gives.
        let other = Words {
            owner: "team".into(),
            place: "cluster".into(),
        };
        let out = with_rollup_marks(traces_listing(&[]), &[], &other).unwrap();
        assert!(out["rollup_note"]
            .as_str()
            .unwrap()
            .ends_with(" This cluster's own rollup catalog wasn't available just now, so these marks don't leave out a field over its cardinality cap."));
    }

    #[test]
    fn a_field_detail_is_marked_and_metrics_and_errors_are_not_touched() {
        let detail = with_rollup_marks(
            object(
                json!({"signal": "traces", "field": "http.status_code", "lookback": "24h", "rows": 3}),
            ),
            &rollups(),
            &words(),
        )
        .unwrap();
        assert_eq!(detail["rollup"], json!(true));
        assert!(detail.contains_key("rollup_note"));
        let other = with_rollup_marks(
            object(json!({"signal": "traces", "field": "user.id", "lookback": "24h", "rows": 3})),
            &rollups(),
            &words(),
        )
        .unwrap();
        assert!(!other.contains_key("rollup") && other.contains_key("rollup_note"));
        let metrics = object(
            json!({"signal": "metrics", "metrics": [{"name": "queue.depth", "labels": ["service.name"]}]}),
        );
        assert_eq!(
            with_rollup_marks(metrics.clone(), &rollups(), &words()).unwrap(),
            metrics
        );
        let error = object(json!({"error": "try again"}));
        assert_eq!(
            with_rollup_marks(error.clone(), &rollups(), &words()).unwrap(),
            error
        );
        let failed_detail = object(json!({"signal": "traces", "error": "no field"}));
        assert_eq!(
            with_rollup_marks(failed_detail.clone(), &rollups(), &words()).unwrap(),
            failed_detail
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_catalog_is_read_after_the_listing_in_what_is_left_of_the_budget() {
        let reader = Catalog::new(Duration::from_millis(10));
        let telemetry = Telemetry::new(reader.clone());
        let deadline = Instant::now() + Duration::from_secs(35);
        let listing = traces_listing(&["http.route", "http.response.status_code"]);
        let out = marked(&telemetry, Signal::Traces, listing, deadline)
            .await
            .unwrap();
        assert_eq!(reader.reads(), 3);
        // The installation's own catalog: the capped dimension isn't marked.
        assert_eq!(
            marked_names(&out),
            names(&["service.name", "http.response.status_code"])
        );
        assert_eq!(out["rollup_note"], json!(NOTE));
        let detail = object(json!({"signal": "traces", "field": "kind", "rows": 3}));
        let detail = marked(&telemetry, Signal::Traces, detail, deadline)
            .await
            .unwrap();
        assert_eq!(detail["rollup"], json!(true));
        // Kept: the detail read nothing more. Metrics and an error read nothing either.
        assert_eq!(reader.reads(), 3);
        let metrics = object(json!({"signal": "metrics", "metrics": []}));
        assert_eq!(
            marked(&telemetry, Signal::Metrics, metrics.clone(), deadline)
                .await
                .unwrap(),
            metrics
        );
        let fresh = Catalog::new(Duration::from_millis(10));
        let error = object(json!({"error": "no field named 'x'"}));
        assert_eq!(
            marked(
                &Telemetry::new(fresh.clone()),
                Signal::Traces,
                error.clone(),
                deadline
            )
            .await
            .unwrap(),
            error
        );
        assert_eq!(fresh.reads(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn with_under_a_second_left_after_the_answer_s_two_nothing_is_read() {
        let reader = Catalog::new(Duration::from_millis(10));
        let deadline = Instant::now() + Duration::from_millis(2_900);
        let out = marked(
            &Telemetry::new(reader.clone()),
            Signal::Traces,
            traces_listing(&["http.route"]),
            deadline,
        )
        .await
        .unwrap();
        assert_eq!(reader.reads(), 0);
        assert_eq!(marked_names(&out), names(&["service.name", "http.route"]));
        assert_eq!(out["rollup_note"], json!(format!("{NOTE}{UNAVAILABLE}")));
    }

    #[tokio::test(start_paused = true)]
    async fn a_catalog_read_past_the_budget_marks_from_the_static_catalog_and_keeps_nothing() {
        let reader = Catalog::new(Duration::from_secs(40));
        let telemetry = Telemetry::new(reader.clone());
        let started = Instant::now();
        let out = marked(
            &telemetry,
            Signal::Traces,
            traces_listing(&["http.route"]),
            started + Duration::from_secs(35),
        )
        .await
        .unwrap();
        // Waited for what was left of the budget less the answer's two seconds, then gave up.
        assert_eq!(started.elapsed(), Duration::from_secs(33));
        assert_eq!(reader.reads(), 1);
        assert_eq!(marked_names(&out), names(&["service.name", "http.route"]));
        assert_eq!(out["rollup_note"], json!(format!("{NOTE}{UNAVAILABLE}")));
        // Nothing was kept: the next call reads the catalog again.
        let again = Instant::now();
        marked(
            &telemetry,
            Signal::Logs,
            object(json!({"signal": "logs", "fields": []})),
            again + Duration::from_secs(35),
        )
        .await
        .unwrap();
        assert_eq!(reader.reads(), 2);
    }

    #[test]
    fn either_joins_as_the_hosted_helper_does() {
        assert_eq!(either::<&str>(&[]), "");
        assert_eq!(either(&["a"]), "a");
        assert_eq!(either(&["a", "b"]), "a or b");
        assert_eq!(either(&["a", "b", "c"]), "a, b or c");
        assert_eq!(either(&["a", ""]), "a");
        assert_eq!(either(&["", "b"]), "b");
    }

    #[test]
    fn the_catalog_is_read_only_with_a_second_left_after_the_answer_s_two() {
        assert_eq!(catalog_seconds(33.0), Some(31.0));
        assert_eq!(catalog_seconds(3.0), Some(1.0));
        assert_eq!(catalog_seconds(2.99), None);
        assert_eq!(catalog_seconds(0.0), None);
        assert_eq!(catalog_seconds(-1.0), None);
    }
}
