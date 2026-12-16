//! Record the latest check outcome independently of the alert state machine.

use struct_ql::json::Json;
use struct_ql::{ConditionResult, Timestamp};

/// `EVALUATION_LIMITATIONS`.
pub const EVALUATION_LIMITATIONS: [&str; 4] = [
    "band_learning",
    "band_stale",
    "histogram_series_excluded",
    "each_new_row_more",
];

/// `GroupObservation`.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupObservation {
    /// The group's labels, in their order.
    pub dimensions: Vec<(String, String)>,
    /// `breach`, `clear` or `missing`.
    pub outcome: String,
    /// Omit the field for the ungrouped missing stand-in instead of storing an empty value.
    pub limitations: Option<Vec<String>>,
}

impl GroupObservation {
    pub fn dimensions_json(&self) -> Json {
        Json::Object(
            self.dimensions
                .iter()
                .map(|(k, v)| (k.clone(), Json::Str(v.clone())))
                .collect(),
        )
    }
}

/// `EvaluationObservation`.
#[derive(Clone, Debug, PartialEq)]
pub struct EvaluationObservation {
    /// `evaluated`, `no_data` or `error`.
    pub status: String,
    pub evaluated_at: Option<Timestamp>,
    pub groups: Vec<GroupObservation>,
    pub limitations: Vec<String>,
    pub unscoped_limitations: Option<Vec<String>>,
}

impl EvaluationObservation {
    /// `EvaluationObservation("error")`.
    pub fn error() -> EvaluationObservation {
        EvaluationObservation {
            status: "error".into(),
            evaluated_at: None,
            groups: Vec::new(),
            limitations: Vec::new(),
            unscoped_limitations: None,
        }
    }
}

fn sorted_unique(mut items: Vec<String>) -> Vec<String> {
    items.sort();
    items.dedup();
    items
}

/// `observe_condition(result, grouped=..., no_data=...)`.
pub fn observe_condition(
    result: &ConditionResult,
    grouped: bool,
    no_data: bool,
) -> EvaluationObservation {
    // Limitation notes by group key ("" for the whole check).
    let mut by_group: Vec<(String, Vec<String>)> = Vec::new();
    for note in &result.notes {
        let Some(kind) = note.get("kind").and_then(Json::as_str) else {
            continue;
        };
        if !EVALUATION_LIMITATIONS.contains(&kind) {
            continue;
        }
        let group = note
            .get("group")
            .map(|g| match g {
                Json::Str(s) => s.clone(),
                other => crate::pyjson::py_str(other),
            })
            .unwrap_or_default();
        match by_group.iter_mut().find(|(g, _)| *g == group) {
            Some((_, kinds)) => kinds.push(kind.to_string()),
            None => by_group.push((group, vec![kind.to_string()])),
        }
    }
    let kinds_of = |key: &str| -> Vec<String> {
        by_group
            .iter()
            .filter(|(g, _)| g == key)
            .flat_map(|(_, k)| k.clone())
            .collect()
    };
    let limitations = sorted_unique(by_group.iter().flat_map(|(_, k)| k.clone()).collect());
    let mut groups: Vec<GroupObservation> = result
        .groups
        .iter()
        .map(|group| {
            let outcome = if group.missing {
                "missing"
            } else if group.breach {
                "breach"
            } else {
                "clear"
            };
            let mut kinds = kinds_of(&group.key);
            kinds.extend(kinds_of(""));
            GroupObservation {
                dimensions: group.labels.clone(),
                outcome: outcome.into(),
                limitations: Some(sorted_unique(kinds)),
            }
        })
        .collect();
    if !grouped && groups.is_empty() {
        groups.push(GroupObservation {
            dimensions: Vec::new(),
            outcome: "missing".into(),
            limitations: None,
        });
    }
    let observed: Vec<&str> = result
        .groups
        .iter()
        .filter(|g| !g.key.is_empty())
        .map(|g| g.key.as_str())
        .collect();
    let unscoped = sorted_unique(
        by_group
            .iter()
            .filter(|(key, _)| !observed.contains(&key.as_str()))
            .flat_map(|(_, k)| k.clone())
            .collect(),
    );
    EvaluationObservation {
        status: if no_data { "no_data" } else { "evaluated" }.into(),
        evaluated_at: Some(result.eval_time),
        groups,
        limitations,
        unscoped_limitations: Some(unscoped),
    }
}
