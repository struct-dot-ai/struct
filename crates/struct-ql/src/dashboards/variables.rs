//! `dashboards.variables`: a dashboard's variable selections bound into a query document's filters,
//! only where the filter grammar places a variable ([`crate::parse::filter_variables`]).
//!
//! [`bind_query_variables`] answers as Python's does, in its order: the document checked as
//! `QueryDoc.model_validate` checks it (its fields, [`crate::model_errors::query_doc_errors_with`], then
//! its own validator, `QueryDoc._shape`); the selections' select modes; then each query's filter.
//! Every variable a filter names must have a selection, at a position its select mode fits
//! (`field = $v` for one value, `field IN $v` and `hasAny(field, $v)` / `hasAll(field, $v)` for a
//! list), with a picker field the query's signal can read. A selection of `all` leaves its predicate
//! out ([`crate::parse::omit_filter_predicates`]); every other one is written into the filter as a
//! literal (text quoted, with `\` and `'` escaped; a list in `( )` after `IN`, else in `[ ]`), within
//! the filter's 10,000 characters.
//!
//! Refused as unsupported (never decided) where the parser has no answer for a filter
//! ([`crate::parse::Unparsed::Failed`]) or the document's check is refused.

use crate::contract::{QueryDoc, Signal};
use crate::errors::{Fail, Refusal};
use crate::fields::{resolve, FieldKind};
use crate::json::Json;
use crate::model_errors::{query_doc_errors_with, ValidationIssue};
use crate::parse::{
    filter_variables, omit_with_compaction, FilterVariable, Unparsed, VariablePosition, MAX_TEXT,
};
use crate::parser::Parser;
use crate::pyfmt::float_repr;
use crate::scope::Words;

/// `MAX_FILTER_CHARS`: a filter's most characters, as sent and once its variables are written in.
pub const MAX_FILTER_CHARS: usize = MAX_TEXT;

const VAR_POSITIONS_HELP: &str = "Variables can only be used as `field = $v`, `field IN $v`, or `hasAny(field, $v)` / `hasAll(field, $v)`.";

/// `VariableScalar`: one selected value.
#[derive(Clone, Debug, PartialEq)]
pub enum Scalar {
    Str(String),
    Bool(bool),
    Int(i128),
    Float(f64),
}

/// A selection's value: one value (the text `all` leaves the predicate out), or a list.
#[derive(Clone, Debug, PartialEq)]
pub enum SelectionValue {
    One(Scalar),
    List(Vec<Scalar>),
}

impl SelectionValue {
    /// Python's `value == "all"`: the text `all`, never a list that holds it.
    fn is_all(&self) -> bool {
        matches!(self, SelectionValue::One(Scalar::Str(text)) if text == "all")
    }
}

/// `TelemetryQueryVariable`: one variable's selection, as a request carries it.
#[derive(Clone, Debug, PartialEq)]
pub struct Selection {
    pub name: String,
    /// The picker's field: the field the variable's values are read from.
    pub field: String,
    pub multi: bool,
    pub value: SelectionValue,
}

/// Why a binding is refused, as Python raises it.
#[derive(Clone, Debug, PartialEq)]
pub enum BindError {
    /// `QueryDoc.model_validate`'s `ValidationError`: its errors, in Pydantic's order.
    Model(Vec<ValidationIssue>),
    /// `DashboardVariableError`: its text.
    Variable(String),
}

fn unported(what: &str) -> Fail {
    Fail::Refused(Refusal::unsupported(what))
}

/// Python's `len()` of a text: its code points.
fn length(text: &str) -> i64 {
    i64::try_from(text.chars().count()).unwrap_or(i64::MAX)
}

/// `unsupported_position`.
pub fn unsupported_position(qid: &str, name: &str) -> String {
    format!(
        "Query '{qid}' uses variable '${name}' in an unsupported position. {VAR_POSITIONS_HELP}"
    )
}

