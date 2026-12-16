use std::sync::Arc;

use chrono::{DateTime, Utc};
use struct_monitors_postgres_core::catalog::Catalog;

use super::bound::Bound;
use super::installed::{self, ControlSource, ControlTemplate};
use super::value::Value;
use crate::config::{
    HELD_POINTS_REPORTED, PIPELINE_EVALUATOR, PIPELINE_EVALUATOR_RUST, PIPELINE_OLD,
};
use crate::logline::py_repr;
use crate::model::{
    DeliveryIntent, DeliveryStatus, LeaseToken, PolledHold, DELIVERY_ACTION_FIRING,
    DELIVERY_ACTION_REPEAT, DELIVERY_ACTION_RESOLVED,
};
use crate::repository::{ClaimRequest, DeliveryClaim, HealthRequest, RenewRequest};

/// `monitor_delivery.status` of a row still to send (`DELIVERY_PENDING`).
const DELIVERY_PENDING: &str = "pending";

type Args = Vec<(String, Value)>;

fn arg(name: &str, value: Value) -> (String, Value) {
    (name.to_string(), value)
}

/// Python's `max(a, b)`: `a` unless `b` is greater.
fn py_max(a: f64, b: f64) -> f64 {
    if b > a {
        b
    } else {
        a
    }
}

/// `int(seconds)` for an `int4` parameter: an `i64` Python would pass as is.
fn int(value: i64) -> Value {
    Value::Int(value)
}

fn count(value: usize) -> Value {
    Value::Int(i64::try_from(value).unwrap_or(i64::MAX))
}

/// `claim_lock_key(context_key)`: the context's claim lock key.
pub fn claim_lock_key(context_key: &str) -> String {
    format!("monitor_claim:{context_key}")
}

/// `_pipeline_name(pipeline)`: an evaluator's pipeline, or Python's `ValueError`.
pub fn pipeline_name(pipeline: &str) -> Result<&str, String> {
    if pipeline == PIPELINE_EVALUATOR || pipeline == PIPELINE_EVALUATOR_RUST {
        Ok(pipeline)
    } else {
        Err(format!(
            "ValueError: An evaluator's pipeline is one of ({}, {}), not {}",
            py_repr(PIPELINE_EVALUATOR),
            py_repr(PIPELINE_EVALUATOR_RUST),
            py_repr(pipeline)
        ))
    }
}

/// `_PolledTerms`' parameters: the pattern, how far the poll has stored and read, the waits (the
/// landing wait at least a second, the bound never negative), and each unread range in order.
fn polled_args(polled: &PolledHold) -> Args {
    let mut args = vec![
        arg("polled_pattern", Value::text(polled.pattern.as_str())),
        arg(
            "polled_stored_through",
            Value::optional_time(polled.stored_through),
        ),
        arg(
            "polled_landing_seconds",
            Value::Float(py_max(polled.landing_seconds, 1.0)),
        ),
        arg(
            "polled_bound_seconds",
            Value::Float(py_max(polled.bound_seconds, 0.0)),
        ),
    ];
    if let Some(read_through) = polled.read_through {
        args.push(arg("polled_read_through", Value::Time(read_through)));
    }
    for (index, (start, end)) in polled.unread.iter().enumerate() {
        args.push(arg(
            &format!("polled_unread_from_{index}"),
            Value::Time(*start),
        ));
        args.push(arg(&format!("polled_unread_to_{index}"), Value::Time(*end)));
    }
    args
}

impl Binder<Arc<Catalog>> {
    pub(super) fn installed(catalog: Arc<Catalog>, pipeline: &str) -> Result<Self, String> {
        installed::validate(&catalog)?;
        let binder = Self {
            contract: catalog,
            pipeline: pipeline_name(pipeline)?.to_string(),
        };
        binder.check_installed_schema(binder.contract.schema())?;
        Ok(binder)
    }

    pub(super) fn catalog(&self) -> &Arc<Catalog> {
        &self.contract
    }
}

impl<C: ControlSource> Binder<C> {
    pub fn pipeline(&self) -> &str {
        &self.pipeline
    }

