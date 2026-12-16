//! Typed Observation rows beside today's (`catalog._typed_source` and `_with_encodings`).
//!
//! For an installation with Observation encodings of a signal, a traces or logs listing or field
//! detail reads the signal's typed records too, under `UNION ALL` (rule 1 of the Observations
//! storage): the same columns, read through the typed relation. Without encodings of the signal,
//! or without an [`Encodings`] source, the read is today's alone (rule 2). The routes read the
//! source the server gives its telemetry ([`crate::store::telemetry::Telemetry::encodings`]).
//!
//! An answer is kept only when the encoding version read after it is the one it was read with; a
//! changed version reads again, up to three times, while the call's deadline leaves room. Encodings
//! that can't be read, a version that can't be read after the read, or one that keeps changing fail
//! the call with a retryable error.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use struct_ql::compile::backend::CompileRequest;
use struct_ql::compile::observation::ObservationCatalog;
use struct_ql::compile::raw::catalog_typed_branch;
use struct_ql::compile::spans::Span;
use struct_ql::compile::sql::{FieldResolver, Params as Compiled};
use struct_ql::contract::{Query, Signal};
use struct_ql::errors::Fail;
use struct_ql::interfaces::{EmptyCount, HistogramSource};
use struct_ql::parse::{print_filter, FilterNode, Value as Literal};
use struct_ql::scope::ReadScope;
use struct_ql::{Json, ParamValue, Parser, TextParser, Timestamp};
use tokio::time::Instant;

pub use super::super::encodings::Encodings;
use super::super::encodings::{load_due_by, version_due_by, Unread, ENCODINGS_UNAVAILABLE};
use super::{CatalogError, SINCE};

/// How long each read of the encodings may take (`ENCODINGS_SECONDS`).
const ENCODINGS_SECONDS: Duration = Duration::from_secs(5);
/// How many reads a listing makes while the encodings change (`ENCODING_ATTEMPTS`).
const ENCODING_ATTEMPTS: usize = 3;
/// The longest a listing's or detail's reads take, each part's read widening once
/// (`TYPED_READ_SECONDS`): a retry starts only while the deadline leaves room for it and its checks.
const TYPED_READ_SECONDS: Duration = Duration::from_secs(16);
/// Left before the deadline for the answer, or the error, to reach the caller.
const ENCODINGS_RESERVE: Duration = Duration::from_secs(2);

/// A typed branch's SQL and the parameters it adds, named apart by its prefix.
pub(super) type Branch = (String, Vec<(String, ParamValue)>);

/// The parser every typed branch's filter is read with.
fn parser() -> Arc<dyn Parser> {
    static PARSER: std::sync::OnceLock<Arc<dyn Parser>> = std::sync::OnceLock::new();
    PARSER.get_or_init(TextParser::shared).clone()
}

/// `_typed_source`: the typed Observation rows of `signal` from the lookback's start on (and of
/// `service`), projecting `columns` through the typed resolver; `None` without encodings of the
/// signal, so the read is today's alone. `prefix` names its parameters apart from another branch of
/// the same statement.
pub(super) fn typed_source(
    observations: Option<&ObservationCatalog>,
    scope: &ReadScope,
    signal: Signal,
    service: Option<&str>,
    columns: &dyn Fn(FieldResolver) -> Result<Vec<String>, Fail>,
    prefix: &str,
) -> Result<Option<Branch>, CatalogError> {
    let Some(observations) = observations else {
        return Ok(None);
    };
    // Typed records carry what the scope stamps them with: nothing, for one installation.
    let observations = observations.with_stamp(scope.stamp());
    let filter = service.map(|service| {
        print_filter(&FilterNode::Cmp {
            key: "service.name".into(),
            op: "=".into(),
            value: Literal::Str(service.to_string()),
            negated: false,
        })
    });
    let document = json!({"name": "catalog", "signal": signal.as_str(), "filter": filter});
    let query = Json::parse(&document.to_string())
        .map_err(|problem| CatalogError::NotBuilt(format!("the catalog's own query ({problem})")))
        .and_then(|json| {
            Query::from_json(&json).map_err(|error| {
                CatalogError::NotBuilt(format!("the catalog's own query ({error})"))
            })
        })?;
    // The typed side is bounded from the lookback's start in ClickHouse's own time, with no end,
    // as today's side is: the request's span is never read.
    let now = Timestamp::from_unix_micros(chrono::Utc::now().timestamp_micros())
        .ok_or_else(|| CatalogError::NotBuilt("this clock's time".into()))?;
    let span = Span::window(now, 3_600).ok_or_else(|| CatalogError::NotBuilt("a window".into()))?;
    let no_sets = |_: &str| Ok(Vec::new());
    let semijoins = std::collections::HashMap::new();
    let parser = parser();
    let request = CompileRequest {
        query: &query,
        span,
        named_sets: &no_sets,
        step: None,
        per_series: false,
        metric_type: None,
        histogram_source: HistogramSource::Explicit,
        empty_count: EmptyCount::Zero,
        semijoins: &semijoins,
        parser: parser.as_ref(),
        observations: Some(&observations),
        segments: &[],
        top: None,
    };
    let params = Compiled::with_prefix(prefix);
    let branch = catalog_typed_branch(
        &request,
        &params,
        vec![format!("Timestamp >= {SINCE}")],
        columns,
        false,
    )
    .map_err(|fail| match fail {
        Fail::Condition(error) => CatalogError::Condition(error),
        Fail::Refused(refusal) => CatalogError::NotBuilt(format!(
            "reading Observation records as the hosted API does ({refusal:?})"
        )),
        Fail::QueryFailed(text) => CatalogError::NotBuilt(text),
    })?;
    Ok(branch.map(|sql| (sql, params.into_values())))
}

