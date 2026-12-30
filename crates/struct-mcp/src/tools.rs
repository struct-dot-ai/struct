//! The tools: each call is one request to one route of the API, and each tool is named as the
//! hosted MCP server names it where that costs nothing. A tool's arguments fill the route's path
//! parameters, its query and its JSON body as the route reads them; nothing else happens on the
//! way, so a tool can do exactly what its route does, with the same checks, refusals and masking.
//! Which key may call a tool is the route's own rule ([`struct_api::route_for`]). A tool that
//! serves several routes, as the hosted tool of the same name does, picks one from its arguments
//! ([`Alternates`]).
//!
//! The input schemas describe what the routes read. Objects whose shape a route checks itself (a
//! monitor's condition, a destination's config, a telemetry query) stay open, so a field the route
//! learns later needs no new schema.

use http::Method;
use serde_json::{json, Map, Value};

/// Where a tool's arguments go besides the path and the query.
#[derive(Debug, Clone, Copy)]
pub enum Body {
    /// No body.
    None,
    /// Every argument that fills neither the path nor the query, as the JSON body.
    Rest,
    /// The value of this one argument, an object, as the JSON body.
    Argument(&'static str),
    /// What this makes of the arguments [`Body::Rest`] sends, as the JSON body: for a tool that
    /// takes them in another shape than its route.
    Shaped(fn(Map<String, Value>) -> Map<String, Value>),
}

/// Another route a tool may call instead of its own: `method`, `path`, `query` and `body` as
/// [`ToolDef`] has them.
#[derive(Debug, Clone)]
pub struct Alternate {
    pub method: Method,
    pub path: &'static str,
    pub query: &'static [(&'static str, &'static str)],
    pub body: Body,
}

/// Which route a call goes to: `Ok(None)` for the tool's own, `Ok(Some(i))` for `routes[i]`, or
/// `Err` with what to correct when the arguments do not go together.
pub type Pick = fn(&Map<String, Value>) -> Result<Option<usize>, String>;

/// The other routes of a tool that serves several, and how a call picks one.
#[derive(Debug, Clone)]
pub struct Alternates {
    pub routes: Vec<Alternate>,
    pub pick: Pick,
}

/// One tool and the route it calls.
#[derive(Debug, Clone)]
pub struct ToolDef {
    pub name: &'static str,
    pub description: &'static str,
    pub method: Method,
    /// The route's path, as the API names it, with `{parameter}` for each argument it takes.
    pub path: &'static str,
    /// Arguments sent as query parameters: `(argument, parameter)`.
    pub query: &'static [(&'static str, &'static str)],
    pub body: Body,
    /// The JSON Schema of the arguments, an object.
    pub schema: Value,
    /// What `tools/list` tells a client about the tool, as the hosted service tells it.
    pub hints: &'static [Hint],
    /// The other routes the tool may call, for a tool that serves several.
    pub alternates: Option<Alternates>,
}

impl ToolDef {
    /// Every route the tool may call, its own first: `(method, path)`.
    pub fn routes(&self) -> Vec<(&Method, &'static str)> {
        let mut routes = vec![(&self.method, self.path)];
        if let Some(alternates) = &self.alternates {
            routes.extend(alternates.routes.iter().map(|r| (&r.method, r.path)));
        }
        routes
    }
}

/// A hint about a tool, as MCP's tool annotations carry it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hint {
    /// Changes nothing (`readOnlyHint`); such a tool is idempotent too.
    ReadOnly,
    /// May overwrite, stop or remove something, not only add (`destructiveHint`).
    Destructive,
    /// The same call again has no further effect (`idempotentHint`).
    Idempotent,
    /// Reaches past this server: it sends to Slack, webhooks or PagerDuty (`openWorldHint`).
    OpenWorld,
}

const READ: &[Hint] = &[Hint::ReadOnly];

/// The `{parameter}` names of a path, in order.
pub fn path_parameters(path: &str) -> Vec<&str> {
    path.split('/')
        .filter_map(|part| part.strip_prefix('{').and_then(|p| p.strip_suffix('}')))
        .collect()
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": properties, "required": required})
}

fn id(what: &str) -> Value {
    json!({"type": "string", "description": what})
}

/// Whether a call gave `argument`: present and not null.
fn given(arguments: &Map<String, Value>, argument: &str) -> bool {
    arguments
        .get(argument)
        .is_some_and(|value| !value.is_null())
}

/// `diff_observations`: the field-level route when observation_ids is given.
fn pick_diff(arguments: &Map<String, Value>) -> Result<Option<usize>, String> {
    Ok(given(arguments, "observation_ids").then_some(0))
}

/// `observations_status`: a publication with revision, a page of Observations with
/// observations=true, the scope otherwise. revision and observations are exclusive, and cursor and
/// limit go only with observations.
fn pick_status(arguments: &Map<String, Value>) -> Result<Option<usize>, String> {
    let observations = arguments.get("observations").and_then(Value::as_bool) == Some(true);
    let revision = given(arguments, "revision");
    let paging = given(arguments, "cursor")
        || arguments
            .get("limit")
            .is_some_and(|limit| !limit.is_null() && limit != &json!(100));
    if (revision && observations) || (!observations && paging) {
        return Err(
            "observations_status takes revision or observations, not both; cursor and \
            limit go only with observations."
                .into(),
        );
    }
    Ok(if revision {
        Some(0)
    } else if observations {
        Some(1)
    } else {
        None
    })
}

/// A synthetic monitor's body: its tools take what counts as a pass as arguments of their own, and
/// its routes as one object, `assertions`. An argument given as null is one left out.
fn synthetic_monitor(mut arguments: Map<String, Value>) -> Map<String, Value> {
    arguments.retain(|_, value| !value.is_null());
    let assertions: Map<String, Value> = ["statuses", "max_duration_ms", "body_contains"]
        .into_iter()
        .filter_map(|name| arguments.remove_entry(name))
        .collect();
    if !assertions.is_empty() {
        arguments.insert("assertions".into(), Value::Object(assertions));
    }
    arguments
}

/// The body of a synthetic monitor's test, which stores nothing: the route takes a definition whole,
/// and so with a name.
fn synthetic_monitor_test(arguments: Map<String, Value>) -> Map<String, Value> {
    let mut body = synthetic_monitor(arguments);
    body.insert("name".into(), json!("test"));
    body
}

