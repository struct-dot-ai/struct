//! Rows read and written by a monitor check. JSON columns use [`Json`]. PostgreSQL `jsonb`
//! preserves numeric distinctions but discards object key order.

use struct_ql::json::Json;
use struct_ql::Timestamp;

pub const SOURCE_TYPE_TEMPLATE: &str = "template";
pub const SOURCE_TYPE_CONDITION: &str = "condition";

pub const STATE_INACTIVE: &str = "inactive";
pub const STATE_PENDING: &str = "pending";
pub const STATE_FIRING: &str = "firing";
pub const STATE_RESOLVED: &str = "resolved";
pub const STATE_NO_DATA: &str = "no_data";
pub const STATE_EVALUATION_ERROR: &str = "evaluation_error";
pub const STATE_STALE_PENDING: &str = "stale_pending";
pub const STATE_RECOVERING: &str = "recovering";
pub const STATE_EXPIRED: &str = "expired";
pub const STATE_UNHEALTHY: &str = "unhealthy";

pub const DEFAULT_GROUP_EXPIRY_SECONDS: i64 = 86_400;
pub const NO_DATA_BEHAVIOR_IGNORE: &str = "ignore";
pub const NO_DATA_BEHAVIOR_RESOLVE: &str = "resolve";
pub const NO_DATA_BEHAVIOR_ALERT: &str = "alert";

pub const DELIVERY_ACTION_FIRING: &str = "DISPATCH_FIRING";
pub const DELIVERY_ACTION_RESOLVED: &str = "DISPATCH_RESOLVED";
pub const DELIVERY_ACTION_REPEAT: &str = "DISPATCH_REPEAT";
pub const DELIVERY_PENDING: &str = "pending";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowOwner {
    Supplied(String),
    NotStored { installation: String },
}

impl RowOwner {
    pub fn effective(&self) -> &str {
        match self {
            Self::Supplied(owner) => owner,
            Self::NotStored { installation } => installation,
        }
    }
}

/// One `monitors` row (`MonitorEntity`): the columns a check reads.
#[derive(Clone, Debug, PartialEq)]
pub struct Monitor {
    pub id: String,
    pub owner: RowOwner,
    pub name: String,
    pub severity: String,
    pub source_type: String,
    pub source_config: Json,
    pub evaluation_window_seconds: i64,
    pub cadence_seconds: i64,
    pub for_seconds: i64,
    pub recovery_for_seconds: i64,
    pub enabled: bool,
    pub current_state: String,
    pub next_eval_at: Timestamp,
    pub last_evaluated_at: Option<Timestamp>,
    pub evaluation_revision: Option<String>,
    pub retry_eval_at: Option<Timestamp>,
    pub failed_checks_in_a_row: i64,
    pub unhealthy_since: Option<Timestamp>,
    pub labels: Json,
    pub group_by_keys: Json,
    pub delivery_configs: Json,
    pub notification_group_ids: Json,
    pub no_data_behavior: String,
    pub no_data_threshold_seconds: i64,
    pub group_expiry_seconds: i64,
    pub deleted_at: Option<Timestamp>,
    /// The `threshold` column (a template's form reads it; a condition keeps a copy of its detect).
    pub threshold: Json,
}

impl Monitor {
    /// `monitor.cadence_seconds or 60`.
    pub fn cadence(&self) -> i64 {
        if self.cadence_seconds == 0 {
            60
        } else {
            self.cadence_seconds
        }
    }

