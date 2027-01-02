//! One catalog per reader. A weak reference lets other requests join the three reads without
//! keeping them alive after the last waiting request has timed out or been cancelled.
//!
//! A dashboard viewer's read ([`RollupCache::get_within`]) joins no other request's reads, and none
//! joins its own: a kept catalog before its recheck answers it with no read; otherwise it sends the
//! three itself, each under its read budget and within its call, as the hosted service reads a cold
//! catalog for such a read (`ReadBudget.reader`). Like a refresh, it takes the kept catalog out
//! while it reads: a whole read is kept for every request after it, and a read its budget stops
//! keeps nothing, so the next request reads the catalog again.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::{BoxFuture, FutureExt, WeakShared};
use struct_ql::errors::Refusal;
use struct_ql::limits::{budget_stop, deadline_settings, BudgetLimit, ReadBudget};
use struct_ql::rollups::{
    catalog_from_rows_with_cutovers, catalog_reads_in, cutovers_read_in, is_missing_table_error,
    RollupSpec,
};
use struct_ql::{ReadRequest, Row};
use tokio::time::Instant;

use super::{rollup_log, room, TelemetryReader};

/// The overflow detector allows time for this bound before it collapses a dimension.
/// Count from the first read. Neither a slow read nor a refusal may move this deadline.
const KEPT: Duration = Duration::from_secs(60);
/// On demand, recheck positive coverage early. Leave room for transient refusals and limit
/// probes while the old answer can still be used. No timers or reads when there is no traffic.
const RECHECK: Duration = Duration::from_secs(50);
const BUSY_PAUSE: Duration = Duration::from_secs(2);

/// Why a dashboard viewer's read has no catalog ([`RollupCache::get_within`]): its budget stopped one
/// of the three reads, which is the read's own stop, or a failure's code can't be read as the hosted
/// service reads it.
pub(super) enum CatalogStop {
    Budget(BudgetLimit),
    Unreadable(Refusal),
}

struct Catalog {
    started: Instant,
    recheck: Instant,
    specs: Vec<RollupSpec>,
    result: &'static str,
    /// The required catalog views that can precede a refusal: capped dimensions, refreshes and
    /// dimension changes. A changed or reordered prefix disqualifies reuse until all reads succeed.
    prefix: Vec<Vec<Row>>,
}

impl Catalog {
    fn empty(result: &'static str) -> Self {
        let started = Instant::now();
        Self {
            started,
            recheck: started + KEPT,
            specs: Vec::new(),
            result,
            prefix: Vec::new(),
        }
    }

    fn expires(&self) -> Instant {
        self.started + KEPT
    }

    fn answer(&self, action: &'static str) -> Vec<RollupSpec> {
        // A joined caller can resume later than the request that completed the refresh.
        let now = Instant::now();
        if now >= self.expires() {
            rollup_log::catalog(action, "expired", None);
            return Vec::new();
        }
        // Measure at handoff, from the original read. Neither the failed recheck nor the
        // time the query takes after this lookup should affect the reported age.
        let reused_age_ms =
            (self.result == "reused").then(|| (now - self.started).as_millis() as u64);
        rollup_log::catalog(action, self.result, reused_age_ms);
        self.specs.clone()
    }
}

/// The shared future publishes to the cache. A late waiter must see any intervening
/// invalidation, so it never holds onto a completed refresh's copy of the catalog.
type Refresh = BoxFuture<'static, ()>;

#[derive(Default)]
struct State {
    kept: Option<Catalog>,
    running: Option<WeakShared<Refresh>>,
}

#[derive(Default, Clone)]
pub(super) struct RollupCache(Arc<Mutex<State>>);

impl RollupCache {
    pub(super) async fn get(&self, reader: &Arc<dyn TelemetryReader>) -> Vec<RollupSpec> {
        let (action, running) = {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(kept) = state.kept.as_ref().filter(|k| Instant::now() < k.recheck) {
                return kept.answer("hit");
            }
            if let Some(running) = state.running.as_ref().and_then(WeakShared::upgrade) {
                ("joined", running)
            } else {
                // Only this refresh can republish the old answer. If cancelled partway through,
                // it can't leave coverage behind that one of its reads may have invalidated.
                let previous = state.kept.take();
                let running = self
                    .clone()
                    .refresh(reader.clone(), previous)
                    .boxed()
                    .shared();
                state.running = running.downgrade();
                ("miss", running)
            }
        };
        running.await;
        let state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match &state.kept {
            Some(catalog) => catalog.answer(action),
            None => {
                rollup_log::catalog(action, "busy", None);
                Vec::new()
            }
        }
    }

    /// A dashboard viewer's read of the catalog, under `budget` and within `deadline`, the end of
    /// its call: the kept catalog before its recheck, with no read; otherwise its own three reads
    /// ([`read`]), which no other request joins. Like a refresh, it takes the kept catalog out while
    /// it reads and puts back only what it read: a capacity refusal can reuse verified coverage as a
    /// refresh's can, and a stop at the budget, or a failure whose code can't be read, keeps nothing.
    pub(super) async fn get_within(
        &self,
        reader: &dyn TelemetryReader,
        budget: &ReadBudget,
        deadline: Instant,
    ) -> Result<Vec<RollupSpec>, CatalogStop> {
        let previous = {
            let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(kept) = state.kept.as_ref().filter(|k| Instant::now() < k.recheck) {
                return Ok(kept.answer("hit"));
            }
            state.kept.take()
        };
        match read(reader, previous, Some((budget, deadline))).await {
            Ok(Some(catalog)) => {
                let answer = catalog.answer("miss");
                self.0.lock().unwrap_or_else(|e| e.into_inner()).kept = Some(catalog);
                Ok(answer)
            }
            Ok(None) => {
                rollup_log::catalog("miss", "busy", None);
                Ok(Vec::new())
            }
            Err(stop) => {
                rollup_log::catalog("miss", "stopped", None);
                Err(stop)
            }
        }
    }

