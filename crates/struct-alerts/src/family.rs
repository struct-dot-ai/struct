//! Which family a firing's alert belongs to.
//!
//! Nothing guesses at send time: the firing and the monitor's definition are read, and the first
//! step that answers wins.
//!
//! 1. The event (the firing): a monitor that can't run is I; a group that stopped reporting and a
//!    no-data alert are E ("went quiet"); an each-new-row batch is F.
//! 2. The definition. A condition's `detect`: `anomaly` and `outlier` are C ("unusual"),
//!    `forecast` is D ("heading for a line"), `all`, `any` and `composite` are G ("several
//!    signals"), `minShareOfGroups` is B ("several things"), a threshold on an age (`now() - X`
//!    over `max(timestamp)`) or a heartbeat (`< 1`, `<= 0` or `== 0` on a count, distinct count or
//!    rate) is E, and a condition over the deprecated-model set is H; any other threshold is A.
//!    Template monitors are A by template (`deprecated_model_usage` is H).
//! 3. How many groups. Two or more groups firing at once make an A alert B.
//!
//! Severity is a label only: an `info` alert is its family's card with a blue bar.
//!
//! A function here returns `None` where Python raises, and where this crate can't tell what Python
//! answers (a text Struct QL's parser gives no answer for).

use std::fmt;

use struct_ql::contract::{Detect, Leaf, Monitor};
use struct_ql::json::Json;
use struct_ql::parse::{FilterNode, FormulaNode};
use struct_ql::parser::{ParseFailure, Parser};

use crate::py;
use crate::shared::{self, MonitorSource};

/// The reducers that count, so a threshold under one on them reads as a heartbeat.
const COUNTING: [&str; 4] = ["count", "count_distinct", "countdistinct", "rate"];

/// The words for an A alert of each template, by template id; another template's are `plain`.
const TEMPLATE_DETAIL: [(&str, &str); 5] = [
    ("llm_error_rate", "ratio"),
    ("tool_error_rate", "ratio"),
    ("llm_latency", "percentile"),
    ("token_usage", "plain"),
    ("conversation_turns", "per entity"),
];

/// The key and the named set a condition over deprecated models filters on.
const MODEL_KEY: &str = "gen_ai.request.model";
const DEPRECATED_MODELS: &str = "deprecated_models";

/// A family of alerts: the card an alert gets and the words it is told in.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Family {
    /// `A` to `I`, or `?` for a monitor whose source this doesn't know.
    pub letter: String,
    /// What within the family, such as `threshold`, `heartbeat` or `breadth`.
    pub detail: String,
    /// Whether the family's standard card exists; without one, the alert keeps its plain message.
    pub card: bool,
}

impl Family {
    pub fn new(letter: &str, detail: &str, card: bool) -> Family {
        Family {
            letter: letter.to_string(),
            detail: detail.to_string(),
            card,
        }
    }
}

/// `A · threshold`.
impl fmt::Display for Family {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} \u{b7} {}", self.letter, self.detail)
    }
}

/// What classification reads of a firing.
#[derive(Clone, Debug, PartialEq)]
pub struct FiringState {
    /// `firing`, `resolved`, `unhealthy`, `expired` and the like.
    pub state: String,
    /// What the evaluator recorded of it: `unhealthy`, `expired_reason`, `no_data_alert`,
    /// `floor_silence`, `each_new_row` and the rest. Any JSON, as stored.
    pub evaluation_details: Json,
}

/// An A family: its card exists.
fn a(detail: &str) -> Family {
    Family::new("A", detail, true)
}

/// An E family with its card.
fn e(detail: &str) -> Family {
    Family::new("E", detail, true)
}

/// `value or {}`: a value Python reads as false stands for an empty object.
fn or_empty(value: &Json) -> Json {
    if value.truthy() {
        value.clone()
    } else {
        Json::Object(Vec::new())
    }
}

