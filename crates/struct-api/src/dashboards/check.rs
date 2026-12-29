use std::collections::{HashMap, HashSet};

use struct_ql::contract::{QueryDoc, ResultKind, Signal};
use struct_ql::dashboards::variables::{
    expand_default_filter, position_problem, DefaultForm, Selection, MAX_FILTER_CHARS,
};
use struct_ql::errors::Fail;
use struct_ql::evaluate::check_query_document;
use struct_ql::fields::{resolve as resolve_field, resolve_known, FieldKind};
use struct_ql::json::Json;
use struct_ql::model_errors::query_document_issues;
use struct_ql::monitor_conditions::issue;
use struct_ql::parse::{filter_variables, guard, VariablePosition};
use struct_ql::pyfmt::strip;
use struct_ql::scope::ReadScope;
use struct_ql::validate::{validate_condition, Catalog, Document};
use struct_ql::{ParseFailure, TextParser};

use super::model::Issue;
use super::probe::{default_selections, query_group_by};
use crate::casefold::casefold;
use crate::python_printable::isprintable;
use crate::store::dashboards::FORMAT_V1;

pub mod schema;

/// What the storage keeps of a document that passed.
#[derive(Debug, Clone, PartialEq)]
pub struct Checked {
    /// The document's `id`: the slug, fixed when the dashboard is created.
    pub id: Option<String>,
    pub title: String,
    pub folder: Option<String>,
    /// Each panel's id and document, in the document's order.
    pub panels: Vec<(String, Json)>,
    /// The header's warnings, then the variables', then the references'.
    pub warnings: Vec<Issue>,
}

const READONLY_HEADER_KEYS: [&str; 3] = ["version", "saved_at", "link"];
const STORED_ELSEWHERE: [(&str, &str); 3] = [
    (
        "owner",
        "Struct records the dashboard's owner when it is created",
    ),
    ("author", "Struct records who saved each version"),
    ("visibility", "Change visibility with the visibility route"),
];
/// What every id in the queries and panels matches besides its own pattern: one line.
const ONE_LINE_PATTERN: &str = "^[^\\n]*$";
const MAX_PANELS: usize = 30;
const MAX_QUERIES: usize = 30;
/// How deep a document may nest; the document itself is level 1.
const MAX_NESTING_DEPTH: usize = 32;
const TOO_DEEP: &str = "dashboard document is nested more than 32 levels deep";
const NOT_FINITE: &str = "Input should be a finite number";
const NOT_A_STRING: &str = "Input should be a valid string";
const NOT_A_DICTIONARY: &str = "Input should be a valid dictionary";
const MODEL_INT_LIMIT: f64 = 9_223_372_036_854_775_808.0;
const TOO_LARGE: &str = "Unable to parse input string as an integer, exceeded maximum size";
/// Keys that style instead of structuring, refused on the document, a panel and a layer.
const STYLING_KEYS: [&str; 13] = [
    "background",
    "color",
    "colors",
    "colour",
    "colours",
    "fill",
    "font",
    "fontFamily",
    "fontSize",
    "fontWeight",
    "palette",
    "stroke",
    "theme",
];
const QUERY_VERSIONS: [&str; 2] = ["struct-condition/0", "struct-condition/1"];
const RESULTS: [&str; 7] = [
    "scalar",
    "time_series",
    "table",
    "raw",
    "trace",
    "distribution",
    "fields",
];
const DERIVED: &str = "Derived fields ('derived') aren't supported in dashboard queries yet. Remove 'derived' and group by a stored field, or run the document with query_struct_telemetry.";
/// The roles a layer's `roles`, an event layer, a rule, a marker and a stat threshold take.
const ROLES: [&str; 11] = [
    "primary",
    "secondary",
    "tertiary",
    "other",
    "baseline",
    "threshold",
    "error",
    "warning",
    "critical",
    "ok",
    "event",
];
/// The roles a line, an area or a bar takes.
const SERIES_ROLES: [&str; 12] = [
    "primary",
    "secondary",
    "tertiary",
    "other",
    "baseline",
    "threshold",
    "error",
    "warning",
    "critical",
    "ok",
    "event",
    "series",
];
const PICKS: [&str; 3] = ["slowest", "latest", "first"];
const UNITS: [&str; 16] = [
    "%",
    "1",
    "ns",
    "us",
    "ms",
    "s",
    "min",
    "h",
    "By",
    "KiBy",
    "MiBy",
    "GiBy",
    "{count}",
    "{count}/s",
    "{count}/min",
    "USD",
];

/// A string pattern of the published schema: its text, what it matches, and whether the schema
/// also holds the string to one line (`"not": {"pattern": "\n"}`, a rule worded as the pattern).
struct Pattern {
    text: &'static str,
    matches: fn(&str) -> bool,
    one_line: bool,
}

const SLUG: Pattern = Pattern {
    text: "^[a-z0-9][a-z0-9_-]{0,63}$",
    matches: is_slug,
    one_line: true,
};
const PANEL_ID: Pattern = Pattern {
    text: "^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$",
    matches: is_panel_id,
    one_line: true,
};
const QUERY_ID: Pattern = Pattern {
    text: "^[A-Za-z][A-Za-z0-9_-]{0,63}$",
    matches: is_query_id,
    one_line: true,
};
/// A variable's, a sub-query's, a formula's and a trace operator's name, and a query's output.
const NAME: Pattern = Pattern {
    text: "^[A-Za-z][A-Za-z0-9_]{0,31}$",
    matches: is_name,
    one_line: true,
};
/// A row cell: a panel id, then a positive share after a colon.
const CELL: Pattern = Pattern {
    text: "^[A-Za-z0-9][A-Za-z0-9_-]{0,63}(?::[1-9][0-9]*)?$",
    matches: is_layout_cell,
    one_line: true,
};
/// A whole number of seconds, minutes, hours, days or weeks, at most a leap year.
const DURATION: Pattern = Pattern {
    text: "^(?:(?:[1-9]|[1-9][0-9]{1,6}|[12][0-9]{7}|30[0-9]{6}|31[0-5][0-9]{5}|316[01][0-9]{4}|3162[01][0-9]{3}|31622[0-3][0-9]{2}|31622400)s|(?:[1-9]|[1-9][0-9]{1,4}|[1-4][0-9]{5}|5[01][0-9]{4}|52[0-6][0-9]{3}|5270[0-3][0-9]|527040)m|(?:[1-9]|[1-9][0-9]{1,2}|[1-7][0-9]{3}|8[0-6][0-9]{2}|87[0-7][0-9]|878[0-4])h|(?:[1-9]|[1-9][0-9]|[12][0-9]{2}|3[0-5][0-9]|36[0-6])d|(?:[1-9]|[1-4][0-9]|5[0-2])w)$",
    matches: is_duration,
    one_line: true,
};
/// An ISO-8601 timestamp to the minute or finer, with its offset.
const TIMESTAMP: Pattern = Pattern {
    text: "^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}(?::[0-9]{2}(?:\\.[0-9]{1,9})?)?(?:Z|[+-][0-9]{2}:[0-9]{2})$",
    matches: is_timestamp,
    one_line: true,
};
/// A metric's aggregation across series: a sum, an average, a minimum, a maximum or a percentile.
const SPACE: Pattern = Pattern {
    text: "^(?:sum|avg|min|max|p(?:[1-9][0-9]?(?:\\.[0-9]?[1-9])?|0\\.[0-9]?[1-9]))$(?!\\n)",
    matches: is_space,
    one_line: false,
};

enum Schema {
    /// The string given (`const`, then `type`).
    Constant(&'static str),
    /// One of the strings given (`enum`, then `type`).
    Choice(&'static [&'static str]),
    /// A string of `min` to `max` characters (`maxLength`, `minLength`, then `type`).
    Text {
        min: usize,
        max: Option<usize>,
    },
    /// A string the pattern matches (`pattern`, `type`, then its line-break rule).
    Patterned(&'static Pattern),
    /// A whole number from `min` to `max` (`maximum`, `minimum`, then `type`).
    Whole {
        min: Option<i64>,
        max: Option<i64>,
    },
    Number,
    Boolean,
    /// A list of `min` to `max` items of the schema given (`items`, `maxItems`, `minItems`, then
    /// `type`).
    List {
        item: &'static Schema,
        min: usize,
        max: Option<usize>,
    },
    /// An object of the definition given.
    Object(&'static Def),
    /// An object of any keys, each value of the schema given (`additionalProperties`, then `type`).
    Map(&'static Schema),
    /// The queries or the panels.
    Keyed(&'static Keyed),
    /// A value of any of the branches (`anyOf`).
    AnyOf {
        branches: &'static [Schema],
        pick: Pick,
    },
    /// An object of the definition its `key` names (a discriminated `oneOf`).
    Tagged {
        key: &'static str,
        tags: &'static [Tag],
    },
}

/// An object definition of the published schema (`additionalProperties`, `oneOf`, `properties`,
/// `required`, then `type`).
struct Def {
    /// Its name in the published schema.
    name: &'static str,
    /// The fields every panel has, then the definition's own, in the schema's order, each with its
    /// value's schema.
    shared: &'static [(&'static str, Schema)],
    fields: &'static [(&'static str, Schema)],
    required: &'static [&'static str],
    /// Its `oneOf`, if it has one: exactly one of these branches, each a field the object has and
    /// the fields it then doesn't.
    one_of: &'static [(&'static str, &'static [&'static str])],
    explained: Option<(&'static str, &'static str)>,
}

impl Def {
    const fn new(
        name: &'static str,
        fields: &'static [(&'static str, Schema)],
        required: &'static [&'static str],
    ) -> Def {
        Def {
            name,
            shared: &[],
            fields,
            required,
            one_of: &[],
            explained: None,
        }
    }

    /// A panel type's: the fields every panel has, then its own.
    const fn panel(
        name: &'static str,
        fields: &'static [(&'static str, Schema)],
        required: &'static [&'static str],
    ) -> Def {
        Def {
            shared: &PANEL_FIELDS,
            ..Def::new(name, fields, required)
        }
    }
}

/// A map of ids to entries: ids out of `pattern` (`additionalProperties`), its size (`maxProperties`,
/// `minProperties`), each entry with an id in the pattern (`patternProperties`), ids that aren't one
/// line (`propertyNames`), then `type`.
struct Keyed {
    pattern: &'static Pattern,
    min: usize,
    max: usize,
    entry: Schema,
}

#[derive(Clone, Copy)]
enum Pick {
    /// A panel's height: a number's are the units', anything else's the preset's.
    Number,
    /// A row cell: an object's are the stack's, anything else's the panel id's.
    Object,
    /// A time range: an object with `range` and neither `from` nor `to` is relative, one with
    /// `from` or `to` and no `range` absolute; anything else is reported as the value.
    TimeKeys,
    /// None: the value itself is reported.
    Value,
}

impl Pick {
    fn branch(self, value: &Json) -> Option<usize> {
        match self {
            Pick::Number => Some(usize::from(matches!(value, Json::Int(_) | Json::Float(_)))),
            Pick::Object => Some(usize::from(matches!(value, Json::Object(_)))),
            Pick::TimeKeys => {
                let Json::Object(_) = value else {
                    return None;
                };
                let relative = value.get("range").is_some();
                let absolute = value.get("from").is_some() || value.get("to").is_some();
                match (relative, absolute) {
                    (true, false) => Some(0),
                    (false, true) => Some(1),
                    _ => None,
                }
            }
            Pick::Value => None,
        }
    }
}

/// A discriminated union's member: the tag that names it, and its definition.
struct Tag {
    name: &'static str,
    def: Def,
}

const TEXT: Schema = Schema::Text { min: 0, max: None };
const TEXTS: Schema = Schema::List {
    item: &TEXT,
    min: 0,
    max: None,
};
const GROUP_BY: Schema = Schema::List {
    item: &TEXT,
    min: 0,
    max: Some(4),
};
const LABEL: Schema = Schema::Text {
    min: 1,
    max: Some(80),
};
const UNIT: Schema = Schema::Text {
    min: 1,
    max: Some(32),
};
const QUERY: Schema = Schema::Patterned(&QUERY_ID);
const SHIFT: Schema = Schema::Patterned(&DURATION);
const NAMED: Schema = Schema::Patterned(&NAME);
const ANY_WHOLE: Schema = Schema::Whole {
    min: None,
    max: None,
};

const ACTOR: Def = Def::new(
    "Actor",
    &[
        ("type", Schema::Choice(&["person", "agent"])),
        (
            "name",
            Schema::Text {
                min: 1,
                max: Some(120),
            },
        ),
        (
            "via",
            Schema::Text {
                min: 1,
                max: Some(160),
            },
        ),
    ],
    &["type", "name"],
);

const RELATIVE_TIME: Def = Def::new("RelativeTimeRange", &[("range", SHIFT)], &["range"]);
const ABSOLUTE_TIME: Def = Def::new(
    "AbsoluteTimeRange",
    &[
        ("from", Schema::Patterned(&TIMESTAMP)),
        ("to", Schema::Patterned(&TIMESTAMP)),
    ],
    &["from", "to"],
);
const TIME: Schema = Schema::AnyOf {
    branches: &[
        Schema::Object(&RELATIVE_TIME),
        Schema::Object(&ABSOLUTE_TIME),
    ],
    pick: Pick::TimeKeys,
};