    /// `monitor.group_by_keys or []`, the strings in it.
    pub fn group_keys(&self) -> Vec<String> {
        self.group_by_keys
            .as_array()
            .map(|keys| {
                keys.iter()
                    .filter_map(|k| k.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// `bool(monitor.group_by_keys)`.
    pub fn is_grouped(&self) -> bool {
        self.group_by_keys
            .as_array()
            .is_some_and(|keys| !keys.is_empty())
    }

    /// `monitor.labels or {}`.
    pub fn labels(&self) -> Json {
        match &self.labels {
            Json::Object(_) => self.labels.clone(),
            _ => Json::Object(Vec::new()),
        }
    }

    /// A monitor not saved yet: due at `due`, with every other column empty,
    /// zero, off or JSON `null`, including an empty id and an empty supplied owner.
    /// Before saving, the caller sets the source, threshold, window, cadence and group keys
    /// and checks for conditions this build would refuse before the first read. The empty owner
    /// doesn't affect that check when the host supplies named sets and a read scope independently
    /// of the owner, as the evaluator does: struct-ql uses the owner only in outgoing reads.
    pub fn unsaved(due: Timestamp) -> Monitor {
        Monitor {
            id: String::new(),
            owner: RowOwner::Supplied(String::new()),
            name: String::new(),
            severity: String::new(),
            source_type: String::new(),
            source_config: Json::Null,
            evaluation_window_seconds: 0,
            cadence_seconds: 0,
            for_seconds: 0,
            recovery_for_seconds: 0,
            enabled: false,
            current_state: String::new(),
            next_eval_at: due,
            last_evaluated_at: None,
            evaluation_revision: None,
            retry_eval_at: None,
            failed_checks_in_a_row: 0,
            unhealthy_since: None,
            labels: Json::Null,
            group_by_keys: Json::Null,
            delivery_configs: Json::Null,
            notification_group_ids: Json::Null,
            no_data_behavior: String::new(),
            no_data_threshold_seconds: 0,
            group_expiry_seconds: 0,
            deleted_at: None,
            threshold: Json::Null,
        }
    }
}

/// One `monitor_firings` row (`MonitorFiringEntity`).
#[derive(Clone, Debug, PartialEq)]
pub struct Firing {
    pub id: String,
    pub owner: RowOwner,
    pub monitor_id: String,
    pub state: String,
    pub started_at: Timestamp,
    pub ended_at: Option<Timestamp>,
    pub query_value: Option<f64>,
    pub evaluation_details: Json,
    pub group_dimensions: Json,
    pub fingerprint: String,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl Firing {
    /// `firing.evaluation_details or {}`'s value at `key`.
    pub fn detail(&self, key: &str) -> Option<&Json> {
        self.evaluation_details.get(key)
    }

    /// The group's dimensions as (key, value) text pairs, as `_canonical_group_key` reads them.
    pub fn dimensions(&self) -> Vec<(String, String)> {
        dimension_pairs(&self.group_dimensions)
    }

    pub fn is_open(&self) -> bool {
        self.ended_at.is_none()
    }
}

/// A JSON object's entries with every value as Python's `str()` prints it (`_canonical_group_key`).
pub fn dimension_pairs(value: &Json) -> Vec<(String, String)> {
    value
        .as_object()
        .map(|items| {
            items
                .iter()
                .map(|(k, v)| (k.clone(), crate::pyjson::py_str(v)))
                .collect()
        })
        .unwrap_or_default()
}

/// One `monitor_silences` row (`MonitorSilenceEntity`).
#[derive(Clone, Debug, PartialEq)]
pub struct Silence {
    pub id: String,
    pub monitor_id: String,
    pub silenced_until: Timestamp,
}

/// `TransitionAction`: what a state-machine step owes. The values are the wire strings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransitionAction {
    None,
    DispatchFiring,
    DispatchResolved,
    DispatchRepeat,
}

impl TransitionAction {
    pub fn as_str(self) -> &'static str {
        match self {
            TransitionAction::None => "NONE",
            TransitionAction::DispatchFiring => DELIVERY_ACTION_FIRING,
            TransitionAction::DispatchResolved => DELIVERY_ACTION_RESOLVED,
            TransitionAction::DispatchRepeat => DELIVERY_ACTION_REPEAT,
        }
    }
}

/// `TransitionResult`: one state-machine step.
#[derive(Clone, Debug, PartialEq)]
pub struct TransitionResult {
    pub new_state: String,
    pub action: TransitionAction,
    pub firing: Option<Firing>,
    pub is_silenced: bool,
}

impl TransitionResult {
    pub fn new(
        new_state: &str,
        action: TransitionAction,
        firing: Option<Firing>,
        is_silenced: bool,
    ) -> TransitionResult {
        TransitionResult {
            new_state: new_state.to_string(),
            action,
            firing,
            is_silenced,
        }
    }
}
