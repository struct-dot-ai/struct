//! The installation's Observation encodings, for the telemetry reads of typed Observation records:
//! the hosted service's `ObservationCatalogs`, which its app registers at startup over its
//! Observation repository (`register_observation_catalogs`), here an [`Encodings`] source given to
//! [`super::Telemetry::with_encodings`]. A server gives the Observation store's
//! ([`crate::observations::telemetry::Encodings`], the one the Observation routes read, so a
//! publication through the API raises the version every read sees): the version is read at every
//! use, the encodings and the catalog built from them only when it has changed.
//!
//! With a source, the reads of traces and logs read the typed records of the installation's
//! encodings beside today's rows, under `UNION ALL` (rule 1 of the Observations storage); without
//! one, or without encodings of the signal, they read today's rows alone (rule 2). A read is kept
//! only when the encoding version read after it is the one it was compiled with
//! (`with_current_encodings`): a typed record of a new encoding exists only after the publication
//! that raised the version, so an unchanged version proves the read knew every encoding its rows
//! use.
//!
//! Every read of the source is due by its caller's deadline, or by an earlier one its caller's
//! caller set ([`due_by`]), and the Observation store ends it there itself (PostgreSQL's
//! `statement_timeout`, set in each of the read's transactions): a read waiting on a lock gives its
//! connection back at its caller's deadline, not when the lock goes. The read runs in a task of its
//! own, so a statement PostgreSQL still runs is never dropped: not by its caller, who waits
//! [`STORE_GRACE`] past the deadline for the store's end of it, nor by a request the server answered
//! at its own limit meanwhile. Its connection comes back through the statement's own error, the
//! transaction rolled back (a statement dropped while it runs costs its connection, which the pool
//! closes once PostgreSQL answers). A check's reads are also bounded by the time it has left
//! ([`within`]).
//!
//! [`StoredEncodings`] is a fixed source, a version and its encodings, as a conformance case stores
//! them.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use struct_ql::compile::observation::{encodings_unavailable_text_in, ObservationCatalog};
use struct_ql::limits::{time_budget_error, CONDITION_TIME_BUDGET_SECONDS};
use struct_ql::results::QueryReply;
use struct_ql::scope::Words;
use tokio::time::Instant;

use crate::observations::store::{read_time_left, reads_due_by, StoreError};

/// The class a read of the Observation store that failed is named by in Struct QL's texts.
pub const STORE_FAILURE: &str = "StoreError";

/// How long past a read's deadline its caller still waits for the store to end the read there
/// itself ([`due_by`]); a store that keeps no deadline is stopped then.
pub const STORE_GRACE: Duration = Duration::from_millis(250);

/// The class of a read the store ended at the deadline it was given ([`due_by`]): a read past its
/// deadline, which [`due_by`] answers [`Unread::Late`], so no text names it.
pub const PAST_DEADLINE: &str = "StoreDeadline";

/// How every error about the encodings starts (`errors.ENCODINGS_UNAVAILABLE`).
pub const ENCODINGS_UNAVAILABLE: &str = "Observation encodings unavailable: ";

/// Where the installation's Observation encodings are read (`ObservationCatalogs`). Each error is
/// the class of what failed, as Struct QL's texts name it (`ENCODINGS_UNAVAILABLE`): a store that
/// failed is [`STORE_FAILURE`], one that ended the read at its deadline [`PAST_DEADLINE`]. Every
/// read goes through [`due_by`].
#[async_trait]
pub trait Encodings: Send + Sync {
    /// The encoding version now: 0 until the first package, then one more per package that stored
    /// encodings (`ObservationCatalogs.version`).
    async fn version(&self) -> Result<i64, String>;
    /// The encodings now, at their version, as the catalog typed reads compile with
    /// (`ObservationCatalogs.load`): an empty catalog at version 0. An encoding typed rows can't
    /// hold is left out; a definition that can't be read fails the load.
    async fn load(&self) -> Result<Arc<ObservationCatalog>, String>;
    /// Every encoding stored at `version`, the version just read, as `(ID, canonical text)` by ID.
    async fn at(&self, version: i64) -> Result<Arc<Vec<(String, String)>>, String>;
    /// Answer `QueryAsk::Encodings` for the version just read. A source holding a parsed catalog
    /// can share it with the query instead of copying the definitions and parsing them again.
    async fn query_encodings(&self, version: i64) -> Result<QueryReply, String> {
        let stored = self.at(version).await?;
        Ok(QueryReply::Encodings(stored.as_ref().clone()))
    }
}

