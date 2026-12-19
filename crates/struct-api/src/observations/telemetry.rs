//! What the Observation routes that read telemetry share: the installation's Observation encodings
//! as Struct QL reads them, and a query document run with Struct QL's engine.
//!
//! Every read is in the telemetry reader's read scope ([`Telemetry::scope`]); a server of one
//! installation's tables reads in [`struct_ql::scope::ReadScope::single`] of the configured
//! database: no read setting names a share of the tables and typed records carry no share
//! attribute. Typed Observation records are read beside today's with the encodings this server
//! stores, as the hosted service reads them with its own (`evaluate.with_current_encodings`): the
//! encoding version before a run and after it, and a new version runs it again.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use struct_ql::compile::observation::ObservationCatalog;
use struct_ql::contract::QueryDoc;
use struct_ql::errors::Refusal;
use struct_ql::limits::{deadline_settings, time_budget_error};
use struct_ql::results::{
    Measured, QueryAnswer, QueryAsk, QueryEnd, QueryOptions, QueryReply, QueryRun, QueryStep,
};
use struct_ql::rollups::Routing;
use struct_ql::scope::ReadScope;
use struct_ql::{Json, ReadError, ReadOutcome, ReadSummary, RowValue, TextParser, Timestamp};
use tokio::time::Instant;

use super::store::{ObservationStore, StoreError};
use crate::store::telemetry::estimate::walk_estimates;
use crate::store::telemetry::Telemetry;

/// The class a failed encodings read is named by in Struct QL's text.
const STORE_FAILURE: &str = "StoreError";

/// The encodings of one version: as stored, and parsed into the catalog typed reads compile with
/// (`None` when a definition can't be read as the hosted catalog reads it).
struct Kept {
    version: i64,
    encodings: Arc<Vec<(String, String)>>,
    catalog: Option<Arc<ObservationCatalog>>,
}

/// The installation's Observation encodings, read from the Observation store
/// (`ObservationCatalogs`): one per [`super::Observations`], shared by every request. The version
/// is read at every use; the encodings and their catalog only when it changed, and only the latest
/// version's are kept.
pub struct Encodings {
    store: Arc<dyn ObservationStore>,
    kept: Mutex<Option<Arc<Kept>>>,
}

impl Encodings {
    pub fn new(store: Arc<dyn ObservationStore>) -> Self {
        Self {
            store,
            kept: Mutex::new(None),
        }
    }

    /// The encoding version: 0 until the first package, then one more per package.
    pub async fn version(&self) -> Result<i64, StoreError> {
        let mut tx = self.store.begin().await?;
        let version = tx.encoding_version().await?;
        tx.commit().await?;
        Ok(version)
    }

    /// What is kept for `version` (the one just read), read from the store unless kept already.
    async fn kept(&self, version: i64) -> Result<Arc<Kept>, StoreError> {
        {
            let kept = self.kept.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(kept) = kept.as_ref().filter(|kept| kept.version == version) {
                return Ok(kept.clone());
            }
        }
        let mut tx = self.store.begin().await?;
        let encodings = Arc::new(tx.all_encodings().await?);
        tx.commit().await?;
        let catalog = match ObservationCatalog::from_encodings(version, &encodings) {
            Ok((catalog, skipped)) => {
                for skip in skipped {
                    tracing::warn!(warning = %skip.warning(), "an Observation encoding is left out of typed reads");
                }
                Some(Arc::new(catalog))
            }
            Err(error) => {
                tracing::error!(class = %error.class, "the stored Observation encodings can't be read");
                None
            }
        };
        let kept = Arc::new(Kept {
            version,
            encodings,
            catalog,
        });
        *self.kept.lock().unwrap_or_else(|e| e.into_inner()) = Some(kept.clone());
        Ok(kept)
    }

    /// Every stored encoding, as `(ID, canonical text)` by ID, for `version` (the one just read).
    pub async fn at(&self, version: i64) -> Result<Arc<Vec<(String, String)>>, StoreError> {
        Ok(self.kept(version).await?.encodings.clone())
    }

