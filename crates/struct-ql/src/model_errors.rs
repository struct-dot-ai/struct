//! A query document's model refusals as the hosted API words them: Pydantic's checks of
//! `contract.QueryDoc` and the models under it, and `errors.pydantic_issues`, which turns each into
//! `path: problem; fix`.
//!
//! [`query_document_issues`] walks the document as Pydantic validates it: each model's fields in
//! their order (a missing required field, a value of the wrong type with Pydantic's lax conversions,
//! a string's length and pattern, a literal, a list's length and each item, a nested model), then the
//! keys the model doesn't have, in the document's order; a model's own validator runs only when its
//! fields passed (`Query._signal_shape`, `Range._one_form`, and the field validators such as a
//! duration's bound). The first 20 refusals are worded as `pydantic_issues` words them. An empty
//! answer means the fields pass; the document's own validator (`QueryDoc._shape`) is the caller's.
//!
//! [`query_doc_errors`] is the same walk of `QueryDoc.model_validate(document)` itself, as the
//! dashboard variables' binder validates a document ([`crate::dashboards::variables`]): its errors
//! as `ValidationError.errors()` lists them, rooted at the document and with its `kind` checked as a
//! field, each validator's own error with the value it checked and a discriminator's with the tags
//! it takes.
//!
//! A derived field's `extract` pattern is checked as `derived.check_pattern` checks it
//! ([`crate::derived::check_pattern`]), and a range time given as a Unix timestamp is read as
//! Pydantic reads one ([`crate::contract::AwareTime::from_unix`]).
//!
//! Refused as unsupported where this port can't tell Pydantic's answer: an `extract` pattern whose
//! repetitions expand past 2^128 items, a range time that is text this port doesn't read (the
//! date parser's own words), a range anchored to a deployment where the caller has no deployments
//! to look one up in ([`query_document_issues_with`] checks one for a caller that has), a map's
//! key that its checks refuse, a whole number past what this port reads, and a few rare forms of a
//! value (an integer as text with `_` or an exponent, a boolean as a fractional number).

use crate::contract::{is_deployment_id, is_name, Duration, MAX_DEPLOYMENT_NTH};
use crate::errors::{ConditionError, Fail, Refusal};
use crate::json::Json;
use crate::monitor_conditions::issue;
use crate::parse::percentile_level;
use crate::pyfmt::{float_repr, str_repr, strip};
use crate::scope::Words;

/// `errors.pydantic_issues`' limit.
const LIMIT: usize = 20;
const MAX_DURATION_SECONDS: i128 = 366 * 86_400;
const MAX_CURSOR_CHARS: usize = 16_384;
const MAX_TRACE_ID_CHARS: usize = 128;
const MAX_TOP_GROUPS: i128 = 100;
const MAX_DERIVED: usize = 8;
const MAX_PATTERN_CHARS: usize = 256;
const MAX_MAP_ENTRIES: usize = 200;
const MAX_MAP_TEXT: usize = 128;
const NAME_PATTERN: &str = "^[A-Za-z][A-Za-z0-9_]{0,31}$";
const DERIVED_NAME_PATTERN: &str = "^#[A-Za-z][A-Za-z0-9_]{0,31}$";
const DURATION_PATTERN: &str = "^[1-9][0-9]*(s|m|h|d)$";
const TRACE_ID_PATTERN: &str = "^[A-Za-z0-9_-]+$";
const DEPLOYMENT_ID_PATTERN: &str =
    "^[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}$";
const DEPLOYMENT_REPOSITORY_PATTERN: &str = r"^[^/\s]+/[^/\s]+$";
const MAX_DEPLOYMENT_NAME_CHARS: usize = 255;
const UNITS: [&str; 16] = crate::contract::UNITS;

