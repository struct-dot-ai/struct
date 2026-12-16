//! Errors that say how to fix the problem, and the refusals of
//! what this crate doesn't run yet.

use std::fmt;

use crate::pyfmt::str_repr;

/// `errors.ConditionError` (and its `ParseError` and `FieldError`): what is wrong and how to fix it.
///
/// [`ConditionError::text`] is Python's `str(exc)`: `"<message>; <fix>"` (or the message alone
/// without a fix), and a `ParseError`'s own layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConditionError {
    pub message: String,
    pub fix: String,
    /// Where, when the raiser named it (`formulas[F1]`); empty otherwise.
    pub path: String,
    text: String,
}

impl ConditionError {
    /// `ConditionError(message, fix)`.
    pub fn new(message: impl Into<String>, fix: impl Into<String>) -> ConditionError {
        let message = message.into();
        let fix = fix.into();
        let text = if fix.is_empty() {
            message.clone()
        } else {
            format!("{message}; {fix}")
        };
        ConditionError {
            message,
            fix,
            path: String::new(),
            text,
        }
    }

    /// `ConditionError(message, fix, path=path)`.
    pub fn at(
        path: impl Into<String>,
        message: impl Into<String>,
        fix: impl Into<String>,
    ) -> ConditionError {
        let mut e = ConditionError::new(message, fix);
        e.path = path.into();
        e
    }

    /// `ParseError(what, text, pos, hint)`: `str()` is `"<what>: <hint> — at position <pos>: '<text with ⟨here⟩>'"`.
    pub fn parse(what: &str, text: &str, pos: usize, hint: &str) -> ConditionError {
        let caret = if text.is_empty() {
            String::new()
        } else {
            let cut = text.char_indices().nth(pos).map_or(text.len(), |(i, _)| i);
            format!(
                "{} ⟨here⟩ {}",
                text.get(..cut).unwrap_or(""),
                text.get(cut..).unwrap_or("")
            )
        };
        let caret = str_repr(&caret);
        ConditionError {
            message: format!("{what} syntax error at position {pos}: {caret}"),
            fix: hint.to_string(),
            path: String::new(),
            text: format!("{what}: {hint} — at position {pos}: {caret}"),
        }
    }

    /// An error whose `str()` was recorded as is (a parse error carried by a fixture).
    pub fn from_text(text: impl Into<String>) -> ConditionError {
        let text = text.into();
        ConditionError {
            message: text.clone(),
            fix: String::new(),
            path: String::new(),
            text,
        }
    }

    /// Python's `str(exc)`.
    pub fn text(&self) -> &str {
        &self.text
    }
}

impl fmt::Display for ConditionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for ConditionError {}

/// `errors.ParseError`: a text of a sub-language that doesn't parse. `what` names the
/// sub-language (`filter`, `having`, `aggregation`, `formula`), `text` is the text the error
/// shows (the first 80 characters when the whole text is refused, the aggregation call when
/// `having` re-reads one), `pos` the character offset in it and `hint` the fix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub what: String,
    pub text: String,
    pub pos: usize,
    pub hint: String,
}

impl ParseError {
    pub fn new(what: &str, text: &str, pos: usize, hint: impl Into<String>) -> ParseError {
        ParseError {
            what: what.to_string(),
            text: text.to_string(),
            pos,
            hint: hint.into(),
        }
    }

    /// The `ConditionError` it is in Python, with Python's `str()`.
    pub fn to_condition_error(&self) -> ConditionError {
        ConditionError::parse(&self.what, &self.text, self.pos, &self.hint)
    }
}

impl From<ParseError> for ConditionError {
    fn from(e: ParseError) -> ConditionError {
        e.to_condition_error()
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.to_condition_error().text())
    }
}

impl std::error::Error for ParseError {}

/// Why an evaluation stopped without a [`crate::ConditionResult`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The document uses something this crate doesn't run yet. Never a guess: Python may well run it.
    Unsupported { feature: String },
    /// What `evaluate_condition` raises instead of returning a result: a document `check_condition`
    /// refuses (a shape the evaluator can't run, a query that doesn't compile).
    Condition(ConditionError),
    /// The parser interface had no tree for a text the evaluation needs.
    NoTree { what: String, text: String },
    /// A row, a value or the caller broke what this crate relies on (a row without a column the
    /// read selects, a resume without a pending read). Python would raise an unexpected exception.
    Invalid { problem: String },
}

impl Refusal {
    pub fn unsupported(feature: impl Into<String>) -> Refusal {
        Refusal::Unsupported {
            feature: feature.into(),
        }
    }

    pub fn invalid(problem: impl Into<String>) -> Refusal {
        Refusal::Invalid {
            problem: problem.into(),
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::Unsupported { feature } => {
                write!(f, "not supported by struct-ql yet: {feature}")
            }
            Refusal::Condition(e) => write!(f, "{e}"),
            Refusal::NoTree { what, text } => write!(f, "no parsed {what} for {}", str_repr(text)),
            Refusal::Invalid { problem } => write!(f, "invalid input: {problem}"),
        }
    }
}

impl std::error::Error for Refusal {}

/// How a compile or evaluation step stops: Python's exceptions, as `_evaluate_with` sorts them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fail {
    /// A `ConditionError` (with `ParseError`, `FieldError` and the group limit's error).
    Condition(ConditionError),
    /// `runner.QueryFailed`, with its text.
    QueryFailed(String),
    /// Not a Python exception the evaluation catches: stop without a result.
    Refused(Refusal),
}

impl From<ConditionError> for Fail {
    fn from(e: ConditionError) -> Fail {
        Fail::Condition(e)
    }
}

impl From<Refusal> for Fail {
    fn from(r: Refusal) -> Fail {
        Fail::Refused(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn texts_follow_python() {
        assert_eq!(ConditionError::new("a", "b").text(), "a; b");
        assert_eq!(ConditionError::new("a", "").text(), "a");
        let p = ConditionError::parse("filter", "a = ", 4, "expected a value");
        assert_eq!(
            p.text(),
            "filter: expected a value — at position 4: 'a =  ⟨here⟩ '"
        );
    }
}
