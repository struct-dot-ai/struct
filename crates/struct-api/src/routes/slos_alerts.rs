//! The two monitors an SLO owns, its fast and its slow burn alert, kept in step with it.
//!
//! - **Made with it.** Creating an SLO stores it, then makes both monitors, then writes their ids.
//!   When a monitor can't be made, the SLO and what was made for it are deleted again.
//! - **Kept in step.** Every change of the SLO brings both monitors in step with it, writing only
//!   what differs; a monitor that went missing is made again, and a second monitor for the same
//!   alert is deleted. When anything fails after the change began, the row and each alert are put
//!   back as they were, so the SLO never says what its alerts do not watch.
//! - **Undo that fails** is logged (`slo.undo_create_failed`, `slo.put_back_failed`), and the
//!   caller gets the original answer: what is left is an SLO with what could not be deleted or put
//!   back, which its next change brings in step, or its delete removes.
//! - **No undo once the lock went.** When the SLO's write lock went before the change finished
//!   (its connection ended), another change may hold it by then: nothing is undone, no write is
//!   made under it any more (the store refuses each one), and that is logged with the undo's marker
//!   and `outcome = "write_lock_lost"`, recovery needed. The caller gets the original answer. A
//!   delete stops as well, and logs `slo.delete_failed` the same way.
//! - **Deleted with it.** Deleting the SLO deletes both monitors (their firings are kept, as for
//!   any deleted monitor), then the SLO.
//! - **Under the lock, in the request's task.** A change's writes and their undo run in the task of
//!   the request that makes them, under the SLO's write lock ([`under_lock`]), so what that task
//!   carries (what an installation collects of the request's monitor writes, their checks
//!   included) sees every one. When the request goes before they finish, their undo runs to its
//!   end on a task of its own, still under the lock, which goes only after it.
//!
//! Every monitor write runs the monitor route's own handler, as the SLO route's caller and as the
//! SLO's own write ([`super::slos_ownership`]). A refusal is the SLO route's answer as the monitor
//! route gave it.
//!
//! An alert's severity, both alerts' groups and the no-data choice live on the monitors and are
//! read from them; nothing is stored twice.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use http::{HeaderMap, Method, StatusCode};
use serde_json::{json, Map, Value};

use super::monitors::{create_monitor, delete_monitor, py_equal, update_monitor};
use super::monitors_condition as condition;
use super::slos_burn::{
    burn_condition, monitor_description, monitor_name, BurnAlert, Definition, Indicator, ALERTS,
    FAST,
};
use super::slos_ownership::{
    alert_of, as_slo, field, is_changed_meanwhile, slo_of, SloWrite, SLO_ALERT_LABEL, SLO_LABEL,
};
use crate::app::App;
use crate::auth::Caller;
use crate::error::ApiError;
use crate::server::Ctx;
use crate::store::monitoring::{MonitorRecord, Monitoring};
use crate::store::slos::{SloChange, SloRecord, SloStoreError, SloWriteLock, Slos};

/// Where the SLO routes log what their undo did.
const TARGET: &str = "struct_api::slos";
/// The marker of a create's undo that failed: the SLO is kept with what was not deleted.
pub(crate) const UNDO_CREATE_FAILED: &str = "slo.undo_create_failed";
/// The marker of a change's put back that failed: the SLO is kept with what was not put back.
pub(crate) const PUT_BACK_FAILED: &str = "slo.put_back_failed";
/// The marker of a delete that lost its write lock part way: the SLO is kept with what was not
/// deleted.
pub(crate) const DELETE_FAILED: &str = "slo.delete_failed";
/// The outcome logged with a marker when the SLO's write lock went before the change finished.
const LOCK_LOST: &str = "write_lock_lost";

/// What of an alert only its SLO writes: put back wherever it differs.
const DEFINITION: [&str; 5] = [
    "name",
    "description",
    "enabled",
    "sourceType",
    "sourceConfig",
];
/// How many times a put-back reads an alert again when it was saved meanwhile.
const PUT_BACK_ATTEMPTS: usize = 3;

/// Why an SLO's change did not finish.
#[derive(Debug)]
pub(crate) enum Failed {
    /// No SLO has the id: `404 SLO not found`.
    NotFound,
    /// Another SLO has the name: `409 slo_name_taken`.
    NameTaken(String),
    /// The request that made it went before it finished.
    Dropped,
    /// An answer to give as it is: a monitor route's refusal passes through.
    Answer(Response),
}

