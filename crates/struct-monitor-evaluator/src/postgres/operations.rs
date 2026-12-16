/// `delete_older_than`'s `keep_closed_within`: ledger rows of firings closed this recently stay.
const KEEP_CLOSED_WITHIN_SECONDS: i64 = 48 * 3600;

impl<C: ControlSource> PgControl<C> {
    fn meter(&self, pool: &'static str) -> exec::Meter {
        exec::Meter {
            load: self.load.clone(),
            pool,
        }
    }

    pub fn pipeline(&self) -> &str {
        self.binder.pipeline()
    }

    /// The work pool: the store's.
    fn work(&self) -> &PgPool {
        self.store.pool()
    }

    /// Run `statements` in one transaction on the control pool.
    async fn control(&self, statements: &[Bound], end: End) -> RepoResult<Vec<Ran>> {
        exec::transaction_metered(&self.control, statements, end, &self.meter("control"))
            .await
            .map_err(failed_with)
    }

    /// One statement alone on the control pool, committed.
    async fn control_one(&self, statement: Result<Bound, String>) -> RepoResult<Ran> {
        let statement = statement.map_err(RepoError::Failed)?;
        let mut results = self
            .control(std::slice::from_ref(&statement), End::Commit)
            .await?;
        Ok(results.pop().unwrap_or_default())
    }

    /// One statement alone on the work pool.
    async fn work_one(&self, statement: Result<Bound, String>, end: End) -> Result<Ran, String> {
        let statement = statement?;
        let mut results = exec::transaction_metered(
            self.work(),
            std::slice::from_ref(&statement),
            end,
            &self.meter("work"),
        )
        .await
        .map_err(|error| describe(&error))?;
        Ok(results.pop().unwrap_or_default())
    }
}

/// A failed statement as the store describes one: `"<class> (<SQLSTATE>): <message>"`, led by the
/// class Python's stack (SQLAlchemy over psycopg) raises for the same failure, or `"<class>: <text>"`
/// for a failure PostgreSQL didn't answer (struct-monitors-postgres' `errors.rs`).
pub fn describe(error: &sqlx::Error) -> String {
    match error {
        sqlx::Error::Database(e) => match e.code() {
            Some(code) => format!("{} ({code}): {}", psycopg_class(&code), e.message()),
            None => format!("DatabaseError: {}", e.message()),
        },
        other => {
            let class = match other {
                sqlx::Error::PoolTimedOut => "TimeoutError",
                sqlx::Error::Io(_)
                | sqlx::Error::Tls(_)
                | sqlx::Error::Protocol(_)
                | sqlx::Error::PoolClosed
                | sqlx::Error::WorkerCrashed => "OperationalError",
                sqlx::Error::ColumnDecode { .. } | sqlx::Error::Decode(_) => "DataError",
                sqlx::Error::Configuration(_)
                | sqlx::Error::ColumnNotFound(_)
                | sqlx::Error::ColumnIndexOutOfBounds { .. }
                | sqlx::Error::TypeNotFound { .. } => "ProgrammingError",
                _ => "DatabaseError",
            };
            format!("{class}: {other}")
        }
    }
}

fn failed_with(error: sqlx::Error) -> RepoError {
    RepoError::Failed(describe(&error))
}

