//! The ClickHouse side of a check: struct-ql's read protocol, driven through a [`Reader`] the
//! evaluator implements, with the condition's 60 s budget (`ConditionDeadline`) that struct-ql leaves
//! to its caller.
//!
//! [`ReadErrorClass`] determines retries and capacity holds. Preserve the reader's error text for
//! storage.

use std::future::Future;
use std::sync::Arc;

use struct_ql::sansio::{ReadError, ReadOutcome};
use struct_ql::{ConditionResult, EvaluateOptions, Evaluation, Parser, ReadRequest, Refusal, Row};
use struct_ql::{SettingValue, Timestamp};

use crate::host::Host;

/// What kind of failure a read was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadErrorClass {
    /// ClickHouse returned a server error with a numeric code (`Code: N`).
    Server { code: u32 },
    /// No answer: a refused, reset or timed-out connection, DNS, or a proxy's 502, 503 or 504.
    Network,
    /// This process's own ClickHouse admission refused a place (`QUERY_CAPACITY_BUSY`).
    Admission,
    /// The condition's 60 s budget ran out (`ConditionTimeBudgetError`); made by this crate.
    Budget,
    /// Anything else.
    Other,
}

/// A failed read carries its message, exception name and retry classification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadFailure {
    pub message: String,
    pub type_name: String,
    pub class: ReadErrorClass,
    /// Whether an HTTP attempt was sent, including one whose answer the deadline discarded.
    pub sent: bool,
}

/// The reader's answer to one read.
#[derive(Clone, Debug, PartialEq)]
pub enum ReadAnswer {
    Rows(Vec<Row>),
    Failed(ReadFailure),
}

impl ReadAnswer {
    fn sent(&self) -> bool {
        match self {
            Self::Rows(_) => true,
            Self::Failed(failure) => failure.sent,
        }
    }
}

/// The evaluator's ClickHouse client, as the monitor workload's login.
pub trait Reader: Send + Sync {
    /// Enforce the remaining condition budget in seconds. A read still running at the deadline
    /// fails with `ConditionTimeBudgetError`. [`OUTSIDE_THE_BUDGET`] leaves timing to the client
    /// and server.
    fn read(
        &self,
        request: &ReadRequest,
        budget_seconds: f64,
    ) -> impl Future<Output = ReadAnswer> + Send;

    /// A logical read finished after at least one send. A skip-index retry belongs to the same
    /// read. `failure` describes its final answer after the check's deadline was applied.
    fn read_finished(&self, _request: &ReadRequest, _failure: Option<&ReadErrorClass>) {}

    /// Record read costs for one evaluation of `monitor_id` on the `monitor.evaluation` span. The
    /// default records nothing.
    fn evaluation_cost(&self, monitor_id: &str) -> EvaluationCost {
        let _ = monitor_id;
        EvaluationCost::none()
    }
}

/// Open one [`Reader::evaluation_cost`] scope per evaluation attempt, including each capacity
/// retry. Dropping the scope ends it. Only raised errors call [`EvaluationCost::raised`].
/// Cancellation and ordinary failed outcomes record no exception text.
#[must_use = "the evaluation's cost scope ends when it is dropped"]
#[derive(Default)]
pub struct EvaluationCost {
    end: Option<EndScope>,
}

/// What ends a recording scope, given the exception's text when the evaluation raised.
type EndScope = Box<dyn FnOnce(Option<&str>) + Send>;

impl EvaluationCost {
    /// A scope that records nothing.
    pub fn none() -> EvaluationCost {
        EvaluationCost { end: None }
    }

    /// A scope that calls `end` once, as it ends: with the exception's text when the evaluation raised.
    pub fn ending(end: impl FnOnce(Option<&str>) + Send + 'static) -> EvaluationCost {
        EvaluationCost {
            end: Some(Box::new(end)),
        }
    }

    /// End the scope: the evaluation raised `error` (`type(exc).__name__: exc`).
    pub fn raised(mut self, error: &str) {
        if let Some(end) = self.end.take() {
            end(Some(error));
        }
    }
}

impl Drop for EvaluationCost {
    fn drop(&mut self) {
        if let Some(end) = self.end.take() {
            end(None);
        }
    }
}

impl std::fmt::Debug for EvaluationCost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvaluationCost")
            .field("recording", &self.end.is_some())
            .finish()
    }
}

/// `CONDITION_TIME_BUDGET_SECONDS` (struct-ql's `limits`).
pub const CONDITION_TIME_BUDGET_SECONDS: f64 = struct_ql::limits::CONDITION_TIME_BUDGET_SECONDS;
/// The three rollup catalog reads and the log `IngestedAt` readiness check run before the
/// condition deadline starts. They use an infinite condition budget. Client and server timeouts
/// still apply.
pub const OUTSIDE_THE_BUDGET: f64 = f64::INFINITY;
/// `CLICKHOUSE_MAX_EXECUTION_TIME_SECONDS`: the client's cap on any read, sent as an integer setting.
pub const CLICKHOUSE_MAX_EXECUTION_TIME_SECONDS: i64 =
    struct_ql::limits::CLICKHOUSE_MAX_EXECUTION_TIME_SECONDS as i64;

/// `ConditionDeadline`: one check's whole-condition budget, on the host's monotonic clock.
pub struct Deadline {
    budget_seconds: f64,
    ends_at: f64,
}

