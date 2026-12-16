//! One catalog per reader. A weak reference lets other requests join the three reads without
//! keeping them alive after the last waiting request has timed out or been cancelled.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::{BoxFuture, FutureExt, WeakShared};
use struct_ql::rollups::{catalog_from_rows, catalog_reads_in, RollupSpec};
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

struct Catalog {
    started: Instant,
    recheck: Instant,
    specs: Vec<RollupSpec>,
    result: &'static str,
    /// The two small views that can precede a refusal: capped dimensions and coverage ends.
    /// A changed or reordered prefix disqualifies reuse until all three reads succeed.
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

    async fn refresh(self, reader: Arc<dyn TelemetryReader>, previous: Option<Catalog>) {
        let catalog = read(reader.as_ref(), previous).await;
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        state.running = None;
        state.kept = catalog;
    }
}

/// None for a capacity refusal without reusable coverage. Never negative-cache that refusal.
async fn read(reader: &dyn TelemetryReader, previous: Option<Catalog>) -> Option<Catalog> {
    let started = Instant::now();
    let mut answers = Vec::new();
    for (sql, settings) in catalog_reads_in(reader.scope()) {
        let request = ReadRequest {
            sql,
            parameters: Vec::new(),
            settings,
        };
        // Never wait for room or retry an advisory read at the login's query cap.
        match room::advisory(reader.query(&request)).await {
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
                    return Some(previous);
                }
                tracing::warn!(error = %failure.logged, "the rollup catalog could not be read; queries read raw rows");
                return None;
            }
            Err(failure) => {
                tracing::warn!(error = %failure.logged, "the rollup catalog could not be read; queries read raw rows");
                return Some(Catalog::empty("read_error"));
            }
        }
    }
    let catalog = match catalog_from_rows(&answers[0], &answers[1], &answers[2]) {
        Ok(specs) if specs.is_empty() => Catalog::empty("empty"),
        Ok(specs) => {
            answers.truncate(2);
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
    Some(catalog)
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
