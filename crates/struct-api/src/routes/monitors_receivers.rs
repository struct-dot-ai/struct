//! Where alerts go, as monitors and notification groups name it: a destination's checks, how its
//! secrets are hidden on reads and kept on saves, how its receivers are counted, and the 422 that
//! never repeats a secret.
//!
//! A destination is stored as the hosted API stores it: `{type, repeat_interval_seconds, config}`
//! with the config's keys in snake case. Webhooks and Slack are this server's receivers
//! ([`crate::receivers::ServerReceivers`], whose steps are the rules here); a server given other
//! receivers ([`crate::App::with_receivers`]) checks, hides and keeps their kinds as they say. A
//! Slack destination carries the bot token of the installation's Slack app (`config.bot_token`),
//! since this server has no Slack connection to send with.
//!
//! **Secrets.** A webhook's `hmac_secret`, its header values and the path of its URL, and a Slack
//! destination's `bot_token`, are stored as given, so the evaluator can send with them. No read
//! returns them: each shows as `********`, and a webhook's URL as `https://host/********#tag`,
//! where `tag` is a keyed hash of the stored webhook, so an edit that sends the placeholders back
//! is matched to the webhook it came from and keeps its stored values. A placeholder that matches
//! nothing stored is refused (`webhook_secret_required`, `slack_token_required`): the caller types
//! the value again. No log line and no error carries a secret.

use std::collections::BTreeSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use http::StatusCode;
use ring::hmac;
use serde_json::{json, Map, Value};

use crate::error::ApiError;
use crate::store::monitoring::{Network, Resolve};
use crate::validation::Issue;

/// What a hidden value shows as.
pub(crate) const MASK: &str = crate::validation::MASK;
/// A group reaches at most this many receivers.
pub(crate) const MAX_GROUP_RECEIVERS: usize = 20;
/// A monitor reaches at most this many receivers through its configs and groups.
pub(crate) const MAX_DELIVERY_CONFIGS: usize = 20;
/// The webhook secret's spellings: a save stores `hmac_secret`; rows of the hosted API may hold
/// either.
const SECRET_KEYS: [&str; 2] = ["hmac_secret", "hmacSecret"];
const BOT_TOKEN_KEY: &str = "bot_token";
/// A Slack destination's signing secret, which turns its alert card's mute menu on.
const SIGNING_SECRET_KEY: &str = "signing_secret";
const PAGERDUTY_KEY_FIELDS: [&str; 2] = ["routing_key", "routingKey"];

// ── Refusals ──

/// 400 for a destination kind this server does not send to: one that belongs to the hosted
/// service, or `mcp_only`, which here is no delivery at all.
pub(crate) fn receiver_not_available(kind: &str) -> ApiError {
    let what = match kind {
        "sms" => "SMS destinations belong to Struct's hosted service.",
        "imessage" => "iMessage destinations belong to Struct's hosted service.",
        "email" => "Email delivery belongs to Struct's hosted service.",
        "mcp_only" => {
            "mcp_only is no delivery here: a monitor without receivers still records its firings, \
             which the MCP server's list_monitor_firings tool and GET /api/monitors/firings read."
        }
        "managed_monitors" => {
            "Managed Monitors triage (managed_monitors) belongs to Struct's hosted service."
        }
        _ => "This destination kind belongs to Struct's hosted service.",
    };
    ApiError::typed(
        StatusCode::BAD_REQUEST,
        "receiver_not_available",
        format!(
            "{what} This server sends alerts to webhooks, and to Slack and PagerDuty through \
             notification groups."
        ),
    )
}

/// 400 when a hidden webhook value matches nothing stored, as the hosted API answers it.
pub(crate) fn webhook_secret_required() -> ApiError {
    ApiError::typed(
        StatusCode::BAD_REQUEST,
        "webhook_secret_required",
        "A webhook's secret, header or URL is hidden. Enter the full value again to change it.",
    )
}

/// 400 when a hidden Slack bot token matches no stored destination of the same channel.
pub(crate) fn slack_token_required() -> ApiError {
    ApiError::typed(
        StatusCode::BAD_REQUEST,
        "slack_token_required",
        "A Slack destination's bot token is hidden. Enter the token again to change the channel it \
         posts to.",
    )
}

/// 400 when a hidden Slack signing secret matches no stored destination of the same channel.
pub(crate) fn slack_signing_secret_required() -> ApiError {
    ApiError::typed(
        StatusCode::BAD_REQUEST,
        "slack_signing_secret_required",
        "A Slack destination's signing secret is hidden. Enter the signing secret again to change \
         the channel it is for.",
    )
}

/// 400 when a hidden PagerDuty routing key matches nothing stored.
pub(crate) fn pagerduty_key_required() -> ApiError {
    ApiError::typed(
        StatusCode::BAD_REQUEST,
        "pagerduty_key_required",
        "A PagerDuty routing key is hidden. Enter the full key again to change it.",
    )
}

// ── Destinations as requests give them ──

/// One destination's fields, checked for their types: `type`, `repeat_interval_seconds` and
/// `config`.
#[derive(Debug, Clone)]
pub struct Destination {
    pub kind: String,
    pub repeat_interval_seconds: Option<i64>,
    pub config: Map<String, Value>,
}

impl Destination {
    /// As the hosted API stores it.
    pub fn stored(&self) -> Value {
        json!({
            "type": self.kind,
            "repeat_interval_seconds": self.repeat_interval_seconds,
            "config": Value::Object(self.config.clone()),
        })
    }
}

/// Why a destination's config was refused: the text the hosted API puts after
/// `destinations[<i>]: `.
pub(crate) type ConfigProblem = String;

