//! Compute the latest outcome and its groups. The store calls [`next_record`] during final
//! write-back and executes the database statements.

use struct_ql::json::Json;
use struct_ql::Timestamp;

use crate::monitor_evaluation_outcomes::EvaluationObservation;
use crate::monitor_evaluator_repository::add_micros;
use crate::pyjson::{dumps, dumps_str_ascii};

pub const ABSENT_LIMIT: usize = 1000;
pub const PROJECTION_VERSION: i128 = 2;
pub const ABSENT_POSITION: i128 = 1000;
pub const MISSING_SERVICE: &str = "-";
pub const EMPTY_SERVICE: &str = "?";

/// The stored record a write replaces (`monitor_evaluation_outcomes`, without `service_projection`).
#[derive(Clone, Debug, PartialEq)]
pub struct PriorOutcome {
    pub evaluation_revision: Option<String>,
    pub check_at: Timestamp,
    pub groups: Json,
    pub absent_groups: Json,
    pub absent_overflow_at: Option<Timestamp>,
    pub last_success_at: Option<Timestamp>,
}

/// Every column a write sets but `monitor_id`, the row owner (if stored) and `created_at`.
#[derive(Clone, Debug, PartialEq)]
pub struct OutcomeRecord {
    pub evaluation_revision: Option<String>,
    pub check_at: Timestamp,
    pub evaluated_at: Option<Timestamp>,
    pub completed_at: Timestamp,
    pub status: String,
    pub limitations: Json,
    pub last_success_at: Option<Timestamp>,
    pub groups: Json,
    pub absent_groups: Json,
    pub absent_overflow_at: Option<Timestamp>,
    pub service_projection: Json,
    pub updated_at: Timestamp,
}

/// A latest-outcome group's key: `json.dumps(dimensions, sort_keys=True, separators=(",", ":"))`.
pub fn group_key(dimensions: &Json) -> String {
    dumps(dimensions, true, true)
}

fn text(value: Option<&Json>) -> String {
    value.and_then(Json::as_str).unwrap_or_default().to_string()
}

fn with_absent_since(group: &Json, since: Timestamp) -> Json {
    crate::pyjson::merge(
        group,
        &Json::Object(vec![("absent_since".into(), Json::Str(since.isoformat()))]),
    )
}

type NextGroups = (Json, Json, Option<Timestamp>, Option<Timestamp>);
/// A scope with its current positions and its absent (position, since µs) pairs.
type ScopePositions = (String, Vec<i128>, Vec<(i128, i128)>);

