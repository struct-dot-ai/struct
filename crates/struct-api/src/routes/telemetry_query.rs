//! `POST /api/telemetry/query`, as the hosted route answers it (`telemetry_routes.query_telemetry`,
//! `TelemetryQueryRequest`, and the query tool it runs): the request's checks here, the document's
//! check, run and plan in [`crate::store::telemetry::answer_document`].
//!
//! The request takes `document` and, opt in, `variables`, as the contract's `TelemetryQueryRequest`
//! has them. The contract's request also has `dashboard`, the dashboard viewer's mark, with which the
//! hosted route runs a read under its dashboard read budget, without row estimates. This server's
//! route ignores the mark, whatever its shape, and a marked read runs as any other: with its row
//! estimates, and `budgetStop` and `stepWidened` null. [`answer_dashboard_read`], the open core's
//! dashboard-read operation, answers the same request with the mark honoured: the mark is checked
//! as the hosted route checks it, and a marked read runs as a dashboard viewer's
//! ([`crate::store::telemetry::answer_document`]'s module). A caller with a reader for dashboard
//! reads calls it; the dashboards' own panel reads will too.
//!
//! A request that carries `variables` (even an empty list) binds a dashboard's variable selections
//! into the document's filters before it runs, as the hosted route does
//! ([`struct_ql::dashboards::variables`]): its problems are listed without the values sent (at most
//! 8, each a type, a place and a reason, a key the caller chose shown as `<key>`, a validator's
//! message that repeats the input as `Invalid value.`, and a derived field's `kind` that is none of
//! its tags by the tags it takes, not the kind sent), the document is checked as the models check
//! it before any selection, and the answer's `boundDocument` is the document that ran.

use std::sync::Arc;

use axum::response::{IntoResponse, Response};
use http::StatusCode;
use serde_json::{json, Value};
use struct_ql::contract::is_name;
use struct_ql::dashboards::variables::{BindError, Scalar, Selection, SelectionValue};
use struct_ql::json::ParseFailure;
use struct_ql::limits::ReadBudget;
use struct_ql::model_errors::{Loc, ValidationIssue, QUERY_DOC_NAMES};
use struct_ql::Json;

use tokio::time::Instant;

use crate::error::{json_response, ApiError};
use crate::server::{Ctx, HandlerFuture};
use crate::store::telemetry::query::answer_dashboard_document;
use crate::store::telemetry::{answer_document, bind_variables, Telemetry, TelemetryReader};
use crate::time::Clock;
use crate::validation::{self, Issues, Path};

/// `schemas.telemetry.MAX_QUERY_DOCUMENT_CHARS`.
const MAX_QUERY_DOCUMENT_CHARS: usize = 65_536;
/// `schemas.dashboard_variables.MAX_DASHBOARD_VARIABLES`: the most selections one request carries.
const MAX_DASHBOARD_VARIABLES: usize = 20;
/// `schemas.dashboard_variables.VariableField`'s longest picker field.
const MAX_VARIABLE_FIELD_CHARS: usize = 160;
/// The most problems an answer to a request with variables lists (`exc.errors()[:8]`).
const MAX_PROBLEMS: usize = 8;
const SQL_REFUSAL: &str = "Struct no longer runs SQL queries. Upgrade the CLI (npm install -g \
     @struct-ai/cli@latest) and send a query document: \
     https://docs.struct.ai/observability/query-language";
/// `input_free_validation.schema_names(TelemetryQueryRequest)`: the names a problem's place keeps.
const REQUEST_NAMES: [&str; 9] = [
    "dashboard",
    "document",
    "field",
    "id",
    "multi",
    "name",
    "panel",
    "value",
    "variables",
];
/// A selection's own keys (`TelemetryQueryVariable`).
const SELECTION_KEYS: [&str; 4] = ["name", "field", "multi", "value"];
/// The dashboard viewer's mark's own keys (`TelemetryQueryDashboard`).
const MARK_KEYS: [&str; 2] = ["id", "panel"];
/// `DashboardMarkText`'s longest text.
const MAX_MARK_CHARS: usize = 200;
/// `DashboardMarkText`'s pattern: PostgreSQL text holds no NUL.
const MARK_PATTERN: &str = r"^[^\x00]+$";
/// The members of a selection's value (`VariableScalar | list[VariableScalar]`), as Pydantic names
/// them in a place, with each one's error.
const SCALAR_MEMBERS: [(&str, &str, &str); 4] = [
    ("str", "string_type", "Input should be a valid string"),
    ("bool", "bool_type", "Input should be a valid boolean"),
    ("int", "int_type", "Input should be a valid integer"),
    ("float", "float_type", "Input should be a valid number"),
];
const LIST_MEMBER: &str = "list[union[str,bool,int,float]]";

