//! Each binding's span outputs, prepared from its definition record and the server's per-output
//! encodings: the `span` output that creates the
//! Observation's span, and every `span_update` output, in a point definition, a pair's start or
//! one of its `on` rules.
//!
//! An output's encoding names its captured fields and statics; this module maps each field to the
//! capture key that feeds it. A field named by the encoding's `span_name` is the update's captured
//! name (`span_update.name`); every other field is an attribute, fed by the attribute operand of
//! the same name. Parent contexts, links and status are values the capture reads at run time, so
//! they are kept here as operands, not encoding fields. Read with the GIL released.
#![forbid(unsafe_code)]

use std::sync::Arc;

use serde_json::{Map, Value as Json};
use struct_observation_codec::ValueType;

use crate::span_encoding::{SpanEncoding, SpanKind, SpanName};

use crate::event_layout::OutputEncoding;

/// Where an operand's value comes from: a captured field (by capture key) or a literal.
#[derive(Clone, Debug, PartialEq)]
pub enum Operand {
    Field(String),
    Literal(Json),
}

/// A span context the capture reads: a parent or a link's target.
#[derive(Clone, Debug, PartialEq)]
pub struct ContextPlan {
    pub trace_id: Operand,
    pub span_id: Operand,
    pub flags: Operand,
    pub trace_state: Option<Operand>,
    pub remote: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LinkPlan {
    pub context: ContextPlan,
    pub attributes: Vec<(String, Operand)>,
}

/// The SIL `parent` of a span output.
#[derive(Clone, Debug, PartialEq)]
pub enum Parent {
    /// The open Observation span, else the customer's current span, else a new trace.
    Current,
    /// A new trace, whatever is open or current.
    Root,
    /// A context the capture reads.
    Explicit(ContextPlan),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// The definition's own span.
    Observation,
    /// The innermost open Observation span (never a customer span).
    Current,
}

/// OTLP's status codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusCode {
    Unset = 0,
    Ok = 1,
    Error = 2,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StatusPlan {
    pub code: StatusCode,
    pub description: Option<Operand>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum OutputKind {
    Create {
        kind: SpanKind,
        parent: Parent,
        links: Vec<LinkPlan>,
    },
    Update {
        target: Target,
        status: Option<StatusPlan>,
        links: Vec<LinkPlan>,
    },
}

/// One span output, ready for a capture.
#[derive(Debug)]
pub struct SpanOutput {
    /// The action path, as a capture's action decisions name it.
    pub path: String,
    pub encoding: Arc<SpanEncoding>,
    /// The capture key each of the encoding's fields reads, in the encoding's order, with its
    /// type.
    pub fields: Box<[(String, ValueType)]>,
    /// Which of those fields a redaction pattern matches: sent with the `redacted` state, never
    /// read.
    pub redacted: Box<[bool]>,
    pub kind: OutputKind,
}

/// The capture key of a field an action at `path` reads: a point definition's fields by name, a
/// paired definition's prefixed by where the action is (`/start/capture/`, `/on/0/capture/`).
pub fn capture_key(path: &str, field: &str) -> String {
    match path.split_once("/emit/") {
        Some((prefix, _)) if !prefix.is_empty() => format!("{prefix}/capture/{field}"),
        _ => field.to_owned(),
    }
}

/// The node an action path names in the artifact's definition, by walking the path.
fn node<'a>(definition: &'a Json, path: &str) -> Option<&'a Map<String, Json>> {
    let mut node = definition;
    for part in path.trim_start_matches('/').split('/') {
        node = match node {
            Json::Array(items) => items.get(part.parse::<usize>().ok()?)?,
            Json::Object(map) => map.get(part)?,
            _ => return None,
        };
    }
    node.as_object()
}

fn operand(path: &str, value: &Json) -> Option<Operand> {
    match value {
        Json::Object(map) => {
            if map.len() != 1 {
                return None;
            }
            Some(Operand::Field(capture_key(
                path,
                map.get("field")?.as_str()?,
            )))
        }
        Json::String(_) | Json::Number(_) | Json::Bool(_) => Some(Operand::Literal(value.clone())),
        _ => None,
    }
}

