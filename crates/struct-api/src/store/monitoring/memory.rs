//! Monitors and notification groups in memory: for tests, and for trying the server without
//! PostgreSQL. One lock covers everything, so every method is one transaction. Everything is lost
//! when the process stops.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;

use super::{
    close_plan, close_reason, is_alert_row, is_no_data_alert, is_unhealthy_episode,
    opened_by_silence, overall_state, python_isoformat, AnomalyBandRecord, AnomalyBandSummary,
    AttachedMonitor, CloseFirings, FiringQuery, FiringRecord, FiringRedispatched, FiringResolved,
    GroupCreated, GroupDeleted, GroupRecord, GroupUpdate, GroupUpdated, GroupsCheck, ListedFiring,
    MonitorChange, MonitorChanged, MonitorCreated, MonitorRecord, MonitorStore, NotificationRecord,
    RowCursorRecord, SilenceChanged, SilenceRecord, DELIVERY_DROPPED, DELIVERY_PENDING,
    DISPATCH_FIRING, DISPATCH_REPEAT, DISPATCH_RESOLVED, STATE_NO_DATA, STATE_RESOLVED,
    STATE_UNHEALTHY,
};
use super::{
    DeliveryRecord, DetailQuery, FiringDetail, GroupMoved, MoveCheck, MovingMonitor,
    SUPERSEDED_BY_REDISPATCH,
};
use crate::store::StoreError;

/// Text as PostgreSQL's `lower()` leaves it in a UTF-8 database with a libc locale such as
/// `en_US.utf8`, as `ILIKE` compares it: each character by its one-character lowercase, so a
/// dotted capital I becomes a plain `i`.
fn pg_lower(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{130}' => 'i',
            c => c.to_lowercase().next().unwrap_or(c),
        })
        .collect()
}

/// A JSON value as PostgreSQL writes a `jsonb` one as text (`::text`): an object's keys shorter
/// first (in bytes), then by their bytes; `": "` and `", "` between; strings escaped as its
/// `escape_json` does. A number is written as serde_json writes it.
fn jsonb_text(value: &Value) -> String {
    let mut out = String::new();
    write_jsonb(value, &mut out);
    out
}

