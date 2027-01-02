//! The statements a monitor's row estimates read
//! (`estimate_monitor`): each query planned over the rollup catalog and compiled for its window at
//! the check's time, as `evaluate_condition` reads it, with the settings its estimate runs with.
//!
//! Like a check, [`MonitorStatements`] is a state machine: [`MonitorStatements::start`], then
//! [`MonitorStatements::resume`] with each read's answer (the metric type lookups) until it is
//! [`MonitorStep::Done`]. The caller sends `EXPLAIN ESTIMATE` of each statement, and of each of its
//! `set_reads`, under its own deadline; this crate owns no clock.
//!
//! A query has no statement when its estimate can't be made: its metric's type can't be read (the
//! lookup failed: the other queries still compile), it filters with `IN query('Q')` (its SQL needs
//! `Q`'s values, which only running `Q` gives), or it doesn't compile. An each-new-row monitor reads
//! by ingestion time, not its window, so none has one, and neither does a monitor whose window or
//! shift reach outside the times that can be read.
//!
//! A check also reads the typed Observation tables when an encoding source is registered: built
//! with [`MonitorStatements::with_observations`] and the caller's catalog, each query of traces or
//! logs is compiled as a check with that catalog compiles it, its typed side included, so its
//! estimate counts the typed tables too. [`MonitorStatements::new`] compiles with none, as a check
//! without a source does.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use crate::compile::observation::ObservationCatalog;
use crate::compile::runner::{Fits, NamedSets, Runner};
use crate::contract::Monitor;
use crate::errors::{Fail, Refusal};
use crate::evaluate::{monitor_query_settings, monitor_spans};
use crate::interfaces::EmptyCount;
use crate::parse::semijoin_targets;
use crate::parser::{call, Parser};
use crate::rollups::Routing;
use crate::sansio::{Io, ReadOutcome, ReadRequest};
use crate::scope::ReadScope;
use crate::time::Timestamp;
use crate::value::{ParamValue, SettingValue};

/// `estimate._COLD`: a cold read's estimate. ClickHouse's query condition cache remembers the
/// granules a predicate matched nothing in, and `EXPLAIN ESTIMATE` skips them too; a check at a new
/// time reads them all.
pub fn cold_settings() -> Vec<(String, SettingValue)> {
    vec![("use_query_condition_cache".into(), SettingValue::Int(0))]
}

/// One statement to estimate: the SQL, its parameters, the settings it is estimated with, and the
/// statements that build its `IN` sets (`CompiledQuery.set_reads`, with the same parameters).
#[derive(Clone, Debug, PartialEq)]
pub struct EstimateStatement {
    pub sql: String,
    pub parameters: Vec<(String, ParamValue)>,
    pub settings: Vec<(String, SettingValue)>,
    pub set_reads: Vec<String>,
}

/// What `estimate_monitor` takes besides the document and the time.
#[derive(Clone, Debug)]
pub struct MonitorStatementOptions {
    /// Where the reads go (one installation: [`ReadScope::single`]).
    pub scope: ReadScope,
    /// `catalog`: the rollup catalog a check would read, and the planner's clock; None: raw rows.
    pub rollups: Option<Routing>,
    /// The members of each named set at this check, by name.
    pub named_sets: HashMap<String, Vec<String>>,
}

/// What a [`MonitorStatements`] wants next, or its answer.
#[derive(Clone, Debug, PartialEq)]
pub enum MonitorStep {
    /// Run this ClickHouse read (a metric type lookup) and resume with its outcome.
    NeedRead(ReadRequest),
    /// Each query's statement, by query name in the document's order; None: no estimate.
    Done(Vec<(String, Option<EstimateStatement>)>),
    Refused(Refusal),
}

type Task =
    Pin<Box<dyn Future<Output = Result<Vec<(String, Option<EstimateStatement>)>, Refusal>> + Send>>;

/// The compile part of one `estimate_monitor`, as a state machine.
pub struct MonitorStatements {
    task: Option<Task>,
    io: Io,
    awaiting: bool,
}

impl MonitorStatements {
    /// `estimate_monitor(doc, eval_time, catalog=...)` before its first read, in the options'
    /// scope, with no Observation encoding source registered.
    pub fn new(
        doc: Monitor,
        eval_time: Timestamp,
        options: MonitorStatementOptions,
        parser: Arc<dyn Parser>,
    ) -> MonitorStatements {
        MonitorStatements::with_observations(doc, eval_time, options, None, parser)
    }