fn context(path: &str, spec: &Json) -> Option<ContextPlan> {
    let spec = spec.as_object()?;
    Some(ContextPlan {
        trace_id: operand(path, spec.get("trace_id")?)?,
        span_id: operand(path, spec.get("span_id")?)?,
        flags: operand(path, spec.get("trace_flags")?)?,
        trace_state: match spec.get("tracestate") {
            None => None,
            Some(value) => Some(operand(path, value)?),
        },
        remote: spec.get("remote").and_then(Json::as_bool).unwrap_or(false),
    })
}

fn links(path: &str, node: &Map<String, Json>) -> Option<Vec<LinkPlan>> {
    let Some(items) = node.get("links") else {
        return Some(Vec::new());
    };
    let items = items.as_array()?;
    if items.len() > 4 {
        return None;
    }
    items
        .iter()
        .map(|link| {
            let link = link.as_object()?;
            let attributes = match link.get("attributes") {
                None => Vec::new(),
                // As the codec carries them: at most 128 attributes, each key at most 4,096
                // characters (a key is never cut into another name). More is refused here, so a
                // link never costs its span at encoding.
                Some(Json::Object(map))
                    if map.len() <= struct_observation_codec::MAX_ATTRIBUTES
                        && map.keys().all(|key| {
                            key.chars().count() <= struct_observation_codec::MAX_STRING_CHARS
                        }) =>
                {
                    map.iter()
                        .map(|(name, value)| Some((name.clone(), operand(path, value)?)))
                        .collect::<Option<Vec<_>>>()?
                }
                Some(_) => return None,
            };
            Some(LinkPlan {
                context: context(path, link.get("context")?)?,
                attributes,
            })
        })
        .collect()
}

