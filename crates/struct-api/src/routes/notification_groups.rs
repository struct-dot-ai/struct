//! Notification groups: named sets of destinations that monitors attach by id. List, create, read,
//! change and delete, with the destinations the installation's receivers send to
//! ([`crate::receivers`]): by default webhook and Slack destinations.
//!
//! Every answer hides a destination's secrets ([`super::monitors_receivers`]), and every 422 of
//! these routes names the place and the reason of a problem but never what was sent, as the hosted
//! API's do: a group's body carries webhook secrets and Slack tokens.

use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use http::StatusCode;
use serde::Serialize;
use serde_json::{json, Map, Value};

use super::monitors_body::MAX_MONITOR_NOTIFICATION_GROUPS;
use super::monitors_fields::{dict, int_bounds, lax_int, literal};
use super::monitors_receivers::{
    self as rules, group_receiver_limit_text, py_repr, py_strip, refuse_unsafe_webhooks,
    Destination, MAX_DELIVERY_CONFIGS, MAX_GROUP_RECEIVERS,
};
use crate::error::{json_response, ApiError};
use crate::receivers::{receiver_count, Fingerprints, Place, Receivers, Secrets};
use crate::server::{Ctx, HandlerFuture};
use crate::store::monitoring::{
    python_isoformat, AttachedMonitor, DestinationsEdit, GroupCreated, GroupDeleted, GroupMoved,
    GroupRecord, GroupUpdate, GroupUpdated, Monitoring, MovingMonitor, Network,
};
use crate::time::serialize_datetime;
use crate::validation::{self as v, Issues, Path};

pub(super) const NOT_FOUND: &str = "Notification group not found";

/// The names each route's 422 may show, as the hosted API collects them from its parameters and
/// models: anything else in a place is a key the caller chose, shown as `<key>`.
const BODY_NAMES: [&str; 12] = [
    "config",
    "description",
    "destinations",
    "imessage",
    "name",
    "pagerduty",
    "repeatIntervalSeconds",
    "repeat_interval_seconds",
    "slack",
    "sms",
    "type",
    "webhook",
];
const LIST_KNOWN: [&str; 1] = ["query"];

fn create_known() -> Vec<&'static str> {
    let mut known: Vec<&str> = BODY_NAMES.to_vec();
    known.push("req");
    known
}

fn update_known() -> Vec<&'static str> {
    let mut known = create_known();
    known.extend(["expectedUpdatedAt", "expected_updated_at", "group_id"]);
    known
}

/// The names a move-and-delete's 422 may show: its body's field, by both names, and the route's
/// parameters.
fn move_known() -> Vec<&'static str> {
    vec!["body", "group_id", "toGroupIds", "to_group_ids"]
}

/// Whether a route of this module answers its 422s without the input; the server asks it for a
/// body that is not JSON.
pub(crate) fn takes_secrets(path: &str) -> Option<Vec<&'static str>> {
    match path {
        "/notification-groups/" => Some(create_known()),
        "/notification-groups/{group_id}" => Some(update_known()),
        "/notification-groups/{group_id}/move-and-delete" => Some(move_known()),
        _ => None,
    }
}

/// A 422 that lists problems without the values sent; `fields`: the server's receivers' secret
/// fields ([`Receivers::secret_fields`]), hidden as the server's own secrets are.
fn invalid(issues: Issues, known: &[&str], fields: &[String]) -> Response {
    json_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        &rules::input_free(&issues.into_vec(), known, fields),
    )
}

