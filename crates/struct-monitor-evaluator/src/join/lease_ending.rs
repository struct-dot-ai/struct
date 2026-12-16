//! A successful final write-back ends the check's lease. A refused write leaves it unchanged.
//! Renewal and deadline tasks run concurrently with the check, so mark the lease ended
//! immediately, even if the write guard still needs to commit or a handover is pending.
//! All other operations pass through to the inner store.

use struct_monitors::model::{Firing, Monitor, Silence};
use struct_monitors::store::{
    CheckLifecycle, Committed, Fence, FinishCheck, GuardError, Owed, PageRead, RowBatch,
    StoreError, StoreResult, WriteBackResult,
};
use struct_monitors::MonitorStore;
use struct_ql::anomaly::AnomalyBand;
use struct_ql::interfaces::RowCursor;
use struct_ql::json::Json;
use struct_ql::Timestamp;

use crate::check::LeaseHandle;

/// A check's store, ending the check's lease when its last write-back goes through.
pub struct LeaseEnding<'a, S> {
    inner: &'a S,
    lease: LeaseHandle,
}

impl<'a, S: MonitorStore> LeaseEnding<'a, S> {
    pub fn new(inner: &'a S, lease: LeaseHandle) -> LeaseEnding<'a, S> {
        LeaseEnding { inner, lease }
    }
}

impl<S: MonitorStore> MonitorStore for LeaseEnding<'_, S> {
    type Guard = S::Guard;

    async fn check_lifecycle(&self) -> StoreResult<CheckLifecycle> {
        self.inner.check_lifecycle().await
    }

    async fn get_monitor(&self, monitor_id: &str) -> StoreResult<Option<Monitor>> {
        self.inner.get_monitor(monitor_id).await
    }

    async fn active_silence(
        &self,
        monitor_id: &str,
        at: Timestamp,
    ) -> StoreResult<Option<Silence>> {
        self.inner.active_silence(monitor_id, at).await
    }

    async fn active_firing(&self, monitor_id: &str) -> StoreResult<Option<Firing>> {
        self.inner.active_firing(monitor_id).await
    }

    async fn active_firings(&self, monitor_id: &str) -> StoreResult<Vec<Firing>> {
        self.inner.active_firings(monitor_id).await
    }

    async fn active_firing_for_group(
        &self,
        monitor_id: &str,
        dimensions: &Json,
    ) -> StoreResult<Option<Firing>> {
        self.inner
            .active_firing_for_group(monitor_id, dimensions)
            .await
    }

    async fn open_no_data_range(&self, monitor_id: &str) -> StoreResult<Option<Firing>> {
        self.inner.open_no_data_range(monitor_id).await
    }

    async fn open_unhealthy_episodes(&self, monitor_id: &str) -> StoreResult<Vec<Firing>> {
        self.inner.open_unhealthy_episodes(monitor_id).await
    }

    async fn was_announced(&self, monitor_id: &str, firing_id: &str) -> StoreResult<bool> {
        self.inner.was_announced(monitor_id, firing_id).await
    }

    async fn closed_announced_unresolved(
        &self,
        monitor_id: &str,
        closed_after: Timestamp,
        closed_before: Timestamp,
        limit: usize,
    ) -> StoreResult<Vec<Firing>> {
        self.inner
            .closed_announced_unresolved(monitor_id, closed_after, closed_before, limit)
            .await
    }

    async fn encoding_version(&self) -> StoreResult<i64> {
        self.inner.encoding_version().await
    }

    async fn write_guard(&self, monitor_id: &str, pipeline: &str) -> Result<S::Guard, GuardError> {
        self.inner.write_guard(monitor_id, pipeline).await
    }

    async fn release_write_guard(&self, guard: S::Guard) {
        self.inner.release_write_guard(guard).await
    }

    async fn abandon_write_guard(&self, guard: S::Guard) {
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
        self.inner
            .create_firing_with_monitor_state(
                fence,
                firing,
                new_monitor_state,
                last_evaluated_at,
                owed,
            )
            .await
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
        self.inner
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
            .await
    }