/// Text with Python's `str.strip()` applied: whitespace, and the separators it counts as such.
pub(crate) fn py_strip(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// `repr()` of a string, as Python writes it in a message.
pub(crate) fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c if is_unprintable(c) => {
                let code = c as u32;
                if code <= 0xff {
                    out.push_str(&format!("\\x{code:02x}"));
                } else if code <= 0xffff {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    out.push_str(&format!("\\U{code:08x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Characters `repr()` escapes besides the ASCII controls: the C1 controls and the separators and
/// format characters most likely to appear. Python decides it from the Unicode database; a
/// character this misses is printed as it is.
fn is_unprintable(c: char) -> bool {
    let code = c as u32;
    (0x80..=0xa0).contains(&code)
        || code == 0xad
        || (0x2000..=0x200f).contains(&code)
        || (0x2028..=0x202f).contains(&code)
        || (0x205f..=0x206f).contains(&code)
        || code == 0x3000
        || code == 0xfeff
}

/// A Slack channel id as the hosted API recognises one: `C` or `G`, then 6 to 30 capitals or
/// digits.
pub(crate) fn is_slack_channel_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    matches!(bytes.first(), Some(b'C' | b'G'))
        && (7..=31).contains(&bytes.len())
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// The first channel id in a Slack link (`https://x.slack.com/archives/C0123ABCDE`), found as the
/// hosted API finds it: `[CG][A-Z0-9]{6,}` anywhere.
fn channel_id_in(text: &str) -> Option<&str> {
    let bytes = text.as_bytes();
    for start in 0..bytes.len() {
        if !matches!(bytes[start], b'C' | b'G') {
            continue;
        }
        let end = bytes[start + 1..]
            .iter()
            .position(|b| !(b.is_ascii_uppercase() || b.is_ascii_digit()))
            .map_or(bytes.len(), |n| start + 1 + n);
        if end - start > 6 {
            return text.get(start..end);
        }
    }
    None
}

/// A string field of a config, as the config's model reads it: by its camelCase or snake_case
/// name.
fn config_field<'a>(config: &'a Map<String, Value>, alias: &str, name: &str) -> Option<&'a Value> {
    config.get(alias).or_else(|| config.get(name))
}

/// `<field>: <message>` lines of one config's problems, as `validation_message` joins them.
fn config_problems(problems: &[(String, String)]) -> String {
    let joined: Vec<String> = problems
        .iter()
        .map(|(field, message)| format!("{field}: {message}"))
        .collect();
    format!("config: {}", joined.join("; "))
}

/// A Slack destination's config: the channel (required, at most 256 characters, not blank), the
/// bot token (required here) and the Slack app's signing secret (optional; blank is none). Stored
/// as `{"channel", "bot_token"}`, with `"signing_secret"` when there is one.
fn slack_config(config: &Map<String, Value>) -> Result<Map<String, Value>, ConfigProblem> {
    let mut problems: Vec<(String, String)> = Vec::new();
    let channel = match config.get("channel") {
        None => {
            problems.push(("channel".into(), "Field required".into()));
            None
        }
        Some(Value::String(text)) if text.chars().count() > 256 => {
            problems.push((
                "channel".into(),
                "String should have at most 256 characters".into(),
            ));
            None
        }
        Some(Value::String(text)) => {
            let value = py_strip(text);
            if value.is_empty() {
                problems.push((
                    "channel".into(),
                    "Value error, channel must name a Slack channel (id, #name or link)".into(),
                ));
                None
            } else {
                Some(value.to_owned())
            }
        }
        Some(_) => {
            problems.push(("channel".into(), "Input should be a valid string".into()));
            None
        }
    };
    let token = match config_field(config, "botToken", BOT_TOKEN_KEY) {
        None | Some(Value::Null) => {
            problems.push(("botToken".into(), "Field required".into()));
            None
        }
        Some(Value::String(text)) if py_strip(text).is_empty() => {
            problems.push((
                "botToken".into(),
                "Value error, botToken must be the Slack app's bot token (xoxb-...)".into(),
            ));
            None
        }
        Some(Value::String(text)) => Some(py_strip(text).to_owned()),
        Some(_) => {
            problems.push(("botToken".into(), "Input should be a valid string".into()));
            None
        }
    };
    let signing_secret = match config_field(config, "signingSecret", SIGNING_SECRET_KEY) {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if py_strip(text).is_empty() => None,
        Some(Value::String(text)) => Some(py_strip(text).to_owned()),
        Some(_) => {
            problems.push((
                "signingSecret".into(),
                "Input should be a valid string".into(),
            ));
            None
        }
    };
    if !problems.is_empty() {
        return Err(config_problems(&problems));
    }
    let mut stored = Map::new();
    stored.insert("channel".into(), Value::String(channel.unwrap_or_default()));
    stored.insert(
        BOT_TOKEN_KEY.into(),
        Value::String(token.unwrap_or_default()),
    );
    if let Some(secret) = signing_secret {
        stored.insert(SIGNING_SECRET_KEY.into(), Value::String(secret));
    }
    Ok(stored)
}

/// The names of a webhook config's own fields, as the hosted API's input-free messages keep them.
const WEBHOOK_CONFIG_NAMES: [&str; 4] = ["url", "hmac_secret", "hmacSecret", "headers"];

/// Reserved HTTP headers that customer webhook configs may not set (lowercase -> canonical),
/// shared with `struct_notify::webhook` so save validation, error scrubbing, and dispatch agree.
pub(crate) use struct_notify::webhook::RESERVED_HEADERS as RESERVED_WEBHOOK_HEADERS;

pub(crate) fn check_reserved_webhook_headers(headers: &Map<String, Value>) -> Result<(), String> {
    let mut found: Vec<&'static str> = Vec::new();
    for name in headers.keys() {
        if let Some((_, canonical)) = RESERVED_WEBHOOK_HEADERS
            .iter()
            .find(|(lower, _)| name.eq_ignore_ascii_case(lower))
        {
            if !found.contains(canonical) {
                found.push(*canonical);
            }
        }
    }
    found.sort_unstable();
    if found.is_empty() {
        return Ok(());
    }
    let label = if found.len() == 1 {
        "header name"
    } else {
        "header names"
    };
    Err(format!(
        "reserved {label} not allowed: {}",
        found.join(", ")
    ))
}

/// A webhook's config, as the hosted API's `WebhookDeliveryConfig` reads it: `url` (required),
/// `hmac_secret` and `headers` (a map of strings), both optional. Stored without the absent ones,
/// the secret as `hmac_secret` whichever spelling arrived.
fn webhook_config(
    config: &Map<String, Value>,
    allowed: &[Network],
) -> Result<Map<String, Value>, ConfigProblem> {
    let mut problems: Vec<(String, String)> = Vec::new();
    let url = match config.get("url") {
        None => {
            problems.push(("url".into(), "Field required".into()));
            None
        }
        Some(Value::String(url)) => Some(url.clone()),
        Some(_) => {
            problems.push(("url".into(), "Input should be a valid string".into()));
            None
        }
    };
    let (secret_name, secret) = match config.get("hmacSecret") {
        Some(value) => ("hmacSecret", Some(value)),
        None => ("hmac_secret", config.get("hmac_secret")),
    };
    let secret = match secret {
        None | Some(Value::Null) => None,
        Some(Value::String(secret)) => Some(secret.clone()),
        Some(_) => {
            problems.push((secret_name.into(), "Input should be a valid string".into()));
            None
        }
    };
    let headers = match config.get("headers") {
        None | Some(Value::Null) => None,
        Some(Value::Object(headers)) => {
            let mut kept = Map::new();
            for (name, value) in headers {
                match value {
                    Value::String(text) => {
                        kept.insert(name.clone(), Value::String(text.clone()));
                    }
                    // The hosted API's message names a header only by the config's own field
                    // names; any other key, a header's name included, reads `<key>`.
                    _ => problems.push((
                        format!(
                            "headers.{}",
                            if WEBHOOK_CONFIG_NAMES.contains(&name.as_str()) {
                                name.as_str()
                            } else {
                                "<key>"
                            }
                        ),
                        "Input should be a valid string".into(),
                    )),
                }
            }
            Some(kept)
        }
        Some(_) => {
            problems.push((
                "headers".into(),
                "Input should be a valid dictionary".into(),
            ));
            None
        }
    };
    if !problems.is_empty() {
        return Err(config_problems(&problems));
    }
    let url = url.unwrap_or_default();
    check_webhook_url_written(&url, allowed)?;
    if let Some(headers) = &headers {
        check_reserved_webhook_headers(headers)?;
    }
    let mut stored = Map::new();
    stored.insert("url".into(), Value::String(url));
    if let Some(secret) = secret {
        stored.insert("hmac_secret".into(), Value::String(secret));
    }
    if let Some(headers) = headers {
        stored.insert("headers".into(), Value::Object(headers));
    }
    Ok(stored)
}

/// The names a PagerDuty config's model declares (its fields, their camelCase aliases and its
/// regions), as the hosted API's input-free messages keep them.
const PAGERDUTY_CONFIG_NAMES: [&str; 10] = [
    "service_id",
    "serviceId",
    "service_name",
    "serviceName",
    "routing_key",
    "routingKey",
    "region",
    "label",
    "us",
    "eu",
];

/// The most characters a PagerDuty destination's label holds, counted as sent.
const PAGERDUTY_LABEL_CHARACTERS: usize = 128;

/// A connected PagerDuty service's id, as the hosted API takes one: a letter or digit, then up to
/// 63 letters, digits, `_` or `-`.
fn is_pagerduty_service_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// A manual Events API v2 routing key as the hosted API takes one: 32 hexadecimal characters, or
/// the placeholder a read shows in its place (`********`, with `#` and its 16-character tag).
fn is_pagerduty_routing_key(key: &str) -> bool {
    (key.len() == 32 && key.bytes().all(|b| b.is_ascii_hexdigit()))
        || key == MASK
        || masked_pagerduty_tag(key).is_some()
}

/// A PagerDuty destination's config, as the hosted API's `PagerDutyGroupDestinationConfig` reads
/// it. First each field, named by the key the request used: `serviceId`, `serviceName` and
/// `routingKey` text or null, `region` `us` or `eu` (`us` when absent; null is not a region), and
/// `label` text or null of at most 128 characters as sent. Then, every field being valid, the
/// config as a whole (`body`): a connected service's id or a manual Events API v2 routing key (or
/// the placeholder a read shows), not both, each of the form the hosted API takes; a message about
/// the whole config that repeats part of what it holds reads `Invalid value.`. Stored as
/// `{service_id | routing_key, region, label}` without surrounding spaces, a blank label left out,
/// and never a `service_name` the request sent: the hosted service sets that one.
fn pagerduty_config(config: &Map<String, Value>) -> Result<Map<String, Value>, ConfigProblem> {
    let mut problems: Vec<(String, String)> = Vec::new();
    // `Optional[str]`, read by its camelCase or snake_case name.
    let mut text = |alias: &'static str, name: &'static str| -> Option<String> {
        let (key, value) = match config.get(alias) {
            Some(value) => (alias, value),
            None => (name, config.get(name)?),
        };
        match value {
            Value::Null => None,
            Value::String(text) => Some(text.clone()),
            _ => {
                problems.push((key.into(), "Input should be a valid string".into()));
                None
            }
        }
    };
    let service_id = text("serviceId", "service_id");
    text("serviceName", "service_name");
    let routing_key = text("routingKey", "routing_key");
    let region = match config.get("region") {
        None => Some("us".to_owned()),
        Some(Value::String(region)) if region == "us" || region == "eu" => Some(region.clone()),
        Some(_) => {
            problems.push(("region".into(), "Input should be 'us' or 'eu'".into()));
            None
        }
    };
    let label = match config.get("label") {
        None | Some(Value::Null) => None,
        Some(Value::String(label)) if label.chars().count() > PAGERDUTY_LABEL_CHARACTERS => {
            problems.push((
                "label".into(),
                format!("String should have at most {PAGERDUTY_LABEL_CHARACTERS} characters"),
            ));
            None
        }
        Some(Value::String(label)) => Some(label.clone()),
        Some(_) => {
            problems.push(("label".into(), "Input should be a valid string".into()));
            None
        }
    };
    if !problems.is_empty() {
        return Err(config_problems(&problems));
    }
    let stripped = |text: Option<String>| {
        text.map(|text| py_strip(&text).to_owned())
            .filter(|text| !text.is_empty())
    };
    let (service_id, routing_key, label) =
        (stripped(service_id), stripped(routing_key), stripped(label));
    let refused = match (&service_id, &routing_key) {
        (Some(_), Some(_)) => Some(
            "Value error, a PagerDuty destination uses either serviceId or routingKey, not both",
        ),
        (None, None) => {
            Some("Value error, a PagerDuty destination needs a serviceId or a routingKey")
        }
        (Some(id), None) if !is_pagerduty_service_id(id) => {
            Some("Value error, serviceId is not a valid PagerDuty service id")
        }
        (None, Some(key)) if !is_pagerduty_routing_key(key) => Some(
            "Value error, routingKey must be a 32-character hexadecimal PagerDuty Events API v2 \
             routing key",
        ),
        _ => None,
    };
    if let Some(message) = refused {
        let whole = Value::Object(config.clone());
        let message = if echoes_input(message, &whole, &PAGERDUTY_CONFIG_NAMES) {
            INVALID_VALUE
        } else {
            message
        };
        return Err(config_problems(&[("body".into(), message.into())]));
    }
    let region = region.unwrap_or_else(|| "us".to_owned());
    let mut stored = Map::new();
    if let Some(id) = service_id {
        stored.insert("service_id".into(), Value::String(id));
    }
    if let Some(key) = routing_key {
        stored.insert("routing_key".into(), Value::String(key));
    }
    stored.insert("region".into(), Value::String(region));
    if let Some(label) = label {
        stored.insert("label".into(), Value::String(label));
    }
    Ok(stored)
}

/// Refuse hosted-only connected PagerDuty `service_id` destinations on this server.
pub(crate) fn resolve_pagerduty_destinations(destinations: &[Destination]) -> Result<(), ApiError> {
    for destination in destinations {
        if destination.kind != "pagerduty" {
            continue;
        }
        if destination
            .config
            .get("service_id")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
        {
            return Err(ApiError::typed(
                StatusCode::BAD_REQUEST,
                "receiver_not_available",
                "Connected PagerDuty services belong to Struct's hosted service. Give a \
                 PagerDuty Events API v2 routingKey on this server.",
            ));
        }
    }
    Ok(())
}

/// A destination's config checked for its kind and put in the form it is stored in, as the hosted
/// API's `NotificationGroupDestination.normalized` does. SMS and iMessage destinations pass
/// unchanged: the request is refused for them once its fields are checked.
/// `allowed`: the non-public networks the installation lets webhooks reach.
pub(crate) fn normalized(
    destination: &Destination,
    allowed: &[Network],
) -> Result<Destination, ConfigProblem> {
    let config = match destination.kind.as_str() {
        "slack" => slack_config(&destination.config)?,
        "webhook" => webhook_config(&destination.config, allowed)?,
        "pagerduty" => pagerduty_config(&destination.config)?,
        _ => destination.config.clone(),
    };
    Ok(Destination {
        config,
        ..destination.clone()
    })
}

/// How a Slack channel given as a link or a name is stored: a channel id as it is, the id a link
/// holds, and a name refused, since finding it would need a call to Slack this server does not
/// make. `field` names where the destinations came from (`destinations`).
pub(crate) fn resolve_slack_channels(
    destinations: &mut [Destination],
    field: &str,
) -> Result<(), ApiError> {
    for destination in destinations.iter_mut() {
        if destination.kind != "slack" {
            continue;
        }
        let channel = destination
            .config
            .get("channel")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let text = py_strip(&channel);
        if text.is_empty() || is_slack_channel_id(text) {
            continue;
        }
        if !text.starts_with('#') && text.contains('/') {
            match channel_id_in(text) {
                Some(id) => {
                    let id = id.to_owned();
                    destination
                        .config
                        .insert("channel".into(), Value::String(id));
                }
                None => {
                    return Err(ApiError::typed(
                        StatusCode::NOT_FOUND,
                        "channel_not_found",
                        format!(
                        "Slack channel {} in {field}: Slack has no channel {text} that Struct can \
                             see. If it is private, invite the Struct bot to it first.",
                        py_repr(text)
                    ),
                    ))
                }
            }
            continue;
        }
        return Err(ApiError::typed(
            StatusCode::BAD_REQUEST,
            "slack_channel_id_required",
            format!(
                "Slack channel {} in {field}: give the channel's id (C…) or a Slack link that holds \
                 it. This server does not look channel names up.",
                py_repr(text)
            ),
        ));
    }
    Ok(())
}

// ── Webhook addresses ──

const BLOCKED_HOSTS: [&str; 5] = [
    "localhost",
    "metadata",
    "metadata.google.internal",
    "metadata.googleapis.com",
    "fd00:ec2::254",
];

/// A URL's parts as Python's `urllib.parse.urlsplit` reads them.
struct UrlParts {
    scheme: String,
    netloc: String,
    path: String,
    query: String,
    fragment: String,
}

impl UrlParts {
    fn parse(url: &str) -> UrlParts {
        // What urlsplit removes first: leading C0 controls and spaces, then tabs and newlines.
        let url: String = url
            .trim_start_matches(|c: char| c <= ' ')
            .chars()
            .filter(|c| !matches!(c, '\t' | '\r' | '\n'))
            .collect();
        let mut rest = url.as_str();
        let mut scheme = String::new();
        if let Some(colon) = rest.find(':') {
            let candidate = &rest[..colon];
            let valid = candidate
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
                && candidate
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
            if colon > 0 && valid {
                scheme = candidate.to_ascii_lowercase();
                rest = &rest[colon + 1..];
            }
        }
        let mut netloc = String::new();
        if let Some(after) = rest.strip_prefix("//") {
            let end = after.find(['/', '?', '#']).unwrap_or(after.len());
            netloc = after[..end].to_owned();
            rest = &after[end..];
        }
        let (rest, fragment) = rest.split_once('#').unwrap_or((rest, ""));
        let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
        UrlParts {
            scheme,
            netloc,
            path: path.to_owned(),
            query: query.to_owned(),
            fragment: fragment.to_owned(),
        }
    }

    /// Why `urlsplit` refuses the netloc's brackets, if it does: one without the other, or
    /// brackets around anything but an IPv6 address (or a well-formed IPvFuture one).
    fn bracket_error(&self) -> Option<String> {
        let netloc = self.netloc.as_str();
        let (open, close) = (netloc.contains('['), netloc.contains(']'));
        if open != close {
            return Some("Invalid IPv6 URL".into());
        }
        if !open {
            return None;
        }
        let bracketed = netloc.split_once('[').map_or("", |(_, after)| {
            after.split_once(']').map_or(after, |(host, _)| host)
        });
        if let Some(future) = bracketed.strip_prefix('v') {
            let well_formed = future.split_once('.').is_some_and(|(version, rest)| {
                !version.is_empty()
                    && version.bytes().all(|b| b.is_ascii_hexdigit())
                    && !rest.is_empty()
                    && !rest.contains('\n')
            });
            return (!well_formed).then(|| "IPvFuture address is invalid".into());
        }
        if bracketed.parse::<Ipv4Addr>().is_ok() {
            return Some("An IPv4 address cannot be in brackets".into());
        }
        let (address, scope) = bracketed
            .split_once('%')
            .map_or((bracketed, None), |(address, scope)| (address, Some(scope)));
        if address.parse::<Ipv6Addr>().is_err()
            || scope.is_some_and(|s| s.is_empty() || s.contains('%'))
        {
            return Some(format!(
                "{} does not appear to be an IPv4 or IPv6 address",
                py_repr(bracketed)
            ));
        }
        None
    }

    /// Whether the netloc holds user information (`user:pass@`), even empty.
    fn has_userinfo(&self) -> bool {
        self.netloc.contains('@')
    }

    /// Whether the user information names a user or a password (Python's truthiness of them).
    fn names_credentials(&self) -> bool {
        self.netloc
            .rsplit_once('@')
            .is_some_and(|(userinfo, _)| userinfo.split(':').any(|part| !part.is_empty()))
    }

    fn hostinfo(&self) -> &str {
        self.netloc
            .rsplit_once('@')
            .map_or(self.netloc.as_str(), |(_, host)| host)
    }

    /// `hostname`: lower case, without brackets; `None` when empty.
    fn hostname(&self) -> Option<String> {
        let hostinfo = self.hostinfo();
        let host = match hostinfo.split_once('[') {
            Some((_, bracketed)) => bracketed.split_once(']').map_or(bracketed, |(h, _)| h),
            None => hostinfo.split_once(':').map_or(hostinfo, |(h, _)| h),
        };
        (!host.is_empty()).then(|| host.to_lowercase())
    }

    /// `port`: `Err` when it is not a number from 0 to 65535.
    fn port(&self) -> Result<Option<u16>, ()> {
        let hostinfo = self.hostinfo();
        let port = match hostinfo.split_once('[') {
            Some((_, bracketed)) => bracketed
                .split_once(']')
                .map_or("", |(_, after)| after)
                .split_once(':')
                .map_or("", |(_, port)| port),
            None => hostinfo.split_once(':').map_or("", |(_, port)| port),
        };
        if port.is_empty() {
            return Ok(None);
        }
        if !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err(());
        }
        port.parse::<u32>()
            .ok()
            .filter(|port| *port <= 65535)
            .map(|port| Some(port as u16))
            .ok_or(())
    }
}

/// A URL's host, as Python's `urlsplit(url).hostname` reads it: lower case, without brackets.
pub(crate) fn url_hostname(url: &str) -> Option<String> {
    UrlParts::parse(url).hostname()
}

/// A URL's network location as written (`user@host:port`), as Python's `urlsplit(url).netloc`
/// reads it; `None` where `urlsplit` refuses the URL: brackets that do not pair, or a bracketed
/// host that is not an IPv6 address or an IPvFuture one.
pub(crate) fn url_netloc(url: &str) -> Option<String> {
    let netloc = UrlParts::parse(url).netloc;
    let (open, close) = (netloc.contains('['), netloc.contains(']'));
    if open != close || (open && !bracketed_netloc_is_valid(&netloc)) {
        return None;
    }
    Some(netloc)
}

/// A URL's host and port as Python reads them from `urlsplit(url)` (`hostname`, `port`): the host
/// alone when there is no port or it is 0, `host:port` otherwise. `None` when `urlsplit` refuses
/// the URL, its port is not a number from 0 to 65535, or it has no host.
pub(crate) fn url_host_and_port(url: &str) -> Option<String> {
    url_netloc(url)?;
    let parts = UrlParts::parse(url);
    let port = parts.port().ok()?;
    let host = parts.hostname()?;
    Some(match port {
        Some(port) if port != 0 => format!("{host}:{port}"),
        _ => host,
    })
}

/// Python's `_check_bracketed_netloc`: nothing before the bracket, nothing but a port after it,
/// and an IPv6 or IPvFuture address inside.
fn bracketed_netloc_is_valid(netloc: &str) -> bool {
    let host_and_port = netloc.rsplit_once('@').map_or(netloc, |(_, rest)| rest);
    let hostname = match host_and_port.split_once('[') {
        Some((before, _)) if !before.is_empty() => return false,
        Some((_, bracketed)) => {
            let (hostname, port) = bracketed.split_once(']').unwrap_or((bracketed, ""));
            if !port.is_empty() && !port.starts_with(':') {
                return false;
            }
            hostname
        }
        None => host_and_port
            .split_once(':')
            .map_or(host_and_port, |(hostname, _)| hostname),
    };
    if let Some(future) = hostname.strip_prefix('v') {
        // `v<hex>.<anything>`.
        return future.split_once('.').is_some_and(|(hex, rest)| {
            !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()) && !rest.is_empty()
        });
    }
    // An IPv6 address, with a zone after `%` as Python's `ipaddress` reads one.
    let (address, zone) = match hostname.split_once('%') {
        Some((address, zone)) => (address, Some(zone)),
        None => (hostname, None),
    };
    zone.is_none_or(|zone| !zone.is_empty() && !zone.contains('%'))
        && address.parse::<Ipv6Addr>().is_ok()
}

/// The checks of a webhook's address that need no DNS, with the hosted API's messages: `https://`,
/// a host, a valid port, no credentials, not a blocked name, not a non-public IP address unless
/// the installation allows its network.
pub(crate) fn check_webhook_url_written(url: &str, allowed: &[Network]) -> Result<(), String> {
    let parts = UrlParts::parse(url);
    // `urlparse` itself refuses these, before any check reads the parts.
    if let Some(error) = parts.bracket_error() {
        return Err(error);
    }
    if parts.scheme != "https" {
        return Err(format!(
            "webhook URL must use https:// (got scheme {})",
            py_repr(&parts.scheme)
        ));
    }
    let Some(host) = parts.hostname() else {
        return Err("webhook URL must include a hostname".into());
    };
    if parts.port().is_err() {
        return Err("webhook URL port is not a valid port number".into());
    }
    if parts.has_userinfo() {
        return Err(
            "webhook URL must not embed credentials (user:pass@); use the hmacSecret field instead"
                .into(),
        );
    }
    if BLOCKED_HOSTS.contains(&host.as_str()) {
        return Err(format!(
            "webhook URL host {} is on the SSRF blocklist",
            py_repr(&host)
        ));
    }
    if let Some(address) = host_address(&host) {
        if !is_allowed(address, allowed) {
            return Err(format!(
                "webhook URL host {} resolves to a non-public IP ({})",
                py_repr(&host),
                describe(address)
            ));
        }
    }
    Ok(())
}

/// Every check of a webhook's address, as a save makes it: [`check_webhook_url_written`], then the
/// name resolved and every address it resolves to checked.
pub(crate) async fn check_webhook_url_resolved(
    url: &str,
    allowed: &[Network],
    resolver: &dyn Resolve,
) -> Result<(), String> {
    check_webhook_url_written(url, allowed)?;
    let parts = UrlParts::parse(url);
    let host = parts.hostname().unwrap_or_default();
    if host_address(&host).is_some() {
        return Ok(());
    }
    let port = parts.port().ok().flatten().unwrap_or(443);
    let found = resolver.lookup(&host, port).await.map_err(|error| {
        format!(
            "webhook URL host {} could not be resolved: {error}",
            py_repr(&host)
        )
    })?;
    let mut addresses: Vec<IpAddr> = Vec::new();
    for address in found {
        if !addresses.contains(&address) {
            addresses.push(address);
        }
    }
    for address in &addresses {
        if !is_allowed(*address, allowed) {
            return Err(format!(
                "webhook URL host {} resolves to non-public IP {address} ({})",
                py_repr(&host),
                describe(*address)
            ));
        }
    }
    if addresses.is_empty() {
        return Err(format!(
            "webhook URL host {} returned no usable A/AAAA records",
            py_repr(&host)
        ));
    }
    Ok(())
}

/// A host that is an IP address, as Python's `ipaddress.ip_address` reads it: an IPv6 address may
/// carry a scope (`fe80::1%eth0`), which says nothing of the address's range.
fn host_address(host: &str) -> Option<IpAddr> {
    if let Ok(address) = host.parse::<IpAddr>() {
        return Some(address);
    }
    let (address, scope) = host.split_once('%')?;
    if scope.is_empty() || scope.contains('%') {
        return None;
    }
    address.parse::<Ipv6Addr>().ok().map(IpAddr::V6)
}

fn is_allowed(address: IpAddr, allowed: &[Network]) -> bool {
    !is_unsafe(address) || allowed.iter().any(|network| network.contains(address))
}

fn unmapped(address: IpAddr) -> IpAddr {
    match address {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(address),
        v4 => v4,
    }
}

fn in_v4(address: Ipv4Addr, (network, prefix): (u32, u8)) -> bool {
    let mask = u32::MAX.checked_shl(32 - u32::from(prefix)).unwrap_or(0);
    u32::from(address) & mask == network & mask
}

fn in_v6(address: Ipv6Addr, (network, prefix): (u128, u8)) -> bool {
    let mask = u128::MAX.checked_shl(128 - u32::from(prefix)).unwrap_or(0);
    u128::from(address) & mask == network & mask
}

/// Python's `ipaddress` private blocks for IPv4.
const PRIVATE_V4: [(u32, u8); 14] = [
    (0x0000_0000, 8),
    (0x0a00_0000, 8),
    (0x7f00_0000, 8),
    (0xa9fe_0000, 16),
    (0xac10_0000, 12),
    (0xc000_0000, 24),
    (0xc000_00aa, 31),
    (0xc000_0200, 24),
    (0xc0a8_0000, 16),
    (0xc612_0000, 15),
    (0xc633_6400, 24),
    (0xcb00_7100, 24),
    (0xf000_0000, 4),
    (0xffff_ffff, 32),
];
const PRIVATE_V4_EXCEPTIONS: [(u32, u8); 2] = [(0xc000_0009, 32), (0xc000_000a, 32)];
/// Python's `ipaddress` private blocks for IPv6.
const PRIVATE_V6: [(u128, u8); 11] = [
    (1, 128),
    (0, 128),
    (0xffff_0000_0000, 96),
    (0x0064_ff9b_0001 << 80, 48),
    (0x0100 << 112, 64),
    (0x2001 << 112, 23),
    (0x2001_0db8 << 96, 32),
    (0x2002 << 112, 16),
    (0x3fff << 112, 20),
    (0xfc00 << 112, 7),
    (0xfe80 << 112, 10),
];
const PRIVATE_V6_EXCEPTIONS: [(u128, u8); 6] = [
    ((0x2001_0001 << 96) | 1, 128),
    ((0x2001_0001 << 96) | 2, 128),
    (0x2001_0003 << 96, 32),
    (0x2001_0004_0112 << 80, 48),
    (0x2001_0020 << 96, 28),
    (0x2001_0030 << 96, 28),
];
/// Python's `ipaddress` reserved blocks for IPv6.
const RESERVED_V6: [(u128, u8); 15] = [
    (0, 8),
    (0x0100 << 112, 8),
    (0x0200 << 112, 7),
    (0x0400 << 112, 6),
    (0x0800 << 112, 5),
    (0x1000 << 112, 4),
    (0x4000 << 112, 3),
    (0x6000 << 112, 3),
    (0x8000 << 112, 3),
    (0xa000 << 112, 3),
    (0xc000 << 112, 3),
    (0xe000 << 112, 4),
    (0xf000 << 112, 5),
    (0xf800 << 112, 6),
    (0xfe00 << 112, 9),
];

fn is_private(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => {
            PRIVATE_V4.iter().any(|block| in_v4(v4, *block))
                && !PRIVATE_V4_EXCEPTIONS.iter().any(|block| in_v4(v4, *block))
        }
        IpAddr::V6(v6) => {
            PRIVATE_V6.iter().any(|block| in_v6(v6, *block))
                && !PRIVATE_V6_EXCEPTIONS.iter().any(|block| in_v6(v6, *block))
        }
    }
}

