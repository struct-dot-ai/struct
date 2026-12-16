use futures::future::BoxFuture;

/// A heartbeat this old or newer is fresh (`FRESH_SECONDS`): a replica heartbeats every claim round.
pub const FRESH_SECONDS: f64 = 60.0;
/// Retired replicas are listed for this long, then dropped.
pub const KEEP_SECONDS: f64 = 600.0;
pub const KEY_TTL_SECONDS: i64 = 600;

/// A field's value: `{"at": 1764612000.5, "claims_ok": true}`, as `json.dumps` writes it.
pub fn heartbeat_value(at: f64, claims_ok: bool) -> String {
    format!("{{\"at\": {}, \"claims_ok\": {claims_ok}}}", epoch_text(at))
}

/// A draining replica's value (Rust only): `{"at": …, "claims_ok": false, "draining": true}`. The
/// staff switch reads `claims_ok` false and counts it no more; peers skip it too.
pub fn draining_value(at: f64) -> String {
    format!(
        "{{\"at\": {}, \"claims_ok\": false, \"draining\": true}}",
        epoch_text(at)
    )
}

fn epoch_text(at: f64) -> String {
    serde_json::Number::from_f64(at)
        .map(|number| number.to_string())
        .unwrap_or_else(|| "0".to_string())
}

/// The lease's value: who took it and when (epoch seconds).
pub fn restart_lease_value(replica: &str, at: f64) -> String {
    serde_json::json!({ "replica": replica, "at": at }).to_string()
}

/// Whether a stored lease was taken by `replica`'s previous process: under that replica name, before
/// `started_at`, when this process started. Then its holder has exited (a replica runs one process at
/// a time, and Container Apps restarts an exited one in place, so the default `<hostname>-<pid>` comes
/// back as it was) and this process, its successor, may free it. A lease held under another name is
/// never this process's to free, though it started later: a rollout's new replica or another
/// replica's replacement is not the holder's successor, and the holder may still be draining. Its own
/// successor frees it, or it expires.
pub fn taken_by_predecessor(value: &str, replica: &str, started_at: f64) -> bool {
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(value) else {
        return false;
    };
    let holder = parsed.get("replica").and_then(serde_json::Value::as_str);
    let at = parsed.get("at").and_then(serde_json::Value::as_f64);
    holder == Some(replica) && at.is_some_and(|at| at < started_at)
}

/// When a stored heartbeat was written; `None` for one that can't be read.
pub fn heartbeat_at(value: &str) -> Option<f64> {
    let parsed: serde_json::Value = serde_json::from_str(value).ok()?;
    parsed.get("at")?.as_f64()
}

/// How many replicas other than `replica` report a healthy heartbeat at `now` (`judge`'s healthy:
/// at most [`FRESH_SECONDS`] old and `claims_ok`), from the hash's fields. A field that can't be
/// read counts as none.
pub fn healthy_others(fields: &[(String, String)], replica: &str, now: f64) -> usize {
    fields
        .iter()
        .filter(|(field, _)| field != replica)
        .filter(|(_, value)| {
            let Ok(parsed) = serde_json::from_str::<serde_json::Value>(value) else {
                return false;
            };
            let at = parsed.get("at").and_then(serde_json::Value::as_f64);
            let claims_ok = parsed.get("claims_ok").and_then(serde_json::Value::as_bool);
            let draining = parsed.get("draining").and_then(serde_json::Value::as_bool);
            matches!((at, claims_ok, draining), (Some(at), Some(true), None | Some(false))
                if (now - at).max(0.0) <= FRESH_SECONDS)
        })
        .count()
}

/// Where this replica's heartbeats go. `record` never fails.
pub trait HeartbeatStore: Send + Sync {
    fn record(&self, replica: String, claims_ok: bool) -> BoxFuture<'_, ()>;
    /// This replica began draining: one heartbeat that says so ([`draining_value`]), so peers and the
    /// staff switch stop counting it at once. Never fails.
    fn record_draining(&self, _replica: String) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    /// How many other replicas of this evaluator report a healthy heartbeat now (fresh, claims
    /// working, not draining); `None` when that can't be read (no Redis, or a failed read).
    fn others_healthy(&self, _replica: String) -> BoxFuture<'_, Option<usize>> {
        Box::pin(async { None })
    }
    /// Take the parser-memory restart lease for `seconds` (set only if absent):
    /// `Some(true)` taken, `Some(false)` another replica holds it, `None` when that can't be known.
    fn take_restart_lease(&self, _replica: String, _seconds: u64) -> BoxFuture<'_, Option<bool>> {
        Box::pin(async { None })
    }
    /// Whether some replica holds the restart lease now (a restart under way); `None` when that can't
    /// be read.
    fn restart_lease_held(&self) -> BoxFuture<'_, Option<bool>> {
        Box::pin(async { None })
    }
}

/// Stands in without Redis: nothing is recorded, so the switch never sees this evaluator.
#[derive(Debug, Default)]
pub struct NoHeartbeatStore;

impl HeartbeatStore for NoHeartbeatStore {
    fn record(&self, _replica: String, _claims_ok: bool) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}