/// `position_problem`: why `variable` can't bind here, an unsupported position or a select mode that
/// doesn't fit it; none when it can.
pub fn position_problem(qid: &str, variable: &FilterVariable, multi: bool) -> Option<String> {
    let name = &variable.name;
    match variable.position {
        VariablePosition::Unsupported => Some(unsupported_position(qid, name)),
        VariablePosition::Eq if multi => Some(format!(
            "Query '{qid}' compares multi-select variable '${name}' with '='. \
             Use 'IN ${name}' or 'hasAny(<field>, ${name})' instead (or set 'multi': false on variable '{name}')."
        )),
        VariablePosition::In if !multi => Some(format!(
            "Query '{qid}' uses single-select variable '${name}' with 'IN'. \
             Use '= ${name}' instead (or set 'multi': true on variable '{name}')."
        )),
        VariablePosition::Array if !multi => Some(format!(
            "Query '{qid}' passes single-select variable '${name}' to 'hasAny'/'hasAll', which take a list. \
             Set 'multi': true on variable '{name}', or use '<field> = ${name}'."
        )),
        _ => None,
    }
}

/// `_format_literal_bounded`: the literal of `value` in at most `remaining` characters, or none.
fn format_literal_bounded(value: &Scalar, remaining: i64) -> Option<String> {
    if remaining < 1 {
        return None;
    }
    let text = match value {
        Scalar::Bool(true) => "true".to_string(),
        Scalar::Bool(false) => "false".to_string(),
        Scalar::Int(n) => n.to_string(),
        Scalar::Float(x) => float_repr(*x),
        Scalar::Str(text) => {
            // Quoted: two quotes, and each `\` and `'` escaped.
            if remaining < 2 || length(text) > remaining - 2 {
                return None;
            }
            let mut out = String::from("'");
            let mut used = 2;
            for c in text.chars() {
                if c == '\\' || c == '\'' {
                    used += 2;
                    if used > remaining {
                        return None;
                    }
                    out.push('\\');
                } else {
                    used += 1;
                    if used > remaining {
                        return None;
                    }
                }
                out.push(c);
            }
            out.push('\'');
            return Some(out);
        }
    };
    (length(&text) <= remaining).then_some(text)
}

/// `_format_list_bounded`: the literals of `items`, comma-separated between `open` and `close`, in at
/// most `remaining` characters, or none.
fn format_list_bounded(
    items: &[Scalar],
    remaining: i64,
    open: char,
    close: char,
) -> Option<String> {
    let mut used = 2;
    if used > remaining {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let separator = if index > 0 { 2 } else { 0 };
        if used + separator >= remaining {
            return None;
        }
        let literal = format_literal_bounded(item, remaining - used - separator)?;
        used += separator + length(&literal);
        parts.push(literal);
    }
    Some(format!("{open}{}{close}", parts.join(", ")))
}

fn default_literal(
    selection: &Selection,
    signal: Signal,
    position: VariablePosition,
    remaining: i64,
) -> Option<String> {
    let fallback;
    let values = if selection.value.is_all() {
        fallback = match resolve(signal, &selection.field).map(|field| field.kind) {
            Ok(FieldKind::Number | FieldKind::Time) => Scalar::Int(0),
            _ => Scalar::Str("__var__".into()),
        };
        std::slice::from_ref(&fallback)
    } else {
        match &selection.value {
            SelectionValue::List(items) => items.as_slice(),
            SelectionValue::One(item) => std::slice::from_ref(item),
        }
    };
    match position {
        VariablePosition::In => format_list_bounded(values, remaining, '(', ')'),
        VariablePosition::Array => format_list_bounded(values, remaining, '[', ']'),
        _ => format_literal_bounded(values.first()?, remaining),
    }
}

pub fn expand_default_filter(
    filter: &str,
    refs: &[FilterVariable],
    defaults: &[Selection],
    signal: Signal,
) -> Result<Result<String, String>, Fail> {
    substitute_vars_bounded(filter, refs, defaults, Some(signal))
}