// ── Answers ──

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DestinationView {
    #[serde(rename = "type")]
    kind: Value,
    repeat_interval_seconds: Value,
    config: Value,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GroupView {
    id: String,
    name: String,
    description: Option<String>,
    destinations: Vec<DestinationView>,
    monitor_count: u64,
    created_by: Option<String>,
    updated_by: Option<String>,
    #[serde(serialize_with = "serialize_datetime")]
    created_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_datetime")]
    updated_at: DateTime<Utc>,
}

/// A group as every reader sees it: its destinations' secrets hidden.
fn view(group: &GroupRecord, monitor_count: u64, keys: &Secrets<'_>) -> GroupView {
    let destinations = keys
        .mask(&group.destinations)
        .into_iter()
        .map(|entry| DestinationView {
            kind: entry.get("type").cloned().unwrap_or(Value::Null),
            repeat_interval_seconds: entry
                .get("repeat_interval_seconds")
                .cloned()
                .unwrap_or(Value::Null),
            config: entry.get("config").cloned().unwrap_or_else(|| json!({})),
        })
        .collect();
    GroupView {
        id: group.id.clone(),
        name: group.name.clone(),
        description: group.description.clone(),
        destinations,
        monitor_count,
        created_by: group.created_by.clone(),
        updated_by: group.updated_by.clone(),
        created_at: group.created_at,
        updated_at: group.updated_at,
    }
}

#[derive(Serialize)]
struct GroupList {
    groups: Vec<GroupView>,
}

/// Whether a group, as readers see it, holds `needle` in its name, its description or what the
/// server's receivers let a search read of a destination ([`Receivers::searchable`]).
fn matches(group: &GroupView, needle: &str, receivers: &dyn Receivers) -> bool {
    let destinations = group.destinations.iter().map(|destination| {
        serde_json::to_value(destination)
            .map(|shown| receivers.searchable(&shown))
            .unwrap_or_default()
    });
    std::iter::once(group.name.clone())
        .chain(std::iter::once(
            group.description.clone().unwrap_or_default(),
        ))
        .chain(destinations)
        .any(|value| value.to_lowercase().contains(needle))
}

// ── Requests ──

/// One destination's fields, as `NotificationGroupDestination` reads them; `kinds`: the kinds it may
/// name.
fn destination(
    issues: &mut Issues,
    at: &Path,
    value: &Value,
    kinds: &[&str],
) -> Option<Destination> {
    let object = v::object(issues, at, value)?;
    let kind = v::required(issues, at, value, "type", "type")
        .and_then(|(here, value)| literal(issues, &here, value, kinds));
    let repeat = match v::field(object, "repeatIntervalSeconds", "repeat_interval_seconds") {
        None | Some((_, Value::Null)) => Some(None),
        Some((key, value)) => {
            let here = at.key(key);
            lax_int(issues, &here, value)
                .and_then(|n| int_bounds(issues, &here, value, n, Some(60), None))
                .map(Some)
        }
    };
    let config = match object.get("config") {
        None => Some(Map::new()),
        Some(value) => dict(issues, &at.key("config"), value).cloned(),
    };
    Some(Destination {
        kind: kind?,
        repeat_interval_seconds: repeat?,
        config: config?,
    })
}

/// The `destinations` field: one to 20 destinations, each checked for its type and config as the
/// installation's receivers check it, and a group of at most 20 receivers. `None` when a problem
/// was found (it is in `issues`). `allowed`: the non-public networks the installation lets webhooks
/// reach.
fn destinations_field(
    issues: &mut Issues,
    here: &Path,
    value: &Value,
    allowed: &[Network],
    receivers: &dyn Receivers,
) -> Option<Vec<Destination>> {
    let items = v::list(issues, here, value, Some(MAX_GROUP_RECEIVERS))?;
    let kinds = receivers.kinds(Place::Group);
    let kinds: Vec<&str> = kinds.iter().map(String::as_str).collect();
    let before = issues.len();
    let mut parsed = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if issues.is_full() {
            break;
        }
        parsed.extend(destination(issues, &here.index(index), item, &kinds));
    }
    if issues.len() != before || !v::list_min_length(issues, here, value, parsed.len(), 1) {
        return None;
    }
    // The field's own check, once every destination's fields are valid.
    let mut normalized_list = Vec::with_capacity(parsed.len());
    for (index, destination) in parsed.iter().enumerate() {
        match receivers.normalized(destination, allowed) {
            Ok(done) => normalized_list.push(done),
            Err(problem) => {
                issues.value_error(
                    here,
                    &format!("destinations[{index}]: {problem}"),
                    value.clone(),
                );
                return None;
            }
        }
    }
    // A receiver given in another form than the one it is stored in is counted once resolved.
    let unresolved = normalized_list.iter().any(|d| receivers.unresolved(d));
    let stored: Vec<Value> = normalized_list.iter().map(Destination::stored).collect();
    if !unresolved && receiver_count(receivers, &stored) > MAX_GROUP_RECEIVERS {
        issues.value_error(here, &group_receiver_limit_text(), value.clone());
        return None;
    }
    Some(normalized_list)
}