fn write_jsonb(value: &Value, out: &mut String) {
    match value {
        Value::Object(object) => {
            let mut entries: Vec<(&String, &Value)> = object.iter().collect();
            entries.sort_by(|(a, _), (b, _)| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
            out.push('{');
            for (index, (key, item)) in entries.into_iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_jsonb_string(key, out);
                out.push_str(": ");
                write_jsonb(item, out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_jsonb(item, out);
            }
            out.push(']');
        }
        Value::String(text) => write_jsonb_string(text, out),
        other => out.push_str(&other.to_string()),
    }
}

fn write_jsonb_string(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// A queued delivery: `monitor_delivery`'s identity columns, its status and its lease, and what a
/// firing's detail shows of how it went.
#[derive(Debug, Clone, PartialEq)]
pub struct QueuedDelivery {
    pub id: String,
    pub monitor_id: String,
    pub firing_id: String,
    pub action: String,
    /// `pending` until an evaluator finishes it.
    pub status: String,
    /// Until when an evaluator's send holds it.
    pub lease_until: Option<DateTime<Utc>>,
    pub attempts: i64,
    pub last_error_kind: Option<String>,
    pub created_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

impl QueuedDelivery {
    fn pending(
        monitor_id: &str,
        firing_id: &str,
        action: &str,
        now: DateTime<Utc>,
    ) -> QueuedDelivery {
        QueuedDelivery {
            id: uuid::Uuid::new_v4().to_string(),
            monitor_id: monitor_id.to_owned(),
            firing_id: firing_id.to_owned(),
            action: action.to_owned(),
            status: DELIVERY_PENDING.to_owned(),
            lease_until: None,
            attempts: 0,
            last_error_kind: None,
            created_at: now,
            finished_at: None,
        }
    }
}

#[derive(Default)]
struct Inner {
    groups: BTreeMap<String, GroupRecord>,
    monitors: BTreeMap<String, MonitorRecord>,
    firings: BTreeMap<String, FiringRecord>,
    silences: Vec<SilenceRecord>,
    notifications: Vec<NotificationRecord>,
    bands: Vec<AnomalyBandRecord>,
    row_cursors: BTreeMap<String, RowCursorRecord>,
    deliveries: Vec<QueuedDelivery>,
    /// The monitors whose write guard a check holds.
    held_guards: BTreeSet<String>,
}

impl Inner {
    fn live_group(&self, id: &str) -> Option<&GroupRecord> {
        self.groups.get(id).filter(|g| g.deleted_at.is_none())
    }

    fn live_monitors(&self) -> impl Iterator<Item = &MonitorRecord> {
        self.monitors.values().filter(|m| m.deleted_at.is_none())
    }

    /// The live monitors that attach a group, by name (then id, so the order is stable).
    fn monitors_using(&self, group_id: &str) -> Vec<&MonitorRecord> {
        let mut found: Vec<&MonitorRecord> = self
            .live_monitors()
            .filter(|m| m.notification_group_ids.iter().any(|g| g == group_id))
            .collect();
        found.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        found
    }

    fn name_taken(&self, name: &str, except: Option<&str>) -> bool {
        self.groups
            .values()
            .any(|g| g.deleted_at.is_none() && g.name == name && Some(g.id.as_str()) != except)
    }

    fn live_monitor(&self, id: &str) -> Option<&MonitorRecord> {
        self.monitors.get(id).filter(|m| m.deleted_at.is_none())
    }

    fn monitor_name_taken(&self, name: &str, except: Option<&str>) -> bool {
        self.live_monitors()
            .any(|m| m.name == name && Some(m.id.as_str()) != except)
    }

    /// The live groups among `ids`, in the order of the ids.
    fn live_groups_among(&self, ids: &[String]) -> Vec<GroupRecord> {
        let mut seen = BTreeSet::new();
        ids.iter()
            .filter(|id| seen.insert(id.as_str()))
            .filter_map(|id| self.live_group(id).cloned())
            .collect()
    }

    /// A monitor's open firings, oldest first.
    fn open_firings(&self, monitor_id: &str) -> Vec<FiringRecord> {
        let mut open: Vec<FiringRecord> = self
            .firings
            .values()
            .filter(|f| f.monitor_id == monitor_id && f.ended_at.is_none())
            .cloned()
            .collect();
        open.sort_by_key(|f| f.started_at);
        open
    }

    fn announced(&self, monitor_id: &str, firing_id: &str) -> bool {
        self.notifications.iter().any(|n| {
            n.monitor_id == monitor_id
                && n.firing_id.as_deref() == Some(firing_id)
                && n.receiver_key.ends_with(":firing")
        })
    }

    /// Close what `close` closes on a monitor, queue each announced firing's all-clear, and write
    /// the monitor's state as the hosted API does.
    fn close_firings(&mut self, monitor_id: &str, close: &CloseFirings, now: DateTime<Utc>) {
        let plan = close_plan(&self.open_firings(monitor_id), close);
        let reason = close_reason(close);
        for id in &plan.resolve {
            let Some(firing) = self.firings.get_mut(id) else {
                continue;
            };
            if firing.ended_at.is_some() {
                continue;
            }
            firing.state = STATE_RESOLVED.to_owned();
            firing.ended_at = Some(now);
            firing.updated_at = now;
            merge_details(&mut firing.evaluation_details, "resolved_reason", reason);
            let firing_id = firing.id.clone();
            if self.announced(monitor_id, &firing_id) {
                self.queue_all_clear(monitor_id, &firing_id, now);
            }
        }
        if let Some(id) = &plan.no_data_range {
            if let Some(range) = self.firings.get_mut(id) {
                range.state = STATE_NO_DATA.to_owned();
                range.ended_at = Some(now);
                range.updated_at = now;
                merge_details(&mut range.evaluation_details, "closed_reason", reason);
            }
        }
        if !plan.writes_state {
            return;
        }
        let state = match close {
            CloseFirings::All { .. } => STATE_RESOLVED,
            _ => {
                let open = self.open_firings(monitor_id);
                let alerts: Vec<&FiringRecord> =
                    open.iter().filter(|f| f.state != STATE_UNHEALTHY).collect();
                overall_state(&alerts)
            }
        };
        if let Some(monitor) = self.monitors.get_mut(monitor_id) {
            monitor.last_evaluated_at =
                Some(monitor.last_evaluated_at.map_or(now, |at| at.max(now)));
            monitor.next_eval_at = now + chrono::Duration::seconds(60);
            monitor.current_state = state.to_owned();
            monitor.updated_at = now;
        }
    }
}

impl Inner {
    /// Queue a firing's all-clear unless one is queued already.
    fn queue_all_clear(&mut self, monitor_id: &str, firing_id: &str, now: DateTime<Utc>) {
        let queued = self
            .deliveries
            .iter()
            .any(|d| d.firing_id == firing_id && d.action == DISPATCH_RESOLVED);
        if !queued {
            self.deliveries.push(QueuedDelivery::pending(
                monitor_id,
                firing_id,
                DISPATCH_RESOLVED,
                now,
            ));
        }
    }

    /// A re-dispatch, as [`MonitorStore::redispatch_firing`] says.
    fn redispatch_firing(
        &mut self,
        monitor_id: &str,
        firing_id: &str,
        now: DateTime<Utc>,
    ) -> FiringRedispatched {
        if !self.monitors.contains_key(monitor_id) {
            return FiringRedispatched::NotFound;
        }
        let Some(firing) = self
            .firings
            .get(firing_id)
            .filter(|f| f.monitor_id == monitor_id)
            .cloned()
        else {
            return FiringRedispatched::NotFound;
        };
        let open = firing.ended_at.is_none();
        if !open && !self.announced(monitor_id, firing_id) {
            return FiringRedispatched::NeverAnnounced;
        }
        let sending = self.deliveries.iter().any(|d| {
            d.firing_id == firing_id
                && d.status == DELIVERY_PENDING
                && d.lease_until.is_some_and(|until| until > now)
        });
        if sending {
            return FiringRedispatched::Sending;
        }
        let action = if open {
            DISPATCH_FIRING
        } else {
            DISPATCH_RESOLVED
        };
        match self
            .deliveries
            .iter_mut()
            .find(|d| d.firing_id == firing_id && d.action == action)
        {
            Some(row) => {
                row.status = DELIVERY_PENDING.to_owned();
                row.lease_until = None;
                row.attempts = 0;
                row.last_error_kind = None;
                row.finished_at = None;
                row.created_at = now;
            }
            None => self
                .deliveries
                .push(QueuedDelivery::pending(monitor_id, firing_id, action, now)),
        }
        for reminder in self.deliveries.iter_mut().filter(|d| {
            d.firing_id == firing_id && d.action == DISPATCH_REPEAT && d.status == DELIVERY_PENDING
        }) {
            reminder.status = DELIVERY_DROPPED.to_owned();
            reminder.lease_until = None;
            reminder.last_error_kind = Some(SUPERSEDED_BY_REDISPATCH.to_owned());
            reminder.finished_at = Some(now);
        }
        FiringRedispatched::Queued {
            firing: Box::new(firing),
            action,
        }
    }

    /// A manual resolve's close, as [`MonitorStore::resolve_firing`] says.
    fn resolve_firing(
        &mut self,
        monitor_id: &str,
        firing_id: &str,
        details: &Value,
        now: DateTime<Utc>,
    ) -> FiringResolved {
        if self.live_monitor(monitor_id).is_none() {
            return FiringResolved::NotFound;
        }
        let Some(firing) = self
            .firings
            .get_mut(firing_id)
            .filter(|f| f.monitor_id == monitor_id)
        else {
            return FiringResolved::NotFound;
        };
        if firing.ended_at.is_some() {
            return FiringResolved::AlreadyClosed(Box::new(firing.clone()));
        }
        firing.state = STATE_RESOLVED.to_owned();
        firing.ended_at = Some(now);
        firing.updated_at = now;
        merge_object(&mut firing.evaluation_details, details);
        let closed = firing.clone();
        if !is_unhealthy_episode(&closed) {
            let open = self.open_firings(monitor_id);
            let alerts: Vec<&FiringRecord> =
                open.iter().filter(|f| f.state != STATE_UNHEALTHY).collect();
            let state = overall_state(&alerts);
            if let Some(monitor) = self.monitors.get_mut(monitor_id) {
                monitor.last_evaluated_at =
                    Some(monitor.last_evaluated_at.map_or(now, |at| at.max(now)));
                monitor.current_state = state.to_owned();
                monitor.updated_at = now;
            }
        }
        if is_no_data_alert(&closed) {
            let range = self
                .open_firings(monitor_id)
                .into_iter()
                .filter(|f| f.state == STATE_NO_DATA)
                .max_by_key(|f| f.started_at)
                .map(|f| f.id);
            if let Some(range) = range.and_then(|id| self.firings.get_mut(&id)) {
                acknowledge(&mut range.evaluation_details, now);
            }
        }
        if self.announced(monitor_id, firing_id) {
            self.queue_all_clear(monitor_id, firing_id, now);
        }
        FiringResolved::Resolved(Box::new(closed))
    }
}

/// `evaluation_details || patch`: a shallow merge of an object.
fn merge_object(details: &mut Value, patch: &Value) {
    if !details.is_object() {
        *details = Value::Object(Default::default());
    }
    if let (Some(object), Some(patch)) = (details.as_object_mut(), patch.as_object()) {
        for (key, value) in patch {
            object.insert(key.clone(), value.clone());
        }
    }
}

/// A no-data range acknowledged by a manual resolve: stamped, and its trigger flags dropped so
/// another full gap can alert again.
fn acknowledge(details: &mut Value, now: DateTime<Utc>) {
    if !details.is_object() {
        *details = Value::Object(Default::default());
    }
    if let Some(object) = details.as_object_mut() {
        object.insert(
            "acknowledged_at".into(),
            Value::String(python_isoformat(now)),
        );
        object.remove("triggered_alert");
        object.remove("triggered_resolution");
    }
}

impl Inner {
    /// End every recovery hold of a monitor's open firings, and work its state out again when one
    /// ended, as the hosted API does when an update sets the hold to 0.
    fn retire_holds(&mut self, monitor_id: &str, now: DateTime<Utc>) {
        let held: Vec<String> = self
            .open_firings(monitor_id)
            .iter()
            .filter(|f| f.state != STATE_UNHEALTHY && super::in_recovery_hold(f))
            .map(|f| f.id.clone())
            .collect();
        if held.is_empty() {
            return;
        }
        for id in &held {
            if let Some(firing) = self.firings.get_mut(id) {
                if !firing.evaluation_details.is_object() {
                    firing.evaluation_details = Value::Object(Default::default());
                }
                if let Some(details) = firing.evaluation_details.as_object_mut() {
                    details.insert("recovery".into(), Value::Null);
                }
                firing.updated_at = now;
            }
        }
        let open = self.open_firings(monitor_id);
        let alerts: Vec<&FiringRecord> =
            open.iter().filter(|f| f.state != STATE_UNHEALTHY).collect();
        let state = overall_state(&alerts);
        if let Some(monitor) = self.monitors.get_mut(monitor_id) {
            if monitor.deleted_at.is_none() {
                monitor.current_state = state.to_owned();
                monitor.updated_at = now;
            }
        }
    }
}

/// `evaluation_details || {key: value}`: a shallow merge, as the hosted API's close writes it.
fn merge_details(details: &mut Value, key: &str, value: &str) {
    if !details.is_object() {
        *details = Value::Object(Default::default());
    }
    if let Some(object) = details.as_object_mut() {
        object.insert(key.to_owned(), Value::String(value.to_owned()));
    }
}

/// Monitors and notification groups in memory.
#[derive(Default)]
pub struct MemoryMonitorStore {
    inner: Mutex<Inner>,
    unavailable: AtomicBool,
}

impl MemoryMonitorStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Make every call fail until set back, as a store that cannot be reached does.
    pub fn set_unavailable(&self, unavailable: bool) {
        self.unavailable.store(unavailable, Ordering::SeqCst);
    }

    fn lock(&self) -> Result<MutexGuard<'_, Inner>, StoreError> {
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(StoreError("the store is unavailable".into()));
        }
        Ok(self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    fn guard(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Store a group as it is, for tests and recorded cases.
    pub fn put_group(&self, group: GroupRecord) {
        self.guard().groups.insert(group.id.clone(), group);
    }

    /// Store a monitor as it is, for tests and recorded cases.
    pub fn put_monitor(&self, monitor: MonitorRecord) {
        self.guard().monitors.insert(monitor.id.clone(), monitor);
    }

    /// Store the rows a recorded case names: `{"notificationGroups": [...], "monitors": [...]}`
    /// (and `firings`, `silences`, `notifications`, `anomalyBands`, `rowCursors`),
    /// each row's columns in camelCase, times in RFC 3339. A column left out takes the table's
    /// default. `monitorWriteGuards` (`{"monitorId": ...}`) names the monitors whose write guard
    /// a check holds.
    pub fn load(&self, stored: &Value) -> Result<(), String> {
        let object = match stored {
            Value::Null => return Ok(()),
            Value::Object(object) => object,
            other => return Err(format!("stored must be an object, not {other}")),
        };
        for (table, rows) in object {
            let rows = rows
                .as_array()
                .ok_or_else(|| format!("stored.{table} must be a list"))?;
            for row in rows {
                let row = Row::new(table, row)?;
                let mut inner = self.guard();
                match table.as_str() {
                    "notificationGroups" => {
                        let group = row.group()?;
                        inner.groups.insert(group.id.clone(), group);
                    }
                    "monitors" => {
                        let monitor = row.monitor()?;
                        inner.monitors.insert(monitor.id.clone(), monitor);
                    }
                    "firings" => {
                        let firing = row.firing()?;
                        inner.firings.insert(firing.id.clone(), firing);
                    }
                    "silences" => inner.silences.push(row.silence()?),
                    "notifications" => inner.notifications.push(row.notification()?),
                    "deliveries" => inner.deliveries.push(row.delivery()?),
                    "anomalyBands" => inner.bands.push(row.band()?),
                    "rowCursors" => {
                        let (monitor_id, cursor) = row.row_cursor()?;
                        inner.row_cursors.insert(monitor_id, cursor);
                    }
                    "monitorWriteGuards" => {
                        inner.held_guards.insert(row.text("monitorId")?);
                    }
                    other => return Err(format!("stored.{other}: no such table here")),
                }
            }
        }
        Ok(())
    }

    /// Every stored group, deleted ones included, for tests.
    pub fn groups(&self) -> Vec<GroupRecord> {
        self.guard().groups.values().cloned().collect()
    }

    /// Every stored monitor, deleted ones included, for tests.
    pub fn monitors(&self) -> Vec<MonitorRecord> {
        self.guard().monitors.values().cloned().collect()
    }

    /// Every stored firing, for tests.
    pub fn firings(&self) -> Vec<FiringRecord> {
        self.guard().firings.values().cloned().collect()
    }

    /// Every stored silence, for tests.
    pub fn silences(&self) -> Vec<SilenceRecord> {
        self.guard().silences.clone()
    }

    /// Every delivery queued, for tests.
    pub fn deliveries(&self) -> Vec<QueuedDelivery> {
        self.guard().deliveries.clone()
    }

    /// The ledger of messages sent, for tests.
    pub fn notifications(&self) -> Vec<NotificationRecord> {
        self.guard().notifications.clone()
    }
}

#[async_trait]
impl MonitorStore for MemoryMonitorStore {
    async fn live_groups(&self) -> Result<Vec<GroupRecord>, StoreError> {
        let inner = self.lock()?;
        let mut groups: Vec<GroupRecord> = inner
            .groups
            .values()
            .filter(|g| g.deleted_at.is_none())
            .cloned()
            .collect();
        groups.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        Ok(groups)
    }

    async fn group(&self, id: &str) -> Result<Option<GroupRecord>, StoreError> {
        Ok(self.lock()?.live_group(id).cloned())
    }

    async fn group_monitor_counts(&self) -> Result<BTreeMap<String, u64>, StoreError> {
        let inner = self.lock()?;
        let mut counts = BTreeMap::new();
        for monitor in inner.live_monitors() {
            let distinct: BTreeSet<&String> = monitor.notification_group_ids.iter().collect();
            for group_id in distinct {
                *counts.entry(group_id.clone()).or_insert(0) += 1;
            }
        }
        Ok(counts)
    }

    async fn monitors_using_group(&self, id: &str) -> Result<Vec<(String, String)>, StoreError> {
        let inner = self.lock()?;
        Ok(inner
            .monitors_using(id)
            .into_iter()
            .map(|m| (m.id.clone(), m.name.clone()))
            .collect())
    }

    async fn create_group(&self, group: GroupRecord) -> Result<GroupCreated, StoreError> {
        let mut inner = self.lock()?;
        if inner.name_taken(&group.name, None) {
            return Ok(GroupCreated::NameTaken);
        }
        inner.groups.insert(group.id.clone(), group.clone());
        Ok(GroupCreated::Created(group))
    }

    async fn update_group(
        &self,
        id: &str,
        update: GroupUpdate<'_>,
    ) -> Result<GroupUpdated, StoreError> {
        let mut inner = self.lock()?;
        let Some(existing) = inner.live_group(id).cloned() else {
            return Ok(GroupUpdated::NotFound);
        };
        if let Some(name) = &update.name {
            if *name != existing.name && inner.name_taken(name, Some(id)) {
                return Ok(GroupUpdated::NameTaken);
            }
        }
        let using: Vec<MonitorRecord> = inner.monitors_using(id).into_iter().cloned().collect();
        let mut changed = existing.clone();
        if let Some(edit) = update.destinations {
            let attached: Vec<AttachedMonitor> = using
                .iter()
                .map(|monitor| AttachedMonitor {
                    id: monitor.id.clone(),
                    name: monitor.name.clone(),
                    delivery_configs: monitor.delivery_configs.clone(),
                    other_groups: monitor
                        .notification_group_ids
                        .iter()
                        .filter(|g| g.as_str() != id)
                        .filter_map(|g| inner.live_group(g).cloned())
                        .collect(),
                })
                .collect();
            match edit(&existing, &attached) {
                Ok(destinations) => changed.destinations = destinations,
                Err(refusal) => return Ok(GroupUpdated::Refused(refusal)),
            }
        }
        if let Some(expected) = update.expected_updated_at {
            if existing.updated_at != expected {
                return Ok(GroupUpdated::Changed {
                    updated_at: existing.updated_at,
                });
            }
        }
        if let Some(name) = update.name {
            changed.name = name;
        }
        if let Some(description) = update.description {
            changed.description = description;
        }
        changed.updated_by = update.updated_by;
        changed.updated_at = update.now;
        inner.groups.insert(id.to_owned(), changed.clone());
        Ok(GroupUpdated::Updated {
            group: changed,
            monitor_count: using.len() as u64,
        })
    }

    async fn delete_group(
        &self,
        id: &str,
        deleted_by: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<GroupDeleted, StoreError> {
        let mut inner = self.lock()?;
        if inner.live_group(id).is_none() {
            return Ok(GroupDeleted::NotFound);
        }
        let using: Vec<String> = inner
            .monitors_using(id)
            .into_iter()
            .map(|m| m.name.clone())
            .collect();
        if !using.is_empty() {
            return Ok(GroupDeleted::InUse { monitors: using });
        }
        if let Some(group) = inner.groups.get_mut(id) {
            group.deleted_at = Some(now);
            group.updated_at = now;
            group.updated_by = deleted_by.map(str::to_owned);
        }
        Ok(GroupDeleted::Deleted)
    }

    async fn move_and_delete_group(
        &self,
        id: &str,
        targets: &[String],
        check: MoveCheck<'_>,
        deleted_by: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<GroupMoved, StoreError> {
        let mut inner = self.lock()?;
        if inner.live_group(id).is_none() {
            return Ok(GroupMoved::NotFound);
        }
        let missing: Vec<String> = targets
            .iter()
            .filter(|target| inner.live_group(target).is_none())
            .cloned()
            .collect();
        if !missing.is_empty() {
            return Ok(GroupMoved::UnknownTargets(missing));
        }
        let moving: Vec<MovingMonitor> = inner
            .monitors_using(id)
            .into_iter()
            .map(|monitor| {
                let group_ids =
                    super::moved_group_ids(&monitor.notification_group_ids, id, targets);
                MovingMonitor {
                    id: monitor.id.clone(),
                    name: monitor.name.clone(),
                    delivery_configs: monitor.delivery_configs.clone(),
                    groups: inner.live_groups_among(&group_ids),
                    group_ids,
                    labels: monitor.labels.clone(),
                }
            })
            .collect();
        if let Err(refusal) = check(&moving) {
            return Ok(GroupMoved::Refused(refusal));
        }
        for moved in &moving {
            if let Some(monitor) = inner.monitors.get_mut(&moved.id) {
                monitor.notification_group_ids = moved.group_ids.clone();
                monitor.updated_at = now;
                monitor.updated_by = deleted_by.map(str::to_owned);
            }
        }
        if let Some(group) = inner.groups.get_mut(id) {
            group.deleted_at = Some(now);
            group.updated_at = now;
            group.updated_by = deleted_by.map(str::to_owned);
        }
        Ok(GroupMoved::Moved {
            monitors: moving.into_iter().map(|m| (m.id, m.name)).collect(),
        })
    }

    async fn live_monitors(&self) -> Result<Vec<MonitorRecord>, StoreError> {
        let inner = self.lock()?;
        let mut monitors: Vec<MonitorRecord> = inner.live_monitors().cloned().collect();
        monitors.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(monitors)
    }

    async fn monitor(&self, id: &str) -> Result<Option<MonitorRecord>, StoreError> {
        Ok(self.lock()?.live_monitor(id).cloned())
    }

    async fn monitor_named(&self, name: &str) -> Result<Option<MonitorRecord>, StoreError> {
        Ok(self
            .lock()?
            .live_monitors()
            .find(|m| m.name == name)
            .cloned())
    }

    async fn anomaly_bands(
        &self,
        monitor_id: &str,
        version: &str,
    ) -> Result<Vec<AnomalyBandRecord>, StoreError> {
        let inner = self.lock()?;
        let mut bands: Vec<AnomalyBandRecord> = inner
            .bands
            .iter()
            .filter(|b| b.monitor_id == monitor_id && b.monitor_version == version)
            .cloned()
            .collect();
        bands.sort_by(|a, b| (&a.group_key, a.slot).cmp(&(&b.group_key, b.slot)));
        Ok(bands)
    }

    async fn row_cursor(&self, monitor_id: &str) -> Result<Option<RowCursorRecord>, StoreError> {
        Ok(self.lock()?.row_cursors.get(monitor_id).cloned())
    }

    async fn band_summaries(
        &self,
        monitor_ids: &[String],
    ) -> Result<BTreeMap<String, AnomalyBandSummary>, StoreError> {
        let inner = self.lock()?;
        let mut groups: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
        let mut summaries: BTreeMap<String, AnomalyBandSummary> = BTreeMap::new();
        for band in inner
            .bands
            .iter()
            .filter(|b| monitor_ids.contains(&b.monitor_id))
        {
            let summary = summaries.entry(band.monitor_id.clone()).or_default();
            let oldest = summary
                .oldest_trained_at
                .entry(band.monitor_version.clone())
                .or_insert(band.trained_at);
            *oldest = (*oldest).min(band.trained_at);
            groups
                .entry((band.monitor_id.clone(), band.monitor_version.clone()))
                .or_default()
                .insert(band.group_key.clone());
        }
        for ((monitor_id, version), keys) in groups {
            if let Some(summary) = summaries.get_mut(&monitor_id) {
                summary.groups.insert(version, keys.len() as i64);
            }
        }
        Ok(summaries)
    }

    async fn review_facts(
        &self,
        week_ago: DateTime<Utc>,
        quarter_ago: DateTime<Utc>,
    ) -> Result<BTreeMap<String, super::ReviewFacts>, StoreError> {
        let inner = self.lock()?;
        let mut facts: BTreeMap<String, super::ReviewFacts> = BTreeMap::new();
        for firing in inner.firings.values() {
            let alive_this_week = firing.ended_at.is_none_or(|ended| ended >= week_ago);
            if firing.started_at < quarter_ago && !alive_this_week {
                continue;
            }
            let entry = facts.entry(firing.monitor_id.clone()).or_default();
            if super::fired(firing) {
                if firing.started_at >= week_ago {
                    entry.fired_week += 1;
                }
                if firing.started_at >= quarter_ago {
                    entry.last_fired = entry.last_fired.max(Some(firing.started_at));
                }
                if firing.ended_at.is_none() {
                    entry.open += 1;
                }
            }
            // As PostgreSQL aggregates them: the firings whose details hold the key (`?`), each
            // with what `->` reads there, null when the details are not an object.
            if alive_this_week
                && super::details_hold_key(&firing.evaluation_details, "notification_errors")
            {
                entry.errors.push(
                    firing
                        .evaluation_details
                        .get("notification_errors")
                        .cloned()
                        .unwrap_or(Value::Null),
                );
            }
        }
        Ok(facts)
    }

    async fn last_fired(
        &self,
        monitor_ids: &[String],
    ) -> Result<BTreeMap<String, DateTime<Utc>>, StoreError> {
        let inner = self.lock()?;
        let mut last: BTreeMap<String, DateTime<Utc>> = BTreeMap::new();
        for firing in inner
            .firings
            .values()
            .filter(|f| monitor_ids.contains(&f.monitor_id) && super::fired(f))
        {
            let at = last
                .entry(firing.monitor_id.clone())
                .or_insert(firing.started_at);
            *at = (*at).max(firing.started_at);
        }
        Ok(last)
    }

    async fn firing_summary(
        &self,
        query: &FiringQuery,
        bucket_seconds: i64,
        slices: i64,
    ) -> Result<Vec<(i64, i64, i64)>, StoreError> {
        let Some(since) = query.since else {
            return Ok(Vec::new());
        };
        let listed = self
            .recent_firings(&FiringQuery {
                limit: u64::MAX,
                offset: 0,
                ..query.clone()
            })
            .await?;
        let width = bucket_seconds.max(1).saturating_mul(1_000_000);
        let mut counts: BTreeMap<i64, (i64, i64)> = BTreeMap::new();
        for row in &listed {
            let elapsed = (row.firing.started_at - since)
                .num_microseconds()
                .unwrap_or(i64::MAX);
            let slice = elapsed.div_euclid(width).min(slices - 1);
            let count = counts.entry(slice).or_default();
            count.0 += 1;
            if row.firing.ended_at.is_none() {
                count.1 += 1;
            }
        }
        Ok(counts
            .into_iter()
            .map(|(slice, (total, open))| (slice, total, open))
            .collect())
    }

    async fn firing_detail(
        &self,
        monitor_id: &str,
        firing_id: &str,
        query: &DetailQuery,
    ) -> Result<Option<FiringDetail>, StoreError> {
        let inner = self.lock()?;
        let Some(monitor) = inner.monitors.get(monitor_id).cloned() else {
            return Ok(None);
        };
        let Some(firing) = inner
            .firings
            .get(firing_id)
            .filter(|f| f.monitor_id == monitor_id)
            .cloned()
        else {
            return Ok(None);
        };
        let groups = inner.live_groups_among(&monitor.notification_group_ids);
        let mut ledger: Vec<NotificationRecord> = inner
            .notifications
            .iter()
            .filter(|n| n.monitor_id == monitor_id && n.firing_id.as_deref() == Some(firing_id))
            .cloned()
            .collect();
        ledger.sort_by(|a, b| a.sent_at.cmp(&b.sent_at).then_with(|| a.id.cmp(&b.id)));
        let mut queued: Vec<&QueuedDelivery> = inner
            .deliveries
            .iter()
            .filter(|d| d.firing_id == firing_id)
            .collect();
        queued.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let deliveries = queued
            .into_iter()
            .map(|d| DeliveryRecord {
                action: d.action.clone(),
                status: d.status.clone(),
                attempts: d.attempts,
                last_error_kind: d.last_error_kind.clone(),
                created_at: d.created_at,
                finished_at: d.finished_at,
            })
            .collect();
        let newest_first = |a: &FiringRecord, b: &FiringRecord| {
            b.started_at
                .cmp(&a.started_at)
                .then_with(|| b.id.cmp(&a.id))
        };
        let mut earlier: Vec<FiringRecord> = inner
            .firings
            .values()
            .filter(|f| {
                f.monitor_id == monitor_id
                    && f.fingerprint == firing.fingerprint
                    && f.started_at <= firing.started_at
                    && f.id != firing.id
                    && is_alert_row(f)
            })
            .cloned()
            .collect();
        earlier.sort_by(newest_first);
        earlier.truncate(usize::try_from(query.earlier).unwrap_or(usize::MAX));
        let start = firing.started_at - query.also_lead;
        let end = firing.ended_at.unwrap_or(query.now);
        let mut also: Vec<ListedFiring> = inner
            .firings
            .values()
            .filter(|f| {
                f.monitor_id != monitor_id
                    && f.started_at <= end
                    && f.ended_at.is_none_or(|ended| ended >= start)
                    && is_alert_row(f)
            })
            .filter_map(|f| {
                inner.live_monitor(&f.monitor_id).map(|m| ListedFiring {
                    firing: f.clone(),
                    monitor_name: m.name.clone(),
                    monitor_deleted: false,
                    monitor_severity: m.severity.clone(),
                })
            })
            .collect();
        also.sort_by(|a, b| newest_first(&a.firing, &b.firing));
        also.truncate(usize::try_from(query.also).unwrap_or(usize::MAX));
        Ok(Some(FiringDetail {
            monitor,
            firing,
            groups,
            ledger,
            deliveries,
            earlier,
            also,
        }))
    }

    async fn create_monitor(
        &self,
        monitor: MonitorRecord,
        groups: Option<GroupsCheck<'_>>,
    ) -> Result<MonitorCreated, StoreError> {
        let mut inner = self.lock()?;
        let mut monitor = monitor;
        if let Some(check) = groups {
            let found = inner.live_groups_among(&monitor.notification_group_ids);
            match check(&found) {
                Ok(ids) => monitor.notification_group_ids = ids,
                Err(refusal) => return Ok(MonitorCreated::Refused(refusal)),
            }
        }
        if inner.monitor_name_taken(&monitor.name, None) {
            return Ok(MonitorCreated::NameTaken);
        }
        inner.monitors.insert(monitor.id.clone(), monitor.clone());
        Ok(MonitorCreated::Created(Box::new(monitor)))
    }

    async fn update_monitor(
        &self,
        id: &str,
        change: MonitorChange<'_>,
    ) -> Result<MonitorChanged, StoreError> {
        let mut inner = self.lock()?;
        if inner.held_guards.contains(id) {
            return Ok(MonitorChanged::Busy);
        }
        let Some(current) = inner.live_monitor(id).cloned() else {
            return Ok(MonitorChanged::NotFound);
        };
        if !current.same_authoring(change.expected)
            || change
                .expected_updated_at
                .is_some_and(|at| at != current.updated_at)
        {
            return Ok(MonitorChanged::Changed);
        }
        let mut changed = change.changed;
        if let Some(check) = change.groups {
            let found = inner.live_groups_among(&changed.notification_group_ids);
            match check(&found) {
                Ok(ids) => changed.notification_group_ids = ids,
                Err(refusal) => return Ok(MonitorChanged::Refused(refusal)),
            }
        }
        if changed.name != current.name && inner.monitor_name_taken(&changed.name, Some(id)) {
            return Ok(MonitorChanged::NameTaken);
        }
        // The authoring columns only: the evaluator's columns stay as they are now.
        let mut written = current.clone();
        written.name = changed.name;
        written.description = changed.description;
        written.severity = changed.severity;
        written.source_type = changed.source_type;
        written.source_config = changed.source_config;
        written.evaluation_window_seconds = changed.evaluation_window_seconds;
        written.cadence_seconds = changed.cadence_seconds;
        written.threshold = changed.threshold;
        written.for_seconds = changed.for_seconds;
        written.recovery_for_seconds = changed.recovery_for_seconds;
        written.enabled = changed.enabled;
        written.silenced_until = changed.silenced_until;
        written.labels = changed.labels;
        written.group_by_keys = changed.group_by_keys;
        written.delivery_configs = changed.delivery_configs;
        written.notification_group_ids = changed.notification_group_ids;
        written.no_data_behavior = changed.no_data_behavior;
        written.no_data_threshold_seconds = changed.no_data_threshold_seconds;
        written.group_expiry_seconds = changed.group_expiry_seconds;
        written.updated_by = changed.updated_by;
        written.updated_at = change.now;
        inner.monitors.insert(id.to_owned(), written);
        if change.retire_holds {
            inner.retire_holds(id, change.now);
        }
        inner.close_firings(id, &change.close, change.now);
        Ok(inner
            .live_monitor(id)
            .cloned()
            .map_or(MonitorChanged::NotFound, |monitor| {
                MonitorChanged::Updated(Box::new(monitor))
            }))
    }

    async fn delete_monitor(&self, id: &str, now: DateTime<Utc>) -> Result<bool, StoreError> {
        let mut inner = self.lock()?;
        if inner.live_monitor(id).is_none() {
            return Ok(false);
        }
        inner.close_firings(
            id,
            &CloseFirings::All {
                reason: "monitor_deleted",
            },
            now,
        );
        if let Some(monitor) = inner.monitors.get_mut(id) {
            monitor.deleted_at = Some(now);
            monitor.updated_at = now;
        }
        Ok(true)
    }

    async fn silence_monitor(
        &self,
        silence: SilenceRecord,
        updated_by: Option<String>,
    ) -> Result<SilenceChanged<SilenceRecord>, StoreError> {
        let mut inner = self.lock()?;
        if inner.held_guards.contains(&silence.monitor_id) {
            return Ok(SilenceChanged::Busy);
        }
        if inner.live_monitor(&silence.monitor_id).is_none() {
            return Ok(SilenceChanged::NotFound);
        }
        inner.silences.push(silence.clone());
        if let Some(monitor) = inner.monitors.get_mut(&silence.monitor_id) {
            monitor.silenced_until = Some(silence.silenced_until);
            monitor.updated_at = silence.created_at;
            if updated_by.is_some() {
                monitor.updated_by = updated_by;
            }
        }
        Ok(SilenceChanged::Done(silence))
    }

    async fn write_guard_busy(&self, monitor_id: &str) -> Result<bool, StoreError> {
        Ok(self.lock()?.held_guards.contains(monitor_id))
    }

    async fn unsilence_monitor(
        &self,
        id: &str,
        now: DateTime<Utc>,
    ) -> Result<SilenceChanged<bool>, StoreError> {
        let mut inner = self.lock()?;
        if inner.held_guards.contains(id) {
            return Ok(SilenceChanged::Busy);
        }
        let Some(monitor) = inner.live_monitor(id).cloned() else {
            return Ok(SilenceChanged::NotFound);
        };
        let was_silenced = monitor.silenced_until.is_some_and(|until| until > now);
        let mut ended = 0;
        for silence in inner
            .silences
            .iter_mut()
            .filter(|s| s.monitor_id == id && s.silenced_until > now)
        {
            silence.silenced_until = now;
            silence.updated_at = now;
            ended += 1;
        }
        if let Some(monitor) = inner.monitors.get_mut(id) {
            monitor.silenced_until = None;
            monitor.updated_at = now;
        }
        Ok(SilenceChanged::Done(was_silenced || ended > 0))
    }

    async fn monitor_firings(
        &self,
        monitor_id: &str,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<FiringRecord>, StoreError> {
        let inner = self.lock()?;
        let mut firings: Vec<FiringRecord> = inner
            .firings
            .values()
            .filter(|f| f.monitor_id == monitor_id)
            .cloned()
            .collect();
        firings.sort_by(|a, b| {
            b.started_at
                .cmp(&a.started_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(firings
            .into_iter()
            .skip(offset as usize)
            .take(limit as usize)
            .collect())
    }

    async fn recent_firings(&self, query: &FiringQuery) -> Result<Vec<ListedFiring>, StoreError> {
        let inner = self.lock()?;
        let search = query.search.as_deref().map(pg_lower);
        let mut firings: Vec<ListedFiring> = inner
            .firings
            .values()
            .filter(|f| {
                query
                    .monitor_id
                    .as_deref()
                    .is_none_or(|m| f.monitor_id == m)
            })
            .filter(|f| !query.open_only || f.ended_at.is_none())
            .filter(|f| query.since.is_none_or(|since| f.started_at >= since))
            .filter(|f| query.until.is_none_or(|until| f.started_at <= until))
            .filter(|f| query.states.is_empty() || query.states.contains(&f.state))
            .filter(|f| !query.alerts_only || is_alert_row(f))
            .filter(|f| {
                query
                    .no_data_alert
                    .is_none_or(|wanted| opened_by_silence(f) == wanted)
            })
            .filter_map(|f| {
                let monitor = inner
                    .monitors
                    .get(&f.monitor_id)
                    .filter(|m| query.include_deleted || m.deleted_at.is_none())?;
                let severity_wanted =
                    query.severities.is_empty() || query.severities.contains(&monitor.severity);
                let found = search.as_deref().is_none_or(|needle| {
                    pg_lower(&monitor.name).contains(needle)
                        || pg_lower(&jsonb_text(&f.group_dimensions)).contains(needle)
                });
                (severity_wanted && found).then(|| ListedFiring {
                    firing: f.clone(),
                    monitor_name: monitor.name.clone(),
                    monitor_deleted: monitor.deleted_at.is_some(),
                    monitor_severity: monitor.severity.clone(),
                })
            })
            .collect();
        firings.sort_by(|a, b| {
            b.firing
                .started_at
                .cmp(&a.firing.started_at)
                .then_with(|| b.firing.id.cmp(&a.firing.id))
        });
        Ok(firings
            .into_iter()
            .skip(query.offset as usize)
            .take(query.limit as usize)
            .collect())
    }

    async fn overlapping_firings(
        &self,
        monitor_id: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        limit: u64,
    ) -> Result<Vec<FiringRecord>, StoreError> {
        let inner = self.lock()?;
        let mut firings: Vec<FiringRecord> = inner
            .firings
            .values()
            .filter(|f| f.monitor_id == monitor_id && f.started_at <= end)
            .filter(|f| f.ended_at.is_none_or(|ended| ended >= start))
            .cloned()
            .collect();
        firings.sort_by(|a, b| {
            b.started_at
                .cmp(&a.started_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        firings.truncate(limit as usize);
        Ok(firings)
    }

    async fn resolve_firing(
        &self,
        monitor_id: &str,
        firing_id: &str,
        details: Value,
        now: DateTime<Utc>,
    ) -> Result<FiringResolved, StoreError> {
        let mut inner = self.lock()?;
        Ok(inner.resolve_firing(monitor_id, firing_id, &details, now))
    }

    async fn redispatch_firing(
        &self,
        monitor_id: &str,
        firing_id: &str,
        now: DateTime<Utc>,
    ) -> Result<FiringRedispatched, StoreError> {
        let mut inner = self.lock()?;
        Ok(inner.redispatch_firing(monitor_id, firing_id, now))
    }
}

/// One row of a recorded case, read column by column.
struct Row<'a> {
    table: &'a str,
    columns: &'a serde_json::Map<String, Value>,
}

impl<'a> Row<'a> {
    fn new(table: &'a str, row: &'a Value) -> Result<Row<'a>, String> {
        let columns = row
            .as_object()
            .ok_or_else(|| format!("stored.{table}: each row is an object"))?;
        Ok(Row { table, columns })
    }

    fn problem(&self, column: &str, what: &str) -> String {
        format!("stored.{}.{column}: {what}", self.table)
    }

    fn text(&self, column: &str) -> Result<String, String> {
        self.columns
            .get(column)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| self.problem(column, "a string is required"))
    }

    fn text_or(&self, column: &str, default: &str) -> Result<String, String> {
        match self.columns.get(column) {
            None => Ok(default.to_owned()),
            Some(_) => self.text(column),
        }
    }

    fn optional_text(&self, column: &str) -> Result<Option<String>, String> {
        match self.columns.get(column) {
            None | Some(Value::Null) => Ok(None),
            Some(_) => self.text(column).map(Some),
        }
    }

    fn time(&self, column: &str) -> Result<DateTime<Utc>, String> {
        let text = self.text(column)?;
        DateTime::parse_from_rfc3339(&text)
            .map(|at| at.with_timezone(&Utc))
            .map_err(|e| self.problem(column, &e.to_string()))
    }

    fn optional_time(&self, column: &str) -> Result<Option<DateTime<Utc>>, String> {
        match self.columns.get(column) {
            None | Some(Value::Null) => Ok(None),
            Some(_) => self.time(column).map(Some),
        }
    }

    fn int_or(&self, column: &str, default: i64) -> Result<i64, String> {
        match self.columns.get(column) {
            None => Ok(default),
            Some(value) => value
                .as_i64()
                .ok_or_else(|| self.problem(column, "a whole number is required")),
        }
    }

    fn bool_or(&self, column: &str, default: bool) -> Result<bool, String> {
        match self.columns.get(column) {
            None => Ok(default),
            Some(value) => value
                .as_bool()
                .ok_or_else(|| self.problem(column, "true or false is required")),
        }
    }

    fn json_or(&self, column: &str, default: Value) -> Value {
        self.columns.get(column).cloned().unwrap_or(default)
    }

    fn list(&self, column: &str) -> Result<Vec<Value>, String> {
        match self.columns.get(column) {
            None => Ok(Vec::new()),
            Some(Value::Array(items)) => Ok(items.clone()),
            Some(_) => Err(self.problem(column, "a list is required")),
        }
    }

    fn texts(&self, column: &str) -> Result<Vec<String>, String> {
        self.list(column)?
            .into_iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| self.problem(column, "a list of strings is required"))
            })
            .collect()
    }

    fn group(&self) -> Result<GroupRecord, String> {
        let created_at = self.time("createdAt")?;
        Ok(GroupRecord {
            id: self.text("id")?,
            name: self.text("name")?,
            description: self.optional_text("description")?,
            destinations: self.list("destinations")?,
            deleted_at: self.optional_time("deletedAt")?,
            created_by: self.optional_text("createdBy")?,
            updated_by: self.optional_text("updatedBy")?,
            created_at,
            updated_at: self.optional_time("updatedAt")?.unwrap_or(created_at),
        })
    }

    fn monitor(&self) -> Result<MonitorRecord, String> {
        let created_at = self.time("createdAt")?;
        Ok(MonitorRecord {
            id: self.text("id")?,
            name: self.text("name")?,
            description: self.optional_text("description")?,
            severity: self.text_or("severity", "warning")?,
            source_type: self.text("sourceType")?,
            source_config: self.json_or("sourceConfig", Value::Object(Default::default())),
            evaluation_window_seconds: self.int_or("evaluationWindowSeconds", 300)?,
            cadence_seconds: self.int_or("cadenceSeconds", 60)?,
            threshold: self.json_or("threshold", Value::Object(Default::default())),
            for_seconds: self.int_or("forSeconds", 0)?,
            recovery_for_seconds: self.int_or("recoveryForSeconds", 0)?,
            enabled: self.bool_or("enabled", true)?,
            silenced_until: self.optional_time("silencedUntil")?,
            current_state: self.text_or("currentState", "inactive")?,
            next_eval_at: self.optional_time("nextEvalAt")?.unwrap_or(created_at),
            last_evaluated_at: self.optional_time("lastEvaluatedAt")?,
            labels: self.json_or("labels", Value::Object(Default::default())),
            group_by_keys: self.texts("groupByKeys")?,
            delivery_configs: self.list("deliveryConfigs")?,
            notification_group_ids: self.texts("notificationGroupIds")?,
            no_data_behavior: self.text_or("noDataBehavior", "ignore")?,
            no_data_threshold_seconds: self.int_or("noDataThresholdSeconds", 600)?,
            group_expiry_seconds: self.int_or("groupExpirySeconds", 86_400)?,
            deleted_at: self.optional_time("deletedAt")?,
            created_by: self.optional_text("createdBy")?,
            updated_by: self.optional_text("updatedBy")?,
            created_at,
            updated_at: self.optional_time("updatedAt")?.unwrap_or(created_at),
            failed_checks_in_a_row: self.int_or("failedChecksInARow", 0)?,
            last_check_error: self.optional_text("lastCheckError")?,
            unhealthy_since: self.optional_time("unhealthySince")?,
        })
    }

    fn optional_float(&self, column: &str) -> Result<Option<f64>, String> {
        match self.columns.get(column) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_f64()
                .map(Some)
                .ok_or_else(|| self.problem(column, "a number is required")),
        }
    }

    fn firing(&self) -> Result<FiringRecord, String> {
        let started_at = self.time("startedAt")?;
        Ok(FiringRecord {
            id: self.text("id")?,
            monitor_id: self.text("monitorId")?,
            state: self.text("state")?,
            started_at,
            ended_at: self.optional_time("endedAt")?,
            query_value: self.optional_float("queryValue")?,
            evaluation_details: self
                .json_or("evaluationDetails", Value::Object(Default::default())),
            group_dimensions: self.json_or("groupDimensions", Value::Object(Default::default())),
            fingerprint: self.text_or("fingerprint", "")?,
            created_at: self.optional_time("createdAt")?.unwrap_or(started_at),
            updated_at: self.optional_time("updatedAt")?.unwrap_or(started_at),
        })
    }

    fn silence(&self) -> Result<SilenceRecord, String> {
        let created_at = self.time("createdAt")?;
        Ok(SilenceRecord {
            id: self.text("id")?,
            monitor_id: self.text("monitorId")?,
            silenced_until: self.time("silencedUntil")?,
            reason: self.optional_text("reason")?,
            created_by: self.optional_text("createdBy")?,
            created_at,
            updated_at: self.optional_time("updatedAt")?.unwrap_or(created_at),
        })
    }

    fn notification(&self) -> Result<NotificationRecord, String> {
        Ok(NotificationRecord {
            id: self.text("id")?,
            monitor_id: self.text("monitorId")?,
            firing_id: self.optional_text("firingId")?,
            fingerprint: self.text_or("fingerprint", "")?,
            receiver_type: self.text_or("receiverType", "webhook")?,
            receiver_key: self.text("receiverKey")?,
            sent_at: self.time("sentAt")?,
        })
    }

    fn delivery(&self) -> Result<QueuedDelivery, String> {
        Ok(QueuedDelivery {
            id: self.text_or("id", &uuid::Uuid::new_v4().to_string())?,
            monitor_id: self.text("monitorId")?,
            firing_id: self.text("firingId")?,
            action: self.text("action")?,
            status: self.text_or("status", DELIVERY_PENDING)?,
            lease_until: self.optional_time("leaseUntil")?,
            attempts: self.int_or("attempts", 0)?,
            last_error_kind: self.optional_text("lastErrorKind")?,
            created_at: self.optional_time("createdAt")?.unwrap_or_else(Utc::now),
            finished_at: self.optional_time("finishedAt")?,
        })
    }

    fn band(&self) -> Result<AnomalyBandRecord, String> {
        Ok(AnomalyBandRecord {
            monitor_id: self.text("monitorId")?,
            group_key: self.text_or("groupKey", "")?,
            slot: self.int_or("slot", 0)?,
            monitor_version: self.text("monitorVersion")?,
            center: self.float("center")?,
            spread: self.float("spread")?,
            model: self.text("model")?,
            samples: self.int_or("samples", 0)?,
            trained_at: self.time("trainedAt")?,
        })
    }

    fn float(&self, column: &str) -> Result<f64, String> {
        self.optional_float(column)?
            .ok_or_else(|| self.problem(column, "a number"))
    }

    fn row_cursor(&self) -> Result<(String, RowCursorRecord), String> {
        Ok((
            self.text("monitorId")?,
            RowCursorRecord {
                ingested_at_us: self.int_or("ingestedAtUs", 0)?,
                row_hash: self.optional_text("rowHash")?,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ApiError;
    use chrono::TimeZone;
    use serde_json::json;

    #[test]
    fn group_values_read_as_postgresql_writes_jsonb_text() {
        let value = json!({
            "region": "EU",
            "http.route": "/a\"b",
            "aa": "x\\y",
            "b": "tab\tnl\nctl\u{1}é",
            "é": 1.5,
            "c": [true, null, {"z": 1, "a": "q"}],
        });
        // As `SELECT '<the same object>'::jsonb::text` answers on PostgreSQL 16.
        assert_eq!(
            jsonb_text(&value),
            "{\"b\": \"tab\\tnl\\nctl\\u0001é\", \"c\": [true, null, {\"a\": \"q\", \"z\": 1}], \
             \"aa\": \"x\\\\y\", \"é\": 1.5, \"region\": \"EU\", \"http.route\": \"/a\\\"b\"}"
        );
        assert_eq!(jsonb_text(&json!({})), "{}");
    }

    #[test]
    fn text_lowers_as_postgresql_lowers_it_for_ilike() {
        // As `SELECT lower(...)` answers in a UTF-8 database with the `en_US.utf8` locale.
        assert_eq!(
            pg_lower("İSTANBUL ΣΑΣ ẞ ǅ Ꭰ ＡＢ \u{212a}"),
            "istanbul σασ ß ǆ ꭰ ａｂ k"
        );
    }

    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_800_000_000 + seconds, 0).unwrap()
    }

    /// A monitor with an announced firing, a pending one never announced, an open no-data range
    /// and an unhealthy episode.
    fn store() -> MemoryMonitorStore {
        let store = MemoryMonitorStore::new();
        store
            .load(&json!({
                "monitors": [{"id": "m1", "name": "Checkout errors", "sourceType": "condition",
                              "createdAt": "2027-01-15T08:00:00Z"}],
                "firings": [
                    {"id": "f1", "monitorId": "m1", "state": "firing",
                     "startedAt": "2027-01-15T08:01:00Z", "evaluationDetails": {"value": 12},
                     "groupDimensions": {"region": "eu"}},
                    {"id": "f2", "monitorId": "m1", "state": "pending",
                     "startedAt": "2027-01-15T08:02:00Z", "groupDimensions": {"service.name": "a"}},
                    {"id": "f3", "monitorId": "m1", "state": "no_data",
                     "startedAt": "2027-01-15T08:03:00Z"},
                    {"id": "f4", "monitorId": "m1", "state": "unhealthy",
                     "startedAt": "2027-01-15T08:04:00Z"}
                ],
                "notifications": [
                    {"id": "n1", "monitorId": "m1", "firingId": "f1",
                     "receiverKey": "webhook:https://hooks.example.com/x:firing",
                     "sentAt": "2027-01-15T08:01:05Z"},
                    {"id": "n2", "monitorId": "m1", "firingId": "f2",
                     "receiverKey": "webhook:https://hooks.example.com/x:resolved",
                     "sentAt": "2027-01-15T08:02:05Z"}
                ]
            }))
            .unwrap();
        store
    }

    fn firing(store: &MemoryMonitorStore, id: &str) -> FiringRecord {
        store.firings().into_iter().find(|f| f.id == id).unwrap()
    }

    #[tokio::test]
    async fn turning_a_monitor_off_closes_its_firings_and_queues_one_all_clear() {
        let store = store();
        let read = store.monitor("m1").await.unwrap().unwrap();
        let mut off = read.clone();
        off.enabled = false;
        let changed = store
            .update_monitor(
                "m1",
                MonitorChange {
                    expected: &read,
                    expected_updated_at: None,
                    changed: off,
                    groups: None,
                    retire_holds: false,
                    close: CloseFirings::All {
                        reason: "monitor_disabled",
                    },
                    now: at(60),
                },
            )
            .await
            .unwrap();
        let MonitorChanged::Updated(monitor) = changed else {
            panic!("not updated: {changed:?}");
        };
        assert_eq!(monitor.current_state, "resolved");
        assert_eq!(monitor.last_evaluated_at, Some(at(60)));
        assert_eq!(monitor.next_eval_at, at(120));
        let f1 = firing(&store, "f1");
        assert_eq!((f1.state.as_str(), f1.ended_at), ("resolved", Some(at(60))));
        assert_eq!(
            f1.evaluation_details,
            json!({"value": 12, "resolved_reason": "monitor_disabled"})
        );
        assert_eq!(firing(&store, "f2").state, "resolved");
        let f3 = firing(&store, "f3");
        assert_eq!((f3.state.as_str(), f3.ended_at), ("no_data", Some(at(60))));
        assert_eq!(
            f3.evaluation_details,
            json!({"closed_reason": "monitor_disabled"})
        );
        assert_eq!(firing(&store, "f4").state, "resolved");
        // Only the firing a receiver was paged about owes an all-clear, and only once.
        let queued = |store: &MemoryMonitorStore| {
            store
                .deliveries()
                .into_iter()
                .map(|d| (d.firing_id, d.action))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            queued(&store),
            [("f1".to_owned(), DISPATCH_RESOLVED.to_owned())]
        );
        assert!(store.delete_monitor("m1", at(70)).await.unwrap());
        assert_eq!(queued(&store).len(), 1);
        assert_eq!(store.monitor("m1").await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_change_of_group_keys_closes_the_other_groups_only() {
        let store = store();
        let read = store.monitor("m1").await.unwrap().unwrap();
        let mut regrouped = read.clone();
        regrouped.group_by_keys = vec!["service.name".into()];
        store
            .update_monitor(
                "m1",
                MonitorChange {
                    expected: &read,
                    expected_updated_at: None,
                    changed: regrouped,
                    groups: None,
                    retire_holds: false,
                    close: CloseFirings::OutsideKeys {
                        keys: vec!["service.name".into()],
                        reason: "monitor_grouping_changed",
                    },
                    now: at(60),
                },
            )
            .await
            .unwrap();
        assert_eq!(firing(&store, "f1").state, "resolved");
        assert_eq!(firing(&store, "f2").ended_at, None);
        assert_eq!(firing(&store, "f3").ended_at, None);
        assert_eq!(firing(&store, "f4").ended_at, None);
        assert_eq!(
            store.monitor("m1").await.unwrap().unwrap().current_state,
            "pending"
        );
        assert_eq!(store.deliveries().len(), 1);
    }

    /// `(firing, action, status)` of every queued delivery.
    fn queued(store: &MemoryMonitorStore) -> Vec<(String, String, String)> {
        store
            .deliveries()
            .into_iter()
            .map(|d| (d.firing_id, d.action, d.status))
            .collect()
    }

    fn row(firing: &str, action: &str, status: &str) -> (String, String, String) {
        (firing.to_owned(), action.to_owned(), status.to_owned())
    }

    #[tokio::test]
    async fn a_redispatch_queues_an_open_firings_page_for_every_receiver_again() {
        let store = store();
        // f1's page went out and a reminder of it waits; a send of f4's notice is in flight.
        store
            .load(&json!({"deliveries": [
                {"monitorId": "m1", "firingId": "f1", "action": "DISPATCH_FIRING",
                 "status": "delivered"},
                {"monitorId": "m1", "firingId": "f1", "action": "DISPATCH_REPEAT"},
                {"monitorId": "m1", "firingId": "f4", "action": "DISPATCH_FIRING",
                 "leaseUntil": "2027-01-15T09:00:00Z"}
            ]}))
            .unwrap();
        let FiringRedispatched::Queued { firing, action } =
            store.redispatch_firing("m1", "f1", at(60)).await.unwrap()
        else {
            panic!("not queued");
        };
        assert_eq!((firing.id.as_str(), action), ("f1", DISPATCH_FIRING));
        assert_eq!(firing.ended_at, None);
        assert_eq!(
            queued(&store),
            [
                row("f1", DISPATCH_FIRING, "pending"),
                row("f1", DISPATCH_REPEAT, "dropped"),
                row("f4", DISPATCH_FIRING, "pending"),
            ]
        );
        // The ledger is left as it is: the receiver paged stays owed the all-clear.
        let ledger: Vec<String> = store
            .notifications()
            .into_iter()
            .map(|n| n.receiver_key)
            .collect();
        assert_eq!(
            ledger,
            [
                "webhook:https://hooks.example.com/x:firing",
                "webhook:https://hooks.example.com/x:resolved"
            ]
        );
        // Again before the evaluator sent it: still the one row.
        store.redispatch_firing("m1", "f1", at(61)).await.unwrap();
        assert_eq!(queued(&store).len(), 3);
        // A pending firing that never paged gets a page row of its own.
        assert!(matches!(
            store.redispatch_firing("m1", "f2", at(62)).await.unwrap(),
            FiringRedispatched::Queued {
                action: DISPATCH_FIRING,
                ..
            }
        ));
        assert_eq!(queued(&store)[3], row("f2", DISPATCH_FIRING, "pending"));
        // While a send of f4 holds its lease nothing changes; once the lease has run out, the row
        // is pending again and no longer held.
        assert!(matches!(
            store.redispatch_firing("m1", "f4", at(63)).await.unwrap(),
            FiringRedispatched::Sending
        ));
        assert!(store.deliveries()[2].lease_until.is_some());
        assert!(matches!(
            store
                .redispatch_firing("m1", "f4", at(3_601))
                .await
                .unwrap(),
            FiringRedispatched::Queued { .. }
        ));
        assert_eq!(store.deliveries()[2].lease_until, None);
        // Of another monitor, of no monitor, no such firing.
        store
            .load(
                &json!({"monitors": [{"id": "m2", "name": "Other", "sourceType": "condition",
                                        "createdAt": "2027-01-15T08:00:00Z"}]}),
            )
            .unwrap();
        for (monitor, firing) in [("m2", "f1"), ("nope", "f1"), ("m1", "nope")] {
            assert!(matches!(
                store
                    .redispatch_firing(monitor, firing, at(64))
                    .await
                    .unwrap(),
                FiringRedispatched::NotFound
            ));
        }
    }

    #[tokio::test]
    async fn a_redispatch_queues_a_closed_firings_all_clear_where_it_is_missing() {
        let store = store();
        // f1 closes by hand: its all-clear is queued, and is sent (as an evaluator would mark it).
        store
            .resolve_firing("m1", "f1", json!({"resolved_reason": "manual"}), at(60))
            .await
            .unwrap();
        store.inner.lock().unwrap().deliveries[0].status = "delivered".into();
        let FiringRedispatched::Queued { firing, action } =
            store.redispatch_firing("m1", "f1", at(70)).await.unwrap()
        else {
            panic!("not queued");
        };
        assert_eq!((firing.ended_at, action), (Some(at(60)), DISPATCH_RESOLVED));
        assert_eq!(queued(&store), [row("f1", DISPATCH_RESOLVED, "pending")]);
        // The ledger stays: a receiver with its all-clear recorded is skipped by the evaluator.
        assert_eq!(store.notifications().len(), 2);
        // A closed firing no receiver was paged about has no all-clear to send.
        store
            .load(
                &json!({"firings": [{"id": "f5", "monitorId": "m1", "state": "resolved",
                                       "startedAt": "2027-01-15T08:05:00Z",
                                       "endedAt": "2027-01-15T08:06:00Z"}]}),
            )
            .unwrap();
        assert!(matches!(
            store.redispatch_firing("m1", "f5", at(80)).await.unwrap(),
            FiringRedispatched::NeverAnnounced
        ));
        // A deleted monitor's firing still has its all-clear queued again.
        assert!(store.delete_monitor("m1", at(90)).await.unwrap());
        assert!(matches!(
            store.redispatch_firing("m1", "f1", at(100)).await.unwrap(),
            FiringRedispatched::Queued {
                action: DISPATCH_RESOLVED,
                ..
            }
        ));
        assert_eq!(queued(&store), [row("f1", DISPATCH_RESOLVED, "pending")]);
    }

    #[tokio::test]
    async fn a_change_from_a_stale_read_is_refused() {
        let store = store();
        let read = store.monitor("m1").await.unwrap().unwrap();
        let mut renamed = read.clone();
        renamed.name = "Checkout failures".into();
        let mut stale = read.clone();
        stale.name = "Elsewhere".into();
        let change = |expected, changed| MonitorChange {
            expected,
            expected_updated_at: None,
            changed,
            groups: None,
            retire_holds: false,
            close: CloseFirings::None,
            now: at(60),
        };
        let held_at = |at_time, changed| MonitorChange {
            expected_updated_at: Some(at_time),
            ..change(&read, changed)
        };
        assert!(matches!(
            store
                .update_monitor("m1", held_at(at(1), renamed.clone()))
                .await
                .unwrap(),
            MonitorChanged::Changed
        ));
        assert!(matches!(
            store
                .update_monitor("m1", held_at(read.updated_at, renamed.clone()))
                .await
                .unwrap(),
            MonitorChanged::Updated(_)
        ));
        assert!(matches!(
            store
                .update_monitor("m1", change(&read, stale))
                .await
                .unwrap(),
            MonitorChanged::Changed
        ));
        assert!(matches!(
            store
                .update_monitor("nope", change(&read, renamed))
                .await
                .unwrap(),
            MonitorChanged::NotFound
        ));
    }

    #[tokio::test]
    async fn a_monitor_whose_guard_a_check_holds_is_not_changed_but_may_be_deleted() {
        let store = store();
        store
            .load(&json!({"monitorWriteGuards": [{"monitorId": "m1"}]}))
            .unwrap();
        let read = store.monitor("m1").await.unwrap().unwrap();
        let mut renamed = read.clone();
        renamed.name = "Checkout failures".into();
        let change = MonitorChange {
            expected: &read,
            expected_updated_at: None,
            changed: renamed,
            groups: None,
            retire_holds: false,
            close: CloseFirings::None,
            now: at(60),
        };
        assert!(matches!(
            store.update_monitor("m1", change).await.unwrap(),
            MonitorChanged::Busy
        ));
        let silence = SilenceRecord {
            id: "s1".into(),
            monitor_id: "m1".into(),
            silenced_until: at(3_600),
            reason: None,
            created_by: None,
            created_at: at(60),
            updated_at: at(60),
        };
        assert_eq!(
            store.silence_monitor(silence, None).await.unwrap(),
            SilenceChanged::Busy
        );
        assert_eq!(
            store.unsilence_monitor("m1", at(60)).await.unwrap(),
            SilenceChanged::Busy
        );
        assert_eq!(store.monitor("m1").await.unwrap(), Some(read));
        assert!(store.silences().is_empty());
        // A delete takes no guard, as in the hosted API.
        assert!(store.delete_monitor("m1", at(90)).await.unwrap());
    }

    /// Groups g1 to g4, g3 deleted, each with one webhook; monitors "b" [g2, g1] with its own
    /// webhook, "a" [g1], "c" [g2], and a deleted one that attaches g1.
    fn groups_store() -> MemoryMonitorStore {
        let store = MemoryMonitorStore::new();
        let hook = |n: u32| json!([{"type": "webhook", "config": {"url": format!("https://g{n}.example.com/in")}}]);
        store
            .load(&json!({
                "notificationGroups": [
                    {"id": "g1", "name": "One", "destinations": hook(1), "createdAt": "2027-01-15T08:00:00Z"},
                    {"id": "g2", "name": "Two", "destinations": hook(2), "createdAt": "2027-01-15T08:00:00Z"},
                    {"id": "g3", "name": "Three", "destinations": hook(3), "createdAt": "2027-01-15T08:00:00Z",
                     "deletedAt": "2027-01-15T09:00:00Z"},
                    {"id": "g4", "name": "Four", "destinations": hook(4), "createdAt": "2027-01-15T08:00:00Z"}
                ],
                "monitors": [
                    {"id": "mb", "name": "b", "sourceType": "condition", "createdAt": "2027-01-15T08:00:00Z",
                     "notificationGroupIds": ["g2", "g1"], "labels": {"team": "payments"},
                     "deliveryConfigs": [{"type": "webhook", "config": {"url": "https://b.example.com/in"}}]},
                    {"id": "ma", "name": "a", "sourceType": "condition", "createdAt": "2027-01-15T08:00:00Z",
                     "notificationGroupIds": ["g1"]},
                    {"id": "mc", "name": "c", "sourceType": "condition", "createdAt": "2027-01-15T08:00:00Z",
                     "notificationGroupIds": ["g2"]},
                    {"id": "md", "name": "d", "sourceType": "condition", "createdAt": "2027-01-15T08:00:00Z",
                     "notificationGroupIds": ["g1"], "deletedAt": "2027-01-15T09:00:00Z"}
                ]
            }))
            .unwrap();
        store
    }

    fn group_ids(store: &MemoryMonitorStore, id: &str) -> Vec<String> {
        let monitor = store.monitors().into_iter().find(|m| m.id == id).unwrap();
        monitor.notification_group_ids
    }

    #[tokio::test]
    async fn a_move_keeps_each_monitors_other_groups_adds_those_it_lacks_and_deletes_the_group() {
        let store = groups_store();
        let targets = vec!["g4".to_owned(), "g2".to_owned()];
        let seen = Mutex::new(Vec::new());
        let check = |moving: &[MovingMonitor]| {
            seen.lock().unwrap().extend(moving.iter().map(|m| {
                let live: Vec<String> = m.groups.iter().map(|g| g.id.clone()).collect();
                (
                    m.name.clone(),
                    m.group_ids.clone(),
                    live,
                    m.delivery_configs.len(),
                    m.labels.clone(),
                )
            }));
            Ok(())
        };
        let moved = store
            .move_and_delete_group("g1", &targets, &check, Some("someone"), at(60))
            .await
            .unwrap();
        let GroupMoved::Moved { monitors } = moved else {
            panic!("not moved: {moved:?}");
        };
        let ids = |list: &[&str]| {
            list.iter()
                .map(|g| (*g).to_owned())
                .collect::<Vec<String>>()
        };
        assert_eq!(
            monitors,
            vec![
                ("ma".to_owned(), "a".to_owned()),
                ("mb".to_owned(), "b".to_owned())
            ]
        );
        // The check saw each monitor's groups after the move, the live groups among them, and its
        // labels as stored.
        assert_eq!(
            seen.into_inner().unwrap(),
            vec![
                (
                    "a".to_owned(),
                    ids(&["g4", "g2"]),
                    ids(&["g4", "g2"]),
                    0,
                    json!({})
                ),
                (
                    "b".to_owned(),
                    ids(&["g2", "g4"]),
                    ids(&["g2", "g4"]),
                    1,
                    json!({"team": "payments"})
                ),
            ]
        );
        assert_eq!(group_ids(&store, "ma"), ids(&["g4", "g2"]));
        assert_eq!(group_ids(&store, "mb"), ids(&["g2", "g4"]));
        assert_eq!(group_ids(&store, "mc"), ids(&["g2"]));
        // A deleted monitor keeps what it had.
        assert_eq!(group_ids(&store, "md"), ids(&["g1"]));
        let moved_monitor = store.monitors().into_iter().find(|m| m.id == "ma").unwrap();
        assert_eq!(moved_monitor.updated_at, at(60));
        assert_eq!(moved_monitor.updated_by.as_deref(), Some("someone"));
        let group = store.groups().into_iter().find(|g| g.id == "g1").unwrap();
        assert_eq!(group.deleted_at, Some(at(60)));
        assert_eq!(group.updated_by.as_deref(), Some("someone"));
        assert!(matches!(
            store
                .move_and_delete_group("g1", &targets, &check_nothing, None, at(90))
                .await
                .unwrap(),
            GroupMoved::NotFound
        ));
    }

    fn check_nothing(_: &[MovingMonitor]) -> Result<(), ApiError> {
        Ok(())
    }

    #[tokio::test]
    async fn a_move_refused_or_to_groups_not_live_changes_nothing() {
        let store = groups_store();
        let before = (store.monitors(), store.groups());
        let unknown = vec!["g9".to_owned(), "g2".to_owned(), "g3".to_owned()];
        match store
            .move_and_delete_group("g1", &unknown, &check_nothing, None, at(60))
            .await
            .unwrap()
        {
            GroupMoved::UnknownTargets(missing) => {
                assert_eq!(missing, vec!["g9".to_owned(), "g3".to_owned()])
            }
            other => panic!("not refused: {other:?}"),
        }
        let refuse = |_: &[MovingMonitor]| Err(ApiError::internal());
        assert!(matches!(
            store
                .move_and_delete_group("g1", &["g2".to_owned()], &refuse, None, at(60))
                .await
                .unwrap(),
            GroupMoved::Refused(_)
        ));
        assert_eq!((store.monitors(), store.groups()), before);
        assert!(matches!(
            store
                .move_and_delete_group("g3", &["g2".to_owned()], &check_nothing, None, at(60))
                .await
                .unwrap(),
            GroupMoved::NotFound
        ));
    }
}