const SCALAR: Schema = Schema::AnyOf {
    branches: &[TEXT, Schema::Boolean, ANY_WHOLE, Schema::Number],
    pick: Pick::Value,
};
const VARIABLE: Def = Def::new(
    "Variable",
    &[
        ("name", NAMED),
        (
            "field",
            Schema::Text {
                min: 1,
                max: Some(160),
            },
        ),
        ("label", LABEL),
        ("multi", Schema::Boolean),
        (
            "default",
            Schema::AnyOf {
                branches: &[
                    TEXT,
                    Schema::Boolean,
                    ANY_WHOLE,
                    Schema::Number,
                    Schema::List {
                        item: &SCALAR,
                        min: 1,
                        max: None,
                    },
                ],
                pick: Pick::Value,
            },
        ),
    ],
    &["name", "field"],
);

const METRIC: Def = Def::new(
    "MetricAggregation",
    &[
        ("metric", TEXT),
        (
            "time",
            Schema::Choice(&[
                "latest", "avg", "min", "max", "sum", "count", "increase", "rate",
            ]),
        ),
        ("space", Schema::Patterned(&SPACE)),
    ],
    &["metric", "space"],
);
const PER_ENTITY: Def = Def::new(
    "PerEntity",
    &[
        (
            "by",
            Schema::List {
                item: &TEXT,
                min: 1,
                max: Some(2),
            },
        ),
        ("aggregation", TEXT),
    ],
    &["by", "aggregation"],
);
const ORDER_BY: Def = Def::new(
    "OrderBy",
    &[
        ("by", TEXT),
        ("direction", Schema::Choice(&["asc", "desc"])),
    ],
    &["by"],
);
const SUB_QUERY: Def = Def::new(
    "DashboardSubQuery",
    &[
        ("name", NAMED),
        ("signal", Schema::Choice(&["traces", "logs", "metrics"])),
        ("filter", TEXT),
        ("aggregation", TEXT),
        ("metric", Schema::Object(&METRIC)),
        ("perEntity", Schema::Object(&PER_ENTITY)),
        ("groupBy", GROUP_BY),
        ("having", TEXT),
        ("shift", SHIFT),
        ("select", TEXTS),
        (
            "order",
            Schema::List {
                item: &Schema::Object(&ORDER_BY),
                min: 0,
                max: None,
            },
        ),
        (
            "limit",
            Schema::Whole {
                min: Some(1),
                max: Some(1000),
            },
        ),
    ],
    &["name", "signal"],
);
const TRACE_OPERATOR: Def = Def::new(
    "TraceOperator",
    &[
        ("name", NAMED),
        ("expression", TEXT),
        ("aggregation", Schema::Constant("count()")),
        ("groupBy", GROUP_BY),
    ],
    &["name", "expression"],
);
const FORMULA: Def = Def::new(
    "Formula",
    &[
        ("name", NAMED),
        ("expression", TEXT),
        ("unit", Schema::Choice(&UNITS)),
    ],
    &["name", "expression", "unit"],
);
const QUERY_DOCUMENT: Def = Def {
    explained: Some(("derived", DERIVED)),
    ..Def::new(
        "DashboardQueryDoc",
        &[
            ("version", Schema::Choice(&QUERY_VERSIONS)),
            ("kind", Schema::Constant("query")),
            ("result", Schema::Choice(&RESULTS)),
            (
                "queries",
                Schema::List {
                    item: &Schema::Object(&SUB_QUERY),
                    min: 0,
                    max: Some(6),
                },
            ),
            (
                "traceOperators",
                Schema::List {
                    item: &Schema::Object(&TRACE_OPERATOR),
                    min: 0,
                    max: Some(2),
                },
            ),
            (
                "formulas",
                Schema::List {
                    item: &Schema::Object(&FORMULA),
                    min: 0,
                    max: Some(6),
                },
            ),
            (
                "output",
                Schema::AnyOf {
                    branches: &[
                        NAMED,
                        Schema::List {
                            item: &NAMED,
                            min: 0,
                            max: None,
                        },
                    ],
                    pick: Pick::Value,
                },
            ),
            ("step", SHIFT),
            ("traceId", Schema::Text { min: 1, max: None }),
            ("field", Schema::Text { min: 1, max: None }),
            (
                "buckets",
                Schema::Whole {
                    min: Some(2),
                    max: Some(100),
                },
            ),
        ],
        &["kind", "result"],
    )
};

/// The fields every panel has, before its type's.
const PANEL_FIELDS: [(&str, Schema); 4] = [
    (
        "title",
        Schema::Text {
            min: 1,
            max: Some(160),
        },
    ),
    (
        "height",
        Schema::AnyOf {
            branches: &[
                Schema::Choice(&["s", "m", "l"]),
                Schema::Whole {
                    min: Some(4),
                    max: Some(30),
                },
            ],
            pick: Pick::Number,
        },
    ),
    ("time", TIME),
    (
        "empty_text",
        Schema::Text {
            min: 1,
            max: Some(200),
        },
    ),
];
const STAT_COMPARE: Def = Def::new("StatCompare", &[("shift", SHIFT)], &["shift"]);
const STAT_THRESHOLD: Def = Def::new(
    "StatThreshold",
    &[("value", Schema::Number), ("role", Schema::Choice(&ROLES))],
    &["value"],
);
const MARKER: Def = Def {
    one_of: &[("query", &["value"]), ("value", &["query"])],
    ..Def::new(
        "HistogramMarker",
        &[
            ("query", QUERY),
            ("value", Schema::Number),
            ("role", Schema::Choice(&ROLES)),
            ("label", LABEL),
        ],
        &[],
    )
};
const PANEL_TYPES: [Tag; 12] = [
    Tag {
        name: "bars",
        def: Def::panel(
            "BarsPanel",
            &[
                ("type", Schema::Constant("bars")),
                ("query", QUERY),
                ("unit", UNIT),
                (
                    "max_series",
                    Schema::Whole {
                        min: Some(1),
                        max: Some(20),
                    },
                ),
            ],
            &["type", "query"],
        ),
    },
    Tag {
        name: "chart",
        def: Def::panel(
            "ChartPanel",
            &[
                ("type", Schema::Constant("chart")),
                ("unit", UNIT),
                (
                    "max_series",
                    Schema::Whole {
                        min: Some(1),
                        max: Some(5),
                    },
                ),
                (
                    "layers",
                    Schema::List {
                        item: &Schema::Tagged {
                            key: "mark",
                            tags: &MARKS,
                        },
                        min: 1,
                        max: Some(12),
                    },
                ),
            ],
            &["type", "layers"],
        ),
    },
    Tag {
        name: "fields",
        def: Def::panel(
            "FieldsPanel",
            &[
                ("type", Schema::Constant("fields")),
                ("query", QUERY),
                (
                    "top",
                    Schema::Whole {
                        min: Some(1),
                        max: Some(20),
                    },
                ),
            ],
            &["type", "query"],
        ),
    },
    Tag {
        name: "heatmap",
        def: Def::panel(
            "HeatmapPanel",
            &[
                ("type", Schema::Constant("heatmap")),
                ("query", QUERY),
                ("unit", UNIT),
                ("role", Schema::Choice(&["ok", "error"])),
            ],
            &["type", "query"],
        ),
    },
    Tag {
        name: "histogram",
        def: Def::panel(
            "HistogramPanel",
            &[
                ("type", Schema::Constant("histogram")),
                ("query", QUERY),
                ("unit", UNIT),
                (
                    "markers",
                    Schema::List {
                        item: &Schema::Object(&MARKER),
                        min: 0,
                        max: Some(8),
                    },
                ),
            ],
            &["type", "query"],
        ),
    },
    Tag {
        name: "narrative",
        def: Def::panel(
            "NarrativePanel",
            &[
                ("type", Schema::Constant("narrative")),
                (
                    "markdown",
                    Schema::Text {
                        min: 1,
                        max: Some(10_000),
                    },
                ),
                (
                    "fallback",
                    Schema::Text {
                        min: 1,
                        max: Some(32),
                    },
                ),
            ],
            &["type", "markdown"],
        ),
    },
    Tag {
        name: "slo",
        def: Def {
            one_of: &[("slo", &["service", "time"]), ("service", &["slo", "time"])],
            ..Def::panel(
                "SloPanel",
                &[
                    ("type", Schema::Constant("slo")),
                    (
                        "slo",
                        Schema::Text {
                            min: 1,
                            max: Some(36),
                        },
                    ),
                    (
                        "service",
                        Schema::Text {
                            min: 1,
                            max: Some(255),
                        },
                    ),
                ],
                &["type"],
            )
        },
    },
    Tag {
        name: "stat",
        def: Def::panel(
            "StatPanel",
            &[
                ("type", Schema::Constant("stat")),
                ("query", QUERY),
                ("unit", UNIT),
                ("compare", Schema::Object(&STAT_COMPARE)),
                ("threshold", Schema::Object(&STAT_THRESHOLD)),
                ("trend", QUERY),
            ],
            &["type", "query"],
        ),
    },
    Tag {
        name: "status",
        def: Def::panel(
            "StatusPanel",
            &[
                ("type", Schema::Constant("status")),
                ("from", Schema::Constant("monitors")),
                (
                    "services",
                    Schema::List {
                        item: &TEXT,
                        min: 1,
                        max: Some(100),
                    },
                ),
            ],
            &["type", "from"],
        ),
    },
    Tag {
        name: "table",
        def: Def::panel(
            "TablePanel",
            &[
                ("type", Schema::Constant("table")),
                ("query", QUERY),
                (
                    "wrap",
                    Schema::AnyOf {
                        branches: &[TEXT, TEXTS],
                        pick: Pick::Value,
                    },
                ),
                (
                    "max_rows",
                    Schema::Whole {
                        min: Some(1),
                        max: Some(100),
                    },
                ),
            ],
            &["type", "query"],
        ),
    },
    Tag {
        name: "trace.flamegraph",
        def: Def::panel(
            "TraceFlamegraphPanel",
            &[
                ("type", Schema::Constant("trace.flamegraph")),
                ("query", QUERY),
                ("pick", Schema::Choice(&PICKS)),
                ("scope", Schema::Constant("single")),
            ],
            &["type", "query"],
        ),
    },
    Tag {
        name: "trace.waterfall",
        def: Def::panel(
            "TraceWaterfallPanel",
            &[
                ("type", Schema::Constant("trace.waterfall")),
                ("query", QUERY),
                ("pick", Schema::Choice(&PICKS)),
            ],
            &["type", "query"],
        ),
    },
];
const MARKS: [Tag; 5] = [
    Tag {
        name: "area",
        def: Def::new(
            "AreaLayer",
            &[
                ("query", QUERY),
                ("role", Schema::Choice(&SERIES_ROLES)),
                ("roles", Schema::Map(&Schema::Choice(&ROLES))),
                ("shift", SHIFT),
                ("label", LABEL),
                ("mark", Schema::Constant("area")),
            ],
            &["query", "mark"],
        ),
    },
    Tag {
        name: "bar",
        def: Def::new(
            "BarLayer",
            &[
                ("query", QUERY),
                ("role", Schema::Choice(&SERIES_ROLES)),
                ("roles", Schema::Map(&Schema::Choice(&ROLES))),
                ("shift", SHIFT),
                ("label", LABEL),
                ("mark", Schema::Constant("bar")),
                ("stack", Schema::Boolean),
            ],
            &["query", "mark"],
        ),
    },
    Tag {
        name: "event",
        def: Def::new(
            "EventLayer",
            &[
                ("mark", Schema::Constant("event")),
                ("query", QUERY),
                ("role", Schema::Choice(&ROLES)),
                ("label", LABEL),
            ],
            &["mark", "query"],
        ),
    },
    Tag {
        name: "line",
        def: Def::new(
            "LineLayer",
            &[
                ("query", QUERY),
                ("role", Schema::Choice(&SERIES_ROLES)),
                ("roles", Schema::Map(&Schema::Choice(&ROLES))),
                ("shift", SHIFT),
                ("label", LABEL),
                ("mark", Schema::Constant("line")),
            ],
            &["query", "mark"],
        ),
    },
    Tag {
        name: "rule",
        def: Def::new(
            "RuleLayer",
            &[
                ("mark", Schema::Constant("rule")),
                ("y", Schema::Number),
                ("role", Schema::Choice(&ROLES)),
                ("label", LABEL),
            ],
            &["mark", "y"],
        ),
    },
];

