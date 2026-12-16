//! Checking a whole document, which can be a full mask of up to 100,000 observations with four
//! versions each: about 900 MB of JSON. Building that as one tree would take several GB, so this
//! reads the `observations` array one item at a time and lets go of each before the next.
//!
//! Everything outside that array is small, so it's parsed and checked as a normal value, with an
//! empty `observations` in its place.

use std::cell::OnceCell;

use crate::diagnostics::{Code, Diagnostic, Position};
use crate::json::{decode, parse, Object, Parser, Value};
use crate::runtime::Runtime;
use crate::schema::{
    explain_observation, observation_matches, validate_schema, MAX_SCHEMA_DIAGNOSTICS,
};

/// The largest document [`check_document`] accepts, checked before any of it is read. It's the
/// agreed 1 GiB ceiling on a decoded configuration snapshot, which fits 100,000 observations with
/// four versions each.
pub const MAX_DOCUMENT_BYTES: usize = 1024 * 1024 * 1024;

/// The largest single item in `observations`, enforced while reading it. This is what bounds
/// memory, whatever the size of the document: about 12 MiB at most. It also limits the keys and
/// values outside `observations` put together, which only need a few short fields.
pub const MAX_OBSERVATION_BYTES: usize = 256 * 1024;

/// How many bytes of refused observations get a full explanation. Explaining is the expensive part
/// of checking, so this keeps a document full of crafted failures to a bounded cost. A refused
/// observation that doesn't fit the remaining budget gets a shorter message.
const MAX_EXPLAINED_BYTES: usize = 1024 * 1024;

/// How far past a limit a read can see, so a valid token that crosses the limit isn't misread as a
/// broken one. It's enough for any token of fixed length. Numbers and strings can be any length, but
/// if one is cut off the read has already gone past the limit.
const READ_PAST_LIMIT: usize = 16;

/// Parse a document and check its structure, calling `on_observation` with each observation's index
/// and value. Returns how many observations it has.
///
/// Treat what the callback was given as provisional until this returns `Ok`, because a problem can
/// come after any observation. The callback only sees observations that matched the schema, and
/// stops being called after the first one that doesn't.
///
/// A parse problem is reported alone, because nothing around it can be trusted, and it takes
/// precedence over any schema problem found earlier. Otherwise this reports up to
/// [`MAX_SCHEMA_DIAGNOSTICS`] schema problems, so an author can fix them together: first those in
/// observations, then those in the rest of the document.
///
/// The caller holds `input` in memory, and this adds about 12 MiB at most. Time is linear in its
/// size: about 10 to 15 s for 100,000 observations with four large versions each (880 MiB), and
/// about 40 s for 1 GiB built to be slow, measured on one core. So don't hold a lock that other work
/// needs while it runs.
pub fn check_document(
    input: &[u8],
    on_observation: impl FnMut(usize, &Value),
) -> Result<usize, Vec<Diagnostic>> {
    check_document_with_runtime(input, OnceCell::new(), on_observation)
}

pub(crate) fn check_document_with_runtime(
    input: &[u8],
    runtime: OnceCell<Option<Runtime>>,
    mut on_observation: impl FnMut(usize, &Value),
) -> Result<usize, Vec<Diagnostic>> {
    if input.len() > MAX_DOCUMENT_BYTES {
        return Err(vec![Diagnostic {
            code: Code::DocumentTooLarge,
            message: format!(
                "the document is {} bytes, over the limit of {MAX_DOCUMENT_BYTES}",
                input.len()
            ),
            path: None,
            position: None,
        }]);
    }
    let text = decode(input).map_err(|problem| vec![problem])?;
    let mut checker = Checker {
        parser: Parser::new(text, input),
        input,
        runtime,
        outside_budget: MAX_OBSERVATION_BYTES,
        explained_bytes: 0,
        count: 0,
        problems: Vec::new(),
    };
    let rest = checker
        .document(&mut on_observation)
        .map_err(|problem| vec![problem])?;
    let mut problems = checker.problems;
    problems.extend(validate_schema(&rest));
    problems.truncate(MAX_SCHEMA_DIAGNOSTICS);
    if problems.is_empty() {
        Ok(checker.count)
    } else {
        Err(problems)
    }
}

struct Checker<'a> {
    parser: Parser<'a>,
    input: &'a [u8],
    runtime: OnceCell<Option<Runtime>>,
    outside_budget: usize,
    explained_bytes: usize,
    count: usize,
    problems: Vec<Diagnostic>,
}

