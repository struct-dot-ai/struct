//! Where monitors and notification groups live: a trait, so the routes do not wait for their
//! PostgreSQL store, and an in-memory implementation for tests and trials.
//!
//! The rows are the ones the hosted API writes (`notification_groups`, `monitors` and the tables
//! of their firings, silences and deliveries), so the monitor evaluator reads a row written here
//! exactly as it reads one the hosted API wrote. A group's destinations and a monitor's delivery
//! configs are kept as the JSON the hosted API stores: `{type, repeat_interval_seconds, config}`,
//! with each config's keys in snake case.
//!
//! Every method that checks rows and then changes them does both in one transaction, holding the
//! notification groups' guard where a check reads groups another write may be changing (a name
//! being free, a group still existing, the receiver limit), as the hosted API's guard does.

mod memory;

pub use memory::MemoryMonitorStore;

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;

use super::StoreError;
use crate::error::ApiError;

/// A notification group as stored. Deleting one sets `deleted_at`; a deleted group is never
/// listed, read or attached again, but its row stays for the deliveries already owed.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupRecord {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    /// `[{type, repeat_interval_seconds, config}]`, secrets included.
    pub destinations: Vec<Value>,
    pub deleted_at: Option<DateTime<Utc>>,
    /// `token:<key id>` of the key that made or last changed it.
    pub created_by: Option<String>,
    pub updated_by: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A monitor as stored: the columns of `monitors` the API writes or shows. The evaluator's own
/// columns (leases, retries, cursors) are neither read nor written here, except the health the
/// answers show.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorRecord {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub severity: String,
    pub source_type: String,
    pub source_config: Value,
    pub evaluation_window_seconds: i64,
    pub cadence_seconds: i64,
    /// `{"comparator", "value"}`, or `{}` for a condition whose detect compares nothing.
    pub threshold: Value,
    pub for_seconds: i64,
    pub recovery_for_seconds: i64,
    pub enabled: bool,
    pub silenced_until: Option<DateTime<Utc>>,
    pub current_state: String,
    pub next_eval_at: DateTime<Utc>,
    pub last_evaluated_at: Option<DateTime<Utc>>,
    /// A JSON object of strings.
    pub labels: Value,
    pub group_by_keys: Vec<String>,
    /// `[{type, repeat_interval_seconds, config}]`, secrets included.
    pub delivery_configs: Vec<Value>,
    pub notification_group_ids: Vec<String>,
    pub no_data_behavior: String,
    pub no_data_threshold_seconds: i64,
    pub group_expiry_seconds: i64,
    pub deleted_at: Option<DateTime<Utc>>,
    pub created_by: Option<String>,
    pub updated_by: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    /// Written by the evaluator; read for the monitor's health.
    pub failed_checks_in_a_row: i64,
    pub last_check_error: Option<String>,
    pub unhealthy_since: Option<DateTime<Utc>>,
}

impl MonitorRecord {
    /// An enabled, healthy monitor with this source, made and last changed at 2026-12-01, for tests.
    #[cfg(test)]
    pub(crate) fn for_tests(id: &str, source_type: &str, source_config: Value) -> MonitorRecord {
        let at = DateTime::parse_from_rfc3339("2026-12-01T00:00:00Z")
            .expect("a time")
            .with_timezone(&Utc);
        MonitorRecord {
            id: id.to_owned(),
            name: id.to_owned(),
            description: None,
            severity: "warning".into(),
            source_type: source_type.to_owned(),
            source_config,
            evaluation_window_seconds: 300,
            cadence_seconds: 60,
            threshold: Value::Object(Default::default()),
            for_seconds: 0,
            recovery_for_seconds: 0,
            enabled: true,
            silenced_until: None,
            current_state: "inactive".into(),
            next_eval_at: at,
            last_evaluated_at: None,
            labels: Value::Object(Default::default()),
            group_by_keys: Vec::new(),
            delivery_configs: Vec::new(),
            notification_group_ids: Vec::new(),
            no_data_behavior: "ignore".into(),
            no_data_threshold_seconds: 0,
            group_expiry_seconds: 86_400,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            created_at: at,
            updated_at: at,
            failed_checks_in_a_row: 0,
            last_check_error: None,
            unhealthy_since: None,
        }
    }

    /// Whether two rows hold the same authoring columns: everything a write of the API sets, none
    /// of what the evaluator writes (state, schedule, health).
    pub fn same_authoring(&self, other: &MonitorRecord) -> bool {
        self.name == other.name
            && self.description == other.description
            && self.severity == other.severity
            && self.source_type == other.source_type
            && self.source_config == other.source_config
            && self.evaluation_window_seconds == other.evaluation_window_seconds
            && self.cadence_seconds == other.cadence_seconds
            && self.threshold == other.threshold
            && self.for_seconds == other.for_seconds
            && self.recovery_for_seconds == other.recovery_for_seconds
            && self.enabled == other.enabled
            && self.silenced_until == other.silenced_until
            && self.labels == other.labels
            && self.group_by_keys == other.group_by_keys
            && self.delivery_configs == other.delivery_configs
            && self.notification_group_ids == other.notification_group_ids
            && self.no_data_behavior == other.no_data_behavior
            && self.no_data_threshold_seconds == other.no_data_threshold_seconds
            && self.group_expiry_seconds == other.group_expiry_seconds
            && self.deleted_at == other.deleted_at
    }
}