impl From<Response> for Failed {
    fn from(answer: Response) -> Failed {
        Failed::Answer(answer)
    }
}

impl std::fmt::Display for Failed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failed::NotFound => write!(f, "the SLO is gone"),
            Failed::NameTaken(name) => write!(f, "another SLO is named {name}"),
            Failed::Dropped => write!(f, "the request went before it finished"),
            Failed::Answer(answer) => write!(f, "answered {}", answer.status()),
        }
    }
}

/// 500 for a store that could not be read or written.
pub(crate) fn store_failed(error: impl std::fmt::Display) -> Response {
    tracing::error!(%error, "an SLO store read or write failed");
    ApiError::internal().into_response()
}

/// The severity an alert has when nothing says otherwise.
pub(crate) fn default_severity(alert: &BurnAlert) -> &'static str {
    if alert.kind == FAST.kind {
        "critical"
    } else {
        "warning"
    }
}

/// What a write asks of the alerts; `None` keeps what the monitor has.
#[derive(Debug, Clone, Default)]
pub(crate) struct AlertSettings {
    pub fast_severity: Option<String>,
    pub slow_severity: Option<String>,
    pub no_data_behavior: Option<String>,
    pub no_data_threshold_seconds: Option<i64>,
    pub notification_group_ids: Option<Vec<String>>,
}

impl AlertSettings {
    fn severity(&self, alert: &BurnAlert) -> Option<&str> {
        if alert.kind == FAST.kind {
            self.fast_severity.as_deref()
        } else {
            self.slow_severity.as_deref()
        }
    }

    /// What it asks of one alert, by the fields' names in a monitor's body.
    fn asked(&self, alert: &BurnAlert) -> Vec<(&'static str, Option<Value>)> {
        vec![
            ("severity", self.severity(alert).map(|s| json!(s))),
            (
                "noDataBehavior",
                self.no_data_behavior.as_ref().map(|s| json!(s)),
            ),
            (
                "noDataThresholdSeconds",
                self.no_data_threshold_seconds.map(|s| json!(s)),
            ),
            (
                "notificationGroupIds",
                self.notification_group_ids.as_ref().map(|ids| json!(ids)),
            ),
        ]
    }
}

/// An SLO's alerts as found: the first monitor of each kind that carries its label.
#[derive(Debug, Clone, Default)]
pub(crate) struct Owned {
    pub fast: Option<MonitorRecord>,
    pub slow: Option<MonitorRecord>,
}

impl Owned {
    pub(crate) fn get(&self, alert: &BurnAlert) -> Option<&MonitorRecord> {
        if alert.kind == FAST.kind {
            self.fast.as_ref()
        } else {
            self.slow.as_ref()
        }
    }
}

fn readable(monitor: &MonitorRecord) -> bool {
    matches!(monitor.source_type.as_str(), "template" | "condition")
}

/// The monitors that belong to an SLO: by SLO id, the first of each alert.
pub(crate) async fn owned_by_slo(
    monitoring: &Monitoring,
) -> Result<HashMap<String, Owned>, Response> {
    let mut out: HashMap<String, Owned> = HashMap::new();
    for monitor in monitoring
        .store
        .live_monitors()
        .await
        .map_err(store_failed)?
    {
        if !readable(&monitor) {
            continue;
        }
        let Some(owner) = slo_of(&monitor.labels) else {
            continue;
        };
        let owned = out.entry(owner).or_default();
        match alert_of(&monitor.labels) {
            Some("fast") if owned.fast.is_none() => owned.fast = Some(monitor),
            Some("slow") if owned.slow.is_none() => owned.slow = Some(monitor),
            _ => {}
        }
    }
    Ok(out)
}

/// What an SLO counts, as stored.
pub(crate) fn definition_of(slo: &SloRecord) -> Definition {
    Definition {
        service: slo.service.clone(),
        filter: slo.filter.clone(),
        indicator: Indicator::parse(&slo.indicator).unwrap_or(Indicator::Availability),
        latency_threshold_ms: slo.latency_threshold_ms.map(i64::from),
        target_thousandths: i64::from(slo.target_thousandths),
    }
}

/// An alert's source config: its burn condition.
fn source(slo: &SloRecord, alert: &BurnAlert) -> Value {
    json!({ "condition": burn_condition(&definition_of(slo), alert), "preset": null })
}