impl Deadline {
    pub fn start(host: &impl Host, budget_seconds: f64) -> Deadline {
        Deadline {
            budget_seconds,
            ends_at: host.monotonic() + budget_seconds,
        }
    }

    pub fn remaining(&self, host: &impl Host) -> f64 {
        (self.ends_at - host.monotonic()).max(0.0)
    }

    /// `ConditionTimeBudgetError` as a check's error.
    pub fn budget_error(&self) -> crate::monitor_check_retry::CheckError {
        crate::monitor_check_retry::CheckError {
            text: struct_ql::limits::time_budget_error(self.budget_seconds),
            class: ReadErrorClass::Budget,
        }
    }

    fn failure(&self, message: String, sent: bool) -> ReadFailure {
        ReadFailure {
            sent,
            message,
            type_name: "ConditionTimeBudgetError".into(),
            class: ReadErrorClass::Budget,
        }
    }

    /// `query_settings` (struct-ql's `limits::deadline_settings`): `max_execution_time` capped at the
    /// time left and the client's 30 s, or the budget's failure when less than a second is left.
    pub fn cap(&self, host: &impl Host, request: &ReadRequest) -> Result<ReadRequest, ReadFailure> {
        let settings = struct_ql::limits::deadline_settings(
            &request.settings,
            self.remaining(host),
            self.budget_seconds,
        )
        .map_err(|text| self.failure(text, false))?;
        Ok(ReadRequest {
            settings,
            ..request.clone()
        })
    }
}

/// How a language evaluation ended.
#[derive(Clone, Debug, PartialEq)]
pub enum Evaluated {
    /// struct-ql's result; with `error` set, the class of the read whose failure made it.
    Done {
        result: ConditionResult,
        failure_class: Option<ReadErrorClass>,
    },
    /// struct-ql stopped without a result.
    Refused(Refusal),
}

/// An evaluation result and the metric types looked up for the process cache, even if a later
/// step failed.
#[derive(Clone, Debug, PartialEq)]
pub struct Attempt {
    pub evaluated: Evaluated,
    pub looked_up: Vec<(String, struct_ql::compile::runner::LookedUpType)>,
}

/// Struct QL's `execute_or_cause` asks for the same SQL once more, with skip indexes off.
fn retries(request: &ReadRequest, step: &struct_ql::Step) -> bool {
    let struct_ql::Step::NeedRead(next) = step else {
        return false;
    };
    next.settings
        .iter()
        .any(|(key, value)| key == "use_skip_indexes" && *value == SettingValue::Int(0))
        && next.sql == request.sql
}

/// One condition check through struct-ql: start the evaluation, answer each read from `reader`
/// within `deadline`, until it is done.
#[allow(clippy::too_many_arguments)]
pub async fn evaluate<R: Reader, H: Host>(
    reader: &R,
    host: &crate::Bound<'_, H>,
    deadline: &Deadline,
    doc: struct_ql::Monitor,
    eval_time: Timestamp,
    owner_str: &str,
    options: EvaluateOptions,
    parser: Arc<dyn Parser>,
) -> Attempt {
    let scope = crate::monitor_conditions::read_scope(host, owner_str);
    let mut evaluation = Evaluation::new(doc, eval_time, scope, options, parser);
    let mut step = evaluation.start();
    let mut failure_class = None;
    let mut sent = false;
    loop {
        match step {
            struct_ql::Step::Done(result) => {
                let failure_class = if result.error.is_some() {
                    failure_class.or(Some(ReadErrorClass::Other))
                } else {
                    None
                };
                return Attempt {
                    evaluated: Evaluated::Done {
                        result,
                        failure_class,
                    },
                    looked_up: evaluation.looked_up_metric_types().to_vec(),
                };
            }
            struct_ql::Step::Refused(refusal) => {
                return Attempt {
                    evaluated: Evaluated::Refused(refusal),
                    looked_up: evaluation.looked_up_metric_types().to_vec(),
                }
            }
            struct_ql::Step::NeedRead(request) => {
                let answer = read_within(reader, host, deadline, &request).await;
                sent |= answer.sent();
                let (outcome, failure) = match answer {
                    ReadAnswer::Rows(rows) => (ReadOutcome::Rows(rows), None),
                    ReadAnswer::Failed(failure) => {
                        failure_class = Some(failure.class.clone());
                        (
                            ReadOutcome::Failed(ReadError {
                                message: failure.message,
                                type_name: failure.type_name,
                            }),
                            Some(failure.class),
                        )
                    }
                };
                step = evaluation.resume(outcome);
                // Let Struct QL decide whether it will retry. A connector timeout can contain
                // the skip-index markers in a URL parameter even when nothing was sent.
                if sent && (failure.is_none() || !retries(&request, &step)) {
                    reader.read_finished(&request, failure.as_ref());
                    sent = false;
                }
            }
        }
    }
}

/// One read within the deadline: capped before, refused after the budget ran out.
pub async fn read_within<R: Reader, H: Host>(
    reader: &R,
    host: &H,
    deadline: &Deadline,
    request: &ReadRequest,
) -> ReadAnswer {
    let capped = match deadline.cap(host, request) {
        Ok(capped) => capped,
        Err(failure) => return ReadAnswer::Failed(failure),
    };
    let answer = reader.read(&capped, deadline.remaining(host)).await;
    if deadline.remaining(host) <= 0.0 {
        return ReadAnswer::Failed(deadline.failure(
            struct_ql::limits::time_budget_error(deadline.budget_seconds),
            answer.sent(),
        ));
    }
    answer
}