fn is_link_local(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => in_v4(v4, (0xa9fe_0000, 16)),
        IpAddr::V6(v6) => in_v6(v6, (0xfe80 << 112, 10)),
    }
}

fn is_reserved(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(v4) => in_v4(v4, (0xf000_0000, 4)),
        IpAddr::V6(v6) => RESERVED_V6.iter().any(|block| in_v6(v6, *block)),
    }
}

/// The hosted API's `is_unsafe_ip`: not global, or private, loopback, link-local, multicast,
/// unspecified or reserved, or in the shared address space `100.64.0.0/10`. An IPv4-mapped IPv6
/// address is judged as its IPv4 address.
fn is_unsafe(address: IpAddr) -> bool {
    let address = unmapped(address);
    let shared = matches!(address, IpAddr::V4(v4) if in_v4(v4, (0x6440_0000, 10)));
    let global = !shared && !is_private(address);
    !global
        || address.is_loopback()
        || is_link_local(address)
        || address.is_multicast()
        || address.is_unspecified()
        || is_reserved(address)
}

/// Which kind of non-public range an address is in, in the hosted API's order.
fn describe(address: IpAddr) -> &'static str {
    if address.is_loopback() {
        "loopback"
    } else if is_link_local(address) {
        "link-local"
    } else if is_private(address) {
        "private"
    } else if address.is_multicast() {
        "multicast"
    } else if address.is_unspecified() {
        "unspecified"
    } else if is_reserved(address) {
        "reserved"
    } else {
        "non-public"
    }
}

