//! The whole compiler: parse, schema, semantic checks, then normalization and identity.

use std::cell::OnceCell;

use crate::diagnostics::{Code, Diagnostic};
use crate::document::{check_document_with_runtime, declared_runtime};
use crate::json::{Object, Value, MAX_DEPTH};
use crate::normalize::CompiledDefinition;
use crate::runtime::Runtime;
use crate::schema::{explain_observation, observation_matches, Path};
use crate::semantic::{
    check_definition, standard_name_warnings, DocumentIndex, Problems, MAX_WARNINGS,
};

/// One observation that passed every check so far.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledObservation {
    /// Its position in `observations`.
    pub index: usize,
    /// The author's stable name for it.
    pub id: String,
    /// What it's for. Authoring metadata, outside any definition's identity.
    pub description: String,
    /// `false` if the author stopped it. Omitted means `true`.
    pub enabled: bool,
    /// Its versions, in priority order.
    pub versions: Vec<CompiledVersion>,
}

/// One offered version of an observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledVersion {
    /// What this version does differently. Authoring metadata, outside its identity.
    pub description: Option<String>,
    /// When it stops being offered, as written. Outside its identity.
    pub retire_at: Option<String>,
    /// The definition, normalized.
    pub definition: CompiledDefinition,
}

/// Run every stage on a whole document, calling `on_observation` with each compiled observation.
/// Returns how many observations it has.
///
/// As with [`crate::check_document`], treat what the callback was given as provisional until this returns
/// `Ok`, because a problem can come after any observation. It stops being called after the first
/// problem at any stage.
///
/// Problems come from one stage only, the earliest with any: a parse problem replaces everything,
/// and a schema problem replaces semantic ones. Semantic problems stop at
/// [`crate::MAX_SEMANTIC_DIAGNOSTICS`].
///
/// Besides what [`crate::check_document`] uses, checks across observations hold an index of about 80 bytes
/// per observation with one span target, and about 230 with four different ones. At the limit of
/// [`crate::MAX_OBSERVATIONS`] that's about 8 MiB, or 22 MiB at worst. Metric conflicts add 40 bytes
/// per distinct metric name, about 5 MiB at the limit of [`crate::MAX_METRIC_NAMES`].
///
/// Each compiled definition carries its warnings, with paths relative to it, up to
/// [`crate::MAX_WARNINGS`] for the whole document. The definition that reaches the limit may carry
/// only some of its warnings, and later ones none, with nothing to mark them.
pub fn compile_document(
    input: &[u8],
    mut on_observation: impl FnMut(CompiledObservation),
) -> Result<usize, Vec<Diagnostic>> {
    let mut index = DocumentIndex::default();
    let mut problems = Problems::default();
    let mut warnings_left = MAX_WARNINGS;
    // Without a runtime this crate knows, the schema stage refuses the document, so its
    // observations are neither checked nor handed over.
    let runtime = declared_runtime(input);
    let runtime_for_errors = OnceCell::from(runtime);
    let count = check_document_with_runtime(input, runtime_for_errors, |position, observation| {
        let Some(runtime) = runtime else {
            return;
        };
        if problems.is_full() {
            return;
        }
        index.check_observation(position, observation, runtime, &mut problems);
        if !problems.list.is_empty() {
            return;
        }
        match compile_observation(position, observation, runtime, &mut warnings_left) {
            Ok(compiled) => on_observation(compiled),
            Err(problem) => problems.list.push(problem),
        }
    })?;
    if runtime.is_none() {
        // The schema accepted the runtime but it couldn't be found: never pass unchecked.
        return Err(vec![Diagnostic {
            code: Code::JsonSchema,
            message: "the document's runtime couldn't be read".to_owned(),
            path: Some("/runtime".to_owned()),
            position: None,
        }]);
    }
    if problems.list.is_empty() {
        Ok(count)
    } else {
        Err(problems.list)
    }
}