/// `substitute_vars_bounded`: `filter` with each of `refs` written as its selection's literal, or why
/// that passes the filter's limit. A selection missing for a variable is Python's `KeyError`.
fn substitute_vars_bounded(
    filter: &str,
    refs: &[FilterVariable],
    selections: &[Selection],
    defaults_for: Option<Signal>,
) -> Result<Result<String, String>, Fail> {
    let value_label = if defaults_for.is_some() {
        "default"
    } else {
        "selection"
    };
    let budget = MAX_FILTER_CHARS as i64;
    let chars: Vec<char> = filter.chars().collect();
    let total = length(filter);
    if total > budget {
        return Ok(Err(format!(
            "filter is {total} characters long (limit {budget}). Shorten the filter expression."
        )));
    }
    if refs.is_empty() {
        return Ok(Ok(filter.to_string()));
    }
    // Python's slice `filter[start:end]`: empty when `start` is past `end`.
    let slice = |start: usize, end: usize| -> String {
        let end = end.min(chars.len());
        if start >= end {
            return String::new();
        }
        chars
            .get(start..end)
            .map(|part| part.iter().collect())
            .unwrap_or_default()
    };
    let mut cached: Vec<(&str, VariablePosition, String)> = Vec::new();
    let mut out = String::new();
    let mut expanded = 0i64;
    let mut cursor = 0usize;
    for variable in refs {
        expanded += variable.start as i64 - cursor as i64;
        let remaining = budget - expanded;
        let known = cached
            .iter()
            .find(|(name, position, _)| *name == variable.name && *position == variable.position)
            .map(|(_, _, text)| text.clone());
        let replacement = match known {
            Some(text) => Some(text),
            None => {
                let selection = selections
                    .iter()
                    .find(|s| s.name == variable.name)
                    .ok_or_else(|| {
                        Fail::Refused(Refusal::invalid(format!(
                            "a filter's variable {} has no selection once its predicates are left out",
                            variable.name
                        )))
                    })?;
                match (defaults_for, &selection.value) {
                    (Some(signal), _) => {
                        default_literal(selection, signal, variable.position, remaining)
                    }
                    (None, SelectionValue::List(items)) => {
                        let (open, close) = if variable.position == VariablePosition::In {
                            ('(', ')')
                        } else {
                            ('[', ']')
                        };
                        format_list_bounded(items, remaining, open, close)
                    }
                    (None, SelectionValue::One(value)) => format_literal_bounded(value, remaining),
                }
            }
        };
        let Some(replacement) = replacement.filter(|text| length(text) <= remaining) else {
            return Ok(Err(format!(
                "filter exceeds the {budget}-character StructQL limit after expanding variable '${}'. \
                 Shorten the filter or reduce the variable's {value_label} list size.",
                variable.name
            )));
        };
        match cached
            .iter_mut()
            .find(|(name, position, _)| *name == variable.name && *position == variable.position)
        {
            Some(slot) => slot.2 = replacement.clone(),
            None => cached.push((&variable.name, variable.position, replacement.clone())),
        }
        expanded += length(&replacement);
        out.push_str(&slice(cursor, variable.start));
        out.push_str(&replacement);
        cursor = variable.end;
    }
    if expanded + total - cursor as i64 > budget {
        return Ok(Err(format!(
            "filter exceeds the {budget}-character StructQL limit after variable expansion. \
             Shorten the filter or reduce variable {value_label}s."
        )));
    }
    out.push_str(&slice(cursor, chars.len()));
    Ok(Ok(out))
}

/// A filter's variables, or the refusal of a filter the parser has no answer for.
fn variables_of(text: &str) -> Result<Vec<FilterVariable>, Fail> {
    match filter_variables(text) {
        Ok(found) => Ok(found),
        Err(Unparsed::Failed(why)) => Err(unported(&why)),
        Err(Unparsed::Syntax(e)) => Err(unported(&format!(
            "reading a filter's variables, which Python answers without a syntax error: {}",
            e.hint
        ))),
    }
}

/// `object` with `key` set to `value`: in its place when it has the key, else last.
fn set(object: &mut Json, key: &str, value: Json) {
    if let Json::Object(items) = object {
        match items.iter_mut().find(|(k, _)| k == key) {
            Some(slot) => slot.1 = value,
            None => items.push((key.to_string(), value)),
        }
    }
}

