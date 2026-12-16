//! What a span start or update reads from one trigger's capture, the same on every runtime: new
//! IDs, operand values, parent and link contexts (with W3C trace-state rules), a contribution's
//! encoded fields, and whether an output ran. Moved from CPython's span owner, which calls these
//! as Node's core does.
#![forbid(unsafe_code)]

use serde_json::Value as Json;
use struct_capture_core::{SafeValue, ValueIssue};

use super::plan::{ContextPlan, LinkPlan, Operand, SpanOutput};
use super::table::{AttrValue, Link};
use crate::boundary_plan::CaptureView;
use crate::span_record::encode_contribution;

/// OTLP span flags: whether the parent's or link's remoteness is known, and whether it is remote.
pub const HAS_IS_REMOTE: u32 = 0x100;
pub const IS_REMOTE: u32 = 0x200;

pub fn unix_now() -> u64 {
    crate::wall_clock::unix_now_ns().unwrap_or(0)
}

/// New random IDs, straight from the OS random source: never zero.
pub fn new_trace_id() -> Option<u128> {
    crate::event_id::os_random()
        .map(u128::from_be_bytes)
        .filter(|id| *id != 0)
}

pub fn new_span_id() -> Option<u64> {
    let bytes = crate::event_id::os_random()?;
    let half: [u8; 8] = bytes.get(..8)?.try_into().ok()?;
    Some(u64::from_be_bytes(half)).filter(|id| *id != 0)
}

/// A captured or literal operand's value, as the capture read it.
pub fn operand_value<'a>(
    capture: &'a dyn CaptureView,
    operand: &'a Operand,
) -> Option<OperandValue<'a>> {
    match operand {
        Operand::Literal(json) => Some(OperandValue::Json(json)),
        Operand::Field(key) => capture
            .fields()
            .iter()
            .find(|(name, _)| name == key)
            .and_then(|(_, field)| {
                // A string over the read limit is its kept start, cut at a character (decided
                // 2026-11-18, as for events).
                field
                    .value()
                    .map(OperandValue::Safe)
                    .or_else(|| field.long_text().map(OperandValue::Text))
            }),
    }
}

/// A string attribute value or status description as the codec carries it: at most
/// `MAX_STRING_CHARS` characters, cut at a character, so one long value never costs the span.
pub fn bounded(text: &str) -> String {
    match text
        .char_indices()
        .nth(struct_observation_codec::MAX_STRING_CHARS)
    {
        Some((end, _)) => text.get(..end).unwrap_or_default().to_owned(),
        None => text.to_owned(),
    }
}

pub enum OperandValue<'a> {
    Json(&'a Json),
    Safe(&'a SafeValue),
    Text(&'a str),
}

impl OperandValue<'_> {
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Json(json) => json.as_str(),
            Self::Text(text) => Some(text),
            Self::Safe(SafeValue::Str(text)) => Some(text),
            Self::Safe(_) => None,
        }
    }
    pub fn int(&self) -> Option<i64> {
        match self {
            Self::Json(json) => json.as_i64(),
            Self::Text(_) => None,
            Self::Safe(SafeValue::Int(value)) => Some(*value),
            Self::Safe(_) => None,
        }
    }
    pub fn attribute(&self) -> Option<AttrValue> {
        Some(match self {
            Self::Json(Json::String(text)) => AttrValue::Str(bounded(text)),
            Self::Json(Json::Bool(value)) => AttrValue::Bool(*value),
            Self::Json(Json::Number(number)) => match number.as_i64() {
                Some(value) => AttrValue::Int(value),
                None => AttrValue::Float(number.as_f64().filter(|v| v.is_finite())?),
            },
            Self::Json(_) => return None,
            Self::Text(text) => AttrValue::Str(bounded(text)),
            Self::Safe(SafeValue::Str(text)) => AttrValue::Str(bounded(text)),
            Self::Safe(SafeValue::Int(value)) => AttrValue::Int(*value),
            Self::Safe(SafeValue::Float(value)) => AttrValue::Float(value.get()),
            Self::Safe(SafeValue::Bool(value)) => AttrValue::Bool(*value),
        })
    }
}

/// A read span context: IDs, W3C flags and trace state, checked as today's adapter checks them
/// (32 and 16 hex characters, not all zero; flags 0 to 255; a trace state of at most 32 valid
/// pairs is kept, longer or malformed is refused).
pub struct ReadContext {
    pub trace_id: u128,
    pub span_id: u64,
    pub flags: u32,
    pub trace_state: String,
    pub remote: bool,
}

pub fn read_context(capture: &dyn CaptureView, plan: &ContextPlan) -> Option<ReadContext> {
    let trace = operand_value(capture, &plan.trace_id)?;
    let span = operand_value(capture, &plan.span_id)?;
    let trace = trace
        .text()
        .filter(|t| t.len() == 32 && t.bytes().all(|b| b.is_ascii_hexdigit()))?;
    let span = span
        .text()
        .filter(|t| t.len() == 16 && t.bytes().all(|b| b.is_ascii_hexdigit()))?;
    let trace_id = u128::from_str_radix(trace, 16).ok().filter(|id| *id != 0)?;
    let span_id = u64::from_str_radix(span, 16).ok().filter(|id| *id != 0)?;
    let flags = operand_value(capture, &plan.flags)?
        .int()
        .and_then(|flags| u32::try_from(flags).ok())
        .filter(|flags| *flags <= 255)?;
    let trace_state = match &plan.trace_state {
        None => String::new(),
        Some(operand) => {
            let text = operand_value(capture, operand)?.text()?.to_owned();
            if !valid_trace_state(&text) {
                return None;
            }
            text
        }
    };
    Some(ReadContext {
        trace_id,
        span_id,
        flags,
        trace_state,
        remote: plan.remote,
    })
}