/// What of an alert follows its SLO's own fields.
fn wanted(slo: &SloRecord, alert: &BurnAlert) -> [(&'static str, Value); 3] {
    [
        ("name", json!(monitor_name(&slo.name, alert))),
        (
            "description",
            json!(monitor_description(
                &slo.name,
                alert,
                i64::from(slo.window_days)
            )),
        ),
        ("enabled", json!(slo.enabled)),
    ]
}

/// Whether `stored` says everything `wanted` does: defaults filled in when it was saved are no
/// difference.
fn says(stored: &Value, wanted: &Value) -> bool {
    match wanted {
        Value::Object(wanted) => stored.as_object().is_some_and(|stored| {
            wanted
                .iter()
                .all(|(key, value)| says(stored.get(key).unwrap_or(&Value::Null), value))
        }),
        Value::Array(wanted) => stored.as_array().is_some_and(|stored| {
            stored.len() == wanted.len() && stored.iter().zip(wanted).all(|(s, w)| says(s, w))
        }),
        _ => py_equal(stored, wanted),
    }
}

/// A condition source as a monitor save stores it, defaults filled in, so an alert already in
/// step is never written again; `source` itself when it can't be admitted (the write then says
/// why).
fn stored_form(source: &Value) -> Value {
    condition::admit_condition(source)
        .map(|admitted| admitted.source_config)
        .unwrap_or_else(|_| source.clone())
}

/// A monitor route's answer to one of an SLO's writes.
struct Answered {
    parts: http::response::Parts,
    bytes: Bytes,
}

impl Answered {
    fn status(&self) -> StatusCode {
        self.parts.status
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or(Value::Null)
    }

    fn into_response(self) -> Response {
        Response::from_parts(self.parts, Body::from(self.bytes))
    }
}

/// The SLO's writes of its alerts, owning what they need of the request that makes them, so their
/// undo can run on a task of its own when the request goes before it finishes.
#[derive(Clone)]
pub(crate) struct Writes {
    pub app: App,
    pub caller: Caller,
    pub channel: &'static str,
    pub request_timeout: Duration,
    pub slos: Slos,
    pub monitoring: Monitoring,
}

impl Writes {
    /// One monitor route's handler run for the SLO, in this task.
    async fn call(
        &self,
        write: SloWrite,
        method: Method,
        monitor_id: Option<&str>,
        body: Option<Value>,
    ) -> Result<Answered, Response> {
        let (template, params) = match monitor_id {
            None => ("/api/monitors/", Vec::new()),
            Some(id) => (
                "/api/monitors/{monitor_id}",
                vec![("monitor_id".to_owned(), id.to_owned())],
            ),
        };
        let raw_body = body
            .as_ref()
            .map(|body| Bytes::from(body.to_string()))
            .unwrap_or_default();
        let handler = if method == Method::POST {
            create_monitor
        } else if method == Method::PUT {
            update_monitor
        } else {
            delete_monitor
        };
        let ctx = Ctx {
            app: self.app.clone(),
            method,
            template,
            params,
            query: None,
            headers: HeaderMap::new(),
            body,
            raw_body,
            caller: Some(self.caller.clone()),
            request_timeout: self.request_timeout,
            channel: self.channel,
        };
        let answer = as_slo(write, handler(ctx))
            .await
            .unwrap_or_else(IntoResponse::into_response);
        let (parts, body) = answer.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX)
            .await
            .map_err(store_failed)?;
        Ok(Answered { parts, bytes })
    }

    fn own(slo_id: &str) -> SloWrite {
        SloWrite {
            slo_id: slo_id.to_owned(),
            ..SloWrite::default()
        }
    }

    /// Make a monitor; its id.
    async fn create(&self, slo_id: &str, body: Value) -> Result<String, Response> {
        let answered = self
            .call(Self::own(slo_id), Method::POST, None, Some(body))
            .await?;
        if !answered.status().is_success() {
            return Err(answered.into_response());
        }
        match answered.json().get("id").and_then(Value::as_str) {
            Some(id) => Ok(id.to_owned()),
            None => {
                tracing::error!("a monitor was made without an id in its answer");
                Err(ApiError::internal().into_response())
            }
        }
    }

    /// Change a monitor; false when it is gone.
    async fn update(
        &self,
        write: SloWrite,
        monitor_id: &str,
        body: Value,
    ) -> Result<bool, Answered> {
        let answered = match self
            .call(write, Method::PUT, Some(monitor_id), Some(body))
            .await
        {
            Ok(answered) => answered,
            Err(refused) => {
                let (parts, body) = refused.into_parts();
                let bytes = axum::body::to_bytes(body, usize::MAX)
                    .await
                    .unwrap_or_default();
                return Err(Answered { parts, bytes });
            }
        };
        match answered.status() {
            status if status.is_success() => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            _ => Err(answered),
        }
    }

    /// Delete a monitor; false when it is gone.
    async fn delete(&self, slo_id: &str, monitor_id: &str) -> Result<bool, Response> {
        let answered = self
            .call(Self::own(slo_id), Method::DELETE, Some(monitor_id), None)
            .await?;
        match answered.status() {
            status if status.is_success() => Ok(true),
            StatusCode::NOT_FOUND => Ok(false),
            _ => Err(answered.into_response()),
        }
    }

    /// The monitors that carry the SLO's label.
    async fn mine(&self, slo_id: &str) -> Result<Vec<MonitorRecord>, Response> {
        Ok(self
            .monitoring
            .store
            .live_monitors()
            .await
            .map_err(store_failed)?
            .into_iter()
            .filter(|monitor| {
                readable(monitor) && slo_of(&monitor.labels).as_deref() == Some(slo_id)
            })
            .collect())
    }

    async fn monitor(&self, id: &str) -> Result<Option<MonitorRecord>, Response> {
        Ok(self
            .monitoring
            .store
            .monitor(id)
            .await
            .map_err(store_failed)?
            .filter(readable))
    }

    /// Make or change both alerts to match `slo`; their ids written when they changed.
    pub(crate) async fn bring_in_step(
        &self,
        slo: SloRecord,
        settings: &AlertSettings,
    ) -> Result<SloRecord, Failed> {
        let mine = self.mine(&slo.id).await?;
        let mut ids: Vec<String> = Vec::new();
        for alert in &ALERTS {
            let stored_id = if alert.kind == FAST.kind {
                slo.fast_monitor_id.as_deref()
            } else {
                slo.slow_monitor_id.as_deref()
            };
            let mut candidates: Vec<&MonitorRecord> = mine
                .iter()
                .filter(|m| alert_of(&m.labels) == Some(alert.kind))
                .collect();
            candidates.sort_by_key(|m| Some(m.id.as_str()) != stored_id);
            let sibling = mine
                .iter()
                .find(|m| alert_of(&m.labels) != Some(alert.kind));
            let mut kept: Option<String> = None;
            for monitor in candidates {
                if kept.is_none() {
                    if self.sync(&monitor.id, &slo, alert, settings).await? {
                        kept = Some(monitor.id.clone());
                    }
                } else {
                    // A second monitor for the same alert (a create that was retried mid-way):
                    // one is enough.
                    self.delete(&slo.id, &monitor.id).await?;
                }
            }
            let kept = match kept {
                Some(id) => id,
                None => {
                    self.create(&slo.id, create_body(&slo, alert, settings, sibling))
                        .await?
                }
            };
            ids.push(kept);
        }
        let (fast, slow) = (ids[0].clone(), ids[1].clone());
        if slo.fast_monitor_id.as_deref() == Some(fast.as_str())
            && slo.slow_monitor_id.as_deref() == Some(slow.as_str())
        {
            return Ok(slo);
        }
        let change = SloChange {
            fast_monitor_id: Some(Some(fast)),
            slow_monitor_id: Some(Some(slow)),
            ..SloChange::default()
        };
        match self
            .slos
            .store
            .change(&slo.id, &change, self.app.clock().now())
            .await
        {
            Ok(Some(changed)) => Ok(changed),
            Ok(None) => {
                // Its row went while its alerts were being made: they go with it.
                self.delete_owned(&slo.id).await?;
                Err(Failed::NotFound)
            }
            Err(error) => Err(Failed::Answer(store_failed(error))),
        }
    }

    /// Bring one alert in step, writing only what differs. False when it is gone.
    async fn sync(
        &self,
        monitor_id: &str,
        slo: &SloRecord,
        alert: &BurnAlert,
        settings: &AlertSettings,
    ) -> Result<bool, Failed> {
        let Some(current) = self.monitor(monitor_id).await? else {
            return Ok(false);
        };
        let mut changes = Map::new();
        let differs = |name: &str, value: &Value| {
            field(&current, name).is_none_or(|held| !py_equal(&held, value))
        };
        for (name, value) in wanted(slo, alert) {
            if differs(name, &value) {
                changes.insert(name.to_owned(), value);
            }
        }
        for (name, value) in settings.asked(alert) {
            if let Some(value) = value {
                if differs(name, &value) {
                    changes.insert(name.to_owned(), value);
                }
            }
        }
        let source = source(slo, alert);
        if current.source_type != "condition"
            || !says(&current.source_config, &stored_form(&source))
        {
            changes.insert("sourceType".to_owned(), json!("condition"));
            changes.insert("sourceConfig".to_owned(), source);
        }
        if changes.is_empty() {
            return Ok(true);
        }
        self.update(Self::own(&slo.id), monitor_id, Value::Object(changes))
            .await
            .map_err(|refused| Failed::Answer(refused.into_response()))
    }

    /// Delete every monitor that carries the SLO's label: only its own, whatever ids its row holds.
    pub(crate) async fn delete_owned(&self, slo_id: &str) -> Result<(), Failed> {
        let ids: BTreeSet<String> = self.mine(slo_id).await?.into_iter().map(|m| m.id).collect();
        for monitor_id in ids {
            if !self.delete(slo_id, &monitor_id).await? {
                tracing::info!(
                    target: TARGET,
                    event = "slo.monitor_already_gone",
                    slo_id,
                    monitor_id,
                    "an SLO's alert was gone already"
                );
            }
        }
        Ok(())
    }

    /// Undo a create that failed, by its own id: its alerts, then its row. An alert that can't be
    /// deleted keeps its SLO too: a pair someone can see and delete. What can't be undone is logged
    /// (`slo.undo_create_failed`).
    pub(crate) async fn undo_create(&self, slo_id: &str) {
        if let Err(failed) = self.delete_owned(slo_id).await {
            tracing::error!(
                target: TARGET,
                event = UNDO_CREATE_FAILED,
                slo_id,
                part = "alerts",
                error = %failed,
                "an SLO's create could not be undone: kept with its alerts"
            );
            return;
        }
        if let Err(error) = self.slos.store.remove(slo_id).await {
            tracing::error!(
                target: TARGET,
                event = UNDO_CREATE_FAILED,
                slo_id,
                part = "row",
                %error,
                "an SLO's create could not be undone: its row is kept"
            );
        }
    }

    /// After a change that failed part way: the SLO's row as it was (`previous`, the columns the
    /// change wrote) and each alert as it was before the change (`before`), field by field, where
    /// it no longer is. Only the SLO writes an alert's definition, so that is put back wherever it
    /// differs; the settings the change asked for are put back only where the alert still holds
    /// what the change wrote. Each alert is compared and written under the monitor's own guards, so
    /// a group move saved meanwhile is kept, and its definition is put back as the one it held,
    /// without the check a telemetry store that failed the change could fail again. An alert the
    /// change made (none before) is deleted. What can't be put back is logged
    /// (`slo.put_back_failed`).
    pub(crate) async fn put_back(
        &self,
        slo_id: &str,
        previous: &SloChange,
        before: &Owned,
        settings: &AlertSettings,
    ) {
        let mut failed = false;
        if !previous.is_empty() {
            if let Err(error) = self
                .slos
                .store
                .change(slo_id, previous, self.app.clock().now())
                .await
            {
                failed = true;
                tracing::error!(
                    target: TARGET,
                    event = PUT_BACK_FAILED,
                    slo_id,
                    part = "row",
                    %error,
                    "an SLO's change could not be put back"
                );
            }
        }
        for alert in &ALERTS {
            if let Err(error) = self
                .put_alert_back(slo_id, alert, before.get(alert), settings)
                .await
            {
                failed = true;
                tracing::error!(
                    target: TARGET,
                    event = PUT_BACK_FAILED,
                    slo_id,
                    part = alert.kind,
                    %error,
                    "an SLO's change could not be put back"
                );
            }
        }
        if !failed {
            tracing::info!(
                target: TARGET,
                event = "slo.put_back",
                slo_id,
                "an SLO's change was put back"
            );
        }
    }

    async fn put_alert_back(
        &self,
        slo_id: &str,
        alert: &BurnAlert,
        was: Option<&MonitorRecord>,
        settings: &AlertSettings,
    ) -> Result<(), Failed> {
        let Some(was) = was else {
            // Missing before the change, so made by it: it goes again.
            for monitor in self.mine(slo_id).await? {
                if alert_of(&monitor.labels) == Some(alert.kind) {
                    self.delete(slo_id, &monitor.id).await?;
                }
            }
            return Ok(());
        };
        let asked = settings.asked(alert);
        for _ in 0..PUT_BACK_ATTEMPTS {
            let Some(current) = self.monitor(&was.id).await? else {
                return Ok(());
            };
            let held =
                |monitor: &MonitorRecord, name: &str| field(monitor, name).unwrap_or(Value::Null);
            let mut undo: Vec<(&'static str, Value)> = DEFINITION
                .iter()
                .filter(|name| !py_equal(&held(&current, name), &held(was, name)))
                .map(|name| (*name, held(was, name)))
                .collect();
            for (name, value) in &asked {
                let Some(value) = value else {
                    continue;
                };
                if py_equal(&held(&current, name), value) && !py_equal(value, &held(was, name)) {
                    undo.push((name, held(was, name)));
                }
            }
            if undo.is_empty() {
                return Ok(());
            }
            let write = SloWrite {
                slo_id: slo_id.to_owned(),
                expected: undo
                    .iter()
                    .map(|(name, _)| (*name, held(&current, name)))
                    .collect(),
                restoring: undo.iter().any(|(name, _)| DEFINITION.contains(name)),
            };
            let body: Map<String, Value> = undo
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value))
                .collect();
            match self.update(write, &was.id, Value::Object(body)).await {
                Ok(_) => return Ok(()),
                // Saved meanwhile (a group move): read it again, and leave what is no longer this
                // change's.
                Err(answered) if is_changed_meanwhile(answered.status(), &answered.json()) => {
                    continue
                }
                Err(answered) => return Err(Failed::Answer(answered.into_response())),
            }
        }
        Err(Failed::Answer(super::slos_ownership::changed_meanwhile()))
    }
}