/// The family of one firing's alert. `firing_groups` is how many of the monitor's groups are
/// firing now, this one included (1 when the caller doesn't count them); `event` is the firing's
/// event when the caller already knows it: `breach` reads the definition without looking at the
/// firing, and any other event that names no family reads the definition too. Without an event,
/// the firing's state and details give it. `None` for details that are neither an object nor
/// empty where they are read, where Python raises.
pub fn classify(
    monitor: &MonitorSource,
    firing: &FiringState,
    firing_groups: i64,
    event: Option<&str>,
    parser: &dyn Parser,
) -> Option<Family> {
    let details = or_empty(&firing.evaluation_details);
    // `details.get(key)`, true when Python reads its value as true.
    let get = |key: &str| -> Option<bool> {
        details.as_object()?;
        Some(details.get(key).is_some_and(Json::truthy))
    };
    let event = match event {
        Some("breach") => None,
        Some(event) => Some(event),
        None => {
            if get("unhealthy")? || firing.state == "unhealthy" {
                Some("unhealthy")
            } else if firing.state == "expired" || get("expired_reason")? {
                Some("expired")
            } else if get("no_data_alert")? {
                Some("no_data")
            } else if get("each_new_row")? {
                Some("each_new_row")
            } else {
                None
            }
        }
    };
    match event {
        Some("unhealthy") => return Some(Family::new("I", "can't check", false)),
        Some("expired") => return Some(Family::new("E", "a group stopped reporting", false)),
        Some("no_data") => {
            return Some(e(if get("floor_silence")? {
                "every group went quiet"
            } else {
                "no data"
            }))
        }
        Some("each_new_row") => return Some(Family::new("F", "each new row", true)),
        _ => {}
    }
    let family = definition_family(monitor, parser)?;
    if family.letter == "A" && firing_groups >= 2 {
        return Some(Family::new("B", "several groups", true));
    }
    Some(family)
}

/// The family the monitor's definition gives, before the event and the group count: H for a
/// `deprecated_model_usage` template or a condition over the deprecated-model set, A by template
/// for another template, `?` for a source that is neither, I for a condition that doesn't decode,
/// then the document's mode and detect. `None` for a template whose source is neither an object
/// nor empty, where Python raises.
pub fn definition_family(monitor: &MonitorSource, parser: &dyn Parser) -> Option<Family> {
    if fires_on_deprecated_models(monitor, parser)? {
        return Some(Family::new("H", "deprecated models", true));
    }
    let config = or_empty(&monitor.source_config);
    if monitor.source_type == "template" {
        // `str(config.get("template_id") or "")`: only text can name a template.
        let template = match config.get("template_id") {
            Some(Json::Str(id)) => id.as_str(),
            _ => "",
        };
        let detail = TEMPLATE_DETAIL
            .iter()
            .find(|(id, _)| *id == template)
            .map_or("plain", |(_, detail)| detail);
        return Some(a(&format!("template {detail}")));
    }
    if monitor.source_type != "condition" {
        return Some(Family::new(
            "?",
            &format!("source {}", monitor.source_type),
            false,
        ));
    }
    let Some(doc) = shared::decode(&config, parser)? else {
        return Some(Family::new("I", "can't decode", false));
    };
    if doc.mode == "each_new_row" {
        return Some(Family::new("F", "each new row", true));
    }
    let leaf = match &doc.detect {
        Detect::Compound(compound) => {
            return Some(Family::new("G", compound.kind.as_str(), true));
        }
        Detect::Composite { .. } => return Some(Family::new("G", "composite", false)),
        Detect::Threshold(leaf) => Leaf::Threshold(leaf.clone()),
        Detect::Anomaly(leaf) => Leaf::Anomaly(leaf.clone()),
        Detect::Forecast(leaf) => Leaf::Forecast(leaf.clone()),
        Detect::Outlier(leaf) => Leaf::Outlier(leaf.clone()),
    };
    leaf_family(&doc, &leaf, parser)
}