const LAYOUT_STACK: Def = Def::new(
    "LayoutStack",
    &[
        (
            "stack",
            Schema::List {
                item: &Schema::Patterned(&PANEL_ID),
                min: 2,
                max: Some(4),
            },
        ),
        (
            "share",
            Schema::Whole {
                min: Some(1),
                max: None,
            },
        ),
    ],
    &["stack"],
);
/// A layout: 1 to 50 rows of 1 to 12 cells, each a panel id or a stack.
const ROWS: Schema = Schema::List {
    item: &Schema::List {
        item: &Schema::AnyOf {
            branches: &[Schema::Patterned(&CELL), Schema::Object(&LAYOUT_STACK)],
            pick: Pick::Object,
        },
        min: 1,
        max: Some(12),
    },
    min: 1,
    max: Some(50),
};
const SECTION_REPEAT: Def = Def::new(
    "SectionRepeat",
    &[
        ("variable", NAMED),
        (
            "max",
            Schema::Whole {
                min: Some(1),
                max: Some(10),
            },
        ),
    ],
    &["variable", "max"],
);
const SECTION: Def = Def::new(
    "Section",
    &[
        (
            "title",
            Schema::Text {
                min: 1,
                max: Some(160),
            },
        ),
        ("collapsed", Schema::Boolean),
        ("layout", ROWS),
        ("repeat", Schema::Object(&SECTION_REPEAT)),
    ],
    &["title", "layout"],
);
const SECTIONS: Schema = Schema::List {
    item: &Schema::Object(&SECTION),
    min: 1,
    max: Some(20),
};
const TAB: Def = Def {
    one_of: &[("layout", &["sections"]), ("sections", &["layout"])],
    ..Def::new(
        "Tab",
        &[
            (
                "title",
                Schema::Text {
                    min: 1,
                    max: Some(80),
                },
            ),
            ("layout", ROWS),
            ("sections", SECTIONS),
        ],
        &["title"],
    )
};
const QUERIES: Keyed = Keyed {
    pattern: &QUERY_ID,
    min: 0,
    max: MAX_QUERIES,
    entry: Schema::Object(&QUERY_DOCUMENT),
};
const PANELS: Keyed = Keyed {
    pattern: &PANEL_ID,
    min: 1,
    max: MAX_PANELS,
    entry: Schema::Tagged {
        key: "type",
        tags: &PANEL_TYPES,
    },
};
/// The document: `struct.dashboard/v1`, arranged by exactly one of a layout, sections and tabs.
const DASHBOARD: Def = Def {
    one_of: &[
        ("layout", &["sections", "tabs"]),
        ("sections", &["layout", "tabs"]),
        ("tabs", &["layout", "sections"]),
    ],
    ..Def::new(
        "Dashboard",
        &[
            ("format", Schema::Constant(FORMAT_V1)),
            ("id", Schema::Patterned(&SLUG)),
            (
                "title",
                Schema::Text {
                    min: 1,
                    max: Some(200),
                },
            ),
            (
                "folder",
                Schema::Text {
                    min: 1,
                    max: Some(120),
                },
            ),
            ("visibility", Schema::Choice(&["private", "team"])),
            ("owner", Schema::Object(&ACTOR)),
            ("author", Schema::Object(&ACTOR)),
            (
                "version",
                Schema::Whole {
                    min: Some(1),
                    max: None,
                },
            ),
            ("saved_at", Schema::Patterned(&TIMESTAMP)),
            (
                "link",
                Schema::Text {
                    min: 1,
                    max: Some(512),
                },
            ),
            (
                "variables",
                Schema::List {
                    item: &Schema::Object(&VARIABLE),
                    min: 0,
                    max: Some(20),
                },
            ),
            ("time", TIME),
            ("queries", Schema::Keyed(&QUERIES)),
            ("panels", Schema::Keyed(&PANELS)),
            ("layout", ROWS),
            ("sections", SECTIONS),
            (
                "tabs",
                Schema::List {
                    item: &Schema::Object(&TAB),
                    min: 1,
                    max: Some(10),
                },
            ),
        ],
        &["format", "title", "time", "panels"],
    )
};

/// An id of 1 to `most` characters: `first` then `rest`.
fn id_like(text: &str, most: usize, first: fn(char) -> bool, rest: fn(char) -> bool) -> bool {
    let mut chars = text.chars();
    chars.next().is_some_and(first) && text.chars().count() <= most && chars.all(rest)
}

pub fn is_slug(text: &str) -> bool {
    id_like(
        text,
        64,
        |c| c.is_ascii_lowercase() || c.is_ascii_digit(),
        |c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-',
    )
}

fn is_panel_id(text: &str) -> bool {
    id_like(
        text,
        64,
        |c| c.is_ascii_alphanumeric(),
        |c| c.is_ascii_alphanumeric() || c == '_' || c == '-',
    )
}

fn is_query_id(text: &str) -> bool {
    id_like(
        text,
        64,
        |c| c.is_ascii_alphabetic(),
        |c| c.is_ascii_alphanumeric() || c == '_' || c == '-',
    )
}

/// What [`NAME`] matches.
fn is_name(text: &str) -> bool {
    id_like(
        text,
        32,
        |c| c.is_ascii_alphabetic(),
        |c| c.is_ascii_alphanumeric() || c == '_',
    )
}

/// A row cell as written: a panel id, then a positive share after a colon.
fn is_layout_cell(text: &str) -> bool {
    let (id, share) = match text.split_once(':') {
        Some((id, share)) => (id, Some(share)),
        None => (text, None),
    };
    is_panel_id(id)
        && share.is_none_or(|share| {
            !share.is_empty()
                && !share.starts_with('0')
                && share.bytes().all(|b| b.is_ascii_digit())
        })
}

/// What [`DURATION`] matches: a whole number without leading zeros, up to the unit's most,
/// then the unit.
fn is_duration(text: &str) -> bool {
    let Some(unit) = text.chars().last() else {
        return false;
    };
    let most: u64 = match unit {
        's' => 31_622_400,
        'm' => 527_040,
        'h' => 8_784,
        'd' => 366,
        'w' => 52,
        _ => return false,
    };
    let digits = text.strip_suffix(unit).unwrap_or_default();
    !digits.starts_with('0')
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && digits.parse::<u64>().is_ok_and(|n| n <= most)
}

/// What [`TIMESTAMP`] matches: `YYYY-MM-DDTHH:MM`, optional seconds with up to 9 decimals,
/// then `Z` or `±HH:MM`, in ASCII digits; any digits, so not a calendar check.
fn is_timestamp(text: &str) -> bool {
    fn digits(text: &[u8], n: usize) -> Option<&[u8]> {
        let (head, rest) = text.split_at_checked(n)?;
        head.iter().all(u8::is_ascii_digit).then_some(rest)
    }
    fn literal(text: &[u8], c: u8) -> Option<&[u8]> {
        text.strip_prefix(&[c])
    }
    let minutes = digits(text.as_bytes(), 4)
        .and_then(|rest| literal(rest, b'-'))
        .and_then(|rest| digits(rest, 2))
        .and_then(|rest| literal(rest, b'-'))
        .and_then(|rest| digits(rest, 2))
        .and_then(|rest| literal(rest, b'T'))
        .and_then(|rest| digits(rest, 2))
        .and_then(|rest| literal(rest, b':'))
        .and_then(|rest| digits(rest, 2));
    let Some(mut rest) = minutes else {
        return false;
    };
    if let Some(seconds) = literal(rest, b':').and_then(|rest| digits(rest, 2)) {
        rest = seconds;
        if let Some(fraction) = literal(rest, b'.') {
            let decimals = fraction.iter().take_while(|c| c.is_ascii_digit()).count();
            if !(1..=9).contains(&decimals) {
                return false;
            }
            rest = fraction.get(decimals..).unwrap_or_default();
        }
    }
    match rest {
        [b'Z'] => true,
        [b'+' | b'-', offset @ ..] => digits(offset, 2)
            .and_then(|rest| literal(rest, b':'))
            .and_then(|rest| digits(rest, 2))
            .is_some_and(<[u8]>::is_empty),
        _ => false,
    }
}

/// What [`SPACE`] matches: `sum`, `avg`, `min`, `max`, or `p` and a percentile from 0.01 to 99.99
/// written without leading or trailing zeros.
fn is_space(text: &str) -> bool {
    if matches!(text, "sum" | "avg" | "min" | "max") {
        return true;
    }
    let Some(percentile) = text.strip_prefix('p') else {
        return false;
    };
    let (whole, decimals) = match percentile.split_once('.') {
        Some((whole, decimals)) => (whole, Some(decimals)),
        None => (percentile, None),
    };
    let decimals_ok = |decimals: &str| {
        (1..=2).contains(&decimals.len())
            && decimals.bytes().all(|c| c.is_ascii_digit())
            && !decimals.ends_with('0')
    };
    match whole.as_bytes() {
        [b'0'] => decimals.is_some_and(decimals_ok),
        [b'1'..=b'9'] | [b'1'..=b'9', b'0'..=b'9'] => decimals.is_none_or(decimals_ok),
        _ => false,
    }
}

fn pointer(parts: &[&str]) -> String {
    parts
        .iter()
        .map(|part| format!("/{}", part.replace('~', "~0").replace('/', "~1")))
        .collect()
}

/// The pointer `at` and then `key`.
fn child(at: &str, key: &str) -> String {
    format!("{at}{}", pointer(&[key]))
}

/// One step of the way to a value: an object's key or an array's index.
enum Step<'a> {
    Key(&'a str),
    Index(usize),
}

fn unreadable(surface: &Json) -> Vec<Issue> {
    fn level(value: &Json) -> bool {
        matches!(value, Json::Array(_) | Json::Object(_) | Json::Float(_))
    }
    fn at(path: &[Step<'_>]) -> String {
        let parts: Vec<String> = path
            .iter()
            .map(|step| match step {
                Step::Key(key) => (*key).to_owned(),
                Step::Index(index) => index.to_string(),
            })
            .collect();
        pointer(&parts.iter().map(String::as_str).collect::<Vec<_>>())
    }
    fn walk<'a>(
        value: &'a Json,
        depth: usize,
        path: &mut Vec<Step<'a>>,
        issues: &mut Vec<Issue>,
    ) -> bool {
        if depth > MAX_NESTING_DEPTH {
            issues.push(Issue::new(at(path), TOO_DEEP));
            return true;
        }
        match value {
            Json::Float(number) if !number.is_finite() => {
                issues.push(Issue::new(at(path), NOT_FINITE));
            }
            Json::Object(items) => {
                for (key, item) in items.iter().rev().filter(|(_, item)| level(item)) {
                    path.push(Step::Key(key));
                    if walk(item, depth + 1, path, issues) {
                        return true;
                    }
                    path.pop();
                }
            }
            Json::Array(items) => {
                for (index, item) in items.iter().enumerate().rev() {
                    if level(item) {
                        path.push(Step::Index(index));
                        if walk(item, depth + 1, path, issues) {
                            return true;
                        }
                        path.pop();
                    }
                }
            }
            _ => {}
        }
        false
    }
    let mut issues = Vec::new();
    walk(surface, 1, &mut Vec::new(), &mut issues);
    issues
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("{n} {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// The styling keys an object sets, sorted.
fn styling_keys(object: &Json) -> Vec<&'static str> {
    let mut keys: Vec<&'static str> = STYLING_KEYS
        .into_iter()
        .filter(|key| object.get(key).is_some())
        .collect();
    keys.sort_unstable();
    keys
}

/// The entries of the map at `key` that are objects, in the document's order.
fn objects<'a>(surface: &'a Json, key: &str) -> impl Iterator<Item = (&'a str, &'a Json)> {
    surface
        .get(key)
        .and_then(Json::as_object)
        .unwrap_or_default()
        .iter()
        .filter(|(_, item)| matches!(item, Json::Object(_)))
        .map(|(id, item)| (id.as_str(), item))
}