/// One `monitor_firings` row: a state a monitor, or one group of it, entered. An open one has no
/// `ended_at`.
#[derive(Debug, Clone, PartialEq)]
pub struct FiringRecord {
    pub id: String,
    pub monitor_id: String,
    pub state: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub query_value: Option<f64>,
    pub evaluation_details: Value,
    pub group_dimensions: Value,
    pub fingerprint: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// The states of a firing that is, or was, an alert: an open or closed firing.
pub const FIRED_STATES: [&str; 3] = ["firing", "resolved", "expired"];

/// Whether a firing fired (`fired_row_clause`): it is in one of [`FIRED_STATES`] and is not an
/// unhealthy episode, whose details hold the key `unhealthy` whatever its value
/// ([`details_hold_key`]).
pub fn fired(firing: &FiringRecord) -> bool {
    FIRED_STATES.contains(&firing.state.as_str())
        && !details_hold_key(&firing.evaluation_details, UNHEALTHY_DETAILS_KEY)
}

/// Whether JSON holds `key` as PostgreSQL's `jsonb ? key` reads it, as the hosted queries read a
/// firing's details: an object's key whatever its value, an array's string item, or a string
/// that is the key itself.
pub fn details_hold_key(details: &Value, key: &str) -> bool {
    match details {
        Value::Object(object) => object.contains_key(key),
        Value::Array(items) => items.iter().any(|item| item.as_str() == Some(key)),
        Value::String(text) => text == key,
        _ => false,
    }
}

/// One monitor's firings as a review of it reads them (`MonitorFiringRepository.review_facts`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReviewFacts {
    /// Firings that [`fired`] and started since a week ago.
    pub fired_week: i64,
    /// When the latest firing that [`fired`] since 90 days ago started.
    pub last_fired: Option<DateTime<Utc>>,
    /// Firings that [`fired`] and are still open.
    pub open: i64,
    /// The `notification_errors` of each firing whose details hold them and that was alive since a
    /// week ago (open, or ended since), each as stored.
    pub errors: Vec<Value>,
}

/// One `monitor_delivery` row as a firing's detail shows it: a message queued for the firing, and
/// how it went.
#[derive(Debug, Clone, PartialEq)]
pub struct DeliveryRecord {
    /// `DISPATCH_FIRING`, `DISPATCH_RESOLVED` or `DISPATCH_REPEAT`.
    pub action: String,
    /// `pending`, `delivered`, `exhausted` or `dropped`.
    pub status: String,
    pub attempts: i64,
    pub last_error_kind: Option<String>,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

/// How much of what surrounds a firing [`MonitorStore::firing_detail`] reads.
#[derive(Debug, Clone, PartialEq)]
pub struct DetailQuery {
    /// At most this many earlier firings of the firing's group.
    pub earlier: u64,
    /// At most this many firings of other monitors.
    pub also: u64,
    /// Other monitors' firings are read from this long before the firing started...
    pub also_lead: chrono::Duration,
    /// ...until it ended, or until this time while it is open.
    pub now: DateTime<Utc>,
}

/// One firing of a monitor and what surrounds it ([`MonitorStore::firing_detail`]). Its alert rows
/// are [`is_alert_row`]'s.
#[derive(Debug, Clone, PartialEq)]
pub struct FiringDetail {
    /// The monitor, deleted or not.
    pub monitor: MonitorRecord,
    pub firing: FiringRecord,
    /// The live groups among those the monitor attaches.
    pub groups: Vec<GroupRecord>,
    /// The firing's ledger rows, one per receiver and bucket, oldest first (then by id).
    pub ledger: Vec<NotificationRecord>,
    /// The messages queued for the firing, oldest first (then by id).
    pub deliveries: Vec<DeliveryRecord>,
    /// Alert rows of the monitor's group (its fingerprint) that started at or before the firing,
    /// the firing itself left out, newest first (then by id, last first).
    pub earlier: Vec<FiringRecord>,
    /// Alert rows of other live monitors open at some time from [`DetailQuery::also_lead`] before
    /// the firing started until it ended (or [`DetailQuery::now`]), newest first (then by id, last
    /// first), each with its monitor's name and severity.
    pub also: Vec<ListedFiring>,
}

/// One `monitor_silences` row.
#[derive(Debug, Clone, PartialEq)]
pub struct SilenceRecord {
    pub id: String,
    pub monitor_id: String,
    pub silenced_until: DateTime<Utc>,
    pub reason: Option<String>,
    pub created_by: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One `monitor_notifications` row: a receiver that was sent a message about a firing.
#[derive(Debug, Clone, PartialEq)]
pub struct NotificationRecord {
    pub id: String,
    pub monitor_id: String,
    pub firing_id: Option<String>,
    pub fingerprint: String,
    pub receiver_type: String,
    /// Ends in `:firing` for a page, `:resolved` for an all-clear.
    pub receiver_key: String,
    pub sent_at: DateTime<Utc>,
}

/// One `monitor_anomaly_bands` row: a group's expected range for one hour of the week, trained for
/// one version of a monitor's document.
#[derive(Debug, Clone, PartialEq)]
pub struct AnomalyBandRecord {
    pub monitor_id: String,
    pub group_key: String,
    pub slot: i64,
    pub monitor_version: String,
    pub center: f64,
    pub spread: f64,
    /// `seasonal` or `recent`.
    pub model: String,
    pub samples: i64,
    pub trained_at: DateTime<Utc>,
}

/// One `monitor_row_cursors` row: where an each-new-row monitor's next check starts reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowCursorRecord {
    /// The newest row read so far, by ingestion time in microseconds since the epoch.
    pub ingested_at_us: i64,
    /// That row's hash; none when every row ingested at that time was read.
    pub row_hash: Option<String>,
}

/// Per monitor version: when its oldest band was trained, and how many groups have bands.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AnomalyBandSummary {
    pub oldest_trained_at: BTreeMap<String, DateTime<Utc>>,
    pub groups: BTreeMap<String, i64>,
}