fn not_built(message: &str) -> ApiError {
    ApiError::typed(StatusCode::NOT_IMPLEMENTED, "not_built_yet", message)
}

/// Python's `json.dumps(value, ensure_ascii=False, separators=(",", ":"))`'s length.
fn compact_length(value: &Value) -> usize {
    Json::parse(&value.to_string())
        .ok()
        .map_or(usize::MAX, |json| compact_chars(&json))
}

/// [`compact_length`] of a value read in its order, with its numbers as written.
fn compact_chars(json: &Json) -> usize {
    json.python_dumps(false, false, true)
        .map_or(usize::MAX, |text| text.chars().count())
}

/// `TelemetryQueryRequest`'s checks of a request without variables: the body, its `document` and
/// the refused `sql`; with `mark`, the dashboard viewer's mark too, as it was sent
/// ([`mark_problems`]).
fn request_document(body: Option<&Value>, mark: Option<Option<&Json>>) -> Result<(), ApiError> {
    let mut issues = Issues::new();
    let Some(body) = body.filter(|body| !body.is_null()) else {
        issues.missing(&Path::body(), Value::Null);
        return Err(issues.finish().unwrap_err());
    };
    let Value::Object(fields) = body else {
        issues.push(
            "model_attributes_type",
            &Path::body(),
            "Input should be a valid dictionary or object to extract fields from",
            body.clone(),
            None,
        );
        return Err(issues.finish().unwrap_err());
    };
    if fields.contains_key("sql") {
        issues.value_error(&Path::body(), SQL_REFUSAL, body.clone());
        return Err(issues.finish().unwrap_err());
    }
    let at = Path::body().key("document");
    match fields.get("document") {
        None => issues.missing(&at, body.clone()),
        Some(document @ Value::Object(_)) => {
            if compact_length(document) > MAX_QUERY_DOCUMENT_CHARS {
                issues.value_error(
                    &at,
                    "the query document is over 65,536 characters",
                    document.clone(),
                );
            }
        }
        Some(other) => issues.push(
            "dict_type",
            &at,
            "Input should be a valid dictionary",
            other.clone(),
            None,
        ),
    }
    if let (Some(sent), Some(dashboard)) = (mark, fields.get("dashboard")) {
        for problem in mark_problems(dashboard, sent) {
            let at = problem
                .at
                .iter()
                .fold(Path::body().key("dashboard"), |at, key| at.key(key));
            issues.push(problem.kind, &at, problem.msg, problem.input, problem.ctx);
        }
    }
    issues.finish()
}

/// One problem with the dashboard viewer's mark, as Pydantic gives it: its type, the keys under
/// `dashboard` it is at, its message, its input and its context.
struct MarkProblem {
    kind: &'static str,
    at: Vec<String>,
    msg: String,
    input: Value,
    ctx: Option<Value>,
}