/// The request of a synthetic monitor and what counts as a pass, as its create, update and test
/// take them.
fn synthetic_monitor_request() -> Map<String, Value> {
    let fields = json!({
        "url": {"type": "string", "description": "A public http or https URL. It is shown to every \
            reader: put a secret in a header, not here"},
        "method": {"type": "string", "enum": ["GET", "HEAD"]},
        "headers": {"type": "object", "additionalProperties": {"type": "string"},
            "description": "Up to 20 request headers, name to value. Values are stored encrypted \
                and never read back"},
        "timeout_seconds": {"type": "integer", "minimum": 1, "maximum": 20,
            "description": "How long one attempt may take; 10 when left out of a new one"},
        "statuses": {"type": "array", "items": {"type": "string"}, "minItems": 1, "maxItems": 10,
            "description": "Accepted statuses: codes such as \"200\" and classes such as \"2xx\" \
                (the default)"},
        "max_duration_ms": {"type": "integer", "minimum": 1, "maximum": 20000,
            "description": "The longest an answer may take"},
        "body_contains": {"type": "string", "minLength": 1, "maxLength": 256,
            "description": "A text the body must contain (GET only), looked for in its first 1 MiB"}
    });
    match fields {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// A synthetic monitor's fields, as create and update take them.
fn synthetic_monitor_fields() -> Map<String, Value> {
    let mut fields = synthetic_monitor_request();
    for (name, schema) in [
        (
            "name",
            json!({"type": "string", "description": "Unique, 1 to 100 characters"}),
        ),
        (
            "interval_seconds",
            json!({"type": "integer", "enum": [60, 300, 900, 3600]}),
        ),
        (
            "enabled",
            json!({"type": "boolean", "description": "False stores it without running it"}),
        ),
        (
            "alert",
            json!({"type": "boolean", "description": "Whether it has an alert; true for a new one \
                when left out"}),
        ),
        (
            "notification_group_ids",
            json!({"type": "array", "items": {"type": "string"}, "maxItems": 20,
                "description": "Groups the alert notifies (list_notification_groups)"}),
        ),
    ] {
        fields.insert(name.into(), schema);
    }
    fields
}

/// A notification group's destinations, as the group routes take them. A destination's `config`
/// stays open: the route checks it and names what it refuses.
fn destinations() -> Value {
    json!({
        "type": "array",
        "description": "One entry per receiver: a Slack channel ({\"type\": \"slack\", \"config\": \
            {\"channel\": \"C0123ABCDE\", \"bot_token\": \"xoxb-...\"}}), a webhook ({\"type\": \
            \"webhook\", \"config\": {\"url\": \"https://...\", \"hmac_secret\": \"...\", \
            \"headers\": {...}}}) or a PagerDuty service ({\"type\": \"pagerduty\", \"config\": \
            {\"routing_key\": \"<32 hex characters>\", \"region\": \"us\", \"label\": \"...\"}}), each \
            with an optional \"repeatIntervalSeconds\" (at least 60) for reminders while an alert still \
            fires. A Slack channel is its id (C...) or a Slack link that holds it, not its name; Struct \
            posts there with the bot token of your Slack app. Secrets show as ******** in every \
            answer; a destination sent back as read keeps its stored secrets, so send what you read \
            where you change nothing.",
        "items": {
            "type": "object",
            "properties": {
                "type": {"type": "string", "enum": ["slack", "webhook", "pagerduty"]},
                "config": {"type": "object", "description": "slack: channel, bot_token; webhook: \
                    url, hmac_secret (optional), headers (optional, name to value); pagerduty: \
                    routing_key (an Events API v2 key), region (us or eu, optional), label \
                    (optional)"},
                "repeatIntervalSeconds": {"type": ["integer", "null"], "minimum": 60}
            },
            "required": ["type", "config"]
        }
    })
}

/// A monitor's fields, as create and update take them. The condition is checked by the route.
fn monitor_fields() -> Map<String, Value> {
    let fields = json!({
        "name": {"type": "string", "description": "Unique among the monitors, up to 255 characters"},
        "description": {"type": ["string", "null"]},
        "severity": {"type": "string", "enum": ["info", "warning", "critical"]},
        "source_type": {"type": "string", "enum": ["condition", "template"],
            "description": "condition: a Struct condition in source_config.condition; template: one \
                of list_monitor_templates in source_config.template_id, with its params"},
        "source_config": {"type": "object", "description": "{\"condition\": <a struct-condition/1 \
            document>} (read condition_guide first, and check it with preview_monitor), or \
            {\"template_id\": ..., \"params\": {...}}"},
        "enabled": {"type": "boolean"},
        "for_seconds": {"type": "integer", "minimum": 0,
            "description": "How long the condition must hold before the monitor fires"},
        "recovery_for_seconds": {"type": "integer", "minimum": 0},
        "notification_group_ids": {"type": "array", "items": {"type": "string"},
            "description": "Groups the monitor sends to (list_notification_groups)"},
        "delivery_configs": {"type": "array", "items": {"type": "object"},
            "description": "The monitor's own webhooks (administrator key only): \
                {\"type\": \"webhook\", \"config\": {\"url\": ...}}"},
        "no_data_behavior": {"type": "string", "enum": ["ignore", "resolve", "alert"]},
        "no_data_threshold_seconds": {"type": "integer", "minimum": 60},
        "group_expiry_seconds": {"type": "integer"},
        "labels": {"type": "object"},
        "threshold": {"type": "object",
            "description": "A template's threshold: {\"comparator\": \"gt\", \"value\": 1}"},
        "cadence_seconds": {"type": "integer",
            "description": "Leave out for a condition: its cadence decides"},
        "evaluation_window_seconds": {"type": "integer",
            "description": "Leave out for a condition: its window decides"},
        "group_by_keys": {"type": "array", "items": {"type": "string"},
            "description": "Leave out for a condition: its groupBy decides"}
    });
    match fields {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// Every tool, in the order `tools/list` gives them.
pub fn catalog() -> Vec<ToolDef> {
    let create_monitor = monitor_fields();
    let mut update_monitor = monitor_fields();
    update_monitor.insert("monitor_id".into(), id("The monitor's id"));
    let mut update_synthetic_monitor = synthetic_monitor_fields();
    update_synthetic_monitor.insert("monitor_id".into(), id("The synthetic monitor's id"));
    vec![
        // ── Notification groups (the administrator key) ──
        ToolDef {
            name: "list_notification_groups",
            description: "List the notification groups: named sets of Slack channels, webhooks and \
                PagerDuty services that monitors send their alerts to, with how many monitors use \
                each. Secrets show as ********.",
            method: Method::GET,
            path: "/api/notification-groups/",
            query: &[("query", "query")],
            body: Body::None,
            schema: object(
                json!({"query": {"type": "string", "description": "Only groups whose name, \
                    description, Slack channel id or webhook host contains this"}}),
                &[],
            ),
            hints: READ,
            alternates: None,
        },
        ToolDef {
            name: "get_notification_group",
            description: "Read one notification group and its destinations. Secrets show as \
                ********.",
            method: Method::GET,
            path: "/api/notification-groups/{group_id}",
            query: &[],
            body: Body::None,
            schema: object(json!({"group_id": id("The group's id")}), &["group_id"]),
            hints: READ,
            alternates: None,
        },
        ToolDef {
            name: "create_notification_group",
            description: "Create a notification group. A Slack channel needs the bot token of your \
                Slack app (bot_token), which Struct posts with; a webhook may have a signing secret \
                (hmac_secret); a PagerDuty service needs its routing key (routing_key). A secret \
                given here reaches your model provider with the rest of this call; answers show it \
                as ********. Check the group with test_notification_group.",
            method: Method::POST,
            path: "/api/notification-groups/",
            query: &[],
            body: Body::Rest,
            schema: object(
                json!({
                    "name": {"type": "string", "description": "Unique among the groups"},
                    "description": {"type": ["string", "null"]},
                    "destinations": destinations()
                }),
                &["name", "destinations"],
            ),
            hints: &[Hint::OpenWorld],
            alternates: None,
        },
        ToolDef {
            name: "update_notification_group",
            description: "Change a notification group: only the fields given change. destinations \
                replaces the whole list: send the destinations get_notification_group returned, with \
                your change, and pass its updatedAt as expected_updated_at so a change someone made \
                since is refused, not overwritten. A destination sent back as read keeps its stored \
                secrets.",
            method: Method::PATCH,
            path: "/api/notification-groups/{group_id}",
            query: &[],
            body: Body::Rest,
            schema: object(
                json!({
                    "group_id": id("The group's id"),
                    "name": {"type": "string"},
                    "description": {"type": ["string", "null"]},
                    "destinations": destinations(),
                    "expected_updated_at": {"type": "string",
                        "description": "The updatedAt the group had when you read it"}
                }),
                &["group_id"],
            ),
            hints: &[Hint::Destructive, Hint::Idempotent, Hint::OpenWorld],
            alternates: None,
        },
        ToolDef {
            name: "delete_notification_group",
            description: "Delete a notification group that no monitor uses.",
            method: Method::DELETE,
            path: "/api/notification-groups/{group_id}",
            query: &[],
            body: Body::None,
            schema: object(json!({"group_id": id("The group's id")}), &["group_id"]),
            hints: &[Hint::Destructive, Hint::Idempotent],
            alternates: None,
        },
        ToolDef {
            name: "test_notification_group",
            description: "Send a clearly marked test message to every destination of a group, and \
                answer each one's outcome: Slack's own reason for a channel or token it refuses, a \
                webhook's status.",
            method: Method::POST,
            path: "/api/notification-groups/{group_id}/test",
            query: &[],
            body: Body::None,
            schema: object(json!({"group_id": id("The group's id")}), &["group_id"]),
            hints: &[Hint::OpenWorld],
            alternates: None,
        },
        ToolDef {
            name: "list_notification_group_monitors",
            description: "List the monitors that send to a notification group.",
            method: Method::GET,
            path: "/api/notification-groups/{group_id}/monitors",
            query: &[],
            body: Body::None,
            schema: object(json!({"group_id": id("The group's id")}), &["group_id"]),
            hints: READ,
            alternates: None,
        },
        // ── Monitors ──
        ToolDef {
            name: "list_monitors",
            description: "List the monitors, with their state.",
            method: Method::GET,
            path: "/api/monitors/",
            query: &[("q", "q")],
            body: Body::None,
            schema: object(
                json!({"q": {"type": "string", "description": "Only monitors whose name, \
                    description or service contains this"}}),
                &[],
            ),
            hints: READ,
            alternates: None,
        },
        ToolDef {
            name: "get_monitor",
            description: "Read one monitor: its condition, settings, state and groups.",
            method: Method::GET,
            path: "/api/monitors/{monitor_id}",
            query: &[],
            body: Body::None,
            schema: object(json!({"monitor_id": id("The monitor's id")}), &["monitor_id"]),
            hints: READ,
            alternates: None,
        },
        ToolDef {
            name: "create_monitor",
            description: "Create a monitor. Write its condition after reading condition_guide, check \
                it with preview_monitor, and attach notification groups for where its alerts go. An \
                enabled monitor runs one real check before it is saved.",
            method: Method::POST,
            path: "/api/monitors/",
            query: &[],
            body: Body::Rest,
            schema: json!({
                "type": "object",
                "properties": Value::Object(create_monitor),
                "required": ["name", "source_type", "source_config"]
            }),
            hints: &[Hint::OpenWorld],
            alternates: None,
        },
        ToolDef {
            name: "update_monitor",
            description: "Change a monitor: only the fields given change. Changing source_type needs \
                source_config with it.",
            method: Method::PUT,
            path: "/api/monitors/{monitor_id}",
            query: &[],
            body: Body::Rest,
            schema: json!({
                "type": "object",
                "properties": Value::Object(update_monitor),
                "required": ["monitor_id"]
            }),
            hints: &[Hint::Destructive, Hint::Idempotent, Hint::OpenWorld],
            alternates: None,
        },
        ToolDef {
            name: "delete_monitor",
            description: "Delete a monitor. Its open alerts close, and their channels are told.",
            method: Method::DELETE,
            path: "/api/monitors/{monitor_id}",
            query: &[],
            body: Body::None,
            schema: object(json!({"monitor_id": id("The monitor's id")}), &["monitor_id"]),
            hints: &[Hint::Destructive, Hint::Idempotent, Hint::OpenWorld],
            alternates: None,
        },
        ToolDef {
            name: "preview_monitor",
            description: "Check a monitor's condition before saving it, as a save would, and see how \
                it would have fired over its recent history.",
            method: Method::POST,
            path: "/api/monitors/preview",
            query: &[],
            body: Body::Rest,
            schema: object(
                json!({
                    "name": {"type": "string"},
                    "source_type": {"type": "string", "enum": ["condition", "template"]},
                    "source_config": {"type": "object", "description": "As create_monitor takes it"},
                    "threshold": {"type": "object"},
                    "cadence_seconds": {"type": "integer"},
                    "evaluation_window_seconds": {"type": "integer"},
                    "for_seconds": {"type": "integer", "minimum": 0},
                    "group_by_keys": {"type": "array", "items": {"type": "string"}},
                    "backtest_window_days": {"type": "integer", "minimum": 1, "maximum": 30,
                        "description": "Accepted but ignored; the preview chooses its history window"}
                }),
                &["source_type", "source_config"],
            ),
            hints: READ,
            alternates: None,
        },
        ToolDef {
            name: "silence_monitor",
            description: "Silence a monitor until a time: no new checks start until then.",
            method: Method::POST,
            path: "/api/monitors/{monitor_id}/silence",
            query: &[],
            body: Body::Rest,
            schema: object(
                json!({
                    "monitor_id": id("The monitor's id"),
                    "silenced_until": {"type": "string", "format": "date-time",
                        "description": "When the silence ends, with a time zone"},
                    "reason": {"type": "string"}
                }),
                &["monitor_id", "silenced_until"],
            ),
            hints: &[Hint::Destructive],
            alternates: None,
        },
        ToolDef {
            name: "unsilence_monitor",
            description: "End a monitor's silence now.",
            method: Method::DELETE,
            path: "/api/monitors/{monitor_id}/silence",
            query: &[],
            body: Body::None,
            schema: object(json!({"monitor_id": id("The monitor's id")}), &["monitor_id"]),
            hints: &[Hint::Destructive, Hint::Idempotent],
            alternates: None,
        },
        ToolDef {
            name: "list_monitor_firings",
            description: "List firings, newest first: of one monitor, or of every monitor (then \
                only open ones unless open_only is false, and from the last day unless since says).",
            method: Method::GET,
            path: "/api/monitors/firings",
            query: &[
                ("monitor_id", "monitor_id"),
                ("open_only", "open_only"),
                ("since", "since"),
                ("limit", "limit"),
                ("offset", "offset"),
            ],
            body: Body::None,
            schema: object(
                json!({
                    "monitor_id": id("Only this monitor's firings"),
                    "open_only": {"type": "boolean"},
                    "since": {"type": "string", "format": "date-time"},
                    "limit": {"type": "integer", "minimum": 1},
                    "offset": {"type": "integer", "minimum": 0}
                }),
                &[],
            ),
            hints: READ,
            alternates: None,
        },
        ToolDef {
            name: "get_monitor_firing",
            description: "Read one firing of a monitor: when it opened and closed, its values and \
                where its alerts went.",
            method: Method::GET,
            path: "/api/monitors/{monitor_id}/firings/{firing_id}",
            query: &[],
            body: Body::None,
            schema: object(
                json!({"monitor_id": id("The monitor's id"), "firing_id": id("The firing's id")}),
                &["monitor_id", "firing_id"],
            ),
            hints: READ,
            alternates: None,
        },
        ToolDef {
            name: "resolve_monitor_firing",
            description: "Close an open firing by hand. Its destinations may be sent an all-clear.",
            method: Method::POST,
            path: "/api/monitors/{monitor_id}/firings/{firing_id}/resolve",
            query: &[],
            body: Body::Rest,
            schema: object(
                json!({
                    "monitor_id": id("The monitor's id"),
                    "firing_id": id("The firing's id"),
                    "reason": {"type": "string"}
                }),
                &["monitor_id", "firing_id"],
            ),
            hints: &[Hint::Destructive, Hint::Idempotent, Hint::OpenWorld],
            alternates: None,
        },
        ToolDef {
            name: "get_monitor_timeseries",
            description: "Read a monitor's value over time, with its threshold and firings.",
            method: Method::GET,
            path: "/api/monitors/{monitor_id}/timeseries",
            query: &[
                ("window_seconds", "window_seconds"),
                ("bucket_seconds", "bucket_seconds"),
            ],
            body: Body::None,
            schema: object(
                json!({
                    "monitor_id": id("The monitor's id"),
                    "window_seconds": {"type": "integer"},
                    "bucket_seconds": {"type": "integer"}
                }),
                &["monitor_id"],
            ),
            hints: READ,
            alternates: None,
        },
        ToolDef {
            name: "list_monitor_templates",
            description: "List the monitor templates: ready-made conditions with their parameters.",
            method: Method::GET,
            path: "/api/monitors/templates",
            query: &[],
            body: Body::None,
            schema: object(json!({}), &[]),
            hints: READ,
            alternates: None,
        },
        // ── Synthetic monitors (reading takes monitors:read, everything else the administrator key:
        // a test and a run make Struct call a URL the caller names) ──
        ToolDef {
            name: "list_synthetic_monitors",
            description: "List the synthetic monitors: the GET or HEAD requests Struct sends to \
                public endpoints on a schedule. Each has its url, method, interval, what counts as a \
                pass (assertions), whether it is on, the id of the monitor that alerts for it \
                (alertMonitorId) and how its last run went: lastRunAt, lastSuccessAt, \
                lastStatusCode, lastError and consecutiveFailures (failed runs in a row; its alert \
                fires at 2). Header values are never returned: each header reads back as its name \
                with the value ********. maxMonitors is how many there can be.",
            method: Method::GET,
            path: "/api/synthetic-monitors",
            query: &[],
            body: Body::None,
            schema: object(json!({}), &[]),
            hints: READ,
            alternates: None,
        },
        ToolDef {
            name: "get_synthetic_monitor",
            description: "Read one synthetic monitor: its request, what counts as a pass, its \
                schedule and its last run. Its runs are stored as the metrics \
                synthetic.monitor.success, synthetic.monitor.duration, synthetic.monitor.attempts \
                and synthetic.monitor.tls.days_remaining, with \
                resource.struct.synthetic.monitor_id set to its id: use query_telemetry for its \
                history.",
            method: Method::GET,
            path: "/api/synthetic-monitors/{monitor_id}",
            query: &[],
            body: Body::None,
            schema: object(
                json!({"monitor_id": id("The synthetic monitor's id")}),
                &["monitor_id"],
            ),
            hints: READ,
            alternates: None,
        },
        ToolDef {
            name: "create_synthetic_monitor",
            description: "Create a synthetic monitor: Struct sends the request on a schedule, stores \
                each run as metrics, and alerts after two failed runs in a row. It is not run first: \
                call test_synthetic_monitor with the same request and pass values (url, method, \
                headers, timeout_seconds, statuses, max_duration_ms, body_contains) to check it. One \
                that is on has its first run within about a minute. Unless alert is false, a monitor \
                is created with it (severity critical, named \"Synthetic monitor: <name>\") that \
                notifies notification_group_ids. Refused, with nothing stored, with 400 \
                unsafe_synthetic_monitor_url for a URL that is not public or carries credentials, \
                400 invalid_synthetic_monitor for a definition a run could not send, and 409 \
                synthetic_monitor_name_taken. After any other error, such as one from its alert, \
                Struct tries to delete what it stored but may not manage to, and the synthetic \
                monitor can stay with no alert linked (alertMonitorId null): look for its name with \
                list_synthetic_monitors. Correct any input the error names first, such as a \
                notification group that doesn't exist: the same input gets the same error. Then, if \
                it is there, don't create it again: call update_synthetic_monitor with alert: true, \
                its notification_group_ids and what you corrected, or delete it. A header value \
                given here reaches your model provider with the rest of this call.",
            method: Method::POST,
            path: "/api/synthetic-monitors",
            query: &[],
            body: Body::Shaped(synthetic_monitor),
            schema: object(
                Value::Object(synthetic_monitor_fields()),
                &["name", "url"],
            ),
            hints: &[Hint::OpenWorld],
            alternates: None,
        },
        ToolDef {
            name: "update_synthetic_monitor",
            description: "Change a synthetic monitor. Only supplied fields change. headers replaces \
                every header: send the ones to keep with the value ******** and they keep their \
                stored values. statuses, max_duration_ms and body_contains are one group: supplying \
                any of them replaces all three, so send the ones to keep too. The alert's name, \
                condition and on/off follow the synthetic monitor; alert: true creates the alert if \
                there is none and alert: false deletes it. If the answer is an error from the alert \
                (400, 409, 500 or 503), the synthetic monitor's own change is stored and the alert \
                is not in step yet. When the error names an input to correct, such as a \
                notification group that doesn't exist (400) or an alert name another monitor has \
                (409), the same call gets the same error: correct it, then send the change again. \
                Send the same change again only after a temporary failure: 500, 503, or a 409 that \
                says the alert was busy or changed. Refused with 409 synthetic_monitor_changed when \
                someone else kept changing it: read it and send the change again.",
            method: Method::PATCH,
            path: "/api/synthetic-monitors/{monitor_id}",
            query: &[],
            body: Body::Shaped(synthetic_monitor),
            schema: object(Value::Object(update_synthetic_monitor), &["monitor_id"]),
            hints: &[Hint::Destructive, Hint::Idempotent, Hint::OpenWorld],
            alternates: None,
        },
        ToolDef {
            name: "delete_synthetic_monitor",
            description: "Delete a synthetic monitor, its alert and its stored headers. Metrics \
                already stored stay until they expire.",
            method: Method::DELETE,
            path: "/api/synthetic-monitors/{monitor_id}",
            query: &[],
            body: Body::None,
            schema: object(
                json!({"monitor_id": id("The synthetic monitor's id")}),
                &["monitor_id"],
            ),
            hints: &[Hint::Destructive, Hint::Idempotent],
            alternates: None,
        },
        ToolDef {
            name: "test_synthetic_monitor",
            description: "Make one run of a definition now and return how it went. Nothing is stored \
                and no alert is created. Returns passed, attempts (2 when the first attempt failed \
                and was tried once more), statusCode, durationSeconds and, on a fail, errorType \
                (dns, connect, tls, timeout, status, assertion, redirect or unsafe_url) and error. \
                It can take up to about 50 seconds for an endpoint that does not answer. Refused \
                with 503 runner_busy when Struct could not make the run just now: nothing was learnt \
                about the endpoint, so try again in a few seconds. The arguments are \
                create_synthetic_monitor's request and pass values.",
            method: Method::POST,
            path: "/api/synthetic-monitors/test",
            query: &[],
            body: Body::Shaped(synthetic_monitor_test),
            schema: object(Value::Object(synthetic_monitor_request()), &["url"]),
            hints: &[Hint::OpenWorld],
            alternates: None,
        },
        ToolDef {
            name: "run_synthetic_monitor",
            description: "Make one run of a stored synthetic monitor now and return how it went, as \
                test_synthetic_monitor does. Nothing is stored: not its metrics, not its last run, \
                not when its next run is due, not the count its alert reads, so it neither fires nor \
                resolves an alert. Refused with 503 runner_busy when Struct could not make the run \
                just now.",
            method: Method::POST,
            path: "/api/synthetic-monitors/{monitor_id}/run",
            query: &[],
            body: Body::None,
            schema: object(
                json!({"monitor_id": id("The synthetic monitor's id")}),
                &["monitor_id"],
            ),
            hints: &[Hint::OpenWorld],
            alternates: None,
        },
        // ── Telemetry ──
        ToolDef {
            name: "describe_telemetry",
            description: "Describe the telemetry Struct holds: services, span and log fields, metric \
                names and their labels, with sample values. Use it to find the names a condition or \
                a query needs. Its answer can be up to five minutes old; query_telemetry reads \
                telemetry that has just arrived.",
            method: Method::GET,
            path: "/api/telemetry/describe",
            query: &[
                ("signal", "signal"),
                ("search", "search"),
                ("service", "service"),
                ("field", "field"),
                ("page", "page"),
                ("page_size", "pageSize"),
                ("lookback", "lookback"),
            ],
            body: Body::None,
            schema: object(
                json!({
                    "signal": {"type": "string", "enum": ["traces", "logs", "metrics"]},
                    "search": {"type": "string", "description": "Only names that contain this"},
                    "service": {"type": "string", "description": "Only this service's telemetry"},
                    "field": {"type": "string", "description": "One field, with its sample values"},
                    "page": {"type": "integer", "minimum": 1},
                    "page_size": {"type": "integer", "minimum": 5, "maximum": 100},
                    "lookback": {"type": "string", "enum": ["1h", "24h", "7d"],
                        "description": "How far back to look; 24h when left out"}
                }),
                &["signal"],
            ),
            hints: READ,
            alternates: None,
        },
        ToolDef {
            name: "query_telemetry",
            description: "Run a telemetry query: a Struct query document over traces, logs or \
                metrics. The document needs \"kind\": \"query\", a range such as \
                {\"last\": \"1h\"}, a result (scalar, table, time_series, raw, trace, trace_summary, \
                distribution or fields) and its queries, each with a name and a signal. Write a \
                traces or logs aggregation as a call: count(), rate(), count_distinct(user.id), \
                avg(duration) or p95(duration); count() and rate() take no field. A metrics query \
                takes a metric object instead. A time_series result needs a top-level step, such as \
                \"5m\". With more than one query and no formula, set output to the name or names to \
                return; a raw, trace_summary, distribution or fields result over more than one query \
                needs output to name one query. condition_guide has the language and worked \
                examples (top_n, multi_output, paging): call it with an example's name as topic for \
                a complete document to adapt. describe_telemetry lists the field and metric names.",
            method: Method::POST,
            path: "/api/telemetry/query",
            query: &[],
            body: Body::Rest,
            schema: json!({
                "type": "object",
                "properties": {"document": {"type": "object", "description":
                    "The query document: {\"kind\": \"query\", \"range\": {\"last\": \"1h\"}, \
                    \"result\": \"table\", \"queries\": [...]}. The route checks it, and each \
                    refusal says how to fix it."}},
                "required": ["document"],
                "examples": [
                    {"document": {
                        "kind": "query",
                        "range": {"last": "15m"},
                        "result": "raw",
                        "queries": [{
                            "name": "errors",
                            "signal": "logs",
                            "filter": "severity_number >= 17",
                            "select": ["timestamp", "service.name", "severity_text", "body"],
                            "order": [{"by": "timestamp", "direction": "desc"}],
                            "limit": 20
                        }]
                    }},
                    {"document": {
                        "kind": "query",
                        "range": {"last": "1h"},
                        "result": "time_series",
                        "step": "5m",
                        "queries": [{
                            "name": "spans",
                            "signal": "traces",
                            "aggregation": "count()",
                            "groupBy": ["service.name"]
                        }]
                    }}
                ]
            }),
            hints: READ,
            alternates: None,
        },
        ToolDef {
            name: "condition_guide",
            description: "The Struct condition language: omit topic to read the guide for writing \
                condition documents (monitors and queries over traces, logs and metrics) and the \
                list of worked examples; pass topic for one worked example, a complete document \
                with a note, to adapt. If your instructions already include the guide, only ask \
                for examples.",
            method: Method::GET,
            path: "/api/telemetry/guide",
            query: &[("topic", "topic")],
            body: Body::None,
            schema: object(
                json!({"topic": {"type": "string", "description":
                    "A worked example's name (slo_burn, freshness, heartbeat, named_set, \
                    time_to_full, counter_rate, histogram, shift, per_entity, top_n, paging, \
                    multi_output, distribution, trace, each_new_row, ...). Omit it to read the \
                    whole guide and the list of examples."}}),
                &[],
            ),
            hints: READ,
            alternates: None,
        },
        // ── Observations (an API key with observations:publish, or the administrator key) ──
        ToolDef {
            name: "list_observation_scopes",
            description: "Find the Observation scope ID for a service and environment: every scope, \
                by service then environment, with its head, baseline and ready revisions.",
            method: Method::GET,
            path: "/api/observations/scopes",
            query: &[],
            body: Body::None,
            schema: object(json!({}), &[]),
            hints: READ,
            alternates: None,
        },
        ToolDef {
            name: "validate_observations",
            description: "Validate exact SIL text with Struct's compiler; nothing is stored. Inspect \
                valid and diagnostics: an invalid document is an answer, not an error. Send the \
                document as a string, without parsing or re-encoding it; at most 8 MiB of UTF-8. \
                runtime is python or node and must match the service. A Node target's module is the \
                package name and the file's path in it (@acme/agent/src/planner.ts), its symbol the \
                function's lexical path (Worker.prototype.run). Node supports enter, return and \
                unwind with a compatible SDK and a transformed target. Locals reads are Python only. \
                On Node, parent: \"current\" reads the active app span at start; see \
                https://docs.struct.ai/observability/instrumentation/typescript#node-observation-span-parenting. \
                Verify SDK health and captured rows in the intended process after publication.",
            method: Method::POST,
            path: "/api/observations/validate",
            query: &[],
            body: Body::Rest,
            schema: object(
                json!({"document": {"type": "string", "description": "The exact SIL text"}}),
                &["document"],
            ),
            hints: READ,
            alternates: None,
        },
        ToolDef {
            name: "draft_observations",
            description: "Create an immutable draft; nothing is published. request holds \
                serviceName, environment, target, expectedTargetRevision and operations. target is \
                {\"kind\": \"baseline\"} for permanent capture or {\"kind\": \"overlay\", \"id\": ...} for \
                temporary capture; a new overlay needs completion {\"expiresAfterSeconds\": ...} or \
                {\"expiresAt\": ...}, and the operation {\"kind\": \"endOverlay\"} ends one early. \
                expectedTargetRevision is that target's revision (0 when new). The optional document \
                is exact SIL text, at most 8 MiB. One operation per Observation (addObservation, \
                setVersions, prependVersions, setDescription, stopObservation, restoreObservation, \
                removeObservation, setOverlayExpiry). An API key may only add Observations or end an \
                overlay. The answer has advisory findings; review the draft with diff_observations \
                before publish_observations. If adding a baseline for future code, put \
                [awaiting-code] alone on the first line of the Observation's description. An \
                Observation produces telemetry; a monitor evaluates a condition over telemetry. \
                Reuse signals that answer the question. For a gap prefer a useful baseline; use \
                overlays for one-off capture. A lost answer may leave an unpublished draft; making \
                another never publishes it.",
            method: Method::POST,
            path: "/api/observations/drafts",
            query: &[],
            body: Body::Argument("request"),
            schema: object(
                json!({"request": {
                    "type": "object",
                    "description": "The draft, as POST /api/observations/drafts takes it",
                    "properties": {
                        "serviceName": {"type": "string"},
                        "environment": {"type": "string"},
                        "target": {"type": "object", "description": "{\"kind\": \"baseline\"} or \
                            {\"kind\": \"overlay\", \"id\": ...}"},
                        "expectedTargetRevision": {"type": "integer", "minimum": 0},
                        "operations": {"type": "array", "items": {"type": "object"},
                            "description": "{\"kind\": \"addObservation\", \"observationId\": ...} \
                                and the other kinds; one per Observation"},
                        "document": {"type": "string", "description": "Exact SIL text"},
                        "completion": {"type": "object",
                            "description": "A new overlay's {\"expiresAfterSeconds\": ...} or \
                                {\"expiresAt\": ...}"},
                        "dependencies": {"type": "array", "items": {"type": "object"},
                            "description": "An overlay's [{\"observationId\": ..., \
                                \"baselineRevision\": ...}]"}
                    },
                    "required": ["serviceName", "environment", "target", "expectedTargetRevision",
                        "operations"]
                }}),
                &["request"],
            ),
            hints: &[],
            alternates: None,
        },
        ToolDef {
            name: "diff_observations",
            description: "Review a draft before publishing. Without observation_ids, read one page \
                of before/after per Observation with summary counts (added, changed, removed) for \
                the whole draft; pass nextCursor as cursor to continue. Cursors pin the scope head. \
                On cursor_stale, restart without a cursor and review again. With observation_ids \
                (at most 50 distinct IDs; more is too_many_observations), read what each one's \
                versions do, field by field, in contentChanges: path ([\"when\"], [\"capture\", name], \
                [\"emit\", kind], [\"start\", \"at\"], [\"on\", 0, \"when\"]...) with before and after as \
                exact JSON text of the normalized value. Versions with the same definitionId are \
                unchanged and not listed; the others are compared in order, an added version lists \
                every field, and a removed one lists none. IDs the draft doesn't touch come back in \
                missing; cursor and limit don't apply. Findings are advisory; publish repeats all \
                state-dependent checks.",
            method: Method::GET,
            path: "/api/observations/drafts/{draft_id}/diff",
            query: &[("cursor", "cursor"), ("limit", "limit")],
            body: Body::None,
            schema: object(
                json!({
                    "draft_id": id("The draft's id"),
                    "cursor": {"type": "string", "description": "nextCursor of the page before"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 500},
                    "observation_ids": {"type": "array", "items": {"type": "string"}, "minItems": 1,
                        "description": "Read these Observations' field-level changes instead"}
                }),
                &["draft_id"],
            ),
            hints: READ,
            alternates: Some(Alternates {
                routes: vec![Alternate {
                    method: Method::GET,
                    path: "/api/observations/drafts/{draft_id}/diff/observations",
                    query: &[("observation_ids", "observationId")],
                    body: Body::None,
                }],
                pick: pick_diff,
            }),
        },
        ToolDef {
            name: "publish_observations",
            description: "Publish an existing baseline or overlay draft once. Retry the SAME \
                draft_id after a timeout or transient failure to recover its original receipt. \
                Stale or conflicting drafts need a new reviewed draft. An API key publishes only its \
                own drafts. Publication does not mean SDK installation: after SDK polling and fresh \
                traffic, call verify_observations with the receipt's scopeId and since_seconds 300, \
                compare the scope's headRevision with publicationRevision, add observation_id for a \
                changed ID from the diff, and check the expected output fields and metric samples \
                after publishedAt. A stopped configuration does not confirm fleet withdrawal.",
            method: Method::POST,
            path: "/api/observations/drafts/{draft_id}/publish",
            query: &[],
            body: Body::None,
            schema: object(json!({"draft_id": id("The draft's id")}), &["draft_id"]),
            hints: &[Hint::Destructive, Hint::Idempotent],
            alternates: None,
        },
        ToolDef {
            name: "preview_observations",
            description: "Optionally estimate volume when requested or when uncertain about a hot \
                path. Use preview_monitor to test an alert condition on recorded data. This tool \
                publishes a temporary overlay with the draft's targets and conditions where every \
                output is a counter and no values are sent; it needs publishing authority. Each call \
                starts a new preview; one runs per draft at a time. Read counts with \
                get_observation_preview after the first 60-second collection. End it early with \
                stop_observation_preview; list running previews with list_observation_previews.",
            method: Method::POST,
            path: "/api/observations/drafts/{draft_id}/preview",
            query: &[],
            body: Body::Rest,
            schema: object(
                json!({
                    "draft_id": id("The draft's id"),
                    "duration_seconds": {"type": "integer", "minimum": 60, "maximum": 900,
                        "description": "How long the preview runs; 300 when left out"}
                }),
                &["draft_id"],
            ),
            hints: &[],
            alternates: None,
        },
        ToolDef {
            name: "get_observation_preview",
            description: "Read a preview's counts: matches and matches per second per output and \
                per process, and processes that could not install it. status is no_data_yet until \
                the first collection; final is false until 5 minutes after the preview expires or \
                ends. Counts are an upper bound on what the draft would emit.",
            method: Method::GET,
            path: "/api/observations/previews/{preview_id}",
            query: &[],
            body: Body::None,
            schema: object(json!({"preview_id": id("The preview's id")}), &["preview_id"]),
            hints: READ,
            alternates: None,
        },
        ToolDef {
            name: "stop_observation_preview",
            description: "End a preview early: publishes endOverlay on its overlay, and SDKs \
                remove it on a poll after the configuration is ready. A preview that already ended \
                or expired is returned with publication null and nothing published, so retrying is \
                safe. An API key stops only previews it started. Counts stay readable with \
                get_observation_preview and can be final from 5 minutes after the end; its final \
                field says when they are.",
            method: Method::POST,
            path: "/api/observations/previews/{preview_id}/stop",
            query: &[],
            body: Body::None,
            schema: object(json!({"preview_id": id("The preview's id")}), &["preview_id"]),
            hints: &[Hint::Destructive, Hint::Idempotent],
            alternates: None,
        },
        ToolDef {
            name: "list_observation_previews",
            description: "List the running previews, latest deadline first, with who started \
                each, its source draft and its deadline. include_ended adds previews that ended or \
                expired in the last 5 minutes; scope_id narrows it to one scope. truncated means \
                more matched than limit. Read counts with get_observation_preview; stop one with \
                stop_observation_preview.",
            method: Method::GET,
            path: "/api/observations/previews",
            query: &[
                ("scope_id", "scopeId"),
                ("include_ended", "includeEnded"),
                ("limit", "limit"),
            ],
            body: Body::None,
            schema: object(
                json!({
                    "scope_id": id("Only this scope's previews"),
                    "include_ended": {"type": "boolean"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 500}
                }),
                &[],
            ),
            hints: READ,
            alternates: None,
        },
        ToolDef {
            name: "observations_status",
            description: "Read a scope's head, baseline and ready revisions (scope_id comes from \
                a draft or list_observation_scopes). Supply revision for its immutable publication \
                receipt and artifact deliveryStatus, or observations=true for one page of \
                Observations with their baseline and overlay owners (nextCursor continues). These \
                modes are exclusive, and cursor and limit go only with observations. ready means an \
                artifact exists, not that any SDK installed it or stopped.",
            method: Method::GET,
            path: "/api/observations/scopes/{scope_id}",
            query: &[],
            body: Body::None,
            schema: object(
                json!({
                    "scope_id": id("The scope's id"),
                    "revision": {"type": "integer", "minimum": 1},
                    "observations": {"type": "boolean"},
                    "cursor": {"type": "string", "description": "nextCursor of the page before"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 500}
                }),
                &["scope_id"],
            ),
            hints: READ,
            alternates: Some(Alternates {
                routes: vec![
                    Alternate {
                        method: Method::GET,
                        path: "/api/observations/scopes/{scope_id}/publications/{revision}",
                        query: &[],
                        body: Body::None,
                    },
                    Alternate {
                        method: Method::GET,
                        path: "/api/observations/scopes/{scope_id}/observations",
                        query: &[("cursor", "cursor"), ("limit", "limit")],
                        body: Body::None,
                    },
                ],
                pick: pick_status,
            }),
        },
        ToolDef {
            name: "verify_observations",
            description: "Read live evidence for the current scope. Use the receipt's scopeId and \
                optionally a changed observation_id. Check artifactReady, process and target health, \
                trace and log counts and metricsSeen. For truncated results narrow to one ID; check \
                healthTruncated and metricsTruncated separately. Delivering means at least one \
                signal in the window, which can include older data. lastSeenAt covers traces and \
                logs only. Get expected output names with get_observation, and inspect fresh fields \
                and metric dimensions with query_telemetry. This does not identify installed \
                versions or confirm fleet withdrawal.",
            method: Method::GET,
            path: "/api/observations/scopes/{scope_id}/verify",
            query: &[
                ("since_seconds", "since_seconds"),
                ("observation_id", "observation_id"),
            ],
            body: Body::None,
            schema: object(
                json!({
                    "scope_id": id("The scope's id"),
                    "since_seconds": {"type": "integer", "minimum": 60, "maximum": 2592000,
                        "description": "How far back to look; 3600 when left out"},
                    "observation_id": {"type": "string", "description": "Only this Observation"}
                }),
                &["scope_id"],
            ),
            hints: READ,
            alternates: None,
        },
        ToolDef {
            name: "observations_history",
            description: "Read who changed Observations and when, newest first: publications, \
                plus unpublished drafts with include_drafts. scope_id narrows it to one scope's \
                publications and drafts. Each entry names its actor; clientName is self-declared, \
                never proof of identity. No SIL is returned. Pass nextCursor as cursor to continue.",
            method: Method::GET,
            path: "/api/observations/history",
            query: &[
                ("scope_id", "scopeId"),
                ("include_drafts", "includeDrafts"),
                ("cursor", "cursor"),
                ("limit", "limit"),
            ],
            body: Body::None,
            schema: object(
                json!({
                    "scope_id": id("Only this scope"),
                    "include_drafts": {"type": "boolean"},
                    "cursor": {"type": "string", "description": "nextCursor of the page before"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 500}
                }),
                &[],
            ),
            hints: READ,
            alternates: None,
        },
        ToolDef {
            name: "get_observation",
            description: "Read one Observation with each version's definition, to edit and redraft \
                it. A baseline whose description's first line is [awaiting-code] was published for \
                code that is not running yet; it never overrides health. Verify after rollout and \
                clear that line with setDescription once the target works. versions is the \
                effective configured list (overlay versions first); enabled says whether it runs, \
                and a stopped Observation keeps its versions. memberships says which owner \
                contributes each. To edit, pick one owner and take its memberships in order, each \
                with the content.source of the version with the same definitionId. source is exact \
                JSON text: SIL tells 1 from 1.0, so insert each source text unchanged and edit it as \
                text, never re-serialized from a parsed copy. Build the document text {version: \
                content.languageVersion, runtime: content.runtime, observations: [{id, description, \
                versions: [{description (leave out when null), definition: <source text>}]}]}. \
                Draft setVersions for that owner: a baseline at scope.baselineRevision; an overlay \
                at its overlays[].revision, with dependencies [{observationId, baselineRevision: \
                observation.baselineRevision}] when that is above 0. Never copy another owner's \
                versions. content.definition is the stored normalized form, for reading only. Then \
                diff_observations and publish_observations. To stop a baseline Observation, draft \
                the operation stopObservation at scope.baselineRevision and publish it.",
            method: Method::GET,
            path: "/api/observations/scopes/{scope_id}/observations/{observation_id}",
            query: &[],
            body: Body::None,
            schema: object(
                json!({
                    "scope_id": id("The scope's id"),
                    "observation_id": id("The Observation's id")
                }),
                &["scope_id", "observation_id"],
            ),
            hints: READ,
            alternates: None,
        },
    ]
}