/// A string's pattern: as Pydantic shows it, and whether a text matches it.
type Pattern = (&'static str, fn(&str) -> bool);

/// One part of an error's location: a key or a list index.
#[derive(Clone, Debug, PartialEq)]
pub enum Loc {
    Key(String),
    Index(usize),
}

/// One of Pydantic's errors: its type, location, message and what its context carries.
#[derive(Clone, Debug)]
struct ModelError {
    kind: &'static str,
    loc: Vec<Loc>,
    msg: String,
    ctx: Ctx,
    /// The value a validator's own error (`value_error`) was raised for; none for Pydantic's.
    input: Option<Json>,
}

/// One error of `ValidationError.errors()`: its type, location and message, and for a validator's
/// own error (`value_error`) the value it checked, the error's `input`, which the hosted API's
/// input-free answers check the message against. Pydantic's own errors never repeat their input,
/// so theirs is not kept, but for a discriminator's (`union_tag_invalid`), whose message repeats
/// the tag sent: its `expected_tags`, the tags the schema takes, which those answers name instead.
#[derive(Clone, Debug, PartialEq)]
pub struct ValidationIssue {
    pub kind: &'static str,
    pub loc: Vec<Loc>,
    pub msg: String,
    pub input: Option<Json>,
    /// `ctx["expected_tags"]` of a `union_tag_invalid` error, as Pydantic writes it
    /// (`'extract', 'map', 'template'`); none for any other error.
    pub expected_tags: Option<&'static str>,
}

#[derive(Clone, Debug)]
enum Ctx {
    None,
    /// A validator's `ConditionError`.
    Cause(ConditionError),
    /// A string's pattern.
    Pattern(&'static str),
    /// A discriminator's tag, and the tags it takes.
    Tag {
        tag: String,
        expected: &'static str,
    },
}

/// What the walk found.
struct Walk {
    errors: Vec<ModelError>,
    /// Why the answer can't be told, once an error before the limit couldn't be.
    unsupported: Option<String>,
    /// The caller looks up the deployment a range is anchored to, so such a range is checked.
    deployments: bool,
}

fn key(name: &str) -> Loc {
    Loc::Key(name.to_string())
}

fn at(loc: &[Loc], part: Loc) -> Vec<Loc> {
    let mut out = loc.to_vec();
    out.push(part);
    out
}

/// `input_free_validation.schema_names(QueryDoc)`: every field name, alias and literal text the
/// models under `QueryDoc` declare. A location part outside these is a key the caller chose, which
/// the hosted API's input-free answers mask.
pub const QUERY_DOC_NAMES: [&str; 93] = [
    "%",
    "1",
    "By",
    "GiBy",
    "KiBy",
    "MiBy",
    "USD",
    "after",
    "aggregation",
    "asc",
    "avg",
    "before",
    "buckets",
    "by",
    "count",
    "count()",
    "cursor",
    "default",
    "deployment",
    "derived",
    "desc",
    "direction",
    "distribution",
    "end",
    "environment",
    "expression",
    "extract",
    "field",
    "fields",
    "filter",
    "formulas",
    "groupBy",
    "h",
    "having",
    "id",
    "increase",
    "kind",
    "last",
    "latest",
    "limit",
    "log",
    "logs",
    "map",
    "max",
    "metric",
    "metrics",
    "min",
    "ms",
    "name",
    "ns",
    "nth",
    "order",
    "other",
    "output",
    "pattern",
    "perEntity",
    "queries",
    "query",
    "range",
    "rate",
    "raw",
    "repository",
    "result",
    "s",
    "scalar",
    "scale",
    "select",
    "shift",
    "signal",
    "space",
    "start",
    "step",
    "struct-condition/0",
    "struct-condition/1",
    "sum",
    "table",
    "template",
    "time",
    "time_series",
    "top",
    "trace",
    "traceId",
    "traceOperators",
    "trace_summary",
    "traces",
    "unit",
    "us",
    "values",
    "version",
    "window",
    "{count}",
    "{count}/min",
    "{count}/s",
];

/// Python's `len()` of a string: its code points.
fn chars(text: &str) -> usize {
    text.chars().count()
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

/// `Literal[...]`'s expected values as Pydantic lists them: `'a', 'b' or 'c'`.
fn expected(values: &[&str]) -> String {
    let quoted: Vec<String> = values.iter().map(|v| format!("'{v}'")).collect();
    match quoted.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        Some((last, _)) => last.clone(),
        None => String::new(),
    }
}

/// The `^[1-9][0-9]*(s|m|h|d)$` pattern (Rust's `$`: the end of the text).
fn duration_text(text: &str) -> bool {
    let bytes = text.as_bytes();
    matches!(bytes.last(), Some(b's' | b'm' | b'h' | b'd'))
        && bytes.len() >= 2
        && matches!(bytes.first(), Some(b'1'..=b'9'))
        && bytes
            .split_last()
            .is_some_and(|(_, digits)| digits.iter().all(u8::is_ascii_digit))
}

fn trace_id_text(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// [`DEPLOYMENT_REPOSITORY_PATTERN`]: one `/`, with text free of whitespace on each side.
fn deployment_repository_text(text: &str) -> bool {
    text.split_once('/').is_some_and(|(owner, name)| {
        [owner, name]
            .iter()
            .all(|part| !part.is_empty() && !part.contains(|c: char| c == '/' || c.is_whitespace()))
    })
}

fn derived_name_text(text: &str) -> bool {
    text.strip_prefix('#').is_some_and(is_name)
}

/// What a lax integer read gives: the number, or the error it is.
enum IntRead {
    Value(i128),
    Error(&'static str, &'static str),
    Unsupported,
}

/// Pydantic's lax `int` of a JSON value.
fn lax_int(v: &Json) -> IntRead {
    match v {
        Json::Int(i) => IntRead::Value(*i),
        Json::Bool(b) => IntRead::Value(i128::from(*b)),
        Json::Float(f) => {
            if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.0e18 {
                IntRead::Value(*f as i128)
            } else if f.is_finite() && f.fract() != 0.0 {
                IntRead::Error(
                    "int_from_float",
                    "Input should be a valid integer, got a number with a fractional part",
                )
            } else {
                IntRead::Unsupported
            }
        }
        Json::Str(s) => {
            let text = s.trim();
            let (sign, digits) = match text.strip_prefix(['+', '-']) {
                Some(rest) => (if text.starts_with('-') { -1 } else { 1 }, rest),
                None => (1, text),
            };
            let (whole, fraction) = match digits.split_once('.') {
                Some((w, f)) => (w, Some(f)),
                None => (digits, None),
            };
            let plain = !whole.is_empty() && whole.bytes().all(|b| b.is_ascii_digit());
            let zeros = fraction.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b == b'0'));
            if plain && zeros && whole.len() <= 30 {
                match whole.parse::<i128>() {
                    Ok(n) => IntRead::Value(sign * n),
                    Err(_) => IntRead::Unsupported,
                }
            } else if text.is_empty()
                || !text.bytes().any(|b| b.is_ascii_digit())
                || text
                    .bytes()
                    .any(|b| b.is_ascii_alphabetic() && b != b'e' && b != b'E')
                || text.contains("e") && !text.contains('_')
                || text.contains("E") && !text.contains('_')
            {
                IntRead::Error(
                    "int_parsing",
                    "Input should be a valid integer, unable to parse string as an integer",
                )
            } else {
                IntRead::Unsupported
            }
        }
        _ => IntRead::Error("int_type", "Input should be a valid integer"),
    }
}

impl Walk {
    fn push(&mut self, kind: &'static str, loc: Vec<Loc>, msg: impl Into<String>, ctx: Ctx) {
        self.errors.push(ModelError {
            kind,
            loc,
            msg: msg.into(),
            ctx,
            input: None,
        });
    }

    fn unsupported(&mut self, what: &str) {
        if self.unsupported.is_none() && self.errors.len() < LIMIT {
            self.unsupported = Some(what.to_string());
        }
    }

    fn missing(&mut self, loc: Vec<Loc>) {
        self.push("missing", loc, "Field required", Ctx::None);
    }

    /// A `ConditionError` a validator raised for the value at `loc`: `input`, the field's value for
    /// a field's validator, the model's object for a model's.
    fn cause(&mut self, loc: Vec<Loc>, error: ConditionError, input: &Json) {
        let msg = format!("Value error, {}", error.text());
        self.push("value_error", loc, msg, Ctx::Cause(error));
        if let Some(last) = self.errors.last_mut() {
            last.input = Some(input.clone());
        }
    }

    /// A string; anything else is `string_type`.
    fn string<'v>(&mut self, v: &'v Json, loc: &[Loc]) -> Option<&'v str> {
        match v {
            Json::Str(s) => Some(s),
            _ => {
                self.push(
                    "string_type",
                    loc.to_vec(),
                    "Input should be a valid string",
                    Ctx::None,
                );
                None
            }
        }
    }

    /// A string's length bounds, then its pattern: one error at most.
    fn text<'v>(
        &mut self,
        v: &'v Json,
        loc: &[Loc],
        min: Option<usize>,
        max: Option<usize>,
        pattern: Option<Pattern>,
    ) -> Option<&'v str> {
        let s = self.string(v, loc)?;
        let n = chars(s);
        if let Some(min) = min.filter(|min| n < *min) {
            self.push(
                "string_too_short",
                loc.to_vec(),
                format!("String should have at least {min} character{}", plural(min)),
                Ctx::None,
            );
            return None;
        }
        if let Some(max) = max.filter(|max| n > *max) {
            self.push(
                "string_too_long",
                loc.to_vec(),
                format!("String should have at most {max} character{}", plural(max)),
                Ctx::None,
            );
            return None;
        }
        if let Some((shown, matches)) = pattern {
            if !matches(s) {
                self.push(
                    "string_pattern_mismatch",
                    loc.to_vec(),
                    format!("String should match pattern '{shown}'"),
                    Ctx::Pattern(shown),
                );
                return None;
            }
        }
        Some(s)
    }

    fn name(&mut self, v: &Json, loc: &[Loc]) -> bool {
        self.text(v, loc, None, None, Some((NAME_PATTERN, is_name)))
            .is_some()
    }

    /// `contract.Duration`: the pattern, then `_bounded_duration`.
    fn duration(&mut self, v: &Json, loc: &[Loc]) -> bool {
        let Some(s) = self.text(v, loc, None, None, Some((DURATION_PATTERN, duration_text))) else {
            return false;
        };
        let unit = match s.as_bytes().last() {
            Some(b's') => 1,
            Some(b'm') => 60,
            Some(b'h') => 3_600,
            _ => 86_400,
        };
        let long = s.len() > 9
            || s.get(..s.len() - 1)
                .and_then(|digits| digits.parse::<i128>().ok())
                .is_none_or(|n| n * unit > MAX_DURATION_SECONDS);
        if long {
            let shown: String = s.chars().take(20).collect();
            self.cause(
                loc.to_vec(),
                ConditionError::new(
                    format!("duration {} is longer than 366 days", str_repr(&shown)),
                    "use at most 366d (8784h)",
                ),
                v,
            );
            return false;
        }
        true
    }

    /// `Literal[...]` of text values.
    fn literal(&mut self, v: &Json, loc: &[Loc], values: &[&str]) -> bool {
        if matches!(v, Json::Str(s) if values.contains(&s.as_str())) {
            return true;
        }
        let shown = expected(values);
        self.push(
            "literal_error",
            loc.to_vec(),
            format!("Input should be {shown}"),
            Ctx::None,
        );
        false
    }

    /// A lax `int` within `ge` and `le`.
    fn int(&mut self, v: &Json, loc: &[Loc], ge: Option<i128>, le: Option<i128>) -> bool {
        let n = match lax_int(v) {
            IntRead::Value(n) => n,
            IntRead::Error(kind, msg) => {
                self.push(kind, loc.to_vec(), msg, Ctx::None);
                return false;
            }
            IntRead::Unsupported => {
                self.unsupported("reading this number as Pydantic reads a whole number");
                return false;
            }
        };
        self.bounds(n, loc, ge, le)
    }

    /// A strict `int` within `ge` and `le`: a JSON whole number and nothing that reads as one.
    fn strict_int(&mut self, v: &Json, loc: &[Loc], ge: Option<i128>, le: Option<i128>) -> bool {
        let Json::Int(n) = v else {
            self.push(
                "int_type",
                loc.to_vec(),
                "Input should be a valid integer",
                Ctx::None,
            );
            return false;
        };
        self.bounds(*n, loc, ge, le)
    }

    fn bounds(&mut self, n: i128, loc: &[Loc], ge: Option<i128>, le: Option<i128>) -> bool {
        if let Some(ge) = ge.filter(|ge| n < *ge) {
            self.push(
                "greater_than_equal",
                loc.to_vec(),
                format!("Input should be greater than or equal to {ge}"),
                Ctx::None,
            );
            return false;
        }
        if let Some(le) = le.filter(|le| n > *le) {
            self.push(
                "less_than_equal",
                loc.to_vec(),
                format!("Input should be less than or equal to {le}"),
                Ctx::None,
            );
            return false;
        }
        true
    }

    /// A lax `bool`.
    fn boolean(&mut self, v: &Json, loc: &[Loc]) -> bool {
        let parsing = |walk: &mut Walk| {
            walk.push(
                "bool_parsing",
                loc.to_vec(),
                "Input should be a valid boolean, unable to interpret input",
                Ctx::None,
            );
            false
        };
        match v {
            Json::Bool(_) => true,
            Json::Int(0 | 1) => true,
            Json::Int(_) => parsing(self),
            Json::Float(f) if *f == 0.0 || *f == 1.0 => true,
            Json::Float(f) if f.fract() != 0.0 => {
                self.push(
                    "bool_type",
                    loc.to_vec(),
                    "Input should be a valid boolean",
                    Ctx::None,
                );
                false
            }
            Json::Float(_) => {
                self.unsupported("reading this number as Pydantic reads a boolean");
                false
            }
            Json::Str(s) => {
                let lower = s.to_ascii_lowercase();
                if [
                    "0", "off", "f", "false", "n", "no", "1", "on", "t", "true", "y", "yes",
                ]
                .contains(&lower.as_str())
                {
                    true
                } else {
                    parsing(self)
                }
            }
            _ => {
                self.push(
                    "bool_type",
                    loc.to_vec(),
                    "Input should be a valid boolean",
                    Ctx::None,
                );
                false
            }
        }
    }

    /// A list within its length bounds, each item walked by `item`. A list over its maximum is that
    /// one error.
    fn list(
        &mut self,
        v: &Json,
        loc: &[Loc],
        min: Option<usize>,
        max: Option<usize>,
        mut item: impl FnMut(&mut Walk, &Json, &[Loc]),
    ) {
        let Json::Array(items) = v else {
            self.push(
                "list_type",
                loc.to_vec(),
                "Input should be a valid list",
                Ctx::None,
            );
            return;
        };
        if let Some(max) = max.filter(|max| items.len() > *max) {
            self.push(
                "too_long",
                loc.to_vec(),
                format!(
                    "List should have at most {max} item{} after validation, not {}",
                    plural(max),
                    items.len()
                ),
                Ctx::None,
            );
            return;
        }
        let before = self.errors.len();
        for (i, value) in items.iter().enumerate() {
            item(self, value, &at(loc, Loc::Index(i)));
        }
        if let Some(min) = min.filter(|min| items.len() < *min) {
            if self.errors.len() == before {
                self.push(
                    "too_short",
                    loc.to_vec(),
                    format!(
                        "List should have at least {min} item{} after validation, not {}",
                        plural(min),
                        items.len()
                    ),
                    Ctx::None,
                );
            } else {
                self.unsupported("a list both too short and with items Pydantic refuses");
            }
        }
    }

    /// A model: an object, each field by `fields` in the model's order, then the keys it doesn't
    /// have. Returns the object when its fields passed.
    fn model<'v>(
        &mut self,
        v: &'v Json,
        loc: &[Loc],
        class: &str,
        known: &[&str],
        fields: impl FnOnce(&mut Walk, &'v [(String, Json)], &[Loc]),
    ) -> Option<&'v [(String, Json)]> {
        let Json::Object(items) = v else {
            self.push(
                "model_type",
                loc.to_vec(),
                format!("Input should be a valid dictionary or instance of {class}"),
                Ctx::None,
            );
            return None;
        };
        let before = self.errors.len();
        fields(self, items, loc);
        for (k, _) in items {
            if !known.contains(&k.as_str()) {
                self.push(
                    "extra_forbidden",
                    at(loc, key(k)),
                    "Extra inputs are not permitted",
                    Ctx::None,
                );
            }
        }
        (self.errors.len() == before && self.unsupported.is_none()).then_some(items.as_slice())
    }
}

