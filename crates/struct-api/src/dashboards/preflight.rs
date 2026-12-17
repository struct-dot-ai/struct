//! The save check's name check (`DashboardProbe._catalog`): every name the dashboard's queries and
//! pickers read, looked up once with the usual 2 seconds, then the dashboard checked again against
//! what the lookups found. A name the telemetry doesn't hold refuses the save; one that couldn't be
//! checked warns.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::time::Duration;

use struct_ql::contract::Signal;
use struct_ql::dashboards::variables::{bind_query_variables, Scalar, Selection, SelectionValue};
use struct_ql::fields::{resolve_known, KnownNames};
use struct_ql::validate::{catalog_lookups, validate_condition, LookupKind, NameLookup};
use struct_ql::{Json, TextParser};

use super::check::{model_document, struct_ql_issue, Validated};
use super::model::Issue;
use super::probe::PanelReader;
use super::service::DashboardError;
use crate::store::telemetry::names::{reason_text, UncheckedName, NAME_CHECK_SECONDS};
use crate::store::telemetry::TelemetryCatalog;

#[cfg(test)]
mod tests;

struct Picker<'a> {
    signal: Signal,
    asked: RefCell<&'a mut BTreeSet<NameLookup>>,
}

impl Picker<'_> {
    fn record(&self, kind: LookupKind, keys: &[&str]) -> bool {
        self.asked.borrow_mut().insert(NameLookup {
            signal: self.signal,
            kind,
            keys: keys.iter().map(|s| s.to_string()).collect(),
        });
        true
    }
}

impl KnownNames for Picker<'_> {
    fn has_attribute(&self, keys: &[&str]) -> bool {
        self.record(LookupKind::Attribute, keys)
    }

    fn has_resource(&self, keys: &[&str]) -> bool {
        self.record(LookupKind::Resource, keys)
    }

    fn attributes(&self) -> Vec<String> {
        Vec::new()
    }

    fn resource(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Query<'a> {
    id: &'a str,
    source: &'a Json,
    forms: Vec<Json>,
}

#[derive(Default)]
struct Questions<'a> {
    asked: BTreeSet<NameLookup>,
    queries: Vec<Query<'a>>,
    incomplete: bool,
}

fn forms(query: &Json, defaults: &[Selection], included: &[Selection]) -> Result<Vec<Json>, ()> {
    let document = model_document(query);
    let bind = |values| {
        bind_query_variables(&document, values, &*TextParser::shared())
            .map_err(|_| ())?
            .map_err(|_| ())
    };
    let bound = bind(defaults)?;
    if defaults == included {
        return Ok(vec![bound]);
    }
    let complete = bind(included)?;
    if complete == bound {
        Ok(vec![bound])
    } else {
        Ok(vec![complete, bound])
    }
}

fn collect<'a>(surface: &'a Json, validated: &Validated<'_>) -> Questions<'a> {
    let mut questions = Questions::default();
    for variable in &validated.variables {
        for (signal, _) in &variable.used_on {
            let picker = Picker {
                signal: *signal,
                asked: RefCell::new(&mut questions.asked),
            };
            let _ = resolve_known(*signal, variable.field, Some(&picker));
        }
    }
    let mut included = validated.defaults.clone();
    for selection in &mut included {
        if matches!(&selection.value, SelectionValue::One(Scalar::Str(v)) if v == "all") {
            selection.value = if selection.multi {
                SelectionValue::List(vec![Scalar::Int(0)])
            } else {
                SelectionValue::One(Scalar::Int(0))
            };
        }
    }
    for (id, source) in surface
        .get("queries")
        .and_then(Json::as_object)
        .unwrap_or_default()
    {
        let forms = if validated.bindings.contains(id.as_str()) {
            let Ok(bound) = forms(source, &validated.defaults, &included) else {
                questions.incomplete = true;
                continue;
            };
            bound
        } else {
            vec![model_document(source)]
        };
        for doc in &forms {
            match catalog_lookups(doc, &*TextParser::shared()) {
                Ok(lookups) => questions.asked.extend(lookups),
                Err(_) => questions.incomplete = true,
            }
        }
        questions.queries.push(Query { id, source, forms });
    }
    questions
}

fn errors(
    validated: &Validated<'_>,
    questions: &mut Questions<'_>,
    catalog: &TelemetryCatalog,
) -> Vec<Issue> {
    let mut problems: Vec<_> = validated
        .variables
        .iter()
        .filter_map(|v| v.picker_problem(Some(catalog)))
        .collect();
    let parser = TextParser::shared();
    for query in &questions.queries {
        for doc in &query.forms {
            let Ok(checked) = validate_condition(doc, Some(catalog), &*parser) else {
                questions.incomplete = true;
                continue;
            };
            if checked.ok {
                continue;
            }
            let Ok(original) = validate_condition(doc, None, &*parser) else {
                questions.incomplete = true;
                continue;
            };
            let before = problems.len();
            for error in checked.errors {
                if !original.errors.contains(&error) {
                    problems.push(struct_ql_issue(query.id, query.source, &error));
                }
            }
            if problems.len() != before {
                break;
            }
        }
    }
    problems
}

fn warning(item: UncheckedName) -> Issue {
    Issue::new(
        "/queries",
        format!(
            "Struct couldn't confirm that the {} name '{}' exists ({}); the dashboard was checked \
             without it. If a panel is empty, check the name with describe_telemetry.",
            item.signal,
            item.name,
            reason_text(item.reason)
        ),
    )
}

/// The name check of a document that passed the static check: Ok with the warnings it adds, or the
/// refusal of a name the telemetry doesn't hold. A reader that looks no names up checks none.
pub(super) async fn check(
    reader: &dyn PanelReader,
    surface: &Json,
    validated: &Validated<'_>,
) -> Result<Vec<Issue>, DashboardError> {
    let unavailable = || {
        let issue = Issue::new(
            "/queries",
            format!(
                "Struct couldn't look up this {}'s field and metric names, so the dashboard was \
                 checked without them. If a panel is empty, check its names with describe_telemetry.",
                reader.scope().words.place
            ),
        );
        vec![issue]
    };
    let Some(names) = reader.names() else {
        return Ok(Vec::new());
    };
    let mut questions = collect(surface, validated);
    if questions.asked.is_empty() {
        if questions.incomplete {
            return Ok(unavailable());
        }
        return Ok(Vec::new());
    }
    let answer = names
        .check(
            &questions.asked,
            Duration::from_secs_f64(NAME_CHECK_SECONDS),
        )
        .await;
    let issues = errors(validated, &mut questions, &answer.catalog);
    if !issues.is_empty() {
        return Err(DashboardError::Invalid {
            errors: issues,
            warnings: validated.checked.warnings.clone(),
        });
    }
    if questions.incomplete {
        return Ok(unavailable());
    }
    Ok(answer.unchecked.into_iter().map(warning).collect())
}