/// `TelemetryQueryRequest.dashboard`'s checks (`TelemetryQueryDashboard`, strict, no other keys):
/// the dashboard viewer's mark is null, or an object of an `id` and an optional `panel`, each a
/// text of 1 to 200 characters without NUL. Its keys' problems come in the model's order, then
/// each key it doesn't have, in the order `sent` (the mark as it was sent) has them.
fn mark_problems(mark: &Value, sent: Option<&Json>) -> Vec<MarkProblem> {
    let mut problems = Vec::new();
    let fields = match mark {
        Value::Null => return problems,
        Value::Object(fields) => fields,
        other => {
            problems.push(MarkProblem {
                kind: "model_attributes_type",
                at: Vec::new(),
                msg: "Input should be a valid dictionary or object to extract fields from".into(),
                input: other.clone(),
                ctx: None,
            });
            return problems;
        }
    };
    match fields.get("id") {
        None => problems.push(MarkProblem {
            kind: "missing",
            at: vec!["id".into()],
            msg: "Field required".into(),
            input: mark.clone(),
            ctx: None,
        }),
        Some(id) => problems.extend(mark_text("id", id)),
    }
    if let Some(panel) = fields.get("panel").filter(|panel| !panel.is_null()) {
        problems.extend(mark_text("panel", panel));
    }
    let keys: Vec<&str> = match sent {
        Some(Json::Object(items)) => items.iter().map(|(key, _)| key.as_str()).collect(),
        _ => fields.keys().map(String::as_str).collect(),
    };
    // A key sent twice is listed once, where it was first sent, with the value sent last: the body
    // as read (`struct_ql::Json`) and `fields` each hold a key once.
    for key in keys.into_iter().filter(|key| !MARK_KEYS.contains(key)) {
        if let Some(value) = fields.get(key) {
            problems.push(MarkProblem {
                kind: "extra_forbidden",
                at: vec![key.to_owned()],
                msg: "Extra inputs are not permitted".into(),
                input: value.clone(),
                ctx: None,
            });
        }
    }
    problems
}

/// `DashboardMarkText`, strictly: a text of 1 to 200 characters that matches [`MARK_PATTERN`], or
/// its first problem.
fn mark_text(key: &str, value: &Value) -> Option<MarkProblem> {
    let problem = |kind: &'static str, msg: String, ctx: Option<Value>| MarkProblem {
        kind,
        at: vec![key.to_owned()],
        msg,
        input: value.clone(),
        ctx,
    };
    let Value::String(text) = value else {
        return Some(problem(
            "string_type",
            "Input should be a valid string".into(),
            None,
        ));
    };
    let length = text.chars().count();
    if length < 1 {
        Some(problem(
            "string_too_short",
            "String should have at least 1 character".into(),
            Some(json!({ "min_length": 1 })),
        ))
    } else if length > MAX_MARK_CHARS {
        Some(problem(
            "string_too_long",
            format!("String should have at most {MAX_MARK_CHARS} characters"),
            Some(json!({ "max_length": MAX_MARK_CHARS })),
        ))
    } else if text.contains('\0') {
        Some(problem(
            "string_pattern_mismatch",
            format!("String should match pattern '{MARK_PATTERN}'"),
            Some(json!({ "pattern": MARK_PATTERN })),
        ))
    } else {
        None
    }
}

/// The body as it was sent, when this server can read it exactly ([`body_as_sent`]).
fn sent(raw_body: &[u8]) -> Option<Json> {
    Json::parse_typed(std::str::from_utf8(raw_body).ok()?).ok()
}

/// The body as it was sent: its keys in their order and its numbers as written, read again from its
/// text (the checks above read it sorted, its numbers as floats past 64 bits). A body holding what
/// Python reads and this server cannot read exactly (an integer past 128 bits) is not built, rather
/// than run as a document with another number in it.
fn body_as_sent(raw_body: &[u8]) -> Result<Json, ApiError> {
    let text = std::str::from_utf8(raw_body).map_err(|_| {
        tracing::error!("a checked query body is not UTF-8 when read again");
        ApiError::internal()
    })?;
    match Json::parse_typed(text) {
        Ok(body) => Ok(body),
        Err(ParseFailure::Port(why)) => {
            tracing::info!(%why, "a query body this server cannot read exactly");
            Err(not_built(
                "Reading a request exactly when it holds an integer past 128 bits (or JSON Python \
                 reads as NaN, an infinity or a lone surrogate) is not built yet.",
            ))
        }
        Err(ParseFailure::Python(problem)) => {
            tracing::error!(%problem, "a checked query body could not be read again");
            Err(ApiError::internal())
        }
    }
}

/// The document of a checked body without variables, as it was sent ([`body_as_sent`]).
fn document_as_sent(raw_body: &[u8]) -> Result<Json, ApiError> {
    body_as_sent(raw_body)?
        .get("document")
        .filter(|document| document.as_object().is_some())
        .cloned()
        .ok_or_else(|| {
            tracing::error!("a checked query body has no document when read again");
            ApiError::internal()
        })
}

// ── A request with variables ──

