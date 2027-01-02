use std::sync::Arc;

use struct_ql::compile::observation::{ObservationCatalog, SkippedEncoding};
use struct_ql::errors::Fail as QlFail;
use struct_ql::json::Json;
use struct_ql::monitor_presets::{monitor_condition_source, MonitorRow};
use struct_ql::{Parser, ReadRequest, Refusal};

use crate::caches::{Caches, IngestedAt, RollupCatalog};
use crate::host::Host;
use crate::model::Monitor;
use crate::monitor_check_retry::{is_capacity_refusal, CheckError};
use crate::reader::{ReadAnswer, ReadFailure, Reader, OUTSIDE_THE_BUDGET};
use crate::signals::{Level, Signals};
use crate::Bound;

/// A decoded source.
#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    Condition(Box<struct_ql::Monitor>),
    /// `ConditionSourceError`'s text: the check records `Monitor definition does not compile: ...`.
    DoesNotCompile(String),
    /// A decoding failure reported as `Class: text`, such as a type or value error in template
    /// parameters, source configuration or a threshold, or a missing preset key. This aborts the
    /// check without recording a definition error or writing any changes. The lease expires.
    Raised(String),
}

/// `monitor_condition_source(monitor)`: a condition decoded, or a template's form expanded into its
/// preset's condition.
pub fn condition_source(monitor: &Monitor) -> Source {
    let keys = monitor.group_keys();
    let row = MonitorRow {
        source_type: &monitor.source_type,
        source_config: &monitor.source_config,
        threshold: &monitor.threshold,
        evaluation_window_seconds: Some(monitor.evaluation_window_seconds),
        cadence_seconds: Some(monitor.cadence_seconds),
        group_by_keys: &keys,
    };
    match monitor_condition_source(row) {
        Ok(source) => Source::Condition(Box::new(source.document)),
        Err(e) => match &e.raised {
            Some(class) => Source::Raised(format!("{class}: {}", e.text())),
            None => Source::DoesNotCompile(e.text()),
        },
    }
}

/// What `decode_condition_source`'s text checks make of a decoded document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextChecks {
    Pass,
    /// `ConditionSourceError`'s text: the check records `Monitor definition does not compile: ...`.
    DoesNotCompile(String),
    /// A check this crate can't make: struct-ql's refusal, which the check fails with
    /// ([`unsupported_error`]).
    Unsupported(Refusal),
}

/// Validate the decoded condition with `struct_ql::validate::decode_problems` before any read.
/// Join diagnostics into a definition error. If the parser cannot decide, return a refusal.
/// `Evaluation::start` repeats these checks.
pub fn text_checks(doc: &struct_ql::Monitor, parser: &dyn Parser) -> TextChecks {
    match struct_ql::validate::decode_problems(doc, parser) {
        Ok(problems) if problems.is_empty() => TextChecks::Pass,
        Ok(problems) => TextChecks::DoesNotCompile(problems.join(" | ")),
        Err(QlFail::Refused(refusal)) => TextChecks::Unsupported(refusal),
        Err(QlFail::Condition(error)) => TextChecks::DoesNotCompile(error.text().to_string()),
        Err(QlFail::QueryFailed(text)) => TextChecks::DoesNotCompile(text),
    }
}

/// The feature a struct-ql refusal names, for engineers (`struct-ql: ...`); people read it as
/// [`unsupported_error`] words it.
pub fn not_ported(refusal: &Refusal) -> String {
    format!("struct-ql: {refusal}")
}

/// Prefix for unsupported checks. [`crate::monitor_cant_check::cant_check_cause`] assigns these
/// failures to Struct's on-call team.
pub const UNSUPPORTED: &str = "Struct can't check this monitor yet: ";

/// Prefix the unsupported feature with [`UNSUPPORTED`]. The monitor and its can't-check episode
/// show the error. The check advances its due point and runs again at its usual cadence.
pub fn unsupported_error(refusal: &Refusal) -> String {
    let what = match refusal {
        Refusal::Unsupported { feature } => format!(
            "it uses {}, which Struct doesn't support yet",
            without_remark(feature)
        ),
        Refusal::NoTree { what, text } => format!(
            "its {what} {} is one Struct can't read yet",
            struct_ql::pyfmt::str_repr(text)
        ),
        Refusal::Invalid { problem } => format!(
            "its check stopped on something Struct doesn't handle yet ({})",
            without_remark(problem)
        ),
        Refusal::Condition(error) => error.text().to_string(),
    };
    format!("{UNSUPPORTED}{what}")
}