    /// Both query drivers can share the catalog already parsed for this version. If parsing
    /// failed, let Struct QL read the definitions as before so it reports the original error class.
    pub(crate) async fn query_encodings(&self, version: i64) -> Result<QueryReply, StoreError> {
        let kept = self.kept(version).await?;
        Ok(match &kept.catalog {
            Some(catalog) => QueryReply::Catalog(catalog.clone()),
            None => QueryReply::Encodings(kept.encodings.as_ref().clone()),
        })
    }

    /// `ObservationCatalogs.load`: the version, then its encodings unless it is 0, as the catalog
    /// Struct QL compiles typed reads with. An encoding typed rows can't hold is left out.
    pub async fn catalog(&self) -> Result<Arc<ObservationCatalog>, StoreError> {
        let version = self.version().await?;
        if version == 0 {
            return Ok(Arc::new(ObservationCatalog::empty()));
        }
        self.kept(version)
            .await?
            .catalog
            .clone()
            .ok_or_else(|| StoreError::Failed("the stored encodings can't be read".into()))
    }
}

/// How a query document's run ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Ran {
    /// Its result (`QueryResult`), as JSON-ready values.
    Result(RowValue),
    /// It can't run (`ConditionError`, its time budget's included): the error's text.
    Raised(String),
    /// A read failed (`QueryFailed`): its text, whether ClickHouse refused the last failed read for
    /// capacity, and what a log line says of that failure
    /// ([`crate::store::telemetry::QueryReadError::logged`]). The text can quote ClickHouse's
    /// words; what is logged never does.
    Failed {
        text: String,
        busy: bool,
        logged: String,
    },
}

/// A run Struct QL's engine refuses to decide: a feature it hasn't ported, a text it gives no tree
/// for, or a fault. The hosted service would have run it.
#[derive(Debug, Clone, PartialEq)]
pub struct NotRun(pub String);

/// A query document decoded, and its run up to its first read ([`Reads::start`]).
pub(crate) enum Started {
    /// It does not decode: the decoding's text.
    Undecoded(String),
    /// Its run; the run's first step: a read or another ask, or its end when it ends before
    /// asking for anything (the checks it makes before reading refused the document); and when its
    /// budget counts from: the run's start, or when [`Started::timed_from_now`] was asked.
    Run(QueryRun, Box<QueryStep>, Instant),
}

impl Started {
    /// Whether its run goes on to read: false for a document that does not decode, or whose run
    /// ended before its first read or ask.
    pub(crate) fn reads(&self) -> bool {
        match self {
            Started::Undecoded(_) => false,
            Started::Run(_, step, _) => {
                matches!(**step, QueryStep::NeedRead(_) | QueryStep::Need(_))
            }
        }
    }

    /// The same run, its budget counting from now instead of from its start.
    pub(crate) fn timed_from_now(self) -> Started {
        match self {
            Started::Run(run, step, _) => Started::Run(run, step, Instant::now()),
            undecoded => undecoded,
        }
    }
}

/// What every run of one request shares: where it reads, and the rollups it may read.
pub struct Reads<'a> {
    pub telemetry: &'a Telemetry,
    pub encodings: &'a Encodings,
    /// What a result's cursor is bound to.
    pub installation: &'a str,
    pub scope: ReadScope,
    /// The rollup catalog, read once per request; `None` reads raw rows only.
    pub routing: Option<Routing>,
}

