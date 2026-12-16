//! Summarize the rows in an each-new-row batch and compute the firing fingerprint.

use struct_ql::interfaces::RawRow;
use struct_ql::json::Json;
use struct_ql::value::RowValue;

use crate::monitor_utils::sha256_hex;

use crate::pyjson::py_str;

pub const NEWEST_ROWS: usize = 5;
pub const MAX_VALUES: usize = 5;
pub const MAX_KEYS: usize = 40;
const STANDARD: [&str; 2] = ["service.name", "severity_text"];
const NOT_ATTRIBUTES: [&str; 7] = [
    "id",
    "timestamp",
    "ingested_at",
    "body",
    "trace_id",
    "span_id",
    "attributes",
];

fn scalar_text(value: &Json) -> Option<String> {
    match value {
        Json::Str(_) | Json::Int(_) | Json::Float(_) | Json::Bool(_) => {
            let text = py_str(value);
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

/// `row_values(row)`: a row's attribute values by the key a condition groups them by.
pub fn row_values(row: &Json) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let set_default =
        |out: &mut Vec<(String, String)>, key: String, value: String, replace: bool| match out
            .iter_mut()
            .find(|(k, _)| *k == key)
        {
            Some(slot) if replace => slot.1 = value,
            Some(_) => {}
            None => out.push((key, value)),
        };
    for key in STANDARD {
        if let Some(text) = row.get(key).and_then(scalar_text) {
            set_default(&mut out, key.to_string(), text, true);
        }
    }
    if let Some(Json::Object(attrs)) = row.get("attributes") {
        for (k, v) in attrs {
            if let Some(text) = scalar_text(v) {
                set_default(&mut out, format!("attributes.{k}"), text, true);
            }
        }
    }
    if let Some(items) = row.as_object() {
        for (k, v) in items {
            if NOT_ATTRIBUTES.contains(&k.as_str()) || STANDARD.contains(&k.as_str()) {
                continue;
            }
            if let Some(text) = scalar_text(v) {
                let key = if k.contains('.') {
                    k.clone()
                } else {
                    format!("attributes.{k}")
                };
                set_default(&mut out, key, text, false);
            }
        }
    }
    out
}

/// `value_counts(rows)`: per attribute key, how many rows carry each value; keys with more than
/// `MAX_VALUES` values are dropped, and at most `MAX_KEYS` keys are counted.
pub fn value_counts(rows: &[Json]) -> Json {
    let mut counts: Vec<(String, Vec<(String, i128)>)> = Vec::new();
    let mut dropped: Vec<String> = Vec::new();
    for row in rows {
        for (key, value) in row_values(row) {
            if dropped.contains(&key) {
                continue;
            }
            let position = match counts.iter().position(|(k, _)| *k == key) {
                Some(p) => p,
                None => {
                    if counts.len() >= MAX_KEYS {
                        continue;
                    }
                    counts.push((key.clone(), Vec::new()));
                    counts.len() - 1
                }
            };
            let Some((_, values)) = counts.get_mut(position) else {
                continue;
            };
            match values.iter_mut().find(|(v, _)| *v == value) {
                Some(slot) => slot.1 += 1,
                None => values.push((value, 1)),
            }
            if values.len() > MAX_VALUES {
                dropped.push(key.clone());
                counts.remove(position);
            }
        }
    }
    Json::Object(
        counts
            .into_iter()
            .map(|(k, values)| {
                (
                    k,
                    Json::Object(values.into_iter().map(|(v, n)| (v, Json::Int(n))).collect()),
                )
            })
            .collect(),
    )
}

/// `_NEW_ROWS_IN_ALERT`: a batch firing carries at most this many rows in full.
pub const NEW_ROWS_IN_ALERT: usize = 50;
/// `_NEW_ROW_BODY_CHARS`.
pub const NEW_ROW_BODY_CHARS: usize = 500;

/// A row value as `json.dumps` stores it in `evaluation_details`; None for a value Python's encoder
/// raises on (a `Decimal`, a `datetime`, `bytes`) or PostgreSQL refuses (`NaN`, `Infinity`).
pub fn row_value_json(value: &RowValue) -> Option<Json> {
    Some(match value {
        RowValue::Null => Json::Null,
        RowValue::Bool(b) => Json::Bool(*b),
        RowValue::Int(i) => Json::Int(*i),
        RowValue::Float(f) if f.is_finite() => Json::Float(*f),
        RowValue::Str(s) => Json::Str(s.clone()),
        RowValue::Array(items) => {
            Json::Array(items.iter().map(row_value_json).collect::<Option<_>>()?)
        }
        RowValue::Map(items) => Json::Object(
            items
                .iter()
                .map(|(k, v)| Some((k.clone(), row_value_json(v)?)))
                .collect::<Option<_>>()?,
        ),
        RowValue::Float(_) | RowValue::Decimal(_) | RowValue::DateTime(_) | RowValue::Bytes(_) => {
            return None
        }
    })
}

/// `dict(row.get("fields") or {})` as JSON.
pub fn row_fields(row: &RawRow) -> Option<Vec<(String, Json)>> {
    let mut out: Vec<(String, Json)> = Vec::with_capacity(row.fields.len());
    for (k, v) in &row.fields {
        let v = row_value_json(v)?;
        match out.iter_mut().find(|(key, _)| key == k) {
            Some(slot) => slot.1 = v,
            None => out.push((k.clone(), v)),
        }
    }
    Some(out)
}

/// `trimmed(row)`: `{"id": ..., **fields}` with a body over 500 characters cut to 499 and `…`.
fn trimmed(row: &RawRow) -> Option<Json> {
    let mut fields = row_fields(row)?;
    if let Some((_, Json::Str(body))) = fields.iter_mut().find(|(k, _)| k == "body") {
        if body.chars().count() > NEW_ROW_BODY_CHARS {
            let mut cut: String = body.chars().take(NEW_ROW_BODY_CHARS - 1).collect();
            cut.push('\u{2026}');
            *body = cut;
        }
    }
    let mut out = vec![("id".to_string(), Json::Str(row.id.clone()))];
    for (k, v) in fields {
        match out.iter_mut().find(|(key, _)| *key == k) {
            Some(slot) => slot.1 = v,
            None => out.push((k, v)),
        }
    }
    Some(Json::Object(out))
}

/// `_new_rows_details(rows)`: the exact count, the first 50 rows (bodies trimmed), how many were left
/// out, the value counts over every row and, when some were left out, the newest five.
pub fn new_rows_details(rows: &[RawRow]) -> Option<Json> {
    let kept = rows
        .iter()
        .take(NEW_ROWS_IN_ALERT)
        .map(trimmed)
        .collect::<Option<Vec<_>>>()?;
    let all = rows
        .iter()
        .map(|r| row_fields(r).map(Json::Object))
        .collect::<Option<Vec<_>>>()?;
    let mut details = vec![
        ("row_count".to_string(), Json::Int(rows.len() as i128)),
        ("rows".to_string(), Json::Array(kept.clone())),
        (
            "rows_left_out".to_string(),
            Json::Int(rows.len().saturating_sub(kept.len()) as i128),
        ),
        ("values".to_string(), value_counts(&all)),
    ];
    if rows.len() > kept.len() {
        let newest = rows
            .iter()
            .skip(rows.len().saturating_sub(NEWEST_ROWS))
            .map(trimmed)
            .collect::<Option<Vec<_>>>()?;
        details.push(("newest".to_string(), Json::Array(newest)));
    }
    Some(Json::Object(details))
}

/// Fingerprint a nonempty batch using the monitor ID, first and last row hashes and row count.
pub fn new_rows_fingerprint(monitor_id: &str, rows: &[RawRow]) -> String {
    let first = rows.first().map_or("", |r| r.id.as_str());
    let last = rows.last().map_or("", |r| r.id.as_str());
    sha256_hex(format!("{monitor_id}|each_new_row|{first}|{last}|{}", rows.len()).as_bytes())
}