/// Which firings a list of firings across monitors holds. A filter left at its default filters
/// nothing.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct FiringQuery {
    pub monitor_id: Option<String>,
    pub open_only: bool,
    /// Only firings that started at or after this time.
    pub since: Option<DateTime<Utc>>,
    /// Only firings that started at or before this time.
    pub until: Option<DateTime<Utc>>,
    /// Only rows in one of these states; empty: every state.
    pub states: Vec<String>,
    /// Only alert rows ([`is_alert_row`]).
    pub alerts_only: bool,
    /// Only the firings opened because data stopped ([`opened_by_silence`]), or only the others.
    pub no_data_alert: Option<bool>,
    /// Only firings of monitors whose severity is now one of these; empty: every severity.
    pub severities: Vec<String>,
    /// Only firings whose monitor's name or group values' JSON text holds this text, ignoring case
    /// as PostgreSQL's `ILIKE` does (`%`, `_` and `\` in it are themselves).
    pub search: Option<String>,
    /// Firings of deleted monitors too.
    pub include_deleted: bool,
    pub limit: u64,
    pub offset: u64,
}

/// One row of a list of firings across monitors: the firing, with its monitor's name, whether the
/// monitor was deleted, and its severity now.
#[derive(Debug, Clone, PartialEq)]
pub struct ListedFiring {
    pub firing: FiringRecord,
    pub monitor_name: String,
    pub monitor_deleted: bool,
    pub monitor_severity: String,
}

/// Checks the live groups a monitor attaches, inside the write's transaction under the groups'
/// guard: the ids to store (each once, in order), or a refusal.
pub type GroupsCheck<'a> =
    &'a (dyn Fn(&[GroupRecord]) -> Result<Vec<String>, ApiError> + Send + Sync);

/// What creating a monitor did.
#[derive(Debug)]
pub enum MonitorCreated {
    Created(Box<MonitorRecord>),
    /// A live monitor has the name.
    NameTaken,
    /// The groups check refused it.
    Refused(ApiError),
}

/// Which open firings a change closes, as the hosted API closes them.
#[derive(Debug, Clone, PartialEq)]
pub enum CloseFirings {
    None,
    /// Turning a monitor off or deleting it: every open pending or firing row and any open
    /// unhealthy episode close as `resolved`, the open no-data range closes as it is, and the
    /// monitor's state becomes `resolved`.
    All {
        reason: &'static str,
    },
    /// A change of what the monitor groups by: open pending or firing rows whose dimensions are
    /// not exactly these keys close as `resolved`, and the monitor's state is worked out again
    /// from the rows left open.
    OutsideKeys {
        keys: Vec<String>,
        reason: &'static str,
    },
}

/// A change to a live monitor.
pub struct MonitorChange<'a> {
    /// The monitor the change was worked out from. The change is refused with
    /// [`MonitorChanged::Changed`] when the stored authoring columns differ from it now.
    pub expected: &'a MonitorRecord,
    /// The `updated_at` the caller read, when it sent one: the change is refused with
    /// [`MonitorChanged::Changed`] when the stored monitor's differs, under the same lock.
    pub expected_updated_at: Option<DateTime<Utc>>,
    /// The monitor after the change: its authoring columns are written, with `updated_by`.
    pub changed: MonitorRecord,
    /// Check the groups again, under the groups' guard, when its groups or deliveries change.
    pub groups: Option<GroupsCheck<'a>>,
    /// The change sets the recovery hold to 0: every open firing's hold ends (its `recovery`
    /// marker cleared) and the monitor's state is worked out again, before any firing closes.
    pub retire_holds: bool,
    pub close: CloseFirings,
    pub now: DateTime<Utc>,
}

/// What a change to a monitor did.
#[derive(Debug)]
pub enum MonitorChanged {
    Updated(Box<MonitorRecord>),
    NotFound,
    NameTaken,
    Refused(ApiError),
    /// Another write changed the monitor since it was read.
    Changed,
    /// A check of the monitor holds its write guard: nothing was written.
    Busy,
}

/// What a silence, or the end of one, did: `T` is the silence stored, or whether a silence was
/// active.
#[derive(Debug, Clone, PartialEq)]
pub enum SilenceChanged<T> {
    Done(T),
    /// No live monitor with the id.
    NotFound,
    /// A check of the monitor holds its write guard: nothing was written.
    Busy,
}

/// A live monitor that attaches a group, with what a change to the group's destinations is
/// checked against: the monitor's own delivery configs and the destinations of its other groups.
#[derive(Debug, Clone, PartialEq)]
pub struct AttachedMonitor {
    pub id: String,
    pub name: String,
    pub delivery_configs: Vec<Value>,
    /// The live groups it attaches besides the one being changed.
    pub other_groups: Vec<GroupRecord>,
}

/// Works out a group's new destinations, inside the update's transaction: from the stored group
/// and the monitors that attach it. A refusal leaves the group unchanged.
pub type DestinationsEdit<'a> =
    &'a (dyn Fn(&GroupRecord, &[AttachedMonitor]) -> Result<Vec<Value>, ApiError> + Send + Sync);

/// What an update changes. `None` leaves a field as it is.
pub struct GroupUpdate<'a> {
    /// A new name, refused when another live group has it.
    pub name: Option<String>,
    /// `Some(None)` clears the description.
    pub description: Option<Option<String>>,
    pub destinations: Option<DestinationsEdit<'a>>,
    /// Refuse the change when the group's `updated_at` is not this one.
    pub expected_updated_at: Option<DateTime<Utc>>,
    pub updated_by: Option<String>,
    pub now: DateTime<Utc>,
}

/// What creating a group did.
#[derive(Debug)]
pub enum GroupCreated {
    Created(GroupRecord),
    /// A live group has the name.
    NameTaken,
}