/// Remove a trailing parenthetical diagnostic from the public refusal text.
fn without_remark(text: &str) -> &str {
    match text.strip_suffix(')').and_then(|t| t.rfind(" (")) {
        Some(end) => &text[..end],
        None => text,
    }
}

/// `is_each_new_row(source_config)`.
pub fn is_each_new_row(source_config: &Json) -> bool {
    struct_ql::monitor_conditions::is_each_new_row(source_config)
}

/// Build the rollup catalog from three struct-ql reads. Cache it per owner for 60 seconds on the
/// monotonic clock. On read failure, warn with the error and cache an empty catalog so checks use
/// raw rows. A capacity refusal falls back to raw rows for this check alone. Invalid catalog rows
/// abort the check. These reads run outside the condition budget ([`OUTSIDE_THE_BUDGET`]) with a
/// 30-second server limit and the client's own limits.
pub async fn condition_catalog<R: Reader, H: Host, G: Signals>(
    reader: &R,
    host: &Bound<'_, H>,
    signals: &G,
    caches: &Caches,
    owner_str: &str,
) -> Result<RollupCatalog, String> {
    let now = host.monotonic();
    if let Some(cached) = caches.rollup_catalog(owner_str, now) {
        return Ok(cached);
    }
    let mut answers: Vec<Vec<struct_ql::Row>> = Vec::with_capacity(4);
    let scope = read_scope(host, owner_str);
    let mut reads = struct_ql::rollups::catalog_reads_in(&scope);
    let cutovers_index = reads.len();
    reads.push(struct_ql::rollups::cutovers_read_in(&scope));
    for (index, (sql, settings)) in reads.into_iter().enumerate() {
        let request = ReadRequest {
            sql,
            parameters: Vec::new(),
            settings,
        };
        match reader.read(&request, OUTSIDE_THE_BUDGET).await {
            ReadAnswer::Rows(rows) => answers.push(rows),
            ReadAnswer::Failed(failure) => {
                if is_capacity_refusal(&CheckError {
                    text: failure.message.clone(),
                    class: failure.class,
                }) {
                    let whose = signals.words().whose(owner_str);
                    signals.log(
                        Level::Warning,
                        &format!(
                            "ClickHouse refused {whose} rollup catalog read for capacity; this condition \
                             reads raw rows, and the next one reads the catalog again"
                        ),
                    );
                    return Ok(Arc::new(Vec::new()));
                }
                if index == cutovers_index
                    && struct_ql::rollups::is_missing_table_error(&struct_ql::ReadError {
                        message: failure.message.clone(),
                        type_name: failure.type_name.clone(),
                    })
                {
                    answers.push(Vec::new());
                    continue;
                }
                signals.log_exception(
                    Level::Warning,
                    &format!(
                        "Could not read rollup overflow records, coverage or dimension changes{}; \
                         its conditions read raw rows for 60 s",
                        signals.words().prose(owner_str)
                    ),
                    &crate::signals::exception(&failure.type_name, &failure.message),
                );
                let empty: RollupCatalog = Arc::new(Vec::new());
                caches.put_rollup_catalog(owner_str, Arc::clone(&empty), now);
                return Ok(empty);
            }
        }
    }
    let (overflow, refreshes, changes, cutovers) = match answers.as_slice() {
        [a, b, c, d] => (a, b, c, d),
        _ => return Err("the rollup catalog's reads didn't all answer".into()),
    };
    let catalog = struct_ql::rollups::catalog_from_rows_with_cutovers(
        overflow, refreshes, changes, cutovers,
    )
    .map_err(|e| e.text().to_string())?;
    let catalog: RollupCatalog = Arc::new(catalog);
    caches.put_rollup_catalog(owner_str, Arc::clone(&catalog), now);
    Ok(catalog)
}

/// What a readiness check said.
#[derive(Clone, Debug, PartialEq)]
pub enum Readiness {
    Ready,
    /// The check's error: the hold's text (`INGESTED_AT_NOT_READY`).
    NotReady(String),
    /// ClickHouse refused the read for capacity: the check is held (the read's failure).
    Refused(ReadFailure),
}

mod readiness {
    use super::*;

