//! `MemoryStore`: a check's store for tests, over rows held in memory, as one installation's tables
//! hold them.
//!
//! Tables are rows of named [`Cell`]s, every column kept. One `Mutex` stands for PostgreSQL's locks:
//! every method runs to the end under it, so each transaction is atomic and the fence's row lock is
//! trivially held; what only PostgreSQL can show (two connections, lock waits, `numeric`) needs the
//! PostgreSQL store. The database clock is [`MemoryStore::set_db_now`]'s value (`clock_timestamp()`
//! and `now()`).
//!
//! As on one installation's tables, no row names who it belongs to: every row is the installation's
//! the store is given ([`RowOwner::NotStored`]). The fence is the lease alone, and the write guard is
//! a per-monitor lock alone. The lifecycle a check reads is the fixture's: active unless a test sets
//! it ([`MemoryStore::set_lifecycle`]) or fails its next read ([`MemoryStore::fail_next`] with
//! `"check_lifecycle"`).

use std::future::{ready, Future};
use std::sync::{Arc, Mutex};

use struct_ql::anomaly::AnomalyBand;
use struct_ql::interfaces::RowCursor;
use struct_ql::json::Json;
use struct_ql::Timestamp;

use struct_monitors::model::*;
use struct_monitors::monitor_evaluation_outcome_repository::{next_record, PriorOutcome};
use struct_monitors::monitor_evaluator_repository::{
    add_micros, write_back_due, DeliveryIntent, DueRow, WriteBackOutcome,
};
use struct_monitors::pyjson::{merge, py_eq};
use struct_monitors::store::*;

/// One column's value.
#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
    Uuid(String),
    Time(Timestamp),
    /// A `json`/`jsonb` document (`Json::Null` is the document `null`, not SQL NULL).
    Json(Json),
}

impl Cell {
    pub fn time(&self) -> Option<Timestamp> {
        match self {
            Cell::Time(t) => Some(*t),
            _ => None,
        }
    }
    pub fn text(&self) -> Option<&str> {
        match self {
            Cell::Text(s) | Cell::Uuid(s) => Some(s),
            _ => None,
        }
    }
    pub fn int(&self) -> Option<i64> {
        match self {
            Cell::Int(i) => Some(*i),
            _ => None,
        }
    }
    pub fn json(&self) -> Option<&Json> {
        match self {
            Cell::Json(j) => Some(j),
            _ => None,
        }
    }
    pub fn is_null(&self) -> bool {
        matches!(self, Cell::Null)
    }
}

/// A row: column name to cell, in the order the columns were given.
pub type Row = Vec<(String, Cell)>;

static NULL: Cell = Cell::Null;

pub fn cell<'r>(row: &'r Row, column: &str) -> &'r Cell {
    row.iter()
        .find(|(c, _)| c == column)
        .map_or(&NULL, |(_, v)| v)
}

pub fn set(row: &mut Row, column: &str, value: Cell) {
    match row.iter_mut().find(|(c, _)| c == column) {
        Some(slot) => slot.1 = value,
        None => row.push((column.to_string(), value)),
    }
}

fn opt_time(t: Option<Timestamp>) -> Cell {
    t.map_or(Cell::Null, Cell::Time)
}

fn opt_text(s: Option<&str>) -> Cell {
    s.map_or(Cell::Null, |s| Cell::Text(s.to_string()))
}

fn json_or_empty_object(c: &Cell) -> Json {
    c.json().cloned().unwrap_or(Json::Object(Vec::new()))
}

/// A `monitors` row of `installation`'s as the model (None without its `next_eval_at`, which is NOT
/// NULL).
pub fn monitor_from_row(row: &Row, installation: &str) -> Option<Monitor> {
    let text = |c: &str| cell(row, c).text().unwrap_or_default().to_string();
    let int = |c: &str| cell(row, c).int().unwrap_or(0);
    let json = |c: &str| cell(row, c).json().cloned().unwrap_or(Json::Null);
    Some(Monitor {
        id: text("id"),
        owner: RowOwner::NotStored {
            installation: installation.to_string(),
        },
        name: text("name"),
        severity: text("severity"),
        source_type: text("source_type"),
        source_config: json("source_config"),
        evaluation_window_seconds: int("evaluation_window_seconds"),
        cadence_seconds: int("cadence_seconds"),
        for_seconds: int("for_seconds"),
        recovery_for_seconds: int("recovery_for_seconds"),
        enabled: matches!(cell(row, "enabled"), Cell::Bool(true)),
        current_state: text("current_state"),
        next_eval_at: cell(row, "next_eval_at").time()?,
        last_evaluated_at: cell(row, "last_evaluated_at").time(),
        evaluation_revision: cell(row, "evaluation_revision").text().map(str::to_string),
        retry_eval_at: cell(row, "retry_eval_at").time(),
        failed_checks_in_a_row: int("failed_checks_in_a_row"),
        unhealthy_since: cell(row, "unhealthy_since").time(),
        labels: json("labels"),
        group_by_keys: json("group_by_keys"),
        delivery_configs: json("delivery_configs"),
        notification_group_ids: json("notification_group_ids"),
        no_data_behavior: text("no_data_behavior"),
        no_data_threshold_seconds: int("no_data_threshold_seconds"),
        group_expiry_seconds: int("group_expiry_seconds"),
        deleted_at: cell(row, "deleted_at").time(),
        threshold: json("threshold"),
    })
}

/// A `monitor_firings` row of `installation`'s as the model (None without its NOT NULL times).
pub fn firing_from_row(row: &Row, installation: &str) -> Option<Firing> {
    let text = |c: &str| cell(row, c).text().unwrap_or_default().to_string();
    let time = |c: &str| cell(row, c).time();
    Some(Firing {
        id: text("id"),
        owner: RowOwner::NotStored {
            installation: installation.to_string(),
        },
        monitor_id: text("monitor_id"),
        state: text("state"),
        started_at: time("started_at")?,
        ended_at: cell(row, "ended_at").time(),
        query_value: match cell(row, "query_value") {
            Cell::Float(f) => Some(*f),
            Cell::Int(i) => Some(*i as f64),
            _ => None,
        },
        evaluation_details: json_or_empty_object(cell(row, "evaluation_details")),
        group_dimensions: json_or_empty_object(cell(row, "group_dimensions")),
        fingerprint: text("fingerprint"),
        created_at: time("created_at")?,
        updated_at: time("updated_at")?,
    })
}