/// The value of `name` in an object: Python's dict keeps the last of a repeated key.
fn get<'v>(items: &'v [(String, Json)], name: &str) -> Option<&'v Json> {
    items.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v)
}

/// The value of an optional field (absent or `null` is none).
fn given<'v>(items: &'v [(String, Json)], name: &str) -> Option<&'v Json> {
    get(items, name).filter(|v| !matches!(v, Json::Null))
}

/// A required field: walked by `check` when present, else `missing`.
fn required(
    walk: &mut Walk,
    items: &[(String, Json)],
    loc: &[Loc],
    name: &str,
    check: impl FnOnce(&mut Walk, &Json, &[Loc]),
) {
    match get(items, name) {
        Some(v) => check(walk, v, &at(loc, key(name))),
        None => walk.missing(at(loc, key(name))),
    }
}

/// An optional field (`X | None`): walked by `check` when present and not `null`.
fn optional(
    walk: &mut Walk,
    items: &[(String, Json)],
    loc: &[Loc],
    name: &str,
    check: impl FnOnce(&mut Walk, &Json, &[Loc]),
) {
    if let Some(v) = given(items, name) {
        check(walk, v, &at(loc, key(name)));
    }
}

/// A field with a default that isn't optional: walked by `check` when present, `null` included.
fn defaulted(
    walk: &mut Walk,
    items: &[(String, Json)],
    loc: &[Loc],
    name: &str,
    check: impl FnOnce(&mut Walk, &Json, &[Loc]),
) {
    if let Some(v) = get(items, name) {
        check(walk, v, &at(loc, key(name)));
    }
}

fn strings(walk: &mut Walk, v: &Json, loc: &[Loc], min: Option<usize>, max: Option<usize>) {
    walk.list(v, loc, min, max, |w, item, l| {
        w.string(item, l);
    });
}

/// `contract.MetricAggregation`.
fn metric(walk: &mut Walk, v: &Json, loc: &[Loc]) {
    walk.model(
        v,
        loc,
        "MetricAggregation",
        &["metric", "time", "space"],
        |w, items, loc| {
            required(w, items, loc, "metric", |w, v, l| {
                w.string(v, l);
            });
            optional(w, items, loc, "time", |w, v, l| {
                w.literal(
                    v,
                    l,
                    &[
                        "latest", "avg", "min", "max", "sum", "count", "increase", "rate",
                    ],
                );
            });
            required(w, items, loc, "space", |w, v, l| {
                let Some(space) = w.string(v, l) else { return };
                if ["sum", "avg", "min", "max"].contains(&space)
                    || percentile_level(space).is_some()
                {
                    return;
                }
                match crate::parse::percentile_problem(space) {
                    Some((problem, fix)) => w.cause(
                        l.to_vec(),
                        ConditionError::new(format!("space {problem}"), fix),
                        v,
                    ),
                    None => w.cause(
                        l.to_vec(),
                        ConditionError::new(
                            format!("unknown space {}", str_repr(space)),
                            format!(
                                "use sum, avg, min, max, or a percentile: {}",
                                crate::parse::PERCENTILE_EXAMPLE
                            ),
                        ),
                        v,
                    ),
                }
            });
        },
    );
}

/// `contract._OUTER`: perEntity's across-entity reduction (Python's `$` also before one final
/// newline).
fn outer_reduction(text: &str) -> bool {
    let text = text.strip_suffix('\n').unwrap_or(text);
    let Some(func) = text.strip_suffix("()") else {
        return false;
    };
    ["max", "min", "avg", "sum", "count"].contains(&func) || percentile_level(func).is_some()
}