/// The body that makes one alert.
fn create_body(
    slo: &SloRecord,
    alert: &BurnAlert,
    settings: &AlertSettings,
    sibling: Option<&MonitorRecord>,
) -> Value {
    let groups = settings
        .notification_group_ids
        .clone()
        .or_else(|| sibling.map(|s| s.notification_group_ids.clone()))
        .unwrap_or_default();
    let no_data_behavior = settings
        .no_data_behavior
        .clone()
        .filter(|b| !b.is_empty())
        .or_else(|| {
            sibling
                .map(|s| s.no_data_behavior.clone())
                .filter(|b| !b.is_empty())
        })
        .unwrap_or_else(|| "alert".to_owned());
    let no_data_threshold_seconds = settings
        .no_data_threshold_seconds
        .filter(|s| *s != 0)
        .or_else(|| {
            sibling
                .map(|s| s.no_data_threshold_seconds)
                .filter(|s| *s != 0)
        })
        .unwrap_or(600);
    let [name, description, enabled] = wanted(slo, alert);
    json!({
        name.0: name.1,
        description.0: description.1,
        enabled.0: enabled.1,
        "severity": settings.severity(alert).unwrap_or(default_severity(alert)),
        "sourceType": "condition",
        "sourceConfig": source(slo, alert),
        "labels": { SLO_LABEL: slo.id, SLO_ALERT_LABEL: alert.kind },
        "notificationGroupIds": groups,
        "noDataBehavior": no_data_behavior,
        "noDataThresholdSeconds": no_data_threshold_seconds,
    })
}