fn disallowed(surface: &Json) -> Vec<Issue> {
    let mut issues = Vec::new();
    if surface.get("links").is_some() {
        issues.push(Issue::new(
            "/links",
            "Top-level 'links' is not supported in v1. Remove 'links'; v1 uses built-in panel drill-downs.",
        ));
    }
    for key in styling_keys(surface) {
        issues.push(Issue::new(
            pointer(&[key]),
            format!("Dashboard sets styling key '{key}', which isn't allowed; dashboard JSON is structure only. Remove '{key}' and let Struct apply the active theme."),
        ));
    }
    let variables = surface
        .get("variables")
        .and_then(Json::as_array)
        .unwrap_or_default();
    for (index, variable) in variables.iter().enumerate() {
        if variable.get("multi") == Some(&Json::Bool(true))
            && variable
                .get("default")
                .and_then(Json::as_array)
                .is_some_and(<[Json]>::is_empty)
        {
            issues.push(Issue::new(
                pointer(&["variables", &index.to_string(), "default"]),
                "A multi-select default needs one or more values. Choose values or explicitly use 'all'.",
            ));
        }
    }
    for (id, query) in objects(surface, "queries") {
        let at = pointer(&["queries", id]);
        if query.get("kind").and_then(Json::as_str) == Some("sql")
            || query.get("sql").is_some()
            || query.get("raw_sql").is_some()
        {
            issues.push(Issue::new(
                at.clone(),
                format!("Query '{id}' uses raw SQL, which isn't accepted. Write a StructQL document instead (with \"kind\": \"query\", \"result\", and \"queries\")."),
            ));
        }
        if query.get("range").is_some() {
            issues.push(Issue::new(
                child(&at, "range"),
                format!("Query '{id}' sets 'range', which isn't allowed on dashboard queries. Remove 'range' and set top-level 'time' (or per-panel 'time') instead."),
            ));
        }
        if query.get("result").and_then(Json::as_str) == Some("trace_tree") {
            issues.push(Issue::new(
                child(&at, "result"),
                format!("Query '{id}' uses result 'trace_tree', which is not supported in v1 (planned for v2). Use 'trace' or 'raw' with a trace_id column instead."),
            ));
        }
    }
    for (id, panel) in objects(surface, "panels") {
        let at = pointer(&["panels", id]);
        let kind = panel.get("type").and_then(Json::as_str);
        if kind == Some("slo") {
            if panel.get("slo").is_some() == panel.get("service").is_some() {
                issues.push(Issue::new(
                    at.clone(),
                    format!("Panel '{id}' is an SLO panel and needs exactly one of 'slo' (an SLO's id) or 'service' (every SLO of that service)."),
                ));
            }
            if panel.get("time").is_some() {
                issues.push(Issue::new(
                    child(&at, "time"),
                    format!("Panel '{id}' is an SLO panel, which shows each SLO over its own window (7, 30 or 90 days). Remove 'time'."),
                ));
            }
        }
        match kind {
            Some("trace.sandwich") => issues.push(Issue::new(
                child(&at, "type"),
                format!("Panel '{id}' uses 'trace.sandwich', which is not supported in v1 (planned for v2). Use 'trace.waterfall' or single-trace 'trace.flamegraph' instead."),
            )),
            Some("logs") => issues.push(Issue::new(
                child(&at, "type"),
                format!("Panel '{id}' uses type 'logs', which doesn't exist in v1. Use type 'table' over a logs 'raw' query instead (with optional \"wrap\": \"body\")."),
            )),
            _ => {}
        }
        if kind == Some("trace.flamegraph")
            && panel.get("scope").and_then(Json::as_str) == Some("aggregate")
        {
            issues.push(Issue::new(
                child(&at, "scope"),
                format!("Panel '{id}' uses 'scope': 'aggregate' on trace.flamegraph, which is not supported in v1 (planned for v2). Omit 'scope' (or set 'scope': 'single') and add 'pick' for a single-trace flame graph."),
            ));
        }
        if panel.get("drilldown").is_some() {
            issues.push(Issue::new(
                child(&at, "drilldown"),
                format!("Panel '{id}' sets custom 'drilldown', which is not supported in v1. Remove 'drilldown'; every v1 panel includes built-in Open in Explore, Copy link, and trace_id links."),
            ));
        }
        for key in styling_keys(panel) {
            issues.push(Issue::new(
                child(&at, key),
                format!("Panel '{id}' sets styling key '{key}', which isn't allowed; dashboard JSON is structure only. Remove '{key}' and use a semantic 'role' instead."),
            ));
        }
        if kind == Some("stat")
            && panel
                .get("threshold")
                .is_some_and(|threshold| threshold.get("from").is_some())
        {
            issues.push(Issue::new(
                child(&at, "threshold"),
                "Stat thresholds no longer accept 'from'. Remove it and use a fixed 'value'.",
            ));
        }
        let layers = panel
            .get("layers")
            .and_then(Json::as_array)
            .unwrap_or_default();
        for (index, layer) in layers.iter().enumerate() {
            if !matches!(layer, Json::Object(_)) {
                continue;
            }
            let layer_at = child(&child(&at, "layers"), &index.to_string());
            let mark = layer.get("mark").and_then(Json::as_str);
            if kind == Some("chart") && mark == Some("event") {
                if layer.get("from").is_some() {
                    issues.push(Issue::new(
                        layer_at.clone(),
                        "Event layers no longer accept 'from'. Remove it and set 'query' to a raw query that selects timestamp and a text label, or remove the event layer.",
                    ));
                } else if matches!(layer.get("query"), None | Some(Json::Null)) {
                    issues.push(Issue::new(
                        layer_at.clone(),
                        "Missing event layer 'query'. Set it to a raw query defined under 'queries'.",
                    ));
                }
            } else if kind == Some("chart") && mark == Some("rule") && layer.get("from").is_some() {
                issues.push(Issue::new(
                    layer_at.clone(),
                    "Chart rules no longer accept 'from'. Remove it and use a fixed 'y'.",
                ));
            }
            for key in styling_keys(layer) {
                issues.push(Issue::new(
                    child(&layer_at, key),
                    format!("Panel '{id}' layer {index} sets styling key '{key}', which isn't allowed; dashboard JSON is structure only. Remove '{key}' and use a semantic 'role' instead."),
                ));
            }
        }
    }
    disallowed_in_layout(surface, &mut issues);
    issues
}

/// The layout's part of [`disallowed`]: tabs beside a layout or sections, then the rows of the
/// layout and sections, then each tab's, then panels that repeat.
fn disallowed_in_layout(surface: &Json, issues: &mut Vec<Issue>) {
    let tabs = surface
        .get("tabs")
        .filter(|tabs| !matches!(tabs, Json::Null));
    if let Some(key) = ["layout", "sections"]
        .into_iter()
        .find(|key| tabs.is_some() && surface.get(key).is_some())
    {
        issues.push(Issue::new(
            pointer(&[key]),
            format!("The dashboard has 'tabs' and '{key}'; it has exactly one of 'layout', 'sections' or 'tabs'. Move '{key}' into a tab, or remove 'tabs'."),
        ));
    }
    disallowed_in_rows(surface, "", issues);
    let tabs = tabs.and_then(Json::as_array).unwrap_or_default();
    for (index, tab) in tabs.iter().enumerate() {
        if !matches!(tab, Json::Object(_)) {
            continue;
        }
        let at = child("/tabs", &index.to_string());
        if tab.get("tabs").is_some() {
            issues.push(Issue::new(
                child(&at, "tabs"),
                "Tabs don't nest. Give the tab 'layout' or 'sections', and make its tabs tabs of the dashboard.",
            ));
        }
        if tab.get("layout").is_some() == tab.get("sections").is_some() {
            let title = tab
                .get("title")
                .and_then(Json::as_str)
                .map_or_else(|| index.to_string(), str::to_owned);
            issues.push(Issue::new(
                at.clone(),
                format!("Tab '{title}' needs exactly one of 'layout' or 'sections'."),
            ));
        }
        disallowed_in_rows(tab, &at, issues);
    }
    for (id, panel) in objects(surface, "panels") {
        if panel.get("repeat").is_some() {
            issues.push(Issue::new(
                pointer(&["panels", id, "repeat"]),
                format!("Panel '{id}' sets 'repeat'; only a section repeats for now. Remove 'repeat' and place the panel in a section with 'repeat'."),
            ));
        }
    }
}

/// The rows of `owner`'s `layout` and of each of its sections, at `at`, and sections holding tabs.
fn disallowed_in_rows(owner: &Json, at: &str, issues: &mut Vec<Issue>) {
    disallowed_in_cells(owner.get("layout"), &child(at, "layout"), issues);
    let sections = owner
        .get("sections")
        .and_then(Json::as_array)
        .unwrap_or_default();
    for (index, section) in sections.iter().enumerate() {
        if !matches!(section, Json::Object(_)) {
            continue;
        }
        let section_at = child(&child(at, "sections"), &index.to_string());
        if section.get("tabs").is_some() {
            issues.push(Issue::new(
                child(&section_at, "tabs"),
                "A section can't hold tabs. Put the section in a tab under the dashboard's 'tabs' instead.",
            ));
        }
        disallowed_in_cells(section.get("layout"), &child(&section_at, "layout"), issues);
    }
}