    async fn refresh(self, reader: Arc<dyn TelemetryReader>, previous: Option<Catalog>) {
        // Only a read under a budget stops at one.
        let catalog = read(reader.as_ref(), previous, None).await.unwrap_or(None);
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.running = None;
        state.kept = catalog;
    }
}

/// The three required reads plus optional `ingested_at_cutovers`, each with its own limits; for a
/// dashboard viewer's read, `within` its budget and the end of its call: each then carries the
/// budget's limits, its rows too (a statement read for no one query keeps them,
/// `ReadBudget.query_settings`), its time cut to what is left of the call, and is bounded by that
/// end (`ReadBudget.reader`); one with less than a second left isn't sent. A read the budget's
/// time or rows stopped, or the call's end, is `Err`, as is a failure whose code can't be read.
/// None for a capacity refusal without reusable coverage. Never negative-cache that refusal.
async fn read(
    reader: &dyn TelemetryReader,
    previous: Option<Catalog>,
    within: Option<(&ReadBudget, Instant)>,
) -> Result<Option<Catalog>, CatalogStop> {
    let started = Instant::now();
    let mut reads = catalog_reads_in(reader.scope());
    let cutovers_index = reads.len();
    reads.push(cutovers_read_in(reader.scope()));
    let mut answers = Vec::new();
    for (index, (sql, settings)) in reads.into_iter().enumerate() {
        let settings = match within {
            None => settings,
            Some((budget, deadline)) => {
                let left = deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs_f64();
                deadline_settings(
                    &budget.query_settings(&settings, None),
                    left,
                    budget.call_seconds,
                )
                .map_err(|_| CatalogStop::Budget(BudgetLimit::Time))?
            }
        };
        let request = ReadRequest {
            sql,
            parameters: Vec::new(),
            settings,
        };
        // Never wait for room or retry an advisory read at the login's query cap.
        let answer = room::advisory(reader.query(&request));
        let answer = match within {
            None => answer.await,
            Some((_, deadline)) => tokio::time::timeout_at(deadline, answer)
                .await
                .map_err(|_| CatalogStop::Budget(BudgetLimit::Time))?,
        };
        if let (Some(_), Err(failure)) = (within, &answer) {
            // Raised directly, as the hosted catalog read raises it: no query run sent it.
            if let Some(limit) =
                budget_stop(&failure.error, None).map_err(CatalogStop::Unreadable)?
            {
                return Err(CatalogStop::Budget(limit));
            }
        }
        match answer {
            Ok(rows) => answers.push(rows),
            Err(failure) if failure.busy => {
                let now = Instant::now();
                if let Some(mut previous) = previous.filter(|c| {
                    now < c.expires() && !c.specs.is_empty() && c.prefix.starts_with(&answers)
                }) {
                    // The planner still sees the exact original coverage ends, overflow exclusions
                    // and source cutovers. Never extend coverage to the current time.
                    previous.recheck = (now + BUSY_PAUSE).min(previous.expires());
                    previous.result = "reused";
                    return Ok(Some(previous));
                }
                tracing::warn!(error = %failure.logged, "the rollup catalog could not be read; queries read raw rows");
                return Ok(None);
            }
            Err(failure) if index == cutovers_index && is_missing_table_error(&failure.error) => {
                tracing::info!("ingested_at_cutovers is absent; late-row probe is off");
                answers.push(Vec::new());
            }
            Err(failure) => {
                tracing::warn!(error = %failure.logged, "the rollup catalog could not be read; queries read raw rows");
                return Ok(Some(Catalog::empty("read_error")));
            }
        }
    }
    let built = catalog_from_rows_with_cutovers(&answers[0], &answers[1], &answers[2], &answers[3]);
    let catalog = match built {
        Ok(specs) if specs.is_empty() => Catalog::empty("empty"),
        Ok(specs) => {
            answers.truncate(cutovers_index);
            Catalog {
                started,
                recheck: started + RECHECK,
                specs,
                result: "available",
                prefix: answers,
            }
        }
        Err(_) => {
            tracing::warn!("the rollup catalog could not be built; queries read raw rows");
            Catalog::empty("invalid")
        }
    };
    Ok(Some(catalog))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn the_request_reports_only_the_oldest_age_at_reuse() {
        let coverage = |result| Catalog {
            specs: struct_ql::rollups::rollups(),
            ..Catalog::empty(result)
        };
        let older = coverage("reused");
        tokio::time::advance(Duration::from_secs(5)).await;
        let newer = coverage("reused");
        tokio::time::advance(Duration::from_millis(54_999)).await;

        let (_, log) = rollup_log::collect(async {
            newer.answer("miss");
            older.answer("joined");
            newer.answer("hit");
            coverage("available").answer("miss");
            // Finishing the request after hard expiry must not age the measurement.
            tokio::time::advance(Duration::from_millis(1)).await;
        })
        .await;
        assert_eq!(log.catalog_result, Some("multiple"));
        assert_eq!(log.catalog_age_ms, Some(59_999));

        let (expired, log) = rollup_log::collect(async { older.answer("joined") }).await;
        assert!(expired.is_empty());
        assert_eq!(log.catalog_result, Some("expired"));
        assert_eq!(log.catalog_age_ms, None);
    }
}
