//! The published JSON Schema of `struct.dashboard/v1`, made of the definitions the check applies.
//! `schema_text.json` holds only what the check has no use for: the descriptions, the defaults and
//! the guide under the `x-` keys. A text is found by where it goes: `Section.title`,
//! `Section.layout[]` for a list's items, `Panel.height|1` for the second branch of an `anyOf` and
//! `Dashboard.panels#` for a map's ids. `Panel` stands for every type without a text of its own.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use serde_json::{json, Map, Value};
use struct_ql::rollups::{rollup_aggregations, rollups};

use super::*;

const TEXT: &str = include_str!("schema_text.json");

/// The schema, whole.
pub fn published() -> &'static Value {
    static SCHEMA: OnceLock<Value> = OnceLock::new();
    SCHEMA.get_or_init(|| build().0)
}

/// The schema, and the places whose text was looked up.
fn build() -> (Value, BTreeSet<String>) {
    let mut builder = Builder {
        text: serde_json::from_str(TEXT).expect("schema_text.json is valid JSON"),
        definitions: Map::new(),
        places: BTreeSet::new(),
    };
    let mut schema = builder.definition(&DASHBOARD);
    schema["$schema"] = json!("https://json-schema.org/draft/2020-12/schema");
    schema["$id"] = json!("https://struct.ai/schemas/dashboard/v1.json");
    schema["title"] = json!("Struct Dashboard v1");
    schema["$defs"] = Value::Object(builder.definitions);
    schema["x-format"] = json!(FORMAT_V1);
    merge(&mut schema, &builder.text["guide"]);
    for (name, signal) in [("traces", Signal::Traces), ("logs", Signal::Logs)] {
        let kept = rollup_aggregations(signal, &rollups()).unwrap_or_default();
        let mut fields: Vec<String> = Vec::new();
        let specs = rollups().into_iter().filter(|spec| spec.signal == signal);
        for field in specs.flat_map(|spec| spec.dimensions) {
            if !fields.contains(&field) {
                fields.push(field);
            }
        }
        schema["x-rollups"]["aggregations"][name] = json!(kept);
        schema["x-rollups"]["fields"][name] = json!(fields);
    }
    for (key, limits) in repeated_limits(&schema) {
        merge(&mut schema[key], &limits);
    }
    (schema, builder.places)
}