    /// `ingested_at_not_ready(reader, now=...)`: whether each new row may read `IngestedAt` yet. The read
    /// and its answer are struct-ql's (`ingested_at_status_sql`, `ingested_at_from_rows_in`,
    /// `ingested_at_read_failed_in`), in `scope`'s database; the process cache is this crate's: ready is
    /// kept for good, not ready is read again after 60 s (`now`, the wall clock in seconds), one read at a
    /// time. Capacity refusals propagate without caching. The read precedes the condition budget
    /// ([`OUTSIDE_THE_BUDGET`]).
    pub async fn ingested_at_not_ready<R: Reader>(
        reader: &R,
        caches: &Caches,
        now: f64,
        scope: &struct_ql::scope::ReadScope,
    ) -> Readiness {
        let memo = || {
            caches
                .ingested_at
                .lock()
                .map(|m| m.clone())
                .unwrap_or_default()
        };
        if memo().ready {
            return Readiness::Ready;
        }
        let _one_at_a_time = caches.ingested_at_gate.acquire().await;
        let memo = memo();
        if memo.ready {
            return Readiness::Ready; // a read this one waited for found it ready
        }
        if let Some(checked) = memo.checked_at {
            if now - checked < struct_ql::monitor_conditions::INGESTED_AT_RECHECK_SECONDS {
                return Readiness::NotReady(memo.why);
            }
        }
        let request = ReadRequest {
            sql: struct_ql::monitor_conditions::ingested_at_status_sql(scope),
            parameters: Vec::new(),
            settings: Vec::new(),
        };
        let held = match reader.read(&request, OUTSIDE_THE_BUDGET).await {
            ReadAnswer::Failed(failure) => {
                if is_capacity_refusal(&CheckError {
                    text: failure.message.clone(),
                    class: failure.class.clone(),
                }) {
                    return Readiness::Refused(failure);
                }
                struct_ql::monitor_conditions::ingested_at_read_failed_in(scope, &failure.message)
            }
            ReadAnswer::Rows(rows) => {
                match struct_ql::monitor_conditions::ingested_at_from_rows_in(scope, &rows) {
                    None => {
                        if let Ok(mut m) = caches.ingested_at.lock() {
                            m.ready = true;
                        }
                        return Readiness::Ready;
                    }
                    Some(held) => held,
                }
            }
        };
        if let Ok(mut m) = caches.ingested_at.lock() {
            *m = IngestedAt {
                ready: false,
                checked_at: Some(now),
                why: held.clone(),
            };
        }
        Readiness::NotReady(held)
    }
}

/// Error class reported when loading encodings fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodingsUnavailable(pub String);

/// Reuse the owner's encoding catalog while its version matches. On each load, warn for every
/// encoding that typed rows cannot represent, including those skipped before a later read fails.
/// Cache hits produce no warnings. Eviction or a version change starts a new load.
pub async fn load_encodings<S: crate::store::MonitorStore, G: Signals>(
    store: &S,
    caches: &Caches,
    signals: &G,
    owner_str: &str,
) -> Result<Arc<ObservationCatalog>, EncodingsUnavailable> {
    let unavailable =
        |e: crate::store::StoreError| EncodingsUnavailable(store.driver_error_class(&e));
    let version = store.encoding_version().await.map_err(unavailable)?;
    if version == 0 {
        caches.encodings(owner_str, 0);
        return Ok(Arc::new(ObservationCatalog::empty()));
    }
    if let Some(cached) = caches.encodings(owner_str, version) {
        return Ok(cached);
    }
    let encodings = store.encodings().await.map_err(unavailable)?;
    let log = |skipped: &[SkippedEncoding]| {
        for encoding in skipped {
            signals.log(Level::Warning, &encoding.warning());
        }
    };
    let catalog = match ObservationCatalog::from_encodings(version, &encodings) {
        Ok((catalog, skipped)) => {
            log(&skipped);
            catalog
        }
        Err(error) => {
            log(&error.skipped);
            return Err(EncodingsUnavailable(error.class));
        }
    };
    let catalog = Arc::new(catalog);
    caches.put_encodings(owner_str, Arc::clone(&catalog));
    Ok(catalog)
}

/// The deadline this crate gives one condition check.
pub fn deadline<H: Host>(host: &H) -> crate::reader::Deadline {
    crate::reader::Deadline::start(host, crate::reader::CONDITION_TIME_BUDGET_SECONDS)
}