/// `_with_encodings`: `read(observations)` over today's rows and, for an installation with
/// encodings of `signal`, its typed rows; today's alone without an encoding source. When the
/// encodings can't be read, the error names the data's `place` in the reader's words
/// ([`struct_ql::scope::Words::place`]).
pub(super) async fn with_encodings<T, F, Fut>(
    encodings: Option<&Arc<dyn Encodings>>,
    signal: Signal,
    deadline: Option<Instant>,
    place: &str,
    read: F,
) -> Result<T, CatalogError>
where
    F: Fn(Option<Arc<ObservationCatalog>>) -> Fut,
    Fut: Future<Output = Result<T, CatalogError>>,
{
    let Some(source) = encodings else {
        return read(None).await;
    };
    let budget = || match deadline {
        None => ENCODINGS_SECONDS,
        Some(deadline) => ENCODINGS_SECONDS.min(
            deadline
                .saturating_duration_since(Instant::now())
                .saturating_sub(ENCODINGS_RESERVE),
        ),
    };
    let unavailable = |problem: String| {
        tracing::warn!(%problem, "the Observation encodings are unavailable");
        CatalogError::Encodings(format!(
            "{ENCODINGS_UNAVAILABLE}the {place}'s Observation encodings couldn't be read; try again"
        ))
    };
    // Each read is due by the end of its own budget, in the store too.
    let unread = |unread: Unread| match unread {
        Unread::Failed(problem) => unavailable(problem),
        Unread::Late => unavailable("timed out".into()),
    };
    let load = || async {
        load_due_by(source, Instant::now() + budget())
            .await
            .map_err(unread)
    };
    let mut loaded = load().await?;
    for attempt in 0..ENCODING_ATTEMPTS {
        let of_signal = (!loaded.of(signal).is_empty()).then(|| loaded.clone());
        let result = read(of_signal).await?;
        let version = version_due_by(source, Instant::now() + budget())
            .await
            .map_err(unread)?;
        if version == loaded.version {
            return Ok(result);
        }
        let room = deadline.map(|deadline| {
            deadline
                .saturating_duration_since(Instant::now())
                .saturating_sub(ENCODINGS_RESERVE)
        });
        if attempt + 1 == ENCODING_ATTEMPTS
            || room.is_some_and(|room| room < TYPED_READ_SECONDS + 2 * ENCODINGS_SECONDS)
        {
            break;
        }
        loaded = load().await?;
    }
    Err(CatalogError::Encodings(format!(
        "{ENCODINGS_UNAVAILABLE}an Observation was published during every attempt of this read; try again"
    )))
}

/// `SELECT today` joined with the typed branch, and the branch's parameters.
pub(super) fn with_branch(
    today: String,
    branch: Option<Branch>,
) -> (String, Vec<(String, ParamValue)>) {
    match branch {
        None => (today, Vec::new()),
        Some((sql, params)) => (format!("{today} UNION ALL {sql}"), params),
    }
}