/// A group's name: 1 to 255 characters, not blank, stored without surrounding spaces.
fn name_field(issues: &mut Issues, at: &Path, value: &Value) -> Option<String> {
    let name = v::string(issues, at, value, Some(1), Some(255))?;
    let stripped = py_strip(&name);
    if stripped.is_empty() {
        issues.value_error(at, "name must not be blank", value.clone());
        return None;
    }
    Some(stripped.to_owned())
}

fn description_field(issues: &mut Issues, at: &Path, value: &Value) -> Option<String> {
    v::string(issues, at, value, None, Some(2000))
}

struct CreateGroup {
    name: String,
    description: Option<String>,
    destinations: Vec<Destination>,
}

fn create_body(
    body: Option<&Value>,
    allowed: &[Network],
    receivers: &dyn Receivers,
) -> Result<CreateGroup, Response> {
    let known = create_known();
    let fields = receivers.secret_fields();
    let mut issues = Issues::new();
    let root = Path::body();
    let Some(body) = body else {
        issues.missing(&root, Value::Null);
        return Err(invalid(issues, &known, &fields));
    };
    let Some(object) = v::object(&mut issues, &root, body) else {
        return Err(invalid(issues, &known, &fields));
    };
    let name = v::required(&mut issues, &root, body, "name", "name")
        .and_then(|(here, value)| name_field(&mut issues, &here, value));
    let description = super::monitors_fields::optional(
        object,
        &root,
        "description",
        "description",
        |here, value| description_field(&mut issues, here, value),
    );
    let destinations = v::required(&mut issues, &root, body, "destinations", "destinations")
        .and_then(|(here, value)| {
            destinations_field(&mut issues, &here, value, allowed, receivers)
        });
    if !issues.is_empty() {
        return Err(invalid(issues, &known, &fields));
    }
    match (name, description, destinations) {
        (Some(name), Some(description), Some(destinations)) => Ok(CreateGroup {
            name,
            description,
            destinations,
        }),
        _ => Err(ApiError::internal().into_response()),
    }
}

struct UpdateGroup {
    name: Option<String>,
    /// `Some` when the body names `description`, even as null.
    description: Option<Option<String>>,
    destinations: Option<Vec<Destination>>,
    expected_updated_at: Option<DateTime<Utc>>,
}

fn update_body(
    body: Option<&Value>,
    allowed: &[Network],
    receivers: &dyn Receivers,
) -> Result<UpdateGroup, Response> {
    let known = update_known();
    let fields = receivers.secret_fields();
    let mut issues = Issues::new();
    let root = Path::body();
    let Some(body) = body else {
        issues.missing(&root, Value::Null);
        return Err(invalid(issues, &known, &fields));
    };
    let Some(object) = v::object(&mut issues, &root, body) else {
        return Err(invalid(issues, &known, &fields));
    };
    let name = super::monitors_fields::optional(object, &root, "name", "name", |here, value| {
        name_field(&mut issues, here, value)
    });
    let description = match v::field(object, "description", "description") {
        None => Some(None),
        Some((_, Value::Null)) => Some(Some(None)),
        Some((key, value)) => {
            description_field(&mut issues, &root.key(key), value).map(|d| Some(Some(d)))
        }
    };
    let destinations = match v::field(object, "destinations", "destinations") {
        None | Some((_, Value::Null)) => Some(None),
        Some((key, value)) => {
            destinations_field(&mut issues, &root.key(key), value, allowed, receivers).map(Some)
        }
    };
    let expected_updated_at = super::monitors_fields::optional(
        object,
        &root,
        "expectedUpdatedAt",
        "expected_updated_at",
        |here, value| v::datetime(&mut issues, here, value),
    );
    if !issues.is_empty() {
        return Err(invalid(issues, &known, &fields));
    }
    match (name, description, destinations, expected_updated_at) {
        (Some(name), Some(description), Some(destinations), Some(expected_updated_at)) => {
            Ok(UpdateGroup {
                name,
                description,
                destinations,
                expected_updated_at,
            })
        }
        _ => Err(ApiError::internal().into_response()),
    }
}