/// The limits the guide repeats from `schema`'s own definitions.
fn repeated_limits(schema: &Value) -> [(&'static str, Value); 2] {
    let document = |field: &str| &schema["properties"][field];
    let field = |def: &str, field: &str| &schema["$defs"][def]["properties"][field];
    let (rows, stack) = (document("layout"), field("LayoutStack", "stack"));
    let height = &field("BarsPanel", "height")["anyOf"][1];
    let limits = json!({
        "max_panels": MAX_PANELS,
        "max_queries": MAX_QUERIES,
        "chart_max_series": field("ChartPanel", "max_series")["maximum"],
        "table_snapshot_max_rows": field("TablePanel", "max_rows")["maximum"],
    });
    let layout = json!({
        "row_max_cells": rows["items"]["maxItems"],
        "layout_max_rows": rows["maxItems"],
        "max_sections": document("sections")["maxItems"],
        "max_tabs": document("tabs")["maxItems"],
        "tab_title_max_chars": field("Tab", "title")["maxLength"],
        "stack_min_panels": stack["minItems"],
        "stack_max_panels": stack["maxItems"],
        "repeat_max_copies": field("SectionRepeat", "max")["maximum"],
        "height_min_units": height["minimum"],
        "height_max_units": height["maximum"],
    });
    [("x-limits", limits), ("x-layout", layout)]
}

fn merge(node: &mut Value, more: &Value) {
    for (key, value) in more.as_object().into_iter().flatten() {
        node[key] = value.clone();
    }
}

/// A node of type `kind` with its least and most, each absent where the check has none.
fn limited(kind: &str, least: (&str, Option<i64>), most: (&str, Option<i64>)) -> Value {
    let mut node = json!({"type": kind});
    for (key, limit) in [least, most] {
        if let Some(limit) = limit {
            node[key] = json!(limit);
        }
    }
    node
}

fn at_least(min: usize) -> Option<i64> {
    (min > 0).then_some(min as i64)
}

/// A field's title: its words, each with a capital and no other (`traceId` is `Traceid`).
fn title(field: &str) -> String {
    let words: Vec<String> = field
        .split('_')
        .map(|word| word[..1].to_uppercase() + &word[1..].to_lowercase())
        .collect();
    words.join(" ")
}

struct Builder {
    text: Value,
    /// The definitions met so far, by name.
    definitions: Map<String, Value>,
    /// Every place [`Self::describe`] was asked about.
    places: BTreeSet<String>,
}

impl Builder {
    /// Adds what the text says of `at`: its description, its default and other keywords.
    fn describe(&mut self, at: &str, node: &mut Value) {
        self.places.insert(at.into());
        for (key, kind) in [("description", "descriptions"), ("default", "defaults")] {
            if let Some(text) = self.text[kind].get(at) {
                node[key] = text.clone();
            }
        }
        merge(node, &self.text["keywords"][at]);
    }

    fn definition(&mut self, def: &Def) -> Value {
        let mut properties = Map::new();
        for (index, (name, schema)) in def.shared.iter().chain(def.fields).enumerate() {
            let own = format!("{}.{name}", def.name);
            let shared = index < def.shared.len() && self.text["descriptions"].get(&own).is_none();
            let at = if shared { format!("Panel.{name}") } else { own };
            let mut node = self.node(&at, schema);
            if !matches!(schema, Schema::Object(_)) {
                node["title"] = json!(title(name));
            }
            if def.name == DASHBOARD.name && READONLY_HEADER_KEYS.contains(name) {
                node["readOnly"] = json!(true);
            }
            properties.insert((*name).into(), node);
        }
        let mut node = json!({"title": def.name, "type": "object", "properties": properties,
            "additionalProperties": false});
        if !def.required.is_empty() {
            node["required"] = json!(def.required);
        }
        if !def.one_of.is_empty() {
            let each = def.one_of.iter().map(|(has, lacks)| {
                let lacks: Vec<Value> = lacks.iter().map(|f| json!({"required": [f]})).collect();
                let not = match lacks.as_slice() {
                    [one] => one.clone(),
                    _ => json!({"anyOf": lacks}),
                };
                json!({"required": [has], "not": not})
            });
            node["oneOf"] = each.collect();
        }
        if let Some(panel) = PANEL_TYPES.iter().find(|tag| tag.def.name == def.name) {
            let accepted = &self.text["guide"]["x-panel-accepted-results"][panel.name];
            node["x-accepted-results"] = accepted.clone();
        }
        self.describe(def.name, &mut node);
        node
    }

    /// A reference to `def`, which it adds to the definitions.
    fn reference(&mut self, def: &Def) -> Value {
        if !self.definitions.contains_key(def.name) {
            let node = self.definition(def);
            self.definitions.insert(def.name.into(), node);
        }
        json!({"$ref": format!("#/$defs/{}", def.name)})
    }

    fn node(&mut self, at: &str, schema: &Schema) -> Value {
        let mut node = match schema {
            Schema::Constant(text) => json!({"type": "string", "const": text}),
            Schema::Choice(choices) => json!({"type": "string", "enum": choices}),
            Schema::Text { min, max } => limited(
                "string",
                ("minLength", at_least(*min)),
                ("maxLength", max.map(|max| max as i64)),
            ),
            Schema::Patterned(pattern) if pattern.one_line => {
                json!({"type": "string", "pattern": pattern.text, "not": {"pattern": "\n"}})
            }
            Schema::Patterned(pattern) => json!({"type": "string", "pattern": pattern.text}),
            Schema::Whole { min, max } => limited("integer", ("minimum", *min), ("maximum", *max)),
            Schema::Number => json!({"type": "number"}),
            Schema::Boolean => json!({"type": "boolean"}),
            Schema::List { item, min, max } => {
                let (least, most) = (at_least(*min), max.map(|max| max as i64));
                let mut node = limited("array", ("minItems", least), ("maxItems", most));
                node["items"] = self.node(&format!("{at}[]"), item);
                node
            }
            Schema::Object(def) => self.reference(def),
            Schema::Map(value) => {
                let value = self.node(&format!("{at}.*"), value);
                json!({"type": "object", "additionalProperties": value})
            }
            Schema::Keyed(keyed) => {
                let (least, most) = (at_least(keyed.min), Some(keyed.max as i64));
                let mut node = limited("object", ("minProperties", least), ("maxProperties", most));
                let entry = self.node(&format!("{at}.*"), &keyed.entry);
                node["patternProperties"] = json!({keyed.pattern.text: entry});
                node["propertyNames"] = json!({"not": {"pattern": "\n"}});
                self.describe(&format!("{at}#"), &mut node["propertyNames"]);
                node["additionalProperties"] = json!(false);
                node
            }
            Schema::AnyOf { branches, .. } => {
                let each = branches.iter().enumerate();
                let each = each.map(|(index, branch)| self.node(&format!("{at}|{index}"), branch));
                json!({"anyOf": each.collect::<Value>()})
            }
            Schema::Tagged { key, tags } => {
                let each: BTreeMap<&str, Value> = tags
                    .iter()
                    .map(|tag| (tag.name, self.reference(&tag.def)))
                    .collect();
                let mapping: BTreeMap<_, _> = each.iter().map(|(k, v)| (k, &v["$ref"])).collect();
                json!({"oneOf": each.values().collect::<Vec<_>>(),
                    "discriminator": {"propertyName": key, "mapping": mapping}})
            }
        };
        self.describe(at, &mut node);
        node
    }
}

/// These hold `schema_text.json` to the definitions, to the rest of the check and to the rollups.
#[cfg(test)]
mod tests {
    use serde_json::{json, Value};
    use struct_ql::rollups::{ROLLUP_EXCEPTIONS, ROLLUP_TIME_GAPS};

    use super::*;

    /// Whether a definition's fields go by the names the query language gives them, with no text.
    fn undescribed(name: &str) -> bool {
        matches!(
            name,
            "Formula" | "MetricAggregation" | "OrderBy" | "PerEntity" | "TraceOperator"
        )
    }

    #[test]
    fn every_field_is_described_and_every_text_is_used() {
        let (schema, places) = build();
        let mut definitions = schema["$defs"].as_object().unwrap().clone();
        definitions.insert("Dashboard".into(), schema.clone());
        definitions.retain(|name, _| !undescribed(name));
        for (name, definition) in &definitions {
            assert!(definition["description"].is_string(), "{name}");
            for (field, node) in definition["properties"].as_object().unwrap() {
                assert!(node["description"].is_string(), "{name}.{field}");
            }
        }
        let text: Value = serde_json::from_str(TEXT).unwrap();
        for kind in ["descriptions", "defaults", "keywords"] {
            for at in text[kind].as_object().unwrap().keys() {
                assert!(places.contains(at), "{kind}: {at}");
            }
        }
    }

    #[test]
    fn the_texts_promise_only_what_a_save_and_the_viewer_do() {
        let schema = published();
        let elsewhere = STORED_ELSEWHERE.map(|(field, _)| field);
        for field in elsewhere.into_iter().chain(READONLY_HEADER_KEYS) {
            let node = &schema["properties"][field];
            let said = node["description"].as_str().unwrap();
            assert!(said.starts_with("Ignored in the"), "{field}: {said}");
            assert_eq!(node["default"], Value::Null, "{field}");
        }
        for (panel, example) in [("BarsPanel", "bars"), ("ChartPanel", "chart")] {
            let limit = &schema["$defs"][panel]["properties"]["max_series"];
            let said = limit["description"].as_str().unwrap();
            assert!(said.starts_with("Most named") && said.contains("only when"));
            let query = &schema["x-rollups"]["examples"][example]["queries"][0];
            assert!(query["aggregation"] == "count()" || query["limit"] == limit["default"]);
        }
        let built_in = schema["x-v1-drilldowns"]["built_in"].as_array().unwrap();
        let actions: Vec<_> = built_in.iter().map(|one| &one["action"]).collect();
        assert_eq!(actions, ["open_in_explore", "open_point_in_explore"]);
    }

    #[test]
    fn a_definition_is_published_as_the_check_applies_it() {
        let schema = published();
        let (properties, definitions) = (&schema["properties"], &schema["$defs"]);
        let heatmap = &definitions["HeatmapPanel"]["properties"];
        let panel = &properties["panels"]["patternProperties"][PANEL_ID.text];
        for (published, applied) in [
            (&schema["required"], json!(DASHBOARD.required)),
            (&schema["additionalProperties"], json!(false)),
            (&schema["oneOf"][0]["required"], json!(["layout"])),
            (
                &schema["oneOf"][0]["not"]["anyOf"][1],
                json!({"required": ["tabs"]}),
            ),
            (
                &definitions["HistogramMarker"]["oneOf"][0]["not"],
                json!({"required": ["value"]}),
            ),
            (&properties["format"]["const"], json!(FORMAT_V1)),
            (&properties["version"]["readOnly"], json!(true)),
            (&properties["id"]["pattern"], json!(SLUG.text)),
            (&properties["id"]["not"]["pattern"], json!("\n")),
            (
                &definitions["MetricAggregation"]["properties"]["space"]["not"],
                Value::Null,
            ),
            (&properties["panels"]["minProperties"], json!(1)),
            (&properties["panels"]["maxProperties"], json!(MAX_PANELS)),
            (&properties["queries"]["minProperties"], Value::Null),
            (&heatmap["role"]["enum"], json!(["ok", "error"])),
            (&heatmap["height"]["default"], json!("m")),
            (&heatmap["height"]["anyOf"][1]["maximum"], json!(30)),
            (&panel["discriminator"]["propertyName"], json!("type")),
            (
                &panel["discriminator"]["mapping"]["trace.waterfall"],
                json!("#/$defs/TraceWaterfallPanel"),
            ),
        ] {
            assert_eq!(published, &applied);
        }
        assert_eq!(panel["oneOf"].as_array().unwrap().len(), PANEL_TYPES.len());
    }

    #[test]
    fn every_limit_the_guide_gives_is_a_number() {
        for guide in ["x-limits", "x-layout"] {
            for (name, limit) in published()[guide].as_object().unwrap() {
                assert!(limit.is_u64() || name == "height_presets", "{name}");
            }
        }
    }

    /// Each result a panel type is said to accept is one the check lets it read, and no other.
    #[test]
    fn a_panel_type_accepts_the_results_the_check_lets_it_read() {
        let schema = published();
        let accepts = |needs: &[Needs], result: &str| {
            let select = r#""queries": [{"name": "a", "signal": "logs", "groupBy": ["service.name"],
                "select": ["timestamp", "body"]}]"#;
            ["", r#""step": "5m","#].iter().any(|step| {
                let query = format!(r#"{{"result": "{result}", {step} {select}}}"#);
                let query = Json::parse(&query).unwrap();
                needs
                    .iter()
                    .any(|needs| needs.unmet("p", "q", &query).is_none())
            })
        };
        for (panel, needs) in [
            ("stat", vec![Needs::Stat]),
            ("chart", vec![Needs::Series("line"), Needs::Events]),
            ("bars", vec![Needs::Bars]),
            ("table", vec![Needs::Table]),
            ("heatmap", vec![Needs::Heatmap]),
            ("histogram", vec![Needs::Histogram]),
            ("trace.waterfall", vec![Needs::Trace("trace.waterfall")]),
            ("trace.flamegraph", vec![Needs::Trace("trace.flamegraph")]),
            ("fields", vec![Needs::Fields]),
            ("status", vec![]),
            ("slo", vec![]),
        ] {
            let read: BTreeSet<&str> = RESULTS.into_iter().filter(|r| accepts(&needs, r)).collect();
            let said = schema["x-panel-accepted-results"][panel]
                .as_array()
                .unwrap();
            let said: BTreeSet<&str> = said.iter().filter_map(Value::as_str).collect();
            assert_eq!(said, read, "{panel}");
        }
    }

    #[test]
    fn the_guide_names_what_still_reads_raw_rows() {
        let schema = published();
        let guide = &schema["x-rollups"];
        let note = guide["note"].as_str().unwrap();
        assert!(note.contains(ROLLUP_TIME_GAPS));
        for (_, exceptions) in ROLLUP_EXCEPTIONS {
            for exception in exceptions {
                assert!(note.contains(exception), "{exception}");
            }
        }
        assert_eq!(guide["aggregations"]["logs"], json!(["count()", "rate()"]));
        assert_eq!(guide["fields"]["traces"][0], "service.name");
    }

    /// The descriptions go to every caller.
    #[test]
    fn the_published_schema_names_no_tracker_issue() {
        let issue = |word: &str| {
            word.split_once('-').is_some_and(|(team, number)| {
                team.len() >= 2
                    && team.bytes().all(|b| b.is_ascii_uppercase())
                    && !matches!(team, "ISO" | "UTF")
                    && number.bytes().next().is_some_and(|b| b.is_ascii_digit())
            })
        };
        let found: Vec<&str> = TEXT
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .filter(|word| issue(word))
            .collect();
        assert_eq!(found, Vec::<&str>::new());
    }
}