    /// [`MonitorStatements::new`] with the catalog `estimate_monitor` loads from the registered
    /// encoding source (`observations`): queries of traces and logs compile with their typed side,
    /// as a check's do. `None` is [`MonitorStatements::new`].
    pub fn with_observations(
        doc: Monitor,
        eval_time: Timestamp,
        options: MonitorStatementOptions,
        observations: Option<Arc<ObservationCatalog>>,
        parser: Arc<dyn Parser>,
    ) -> MonitorStatements {
        let io = Io::default();
        let task: Task = Box::pin(statements(
            doc,
            eval_time,
            options,
            observations,
            parser,
            io.clone(),
        ));
        MonitorStatements {
            task: Some(task),
            io,
            awaiting: false,
        }
    }

    /// Run until the first read, or the end.
    pub fn start(&mut self) -> MonitorStep {
        if self.awaiting {
            return MonitorStep::Refused(Refusal::invalid(
                "the estimate is waiting for an answer: call resume",
            ));
        }
        self.poll()
    }

    /// Answer the last read, and run until the next one, or the end.
    pub fn resume(&mut self, outcome: ReadOutcome) -> MonitorStep {
        if !self.awaiting {
            return MonitorStep::Refused(Refusal::invalid("no read is waiting for an answer"));
        }
        self.awaiting = false;
        let Ok(mut slot) = self.io.slot.lock() else {
            return MonitorStep::Refused(Refusal::invalid("the read slot was poisoned"));
        };
        slot.answer = Some(outcome);
        drop(slot);
        self.poll()
    }

    fn poll(&mut self) -> MonitorStep {
        let Some(task) = self.task.as_mut() else {
            return MonitorStep::Refused(Refusal::invalid("the estimate has finished"));
        };
        let mut cx = Context::from_waker(Waker::noop());
        match task.as_mut().poll(&mut cx) {
            Poll::Ready(outcome) => {
                self.task = None;
                match outcome {
                    Ok(statements) => MonitorStep::Done(statements),
                    Err(refusal) => MonitorStep::Refused(refusal),
                }
            }
            Poll::Pending => {
                let pending = match self.io.slot.lock() {
                    Ok(mut slot) => slot.pending.take(),
                    Err(_) => None,
                };
                match pending {
                    Some(request) => {
                        self.awaiting = true;
                        MonitorStep::NeedRead(request)
                    }
                    None => {
                        self.task = None;
                        MonitorStep::Refused(Refusal::invalid(
                            "the estimate stopped without a read for its caller",
                        ))
                    }
                }
            }
        }
    }
}

/// `{**first, **second}`.
fn merged(
    first: &[(String, SettingValue)],
    second: &[(String, SettingValue)],
) -> Vec<(String, SettingValue)> {
    let mut out: Vec<(String, SettingValue)> = first.to_vec();
    for (key, value) in second {
        match out.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => slot.1 = value.clone(),
            None => out.push((key.clone(), value.clone())),
        }
    }
    out
}