/// The model as a `monitor_firings` row (the INSERT's columns).
pub fn firing_to_row(f: &Firing) -> Row {
    vec![
        ("id".into(), Cell::Text(f.id.clone())),
        ("monitor_id".into(), Cell::Text(f.monitor_id.clone())),
        ("state".into(), Cell::Text(f.state.clone())),
        ("started_at".into(), Cell::Time(f.started_at)),
        ("ended_at".into(), opt_time(f.ended_at)),
        (
            "query_value".into(),
            f.query_value.map_or(Cell::Null, Cell::Float),
        ),
        (
            "evaluation_details".into(),
            Cell::Json(f.evaluation_details.clone()),
        ),
        (
            "group_dimensions".into(),
            Cell::Json(f.group_dimensions.clone()),
        ),
        ("fingerprint".into(), Cell::Text(f.fingerprint.clone())),
        ("created_at".into(), Cell::Time(f.created_at)),
        ("updated_at".into(), Cell::Time(f.updated_at)),
    ]
}

/// The tables a check touches, by name.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tables {
    pub tables: Vec<(String, Vec<Row>)>,
}

impl Tables {
    pub fn rows(&self, table: &str) -> &[Row] {
        self.tables
            .iter()
            .find(|(t, _)| t == table)
            .map_or(&[][..], |(_, rows)| rows.as_slice())
    }

    pub fn rows_mut(&mut self, table: &str) -> &mut Vec<Row> {
        if !self.tables.iter().any(|(t, _)| t == table) {
            self.tables.push((table.to_string(), Vec::new()));
        }
        let index = self
            .tables
            .iter()
            .position(|(t, _)| t == table)
            .unwrap_or(0);
        match self.tables.get_mut(index) {
            Some((_, rows)) => rows,
            None => unreachable_rows(),
        }
    }
}

fn unreachable_rows() -> &'static mut Vec<Row> {
    // `rows_mut` always pushes the table first; this keeps the lint against panics happy.
    Box::leak(Box::new(Vec::new()))
}

#[derive(Debug)]
struct State {
    /// The installation every row is of.
    installation: String,
    tables: Tables,
    db_now: Timestamp,
    /// What the lifecycle read answers ([`MemoryStore::set_lifecycle`]).
    lifecycle: CheckLifecycle,
    /// The write guards held: each one's monitor and handle.
    guards: Vec<(String, u64)>,
    next_handle: u64,
    /// Fail the next store call whose name is given, once, with a database error (fault injection).
    fail_next: Vec<String>,
    /// How many of the next page reads run out of their time ([`MemoryStore::page_reads_out_of_time`]).
    page_reads_out_of_time: usize,
    /// The budget of each page read, in order ([`MemoryStore::page_read_budgets`]).
    page_read_budgets: Vec<f64>,
}

/// The in-memory store of one installation.
#[derive(Debug)]
pub struct MemoryStore {
    state: Arc<Mutex<State>>,
}

type Res<T> = StoreResult<T>;

fn db_error<T>(text: &str) -> Res<T> {
    Err(StoreError::Database(text.to_string()))
}

impl MemoryStore {
    /// `installation`'s store over `tables`, whose database clock reads `db_now` and whose lifecycle
    /// is active.
    pub fn new(installation: impl Into<String>, tables: Tables, db_now: Timestamp) -> MemoryStore {
        MemoryStore {
            state: Arc::new(Mutex::new(State {
                installation: installation.into(),
                tables,
                db_now,
                lifecycle: CheckLifecycle::Active,
                guards: Vec::new(),
                next_handle: 1,
                fail_next: Vec::new(),
                page_reads_out_of_time: 0,
                page_read_budgets: Vec::new(),
            })),
        }
    }

    /// What every lifecycle read answers from now on, until set again.
    pub fn set_lifecycle(&self, lifecycle: CheckLifecycle) {
        if let Ok(mut s) = self.state.lock() {
            s.lifecycle = lifecycle;
        }
    }

    pub fn set_db_now(&self, at: Timestamp) {
        if let Ok(mut s) = self.state.lock() {
            s.db_now = at;
        }
    }

    pub fn db_now(&self) -> Option<Timestamp> {
        self.state.lock().ok().map(|s| s.db_now)
    }

    /// A copy of every table.
    pub fn dump(&self) -> Tables {
        self.state
            .lock()
            .map(|s| s.tables.clone())
            .unwrap_or_default()
    }

    /// Change the tables directly (another actor's statement).
    pub fn edit(&self, f: impl FnOnce(&mut Tables)) {
        if let Ok(mut s) = self.state.lock() {
            f(&mut s.tables);
        }
    }

    /// Fail the next call of `method` with a database error.
    pub fn fail_next(&self, method: &str) {
        if let Ok(mut s) = self.state.lock() {
            s.fail_next.push(method.to_string());
        }
    }

    /// The next `reads` page reads ([`MonitorStore::page_pending`]) answer [`PageRead::OutOfTime`], as
    /// a database read cut off at its budget does.
    pub fn page_reads_out_of_time(&self, reads: usize) {
        if let Ok(mut s) = self.state.lock() {
            s.page_reads_out_of_time += reads;
        }
    }

    /// The budget, in seconds, each page read ([`MonitorStore::page_pending`]) that didn't fail was
    /// given, in order.
    pub fn page_read_budgets(&self) -> Vec<f64> {
        self.state
            .lock()
            .map(|s| s.page_read_budgets.clone())
            .unwrap_or_default()
    }

    fn with<T>(&self, method: &str, f: impl FnOnce(&mut State) -> Res<T>) -> Res<T> {
        let Ok(mut s) = self.state.lock() else {
            return db_error("the store's lock was poisoned");
        };
        if let Some(p) = s.fail_next.iter().position(|m| m == method) {
            s.fail_next.remove(p);
            return db_error(&format!("injected failure of {method}"));
        }
        f(&mut s)
    }
}

impl State {
    fn monitor_index(&self, id: &str) -> Option<usize> {
        self.tables
            .rows("monitors")
            .iter()
            .position(|r| cell(r, "id").text() == Some(id))
    }

    fn firing_index(&self, id: &str) -> Option<usize> {
        self.tables
            .rows("monitor_firings")
            .iter()
            .position(|r| cell(r, "id").text() == Some(id))
    }

    /// The lease alone: no live lease of the fence's token is `LeaseLost`.
    fn fence(&self, fence: &Fence) -> Result<DueRow, StoreError> {
        let leased = self.tables.rows("monitors").iter().find(|r| {
            cell(r, "id").text() == Some(&fence.monitor_id)
                && cell(r, "lease_token").text() == Some(&fence.token)
                && cell(r, "lease_until")
                    .time()
                    .is_some_and(|u| u > self.db_now)
        });
        match leased {
            None => Err(StoreError::Fenced(FenceRefusal::LeaseLost)),
            Some(r) => match cell(r, "next_eval_at").time() {
                Some(next_eval_at) => Ok(DueRow {
                    next_eval_at,
                    retry_eval_at: cell(r, "retry_eval_at").time(),
                    cadence_seconds: cell(r, "cadence_seconds").int().unwrap_or(0),
                }),
                None => Err(StoreError::Database(
                    "a monitors row without next_eval_at".into(),
                )),
            },
        }
    }

