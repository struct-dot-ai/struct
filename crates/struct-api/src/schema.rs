//! Checks a JSON value against a shape of the contract.
//!
//! It knows the parts of JSON Schema the contract's shapes use: `$ref` to a shape, `type` (one or
//! several), `anyOf`, `oneOf`, `allOf`, `enum`, `const`, `properties`, `required`,
//! `additionalProperties`, `items`, the length and size bounds, and `format: date-time`. A
//! `pattern` is not checked.

use serde_json::Value;

/// Every way `value` departs from `schema`, each as `<JSON pointer>: <what>`. Empty when it fits.
pub fn check(document: &Value, schema: &Value, value: &Value) -> Vec<String> {
    let mut problems = Vec::new();
    walk(document, schema, value, "", &mut problems, 0);
    problems
}

fn resolve<'a>(document: &'a Value, schema: &'a Value) -> &'a Value {
    match schema.get("$ref").and_then(Value::as_str) {
        Some(reference) => reference
            .strip_prefix('#')
            .and_then(|pointer| document.pointer(pointer))
            .unwrap_or(&Value::Null),
        None => schema,
    }
}

fn type_matches(name: &str, value: &Value) -> bool {
    match name {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_f64().is_some_and(|n| n.fract() == 0.0),
        _ => false,
    }
}

fn walk(
    document: &Value,
    schema: &Value,
    value: &Value,
    at: &str,
    problems: &mut Vec<String>,
    depth: usize,
) {
    if depth > 64 {
        problems.push(format!("{at}: the shape nests too deep to check"));
        return;
    }
    let schema = resolve(document, schema);
    if schema.is_null() {
        problems.push(format!(
            "{at}: the shape refers to one the contract does not have"
        ));
        return;
    }
    let Some(object) = schema.as_object() else {
        return;
    };
    let fits =
        |candidate: &Value| check_inner(document, candidate, value, at, depth + 1).is_empty();
    if let Some(options) = object.get("anyOf").and_then(Value::as_array) {
        if !options.iter().any(fits) {
            problems.push(format!("{at}: fits none of anyOf"));
        }
    }
    if let Some(options) = object.get("oneOf").and_then(Value::as_array) {
        let count = options.iter().filter(|option| fits(option)).count();
        if count != 1 {
            problems.push(format!("{at}: fits {count} of oneOf, not exactly one"));
        }
    }
    if let Some(parts) = object.get("allOf").and_then(Value::as_array) {
        for part in parts {
            walk(document, part, value, at, problems, depth + 1);
        }
    }
    if let Some(expected) = object.get("const") {
        if expected != value {
            problems.push(format!("{at}: is not {expected}"));
        }
    }
    if let Some(values) = object.get("enum").and_then(Value::as_array) {
        if !values.contains(value) {
            problems.push(format!(
                "{at}: {value} is not one of {}",
                Value::Array(values.clone())
            ));
        }
    }
    match object.get("type") {
        Some(Value::String(name)) if !type_matches(name, value) => {
            problems.push(format!("{at}: is not of type {name}"));
            return;
        }
        Some(Value::Array(names))
            if !names
                .iter()
                .filter_map(Value::as_str)
                .any(|n| type_matches(n, value)) =>
        {
            problems.push(format!(
                "{at}: is not of any type in {}",
                Value::Array(names.clone())
            ));
            return;
        }
        _ => {}
    }
    match value {
        Value::String(text) => {
            let length = text.chars().count() as u64;
            if object
                .get("minLength")
                .and_then(Value::as_u64)
                .is_some_and(|min| length < min)
            {
                problems.push(format!("{at}: is shorter than minLength"));
            }
            if object
                .get("maxLength")
                .and_then(Value::as_u64)
                .is_some_and(|max| length > max)
            {
                problems.push(format!("{at}: is longer than maxLength"));
            }
            // An answer's times are RFC 3339, with seconds and an offset; requests may be looser.
            if object.get("format").and_then(Value::as_str) == Some("date-time")
                && chrono::DateTime::parse_from_rfc3339(text).is_err()
            {
                problems.push(format!("{at}: {text:?} is not a date-time"));
            }
        }
        Value::Number(number) => {
            let n = number.as_f64().unwrap_or(f64::NAN);
            if object
                .get("minimum")
                .and_then(Value::as_f64)
                .is_some_and(|min| n < min)
            {
                problems.push(format!("{at}: is below minimum"));
            }
            if object
                .get("maximum")
                .and_then(Value::as_f64)
                .is_some_and(|max| n > max)
            {
                problems.push(format!("{at}: is above maximum"));
            }
        }
        Value::Array(items) => {
            let count = items.len() as u64;
            if object
                .get("minItems")
                .and_then(Value::as_u64)
                .is_some_and(|min| count < min)
            {
                problems.push(format!("{at}: has fewer than minItems"));
            }
            if object
                .get("maxItems")
                .and_then(Value::as_u64)
                .is_some_and(|max| count > max)
            {
                problems.push(format!("{at}: has more than maxItems"));
            }
            if let Some(item_schema) = object.get("items") {
                for (index, item) in items.iter().enumerate() {
                    walk(
                        document,
                        item_schema,
                        item,
                        &format!("{at}/{index}"),
                        problems,
                        depth + 1,
                    );
                }
            }
        }
        Value::Object(fields) => {
            let properties = object.get("properties").and_then(Value::as_object);
            if let Some(required) = object.get("required").and_then(Value::as_array) {
                for name in required.iter().filter_map(Value::as_str) {
                    if !fields.contains_key(name) {
                        problems.push(format!("{at}/{name}: is required and missing"));
                    }
                }
            }
            for (name, field) in fields {
                let here = format!("{at}/{}", name.replace('~', "~0").replace('/', "~1"));
                match properties.and_then(|p| p.get(name)) {
                    Some(field_schema) => {
                        walk(document, field_schema, field, &here, problems, depth + 1)
                    }
                    None => match object.get("additionalProperties") {
                        Some(Value::Bool(false)) => {
                            problems.push(format!("{here}: is not a field of this shape"))
                        }
                        Some(extra @ Value::Object(_)) => {
                            walk(document, extra, field, &here, problems, depth + 1)
                        }
                        // A shape that declares any other field allowed, as the describe answer's.
                        Some(Value::Bool(true)) => {}
                        // The hosted API's shapes leave additionalProperties out and never add a field
                        // they do not declare; neither may this server.
                        _ if properties.is_some() => {
                            problems.push(format!("{here}: is not a field of this shape"))
                        }
                        _ => {}
                    },
                }
            }
        }
        _ => {}
    }
}