impl<'a> Reads<'a> {
    /// The reads of one request at `now`. `rollups` reads the rollup catalog (three reads, kept a
    /// minute), as a request that runs query documents does.
    pub async fn new(
        telemetry: &'a Telemetry,
        encodings: &'a Encodings,
        installation: &'a str,
        now: Timestamp,
        rollups: bool,
    ) -> Reads<'a> {
        let scope = telemetry.scope().clone();
        let routing = if rollups {
            Some(Routing {
                catalog: telemetry.rollup_catalog().await,
                now,
            })
        } else {
            None
        };
        Reads {
            telemetry,
            encodings,
            installation,
            scope,
            routing,
        }
    }

    /// `run_query_document(doc, eval_time=now, catalog=..., budget_seconds=budget)`: the document
    /// run read by read, each read's `max_execution_time` capped at what is left of `budget`,
    /// with the installation's encodings. A document that does not decode is `Raised`, with the
    /// decoding's text.
    pub async fn run(
        &self,
        document: &Json,
        now: Timestamp,
        budget: Duration,
    ) -> Result<Ran, NotRun> {
        self.finish(self.start(document, now), budget).await
    }

    /// The document decoded, and its run up to its first read or ask: what the run checks before
    /// it reads, and no read.
    pub(crate) fn start(&self, document: &Json, now: Timestamp) -> Started {
        let doc = match QueryDoc::from_json(document) {
            Ok(doc) => doc,
            Err(error) => return Started::Undecoded(error.to_string()),
        };
        let options = QueryOptions {
            rollups: self.routing.clone(),
            encodings: true,
            ..QueryOptions::default()
        };
        let mut run = QueryRun::new(
            doc,
            now,
            self.scope.clone(),
            self.installation,
            options,
            TextParser::shared(),
        );
        let began = Instant::now();
        let step = run.start();
        Started::Run(run, Box::new(step), began)
    }

    /// The rest of a run [`Reads::start`] began, as [`Reads::run`] runs it, with `budget` from
    /// the run's start: time spent between the two counts against it, unless
    /// [`Started::timed_from_now`] moved that start.
    pub(crate) async fn finish(&self, started: Started, budget: Duration) -> Result<Ran, NotRun> {
        let (mut run, mut step, began) = match started {
            Started::Undecoded(error) => return Ok(Ran::Raised(error)),
            Started::Run(run, step, began) => (run, *step, began),
        };
        let budget_seconds = budget.as_secs_f64();
        let deadline = began + budget;
        let past_budget = || time_budget_error(budget_seconds);
        let budget_error = || ReadError {
            message: past_budget(),
            type_name: "ConditionTimeBudgetError".into(),
        };
        // Whether the last read that failed was refused for capacity, and what a log line says of it.
        let mut last_failure_busy = false;
        let mut last_failure_logged: Option<String> = None;
        // The version the last encodings ask was answered at.
        let mut version = 0;
        // What is left of the budget as an answer goes back: a raw result ordered by time sizes its
        // windows by it (`struct_ql::windows`).
        let measured = |summary: Option<ReadSummary>| Measured {
            summary,
            time_left: Some(
                deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs_f64(),
            ),
        };
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            step = match step {
                QueryStep::NeedRead(mut request) => {
                    let mut summary = None;
                    let outcome = match deadline_settings(
                        &request.settings,
                        left.as_secs_f64(),
                        budget_seconds,
                    ) {
                        Err(_) => ReadOutcome::Failed(budget_error()),
                        Ok(settings) => {
                            request.settings = settings;
                            // It waits for room at the login's query cap only while the budget
                            // still leaves a whole query: a full login ends it busy, not the budget.
                            let read = crate::store::telemetry::room::answer_by(
                                deadline,
                                self.telemetry.reader.query_summarized(&request),
                            );
                            match tokio::time::timeout(left, read).await {
                                Err(_) => ReadOutcome::Failed(budget_error()),
                                Ok(Ok((rows, said))) => {
                                    summary = said;
                                    ReadOutcome::Rows(rows)
                                }
                                Ok(Err(failure)) => {
                                    last_failure_busy = failure.busy;
                                    last_failure_logged = Some(failure.logged);
                                    ReadOutcome::Failed(failure.error)
                                }
                            }
                        }
                    };
                    if let ReadOutcome::Failed(e) = &outcome {
                        if e.type_name == "ConditionTimeBudgetError" {
                            last_failure_busy = false;
                            last_failure_logged = Some(e.message.clone());
                        }
                    }
                    run.resume_measured(QueryAnswer::Read(outcome), measured(summary))
                }
                // A raw result's walk asks once how much the rest of its range reads. The estimate
                // waits for room at the login's query cap as the run's reads do, only while the
                // budget still leaves a whole query; past that, a full login leaves it unanswered
                // after one try, and the walk goes on from the read summaries.
                QueryStep::Need(QueryAsk::Estimate(statements)) => {
                    let estimates = crate::store::telemetry::room::answer_by(
                        deadline,
                        walk_estimates(
                            self.telemetry.reader.as_ref(),
                            statements,
                            deadline,
                            budget_seconds,
                        ),
                    )
                    .await;
                    run.resume_measured(
                        QueryAnswer::Reply(QueryReply::Estimates {
                            rows: estimates.0,
                            elapsed_ns: estimates.1,
                        }),
                        measured(None),
                    )
                }
                // The encodings' reads are bounded by the same budget; one past it raises the
                // budget's error, as `_encodings_read` does. One the store ended at the deadline
                // its request gave its reads is still a read that can't end in time
                // ([`late_read`]).
                QueryStep::Need(QueryAsk::EncodingVersion) => {
                    let reply = match tokio::time::timeout(left, self.encodings.version()).await {
                        Err(_) => return Ok(Ran::Raised(past_budget())),
                        Ok(Err(StoreError::TimedOut)) => {
                            return Ok(late_read(deadline, past_budget()).await)
                        }
                        Ok(Ok(read)) => {
                            version = read;
                            QueryReply::EncodingVersion(read)
                        }
                        Ok(Err(error)) => {
                            tracing::warn!(%error, "the Observation encoding version could not be read");
                            last_failure_logged = Some(STORE_FAILURE.into());
                            QueryReply::Failed(STORE_FAILURE.into())
                        }
                    };
                    run.resume_measured(QueryAnswer::Reply(reply), measured(None))
                }
                QueryStep::Need(QueryAsk::Encodings) => {
                    let read = self.encodings.query_encodings(version);
                    let reply = match tokio::time::timeout(left, read).await {
                        Err(_) => return Ok(Ran::Raised(past_budget())),
                        Ok(Err(StoreError::TimedOut)) => {
                            return Ok(late_read(deadline, past_budget()).await)
                        }
                        Ok(Ok(reply)) => reply,
                        Ok(Err(error)) => {
                            tracing::warn!(%error, "the Observation encodings could not be read");
                            last_failure_logged = Some(STORE_FAILURE.into());
                            QueryReply::Failed(STORE_FAILURE.into())
                        }
                    };
                    run.resume_measured(QueryAnswer::Reply(reply), measured(None))
                }
                QueryStep::Need(ask) => {
                    // No document of these routes is anchored to a deployment.
                    return Err(NotRun(format!("the run asked for {ask:?}")));
                }
                QueryStep::Done(outcome) => {
                    return Ok(match outcome.end {
                        // The final check: the work after the last read counts toward the budget.
                        QueryEnd::Result { .. } if Instant::now() >= deadline => {
                            Ran::Raised(past_budget())
                        }
                        QueryEnd::Result { value, .. } => Ran::Result(value),
                        QueryEnd::Raised(error) => Ran::Raised(error.to_string()),
                        QueryEnd::Failed(text) => Ran::Failed {
                            logged: last_failure_logged.unwrap_or_else(|| text.clone()),
                            text,
                            busy: last_failure_busy,
                        },
                    });
                }
                QueryStep::Refused(refusal) => {
                    return match refusal {
                        Refusal::Condition(error) => Ok(Ran::Raised(error.to_string())),
                        other => Err(NotRun(format!("{other:?}"))),
                    };
                }
            };
        }
    }
}

/// An encodings read the store ended at the deadline its request gave its reads
/// ([`super::store::reads_due_by`]), its connection back in the pool: to the run, a read still
/// waiting. The run's own budget ends it at `deadline` with the budget's error, as
/// `_encodings_read` raises it, unless the request stops the run first.
async fn late_read(deadline: Instant, budget_error: String) -> Ran {
    tracing::warn!("an Observation encodings read ran past its request's deadline");
    tokio::time::sleep_until(deadline).await;
    Ran::Raised(budget_error)
}

/// `value`'s entry `key`, when `value` is a map that has one.
pub fn entry<'v>(value: &'v RowValue, key: &str) -> Option<&'v RowValue> {
    match value {
        RowValue::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}