/// A W3C trace-state key, as OpenTelemetry's `_KEY_FORMAT` accepts it: a lowercase letter then up
/// to 255 of `[a-z0-9_-*/]`; or a multi-tenant key, a tenant (a lowercase letter or digit then up
/// to 240 more) `@` a system (a lowercase letter then up to 13 more).
pub fn valid_key(key: &str) -> bool {
    let rest = |part: &[u8]| {
        part.iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-*/".contains(b))
    };
    let bytes = key.as_bytes();
    match key.split_once('@') {
        None => {
            matches!(bytes.split_first(), Some((first, tail)) if first.is_ascii_lowercase() && tail.len() <= 255 && rest(tail))
        }
        Some((tenant, system)) => {
            let (tenant, system) = (tenant.as_bytes(), system.as_bytes());
            matches!(tenant.split_first(), Some((first, tail)) if (first.is_ascii_lowercase() || first.is_ascii_digit()) && tail.len() <= 240 && rest(tail))
                && matches!(system.split_first(), Some((first, tail)) if first.is_ascii_lowercase() && tail.len() <= 13 && rest(tail))
        }
    }
}

/// A W3C trace-state value, as OpenTelemetry's `_VALUE_FORMAT` accepts it: 1 to 256 printable
/// ASCII characters other than `,` and `=`, not ending in a space.
pub fn valid_value(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 256
        && bytes
            .iter()
            .all(|b| (0x20..=0x7e).contains(b) && *b != b',' && *b != b'=')
        && bytes.last() != Some(&b' ')
}

/// W3C trace state as OpenTelemetry's `TraceState.from_header` accepts it: at most 32 `key=value`
/// members, with unique keys, separated by commas with optional spaces or tabs around them.
/// Empty is valid.
pub fn valid_trace_state(text: &str) -> bool {
    if text.is_empty() {
        return true;
    }
    let members: Vec<&str> = text
        .split(',')
        .map(|member| member.trim_matches([' ', '\t']))
        .collect();
    if members.len() > 32 {
        return false;
    }
    let mut keys = Vec::with_capacity(members.len());
    for member in members {
        let Some((key, value)) = member.split_once('=') else {
            return false;
        };
        if !valid_key(key) || !valid_value(value) || keys.contains(&key) {
            return false;
        }
        keys.push(key);
    }
    true
}

/// A customer parent's trace state as the span carries it: kept when it is valid W3C and within
/// the table's bound, else empty (the span itself is not refused for it).
pub fn carried_trace_state(state: String) -> String {
    if state.len() <= super::table::MAX_TRACE_STATE_BYTES && valid_trace_state(&state) {
        state
    } else {
        String::new()
    }
}

/// The links a capture authored, and how many it refused as invalid (the caller counts them
/// against its output, so they reach the batch trailer).
pub fn read_links(capture: &dyn CaptureView, plans: &[LinkPlan]) -> (Vec<Link>, usize) {
    let mut invalid = 0usize;
    let links = plans
        .iter()
        .filter_map(|plan| {
            let Some(context) = read_context(capture, &plan.context) else {
                invalid = invalid.saturating_add(1);
                return None;
            };
            let attributes = plan
                .attributes
                .iter()
                .filter_map(|(name, operand)| {
                    Some((name.clone(), operand_value(capture, operand)?.attribute()?))
                })
                .collect();
            Some(Link {
                trace_id: context.trace_id,
                span_id: context.span_id,
                trace_state: context.trace_state,
                flags: context.flags | remote_bits(Some(context.remote)),
                attributes,
            })
        })
        .collect();
    (links, invalid)
}

/// The values a contribution's fields read: the capture's own fields, and a string's kept start
/// where the read cut it.
pub fn contribution(
    capture: &dyn CaptureView,
    output: &SpanOutput,
    revision: u64,
    overlay: Option<&str>,
) -> Option<Vec<u8>> {
    let field = |name: &str| capture.fields().iter().find(|(key, _)| key == name);
    encode_contribution(
        revision,
        overlay,
        &output.fields,
        &output.redacted,
        |name| {
            let (_, field) = field(name)?;
            Some(
                field
                    .value()
                    .ok_or_else(|| field.issue().unwrap_or(ValueIssue::Missing)),
            )
        },
        |name| field(name).and_then(|(_, field)| field.long_text()),
    )
}

pub fn ran(capture: &dyn CaptureView, path: &str) -> bool {
    capture
        .actions()
        .iter()
        .any(|action| action.0 == path && action.1 == "run")
}

/// OTLP's remote bits for a parent or link: known and remote, known and local, or unknown.
pub fn remote_bits(remote: Option<bool>) -> u32 {
    match remote {
        Some(true) => HAS_IS_REMOTE | IS_REMOTE,
        Some(false) => HAS_IS_REMOTE,
        None => 0,
    }
}
