//! Three consecutive final check failures open an unhealthy episode. The next successful check
//! closes it.

use struct_ql::json::Json;
use struct_ql::Timestamp;

use crate::model::{Firing, Monitor, STATE_UNHEALTHY};
use crate::monitor_utils::compute_fingerprint;
use crate::pyjson::{object, truthy};

pub const UNHEALTHY_AFTER_FAILED_CHECKS: i64 = 3;
pub const COUNTED_CHECK_IDS_KEPT: usize = 32;
pub const UNHEALTHY_RESOLVED_REASON: &str = "checks_succeeded";
pub const UNHEALTHY_DETAILS_KEY: &str = "unhealthy";
/// `monitor_conditions.EACH_NEW_ROW_HOLD_PREFIX` (struct-ql's).
pub use struct_ql::monitor_conditions::EACH_NEW_ROW_HOLD_PREFIX;

/// `counts_as_failed_check(error)`: any error but the each-new-row hold.
pub fn counts_as_failed_check(error: Option<&str>) -> bool {
    error.is_some_and(|e| !e.starts_with(EACH_NEW_ROW_HOLD_PREFIX))
}

/// `unhealthy_episode(monitor, error, now)`: the episode's firing, stored only if it opens.
/// `id` and `created` are the entity's `uuid4()` and `datetime.now()`.
pub fn unhealthy_episode(
    monitor: &Monitor,
    error: &str,
    now: Timestamp,
    id: String,
    created: Timestamp,
) -> Firing {
    let axis = object(vec![("_unhealthy", Json::Str("1".into()))]);
    Firing {
        id,
        owner: monitor.owner.clone(),
        monitor_id: monitor.id.clone(),
        state: STATE_UNHEALTHY.into(),
        started_at: now,
        ended_at: None,
        query_value: None,
        evaluation_details: object(vec![(
            UNHEALTHY_DETAILS_KEY,
            object(vec![
                ("error", Json::Str(error.to_string())),
                (
                    "failed_checks",
                    Json::Int(i128::from(UNHEALTHY_AFTER_FAILED_CHECKS)),
                ),
            ]),
        )]),
        group_dimensions: Json::Object(Vec::new()),
        fingerprint: compute_fingerprint(&monitor.id, &monitor.labels(), Some(&axis)),
        created_at: created,
        updated_at: created,
    }
}

/// `is_unhealthy_episode(firing)`.
pub fn is_unhealthy_episode(firing: &Firing) -> bool {
    firing.detail(UNHEALTHY_DETAILS_KEY).is_some_and(truthy)
}

/// `unhealthy_error(firing)`: the error an episode's message names.
pub fn unhealthy_error(firing: &Firing) -> String {
    firing
        .detail(UNHEALTHY_DETAILS_KEY)
        .and_then(|d| d.get("error"))
        .filter(|e| truthy(e))
        .map(crate::pyjson::py_str)
        .unwrap_or_else(|| "its checks fail".into())
}
