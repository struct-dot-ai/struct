//! A store that lets another actor in between a check's transactions: use
//! `after_query_after_commit` (run `after_query` before the first statement that follows the check's
//! n-th committed transaction that wrote) and a hold before a method (a check cancelled between two
//! fenced writers). It wraps any [`MonitorStore`]: the in-memory one and the PostgreSQL one replay the
//! same interleaves.

#![allow(dead_code)]

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use struct_monitors::model::{Firing, Monitor, Silence};
use struct_monitors::store::{
    CheckLifecycle, Committed, Fence, FinishCheck, GuardError, MonitorStore, Owed, PageRead,
    RowBatch, StoreError, StoreResult, WriteBackResult,
};
use struct_ql::anomaly::AnomalyBand;
use struct_ql::interfaces::RowCursor;
use struct_ql::json::Json;
use struct_ql::Timestamp;

/// Another actor's statements, run once.
pub type Effect<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// `inner`, with an effect after its n-th committed writing transaction and one before a method.
pub struct Interleaved<'a, S> {
    pub inner: &'a S,
    commits: AtomicUsize,
    after_commit: Mutex<Option<(usize, Effect<'a>)>>,
    before: Mutex<Option<(&'static str, Effect<'a>)>>,
    journal: Option<Arc<Mutex<Vec<String>>>>,
}

impl<'a, S: MonitorStore> Interleaved<'a, S> {
    pub fn new(inner: &'a S) -> Interleaved<'a, S> {
        Interleaved {
            inner,
            commits: AtomicUsize::new(0),
            after_commit: Mutex::new(None),
            before: Mutex::new(None),
            journal: None,
        }
    }

    /// Note each method the check calls in `journal`, in order, as it calls it (beside whatever
    /// else writes there: a test host's write slots).
    pub fn with_journal(mut self, journal: Arc<Mutex<Vec<String>>>) -> Interleaved<'a, S> {
        self.journal = Some(journal);
        self
    }

    fn note(&self, method: &'static str) {
        if let Some(journal) = &self.journal {
            journal.lock().unwrap().push(method.into());
        }
    }

    /// Run `effect` once the check's `n`-th committed transaction that wrote has returned, before
    /// the check goes on (`after_query_after_commit`).
    pub fn after_commit(self, n: usize, effect: Effect<'a>) -> Interleaved<'a, S> {
        *self.after_commit.lock().unwrap() = Some((n, effect));
        self
    }

    /// Run `effect` when the check first calls `method`, before it does.
    pub fn before(self, method: &'static str, effect: Effect<'a>) -> Interleaved<'a, S> {
        *self.before.lock().unwrap() = Some((method, effect));
        self
    }

    /// The committed writing transactions so far.
    pub fn commits(&self) -> usize {
        self.commits.load(Ordering::SeqCst)
    }

    async fn enter(&self, method: &'static str) {
        self.note(method);
        let due = {
            let mut before = self.before.lock().unwrap();
            match before.as_ref() {
                Some((m, _)) if *m == method => before.take().map(|(_, e)| e),
                _ => None,
            }
        };
        if let Some(effect) = due {
            effect.await;
        }
    }

    /// After a writer returned: count it when its transaction committed a write.
    async fn wrote(&self, committed: bool) {
        if !committed {
            return;
        }
        let n = self.commits.fetch_add(1, Ordering::SeqCst) + 1;
        let due = {
            let mut after = self.after_commit.lock().unwrap();
            match after.as_ref() {
                Some((at, _)) if *at == n => after.take().map(|(_, e)| e),
                _ => None,
            }
        };
        if let Some(effect) = due {
            effect.await;
        }
    }
}

impl<'a, S: MonitorStore> MonitorStore for Interleaved<'a, S> {
    type Guard = S::Guard;

    async fn check_lifecycle(&self) -> StoreResult<CheckLifecycle> {
        self.enter("check_lifecycle").await;
        self.inner.check_lifecycle().await
    }