    fn template(&self, name: &str) -> Result<C::Template<'_>, String> {
        self.contract.template(name)
    }

    // ---- claims and leases -----------------------------------------------------------------------

    /// `claim_round`: the claim lock (unless a probe), then the claim CTE, or its polled form. A probe
    /// claims no places.
    pub fn bind_claim_round(&self, request: &ClaimRequest) -> Result<Vec<Bound>, String> {
        let places = if request.probe {
            0
        } else {
            request.free_places
        };
        let mut args = vec![
            arg("replica", Value::text(request.replica.as_str())),
            arg("lease_seconds", int(request.lease_seconds)),
            arg("context_key", Value::text(request.context_key.as_str())),
            arg("pipeline", Value::text(self.pipeline.as_str())),
            arg("running_here", Value::Texts(request.running_here.clone())),
            arg(
                "hold_seconds",
                Value::Float(py_max(request.hold_seconds, 0.0)),
            ),
            arg("context_cap", int(request.context_cap)),
            arg("places", count(places)),
            arg("held_limit", int(HELD_POINTS_REPORTED)),
        ];
        let template = match &request.polled {
            None => self.template("claim_round")?,
            Some(polled) => {
                args.extend(polled_args(polled));
                if polled.read_through.is_some() {
                    self.contract.polled_template(
                        "claim_round_polled_read",
                        "claim_round_polled_read_unread1",
                        polled,
                    )?
                } else {
                    self.contract.polled_template(
                        "claim_round_polled_unknown",
                        "claim_round_polled_unknown_unread1",
                        polled,
                    )?
                }
            }
        };
        let claim = template.bind(Some(&request.context_key), &args)?;
        if request.probe {
            return Ok(vec![claim]);
        }
        let lock = self.template("claim_lock")?.bind(
            None,
            &[
                arg("key", Value::text(claim_lock_key(&request.context_key))),
                arg(
                    "lock_timeout",
                    Value::text(request.lock_timeout_ms.to_string()),
                ),
            ],
        )?;
        Ok(vec![lock, claim])
    }

    /// `renew`: the claim lock tried in shared mode, then the renewal of this replica's live check
    /// leases.
    pub fn bind_renew(&self, request: &RenewRequest) -> Result<[Bound; 2], String> {
        let lock = self.template("claim_lock_shared")?.bind(
            None,
            &[arg(
                "key",
                Value::text(claim_lock_key(&request.context_key)),
            )],
        )?;
        let renew = self
            .template("renew_checks")?
            .bind(Some(&request.context_key), &renew_args(request))?;
        Ok([lock, renew])
    }

    /// `live_check_leases`: which of `tokens` still hold a live check lease for `replica`, read
    /// without a lock.
    pub fn bind_live_check_leases(
        &self,
        context_key: &str,
        replica: &str,
        tokens: &[LeaseToken],
    ) -> Result<Bound, String> {
        self.template("live_check_leases")?.bind(
            Some(context_key),
            &[
                arg("replica", Value::text(replica)),
                arg("tokens", Value::Uuids(tokens.to_vec())),
            ],
        )
    }

    /// `renew_deliveries`: the same renewal of delivery leases, without a lock.
    pub fn bind_renew_deliveries(&self, request: &RenewRequest) -> Result<Bound, String> {
        self.template("renew_deliveries")?
            .bind(Some(&request.context_key), &renew_args(request))
    }

    /// `release`: end a live check lease now.
    pub fn bind_release(
        &self,
        context_key: &str,
        monitor_id: &str,
        token: LeaseToken,
    ) -> Result<Bound, String> {
        self.template("release")?.bind(
            Some(context_key),
            &[
                arg("monitor_id", Value::text(monitor_id)),
                arg("token", Value::Uuid(token)),
            ],
        )
    }

    // ---- delivery --------------------------------------------------------------------------------

    /// `claim_deliveries`: the backstop poll, or with `ids` the fast path; only the delivery owner claims.
    pub fn bind_claim_deliveries(&self, request: &DeliveryClaim) -> Result<Bound, String> {
        let mut args = vec![
            arg("replica", Value::text(request.replica.as_str())),
            arg("lease_seconds", int(request.lease_seconds)),
            arg("context_key", Value::text(request.context_key.as_str())),
            arg("pipeline", Value::text(self.pipeline.as_str())),
            arg("claim_limit", count(request.free_deliveries)),
        ];
        let template = match &request.ids {
            None => self.template("claim_deliveries")?,
            Some(ids) => {
                args.push(arg("ids", Value::Texts(ids.clone())));
                self.template("claim_deliveries_ids")?
            }
        };
        template.bind(Some(&request.context_key), &args)
    }

    /// `finish_delivery`: delivered, exhausted or dropped, while this lease holds the row.
    pub fn bind_finish_delivery(
        &self,
        context_key: &str,
        delivery_id: &str,
        token: LeaseToken,
        status: DeliveryStatus,
        error_kind: Option<&str>,
    ) -> Result<Bound, String> {
        self.template("finish_delivery")?.bind(
            Some(context_key),
            &[
                arg("status", Value::text(status.as_str())),
                arg("error_kind", Value::optional_text(error_kind)),
                arg("delivery_id", Value::text(delivery_id)),
                arg("token", Value::Uuid(token)),
            ],
        )
    }

    /// `retry_delivery`: the next attempt `retry_at_seconds` from now (never in the past), the lease freed.
    pub fn bind_retry_delivery(
        &self,
        context_key: &str,
        delivery_id: &str,
        token: LeaseToken,
        retry_at_seconds: f64,
        error_kind: &str,
    ) -> Result<Bound, String> {
        self.template("retry_delivery")?.bind(
            Some(context_key),
            &[
                arg("retry_at", Value::Float(py_max(retry_at_seconds, 0.0))),
                arg("error_kind", Value::text(error_kind)),
                arg("delivery_id", Value::text(delivery_id)),
                arg("token", Value::Uuid(token)),
            ],
        )
    }

    /// `release_delivery`: `sent` keeps the owner (the next claim counts the row as uncertain).
    pub fn bind_release_delivery(
        &self,
        context_key: &str,
        delivery_id: &str,
        token: LeaseToken,
        sent: bool,
    ) -> Result<Bound, String> {
        let name = if sent {
            "release_delivery_sent"
        } else {
            "release_delivery_unsent"
        };
        self.template(name)?.bind(
            Some(context_key),
            &[
                arg("delivery_id", Value::text(delivery_id)),
                arg("token", Value::Uuid(token)),
            ],
        )
    }

    /// `delete_finished_deliveries`: retention of rows that finished more than `older_than` seconds ago.
    pub fn bind_delete_finished_deliveries(
        &self,
        context_key: &str,
        older_than: i64,
    ) -> Result<Bound, String> {
        self.template("delete_finished_deliveries")?
            .bind(Some(context_key), &[arg("older_than", int(older_than))])
    }

    /// `enqueue_resolutions` (`insert_deliveries`): one `insert_delivery` per intent, each with a new
    /// `str(uuid4())`. Only pages and all-clears: a repeat is the check's own write
    /// (`struct-monitors-postgres`), and the cleanup job enqueues all-clears alone.
    pub fn bind_enqueue_resolutions(
        &self,
        context_key: &str,
        intents: &[DeliveryIntent],
    ) -> Result<Vec<Bound>, String> {
        let template = self.template("insert_delivery")?;
        intents
            .iter()
            .map(|intent| {
                if intent.action == DELIVERY_ACTION_REPEAT {
                    return Err(format!(
                        "enqueue_resolutions writes pages and all-clears; a repeat ({}) is the check's own write",
                        intent.firing_id
                    ));
                }
                if intent.action != DELIVERY_ACTION_FIRING && intent.action != DELIVERY_ACTION_RESOLVED {
                    return Err(format!("ValueError: No delivery row for action {}", py_repr(&intent.action)));
                }
                template.bind(
                    Some(context_key),
                    &[
                        arg("id", Value::text(uuid::Uuid::new_v4().to_string())),
                        arg("monitor_id", Value::text(intent.monitor_id.as_str())),
                        arg("firing_id", Value::text(intent.firing_id.as_str())),
                        arg("action", Value::text(intent.action.as_str())),
                        arg("status", Value::text(DELIVERY_PENDING)),
                        arg("attempts", int(0)),
                        arg("context_key", Value::text(context_key)),
                    ],
                )
            })
            .collect()
    }

    // ---- the cleanup job's lease ------------------------------------------------------------------

    /// `claim_job`: lease the job `name` when it is due and nobody holds it.
    pub fn bind_claim_job(
        &self,
        name: &str,
        replica: &str,
        lease_seconds: i64,
    ) -> Result<Bound, String> {
        self.template("claim_job")?.bind(
            None,
            &[
                arg("replica", Value::text(replica)),
                arg("lease_seconds", int(lease_seconds)),
                arg("name", Value::text(name)),
            ],
        )
    }

    /// `renew_job`: extend a live job lease.
    pub fn bind_renew_job(
        &self,
        name: &str,
        token: LeaseToken,
        lease_seconds: i64,
    ) -> Result<Bound, String> {
        self.template("renew_job")?.bind(
            None,
            &[
                arg("lease_seconds", int(lease_seconds)),
                arg("name", Value::text(name)),
                arg("token", Value::Uuid(token)),
            ],
        )
    }

    /// `finish_job`: move `next_run_at` and free the lease.
    pub fn bind_finish_job(
        &self,
        name: &str,
        token: LeaseToken,
        next_run_in: i64,
    ) -> Result<Bound, String> {
        self.template("finish_job")?.bind(
            None,
            &[
                arg("next_run_in", int(next_run_in)),
                arg("name", Value::text(name)),
                arg("token", Value::Uuid(token)),
            ],
        )
    }

    /// `release_job`: free the lease at once.
    pub fn bind_release_job(&self, name: &str, token: LeaseToken) -> Result<Bound, String> {
        self.template("release_job")?.bind(
            None,
            &[
                arg("name", Value::text(name)),
                arg("token", Value::Uuid(token)),
            ],
        )
    }

    // ---- health ----------------------------------------------------------------------------------

    /// `evaluation_health`: late, stale and the totals, each in its polled form when there is a hold;
    /// then, when the catch-up figures' hold differs from it, the totals again with that hold, for
    /// those figures alone.
    pub fn bind_evaluation_health(&self, request: &HealthRequest) -> Result<Vec<Bound>, String> {
        let hold = arg(
            "hold_seconds",
            Value::Float(py_max(request.hold_seconds, 0.0)),
        );
        let late_args = vec![
            hold.clone(),
            arg("grace_seconds", int(request.late_grace_seconds)),
        ];
        let stale_args = vec![
            arg("resumed_at", Value::optional_time(request.resumed_at)),
            arg("grace_seconds", int(request.stale_grace_seconds)),
        ];
        let polled = request.polled.as_ref();
        let totals = [
            "health_totals",
            "health_totals_polled_read",
            "health_totals_polled_unknown",
        ];
        let mut statements = vec![
            self.health_read(
                ["late", "late_polled_read", "late_polled_unknown"],
                request,
                late_args,
                polled,
            )?,
            self.health_read(
                ["stale", "stale_polled_read", "stale_polled_unknown"],
                request,
                stale_args,
                polled,
            )?,
            self.health_read(totals, request, vec![hold.clone()], polled)?,
        ];
        if request.catch_up_polled != request.polled {
            statements.push(self.health_read(
                totals,
                request,
                vec![hold],
                request.catch_up_polled.as_ref(),
            )?);
        }
        Ok(statements)
    }

    /// One health read: `names` are the statement as is, in its polled form with the poll's cursor
    /// read, and with none. Its own `args`, then `checks_owned_by(context_key, pipeline)`'s
    /// arguments, then the hold's.
    fn health_read(
        &self,
        [plain, read, unknown]: [&str; 3],
        request: &HealthRequest,
        mut args: Args,
        polled: Option<&PolledHold>,
    ) -> Result<Bound, String> {
        args.extend([
            arg(
                "switch_context_key",
                Value::text(request.context_key.as_str()),
            ),
            arg("owner_pipeline", Value::text(self.pipeline.as_str())),
        ]);
        let template = match polled {
            None => self.template(plain)?,
            Some(polled) => {
                args.extend(polled_args(polled));
                let name = if polled.read_through.is_some() {
                    read
                } else {
                    unknown
                };
                self.contract.polled_health(name, polled)?
            }
        };
        template.bind(Some(request.context_key.as_str()), &args)
    }

    // ---- the cleanup job's steps -----------------------------------------------------------------

    /// `require_pipeline_in_session`'s lock: the switch row's state, `FOR SHARE`.
    pub fn bind_pipeline_lock(&self, context_key: &str) -> Result<Bound, String> {
        self.template("pipeline_lock")?
            .bind(None, &[arg("context_key", Value::text(context_key))])
    }

    /// `require_pipeline_in_session(create_missing=True)`'s insert: the context's `old` row when it
    /// has none.
    pub fn bind_pipeline_insert_old_row(&self, context_key: &str) -> Result<Bound, String> {
        self.template("pipeline_insert_old_row")?.bind(
            None,
            &[
                arg("context_key", Value::text(context_key)),
                arg("state", Value::text(PIPELINE_OLD)),
            ],
        )
    }

    /// `close_stale_pending`'s update, as of the evaluator's `now`.
    pub fn bind_close_stale_pending(
        &self,
        context_key: &str,
        now: DateTime<Utc>,
    ) -> Result<Bound, String> {
        self.template("close_stale_pending")?
            .bind(Some(context_key), &[arg("now", Value::Time(now))])
    }

    /// `MonitorNotificationRepository.delete_older_than`: ledger rows sent before `cutoff` whose
    /// firing is gone or closed before `keep_closed_after`.
    pub fn bind_delete_old_notifications(
        &self,
        context_key: &str,
        cutoff: DateTime<Utc>,
        keep_closed_after: DateTime<Utc>,
    ) -> Result<Bound, String> {
        self.template("delete_old_notifications")?.bind(
            Some(context_key),
            &[
                arg("sent_at_1", Value::Time(cutoff)),
                arg("ended_at_1", Value::Time(keep_closed_after)),
            ],
        )
    }

    /// `delete_old_firings`: closed firings that ended before `cutoff`.
    pub fn bind_delete_old_firings(
        &self,
        context_key: &str,
        cutoff: DateTime<Utc>,
    ) -> Result<Bound, String> {
        self.template("delete_old_firings")?
            .bind(Some(context_key), &[arg("cutoff", Value::Time(cutoff))])
    }

    /// `find_orphaned_all_clears`: closed, announced firings still missing their
    /// all-clear, at most `limit`.
    pub fn bind_find_orphaned_all_clears(
        &self,
        context_key: &str,
        closed_after: DateTime<Utc>,
        closed_before: DateTime<Utc>,
        limit: i64,
    ) -> Result<Bound, String> {
        self.template("find_orphaned_all_clears")?.bind(
            Some(context_key),
            &[
                arg("ended_at_1", Value::Time(closed_after)),
                arg("ended_at_2", Value::Time(closed_before)),
                arg("param_1", int(limit)),
            ],
        )
    }

    fn check_installed_schema(&self, schema: &str) -> Result<(), String> {
        let now = Utc::now();
        let token = uuid::Uuid::nil();
        for probe in [false, true] {
            self.bind_claim_round(&ClaimRequest {
                context_key: schema.into(),
                replica: "r".into(),
                free_places: 1,
                running_here: vec!["m".into()],
                context_cap: 10,
                lease_seconds: 60,
                hold_seconds: 0.0,
                lock_timeout_ms: 2_000,
                probe,
                polled: None,
            })?;
        }
        self.bind_evaluation_health(&HealthRequest {
            context_key: schema.into(),
            hold_seconds: 0.0,
            resumed_at: Some(now),
            late_grace_seconds: 120,
            stale_grace_seconds: 120,
            polled: None,
            catch_up_polled: None,
        })?;
        let renew = RenewRequest {
            context_key: schema.into(),
            replica: "r".into(),
            tokens: vec![token],
            lease_seconds: 60,
        };
        self.bind_renew(&renew)?;
        self.bind_live_check_leases(schema, "r", &[token])?;
        self.bind_renew_deliveries(&renew)?;
        self.bind_release(schema, "m", token)?;
        for ids in [None, Some(vec!["d".to_string()])] {
            self.bind_claim_deliveries(&DeliveryClaim {
                context_key: schema.into(),
                replica: "r".into(),
                free_deliveries: 1,
                lease_seconds: 60,
                ids,
            })?;
        }
        self.bind_finish_delivery(schema, "d", token, DeliveryStatus::Delivered, None)?;
        self.bind_retry_delivery(schema, "d", token, 1.0, "network")?;
        self.bind_release_delivery(schema, "d", token, true)?;
        self.bind_release_delivery(schema, "d", token, false)?;
        self.bind_delete_finished_deliveries(schema, 604_800)?;
        self.bind_enqueue_resolutions(
            schema,
            &[DeliveryIntent {
                monitor_id: "m".into(),
                firing_id: "f".into(),
                action: DELIVERY_ACTION_RESOLVED.into(),
                repeat_receivers: None,
                repeat_interval_seconds: None,
            }],
        )?;
        self.bind_claim_job("job", "r", 60)?;
        self.bind_renew_job("job", token, 60)?;
        self.bind_finish_job("job", token, 21_600)?;
        self.bind_release_job("job", token)?;
        self.bind_close_stale_pending(schema, now)?;
        self.bind_delete_old_notifications(schema, now, now)?;
        self.bind_delete_old_firings(schema, now)?;
        self.bind_find_orphaned_all_clears(schema, now, now, 200)?;
        Ok(())
    }
}

/// `renew_statement`'s parameters.
fn renew_args(request: &RenewRequest) -> Args {
    vec![
        arg("lease_seconds", int(request.lease_seconds)),
        arg("replica", Value::text(request.replica.as_str())),
        arg("tokens", Value::Uuids(request.tokens.clone())),
    ]
}