#[async_trait]
impl Encodings for crate::observations::telemetry::Encodings {
    async fn version(&self) -> Result<i64, String> {
        crate::observations::telemetry::Encodings::version(self)
            .await
            .map_err(store_failed)
    }

    /// A stored definition that can't be read fails as the store does ([`STORE_FAILURE`]), where
    /// the hosted catalog names what reading it raised: this server writes every definition it
    /// stores, so one it can't read is its own fault, not the caller's.
    async fn load(&self) -> Result<Arc<ObservationCatalog>, String> {
        crate::observations::telemetry::Encodings::catalog(self)
            .await
            .map_err(store_failed)
    }

    async fn at(&self, version: i64) -> Result<Arc<Vec<(String, String)>>, String> {
        crate::observations::telemetry::Encodings::at(self, version)
            .await
            .map_err(store_failed)
    }

    async fn query_encodings(&self, version: i64) -> Result<QueryReply, String> {
        crate::observations::telemetry::Encodings::query_encodings(self, version)
            .await
            .map_err(store_failed)
    }
}

fn store_failed(error: StoreError) -> String {
    if error == StoreError::TimedOut {
        return PAST_DEADLINE.to_owned();
    }
    tracing::warn!(%error, "the Observation encodings could not be read");
    STORE_FAILURE.to_owned()
}

/// Why a read of the source gave nothing ([`due_by`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unread {
    /// It failed: the class of what failed.
    Failed(String),
    /// It ran past its deadline: its caller stopped waiting there, or the store ended it there.
    Late,
}

/// One read of the source, due by `deadline`, its caller's, or by the earlier deadline a caller
/// around it gave its reads ([`reads_due_by`]), in a task of its own: the store ends it at the
/// deadline itself, and the caller waits [`STORE_GRACE`] more for that before it stops the read. A
/// caller that stops waiting sooner (its request answered at the server's limit) leaves the read
/// to the store's end of it. A read that ends past the deadline, however it ends, is late.
pub async fn due_by<T, F>(deadline: Instant, read: F) -> Result<T, Unread>
where
    T: Send + 'static,
    F: Future<Output = Result<T, String>> + Send + 'static,
{
    let deadline = match read_time_left() {
        Some(left) => deadline.min(Instant::now() + left),
        None => deadline,
    };
    let mut task = tokio::spawn(reads_due_by(deadline, read));
    let read = match tokio::time::timeout_at(deadline + STORE_GRACE, &mut task).await {
        Err(_) => {
            // A store that keeps no deadline.
            task.abort();
            return Err(Unread::Late);
        }
        Ok(Err(stopped)) => {
            tracing::error!(%stopped, "a read of the Observation encodings stopped");
            return Err(Unread::Failed("JoinError".to_owned()));
        }
        Ok(Ok(read)) => read,
    };
    match read {
        _ if Instant::now() > deadline => Err(Unread::Late),
        Ok(value) => Ok(value),
        Err(class) if class == PAST_DEADLINE => Err(Unread::Late),
        Err(class) => Err(Unread::Failed(class)),
    }
}

/// The source's version ([`Encodings::version`]), due by `deadline` ([`due_by`]).
pub async fn version_due_by(source: &Arc<dyn Encodings>, deadline: Instant) -> Result<i64, Unread> {
    let source = source.clone();
    due_by(deadline, async move { source.version().await }).await
}