/// `contract.Query`, then `Query._signal_shape` when its fields passed.
fn query(walk: &mut Walk, v: &Json, loc: &[Loc]) {
    let known = [
        "name",
        "signal",
        "filter",
        "aggregation",
        "metric",
        "perEntity",
        "groupBy",
        "having",
        "window",
        "shift",
        "select",
        "order",
        "limit",
        "cursor",
        "top",
    ];
    let Some(items) = walk.model(v, loc, "Query", &known, |w, items, loc| {
        required(w, items, loc, "name", |w, v, l| {
            w.name(v, l);
        });
        required(w, items, loc, "signal", |w, v, l| {
            w.literal(v, l, &["traces", "logs", "metrics"]);
        });
        for text in ["filter", "aggregation"] {
            optional(w, items, loc, text, |w, v, l| {
                w.string(v, l);
            });
        }
        optional(w, items, loc, "metric", metric);
        optional(w, items, loc, "perEntity", |w, v, l| {
            w.model(
                v,
                l,
                "PerEntity",
                &["by", "aggregation"],
                |w, items, loc| {
                    required(w, items, loc, "by", |w, v, l| {
                        strings(w, v, l, Some(1), Some(2))
                    });
                    required(w, items, loc, "aggregation", |w, v, l| {
                        w.string(v, l);
                    });
                },
            );
        });
        defaulted(w, items, loc, "groupBy", |w, v, l| {
            strings(w, v, l, None, Some(4))
        });
        optional(w, items, loc, "having", |w, v, l| {
            w.string(v, l);
        });
        for duration in ["window", "shift"] {
            optional(w, items, loc, duration, |w, v, l| {
                w.duration(v, l);
            });
        }
        optional(w, items, loc, "select", |w, v, l| {
            strings(w, v, l, None, None)
        });
        optional(w, items, loc, "order", |w, v, l| {
            w.list(v, l, None, None, |w, item, l| {
                w.model(item, l, "OrderBy", &["by", "direction"], |w, items, loc| {
                    required(w, items, loc, "by", |w, v, l| {
                        w.string(v, l);
                    });
                    defaulted(w, items, loc, "direction", |w, v, l| {
                        w.literal(v, l, &["asc", "desc"]);
                    });
                });
            });
        });
        optional(w, items, loc, "limit", |w, v, l| {
            w.int(v, l, Some(1), Some(1000));
        });
        optional(w, items, loc, "cursor", |w, v, l| {
            w.text(v, l, Some(1), Some(MAX_CURSOR_CHARS), None);
        });
        optional(w, items, loc, "top", |w, v, l| {
            w.model(
                v,
                l,
                "SeriesTop",
                &["limit", "by", "other"],
                |w, items, loc| {
                    required(w, items, loc, "limit", |w, v, l| {
                        w.int(v, l, Some(1), Some(MAX_TOP_GROUPS));
                    });
                    required(w, items, loc, "by", |w, v, l| {
                        w.literal(v, l, &["avg", "max", "last"]);
                    });
                    defaulted(w, items, loc, "other", |w, v, l| {
                        w.boolean(v, l);
                    });
                },
            );
        });
    }) else {
        return;
    };
    // `Query._signal_shape`.
    let present = |name: &str| given(items, name).is_some();
    let signal = get(items, "signal").and_then(Json::as_str).unwrap_or("");
    let shape = if signal == "metrics" {
        (!present("metric") || present("aggregation") || present("perEntity")).then(|| {
            ConditionError::new(
                "metrics queries use `metric`, not `aggregation` or `perEntity`",
                "write {\"metric\": {\"metric\": \"<name>\", \"time\": \"latest\", \"space\": \"max\"}} and remove aggregation/perEntity",
            )
        })
    } else if present("metric") {
        Some(ConditionError::new(
            "`metric` is only for signal metrics",
            "remove `metric` and use `aggregation` such as count(), or set signal to metrics",
        ))
    } else {
        None
    };
    let shape = shape.or_else(|| {
        let outer = given(items, "aggregation")
            .and_then(Json::as_str)
            .is_some_and(|a| !a.is_empty() && outer_reduction(a));
        (present("perEntity") && !outer).then(|| {
            ConditionError::new(
                "with perEntity, `aggregation` reduces across entities and takes no field",
                "use max(), min(), avg(), sum(), count() or a percentile such as p95() or p99.9()",
            )
        })
    });
    if let Some(error) = shape {
        walk.cause(loc.to_vec(), error, v);
    }
}

/// `contract.TraceOperator`.
fn trace_operator(walk: &mut Walk, v: &Json, loc: &[Loc]) {
    walk.model(
        v,
        loc,
        "TraceOperator",
        &["name", "expression", "aggregation", "groupBy"],
        |w, items, loc| {
            required(w, items, loc, "name", |w, v, l| {
                w.name(v, l);
            });
            required(w, items, loc, "expression", |w, v, l| {
                w.string(v, l);
            });
            defaulted(w, items, loc, "aggregation", |w, v, l| {
                w.literal(v, l, &["count()"]);
            });
            defaulted(w, items, loc, "groupBy", |w, v, l| {
                strings(w, v, l, None, Some(4))
            });
        },
    );
}

/// `contract.Formula`.
fn formula(walk: &mut Walk, v: &Json, loc: &[Loc]) {
    walk.model(
        v,
        loc,
        "Formula",
        &["name", "expression", "unit"],
        |w, items, loc| {
            required(w, items, loc, "name", |w, v, l| {
                w.name(v, l);
            });
            required(w, items, loc, "expression", |w, v, l| {
                w.string(v, l);
            });
            required(w, items, loc, "unit", |w, v, l| {
                w.literal(v, l, &UNITS);
            });
        },
    );
}

/// `contract.Derived`: the discriminated union of `Extract`, `Lookup` and `Template`.
fn derived(walk: &mut Walk, v: &Json, loc: &[Loc]) {
    let Json::Object(items) = v else {
        walk.push(
            "model_attributes_type",
            loc.to_vec(),
            "Input should be a valid dictionary or object to extract fields from",
            Ctx::None,
        );
        return;
    };
    let kinds = "'extract', 'map', 'template'";
    let tag = match get(items, "kind") {
        None => {
            walk.push(
                "union_tag_not_found",
                loc.to_vec(),
                "Unable to extract tag using discriminator 'kind'",
                Ctx::None,
            );
            return;
        }
        Some(Json::Str(k)) if ["extract", "map", "template"].contains(&k.as_str()) => k.clone(),
        Some(other) => {
            let Some(tag) = tag_text(other) else {
                walk.unsupported("naming a derived field's kind that is a list or an object");
                return;
            };
            walk.push(
                "union_tag_invalid",
                loc.to_vec(),
                format!(
                    "Input tag {} found using 'kind' does not match any of the expected tags: {kinds}",
                    str_repr(&tag)
                ),
                Ctx::Tag {
                    tag,
                    expected: kinds,
                },
            );
            return;
        }
    };
    let loc = at(loc, key(&tag));
    let common = ["name", "signal", "field", "kind"];
    let mut known: Vec<&str> = common.to_vec();
    match tag.as_str() {
        "extract" => known.push("pattern"),
        "map" => known.extend(["values", "default"]),
        _ => known.push("version"),
    }
    let class = match tag.as_str() {
        "extract" => "Extract",
        "map" => "Lookup",
        _ => "Template",
    };
    walk.model(v, &loc, class, &known, |w, items, loc| {
        required(w, items, loc, "name", |w, v, l| {
            w.text(v, l, None, None, Some((DERIVED_NAME_PATTERN, derived_name_text)));
        });
        required(w, items, loc, "signal", |w, v, l| {
            w.literal(v, l, &["traces", "logs"]);
        });
        required(w, items, loc, "field", |w, v, l| {
            let Some(field) = w.text(v, l, Some(1), Some(256), None) else {
                return;
            };
            if crate::pyfmt::strip(field).is_empty() || field != crate::pyfmt::strip(field) {
                w.cause(
                    l.to_vec(),
                    ConditionError::new(
                        format!(
                            "`field` {} must be a field name without leading or trailing whitespace",
                            str_repr(field)
                        ),
                        "name the field the derived field reads, e.g. \"body\" or \"attributes.error.message\"",
                    ),
                    v,
                );
            }
        });
        required(w, items, loc, "kind", |_, _, _| {});
        match tag.as_str() {
            "extract" => required(w, items, loc, "pattern", |w, v, l| {
                if let Some(pattern) = w.text(v, l, Some(1), Some(MAX_PATTERN_CHARS), None) {
                    match crate::derived::check_pattern(pattern) {
                        Ok(()) => {}
                        Err(Fail::Condition(e)) => w.cause(l.to_vec(), e, v),
                        Err(Fail::Refused(Refusal::Unsupported { feature })) => {
                            w.unsupported(&feature)
                        }
                        Err(_) => w.unsupported(
                            "checking a derived field's extract pattern as the hosted API's models do",
                        ),
                    }
                }
            }),
            "map" => {
                required(w, items, loc, "values", |w, v, l| {
                    let Json::Object(entries) = v else {
                        w.push(
                            "dict_type",
                            l.to_vec(),
                            "Input should be a valid dictionary",
                            Ctx::None,
                        );
                        return;
                    };
                    if entries
                        .iter()
                        .any(|(k, _)| chars(k) > MAX_MAP_TEXT)
                    {
                        w.unsupported("a map's key that its checks refuse");
                        return;
                    }
                    for (k, value) in entries {
                        w.text(value, &at(l, key(k)), None, Some(MAX_MAP_TEXT), None);
                    }
                    let n = entries.len();
                    if n < 1 {
                        w.push(
                            "too_short",
                            l.to_vec(),
                            "Dictionary should have at least 1 item after validation, not 0",
                            Ctx::None,
                        );
                    } else if n > MAX_MAP_ENTRIES {
                        w.unsupported("a map over its size");
                    }
                });
                optional(w, items, loc, "default", |w, v, l| {
                    w.text(v, l, None, Some(MAX_MAP_TEXT), None);
                });
            }
            _ => defaulted(w, items, loc, "version", |w, v, l| {
                let one = match v {
                    Json::Int(1) | Json::Bool(true) => true,
                    Json::Float(f) => *f == 1.0,
                    _ => false,
                };
                if !one {
                    w.push("literal_error", l.to_vec(), "Input should be 1", Ctx::None);
                }
            }),
        }
    });
}