/// Row cells with a malformed share, and stacks that repeat, nest or give their panels shares.
fn disallowed_in_cells(rows: Option<&Json>, at: &str, issues: &mut Vec<Issue>) {
    let rows = rows.and_then(Json::as_array).unwrap_or_default();
    for (row_index, row) in rows.iter().enumerate() {
        let cells = row.as_array().unwrap_or_default();
        for (cell_index, cell) in cells.iter().enumerate() {
            let cell_at = child(&child(at, &row_index.to_string()), &cell_index.to_string());
            match cell {
                Json::Str(text) if !is_layout_cell(text) => issues.push(Issue::new(
                    cell_at,
                    format!("Layout cell '{text}' has a malformed row share. Write '<panel-id>' or '<panel-id>:<positive-integer>' (for example 'error-rate:2')."),
                )),
                Json::Object(_) => {
                    if cell.get("repeat").is_some() {
                        issues.push(Issue::new(
                            child(&cell_at, "repeat"),
                            "A row cell can't repeat; only a section repeats for now. Put the row in a section with 'repeat'.",
                        ));
                    }
                    let stack = cell.get("stack").and_then(Json::as_array).unwrap_or_default();
                    for (index, entry) in stack.iter().enumerate() {
                        let entry_at = child(&child(&cell_at, "stack"), &index.to_string());
                        match entry {
                            Json::Object(_) | Json::Array(_) => issues.push(Issue::new(
                                entry_at,
                                "Stacks don't nest: a stack holds 2 to 4 panel ids. Write each panel's id in the one stack.",
                            )),
                            Json::Str(text) if text.contains(':') && is_layout_cell(text) => {
                                let id = text.split(':').next().unwrap_or_default();
                                issues.push(Issue::new(
                                    entry_at,
                                    format!("A stack holds plain panel ids; its width is the stack's 'share'. Write '{id}', not '{text}'."),
                                ));
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

#[derive(Default)]
struct Found {
    issues: Vec<Issue>,
    seen: HashSet<(String, String)>,
}

impl Found {
    fn push(&mut self, at: &str, problem: impl Into<String>) {
        let problem = problem.into();
        if self.seen.insert((at.to_owned(), problem.clone())) {
            self.issues.push(Issue::new(at, problem));
        }
    }

    /// The object at `at` has no `key`.
    fn missing(&mut self, at: &str, key: &str) {
        let at = child(at, key);
        let problem = format!("Missing required field '{key}'. Add '{key}' at '{at}'.");
        self.push(&at, problem);
    }

    /// The object at `at` has a `key` its definition doesn't.
    fn unknown(&mut self, at: &str, key: &str) {
        self.push(
            &child(at, key),
            format!("Unknown field '{key}' is not allowed in struct.dashboard/v1. Remove '{key}'."),
        );
    }
}

/// An object's fields outside `known`, sorted.
fn extra_fields<'a>(items: &'a [(String, Json)], known: &[&str]) -> Vec<&'a str> {
    let mut extra: Vec<&str> = items
        .iter()
        .map(|(key, _)| key.as_str())
        .filter(|key| !known.contains(key))
        .collect();
    extra.sort_unstable();
    extra
}

fn quoted(values: &[&str]) -> String {
    values
        .iter()
        .map(|value| format!("'{value}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A value no branch of a union takes, worded as the schema's validator words it.
fn no_branch(at: &str, value: &Json, found: &mut Found) {
    found.push(
        at,
        format!(
            "{} is not valid under any of the given schemas",
            value.py_repr()
        ),
    );
}

/// Check `value` at `at` against `schema`.
fn walk(at: &str, value: &Json, schema: &Schema, found: &mut Found) {
    match schema {
        Schema::Constant(expected) => constant(at, value, expected, found),
        Schema::Choice(allowed) => one_of(at, value, allowed, found),
        Schema::Text { min, max } => text(at, value, *min, *max, found),
        Schema::Patterned(pattern) => patterned(at, value, pattern, found),
        Schema::Whole { min, max } => whole(at, value, *min, *max, found),
        Schema::Number => {
            if !matches!(value, Json::Int(_) | Json::Float(_)) {
                found.push(at, "Input should be a valid number");
            }
        }
        Schema::Boolean => {
            if !matches!(value, Json::Bool(_)) {
                found.push(at, "Input should be a valid boolean");
            }
        }
        Schema::List { item, min, max } => list(at, value, item, *min, *max, found),
        Schema::Object(def) => object(at, value, def, found),
        Schema::Map(each) => match value {
            Json::Object(items) => {
                for (key, item) in items {
                    walk(&child(at, key), item, each, found);
                }
            }
            _ => found.push(at, NOT_A_DICTIONARY),
        },
        Schema::Keyed(keyed) => keyed_map(at, value, keyed, found),
        Schema::AnyOf { branches, pick } => {
            if branches.iter().any(|branch| valid(value, branch)) {
                return;
            }
            match pick.branch(value).and_then(|index| branches.get(index)) {
                Some(branch) => walk(at, value, branch, found),
                None => no_branch(at, value, found),
            }
        }
        Schema::Tagged { key, tags } => tagged(at, value, key, tags, found),
    }
}

/// Whether `value` is one `schema` takes.
fn valid(value: &Json, schema: &Schema) -> bool {
    let mut found = Found::default();
    walk("", value, schema, &mut found);
    found.issues.is_empty()
}

/// The string `expected` (`const`, then `type`).
fn constant(at: &str, value: &Json, expected: &str, found: &mut Found) {
    if value.as_str() != Some(expected) {
        found.push(at, format!("Input should be '{expected}'"));
    }
    if value.as_str().is_none() {
        found.push(at, NOT_A_STRING);
    }
}

/// One of the strings `allowed` (`enum`, then `type`).
fn one_of(at: &str, value: &Json, allowed: &[&str], found: &mut Found) {
    if !value.as_str().is_some_and(|text| allowed.contains(&text)) {
        found.push(at, format!("Input should be {}", quoted(allowed)));
    }
    if value.as_str().is_none() {
        found.push(at, NOT_A_STRING);
    }
}

/// A string of `min` to `max` characters (`maxLength`, `minLength`, then `type`).
fn text(at: &str, value: &Json, min: usize, max: Option<usize>, found: &mut Found) {
    let Json::Str(text) = value else {
        return found.push(at, NOT_A_STRING);
    };
    let length = text.chars().count();
    if let Some(max) = max.filter(|max| length > *max) {
        found.push(
            at,
            format!("String should have at most {}", plural(max, "character")),
        );
    }
    if length < min {
        found.push(
            at,
            format!("String should have at least {}", plural(min, "character")),
        );
    }
}

/// A string `pattern` matches (`pattern`, `type`, then the line-break rule, worded as the pattern).
fn patterned(at: &str, value: &Json, pattern: &Pattern, found: &mut Found) {
    let mismatch = format!("String should match pattern '{}'", pattern.text);
    let text = value.as_str();
    if text.is_some_and(|text| !(pattern.matches)(text)) {
        found.push(at, mismatch.clone());
    }
    if text.is_none() {
        found.push(at, NOT_A_STRING);
    }
    if pattern.one_line && text.is_none_or(|text| text.contains('\n')) {
        found.push(at, mismatch);
    }
}

/// A whole number from `min` to `max` (`maximum`, `minimum`, then `type`): an integer, or a float
/// without a fraction.
fn whole(at: &str, value: &Json, min: Option<i64>, max: Option<i64>, found: &mut Found) {
    let above = |limit: i64| match value {
        Json::Int(number) => *number > i128::from(limit),
        Json::Float(number) => *number > limit as f64,
        _ => false,
    };
    let below = |limit: i64| match value {
        Json::Int(number) => *number < i128::from(limit),
        Json::Float(number) => *number < limit as f64,
        _ => false,
    };
    if let Some(max) = max.filter(|max| above(*max)) {
        found.push(at, format!("Input should be less than or equal to {max}"));
    }
    if let Some(min) = min.filter(|min| below(*min)) {
        found.push(
            at,
            format!("Input should be greater than or equal to {min}"),
        );
    }
    let integral = match value {
        Json::Int(_) => true,
        Json::Float(number) => number.fract() == 0.0,
        _ => false,
    };
    if !integral {
        found.push(at, "Input should be a valid integer");
    }
}

/// A list of `min` to `max` items of `item` (`items`, `maxItems`, `minItems`, then `type`).
fn list(at: &str, value: &Json, item: &Schema, min: usize, max: Option<usize>, found: &mut Found) {
    let Json::Array(items) = value else {
        return found.push(at, "Input should be a valid list");
    };
    for (index, entry) in items.iter().enumerate() {
        walk(&child(at, &index.to_string()), entry, item, found);
    }
    if let Some(max) = max.filter(|max| items.len() > *max) {
        found.push(
            at,
            format!(
                "List should have at most {} after validation, not {}",
                plural(max, "item"),
                items.len()
            ),
        );
    }
    if items.len() < min {
        found.push(
            at,
            format!(
                "List should have at least {} after validation, not {}",
                plural(min, "item"),
                items.len()
            ),
        );
    }
}

/// An object of `def`: its unknown fields, sorted, its `oneOf`, which a value that isn't an object
/// fails too, each field it has in the schema's order, the fields it requires, then `type`.
fn object(at: &str, value: &Json, def: &Def, found: &mut Found) {
    if let Json::Object(items) = value {
        let known: Vec<&str> = def
            .shared
            .iter()
            .chain(def.fields)
            .map(|(key, _)| *key)
            .collect();
        for key in extra_fields(items, &known) {
            match def.explained {
                Some((field, problem)) if field == key => found.push(&child(at, key), problem),
                _ => found.unknown(at, key),
            }
        }
    }
    let has = |key: &&str| value.get(key).is_some();
    if !def.one_of.is_empty()
        && !def
            .one_of
            .iter()
            .any(|(key, others)| has(key) && !others.iter().any(has))
    {
        no_branch(at, value, found);
    }
    if !matches!(value, Json::Object(_)) {
        return found.push(at, NOT_A_DICTIONARY);
    }
    for (key, schema) in def.shared.iter().chain(def.fields) {
        if let Some(field) = value.get(key) {
            walk(&child(at, key), field, schema, found);
        }
    }
    for key in def.required {
        if value.get(key).is_none() {
            found.missing(at, key);
        }
    }
}

/// The queries or the panels: ids out of the pattern, sorted, then the count, then each entry with
/// an id in the pattern, in the document's order, then ids that aren't one line.
fn keyed_map(at: &str, value: &Json, keyed: &Keyed, found: &mut Found) {
    let Json::Object(items) = value else {
        return found.push(at, NOT_A_DICTIONARY);
    };
    let in_pattern = |id: &str| (keyed.pattern.matches)(id);
    let mut out_of_pattern: Vec<&str> = items
        .iter()
        .map(|(id, _)| id.as_str())
        .filter(|id| !in_pattern(id))
        .collect();
    out_of_pattern.sort_unstable();
    for id in out_of_pattern {
        found.push(
            &child(at, id),
            format!("String should match pattern '{}'", keyed.pattern.text),
        );
    }
    if items.len() > keyed.max {
        found.push(
            at,
            format!(
                "Dictionary should have at most {} after validation, not {}",
                plural(keyed.max, "item"),
                items.len()
            ),
        );
    }
    if items.len() < keyed.min {
        found.push(
            at,
            format!(
                "Dictionary should have at least {} after validation, not {}",
                plural(keyed.min, "item"),
                items.len()
            ),
        );
    }
    for (id, item) in items.iter().filter(|(id, _)| in_pattern(id)) {
        walk(&child(at, id), item, &keyed.entry, found);
    }
    if items.iter().any(|(id, _)| id.contains('\n')) {
        found.push(
            at,
            format!("String should match pattern '{ONE_LINE_PATTERN}'"),
        );
    }
}

/// An object of the definition its `key` names: a value that isn't an object is reported as itself,
/// an object without the key or naming no definition at the key, and one naming a definition by
/// that definition's problems.
fn tagged(at: &str, value: &Json, key: &str, tags: &[Tag], found: &mut Found) {
    if !matches!(value, Json::Object(_)) {
        return no_branch(at, value, found);
    }
    let Some(tag) = value.get(key) else {
        return found.missing(at, key);
    };
    let Some(def) = tags
        .iter()
        .find(|each| tag.as_str() == Some(each.name))
        .map(|each| &each.def)
    else {
        let names: Vec<&str> = tags.iter().map(|each| each.name).collect();
        return found.push(
            &child(at, key),
            format!("Input should be {}", quoted(&names)),
        );
    };
    object(at, value, def, found);
}

fn too_large(surface: &Json) -> Vec<Issue> {
    fn large(value: Option<&Json>) -> bool {
        matches!(value, Some(Json::Float(number)) if *number >= MODEL_INT_LIMIT)
    }
    fn items<'a>(owner: &'a Json, key: &str) -> &'a [Json] {
        owner.get(key).and_then(Json::as_array).unwrap_or_default()
    }
    /// The shares in `owner`'s layout, then in each of its sections', at `at`.
    fn shares(owner: &Json, at: &str, issues: &mut Vec<Issue>) {
        let layout = child(at, "layout");
        for (row_index, row) in items(owner, "layout").iter().enumerate() {
            let row_at = child(&layout, &row_index.to_string());
            for (cell_index, cell) in row.as_array().unwrap_or_default().iter().enumerate() {
                if large(cell.get("share")) {
                    let cell_at = child(&row_at, &cell_index.to_string());
                    issues.push(Issue::new(child(&cell_at, "constrained-str"), NOT_A_STRING));
                    issues.push(Issue::new(
                        child(&child(&cell_at, "LayoutStack"), "share"),
                        TOO_LARGE,
                    ));
                }
            }
        }
        let sections = child(at, "sections");
        for (index, section) in items(owner, "sections").iter().enumerate() {
            shares(section, &child(&sections, &index.to_string()), issues);
        }
    }
    let mut issues = Vec::new();
    if large(surface.get("version")) {
        issues.push(Issue::new("/version", TOO_LARGE));
    }
    shares(surface, "", &mut issues);
    for (index, tab) in items(surface, "tabs").iter().enumerate() {
        shares(tab, &child("/tabs", &index.to_string()), &mut issues);
    }
    issues
}

pub(super) fn query_duration(text: &str) -> String {
    match text.strip_suffix('w') {
        Some(weeks)
            if !weeks.is_empty()
                && !weeks.starts_with('0')
                && weeks.bytes().all(|b| b.is_ascii_digit()) =>
        {
            match weeks.parse::<u64>() {
                Ok(n) => format!("{}d", n.saturating_mul(7)),
                Err(_) => text.to_owned(),
            }
        }
        _ => text.to_owned(),
    }
}

pub(super) fn model_document(query: &Json) -> Json {
    let normalized = |items: &[(String, Json)], key: &str| -> Vec<(String, Json)> {
        items
            .iter()
            .map(|(name, value)| match value {
                Json::Str(text) if name == key => (name.clone(), Json::Str(query_duration(text))),
                _ => (name.clone(), value.clone()),
            })
            .collect()
    };
    let mut items = normalized(query.as_object().unwrap_or_default(), "step");
    for (name, value) in &mut items {
        match (name.as_str(), &*value) {
            ("buckets", Json::Float(buckets)) => *value = Json::Int(*buckets as i128),
            ("queries", Json::Array(queries)) => {
                *value = Json::Array(
                    queries
                        .iter()
                        .map(|sub| match sub {
                            Json::Object(fields) => Json::Object(normalized(fields, "shift")),
                            other => other.clone(),
                        })
                        .collect(),
                );
            }
            _ => {}
        }
    }
    items.push((
        "range".into(),
        Json::Object(vec![("last".into(), Json::Str("1h".into()))]),
    ));
    Json::Object(items)
}

fn model_refusal(document: &Json) -> Option<Vec<String>> {
    let refused = !query_document_issues(document).ok()?.is_empty()
        || QueryDoc::from_json_fields(document)
            .ok()?
            .check_shape()
            .is_err();
    if !refused {
        return None;
    }
    validate_condition(document, None, &*TextParser::shared())
        .ok()
        .map(|validation| validation.errors)
}

pub(super) fn struct_ql_issue(id: &str, query: &Json, error: &str) -> Issue {
    let (path, problem) = error.split_once(": ").unwrap_or(("", error));
    let mut steps = vec!["queries".to_owned(), id.to_owned()];
    if !path.is_empty() {
        let named = ["queries", "formulas", "traceOperators"]
            .into_iter()
            .find_map(|collection| {
                let bracketed = path.strip_prefix(collection)?.strip_prefix('[')?;
                let (name, rest) = bracketed.split_once(']')?;
                let rest: Vec<&str> = match rest.strip_prefix('.') {
                    Some(rest) if !rest.is_empty() => rest.split('.').collect(),
                    None if rest.is_empty() => Vec::new(),
                    _ => return None,
                };
                (!name.is_empty()).then_some((collection, name, rest))
            });
        match named {
            Some((collection, name, rest)) => {
                let index = query
                    .get(collection)
                    .and_then(Json::as_array)
                    .unwrap_or_default()
                    .iter()
                    .position(|item| item.get("name").and_then(Json::as_str) == Some(name))
                    .map_or_else(|| name.to_owned(), |index| index.to_string());
                steps.extend([collection.to_owned(), index]);
                steps.extend(rest.into_iter().map(str::to_owned));
            }
            None => steps.extend(path.split('.').map(str::to_owned)),
        }
    }
    let steps: Vec<&str> = steps.iter().map(String::as_str).collect();
    Issue::new(pointer(&steps), format!("Query '{id}': {problem}"))
}

fn fields_errors(document: &Json, ready: bool) -> Vec<String> {
    if !ready {
        if let Some(errors) = model_refusal(document) {
            return errors;
        }
    }
    let errors = validate_condition(document, None, &*TextParser::shared())
        .map(|validation| validation.errors)
        .unwrap_or_default();
    if ready {
        return errors;
    }
    let Some(name) = output_sub_query(document)
        .and_then(|output| output.get("name"))
        .and_then(Json::as_str)
    else {
        return Vec::new();
    };
    let at = format!("queries[{name}].select: ");
    errors
        .into_iter()
        .filter(|error| error.starts_with(&at))
        .collect()
}

fn table_order_problems(id: &str, document: &Json, doc: &QueryDoc) -> Vec<Issue> {
    let outputs = doc.resolved_outputs();
    let selected = outputs.iter().filter_map(|name| {
        doc.queries
            .iter()
            .enumerate()
            .find(|(_, q)| &q.name == name)
    });
    let Some((index, terms)) = selected.clone().find_map(|(i, q)| {
        q.order
            .as_ref()
            .filter(|order| !order.is_empty())
            .map(|order| (i, order))
    }) else {
        return Vec::new();
    };
    let Some(mut allowed) = query_group_by(document) else {
        return Vec::new();
    };
    allowed.extend(selected.filter_map(|(_, q)| q.aggregation.clone()));
    allowed.extend(outputs);
    allowed.sort_unstable();
    allowed.dedup();
    let mut issues = Vec::new();
    for (i, term) in terms.iter().enumerate() {
        if !allowed.contains(&term.by) {
            issues.push(Issue::new(
                pointer(&["queries", id, "queries", &index.to_string(), "order", &i.to_string(), "by"]),
                format!("Query '{id}' orders its table by '{}', which isn't an output, an output's aggregation or a group field. Order by one of: {}.", term.by, allowed.join(", ")),
            ));
        }
    }
    issues
}

fn aggregate_problems(id: &str, document: &Json, scope: &ReadScope) -> Vec<Issue> {
    let parser = TextParser::shared();
    let Ok(validation) = validate_condition(document, None, &*parser) else {
        return Vec::new();
    };
    let Some(Document::Query(doc)) = validation.document else {
        return validation
            .errors
            .iter()
            .map(|error| struct_ql_issue(id, document, error))
            .collect();
    };
    let having = doc
        .queries
        .iter()
        .find(|q| q.signal == Signal::Metrics && q.having_text().is_some());
    if !doc.trace_operators.is_empty() || having.is_some() {
        if let Err(Fail::Condition(error)) = check_query_document(&doc, &*parser, scope) {
            let path = match having {
                Some(q)
                    if error.path.is_empty()
                        && error.message.starts_with(&format!("query '{}': ", q.name)) =>
                {
                    format!("queries[{}]", q.name)
                }
                _ => error.path,
            };
            return vec![struct_ql_issue(
                id,
                document,
                &issue(&path, &error.message, &error.fix),
            )];
        }
    }
    if doc.result == ResultKind::Table {
        return table_order_problems(id, document, &doc);
    }
    Vec::new()
}

fn implicit_output(id: &str, query: &Json) -> Option<Issue> {
    let named = match query.get("output") {
        Some(Json::Str(_)) => true,
        Some(Json::Array(outputs)) => !outputs.is_empty(),
        _ => false,
    };
    if named {
        return None;
    }
    let output = *resolved_outputs(query).first()?;
    let mut names: Vec<&str> = query
        .get("queries")
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(|sub| sub.get("name").and_then(Json::as_str))
        .collect();
    if names.contains(&output) {
        return None;
    }
    names.sort_unstable();
    names.dedup();
    let hint = if names.is_empty() {
        "Add a subquery under 'queries' and remove 'formulas'.".to_owned()
    } else {
        format!(
            "Set 'output' to one of: {}, or remove 'formulas'.",
            names.join(", ")
        )
    };
    Some(Issue::new(
        pointer(&["queries", id, "output"]),
        format!("Query '{id}' has result 'fields', which must output a subquery, but its effective output '{output}' is not a subquery. {hint}"),
    ))
}

fn query_problems(
    scope: &ReadScope,
    surface: &Json,
    faulted: &HashSet<&str>,
    filters: &HashMap<&str, Filters>,
    defaults: &[Selection],
) -> Vec<Issue> {
    let mut problems = Vec::new();
    for (id, query) in surface
        .get("queries")
        .and_then(Json::as_object)
        .unwrap_or_default()
    {
        let result = query.get("result").and_then(Json::as_str);
        if result == Some("fields") {
            problems.extend(implicit_output(id, query));
        }
        let aggregate = match result {
            Some("scalar" | "time_series") => true,
            Some("table") => query
                .get("queries")
                .and_then(Json::as_array)
                .unwrap_or_default()
                .iter()
                .any(|q| {
                    q.get("order")
                        .and_then(Json::as_array)
                        .is_some_and(|terms| !terms.is_empty())
                        || (q.get("signal").and_then(Json::as_str) == Some("metrics")
                            && q.get("having").is_some())
                }),
            _ => false,
        };
        let state = filters.get(id.as_str());
        if matches!(state, Some(Filters::Invalid))
            || !(aggregate
                || matches!(result, Some("fields" | "raw" | "trace"))
                || faulted.contains(id.as_str()))
        {
            continue;
        }
        let document = model_document(query);
        let bound = if matches!(state, Some(Filters::Bind)) {
            DefaultForm::Probe
                .bind(&document, defaults, &*TextParser::shared())
                .ok()
                .and_then(Result::ok)
        } else {
            None
        };
        let ready = state.is_none() || bound.is_some();
        let document = bound.as_ref().unwrap_or(&document);
        let errors = match result {
            Some("fields") => fields_errors(document, ready),
            _ if aggregate && ready => {
                problems.extend(aggregate_problems(id, document, scope));
                continue;
            }
            _ => model_refusal(document).unwrap_or_default(),
        };
        for error in errors {
            problems.push(struct_ql_issue(id, query, &error));
        }
    }
    problems
}

/// A panel's reference to a query: where it is written, what makes it, as its problem names it, the
/// fix its problem gives besides defining the query, and what the panel needs of the query.
struct Reference<'a> {
    at: String,
    by: String,
    query: &'a str,
    fix: &'static str,
    needs: Needs<'a>,
}

/// What a panel needs of a query it reads, once the document defines it.
#[derive(Clone, Copy)]
enum Needs<'a> {
    /// An event layer's: rows it can draw its markers from ([`projects_events`]).
    Events,
    /// A chart's line, area or bar layer's, by its mark: a time series.
    Series(&'a str),
    Fields,
    Stat,
    Trend,
    Bars,
    Table,
    Heatmap,
    Histogram,
    Marker(usize),
    Trace(&'a str),
    Narrative(&'a str),
}

impl Needs<'_> {
    fn unmet(self, panel: &str, query: &str, document: &Json) -> Option<String> {
        let result = document
            .get("result")
            .and_then(Json::as_str)
            .unwrap_or_default();
        let fields = result == "fields";
        let step = document.get("step").and_then(Json::as_str);
        match self {
            Needs::Events => (!projects_events(document)).then(|| {
                format!("Event query '{query}' must return 'raw' logs or traces. In its output subquery, select [timestamp, text label field, optional end field] in that order. Use an RFC 3339 timestamp field or trace 'duration' (ms) for the end.")
            }),
            Needs::Series(mark) => (result != "time_series").then(|| {
                format!("Panel '{panel}' is a chart whose '{mark}' layer requires a 'time_series' query, but query '{query}' returns '{result}'. Change query '{query}' to result 'time_series' with a 'step', or use a different panel type.")
            }),
            Needs::Fields if !fields => Some(format!("Panel '{panel}' is a fields panel and requires a 'fields' query, but query '{query}' returns '{result}'. Change query '{query}' to result 'fields' or use a different panel type.")),
            Needs::Stat => (result != "scalar").then(|| {
                format!("Panel '{panel}' is a stat and requires a 'scalar' query, but query '{query}' returns '{result}'. Change query '{query}' to result 'scalar' or use a panel type that accepts '{result}'.")
            }),
            Needs::Trend => (result != "time_series").then(|| {
                format!("Panel '{panel}' trend requires a 'time_series' query, but query '{query}' returns '{result}'. Change query '{query}' to result 'time_series' or remove 'trend'.")
            }),
            Needs::Bars => match result {
                "table" => None,
                "scalar" => query_group_by(document)?.is_empty().then(|| {
                    format!("Panel '{panel}' is a bars panel over ungrouped scalar query '{query}'. Add 'groupBy' to query '{query}', or use a 'stat' panel for a single ungrouped number.")
                }),
                _ => Some(format!("Panel '{panel}' is a bars panel and requires a 'table' or grouped 'scalar' query, but query '{query}' returns '{result}'. Change query '{query}' to 'table' or grouped 'scalar', or use a different panel type.")),
            },
            Needs::Table => (!matches!(result, "raw" | "table")).then(|| {
                format!("Panel '{panel}' is a table and requires a 'raw' or 'table' query, but query '{query}' returns '{result}'. Change query '{query}' to 'raw' or 'table', or use a panel type that accepts '{result}'.")
            }),
            Needs::Heatmap if result != "distribution" => Some(format!("Panel '{panel}' is a heatmap and requires a time-bucketed 'distribution' query, but query '{query}' returns '{result}'. Change query '{query}' to result 'distribution' with 'field', 'buckets', and 'step'.")),
            Needs::Heatmap => step.is_none().then(|| {
                format!("Panel '{panel}' is a heatmap, which requires 'step' on distribution query '{query}' (for example \"step\": \"5m\"). Add 'step' to the query or use a 'histogram' panel instead.")
            }),
            Needs::Histogram if result != "distribution" => Some(format!("Panel '{panel}' is a histogram and requires a 'distribution' query, but query '{query}' returns '{result}'. Change query '{query}' to result 'distribution' with 'field' and 'buckets'.")),
            Needs::Histogram => step.map(|step| {
                format!("Panel '{panel}' is a histogram and expects a range-wide 'distribution' query without 'step', but query '{query}' sets 'step': '{step}'. Remove 'step' from query '{query}' or use a 'heatmap' panel instead.")
            }),
            Needs::Marker(index) => (result != "scalar").then(|| {
                format!("Panel '{panel}' marker {index} requires a 'scalar' query, but query '{query}' returns '{result}'. Change query '{query}' to result 'scalar' or use a fixed numeric 'value'.")
            }),
            Needs::Trace(kind) => (!matches!(result, "trace" | "raw")).then(|| {
                format!("Panel '{panel}' is a '{kind}' panel and requires a 'trace' or 'raw' query, but query '{query}' returns '{result}'. Point panel '{panel}' at a 'trace' query or a 'raw' query selecting 'trace_id' with 'pick'.")
            }),
            Needs::Narrative(token) => fields.then(|| {
                format!("Panel '{panel}' narrative token '{{{{{token}}}}}' reads query '{query}' with result '{result}', which narrative panels cannot read. Use a query returning scalar, table, time_series, raw instead.")
            }),
            Needs::Fields => {
                let output = output_sub_query(document)?;
                let name = output.get("name").and_then(Json::as_str).unwrap_or_default();
                let named = output
                    .get("select")
                    .and_then(Json::as_array)
                    .is_some_and(|fields| !fields.is_empty());
                (!named).then(|| {
                    format!("Panel '{panel}' is a fields panel, and query '{query}' names no fields: without 'select' it reads every field of every row it matches. Name the fields to show in 'select' on its output '{name}', for example [\"http.route\", \"service.name\"].")
                })
            }
        }
    }
}

pub(super) fn resolved_outputs(query: &Json) -> Vec<&str> {
    let names = |key: &str| {
        query
            .get(key)
            .and_then(Json::as_array)
            .unwrap_or_default()
            .iter()
            .filter_map(|item| item.get("name").and_then(Json::as_str))
    };
    match query.get("output") {
        Some(Json::Str(output)) => vec![output.as_str()],
        Some(Json::Array(outputs)) if !outputs.is_empty() => {
            outputs.iter().filter_map(Json::as_str).collect()
        }
        _ => names("formulas")
            .next_back()
            .or_else(|| names("queries").next())
            .into_iter()
            .collect(),
    }
}

pub(super) fn output_sub_query(query: &Json) -> Option<&Json> {
    let output = *resolved_outputs(query).first()?;
    query
        .get("queries")
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .find(|sub| sub.get("name").and_then(Json::as_str) == Some(output))
}

fn projects_events(query: &Json) -> bool {
    let outputs = resolved_outputs(query);
    if query.get("result").and_then(Json::as_str) != Some("raw") || outputs.len() != 1 {
        return false;
    }
    let Some(sub) = query
        .get("queries")
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .find(|sub| sub.get("name").and_then(Json::as_str) == Some(outputs[0]))
    else {
        return false;
    };
    let signal = match sub.get("signal").and_then(Json::as_str) {
        Some("logs") => Signal::Logs,
        Some("traces") => Signal::Traces,
        _ => return false,
    };
    let selected: Vec<&str> = sub
        .get("select")
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(Json::as_str)
        .collect();
    let (label, end) = match selected[..] {
        ["timestamp", label] => (label, None),
        ["timestamp", label, end] => (label, Some(end)),
        _ => return false,
    };
    let repeated = (1..selected.len()).any(|i| selected[..i].contains(&selected[i]));
    let not_one_field = selected.iter().any(|f| ["*", "attributes", ""].contains(f));
    if repeated || not_one_field {
        return false;
    }
    let kind = |name: &str| resolve_field(signal, name).map(|field| field.kind);
    matches!(
        kind(label),
        Ok(FieldKind::String | FieldKind::Attribute | FieldKind::Kind | FieldKind::Status)
    ) && match end {
        None | Some("duration") => true,
        Some(end) => matches!(kind(end), Ok(FieldKind::String | FieldKind::Attribute)),
    }
}

fn narrative_tokens(markdown: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut rest = markdown;
    while let Some(start) = rest.find("{{") {
        let inner = &rest[start + 2..];
        let end = inner.find(['{', '}']).unwrap_or(inner.len());
        match inner[end..].strip_prefix("}}") {
            Some(after) => {
                tokens.push(&inner[..end]);
                rest = after;
            }
            None => rest = &rest[start + 1..],
        }
    }
    tokens
}

const FORMATTERS: [&str; 9] = [
    "number", "compact", "pct", "duration", "rate", "bytes", "time", "date", "delta",
];

fn narrative_parts(raw: &str) -> Option<(&str, Option<&str>)> {
    let mut parts = raw.split('|').map(strip);
    let value = parts.next()?;
    let formatter = parts.next();
    parts.next().is_none().then_some((value, formatter))
}

fn narrative_references<'a>(panel: &str, markdown: &'a str) -> Vec<Result<Reference<'a>, Issue>> {
    let at = pointer(&["panels", panel, "markdown"]);
    let mut references = Vec::new();
    for token in narrative_tokens(markdown) {
        let raw = strip(token);
        let by = format!("Panel '{panel}' narrative token '{{{{{raw}}}}}'");
        let syntax = "Write '{{query.value}}' or '{{query.value | formatter}}'.";
        if raw.is_empty() {
            references.push(Err(Issue::new(
                &at,
                format!("Panel '{panel}' contains an empty narrative token '{{{{}}}}'. {syntax}"),
            )));
            continue;
        }
        let Some((value, formatter)) = narrative_parts(raw) else {
            references.push(Err(Issue::new(
                &at,
                format!("{by} has more than one '|'. {syntax}"),
            )));
            continue;
        };
        if let Some(fmt) = formatter.filter(|fmt| !FORMATTERS.contains(fmt)) {
            let hint = did_you_mean(fmt, &FORMATTERS.map(str::to_owned));
            references.push(Err(Issue::new(
                &at,
                format!(
                    "{by} uses unknown formatter '{fmt}'.{hint} Use one of: {}.",
                    FORMATTERS.join(", ")
                ),
            )));
        }
        if let Some((query, _)) = value.split_once('.') {
            references.push(Ok(Reference {
                at: at.clone(),
                query,
                by,
                fix: "fix the token",
                needs: Needs::Narrative(raw),
            }));
        } else {
            references.push(Err(Issue::new(&at, format!("{by} must include both query and value (for example '{{{{errors.max | pct}}}}')."))));
        }
    }
    references
}

pub(super) fn narrative_queries(markdown: &str) -> impl Iterator<Item = &str> {
    narrative_tokens(markdown).into_iter().filter_map(|token| {
        let (value, _) = narrative_parts(token)?;
        value.split_once('.').map(|(query, _)| query)
    })
}

fn panel_references<'a>(id: &str, panel: &'a Json) -> Vec<Result<Reference<'a>, Issue>> {
    const PICK: &str = "pick an existing query";
    let at = pointer(&["panels", id]);
    let by = format!("Panel '{id}'");
    let text = |owner: &'a Json, key: &str| owner.get(key).and_then(Json::as_str);
    let items = |key: &str| panel.get(key).and_then(Json::as_array).unwrap_or_default();
    let mut references = Vec::new();
    let mut add =
        |query: Option<&'a str>, at: String, by: String, fix: &'static str, needs: Needs<'a>| {
            references.extend(query.map(|query| {
                Ok(Reference {
                    at,
                    by,
                    query,
                    fix,
                    needs,
                })
            }));
        };
    match text(panel, "type") {
        Some("stat") => {
            add(
                text(panel, "query"),
                child(&at, "query"),
                by.clone(),
                PICK,
                Needs::Stat,
            );
            add(
                text(panel, "trend"),
                child(&at, "trend"),
                format!("{by} trend"),
                PICK,
                Needs::Trend,
            );
        }
        Some("chart") => {
            for (index, layer) in items("layers").iter().enumerate() {
                let layer_at = child(&child(&at, "layers"), &index.to_string());
                match text(layer, "mark") {
                    Some("event") => add(
                        text(layer, "query"),
                        layer_at,
                        format!("{by} event layer {index}"),
                        PICK,
                        Needs::Events,
                    ),
                    Some(mark @ ("line" | "area" | "bar")) => add(
                        text(layer, "query"),
                        child(&layer_at, "query"),
                        format!("{by} layer {index}"),
                        PICK,
                        Needs::Series(mark),
                    ),
                    _ => {}
                }
            }
        }
        Some("histogram") => {
            add(
                text(panel, "query"),
                child(&at, "query"),
                by.clone(),
                PICK,
                Needs::Histogram,
            );
            for (index, marker) in items("markers").iter().enumerate() {
                add(
                    text(marker, "query"),
                    child(&child(&child(&at, "markers"), &index.to_string()), "query"),
                    format!("{by} marker {index}"),
                    PICK,
                    Needs::Marker(index),
                );
            }
        }
        Some("narrative") => {
            return narrative_references(id, text(panel, "markdown").unwrap_or_default());
        }
        Some(kind @ ("bars" | "table" | "heatmap" | "trace.waterfall" | "trace.flamegraph")) => {
            let needs = match kind {
                "bars" => Needs::Bars,
                "table" => Needs::Table,
                "heatmap" => Needs::Heatmap,
                _ => Needs::Trace(kind),
            };
            add(text(panel, "query"), child(&at, "query"), by, PICK, needs);
        }
        Some("fields") => {
            add(
                text(panel, "query"),
                child(&at, "query"),
                by,
                PICK,
                Needs::Fields,
            );
        }
        _ => {}
    }
    references
}

fn did_you_mean(name: &str, names: &[String]) -> String {
    let length = name.chars().count();
    let near: Vec<String> = names
        .iter()
        .filter(|candidate| {
            let other = candidate.chars().count();
            2.0 * length.min(other) as f64 / (length + other) as f64 >= 0.6
        })
        .cloned()
        .collect();
    struct_ql::validate::did_you_mean(name, &near)
        .strip_prefix("did you mean ")
        .and_then(|close| close.strip_suffix("? "))
        .map(|close| format!(" Did you mean {close}?"))
        .unwrap_or_default()
}

/// A repeated section: its title, its copies at most (`max`) and the panels placed first in it.
type Repeated<'a> = (&'a str, usize, Vec<&'a str>);

fn continuous(field: &str) -> Option<(Signal, &'static str)> {
    [Signal::Traces, Signal::Logs, Signal::Metrics]
        .into_iter()
        .find_map(
            |signal| match resolve_field(signal, field).map(|field| field.kind) {
                Ok(FieldKind::Number) => Some((signal, "number")),
                Ok(FieldKind::Time) => Some((signal, "time")),
                _ => None,
            },
        )
}

fn placed<'a>(
    surface: &'a Json,
    problems: &mut Vec<Issue>,
) -> (HashMap<&'a str, String>, Vec<Repeated<'a>>) {
    fn items<'a>(owner: &'a Json, key: &str) -> &'a [Json] {
        owner.get(key).and_then(Json::as_array).unwrap_or_default()
    }
    /// `owner`'s rows, at `at`, then each of its sections': the repeated sections among them.
    fn arrange<'a>(
        owner: &'a Json,
        at: &str,
        panels: &[String],
        variables: &[String],
        declared: &[Json],
        placed: &mut HashMap<&'a str, String>,
        problems: &mut Vec<Issue>,
    ) -> Vec<Repeated<'a>> {
        let title = owner
            .get("title")
            .and_then(Json::as_str)
            .unwrap_or_default();
        let repeat = owner.get("repeat");
        if let Some(name) = repeat
            .and_then(|repeat| repeat.get("variable"))
            .and_then(Json::as_str)
        {
            let at = child(&child(at, "repeat"), "variable");
            let field = declared
                .iter()
                .find(|variable| variable.get("name").and_then(Json::as_str) == Some(name))
                .map(|variable| {
                    variable
                        .get("field")
                        .and_then(Json::as_str)
                        .unwrap_or_default()
                });
            match field {
                None => problems.push(Issue::new(
                    at,
                    format!(
                        "Section '{title}' repeats over undefined variable '{name}'.{} Declare '{name}' under top-level 'variables', or repeat over a declared variable.",
                        did_you_mean(name, variables)
                    ),
                )),
                Some(field) => problems.extend(continuous(field).map(|(signal, kind)| {
                    Issue::new(
                        at,
                        format!(
                            "Section '{title}' repeats over variable '{name}', whose field '{field}' is a {kind} on {}, so its values aren't discrete. Repeat over a variable whose field has discrete values, such as service.name.",
                            signal.as_str()
                        ),
                    )
                })),
            }
        }
        let mut holder = repeat.map(|repeat| {
            let most = match repeat.get("max") {
                Some(Json::Int(most)) => *most as usize,
                Some(Json::Float(most)) => *most as usize,
                _ => 0,
            };
            (title, most, Vec::new())
        });
        let mut place = |id: &'a str, at: String| {
            if !panels.iter().any(|panel| panel == id) {
                problems.push(Issue::new(
                    at,
                    format!(
                        "Layout references unknown panel '{id}'.{} Define '{id}' under top-level 'panels' or remove it from the layout.",
                        did_you_mean(id, panels)
                    ),
                ));
            } else if let Some(first) = placed.get(id) {
                problems.push(Issue::new(
                    at,
                    format!("Panel '{id}' appears more than once in the layout (first at {first}). Place each panel in the layout only once."),
                ));
            } else {
                placed.insert(id, at);
                if let Some((_, _, held)) = holder.as_mut() {
                    held.push(id);
                }
            }
        };
        let layout = child(at, "layout");
        for (row_index, row) in items(owner, "layout").iter().enumerate() {
            let row_at = child(&layout, &row_index.to_string());
            for (cell_index, cell) in row.as_array().unwrap_or_default().iter().enumerate() {
                let cell_at = child(&row_at, &cell_index.to_string());
                match cell {
                    Json::Str(cell) => place(cell.split(':').next().unwrap_or_default(), cell_at),
                    stack => {
                        let stack_at = child(&cell_at, "stack");
                        for (index, id) in items(stack, "stack").iter().enumerate() {
                            if let Some(id) = id.as_str() {
                                place(id, child(&stack_at, &index.to_string()));
                            }
                        }
                    }
                }
            }
        }
        let mut repeated: Vec<Repeated<'a>> = holder.into_iter().collect();
        let sections = child(at, "sections");
        for (index, section) in items(owner, "sections").iter().enumerate() {
            let at = child(&sections, &index.to_string());
            repeated.extend(arrange(
                section, &at, panels, variables, declared, placed, problems,
            ));
        }
        repeated
    }
    let panels: Vec<String> = surface
        .get("panels")
        .and_then(Json::as_object)
        .unwrap_or_default()
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    let mut variables: Vec<String> = items(surface, "variables")
        .iter()
        .filter_map(|variable| variable.get("name").and_then(Json::as_str))
        .map(str::to_owned)
        .collect();
    variables.sort_unstable();
    variables.dedup();
    let declared = items(surface, "variables");
    let mut placed = HashMap::new();
    let mut repeated = arrange(
        surface,
        "",
        &panels,
        &variables,
        declared,
        &mut placed,
        problems,
    );
    for (index, tab) in items(surface, "tabs").iter().enumerate() {
        let at = child("/tabs", &index.to_string());
        repeated.extend(arrange(
            tab,
            &at,
            &panels,
            &variables,
            declared,
            &mut placed,
            problems,
        ));
    }
    (placed, repeated)
}