/// The source's encodings as a catalog ([`Encodings::load`]), due by `deadline` ([`due_by`]).
pub async fn load_due_by(
    source: &Arc<dyn Encodings>,
    deadline: Instant,
) -> Result<Arc<ObservationCatalog>, Unread> {
    let source = source.clone();
    due_by(deadline, async move { source.load().await }).await
}

/// The encodings stored at `version` ([`Encodings::at`]), due by `deadline` ([`due_by`]).
pub async fn at_due_by(
    source: &Arc<dyn Encodings>,
    version: i64,
    deadline: Instant,
) -> Result<Arc<Vec<(String, String)>>, Unread> {
    let source = source.clone();
    due_by(deadline, async move { source.at(version).await }).await
}

/// `_encodings_read`: one read of the encodings or their version within a check's budget, whose
/// time left `remaining` tells: `read` is given the budget's end as its deadline ([`due_by`]). A
/// read that starts with no time left, or ends after it, fails with the budget's own error, as a
/// query past it does (the check's error, an each-new-row cursor kept); one stopped when the time
/// runs out, the same; one that fails is `ENCODINGS_UNAVAILABLE` naming the failure's class, in the
/// words of the check's read scope.
pub async fn within<T, F>(
    remaining: impl Fn() -> f64,
    words: &Words,
    read: impl FnOnce(Instant) -> F,
) -> Result<T, String>
where
    F: Future<Output = Result<T, Unread>>,
{
    let budget = || time_budget_error(CONDITION_TIME_BUDGET_SECONDS);
    let left = remaining();
    if left <= 0.0 {
        return Err(budget());
    }
    let read = read(Instant::now() + Duration::from_secs_f64(left)).await;
    if remaining() <= 0.0 {
        return Err(budget());
    }
    match read {
        Ok(value) => Ok(value),
        Err(Unread::Late) => Err(budget()),
        Err(Unread::Failed(class)) => Err(encodings_unavailable_text_in(words, &class)),
    }
}

/// A fixed encoding source: one version and its encodings, never changing, or a source whose every
/// read fails. What a conformance case stores as `stored.telemetry.encodings`:
/// `{"version": N, "encodings": [[ID, text], ...]}`, or `{"unreadable": "<class>"}`.
pub struct StoredEncodings {
    version: i64,
    encodings: Arc<Vec<(String, String)>>,
    /// The class every read fails with, for a source that can't be read.
    unreadable: Option<String>,
}

impl StoredEncodings {
    pub fn new(version: i64, encodings: Vec<(String, String)>) -> StoredEncodings {
        StoredEncodings {
            version,
            encodings: Arc::new(encodings),
            unreadable: None,
        }
    }

    /// A source whose every read fails with `class`.
    pub fn unreadable(class: impl Into<String>) -> StoredEncodings {
        StoredEncodings {
            version: 0,
            encodings: Arc::new(Vec::new()),
            unreadable: Some(class.into()),
        }
    }

