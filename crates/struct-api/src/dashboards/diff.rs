use serde_json::Value;
use struct_ql::json::Json;

use super::model::{Change, ChangeCounts, Diff};
use super::text::SERVER_HEADER_KEYS;

/// The changes from `before` to `after`, two parsed documents.
pub fn diff_documents(
    before: &Json,
    after: &Json,
    from_version: Option<i32>,
    to_version: Option<i32>,
) -> Diff {
    let mut changes = Vec::new();
    walk(before, after, &mut Vec::new(), &mut changes);
    let count = |kind: &str| changes.iter().filter(|c| c.kind == kind).count();
    let summary = ChangeCounts {
        added: count("added"),
        removed: count("removed"),
        changed: count("changed"),
    };
    Diff {
        from_version,
        to_version,
        changes,
        summary,
    }
}

fn pointer(path: &[String]) -> String {
    path.iter()
        .map(|part| format!("/{}", part.replace('~', "~0").replace('/', "~1")))
        .collect()
}

/// A JSON value as the answer writes it.
pub fn value_of(json: &Json) -> Value {
    serde_json::to_value(json).unwrap_or(Value::Null)
}

/// Variables keyed by name, when each is an object with a string `name` and no name repeats.
fn keyed_variables(value: &Json) -> Json {
    if let Json::Array(items) = value {
        let names: Option<Vec<&str>> = items
            .iter()
            .map(|item| match item {
                Json::Object(_) => item.get("name").and_then(Json::as_str),
                _ => None,
            })
            .collect();
        if let Some(names) = names {
            let mut unique = names.clone();
            unique.sort_unstable();
            unique.dedup();
            if unique.len() == names.len() {
                return Json::Object(
                    names
                        .into_iter()
                        .map(str::to_owned)
                        .zip(items.iter().cloned())
                        .collect(),
                );
            }
        }
    }
    value.clone()
}

fn same_json(a: &Json, b: &Json) -> bool {
    match (a, b) {
        (Json::Object(x), Json::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(key, value)| b.get(key).is_some_and(|other| same_json(value, other)))
        }
        (Json::Array(x), Json::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(p, q)| same_json(p, q))
        }
        (Json::Null, Json::Null) => true,
        (Json::Bool(x), Json::Bool(y)) => x == y,
        (Json::Int(x), Json::Int(y)) => x == y,
        (Json::Float(x), Json::Float(y)) => x == y,
        (Json::Str(x), Json::Str(y)) => x == y,
        _ => false,
    }
}

fn walk(before: &Json, after: &Json, path: &mut Vec<String>, out: &mut Vec<Change>) {
    if let (Json::Object(old), Json::Object(new)) = (before, after) {
        let keys = old.iter().map(|(key, _)| key).chain(
            new.iter()
                .map(|(key, _)| key)
                .filter(|key| before.get(key).is_none()),
        );
        for key in keys {
            if path.is_empty() && SERVER_HEADER_KEYS.contains(&key.as_str()) {
                continue;
            }
            path.push(key.clone());
            match (before.get(key), after.get(key)) {
                (Some(old_value), None) => out.push(Change {
                    path: pointer(path),
                    kind: "removed",
                    before: value_of(old_value),
                    after: Value::Null,
                }),
                (None, Some(new_value)) => out.push(Change {
                    path: pointer(path),
                    kind: "added",
                    before: Value::Null,
                    after: value_of(new_value),
                }),
                (Some(old_value), Some(new_value)) if path.len() == 1 && key == "variables" => {
                    walk(
                        &keyed_variables(old_value),
                        &keyed_variables(new_value),
                        path,
                        out,
                    )
                }
                (Some(old_value), Some(new_value)) => walk(old_value, new_value, path, out),
                (None, None) => {}
            }
            path.pop();
        }
        return;
    }
    if !same_json(before, after) {
        out.push(Change {
            path: pointer(path),
            kind: "changed",
            before: value_of(before),
            after: value_of(after),
        });
    }
}