/// What updating a group did, in the order the checks run.
#[derive(Debug)]
pub enum GroupUpdated {
    /// The group as stored now, and how many live monitors attach it.
    Updated {
        group: GroupRecord,
        monitor_count: u64,
    },
    NotFound,
    NameTaken,
    /// [`GroupUpdate::destinations`] refused the change.
    Refused(ApiError),
    /// The group changed since the caller read it; when it last changed.
    Changed {
        updated_at: DateTime<Utc>,
    },
}

/// What deleting a group did.
#[derive(Debug, PartialEq)]
pub enum GroupDeleted {
    Deleted,
    NotFound,
    /// Live monitors still attach it: their names, by name.
    InUse {
        monitors: Vec<String>,
    },
}

/// A live monitor that attaches a group being moved and deleted, with what the move is checked
/// against: the monitor's own delivery configs and its groups after the move.
#[derive(Debug, Clone, PartialEq)]
pub struct MovingMonitor {
    pub id: String,
    pub name: String,
    pub delivery_configs: Vec<Value>,
    /// Its group ids after the move: its others, in order, then each target it lacks.
    pub group_ids: Vec<String>,
    /// The live groups among them.
    pub groups: Vec<GroupRecord>,
    /// Its labels as stored, read with the rest of it inside the move's transaction. This server's
    /// own check does not read them; a server that wraps the store can refuse a move by them.
    pub labels: Value,
}

/// Checks a move inside its transaction, before anything is written: given the monitors that
/// attach the group, each with its groups after the move. A refusal leaves everything unchanged.
pub type MoveCheck<'a> = &'a (dyn Fn(&[MovingMonitor]) -> Result<(), ApiError> + Send + Sync);

/// What moving a group's monitors to other groups and deleting it did, in the order the checks run.
#[derive(Debug)]
pub enum GroupMoved {
    /// The group is deleted; the monitors moved, `(id, name)`, by name.
    Moved {
        monitors: Vec<(String, String)>,
    },
    NotFound,
    /// The targets that are not live groups, in the order given.
    UnknownTargets(Vec<String>),
    /// The move's check refused it.
    Refused(ApiError),
}

/// A monitor's group ids after a move of `group_id` to `targets`: its other groups, in order, then
/// each target it lacks.
pub fn moved_group_ids(group_ids: &[String], group_id: &str, targets: &[String]) -> Vec<String> {
    let kept: Vec<String> = group_ids
        .iter()
        .filter(|g| g.as_str() != group_id)
        .cloned()
        .collect();
    let added: Vec<String> = targets
        .iter()
        .filter(|t| !kept.contains(t))
        .cloned()
        .collect();
    kept.into_iter().chain(added).collect()
}