/// Compile one definition for `runtime` on its own, at the parse-free stages: schema, its own
/// semantic checks and normalization. Checks across observations don't apply to one definition.
/// Paths in problems are relative to the definition.
///
/// It accepts only what would fit inside a document, so both ways of compiling agree, and the
/// artifact can be parsed back.
pub fn compile_definition(
    definition: &Value,
    runtime: Runtime,
) -> Result<CompiledDefinition, Vec<Diagnostic>> {
    if deeper_than(definition, MAX_DEPTH - LEVELS_ABOVE_A_DEFINITION) {
        return Err(vec![Diagnostic {
            code: Code::NestingTooDeep,
            message: format!(
                "the definition nests too deep to fit in a document: the limit is {MAX_DEPTH} \
                 levels, and a document takes {LEVELS_ABOVE_A_DEFINITION}"
            ),
            path: Some(String::new()),
            position: None,
        }]);
    }
    let observation = as_observation(definition);
    if !observation_matches(&observation) {
        const PREFIX: &str = "/observations/0/versions/0/definition";
        let mut problems = explain_observation(0, &observation, Some(runtime));
        for problem in &mut problems {
            if let Some(path) = &mut problem.path {
                if let Some(relative) = path.strip_prefix(PREFIX) {
                    *path = relative.to_owned();
                }
            }
        }
        return Err(problems);
    }
    let mut problems = Problems::default();
    check_definition(definition, runtime, &Path::Root, &mut problems);
    if !problems.list.is_empty() {
        return Err(problems.list);
    }
    let mut compiled =
        CompiledDefinition::from_authored(definition, runtime).map_err(|problem| vec![problem])?;
    compiled.warnings = standard_name_warnings(definition);
    Ok(compiled)
}

/// The document, `observations`, the observation, `versions` and the version.
const LEVELS_ABOVE_A_DEFINITION: usize = 5;

/// Whether a value's arrays and objects nest deeper than `limit`, counted the way the parser counts.
/// It stops at the limit, because a caller can build a value too deep to walk.
fn deeper_than(value: &Value, limit: usize) -> bool {
    let deeper = |inner: &Value| deeper_than(inner, limit - 1);
    match value {
        Value::Array(items) => limit == 0 || items.iter().any(deeper),
        Value::Object(object) => limit == 0 || object.iter().any(|(_, inner)| deeper(inner)),
        _ => false,
    }
}

/// The schema only knows definitions inside an observation.
fn as_observation(definition: &Value) -> Value {
    let text = |value: &str| Value::String(value.to_owned());
    let mut version = Object::default();
    version.insert("definition", definition.clone());
    let mut observation = Object::default();
    observation.insert("id", text("definition"));
    observation.insert("description", text("definition"));
    observation.insert("versions", Value::Array(vec![Value::Object(version)]));
    Value::Object(observation)
}

/// Compile an authored definition, with as many of its warnings as the document has left.
fn with_warnings(
    definition: &Value,
    runtime: Runtime,
    warnings_left: &mut usize,
) -> Result<CompiledDefinition, Diagnostic> {
    let mut compiled = CompiledDefinition::from_authored(definition, runtime)?;
    if *warnings_left > 0 {
        let mut warnings = standard_name_warnings(definition);
        warnings.truncate(*warnings_left);
        *warnings_left -= warnings.len();
        compiled.warnings = warnings;
    }
    Ok(compiled)
}