    fn open_firings(&self, monitor_id: &str) -> Vec<(usize, Firing)> {
        self.tables
            .rows("monitor_firings")
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                cell(r, "monitor_id").text() == Some(monitor_id) && cell(r, "ended_at").is_null()
            })
            .filter_map(|(i, r)| firing_from_row(r, &self.installation).map(|f| (i, f)))
            .collect()
    }

    /// The newest by `started_at`, the later insert on a tie (finding 11).
    fn newest(mut firings: Vec<(usize, Firing)>) -> Option<Firing> {
        firings.sort_by_key(|f| (f.1.started_at, f.0));
        firings.pop().map(|(_, f)| f)
    }

    fn oldest_first(mut firings: Vec<(usize, Firing)>) -> Vec<Firing> {
        firings.sort_by_key(|f| (f.1.started_at, f.0));
        firings.into_iter().map(|(_, f)| f).collect()
    }

    fn update_monitor_state(
        &mut self,
        monitor_id: &str,
        new_state: &str,
        at: Timestamp,
        live_only: bool,
    ) {
        let Some(i) = self.monitor_index(monitor_id) else {
            return;
        };
        let rows = self.tables.rows_mut("monitors");
        let Some(row) = rows.get_mut(i) else { return };
        if live_only && !cell(row, "deleted_at").is_null() {
            return;
        }
        let last = cell(row, "last_evaluated_at")
            .time()
            .map_or(at, |l| l.max(at));
        set(row, "current_state", Cell::Text(new_state.to_string()));
        set(row, "last_evaluated_at", Cell::Time(last));
        set(row, "updated_at", Cell::Time(at));
    }

    fn insert_firing(&mut self, firing: &Firing) -> Res<()> {
        if self.firing_index(&firing.id).is_some() {
            return db_error(
                "duplicate key value violates unique constraint \"monitor_firings_pkey\"",
            );
        }
        self.tables
            .rows_mut("monitor_firings")
            .push(firing_to_row(firing));
        Ok(())
    }

    fn delivery_exists(&self, firing_id: &str, action: &str) -> bool {
        self.tables.rows("monitor_delivery").iter().any(|r| {
            cell(r, "firing_id").text() == Some(firing_id)
                && cell(r, "action").text() == Some(action)
        })
    }

    fn pending_delivery(&self, firing_id: &str) -> bool {
        self.tables.rows("monitor_delivery").iter().any(|r| {
            cell(r, "firing_id").text() == Some(firing_id)
                && cell(r, "status").text() == Some(DELIVERY_PENDING)
        })
    }

    fn ledger_firing_rows(&self, monitor_id: Option<&str>, firing_id: &str) -> Vec<&Row> {
        self.tables
            .rows("monitor_notifications")
            .iter()
            .filter(|r| {
                cell(r, "firing_id").text() == Some(firing_id)
                    && cell(r, "receiver_key")
                        .text()
                        .is_some_and(|k| k.ends_with(":firing"))
                    && monitor_id.is_none_or(|m| cell(r, "monitor_id").text() == Some(m))
            })
            .collect()
    }

    fn push_delivery(&mut self, id: &str, monitor_id: &str, firing_id: &str, action: &str) {
        let now = self.db_now;
        self.tables.rows_mut("monitor_delivery").push(vec![
            ("id".into(), Cell::Text(id.to_string())),
            ("monitor_id".into(), Cell::Text(monitor_id.to_string())),
            ("firing_id".into(), Cell::Text(firing_id.to_string())),
            ("action".into(), Cell::Text(action.to_string())),
            ("status".into(), Cell::Text(DELIVERY_PENDING.into())),
            ("attempts".into(), Cell::Int(0)),
            ("next_attempt_at".into(), Cell::Time(now)),
            ("last_error_kind".into(), Cell::Null),
            ("lease_owner".into(), Cell::Null),
            ("lease_token".into(), Cell::Null),
            ("lease_until".into(), Cell::Null),
            ("finished_at".into(), Cell::Null),
            ("created_at".into(), Cell::Time(now)),
            ("updated_at".into(), Cell::Time(now)),
        ]);
    }

    /// `insert_delivery_statement` for one intent: the id written, or none.
    fn insert_intent(&mut self, intent: &DeliveryIntent) -> Option<String> {
        if intent.action == DELIVERY_ACTION_REPEAT {
            if self.pending_delivery(&intent.firing_id) {
                return None;
            }
            if let Some(receivers) = intent.repeat_receivers {
                let sends = self.ledger_firing_rows(None, &intent.firing_id);
                let never_reached = (sends.len() as i64) < receivers;
                let stalest = sends.iter().filter_map(|r| cell(r, "sent_at").time()).min();
                let stale = match (intent.repeat_interval_seconds, stalest) {
                    (Some(interval), Some(oldest)) => {
                        oldest <= add_micros(self.db_now, -i128::from(interval) * 1_000_000)
                    }
                    _ => false,
                };
                if !(never_reached || stale) {
                    return None;
                }
            }
        } else if self.delivery_exists(&intent.firing_id, &intent.action) {
            return None;
        }
        self.push_delivery(
            &intent.id,
            &intent.monitor_id,
            &intent.firing_id,
            &intent.action,
        );
        Some(intent.id.clone())
    }

    /// The row a transaction owes (`owe_delivery`, `owe_resolution`): whether it owed one, and the
    /// ids written (none when the unique index already holds the firing's row of that action).
    fn owe(&mut self, fence: &Fence, firing_id: &str, owed: &Owed) -> (bool, Vec<String>) {
        let intent = match owed {
            Owed::Page {
                delivery_id: Some(id),
            } => DeliveryIntent {
                id: id.clone(),
                monitor_id: fence.monitor_id.clone(),
                firing_id: firing_id.to_string(),
                action: DELIVERY_ACTION_FIRING.into(),
                repeat_receivers: None,
                repeat_interval_seconds: None,
            },
            Owed::Resolution { delivery_id, .. } => {
                let announced = !self
                    .ledger_firing_rows(Some(&fence.monitor_id), firing_id)
                    .is_empty();
                if !(announced || self.pending_delivery(firing_id)) {
                    return (false, Vec::new());
                }
                DeliveryIntent {
                    id: delivery_id.clone(),
                    monitor_id: fence.monitor_id.clone(),
                    firing_id: firing_id.to_string(),
                    action: DELIVERY_ACTION_RESOLVED.into(),
                    repeat_receivers: None,
                    repeat_interval_seconds: None,
                }
            }
            _ => return (false, Vec::new()),
        };
        let written = self.insert_intent(&intent);
        (true, written.into_iter().collect())
    }

    /// The firing UPDATEs' shared part: open (and in `require_state`, when given) or nothing.
    fn update_open_firing(
        &mut self,
        firing_id: &str,
        require_state: Option<&str>,
        apply: impl FnOnce(&mut Row),
    ) -> Option<Firing> {
        let i = self.firing_index(firing_id)?;
        let rows = self.tables.rows_mut("monitor_firings");
        let row = rows.get_mut(i)?;
        if !cell(row, "ended_at").is_null() {
            return None;
        }
        if let Some(state) = require_state {
            if cell(row, "state").text() != Some(state) {
                return None;
            }
        }
        apply(row);
        firing_from_row(row, &self.installation)
    }

    fn monitor_of_firing(&self, firing_id: &str) -> Option<String> {
        let i = self.firing_index(firing_id)?;
        self.tables
            .rows("monitor_firings")
            .get(i)
            .and_then(|r| cell(r, "monitor_id").text().map(str::to_string))
    }
}