/// The most groups a move may name, as the hosted API's `NotificationGroupMoveAndDelete` allows.
const MAX_MOVE_TARGETS: usize = 20;

/// A move-and-delete's body, `{"toGroupIds": [...]}`: the groups named, each once, in the order
/// first named; or its 422, without what was sent.
fn move_body(body: Option<&Value>) -> Result<Vec<String>, Response> {
    let known = move_known();
    let mut issues = Issues::new();
    let root = Path::body();
    let Some(body) = body else {
        issues.missing(&root, Value::Null);
        return Err(invalid(issues, &known, &[]));
    };
    if v::object(&mut issues, &root, body).is_none() {
        return Err(invalid(issues, &known, &[]));
    }
    let Some((here, value)) = v::required(&mut issues, &root, body, "toGroupIds", "to_group_ids")
    else {
        return Err(invalid(issues, &known, &[]));
    };
    let Some(items) = v::list(&mut issues, &here, value, Some(MAX_MOVE_TARGETS)) else {
        return Err(invalid(issues, &known, &[]));
    };
    let mut targets: Vec<String> = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        if let Some(id) = v::string(&mut issues, &here.index(index), item, None, None) {
            if !targets.contains(&id) {
                targets.push(id);
            }
        }
    }
    if issues.is_empty() {
        v::list_min_length(&mut issues, &here, value, items.len(), 1);
    }
    if !issues.is_empty() {
        return Err(invalid(issues, &known, &[]));
    }
    Ok(targets)
}

/// Refuse the first destination of a kind the installation's receivers do not send to
/// ([`Receivers::refusal`]): by default, one that is neither Slack nor a webhook.
fn refuse_unsent_kinds(
    receivers: &dyn Receivers,
    destinations: &[Destination],
) -> Result<(), ApiError> {
    match destinations
        .iter()
        .find_map(|d| receivers.refusal(Place::Group, &d.kind))
    {
        Some(refusal) => Err(refusal),
        None => Ok(()),
    }
}

/// The checks a save makes of the destinations before it takes the groups' guard: the kinds, each
/// receiver in the form it is stored in (by default, Slack channels as ids), the receiver limit,
/// and every webhook's address resolved; then whatever the receivers set up once those passed
/// ([`Receivers::finish`]).
async fn prepare_destinations(
    monitoring: &Monitoring,
    receivers: &dyn Receivers,
    mut destinations: Vec<Destination>,
) -> Result<Vec<Value>, ApiError> {
    refuse_unsent_kinds(receivers, &destinations)?;
    receivers.resolve(&mut destinations, "destinations").await?;
    let stored: Vec<Value> = destinations.iter().map(Destination::stored).collect();
    if receiver_count(receivers, &stored) > MAX_GROUP_RECEIVERS {
        return Err(ApiError::text(
            StatusCode::UNPROCESSABLE_ENTITY,
            group_receiver_limit_text(),
        ));
    }
    refuse_unsafe_webhooks(
        &stored,
        "destinations",
        &monitoring.webhook_networks,
        monitoring.resolver.as_ref(),
    )
    .await?;
    receivers.finish(&mut destinations, "destinations").await?;
    Ok(destinations.iter().map(Destination::stored).collect())
}