fn compile_observation(
    index: usize,
    observation: &Value,
    runtime: Runtime,
    warnings_left: &mut usize,
) -> Result<CompiledObservation, Diagnostic> {
    let text = |holder: &Object, key: &str| match holder.get(key) {
        Some(Value::String(value)) => Some(value.clone()),
        _ => None,
    };
    let empty = Object::default();
    let item = match observation {
        Value::Object(item) => item,
        _ => &empty,
    };
    let mut versions = Vec::new();
    if let Some(Value::Array(items)) = item.get("versions") {
        for version in items {
            let Value::Object(version) = version else {
                continue;
            };
            let Some(definition) = version.get("definition") else {
                continue;
            };
            versions.push(CompiledVersion {
                description: text(version, "description"),
                retire_at: text(version, "retire_at"),
                definition: with_warnings(definition, runtime, warnings_left)?,
            });
        }
    }
    Ok(CompiledObservation {
        index,
        id: text(item, "id").unwrap_or_default(),
        description: text(item, "description").unwrap_or_default(),
        enabled: !matches!(item.get("enabled"), Some(Value::Bool(false))),
        versions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::parse;

    const VERSION: &str = r#"{"definition":{"target":{"module":"m","symbol":"f"},"at":{"event":"enter"},"emit":{"event":{"name":"e"}}}}"#;

    fn document(observations: &str) -> String {
        format!(r#"{{"version":"0.1.0","runtime":"python","observations":[{observations}]}}"#)
    }

    fn observation(id: &str, versions: &str) -> String {
        format!(r#"{{"id":"{id}","description":"d","versions":[{versions}]}}"#)
    }

    fn compile(text: &str) -> Result<usize, Vec<Diagnostic>> {
        compile_document(text.as_bytes(), |_| {})
    }

    #[test]
    fn hands_over_each_observation_with_its_metadata() {
        let text = format!(
            r#"{{"version":"0.1.0","runtime":"python","observations":[
            {{"id":"a","description":"first","enabled":false,"versions":[
                {{"description":"new","retire_at":"2027-01-10T12:00:00Z","definition":{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},"emit":{{"event":{{"name":"e"}}}}}}}}]}},
            {}]}}"#,
            observation("b", VERSION)
        );
        let mut seen = Vec::new();
        assert_eq!(
            compile_document(text.as_bytes(), |item| seen.push(item)),
            Ok(2)
        );
        assert_eq!((seen[0].index, seen[0].id.as_str()), (0, "a"));
        assert_eq!(seen[0].description, "first");
        assert!(!seen[0].enabled);
        assert_eq!(seen[0].versions[0].description.as_deref(), Some("new"));
        assert_eq!(
            seen[0].versions[0].retire_at.as_deref(),
            Some("2027-01-10T12:00:00Z")
        );
        assert!(seen[1].enabled);
        assert_eq!(seen[1].versions[0].description, None);
        assert!(seen[1].versions[0]
            .definition
            .content_digest
            .starts_with("sha256:"));
        // Descriptions and retirement stay out of identity.
        assert_eq!(
            seen[0].versions[0].definition.content_digest,
            seen[1].versions[0].definition.content_digest
        );
    }

    #[test]
    fn the_documents_runtime_reaches_each_definition_wherever_it_is_written() {
        let definition = r#"{"target":{"module":"@acme/agent/src/run.ts","symbol":"run"},"at":{"event":"enter"},"emit":{"event":{"name":"e"}}}"#;
        let item = observation("a", &format!(r#"{{"definition":{definition}}}"#));
        let alone =
            compile_definition(&parse(definition.as_bytes()).unwrap(), Runtime::Node).unwrap();
        for text in [
            format!(r#"{{"version":"0.1.0","runtime":"node","observations":[{item}]}}"#),
            format!(r#"{{"observations":[{item}],"version":"0.1.0","runtime":"node"}}"#),
        ] {
            let mut digests = Vec::new();
            compile_document(text.as_bytes(), |compiled| {
                digests.push(compiled.versions[0].definition.content_digest.clone());
                assert_eq!(compiled.versions[0].definition.runtime, Runtime::Node);
            })
            .unwrap();
            assert_eq!(
                digests,
                std::slice::from_ref(&alone.content_digest),
                "{text}"
            );
        }
        // The same definition can't be Python's: its module is a Node file.
        let python = document(&item);
        let problems = compile(&python).unwrap_err();
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].code, Code::UnsupportedOnRuntime);
        // Without a runtime the schema refuses the document, and nothing is handed over.
        let mut seen = 0;
        let missing = format!(r#"{{"version":"0.1.0","observations":[{item}]}}"#);
        let problems = compile_document(missing.as_bytes(), |_| seen += 1).unwrap_err();
        assert_eq!(seen, 0);
        assert!(problems
            .iter()
            .all(|problem| problem.code == Code::JsonSchema));
    }

    #[test]
    fn stops_handing_over_at_the_first_problem() {
        let bad = VERSION.replace("\"e\"", "\"struct.x\"");
        let text = document(&format!(
            "{},{},{}",
            observation("a", VERSION),
            observation("b", &bad),
            observation("c", VERSION)
        ));
        let mut seen = Vec::new();
        let problems = compile_document(text.as_bytes(), |item| seen.push(item.index)).unwrap_err();
        assert_eq!(seen, [0]);
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].code, Code::ReservedName);
        assert_eq!(
            problems[0].path.as_deref(),
            Some("/observations/1/versions/0/definition/emit/event/name")
        );
    }

    #[test]
    fn an_earlier_stage_replaces_later_problems() {
        let semantic = VERSION.replace("\"e\"", "\"struct.x\"");
        let schema = document(&format!(
            "{},{}",
            observation("a", &semantic),
            r#"{"id":"b"}"#
        ));
        assert!(compile(&schema)
            .unwrap_err()
            .iter()
            .all(|problem| problem.code == Code::JsonSchema));
        let parse_problem = document(&format!("{},NaN", observation("a", &semantic)));
        let problems = compile(&parse_problem).unwrap_err();
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].code, Code::NonJsonNumber);
    }

    #[test]
    fn reports_several_problems_up_to_the_cap() {
        let bad = VERSION.replace("\"e\"", "\"struct.x\"");
        let many: Vec<_> = (0..200)
            .map(|index| observation(&format!("o{index}"), &bad))
            .collect();
        let problems = compile(&document(&many.join(","))).unwrap_err();
        assert_eq!(problems.len(), crate::MAX_SEMANTIC_DIAGNOSTICS);
        assert_eq!(compile(&document("")), Ok(0));
    }

    #[test]
    fn enforces_the_observation_limit_to_the_observation() {
        let tiny = r#"{"id":"o","description":"d","versions":[]}"#;
        let many = |count: usize| {
            let items: Vec<_> = (0..count)
                .map(|index| tiny.replace("\"o\"", &format!("\"o{index}\"")))
                .collect();
            document(&items.join(","))
        };
        assert_eq!(
            compile(&many(crate::MAX_OBSERVATIONS)),
            Ok(crate::MAX_OBSERVATIONS)
        );
        let problems = compile(&many(crate::MAX_OBSERVATIONS + 2)).unwrap_err();
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].code, Code::TooManyObservations);
        assert_eq!(problems[0].path.as_deref(), Some("/observations/100000"));
    }

    /// `Value` is public, so a caller can build one deeper than `parse` allows. Measuring it must not
    /// recurse all the way down, or a small stack overflows and takes the process with it.
    #[test]
    fn a_value_far_too_deep_is_refused_without_walking_all_of_it() {
        let mut deep = Value::Array(Vec::new());
        for _ in 0..100_000 {
            deep = Value::Array(vec![deep]);
        }
        let result = std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(256 * 1024)
                .spawn_scoped(scope, || compile_definition(&deep, Runtime::Python).err())
                .unwrap()
                .join()
                .unwrap()
        });
        let problems = result.unwrap();
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].code, Code::NestingTooDeep);
        // Dropping it recurses too, and that would overflow this test's own stack.
        std::mem::forget(deep);
    }

    /// A definition with `count` nested `not`s around a path read, which normalizing makes deeper.
    fn nested(count: usize) -> String {
        let inner = r#"{"present":{"path":"result['a']"}}"#;
        let when = format!("{}{inner}{}", r#"{"not":"#.repeat(count), "}".repeat(count));
        format!(
            r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"return"}},"when":{when},"emit":{{"event":{{"name":"e"}}}}}}"#
        )
    }

    #[test]
    fn both_ways_of_compiling_agree_on_depth_and_artifacts_parse_back() {
        // `count` nots around one test nest `count + 1` deep. Past the expression limit the semantic
        // stage refuses it, and further on parsing refuses it first, both ways.
        let (mut accepted, mut codes) = (0, Vec::new());
        for count in 10..60 {
            let text = nested(count);
            let whole = compile(&document(&observation(
                "a",
                &format!(r#"{{"definition":{text}}}"#),
            )));
            let alone = parse(text.as_bytes())
                .map_err(|problem| vec![problem])
                .and_then(|definition| compile_definition(&definition, Runtime::Python));
            assert_eq!(whole.is_ok(), alone.is_ok(), "{count}");
            match (whole, alone) {
                (_, Ok(compiled)) => {
                    accepted += 1;
                    let artifact = compiled.new_artifact().unwrap().to_value();
                    assert_eq!(parse(artifact.to_json().as_bytes()).unwrap(), artifact);
                }
                (Err(whole), Err(alone)) => {
                    assert_eq!(whole[0].code, alone[0].code, "{count}");
                    if !codes.contains(&alone[0].code) {
                        codes.push(alone[0].code);
                    }
                }
                (Ok(_), Err(_)) => unreachable!(),
            }
        }
        assert_eq!(accepted, crate::MAX_EXPRESSION_DEPTH - 10);
        assert_eq!(codes, [Code::ExpressionDepthLimit, Code::NestingTooDeep]);
    }

    #[test]
    fn both_ways_of_compiling_refuse_a_metric_conflict_in_one_definition() {
        let text = r#"{"target":{"module":"m","symbol":"f"},"at":{"event":"return"},"emit":{"metrics":[
            {"type":"counter","name":"q.n","unit":"1","value":1},
            {"type":"histogram","name":"q.n","unit":"s","value":1}]}}"#;
        let alone =
            compile_definition(&parse(text.as_bytes()).unwrap(), Runtime::Python).unwrap_err();
        assert_eq!(alone.len(), 1);
        assert_eq!(alone[0].code, Code::MetricConflict);
        assert_eq!(alone[0].path.as_deref(), Some("/emit/metrics/1/type"));
        for extra in ["", r#""enabled":false,"#] {
            let item = format!(
                r#"{{"id":"a","description":"d",{extra}"versions":[{{"definition":{text}}}]}}"#
            );
            let whole = compile(&document(&item)).unwrap_err();
            assert_eq!(whole.len(), 1, "{extra}");
            assert_eq!(whole[0].code, Code::MetricConflict);
            assert_eq!(
                whole[0].path.as_deref(),
                Some("/observations/0/versions/0/definition/emit/metrics/1/type")
            );
        }
    }

    /// One definition carries at most `MAX_SEMANTIC_DIAGNOSTICS` warnings, whichever way it's
    /// compiled, even in a document far below `MAX_WARNINGS`.
    #[test]
    fn one_definition_carries_at_most_the_diagnostic_limit_of_warnings() {
        let many = |count: usize| {
            let attributes: Vec<_> = (0..count)
                .map(|index| format!(r#""http.a{index}":1"#))
                .collect();
            format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},"emit":{{"event":{{"name":"e","attributes":{{{}}}}}}}}}"#,
                attributes.join(",")
            )
        };
        for (count, expected) in [
            (
                crate::MAX_SEMANTIC_DIAGNOSTICS,
                crate::MAX_SEMANTIC_DIAGNOSTICS,
            ),
            (
                crate::MAX_SEMANTIC_DIAGNOSTICS + 25,
                crate::MAX_SEMANTIC_DIAGNOSTICS,
            ),
        ] {
            let text = many(count);
            let alone =
                compile_definition(&parse(text.as_bytes()).unwrap(), Runtime::Python).unwrap();
            assert_eq!(alone.warnings.len(), expected, "{count}");
            let mut given = 0;
            compile_document(
                document(&observation("a", &format!(r#"{{"definition":{text}}}"#))).as_bytes(),
                |observation| given = observation.versions[0].definition.warnings.len(),
            )
            .unwrap();
            assert_eq!(given, expected, "{count}");
        }
    }

    #[test]
    fn hands_over_at_most_the_warning_limit_for_a_document() {
        let attributes: Vec<_> = (0..10)
            .map(|index| format!(r#""http.a{index}":1"#))
            .collect();
        let version = format!(
            r#"{{"definition":{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},"emit":{{"event":{{"name":"e","attributes":{{{}}}}}}}}}}}"#,
            attributes.join(",")
        );
        let alone = compile_definition(
            &parse(
                version
                    .strip_prefix(r#"{"definition":"#)
                    .and_then(|text| text.strip_suffix('}'))
                    .unwrap()
                    .as_bytes(),
            )
            .unwrap(),
            Runtime::Python,
        )
        .unwrap();
        assert_eq!(alone.warnings.len(), 10);
        let many: Vec<_> = (0..150)
            .map(|index| observation(&format!("o{index}"), &version))
            .collect();
        let mut given = Vec::new();
        compile_document(document(&many.join(",")).as_bytes(), |observation| {
            given.push(observation.versions[0].definition.warnings.len());
        })
        .unwrap();
        assert_eq!(given.iter().sum::<usize>(), crate::MAX_WARNINGS);
        assert_eq!(given[..100], [10; 100]);
        assert!(given[100..].iter().all(|count| *count == 0));
    }

    #[test]
    fn compiles_one_definition_with_paths_relative_to_it() {
        let definition = |text: &str| parse(text.as_bytes()).unwrap();
        let good = r#"{"target":{"module":"m","symbol":"f"},"at":{"event":"enter"},"emit":{"event":{"name":"e"}}}"#;
        assert!(compile_definition(&definition(good), Runtime::Python).is_ok());
        let reserved = good.replace("\"e\"", "\"otel.x\"");
        let problems = compile_definition(&definition(&reserved), Runtime::Python).unwrap_err();
        assert_eq!(problems[0].code, Code::ReservedName);
        assert_eq!(problems[0].path.as_deref(), Some("/emit/event/name"));
        let bad_shape = good.replace("\"enter\"", "\"nope\"");
        let problems = compile_definition(&definition(&bad_shape), Runtime::Python).unwrap_err();
        assert!(problems
            .iter()
            .all(|problem| problem.code == Code::JsonSchema));
        assert!(problems.iter().all(|problem| problem
            .path
            .as_deref()
            .is_some_and(|path| path.starts_with("/at"))));
        for not_a_definition in ["1", "null", "[]", "{}"] {
            assert!(compile_definition(&definition(not_a_definition), Runtime::Python).is_err());
        }
    }
}