/// Python's `str()` of a discriminator's value.
fn tag_text(value: &Json) -> Option<String> {
    Some(match value {
        Json::Str(s) => s.clone(),
        Json::Null => "None".into(),
        Json::Bool(true) => "True".into(),
        Json::Bool(false) => "False".into(),
        Json::Int(i) => i.to_string(),
        Json::Float(f) => float_repr(*f),
        _ => return None,
    })
}

/// How a range time reads: an instant, naive (no offset), or text this port can't tell.
enum TimeRead {
    Aware(crate::time::Timestamp),
    Naive,
    Unknown,
}

/// A range time as text (`YYYY-MM-DD[T ]HH:MM[:SS[.f]][Z|±HH:MM|±HHMM]`, or a date alone).
fn time_text(text: &str) -> TimeRead {
    let c: Vec<char> = text.chars().collect();
    let digits = |from: usize, len: usize| -> Option<u32> {
        c.get(from..from + len)?
            .iter()
            .try_fold(0u32, |n, d| Some(n * 10 + d.to_digit(10)?))
    };
    let (Some(year), Some(month), Some(day)) = (digits(0, 4), digits(5, 2), digits(8, 2)) else {
        return TimeRead::Unknown;
    };
    if c.get(4) != Some(&'-') || c.get(7) != Some(&'-') {
        return TimeRead::Unknown;
    }
    let civil = |h: u32, mi: u32, s: u32, us: u32| {
        crate::time::Timestamp::from_civil(i64::from(year), month, day, h, mi, s, us)
    };
    if c.len() == 10 {
        return if civil(0, 0, 0, 0).is_some() {
            TimeRead::Naive
        } else {
            TimeRead::Unknown
        };
    }
    if !matches!(c.get(10), Some('T' | 't' | ' ')) || c.get(13) != Some(&':') {
        return TimeRead::Unknown;
    }
    let (Some(hour), Some(minute)) = (digits(11, 2), digits(14, 2)) else {
        return TimeRead::Unknown;
    };
    let (mut i, mut second, mut micro) = (16, 0, 0u32);
    if c.get(i) == Some(&':') {
        let Some(s) = digits(17, 2) else {
            return TimeRead::Unknown;
        };
        second = s;
        i = 19;
        if matches!(c.get(i), Some('.' | ',')) {
            i += 1;
            let start = i;
            while c.get(i).is_some_and(char::is_ascii_digit) {
                i += 1;
            }
            if i == start {
                return TimeRead::Unknown;
            }
            let mut fraction: String = c.get(start..i).unwrap_or(&[]).iter().take(6).collect();
            while fraction.len() < 6 {
                fraction.push('0');
            }
            micro = fraction.parse().unwrap_or(0);
        }
    }
    let Some(local) = civil(hour, minute, second, micro) else {
        return TimeRead::Unknown;
    };
    let offset: i64 = match c.get(i..).unwrap_or(&[]) {
        [] => return TimeRead::Naive,
        ['Z' | 'z'] => 0,
        [sign @ ('+' | '-'), a, b, ':', d, e] | [sign @ ('+' | '-'), a, b, d, e] => {
            let (Some(h), Some(m)) = (
                a.to_digit(10).zip(b.to_digit(10)).map(|(a, b)| a * 10 + b),
                d.to_digit(10).zip(e.to_digit(10)).map(|(d, e)| d * 10 + e),
            ) else {
                return TimeRead::Unknown;
            };
            if h > 23 || m > 59 {
                return TimeRead::Unknown;
            }
            let seconds = i64::from(h * 3_600 + m * 60);
            if *sign == '-' {
                -seconds
            } else {
                seconds
            }
        }
        _ => return TimeRead::Unknown,
    };
    match local.minus_seconds(offset) {
        Some(instant) => TimeRead::Aware(instant),
        None => TimeRead::Unknown,
    }
}

/// An `AwareDatetime`: its instant when it reads as one.
fn aware_time(walk: &mut Walk, v: &Json, loc: &[Loc]) -> Option<crate::time::Timestamp> {
    match v {
        Json::Str(s) => match time_text(s) {
            TimeRead::Aware(t) => Some(t),
            TimeRead::Naive => {
                walk.push(
                    "timezone_aware",
                    loc.to_vec(),
                    "Input should have timezone info",
                    Ctx::None,
                );
                None
            }
            TimeRead::Unknown => {
                walk.unsupported("reading this time as Pydantic's date parser reads it");
                None
            }
        },
        // A Unix timestamp, read as Pydantic reads one; past the times it can be, its error.
        Json::Int(_) | Json::Float(_) => match crate::contract::AwareTime::from_unix(v)? {
            Ok(time) => Some(time.instant),
            Err(error) => {
                walk.push(
                    "datetime_parsing",
                    loc.to_vec(),
                    format!("Input should be a valid datetime, {error}"),
                    Ctx::None,
                );
                None
            }
        },
        Json::Bool(_) => {
            walk.push(
                "datetime_type",
                loc.to_vec(),
                "Input should be a valid datetime",
                Ctx::None,
            );
            None
        }
        _ => {
            walk.unsupported("reading this value as Pydantic reads a time");
            None
        }
    }
}

/// `contract.DeploymentRef`, then `DeploymentRef._one_way` when its fields passed.
fn deployment_ref(walk: &mut Walk, v: &Json, loc: &[Loc]) {
    let known = ["id", "repository", "environment", "nth"];
    let mut environment = "";
    let Some(items) = walk.model(v, loc, "DeploymentRef", &known, |w, items, loc| {
        optional(w, items, loc, "id", |w, v, l| {
            w.text(
                v,
                l,
                None,
                None,
                Some((DEPLOYMENT_ID_PATTERN, is_deployment_id)),
            );
        });
        optional(w, items, loc, "repository", |w, v, l| {
            w.text(
                v,
                l,
                None,
                Some(MAX_DEPLOYMENT_NAME_CHARS),
                Some((DEPLOYMENT_REPOSITORY_PATTERN, deployment_repository_text)),
            );
        });
        if let Some(v) = given(items, "environment") {
            let at = at(loc, key("environment"));
            environment = w
                .text(v, &at, Some(1), Some(MAX_DEPLOYMENT_NAME_CHARS), None)
                .unwrap_or_default();
        }
        optional(w, items, loc, "nth", |w, v, l| {
            w.strict_int(v, l, Some(1), Some(i128::from(MAX_DEPLOYMENT_NTH)));
        });
    }) else {
        return;
    };
    let present = |name: &str| given(items, name).is_some();
    let error = if present("id") {
        ["repository", "environment", "nth"]
            .into_iter()
            .any(present)
            .then(|| {
                ConditionError::at(
                    "range.deployment",
                    "`id` names one deployment, so it takes no `repository`, `environment` or `nth`",
                    "keep `id`, or remove it and name `repository` and `environment`",
                )
            })
    } else if !present("repository") || !present("environment") {
        Some(ConditionError::at(
            "range.deployment",
            "a deployment is named by its `id`, or by `repository` and `environment`",
            "write {\"id\": \"<an id from list_deployments>\"} or {\"repository\": \"acme/checkout\", \"environment\": \"production\"} (add \"nth\": 2 for the one before the latest)",
        ))
    } else if environment != strip(environment) {
        let shown: String = environment.chars().take(40).collect();
        Some(ConditionError::at(
            "range.deployment.environment",
            format!(
                "`environment` {} has leading or trailing whitespace",
                str_repr(&shown)
            ),
            "write the environment as deployments record it, e.g. \"production\"",
        ))
    } else {
        None
    };
    if let Some(error) = error {
        walk.cause(loc.to_vec(), error, v);
    }
}