#[async_trait]
pub trait MonitorStore: Send + Sync + 'static {
    // ── Notification groups ──

    /// Every live group, by name.
    async fn live_groups(&self) -> Result<Vec<GroupRecord>, StoreError>;

    /// A live group.
    async fn group(&self, id: &str) -> Result<Option<GroupRecord>, StoreError>;

    /// How many live monitors attach each group; a group no live monitor attaches is absent.
    async fn group_monitor_counts(&self) -> Result<BTreeMap<String, u64>, StoreError>;

    /// The live monitors that attach a group, `(id, name)`, by name.
    async fn monitors_using_group(&self, id: &str) -> Result<Vec<(String, String)>, StoreError>;

    /// Store a new group unless a live group has its name.
    async fn create_group(&self, group: GroupRecord) -> Result<GroupCreated, StoreError>;

    /// Change a live group: under the groups' guard, its row locked, check the name, work out the
    /// destinations, check `expected_updated_at`, then write, all in one transaction.
    async fn update_group(
        &self,
        id: &str,
        update: GroupUpdate<'_>,
    ) -> Result<GroupUpdated, StoreError>;

    /// Delete a live group that no live monitor attaches, under the groups' guard.
    async fn delete_group(
        &self,
        id: &str,
        deleted_by: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<GroupDeleted, StoreError>;

    /// Move every live monitor that attaches a live group to the live groups `targets` (each keeps
    /// its other groups and gains each target it lacks, [`moved_group_ids`]), then delete the
    /// group: under the groups' guard, the monitors' rows locked, `check` asked before anything is
    /// written, all in one transaction. `targets` are distinct and never the group itself. Each
    /// monitor moved gets `updated_at` `now` and `updated_by` `deleted_by`, as the group does.
    async fn move_and_delete_group(
        &self,
        id: &str,
        targets: &[String],
        check: MoveCheck<'_>,
        deleted_by: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<GroupMoved, StoreError>;

    // ── Monitors ──

    /// Every live monitor, newest first.
    async fn live_monitors(&self) -> Result<Vec<MonitorRecord>, StoreError>;

    /// A live monitor.
    async fn monitor(&self, id: &str) -> Result<Option<MonitorRecord>, StoreError>;

    /// The live monitor with this name, if any.
    async fn monitor_named(&self, name: &str) -> Result<Option<MonitorRecord>, StoreError>;

    /// The anomaly bands of these monitors, summed up per monitor.
    async fn band_summaries(
        &self,
        monitor_ids: &[String],
    ) -> Result<BTreeMap<String, AnomalyBandSummary>, StoreError>;

    /// Per monitor, from one scan of the firings that started since `quarter_ago`, are open, or
    /// ended since `week_ago` (`MonitorFiringRepository.review_facts`): see [`ReviewFacts`]. A
    /// monitor with no firing in that scan has no entry. Deleted monitors' firings count too.
    async fn review_facts(
        &self,
        week_ago: DateTime<Utc>,
        quarter_ago: DateTime<Utc>,
    ) -> Result<BTreeMap<String, ReviewFacts>, StoreError>;

    /// When each of these monitors last fired ([`fired`]), among the firings kept; none for a
    /// monitor that never did.
    async fn last_fired(
        &self,
        monitor_ids: &[String],
    ) -> Result<BTreeMap<String, DateTime<Utc>>, StoreError>;

    /// How many of the firings [`MonitorStore::recent_firings`] lists for `query` (its page aside)
    /// started in each slice of `bucket_seconds` from `query.since`, and how many of those are still
    /// open: `(slice, total, open)` for each slice that holds any, by slice. A firing that started at
    /// the end of slice `slices - 1` counts in it.
    async fn firing_summary(
        &self,
        query: &FiringQuery,
        bucket_seconds: i64,
        slices: i64,
    ) -> Result<Vec<(i64, i64, i64)>, StoreError>;

    /// One firing of a monitor, deleted or not, with what surrounds it ([`FiringDetail`]), read in
    /// one transaction; none when the monitor has no firing of that id.
    async fn firing_detail(
        &self,
        monitor_id: &str,
        firing_id: &str,
        query: &DetailQuery,
    ) -> Result<Option<FiringDetail>, StoreError>;

    /// A monitor's anomaly bands trained for one version of its document (`MonitorRepository
    /// .anomaly_bands`), by group and slot; none while it is still learning.
    async fn anomaly_bands(
        &self,
        monitor_id: &str,
        version: &str,
    ) -> Result<Vec<AnomalyBandRecord>, StoreError>;

    /// An each-new-row monitor's stored cursor (`MonitorRepository.row_cursor`); none before its
    /// first check.
    async fn row_cursor(&self, monitor_id: &str) -> Result<Option<RowCursorRecord>, StoreError>;

    /// Store a new monitor unless a live one has its name. With `groups`, under the groups'
    /// guard: the live groups it names are read, checked, and the ids the check returns stored.
    async fn create_monitor(
        &self,
        monitor: MonitorRecord,
        groups: Option<GroupsCheck<'_>>,
    ) -> Result<MonitorCreated, StoreError>;

    /// Change a live monitor in one transaction: its row locked, the authoring columns compared
    /// with what the change was worked out from, the name and the groups checked, the columns
    /// written, and the firings the change closes closed, each announced one's all-clear queued
    /// in `monitor_delivery` for the evaluator to send.
    ///
    /// Under the monitor's write guard, which a check of the evaluator holds while it reads the
    /// monitor again and writes its result: [`MonitorChanged::Busy`], with nothing written, while
    /// a check holds it. The guard is never waited for.
    async fn update_monitor(
        &self,
        id: &str,
        change: MonitorChange<'_>,
    ) -> Result<MonitorChanged, StoreError>;

    /// Delete a live monitor: its open firings closed as a change that turns it off closes them,
    /// then `deleted_at` set. False when there is no live monitor with the id. It takes no write
    /// guard, as the hosted API's delete takes none.
    async fn delete_monitor(&self, id: &str, now: DateTime<Utc>) -> Result<bool, StoreError>;

    /// Mute a live monitor: the silence stored and its time mirrored on the monitor. Under the
    /// monitor's write guard, as [`MonitorStore::update_monitor`] is.
    async fn silence_monitor(
        &self,
        silence: SilenceRecord,
        updated_by: Option<String>,
    ) -> Result<SilenceChanged<SilenceRecord>, StoreError>;

    /// End every active silence of a live monitor at `now` and clear its mirror: whether a
    /// silence was active. Under the monitor's write guard, as [`MonitorStore::update_monitor`]
    /// is.
    async fn unsilence_monitor(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<SilenceChanged<bool>, StoreError>;

    /// Whether a check holds the monitor's write guard now: tried once and let go at once, never
    /// waited for. The hosted routes take the guard before a silence's other refusals, and before
    /// those of an update that runs no check, so the routes ask this first; the write then takes
    /// the guard for itself.
    async fn write_guard_busy(&self, monitor_id: &str) -> Result<bool, StoreError>;

    /// A monitor's firings, newest first.
    async fn monitor_firings(
        &self,
        monitor_id: &str,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<FiringRecord>, StoreError>;

    /// Firings of live monitors (of deleted ones too with [`FiringQuery::include_deleted`]) that
    /// match the query, newest first (then by id, last first), each with its monitor's name,
    /// whether it was deleted, and its severity now.
    async fn recent_firings(&self, query: &FiringQuery) -> Result<Vec<ListedFiring>, StoreError>;

    /// A monitor's firings whose lifetime overlaps `[start, end]`: started at or before `end`, and
    /// open or ended at or after `start`. Newest first (then by id, last first), at most `limit`,
    /// whatever their state.
    async fn overlapping_firings(
        &self,
        monitor_id: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        limit: u64,
    ) -> Result<Vec<FiringRecord>, StoreError>;

    /// Close one open firing of a live monitor by hand, in one transaction: the firing closed as
    /// `resolved` with `details` merged into its evaluation details; unless it is an unhealthy
    /// episode, the monitor's state worked out again from its other open firings; a no-data
    /// alert's open no-data range acknowledged; and, when a receiver was paged about it, its
    /// all-clear queued in `monitor_delivery`.
    async fn resolve_firing(
        &self,
        monitor_id: &str,
        firing_id: &str,
        details: Value,
        now: DateTime<Utc>,
    ) -> Result<FiringResolved, StoreError>;

    /// Queue a firing's message again in `monitor_delivery` for the evaluator to send, in one
    /// transaction; the hosted API sends it from the request. The monitor may be deleted. The
    /// firing is left as it is.
    ///
    /// - An open firing's page goes to every receiver again: its `DISPATCH_FIRING` row is pending
    ///   from a first attempt with a new `created_at` (inserted when housekeeping deleted it). The
    ///   evaluator pages again a receiver its ledger shows told before that time, and the ledger is
    ///   left as it is, so the all-clear stays owed to everyone paged. An each-new-row batch or a
    ///   can't-run notice goes only to receivers that never had it: the evaluator sends those once
    ///   per firing.
    /// - A closed firing a receiver was paged about gets its all-clear again, only where it is
    ///   still missing: its `DISPATCH_RESOLVED` row is pending again (or inserted), and the ledger
    ///   is left as it is, so a receiver with its `:resolved` row is skipped.
    /// - A queued reminder of the firing (`DISPATCH_REPEAT`) is dropped: the evaluator sends a
    ///   firing's oldest row first, so it would reach every receiver ahead of the page, and for a
    ///   closed firing it would remind of an alert that is over.
    ///
    /// Nothing changes while an evaluator's send of the firing holds a delivery lease. PostgreSQL's
    /// clock decides that, as it decides the evaluator's claims; `now` is the in-memory store's.
    async fn redispatch_firing(
        &self,
        monitor_id: &str,
        firing_id: &str,
        now: DateTime<Utc>,
    ) -> Result<FiringRedispatched, StoreError>;
}

/// What resolving a firing by hand did.
#[derive(Debug)]
pub enum FiringResolved {
    Resolved(Box<FiringRecord>),
    /// No live monitor with the id, or no firing of it with the id.
    NotFound,
    /// The firing had ended before: as it is.
    AlreadyClosed(Box<FiringRecord>),
}

/// What queuing a firing's message again did.
#[derive(Debug)]
pub enum FiringRedispatched {
    /// Queued: the firing as it is, and the action of the row now pending.
    Queued {
        firing: Box<FiringRecord>,
        action: &'static str,
    },
    /// No monitor with the id, deleted ones included, or no firing of it with the id.
    NotFound,
    /// The firing has closed and no receiver was paged about it: there is no all-clear to send.
    NeverAnnounced,
    /// An evaluator's send of the firing holds a delivery lease: nothing changed.
    Sending,
}

/// Finds the addresses a webhook's host name resolves to, for the check a save makes.
#[async_trait]
pub trait Resolve: Send + Sync + 'static {
    /// Every address `host` resolves to, or why it could not be resolved, in the words of the
    /// operating system's resolver.
    async fn lookup(&self, host: &str, port: u16) -> Result<Vec<IpAddr>, String>;
}

/// The operating system's resolver.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemResolver;

#[async_trait]
impl Resolve for SystemResolver {
    async fn lookup(&self, host: &str, port: u16) -> Result<Vec<IpAddr>, String> {
        tokio::net::lookup_host((host, port))
            .await
            .map(|found| found.map(|address| address.ip()).collect())
            .map_err(|error| error.to_string())
    }
}

/// A resolver that answers from a table, for tests: each name to its addresses, or to the
/// resolver's refusal. A name not in the table resolves to a public address.
#[derive(Debug, Default, Clone)]
pub struct TableResolver {
    pub answers: BTreeMap<String, Result<Vec<IpAddr>, String>>,
}

/// What a [`TableResolver`] answers for a name not in its table.
pub const TABLE_RESOLVER_DEFAULT: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(93, 184, 216, 34));

#[async_trait]
impl Resolve for TableResolver {
    async fn lookup(&self, host: &str, _port: u16) -> Result<Vec<IpAddr>, String> {
        self.answers
            .get(host)
            .cloned()
            .unwrap_or(Ok(vec![TABLE_RESOLVER_DEFAULT]))
    }
}

/// A network an installation lets webhooks reach although it is not public, such as
/// `10.0.0.0/8` for a receiver inside its own network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Network {
    address: IpAddr,
    prefix: u8,
}

