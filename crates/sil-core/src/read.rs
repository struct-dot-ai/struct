//! The read grammar: the small language inside a read string such as `args['limit']`. It's parsed
//! here and never evaluated, so nothing in it can run as Python.
//!
//! ```text
//! read := root step*
//! step := "['" key "']" | "[\"" key "\"]" | "." identifier | "[" position "]"
//! ```
//!
//! It refuses much of what Python's own syntax would allow: whitespace, parentheses, comments, string
//! escapes, implicit string joining and non-ASCII field names. Each of those is refused rather than
//! given a meaning. Field names are only checked for shape, so `result.class` is accepted, and is
//! simply missing when it runs.

use crate::diagnostics::{excerpt, Code};
use crate::json::{Object, Value};

/// The most steps a read can have after its root. Under `args`, `locals` and `start`, the first step
/// names the binding and doesn't count.
pub const MAX_READ_STEPS: usize = 4;

const EXCEPTION_FIELDS: [&str; 4] = ["type", "is_cancellation", "message", "stacktrace"];

/// One step after a read's root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step<'a> {
    /// A literal dictionary key: `['name']`.
    Key(&'a str),
    /// A stored field: `.name`.
    Stored(&'a str),
    Index(i32),
}

/// A parsed read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Read<'a> {
    pub(crate) root: &'a str,
    pub(crate) steps: Vec<Step<'a>>,
}

impl Read<'_> {
    /// The normalized form: `{"root": "args", "steps": [["key", "limit"]]}`.
    pub(crate) fn to_value(&self) -> Value {
        let pair = |kind: &str, name: &str| {
            Value::Array(vec![
                Value::String(kind.to_owned()),
                Value::String(name.to_owned()),
            ])
        };
        let steps = self
            .steps
            .iter()
            .map(|step| match step {
                Step::Key(name) => pair("key", name),
                Step::Stored(name) => pair("stored", name),
                Step::Index(index) => Value::Array(vec![
                    Value::String("index".to_owned()),
                    Value::Int(i64::from(*index)),
                ]),
            })
            .collect();
        let mut read = Object::default();
        read.insert("root", Value::String(self.root.to_owned()));
        read.insert("steps", Value::Array(steps));
        Value::Object(read)
    }
}

/// Why a read string was refused.
pub(crate) struct ReadProblem {
    pub(crate) code: Code,
    pub(crate) message: String,
}

fn problem(code: Code, text: &str, why: &str) -> ReadProblem {
    ReadProblem {
        code,
        message: format!("the read \"{}\" {why}", excerpt(text)),
    }
}

pub(crate) fn parse_read(text: &str) -> Result<Read<'_>, ReadProblem> {
    let (root, mut rest) = split_identifier(text);
    if !matches!(
        root,
        "args" | "locals" | "result" | "start" | "duration_s" | "duration_ns" | "exception"
    ) {
        let why = "doesn't start with args, locals, result, start, duration_s, duration_ns or \
                   exception, and SIL reads can't call functions or use operators";
        return Err(problem(Code::UnsupportedRead, text, why));
    }
    let mut steps = Vec::new();
    // One step over the limit, plus the name a binding doesn't count, is enough to refuse any read.
    while !rest.is_empty() && steps.len() < MAX_READ_STEPS + 2 {
        let (step, after) = split_step(rest).map_err(|(code, why)| problem(code, text, why))?;
        steps.push(step);
        rest = after;
    }
    check_shape(text, root, &steps)?;
    Ok(Read { root, steps })
}

/// Split off a leading `[A-Za-z_][A-Za-z0-9_]*`, which can be empty.
fn split_identifier(text: &str) -> (&str, &str) {
    let mut end = 0;
    for (index, byte) in text.bytes().enumerate() {
        let allowed = byte == b'_' || byte.is_ascii_alphabetic();
        if !(allowed || (index > 0 && byte.is_ascii_digit())) {
            break;
        }
        end = index + 1;
    }
    text.split_at(end)
}

fn split_step(rest: &str) -> Result<(Step<'_>, &str), (Code, &'static str)> {
    if let Some(after_dot) = rest.strip_prefix('.') {
        let (name, after) = split_identifier(after_dot);
        if name.is_empty() {
            return Err((Code::UnsupportedRead, "has a . with no field name after it"));
        }
        return Ok((Step::Stored(name), after));
    }
    let Some(inside) = rest.strip_prefix('[') else {
        let why = "has something after its path, and SIL reads can't call functions or use \
                   operators";
        return Err((Code::UnsupportedRead, why));
    };
    let key_required = (
        Code::LiteralStringKeyRequired,
        "needs a quoted key such as ['name'] or a whole position from [0] to [2147483647] without leading zeros",
    );
    let quote = match inside.as_bytes().first() {
        Some(b'\'') => '\'',
        Some(b'"') => '"',
        Some(b'0'..=b'9') => {
            let (digits, after) = inside.split_once(']').ok_or(key_required)?;
            if digits.len() > 1 && digits.starts_with('0') {
                return Err(key_required);
            }
            let index = digits.parse::<i32>().map_err(|_| key_required)?;
            return Ok((Step::Index(index), after));
        }
        _ => return Err(key_required),
    };
    let key_and_rest = &inside[1..];
    let Some(end) = key_and_rest.find(quote) else {
        return Err(key_required);
    };
    let key = &key_and_rest[..end];
    if key
        .chars()
        .any(|character| character == '\\' || character.is_control())
    {
        let why = "has an escape or control character in a key";
        return Err((Code::UnsupportedRead, why));
    }
    match key_and_rest[end + 1..].strip_prefix(']') {
        Some(after) => Ok((Step::Key(key), after)),
        None => Err(key_required),
    }
}