fn check_inner(
    document: &Value,
    schema: &Value,
    value: &Value,
    at: &str,
    depth: usize,
) -> Vec<String> {
    let mut problems = Vec::new();
    walk(document, schema, value, at, &mut problems, depth);
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_shape_that_allows_other_fields_takes_them() {
        let document = json!({});
        let open = json!({"type": "object", "properties": {"error": {"type": "string"}}, "additionalProperties": true});
        assert!(check(&document, &open, &json!({"error": "x", "signal": "traces"})).is_empty());
        let closed = json!({"type": "object", "properties": {"error": {"type": "string"}}});
        assert_eq!(
            check(&document, &closed, &json!({"signal": "traces"})).len(),
            1
        );
    }

    #[test]
    fn checks_the_parts_the_contract_uses() {
        let document = json!({"components": {"schemas": {
            "Grant": {"type": "object", "required": ["id"], "properties": {
                "id": {"type": "string"},
                "createdAt": {"type": "string", "format": "date-time"},
                "note": {"anyOf": [{"type": "string", "maxLength": 3}, {"type": "null"}]},
                "kind": {"type": "string", "enum": ["a", "b"]},
            }},
            "List": {"type": "object", "properties": {"items": {"type": "array", "items": {"$ref": "#/components/schemas/Grant"}}}}
        }}});
        let shape = json!({"$ref": "#/components/schemas/List"});
        let good = json!({"items": [{"id": "g", "createdAt": "2026-12-03T00:00:00Z", "note": null, "kind": "a"}]});
        assert_eq!(check(&document, &shape, &good), Vec::<String>::new());
        for at in ["2026-12-03T00:00:00.120000Z", "2026-12-03T02:00:00+02:00"] {
            let fits = json!({"items": [{"id": "g", "createdAt": at}]});
            assert_eq!(
                check(&document, &shape, &fits),
                Vec::<String>::new(),
                "{at}"
            );
        }
        for at in ["2027-01-31T09:00", "2027-01-31T09:00:00", "2027-01-31"] {
            let misses = json!({"items": [{"id": "g", "createdAt": at}]});
            assert_eq!(check(&document, &shape, &misses).len(), 1, "{at}");
        }
        let bad = json!({"items": [{"createdAt": "yesterday", "note": "toolong", "kind": "c", "extra": 1}]});
        let problems = check(&document, &shape, &bad);
        assert_eq!(problems.len(), 5, "{problems:#?}");
    }
}