    /// The source a case stores (`{"version": N, "encodings": [[ID, text], ...]}`, or
    /// `{"unreadable": "<class>"}`).
    pub fn from_case(stored: &Value) -> Result<StoredEncodings, String> {
        let at = "stored.telemetry.encodings";
        let object = stored
            .as_object()
            .ok_or_else(|| format!("{at} must be an object"))?;
        if let Some(class) = object.get("unreadable") {
            return match (class.as_str(), object.len()) {
                (Some(class), 1) => Ok(StoredEncodings::unreadable(class)),
                _ => Err(format!("{at}.unreadable: a class name, alone")),
            };
        }
        if let Some(key) = object
            .keys()
            .find(|key| !["version", "encodings"].contains(&key.as_str()))
        {
            return Err(format!("{at}.{key}: not something stored here"));
        }
        let version = object
            .get("version")
            .and_then(Value::as_i64)
            .ok_or_else(|| format!("{at}.version must be a whole number"))?;
        let encodings = object
            .get("encodings")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{at}.encodings must be a list"))?
            .iter()
            .map(|pair| match pair.as_array().map(Vec::as_slice) {
                Some([Value::String(id), Value::String(text)]) => Ok((id.clone(), text.clone())),
                _ => Err(format!("{at}.encodings: each is [ID, canonical text]")),
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(StoredEncodings::new(version, encodings))
    }
}

#[async_trait]
impl Encodings for StoredEncodings {
    async fn version(&self) -> Result<i64, String> {
        if let Some(class) = &self.unreadable {
            return Err(class.clone());
        }
        Ok(self.version)
    }

    async fn load(&self) -> Result<Arc<ObservationCatalog>, String> {
        if let Some(class) = &self.unreadable {
            return Err(class.clone());
        }
        if self.version == 0 {
            return Ok(Arc::new(ObservationCatalog::empty()));
        }
        ObservationCatalog::from_encodings(self.version, &self.encodings)
            .map(|(catalog, _skipped)| Arc::new(catalog))
            .map_err(|error| error.class)
    }

    async fn at(&self, _version: i64) -> Result<Arc<Vec<(String, String)>>, String> {
        if let Some(class) = &self.unreadable {
            return Err(class.clone());
        }
        Ok(self.encodings.clone())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    use super::*;

    #[tokio::test]
    async fn a_read_within_the_budget_answers_and_a_failure_names_its_class() {
        let words = Words::installation();
        let read = within(
            || 30.0,
            &words,
            |by| due_by(by, async { Ok::<_, String>(7) }),
        )
        .await;
        assert_eq!(read, Ok(7));
        let failed = within(
            || 30.0,
            &words,
            |by| due_by(by, async { Err::<i64, _>("StoreError".into()) }),
        )
        .await;
        assert_eq!(
            failed,
            Err(
                "Observation encodings unavailable: the installation's Observation encodings \
                 couldn't be read (StoreError)"
                    .into()
            )
        );
    }

    #[tokio::test]
    async fn a_read_with_no_time_left_or_ending_after_it_is_the_budgets_error() {
        let words = Words::installation();
        let budget = time_budget_error(CONDITION_TIME_BUDGET_SECONDS);
        let none_left = within(
            || 0.0,
            &words,
            |by| due_by(by, async { Ok::<_, String>(1) }),
        )
        .await;
        assert_eq!(none_left, Err(budget.clone()));
        // Time left when it starts, none when it ends.
        let calls = AtomicU64::new(0);
        let ran_out = within(
            || {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    5.0
                } else {
                    0.0
                }
            },
            &words,
            |by| due_by(by, async { Ok::<_, String>(1) }),
        )
        .await;
        assert_eq!(ran_out, Err(budget));
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_still_running_when_the_time_runs_out_is_stopped() {
        let words = Words::installation();
        let read = within(
            || 2.0,
            &words,
            |by| {
                due_by(by, async {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    Ok::<_, String>(1)
                })
            },
        )
        .await;
        assert_eq!(read, Err(time_budget_error(CONDITION_TIME_BUDGET_SECONDS)));
    }

    #[tokio::test(start_paused = true)]
    async fn the_store_is_given_the_callers_deadline_and_a_read_it_ended_there_is_late() {
        // The store's reads are due when the caller's are: what PostgreSQL's `statement_timeout`
        // is set from; or by an earlier deadline a caller around it gave its reads.
        let deadline = Instant::now() + Duration::from_secs(7);
        let given = due_by(deadline, async { Ok::<_, String>(read_time_left()) }).await;
        assert_eq!(given, Ok(Some(Duration::from_secs(7))));
        let around = reads_due_by(
            Instant::now() + Duration::from_secs(3),
            due_by(deadline, async { Ok::<_, String>(read_time_left()) }),
        );
        assert_eq!(around.await, Ok(Some(Duration::from_secs(3))));
        // Outside a read, none.
        assert_eq!(read_time_left(), None);
        // A failure names its class; a read the store ended at the deadline is late.
        let failed = due_by(deadline, async {
            Err::<i64, _>(store_failed(StoreError::Failed("gone".into())))
        });
        assert_eq!(failed.await, Err(Unread::Failed(STORE_FAILURE.into())));
        let ended = due_by(deadline, async {
            Err::<i64, _>(store_failed(StoreError::TimedOut))
        });
        assert_eq!(ended.await, Err(Unread::Late));
        // A check's read the store ended is the budget's error, not the encodings'.
        let words = Words::installation();
        let check = within(
            || 30.0,
            &words,
            |by| {
                due_by(by, async {
                    Err::<i64, _>(store_failed(StoreError::TimedOut))
                })
            },
        );
        assert_eq!(
            check.await,
            Err(time_budget_error(CONDITION_TIME_BUDGET_SECONDS))
        );
        // Still running at the deadline: the caller waits for the store to end it, then stops it.
        let started = Instant::now();
        let ran = Arc::new(AtomicU64::new(0));
        let running = due_by(started + Duration::from_secs(7), {
            let ran = ran.clone();
            async move {
                tokio::time::sleep(Duration::from_secs(60)).await;
                ran.fetch_add(1, Ordering::SeqCst);
                Ok::<i64, String>(1)
            }
        });
        assert_eq!(running.await, Err(Unread::Late));
        assert_eq!(started.elapsed(), Duration::from_secs(7) + STORE_GRACE);
        tokio::time::sleep(Duration::from_secs(120)).await;
        assert_eq!(ran.load(Ordering::SeqCst), 0, "stopped");
        // Answered past the deadline: late too.
        let started = Instant::now();
        let answered = due_by(started + Duration::from_secs(1), async {
            tokio::time::sleep(Duration::from_millis(1100)).await;
            Ok::<i64, String>(1)
        });
        assert_eq!(answered.await, Err(Unread::Late));
    }

    #[tokio::test(start_paused = true)]
    async fn a_caller_that_stops_waiting_leaves_the_read_to_the_stores_end_of_it() {
        // The caller gives up two seconds in (its request answered at the server's limit); the
        // read goes on to its deadline, five seconds in, where the store ends it.
        let started = Instant::now();
        let ended = Arc::new(Mutex::new(None));
        let read = due_by(started + Duration::from_secs(5), {
            let ended = ended.clone();
            async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                *ended.lock().unwrap() = Some(Instant::now());
                Err::<i64, _>(store_failed(StoreError::TimedOut))
            }
        });
        assert!(tokio::time::timeout(Duration::from_secs(2), read)
            .await
            .is_err());
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(
            *ended.lock().unwrap(),
            Some(started + Duration::from_secs(5))
        );
    }

    #[tokio::test]
    async fn a_stored_source_reads_as_its_case_wrote_it() {
        let source = StoredEncodings::from_case(&serde_json::json!({
            "version": 0, "encodings": []
        }))
        .unwrap();
        assert_eq!(source.version().await, Ok(0));
        assert!(source.load().await.unwrap().encodings.is_empty());
        let failing =
            StoredEncodings::from_case(&serde_json::json!({"unreadable": "ConnectionError"}))
                .unwrap();
        assert_eq!(failing.version().await, Err("ConnectionError".into()));
        assert!(failing.load().await.is_err());
        assert!(StoredEncodings::from_case(
            &serde_json::json!({"unreadable": "ConnectionError", "version": 1})
        )
        .is_err());
        for (stored, problem) in [
            (serde_json::json!([]), "must be an object"),
            (
                serde_json::json!({"version": 1}),
                "encodings must be a list",
            ),
            (
                serde_json::json!({"encodings": []}),
                "version must be a whole number",
            ),
            (
                serde_json::json!({"version": 1, "encodings": [["id"]]}),
                "each is [ID, canonical text]",
            ),
            (
                serde_json::json!({"version": 1, "encodings": [], "rows": []}),
                "rows: not something stored here",
            ),
        ] {
            let error = StoredEncodings::from_case(&stored).err().unwrap();
            assert!(error.contains(problem), "{error}");
        }
    }
}
