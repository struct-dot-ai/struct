//! An open condition firing stores alert facts in `evaluation_details.facts`. Facts never decide
//! transitions. Later checks update them only when the card would change ([`same_on_a_card`]).
//!
//! struct-ql's evidence holds a threshold's fields only (`kind`, `on`, `value`, `fires`, `op`,
//! `limit`); an anomaly's and a forecast's fields arrive with struct-ql's anomaly and forecast.

use struct_ql::json::Json;
use struct_ql::{GroupEvidence, LeafEvidence, Timestamp};

use crate::model::{Firing, STATE_FIRING, STATE_PENDING};
use crate::pyjson::{number, opt_float, py_eq, round_float, round_int, truthy};

pub const FACTS_KEY: &str = "facts";
pub const FACTS_VERSION: i128 = 1;
const FIGURES: i64 = 3;
const UNSHOWN: [&str; 2] = ["as_of", "peak_at"];

/// `_iso`: `isoformat()` with `Z` for `+00:00`.
pub fn iso_z(at: Timestamp) -> String {
    at.isoformat().replace("+00:00", "Z")
}

/// `_number`: a finite float, else null.
fn finite(v: Option<f64>) -> Json {
    match v {
        Some(x) if x.is_finite() => Json::Float(x),
        _ => Json::Null,
    }
}

/// `_leaf_json`: the leaf's fields in the dataclass's order, without those that are None; a float
/// that isn't finite is stored as null and a time as ISO with `Z`.
fn leaf_json(leaf: &LeafEvidence) -> Json {
    let mut out = vec![
        ("kind".to_string(), Json::Str(leaf.kind.clone())),
        ("on".to_string(), Json::Str(leaf.on.clone())),
        ("value".to_string(), finite(leaf.value)),
        ("fires".to_string(), Json::Bool(leaf.fires)),
    ];
    let text = |out: &mut Vec<(String, Json)>, name: &str, v: &Option<String>| {
        if let Some(v) = v {
            out.push((name.to_string(), Json::Str(v.clone())));
        }
    };
    let float = |out: &mut Vec<(String, Json)>, name: &str, v: Option<f64>| {
        if v.is_some() {
            out.push((name.to_string(), finite(v)));
        }
    };
    let int = |out: &mut Vec<(String, Json)>, name: &str, v: Option<i64>| {
        if let Some(v) = v {
            out.push((name.to_string(), Json::Int(i128::from(v))));
        }
    };
    text(&mut out, "op", &leaf.op);
    float(&mut out, "limit", leaf.limit);
    float(&mut out, "center", leaf.center);
    float(&mut out, "low", leaf.low);
    float(&mut out, "high", leaf.high);
    text(&mut out, "left", &leaf.left);
    int(&mut out, "outside", leaf.outside);
    int(&mut out, "counted", leaf.counted);
    text(&mut out, "state", &leaf.state);
    int(&mut out, "horizon_seconds", leaf.horizon_seconds);
    float(&mut out, "slope_per_hour", leaf.slope_per_hour);
    float(&mut out, "fitted_now", leaf.fitted_now);
    if let Some(at) = leaf.crossing_at {
        out.push(("crossing_at".to_string(), Json::Str(iso_z(at))));
    }
    int(&mut out, "points", leaf.points);
    Json::Object(out)
}

/// `evidence_json`: `leaves`, `operands` and, with `minShareOfGroups`, `breadth`.
pub fn evidence_json(evidence: &GroupEvidence) -> Vec<(String, Json)> {
    let mut out = vec![
        (
            "leaves".to_string(),
            Json::Array(evidence.leaves.iter().map(leaf_json).collect()),
        ),
        (
            "operands".to_string(),
            Json::Object(
                evidence
                    .operands
                    .iter()
                    .map(|(name, v)| (name.clone(), finite(*v)))
                    .collect(),
            ),
        ),
    ];
    if let Some(breaching) = evidence.breaching {
        out.push((
            "breadth".to_string(),
            Json::Object(vec![
                ("breaching".into(), Json::Int(i128::from(breaching))),
                (
                    "considered".into(),
                    evidence
                        .considered
                        .map_or(Json::Null, |c| Json::Int(i128::from(c))),
                ),
                ("min_share".into(), opt_float(evidence.min_share)),
                (
                    "worst".into(),
                    Json::Array(
                        evidence
                            .worst
                            .iter()
                            .map(|(g, v)| {
                                Json::Object(vec![
                                    ("group".into(), Json::Str(g.clone())),
                                    ("value".into(), finite(Some(*v))),
                                ])
                            })
                            .collect(),
                    ),
                ),
            ]),
        ));
    }
    out
}