fn tab_titles(surface: &Json) -> Vec<Issue> {
    let mut problems = Vec::new();
    let mut seen: Vec<(String, usize)> = Vec::new();
    let tabs = surface
        .get("tabs")
        .and_then(Json::as_array)
        .unwrap_or_default();
    for (index, tab) in tabs.iter().enumerate() {
        let title = tab.get("title").and_then(Json::as_str).unwrap_or_default();
        let key: String = strip(title)
            .chars()
            .map(|c| {
                if isprintable(c) {
                    casefold(c.encode_utf8(&mut [0; 4]))
                } else {
                    c.into()
                }
            })
            .collect();
        let at = pointer(&["tabs", &index.to_string(), "title"]);
        if key.is_empty() {
            problems.push(Issue::new(
                at,
                "A tab's title can't be blank. Name the tab.",
            ));
        } else if let Some((_, first)) = seen.iter().find(|(other, _)| *other == key) {
            problems.push(Issue::new(
                at,
                format!("Tab title '{title}' is already the title of tab {first} (ignoring case and surrounding spaces). Give each tab its own title, so a link can name it."),
            ));
        } else {
            seen.push((key, index));
        }
    }
    problems
}

fn repeated_limits(
    surface: &Json,
    repeated: &[Repeated<'_>],
    reads: &HashMap<&str, HashSet<&str>>,
) -> Vec<Issue> {
    if repeated.is_empty() {
        return Vec::new();
    }
    let ids = |key: &str| {
        surface
            .get(key)
            .and_then(Json::as_object)
            .unwrap_or_default()
            .iter()
            .map(|(id, _)| id.as_str())
    };
    let copies: HashMap<&str, usize> = repeated
        .iter()
        .flat_map(|(_, most, panels)| panels.iter().map(move |id| (*id, *most)))
        .collect();
    let mut in_repeat: HashMap<&str, usize> = HashMap::new();
    for (_, most, panels) in repeated {
        let read: HashSet<&str> = panels
            .iter()
            .filter_map(|id| reads.get(*id))
            .flatten()
            .copied()
            .collect();
        for query in read {
            *in_repeat.entry(query).or_default() += most;
        }
    }
    let elsewhere: HashSet<&str> = ids("panels")
        .filter(|id| !copies.contains_key(*id))
        .filter_map(|id| reads.get(id))
        .flatten()
        .copied()
        .collect();
    let panels: usize = ids("panels")
        .map(|id| copies.get(id).copied().unwrap_or(1))
        .sum();
    let queries: usize = ids("queries")
        .map(|id| {
            in_repeat.get(id).copied().unwrap_or_default()
                + usize::from(elsewhere.contains(id) || !in_repeat.contains_key(id))
        })
        .sum();
    let named = repeated
        .iter()
        .map(|(title, most, _)| format!("'{title}' up to {most}"))
        .collect::<Vec<_>>()
        .join(", ");
    [
        (
            panels,
            MAX_PANELS,
            "panels",
            "panels, counting each panel of a repeated section once per copy",
        ),
        (
            queries,
            MAX_QUERIES,
            "queries",
            "queries, counting each query a repeated section reads once per copy",
        ),
    ]
    .into_iter()
    .filter(|(count, limit, _, _)| count > limit)
    .map(|(count, limit, key, what)| {
        Issue::new(
            pointer(&[key]),
            format!("The dashboard draws {count} {what} (repeated sections: {named}); a dashboard holds at most {limit}. Lower a repeated section's 'max', or remove {key}."),
        )
    })
    .collect()
}

enum Filters {
    Bind,
    Invalid,
}

fn syntax_diagnostic(expanded: &str) -> Option<String> {
    match TextParser::shared().filter(expanded) {
        Err(ParseFailure::Syntax(error)) => Some(issue("", &error.message, &error.fix)),
        _ => None,
    }
}

pub(super) struct Variable<'a> {
    name: &'a str,
    pub field: &'a str,
    multi: bool,
    concrete: bool,
    at: String,
    pub used_on: Vec<(Signal, &'a str)>,
}

impl Variable<'_> {
    pub(super) fn picker_problem(&self, catalog: Option<&dyn Catalog>) -> Option<Issue> {
        let Self { name, field, .. } = self;
        let problem = |error: struct_ql::ConditionError| issue("", &error.message, &error.fix);
        let message = if self.used_on.is_empty() {
            let mut first = None;
            for signal in [Signal::Traces, Signal::Logs, Signal::Metrics] {
                let error = resolve_field(signal, field).err()?;
                first.get_or_insert(error);
            }
            format!(
                "Variable '{name}' picker field '{field}' isn't a telemetry field: {}.",
                problem(first?)
            )
        } else {
            self.used_on.iter().find_map(|(signal, id)| {
                let known = catalog.and_then(|c| c.fields(*signal));
                let error = resolve_known(*signal, field, known).err()?;
                Some(format!("Variable '{name}' picker field '{field}' can't be read on {} (query '{id}' uses '${name}'): {}.", signal.as_str(), problem(error)))
            })?
        };
        Some(Issue::new(child(&self.at, "field"), message))
    }
}