/// A column the statement may not have (a polled form's `poll_overdue`, `held_polls`).
fn optional_column<'r, T>(row: &'r PgRow, column: &str) -> Result<Option<T>, sqlx::Error>
where
    T: Decode<'r, Postgres> + Type<Postgres>,
{
    match row.try_get::<T, _>(column) {
        Ok(value) => Ok(Some(value)),
        Err(sqlx::Error::ColumnNotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// `_claim_round_from_rows`: the claimed rows oldest due first, a lease that ran out with its check
/// unfinished (the previous owner and claim time both still set), the summary row's held points
/// (oldest first), and its live-lease count only when a real claim counted it under the lock.
pub fn claim_round_from_rows(
    rows: &[PgRow],
    counted_under_lock: bool,
) -> Result<ClaimRound, sqlx::Error> {
    let mut claimed = Vec::new();
    let mut summary = None;
    for row in rows {
        let kind: String = row.try_get("kind")?;
        if kind == "summary" {
            summary = Some(row);
            continue;
        }
        let prev_owner: Option<String> = row.try_get("prev_owner")?;
        let prev_claimed_at: Option<Wall> = row.try_get("prev_claimed_at")?;
        claimed.push(ClaimedCheck {
            monitor_id: row.try_get("id")?,
            due_at: row.try_get("next_eval_at")?,
            retry_eval_at: row.try_get("retry_eval_at")?,
            lease_token: row.try_get("lease_token")?,
            lease_until: row.try_get("lease_until")?,
            attempts: row.try_get("attempts")?,
            lease_expired: prev_owner.is_some() && prev_claimed_at.is_some(),
            cadence_seconds: row.try_get("cadence_seconds")?,
            last_evaluated_at: row.try_get("last_evaluated_at")?,
            poll_overdue: optional_column::<Option<bool>>(row, "poll_overdue")?
                .flatten()
                .unwrap_or(false),
        });
    }
    claimed.sort_by(|a, b| {
        a.due_at
            .cmp(&b.due_at)
            .then_with(|| a.monitor_id.cmp(&b.monitor_id))
    });
    let Some(summary) = summary else {
        // The summary branch always returns a row.
        return Ok(ClaimRound {
            claimed,
            next_due_at: None,
            held: Vec::new(),
            held_count: 0,
            on_evaluator: true,
            db_now: None,
            live_leases: None,
        });
    };
    let held_ids: Vec<String> = summary
        .try_get::<Option<Vec<String>>, _>("held_ids")?
        .unwrap_or_default();
    let held_dues: Vec<Wall> = summary
        .try_get::<Option<Vec<Wall>>, _>("held_dues")?
        .unwrap_or_default();
    // `held_polls or [False] * len(held_ids)`.
    let held_polls: Vec<bool> =
        match optional_column::<Option<Vec<Option<bool>>>>(summary, "held_polls")?.flatten() {
            Some(polls) if !polls.is_empty() => polls
                .into_iter()
                .map(|poll| poll.unwrap_or(false))
                .collect(),
            _ => vec![false; held_ids.len()],
        };
    let mut held: Vec<HeldPoint> = held_ids
        .into_iter()
        .zip(held_dues)
        .zip(held_polls)
        .map(|((monitor_id, due_at), waits_for_poll)| HeldPoint {
            monitor_id,
            due_at,
            waits_for_poll,
        })
        .collect();
    held.sort_by(|a, b| {
        a.due_at
            .cmp(&b.due_at)
            .then_with(|| a.monitor_id.cmp(&b.monitor_id))
    });
    let live_leases: Option<i32> = summary.try_get("live_leases")?;
    Ok(ClaimRound {
        claimed,
        next_due_at: summary.try_get("next_due_at")?,
        held,
        held_count: summary
            .try_get::<Option<i64>, _>("held_count")?
            .unwrap_or(0),
        on_evaluator: summary
            .try_get::<Option<i32>, _>("on_evaluator")?
            .unwrap_or(0)
            != 0,
        db_now: summary.try_get("db_now")?,
        live_leases: if counted_under_lock {
            live_leases.map(i64::from)
        } else {
            None
        },
    })
}

/// The renewal's answer: the new `lease_until` per token renewed.
fn renewed(rows: &[PgRow]) -> Result<HashMap<LeaseToken, Wall>, sqlx::Error> {
    rows.iter()
        .map(|row| Ok((row.try_get("lease_token")?, row.try_get("lease_until")?)))
        .collect()
}

/// `claim_deliveries`' rows, oldest first: `RETURNING` has no order. A previous owner still on the
/// row means its last attempt's lease ran out before it recorded an outcome.
pub fn claimed_deliveries(rows: &[PgRow]) -> Result<Vec<ClaimedDelivery>, sqlx::Error> {
    let mut claimed = rows
        .iter()
        .map(|row| {
            Ok(ClaimedDelivery {
                id: row.try_get("id")?,
                monitor_id: row.try_get("monitor_id")?,
                firing_id: row.try_get("firing_id")?,
                action: row.try_get("action")?,
                attempts: row.try_get("attempts")?,
                lease_token: row.try_get("lease_token")?,
                lease_until: row.try_get("lease_until")?,
                created_at: row.try_get("created_at")?,
                uncertain: row.try_get::<Option<String>, _>("prev_owner")?.is_some(),
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    claimed.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(claimed)
}

/// `evaluation_health`'s answers: the totals' one row (`.one()`), none unless it says the
/// context was this evaluator's (`owned`); then `float(...)` of each numeric, `or 0` for a total
/// with no rows. The catch-up figures come from `catch_up`, the totals read with the catch-up
/// figures' own hold, or the same rows when they were read once.
pub fn health_from_rows(
    late: &[PgRow],
    stale: &[PgRow],
    totals: &[PgRow],
    catch_up: &[PgRow],
) -> RepoResult<Option<EvaluationHealth>> {
    fn one(rows: &[PgRow]) -> RepoResult<&PgRow> {
        match rows {
            [row] => Ok(row),
            _ => Err(RepoError::Failed(format!(
                "health_totals returned {} rows, not one",
                rows.len()
            ))),
        }
    }
    let (row, catch_up) = (one(totals)?, one(catch_up)?);
    // `checks_owned_by`: each statement reads nothing unless the switch row names this
    // evaluator's pipeline as it runs, and the totals say whether it did: `if not totals.owned:
    // return None`.
    for totals in [row, catch_up] {
        if totals
            .try_get::<Option<bool>, _>("owned")
            .map_err(failed_with)?
            != Some(true)
        {
            return Ok(None);
        }
    }
    let late = late
        .iter()
        .map(|row| {
            Ok(LateMonitor {
                monitor_id: row.try_get("id")?,
                due_at: row.try_get("due_at")?,
                late_seconds: row.try_get::<PgNumeric, _>("late_seconds")?.as_f64(),
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()
        .map_err(failed_with)?;
    let stale = stale
        .iter()
        .map(|row| {
            Ok(StaleMonitor {
                monitor_id: row.try_get("id")?,
                since: row.try_get("since")?,
                stale_seconds: row.try_get::<PgNumeric, _>("stale_seconds")?.as_f64(),
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()
        .map_err(failed_with)?;
    let seconds = |row: &PgRow, column: &str| -> RepoResult<f64> {
        Ok(row
            .try_get::<Option<PgNumeric>, _>(column)
            .map_err(failed_with)?
            .map_or(0.0, |value| value.as_f64()))
    };
    let counted = |column: &str| -> RepoResult<i64> {
        Ok(row
            .try_get::<Option<i64>, _>(column)
            .map_err(failed_with)?
            .unwrap_or(0))
    };
    Ok(Some(EvaluationHealth {
        late,
        stale,
        oldest_lease_seconds: seconds(row, "oldest_lease_seconds")?,
        catch_up_points: catch_up
            .try_get::<Option<PgNumeric>, _>("catch_up_points")
            .map_err(failed_with)?
            .map_or(Ok(0), |value| value.as_i64())
            .map_err(RepoError::Failed)?,
        oldest_catch_up_seconds: seconds(catch_up, "oldest_catch_up_seconds")?,
        held: counted("held")?,
        deliveries_pending: counted("deliveries_pending")?,
        oldest_pending_delivery_seconds: seconds(row, "oldest_pending_delivery_seconds")?,
    }))
}

impl<C: ControlSource> EvaluatorRepository for PgControl<C> {
    /// `claim_round`: `claim_lock` then the claim CTE, committed; a probe runs the CTE alone with no
    /// places and its live-lease count is dropped (counted without the lock).
    fn claim_round(&self, request: ClaimRequest) -> BoxFuture<'_, RepoResult<ClaimRound>> {
        Box::pin(async move {
            let statements = self
                .binder
                .bind_claim_round(&request)
                .map_err(RepoError::Failed)?;
            let mut results = self.control(&statements, End::Commit).await?;
            let ran = results.pop().unwrap_or_default();
            claim_round_from_rows(&ran.rows, !request.probe).map_err(failed_with)
        })
    }

    /// `renew`: the claim lock tried in shared mode; false is [`RepoError::ClaimLockBusy`], rolled back
    /// with nothing renewed. Then the renewal, committed. No tokens: no statement.
    fn renew(&self, request: RenewRequest) -> BoxFuture<'_, RepoResult<HashMap<LeaseToken, Wall>>> {
        Box::pin(async move {
            if request.tokens.is_empty() {
                return Ok(HashMap::new());
            }
            let [lock, renew] = self
                .binder
                .bind_renew(&request)
                .map_err(RepoError::Failed)?;
            let meter = self.meter("control");
            let mut conn = self.control.acquire().await.map_err(failed_with)?;
            meter.checkout();
            let mut tx = conn.begin().await.map_err(failed_with)?;
            let locked = match exec::run_metered(&mut tx, &lock, &meter).await {
                // `not ....scalar()`: no row or a null is busy too.
                Ok(ran) => ran
                    .rows
                    .first()
                    .map(|row| row.try_get::<Option<bool>, _>(0))
                    .transpose()
                    .map(|value| value.flatten().unwrap_or(false)),
                Err(error) => Err(error),
            };
            let renewed_rows = match locked {
                Ok(true) => exec::run_metered(&mut tx, &renew, &meter).await,
                Ok(false) => {
                    let _ = exec::finish(tx, End::Rollback, &meter).await;
                    return Err(RepoError::ClaimLockBusy);
                }
                Err(error) => Err(error),
            };
            match renewed_rows {
                Ok(ran) => {
                    exec::finish(tx, End::Commit, &meter)
                        .await
                        .map_err(failed_with)?;
                    renewed(&ran.rows).map_err(failed_with)
                }
                Err(error) => {
                    let _ = exec::finish(tx, End::Rollback, &meter).await;
                    Err(failed_with(error))
                }
            }
        })
    }

    /// `live_check_leases`: alone on the control pool, as Python's repository runs it, and never
    /// committed (Python's session closes and rolls back). It takes no lock. No tokens: no statement.
    fn live_check_leases(
        &self,
        context_key: String,
        replica: String,
        tokens: Vec<LeaseToken>,
    ) -> BoxFuture<'_, RepoResult<HashSet<LeaseToken>>> {
        Box::pin(async move {
            if tokens.is_empty() {
                return Ok(HashSet::new());
            }
            let statement = self
                .binder
                .bind_live_check_leases(&context_key, &replica, &tokens)
                .map_err(RepoError::Failed)?;
            let mut results = self
                .control(std::slice::from_ref(&statement), End::Rollback)
                .await?;
            let ran = results.pop().unwrap_or_default();
            ran.rows
                .iter()
                .map(|row| row.try_get::<LeaseToken, _>("lease_token"))
                .collect::<Result<HashSet<_>, _>>()
                .map_err(failed_with)
        })
    }

    /// `release`: alone, committed; whether this replica still held the lease.
    fn release(
        &self,
        context_key: String,
        monitor_id: String,
        token: LeaseToken,
    ) -> BoxFuture<'_, RepoResult<bool>> {
        Box::pin(async move {
            let ran = self
                .control_one(self.binder.bind_release(&context_key, &monitor_id, token))
                .await?;
            Ok(!ran.rows.is_empty())
        })
    }

    /// Not this repository's: the joined evaluator's check writes back inside
    /// `struct_monitors::CheckRunner`, through struct-monitors-postgres' `PgStore` (its fence, write
    /// guard and last write-back statements are that crate's).
    fn finish_check(&self, request: FinishCheck) -> BoxFuture<'_, RepoResult<WriteBackResult>> {
        Box::pin(async move {
            Err(RepoError::Failed(format!(
                "finish_check is not the control repository's: the check of {} writes back through \
                 struct_monitors::CheckRunner and struct_monitors_postgres::PgStore",
                request.monitor_id
            )))
        })
    }

    /// `claim_deliveries`: alone, committed; none asked for, no statement.
    fn claim_deliveries(
        &self,
        request: DeliveryClaim,
    ) -> BoxFuture<'_, RepoResult<Vec<ClaimedDelivery>>> {
        Box::pin(async move {
            if request.free_deliveries == 0 {
                return Ok(Vec::new());
            }
            let ran = self
                .control_one(self.binder.bind_claim_deliveries(&request))
                .await?;
            claimed_deliveries(&ran.rows).map_err(failed_with)
        })
    }

    /// `renew_deliveries`: alone (no lock), committed. No tokens: no statement.
    fn renew_deliveries(
        &self,
        request: RenewRequest,
    ) -> BoxFuture<'_, RepoResult<HashMap<LeaseToken, Wall>>> {
        Box::pin(async move {
            if request.tokens.is_empty() {
                return Ok(HashMap::new());
            }
            let ran = self
                .control_one(self.binder.bind_renew_deliveries(&request))
                .await?;
            renewed(&ran.rows).map_err(failed_with)
        })
    }

    fn finish_delivery(
        &self,
        context_key: String,
        delivery_id: String,
        token: LeaseToken,
        status: DeliveryStatus,
        error_kind: Option<String>,
    ) -> BoxFuture<'_, RepoResult<bool>> {
        Box::pin(async move {
            let statement = self.binder.bind_finish_delivery(
                &context_key,
                &delivery_id,
                token,
                status,
                error_kind.as_deref(),
            );
            Ok(!self.control_one(statement).await?.rows.is_empty())
        })
    }

    fn retry_delivery(
        &self,
        context_key: String,
        delivery_id: String,
        token: LeaseToken,
        retry_at_seconds: f64,
        error_kind: String,
    ) -> BoxFuture<'_, RepoResult<bool>> {
        Box::pin(async move {
            let statement = self.binder.bind_retry_delivery(
                &context_key,
                &delivery_id,
                token,
                retry_at_seconds,
                &error_kind,
            );
            Ok(!self.control_one(statement).await?.rows.is_empty())
        })
    }

    fn release_delivery(
        &self,
        context_key: String,
        delivery_id: String,
        token: LeaseToken,
        sent: bool,
    ) -> BoxFuture<'_, RepoResult<bool>> {
        Box::pin(async move {
            let statement =
                self.binder
                    .bind_release_delivery(&context_key, &delivery_id, token, sent);
            Ok(!self.control_one(statement).await?.rows.is_empty())
        })
    }

    /// `delete_finished_deliveries`: the rows deleted (`rowcount`).
    fn delete_finished_deliveries(
        &self,
        context_key: String,
        older_than_seconds: i64,
    ) -> BoxFuture<'_, RepoResult<u64>> {
        Box::pin(async move {
            let statement = self
                .binder
                .bind_delete_finished_deliveries(&context_key, older_than_seconds);
            Ok(self.control_one(statement).await?.count)
        })
    }

    /// `enqueue_resolutions(context_key, intents=..., pipeline=...)`: one transaction. First
    /// `require_pipeline_in_session`: the switch row locked `FOR SHARE` (`pipeline_lock`; a
    /// missing row is `old`, never inserted here), and nothing written unless it names this
    /// repository's pipeline, whatever the cleanup's roster says (rolled back, no ids). Then
    /// every `insert_delivery`, committed; the ids written (a row already queued for its firing writes
    /// none).
    fn enqueue_resolutions(
        &self,
        context_key: String,
        intents: Vec<DeliveryIntent>,
    ) -> BoxFuture<'_, RepoResult<Vec<String>>> {
        Box::pin(async move {
            if intents.is_empty() {
                return Ok(Vec::new());
            }
            // One installation has no switch row to lock: it is always this evaluator's.
            let lock = if self.switch_row {
                Some(
                    self.binder
                        .bind_pipeline_lock(&context_key)
                        .map_err(RepoError::Failed)?,
                )
            } else {
                None
            };
            let meter = self.meter("control");
            let mut conn = self.control.acquire().await.map_err(failed_with)?;
            meter.checkout();
            let mut tx = conn.begin().await.map_err(failed_with)?;
            let written: RepoResult<Option<Vec<String>>> = async {
                if let Some(lock) = &lock {
                    let ran = exec::run_metered(&mut tx, lock, &meter)
                        .await
                        .map_err(failed_with)?;
                    let stored = ran
                        .rows
                        .first()
                        .map(|row| row.try_get::<String, _>(0))
                        .transpose()
                        .map_err(failed_with)?;
                    // `pipeline_state(stored)`: no row is the old pipeline.
                    if stored.as_deref().unwrap_or(PIPELINE_OLD) != self.pipeline() {
                        return Ok(None);
                    }
                }
                // Bound after the check, as Python builds each insert after it: a moved context
                // writes nothing whatever the intents.
                let inserts = self
                    .binder
                    .bind_enqueue_resolutions(&context_key, &intents)
                    .map_err(RepoError::Failed)?;
                let mut written = Vec::new();
                for insert in &inserts {
                    let ran = exec::run_metered(&mut tx, insert, &meter)
                        .await
                        .map_err(failed_with)?;
                    if let Some(row) = ran.rows.first() {
                        written.push(row.try_get::<String, _>("id").map_err(failed_with)?);
                    }
                }
                Ok(Some(written))
            }
            .await;
            match written {
                Ok(Some(written)) => {
                    exec::finish(tx, End::Commit, &meter)
                        .await
                        .map_err(failed_with)?;
                    Ok(written)
                }
                Ok(None) => {
                    let _ = exec::finish(tx, End::Rollback, &meter).await;
                    Ok(Vec::new())
                }
                Err(error) => {
                    let _ = exec::finish(tx, End::Rollback, &meter).await;
                    Err(error)
                }
            }
        })
    }

    fn claim_job(
        &self,
        name: String,
        replica: String,
        lease_seconds: i64,
    ) -> BoxFuture<'_, RepoResult<Option<ClaimedJob>>> {
        Box::pin(async move {
            let ran = self
                .control_one(self.binder.bind_claim_job(&name, &replica, lease_seconds))
                .await?;
            ran.rows
                .first()
                .map(|row| {
                    Ok(ClaimedJob {
                        name: row.try_get("name")?,
                        lease_token: row.try_get("lease_token")?,
                        lease_until: row.try_get("lease_until")?,
                    })
                })
                .transpose()
                .map_err(failed_with)
        })
    }

    fn renew_job(
        &self,
        job: ClaimedJob,
        lease_seconds: i64,
    ) -> BoxFuture<'_, RepoResult<Option<Wall>>> {
        Box::pin(async move {
            let ran = self
                .control_one(
                    self.binder
                        .bind_renew_job(&job.name, job.lease_token, lease_seconds),
                )
                .await?;
            ran.rows
                .first()
                .map(|row| row.try_get("lease_until"))
                .transpose()
                .map_err(failed_with)
        })
    }

    fn finish_job(
        &self,
        job: ClaimedJob,
        next_run_in_seconds: i64,
    ) -> BoxFuture<'_, RepoResult<bool>> {
        Box::pin(async move {
            let statement =
                self.binder
                    .bind_finish_job(&job.name, job.lease_token, next_run_in_seconds);
            Ok(!self.control_one(statement).await?.rows.is_empty())
        })
    }

    fn release_job(&self, job: ClaimedJob) -> BoxFuture<'_, RepoResult<()>> {
        Box::pin(async move {
            self.control_one(self.binder.bind_release_job(&job.name, job.lease_token))
                .await?;
            Ok(())
        })
    }

    /// `evaluation_health`: late, stale and the totals in one transaction, rolled back; none unless the
    /// switch row named this evaluator as they ran.
    fn evaluation_health(
        &self,
        request: HealthRequest,
    ) -> BoxFuture<'_, RepoResult<Option<EvaluationHealth>>> {
        Box::pin(async move {
            let statements = self
                .binder
                .bind_evaluation_health(&request)
                .map_err(RepoError::Failed)?;
            let results = self.control(&statements, End::Rollback).await?;
            // The catch-up figures come from the fourth statement when there is one.
            let (late, stale, totals, catch_up) = match results.as_slice() {
                [late, stale, totals] => (late, stale, totals, totals),
                [late, stale, totals, catch_up] => (late, stale, totals, catch_up),
                ran => {
                    return Err(RepoError::Failed(format!(
                        "evaluation_health ran {} statements, not three or four",
                        ran.len()
                    )))
                }
            };
            health_from_rows(&late.rows, &stale.rows, &totals.rows, &catch_up.rows)
        })
    }
}