    async fn page_pending(&self, firing_id: &str, budget_seconds: f64) -> StoreResult<PageRead> {
        self.enter("page_pending").await;
        self.inner.page_pending(firing_id, budget_seconds).await
    }

    async fn get_monitor(&self, monitor_id: &str) -> StoreResult<Option<Monitor>> {
        self.enter("get_monitor").await;
        self.inner.get_monitor(monitor_id).await
    }

    async fn active_silence(
        &self,
        monitor_id: &str,
        at: Timestamp,
    ) -> StoreResult<Option<Silence>> {
        self.enter("active_silence").await;
        self.inner.active_silence(monitor_id, at).await
    }

    async fn active_firing(&self, monitor_id: &str) -> StoreResult<Option<Firing>> {
        self.enter("active_firing").await;
        self.inner.active_firing(monitor_id).await
    }

    async fn active_firings(&self, monitor_id: &str) -> StoreResult<Vec<Firing>> {
        self.enter("active_firings").await;
        self.inner.active_firings(monitor_id).await
    }

    async fn active_firing_for_group(
        &self,
        monitor_id: &str,
        dimensions: &Json,
    ) -> StoreResult<Option<Firing>> {
        self.enter("active_firing_for_group").await;
        self.inner
            .active_firing_for_group(monitor_id, dimensions)
            .await
    }

    async fn open_no_data_range(&self, monitor_id: &str) -> StoreResult<Option<Firing>> {
        self.enter("open_no_data_range").await;
        self.inner.open_no_data_range(monitor_id).await
    }

    async fn open_unhealthy_episodes(&self, monitor_id: &str) -> StoreResult<Vec<Firing>> {
        self.enter("open_unhealthy_episodes").await;
        self.inner.open_unhealthy_episodes(monitor_id).await
    }

    async fn was_announced(&self, monitor_id: &str, firing_id: &str) -> StoreResult<bool> {
        self.enter("was_announced").await;
        self.inner.was_announced(monitor_id, firing_id).await
    }

    async fn closed_announced_unresolved(
        &self,
        monitor_id: &str,
        closed_after: Timestamp,
        closed_before: Timestamp,
        limit: usize,
    ) -> StoreResult<Vec<Firing>> {
        self.enter("closed_announced_unresolved").await;
        self.inner
            .closed_announced_unresolved(monitor_id, closed_after, closed_before, limit)
            .await
    }

    async fn encoding_version(&self) -> StoreResult<i64> {
        self.enter("encoding_version").await;
        self.inner.encoding_version().await
    }

    async fn write_guard(&self, monitor_id: &str, pipeline: &str) -> Result<S::Guard, GuardError> {
        self.enter("write_guard").await;
        self.inner.write_guard(monitor_id, pipeline).await
    }

    async fn release_write_guard(&self, guard: S::Guard) {
        self.note("release_write_guard");
        self.inner.release_write_guard(guard).await
    }

    async fn abandon_write_guard(&self, guard: S::Guard) {
        self.enter("abandon_write_guard").await;
        self.inner.abandon_write_guard(guard).await
    }

    async fn create_firing_with_monitor_state(
        &self,
        fence: &Fence,
        firing: &Firing,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
        owed: &Owed,
    ) -> StoreResult<Committed<Firing>> {
        self.enter("create_firing_with_monitor_state").await;
        let out = self
            .inner
            .create_firing_with_monitor_state(
                fence,
                firing,
                new_monitor_state,
                last_evaluated_at,
                owed,
            )
            .await;
        self.wrote(out.is_ok()).await;
        out
    }

