//! A save's panel reads over this telemetry: the [`PanelReader`] the dashboard save check runs each
//! panel's query with.
//!
//! The document was checked whole before the save reads it, names included, so a read checks its
//! form only and looks no name up again. It reads in the telemetry's own scope with the dashboard
//! read budget the check asks for, the members of the named sets it reads on the check's date, and
//! the rollups the telemetry holds. A read waits for room at the login's query cap only while its
//! time still leaves a whole statement to run.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use struct_ql::limits::{BudgetLimit, DASHBOARD_READ_BUDGET};
use struct_ql::results::{QueryEnd, QueryOptions, QueryOutcome};
use struct_ql::rollups::Routing;
use struct_ql::scope::ReadScope;
use struct_ql::validate::{validate_condition, Document};
use struct_ql::{ConditionError, Json, Timestamp};
use tokio::time::Instant;

use super::super::names::NameChecker;
use super::super::{room, Telemetry};
use super::{named_set_members, parser, presented_error, presented_lines, run};
use crate::dashboards::probe::{PanelReader, ProbeRead};

/// What a read that raised something other than its query's own error answers
/// (`DashboardProbe._failed`'s last case).
const COULD_NOT_RUN: &str = "Struct couldn't run this query. Try again.";

struct SaveReader {
    telemetry: Telemetry,
    installation: String,
}

impl Telemetry {
    /// The reader a dashboard save check runs panels with, over this telemetry, for `installation`
    /// (what a result's cursor is bound to).
    pub fn dashboard_reader(&self, installation: &str) -> Arc<dyn PanelReader> {
        Arc::new(SaveReader {
            telemetry: self.clone(),
            installation: installation.to_owned(),
        })
    }
}

fn raised(problem: &str, stop: Option<BudgetLimit>) -> ProbeRead {
    ProbeRead {
        outcome: QueryOutcome {
            end: QueryEnd::Raised(ConditionError::new(problem, "")),
            planned: Vec::new(),
            widened: None,
        },
        summary: None,
        stop,
    }
}

fn timed_out() -> ProbeRead {
    raised(
        &struct_ql::limits::time_budget_error(DASHBOARD_READ_BUDGET.call_seconds),
        Some(BudgetLimit::Time),
    )
}

#[async_trait]
impl PanelReader for SaveReader {
    fn scope(&self) -> &ReadScope {
        self.telemetry.scope()
    }

    fn names(&self) -> Option<&NameChecker> {
        Some(self.telemetry.names())
    }

    async fn read(
        &self,
        document: &Json,
        now: DateTime<Utc>,
        options: QueryOptions,
        deadline: Instant,
    ) -> ProbeRead {
        let started = Instant::now();
        if started >= deadline {
            return timed_out();
        }
        let call = started + Duration::from_secs_f64(DASHBOARD_READ_BUDGET.call_seconds);
        let end = deadline.min(call);
        let leave = Duration::from_secs_f64(DASHBOARD_READ_BUDGET.statement_seconds);
        let read = self.probe(document, now, options, end);
        tokio::time::timeout_at(end, room::answer_by_leaving(end, leave, read))
            .await
            .unwrap_or_else(|_| timed_out())
    }
}

impl SaveReader {
    async fn probe(
        &self,
        document: &Json,
        now: DateTime<Utc>,
        mut options: QueryOptions,
        deadline: Instant,
    ) -> ProbeRead {
        let telemetry = &self.telemetry;
        let parser = parser();
        let validation = match validate_condition(document, None, &*parser) {
            Ok(validation) => validation,
            Err(fail) => {
                tracing::error!(?fail, "a dashboard save's panel read could not be checked");
                return raised(COULD_NOT_RUN, None);
            }
        };
        if !validation.ok {
            let lines = presented_lines(telemetry, validation.errors);
            return raised(&lines.join("; "), None);
        }
        let Some(Document::Query(doc)) = validation.document else {
            return raised(COULD_NOT_RUN, None);
        };
        let Some(timestamp) = Timestamp::from_unix_micros(now.timestamp_micros()) else {
            return raised(COULD_NOT_RUN, None);
        };
        options.named_sets = match named_set_members(telemetry, &doc.queries, now, &*parser) {
            Ok(members) => members,
            Err(reason) => return raised(&reason, None),
        };
        options.rollups = Some(Routing {
            catalog: telemetry.rollup_catalog().await,
            now: timestamp,
        });
        if Instant::now() >= deadline {
            return timed_out();
        }
        let ran = match run(
            telemetry,
            &self.installation,
            telemetry.scope().clone(),
            doc,
            timestamp,
            options,
            DASHBOARD_READ_BUDGET.call_seconds,
            Some(deadline),
            None,
        )
        .await
        {
            Ok(ran) => ran,
            Err(error) => {
                tracing::warn!(?error, "a dashboard save's panel read could not run");
                return raised(COULD_NOT_RUN, None);
            }
        };
        super::super::rollup_log::plans(&ran.planned);
        let end = match ran.end {
            QueryEnd::Raised(error) => QueryEnd::Raised(presented_error(telemetry, error)),
            QueryEnd::Failed(text) => QueryEnd::Failed(super::sanitized(&text)),
            result => result,
        };
        ProbeRead {
            outcome: QueryOutcome {
                end,
                planned: ran.planned,
                widened: ran.widened,
            },
            summary: ran.summary,
            stop: ran.stop,
        }
    }
}