/// `contract.Range`, then `Range._one_form` when its fields passed.
fn range(walk: &mut Walk, v: &Json, loc: &[Loc]) {
    let known = ["last", "start", "end", "deployment", "before", "after"];
    let mut times: (
        Option<crate::time::Timestamp>,
        Option<crate::time::Timestamp>,
    ) = (None, None);
    let Some(items) = walk.model(v, loc, "Range", &known, |w, items, loc| {
        optional(w, items, loc, "last", |w, v, l| {
            w.duration(v, l);
        });
        optional(w, items, loc, "start", |w, v, l| {
            times.0 = aware_time(w, v, l)
        });
        optional(w, items, loc, "end", |w, v, l| {
            times.1 = aware_time(w, v, l)
        });
        optional(w, items, loc, "deployment", |w, v, l| {
            if w.deployments {
                deployment_ref(w, v, l);
            } else {
                w.unsupported(
                    "ranges anchored to a deployment: this server records no deployments",
                );
            }
        });
        for duration in ["before", "after"] {
            optional(w, items, loc, duration, |w, v, l| {
                w.duration(v, l);
            });
        }
    }) else {
        return;
    };
    let present = |name: &str| given(items, name).is_some();
    let absolute = present("start") || present("end");
    let anchored = present("deployment") || present("before") || present("after");
    let forms: Vec<&str> = [
        ("`last`", present("last")),
        ("`start`/`end`", absolute),
        ("`deployment`", anchored),
    ]
    .iter()
    .filter(|(_, given)| *given)
    .map(|(name, _)| *name)
    .collect();
    let error = if forms.len() > 1 {
        Some(ConditionError::new(
            format!("the range mixes {}", forms.join(" and ")),
            "give one form: `last`; or both `start` and `end`; or `deployment` with `before`, `after` or both",
        ))
    } else if anchored {
        anchored_problem(items)
    } else if !present("last") && !(present("start") && present("end")) {
        Some(ConditionError::new(
            "incomplete range",
            "give either `last` (e.g. \"1h\"), or both `start` and `end`, or `deployment` with `before` and/or `after`",
        ))
    } else {
        match times {
            (Some(start), Some(end)) if start >= end => Some(ConditionError::new(
                "`start` is not before `end`",
                "swap them, or fix the times",
            )),
            (None, _) | (_, None) if absolute => {
                // Both times passed their checks, so both were read; never guess their order.
                walk.unsupported("comparing range times this port didn't read");
                None
            }
            _ => None,
        }
    };
    if let Some(error) = error {
        walk.cause(loc.to_vec(), error, v);
    }
}

/// `Range._check_anchored` of a range whose fields passed: what it still needs, if anything.
fn anchored_problem(items: &[(String, Json)]) -> Option<ConditionError> {
    if given(items, "deployment").is_none() {
        return Some(ConditionError::at(
            "range.deployment",
            "`before` and `after` are measured from a deployment, and the range names none",
            "add \"deployment\": {\"repository\": \"acme/checkout\", \"environment\": \"production\"}, or use `last`, or `start` and `end`",
        ));
    }
    let length = |name: &str| {
        given(items, name)
            .and_then(Json::as_str)
            .and_then(|text| Duration::parse(text).ok())
    };
    let (before, after) = (length("before"), length("after"));
    if before.is_none() && after.is_none() {
        return Some(ConditionError::at(
            "range",
            "a deployment range needs `before`, `after` or both",
            "e.g. \"before\": \"30m\", \"after\": \"30m\": how long before and after the deployment to read",
        ));
    }
    let seconds: i64 = [&before, &after]
        .into_iter()
        .flatten()
        .map(Duration::seconds)
        .sum();
    (i128::from(seconds) > MAX_DURATION_SECONDS).then(|| {
        ConditionError::at(
            "range",
            format!(
                "`before` ({}) and `after` ({}) together are longer than 366 days",
                before.as_ref().map_or("None", Duration::text),
                after.as_ref().map_or("None", Duration::text)
            ),
            "shorten them to at most 366d (8784h) in all",
        )
    })
}

/// `contract.QueryDoc`'s fields, in their order, then the keys it doesn't have: as a member of the
/// documents' union (`validate_condition`: rooted at its tag, `query`, which chose it by `kind`), or
/// validated itself (`direct`: rooted at the document, `kind` a field like the others).
fn query_doc(walk: &mut Walk, items: &[(String, Json)], direct: bool) {
    let loc = if direct {
        Vec::new()
    } else {
        vec![key("query")]
    };
    let known = [
        "version",
        "kind",
        "queries",
        "traceOperators",
        "formulas",
        "derived",
        "range",
        "result",
        "output",
        "step",
        "traceId",
        "field",
        "buckets",
        "scale",
        "count",
    ];
    defaulted(walk, items, &loc, "version", |w, v, l| {
        w.literal(v, l, &["struct-condition/0", "struct-condition/1"]);
    });
    if direct {
        required(walk, items, &loc, "kind", |w, v, l| {
            w.literal(v, l, &["query"]);
        });
    }
    defaulted(walk, items, &loc, "queries", |w, v, l| {
        w.list(v, l, None, Some(6), query)
    });
    defaulted(walk, items, &loc, "traceOperators", |w, v, l| {
        w.list(v, l, None, Some(2), trace_operator)
    });
    defaulted(walk, items, &loc, "formulas", |w, v, l| {
        w.list(v, l, None, Some(6), formula)
    });
    defaulted(walk, items, &loc, "derived", |w, v, l| {
        w.list(v, l, None, Some(MAX_DERIVED), derived)
    });
    required(walk, items, &loc, "range", range);
    required(walk, items, &loc, "result", |w, v, l| {
        w.literal(
            v,
            l,
            &[
                "scalar",
                "time_series",
                "table",
                "raw",
                "trace",
                "trace_summary",
                "distribution",
                "fields",
            ],
        );
    });
    optional(walk, items, &loc, "output", |w, v, l| {
        // `Name | list[Name]`: a value that is neither, with each member's errors.
        let one = at(l, key("constrained-str"));
        let many = at(l, key("list[constrained-str]"));
        match v {
            Json::Str(s) if is_name(s) => {}
            Json::Str(_) => {
                w.name(v, &one);
                w.push("list_type", many, "Input should be a valid list", Ctx::None);
            }
            Json::Array(items) => {
                let before = w.errors.len();
                for (i, item) in items.iter().enumerate() {
                    w.name(item, &at(&many, Loc::Index(i)));
                }
                if w.errors.len() > before {
                    let item_errors = w.errors.split_off(before);
                    w.push(
                        "string_type",
                        one,
                        "Input should be a valid string",
                        Ctx::None,
                    );
                    w.errors.extend(item_errors);
                }
            }
            _ => {
                w.push(
                    "string_type",
                    one,
                    "Input should be a valid string",
                    Ctx::None,
                );
                w.push("list_type", many, "Input should be a valid list", Ctx::None);
            }
        }
    });
    optional(walk, items, &loc, "step", |w, v, l| {
        w.duration(v, l);
    });
    optional(walk, items, &loc, "traceId", |w, v, l| {
        w.text(
            v,
            l,
            Some(1),
            Some(MAX_TRACE_ID_CHARS),
            Some((TRACE_ID_PATTERN, trace_id_text)),
        );
    });
    optional(walk, items, &loc, "field", |w, v, l| {
        let Some(field) = w.text(v, l, Some(1), None, None) else {
            return;
        };
        if crate::pyfmt::strip(field).is_empty() || field != crate::pyfmt::strip(field) {
            w.cause(
                l.to_vec(),
                ConditionError::at(
                    "field",
                    format!(
                        "`field` {} must be a field name without leading or trailing whitespace",
                        str_repr(field)
                    ),
                    "set top-level \"field\" to a numeric field name (e.g. \"duration\", \"severity_number\", or a numeric attribute)",
                ),
                v,
            );
        }
    });
    optional(walk, items, &loc, "buckets", |w, v, l| match v {
        Json::Int(n) => {
            w.bounds(*n, l, Some(2), Some(100));
        }
        _ => w.push(
            "int_type",
            l.to_vec(),
            "Input should be a valid integer",
            Ctx::None,
        ),
    });
    optional(walk, items, &loc, "scale", |w, v, l| {
        w.literal(v, l, &["log"]);
    });
    optional(walk, items, &loc, "count", |w, v, l| {
        w.literal(v, l, &["traces"]);
    });
    for (k, _) in items {
        if !known.contains(&k.as_str()) {
            walk.push(
                "extra_forbidden",
                at(&loc, key(k)),
                "Extra inputs are not permitted",
                Ctx::None,
            );
        }
    }
}