fn patch_details(row: &mut Row, patch: Option<&Json>) {
    if let Some(patch) = patch.filter(|p| p.as_object().is_some_and(|o| !o.is_empty())) {
        let merged = merge(
            &json_or_empty_object(cell(row, "evaluation_details")),
            patch,
        );
        set(row, "evaluation_details", Cell::Json(merged));
    }
}

impl MonitorStore for MemoryStore {
    type Guard = WriteGuard;

    fn check_lifecycle(&self) -> impl Future<Output = Res<CheckLifecycle>> + Send {
        ready(self.with("check_lifecycle", |s| Ok(s.lifecycle)))
    }

    fn get_monitor(&self, monitor_id: &str) -> impl Future<Output = Res<Option<Monitor>>> + Send {
        ready(self.with("get_monitor", |s| {
            Ok(s.tables
                .rows("monitors")
                .iter()
                .find(|r| {
                    cell(r, "id").text() == Some(monitor_id) && cell(r, "deleted_at").is_null()
                })
                .and_then(|r| monitor_from_row(r, &s.installation)))
        }))
    }

    fn active_silence(
        &self,
        monitor_id: &str,
        at: Timestamp,
    ) -> impl Future<Output = Res<Option<Silence>>> + Send {
        ready(self.with("active_silence", |s| {
            Ok(s.tables
                .rows("monitor_silences")
                .iter()
                .filter(|r| cell(r, "monitor_id").text() == Some(monitor_id))
                .filter_map(|r| {
                    let until = cell(r, "silenced_until").time()?;
                    (until > at).then(|| Silence {
                        id: cell(r, "id").text().unwrap_or_default().to_string(),
                        monitor_id: monitor_id.to_string(),
                        silenced_until: until,
                    })
                })
                .max_by_key(|silence| silence.silenced_until))
        }))
    }

    fn active_firing(&self, monitor_id: &str) -> impl Future<Output = Res<Option<Firing>>> + Send {
        ready(self.with("active_firing", |s| {
            let open = s
                .open_firings(monitor_id)
                .into_iter()
                .filter(|(_, f)| f.state != STATE_UNHEALTHY)
                .collect();
            Ok(State::newest(open))
        }))
    }

    fn active_firings(&self, monitor_id: &str) -> impl Future<Output = Res<Vec<Firing>>> + Send {
        ready(self.with("active_firings", |s| {
            let open = s
                .open_firings(monitor_id)
                .into_iter()
                .filter(|(_, f)| f.state != STATE_UNHEALTHY)
                .collect();
            Ok(State::oldest_first(open))
        }))
    }

    fn active_firing_for_group(
        &self,
        monitor_id: &str,
        dimensions: &Json,
    ) -> impl Future<Output = Res<Option<Firing>>> + Send {
        ready(self.with("active_firing_for_group", |s| {
            let open = s
                .open_firings(monitor_id)
                .into_iter()
                .filter(|(_, f)| {
                    f.state != STATE_UNHEALTHY && py_eq(&f.group_dimensions, dimensions)
                })
                .collect();
            Ok(State::newest(open))
        }))
    }

    fn open_no_data_range(
        &self,
        monitor_id: &str,
    ) -> impl Future<Output = Res<Option<Firing>>> + Send {
        ready(self.with("open_no_data_range", |s| {
            let open = s
                .open_firings(monitor_id)
                .into_iter()
                .filter(|(_, f)| f.state == STATE_NO_DATA)
                .collect();
            Ok(State::newest(open))
        }))
    }

    fn open_unhealthy_episodes(
        &self,
        monitor_id: &str,
    ) -> impl Future<Output = Res<Vec<Firing>>> + Send {
        ready(self.with("open_unhealthy_episodes", |s| {
            let open = s
                .open_firings(monitor_id)
                .into_iter()
                .filter(|(_, f)| f.state == STATE_UNHEALTHY)
                .collect();
            Ok(State::oldest_first(open))
        }))
    }

    fn was_announced(
        &self,
        monitor_id: &str,
        firing_id: &str,
    ) -> impl Future<Output = Res<bool>> + Send {
        ready(self.with("was_announced", |s| {
            Ok(!s.ledger_firing_rows(Some(monitor_id), firing_id).is_empty())
        }))
    }

    fn closed_announced_unresolved(
        &self,
        monitor_id: &str,
        closed_after: Timestamp,
        closed_before: Timestamp,
        limit: usize,
    ) -> impl Future<Output = Res<Vec<Firing>>> + Send {
        ready(self.with("closed_announced_unresolved", |s| {
            let ledger = s.tables.rows("monitor_notifications");
            let mut lost: Vec<Firing> = s
                .tables
                .rows("monitor_firings")
                .iter()
                .filter_map(|r| firing_from_row(r, &s.installation))
                .filter(|f| {
                    f.monitor_id == monitor_id
                        && (f.state == STATE_RESOLVED || f.state == STATE_EXPIRED)
                        && f.ended_at
                            .is_some_and(|e| e > closed_after && e <= closed_before)
                        && f.evaluation_details.get("each_new_row").is_none()
                })
                .filter(|f| {
                    ledger.iter().any(|a| {
                        let key = cell(a, "receiver_key").text().unwrap_or_default();
                        cell(a, "firing_id").text() == Some(&f.id)
                            && cell(a, "monitor_id").text() == Some(monitor_id)
                            && key.ends_with(":firing")
                            && !ledger.iter().any(|r| {
                                cell(r, "firing_id").text() == Some(&f.id)
                                    && cell(r, "monitor_id").text() == Some(monitor_id)
                                    && cell(r, "receiver_type").text()
                                        == cell(a, "receiver_type").text()
                                    && cell(r, "receiver_key").text()
                                        == Some(&format!(
                                            "{}:resolved",
                                            key.trim_end_matches(":firing")
                                        ))
                            })
                    })
                })
                .collect();
            lost.sort_by_key(|f| f.ended_at);
            lost.truncate(limit);
            Ok(lost)
        }))
    }

    fn encoding_version(&self) -> impl Future<Output = Res<i64>> + Send {
        ready(self.with("encoding_version", |s| {
            Ok(s.tables
                .rows("observation_encoding_versions")
                .first()
                .and_then(|r| cell(r, "version").int())
                .unwrap_or(0))
        }))
    }