/// The problems found in a request with variables, stopping at the [`MAX_PROBLEMS`] it lists.
#[derive(Default)]
struct Problems(Vec<ValidationIssue>);

impl Problems {
    fn push(&mut self, kind: &'static str, loc: Vec<Loc>, msg: impl Into<String>) {
        if self.0.len() < MAX_PROBLEMS {
            self.0.push(ValidationIssue {
                kind,
                loc,
                msg: msg.into(),
                input: None,
                expected_tags: None,
            });
        }
    }

    /// A validator's own error, whose message is checked against `input` before it is shown.
    fn value_error(&mut self, loc: Vec<Loc>, message: &str, input: &Json) {
        if self.0.len() < MAX_PROBLEMS {
            self.0.push(ValidationIssue {
                kind: "value_error",
                loc,
                msg: format!("Value error, {message}"),
                input: Some(input.clone()),
                expected_tags: None,
            });
        }
    }
}

fn key(name: &str) -> Loc {
    Loc::Key(name.to_owned())
}

fn at(loc: &[Loc], part: Loc) -> Vec<Loc> {
    let mut out = loc.to_vec();
    out.push(part);
    out
}

/// Every string in a value, as the hosted API collects them to tell whether a message repeats the
/// input (`input_free_validation._strings`): strings, and the keys of objects that are not `known`
/// names, in the order they were sent; at most 64, each to its first 4,096 characters.
fn strings_in(value: &Json, known: &[&str]) -> Vec<String> {
    fn walk(item: &Json, known: &[&str], found: &mut Vec<String>) {
        if found.len() >= 64 {
            return;
        }
        match item {
            Json::Str(text) => found.push(text.chars().take(4096).collect()),
            Json::Object(items) => {
                for (name, nested) in items {
                    if !known.contains(&name.as_str()) && found.len() < 64 {
                        found.push(name.chars().take(4096).collect());
                    }
                    walk(nested, known, found);
                }
            }
            Json::Array(items) => {
                for nested in items {
                    walk(nested, known, found);
                }
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    walk(value, known, &mut found);
    found
}

/// `input_free_validation.echoes_input`: whether `message` repeats 8 characters of a string in
/// `value`, or a whole string of 4 to 8 characters ([`validation::repeats_any`]).
fn echoes_input(message: &str, value: &Json, known: &[&str]) -> bool {
    validation::repeats_any(message, &strings_in(value, known))
}

/// `input_free_validation._safe_message`: the problem's message, but for a discriminator's tag that
/// is none of the union's (`union_tag_invalid`), whose message repeats the tag sent, the tags the
/// schema takes, and a validator's own message that repeats the input, `Invalid value.`.
fn input_free_message(error: &ValidationIssue, known: &[&str]) -> String {
    match error.kind {
        "union_tag_invalid" => match error.expected_tags.filter(|tags| !tags.is_empty()) {
            Some(tags) => format!("The tag doesn't match any of the expected tags: {tags}"),
            None => validation::INVALID_VALUE.to_owned(),
        },
        "value_error" | "assertion_error"
            if error
                .input
                .as_ref()
                .is_some_and(|input| echoes_input(&error.msg, input, known)) =>
        {
            validation::INVALID_VALUE.to_owned()
        }
        _ => error.msg.clone(),
    }
}

/// `input_free_validation.input_free_errors(errors[:8], known)`, each place after `prefix`: a type,
/// a place and a reason ([`input_free_message`]), never the input.
fn input_free(errors: &[ValidationIssue], known: &[&str], prefix: &[&str]) -> Value {
    let detail: Vec<Value> = errors
        .iter()
        .take(MAX_PROBLEMS)
        .map(|error| {
            let mut loc: Vec<Value> = prefix.iter().map(|part| json!(part)).collect();
            loc.extend(error.loc.iter().map(|part| match part {
                Loc::Index(index) => json!(index),
                Loc::Key(name) => validation::input_free_key(name, known),
            }));
            json!({"type": error.kind, "loc": loc, "msg": input_free_message(error, known)})
        })
        .collect();
    json!({ "detail": detail })
}

fn unprocessable(body: &Value) -> axum::response::Response {
    json_response(StatusCode::UNPROCESSABLE_ENTITY, body)
}

/// One selected value, as the strict union's members take it.
fn scalar(value: &Json) -> Option<Scalar> {
    match value {
        Json::Str(text) => Some(Scalar::Str(text.clone())),
        Json::Bool(b) => Some(Scalar::Bool(*b)),
        Json::Int(n) => Some(Scalar::Int(*n)),
        Json::Float(x) => Some(Scalar::Float(*x)),
        _ => None,
    }
}

/// `TelemetryQueryVariable.value`: one value or a list of them, each a text, a boolean, an integer
/// or a number, strictly. Otherwise each member's errors, in the union's order.
fn selection_value(value: &Json, loc: &[Loc], problems: &mut Problems) -> Option<SelectionValue> {
    if let Some(one) = scalar(value) {
        return Some(SelectionValue::One(one));
    }
    let list = at(loc, key(LIST_MEMBER));
    let items = match value {
        Json::Array(items) => {
            let read: Vec<Option<Scalar>> = items.iter().map(scalar).collect();
            if read.iter().all(Option::is_some) {
                return Some(SelectionValue::List(read.into_iter().flatten().collect()));
            }
            Some(read)
        }
        _ => None,
    };
    for (member, kind, msg) in SCALAR_MEMBERS {
        problems.push(kind, at(loc, key(member)), msg);
    }
    match items {
        Some(read) => {
            for (index, _) in read.iter().enumerate().filter(|(_, item)| item.is_none()) {
                let item = at(&list, Loc::Index(index));
                for (member, kind, msg) in SCALAR_MEMBERS {
                    problems.push(kind, at(&item, key(member)), msg);
                }
            }
        }
        None => problems.push("list_type", list, "Input should be a valid list"),
    }
    None
}

/// `TelemetryQueryVariable` (strict, no other keys): one selection, or its problems.
fn selection(item: &Json, loc: &[Loc], problems: &mut Problems) -> Option<Selection> {
    let Json::Object(fields) = item else {
        problems.push(
            "model_attributes_type",
            loc.to_vec(),
            "Input should be a valid dictionary or object to extract fields from",
        );
        return None;
    };
    let name = match item.get("name") {
        None => {
            problems.push("missing", at(loc, key("name")), "Field required");
            None
        }
        Some(Json::Str(text)) if is_name(text) => Some(text.clone()),
        Some(Json::Str(_)) => {
            problems.push(
                "string_pattern_mismatch",
                at(loc, key("name")),
                "String should match pattern '^[A-Za-z][A-Za-z0-9_]{0,31}$'",
            );
            None
        }
        Some(_) => {
            problems.push(
                "string_type",
                at(loc, key("name")),
                "Input should be a valid string",
            );
            None
        }
    };
    let field = match item.get("field") {
        None => {
            problems.push("missing", at(loc, key("field")), "Field required");
            None
        }
        Some(Json::Str(text)) if text.is_empty() => {
            problems.push(
                "string_too_short",
                at(loc, key("field")),
                "String should have at least 1 character",
            );
            None
        }
        Some(Json::Str(text)) if text.chars().count() > MAX_VARIABLE_FIELD_CHARS => {
            problems.push(
                "string_too_long",
                at(loc, key("field")),
                format!("String should have at most {MAX_VARIABLE_FIELD_CHARS} characters"),
            );
            None
        }
        Some(Json::Str(text)) => Some(text.clone()),
        Some(_) => {
            problems.push(
                "string_type",
                at(loc, key("field")),
                "Input should be a valid string",
            );
            None
        }
    };
    let multi = match item.get("multi") {
        None => Some(false),
        Some(Json::Bool(b)) => Some(*b),
        Some(_) => {
            problems.push(
                "bool_type",
                at(loc, key("multi")),
                "Input should be a valid boolean",
            );
            None
        }
    };
    let value = match item.get("value") {
        None => {
            problems.push("missing", at(loc, key("value")), "Field required");
            None
        }
        Some(value) => selection_value(value, &at(loc, key("value")), problems),
    };
    let mut extra = false;
    for (name, _) in fields {
        if !SELECTION_KEYS.contains(&name.as_str()) {
            extra = true;
            problems.push(
                "extra_forbidden",
                at(loc, key(name)),
                "Extra inputs are not permitted",
            );
        }
    }
    match (name, field, multi, value) {
        (Some(name), Some(field), Some(multi), Some(value)) if !extra => Some(Selection {
            name,
            field,
            multi,
            value,
        }),
        _ => None,
    }
}

/// `TelemetryQueryRequest`'s checks of a request with variables (`_check_envelope`, then its
/// fields in order): the document and the selections, or the problems, in the hosted route's order.
/// The dashboard viewer's mark is checked last, given as `mark` (as read with the request's other
/// checks, its keys sorted: [`mark_problems`]); without it, it is not checked, as this server's
/// route ignores it.
fn opt_in_request(
    body: &Json,
    mark: Option<&Value>,
) -> Result<(Json, Vec<Selection>), Vec<ValidationIssue>> {
    let mut problems = Problems::default();
    let root = vec![key("body")];
    if body.get("sql").is_some() {
        problems.value_error(root, SQL_REFUSAL, body);
        return Err(problems.0);
    }
    if compact_chars(body) > MAX_QUERY_DOCUMENT_CHARS {
        problems.push(
            "query_request_too_long",
            root,
            "the query request is over 65,536 characters",
        );
        return Err(problems.0);
    }
    let document = match body.get("document") {
        None => {
            problems.push("missing", at(&root, key("document")), "Field required");
            None
        }
        Some(document @ Json::Object(_)) => {
            if compact_chars(document) > MAX_QUERY_DOCUMENT_CHARS {
                problems.value_error(
                    at(&root, key("document")),
                    "the query document is over 65,536 characters",
                    document,
                );
            }
            Some(document)
        }
        Some(_) => {
            problems.push(
                "dict_type",
                at(&root, key("document")),
                "Input should be a valid dictionary",
            );
            None
        }
    };
    let variables = at(&root, key("variables"));
    let mut selections = Vec::new();
    match body.get("variables") {
        Some(Json::Array(items)) if items.len() > MAX_DASHBOARD_VARIABLES => problems.push(
            "too_long",
            variables,
            format!(
                "List should have at most {MAX_DASHBOARD_VARIABLES} items after validation, not {}",
                items.len()
            ),
        ),
        Some(Json::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                if let Some(one) =
                    selection(item, &at(&variables, Loc::Index(index)), &mut problems)
                {
                    selections.push(one);
                }
            }
        }
        _ => problems.push("list_type", variables, "Input should be a valid list"),
    }
    if let Some(mark) = mark {
        for problem in mark_problems(mark, body.get("dashboard")) {
            let mut loc = at(&root, key("dashboard"));
            loc.extend(problem.at.iter().map(|part| key(part)));
            problems.push(problem.kind, loc, problem.msg);
        }
    }
    match document {
        Some(document) if problems.0.is_empty() => Ok((document.clone(), selections)),
        _ => Err(problems.0),
    }
}

/// `_query_params`: the document with the selections bound, or the hosted route's 422 for a
/// binding it refuses.
fn bound_document(
    document: &Json,
    selections: &[Selection],
) -> Result<Result<Json, axum::response::Response>, ApiError> {
    let refusal = |loc: &str, msg: &str| {
        Ok(Err(unprocessable(&json!({
            "detail": [{"type": "value_error", "loc": ["body", loc], "msg": msg}]
        }))))
    };
    match bind_variables(document, selections)? {
        Ok(bound) if compact_chars(&bound) > MAX_QUERY_DOCUMENT_CHARS => refusal(
            "document",
            "the expanded query document is over 65,536 characters",
        ),
        Ok(bound) => Ok(Ok(bound)),
        Err(BindError::Model(errors)) => Ok(Err(unprocessable(&input_free(
            &errors,
            &QUERY_DOC_NAMES,
            &["body", "document"],
        )))),
        Err(BindError::Variable(text)) => refusal("variables", &text),
    }
}

/// The request's document, checked as `TelemetryQueryRequest` checks it, with the selections it
/// carries bound; with `mark`, the dashboard viewer's mark is checked too. `Err` inside: the hosted
/// route's 422.
fn checked_document(
    body: Option<&Value>,
    raw_body: &[u8],
    mark: bool,
) -> Result<Result<Json, Response>, ApiError> {
    let fields = match body {
        Some(Value::Object(fields)) => Some(fields),
        _ => None,
    };
    if fields.is_some_and(|fields| fields.contains_key("variables")) {
        let sent = body_as_sent(raw_body)?;
        let marked = fields
            .and_then(|fields| fields.get("dashboard"))
            .filter(|_| mark);
        let (document, selections) = match opt_in_request(&sent, marked) {
            Ok(checked) => checked,
            Err(problems) => {
                return Ok(Err(unprocessable(&input_free(
                    &problems,
                    &REQUEST_NAMES,
                    &[],
                ))))
            }
        };
        return bound_document(&document, &selections);
    }
    let sent_body = mark.then(|| sent(raw_body));
    let sent_mark = sent_body
        .as_ref()
        .map(|sent| sent.as_ref().and_then(|sent| sent.get("dashboard")));
    request_document(body, sent_mark)?;
    document_as_sent(raw_body).map(Ok)
}

/// `POST /api/telemetry/query`.
pub(crate) fn query_telemetry(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let document = match checked_document(ctx.body.as_ref(), &ctx.raw_body, false)? {
            Ok(document) => document,
            Err(refused) => return Ok(refused),
        };
        let telemetry = ctx.app.telemetry().cloned().ok_or_else(|| {
            tracing::error!("telemetry is not configured: the server was built without a reader");
            ApiError::internal()
        })?;
        let installation = ctx.app.config().installation_id.clone();
        let answer =
            answer_document(&telemetry, ctx.app.shared_clock(), &installation, document).await?;
        Ok(json_response(StatusCode::OK, &answer))
    })
}

