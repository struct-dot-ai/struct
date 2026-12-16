//! One check of a monitor's condition over the telemetry, as the hosted evaluator runs it
//! (`MonitorEvaluationService._run_condition_reading`, `monitor_conditions.evaluate_condition_source`
//! and `evaluate.evaluate_condition`): `struct-ql`'s evaluation, read by read, in the telemetry
//! reader's read scope ([`Telemetry::scope`]; one installation's is `ReadScope::single` of the
//! configured database), with the rollup catalog a check plans on, under the condition's 60-second
//! budget. Each read's
//! `max_execution_time` is capped at the time left, a read is stopped when the time runs out, and in
//! aggregate mode the work after the last read counts too.
//!
//! A condition that reads traces or logs reads the typed Observation records of the installation's
//! encodings too, when the telemetry has a source of them (`with_current_encodings`, as the
//! evaluator runs it): the check runs with the catalog of the encodings' version, then reads the
//! version again, and is kept only when it has not changed; a new version runs the check again with
//! its encodings while the budget lasts. Encodings that can't be read, or a version that changes
//! during every attempt, are the check's error (`ENCODINGS_UNAVAILABLE`), as a failed read is, and
//! an encodings read past the budget is the budget's error.
//!
//! A condition that reads a named set (`IN catalog('<name>')`) reads the members its caller gives in
//! [`Inputs::named_sets`]: those on the server clock's date ([`super::named_sets`]), as the
//! evaluator reads them, not on the date of the point checked.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use struct_ql::anomaly::AnomalyBand;
use struct_ql::compile::observation::PUBLISHED_DURING_EVERY_ATTEMPT;
use struct_ql::compile::runner::LookedUpType;
use struct_ql::evaluate::{reads_encodings, unavailable_result, Observations};
use struct_ql::interfaces::RowCursor;
use struct_ql::limits::{deadline_settings, time_budget_error, CONDITION_TIME_BUDGET_SECONDS};
use struct_ql::monitor_conditions::{
    condition_check_time, ingested_at_from_rows_in, ingested_at_read_failed_in,
    ingested_at_status_sql,
};
use struct_ql::rollups::Routing;
use struct_ql::{
    ConditionResult, EvaluateOptions, Evaluation, Monitor, Parser, ReadError, ReadOutcome,
    ReadRequest, Refusal, Step, TextParser, Timestamp,
};

use super::encodings::{load_due_by, version_due_by, within};
use super::estimate::Deadline;
use super::{QueryReadError, Telemetry, TelemetryReader};

/// The one parser every check shares, with its caches.
pub fn parser() -> Arc<dyn Parser> {
    static PARSER: OnceLock<Arc<dyn Parser>> = OnceLock::new();
    PARSER.get_or_init(TextParser::shared).clone()
}

/// What a check reads from the monitor's own rows: an anomaly monitor's stored bands of its
/// current document (`None` when none are read), and an each-new-row monitor's stored cursor; the
/// metric types earlier checks looked up (the hosted process's `MetricTypeCache`); and the members
/// of the named sets its filters read, by name ([`super::named_sets::of_queries`]).
#[derive(Clone, Debug, Default)]
pub struct Inputs {
    pub bands: Option<Vec<AnomalyBand>>,
    pub cursor: Option<RowCursor>,
    pub metric_types: Vec<(String, LookedUpType)>,
    pub named_sets: HashMap<String, Vec<String>>,
}

/// How a read failed, as far as a check's answer depends on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// ClickHouse answered with an error, or the read ran out of the budget.
    Answered,
    /// ClickHouse never answered: the connection was refused, reset or timed out.
    NoAnswer,
}

/// How a check's evaluation ended. An error's text can quote ClickHouse's words, as the hosted
/// API's does; `logged` is what a log line says instead: the last failed read's code and name, or
/// its client's own text ([`super::QueryReadError::logged`]), when a read failed.
#[derive(Clone, Debug, PartialEq)]
pub enum Ran {
    /// The language's result: `error` is set when a read failed (`a query failed: ...`), and
    /// `failure` says how the last read that failed did; `looked_up`, the metric types it read.
    Done {
        result: ConditionResult,
        failure: Option<Failure>,
        looked_up: Vec<(String, LookedUpType)>,
        logged: Option<String>,
    },
    /// The `ConditionError` the evaluation raised (a `ValueError` out of `evaluate_condition`).
    Raised {
        text: String,
        logged: Option<String>,
    },
}

/// A check's error before it starts ([`ingested_at_not_ready`]), and what a log line says of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    pub error: String,
    pub logged: String,
}

/// What this server does not run as the hosted service runs it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotBuilt(pub String);