    fn write_guard(
        &self,
        monitor_id: &str,
        _pipeline: &str,
    ) -> impl Future<Output = Result<WriteGuard, GuardError>> + Send {
        let result = match self.state.lock() {
            Err(_) => Err(GuardError::Database("poisoned".into())),
            Ok(mut s) => {
                if let Some(p) = s.fail_next.iter().position(|m| m == "write_guard") {
                    s.fail_next.remove(p);
                    Err(GuardError::Busy)
                } else if s.guards.iter().any(|(m, _)| m == monitor_id) {
                    Err(GuardError::Busy)
                } else {
                    let handle = s.next_handle;
                    s.next_handle += 1;
                    s.guards.push((monitor_id.to_string(), handle));
                    Ok(WriteGuard {
                        monitor_id: monitor_id.to_string(),
                        handle,
                    })
                }
            }
        };
        ready(result)
    }

    fn release_write_guard(&self, guard: WriteGuard) -> impl Future<Output = ()> + Send {
        if let Ok(mut s) = self.state.lock() {
            s.guards.retain(|(_, h)| *h != guard.handle);
        }
        ready(())
    }

    fn create_firing_with_monitor_state(
        &self,
        fence: &Fence,
        firing: &Firing,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
        owed: &Owed,
    ) -> impl Future<Output = Res<Committed<Firing>>> + Send {
        ready(self.with("create_firing_with_monitor_state", |s| {
            s.fence(fence)?;
            s.insert_firing(firing)?;
            s.update_monitor_state(
                &firing.monitor_id,
                new_monitor_state,
                last_evaluated_at,
                false,
            );
            let (row_owed, written) = s.owe(fence, &firing.id, owed);
            Ok(Committed::owing(firing.clone(), row_owed, written))
        }))
    }

    fn close_firing_with_monitor_state(
        &self,
        fence: &Fence,
        firing_id: &str,
        terminal_state: &str,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
        ended_at: Timestamp,
        patch: Option<&Json>,
        owed: &Owed,
    ) -> impl Future<Output = Res<Committed<Option<Firing>>>> + Send {
        ready(self.with("close_firing_with_monitor_state", |s| {
            s.fence(fence)?;
            let closed = s.update_open_firing(firing_id, None, |row| {
                set(row, "state", Cell::Text(terminal_state.into()));
                set(row, "ended_at", Cell::Time(ended_at));
                set(row, "updated_at", Cell::Time(last_evaluated_at));
                patch_details(row, patch);
            });
            let Some(closed) = closed else {
                return Ok(Committed::new(None, Vec::new()));
            };
            if let Some(m) = s.monitor_of_firing(firing_id) {
                s.update_monitor_state(&m, new_monitor_state, last_evaluated_at, false);
            }
            let (row_owed, written) = s.owe(fence, firing_id, owed);
            Ok(Committed::owing(Some(closed), row_owed, written))
        }))
    }

    fn update_monitor_metadata_only(
        &self,
        fence: &Fence,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
    ) -> impl Future<Output = Res<()>> + Send {
        ready(self.with("update_monitor_metadata_only", |s| {
            s.fence(fence)?;
            s.update_monitor_state(
                &fence.monitor_id,
                new_monitor_state,
                last_evaluated_at,
                true,
            );
            Ok(())
        }))
    }

    fn transition_pending_to_firing_atomic(
        &self,
        fence: &Fence,
        firing_id: &str,
        query_value: Option<f64>,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
        owed: &Owed,
    ) -> impl Future<Output = Res<Committed<Option<Firing>>>> + Send {
        ready(self.with("transition_pending_to_firing_atomic", |s| {
            s.fence(fence)?;
            let flipped = s.update_open_firing(firing_id, Some(STATE_PENDING), |row| {
                set(row, "state", Cell::Text(STATE_FIRING.into()));
                set(
                    row,
                    "query_value",
                    query_value.map_or(Cell::Null, Cell::Float),
                );
                set(row, "updated_at", Cell::Time(last_evaluated_at));
            });
            let Some(flipped) = flipped else {
                return Ok(Committed::new(None, Vec::new()));
            };
            if let Some(m) = s.monitor_of_firing(firing_id) {
                s.update_monitor_state(&m, new_monitor_state, last_evaluated_at, false);
            }
            let (row_owed, written) = s.owe(fence, firing_id, owed);
            Ok(Committed::owing(Some(flipped), row_owed, written))
        }))
    }

    fn create_firing_only(
        &self,
        fence: &Fence,
        firing: &Firing,
        owed: &Owed,
    ) -> impl Future<Output = Res<Committed<Firing>>> + Send {
        ready(self.with("create_firing_only", |s| {
            s.fence(fence)?;
            s.insert_firing(firing)?;
            let (row_owed, written) = s.owe(fence, &firing.id, owed);
            Ok(Committed::owing(firing.clone(), row_owed, written))
        }))
    }

    fn close_firing_only(
        &self,
        fence: &Fence,
        firing_id: &str,
        terminal_state: &str,
        ended_at: Timestamp,
        patch: Option<&Json>,
        owed: &Owed,
    ) -> impl Future<Output = Res<Committed<Option<Firing>>>> + Send {
        ready(self.with("close_firing_only", |s| {
            s.fence(fence)?;
            let closed = s.update_open_firing(firing_id, None, |row| {
                set(row, "state", Cell::Text(terminal_state.into()));
                set(row, "ended_at", Cell::Time(ended_at));
                set(row, "updated_at", Cell::Time(ended_at));
                patch_details(row, patch);
            });
            let Some(closed) = closed else {
                return Ok(Committed::new(None, Vec::new()));
            };
            let (row_owed, written) = s.owe(fence, firing_id, owed);
            Ok(Committed::owing(Some(closed), row_owed, written))
        }))
    }

    fn transition_pending_to_firing_only(
        &self,
        fence: &Fence,
        firing_id: &str,
        query_value: Option<f64>,
        now: Timestamp,
        owed: &Owed,
    ) -> impl Future<Output = Res<Committed<Option<Firing>>>> + Send {
        ready(self.with("transition_pending_to_firing_only", |s| {
            s.fence(fence)?;
            let flipped = s.update_open_firing(firing_id, Some(STATE_PENDING), |row| {
                set(row, "state", Cell::Text(STATE_FIRING.into()));
                set(
                    row,
                    "query_value",
                    query_value.map_or(Cell::Null, Cell::Float),
                );
                set(row, "updated_at", Cell::Time(now));
            });
            let Some(flipped) = flipped else {
                return Ok(Committed::new(None, Vec::new()));
            };
            let (row_owed, written) = s.owe(fence, firing_id, owed);
            Ok(Committed::owing(Some(flipped), row_owed, written))
        }))
    }