fn variable_problems<'a>(
    surface: &'a Json,
    defaults: &[Selection],
    problems: &mut Vec<Issue>,
    warnings: &mut Vec<Issue>,
) -> (HashMap<&'a str, Filters>, Vec<Variable<'a>>) {
    let mut declared = Vec::<Variable>::new();
    for (index, variable) in surface
        .get("variables")
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        let name = variable
            .get("name")
            .and_then(Json::as_str)
            .unwrap_or_default();
        let at = pointer(&["variables", &index.to_string()]);
        let multi = variable.get("multi") == Some(&Json::Bool(true));
        if declared.iter().any(|first| first.name == name) {
            problems.push(Issue::new(
                child(&at, "name"),
                format!("Duplicate variable name '{name}'. Give each variable under 'variables' a unique name."),
            ));
        } else {
            declared.push(Variable {
                name,
                field: variable
                    .get("field")
                    .and_then(Json::as_str)
                    .unwrap_or_default(),
                multi,
                concrete: matches!(variable.get("default"), Some(v) if v != &Json::Null && v.as_str() != Some("all")),
                at: at.clone(),
                used_on: Vec::new(),
            });
        }
        if !multi && matches!(variable.get("default"), Some(Json::Array(_))) {
            problems.push(Issue::new(
                child(&at, "default"),
                format!("Variable '{name}' is single-select but its default is a list. Use a single value (or 'all') as the default, or set 'multi': true on variable '{name}'."),
            ));
        }
    }
    let names: Vec<_> = declared.iter().map(|v| v.name.to_owned()).collect();
    let mut filters = HashMap::new();
    let mut expansions = Vec::new();
    let mut complete = true;
    for (qid, query) in surface
        .get("queries")
        .and_then(Json::as_object)
        .unwrap_or_default()
    {
        let id = qid.as_str();
        let mut failed = Vec::new();
        for (index, sub) in query
            .get("queries")
            .and_then(Json::as_array)
            .unwrap_or_default()
            .iter()
            .enumerate()
        {
            let Some(text) = sub
                .get("filter")
                .and_then(Json::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let at = || pointer(&["queries", id, "queries", &index.to_string(), "filter"]);
            let length = text.chars().count();
            if length > MAX_FILTER_CHARS {
                problems.push(Issue::new(at(), format!("Query '{id}' filter is {length} characters long (limit {MAX_FILTER_CHARS}). Shorten the filter expression.")));
                filters.insert(id, Filters::Invalid);
                continue;
            }
            if let Err(error) = guard(text, "filter") {
                problems.push(Issue::new(
                    at(),
                    format!("Query '{id}' filter: {}.", error.hint),
                ));
                filters.insert(id, Filters::Invalid);
                continue;
            }
            let Ok(refs) = filter_variables(text) else {
                complete = false;
                problems.push(Issue::new(
                    at(),
                    format!(
                        "Query '{id}' filter variables could not be checked. Simplify the filter."
                    ),
                ));
                filters.insert(id, Filters::Invalid);
                continue;
            };
            if refs.is_empty() {
                continue;
            }
            let mut seen = HashSet::new();
            let mut concrete = true;
            let signal = sub
                .get("signal")
                .and_then(Json::as_str)
                .and_then(Signal::parse);
            for reference in &refs {
                let name = &reference.name;
                let Some(var) = declared.iter_mut().find(|var| var.name == name) else {
                    if seen.insert((name, "")) {
                        problems.push(Issue::new(at(), format!("Query '{id}' references undefined variable '${name}'.{} Declare '{name}' under top-level 'variables' or replace it with a literal value.", did_you_mean(name, &names))));
                        filters.insert(id, Filters::Invalid);
                    }
                    continue;
                };
                concrete &= var.concrete;
                if let Some(signal) = signal {
                    if !var.used_on.iter().any(|(known, _)| *known == signal) {
                        var.used_on.push((signal, id));
                    }
                }
                if seen.insert((name, reference.position.as_str())) {
                    if let Some(message) = position_problem(id, reference, var.multi) {
                        problems.push(Issue::new(at(), message));
                        filters.insert(id, Filters::Invalid);
                    }
                }
            }
            let unparsed = refs
                .iter()
                .any(|r| r.position == VariablePosition::Unparsed);
            let state = filters.entry(id).or_insert(Filters::Bind);
            if matches!(state, Filters::Invalid) {
                continue;
            }
            let Some(signal) = signal else {
                continue;
            };
            let expanded = match expand_default_filter(text, &refs, defaults, signal) {
                Ok(Ok(expanded)) => expanded,
                Ok(Err(message)) => {
                    failed.push(Issue::new(at(), format!("Query '{id}' {message}")));
                    continue;
                }
                Err(_) => {
                    failed.push(Issue::new(at(), format!("Query '{id}' filter variables could not be checked. Simplify the filter.")));
                    continue;
                }
            };
            if unparsed {
                let diagnostic = if concrete {
                    syntax_diagnostic(&expanded)
                } else {
                    None
                };
                let problem = match diagnostic {
                    Some(message) => format!("Query '{id}': {message}"),
                    None => format!("Query '{id}' has an invalid filter. Fix its syntax before binding variables."),
                };
                problems.push(Issue::new(at(), problem));
                *state = Filters::Invalid;
            }
        }
        if !failed.is_empty() && !matches!(filters.get(id), Some(Filters::Invalid)) {
            expansions.extend(failed);
            filters.insert(id, Filters::Invalid);
        }
    }
    if complete {
        for variable in &declared {
            problems.extend(variable.picker_problem(None));
            if variable.used_on.is_empty() {
                let name = variable.name;
                warnings.push(Issue::new(
                    child(&variable.at, "name"),
                    format!("Variable '{name}' is declared under 'variables' but never referenced as '${name}' in any query filter. Reference '${name}' in a filter or remove the unused variable."),
                ));
            }
        }
    }
    problems.extend(expansions);
    (filters, declared)
}