impl Checker<'_> {
    fn document(&mut self, on_observation: &mut dyn FnMut(usize, &Value)) -> ParseResult<Value> {
        self.parser.skip_whitespace();
        let rest = if self.parser.peek() == Some(b'{') {
            self.root_object(on_observation)?
        } else {
            self.outside_observations(|parser| parser.value(0))?
        };
        self.parser.skip_whitespace();
        if self.parser.position != self.input.len() {
            let message = "unexpected data after the end of the document";
            return Err(self.parser.syntax_error(message));
        }
        Ok(rest)
    }

    /// Read the root object, sending an `observations` array to [`Checker::observations`] and
    /// returning everything else as a value. Keys are checked for repeats once it closes, as they
    /// are in any other object.
    fn root_object(&mut self, on_observation: &mut dyn FnMut(usize, &Value)) -> ParseResult<Value> {
        self.parser.position += 1;
        self.parser.skip_whitespace();
        if self.parser.peek() == Some(b'}') {
            self.parser.position += 1;
            return Ok(Value::Object(Object::default()));
        }
        let mut entries = Vec::new();
        loop {
            self.parser.skip_whitespace();
            if self.parser.peek() != Some(b'"') {
                return Err(self
                    .parser
                    .syntax_error("expected a string key in an object"));
            }
            let key_offset = self.parser.position;
            let key = self.outside_observations(|parser| parser.string())?;
            self.parser.skip_whitespace();
            if self.parser.peek() != Some(b':') {
                return Err(self.parser.syntax_error("expected : after an object key"));
            }
            self.parser.position += 1;
            self.parser.skip_whitespace();
            let value = if key == "observations" && self.parser.peek() == Some(b'[') {
                self.observations(on_observation)?;
                Value::Array(Vec::new())
            } else {
                self.outside_observations(|parser| parser.value(1))?
            };
            entries.push((key, key_offset, value));
            self.parser.skip_whitespace();
            match self.parser.peek() {
                Some(b',') => self.parser.position += 1,
                Some(b'}') => {
                    self.parser.position += 1;
                    return self.parser.finish_object(entries);
                }
                _ => return Err(self.parser.syntax_error("expected , or } in an object")),
            }
        }
    }

    fn observations(&mut self, on_observation: &mut dyn FnMut(usize, &Value)) -> ParseResult<()> {
        self.parser.position += 1;
        self.parser.skip_whitespace();
        if self.parser.peek() == Some(b']') {
            self.parser.position += 1;
            return Ok(());
        }
        loop {
            self.parser.skip_whitespace();
            let start = self.parser.position;
            let index = self.count;
            let value = self.bounded(
                MAX_OBSERVATION_BYTES,
                |parser| parser.value(2),
                Code::ObservationTooLarge,
                || {
                    format!(
                        "observation {index} is over the limit of {MAX_OBSERVATION_BYTES} bytes"
                    )
                },
            )?;
            self.check_observation(&value, self.parser.position - start, on_observation);
            self.count += 1;
            self.parser.skip_whitespace();
            match self.parser.peek() {
                Some(b',') => self.parser.position += 1,
                Some(b']') => {
                    self.parser.position += 1;
                    return Ok(());
                }
                _ => return Err(self.parser.syntax_error("expected , or ] in an array")),
            }
        }
    }

    fn check_observation(
        &mut self,
        value: &Value,
        size: usize,
        on_observation: &mut dyn FnMut(usize, &Value),
    ) {
        // Past the cap the result is already refused, so only parse problems can still matter.
        if self.problems.len() >= MAX_SCHEMA_DIAGNOSTICS {
            return;
        }
        let index = self.count;
        if observation_matches(value) {
            if self.problems.is_empty() {
                on_observation(index, value);
            }
        } else if self.explained_bytes + size <= MAX_EXPLAINED_BYTES {
            self.explained_bytes += size;
            let runtime = *self.runtime.get_or_init(|| declared_runtime(self.input));
            self.problems
                .extend(explain_observation(index, value, runtime));
        } else {
            self.problems.push(Diagnostic {
                code: Code::JsonSchema,
                message: "doesn't match the schema; fix the problems above and check again \
                          for the details of this one"
                    .to_owned(),
                path: Some(format!("/observations/{index}")),
                position: None,
            });
        }
    }

    /// Read part of the document that isn't an observation, against the shared budget.
    fn outside_observations<T>(
        &mut self,
        read: impl FnOnce(&mut Parser) -> ParseResult<T>,
    ) -> ParseResult<T> {
        let start = self.parser.position;
        let result = self.bounded(self.outside_budget, read, Code::DocumentTooLarge, || {
            format!(
                "the fields outside observations are over the limit of \
                     {MAX_OBSERVATION_BYTES} bytes"
            )
        })?;
        let used = self.parser.position - start;
        self.outside_budget = self.outside_budget.saturating_sub(used);
        Ok(result)
    }

    /// Run a read that can't see far past `limit` bytes, so nothing much bigger gets allocated. If
    /// it went past the limit, the value is too big, whatever else is wrong with it.
    fn bounded<T>(
        &mut self,
        limit: usize,
        read: impl FnOnce(&mut Parser) -> ParseResult<T>,
        code: Code,
        message: impl FnOnce() -> String,
    ) -> ParseResult<T> {
        let input = self.input;
        let start = self.parser.position;
        let visible_end = start + limit + READ_PAST_LIMIT;
        self.parser.bytes = input.get(..visible_end).unwrap_or(input);
        let result = read(&mut self.parser);
        self.parser.bytes = input;
        if self.parser.position > start + limit {
            return Err(Diagnostic {
                code,
                message: message(),
                path: None,
                position: Some(Position::at(input, start)),
            });
        }
        result
    }
}