    fn patch_open_firing_details(
        &self,
        fence: &Fence,
        firing_id: &str,
        patch: &Json,
        now: Timestamp,
    ) -> impl Future<Output = Res<Option<Firing>>> + Send {
        ready(self.with("patch_open_firing_details", |s| {
            s.fence(fence)?;
            Ok(s.update_open_firing(firing_id, None, |row| {
                let merged = merge(
                    &json_or_empty_object(cell(row, "evaluation_details")),
                    patch,
                );
                set(row, "evaluation_details", Cell::Json(merged));
                set(row, "updated_at", Cell::Time(now));
            }))
        }))
    }

    fn patch_open_firing_details_with_monitor_state(
        &self,
        fence: &Fence,
        firing_id: &str,
        patch: &Json,
        new_monitor_state: &str,
        last_evaluated_at: Timestamp,
    ) -> impl Future<Output = Res<Option<Firing>>> + Send {
        ready(
            self.with("patch_open_firing_details_with_monitor_state", |s| {
                s.fence(fence)?;
                let patched = s.update_open_firing(firing_id, None, |row| {
                    let merged = merge(
                        &json_or_empty_object(cell(row, "evaluation_details")),
                        patch,
                    );
                    set(row, "evaluation_details", Cell::Json(merged));
                    set(row, "updated_at", Cell::Time(last_evaluated_at));
                });
                if patched.is_some() {
                    if let Some(m) = s.monitor_of_firing(firing_id) {
                        s.update_monitor_state(&m, new_monitor_state, last_evaluated_at, false);
                    }
                }
                Ok(patched)
            }),
        )
    }

    fn close_firing(
        &self,
        fence: &Fence,
        firing_id: &str,
        terminal_state: &str,
        ended_at: Timestamp,
        patch: Option<&Json>,
        owed: &Owed,
        wall_now: Timestamp,
    ) -> impl Future<Output = Res<Committed<Option<Firing>>>> + Send {
        ready(self.with("close_firing", |s| {
            s.fence(fence)?;
            let closed = s.update_open_firing(firing_id, None, |row| {
                set(row, "state", Cell::Text(terminal_state.into()));
                set(row, "ended_at", Cell::Time(ended_at));
                set(row, "updated_at", Cell::Time(wall_now));
                patch_details(row, patch);
            });
            let Some(closed) = closed else {
                return Ok(Committed::new(None, Vec::new()));
            };
            let (row_owed, written) = s.owe(fence, firing_id, owed);
            Ok(Committed::owing(Some(closed), row_owed, written))
        }))
    }

    fn mark_no_data_range_triggered(
        &self,
        fence: &Fence,
        firing_id: &str,
        key: &str,
        extra: &Json,
    ) -> impl Future<Output = Res<()>> + Send {
        ready(self.with("mark_no_data_range_triggered", |s| {
            s.fence(fence)?;
            let now = s.db_now;
            let Some(i) = s.firing_index(firing_id) else {
                return Ok(());
            };
            let rows = s.tables.rows_mut("monitor_firings");
            let Some(row) = rows.get_mut(i) else {
                return Ok(());
            };
            if !cell(row, "ended_at").is_null() {
                return Ok(());
            }
            let mut merged = merge(
                &json_or_empty_object(cell(row, "evaluation_details")),
                &Json::Object(vec![(key.to_string(), Json::Bool(true))]),
            );
            merged = merge(&merged, extra);
            set(row, "evaluation_details", Cell::Json(merged));
            set(row, "updated_at", Cell::Time(now));
            Ok(())
        }))
    }

    fn record_failed_check(
        &self,
        fence: &Fence,
        error: &str,
        unhealthy_after: i64,
        episode: &Firing,
        check_id: &str,
        keep_check_ids: usize,
        owed: &Owed,
    ) -> impl Future<Output = Res<Committed<Option<Firing>>>> + Send {
        ready(self.with("record_failed_check", |s| {
            s.fence(fence)?;
            let now = s.db_now;
            let Some(i) = s.monitor_index(&fence.monitor_id) else {
                return Ok(Committed::new(None, Vec::new()));
            };
            let rows = s.tables.rows_mut("monitors");
            let Some(row) = rows.get_mut(i) else {
                return Ok(Committed::new(None, Vec::new()));
            };
            let counted: Vec<Json> = cell(row, "counted_check_ids")
                .json()
                .and_then(Json::as_array)
                .map(<[Json]>::to_vec)
                .unwrap_or_default();
            if !cell(row, "deleted_at").is_null()
                || counted.iter().any(|c| c.as_str() == Some(check_id))
            {
                return Ok(Committed::new(None, Vec::new()));
            }
            let failed = cell(row, "failed_checks_in_a_row").int().unwrap_or(0) + 1;
            let mut ids = counted;
            ids.push(Json::Str(check_id.to_string()));
            let keep_from = ids.len().saturating_sub(keep_check_ids);
            let ids: Vec<Json> = ids.into_iter().skip(keep_from).collect();
            set(row, "failed_checks_in_a_row", Cell::Int(failed));
            set(
                row,
                "last_check_error",
                Cell::Text(error.chars().take(4000).collect()),
            );
            set(row, "counted_check_ids", Cell::Json(Json::Array(ids)));
            set(row, "updated_at", Cell::Time(now));
            if !cell(row, "unhealthy_since").is_null() || failed < unhealthy_after {
                return Ok(Committed::new(None, Vec::new()));
            }
            set(row, "unhealthy_since", Cell::Time(episode.started_at));
            s.insert_firing(episode)?;
            let (row_owed, written) = s.owe(fence, &episode.id, owed);
            Ok(Committed::owing(Some(episode.clone()), row_owed, written))
        }))
    }

    fn clear_failed_checks(&self, fence: &Fence) -> impl Future<Output = Res<()>> + Send {
        ready(self.with("clear_failed_checks", |s| {
            s.fence(fence)?;
            let now = s.db_now;
            let Some(i) = s.monitor_index(&fence.monitor_id) else {
                return Ok(());
            };
            let rows = s.tables.rows_mut("monitors");
            let Some(row) = rows.get_mut(i) else {
                return Ok(());
            };
            if cell(row, "failed_checks_in_a_row").int().unwrap_or(0) != 0
                || !cell(row, "unhealthy_since").is_null()
            {
                set(row, "failed_checks_in_a_row", Cell::Int(0));
                set(row, "last_check_error", Cell::Null);
                set(row, "unhealthy_since", Cell::Null);
                set(row, "updated_at", Cell::Time(now));
            }
            Ok(())
        }))
    }