/// The budgets a check's reads run under: the check's own, and the budget of the history it is a
/// point of (a preview's or a chart's), which bounds every point's reads.
#[derive(Clone, Copy)]
pub struct Budget<'a> {
    pub own: &'a Deadline,
    pub outer: Option<&'a Deadline>,
}

impl Budget<'_> {
    fn deadlines(&self) -> impl Iterator<Item = &Deadline> {
        std::iter::once(self.own).chain(self.outer)
    }

    fn remaining(&self) -> f64 {
        self.deadlines()
            .map(Deadline::remaining)
            .fold(f64::INFINITY, f64::min)
    }
}

fn budget_error() -> ReadError {
    ReadError {
        message: time_budget_error(CONDITION_TIME_BUDGET_SECONDS),
        type_name: "ConditionTimeBudgetError".into(),
    }
}

/// A read past the budget, and what a log line says of it.
fn past_budget() -> (ReadOutcome, Option<(Failure, String)>) {
    let error = budget_error();
    let logged = error.message.clone();
    (
        ReadOutcome::Failed(error),
        Some((Failure::Answered, logged)),
    )
}

/// One read under the budgets (`ConditionDeadline.reader`'s query): its `max_execution_time` capped
/// at the time left of each, bounded by the time left, and refused when it finished after it. A
/// failure comes with how it failed and what a log line says of it.
async fn read_within(
    reader: &dyn TelemetryReader,
    budget: Budget<'_>,
    mut request: ReadRequest,
) -> (ReadOutcome, Option<(Failure, String)>) {
    for deadline in budget.deadlines() {
        match deadline_settings(
            &request.settings,
            deadline.remaining(),
            CONDITION_TIME_BUDGET_SECONDS,
        ) {
            Ok(settings) => request.settings = settings,
            Err(_) => return past_budget(),
        }
    }
    let left = budget.remaining();
    if left <= 0.0 {
        return past_budget();
    }
    // It waits for room at the login's query cap only while the budgets still leave a whole query,
    // so a full login ends it busy, which the check reads as ClickHouse unavailable, and never the
    // budget, which it would read as a condition too heavy to run.
    let left = Duration::from_secs_f64(left);
    let read = super::room::answer_by(tokio::time::Instant::now() + left, reader.query(&request));
    match tokio::time::timeout(left, read).await {
        Err(_) => past_budget(),
        Ok(_) if budget.remaining() <= 0.0 => past_budget(),
        Ok(Ok(rows)) => (ReadOutcome::Rows(rows), None),
        Ok(Err(failure)) => {
            let kind = no_answer(&failure);
            (
                ReadOutcome::Failed(failure.error),
                Some((kind, failure.logged)),
            )
        }
    }
}

/// Whether a read got no answer from ClickHouse: the client's transport failed.
fn no_answer(failure: &QueryReadError) -> Failure {
    if failure.error.type_name == "OperationalError" {
        Failure::NoAnswer
    } else {
        Failure::Answered
    }
}

/// Evaluate `doc` at `at` (`evaluate_condition_source`: an anomaly checks at the start of its
/// minute), planning on `routing`, in the telemetry reader's read scope, with the installation's
/// Observation encodings when the telemetry has a source and `doc` reads traces or logs
/// (`evaluate_condition`'s `with_current_encodings`).
pub async fn run(
    telemetry: &Telemetry,
    doc: Monitor,
    at: Timestamp,
    routing: Routing,
    inputs: Inputs,
    budget: Budget<'_>,
) -> Result<Ran, NotBuilt> {
    let t = condition_check_time(&doc, at);
    let Some(source) = telemetry.encodings().filter(|_| reads_encodings(&doc)) else {
        let observations = Observations::NoSource;
        return attempt(telemetry, doc, t, routing, inputs, budget, observations).await;
    };
    let words = &telemetry.scope().words;
    let remaining = || budget.remaining();
    // The encodings couldn't be read, kept changing until the deadline, or the check's time ran
    // out before their version could be read again: the check's error, as a read past the budget
    // gives; an each-new-row cursor stays where it was.
    let unavailable = |error: String| Ran::Done {
        logged: Some(error.clone()),
        result: unavailable_result(&doc, t, inputs.cursor.clone(), error),
        failure: Some(Failure::Answered),
        looked_up: Vec::new(),
    };
    let mut catalog = match within(remaining, words, |by| load_due_by(source, by)).await {
        Ok(catalog) => catalog,
        Err(error) => return Ok(unavailable(error)),
    };
    loop {
        let observations = Observations::Catalog(catalog.clone());
        let ran = attempt(
            telemetry,
            doc.clone(),
            t,
            routing.clone(),
            inputs.clone(),
            budget,
            observations,
        )
        .await?;
        if matches!(ran, Ran::Raised { .. }) {
            // A `ConditionError` leaves before the version is read again.
            return Ok(ran);
        }
        let version = match within(remaining, words, |by| version_due_by(source, by)).await {
            Ok(version) => version,
            Err(error) => return Ok(unavailable(error)),
        };
        if version == catalog.version {
            return Ok(ran);
        }
        if budget.remaining() <= 0.0 {
            return Ok(unavailable(PUBLISHED_DURING_EVERY_ATTEMPT.to_owned()));
        }
        catalog = match within(remaining, words, |by| load_due_by(source, by)).await {
            Ok(catalog) => catalog,
            Err(error) => return Ok(unavailable(error)),
        };
    }
}