fn check_shape(text: &str, root: &str, steps: &[Step]) -> Result<(), ReadProblem> {
    match root {
        "args" | "locals" | "start" if !matches!(steps.first(), Some(Step::Key(_))) => {
            let why = "needs a name right after its root, such as args['limit']";
            return Err(problem(Code::NamedBindingRequired, text, why));
        }
        "exception" => {
            let known = matches!(steps, [Step::Stored(name)] if EXCEPTION_FIELDS.contains(name));
            if !known {
                let why = "must be exception.type, .is_cancellation, .message or .stacktrace";
                return Err(problem(Code::UnsupportedExceptionRead, text, why));
            }
        }
        "duration_s" | "duration_ns" if !steps.is_empty() => {
            let why = "is a duration, which has nothing to read inside it";
            return Err(problem(Code::IntrinsicHasNoChildren, text, why));
        }
        _ => {}
    }
    let counted = steps.len() - usize::from(matches!(root, "args" | "locals" | "start"));
    if counted > MAX_READ_STEPS {
        let why = format!("has more steps than the limit of {MAX_READ_STEPS}");
        return Err(problem(Code::PathLimit, text, &why));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal(text: &str) -> Code {
        parse_read(text)
            .err()
            .map(|problem| problem.code)
            .expect(text)
    }

    #[test]
    fn parses_each_root_and_both_kinds_of_step() {
        let read = parse_read("args['a'][\"b\"].c").ok().unwrap();
        assert_eq!(read.root, "args");
        assert_eq!(
            read.steps,
            [Step::Key("a"), Step::Key("b"), Step::Stored("c")]
        );
        for text in [
            "result",
            "result.total",
            "result['a b']",
            "result[\"it's\"]",
            "result['']",
            "locals['x']",
            "start['x']",
            "duration_s",
            "duration_ns",
            "exception.type",
            "exception.is_cancellation",
            "exception.message",
            "exception.stacktrace",
        ] {
            assert!(parse_read(text).is_ok(), "{text}");
        }
    }

    #[test]
    fn both_quotes_normalize_the_same() {
        let single = parse_read("args['limit']").ok().unwrap();
        let double = parse_read("args[\"limit\"]").ok().unwrap();
        assert_eq!(single.to_value(), double.to_value());
        assert_eq!(
            single.to_value().to_json(),
            r#"{"root":"args","steps":[["key","limit"]]}"#
        );
    }

    #[test]
    fn refuses_anything_outside_the_grammar() {
        for text in [
            "",
            " result",
            "result ",
            "(result)",
            "len(result)",
            "result()",
            "result['count'] + 1",
            "result['a'] ['b']",
            "result.",
            "result.1",
            "result # comment",
            "self.total",
            "__import__('os')",
            "résult",
            "result['a\\'b']",
            "result['a\nb']",
        ] {
            assert_eq!(refusal(text), Code::UnsupportedRead, "{text:?}");
        }
    }

    #[test]
    fn bracket_steps_are_quoted_keys_or_bounded_decimal_positions() {
        assert_eq!(
            parse_read("args['rows'][0]['0'][2147483647].id")
                .ok()
                .unwrap()
                .steps,
            [
                Step::Key("rows"),
                Step::Index(0),
                Step::Key("0"),
                Step::Index(i32::MAX),
                Step::Stored("id")
            ]
        );
        assert_eq!(refusal("args[0]"), Code::NamedBindingRequired);
        assert_eq!(refusal("result[0][0][0][0][0]"), Code::PathLimit);
        for text in [
            "result[00]",
            "result[+1]",
            "result[0:1]",
            "result[1.0]",
            "result[2147483648]",
            "result[1 ]",
            "result[-1]",
            "result[True]",
            "result[x]",
            "result[]",
            "result[",
            "result['a",
            "result['a'",
            "result['a' + 'b']",
            "result['a' 'b']",
            "result[b'a']",
            "result['a':'b']",
        ] {
            assert_eq!(refusal(text), Code::LiteralStringKeyRequired, "{text:?}");
        }
    }

    #[test]
    fn each_root_has_its_own_shape() {
        for text in ["args", "locals", "start", "args.x", "locals.x", "start.x"] {
            assert_eq!(refusal(text), Code::NamedBindingRequired, "{text}");
        }
        for text in [
            "exception",
            "exception.other",
            "exception['type']",
            "exception.type.name",
        ] {
            assert_eq!(refusal(text), Code::UnsupportedExceptionRead, "{text}");
        }
        for text in ["duration_s.x", "duration_ns['x']"] {
            assert_eq!(refusal(text), Code::IntrinsicHasNoChildren, "{text}");
        }
    }

    #[test]
    fn the_step_limit_doesnt_count_the_binding_name() {
        assert!(parse_read("result['a']['b']['c']['d']").is_ok());
        assert!(parse_read("result.a.b.c.d").is_ok());
        assert_eq!(refusal("result['a']['b']['c']['d']['e']"), Code::PathLimit);
        assert!(parse_read("args['x']['a']['b']['c']['d']").is_ok());
        assert_eq!(
            refusal("args['x']['a']['b']['c']['d']['e']"),
            Code::PathLimit
        );
        assert_eq!(refusal("locals['x'].a.b.c.d.e"), Code::PathLimit);
        // Parsing stops there, so a problem further along isn't the one reported.
        assert_eq!(refusal("result.a.b.c.d.e.f("), Code::PathLimit);
        assert_eq!(refusal("result.a.b.c.d.e("), Code::UnsupportedRead);
    }
}