/// An undo's run: started again from its beginning when the request goes while it runs.
pub(crate) type UndoRun = Pin<Box<dyn Future<Output = ()> + Send>>;

/// What puts back the writes of a change that did not finish.
pub(crate) struct Undo {
    /// The SLO the change writes.
    pub slo_id: String,
    /// What an undo that can't run at all logs: `slo.undo_create_failed` or
    /// `slo.put_back_failed`. An undo that runs logs what it can't do itself.
    pub marker: &'static str,
    /// Whether a change that failed so wrote anything to put back.
    pub needed: fn(&Failed) -> bool,
    /// Start the undo. It reads what is stored before it writes, so a second start finishes what
    /// the first did not.
    pub start: Arc<dyn Fn() -> UndoRun + Send + Sync>,
}

/// Run a change's `writes` in this task under the SLO's write lock (lent to them:
/// [`SloWriteLock::under`]), then, when they fail and wrote something, their `undo`, also in this
/// task and under the lock, before the lock goes. When the request goes meanwhile (its caller left,
/// or its time ran out), the writes stop where they are, as a cancelled request's do, and the undo
/// runs to its end on a task of its own, under the lock, which goes after it: started then, or
/// started again when the request went while it ran. An undo starts only while the lock is still
/// held ([`SloWriteLock::holds`]); once it went, nothing is undone ([`lock_lost`]).
pub(crate) async fn under_lock<T>(
    lock: SloWriteLock,
    writes: impl Future<Output = Result<T, Failed>>,
    undo: Undo,
) -> Result<T, Failed> {
    let mut held = Held {
        lock: Some(lock),
        undo: Some(undo),
        undoing: false,
    };
    let outcome = held.run(writes).await;
    if let Err(failed) = &outcome {
        if let Some(undo) = held.undo.as_ref().filter(|undo| (undo.needed)(failed)) {
            let failure = failed.to_string();
            if held.holds().await {
                let run = (undo.start)();
                held.undoing = true;
                held.run(run).await;
            } else {
                lock_lost(undo.marker, &undo.slo_id, &failure);
            }
        }
    }
    held.release().await;
    outcome
}