// --------------------------------------------------------------------------- pydantic_issues

/// `errors._TAGS`, `_DERIVED_TAGS` and `_NAMED_LISTS`.
const TAGS: [&str; 9] = [
    "monitor",
    "query",
    "threshold",
    "anomaly",
    "forecast",
    "outlier",
    "composite",
    "all",
    "any",
];
const DERIVED_TAGS: [&str; 3] = ["extract", "map", "template"];
const NAMED_LISTS: [&str; 4] = ["queries", "formulas", "traceOperators", "derived"];

/// `errors._path`: a location as a path, with each named list's item named by its `name`.
fn path(loc: &[Loc], surface: &Json) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut node: Option<&Json> = Some(surface);
    let mut prev: Option<&Loc> = None;
    let mut list_key: Option<&Loc> = None;
    let is_key = |p: Option<&Loc>, name: &str| matches!(p, Some(Loc::Key(k)) if k == name);
    for part in loc {
        if let Loc::Key(k) = part {
            if k.starts_with("function-") {
                continue;
            }
            let tag_position = prev.is_none()
                || is_key(prev, "detect")
                || (matches!(prev, Some(Loc::Index(_))) && is_key(list_key, "conditions"));
            if TAGS.contains(&k.as_str()) && tag_position {
                prev = Some(part);
                continue;
            }
            if DERIVED_TAGS.contains(&k.as_str())
                && matches!(prev, Some(Loc::Index(_)))
                && is_key(list_key, "derived")
            {
                prev = Some(part);
                continue;
            }
        }
        match part {
            Loc::Index(i) => {
                let item = match node {
                    Some(Json::Array(items)) => items.get(*i),
                    _ => None,
                };
                let name = match item {
                    Some(Json::Object(fields)) => get(fields, "name"),
                    _ => None,
                };
                let named = matches!(prev, Some(Loc::Key(k)) if NAMED_LISTS.contains(&k.as_str()));
                let label = match name {
                    Some(Json::Str(n)) if named && !n.is_empty() => n.clone(),
                    _ => i.to_string(),
                };
                match parts.last_mut() {
                    Some(last) => last.push_str(&format!("[{label}]")),
                    None => parts.push(format!("[{label}]")),
                }
                list_key = prev;
                node = item;
            }
            Loc::Key(k) => {
                parts.push(k.clone());
                node = match node {
                    Some(Json::Object(fields)) => get(fields, k),
                    _ => None,
                };
            }
        }
        prev = Some(part);
    }
    parts.join(".")
}

/// `errors._FIXES`, and its default.
fn fix_for(kind: &str) -> &'static str {
    match kind {
        "missing" => "add it",
        "extra_forbidden" => {
            "remove it, or check the key's spelling (keys are camelCase, e.g. groupBy, perEntity)"
        }
        "literal_error" | "enum" | "union_tag_invalid" => "use one of the values listed",
        "too_long" => "remove items to stay within the limit",
        "too_short" => "add items to reach the minimum",
        "greater_than" | "greater_than_equal" => "use a larger value",
        "less_than" | "less_than_equal" => "use a smaller value",
        "string_type" => "write it as a JSON string",
        "list_type" => "write it as a JSON list",
        "dict_type" | "model_type" | "model_attributes_type" => "write it as a JSON object",
        "float_parsing" | "float_type" => "write a number",
        "finite_number" => "write a finite number (not NaN or Infinity)",
        "int_parsing" | "int_type" | "int_from_float" => "write a whole number",
        "bool_type" | "bool_parsing" => "write true or false",
        "string_too_short" => "write a longer value",
        "string_too_long" => "write a shorter value",
        "datetime_parsing" | "datetime_type" | "datetime_from_date_parsing" => {
            "write an ISO-8601 time such as 2026-10-28T10:00:00Z"
        }
        "timezone_aware" => "add Z or an offset such as +02:00",
        _ => "check this value against the condition guide",
    }
}

/// `errors._TOP_LEVEL_FIELD_FIXES`.
fn top_level_fix(path: &str) -> Option<&'static str> {
    Some(match path {
        "buckets" => "set top-level \"buckets\" to a whole number from 2 to 100 (count of equal-width linear buckets, not explicit edges)",
        "field" => "set top-level \"field\" to a numeric field name string (e.g. \"duration\", \"severity_number\", or a numeric attribute)",
        "traceId" => "set top-level \"traceId\" to a non-empty trace ID string of 1-128 letters, digits, _ or - (OpenTelemetry trace IDs are 32 lowercase hex characters, e.g. \"4bf92f3577b34da6a3ce929d0e0e4736\")",
        _ => return None,
    })
}

/// `errors._DEPLOYMENT_FIXES`, in `words`.
fn deployment_fix(path: &str, words: &Words) -> Option<String> {
    let fix = match path {
        "range.deployment.id" => return Some(format!(
            "use the id of one of the {}'s deployments, a UUID (list_deployments, `struct deploys list`)",
            words.place
        )),
        "range.deployment.repository" => "write the repository as owner/name, e.g. \"acme/checkout\"",
        "range.deployment.environment" => "write the environment as deployments record it, e.g. \"production\"",
        "range.deployment.nth" => "write a whole number from 1 (the latest) to 100",
        _ => return None,
    };
    Some(fix.to_string())
}

/// `errors._MISPLACED_QUERY_DOC_KEYS`.
fn misplaced_fix(key: &str) -> Option<&'static str> {
    Some(match key {
        "field" => "move \"field\" to the top level beside \"result\" and set it to a numeric field name (e.g. \"duration\")",
        "buckets" => "move \"buckets\" to the top level beside \"result\" and set it to a whole number from 2 to 100 (count of equal-width linear buckets, not explicit edges)",
        "traceId" => "move \"traceId\" to the top level beside \"result\" and set it to the trace ID string (e.g. \"4bf92f3577b34da6a3ce929d0e0e4736\")",
        "step" => "move \"step\" to the top level beside \"result\" (e.g. \"5m\")",
        _ => return None,
    })
}

/// `errors.pydantic_issues` of a query document's errors.
fn issues(errors: &[ModelError], surface: &Json, deployments: Option<&Words>) -> Vec<String> {
    errors
        .iter()
        .take(LIMIT)
        .map(|err| {
            let mut path = path(&err.loc, surface);
            if let Ctx::Cause(cause) = &err.ctx {
                let at = if cause.path.is_empty() {
                    path.as_str()
                } else {
                    cause.path.as_str()
                };
                return issue(at, &cause.message, &cause.fix);
            }
            let mut message = err
                .msg
                .strip_prefix("Value error, ")
                .unwrap_or(&err.msg)
                .to_string();
            let mut fix = fix_for(err.kind).to_string();
            match err.kind {
                "extra_forbidden" => {
                    let last = match err.loc.last() {
                        Some(Loc::Key(k)) => k.clone(),
                        Some(Loc::Index(i)) => i.to_string(),
                        None => String::new(),
                    };
                    let n = err.loc.len();
                    let in_query = n >= 3
                        && matches!(err.loc.get(n - 3), Some(Loc::Key(k)) if k == "queries")
                        && matches!(err.loc.get(n - 2), Some(Loc::Index(_)));
                    match misplaced_fix(&last).filter(|_| in_query) {
                        Some(moved) => {
                            message = format!(
                                "`{last}` belongs at the top level of the query document, not inside `queries`"
                            );
                            fix = moved.to_string();
                        }
                        None => message = "unknown key".into(),
                    }
                }
                "union_tag_invalid" | "union_tag_not_found" => {
                    path = if path.is_empty() {
                        "kind".into()
                    } else {
                        format!("{path}.kind")
                    };
                    match &err.ctx {
                        Ctx::Tag { tag, expected } => {
                            message = format!("unknown kind {}", str_repr(tag));
                            fix = format!("use one of {expected}");
                        }
                        _ => {
                            message = "`kind` is missing".into();
                            let kinds = if path.starts_with("derived[") {
                                "'extract', 'map', 'template'"
                            } else {
                                match path.as_str() {
                                    "kind" => "'monitor', 'query'",
                                    "detect.kind" => "'threshold', 'anomaly', 'forecast', 'outlier', 'composite', 'all', 'any'",
                                    _ => "the kinds in the guide",
                                }
                            };
                            fix = format!("add it: one of {kinds}");
                        }
                    }
                }
                _ => {}
            }
            if let Ctx::Pattern(pattern) = err.ctx {
                fix = if pattern.contains("(s|m|h|d)") {
                    "write a duration such as 30s, 5m, 1h or 1d (a whole number, then s, m, h or d)".into()
                } else if pattern.starts_with("^#") {
                    "start with # and a letter, then letters, digits or _ (at most 33 characters, e.g. #error_code)".into()
                } else if pattern.contains("{0,31}") {
                    "start with a letter and use only letters, digits and _ (at most 32 characters)".into()
                } else {
                    "match the pattern shown".into()
                };
            }
            if err.kind != "extra_forbidden" {
                let own = top_level_fix(&path)
                    .map(str::to_string)
                    .or_else(|| deployment_fix(&path, deployments?));
                if let Some(own) = own {
                    fix = own;
                }
            }
            issue(&path, &message, &fix)
        })
        .collect()
}