/// Refuse a destination change that would push a monitor that attaches the group past the
/// receiver limit, as the hosted API refuses it.
fn refuse_oversized_monitors(
    receivers: &dyn Receivers,
    group_id: &str,
    destinations: &[Value],
    attached: &[AttachedMonitor],
) -> Result<(), ApiError> {
    let edited = GroupRecord {
        id: group_id.to_owned(),
        name: String::new(),
        description: None,
        destinations: destinations.to_vec(),
        deleted_at: None,
        created_by: None,
        updated_by: None,
        created_at: DateTime::<Utc>::MIN_UTC,
        updated_at: DateTime::<Utc>::MIN_UTC,
    };
    let oversized: Vec<&str> = attached
        .iter()
        .filter(|monitor| {
            let groups = monitor.other_groups.iter().chain(std::iter::once(&edited));
            let entries = monitor
                .delivery_configs
                .iter()
                .chain(groups.flat_map(|g| g.destinations.iter()));
            receiver_count(receivers, entries) > MAX_DELIVERY_CONFIGS
        })
        .map(|monitor| monitor.name.as_str())
        .collect();
    if oversized.is_empty() {
        return Ok(());
    }
    let names: Vec<String> = oversized.iter().take(10).map(|n| py_repr(n)).collect();
    Err(ApiError::text(
        StatusCode::CONFLICT,
        format!(
            "This change would make {} reach more than {MAX_DELIVERY_CONFIGS} receivers. Split the \
             group or remove it from those monitors.",
            names.join(", ")
        ),
    ))
}

/// Refuse a move that would give a monitor more than 10 groups, or make one reach more than 20
/// receivers through its delivery configs and its groups after the move, as the hosted API refuses
/// it; the first refusal wins.
fn refuse_crowded_or_oversized(
    receivers: &dyn Receivers,
    moving: &[MovingMonitor],
) -> Result<(), ApiError> {
    let names = |found: &[&str]| -> String {
        found
            .iter()
            .take(10)
            .map(|n| py_repr(n))
            .collect::<Vec<String>>()
            .join(", ")
    };
    let crowded: Vec<&str> = moving
        .iter()
        .filter(|monitor| monitor.group_ids.len() > MAX_MONITOR_NOTIFICATION_GROUPS)
        .map(|monitor| monitor.name.as_str())
        .collect();
    if !crowded.is_empty() {
        return Err(ApiError::text(
            StatusCode::CONFLICT,
            format!(
                "Moving would give {} more than {MAX_MONITOR_NOTIFICATION_GROUPS} notification \
                 groups. Pick fewer groups, or change those monitors first.",
                names(&crowded)
            ),
        ));
    }
    let oversized: Vec<&str> = moving
        .iter()
        .filter(|monitor| {
            let entries = monitor
                .delivery_configs
                .iter()
                .chain(monitor.groups.iter().flat_map(|g| g.destinations.iter()));
            receiver_count(receivers, entries) > MAX_DELIVERY_CONFIGS
        })
        .map(|monitor| monitor.name.as_str())
        .collect();
    if !oversized.is_empty() {
        return Err(ApiError::text(
            StatusCode::CONFLICT,
            format!(
                "Moving would make {} reach more than {MAX_DELIVERY_CONFIGS} receivers. Pick other \
                 groups, or change those monitors first.",
                names(&oversized)
            ),
        ));
    }
    Ok(())
}

pub(super) fn monitoring(ctx: &Ctx) -> Result<Monitoring, ApiError> {
    ctx.app.monitoring().cloned().ok_or_else(|| {
        tracing::error!("monitoring is not configured: the server was built without its stores");
        ApiError::internal()
    })
}

/// What hides destinations' secrets on reads and puts them back on saves.
fn secrets(ctx: &Ctx) -> Secrets<'_> {
    Secrets {
        receivers: ctx.app.receivers().as_ref(),
        fingerprints: Fingerprints::new(&ctx.app.signing_secret().secret),
    }
}

pub(super) fn store_failed(error: impl std::fmt::Display) -> ApiError {
    tracing::error!(%error, "a monitor store read or write failed");
    ApiError::internal()
}