/// `_worse`: which way is worse for `current`.
fn worse(evidence: &GroupEvidence, previous: Option<&Json>) -> Json {
    let previous_or_higher = || match previous {
        Some(p) if truthy(p) => p.clone(),
        _ => Json::Str("higher".into()),
    };
    if evidence.breaching.is_some() {
        return Json::Str("higher".into());
    }
    let Some(leaf) = evidence.leaves.first() else {
        return previous_or_higher();
    };
    if leaf.kind == "anomaly" {
        return match leaf.left.as_deref() {
            None => previous_or_higher(),
            Some("above") => Json::Str("higher".into()),
            Some(_) => Json::Str("lower".into()),
        };
    }
    match leaf.op.as_deref() {
        Some("<") | Some("<=") => Json::Str("lower".into()),
        _ => Json::Str("higher".into()),
    }
}

fn present(value: Option<&Json>) -> Option<&Json> {
    value.filter(|v| !matches!(v, Json::Null))
}

/// Update facts from `value` and `evidence`. A nonnumeric stored `peak` produces a type error.
pub fn next_facts(
    previous: Option<&Json>,
    value: Option<f64>,
    evidence: &GroupEvidence,
    at: Timestamp,
) -> Result<Json, String> {
    let empty = Json::Object(Vec::new());
    let prev = match previous {
        Some(p @ Json::Object(_))
            if p.get("version")
                .is_some_and(|v| py_eq(v, &Json::Int(FACTS_VERSION))) =>
        {
            p
        }
        _ => &empty,
    };
    let prev_worse = prev.get("worse");
    let worse = worse(evidence, prev_worse);
    let current = finite(value);
    let mut peak = prev.get("peak").cloned().unwrap_or(Json::Null);
    let mut peak_at = prev.get("peak_at").cloned().unwrap_or(Json::Null);
    if !py_eq(prev_worse.unwrap_or(&Json::Null), &worse) {
        peak = Json::Null;
        peak_at = Json::Null;
    }
    if let Json::Float(c) = current {
        let replace = match present(Some(&peak)) {
            None => true,
            Some(p) => {
                let Some(p) = number(p) else {
                    let op = if worse == Json::Str("higher".into()) {
                        ">"
                    } else {
                        "<"
                    };
                    return Err(format!(
                        "TypeError: '{op}' not supported between instances of 'float' and '{}'",
                        python_type(&peak)
                    ));
                };
                if worse == Json::Str("higher".into()) {
                    c > p
                } else {
                    c < p
                }
            }
        };
        if replace {
            peak = Json::Float(c);
            peak_at = Json::Str(iso_z(at));
        }
    }
    let mut out = vec![
        ("version".to_string(), Json::Int(FACTS_VERSION)),
        ("as_of".to_string(), Json::Str(iso_z(at))),
        ("current".to_string(), current),
        ("peak".to_string(), peak),
        ("peak_at".to_string(), peak_at),
        ("worse".to_string(), worse),
    ];
    out.extend(evidence_json(evidence));
    Ok(Json::Object(out))
}

fn python_type(value: &Json) -> &'static str {
    match value {
        Json::Str(_) => "str",
        Json::Array(_) => "list",
        Json::Object(_) => "dict",
        Json::Null => "NoneType",
        Json::Bool(_) => "bool",
        Json::Int(_) => "int",
        Json::Float(_) => "float",
    }
}