/// Every span output of a definition record that has a span encoding. An output whose encoding
/// is missing, unreadable or doesn't match its node is left out, and is not captured.
///
/// `redacted` says whether an attribute key matches the SDK's redaction patterns. A matching
/// captured attribute is sent with the `redacted` state. A matching static or link attribute has
/// no state to carry it (a static travels in the encoding, a link attribute as a value), so its
/// output is left out, as an event's is. The captured span name is not an attribute.
pub fn prepare(
    document: &[u8],
    encodings: &[OutputEncoding<'_>],
    redacted: &dyn Fn(&str) -> bool,
) -> Vec<SpanOutput> {
    let Ok(record) = serde_json::from_slice::<Json>(document) else {
        return Vec::new();
    };
    record.get("artifact").map_or_else(Vec::new, |artifact| {
        prepare_artifact(artifact, encodings, redacted)
    })
}

pub fn prepare_artifact(
    artifact: &Json,
    encodings: &[OutputEncoding<'_>],
    redacted: &dyn Fn(&str) -> bool,
) -> Vec<SpanOutput> {
    let (Some(definition), Some(definition_id)) = (
        artifact.get("definition"),
        artifact.get("definition_id").and_then(Json::as_str),
    ) else {
        return Vec::new();
    };
    let output_id = |path: &str| {
        artifact
            .get("outputs")?
            .as_array()?
            .iter()
            .find(|output| output.get("action_path").and_then(Json::as_str) == Some(path))?
            .get("output_id")?
            .as_str()
    };
    encodings
        .iter()
        .filter(|item| {
            item.path.ends_with("/emit/span") || item.path.ends_with("/emit/span_update")
        })
        .filter_map(|item| {
            let owner = Owner {
                definition_id,
                output_id: output_id(&item.path)?,
            };
            prepare_one(definition, item, &owner, redacted)
        })
        .collect()
}

/// The artifact and output an encoding must name, as an event plan checks its own.
struct Owner<'a> {
    definition_id: &'a str,
    output_id: &'a str,
}

fn prepare_one(
    definition: &Json,
    item: &OutputEncoding<'_>,
    owner: &Owner<'_>,
    redacted: &dyn Fn(&str) -> bool,
) -> Option<SpanOutput> {
    let encoding = SpanEncoding::from_json(item.definition.as_bytes())?;
    if encoding.encoding_id_hex() != item.id
        || encoding.definition_id() != owner.definition_id
        || encoding.output_id() != owner.output_id
    {
        return None;
    }
    let path = item.path.as_str();
    let node = node(definition, path)?;
    let creates = path.ends_with("/emit/span");
    // The creator's encoding carries its kind and a literal name; an update's carries neither
    // kind, and maybe a captured name.
    if creates != encoding.span_kind().is_some() {
        return None;
    }
    let empty = Map::new();
    let attributes = match node.get("attributes") {
        None => &empty,
        Some(Json::Object(map)) => map,
        Some(_) => return None,
    };
    // The encoding names the span as the authored output does: the same literal, a captured
    // name for a captured one, and no name for an update that sets none.
    let authored_name = node.get("name");
    let name_field = match encoding.span_name() {
        SpanName::Literal(literal) => {
            if authored_name.and_then(Json::as_str) != Some(literal) {
                return None;
            }
            None
        }
        SpanName::Field(index) => {
            if !authored_name.is_some_and(Json::is_object) {
                return None;
            }
            Some(index)
        }
        SpanName::None => {
            if authored_name.is_some() {
                return None;
            }
            None
        }
    };
    let mut fields = Vec::with_capacity(encoding.fields().len());
    let mut hidden = Vec::with_capacity(encoding.fields().len());
    for (index, (name, kind)) in encoding.fields().iter().enumerate() {
        let is_name = Some(index) == name_field;
        let source = if is_name {
            node.get("name")?
        } else {
            attributes.get(name)?
        };
        let Operand::Field(key) = operand(path, source)? else {
            return None;
        };
        fields.push((key, *kind));
        hidden.push(!is_name && redacted(name));
    }
    // Each static the encoding carries is the authored literal of the same name and type, and
    // none is redacted: its value travels in the encoding itself, which has no state to mark it.
    for (name, kind, value) in encoding.statics() {
        let authored = attributes.get(name)?;
        let Operand::Literal(literal) = operand(path, authored)? else {
            return None;
        };
        let same = match kind {
            ValueType::Int => literal.as_i64().is_some() && literal.as_i64() == value.as_i64(),
            ValueType::Float => literal.is_f64() && literal.as_f64() == value.as_f64(),
            ValueType::Bool | ValueType::String => literal == *value,
        };
        if !same || redacted(name) {
            return None;
        }
    }
    // Every authored attribute is a field or a static of the encoding, each named once, and
    // nothing else: the encoding's attribute names (the captured span name aside) are distinct,
    // as the codec's own attribute-set check requires, and are exactly the authored ones.
    let mut names = std::collections::BTreeSet::new();
    for (index, (name, _)) in encoding.fields().iter().enumerate() {
        if Some(index) != name_field && !names.insert(name.as_str()) {
            return None;
        }
    }
    for (name, _, _) in encoding.statics() {
        if !names.insert(name.as_str()) {
            return None;
        }
    }
    if names.len() != attributes.len() || !attributes.keys().all(|key| names.contains(key.as_str()))
    {
        return None;
    }
    let kind = if creates {
        let parent = match node.get("parent")? {
            Json::String(mode) if mode == "current" => Parent::Current,
            Json::String(mode) if mode == "root" => Parent::Root,
            Json::Object(map) => Parent::Explicit(context(path, map.get("context")?)?),
            _ => return None,
        };
        // The creator's kind is the authored one.
        let kind = encoding.span_kind()?;
        if node.get("kind").and_then(Json::as_str) != Some(kind.text()) {
            return None;
        }
        OutputKind::Create {
            kind,
            parent,
            links: links(path, node)?,
        }
    } else {
        let target = match node.get("target")?.as_str()? {
            "observation" => Target::Observation,
            "current" => Target::Current,
            _ => return None,
        };
        let status = match node.get("status") {
            None => None,
            Some(status) => {
                let status = status.as_object()?;
                let code = match status.get("code")?.as_str()? {
                    "unset" => StatusCode::Unset,
                    "ok" => StatusCode::Ok,
                    "error" => StatusCode::Error,
                    _ => return None,
                };
                let description = match status.get("description") {
                    None => None,
                    Some(value) => Some(operand(path, value)?),
                };
                Some(StatusPlan { code, description })
            }
        };
        OutputKind::Update {
            target,
            status,
            links: links(path, node)?,
        }
    };
    // A redacted link attribute: a link attribute is a plain value, with no state.
    let links = match &kind {
        OutputKind::Create { links, .. } | OutputKind::Update { links, .. } => links,
    };
    if links
        .iter()
        .any(|link| link.attributes.iter().any(|(name, _)| redacted(name)))
    {
        return None;
    }
    Some(SpanOutput {
        path: item.path.clone(),
        encoding: Arc::new(encoding),
        fields: fields.into_boxed_slice(),
        redacted: hidden.into_boxed_slice(),
        kind,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sha2::{Digest, Sha256};

    fn item(path: &str, definition: &Json) -> OutputEncoding<'static> {
        let text = canonical(definition);
        OutputEncoding {
            path: path.into(),
            id: hex(&Sha256::digest(text.as_bytes())),
            definition: text.into(),
        }
    }

    fn canonical(value: &Json) -> String {
        // serde_json's map is ordered by key, so this is the sorted, compact form.
        serde_json::to_string(value).unwrap_or_default()
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// A definition record whose artifact is `def` and names each span output's ID as its
    /// encodings in these tests do.
    fn record(definition: &Json) -> Vec<u8> {
        let outputs = [
            ("/start/emit/span", "out_span"),
            ("/on/0/emit/span_update", "out_update"),
            ("/emit/span_update", "out"),
            ("/emit/span", "out"),
        ]
        .map(|(path, id)| json!({"action_path": path, "output_id": id}));
        serde_json::to_vec(&json!({"artifact": {
            "definition": definition, "definition_id": "def", "outputs": outputs
        }}))
        .unwrap_or_default()
    }

    #[test]
    fn a_creator_and_an_update_map_their_fields_to_capture_keys() {
        let definition = json!({
            "start": {"emit": {"span": {
                "name": "job.run", "kind": "consumer", "parent": "current",
                "attributes": {"job.id": {"field": "job"}, "region": "us"}
            }}},
            "on": [{"emit": {"span_update": {
                "target": "observation",
                "name": {"field": "label"},
                "attributes": {"retries": {"field": "retries"}},
                "status": {"code": "error", "description": {"field": "why"}}
            }}}]
        });
        let creator = json!({
            "definition_id": "def", "fields": [{"name": "job.id", "type": "string"}],
            "kind": "span", "output_id": "out_span", "span_kind": "consumer",
            "span_name": {"literal": "job.run"},
            "static": [{"name": "region", "type": "string", "value": "us"}], "version": 1
        });
        let update = json!({
            "definition_id": "def",
            "fields": [{"name": "struct.span.name", "type": "string"}, {"name": "retries", "type": "int"}],
            "kind": "span", "output_id": "out_update", "span_kind": null,
            "span_name": {"field": "struct.span.name"}, "static": [], "version": 1
        });
        let outputs = prepare(
            &record(&definition),
            &[
                item("/start/emit/span", &creator),
                item("/on/0/emit/span_update", &update),
            ],
            &|_| false,
        );
        assert_eq!(outputs.len(), 2, "{outputs:?}");
        let created = outputs.iter().find(|o| o.path == "/start/emit/span");
        assert_eq!(
            created.map(|o| o.fields.to_vec()),
            Some(vec![("/start/capture/job".to_owned(), ValueType::String)])
        );
        let updated = outputs.iter().find(|o| o.path == "/on/0/emit/span_update");
        assert_eq!(
            updated.map(|o| o.fields.to_vec()),
            Some(vec![
                ("/on/0/capture/label".to_owned(), ValueType::String),
                ("/on/0/capture/retries".to_owned(), ValueType::Int),
            ])
        );
        assert!(matches!(
            updated.map(|o| &o.kind),
            Some(OutputKind::Update {
                target: Target::Observation,
                status: Some(StatusPlan {
                    code: StatusCode::Error,
                    ..
                }),
                ..
            })
        ));
    }

    #[test]
    fn a_redacted_field_is_marked_and_a_redacted_static_or_link_attribute_refuses_its_output() {
        let definition = json!({"emit": {"span_update": {
            "target": "current",
            "name": {"field": "label"},
            "attributes": {"secret.token": {"field": "token"}, "kept": {"field": "kept"}},
            "links": [{"context": {"trace_id": {"field": "t"}, "span_id": {"field": "s"}, "trace_flags": 1},
                       "attributes": {"link.secret": "x"}}]
        }}});
        let update = json!({
            "definition_id": "def",
            "fields": [{"name": "struct.span.name", "type": "string"},
                       {"name": "secret.token", "type": "string"}, {"name": "kept", "type": "int"}],
            "kind": "span", "output_id": "out", "span_kind": null,
            "span_name": {"field": "struct.span.name"}, "static": [], "version": 1
        });
        let items = [item("/emit/span_update", &update)];
        // The captured name is not an attribute: a pattern matching it changes nothing.
        let secret = |key: &str| key.starts_with("secret") || key == "struct.span.name";
        let outputs = prepare(&record(&definition), &items, &secret);
        assert_eq!(
            outputs.first().map(|o| o.redacted.to_vec()),
            Some(vec![false, true, false])
        );
        assert!(prepare(&record(&definition), &items, &|key: &str| key
            == "link.secret")
        .is_empty());
        let with_static = json!({"emit": {"span": {
            "name": "job.run", "kind": "internal", "parent": "current",
            "attributes": {"region": "us"}
        }}});
        let creator = json!({
            "definition_id": "def", "fields": [], "kind": "span", "output_id": "out",
            "span_kind": "internal", "span_name": {"literal": "job.run"},
            "static": [{"name": "region", "type": "string", "value": "us"}], "version": 1
        });
        let items = [item("/emit/span", &creator)];
        assert_eq!(prepare(&record(&with_static), &items, &|_| false).len(), 1);
        assert!(prepare(&record(&with_static), &items, &|key: &str| key == "region").is_empty());
    }

    #[test]
    fn an_encoding_must_carry_the_authored_statics_and_kind_for_its_own_output() {
        let definition = json!({"emit": {"span": {
            "name": "job.run", "kind": "internal", "parent": "current",
            "attributes": {"region": "us"}
        }}});
        let encoding = |kind: &str, statics: Json, output: &str| {
            json!({
                "definition_id": "def", "fields": [], "kind": "span", "output_id": output,
                "span_kind": kind, "span_name": {"literal": "job.run"}, "static": statics,
                "version": 1
            })
        };
        let us = json!([{"name": "region", "type": "string", "value": "us"}]);
        let ok = encoding("internal", us.clone(), "out");
        assert_eq!(
            prepare(&record(&definition), &[item("/emit/span", &ok)], &|_| false).len(),
            1
        );
        for bad in [
            // Another static under the same count.
            encoding(
                "internal",
                json!([{"name": "secret.token", "type": "string", "value": "hidden"}]),
                "out",
            ),
            // Another value.
            encoding(
                "internal",
                json!([{"name": "region", "type": "string", "value": "eu"}]),
                "out",
            ),
            // Another kind.
            encoding("consumer", us.clone(), "out"),
            // Another output's encoding.
            encoding("internal", us.clone(), "out_span"),
        ] {
            assert!(
                prepare(&record(&definition), &[item("/emit/span", &bad)], &|_| {
                    false
                })
                .is_empty(),
                "{bad}"
            );
        }
    }

    #[test]
    fn an_encoding_must_name_each_authored_attribute_once() {
        let definition = json!({"emit": {"span_update": {
            "target": "current",
            "attributes": {"a": {"field": "a"}, "b": {"field": "b"}}
        }}});
        let encoding = |fields: Json, statics: Json| {
            json!({
                "definition_id": "def", "fields": fields, "kind": "span", "output_id": "out",
                "span_kind": null, "span_name": null, "static": statics, "version": 1
            })
        };
        let prepared = |encoding: &Json| {
            prepare(
                &record(&definition),
                &[item("/emit/span_update", encoding)],
                &|_| false,
            )
            .len()
        };
        let ok = encoding(
            json!([{"name": "a", "type": "int"}, {"name": "b", "type": "int"}]),
            json!([]),
        );
        assert_eq!(prepared(&ok), 1);
        // The same count of names, but one twice and one left out.
        let twice = encoding(
            json!([{"name": "a", "type": "int"}, {"name": "a", "type": "int"}]),
            json!([]),
        );
        assert_eq!(prepared(&twice), 0);
        // A field and a static of one name.
        let both = encoding(
            json!([{"name": "a", "type": "int"}]),
            json!([{"name": "a", "type": "int", "value": 1}]),
        );
        assert_eq!(prepared(&both), 0);
    }

    #[test]
    fn an_update_name_must_be_the_one_its_encoding_carries() {
        let update =
            |name: Json| json!({"emit": {"span_update": {"target": "current", "name": name}}});
        let encoding = |span_name: Json, fields: Json| {
            json!({
                "definition_id": "def", "fields": fields, "kind": "span", "output_id": "out",
                "span_kind": null, "span_name": span_name, "static": [], "version": 1
            })
        };
        let literal = encoding(json!({"literal": "wanted"}), json!([]));
        let none = encoding(Json::Null, json!([]));
        let captured = encoding(
            json!({"field": "struct.span.name"}),
            json!([{"name": "struct.span.name", "type": "string"}]),
        );
        let ok = |definition: &Json, encoding: &Json| {
            !prepare(
                &record(definition),
                &[item("/emit/span_update", encoding)],
                &|_| false,
            )
            .is_empty()
        };
        assert!(ok(&update(json!("wanted")), &literal));
        assert!(!ok(
            &update(json!("wanted")),
            &encoding(json!({"literal": "different"}), json!([]))
        ));
        assert!(!ok(&update(json!("wanted")), &none));
        assert!(!ok(&update(json!("wanted")), &captured));
        assert!(ok(&update(json!({"field": "label"})), &captured));
        assert!(!ok(&update(json!({"field": "label"})), &literal));
        let unnamed = json!({"emit": {"span_update": {"target": "current"}}});
        assert!(ok(&unnamed, &none));
        assert!(!ok(&unnamed, &literal));
    }

    #[test]
    fn a_link_the_codec_could_not_carry_refuses_its_output() {
        let link = |attributes: Json| {
            json!({"emit": {"span_update": {
                "target": "current",
                "links": [{"context": {"trace_id": {"field": "t"}, "span_id": {"field": "s"}, "trace_flags": 1},
                           "attributes": attributes}]
            }}})
        };
        let update = json!({
            "definition_id": "def", "fields": [], "kind": "span", "output_id": "out",
            "span_kind": null, "span_name": null, "static": [], "version": 1
        });
        let items = [item("/emit/span_update", &update)];
        assert_eq!(
            prepare(&record(&link(json!({"a": 1}))), &items, &|_| false).len(),
            1
        );
        let many: serde_json::Map<String, Json> = (0..=struct_observation_codec::MAX_ATTRIBUTES)
            .map(|i| (format!("k{i}"), json!(1)))
            .collect();
        assert!(prepare(&record(&link(Json::Object(many))), &items, &|_| false).is_empty());
        let long = "k".repeat(struct_observation_codec::MAX_STRING_CHARS + 1);
        assert!(prepare(&record(&link(json!({long: 1}))), &items, &|_| false).is_empty());
    }

    #[test]
    fn an_encoding_that_does_not_match_its_output_is_left_out() {
        let definition = json!({"emit": {"span_update": {
            "target": "current", "attributes": {"a": {"field": "a"}, "b": {"field": "b"}}
        }}});
        // The encoding names only one of the two attributes.
        let update = json!({
            "definition_id": "def", "fields": [{"name": "a", "type": "int"}],
            "kind": "span", "output_id": "out", "span_kind": null, "span_name": null,
            "static": [], "version": 1
        });
        assert!(prepare(
            &record(&definition),
            &[item("/emit/span_update", &update)],
            &|_| false
        )
        .is_empty());
    }
}