    fn finish_check(
        &self,
        fence: &Fence,
        finish: &FinishCheck,
    ) -> impl Future<Output = Res<WriteBackResult>> + Send {
        ready(self.with("finish_check", |s| {
            let due = match s.fence(fence) {
                Ok(due) => due,
                Err(StoreError::Fenced(r)) => return Ok(WriteBackResult::refused(r)),
                Err(e) => return Err(e),
            };
            let now = s.db_now;
            if let (Some(observation), true) = (
                finish.observation.as_ref(),
                matches!(
                    finish.outcome,
                    WriteBackOutcome::Completed | WriteBackOutcome::CompletedRetry
                ),
            ) {
                let (Some(check_at), Some(completed_at)) = (finish.check_at, finish.evaluated_at)
                else {
                    return db_error(
                        "a completed write-back without its check and completion times",
                    );
                };
                let guarded = s.tables.rows("monitors").iter().find(|r| {
                    cell(r, "id").text() == Some(&fence.monitor_id)
                        && matches!(cell(r, "enabled"), Cell::Bool(true))
                        && cell(r, "deleted_at").is_null()
                        && cell(r, "evaluation_revision").text()
                            == finish.evaluation_revision.as_deref()
                });
                if let Some(monitor) = guarded {
                    let expiry = cell(monitor, "group_expiry_seconds")
                        .int()
                        .unwrap_or(DEFAULT_GROUP_EXPIRY_SECONDS);
                    let prior_row = s
                        .tables
                        .rows("monitor_evaluation_outcomes")
                        .iter()
                        .position(|r| cell(r, "monitor_id").text() == Some(&fence.monitor_id));
                    let prior = prior_row
                        .and_then(|i| s.tables.rows("monitor_evaluation_outcomes").get(i))
                        .and_then(|r| {
                            Some(PriorOutcome {
                                evaluation_revision: cell(r, "evaluation_revision")
                                    .text()
                                    .map(str::to_string),
                                check_at: cell(r, "check_at").time()?,
                                groups: cell(r, "groups")
                                    .json()
                                    .cloned()
                                    .unwrap_or(Json::Array(Vec::new())),
                                absent_groups: cell(r, "absent_groups")
                                    .json()
                                    .cloned()
                                    .unwrap_or(Json::Array(Vec::new())),
                                absent_overflow_at: cell(r, "absent_overflow_at").time(),
                                last_success_at: cell(r, "last_success_at").time(),
                            })
                        });
                    let record = next_record(
                        prior.as_ref(),
                        finish.evaluation_revision.as_deref(),
                        check_at,
                        completed_at,
                        observation,
                        expiry,
                    )
                    .map_err(StoreError::Database)?;
                    if let Some(record) = record {
                        let values: Row = vec![
                            (
                                "evaluation_revision".into(),
                                record
                                    .evaluation_revision
                                    .as_deref()
                                    .map_or(Cell::Null, |r| Cell::Uuid(r.into())),
                            ),
                            ("check_at".into(), Cell::Time(record.check_at)),
                            ("evaluated_at".into(), opt_time(record.evaluated_at)),
                            ("completed_at".into(), Cell::Time(record.completed_at)),
                            ("status".into(), Cell::Text(record.status.clone())),
                            ("limitations".into(), Cell::Json(record.limitations.clone())),
                            ("last_success_at".into(), opt_time(record.last_success_at)),
                            ("groups".into(), Cell::Json(record.groups.clone())),
                            (
                                "absent_groups".into(),
                                Cell::Json(record.absent_groups.clone()),
                            ),
                            (
                                "absent_overflow_at".into(),
                                opt_time(record.absent_overflow_at),
                            ),
                            (
                                "service_projection".into(),
                                Cell::Json(record.service_projection.clone()),
                            ),
                            ("updated_at".into(), Cell::Time(record.updated_at)),
                        ];
                        let rows = s.tables.rows_mut("monitor_evaluation_outcomes");
                        match prior_row.and_then(|i| rows.get_mut(i)) {
                            Some(row) => {
                                for (column, value) in values {
                                    set(row, &column, value);
                                }
                            }
                            None => {
                                let mut row: Row = vec![
                                    ("monitor_id".into(), Cell::Text(fence.monitor_id.clone())),
                                    ("created_at".into(), Cell::Time(now)),
                                ];
                                row.extend(values);
                                rows.push(row);
                            }
                        }
                    }
                }
            }
            let mut written = Vec::new();
            for intent in &finish.intents {
                if let Some(id) = s.insert_intent(intent) {
                    written.push(id);
                }
            }
            for row in &finish.extra_rows {
                s.insert_firing(row)?;
            }
            let next = write_back_due(
                finish.outcome,
                &due,
                finish.claimed_due,
                now,
                finish.catch_up_horizon_seconds,
                finish.retry_delay_seconds,
            );
            let Some(i) = s.monitor_index(&fence.monitor_id) else {
                return Ok(WriteBackResult::refused(FenceRefusal::LeaseLost));
            };
            let rows = s.tables.rows_mut("monitors");
            let Some(row) = rows.get_mut(i) else {
                return Ok(WriteBackResult::refused(FenceRefusal::LeaseLost));
            };
            set(row, "next_eval_at", Cell::Time(next));
            set(row, "attempts", Cell::Int(0));
            set(row, "lease_owner", Cell::Null);
            set(row, "lease_token", Cell::Null);
            set(row, "lease_until", Cell::Null);
            match finish.outcome {
                WriteBackOutcome::Completed | WriteBackOutcome::CompletedRetry => {
                    let completed = finish.evaluated_at.unwrap_or(now);
                    let last = cell(row, "last_evaluated_at")
                        .time()
                        .map_or(completed, |l| l.max(completed));
                    set(row, "last_evaluated_at", Cell::Time(last));
                    set(row, "updated_at", Cell::Time(completed));
                }
                WriteBackOutcome::RetryScheduled => {
                    set(row, "retry_eval_at", opt_time(finish.check_at));
                    set(row, "updated_at", Cell::Time(now));
                }
                WriteBackOutcome::HorizonSkipped => {
                    set(row, "retry_eval_at", Cell::Null);
                    set(row, "updated_at", Cell::Time(now));
                }
                _ => set(row, "updated_at", Cell::Time(now)),
            }
            Ok(WriteBackResult {
                refusal: None,
                next_eval_at: Some(next),
                delivery_ids: written,
                db_now: Some(now),
                outcome_write_failed: None,
            })
        }))
    }

    fn release(&self, monitor_id: &str, token: &str) -> impl Future<Output = Res<bool>> + Send {
        ready(self.with("release", |s| {
            let now = s.db_now;
            let Some(i) = s.monitor_index(monitor_id) else {
                return Ok(false);
            };
            let rows = s.tables.rows_mut("monitors");
            let Some(row) = rows.get_mut(i) else {
                return Ok(false);
            };
            let live = cell(row, "lease_token").text() == Some(token)
                && cell(row, "lease_until").time().is_some_and(|u| u > now);
            if !live {
                return Ok(false);
            }
            let attempts = (cell(row, "attempts").int().unwrap_or(0) - 1).max(0);
            set(row, "lease_until", Cell::Time(now));
            set(row, "attempts", Cell::Int(attempts));
            set(row, "claimed_at", Cell::Null);
            Ok(true)
        }))
    }