fn references<'a>(
    surface: &'a Json,
    warnings: &mut Vec<Issue>,
    faulted: &mut HashSet<&'a str>,
) -> Vec<Issue> {
    let entries = |key: &str| {
        surface
            .get(key)
            .and_then(Json::as_object)
            .unwrap_or_default()
    };
    let queries = entries("queries");
    let defined: Vec<String> = queries.iter().map(|(id, _)| id.clone()).collect();
    let mut referenced = HashSet::new();
    let mut reads: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut problems = Vec::new();
    for (id, panel) in entries("panels") {
        for reference in panel_references(id, panel) {
            let Reference {
                at,
                by,
                query,
                fix,
                needs,
            } = match reference {
                Ok(reference) => reference,
                Err(issue) => {
                    problems.push(issue);
                    continue;
                }
            };
            match queries.iter().find(|(name, _)| name == query) {
                Some((_, document)) => {
                    referenced.insert(query);
                    reads.entry(id.as_str()).or_default().insert(query);
                    if let Some(problem) = needs.unmet(id, query, document) {
                        if !matches!(needs, Needs::Events) {
                            faulted.insert(query);
                        }
                        problems.push(Issue::new(at, problem));
                    }
                }
                None => problems.push(Issue::new(
                    at,
                    format!(
                        "{by} references unknown query '{query}'.{} Define '{query}' under top-level 'queries' or {fix}.",
                        did_you_mean(query, &defined)
                    ),
                )),
            }
        }
    }
    for id in &defined {
        if !referenced.contains(id.as_str()) {
            warnings.push(Issue::new(
                pointer(&["queries", id]),
                format!("Query '{id}' is defined under 'queries' but not referenced by any panel. Reference it from a panel or remove the unused query."),
            ));
        }
    }
    let (placed, repeated) = placed(surface, &mut problems);
    problems.extend(tab_titles(surface));
    problems.extend(repeated_limits(surface, &repeated, &reads));
    let (place, holder) = if surface.get("tabs").is_some() {
        ("any tab", "a tab")
    } else {
        ("'layout' or 'sections'", "the layout")
    };
    for (id, _) in entries("panels") {
        if !placed.contains_key(id.as_str()) {
            warnings.push(Issue::new(
                pointer(&["panels", id]),
                format!("Panel '{id}' is defined under 'panels' but not placed in {place}. Add '{id}' to {holder} or remove the unused panel."),
            ));
        }
    }
    problems
}

/// Check what the storage needs of a parsed document. Err: every problem of the first stage that
/// has any.
pub fn check(surface: &Json, scope: &ReadScope) -> Result<Checked, Vec<Issue>> {
    check_with_warnings(surface, scope)
        .map(|result| result.checked)
        .map_err(|(problems, _)| problems)
}

pub(super) struct Validated<'a> {
    pub checked: Checked,
    pub variables: Vec<Variable<'a>>,
    pub defaults: Vec<Selection>,
    pub bindings: HashSet<&'a str>,
}

/// [`check`], whose refusal also carries the warnings the check gave by then, as the save answers
/// it: none before the variables, the header's, the variables' and the references' with them.
pub(super) fn check_with_warnings<'a>(
    surface: &'a Json,
    scope: &ReadScope,
) -> Result<Validated<'a>, (Vec<Issue>, Vec<Issue>)> {
    let Json::Object(_) = surface else {
        return Err((
            vec![Issue::new(
                "",
                "Dashboard must be a JSON object starting with {\"format\": \"struct.dashboard/v1\", ...}.",
            )],
            Vec::new(),
        ));
    };
    let disallowed = disallowed(surface);
    if !disallowed.is_empty() {
        return Err((disallowed, Vec::new()));
    }
    let unreadable = unreadable(surface);
    if !unreadable.is_empty() {
        return Err((unreadable, Vec::new()));
    }
    let mut found = Found::default();
    object("", surface, &DASHBOARD, &mut found);
    if !found.issues.is_empty() {
        return Err((found.issues, Vec::new()));
    }
    let too_large = too_large(surface);
    if !too_large.is_empty() {
        return Err((too_large, Vec::new()));
    }
    let text = |key: &str| surface.get(key).and_then(Json::as_str).map(str::to_owned);
    let mut warnings: Vec<Issue> = READONLY_HEADER_KEYS
        .into_iter()
        .filter(|key| !matches!(surface.get(key), None | Some(Json::Null)))
        .map(|key| {
            Issue::new(
                pointer(&[key]),
                format!(
                    "Header field '{key}' is server-managed (read-only) and will be set by Struct on save. Omit '{key}' when creating or updating a dashboard."
                ),
            )
        })
        .collect();
    let mut problems = Vec::new();
    let defaults = default_selections(surface.get("variables"));
    let (filters, variables) = variable_problems(surface, &defaults, &mut problems, &mut warnings);
    let mut faulted = HashSet::new();
    let panel_problems = references(surface, &mut warnings, &mut faulted);
    problems.extend(query_problems(
        scope, surface, &faulted, &filters, &defaults,
    ));
    problems.extend(panel_problems);
    if !problems.is_empty() {
        return Err((problems, warnings));
    }
    let checked = Checked {
        id: text("id"),
        title: text("title").unwrap_or_default(),
        folder: text("folder"),
        panels: surface
            .get("panels")
            .and_then(Json::as_object)
            .unwrap_or_default()
            .to_vec(),
        warnings,
    };
    Ok(Validated {
        checked,
        variables,
        defaults,
        bindings: filters.into_keys().collect(),
    })
}

/// The header fields kept beside the text, never in it: present in the document, they are ignored.
/// The save's last warnings, after the panel run's.
pub fn stored_elsewhere(surface: &Json) -> Vec<Issue> {
    STORED_ELSEWHERE
        .into_iter()
        .filter(|(key, _)| surface.get(key).is_some())
        .map(|(key, reason)| {
            Issue::new(
                pointer(&[key]),
                format!("'{key}' in the document is ignored. {reason}; omit '{key}'."),
            )
        })
        .collect()
}