type ParseResult<T> = Result<T, Diagnostic>;

/// The runtime a document declares, found before its observations are read: each definition's
/// checks and identity depend on it, and `runtime` can come after `observations`.
///
/// Values are skipped, not built, and the skim keeps the reader's own limits, so it never reads
/// further than parsing would before refusing: nothing over [`MAX_DOCUMENT_BYTES`], each item of
/// `observations` within [`MAX_OBSERVATION_BYTES`], everything outside `observations` within the
/// same budget together, and nesting within [`MAX_DEPTH`](crate::MAX_DEPTH). It allocates nothing
/// but the decoded text of keys of at most [`LONGEST_KEY`] bytes and of the runtime itself. It costs
/// almost nothing when `runtime` comes first, and one pass over the bytes when it comes last.
///
/// `None` when the document doesn't declare a runtime this crate knows, isn't JSON this can skim, or
/// breaks a limit: the stages that read the whole document then refuse it.
pub(crate) fn declared_runtime(input: &[u8]) -> Option<Runtime> {
    Skim::new(input, SkimLimits::READER).runtime()
}

/// The longest spelling of a key the skim looks for: `"observations"` with every character
/// written as a `\u` escape. Anything longer can't be one of them, so it isn't decoded.
const LONGEST_KEY: usize = 2 + 6 * "observations".len();

/// The limits [`Skim`] keeps. Tests use smaller ones.
#[derive(Clone, Copy)]
struct SkimLimits {
    document: usize,
    item: usize,
    outside: usize,
    depth: usize,
}

impl SkimLimits {
    /// The reader's: [`check_document`] refuses anything past these.
    const READER: SkimLimits = SkimLimits {
        document: MAX_DOCUMENT_BYTES,
        item: MAX_OBSERVATION_BYTES,
        outside: MAX_OBSERVATION_BYTES,
        depth: crate::MAX_DEPTH,
    };
}

/// Skims a document's root object for its `runtime`. Every read is bounded by an end position.
struct Skim<'a> {
    input: &'a [u8],
    limits: SkimLimits,
    /// How much of the budget for everything outside `observations` is left.
    outside_left: usize,
    /// The furthest position any read reached, for tests to show where a skim stopped.
    furthest: usize,
}

impl<'a> Skim<'a> {
    fn new(input: &'a [u8], limits: SkimLimits) -> Self {
        Skim {
            input,
            limits,
            outside_left: limits.outside,
            furthest: 0,
        }
    }

    fn runtime(&mut self) -> Option<Runtime> {
        if self.input.len() > self.limits.document {
            return None;
        }
        let mut at = self.whitespace(0);
        if self.input.get(at) != Some(&b'{') {
            return None;
        }
        at += 1;
        loop {
            at = self.whitespace(at);
            let key_start = at;
            let key_end = self.outside(at, |skim, end| skim.string_end(at, end))?;
            let key = self.input.get(key_start..key_end)?;
            let key = if key.len() <= LONGEST_KEY {
                decoded(key)
            } else {
                None
            };
            at = self.whitespace(key_end);
            if self.input.get(at) != Some(&b':') {
                return None;
            }
            at = self.whitespace(at + 1);
            match key.as_deref() {
                Some("runtime") => {
                    let end = self.outside(at, |skim, end| skim.string_end(at, end))?;
                    return Runtime::parse(&decoded(self.input.get(at..end)?)?);
                }
                Some("observations") if self.input.get(at) == Some(&b'[') => {
                    at = self.observations(at)?;
                }
                _ => at = self.outside(at, |skim, end| skim.value_end(at, end, 1))?,
            }
            at = self.whitespace(at);
            if self.input.get(at) != Some(&b',') {
                return None;
            }
            at += 1;
        }
    }

    /// Skip the `observations` array, each item within its own budget, as the reader takes them.
    fn observations(&mut self, at: usize) -> Option<usize> {
        let mut at = self.whitespace(at + 1);
        if self.input.get(at) == Some(&b']') {
            return Some(at + 1);
        }
        loop {
            at = self.whitespace(at);
            let end = at.saturating_add(self.limits.item).min(self.input.len());
            at = self.value_end(at, end, 2)?;
            at = self.whitespace(at);
            match self.input.get(at) {
                Some(b',') => at += 1,
                Some(b']') => return Some(at + 1),
                _ => return None,
            }
        }
    }

    /// Run a read that may go no further than the budget left outside `observations`, and charge
    /// what it read to that budget.
    fn outside(
        &mut self,
        at: usize,
        read: impl FnOnce(&mut Self, usize) -> Option<usize>,
    ) -> Option<usize> {
        let end = at.saturating_add(self.outside_left).min(self.input.len());
        let finished = read(self, end)?;
        self.outside_left -= finished - at;
        Some(finished)
    }