/// `_next_groups(current, observation, expiry_seconds)`.
fn next_groups(
    current: Option<&PriorOutcome>,
    observation: &EvaluationObservation,
    expiry_seconds: i64,
) -> Result<NextGroups, String> {
    if observation.status == "error" {
        return Ok(match current {
            None => (Json::Array(Vec::new()), Json::Array(Vec::new()), None, None),
            Some(c) => (
                c.groups.clone(),
                c.absent_groups.clone(),
                c.absent_overflow_at,
                c.last_success_at,
            ),
        });
    }
    let at = observation
        .evaluated_at
        .ok_or_else(|| "an evaluated observation without its time".to_string())?;
    let groups: Vec<Json> = observation
        .groups
        .iter()
        .map(|g| {
            Json::Object(vec![
                ("key".into(), Json::Str(group_key(&g.dimensions_json()))),
                ("outcome".into(), Json::Str(g.outcome.clone())),
                ("evaluated_at".into(), Json::Str(at.isoformat())),
                (
                    "limitations".into(),
                    Json::Array(
                        g.limitations
                            .clone()
                            .unwrap_or_default()
                            .into_iter()
                            .map(Json::Str)
                            .collect(),
                    ),
                ),
            ])
        })
        .collect();
    let Some(current) = current else {
        return Ok((Json::Array(groups), Json::Array(Vec::new()), None, Some(at)));
    };
    let returned: Vec<String> = groups.iter().map(|g| text(g.get("key"))).collect();
    let cutoff = add_micros(at, -i128::from(expiry_seconds) * 1_000_000);
    let mut absent: Vec<(Timestamp, Json)> = Vec::new();
    for group in current.absent_groups.as_array().unwrap_or_default() {
        if returned.contains(&text(group.get("key"))) {
            continue;
        }
        let since = Timestamp::parse_iso(&text(group.get("absent_since"))).ok_or_else(|| {
            "ValueError: an absent group's absent_since isn't an ISO time".to_string()
        })?;
        absent.push((since, group.clone()));
    }
    for group in current.groups.as_array().unwrap_or_default() {
        if !returned.contains(&text(group.get("key"))) {
            absent.push((at, with_absent_since(group, at)));
        }
    }
    absent.retain(|(since, _)| *since > cutoff);
    absent.sort_by(|(sa, ga), (sb, gb)| {
        (sb, text(gb.get("evaluated_at")), text(gb.get("key"))).cmp(&(
            sa,
            text(ga.get("evaluated_at")),
            text(ga.get("key")),
        ))
    });
    let mut overflow_at = current.absent_overflow_at;
    if let Some((latest_eviction, _)) = absent.get(ABSENT_LIMIT) {
        overflow_at = Some(match overflow_at {
            Some(o) => o.max(*latest_eviction),
            None => *latest_eviction,
        });
    }
    if overflow_at.is_some_and(|o| o <= cutoff) {
        overflow_at = None;
    }
    absent.truncate(ABSENT_LIMIT);
    Ok((
        Json::Array(groups),
        Json::Array(absent.into_iter().map(|(_, g)| g).collect()),
        overflow_at,
        Some(at),
    ))
}

/// `build_service_projection`.
pub fn build_service_projection(
    revision: Option<&str>,
    check_at: Timestamp,
    completed_at: Timestamp,
    groups: &Json,
    absent_groups: &Json,
    current_dimensions: Option<&[Json]>,
    unscoped_limitations: &[String],
) -> Result<Json, String> {
    // scope -> (current positions, absent (position, since µs))
    let mut scopes: Vec<ScopePositions> = Vec::new();
    let mut limited: Vec<(String, Vec<String>)> = Vec::new();
    for (absent, entries) in [(false, groups), (true, absent_groups)] {
        for (position, group) in entries.as_array().unwrap_or_default().iter().enumerate() {
            let dimensions = match current_dimensions {
                Some(dims) if !absent => dims.get(position).cloned().unwrap_or(Json::Null),
                _ => {
                    Json::parse(&text(group.get("key"))).map_err(|e| format!("ValueError: {e}"))?
                }
            };
            let service = dimensions.get("service.name");
            let mut scope = if service.is_none() {
                MISSING_SERVICE
            } else {
                EMPTY_SERVICE
            }
            .to_string();
            if let Some(Json::Str(s)) = service {
                if !s.is_empty() {
                    scope = dumps_str_ascii(s);
                }
            }
            let index = match scopes.iter().position(|(s, _, _)| *s == scope) {
                Some(i) => i,
                None => {
                    scopes.push((scope.clone(), Vec::new(), Vec::new()));
                    scopes.len() - 1
                }
            };
            let Some(slot) = scopes.get_mut(index) else {
                continue;
            };
            let position = i128::try_from(position).unwrap_or(0);
            if absent {
                let since = Timestamp::parse_iso(&text(group.get("absent_since")))
                    .ok_or_else(|| "ValueError: absent_since".to_string())?;
                slot.2
                    .push((position + ABSENT_POSITION, i128::from(since.unix_micros())));
            } else {
                slot.1.push(position);
                if current_dimensions.is_some() {
                    for limitation in group
                        .get("limitations")
                        .and_then(Json::as_array)
                        .unwrap_or_default()
                    {
                        let Some(code) = limitation.as_str() else {
                            continue;
                        };
                        if unscoped_limitations.iter().any(|u| u == code) {
                            continue;
                        }
                        match limited.iter_mut().find(|(c, _)| c == code) {
                            Some((_, names)) => {
                                if !names.contains(&scope) {
                                    names.push(scope.clone());
                                }
                            }
                            None => limited.push((code.to_string(), vec![scope.clone()])),
                        }
                    }
                }
            }
        }
    }
    let scopes_json = Json::Object(
        scopes
            .into_iter()
            .map(|(scope, current, absent)| {
                (
                    scope,
                    Json::Array(vec![
                        Json::Array(current.into_iter().map(Json::Int).collect()),
                        Json::Array(
                            absent
                                .into_iter()
                                .map(|(p, s)| Json::Array(vec![Json::Int(p), Json::Int(s)]))
                                .collect(),
                        ),
                    ]),
                )
            })
            .collect(),
    );
    let limited_json = Json::Object(
        limited
            .into_iter()
            .map(|(code, mut names)| {
                names.sort();
                (
                    code,
                    Json::Array(names.into_iter().map(Json::Str).collect()),
                )
            })
            .collect(),
    );
    Ok(Json::Object(vec![
        (
            "generation".into(),
            Json::Array(vec![
                Json::Int(PROJECTION_VERSION),
                Json::Int(i128::from(check_at.unix_micros())),
                Json::Int(i128::from(completed_at.unix_micros())),
                revision.map_or(Json::Null, |r| Json::Str(r.to_string())),
            ]),
        ),
        ("scopes".into(), scopes_json),
        ("limited_scopes".into(), limited_json),
        (
            "unscoped_limitations".into(),
            Json::Array(
                unscoped_limitations
                    .iter()
                    .cloned()
                    .map(Json::Str)
                    .collect(),
            ),
        ),
    ]))
}