impl Network {
    /// `10.0.0.0/8`, `fd00::/8` or one address.
    pub fn parse(text: &str) -> Result<Network, String> {
        let text = text.trim();
        let (address, prefix) = match text.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (text, None),
        };
        let address: IpAddr = address
            .parse()
            .map_err(|_| format!("{text:?} is not an IP address or network"))?;
        let longest = if address.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            None => longest,
            Some(prefix) => prefix
                .parse::<u8>()
                .ok()
                .filter(|prefix| *prefix <= longest)
                .ok_or_else(|| format!("{text:?} has a prefix length that does not fit"))?,
        };
        Ok(Network { address, prefix })
    }

    /// Whether `address` is in this network; an IPv4-mapped IPv6 address counts as its IPv4 one.
    pub fn contains(&self, address: IpAddr) -> bool {
        let address = match address {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(address),
            v4 => v4,
        };
        match (self.address, address) {
            (IpAddr::V4(network), IpAddr::V4(address)) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                u32::from(network) & mask == u32::from(address) & mask
            }
            (IpAddr::V6(network), IpAddr::V6(address)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                u128::from(network) & mask == u128::from(address) & mask
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for Network {
    /// `10.0.0.0/8`: the form [`Network::parse`] reads.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.address, self.prefix)
    }
}

/// Whether a monitor's save checks what it reads over the telemetry before it is written: the
/// policy limits and one real check (`routes::monitors_checks`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SaveChecks {
    /// Both run, over the server's telemetry.
    #[default]
    Run,
    /// Both pass without reading anything, as the hosted API's do in the recorder that stands in
    /// for its evaluation service with one that refuses nothing: for the cases it recorded.
    Pass,
}