    async fn update_monitor_metadata_only(
        &self,
        fence: &Fence,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
    ) -> StoreResult<()> {
        self.inner
            .update_monitor_metadata_only(fence, new_monitor_state, last_evaluated_at)
            .await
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
        self.inner
            .transition_pending_to_firing_atomic(
                fence,
                firing_id,
                query_value,
                new_monitor_state,
                last_evaluated_at,
                owed,
            )
            .await
    }

    async fn create_firing_only(
        &self,
        fence: &Fence,
        firing: &Firing,
        owed: &Owed,
    ) -> StoreResult<Committed<Firing>> {
        self.inner.create_firing_only(fence, firing, owed).await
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
        self.inner
            .close_firing_only(fence, firing_id, terminal_state, ended_at, patch, owed)
            .await
    }

    async fn transition_pending_to_firing_only(
        &self,
        fence: &Fence,
        firing_id: &str,
        query_value: Option<f64>,
        now: Timestamp,
        owed: &Owed,
    ) -> StoreResult<Committed<Option<Firing>>> {
        self.inner
            .transition_pending_to_firing_only(fence, firing_id, query_value, now, owed)
            .await
    }

    async fn patch_open_firing_details(
        &self,
        fence: &Fence,
        firing_id: &str,
        patch: &Json,
        now: Timestamp,
    ) -> StoreResult<Option<Firing>> {
        self.inner
            .patch_open_firing_details(fence, firing_id, patch, now)
            .await
    }

    async fn patch_open_firing_details_with_monitor_state(
        &self,
        fence: &Fence,
        firing_id: &str,
        patch: &Json,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
    ) -> StoreResult<Option<Firing>> {
        self.inner
            .patch_open_firing_details_with_monitor_state(
                fence,
                firing_id,
                patch,
                new_monitor_state,
                last_evaluated_at,
            )
            .await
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
        self.inner
            .close_firing(
                fence,
                firing_id,
                terminal_state,
                ended_at,
                patch,
                owed,
                wall_now,
            )
            .await
    }

    async fn mark_no_data_range_triggered(
        &self,
        fence: &Fence,
        firing_id: &str,
        key: &str,
        extra: &Json,
    ) -> StoreResult<()> {
        self.inner
            .mark_no_data_range_triggered(fence, firing_id, key, extra)
            .await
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
        self.inner
            .record_failed_check(
                fence,
                error,
                unhealthy_after,
                episode,
                check_id,
                keep_check_ids,
                owed,
            )
            .await
    }

    async fn clear_failed_checks(&self, fence: &Fence) -> StoreResult<()> {
        self.inner.clear_failed_checks(fence).await
    }

    async fn finish_check(
        &self,
        fence: &Fence,
        finish: &FinishCheck,
    ) -> StoreResult<WriteBackResult> {
        let result = self.inner.finish_check(fence, finish).await;
        if let Ok(written) = &result {
            if written.refusal.is_none() {
                self.lease.end();
            }
        }
        result
    }

    async fn release(&self, monitor_id: &str, token: &str) -> StoreResult<bool> {
        self.inner.release(monitor_id, token).await
    }

    async fn page_pending(&self, firing_id: &str, budget_seconds: f64) -> StoreResult<PageRead> {
        self.inner.page_pending(firing_id, budget_seconds).await
    }

    fn driver_error_class(&self, error: &StoreError) -> String {
        self.inner.driver_error_class(error)
    }

    async fn encodings(&self) -> StoreResult<Vec<(String, String)>> {
        self.inner.encodings().await
    }

    async fn anomaly_bands(
        &self,
        monitor_id: &str,
        version: &str,
    ) -> StoreResult<Vec<AnomalyBand>> {
        self.inner.anomaly_bands(monitor_id, version).await
    }

    async fn row_cursor(&self, monitor_id: &str) -> StoreResult<Option<RowCursor>> {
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
        self.inner
            .save_row_batch(fence, cursor, read_cursor, firing, owed, wall_now)
            .await
    }
}