/// `record_evaluation_outcome`'s decision and values: `None` keeps the stored record (it holds a
/// check of this revision at or after `check_at`); else the record to upsert.
pub fn next_record(
    prior: Option<&PriorOutcome>,
    revision: Option<&str>,
    check_at: Timestamp,
    completed_at: Timestamp,
    observation: &EvaluationObservation,
    expiry_seconds: i64,
) -> Result<Option<OutcomeRecord>, String> {
    let prior = match prior {
        Some(p) if p.evaluation_revision.as_deref() == revision => {
            if p.check_at >= check_at {
                return Ok(None);
            }
            Some(p)
        }
        _ => None,
    };
    let (groups, absent, overflow_at, last_success) =
        next_groups(prior, observation, expiry_seconds)?;
    let current_dimensions: Option<Vec<Json>> = (observation.status != "error").then(|| {
        observation
            .groups
            .iter()
            .map(|g| g.dimensions_json())
            .collect()
    });
    let unscoped = observation
        .unscoped_limitations
        .clone()
        .unwrap_or_else(|| observation.limitations.clone());
    let projection = build_service_projection(
        revision,
        check_at,
        completed_at,
        &groups,
        &absent,
        current_dimensions.as_deref(),
        &unscoped,
    )?;
    Ok(Some(OutcomeRecord {
        evaluation_revision: revision.map(str::to_string),
        check_at,
        evaluated_at: observation.evaluated_at,
        completed_at,
        status: observation.status.clone(),
        limitations: Json::Array(
            observation
                .limitations
                .iter()
                .cloned()
                .map(Json::Str)
                .collect(),
        ),
        last_success_at: last_success,
        groups,
        absent_groups: absent,
        absent_overflow_at: overflow_at,
        service_projection: projection,
        updated_at: completed_at,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_keys_escape_non_ascii_and_sort() {
        let dims = Json::parse(r#"{"z":"é","a":"1"}"#).unwrap();
        assert_eq!(group_key(&dims), "{\"a\":\"1\",\"z\":\"\\u00e9\"}");
        assert_eq!(group_key(&Json::Object(Vec::new())), "{}");
    }
}