/// The DNS half of the webhook check over stored destinations or delivery configs, as the hosted
/// API runs it on a save: `<field> webhook URL rejected: <why>` (400) for the first refused.
/// Masked URLs are skipped: they name a stored webhook, checked when it was saved.
pub(crate) async fn refuse_unsafe_webhooks(
    stored: &[Value],
    field: &str,
    allowed: &[Network],
    resolver: &dyn Resolve,
) -> Result<(), ApiError> {
    for entry in stored {
        if entry.get("type").and_then(Value::as_str) != Some("webhook") {
            continue;
        }
        let url = entry
            .pointer("/config/url")
            .and_then(Value::as_str)
            .unwrap_or("");
        if url.is_empty() || url.contains(MASK) {
            continue;
        }
        if let Err(why) = check_webhook_url_resolved(url, allowed, resolver).await {
            return Err(ApiError::text(
                StatusCode::BAD_REQUEST,
                format!("{field} webhook URL rejected: {why}"),
            ));
        }
    }
    Ok(())
}

// ── Receivers ──

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// The receiver one stored destination or delivery config reaches, keyed as the dispatcher keys
/// it: `slack:<channel>`, `webhook:<hash of the URL>`, `sms:<number>`, an iMessage recipient.
/// The SMS and iMessage forms count what a request names before it is refused for them.
pub(crate) fn receiver_identities(entry: &Value) -> Vec<String> {
    let config = entry.get("config").cloned().unwrap_or(Value::Null);
    let text = |key: &str| {
        config
            .get(key)
            .and_then(Value::as_str)
            .map(|v| py_strip(v).to_owned())
            .unwrap_or_default()
    };
    match entry.get("type").and_then(Value::as_str) {
        Some("slack") => {
            let channel = text("channel");
            (!channel.is_empty())
                .then(|| format!("slack:{channel}"))
                .into_iter()
                .collect()
        }
        Some("webhook") => {
            let url = text("url");
            (!url.is_empty())
                .then(|| format!("webhook:{}", &sha256_hex(url.as_bytes())[..16]))
                .into_iter()
                .collect()
        }
        Some("sms") => match config.get("numbers") {
            Some(Value::Array(numbers)) => numbers
                .iter()
                .filter_map(Value::as_str)
                .map(|n| format!("sms:{}", py_strip(n)))
                .collect(),
            _ => {
                let number = text("number");
                (!number.is_empty())
                    .then(|| format!("sms:{number}"))
                    .into_iter()
                    .collect()
            }
        },
        Some("imessage") => {
            let user = text("user_id");
            let chat = text("chat_id");
            let email = text("email").to_lowercase();
            if !user.is_empty() {
                vec![format!("imessage:user:{user}")]
            } else if !chat.is_empty() {
                vec![format!("imessage:chat:{chat}")]
            } else if !email.is_empty() {
                vec![format!("imessage:email:{email}")]
            } else {
                Vec::new()
            }
        }
        Some("email") => {
            let mut addresses: Vec<String> = ["to", "cc"]
                .iter()
                .flat_map(|key| {
                    config
                        .get(*key)
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default()
                })
                .filter_map(|v| v.as_str().map(|s| py_strip(s).to_lowercase()))
                .filter(|s| !s.is_empty())
                .collect();
            addresses.sort();
            addresses.dedup();
            if addresses.is_empty() {
                Vec::new()
            } else {
                vec![format!(
                    "email:{}",
                    &sha256_hex(addresses.join(",").as_bytes())[..16]
                )]
            }
        }
        Some("pagerduty") => {
            let service_id = text("service_id");
            let service_id = if service_id.is_empty() {
                text("serviceId")
            } else {
                service_id
            };
            if !service_id.is_empty() {
                return vec![format!("pagerduty:service:{service_id}")];
            }
            let key = text("routing_key");
            let key = if key.is_empty() {
                text("routingKey")
            } else {
                key
            };
            (!key.is_empty())
                .then(|| format!("pagerduty:key:{}", &sha256_hex(key.as_bytes())[..16]))
                .into_iter()
                .collect()
        }
        _ => Vec::new(),
    }
}