    fn encodings(&self) -> impl Future<Output = Res<Vec<(String, String)>>> + Send {
        ready(self.with("encodings", |s| {
            let mut rows: Vec<(String, String)> = s
                .tables
                .rows("observation_encodings")
                .iter()
                .map(|r| {
                    (
                        cell(r, "encoding_id")
                            .text()
                            .unwrap_or_default()
                            .to_string(),
                        cell(r, "definition_json")
                            .text()
                            .unwrap_or_default()
                            .to_string(),
                    )
                })
                .collect();
            rows.sort();
            Ok(rows)
        }))
    }

    fn anomaly_bands(
        &self,
        monitor_id: &str,
        version: &str,
    ) -> impl Future<Output = Res<Vec<AnomalyBand>>> + Send {
        ready(self.with("anomaly_bands", |s| {
            Ok(s.tables
                .rows("monitor_anomaly_bands")
                .iter()
                .filter(|r| {
                    cell(r, "monitor_id").text() == Some(monitor_id)
                        && cell(r, "monitor_version").text() == Some(version)
                })
                .filter_map(|r| {
                    Some(AnomalyBand {
                        group_key: cell(r, "group_key").text()?.to_string(),
                        slot: cell(r, "slot").int()?,
                        center: match cell(r, "center") {
                            Cell::Float(f) => *f,
                            Cell::Int(i) => *i as f64,
                            _ => return None,
                        },
                        spread: match cell(r, "spread") {
                            Cell::Float(f) => *f,
                            Cell::Int(i) => *i as f64,
                            _ => return None,
                        },
                        model: cell(r, "model").text()?.to_string(),
                        samples: cell(r, "samples").int()?,
                        trained_at: cell(r, "trained_at").time()?,
                    })
                })
                .collect())
        }))
    }

    fn row_cursor(&self, monitor_id: &str) -> impl Future<Output = Res<Option<RowCursor>>> + Send {
        ready(self.cursor_row(monitor_id))
    }

    /// The contracts' `page_unattempted_or_sending` on these rows: the firing's `DISPATCH_FIRING` row
    /// while it is `pending` and either `attempts` is 0 or its lease runs past the store's clock. An
    /// in-memory read never runs out of time: `budget_seconds` bounds nothing here, and is kept
    /// ([`MemoryStore::page_read_budgets`]).
    fn page_pending(
        &self,
        firing_id: &str,
        budget_seconds: f64,
    ) -> impl Future<Output = Res<PageRead>> + Send {
        ready(self.with("page_pending", |s| {
            s.page_read_budgets.push(budget_seconds);
            if s.page_reads_out_of_time > 0 {
                s.page_reads_out_of_time -= 1;
                return Ok(PageRead::OutOfTime);
            }
            let now = s.db_now;
            let leased = |r: &Row| {
                cell(r, "lease_until")
                    .time()
                    .is_some_and(|until| until > now)
            };
            let found = s
                .tables
                .rows("monitor_delivery")
                .iter()
                .find(|r| {
                    cell(r, "firing_id").text() == Some(firing_id)
                        && cell(r, "action").text() == Some(DELIVERY_ACTION_FIRING)
                        && cell(r, "status").text() == Some(DELIVERY_PENDING)
                        && (cell(r, "attempts").int() == Some(0) || leased(r))
                })
                .map(|r| PagePending {
                    firing_id: firing_id.to_string(),
                    delivery_id: cell(r, "id").text().unwrap_or_default().to_string(),
                    sender: cell(r, "lease_owner")
                        .text()
                        .filter(|_| leased(r))
                        .map(str::to_string),
                });
            Ok(found.map_or(PageRead::NotPending, PageRead::Pending))
        }))
    }

    fn save_row_batch(
        &self,
        fence: &Fence,
        cursor: Option<&RowCursor>,
        read_cursor: Option<&RowCursor>,
        firing: Option<&Firing>,
        owed: &Owed,
        wall_now: Timestamp,
    ) -> impl Future<Output = Res<Committed<RowBatch>>> + Send {
        ready(self.with("save_row_batch", |s| {
            s.fence(fence)?;
            if let Some(cursor) = cursor {
                let micros = cursor.ingested_at.unix_micros();
                let hash = cursor
                    .row_hash
                    .as_deref()
                    .map_or(Cell::Null, |h| Cell::Text(h.to_string()));
                let rows = s.tables.rows_mut("monitor_row_cursors");
                let existing = rows
                    .iter()
                    .position(|r| cell(r, "monitor_id").text() == Some(&fence.monitor_id));
                match (read_cursor, existing) {
                    (None, None) => rows.push(vec![
                        ("monitor_id".into(), Cell::Text(fence.monitor_id.clone())),
                        ("ingested_at_us".into(), Cell::Int(micros)),
                        ("row_hash".into(), hash),
                        ("created_at".into(), Cell::Time(wall_now)),
                        ("updated_at".into(), Cell::Time(wall_now)),
                    ]),
                    (Some(read), Some(i)) => {
                        let Some(row) = rows.get_mut(i) else {
                            return Ok(Committed::new(RowBatch::Stale, Vec::new()));
                        };
                        let same = cell(row, "ingested_at_us").int()
                            == Some(read.ingested_at.unix_micros())
                            && cell(row, "row_hash").text() == read.row_hash.as_deref();
                        if !same {
                            return Ok(Committed::new(RowBatch::Stale, Vec::new()));
                        }
                        set(row, "ingested_at_us", Cell::Int(micros));
                        set(row, "row_hash", hash);
                        set(row, "updated_at", Cell::Time(wall_now));
                    }
                    _ => return Ok(Committed::new(RowBatch::Stale, Vec::new())),
                }
            }
            let (mut row_owed, mut written) = (false, Vec::new());
            if let Some(firing) = firing {
                s.insert_firing(firing)?;
                (row_owed, written) = s.owe(fence, &firing.id, owed);
            }
            Ok(Committed::owing(
                RowBatch::Saved(firing.cloned().map(Box::new)),
                row_owed,
                written,
            ))
        }))
    }
}

impl MemoryStore {
    fn cursor_row(&self, monitor_id: &str) -> Res<Option<RowCursor>> {
        self.with("row_cursor", |s| {
            Ok(s.tables
                .rows("monitor_row_cursors")
                .iter()
                .find(|r| cell(r, "monitor_id").text() == Some(monitor_id))
                .and_then(|r| {
                    let micros = cell(r, "ingested_at_us").int()?;
                    Some(RowCursor {
                        ingested_at: Timestamp::from_unix_micros(micros)?,
                        row_hash: cell(r, "row_hash").text().map(str::to_string),
                    })
                }))
        })
    }
}

/// `opt_text` for builders.
pub fn text_cell(s: Option<&str>) -> Cell {
    opt_text(s)
}