/// `bind_query_variables`: `document` with `selections` bound into its queries' filters, or why
/// Python refuses it.
pub fn bind_query_variables(
    document: &Json,
    selections: &[Selection],
    parser: &dyn Parser,
) -> Result<Result<Json, BindError>, Fail> {
    bind_query_variables_with(document, selections, parser, None)
}

/// [`bind_query_variables`] for a caller that looks up the deployment a range is anchored to, with
/// `deployments` as [`crate::validate::validate_condition_with`] takes it.
pub fn bind_query_variables_with(
    document: &Json,
    selections: &[Selection],
    parser: &dyn Parser,
    deployments: Option<&Words>,
) -> Result<Result<Json, BindError>, Fail> {
    bind(document, selections, parser, None, deployments)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DefaultForm {
    Validation,
    Probe,
}

impl DefaultForm {
    pub fn bind(
        self,
        document: &Json,
        defaults: &[Selection],
        parser: &dyn Parser,
    ) -> Result<Result<Json, BindError>, Fail> {
        bind(document, defaults, parser, Some(self), None)
    }
}

fn bind(
    document: &Json,
    selections: &[Selection],
    parser: &dyn Parser,
    form: Option<DefaultForm>,
    deployments: Option<&Words>,
) -> Result<Result<Json, BindError>, Fail> {
    if document.as_object().is_none() {
        return Err(Fail::Refused(Refusal::invalid(
            "a query document is an object",
        )));
    }
    let errors = query_doc_errors_with(document, deployments)?;
    if !errors.is_empty() {
        return Ok(Err(BindError::Model(errors)));
    }
    let doc = QueryDoc::from_json_fields(document).map_err(|_| {
        unported("reading a query document whose fields pass as the hosted API's models read it")
    })?;
    if let Err(e) = crate::validate::query_doc_shape(&doc, parser)? {
        // A model validator's error: at the document, with the document as its input.
        return Ok(Err(BindError::Model(vec![ValidationIssue {
            kind: "value_error",
            loc: Vec::new(),
            msg: format!("Value error, {}", e.text()),
            input: Some(document.clone()),
            expected_tags: None,
        }])));
    }
    let refused = |text: String| Ok(Err(BindError::Variable(text)));
    let mut variables: Vec<&Selection> = Vec::new();
    for selection in selections {
        let name = &selection.name;
        if variables.iter().any(|known| known.name == *name) {
            return refused(format!(
                "Duplicate variable name '{name}'. Give each variable a unique name."
            ));
        }
        variables.push(selection);
        match &selection.value {
            SelectionValue::List(_) if !selection.multi => {
                return refused(format!(
                    "Variable '{name}' is single-select but its value is a list. Use a single value (or 'all')."
                ))
            }
            SelectionValue::List(items) if items.is_empty() => {
                return refused(format!(
                    "Variable '{name}' needs at least one selected value (or 'all')."
                ))
            }
            SelectionValue::One(_) if selection.multi && !selection.value.is_all() => {
                return refused(format!(
                    "Variable '{name}' is multi-select. Use a list of values (or 'all')."
                ))
            }
            _ => {}
        }
    }

    let sources: &[Json] = document
        .get("queries")
        .and_then(Json::as_array)
        .unwrap_or(&[]);
    let mut queries: Vec<Json> = Vec::with_capacity(sources.len());
    for (source, sub) in sources.iter().zip(&doc.queries) {
        let qid = &sub.name;
        let Some(text) = sub.filter.as_deref().filter(|text| !text.is_empty()) else {
            queries.push(source.clone());
            continue;
        };
        if length(text) > MAX_FILTER_CHARS as i64 {
            return refused(format!(
                "Query '{qid}' filter exceeds the {MAX_FILTER_CHARS}-character limit."
            ));
        }
        let mut refs = variables_of(text)?;
        if refs.is_empty() {
            queries.push(source.clone());
            continue;
        }
        let mut omitted: Vec<usize> = Vec::new();
        for variable in &refs {
            let Some(selection) = variables.iter().find(|s| s.name == variable.name) else {
                let name = if variable.name.chars().count() <= 32 {
                    variable.name.clone()
                } else {
                    format!("{}…", variable.name.chars().take(32).collect::<String>())
                };
                return refused(format!(
                    "Query '{qid}' references undefined variable '${name}'."
                ));
            };
            if let Some(problem) = position_problem(qid, variable, selection.multi) {
                return refused(problem);
            }
            if variable.position == VariablePosition::Unparsed {
                return refused(format!(
                    "Query '{qid}' has an invalid filter. Fix its syntax before binding variables."
                ));
            }
            if crate::fields::resolve(sub.signal, &selection.field).is_err() {
                return refused(format!(
                    "Query '{qid}' cannot read the picker field for variable '${}' on {}.",
                    variable.name,
                    sub.signal.as_str()
                ));
            }
            if form != Some(DefaultForm::Validation) && selection.value.is_all() {
                omitted.push(variable.start);
            }
        }

        let mut bound = source.clone();
        let original = text;
        let mut text = text.to_string();
        if !omitted.is_empty() {
            match omit_with_compaction(&text, &omitted) {
                Ok((Some(_), true)) if form == Some(DefaultForm::Probe) => {}
                Ok((Some(rest), _)) => {
                    refs = variables_of(&rest)?;
                    text = rest;
                }
                Ok((None, _)) => {
                    if let Json::Object(items) = &mut bound {
                        items.retain(|(key, _)| key != "filter");
                    }
                    queries.push(bound);
                    continue;
                }
                Err(Unparsed::Syntax(e)) => {
                    return refused(format!("Query '{qid}' filter: {}.", e.hint));
                }
                Err(Unparsed::Failed(why)) => return Err(unported(&why)),
            }
        }
        let mut result =
            substitute_vars_bounded(&text, &refs, selections, form.map(|_| sub.signal))?;
        if result.is_err() && form == Some(DefaultForm::Probe) && !omitted.is_empty() {
            result =
                expand_default_filter(original, &variables_of(original)?, selections, sub.signal)?;
        }
        match result {
            Ok(expanded) => set(&mut bound, "filter", Json::Str(expanded)),
            Err(error) => return refused(format!("Query '{qid}' {error}")),
        }
        queries.push(bound);
    }

    let mut bound = document.clone();
    if document.get("queries").is_some() {
        set(&mut bound, "queries", Json::Array(queries));
    }
    Ok(Ok(bound))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_save_probe_keeps_a_predicate_when_omission_needs_compaction() {
        let parser = crate::TextParser::shared();
        let defaults = [Selection {
            name: "x".into(),
            field: "duration".into(),
            multi: false,
            value: SelectionValue::One(Scalar::Str("all".into())),
        }];
        let filters = |doc: &Json| {
            doc.get("queries")
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .map(|q| q.get("filter").and_then(Json::as_str).map(str::to_owned))
                .collect::<Vec<_>>()
        };
        for n in [MAX_FILTER_CHARS - 1, MAX_FILTER_CHARS] {
            let right = "(resource.fast='ok')";
            let overhead = "(service.name='')a=$x".len() + right.len();
            let left = format!("(service.name='{}')", "雪".repeat(n - overhead));
            let raw = format!("{left}a=$x{right}");
            let doc = Json::parse(&format!(r#"{{
                "kind":"query","result":"scalar","output":"main","range":{{"last":"1h"}},
                "queries":[
                    {{"name":"main","signal":"traces","aggregation":"count()","filter":"{raw}"}},
                    {{"name":"other","signal":"traces","aggregation":"count()","filter":"b=$x AND c=2"}},
                    {{"name":"dropped","signal":"traces","aggregation":"count()","filter":"d=$x"}}
                ]
            }}"#)).unwrap();
            let viewer = bind_query_variables(&doc, &defaults, &*parser)
                .unwrap()
                .unwrap();
            let probe = DefaultForm::Probe
                .bind(&doc, &defaults, &*parser)
                .unwrap()
                .unwrap();
            let compact = n == MAX_FILTER_CHARS;
            for (bound, keep) in [(&viewer, false), (&probe, compact)] {
                let separator = if keep {
                    "a=0"
                } else if compact {
                    " "
                } else {
                    " AND "
                };
                let expected = format!("{left}{separator}{right}");
                let got = filters(bound);
                assert_eq!(
                    got[0].as_ref().unwrap().chars().count(),
                    expected.chars().count()
                );
                assert_eq!(got, [Some(expected), Some("c=2".into()), None]);
            }
        }
    }

    #[test]
    fn defaults_use_the_picker_kind_on_each_signal_and_the_grammar_position() {
        let mut x = Selection {
            name: "x".into(),
            field: "duration".into(),
            multi: false,
            value: SelectionValue::One(Scalar::Str("all".into())),
        };
        let expand = |text: &str, selection: &Selection, signal| {
            let refs = filter_variables(text).unwrap();
            expand_default_filter(text, &refs, std::slice::from_ref(selection), signal)
                .unwrap()
                .unwrap()
        };
        assert_eq!(expand("a=$x", &x, Signal::Traces), "a=0");
        assert_eq!(expand("a=$x", &x, Signal::Logs), "a='__var__'");
        x.field = "timestamp".into();
        assert_eq!(expand("a=$x", &x, Signal::Logs), "a=0");
        x.field = "service.name".into();
        x.multi = true;
        let filter = "a IN $x OR hasAny(b, $x)";
        assert_eq!(
            expand(filter, &x, Signal::Traces),
            "a IN ('__var__') OR hasAny(b, ['__var__'])"
        );
        x.value = SelectionValue::List(vec![
            Scalar::Str("all".into()),
            Scalar::Bool(true),
            Scalar::Float(1e16),
        ]);
        assert_eq!(
            expand(filter, &x, Signal::Logs),
            "a IN ('all', true, 1e+16) OR hasAny(b, ['all', true, 1e+16])"
        );
    }

    #[test]
    fn escaped_literals_and_cached_replacements_count_characters_not_bytes() {
        let filter = "a=$x OR b=$x";
        let refs = filter_variables(filter).unwrap();
        let expand = |n| {
            let value = Scalar::Str(format!("{}'\\", "雪".repeat(n)));
            let x = Selection {
                name: "x".into(),
                field: "service.name".into(),
                multi: false,
                value: SelectionValue::One(value),
            };
            expand_default_filter(filter, &refs, &[x], Signal::Traces).unwrap()
        };
        let full = expand(4990).unwrap();
        assert_eq!(full.chars().count(), MAX_FILTER_CHARS);
        assert!(full.ends_with("\\'\\\\'"));
        assert!(expand(4991)
            .unwrap_err()
            .contains("after expanding variable '$x'"));
    }

    #[test]
    fn literals_are_written_as_python_writes_them_within_the_budget() {
        let text = |s: &str| Scalar::Str(s.to_string());
        assert_eq!(
            format_literal_bounded(&text("it's a \\ test"), 100).as_deref(),
            Some("'it\\'s a \\\\ test'")
        );
        assert_eq!(
            format_literal_bounded(&Scalar::Float(1e16), 100).as_deref(),
            Some("1e+16")
        );
        assert_eq!(
            format_literal_bounded(&Scalar::Int(-7), 2).as_deref(),
            Some("-7")
        );
        assert_eq!(format_literal_bounded(&Scalar::Int(-7), 1), None);
        assert_eq!(format_literal_bounded(&text("ab"), 3), None);
        assert_eq!(
            format_literal_bounded(&text("ab"), 4).as_deref(),
            Some("'ab'")
        );
        assert_eq!(format_literal_bounded(&text("'"), 3), None);
        assert_eq!(
            format_list_bounded(&[text("a"), Scalar::Bool(true)], 100, '(', ')').as_deref(),
            Some("('a', true)")
        );
        assert_eq!(
            format_list_bounded(&[text("a")], 5, '[', ']').as_deref(),
            Some("['a']")
        );
        assert_eq!(format_list_bounded(&[text("a")], 4, '[', ']'), None);
    }
}