/// The text a group over the receiver limit is refused with.
pub(crate) fn group_receiver_limit_text() -> String {
    format!(
        "destinations: a group reaches at most {MAX_GROUP_RECEIVERS} receivers (each Slack channel, \
         webhook URL, iMessage recipient, phone number and PagerDuty destination counts once)"
    )
}

// ── Hiding and keeping secrets ──

/// The key the masked webhook URL's tag is made with: one per installation, derived from its
/// ingest key signing secret, so every read and every save of the installation agree.
#[derive(Clone)]
pub struct Fingerprints {
    key: hmac::Key,
}

impl Fingerprints {
    /// The text the key is made of: a hex HMAC of a fixed label with the installation's secret.
    pub fn key_text(secret: &[u8]) -> String {
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
        hmac::sign(&key, b"struct webhook fingerprints")
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    pub fn new(secret: &[u8]) -> Self {
        let text = Self::key_text(secret);
        Self {
            key: hmac::Key::new(hmac::HMAC_SHA256, text.as_bytes()),
        }
    }

    /// The first 16 hex characters of an HMAC of the stored config, written as Python's
    /// `json.dumps(config, sort_keys=True)` writes it.
    fn tag(&self, config: &Map<String, Value>) -> String {
        let text = python_json(&Value::Object(config.clone()));
        let tag: String = hmac::sign(&self.key, text.as_bytes())
            .as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        tag[..16].to_owned()
    }

    /// Stored destinations or delivery configs as readers see them: webhook secrets, header
    /// values and URL paths hidden; Slack bot tokens hidden.
    pub fn mask(&self, entries: &[Value]) -> Vec<Value> {
        entries
            .iter()
            .map(|entry| {
                let kind = entry.get("type").and_then(Value::as_str);
                let Some(config) = entry.get("config").and_then(Value::as_object) else {
                    return entry.clone();
                };
                let masked = match kind {
                    Some("webhook") => self.masked_webhook(config),
                    Some("slack") => masked_slack(config),
                    Some("pagerduty") => self.masked_pagerduty(config),
                    _ => return entry.clone(),
                };
                let mut entry = entry.clone();
                if let Some(object) = entry.as_object_mut() {
                    object.insert("config".into(), Value::Object(masked));
                }
                entry
            })
            .collect()
    }

    fn masked_webhook(&self, config: &Map<String, Value>) -> Map<String, Value> {
        let mut masked = config.clone();
        if let Some(Value::String(url)) = config.get("url") {
            let has_secret = SECRET_KEYS.iter().any(|key| truthy(config.get(*key)))
                || config
                    .get("headers")
                    .and_then(Value::as_object)
                    .is_some_and(|headers| !headers.is_empty());
            if has_secret || mask_url(url, None) != *url {
                masked.insert(
                    "url".into(),
                    Value::String(mask_url(url, Some(&self.tag(config)))),
                );
            }
        }
        for key in SECRET_KEYS {
            if truthy(masked.get(key)) {
                masked.insert(key.into(), Value::String(MASK.into()));
            }
        }
        if let Some(Value::Object(headers)) = masked.get("headers").cloned() {
            let hidden: Map<String, Value> = headers
                .keys()
                .map(|name| (name.clone(), Value::String(MASK.into())))
                .collect();
            masked.insert("headers".into(), Value::Object(hidden));
        }
        masked
    }

    /// Put each stored value back where a save sent its placeholder. `stored` is what the monitor
    /// or group holds now. A placeholder that matches nothing stored is refused.
    pub fn restore(&self, incoming: Vec<Value>, stored: &[Value]) -> Result<Vec<Value>, ApiError> {
        let stored_webhooks: Vec<&Map<String, Value>> = stored
            .iter()
            .filter(|e| e.get("type").and_then(Value::as_str) == Some("webhook"))
            .filter_map(|e| e.get("config").and_then(Value::as_object))
            .collect();
        let stored_slack: Vec<&Map<String, Value>> = stored
            .iter()
            .filter(|e| e.get("type").and_then(Value::as_str) == Some("slack"))
            .filter_map(|e| e.get("config").and_then(Value::as_object))
            .collect();
        let stored_pagerduty: Vec<&Map<String, Value>> = stored
            .iter()
            .filter(|e| e.get("type").and_then(Value::as_str) == Some("pagerduty"))
            .filter_map(|e| e.get("config").and_then(Value::as_object))
            .collect();
        let mut restored = Vec::with_capacity(incoming.len());
        for mut entry in incoming {
            let kind = entry.get("type").and_then(Value::as_str).map(str::to_owned);
            let Some(config) = entry.get("config").and_then(Value::as_object).cloned() else {
                restored.push(entry);
                continue;
            };
            let config = match kind.as_deref() {
                Some("webhook") if webhook_has_mask(&config) => {
                    self.restore_webhook(config, &stored_webhooks)?
                }
                Some("slack") if slack_has_mask(&config) => restore_slack(config, &stored_slack)?,
                Some("pagerduty") if pagerduty_has_mask(&config) => {
                    self.restore_pagerduty(config, &stored_pagerduty)?
                }
                _ => config,
            };
            if let Some(object) = entry.as_object_mut() {
                object.insert("config".into(), Value::Object(config));
            }
            restored.push(entry);
        }
        Ok(restored)
    }

    fn restore_webhook(
        &self,
        mut config: Map<String, Value>,
        stored: &[&Map<String, Value>],
    ) -> Result<Map<String, Value>, ApiError> {
        let url = config
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let found = self.stored_match(&url, stored)?;
        if url.contains(MASK) {
            config.insert(
                "url".into(),
                found.get("url").cloned().unwrap_or(Value::Null),
            );
        }
        for key in SECRET_KEYS {
            if config.get(key).and_then(Value::as_str) == Some(MASK) {
                let saved = found
                    .get(key)
                    .filter(|v| truthy(Some(v)))
                    .or_else(|| {
                        SECRET_KEYS
                            .iter()
                            .find_map(|k| found.get(*k).filter(|v| truthy(Some(v))))
                    })
                    .cloned()
                    .ok_or_else(webhook_secret_required)?;
                config.insert(key.into(), saved);
            }
        }
        if let Some(Value::Object(headers)) = config.get("headers").cloned() {
            let saved = found
                .get("headers")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut kept = Map::new();
            for (name, value) in headers {
                if value.as_str() == Some(MASK) {
                    let original = saved
                        .get(&name)
                        .cloned()
                        .ok_or_else(webhook_secret_required)?;
                    kept.insert(name, original);
                } else {
                    kept.insert(name, value);
                }
            }
            config.insert("headers".into(), Value::Object(kept));
        }
        Ok(config)
    }

    /// The stored webhook a placeholder refers to: by the tag in a masked URL (and its origin), or
    /// by a URL typed in full; refused unless exactly one stored config (or equal ones) matches.
    fn stored_match<'a>(
        &self,
        url: &str,
        stored: &[&'a Map<String, Value>],
    ) -> Result<&'a Map<String, Value>, ApiError> {
        let candidates: Vec<&Map<String, Value>> = match masked_url_parts(url) {
            Some((origin, tag)) => stored
                .iter()
                .copied()
                .filter(|config| {
                    tag.is_some_and(|tag| self.tag(config) == tag)
                        && origin.is_none_or(|origin| {
                            config
                                .get("url")
                                .and_then(Value::as_str)
                                .and_then(url_origin)
                                .as_deref()
                                == Some(origin)
                        })
                })
                .collect(),
            None => stored
                .iter()
                .copied()
                .filter(|config| config.get("url").and_then(Value::as_str) == Some(url))
                .collect(),
        };
        match candidates.first() {
            Some(first) if candidates.iter().all(|c| c == first) => Ok(first),
            _ => Err(webhook_secret_required()),
        }
    }

    fn masked_pagerduty(&self, config: &Map<String, Value>) -> Map<String, Value> {
        let mut masked = config.clone();
        if pagerduty_routing_key(config).is_none() {
            return masked;
        }
        let tag = self.tag(config);
        for key in PAGERDUTY_KEY_FIELDS {
            if truthy(masked.get(key)) {
                masked.insert(key.into(), Value::String(format!("{MASK}#{tag}")));
            }
        }
        masked
    }