/// `_rounded`: numbers at 3 significant figures, a crossing to the minute, read times left out.
pub fn rounded(value: &Json) -> Json {
    match value {
        Json::Object(items) => Json::Object(
            items
                .iter()
                .filter(|(k, _)| !UNSHOWN.contains(&k.as_str()))
                .map(|(k, x)| {
                    let v = match x {
                        Json::Str(s) if k == "crossing_at" => {
                            Json::Str(s.chars().take(16).collect())
                        }
                        other => rounded(other),
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        Json::Array(items) => Json::Array(items.iter().map(rounded).collect()),
        Json::Int(i) => {
            if *i == 0 {
                return value.clone();
            }
            let digits = FIGURES - 1 - (*i as f64).abs().log10().floor() as i64;
            Json::Int(round_int(*i, digits))
        }
        Json::Float(f) => {
            if *f == 0.0 || !f.is_finite() {
                return value.clone();
            }
            let digits = FIGURES - 1 - f.abs().log10().floor() as i64;
            Json::Float(round_float(*f, digits))
        }
        other => other.clone(),
    }
}

/// `same_on_a_card(a, b)`.
pub fn same_on_a_card(a: Option<&Json>, b: &Json) -> bool {
    match a {
        Some(a @ Json::Object(_)) => py_eq(&rounded(a), &rounded(b)),
        _ => false,
    }
}

/// `opening_details`: the facts a firing this check opens carries in its INSERT, or none.
pub fn opening_details(
    value: Option<f64>,
    evidence: Option<&GroupEvidence>,
    now: Timestamp,
) -> Result<Vec<(String, Json)>, String> {
    match evidence {
        None => Ok(Vec::new()),
        Some(e) => Ok(vec![(
            FACTS_KEY.to_string(),
            next_facts(None, value, e, now)?,
        )]),
    }
}

/// The first half of `keep_alert_facts`: the facts to write on `firing`, or none (no evidence, a
/// closed or non-alert row, or the card would show the same).
pub fn facts_to_write(
    firing: Option<&Firing>,
    value: Option<f64>,
    evidence: Option<&GroupEvidence>,
    now: Timestamp,
) -> Result<Option<Json>, String> {
    let (Some(firing), Some(evidence)) = (firing, evidence) else {
        return Ok(None);
    };
    if firing.ended_at.is_some() || (firing.state != STATE_PENDING && firing.state != STATE_FIRING)
    {
        return Ok(None);
    }
    let previous = firing.detail(FACTS_KEY);
    let facts = next_facts(previous, value, evidence, now)?;
    if same_on_a_card(previous, &facts) {
        return Ok(None);
    }
    Ok(Some(facts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(value: Option<f64>, op: &str, limit: f64) -> LeafEvidence {
        LeafEvidence {
            kind: "threshold".into(),
            on: "A".into(),
            value,
            fires: true,
            op: Some(op.into()),
            limit: Some(limit),
            ..LeafEvidence::default()
        }
    }

    fn evidence(value: Option<f64>, op: &str) -> GroupEvidence {
        GroupEvidence {
            leaves: vec![leaf(value, op, 5.0)],
            operands: vec![("A".into(), value)],
            breaching: None,
            considered: None,
            min_share: None,
            worst: Vec::new(),
        }
    }

    fn at(minute: u32) -> Timestamp {
        Timestamp::from_civil(2026, 10, 2, 12, minute, 0, 0).unwrap()
    }

    #[test]
    fn a_firing_keeps_each_checks_facts_and_the_peak() {
        // 10%, 15%, 12%, 12%, 2% at minutes 0-4 (the domain page's example).
        let opened = next_facts(None, Some(10.0), &evidence(Some(10.0), ">"), at(0)).unwrap();
        assert_eq!(opened.get("peak"), Some(&Json::Float(10.0)));
        let one = next_facts(Some(&opened), Some(15.0), &evidence(Some(15.0), ">"), at(1)).unwrap();
        assert_eq!(one.get("peak"), Some(&Json::Float(15.0)));
        assert_eq!(
            one.get("peak_at"),
            Some(&Json::Str("2026-10-02T12:01:00Z".into()))
        );
        let two = next_facts(Some(&one), Some(12.0), &evidence(Some(12.0), ">"), at(2)).unwrap();
        assert_eq!(two.get("peak"), Some(&Json::Float(15.0)));
        assert!(!same_on_a_card(Some(&one), &two));
        let three = next_facts(Some(&two), Some(12.0), &evidence(Some(12.0), ">"), at(3)).unwrap();
        assert!(same_on_a_card(Some(&two), &three));
    }

    #[test]
    fn lower_is_worse_for_a_floor_and_no_non_finite_number_is_stored() {
        let f = next_facts(
            None,
            Some(f64::NAN),
            &evidence(Some(f64::INFINITY), "<"),
            at(0),
        )
        .unwrap();
        assert_eq!(f.get("worse"), Some(&Json::Str("lower".into())));
        assert_eq!(f.get("current"), Some(&Json::Null));
        assert_eq!(f.get("peak"), Some(&Json::Null));
    }

    #[test]
    fn a_malformed_stored_peak_fails_as_python_does() {
        let stored = Json::parse(r#"{"version":1,"peak":"x","worse":"higher"}"#).unwrap();
        assert!(next_facts(Some(&stored), Some(1.0), &evidence(Some(1.0), ">"), at(0)).is_err());
    }

    #[test]
    fn three_significant_figures_decide_a_change() {
        let a =
            Json::parse(r#"{"current":12.34,"as_of":"x","crossing_at":"2026-10-02T12:01:59Z"}"#)
                .unwrap();
        let b =
            Json::parse(r#"{"current":12.31,"as_of":"y","crossing_at":"2026-10-02T12:01:00Z"}"#)
                .unwrap();
        assert!(same_on_a_card(Some(&a), &b));
        let c =
            Json::parse(r#"{"current":12.36,"as_of":"y","crossing_at":"2026-10-02T12:01:00Z"}"#)
                .unwrap();
        assert!(!same_on_a_card(Some(&a), &c));
    }
}
