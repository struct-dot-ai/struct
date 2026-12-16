//! Rollup decisions on the existing request log line. The catalog is advisory even for queries
//! that always read raw rows, so count the planner's choices separately from cache lookups.
//! Only fixed labels and numbers: a plan's reason can contain a field name or a search string.

use std::cell::Cell;
use std::future::Future;

use struct_ql::compile::runner::PlannedRead;
use struct_ql::rollups::{CANT_SERVE, RAW};

#[derive(Clone, Copy, Default)]
pub(crate) struct RollupLog {
    pub catalog: Option<&'static str>,
    pub catalog_result: Option<&'static str>,
    pub catalog_age_ms: Option<u64>,
    pub hits: Option<usize>,
    pub misses: Option<usize>,
    pub raw_edges: Option<usize>,
    pub miss_reason: Option<&'static str>,
}

tokio::task_local! {
    static LOG: Cell<RollupLog>;
}

/// Collect even when the request ends at its deadline. Outside the router logging is a no-op.
pub(crate) async fn collect<F: Future>(run: F) -> (F::Output, RollupLog) {
    LOG.scope(Cell::default(), async { (run.await, LOG.with(Cell::get)) })
        .await
}

fn combine(old: Option<&'static str>, new: &'static str) -> &'static str {
    if old.is_some_and(|old| old != new) {
        "multiple"
    } else {
        new
    }
}

pub(super) fn catalog(action: &'static str, result: &'static str, reused_age_ms: Option<u64>) {
    let _ = LOG.try_with(|cell| {
        let mut log = cell.get();
        log.catalog = Some(combine(log.catalog, action));
        log.catalog_result = Some(combine(log.catalog_result, result));
        log.catalog_age_ms = log.catalog_age_ms.max(reused_age_ms);
        cell.set(log);
    });
}

fn miss_reason(reason: &str) -> &'static str {
    if reason.starts_with("no rollup holds ") {
        "no_rollup"
    } else if reason.starts_with("no whole ") {
        "window"
    } else if reason.contains(CANT_SERVE) {
        "ineligible"
    } else if reason.starts_with("planned ") || reason.starts_with("the planner ") {
        "planner"
    } else {
        "raw_only"
    }
}

pub(super) fn plans(planned: &[PlannedRead]) {
    let _ = LOG.try_with(|cell| {
        let mut log = cell.get();
        let (mut hits, mut edges) = (0, 0);
        for read in planned {
            if read.plan.source == RAW {
                let reason = miss_reason(read.plan.reason.as_deref().unwrap_or_default());
                log.miss_reason = Some(combine(log.miss_reason, reason));
            } else {
                hits += 1;
                edges += read.segments.iter().filter(|s| s.source == RAW).count();
            }
        }
        log.hits = Some(hits);
        log.misses = Some(planned.len() - hits);
        log.raw_edges = Some(edges);
        cell.set(log);
    });
}