    async fn close_firing_with_monitor_state(
        &self,
        fence: &Fence,
        firing_id: &str,
        terminal_state: &str,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
        ended_at: Timestamp,
        patch: Option<&Json>,
        owed: &Owed,
    ) -> StoreResult<Committed<Option<Firing>>> {
        self.enter("close_firing_with_monitor_state").await;
        let out = self
            .inner
            .close_firing_with_monitor_state(
                fence,
                firing_id,
                terminal_state,
                new_monitor_state,
                last_evaluated_at,
                ended_at,
                patch,
                owed,
            )
            .await;
        self.wrote(out.as_ref().is_ok_and(|c| c.value.is_some()))
            .await;
        out
    }

    async fn update_monitor_metadata_only(
        &self,
        fence: &Fence,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
    ) -> StoreResult<()> {
        self.enter("update_monitor_metadata_only").await;
        let out = self
            .inner
            .update_monitor_metadata_only(fence, new_monitor_state, last_evaluated_at)
            .await;
        self.wrote(out.is_ok()).await;
        out
    }

    async fn transition_pending_to_firing_atomic(
        &self,
        fence: &Fence,
        firing_id: &str,
        query_value: Option<f64>,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
        owed: &Owed,
    ) -> StoreResult<Committed<Option<Firing>>> {
        self.enter("transition_pending_to_firing_atomic").await;
        let out = self
            .inner
            .transition_pending_to_firing_atomic(
                fence,
                firing_id,
                query_value,
                new_monitor_state,
                last_evaluated_at,
                owed,
            )
            .await;
        self.wrote(out.as_ref().is_ok_and(|c| c.value.is_some()))
            .await;
        out
    }

    async fn create_firing_only(
        &self,
        fence: &Fence,
        firing: &Firing,
        owed: &Owed,
    ) -> StoreResult<Committed<Firing>> {
        self.enter("create_firing_only").await;
        let out = self.inner.create_firing_only(fence, firing, owed).await;
        self.wrote(out.is_ok()).await;
        out
    }

    async fn close_firing_only(
        &self,
        fence: &Fence,
        firing_id: &str,
        terminal_state: &str,
        ended_at: Timestamp,
        patch: Option<&Json>,
        owed: &Owed,
    ) -> StoreResult<Committed<Option<Firing>>> {
        self.enter("close_firing_only").await;
        let out = self
            .inner
            .close_firing_only(fence, firing_id, terminal_state, ended_at, patch, owed)
            .await;
        self.wrote(out.as_ref().is_ok_and(|c| c.value.is_some()))
            .await;
        out
    }

    async fn transition_pending_to_firing_only(
        &self,
        fence: &Fence,
        firing_id: &str,
        query_value: Option<f64>,
        now: Timestamp,
        owed: &Owed,
    ) -> StoreResult<Committed<Option<Firing>>> {
        self.enter("transition_pending_to_firing_only").await;
        let out = self
            .inner
            .transition_pending_to_firing_only(fence, firing_id, query_value, now, owed)
            .await;
        self.wrote(out.as_ref().is_ok_and(|c| c.value.is_some()))
            .await;
        out
    }

    async fn patch_open_firing_details(
        &self,
        fence: &Fence,
        firing_id: &str,
        patch: &Json,
        now: Timestamp,
    ) -> StoreResult<Option<Firing>> {
        self.enter("patch_open_firing_details").await;
        let out = self
            .inner
            .patch_open_firing_details(fence, firing_id, patch, now)
            .await;
        self.wrote(out.as_ref().is_ok_and(Option::is_some)).await;
        out
    }

    async fn patch_open_firing_details_with_monitor_state(
        &self,
        fence: &Fence,
        firing_id: &str,
        patch: &Json,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
    ) -> StoreResult<Option<Firing>> {
        self.enter("patch_open_firing_details_with_monitor_state")
            .await;
        let out = self
            .inner
            .patch_open_firing_details_with_monitor_state(
                fence,
                firing_id,
                patch,
                new_monitor_state,
                last_evaluated_at,
            )
            .await;
        self.wrote(out.as_ref().is_ok_and(Option::is_some)).await;
        out
    }

