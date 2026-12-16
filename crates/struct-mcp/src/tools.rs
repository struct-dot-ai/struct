//! The tools: each one a call to one route of the API, named as the hosted MCP server names it
//! where that costs nothing. A tool's arguments fill the route's path parameters, its query and its
//! JSON body as the route reads them; nothing else happens on the way, so a tool can do exactly
//! what its route does, with the same checks, refusals and masking. Which key may call a tool is
//! the route's own rule ([`struct_api::route_for`]).
//!
//! The input schemas describe what the routes read. Objects whose shape a route checks itself (a
//! monitor's condition, a destination's config, a telemetry query) stay open, so a field the route
//! learns later needs no new schema.

use http::Method;
use serde_json::{json, Map, Value};

/// Where a tool's arguments go besides the path and the query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Body {
    /// No body.
    None,
    /// Every argument that fills neither the path nor the query, as the JSON body.
    Rest,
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
        },
        ToolDef {
            name: "query_telemetry",
            description: "Run a telemetry query: a Struct query document over traces, logs or \
                metrics. condition_guide describes the document.",
            method: Method::POST,
            path: "/api/telemetry/query",
            query: &[],
            body: Body::Rest,
            schema: object(
                json!({"document": {"type": "object", "description": "The query document"}}),
                &["document"],
            ),
            hints: READ,
        },
        ToolDef {
            name: "condition_guide",
            description: "Read the guide to writing Struct conditions and queries: their fields, \
                operators and examples. Read it before writing a monitor.",
            method: Method::GET,
            path: "/api/telemetry/guide",
            query: &[("topic", "topic")],
            body: Body::None,
            schema: object(
                json!({"topic": {"type": "string", "description": "One topic of the guide"}}),
                &[],
            ),
            hints: READ,
        },
    ]
}