/// The family of one leaf of `doc`: its detect, or a condition of its `all` or `any`. An anomaly
/// is C with its card and an outlier C without one; a forecast is D; a threshold is B with
/// `minShareOfGroups`, E on an age (a formula `now() - X` where `X` aggregates `max(timestamp)`)
/// or on a heartbeat (`< 1` or less, `<= 0` or less, or `== 0` on a query that counts), and A
/// otherwise. `doc` need not have passed the text checks: a formula that doesn't parse is no age.
/// `None` where the parser gives no answer for a formula.
pub fn leaf_family(doc: &Monitor, leaf: &Leaf, parser: &dyn Parser) -> Option<Family> {
    let threshold = match leaf {
        Leaf::Anomaly(_) => return Some(Family::new("C", "anomaly", true)),
        Leaf::Outlier(_) => return Some(Family::new("C", "outlier", false)),
        Leaf::Forecast(_) => return Some(Family::new("D", "forecast", true)),
        Leaf::Threshold(threshold) => threshold,
    };
    if threshold.min_share_of_groups.is_some() {
        return Some(Family::new("B", "breadth", true));
    }
    let aged = match doc
        .formulas
        .iter()
        .find(|formula| formula.name == threshold.on)
    {
        Some(formula) => aged_query(&formula.expression, parser)?,
        None => None,
    };
    let aged = aged.and_then(|name| doc.queries.iter().find(|query| query.name == name));
    if let Some(query) = aged {
        let aggregation = query.aggregation.as_deref().unwrap_or("").replace(' ', "");
        if py::lower(&aggregation) == "max(timestamp)" {
            return Some(e("freshness"));
        }
    }
    let counting = doc
        .queries
        .iter()
        .find(|query| query.name == threshold.on)
        .is_some_and(|query| match &query.metric {
            None => {
                query.per_entity.is_none()
                    && COUNTING.contains(&reducer(query.aggregation.as_deref()).as_str())
            }
            Some(metric) => metric
                .time
                .is_some_and(|time| matches!(time.as_str(), "count" | "rate")),
        });
    let value = threshold.value;
    let quiet = match threshold.op.as_str() {
        "<" => value <= 1.0,
        "<=" => value <= 0.0,
        "==" => value == 0.0,
        _ => false,
    };
    Some(if counting && quiet {
        e("heartbeat")
    } else {
        a("threshold")
    })
}

/// `X` for a formula `now() - X`, `Some(None)` for another formula and one that doesn't parse.
fn aged_query(expression: &str, parser: &dyn Parser) -> Option<Option<String>> {
    match parser.formula(expression) {
        Ok(FormulaNode::BinOp { op, left, right }) => Some(match (left.as_ref(), right.as_ref()) {
            (FormulaNode::Call { name, .. }, FormulaNode::Ref(query))
                if op == "-" && name == "now" =>
            {
                Some(query.clone())
            }
            _ => None,
        }),
        Ok(_) | Err(ParseFailure::Syntax(_)) => Some(None),
        Err(ParseFailure::Unavailable) => None,
    }
}

/// The reducer an aggregation starts with (`count` for `count()`, and for none), lower-cased.
fn reducer(aggregation: Option<&str>) -> String {
    let text = aggregation
        .filter(|text| !text.is_empty())
        .unwrap_or("count()");
    py::lower(py::strip(text.split('(').next().unwrap_or("")))
}

/// A `deprecated_model_usage` template, or a condition over the deprecated-model set. `None` for a
/// template whose source is neither an object nor empty, where Python raises.
fn fires_on_deprecated_models(monitor: &MonitorSource, parser: &dyn Parser) -> Option<bool> {
    let config = or_empty(&monitor.source_config);
    match monitor.source_type.as_str() {
        "template" => {
            config.as_object()?;
            Some(
                matches!(config.get("template_id"), Some(Json::Str(id)) if id == "deprecated_model_usage"),
            )
        }
        "condition" => reads_named_set(&config, MODEL_KEY, DEPRECATED_MODELS, parser),
        _ => Some(false),
    }
}

/// Whether a stored condition filters `key IN catalog(name)` in any query, with `attributes.` in
/// front of the key or not, under an even number of `NOT`s. A source that doesn't decode reads
/// false.
fn reads_named_set(
    source_config: &Json,
    key: &str,
    name: &str,
    parser: &dyn Parser,
) -> Option<bool> {
    let Some(document) = shared::decode(source_config, parser)? else {
        return Some(false);
    };
    for query in &document.queries {
        let Some(filter) = query.filter.as_deref().filter(|text| !text.is_empty()) else {
            continue;
        };
        if keeps(&parser.filter(filter).ok()?, false, key, name) {
            return Some(true);
        }
    }
    Some(false)
}

/// Whether `node` holds `key IN catalog(name)` negated as `negated` says, through `AND`, `OR` and
/// `NOT`.
fn keeps(node: &FilterNode, negated: bool, key: &str, name: &str) -> bool {
    match node {
        FilterNode::And(items) | FilterNode::Or(items) => {
            items.iter().any(|item| keeps(item, negated, key, name))
        }
        FilterNode::Not(item) => keeps(item, !negated, key, name),
        FilterNode::InCatalog {
            key: node_key,
            name: node_name,
            negated: node_negated,
        } => {
            node_name == name
                && node_key.strip_prefix("attributes.").unwrap_or(node_key) == key
                && *node_negated == negated
        }
        _ => false,
    }
}