/// One evaluation of `doc` at `t` (the check's time) with `observations`, read by read.
async fn attempt(
    telemetry: &Telemetry,
    doc: Monitor,
    t: Timestamp,
    routing: Routing,
    inputs: Inputs,
    budget: Budget<'_>,
    observations: Observations,
) -> Result<Ran, NotBuilt> {
    let each_new_row = doc.mode == "each_new_row";
    let options = EvaluateOptions {
        rollups: Some(routing),
        bands: inputs.bands,
        cursor: inputs.cursor,
        cached_metric_types: Some(inputs.metric_types),
        named_sets: inputs.named_sets,
        observations,
        ..EvaluateOptions::default()
    };
    let mut evaluation = Evaluation::new(doc, t, telemetry.scope().clone(), options, parser());
    let mut step = evaluation.start();
    // How the last read that failed did, and what a log line says of it.
    let mut failure: Option<(Failure, String)> = None;
    loop {
        step = match step {
            Step::NeedRead(request) => {
                let (outcome, failed) =
                    read_within(telemetry.reader.as_ref(), budget, request).await;
                if failed.is_some() {
                    failure = failed;
                }
                evaluation.resume(outcome)
            }
            Step::Done(result) => {
                // `deadline.check()`: in aggregate mode the work after the last read counts too,
                // against the earlier of the check's own deadline and a history's shared one.
                if !each_new_row && result.error.is_none() && budget.remaining() <= 0.0 {
                    let result = ConditionResult {
                        groups: Vec::new(),
                        error: Some(time_budget_error(CONDITION_TIME_BUDGET_SECONDS)),
                        ungrouped: Vec::new(),
                        ..result
                    };
                    return Ok(Ran::Done {
                        result,
                        failure: Some(Failure::Answered),
                        looked_up: evaluation.looked_up_metric_types().to_vec(),
                        logged: Some(time_budget_error(CONDITION_TIME_BUDGET_SECONDS)),
                    });
                }
                let (failure, logged) = match result.error.as_ref().and(failure) {
                    Some((kind, logged)) => (Some(kind), Some(logged)),
                    None => (None, None),
                };
                return Ok(Ran::Done {
                    result,
                    failure,
                    looked_up: evaluation.looked_up_metric_types().to_vec(),
                    logged,
                });
            }
            Step::Refused(Refusal::Condition(error)) => {
                return Ok(Ran::Raised {
                    text: error.text().to_string(),
                    logged: failure.map(|(_, logged)| logged),
                })
            }
            Step::Refused(other) => return Err(NotBuilt(other.to_string())),
        };
    }
}

/// Whether an each-new-row check may read logs by ingestion time
/// (`monitor_conditions.ingested_at_not_ready`): `None` when it may, else the check's error: the
/// hold, or, for a read ClickHouse refused for capacity, the read's own error. The status is read
/// outside the condition's budget, with no settings of its own, before the check starts. The hosted
/// process keeps a "ready" answer for good and a "not ready" one for a minute; this server reads the
/// status at each check that needs it. The view is read, and named in a hold's text, in the reader's
/// scope. A failed read's error quotes it as the hosted API does; what is logged of it is the
/// read's own log text.
pub async fn ingested_at_not_ready(telemetry: &Telemetry) -> Option<Held> {
    let scope = telemetry.scope();
    let request = ReadRequest {
        sql: ingested_at_status_sql(scope),
        parameters: Vec::new(),
        settings: Vec::new(),
    };
    match telemetry.reader.query(&request).await {
        Ok(rows) => ingested_at_from_rows_in(scope, &rows).map(|error| Held {
            logged: error.clone(),
            error,
        }),
        Err(failure) if failure.busy => Some(Held {
            error: struct_monitors::monitor_evaluation_service::condition_query_error(
                &failure.error.message,
            ),
            logged: failure.logged,
        }),
        Err(failure) => Some(Held {
            error: ingested_at_read_failed_in(scope, &failure.error.message),
            logged: failure.logged,
        }),
    }
}