/// What a change logs in place of its undo when its write lock went before it finished: nothing
/// is undone, as another change may hold the lock by then, and what it wrote is left for recovery.
pub(crate) fn lock_lost(marker: &'static str, slo_id: &str, failed: &dyn std::fmt::Display) {
    tracing::error!(
        target: TARGET,
        event = marker,
        slo_id,
        part = "all",
        outcome = LOCK_LOST,
        error = %failed,
        "an SLO's write lock went before its change finished: nothing more was written under it, \
         recovery needed"
    );
}

/// A change's lock and undo while its writes run: dropped before [`Held::release`] (the request
/// went), it hands both to a task of its own, which runs the undo and then lets the lock go.
struct Held {
    lock: Option<SloWriteLock>,
    undo: Option<Undo>,
    /// Whether the undo had started.
    undoing: bool,
}

impl Held {
    async fn run<F: Future>(&self, work: F) -> F::Output {
        match &self.lock {
            Some(lock) => lock.under(work).await,
            None => work.await,
        }
    }

    async fn holds(&self) -> bool {
        match &self.lock {
            Some(lock) => lock.holds().await,
            None => false,
        }
    }

    /// Done: let the lock go.
    async fn release(mut self) {
        self.undo = None;
        if let Some(lock) = self.lock.take() {
            lock.release().await;
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let (Some(lock), Some(undo)) = (self.lock.take(), self.undo.take()) else {
            return;
        };
        if !self.undoing && !(undo.needed)(&Failed::Dropped) {
            return;
        }
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(async move {
                    if lock.holds().await {
                        lock.under((undo.start)()).await;
                    } else {
                        lock_lost(undo.marker, &undo.slo_id, &Failed::Dropped);
                    }
                    lock.release().await;
                });
            }
            Err(_) => tracing::error!(
                target: TARGET,
                event = undo.marker,
                slo_id = undo.slo_id,
                "an SLO's change went before it finished, with no runtime left to undo it"
            ),
        }
    }
}

/// The store's refusal of a write lock, as the SLO routes answer it.
pub(crate) fn lock_refused(error: SloStoreError) -> Response {
    match error {
        SloStoreError::Busy => super::slos::busy(),
        other => store_failed(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_source_says_what_is_wanted_when_it_holds_more() {
        let wanted =
            json!({"condition": {"cadence": "5m", "queries": [{"name": "a"}]}, "preset": null});
        let stored = json!({"condition": {"cadence": "5m", "queries": [{"name": "a", "window": "5m"}], "extra": 1}, "preset": null});
        assert!(says(&stored, &wanted));
        assert!(!says(
            &json!({"condition": {"cadence": "1h", "queries": [{"name": "a"}]}, "preset": null}),
            &wanted
        ));
        assert!(!says(
            &json!({"condition": {"cadence": "5m", "queries": []}, "preset": null}),
            &wanted
        ));
        assert!(says(&json!({"value": 1.0}), &json!({"value": 1})));
    }
}