/// How this installation keeps and checks monitors and notification groups.
#[derive(Clone)]
pub struct Monitoring {
    pub store: Arc<dyn MonitorStore>,
    /// Resolves a webhook's host when a monitor or group is saved.
    pub resolver: Arc<dyn Resolve>,
    /// Networks webhooks may reach although they are not public. Empty: public addresses only,
    /// as the hosted API allows.
    pub webhook_networks: Vec<Network>,
    /// Whether a save checks what the monitor reads.
    pub save_checks: SaveChecks,
}

impl Monitoring {
    /// Everything in memory, names resolved from a table: for tests and trials.
    pub fn in_memory() -> Monitoring {
        Monitoring {
            store: Arc::new(MemoryMonitorStore::new()),
            resolver: Arc::new(TableResolver::default()),
            webhook_networks: Vec::new(),
            save_checks: SaveChecks::Run,
        }
    }

    /// What a conformance case runs with: in memory, holding the rows the case stores
    /// (`{"notificationGroups": [...], "monitors": [...]}`, each row's columns in camelCase), with
    /// host names resolved by [`TableResolver::for_cases`].
    pub fn for_cases(stored: &Value) -> Result<Monitoring, String> {
        let store = MemoryMonitorStore::new();
        store.load(stored)?;
        Ok(Monitoring {
            store: Arc::new(store),
            resolver: Arc::new(TableResolver::for_cases()),
            webhook_networks: Vec::new(),
            save_checks: SaveChecks::Run,
        })
    }
}

impl TableResolver {
    /// The names recorded cases use: `private.example.com` resolves to `10.0.0.7`,
    /// `unresolvable.example.com` does not resolve, and every other name resolves to a public
    /// address.
    pub fn for_cases() -> TableResolver {
        let mut answers = BTreeMap::new();
        answers.insert(
            "private.example.com".to_owned(),
            Ok(vec![IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 7))]),
        );
        answers.insert(
            "unresolvable.example.com".to_owned(),
            Err("[Errno -2] Name or service not known".to_owned()),
        );
        TableResolver { answers }
    }
}

// ── Closing firings, shared by the stores ──

/// A firing's states the API reads.
pub const STATE_PENDING: &str = "pending";
pub const STATE_FIRING: &str = "firing";
pub const STATE_RESOLVED: &str = "resolved";
pub const STATE_RECOVERING: &str = "recovering";
pub const STATE_INACTIVE: &str = "inactive";
pub const STATE_NO_DATA: &str = "no_data";
/// An episode of failing checks: never an alert's state.
pub const STATE_UNHEALTHY: &str = "unhealthy";
/// The delivery action that sends a firing's page.
pub const DISPATCH_FIRING: &str = "DISPATCH_FIRING";
/// The delivery action that sends a firing's all-clear.
pub const DISPATCH_RESOLVED: &str = "DISPATCH_RESOLVED";
/// The delivery action that sends a reminder of an open firing.
pub const DISPATCH_REPEAT: &str = "DISPATCH_REPEAT";
/// A delivery row's status until an evaluator finishes it.
pub const DELIVERY_PENDING: &str = "pending";
/// The status of a delivery row finished without a send.
pub const DELIVERY_DROPPED: &str = "dropped";
/// Why a re-dispatch drops a queued reminder (`last_error_kind`, as the evaluator words a drop).
pub const SUPERSEDED_BY_REDISPATCH: &str = "superseded_by_redispatch";

/// What a change closes, worked out from a monitor's open firings (oldest first) as the hosted
/// API's `_close_active_firing` works it out.
#[derive(Debug, Default, PartialEq)]
pub struct ClosePlan {
    /// The firings to close as `resolved`, in order.
    pub resolve: Vec<String>,
    /// The open no-data range to close as it is, quietly.
    pub no_data_range: Option<String>,
    /// Whether the monitor's state, last check and next check are written afterwards: true when
    /// an alert closes on a monitor turned off, and always on a grouping change.
    pub writes_state: bool,
}

/// The plan for `close`, given every open firing of the monitor, oldest first.
pub fn close_plan(open: &[FiringRecord], close: &CloseFirings) -> ClosePlan {
    let alert = |f: &&FiringRecord| f.state == STATE_PENDING || f.state == STATE_FIRING;
    match close {
        CloseFirings::None => ClosePlan::default(),
        CloseFirings::All { .. } => {
            let alerts: Vec<&FiringRecord> = open.iter().filter(alert).collect();
            let episodes: Vec<&FiringRecord> =
                open.iter().filter(|f| f.state == STATE_UNHEALTHY).collect();
            let no_data_range = open
                .iter()
                .filter(|f| f.state == STATE_NO_DATA)
                .max_by_key(|f| f.started_at)
                .map(|f| f.id.clone());
            ClosePlan {
                resolve: alerts
                    .iter()
                    .chain(episodes.iter())
                    .map(|f| f.id.clone())
                    .collect(),
                no_data_range,
                writes_state: !alerts.is_empty(),
            }
        }
        CloseFirings::OutsideKeys { keys, .. } => {
            let wanted: std::collections::BTreeSet<&str> =
                keys.iter().map(String::as_str).collect();
            let resolve = open
                .iter()
                .filter(alert)
                .filter(|f| !truthy(f.evaluation_details.get("no_data_alert")))
                .filter(|f| {
                    let dims: std::collections::BTreeSet<&str> = f
                        .group_dimensions
                        .as_object()
                        .map(|o| o.keys().map(String::as_str).collect())
                        .unwrap_or_default();
                    dims != wanted
                })
                .map(|f| f.id.clone())
                .collect();
            ClosePlan {
                resolve,
                no_data_range: None,
                writes_state: true,
            }
        }
    }
}

/// Why `close` closes firings: the `resolved_reason` and `closed_reason` it stamps.
pub fn close_reason(close: &CloseFirings) -> &'static str {
    match close {
        CloseFirings::None => "",
        CloseFirings::All { reason } | CloseFirings::OutsideKeys { reason, .. } => reason,
    }
}