fn name_taken(name: &str) -> ApiError {
    ApiError::text(
        StatusCode::CONFLICT,
        format!(
            "A notification group named {} already exists.",
            py_repr(name)
        ),
    )
}

// ── Handlers ──

async fn list(ctx: Ctx) -> Result<Response, ApiError> {
    let values = v::query_values(ctx.query.as_deref());
    let mut issues = Issues::new();
    if let Some(query) = values.get("query") {
        v::string(
            &mut issues,
            &Path::query("query"),
            &Value::String(query.clone()),
            None,
            Some(200),
        );
    }
    if !issues.is_empty() {
        return Ok(invalid(issues, &LIST_KNOWN, &[]));
    }
    let monitoring = monitoring(&ctx)?;
    let keys = secrets(&ctx);
    let groups = monitoring.store.live_groups().await.map_err(store_failed)?;
    let counts = monitoring
        .store
        .group_monitor_counts()
        .await
        .map_err(store_failed)?;
    let mut shown: Vec<GroupView> = groups
        .iter()
        .map(|group| view(group, counts.get(&group.id).copied().unwrap_or(0), &keys))
        .collect();
    let needle = values
        .get("query")
        .map(|query| py_strip(query).to_lowercase())
        .unwrap_or_default();
    if !needle.is_empty() {
        shown.retain(|group| matches(group, &needle, ctx.app.receivers().as_ref()));
    }
    Ok(json_response(StatusCode::OK, &GroupList { groups: shown }))
}

async fn create(ctx: Ctx) -> Result<Response, ApiError> {
    let receivers = ctx.app.receivers().as_ref();
    let input = match create_body(ctx.body.as_ref(), ctx.app.webhook_networks(), receivers) {
        Ok(input) => input,
        Err(answer) => return Ok(answer),
    };
    let caller = ctx.caller()?.clone();
    let monitoring = monitoring(&ctx)?;
    let stored: Vec<Value> = input.destinations.iter().map(Destination::stored).collect();
    refuse_unsent_kinds(receivers, &input.destinations)?;
    receivers.refuse_hidden(&stored)?;
    let stored = prepare_destinations(&monitoring, receivers, input.destinations).await?;
    let now = ctx.app.clock().now();
    let actor = caller.actor();
    let record = GroupRecord {
        id: uuid::Uuid::new_v4().to_string(),
        name: input.name.clone(),
        description: input.description,
        destinations: stored,
        deleted_at: None,
        created_by: Some(actor.clone()),
        updated_by: Some(actor),
        created_at: now,
        updated_at: now,
    };
    match monitoring
        .store
        .create_group(record)
        .await
        .map_err(store_failed)?
    {
        GroupCreated::Created(group) => {
            tracing::info!(target: "struct_api::audit", action = "create", group_id = %group.id, actor = %caller.actor(), channel = ctx.channel, "notification group change");
            Ok(json_response(
                StatusCode::CREATED,
                &view(&group, 0, &secrets(&ctx)),
            ))
        }
        GroupCreated::NameTaken => Err(name_taken(&input.name)),
    }
}

async fn get(ctx: Ctx) -> Result<Response, ApiError> {
    let monitoring = monitoring(&ctx)?;
    let id = ctx.param("group_id");
    let Some(group) = monitoring.store.group(id).await.map_err(store_failed)? else {
        return Err(ApiError::text(StatusCode::NOT_FOUND, NOT_FOUND));
    };
    let using = monitoring
        .store
        .monitors_using_group(id)
        .await
        .map_err(store_failed)?;
    Ok(json_response(
        StatusCode::OK,
        &view(&group, using.len() as u64, &secrets(&ctx)),
    ))
}