/// The issues Pydantic's checks of a query document's fields find (`pydantic_issues`), in order;
/// empty when they pass. Refused as unsupported where this port can't tell Pydantic's answer, and
/// for a range anchored to a deployment.
pub fn query_document_issues(surface: &Json) -> Result<Vec<String>, Fail> {
    query_document_issues_with(surface, None)
}

/// [`query_document_issues`] for a caller that looks up the deployment a range is anchored to
/// ([`crate::results::QueryOptions::deployments`]): the range is checked as any other form is, and
/// `deployments` is what texts call the one whose deployments it finds. `None` where it looks none up.
pub fn query_document_issues_with(
    surface: &Json,
    deployments: Option<&Words>,
) -> Result<Vec<String>, Fail> {
    let Json::Object(items) = surface else {
        return Err(Fail::Refused(Refusal::invalid(
            "a query document is an object",
        )));
    };
    let mut walk = Walk {
        errors: Vec::new(),
        unsupported: None,
        deployments: deployments.is_some(),
    };
    query_doc(&mut walk, items, false);
    if let Some(feature) = walk.unsupported {
        return Err(Fail::Refused(Refusal::Unsupported { feature }));
    }
    Ok(issues(&walk.errors, surface, deployments))
}

/// `QueryDoc.model_validate(surface)`'s errors from its fields, in Pydantic's order: none when the
/// fields pass (its own validator, `QueryDoc._shape`, is the caller's). Refused as unsupported where
/// [`query_document_issues`] is, among the first 20 errors.
pub fn query_doc_errors(surface: &Json) -> Result<Vec<ValidationIssue>, Fail> {
    query_doc_errors_with(surface, None)
}

/// [`query_doc_errors`] for a caller that looks up the deployment a range is anchored to, with
/// `deployments` as [`query_document_issues_with`] takes it.
pub fn query_doc_errors_with(
    surface: &Json,
    deployments: Option<&Words>,
) -> Result<Vec<ValidationIssue>, Fail> {
    let Json::Object(items) = surface else {
        return Err(Fail::Refused(Refusal::invalid(
            "a query document is an object",
        )));
    };
    let mut walk = Walk {
        errors: Vec::new(),
        unsupported: None,
        deployments: deployments.is_some(),
    };
    query_doc(&mut walk, items, true);
    if let Some(feature) = walk.unsupported {
        return Err(Fail::Refused(Refusal::Unsupported { feature }));
    }
    Ok(walk
        .errors
        .into_iter()
        .map(|error| ValidationIssue {
            kind: error.kind,
            loc: error.loc,
            msg: error.msg,
            input: error.input,
            expected_tags: match error.ctx {
                Ctx::Tag { expected, .. } => Some(expected),
                _ => None,
            },
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn issues_of(text: &str) -> Vec<String> {
        query_document_issues(&Json::parse(text).unwrap()).unwrap()
    }

    #[test]
    fn fields_then_unknown_keys() {
        assert_eq!(
            issues_of(r#"{"kind": "query", "zzz": 1, "result": "scalar", "aaa": 2}"#),
            vec![
                "range: Field required; add it",
                "zzz: unknown key; remove it, or check the key's spelling (keys are camelCase, e.g. groupBy, perEntity)",
                "aaa: unknown key; remove it, or check the key's spelling (keys are camelCase, e.g. groupBy, perEntity)",
            ]
        );
    }

    #[test]
    fn a_union_names_each_member() {
        assert_eq!(
            issues_of(r#"{"kind": "query", "range": {"last": "1h"}, "result": "scalar", "output": 5}"#),
            vec![
                "output.constrained-str: Input should be a valid string; write it as a JSON string",
                "output.list[constrained-str]: Input should be a valid list; write it as a JSON list",
            ]
        );
    }

    #[test]
    fn a_field_name_with_control_whitespace_around_it_is_refused_as_python_strips_it() {
        // Python's `str.strip` removes U+001C to U+001F, which Rust's `trim` keeps.
        for field in ["\\u001cduration", "duration\\u001f"] {
            let text = format!(
                r##"{{"kind": "query", "range": {{"last": "1h"}}, "result": "scalar", "queries": [{{"name": "a", "signal": "traces", "aggregation": "count()"}}], "derived": [{{"name": "#a", "signal": "traces", "field": "{field}", "kind": "map", "values": {{"a": "b"}}}}]}}"##
            );
            let issues = query_document_issues(&Json::parse(&text).unwrap()).unwrap();
            assert!(
                issues.iter().any(|issue| issue
                    .contains("must be a field name without leading or trailing whitespace")),
                "{field}: {issues:?}"
            );
        }
    }

    #[test]
    fn an_extract_pattern_is_checked_as_the_models_check_it() {
        // The hosted `validate_condition`'s answers; the first document's only error (no queries) is
        // `QueryDoc._shape`'s, the caller's.
        let issues = |pattern: &str| {
            let text = format!(
                r##"{{"kind": "query", "range": {{"last": "1h"}}, "result": "scalar", "derived": [{{"name": "#a", "signal": "traces", "field": "body", "kind": "extract", "pattern": "{pattern}"}}]}}"##
            );
            query_document_issues(&Json::parse(&text).unwrap()).unwrap()
        };
        assert_eq!(issues("a(b)"), Vec::<String>::new());
        assert_eq!(
            issues("a(b"),
            ["derived[#a].pattern: a group is never closed; close every ( with )"]
        );
        assert_eq!(
            issues("(a)(b)"),
            ["derived[#a].pattern: extract returns one capture group's text, and the pattern has 2; keep one ( ) around the part to return and write the others as (?: )"]
        );
    }

    #[test]
    fn a_derived_kind_none_of_its_tags_keeps_pydantic_s_message_and_the_tags_it_takes() {
        let errors = |derived: &str| {
            let text = format!(
                r#"{{"kind": "query", "range": {{"last": "1h"}}, "result": "scalar", "queries": [{{"name": "A", "signal": "traces", "aggregation": "count()"}}], "derived": [{derived}]}}"#
            );
            query_doc_errors(&Json::parse(&text).unwrap()).unwrap()
        };
        let tags = "'extract', 'map', 'template'";
        assert_eq!(
            errors(r##"{"name": "#d", "signal": "traces", "field": "span.name", "kind": "sensitive-fixture"}"##),
            vec![ValidationIssue {
                kind: "union_tag_invalid",
                loc: vec![key("derived"), Loc::Index(0)],
                msg: format!("Input tag 'sensitive-fixture' found using 'kind' does not match any of the expected tags: {tags}"),
                input: None,
                expected_tags: Some(tags),
            }]
        );
        assert_eq!(
            errors(r##"{"name": "#d", "signal": "traces", "field": "span.name", "kind": 7}"##)[0]
                .expected_tags,
            Some(tags)
        );
        // Not a tag that is none of the union's: no tags to name.
        let missing = errors(r##"{"name": "#d", "signal": "traces", "field": "span.name"}"##);
        assert_eq!(
            (missing[0].kind, missing[0].expected_tags),
            ("union_tag_not_found", None)
        );
        let field =
            errors(r##"{"name": "#d", "signal": "traces", "kind": "extract", "pattern": "(a)"}"##);
        assert_eq!((field[0].kind, field[0].expected_tags), ("missing", None));
    }
}
