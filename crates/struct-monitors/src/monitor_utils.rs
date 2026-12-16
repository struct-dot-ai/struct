//! Compute the firing deduplication key carried by webhooks.

use sha2::{Digest, Sha256};
use struct_ql::json::Json;

use crate::pyjson::dumps;

const FINGERPRINT_LENGTH: usize = 32;

fn sorted_object(value: &Json) -> Json {
    let mut items: Vec<(String, Json)> = value.as_object().map(<[_]>::to_vec).unwrap_or_default();
    items.sort_by(|a, b| a.0.cmp(&b.0));
    Json::Object(items)
}

/// Lowercase hex of SHA-256 over `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// `compute_fingerprint(monitor_id, labels, group_dimensions)`: the first 32 hex characters of
/// SHA-256 over compact JSON (`ensure_ascii=False`) of `monitor_id`, the labels with sorted keys and,
/// only when non-empty, the group dimensions with sorted keys.
pub fn compute_fingerprint(
    monitor_id: &str,
    labels: &Json,
    group_dimensions: Option<&Json>,
) -> String {
    let mut canonical = vec![
        ("monitor_id".to_string(), Json::Str(monitor_id.to_string())),
        ("labels".to_string(), sorted_object(labels)),
    ];
    if let Some(dims) = group_dimensions.filter(|d| d.as_object().is_some_and(|o| !o.is_empty())) {
        canonical.push(("group_dimensions".to_string(), sorted_object(dims)));
    }
    let text = dumps(&Json::Object(canonical), false, false);
    let mut hex = sha256_hex(text.as_bytes());
    hex.truncate(FINGERPRINT_LENGTH);
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_and_missing_group_maps_give_the_ungrouped_fingerprint() {
        let labels = Json::parse(r#"{"team":"contracts"}"#).unwrap();
        let empty = Json::parse("{}").unwrap();
        assert_eq!(
            compute_fingerprint("m1", &labels, None),
            compute_fingerprint("m1", &labels, Some(&empty))
        );
    }
}