async fn statements(
    doc: Monitor,
    eval_time: Timestamp,
    options: MonitorStatementOptions,
    observations: Option<Arc<ObservationCatalog>>,
    parser: Arc<dyn Parser>,
    io: Io,
) -> Result<Vec<(String, Option<EstimateStatement>)>, Refusal> {
    let mut out: Vec<(String, Option<EstimateStatement>)> =
        doc.queries.iter().map(|q| (q.name.clone(), None)).collect();
    if doc.mode == "each_new_row" {
        return Ok(out);
    }
    let mut runner = Runner::new(
        options.scope.clone(),
        io,
        &monitor_query_settings(),
        NamedSets {
            members: options.named_sets.clone(),
        },
        EmptyCount::Zero,
        &[],
        None,
        parser.clone(),
    );
    runner.routing = options.rollups.clone();
    // Save-time estimates judge the window without temporary late-row fallback segments.
    runner.probe_late_rows = false;
    if observations.is_some() {
        runner.set_observations(observations);
    }
    let metrics: Vec<String> = doc
        .queries
        .iter()
        .filter_map(|q| q.metric.as_ref().map(|m| m.metric.clone()))
        .collect();
    let fits = Fits {
        metrics: Vec::new(),
        series: HashSet::new(),
    };
    match runner.resolve_metric_types(&metrics, &fits).await {
        // Metric queries can't compile without their types; the others still can.
        Ok(()) | Err(Fail::QueryFailed(_)) | Err(Fail::Condition(_)) => {}
        Err(Fail::Refused(refusal)) => return Err(refusal),
    }
    let Ok(spans) = monitor_spans(&doc, eval_time) else {
        // A window or shift too long to represent: validation reports it.
        return Ok(out);
    };
    for (slot, q) in out.iter_mut().zip(&doc.queries) {
        if let Some(text) = q.filter_text() {
            let node = call::filter(&*parser, text).map_err(|fail| match fail {
                Fail::Refused(refusal) => refusal,
                other => Refusal::invalid(format!("a monitor's filter doesn't parse: {other:?}")),
            })?;
            if !semijoin_targets(&node).is_empty() {
                continue;
            }
        }
        let Some(span) = spans.get(&q.name).copied() else {
            continue;
        };
        let compiled = match runner.compile(q, span, None, false).await {
            Ok(compiled) => compiled,
            Err(Fail::Condition(_)) => continue,
            Err(Fail::QueryFailed(text)) => {
                return Err(Refusal::invalid(format!(
                    "compiling a statement read ClickHouse: {text}"
                )))
            }
            Err(Fail::Refused(refusal)) => return Err(refusal),
        };
        let settings = merged(
            &merged(&compiled.settings, &runner.settings),
            &cold_settings(),
        );
        slot.1 = Some(EstimateStatement {
            sql: compiled.sql,
            parameters: compiled.parameters,
            settings,
            set_reads: compiled.set_reads,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::TextParser;
    use crate::value::{Row, RowValue};

    fn monitor(text: &str) -> Monitor {
        Monitor::from_text(text).unwrap()
    }

    fn options() -> MonitorStatementOptions {
        MonitorStatementOptions {
            scope: ReadScope::single("telemetry"),
            rollups: None,
            named_sets: HashMap::new(),
        }
    }

    fn at() -> Timestamp {
        Timestamp::parse_iso("2026-12-03T12:00:00Z").unwrap()
    }

    #[test]
    fn each_query_is_compiled_for_its_window_with_cold_settings() {
        let doc = monitor(
            r#"{"kind": "monitor", "window": "5m", "queries": [
                {"name": "A", "signal": "traces", "filter": "service.name = 'checkout'", "aggregation": "count()"},
                {"name": "B", "signal": "traces", "filter": "trace_id IN query('A')", "aggregation": "count()"}
            ], "detect": {"kind": "threshold", "on": "A", "op": ">", "value": 1}}"#,
        );
        let mut run = MonitorStatements::new(doc, at(), options(), TextParser::shared());
        let MonitorStep::Done(statements) = run.start() else {
            panic!("no metric to look up, so no read");
        };
        assert_eq!(statements.len(), 2);
        let a = statements[0].1.as_ref().unwrap();
        assert!(a.sql.contains("FROM traces"), "{}", a.sql);
        assert_eq!(
            a.settings.last(),
            Some(&("use_query_condition_cache".into(), SettingValue::Int(0)))
        );
        assert!(a.settings.iter().any(|(k, _)| k == "readonly"));
        // B reads A's values, which only running A gives.
        assert_eq!(statements[1], ("B".into(), None));
    }

    #[test]
    fn with_a_catalog_a_query_of_logs_is_estimated_with_its_typed_side() {
        let doc = monitor(
            r#"{"kind": "monitor", "window": "5m", "queries": [
                {"name": "A", "signal": "logs", "filter": "service.name = 'checkout'", "aggregation": "count()"},
                {"name": "B", "signal": "traces", "aggregation": "count()"}
            ], "detect": {"kind": "threshold", "on": "A", "op": ">", "value": 1}}"#,
        );
        // A log event's encoding, as `observation_encodings` stores it.
        let encoding = (
            "6a130a6467a6228b37b844ba66a8424ff6cf4461c00555731bf0ad8a6e94c38a".to_string(),
            r#"{"definition_id":"def_checkout","event_name":"checkout.completed","fields":[{"name":"order.items","type":"int"}],"kind":"event","output_id":"out_completed","severity":"warn","static":[],"version":1}"#.to_string(),
        );
        let (catalog, _) = ObservationCatalog::from_encodings(3, &[encoding]).unwrap();
        let statements = |observations: Option<Arc<ObservationCatalog>>| {
            let mut run = MonitorStatements::with_observations(
                doc.clone(),
                at(),
                options(),
                observations,
                TextParser::shared(),
            );
            let MonitorStep::Done(statements) = run.start() else {
                panic!("no metric to look up, so no read");
            };
            statements
        };
        let typed = statements(Some(Arc::new(catalog)));
        let logs = &typed[0].1.as_ref().unwrap().sql;
        assert!(logs.contains("FROM logs"), "{logs}");
        assert!(logs.contains(" UNION ALL "), "{logs}");
        assert!(logs.contains("FROM obs_events"), "{logs}");
        // No encoding of traces: today's spans alone.
        let spans = &typed[1].1.as_ref().unwrap().sql;
        assert!(!spans.contains("obs_spans"), "{spans}");
        // Without a catalog, as `new`: today's rows alone.
        let plain = statements(None);
        let mut before = MonitorStatements::new(doc.clone(), at(), options(), TextParser::shared());
        let MonitorStep::Done(unchanged) = before.start() else {
            panic!("no metric to look up, so no read");
        };
        assert_eq!(plain, unchanged);
        assert!(!plain[0].1.as_ref().unwrap().sql.contains("obs_events"));
    }

    #[test]
    fn a_metric_whose_type_lookup_fails_has_no_statement() {
        let doc = monitor(
            r#"{"kind": "monitor", "window": "5m", "queries": [
                {"name": "A", "signal": "metrics", "metric": {"metric": "queue.depth", "time": "latest", "space": "max"}},
                {"name": "B", "signal": "logs", "aggregation": "count()"}
            ], "detect": {"kind": "threshold", "on": "A", "op": ">", "value": 1}}"#,
        );
        let mut run = MonitorStatements::new(doc, at(), options(), TextParser::shared());
        let MonitorStep::NeedRead(_) = run.start() else {
            panic!("the metric's type is looked up");
        };
        let failed = ReadOutcome::Failed(crate::sansio::ReadError {
            message: "boom".into(),
            type_name: "DatabaseError".into(),
        });
        let MonitorStep::Done(statements) = run.resume(failed) else {
            panic!("a failed lookup ends the lookups");
        };
        assert_eq!(statements[0], ("A".into(), None));
        assert!(statements[1].1.is_some());
    }

    #[test]
    fn a_metric_whose_type_is_found_is_compiled() {
        let doc = monitor(
            r#"{"kind": "monitor", "window": "5m", "queries": [
                {"name": "A", "signal": "metrics", "metric": {"metric": "queue.depth", "time": "latest", "space": "max"}}
            ], "detect": {"kind": "threshold", "on": "A", "op": ">", "value": 1}}"#,
        );
        let mut run = MonitorStatements::new(doc, at(), options(), TextParser::shared());
        let MonitorStep::NeedRead(_) = run.start() else {
            panic!("the metric's type is looked up");
        };
        let found = ReadOutcome::Rows(vec![Row::new(vec![
            ("name".into(), RowValue::Str("queue.depth".into())),
            ("kind".into(), RowValue::Str("gauge".into())),
        ])]);
        let MonitorStep::Done(statements) = run.resume(found) else {
            panic!("the type was found");
        };
        assert!(statements[0]
            .1
            .as_ref()
            .unwrap()
            .sql
            .contains("metrics_gauge"));
    }

    #[test]
    fn an_each_new_row_monitor_has_no_statement() {
        let doc = monitor(
            r#"{"kind": "monitor", "mode": "each_new_row", "window": "5m", "queries": [
                {"name": "A", "signal": "logs", "aggregation": "count()"}
            ], "detect": {"kind": "threshold", "on": "A", "op": ">", "value": 0}}"#,
        );
        let mut run = MonitorStatements::new(doc, at(), options(), TextParser::shared());
        assert_eq!(run.start(), MonitorStep::Done(vec![("A".into(), None)]));
    }
}