    async fn close_firing(
        &self,
        fence: &Fence,
        firing_id: &str,
        terminal_state: &str,
        ended_at: Timestamp,
        patch: Option<&Json>,
        owed: &Owed,
        wall_now: Timestamp,
    ) -> StoreResult<Committed<Option<Firing>>> {
        self.enter("close_firing").await;
        let out = self
            .inner
            .close_firing(
                fence,
                firing_id,
                terminal_state,
                ended_at,
                patch,
                owed,
                wall_now,
            )
            .await;
        self.wrote(out.as_ref().is_ok_and(|c| c.value.is_some()))
            .await;
        out
    }

    async fn mark_no_data_range_triggered(
        &self,
        fence: &Fence,
        firing_id: &str,
        key: &str,
        extra: &Json,
    ) -> StoreResult<()> {
        self.enter("mark_no_data_range_triggered").await;
        let out = self
            .inner
            .mark_no_data_range_triggered(fence, firing_id, key, extra)
            .await;
        // A closed or missing range rolls back without a write; the result doesn't say which, and
        // no recorded interleave lands on one.
        self.wrote(out.is_ok()).await;
        out
    }

    async fn record_failed_check(
        &self,
        fence: &Fence,
        error: &str,
        unhealthy_after: i64,
        episode: &Firing,
        check_id: &str,
        keep_check_ids: usize,
        owed: &Owed,
    ) -> StoreResult<Committed<Option<Firing>>> {
        self.enter("record_failed_check").await;
        let out = self
            .inner
            .record_failed_check(
                fence,
                error,
                unhealthy_after,
                episode,
                check_id,
                keep_check_ids,
                owed,
            )
            .await;
        self.wrote(out.is_ok()).await;
        out
    }

    async fn clear_failed_checks(&self, fence: &Fence) -> StoreResult<()> {
        self.enter("clear_failed_checks").await;
        let out = self.inner.clear_failed_checks(fence).await;
        self.wrote(out.is_ok()).await;
        out
    }

    async fn finish_check(
        &self,
        fence: &Fence,
        finish: &FinishCheck,
    ) -> StoreResult<WriteBackResult> {
        self.enter("finish_check").await;
        let out = self.inner.finish_check(fence, finish).await;
        self.wrote(out.as_ref().is_ok_and(|r| r.refusal.is_none()))
            .await;
        out
    }

    async fn release(&self, monitor_id: &str, token: &str) -> StoreResult<bool> {
        self.enter("release").await;
        let out = self.inner.release(monitor_id, token).await;
        self.wrote(out.is_ok()).await;
        out
    }

    fn driver_error_class(&self, error: &StoreError) -> String {
        self.inner.driver_error_class(error)
    }

    async fn encodings(&self) -> StoreResult<Vec<(String, String)>> {
        self.enter("encodings").await;
        self.inner.encodings().await
    }

    async fn anomaly_bands(
        &self,
        monitor_id: &str,
        version: &str,
    ) -> StoreResult<Vec<AnomalyBand>> {
        self.enter("anomaly_bands").await;
        self.inner.anomaly_bands(monitor_id, version).await
    }

    async fn row_cursor(&self, monitor_id: &str) -> StoreResult<Option<RowCursor>> {
        self.enter("row_cursor").await;
        self.inner.row_cursor(monitor_id).await
    }

    async fn save_row_batch(
        &self,
        fence: &Fence,
        cursor: Option<&RowCursor>,
        read_cursor: Option<&RowCursor>,
        firing: Option<&Firing>,
        owed: &Owed,
        wall_now: Timestamp,
    ) -> StoreResult<Committed<RowBatch>> {
        self.enter("save_row_batch").await;
        let out = self
            .inner
            .save_row_batch(fence, cursor, read_cursor, firing, owed, wall_now)
            .await;
        let wrote = (cursor.is_some() || firing.is_some())
            && out
                .as_ref()
                .is_ok_and(|c| matches!(c.value, RowBatch::Saved(_)));
        self.wrote(wrote).await;
        out
    }
}