/// The open core's dashboard-read operation: `POST /api/telemetry/query`'s answer to `body` (as
/// read, `None` when empty) and `raw_body` (as sent), with the dashboard viewer's mark honoured, as
/// the hosted route answers it.
///
/// The request is checked as [`query_telemetry`] checks it, and its mark as the hosted route checks
/// it: null, or an object of an `id` and an optional `panel`, each a text of 1 to 200 characters
/// without NUL, and no other key; a request with variables lists its problems without the values
/// sent. A read the request doesn't mark is answered as [`query_telemetry`] answers it. A marked
/// read runs as a dashboard viewer's ([`crate::store::telemetry::answer_document`]'s module): its
/// run's own reads through `lane`, which must read `telemetry`'s own scope, everything else it reads
/// through `telemetry`, with its caches, under `budget`, the dashboard read budget, counted from
/// `started`, when the read began. The budget sets each statement's seconds and the rows a traces or
/// logs statement reads, the whole read's seconds, and so the wait for room (what the read's
/// seconds leave after a whole statement), and every message that names a limit names its numbers;
/// [`struct_ql::limits::DASHBOARD_READ_BUDGET`] is the standard one. `installation` is what a
/// result's cursor is bound to.
#[allow(clippy::too_many_arguments)]
pub async fn answer_dashboard_read(
    telemetry: &Telemetry,
    lane: Arc<dyn TelemetryReader>,
    budget: ReadBudget,
    clock: Arc<dyn Clock>,
    installation: &str,
    body: Option<&Value>,
    raw_body: &[u8],
    started: Instant,
) -> Response {
    let answered = async {
        let marked = matches!(
            body,
            Some(Value::Object(fields)) if fields.get("dashboard").is_some_and(|mark| !mark.is_null())
        );
        let document = match checked_document(body, raw_body, true)? {
            Ok(document) => document,
            Err(refused) => return Ok(refused),
        };
        let answer = if marked {
            answer_dashboard_document(
                telemetry,
                lane.as_ref(),
                budget,
                clock,
                installation,
                document,
                started,
            )
            .await?
        } else {
            answer_document(telemetry, clock, installation, document).await?
        };
        Ok::<_, ApiError>(json_response(StatusCode::OK, &answer))
    };
    answered.await.unwrap_or_else(IntoResponse::into_response)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(text: &str) -> Json {
        Json::parse(text).unwrap()
    }

    fn answer(text: &str) -> Value {
        match opt_in_request(&body(text), None) {
            Ok(_) => json!("ok"),
            Err(problems) => input_free(&problems, &REQUEST_NAMES, &[]),
        }
    }

    const DOCUMENT: &str = r#"{"kind": "query", "range": {"last": "1h"}, "result": "scalar", "queries": [{"name": "A", "signal": "traces", "aggregation": "count()", "filter": "service.name = $v"}]}"#;

    #[test]
    fn a_selection_of_each_kind_passes_its_checks() {
        for value in [
            r#""cart""#,
            "true",
            "3",
            "2.5",
            r#"["a", false, 1, 1.5]"#,
            r#""all""#,
        ] {
            let text = format!(
                r#"{{"document": {DOCUMENT}, "variables": [{{"name": "v", "field": "service.name", "multi": true, "value": {value}}}]}}"#
            );
            assert_eq!(answer(&text), json!("ok"), "{value}");
        }
    }

    #[test]
    fn a_value_no_member_takes_lists_each_member_s_error_with_its_place_masked() {
        let text = format!(
            r#"{{"document": {DOCUMENT}, "variables": [{{"name": "v", "field": "service.name", "value": ["a", null]}}]}}"#
        );
        let member = json!(["body", "variables", 0, "value", "<key>"]);
        let item = json!(["body", "variables", 0, "value", "<key>", 1, "<key>"]);
        let errors = |loc: &Value| {
            vec![
                json!({"type": "string_type", "loc": loc, "msg": "Input should be a valid string"}),
                json!({"type": "bool_type", "loc": loc, "msg": "Input should be a valid boolean"}),
                json!({"type": "int_type", "loc": loc, "msg": "Input should be a valid integer"}),
                json!({"type": "float_type", "loc": loc, "msg": "Input should be a valid number"}),
            ]
        };
        let mut expected = errors(&member);
        expected.extend(errors(&item));
        assert_eq!(answer(&text)["detail"], json!(expected));
    }

    #[test]
    fn a_validator_message_that_repeats_the_input_is_invalid_value() {
        // The SQL refusal says "query", which the document's kind is.
        let detail = answer(&format!(
            r#"{{"sql": "SELECT 1", "document": {DOCUMENT}, "variables": []}}"#
        ))["detail"]
            .clone();
        assert_eq!(
            detail,
            json!([{"type": "value_error", "loc": ["body"], "msg": "Invalid value."}])
        );
        let detail = answer(r#"{"sql": "x", "variables": []}"#)["detail"].clone();
        assert_eq!(detail[0]["msg"], format!("Value error, {SQL_REFUSAL}"));
    }

    #[test]
    fn a_tag_that_is_none_of_the_union_s_is_answered_by_the_tags_the_schema_takes() {
        let document = body(
            r##"{"kind": "query", "range": {"last": "1h"}, "result": "scalar", "derived": [{"name": "#d", "signal": "traces", "field": "span.name", "kind": "sensitive-fixture"}]}"##,
        );
        let errors = struct_ql::model_errors::query_doc_errors(&document).unwrap();
        assert!(errors[0].msg.contains("'sensitive-fixture'"), "{errors:?}");
        assert_eq!(
            input_free(&errors, &QUERY_DOC_NAMES, &["body", "document"]),
            json!({"detail": [{
                "type": "union_tag_invalid",
                "loc": ["body", "document", "derived", 0],
                "msg": "The tag doesn't match any of the expected tags: 'extract', 'map', 'template'",
            }]})
        );
        // Without the tags it takes, nothing of the message is kept.
        let untagged = ValidationIssue {
            expected_tags: None,
            ..errors[0].clone()
        };
        assert_eq!(
            input_free_message(&untagged, &QUERY_DOC_NAMES),
            validation::INVALID_VALUE
        );
    }

    #[test]
    fn only_the_first_64_strings_are_compared() {
        let strings: Vec<String> = (0..64).map(|i| format!("\"s{i}\"")).collect();
        let late = format!(r#"{{"a": [{}], "b": "repeated text"}}"#, strings.join(", "));
        assert!(!echoes_input(
            "Value error, repeated text",
            &body(&late),
            &[]
        ));
        let early = format!(r#"{{"b": "repeated text", "a": [{}]}}"#, strings.join(", "));
        assert!(echoes_input(
            "Value error, repeated text",
            &body(&early),
            &[]
        ));
    }
}