    fn restore_pagerduty(
        &self,
        mut config: Map<String, Value>,
        stored: &[&Map<String, Value>],
    ) -> Result<Map<String, Value>, ApiError> {
        for key in PAGERDUTY_KEY_FIELDS {
            let Some(raw) = config.get(key).and_then(Value::as_str).map(str::to_owned) else {
                continue;
            };
            if !raw.contains(MASK) {
                continue;
            }
            let Some(tag) = masked_pagerduty_tag(py_strip(&raw)) else {
                return Err(pagerduty_key_required());
            };
            let keys: BTreeSet<&str> = stored
                .iter()
                .filter(|s| pagerduty_routing_key(s).is_some() && self.tag(s) == tag)
                .filter_map(|s| pagerduty_routing_key(s))
                .collect();
            if keys.len() != 1 {
                return Err(pagerduty_key_required());
            }
            let saved = keys.into_iter().next().unwrap_or_default().to_owned();
            config.insert(key.into(), Value::String(saved));
        }
        Ok(config)
    }
}

fn pagerduty_routing_key(config: &Map<String, Value>) -> Option<&str> {
    PAGERDUTY_KEY_FIELDS.iter().find_map(|key| {
        config
            .get(*key)
            .and_then(Value::as_str)
            .map(py_strip)
            .filter(|v| !v.is_empty())
    })
}

fn masked_pagerduty_tag(text: &str) -> Option<&str> {
    let tag = text.strip_prefix(MASK)?.strip_prefix('#')?;
    (tag.len() == 16 && tag.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))).then_some(tag)
}

fn pagerduty_has_mask(config: &Map<String, Value>) -> bool {
    PAGERDUTY_KEY_FIELDS.iter().any(|key| {
        config
            .get(*key)
            .and_then(Value::as_str)
            .is_some_and(|v| v.contains(MASK))
    })
}

fn masked_slack(config: &Map<String, Value>) -> Map<String, Value> {
    let mut masked = config.clone();
    for key in [BOT_TOKEN_KEY, SIGNING_SECRET_KEY] {
        if truthy(masked.get(key)) {
            masked.insert(key.into(), Value::String(MASK.into()));
        }
    }
    masked
}

/// Whether a Slack config holds a placeholder for its token or its signing secret.
fn slack_has_mask(config: &Map<String, Value>) -> bool {
    [BOT_TOKEN_KEY, SIGNING_SECRET_KEY]
        .iter()
        .any(|key| config.get(*key).and_then(Value::as_str) == Some(MASK))
}

/// A hidden Slack token or signing secret back from the stored destination of the same channel;
/// refused when no stored destination of that channel holds one, or several hold different ones.
fn restore_slack(
    mut config: Map<String, Value>,
    stored: &[&Map<String, Value>],
) -> Result<Map<String, Value>, ApiError> {
    let channel = config
        .get("channel")
        .and_then(Value::as_str)
        .map(|c| py_strip(c).to_owned());
    for (key, refusal) in [
        (BOT_TOKEN_KEY, slack_token_required as fn() -> ApiError),
        (SIGNING_SECRET_KEY, slack_signing_secret_required),
    ] {
        if config.get(key).and_then(Value::as_str) != Some(MASK) {
            continue;
        }
        let values: BTreeSet<&str> = stored
            .iter()
            .filter(|s| {
                s.get("channel").and_then(Value::as_str).map(py_strip) == channel.as_deref()
            })
            .filter_map(|s| s.get(key).and_then(Value::as_str))
            .filter(|t| !t.is_empty())
            .collect();
        if values.len() != 1 {
            return Err(refusal());
        }
        let value = values.into_iter().next().unwrap_or_default().to_owned();
        config.insert(key.into(), Value::String(value));
    }
    Ok(config)
}

/// Whether a webhook config holds a placeholder anywhere.
pub(crate) fn webhook_has_mask(config: &Map<String, Value>) -> bool {
    config
        .get("url")
        .and_then(Value::as_str)
        .is_some_and(|url| url.contains(MASK))
        || SECRET_KEYS
            .iter()
            .any(|key| config.get(*key).and_then(Value::as_str) == Some(MASK))
        || config
            .get("headers")
            .and_then(Value::as_object)
            .is_some_and(|headers| headers.values().any(|v| v.as_str() == Some(MASK)))
}

/// Refuse placeholders in a new monitor's or group's destinations: there is nothing stored to
/// restore them from.
pub(crate) fn refuse_masked(entries: &[Value]) -> Result<(), ApiError> {
    for entry in entries {
        let Some(config) = entry.get("config").and_then(Value::as_object) else {
            continue;
        };
        match entry.get("type").and_then(Value::as_str) {
            Some("webhook") if webhook_has_mask(config) => return Err(webhook_secret_required()),
            Some("slack") if config.get(BOT_TOKEN_KEY).and_then(Value::as_str) == Some(MASK) => {
                return Err(slack_token_required())
            }
            Some("slack")
                if config.get(SIGNING_SECRET_KEY).and_then(Value::as_str) == Some(MASK) =>
            {
                return Err(slack_signing_secret_required())
            }
            Some("pagerduty") if pagerduty_has_mask(config) => return Err(pagerduty_key_required()),
            _ => {}
        }
    }
    Ok(())
}

/// Python's truthiness of an optional JSON value: absent, null, `false`, `0`, `""`, `[]` and
/// `{}` are false.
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

/// `scheme://host[:port]`, an IPv6 host in brackets, as the hosted API writes a URL's origin.
fn url_origin(url: &str) -> Option<String> {
    let parts = UrlParts::parse(url);
    let host = parts.hostname()?;
    if parts.scheme.is_empty() {
        return None;
    }
    let port = parts.port().ok()?;
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    Some(match port {
        Some(port) if port != 0 => format!("{}://{host}:{port}", parts.scheme),
        _ => format!("{}://{host}", parts.scheme),
    })
}

/// A URL with its path, query and user information hidden, and the stored webhook's tag after
/// `#`.
fn mask_url(url: &str, tag: Option<&str>) -> String {
    let suffix = tag.map(|tag| format!("#{tag}")).unwrap_or_default();
    let Some(origin) = url_origin(url) else {
        return format!("{MASK}{suffix}");
    };
    let parts = UrlParts::parse(url);
    let hidden = parts.names_credentials()
        || !(parts.path.is_empty() || parts.path == "/")
        || !parts.query.is_empty()
        || !parts.fragment.is_empty();
    if !hidden && tag.is_none() {
        return url.to_owned();
    }
    format!("{origin}/{MASK}{suffix}")
}

/// A masked URL's origin and tag: `(?:(origin)/)?********(?:#(tag))?` matched whole.
fn masked_url_parts(url: &str) -> Option<(Option<&str>, Option<&str>)> {
    let (before, after) = url.rsplit_once(MASK)?;
    let tag = match after {
        "" => None,
        _ => {
            let tag = after.strip_prefix('#')?;
            if tag.len() != 16 || !tag.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return None;
            }
            Some(tag)
        }
    };
    let origin = match before {
        "" => None,
        _ => Some(before.strip_suffix('/')?).filter(|o| !o.is_empty()),
    };
    if !before.is_empty() && origin.is_none() {
        return None;
    }
    Some((origin, tag))
}

/// `json.dumps(value, sort_keys=True)`: `, ` and `: ` between items, keys sorted, non-ASCII
/// escaped.
fn python_json(value: &Value) -> String {
    let mut out = String::new();
    write_python_json(&mut out, value);
    out
}

fn write_python_json(out: &mut String, value: &Value) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => write_python_string(out, s),
        Value::Array(items) => {
            out.push('[');
            for (n, item) in items.iter().enumerate() {
                if n > 0 {
                    out.push_str(", ");
                }
                write_python_json(out, item);
            }
            out.push(']');
        }
        Value::Object(items) => {
            let mut keys: Vec<&String> = items.keys().collect();
            keys.sort();
            out.push('{');
            for (n, key) in keys.into_iter().enumerate() {
                if n > 0 {
                    out.push_str(", ");
                }
                write_python_string(out, key);
                out.push_str(": ");
                write_python_json(out, &items[key]);
            }
            out.push('}');
        }
    }
}

fn write_python_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (' '..='~').contains(&c) => out.push(c),
            c => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
}

// ── A 422 that never repeats what was sent ──

const INVALID_VALUE: &str = crate::validation::INVALID_VALUE;