/// `GET /notification-groups/{group_id}/monitors` (`NotificationGroupService.list_monitors`): each
/// live monitor that attaches the group, once even when it names the group twice, by name, as its
/// id and name. Disabled monitors are listed, deleted ones are not. 404 when the group is missing
/// or deleted.
async fn monitors(ctx: Ctx) -> Result<Response, ApiError> {
    let monitoring = monitoring(&ctx)?;
    let id = ctx.param("group_id");
    if monitoring
        .store
        .group(id)
        .await
        .map_err(store_failed)?
        .is_none()
    {
        return Err(ApiError::text(StatusCode::NOT_FOUND, NOT_FOUND));
    }
    let using = monitoring
        .store
        .monitors_using_group(id)
        .await
        .map_err(store_failed)?;
    let monitors: Vec<Value> = using
        .into_iter()
        .map(|(id, name)| json!({"id": id, "name": name}))
        .collect();
    Ok(json_response(
        StatusCode::OK,
        &json!({ "monitors": monitors }),
    ))
}

async fn update(ctx: Ctx) -> Result<Response, ApiError> {
    let receivers = ctx.app.receivers().as_ref();
    let input = match update_body(ctx.body.as_ref(), ctx.app.webhook_networks(), receivers) {
        Ok(input) => input,
        Err(answer) => return Ok(answer),
    };
    let caller = ctx.caller()?.clone();
    let monitoring = monitoring(&ctx)?;
    let id = ctx.param("group_id").to_owned();
    let incoming = match input.destinations {
        Some(destinations) => {
            Some(prepare_destinations(&monitoring, receivers, destinations).await?)
        }
        None => None,
    };
    let keys = secrets(&ctx);
    let edit =
        |existing: &GroupRecord, attached: &[AttachedMonitor]| -> Result<Vec<Value>, ApiError> {
            let restored =
                keys.restore(incoming.clone().unwrap_or_default(), &existing.destinations)?;
            // Counted again with the hidden values back, under the guard: what a destination hides
            // may decide the receivers it reaches.
            if receiver_count(receivers, &restored) > MAX_GROUP_RECEIVERS {
                return Err(ApiError::text(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    group_receiver_limit_text(),
                ));
            }
            refuse_oversized_monitors(receivers, &id, &restored, attached)?;
            Ok(restored)
        };
    let update = GroupUpdate {
        name: input.name.clone(),
        description: input.description,
        destinations: incoming.is_some().then_some(&edit as DestinationsEdit<'_>),
        expected_updated_at: input.expected_updated_at,
        updated_by: Some(caller.actor()),
        now: ctx.app.clock().now(),
    };
    match monitoring
        .store
        .update_group(&id, update)
        .await
        .map_err(store_failed)?
    {
        GroupUpdated::Updated {
            group,
            monitor_count,
        } => {
            tracing::info!(target: "struct_api::audit", action = "update", group_id = %group.id, actor = %caller.actor(), channel = ctx.channel, "notification group change");
            Ok(json_response(
                StatusCode::OK,
                &view(&group, monitor_count, &secrets(&ctx)),
            ))
        }
        GroupUpdated::NotFound => Err(ApiError::text(StatusCode::NOT_FOUND, NOT_FOUND)),
        GroupUpdated::NameTaken => Err(name_taken(input.name.as_deref().unwrap_or(""))),
        GroupUpdated::Refused(refusal) => Err(refusal),
        GroupUpdated::Changed { updated_at } => Err(ApiError::typed(
            StatusCode::CONFLICT,
            "group_changed",
            format!(
                "This notification group changed since it was read (updated at {}). Read it again and \
                 make the change again; nothing was saved.",
                python_isoformat(updated_at)
            ),
        )),
    }
}

async fn delete(ctx: Ctx) -> Result<Response, ApiError> {
    let caller = ctx.caller()?.clone();
    let monitoring = monitoring(&ctx)?;
    let id = ctx.param("group_id");
    let actor = caller.actor();
    match monitoring
        .store
        .delete_group(id, Some(&actor), ctx.app.clock().now())
        .await
        .map_err(store_failed)?
    {
        GroupDeleted::Deleted => {
            tracing::info!(target: "struct_api::audit", action = "delete", group_id = %id, actor = %actor, channel = ctx.channel, "notification group change");
            Ok(json_response(StatusCode::OK, &json!({ "deleted": true })))
        }
        GroupDeleted::NotFound => Err(ApiError::text(StatusCode::NOT_FOUND, NOT_FOUND)),
        GroupDeleted::InUse { monitors } => {
            let names: Vec<String> = monitors.iter().take(10).map(|n| py_repr(n)).collect();
            let more = if monitors.len() > 10 {
                format!(" and {} more", monitors.len() - 10)
            } else {
                String::new()
            };
            Err(ApiError::text(
                StatusCode::CONFLICT,
                format!(
                    "This notification group is still used by {}{more}. Remove it from those \
                     monitors first.",
                    names.join(", ")
                ),
            ))
        }
    }
}

/// Move every live monitor that attaches the group to the groups named, then delete it, in one
/// step. Each monitor keeps its other groups and gains each one named that it lacks.
async fn move_and_delete(ctx: Ctx) -> Result<Response, ApiError> {
    let targets = match move_body(ctx.body.as_ref()) {
        Ok(targets) => targets,
        Err(answer) => return Ok(answer),
    };
    let caller = ctx.caller()?.clone();
    let id = ctx.param("group_id").to_owned();
    if targets.contains(&id) {
        return Err(ApiError::text(
            StatusCode::BAD_REQUEST,
            "to_group_ids: a group can't be moved to itself.",
        ));
    }
    let monitoring = monitoring(&ctx)?;
    let receivers = ctx.app.receivers().as_ref();
    let check = |moving: &[MovingMonitor]| refuse_crowded_or_oversized(receivers, moving);
    let actor = caller.actor();
    match monitoring
        .store
        .move_and_delete_group(&id, &targets, &check, Some(&actor), ctx.app.clock().now())
        .await
        .map_err(store_failed)?
    {
        GroupMoved::Moved { monitors } => {
            tracing::info!(target: "struct_api::audit", action = "move_and_delete", group_id = %id, moved = monitors.len(), actor = %actor, channel = ctx.channel, "notification group change");
            let moved: Vec<Value> = monitors
                .into_iter()
                .map(|(id, name)| json!({ "id": id, "name": name }))
                .collect();
            Ok(json_response(
                StatusCode::OK,
                &json!({ "deleted": true, "movedMonitors": moved }),
            ))
        }
        GroupMoved::NotFound => Err(ApiError::text(StatusCode::NOT_FOUND, NOT_FOUND)),
        GroupMoved::UnknownTargets(missing) => Err(ApiError::text(
            StatusCode::BAD_REQUEST,
            format!("Unknown notification group(s): {}", missing.join(", ")),
        )),
        GroupMoved::Refused(refusal) => Err(refusal),
    }
}

pub(crate) fn list_groups(ctx: Ctx) -> HandlerFuture {
    Box::pin(list(ctx))
}

pub(crate) fn create_group(ctx: Ctx) -> HandlerFuture {
    Box::pin(create(ctx))
}

pub(crate) fn get_group(ctx: Ctx) -> HandlerFuture {
    Box::pin(get(ctx))
}

pub(crate) fn list_group_monitors(ctx: Ctx) -> HandlerFuture {
    Box::pin(monitors(ctx))
}

pub(crate) fn update_group(ctx: Ctx) -> HandlerFuture {
    Box::pin(update(ctx))
}

pub(crate) fn delete_group(ctx: Ctx) -> HandlerFuture {
    Box::pin(delete(ctx))
}

pub(crate) fn move_and_delete_group(ctx: Ctx) -> HandlerFuture {
    Box::pin(move_and_delete(ctx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_are_written_as_python_writes_them() {
        let at = DateTime::parse_from_rfc3339("2026-11-01T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(python_isoformat(at), "2026-11-01T10:00:00+00:00");
        let at = DateTime::parse_from_rfc3339("2026-11-01T10:00:00.12Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(python_isoformat(at), "2026-11-01T10:00:00.120000+00:00");
    }
}