impl<C: ControlSource> CleanupSteps for PgControl<C> {
    /// `close_stale_pending(context_key, now, pipeline=...)` on the work pool: the switch
    /// row locked `FOR SHARE` (no row: its `old` row inserted in the same transaction, then locked),
    /// nothing closed unless it names `pipeline`; then the update, committed; the rows it closed.
    fn close_stale_pending(
        &self,
        context_key: String,
        now: Wall,
        pipeline: String,
    ) -> BoxFuture<'_, Result<i64, String>> {
        Box::pin(async move {
            // `schema lookup` names no schema for an empty id: nothing to close.
            if context_key.is_empty() {
                return Ok(0);
            }
            let update = self.binder.bind_close_stale_pending(&context_key, now)?;
            if !self.switch_row {
                // One installation: no switch row to hold, the close alone, committed.
                let ran = self.work_one(Ok(update), End::Commit).await?;
                return Ok(i64::try_from(ran.count).unwrap_or(i64::MAX));
            }
            let lock = self.binder.bind_pipeline_lock(&context_key)?;
            let insert = self.binder.bind_pipeline_insert_old_row(&context_key)?;
            let mut conn = self
                .work()
                .acquire()
                .await
                .map_err(|error| describe(&error))?;
            let meter = self.meter("work");
            meter.checkout();
            let mut tx = conn.begin().await.map_err(|error| describe(&error))?;
            let state = |ran: Ran| -> Result<Option<String>, sqlx::Error> {
                ran.rows
                    .first()
                    .map(|row| row.try_get::<String, _>(0))
                    .transpose()
            };
            let closed: Result<Option<u64>, sqlx::Error> = async {
                let mut stored = state(exec::run_metered(&mut tx, &lock, &meter).await?)?;
                if stored.is_none() {
                    exec::run_metered(&mut tx, &insert, &meter).await?;
                    stored = state(exec::run_metered(&mut tx, &lock, &meter).await?)?;
                }
                // `pipeline_state(stored)`: no row is the old pipeline.
                if stored.as_deref().unwrap_or(PIPELINE_OLD) != pipeline {
                    return Ok(None);
                }
                Ok(Some(
                    exec::run_metered(&mut tx, &update, &meter).await?.count,
                ))
            }
            .await;
            match closed {
                Ok(Some(count)) => {
                    exec::finish(tx, End::Commit, &meter)
                        .await
                        .map_err(|error| describe(&error))?;
                    Ok(i64::try_from(count).unwrap_or(i64::MAX))
                }
                Ok(None) => {
                    let _ = exec::finish(tx, End::Rollback, &meter).await;
                    Ok(0)
                }
                Err(error) => {
                    let _ = exec::finish(tx, End::Rollback, &meter).await;
                    Err(describe(&error))
                }
            }
        })
    }

    /// `MonitorNotificationRepository.delete_older_than(context_key, cutoff)` on the work pool: the
    /// 48-hour keep window from the machine's clock, as Python's `datetime.now`.
    fn delete_old_notifications(
        &self,
        context_key: String,
        cutoff: Wall,
    ) -> BoxFuture<'_, Result<i64, String>> {
        Box::pin(async move {
            let keep_closed_after =
                chrono::Utc::now() - chrono::TimeDelta::seconds(KEEP_CLOSED_WITHIN_SECONDS);
            let statement =
                self.binder
                    .bind_delete_old_notifications(&context_key, cutoff, keep_closed_after);
            let ran = self.work_one(statement, End::Commit).await?;
            Ok(i64::try_from(ran.count).unwrap_or(i64::MAX))
        })
    }

    /// `delete_old_firings(context_key, cutoff)` on the work pool.
    fn delete_old_firings(
        &self,
        context_key: String,
        cutoff: Wall,
    ) -> BoxFuture<'_, Result<i64, String>> {
        Box::pin(async move {
            if context_key.is_empty() {
                return Ok(0);
            }
            let statement = self.binder.bind_delete_old_firings(&context_key, cutoff);
            let ran = self.work_one(statement, End::Commit).await?;
            Ok(i64::try_from(ran.count).unwrap_or(i64::MAX))
        })
    }

    /// `find_orphaned_all_clears(...)` on the work pool, read and rolled back.
    fn find_orphaned_all_clears(
        &self,
        context_key: String,
        closed_after: Wall,
        closed_before: Wall,
        limit: i64,
    ) -> BoxFuture<'_, Result<Vec<Orphan>, String>> {
        Box::pin(async move {
            let statement = self.binder.bind_find_orphaned_all_clears(
                &context_key,
                closed_after,
                closed_before,
                limit,
            );
            let ran = self.work_one(statement, End::Rollback).await?;
            ran.rows
                .iter()
                .map(|row| {
                    Ok(Orphan {
                        monitor_id: row.try_get("monitor_id")?,
                        firing_id: row.try_get("id")?,
                    })
                })
                .collect::<Result<Vec<_>, sqlx::Error>>()
                .map_err(|error| describe(&error))
        })
    }
}