/// Python's truthiness of an optional JSON value.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::Bool(true)) => true,
    }
}

/// Whether an open firing waits out a recovery hold: a `firing` row whose details hold a
/// `recovery` object with a readable `since`.
pub fn in_recovery_hold(firing: &FiringRecord) -> bool {
    firing.state == STATE_FIRING
        && firing.ended_at.is_none()
        && firing
            .evaluation_details
            .get("recovery")
            .and_then(|marker| marker.get("since"))
            .and_then(Value::as_str)
            .and_then(crate::store::monitoring::parse_details_time)
            .is_some()
}

/// A time a firing's details hold, as Python's `datetime.fromisoformat` reads it; one without an
/// offset is UTC.
pub fn parse_details_time(text: &str) -> Option<DateTime<Utc>> {
    let at = struct_ql::time::Timestamp::parse_iso(text)?;
    DateTime::<Utc>::from_timestamp_micros(at.unix_micros())
}

/// The details key that marks a firing as an unhealthy episode, open or closed.
pub const UNHEALTHY_DETAILS_KEY: &str = "unhealthy";

/// Whether a firing is an unhealthy episode: its details hold a truthy `unhealthy`.
pub fn is_unhealthy_episode(firing: &FiringRecord) -> bool {
    truthy(firing.evaluation_details.get(UNHEALTHY_DETAILS_KEY))
}

/// Whether a firing is a no-data alert: its details hold a truthy `no_data_alert`.
pub fn is_no_data_alert(firing: &FiringRecord) -> bool {
    truthy(firing.evaluation_details.get("no_data_alert"))
}

/// Whether a row is, or was, an alert, as a list of alerts only reads it (`alert_row_clause`): not an
/// unhealthy episode (its details hold no `unhealthy` key, [`details_hold_key`]), and [`fired`] or
/// pending and still open. Gaps (`no_data`), failed checks (`evaluation_error`), `stale_pending`
/// and pending rows that closed without firing are not.
pub fn is_alert_row(firing: &FiringRecord) -> bool {
    fired(firing)
        || (firing.state == STATE_PENDING
            && firing.ended_at.is_none()
            && !details_hold_key(&firing.evaluation_details, UNHEALTHY_DETAILS_KEY))
}

/// Whether a firing was opened because data stopped, as a list's `no_data_alert` filter reads it:
/// its details' `no_data_alert` or `floor_silence` reads as the text `true` (PostgreSQL's `->>`:
/// JSON `true`, or the string `"true"`).
pub fn opened_by_silence(firing: &FiringRecord) -> bool {
    ["no_data_alert", "floor_silence"].iter().any(|key| {
        matches!(firing.evaluation_details.get(key), Some(Value::Bool(true)))
            || firing.evaluation_details.get(key).and_then(Value::as_str) == Some("true")
    })
}

/// A time as Python's `datetime.isoformat()` writes an aware UTC one, as the hosted API stamps
/// times into a firing's details: `2026-12-03T00:00:00+00:00`, microseconds when there are any.
pub fn python_isoformat(at: DateTime<Utc>) -> String {
    let micros = at.timestamp_subsec_micros();
    if micros == 0 {
        at.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        format!("{}.{micros:06}+00:00", at.format("%Y-%m-%dT%H:%M:%S"))
    }
}

/// A monitor's state from its open firings (no unhealthy episodes among them): `firing` before
/// `recovering` before `pending`, else `inactive`.
pub fn overall_state(open: &[&FiringRecord]) -> &'static str {
    if open
        .iter()
        .any(|f| f.state == STATE_FIRING && !in_recovery_hold(f))
    {
        STATE_FIRING
    } else if open.iter().any(|f| in_recovery_hold(f)) {
        STATE_RECOVERING
    } else if open.iter().any(|f| f.state == STATE_PENDING) {
        STATE_PENDING
    } else {
        STATE_INACTIVE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(state: &str, ended: bool, details: Value) -> FiringRecord {
        let at = DateTime::parse_from_rfc3339("2026-12-03T10:00:00Z")
            .expect("a time")
            .with_timezone(&Utc);
        FiringRecord {
            id: "f".into(),
            monitor_id: "m".into(),
            state: state.into(),
            started_at: at,
            ended_at: ended.then_some(at),
            query_value: None,
            evaluation_details: details,
            group_dimensions: json!({}),
            fingerprint: "f".into(),
            created_at: at,
            updated_at: at,
        }
    }

    #[test]
    fn a_details_key_is_read_as_postgresql_s_question_mark_reads_it() {
        // `SELECT '<details>'::jsonb ? 'unhealthy'` on PostgreSQL 16, for each of these.
        for (details, held) in [
            (json!({"unhealthy": false}), true),
            (json!({"unhealthy": null}), true),
            (json!(["unhealthy"]), true),
            (json!("unhealthy"), true),
            (json!({"nested": {"unhealthy": true}}), false),
            (json!([["unhealthy"]]), false),
            (json!(null), false),
            (json!({}), false),
        ] {
            assert_eq!(
                details_hold_key(&details, UNHEALTHY_DETAILS_KEY),
                held,
                "{details}"
            );
            // A row that fired, unless its details hold the key; a pending open row likewise.
            assert_eq!(
                fired(&row("resolved", true, details.clone())),
                !held,
                "{details}"
            );
            assert_eq!(
                is_alert_row(&row("pending", false, details.clone())),
                !held,
                "{details}"
            );
        }
        assert!(!fired(&row("pending", false, json!({}))));
        assert!(!is_alert_row(&row("pending", true, json!({}))));
        assert!(!is_alert_row(&row("no_data", false, json!({}))));
    }
}