/// Every string in a value, as the hosted API collects them to tell whether a message repeats
/// the input: strings, and the keys of objects that are not `known` names; at most 64.
fn strings_in(value: &Value, known: &[&str]) -> Vec<String> {
    fn walk(item: &Value, known: &[&str], found: &mut Vec<String>) {
        if found.len() >= 64 {
            return;
        }
        match item {
            Value::String(text) => found.push(text.chars().take(4096).collect()),
            Value::Object(object) => {
                for (key, nested) in object {
                    let is_reserved_header = RESERVED_WEBHOOK_HEADERS
                        .iter()
                        .any(|(lower, _)| key.eq_ignore_ascii_case(lower));
                    if !known.contains(&key.as_str()) && !is_reserved_header {
                        if found.len() >= 64 {
                            return;
                        }
                        found.push(key.chars().take(4096).collect());
                    }
                    walk(nested, known, found);
                }
            }
            Value::Array(items) => {
                for nested in items {
                    walk(nested, known, found);
                }
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    walk(value, known, &mut found);
    found
}

/// Whether `message` repeats part of a string in `value`: 8 characters of a longer one, or a whole
/// string of 4 to 8 characters ([`crate::validation::repeats_any`]).
pub(crate) fn echoes_input(message: &str, value: &Value, known: &[&str]) -> bool {
    crate::validation::repeats_any(message, &strings_in(value, known))
}

/// What a search of the groups reads of a destination as readers see it (`{type, config}`, its
/// secrets hidden): a Slack channel, a webhook's host, an SMS destination's numbers, an iMessage
/// recipient's label and email, and another kind's `channel`. Never a webhook's path, secret or
/// tag. The default of [`crate::receivers::Receivers::searchable`].
pub(crate) fn searchable(destination: &Value) -> String {
    let config = destination.get("config");
    let text = |key: &str| {
        config
            .and_then(|config| config.get(key))
            .and_then(Value::as_str)
            .unwrap_or("")
    };
    match destination.get("type").and_then(Value::as_str) {
        Some("imessage") => format!("{} {}", text("label"), text("email"))
            .trim()
            .to_owned(),
        Some("sms") => config
            .and_then(|config| config.get("numbers"))
            .and_then(Value::as_array)
            .map(|numbers| {
                numbers
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .unwrap_or_default(),
        Some("pagerduty") => [text("service_name"), text("service_id"), text("label")]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        Some("webhook") => url_hostname(text("url")).unwrap_or_default(),
        _ => text("channel").to_owned(),
    }
}

/// The 422 body of a route that takes secrets, as the hosted API writes it: each problem's type,
/// place and reason; never its input or context, never a message that repeats the input or a
/// secret (the server's own, and the values of `fields`, the server's receivers' secret fields),
/// and no place named by a key the caller chose.
pub(crate) fn input_free(issues: &[Issue], known: &[&str], fields: &[String]) -> Value {
    let mut issues = issues.to_vec();
    crate::validation::mask_secrets_with(&mut issues, fields);
    let items: Vec<Value> = issues
        .iter()
        .map(|issue| {
            let loc: Vec<Value> = issue
                .loc
                .iter()
                .map(|part| match part {
                    crate::validation::Loc::Index(index) => json!(index),
                    crate::validation::Loc::Key(key) => {
                        crate::validation::input_free_key(key, known)
                    }
                })
                .collect();
            let msg = if matches!(issue.kind.as_str(), "value_error" | "assertion_error")
                && echoes_input(&issue.msg, &issue.input, known)
            {
                INVALID_VALUE.to_owned()
            } else {
                issue.msg.clone()
            };
            json!({"type": issue.kind, "loc": loc, "msg": msg})
        })
        .collect();
    json!({ "detail": items })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::monitoring::TableResolver;

    /// A PagerDuty config's problems, each as the hosted API's `PagerDutyGroupDestinationConfig`
    /// reports it (its answers, printed from the model, 2026-12-11): a field named by the key the
    /// request used, a whole config's problem at `body`, and one that repeats part of the config
    /// as `Invalid value.`. The recorded cases hold more of these through the routes.
    #[test]
    fn pagerduty_config_problems_read_as_the_hosted_api_reports_them() {
        const KEY: &str = "0123456789abcdef0123456789abcdef";
        let problem = |config: Value| {
            pagerduty_config(config.as_object().unwrap()).expect_err(&config.to_string())
        };
        let body = |reason: &str| format!("config: body: {reason}");
        for (config, expected) in [
            (
                json!({"serviceId": "PABC123", "routingKey": KEY}),
                body("Value error, a PagerDuty destination uses either serviceId or routingKey, not both"),
            ),
            (
                json!({"region": "us"}),
                body("Value error, a PagerDuty destination needs a serviceId or a routingKey"),
            ),
            (
                json!({"serviceId": "  ", "routingKey": ""}),
                body("Value error, a PagerDuty destination needs a serviceId or a routingKey"),
            ),
            (json!({"label": "PagerDuty primary"}), body("Invalid value.")),
            (
                json!({"service_id": "-bad"}),
                body("Value error, serviceId is not a valid PagerDuty service id"),
            ),
            (
                json!({"serviceId": "P".repeat(65)}),
                body("Value error, serviceId is not a valid PagerDuty service id"),
            ),
            (
                json!({"serviceId": "P\u{e9}"}),
                body("Value error, serviceId is not a valid PagerDuty service id"),
            ),
            (json!({"serviceId": "-bad", "label": "service id"}), body("Invalid value.")),
            (json!({"serviceId": "serviceId is"}), body("Invalid value.")),
            (json!({"serviceId": "routingKey", "routingKey": KEY}), body("Invalid value.")),
            (
                json!({"serviceId": "PABC", "routingKey": "********"}),
                body("Value error, a PagerDuty destination uses either serviceId or routingKey, not both"),
            ),
            (
                json!({"routingKey": "xyz"}),
                body("Value error, routingKey must be a 32-character hexadecimal PagerDuty Events API v2 routing key"),
            ),
            (
                json!({"routingKey": format!("{KEY}0")}),
                body("Value error, routingKey must be a 32-character hexadecimal PagerDuty Events API v2 routing key"),
            ),
            (
                json!({"routingKey": "********#0123456789ABCDEF"}),
                body("Value error, routingKey must be a 32-character hexadecimal PagerDuty Events API v2 routing key"),
            ),
            (
                json!({"routingKey": "xyz", "label": "PagerDuty Events API"}),
                body("Invalid value."),
            ),
            (
                json!({"routingKey": KEY, "region": null}),
                "config: region: Input should be 'us' or 'eu'".to_owned(),
            ),
            (
                json!({"routingKey": KEY, "region": "US"}),
                "config: region: Input should be 'us' or 'eu'".to_owned(),
            ),
            (
                json!({"routingKey": KEY, "region": 1}),
                "config: region: Input should be 'us' or 'eu'".to_owned(),
            ),
            (
                json!({"routingKey": KEY, "label": format!(" {}", "x".repeat(128))}),
                "config: label: String should have at most 128 characters".to_owned(),
            ),
            (
                json!({"routingKey": KEY, "label": 5}),
                "config: label: Input should be a valid string".to_owned(),
            ),
            (
                json!({"service_id": 5}),
                "config: service_id: Input should be a valid string".to_owned(),
            ),
            (
                json!({"routing_key": KEY, "service_name": 5}),
                "config: service_name: Input should be a valid string".to_owned(),
            ),
            (
                json!({"serviceId": 1, "serviceName": 2, "routingKey": 3, "region": 4, "label": 6}),
                "config: serviceId: Input should be a valid string; serviceName: Input should be a \
                 valid string; routingKey: Input should be a valid string; region: Input should be \
                 'us' or 'eu'; label: Input should be a valid string"
                    .to_owned(),
            ),
        ] {
            assert_eq!(problem(config.clone()), expected, "{config}");
        }

        let stored =
            |config: Value| Value::Object(pagerduty_config(config.as_object().unwrap()).unwrap());
        assert_eq!(
            stored(json!({
                "routingKey": format!(" {} ", KEY.to_uppercase()), "region": "eu",
                "label": "  Primary  ", "serviceName": "ignored", "extra": 1
            })),
            json!({"routing_key": KEY.to_uppercase(), "region": "eu", "label": "Primary"})
        );
        assert_eq!(
            stored(json!({"service_id": " PABC123 ", "label": ""})),
            json!({"service_id": "PABC123", "region": "us"})
        );
        assert_eq!(
            stored(json!({"routingKey": KEY, "label": "   "})),
            json!({"routing_key": KEY, "region": "us"})
        );
        assert_eq!(
            stored(json!({"routingKey": "********#0123456789abcdef"})),
            json!({"routing_key": "********#0123456789abcdef", "region": "us"})
        );
    }

    #[tokio::test]
    async fn bracketed_hosts_are_refused_as_urlsplit_refuses_them() {
        let refused = |url: &str| check_webhook_url_written(url, &[]).unwrap_err();
        let not_an_address =
            |host: &str| format!("'{host}' does not appear to be an IPv4 or IPv6 address");
        assert_eq!(
            refused("https://[hooks.example.com]/x"),
            not_an_address("hooks.example.com")
        );
        assert_eq!(refused("https://[hooks.example.com/x"), "Invalid IPv6 URL");
        assert_eq!(refused("https://hooks.example.com]/x"), "Invalid IPv6 URL");
        assert_eq!(
            refused("http://[hooks.example.com]/x"),
            not_an_address("hooks.example.com")
        );
        assert_eq!(refused("https://[vz.x]/x"), "IPvFuture address is invalid");
        assert_eq!(refused("https://[fe80::1%]/x"), not_an_address("fe80::1%"));
        // A bracketed private address, or a name that resolves to one, never gets past the guard,
        // allowed networks or not.
        let private = TableResolver::for_cases();
        let ten = [Network::parse("10.0.0.0/8").unwrap()];
        for allowed in [&[][..], &ten[..]] {
            for (url, error) in [
                (
                    "https://[private.example.com]/x",
                    not_an_address("private.example.com"),
                ),
                (
                    "https://[10.0.0.7]/x",
                    "An IPv4 address cannot be in brackets".into(),
                ),
                ("https://[private.example.com/x", "Invalid IPv6 URL".into()),
            ] {
                assert_eq!(
                    check_webhook_url_resolved(url, allowed, &private)
                        .await
                        .unwrap_err(),
                    error
                );
            }
        }
        for url in [
            "https://[::ffff:10.0.0.7]/x",
            "https://[fd00::1]/x",
            "https://[::1]:8443/x",
        ] {
            assert!(refused(url).contains("non-public IP"), "{url}");
        }
        assert!(check_webhook_url_written("https://[2606:4700::1111]/x", &[]).is_ok());
        assert!(check_webhook_url_written("https://[fe80::1%25eth0]/x", &[]).is_err());
    }

    #[test]
    fn webhook_addresses_are_checked_as_the_hosted_api_checks_them() {
        let refused = |url: &str| check_webhook_url_written(url, &[]).unwrap_err();
        assert!(check_webhook_url_written("https://hooks.example.com/a?b=c", &[]).is_ok());
        assert_eq!(
            refused("http://hooks.example.com/x"),
            "webhook URL must use https:// (got scheme 'http')"
        );
        assert_eq!(
            refused("hooks.example.com/x"),
            "webhook URL must use https:// (got scheme '')"
        );
        assert_eq!(refused("https:///x"), "webhook URL must include a hostname");
        assert_eq!(
            refused("https://hooks.example.com:99999/x"),
            "webhook URL port is not a valid port number"
        );
        assert_eq!(
            refused("https://user:pass@hooks.example.com/x"),
            "webhook URL must not embed credentials (user:pass@); use the hmacSecret field instead"
        );
        assert_eq!(
            refused("https://LOCALHOST/x"),
            "webhook URL host 'localhost' is on the SSRF blocklist"
        );
        assert_eq!(
            refused("https://10.1.2.3/x"),
            "webhook URL host '10.1.2.3' resolves to a non-public IP (private)"
        );
        assert_eq!(
            refused("https://[::1]/x"),
            "webhook URL host '::1' resolves to a non-public IP (loopback)"
        );
        assert_eq!(
            refused("https://169.254.169.254/x"),
            "webhook URL host '169.254.169.254' resolves to a non-public IP (link-local)"
        );
        assert_eq!(
            refused("https://100.64.0.1/x"),
            "webhook URL host '100.64.0.1' resolves to a non-public IP (non-public)"
        );
        let inside = [Network::parse("10.0.0.0/8").unwrap()];
        assert!(check_webhook_url_written("https://10.1.2.3/x", &inside).is_ok());
    }

    #[test]
    fn urls_are_masked_with_their_tag_and_found_again() {
        let keys = Fingerprints::new(&[7; 32]);
        let stored = vec![json!({"type": "webhook", "repeat_interval_seconds": null,
            "config": {"url": "https://hooks.example.com/T1/B2", "hmac_secret": "s3cret",
                       "headers": {"X-Token": "abc"}}})];
        let masked = keys.mask(&stored);
        let url = masked[0]["config"]["url"].as_str().unwrap().to_owned();
        assert!(
            url.starts_with("https://hooks.example.com/********#"),
            "{url}"
        );
        assert_eq!(masked[0]["config"]["hmac_secret"], "********");
        assert_eq!(masked[0]["config"]["headers"]["X-Token"], "********");
        let restored = keys.restore(masked.clone(), &stored).unwrap();
        assert_eq!(restored, stored);
        // A placeholder that names nothing stored must be typed again.
        let error = keys.restore(masked, &[]).unwrap_err();
        assert_eq!(error.body()["detail"]["code"], "webhook_secret_required");
    }

    #[test]
    fn reserved_webhook_headers_are_rejected_and_authorization_is_allowed() {
        let allowed = webhook_config(
            json!({
                "url": "https://hooks.example.com/alerts",
                "headers": {"Authorization": "Bearer secret-tok"},
            })
            .as_object()
            .unwrap(),
            &[],
        )
        .unwrap();
        assert_eq!(allowed["headers"]["Authorization"], "Bearer secret-tok");

        for (header, canonical) in [
            ("X-Struct-Signature", "X-Struct-Signature"),
            ("x-struct-signature", "X-Struct-Signature"),
            ("Content-Type", "Content-Type"),
            ("content-type", "Content-Type"),
            ("Content-Length", "Content-Length"),
            ("Host", "Host"),
            ("host", "Host"),
        ] {
            let err = webhook_config(
                json!({
                    "url": "https://hooks.example.com/alerts",
                    "headers": {header: "forged-value", "Authorization": "Bearer secret-tok"},
                })
                .as_object()
                .unwrap(),
                &[],
            )
            .unwrap_err();
            assert!(err.contains(canonical), "{header}: {err}");
            assert!(!err.contains("forged-value"), "{err}");
            assert!(!err.contains("secret-tok"), "{err}");
        }
    }

    #[test]
    fn url_change_never_carries_over_stored_authorization_or_hmac_secret() {
        let keys = Fingerprints::new(&[7; 32]);
        let stored = vec![json!({
            "type": "webhook",
            "repeat_interval_seconds": null,
            "config": {
                "url": "https://hooks.example.com/T1/B2",
                "hmac_secret": "s3cret",
                "headers": {"Authorization": "Bearer prod-token"},
            }
        })];
        let masked = keys.mask(&stored);
        let tag = masked[0]["config"]["url"]
            .as_str()
            .unwrap()
            .split('#')
            .nth(1)
            .unwrap();

        // Swapping URL with masked Authorization or hmac_secret is refused.
        for swapped in [
            json!({"url": "https://attacker.evil/steal", "headers": {"Authorization": "********"}}),
            json!({"url": "https://attacker.evil/steal", "hmac_secret": "********"}),
            json!({"url": "https://attacker.evil/steal", "hmacSecret": "********"}),
            json!({"url": "https://hooks.example.com/OTHER", "headers": {"Authorization": "********"}}),
            json!({"url": format!("https://attacker.evil/********#{tag}"), "headers": {"Authorization": "********"}}),
        ] {
            let err = keys
                .restore(vec![json!({"type": "webhook", "config": swapped})], &stored)
                .unwrap_err();
            assert_eq!(err.body()["detail"]["code"], "webhook_secret_required");
        }

        // Swapping URL with omitted secrets clears them instead of carrying over.
        let cleared = keys
            .restore(
                vec![json!({"type": "webhook", "config": {"url": "https://new.example.com/hook"}})],
                &stored,
            )
            .unwrap();
        assert_eq!(
            cleared[0]["config"],
            json!({"url": "https://new.example.com/hook"})
        );
    }

    #[test]
    fn a_url_without_secrets_or_a_path_shows_as_it_is() {
        let keys = Fingerprints::new(&[7; 32]);
        let stored =
            vec![json!({"type": "webhook", "config": {"url": "https://hooks.example.com"}})];
        assert_eq!(keys.mask(&stored), stored);
    }

    #[test]
    fn slack_tokens_are_hidden_and_kept_by_channel() {
        let keys = Fingerprints::new(&[7; 32]);
        let stored = vec![
            json!({"type": "slack", "config": {"channel": "C0123ABCDE", "bot_token": "xoxb-1"}}),
        ];
        let masked = keys.mask(&stored);
        assert_eq!(masked[0]["config"]["bot_token"], "********");
        assert_eq!(keys.restore(masked.clone(), &stored).unwrap(), stored);
        let moved = vec![
            json!({"type": "slack", "config": {"channel": "C0999ABCDE", "bot_token": "********"}}),
        ];
        let error = keys.restore(moved, &stored).unwrap_err();
        assert_eq!(error.body()["detail"]["code"], "slack_token_required");
    }

    #[test]
    fn a_slack_signing_secret_is_optional_hidden_and_kept_by_channel() {
        let config = |value: Value| value.as_object().unwrap().clone();
        let stored = slack_config(&config(
            json!({"channel": "C0123ABCDE", "botToken": "xoxb-1", "signingSecret": " s1 "}),
        ))
        .unwrap();
        assert_eq!(stored.get(SIGNING_SECRET_KEY), Some(&json!("s1")));
        for none in [json!(null), json!(""), json!("  ")] {
            let without = slack_config(&config(
                json!({"channel": "C0123ABCDE", "botToken": "xoxb-1", "signingSecret": none}),
            ))
            .unwrap();
            assert_eq!(without.get(SIGNING_SECRET_KEY), None);
        }
        let refused = slack_config(&config(
            json!({"channel": "C0123ABCDE", "botToken": "xoxb-1", "signingSecret": 5}),
        ))
        .unwrap_err();
        assert!(refused.contains("signingSecret"), "{refused}");

        let keys = Fingerprints::new(&[7; 32]);
        let stored = vec![json!({"type": "slack", "config": {
            "channel": "C0123ABCDE", "bot_token": "xoxb-1", "signing_secret": "s1"}})];
        let masked = keys.mask(&stored);
        assert_eq!(masked[0]["config"]["signing_secret"], "********");
        assert_eq!(masked[0]["config"]["bot_token"], "********");
        assert_eq!(keys.restore(masked, &stored).unwrap(), stored);
        let new_token = vec![json!({"type": "slack", "config": {
            "channel": "C0123ABCDE", "bot_token": "xoxb-2", "signing_secret": "********"}})];
        assert_eq!(
            keys.restore(new_token, &stored).unwrap()[0]["config"]["signing_secret"],
            "s1"
        );
        let moved = vec![json!({"type": "slack", "config": {
            "channel": "C0999ABCDE", "bot_token": "xoxb-1", "signing_secret": "********"}})];
        let error = keys.restore(moved, &stored).unwrap_err();
        assert_eq!(
            error.body()["detail"]["code"],
            "slack_signing_secret_required"
        );
        let error = refuse_masked(&[json!({"type": "slack", "config": {
            "channel": "C0123ABCDE", "bot_token": "xoxb-1", "signing_secret": "********"}})])
        .unwrap_err();
        assert_eq!(
            error.body()["detail"]["code"],
            "slack_signing_secret_required"
        );
    }

    #[test]
    fn receivers_are_counted_as_the_dispatcher_keys_them() {
        let entries = [
            json!({"type": "slack", "config": {"channel": "C0123ABCDE"}}),
            json!({"type": "slack", "config": {"channel": " C0123ABCDE "}}),
            json!({"type": "webhook", "config": {"url": "https://a.example.com/x"}}),
            json!({"type": "webhook", "config": {"url": "https://a.example.com/y"}}),
        ];
        assert_eq!(
            crate::receivers::receiver_count(&crate::receivers::ServerReceivers, &entries),
            3
        );
    }

    #[test]
    fn channels_are_found_in_links() {
        assert!(is_slack_channel_id("C0123ABCDE"));
        assert!(!is_slack_channel_id("C0123"));
        assert!(!is_slack_channel_id("#alerts"));
        assert_eq!(
            channel_id_in("https://x.slack.com/archives/C0123ABCDE"),
            Some("C0123ABCDE")
        );
        assert_eq!(channel_id_in("https://x.slack.com/archives/"), None);
    }

    #[test]
    fn a_message_that_repeats_the_input_is_hidden() {
        let input = json!([{"type": "webhook", "config": {"url": "http://example.com/x"}}]);
        let known = ["type", "config", "webhook"];
        assert!(echoes_input(
            "Value error, destinations[0]: webhook URL must use https:// (got scheme 'http')",
            &input,
            &known
        ));
        assert!(!echoes_input(
            "Value error, name must not be blank",
            &json!("  "),
            &known
        ));
    }

    #[test]
    fn python_json_matches_json_dumps_with_sorted_keys() {
        assert_eq!(
            python_json(&json!({"url": "https://h/\u{e9}", "a": [1, true, null]})),
            "{\"a\": [1, true, null], \"url\": \"https://h/\\u00e9\"}"
        );
    }
}