    fn whitespace(&mut self, mut at: usize) -> usize {
        while matches!(self.input.get(at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            at += 1;
        }
        self.furthest = self.furthest.max(at);
        at
    }

    /// Where the string starting at `at` ends, just past its closing quote, if before `end`.
    fn string_end(&mut self, at: usize, end: usize) -> Option<usize> {
        if self.input.get(at) != Some(&b'"') || at >= end {
            return None;
        }
        let mut at = at + 1;
        loop {
            let found = self
                .input
                .get(at..end)
                .and_then(|rest| rest.iter().position(|byte| matches!(byte, b'"' | b'\\')));
            let Some(offset) = found else {
                self.furthest = self.furthest.max(end);
                return None;
            };
            at += offset;
            self.furthest = self.furthest.max(at);
            if self.input.get(at) == Some(&b'"') {
                return Some(at + 1);
            }
            at += 2;
        }
    }

    /// Where the value starting at `at`, read at the reader's `depth`, ends, if before `end`.
    fn value_end(&mut self, at: usize, end: usize, depth: usize) -> Option<usize> {
        match self.input.get(at)? {
            b'"' => self.string_end(at, end),
            b'{' | b'[' => {
                let mut open = 0usize;
                let mut at = at;
                loop {
                    if at >= end {
                        self.furthest = self.furthest.max(end);
                        return None;
                    }
                    match self.input.get(at)? {
                        b'"' => at = self.string_end(at, end)?,
                        b'{' | b'[' => {
                            // The reader refuses a container at its depth limit or deeper.
                            if depth + open >= self.limits.depth {
                                self.furthest = self.furthest.max(at);
                                return None;
                            }
                            open += 1;
                            at += 1;
                        }
                        b'}' | b']' => {
                            open = open.checked_sub(1)?;
                            at += 1;
                            if open == 0 {
                                self.furthest = self.furthest.max(at);
                                return Some(at);
                            }
                        }
                        _ => at += 1,
                    }
                }
            }
            _ => {
                let found = self.input.get(at..end).and_then(|rest| {
                    rest.iter()
                        .position(|byte| matches!(byte, b',' | b'}' | b']'))
                });
                let Some(offset) = found else {
                    self.furthest = self.furthest.max(end);
                    return None;
                };
                self.furthest = self.furthest.max(at + offset);
                Some(at + offset)
            }
        }
    }
}

/// A JSON string, quotes included, decoded.
fn decoded(raw: &[u8]) -> Option<String> {
    match parse(raw) {
        Ok(Value::String(text)) => Some(text),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::parse;
    use crate::MAX_DEPTH;

    const OBSERVATION: &str = r#"{"id":"a","description":"b","versions":[]}"#;

    fn document(observations: &str) -> String {
        format!(r#"{{"version":"0.1.0","runtime":"python","observations":[{observations}]}}"#)
    }

    fn check(text: &str) -> Result<usize, Vec<Diagnostic>> {
        check_document(text.as_bytes(), |_, _| {})
    }

    fn only_code(text: &str) -> Code {
        let problems = check(text).unwrap_err();
        assert_eq!(problems.len(), 1, "{problems:?}");
        problems[0].code
    }

    /// An observation of exactly `size` bytes, padded with spaces inside the object.
    fn observation_of_size(size: usize) -> String {
        let padding = " ".repeat(size - OBSERVATION.len());
        format!(r#"{{{padding}{}"#, &OBSERVATION[1..])
    }

    #[test]
    fn counts_observations_and_hands_each_over_in_order() {
        let first = r#"{"id":"first","description":"b","versions":[]}"#;
        let second = r#"{"id":"second","description":"b","versions":[]}"#;
        let text = document(&format!("{first}, {second}"));
        let mut seen = Vec::new();
        let count = check_document(text.as_bytes(), |index, value| {
            let Value::Object(object) = value else {
                panic!("an object");
            };
            seen.push((index, object.get("id").cloned()));
        });
        assert_eq!(count, Ok(2));
        let id = |text: &str| Some(Value::String(text.to_owned()));
        assert_eq!(seen, [(0, id("first")), (1, id("second"))]);
    }

    #[test]
    fn accepts_no_observations_and_any_key_order() {
        assert_eq!(check(&document("")), Ok(0));
        assert_eq!(check(&document(" ")), Ok(0));
        let reordered = format!(
            r#" {{ "observations" : [ {OBSERVATION} ] , "runtime" : "python" , "version" : "0.1.0" }} "#
        );
        assert_eq!(check(&reordered), Ok(1));
    }

    #[test]
    fn stops_handing_over_at_the_first_problem_and_reports_where() {
        let bad = r#"{"id":"a"}"#;
        let text = document(&format!("{OBSERVATION},{bad},{OBSERVATION}"));
        let mut seen = Vec::new();
        let problems = check_document(text.as_bytes(), |index, _| seen.push(index)).unwrap_err();
        assert_eq!(seen, [0]);
        assert!(problems
            .iter()
            .all(|problem| problem.path.as_deref() == Some("/observations/1")));
    }

    #[test]
    fn checks_everything_outside_observations() {
        let missing = format!(r#"{{"runtime":"python","observations":[{OBSERVATION}]}}"#);
        let problems = check(&missing).unwrap_err();
        assert_eq!(problems[0].path.as_deref(), Some(""));
        assert!(problems[0].message.contains("version"));
        let unknown = r#"{"version":"0.1.0","runtime":"python","observations":[],"extra":1}"#;
        assert_eq!(only_code(unknown), Code::JsonSchema);
        assert_eq!(check("{}").unwrap_err().len(), 3);
    }

    #[test]
    fn observations_and_the_root_can_have_the_wrong_type() {
        let not_an_array = r#"{"version":"0.1.0","runtime":"python","observations":5}"#;
        assert_eq!(only_code(not_an_array), Code::JsonSchema);
        for root in ["1", "null", "[]", "\"x\""] {
            assert_eq!(only_code(root), Code::JsonSchema, "{root}");
        }
        let problems = check(&document("1")).unwrap_err();
        assert_eq!(problems[0].path.as_deref(), Some("/observations/0"));
    }

    #[test]
    fn repeated_root_keys_are_refused_even_for_observations() {
        let repeated = format!(
            r#"{{"version":"0.1.0","runtime":"python","observations":[{OBSERVATION}],"observations":[]}}"#
        );
        assert_eq!(only_code(&repeated), Code::DuplicateKey);
        assert_eq!(
            only_code(r#"{"version":"0.1.0","version":"9"}"#),
            Code::DuplicateKey
        );
    }

    #[test]
    fn a_later_parse_problem_replaces_earlier_schema_problems() {
        let text = document(r#"{"id":"a"},{"x":NaN}"#);
        assert_eq!(only_code(&text), Code::NonJsonNumber);
        let trailing = document(r#"{"id":"a"}"#) + " x";
        assert_eq!(only_code(&trailing), Code::InvalidJson);
    }

    #[test]
    fn refuses_syntax_problems_at_every_structural_step() {
        let cases = [
            "",
            "  ",
            "{",
            "{ ",
            "{1:2}",
            r#"{"a""#,
            r#"{"a":"#,
            r#"{"a":1"#,
            r#"{"a":1,"#,
            r#"{"a":1,}"#,
            r#"{"observations":["#,
            r#"{"observations":[1"#,
            r#"{"observations":[1,"#,
            r#"{"observations":[1,]}"#,
            r#"{"observations":[,1]}"#,
            r#"{"observations":[1 2]}"#,
            r#"{"observations":[]"#,
        ];
        for text in cases {
            assert_eq!(only_code(text), Code::InvalidJson, "{text:?}");
        }
    }

    #[test]
    fn enforces_the_observation_limit_to_the_byte() {
        let at_limit = document(&observation_of_size(MAX_OBSERVATION_BYTES));
        assert_eq!(check(&at_limit), Ok(1));
        // Another observation after it means the read was cut off, so the limit still has to hold.
        let followed = document(&format!(
            "{},{OBSERVATION}",
            observation_of_size(MAX_OBSERVATION_BYTES)
        ));
        assert_eq!(check(&followed), Ok(2));
        let over = document(&format!(
            "{},{OBSERVATION}",
            observation_of_size(MAX_OBSERVATION_BYTES + 1)
        ));
        assert_eq!(only_code(&over), Code::ObservationTooLarge);
    }

    #[test]
    fn an_oversized_observation_is_too_large_however_it_gets_cut() {
        let long = MAX_OBSERVATION_BYTES;
        // Followed by more document, so the read really is cut off and doesn't reach the end.
        let tail = format!(",{}0", "1,".repeat(100));
        let past_the_limit = |token: &str| format!("[{}{token}]", " ".repeat(long));
        let cases = [
            ("an integer", "1".repeat(long + 100)),
            ("a float", format!("0.{}", "1".repeat(long))),
            ("digits then a fraction", format!("{}.5", "1".repeat(long))),
            ("a string", format!("\"{}\"", "a".repeat(long))),
            (
                "a two-byte character",
                format!("\"{}\"", "é".repeat(long / 2 + 1)),
            ),
            (
                "a four-byte character",
                format!("\"{}\"", "😀".repeat(long / 4 + 1)),
            ),
            (
                "a number cut in its exponent",
                past_the_limit(&format!("{}e5", "1".repeat(14))),
            ),
            ("a keyword", past_the_limit("true")),
            (
                "a keyword starting at the limit",
                format!("[{}false]", " ".repeat(long - 1)),
            ),
            ("an escape", past_the_limit("\"\\u00e9\"")),
            ("a surrogate pair", past_the_limit("\"\\ud83d\\ude00\"")),
            ("a problem past the limit", past_the_limit("NaN")),
        ];
        for (what, observation) in cases {
            let problems = check(&document(&format!("{observation}{tail}"))).unwrap_err();
            assert_eq!(problems[0].code, Code::ObservationTooLarge, "{what}");
        }
    }

    #[test]
    fn a_real_problem_that_ends_at_the_limit_is_reported_as_itself() {
        let tail = format!(",{}", OBSERVATION);
        // An array of exactly the limit, with `token` as the last thing in it.
        let ending_with = |token: &str| {
            let padding = MAX_OBSERVATION_BYTES - token.len() - 2;
            format!("[{}{token}]{tail}", " ".repeat(padding))
        };
        let cases = [
            ("NaN", Code::NonJsonNumber),
            ("Infinity", Code::NonJsonNumber),
            ("-Infinity", Code::NonJsonNumber),
            ("1e400", Code::NonJsonNumber),
            ("9223372036854775808", Code::NonJsonNumber),
            ("tru", Code::InvalidJson),
            ("fals", Code::InvalidJson),
            ("\"\\ud83d\"", Code::InvalidJson),
            ("\"\\ud83d\\u0041\"", Code::InvalidJson),
            ("\"\u{1}\"", Code::InvalidJson),
            ("{\"a\":1,\"a\":2}", Code::DuplicateKey),
        ];
        for (token, code) in cases {
            let problems = check(&document(&ending_with(token))).unwrap_err();
            assert_eq!(problems.len(), 1, "{token}");
            assert_eq!(problems[0].code, code, "{token}");
            assert!(!problems[0].message.contains("limit"), "{token}");
        }
    }

    #[test]
    fn a_too_large_observation_is_reported_at_its_start() {
        let text = format!(
            "{{\"observations\":[\n  {}]}}",
            observation_of_size(MAX_OBSERVATION_BYTES + 1)
        );
        let problems = check(&text).unwrap_err();
        let position = problems[0].position.unwrap();
        assert_eq!((position.line, position.column), (2, 3));
    }

    #[test]
    fn a_real_syntax_error_is_reported_even_with_a_lot_of_document_left() {
        let rest = vec![OBSERVATION; 20_000].join(",");
        let text = document(&format!(r#"{{"id":tru}},{rest}"#));
        let problems = check(&text).unwrap_err();
        assert_eq!(problems[0].code, Code::InvalidJson);
        assert_eq!(problems[0].position.unwrap().line, 1);
        // The same inside a long observation, away from either end of it.
        let padding = " ".repeat(MAX_OBSERVATION_BYTES / 2);
        let text = document(&format!(r#"{{{padding}"id":tru,{padding}}},{rest}"#));
        assert_eq!(only_code(&text), Code::InvalidJson);
    }

    #[test]
    fn positions_are_in_the_whole_document() {
        let text = format!(
            "{{\"version\":\"0.1.0\",\n\"runtime\":\"python\",\n\"observations\":[{OBSERVATION},\n  NaN]}}"
        );
        let problems = check(&text).unwrap_err();
        let position = problems[0].position.unwrap();
        assert_eq!((position.line, position.column), (4, 3));
    }

    #[test]
    fn limits_everything_outside_observations_together() {
        let long = "k".repeat(MAX_OBSERVATION_BYTES / 2 + 10);
        let two_values = format!(r#"{{"a":"{long}","b":"{long}"}}"#);
        assert_eq!(only_code(&two_values), Code::DocumentTooLarge);
        let two_keys = format!(r#"{{"{long}":1,"{long}2":1}}"#);
        assert_eq!(only_code(&two_keys), Code::DocumentTooLarge);
        let root = "[".to_owned() + &"1,".repeat(MAX_OBSERVATION_BYTES) + "1]";
        assert_eq!(only_code(&root), Code::DocumentTooLarge);
        // A root value is too large even when it ends the input, with nothing left to cut.
        let root = format!("\"{}\"", "x".repeat(MAX_OBSERVATION_BYTES));
        assert_eq!(only_code(&root), Code::DocumentTooLarge);
        let not_an_array = format!(
            r#"{{"observations":{{"a":"{}"}},"version":1}}"#,
            "x".repeat(MAX_OBSERVATION_BYTES)
        );
        assert_eq!(only_code(&not_an_array), Code::DocumentTooLarge);
    }

    #[test]
    fn enforces_the_outside_budget_to_the_byte() {
        // `"a"` and the two quotes around the value count, and punctuation doesn't.
        let of_size = |value: usize| format!(r#"{{ "a" : "{}" }}"#, "x".repeat(value));
        let fits = of_size(MAX_OBSERVATION_BYTES - 5);
        assert_eq!(check(&fits).unwrap_err()[0].code, Code::JsonSchema);
        let over = of_size(MAX_OBSERVATION_BYTES - 4);
        assert_eq!(only_code(&over), Code::DocumentTooLarge);
    }

    #[test]
    fn enforces_the_document_limit_before_reading() {
        // Zeroed pages stay untouched, so this takes no real memory unless something reads them.
        // The invalid last byte would be a different problem if anything looked at it first.
        let mut input = vec![0u8; MAX_DOCUMENT_BYTES + 1];
        input[MAX_DOCUMENT_BYTES] = 0xff;
        let problems = check_document(&input, |_, _| {}).unwrap_err();
        assert_eq!(problems[0].code, Code::DocumentTooLarge);
    }

    #[test]
    fn the_approved_limits_are_what_they_should_be() {
        assert_eq!(MAX_DOCUMENT_BYTES, 1024 * 1024 * 1024);
        assert_eq!(MAX_OBSERVATION_BYTES, 256 * 1024);
        assert_eq!(MAX_DEPTH, 64);
        assert_eq!(crate::MAX_PARSE_BYTES, 1024 * 1024);
    }

    #[test]
    fn counts_depth_from_the_document_root() {
        // The root object and the array take two levels.
        let nested = |levels: usize| "[".repeat(levels) + &"]".repeat(levels);
        let fits = document(&nested(MAX_DEPTH - 2));
        assert_eq!(only_code(&fits), Code::JsonSchema);
        let too_deep = document(&nested(MAX_DEPTH - 1));
        assert_eq!(only_code(&too_deep), Code::NestingTooDeep);
        assert!(parse(fits.as_bytes()).is_ok());
        assert_eq!(
            parse(too_deep.as_bytes()).unwrap_err().code,
            Code::NestingTooDeep
        );
        // The same outside observations, in a field and as the root itself.
        let field = |levels: usize| format!(r#"{{"a":{}}}"#, nested(levels));
        assert_eq!(
            check(&field(MAX_DEPTH - 1)).unwrap_err()[0].code,
            Code::JsonSchema
        );
        assert_eq!(only_code(&field(MAX_DEPTH)), Code::NestingTooDeep);
        assert_eq!(only_code(&nested(MAX_DEPTH)), Code::JsonSchema);
        assert_eq!(only_code(&nested(MAX_DEPTH + 1)), Code::NestingTooDeep);
    }

    #[test]
    fn caps_problems_across_observations_and_the_root() {
        let text = format!(
            r#"{{"observations":[{}],"extra":1}}"#,
            vec![r#"{"id":"a"}"#; 1000].join(",")
        );
        let problems = check(&text).unwrap_err();
        assert_eq!(problems.len(), MAX_SCHEMA_DIAGNOSTICS);
    }

    #[test]
    fn stops_explaining_after_the_budget_but_still_reports_each_refusal() {
        let padding = " ".repeat(MAX_OBSERVATION_BYTES - 100);
        let bad = format!(r#"{{{padding}"id":"a"}}"#);
        let text = document(&[bad.as_str(); 8].join(","));
        let problems = check(&text).unwrap_err();
        let summaries = problems
            .iter()
            .filter(|problem| problem.message.starts_with("doesn't match the schema"))
            .count();
        // 256 KiB each, so four are explained in full. The rest are one line each.
        assert_eq!(summaries, 4, "{problems:?}");
        assert_eq!(
            problems.last().unwrap().path.as_deref(),
            Some("/observations/7")
        );
    }

    #[test]
    fn finds_the_declared_runtime_wherever_its_key_is() {
        let runtime = |text: &str| declared_runtime(text.as_bytes());
        assert_eq!(runtime(&document("")), Some(Runtime::Python));
        let observations =
            r#"[{"id":"a\"]}","description":"[{","versions":[[],{}]}, 1, -2.5e3, true, null]"#;
        for (text, expected) in [
            (
                format!(r#"{{"observations":{observations},"runtime":"node","version":"0.1.0"}}"#),
                Some(Runtime::Node),
            ),
            (
                format!(
                    " {{ \"version\" : \"0.1.0\" ,\n\"observations\" : {observations} ,\t\"r\\u0075ntime\" : \"n\\u006fde\" }} "
                ),
                Some(Runtime::Node),
            ),
            (
                r#"{"x":{"runtime":"node"},"runtime":"python","observations":[]}"#.to_owned(),
                Some(Runtime::Python),
            ),
            (format!(r#"{{"observations":{observations}}}"#), None),
            (r#"{"runtime":"ruby","observations":[]}"#.to_owned(), Some(Runtime::Ruby)),
            (r#"{"runtime":"elixir","observations":[]}"#.to_owned(), None),
            (r#"{"runtime":1,"observations":[]}"#.to_owned(), None),
            (r#"{"observations":[{"a":]}"#.to_owned(), None),
            (r#"{"observations":[}"#.to_owned(), None),
            (r#"["runtime","node"]"#.to_owned(), None),
            (String::new(), None),
        ] {
            assert_eq!(runtime(&text), expected, "{text}");
        }
    }

    const SMALL: SkimLimits = SkimLimits {
        document: 4_096,
        item: 64,
        outside: 64,
        depth: 6,
    };

    /// Skim with the small limits: the runtime found, and how far the skim read.
    fn skim(text: &str) -> (Option<Runtime>, usize) {
        let mut skim = Skim::new(text.as_bytes(), SMALL);
        let runtime = skim.runtime();
        (runtime, skim.furthest)
    }

    #[test]
    fn the_skim_reads_no_further_than_the_reader_would_before_refusing() {
        let item = r#"{"id":"a","description":"b","versions":[]}"#;
        // Within every limit, a runtime written last is found.
        let fits = format!(r#"{{"observations":[{item},{item},{item}],"runtime":"node"}}"#);
        assert_eq!(skim(&fits).0, Some(Runtime::Node));

        // An item over its budget: the skim stops within that budget of the item's start.
        let big = format!(r#"{{"id":"{}"}}"#, "a".repeat(SMALL.item));
        let text = format!(r#"{{"observations":[{item},{big}],"runtime":"node"}}"#);
        let start = text.find(&big).unwrap();
        let (runtime, furthest) = skim(&text);
        assert_eq!(runtime, None);
        assert!(furthest <= start + SMALL.item, "{furthest}");

        // Outside `observations`, keys and values share one budget.
        let text = format!(
            r#"{{"version":"{}","observations":[],"runtime":"node"}}"#,
            "0".repeat(SMALL.outside)
        );
        let (runtime, furthest) = skim(&text);
        assert_eq!(runtime, None);
        assert!(furthest <= 2 + SMALL.outside, "{furthest}");
        let shared = format!(
            r#"{{"a":"{0}","b":"{0}","observations":[],"runtime":"node"}}"#,
            "0".repeat(SMALL.outside / 2)
        );
        assert_eq!(skim(&shared).0, None);

        // Nesting: an item reads at depth 2, so the limit allows four more levels in it.
        let nested = |levels: usize| {
            format!(
                r#"{{"observations":[{}{}],"runtime":"node"}}"#,
                "[".repeat(levels),
                "]".repeat(levels)
            )
        };
        assert_eq!(skim(&nested(SMALL.depth - 2)).0, Some(Runtime::Node));
        let text = nested(SMALL.depth - 1);
        let (runtime, furthest) = skim(&text);
        assert_eq!(runtime, None);
        assert!(furthest < text.find("]").unwrap(), "{furthest}");

        // Over the document limit, nothing is read at all.
        let text = format!(
            r#"{{"runtime":"node","observations":[{}]}}"#,
            vec![item; 100].join(",")
        );
        assert!(text.len() > SMALL.document);
        assert_eq!(skim(&text), (None, 0));
    }

    /// A key may be written with every character escaped. The skim still recognizes
    /// `observations` then, so a runtime-last mask over the outside budget compiles the same.
    #[test]
    fn a_fully_escaped_observations_key_is_still_skimmed_item_by_item() {
        let escaped: String = "observations"
            .chars()
            .map(|character| format!("\\u{:04x}", character as u32))
            .collect();
        assert_eq!(escaped.len() + 2, LONGEST_KEY);
        let definition = r#"{"target":{"module":"acme.jobs","symbol":"run"},"at":{"event":"enter"},"emit":{"event":{"name":"jobs.started"}}}"#;
        let items: Vec<_> = (0..3_000)
            .map(|index| {
                format!(r#"{{"id":"o{index}","description":"d","versions":[{{"definition":{definition}}}]}}"#)
            })
            .collect();
        let items = items.join(",");
        assert!(items.len() > MAX_OBSERVATION_BYTES);
        let compiled = |key: &str| {
            let text = format!(r#"{{"version":"0.1.0","{key}":[{items}],"runtime":"python"}}"#);
            let mut digests = Vec::new();
            let count = crate::compile_document(text.as_bytes(), |observation| {
                digests.push(observation.versions[0].definition.content_digest.clone());
            });
            (count, digests)
        };
        let plain = compiled("observations");
        assert_eq!(plain.0, Ok(3_000));
        assert_eq!(compiled(&escaped), plain);
    }

    /// The skim keeps the reader's own limits: wherever a runtime-last document breaks one, the
    /// skim stops there, and the reader refuses it with the limit's own code.
    #[test]
    fn the_reader_refuses_what_the_skim_stops_at_with_the_limits_own_code() {
        let reader = |text: &str| {
            let mut skim = Skim::new(text.as_bytes(), SkimLimits::READER);
            let found = skim.runtime();
            let problems = check_document(text.as_bytes(), |_, _| {}).unwrap_err();
            let compiled = crate::compile_document(text.as_bytes(), |_| {}).unwrap_err();
            assert_eq!(compiled[0].code, problems[0].code);
            (found, skim.furthest, problems[0].code)
        };
        let padding = " ".repeat(MAX_OBSERVATION_BYTES - OBSERVATION.len() + 1);
        let big = format!(r#"{{{padding}{}"#, &OBSERVATION[1..]);
        let text = format!(r#"{{"version":"0.1.0","observations":[{big}],"runtime":"node"}}"#);
        let (found, furthest, code) = reader(&text);
        assert_eq!((found, code), (None, Code::ObservationTooLarge));
        assert!(furthest <= text.find(&big).unwrap() + MAX_OBSERVATION_BYTES);

        let text = format!(
            r#"{{"version":"{}","observations":[],"runtime":"node"}}"#,
            "0".repeat(MAX_OBSERVATION_BYTES)
        );
        let (found, furthest, code) = reader(&text);
        assert_eq!((found, code), (None, Code::DocumentTooLarge));
        assert!(furthest <= MAX_OBSERVATION_BYTES + 2);

        let deep = format!("{}{}", "[".repeat(MAX_DEPTH - 1), "]".repeat(MAX_DEPTH - 1));
        let text = format!(r#"{{"version":"0.1.0","observations":[{deep}],"runtime":"node"}}"#);
        let (found, _, code) = reader(&text);
        assert_eq!((found, code), (None, Code::NestingTooDeep));
    }
}
