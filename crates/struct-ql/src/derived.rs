//! Derived fields: text a query document computes from
//! one field of each row, named `#name` and read like any field of its signal's queries.
//!
//! Ported: `derived_sql` (ClickHouse `extract`, `transform`, and the template's `replaceRegexpAll`
//! rules then `leftUTF8`), `TEMPLATE_RULES`, `with_derived`, the resolver that reads a query's
//! declared names over its source's own columns, `check_pattern`, the models' check of an
//! extract pattern (with the errors Python's `re.compile` raises for what its scan leaves to it),
//! and `used_names`, the names the planner reads a query on raw rows for.
//! Every value an author wrote and every template rule is bound as a parameter, at the moment the
//! field first resolves, so parameters are numbered in Python's order. Not ported: `template_text`
//! (Python's own masking, which no read uses).

use std::cell::RefCell;

use crate::compile::sql::{FieldResolver, Params};
use crate::contract::{Derived, DerivedKind, Query, Signal};
use crate::errors::{ConditionError, Fail, Refusal};
use crate::fields::{Field, FieldKind, KIND_VALUES, STATUS_VALUES};
use crate::parse::{filter_keys, having_aggregations, Operands};
use crate::parser::{call, Parser};
use crate::pyfmt::str_repr;
use crate::pyunicode::is_digit;
use crate::value::ParamValue;

/// `derived.used_names`: the derived names `query` reads, in the order it first names them. Text
/// that fails to parse is validation's to report, so it names none: as in Python's one `try`, the
/// filter, the aggregations and the `having` are read until one fails to parse, and the group keys,
/// selected fields and order keys are read whatever. A text the parser can't answer as Python's
/// does is refused (`Fail::Refused`), never read as naming nothing.
pub fn used_names(query: &Query, parser: &dyn Parser) -> Result<Vec<String>, Fail> {
    let mut names: Vec<String> = Vec::new();
    match parsed_names(query, parser, &mut names) {
        Ok(()) | Err(Fail::Condition(_)) => {}
        Err(refused) => return Err(refused),
    }
    names.extend(query.group_by.iter().cloned());
    if let Some(per_entity) = &query.per_entity {
        names.extend(per_entity.by.iter().cloned());
    }
    names.extend(query.select.iter().flatten().cloned());
    names.extend(query.order.iter().flatten().map(|o| o.by.clone()));
    // `dict.fromkeys`, then the names declared for the query's signal (the last declaration of a
    // name is the one the query's dict keeps).
    let mut used: Vec<String> = Vec::new();
    for name in names {
        let declared = query
            .derived
            .iter()
            .rev()
            .find(|d| d.name == name)
            .is_some_and(|d| d.signal == query.signal);
        if declared && !used.contains(&name) {
            used.push(name);
        }
    }
    Ok(used)
}

/// The names [`used_names`] reads from parsed text, in its order, into `names`; `Err` at the first
/// text that fails, with what was read before it kept.
fn parsed_names(query: &Query, parser: &dyn Parser, names: &mut Vec<String>) -> Result<(), Fail> {
    if let Some(text) = query.filter_text() {
        let tree = call::filter(parser, text)?;
        names.extend(filter_keys(&tree).into_iter().map(str::to_string));
    }
    let per_entity = query.per_entity.as_ref().map(|p| p.aggregation.as_str());
    for text in [query.aggregation.as_deref(), per_entity]
        .into_iter()
        .flatten()
        .filter(|text| !text.is_empty())
    {
        let agg = call::aggregation(parser, text)?;
        names.extend(
            [agg.arg, agg.order_by]
                .into_iter()
                .flatten()
                .filter(|n| !n.is_empty()),
        );
    }
    if let Some(text) = query.having_text() {
        let tree = call::having(parser, text)?;
        // `derived._having_names`: the right operand of a comparison first, as the stack pops.
        for agg in having_aggregations(&tree, Operands::RightFirst) {
            names.extend(
                [&agg.arg, &agg.order_by]
                    .into_iter()
                    .flatten()
                    .filter(|n| !n.is_empty())
                    .cloned(),
            );
        }
    }
    Ok(())
}

/// `derived.TEMPLATE_CHARS`: a template's text is cut to this many characters.
pub const TEMPLATE_CHARS: i64 = 1024;

/// `derived.TEMPLATE_RULES[1]`: the masking rules, applied in order, each with its label.
const TEMPLATE_RULES_1: [(&str, &str); 3] = [
    (
        r"[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}",
        "<uuid>",
    ),
    (
        r"\b[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}\.[0-9]{1,3}(?::[0-9]{1,5})?\b",
        "<ip>",
    ),
    (r"\b[A-Za-z_]*[0-9][0-9A-Za-z_]*\b", "<*>"),
];

/// `derived.TEMPLATE_RULES[version]`.
pub fn template_rules(version: i64) -> Option<&'static [(&'static str, &'static str)]> {
    (version == 1).then_some(&TEMPLATE_RULES_1[..])
}

fn strings(items: impl IntoIterator<Item = String>) -> ParamValue {
    ParamValue::Array(items.into_iter().map(ParamValue::Str).collect())
}

/// `derived.derived_sql`: the String expression of `declared` over `text`, the SQL of its source
/// field's text.
pub fn derived_sql(
    declared: &Derived,
    text: &str,
    params: &Params,
) -> Result<String, ConditionError> {
    match &declared.kind {
        DerivedKind::Extract { pattern } => Ok(format!(
            "extract({text}, {})",
            params.add(ParamValue::Str(pattern.clone()), "String")
        )),
        DerivedKind::Map { values, default } => {
            let keys = params.add(
                strings(values.iter().map(|(k, _)| k.clone())),
                "Array(String)",
            );
            let mapped = params.add(
                strings(values.iter().map(|(_, v)| v.clone())),
                "Array(String)",
            );
            Ok(match default {
                None => format!("transform({text}, {keys}, {mapped})"),
                Some(d) => format!(
                    "transform({text}, {keys}, {mapped}, {})",
                    params.add(ParamValue::Str(d.clone()), "String")
                ),
            })
        }
        DerivedKind::Template { version } => {
            let rules = template_rules(*version).ok_or_else(|| {
                ConditionError::new(
                    format!("template version {version} has no masking rules"),
                    "use version 1",
                )
            })?;
            let mut masked = text.to_string();
            for (pattern, label) in rules {
                masked = format!(
                    "replaceRegexpAll({masked}, {}, {})",
                    params.add(ParamValue::Str((*pattern).to_string()), "String"),
                    params.add(ParamValue::Str((*label).to_string()), "String")
                );
            }
            Ok(format!("leftUTF8({masked}, {TEMPLATE_CHARS})"))
        }
    }
}

/// `derived._field_for`: how a derived field reads: text, a number where it holds one, present when
/// not empty.
fn field_for(sql: String) -> Field {
    Field {
        num_sql: format!("toFloat64OrNull({sql})"),
        present_sql: Some(format!("notEmpty({sql})")),
        kind: FieldKind::Attribute,
        unit: "1",
        sql,
    }
}

/// `derived._DerivedResolver` (`with_derived`): `base`, reading a query's derived fields too, each
/// over its source field read through `base`. Each resolver binds a field's parameters the first time
/// it resolves it, and keeps the field, as Python's does; a query without declarations reads `base`.
pub struct DerivedResolver<'a> {
    base: FieldResolver<'a>,
    declared: &'a [Derived],
    params: &'a Params,
    fields: RefCell<Vec<((Signal, String), Field)>>,
}

impl<'a> DerivedResolver<'a> {
    /// `with_derived(query, base, params)`, for the query's declarations.
    pub fn new(
        declared: &'a [Derived],
        base: FieldResolver<'a>,
        params: &'a Params,
    ) -> DerivedResolver<'a> {
        DerivedResolver {
            base,
            declared,
            params,
            fields: RefCell::new(Vec::new()),
        }
    }

    pub fn resolve(&self, signal: Signal, name: &str) -> Result<Field, ConditionError> {
        // `{d.name: d for d in derived}`: the names are unique (the document's model checks it).
        let Some(declared) = self.declared.iter().find(|d| d.name == name) else {
            return (self.base)(signal, name);
        };
        if declared.signal != signal {
            return (self.base)(signal, name);
        }
        let key = (signal, name.to_string());
        if let Some((_, field)) = self.fields.borrow().iter().find(|(k, _)| *k == key) {
            return Ok(field.clone());
        }
        let source = (self.base)(signal, &declared.field)?;
        if source.kind == FieldKind::Set {
            return Err(ConditionError::new(
                format!(
                    "{} reads {}, a set of Observation IDs",
                    declared.name, declared.field
                ),
                "derive it from a text field such as body or an attribute",
            ));
        }
        let mut text = source.sql.clone();
        let authored: Option<&[(&str, &str)]> = match source.kind {
            FieldKind::Kind => Some(&KIND_VALUES),
            FieldKind::Status => Some(&STATUS_VALUES),
            _ => None,
        };
        if let Some(authored) = authored {
            // kind and status read as authors write them (server, error), not as stored (Server, Error).
            let stored = self.params.add(
                strings(authored.iter().map(|(_, s)| (*s).to_string())),
                "Array(String)",
            );
            let shown = self.params.add(
                strings(authored.iter().map(|(a, _)| (*a).to_string())),
                "Array(String)",
            );
            text = format!("transform({text}, {stored}, {shown}, {text})");
        }
        let field = field_for(derived_sql(declared, &text, self.params)?);
        self.fields.borrow_mut().push((key, field.clone()));
        Ok(field)
    }
}

// --------------------------------------------------------------------------- extract patterns

/// `derived.MAX_PATTERN_CHARS`: the most characters an extract pattern may have.
pub const MAX_PATTERN_CHARS: usize = 256;
/// `derived.MAX_REPEAT`: RE2 refuses a counted repetition above 1,000.
const MAX_REPEAT: u128 = 1000;
/// `derived.MAX_PATTERN_SIZE`: the most items a pattern may expand to.
const MAX_PATTERN_SIZE: u128 = 1000;
/// `derived._FIX`.
const PATTERN_FIX: &str = "write a pattern with one capture group, e.g. code=(E[0-9]+)";

fn refuse(problem: impl Into<String>, fix: impl Into<String>) -> ConditionError {
    ConditionError::new(problem, fix)
}

/// `derived.check_pattern`: an extract pattern whose syntax is in a subset both RE2 and Python
/// accept, bounded, with exactly one capture group. Python scans the pattern ([`scan`]), then
/// compiles it with `re.ASCII` to count its groups and catch what the scan leaves to it
/// ([`python_error`] tells that compile's errors).
///
/// `Fail::Condition` is Python's refusal, in its words. Refused as unsupported: a pattern whose
/// repetitions expand past 2^128 items, over the size limit by more than this port counts (Python's
/// refusal prints the count).
pub fn check_pattern(pattern: &str) -> Result<(), Fail> {
    let p: Vec<char> = pattern.chars().collect();
    if p.is_empty() || p.len() > MAX_PATTERN_CHARS {
        return Err(refuse(
            format!(
                "a pattern is 1 to {MAX_PATTERN_CHARS} characters, not {}",
                p.len()
            ),
            "shorten the pattern",
        )
        .into());
    }
    if p.contains(&'\0') {
        // A lone surrogate, the check's other half, can't reach a Rust string.
        return Err(refuse(
            "the pattern holds a NUL character or text that isn't Unicode (a lone surrogate)",
            "write the character as \\xHH, or remove it",
        )
        .into());
    }
    let scanned = scan(&p)?;
    match scanned.size {
        Some(size) if size > MAX_PATTERN_SIZE => {
            return Err(refuse(
                format!(
                    "the pattern expands to {} items, over the limit of {}",
                    thousands(size),
                    thousands(MAX_PATTERN_SIZE)
                ),
                "use smaller counts in {n,m}, or fewer nested repetitions",
            )
            .into())
        }
        Some(_) => {}
        None => {
            return Err(Refusal::unsupported(
                "an extract pattern whose repetitions expand past 2^128 items (the hosted check \
                 prints how many)",
            )
            .into())
        }
    }
    if let Some(error) = python_error(&p) {
        return Err(refuse(
            format!("the pattern isn't a valid regular expression: {error}"),
            PATTERN_FIX,
        )
        .into());
    }
    if scanned.groups != 1 {
        return Err(refuse(
            format!(
                "extract returns one capture group's text, and the pattern has {}",
                scanned.groups
            ),
            "keep one ( ) around the part to return and write the others as (?: )",
        )
        .into());
    }
    Ok(())
}

/// `f"{n:,}"`.
fn thousands(n: u128) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// What [`scan`] reads of a pattern: the items it expands to (`None` past what a `u128` holds) and
/// its capture groups (`(...)` and `(?P<name>...)`), which Python's compile counts.
struct Scanned {
    size: Option<u128>,
    groups: usize,
}

/// One group (or the whole pattern) as `check_pattern` sizes it: the items of the alternatives
/// already closed, of the current one, and the current one's last item.
#[derive(Default)]
struct Frame {
    closed: u128,
    current: u128,
    last: u128,
}

/// Sums and products of sizes, saturating at `u128::MAX` and noting it: sizes only grow, so a
/// saturated size makes the whole pattern's past `u128::MAX` too.
struct Sizes {
    overflow: bool,
}

impl Sizes {
    fn add(&mut self, a: u128, b: u128) -> u128 {
        a.checked_add(b).unwrap_or_else(|| {
            self.overflow = true;
            u128::MAX
        })
    }

    fn mul(&mut self, a: u128, b: u128) -> u128 {
        a.checked_mul(b).unwrap_or_else(|| {
            self.overflow = true;
            u128::MAX
        })
    }
}

/// `re.match(r"\(\?P<[A-Za-z_][A-Za-z0-9_]*>", rest)`: the length of a named group's opening.
fn named_group(rest: &[char]) -> Option<usize> {
    let mut it = rest.iter();
    for want in ['(', '?', 'P', '<'] {
        if it.next() != Some(&want) {
            return None;
        }
    }
    let first = it.next()?;
    if !(first.is_ascii_alphabetic() || *first == '_') {
        return None;
    }
    let mut len = 5;
    for c in it {
        len += 1;
        if *c == '>' {
            return Some(len);
        }
        if !(c.is_ascii_alphanumeric() || *c == '_') {
            return None;
        }
    }
    None
}

/// `re.match(r"\(\?([a-zA-Z]*)(?:-([a-zA-Z]*))?[:)]", rest)`: the length of a flag group's opening,
/// its flags turned on, and those turned off when it has a `-`.
fn flag_group(rest: &[char]) -> Option<(usize, Vec<char>, Option<Vec<char>>)> {
    if rest.first() != Some(&'(') || rest.get(1) != Some(&'?') {
        return None;
    }
    let letters = |from: usize| -> Vec<char> {
        rest.iter()
            .skip(from)
            .take_while(|c| c.is_ascii_alphabetic())
            .copied()
            .collect()
    };
    let on = letters(2);
    let mut j = 2 + on.len();
    let mut off = None;
    if rest.get(j) == Some(&'-') {
        let letters_off = letters(j + 1);
        j += 1 + letters_off.len();
        off = Some(letters_off);
    }
    matches!(rest.get(j), Some(':' | ')')).then_some((j + 1, on, off))
}

/// `re.match(r"\{([0-9]+)(,([0-9]*))?\}", pattern, i)`: the count's text, its low and high digits
/// (`None` without a comma) and the index after it.
fn count_at(p: &[char], i: usize) -> Option<(String, String, Option<String>, usize)> {
    if p.get(i) != Some(&'{') {
        return None;
    }
    let digits = |from: usize| -> String {
        p.iter()
            .skip(from)
            .take_while(|c| c.is_ascii_digit())
            .collect()
    };
    let low = digits(i + 1);
    if low.is_empty() {
        return None;
    }
    let mut j = i + 1 + low.len();
    let mut high = None;
    if p.get(j) == Some(&',') {
        let h = digits(j + 1);
        j += 1 + h.len();
        high = Some(h);
    }
    if p.get(j) != Some(&'}') {
        return None;
    }
    let text: String = p.iter().skip(i).take(j + 1 - i).collect();
    Some((text, low, high, j + 1))
}

/// `derived._count`: a count's digits as a number; more than 5 digits is over the limit.
fn repeat_count(digits: &str) -> u128 {
    if digits.len() <= 5 {
        digits.parse().unwrap_or(MAX_REPEAT + 1)
    } else {
        MAX_REPEAT + 1
    }
}

/// `derived._escape`: checks the escape at `p[i]` (a backslash); the index after it.
fn escape(p: &[char], i: usize, in_class: bool) -> Result<usize, ConditionError> {
    let Some(&c) = p.get(i + 1) else {
        return Err(refuse(
            "the pattern ends with a lone backslash",
            "escape a backslash as \\\\",
        ));
    };
    // RE2 takes a backslash before punctuation only below code point 128 (`\☃` is its error).
    if (c.is_ascii() && !c.is_ascii_alphanumeric())
        || "dDwWsS".contains(c)
        || "nrtfv".contains(c)
        || ("bBA".contains(c) && !in_class)
    {
        return Ok(i + 2);
    }
    let hex = |k: usize| p.get(k).is_some_and(char::is_ascii_hexdigit);
    if c == 'x' && hex(i + 2) && hex(i + 3) {
        return Ok(i + 4);
    }
    if is_digit(c) {
        return Err(refuse(
            format!("\\{c} refers back to a group, which RE2 can't do"),
            "match the text again instead of referring back to it",
        ));
    }
    Err(refuse(
        format!("\\{c} isn't supported in a pattern"),
        "use \\d, \\w, \\s (and \\D, \\W, \\S), \\b, \\B, \\A, \\n, \\r, \\t, \\xHH, or a backslash \
         before punctuation",
    ))
}

/// The scan of `derived.check_pattern` (after its length and NUL checks), in its order: escapes,
/// character classes, groups, alternatives and repetitions, then whether every group closed.
fn scan(p: &[char]) -> Result<Scanned, ConditionError> {
    let mut frames: Vec<Frame> = vec![Frame::default()];
    let mut sizes = Sizes { overflow: false };
    let mut groups = 0usize;
    let mut quantified = false; // the last item already has a quantifier
    let mut i = 0usize;
    while let Some(&c) = p.get(i) {
        match c {
            '\\' => {
                i = escape(p, i, false)?;
                item(&mut frames, &mut sizes);
                quantified = false;
            }
            '[' => {
                let mut j = i + 1;
                if p.get(j) == Some(&'^') {
                    j += 1;
                }
                if p.get(j) == Some(&']') {
                    j += 1;
                }
                loop {
                    match p.get(j) {
                        None => {
                            return Err(refuse(
                                "a character class has no closing ]",
                                "close it with ], or escape a literal [ as \\[",
                            ))
                        }
                        Some(']') => break,
                        Some('\\') => j = escape(p, j, true)?,
                        Some('[') => {
                            return Err(refuse(
                                "a [ inside a character class reads differently in RE2 ([:alpha:] is a \
                                 class there)",
                                "escape it as \\[, or use \\w, \\d, \\s or a range such as [A-Za-z]",
                            ))
                        }
                        Some(_) => j += 1,
                    }
                }
                i = j + 1;
                item(&mut frames, &mut sizes);
                quantified = false;
            }
            '(' => {
                let rest = p.get(i..).unwrap_or_default();
                if rest.get(1) == Some(&'?') {
                    let flags = flag_group(rest).filter(|(_, on, off)| {
                        let off = off.as_deref().unwrap_or_default();
                        on.iter().chain(off).all(|f| "ims".contains(*f))
                            && !(on.is_empty() && off.is_empty())
                    });
                    if rest.get(2) == Some(&':') {
                        i += 3;
                    } else if let Some(len) = named_group(rest) {
                        i += len;
                        groups += 1;
                    } else if let Some((len, _, _)) = flags {
                        if rest.get(len - 1) == Some(&')') {
                            // (?i): flags for the rest, an empty item
                            i += len;
                            quantified = false;
                            continue;
                        }
                        i += len;
                    } else {
                        let starts = |prefix: &str| {
                            prefix
                                .chars()
                                .enumerate()
                                .all(|(k, c)| rest.get(k) == Some(&c))
                        };
                        let kind = if starts("(?=") || starts("(?!") {
                            "look-ahead".to_string()
                        } else if starts("(?<=") || starts("(?<!") {
                            "look-behind".to_string()
                        } else if starts("(?>") {
                            "an atomic group".to_string()
                        } else if starts("(?(") {
                            "a conditional".to_string()
                        } else if starts("(?#") {
                            "a comment".to_string()
                        } else if starts("(?P=") {
                            "a back-reference".to_string()
                        } else {
                            let opening: String = rest.iter().take(4).collect();
                            format!("the group {}", str_repr(&opening))
                        };
                        return Err(refuse(
                            format!(
                                "{kind} isn't supported: RE2 runs patterns in linear time and has none"
                            ),
                            "use (...) for the one capture group, (?:...) for other groups, and (?i) \
                             for case",
                        ));
                    }
                } else {
                    i += 1;
                    groups += 1;
                }
                frames.push(Frame::default());
                quantified = false;
            }
            ')' => {
                if frames.len() == 1 {
                    return Err(refuse(
                        "the pattern closes a group it never opened",
                        "remove the ), or escape it as \\)",
                    ));
                }
                let closed = frames.pop().unwrap_or_default();
                let size = sizes.add(closed.closed, closed.current);
                if let Some(frame) = frames.last_mut() {
                    frame.current = sizes.add(frame.current, size);
                    frame.last = size;
                }
                i += 1;
                quantified = false;
            }
            '|' => {
                if let Some(frame) = frames.last_mut() {
                    frame.closed = sizes.add(frame.closed, frame.current);
                    frame.current = 0;
                    frame.last = 0;
                }
                i += 1;
                quantified = false;
            }
            '*' | '+' | '?' | '{' => {
                let times = if c == '{' {
                    let Some((text, low, high, end)) = count_at(p, i) else {
                        return Err(refuse(
                            "a { that isn't a count {n}, {n,} or {n,m} reads differently in RE2",
                            "escape a literal { as \\{",
                        ));
                    };
                    let low_count = repeat_count(&low);
                    let high_count = high.as_deref().filter(|h| !h.is_empty()).map(repeat_count);
                    if low_count > MAX_REPEAT
                        || high_count.is_some_and(|h| h > MAX_REPEAT || h < low_count)
                    {
                        return Err(refuse(
                            format!(
                                "the count {text} is over RE2's limit of {MAX_REPEAT} or runs backwards"
                            ),
                            format!("use counts from 0 to {MAX_REPEAT}, the smaller first"),
                        ));
                    }
                    // {n,} is sized as n + 1 items, like the n copies and the loop RE2 compiles it to
                    let times = match (high_count, high.is_some()) {
                        (Some(h), _) => h,
                        (None, true) => low_count + 1,
                        (None, false) => low_count,
                    };
                    i = end;
                    times.max(1)
                } else {
                    i += 1;
                    1
                };
                let last = frames.last().map_or(0, |f| f.last);
                if quantified || last == 0 {
                    return Err(refuse(
                        format!("{c} repeats nothing, or repeats a repetition"),
                        "put it after one character, class or group",
                    ));
                }
                match p.get(i) {
                    Some('+') => {
                        return Err(refuse(
                            "a possessive repetition (*+, ++, ?+) isn't supported in RE2",
                            "drop the second +",
                        ))
                    }
                    Some('?') => i += 1, // lazy
                    _ => {}
                }
                if let Some(frame) = frames.last_mut() {
                    let copies = sizes.mul(frame.last, times - 1);
                    frame.current = sizes.add(frame.current, copies);
                    frame.last = sizes.mul(frame.last, times);
                }
                quantified = true;
            }
            _ => {
                item(&mut frames, &mut sizes);
                quantified = false;
                i += 1;
            }
        }
    }
    if frames.len() != 1 {
        return Err(refuse("a group is never closed", "close every ( with )"));
    }
    let outer = frames.pop().unwrap_or_default();
    let size = sizes.add(outer.closed, outer.current);
    Ok(Scanned {
        size: (!sizes.overflow).then_some(size),
        groups,
    })
}

/// One item of size 1 (a character, an escape or a class) in the current alternative.
fn item(frames: &mut [Frame], sizes: &mut Sizes) {
    if let Some(frame) = frames.last_mut() {
        frame.current = sizes.add(frame.current, 1);
        frame.last = 1;
    }
}

/// One alternative Python's parser is reading (`_parse`'s `subpattern`).
#[derive(Clone, Copy)]
struct Alternative {
    /// The outermost first alternative, which global flags (`(?i)`) may start.
    first: bool,
    /// Nothing read yet (global flags read nothing).
    empty: bool,
    /// Its last item is an anchor (`^`, `$`, `\A`, `\b`, `\B`), which nothing may repeat.
    anchor: bool,
}

const NEXT_ALTERNATIVE: Alternative = Alternative {
    first: false,
    empty: true,
    anchor: false,
};

fn read(alternatives: &mut [Alternative], anchor: bool) {
    if let Some(top) = alternatives.last_mut() {
        top.empty = false;
        top.anchor = anchor;
    }
}

/// `str(re.error(message, pattern, pos))`: its position, then its line and column when the pattern
/// has a newline.
fn re_error(p: &[char], message: &str, pos: usize) -> String {
    let mut text = format!("{message} at position {pos}");
    if p.contains(&'\n') {
        let before = p.get(..pos).unwrap_or(p);
        let line = before.iter().filter(|c| **c == '\n').count() + 1;
        let column = match before.iter().rposition(|c| *c == '\n') {
            Some(k) => pos - k,
            None => pos + 1,
        };
        text.push_str(&format!(" (line {line}, column {column})"));
    }
    text
}

/// One token of a character class as Python's parser reads it: its text (a character, or a
/// backslash and one), the index after it (past an escape's hex digits too), and the character it
/// stands for (`None` for a class such as `\d`).
struct ClassToken {
    text: String,
    end: usize,
    code: Option<u32>,
}

fn class_token(p: &[char], j: usize) -> Option<ClassToken> {
    let c = *p.get(j)?;
    if c != '\\' {
        return Some(ClassToken {
            text: c.to_string(),
            end: j + 1,
            code: Some(u32::from(c)),
        });
    }
    let e = *p.get(j + 1)?;
    let (end, code) = match e {
        'd' | 'D' | 'w' | 'W' | 's' | 'S' => (j + 2, None),
        'n' => (j + 2, Some(10)),
        'r' => (j + 2, Some(13)),
        't' => (j + 2, Some(9)),
        'f' => (j + 2, Some(12)),
        'v' => (j + 2, Some(11)),
        'x' => {
            let digits: String = p.iter().skip(j + 2).take(2).collect();
            (j + 4, u32::from_str_radix(&digits, 16).ok())
        }
        // A backslash before punctuation, a space or a control character reads as that character.
        other => (j + 2, Some(u32::from(other))),
    };
    Some(ClassToken {
        text: format!("\\{e}"),
        end,
        code,
    })
}

/// Python's parse of the character class at `p[i]` (a `[` the scan passed): the index after its
/// `]`, or the error a range raises (`bad character range`) and its position, which Python counts
/// back from the range's end by its tokens' lengths (so a `\xHH` end counts as 2 characters).
fn class_end(p: &[char], i: usize) -> Result<usize, (String, usize)> {
    let mut j = i + 1;
    if p.get(j) == Some(&'^') {
        j += 1;
    }
    let mut items = false; // a `]` closes the class once it holds an item
    while let Some(this) = class_token(p, j) {
        if this.text == "]" && items {
            return Ok(this.end);
        }
        j = this.end;
        if p.get(j) == Some(&'-') {
            let Some(that) = class_token(p, j + 1) else {
                break;
            };
            if that.text == "]" {
                return Ok(that.end);
            }
            j = that.end;
            if !matches!((this.code, that.code), (Some(lo), Some(hi)) if lo <= hi) {
                let back = this.text.chars().count() + 1 + that.text.chars().count();
                return Err((
                    format!("bad character range {}-{}", this.text, that.text),
                    j.saturating_sub(back),
                ));
            }
        }
        items = true;
    }
    Ok(j)
}

/// The first error `re.compile(pattern, re.ASCII)` raises for a pattern [`scan`] passed, as
/// `str()` writes it, or `None` when it compiles. What the scan passes leaves Python these errors,
/// in its reading order: a repetition of an anchor (`nothing to repeat`); global flags anywhere but
/// at the start (`(?i)` after an item, in a group or after a `|`); a flag group with `-` that ends
/// in `)` (`missing :`) or turns no flag off (`missing flag`), or turns one flag both on and off; a
/// character range between a class (`\d`) or backwards; and a group name used twice. Python's
/// recursion is never reached: the deepest pattern of 256 characters needs under 300 frames.
fn python_error(p: &[char]) -> Option<String> {
    let mut alternatives = vec![Alternative {
        first: true,
        empty: true,
        anchor: false,
    }];
    let mut names: Vec<(String, usize)> = Vec::new();
    let mut opened = 0usize; // capture groups opened so far: the next is opened + 1
    let mut i = 0usize;
    while let Some(&c) = p.get(i) {
        match c {
            '\\' => {
                let e = p.get(i + 1).copied();
                i += if e == Some('x') { 4 } else { 2 };
                read(&mut alternatives, matches!(e, Some('A' | 'b' | 'B')));
            }
            '[' => match class_end(p, i) {
                Ok(end) => {
                    i = end;
                    read(&mut alternatives, false);
                }
                Err((message, pos)) => return Some(re_error(p, &message, pos)),
            },
            '(' => {
                if p.get(i + 1) != Some(&'?') {
                    opened += 1;
                    i += 1;
                } else if p.get(i + 2) == Some(&':') {
                    i += 3;
                } else if p.get(i + 2) == Some(&'P') {
                    let name: String = p.iter().skip(i + 4).take_while(|c| **c != '>').collect();
                    opened += 1;
                    if let Some((_, was)) = names.iter().find(|(n, _)| *n == name) {
                        return Some(re_error(
                            p,
                            &format!(
                                "redefinition of group name {} as group {opened}; was group {was}",
                                str_repr(&name)
                            ),
                            i + 4,
                        ));
                    }
                    i += 5 + name.chars().count();
                    names.push((name, opened));
                } else {
                    let flag = |k: usize| p.get(k).is_some_and(char::is_ascii_alphabetic);
                    let mut j = i + 2;
                    let mut on: Vec<char> = Vec::new();
                    while flag(j) {
                        on.extend(p.get(j));
                        j += 1;
                    }
                    if p.get(j) == Some(&')') {
                        let starts = alternatives.last().is_some_and(|a| a.first && a.empty);
                        if !starts {
                            return Some(re_error(
                                p,
                                "global flags not at the start of the expression",
                                i,
                            ));
                        }
                        i = j + 1;
                        continue; // global flags read no item
                    }
                    let mut off: Vec<char> = Vec::new();
                    if p.get(j) == Some(&'-') {
                        j += 1;
                        if !flag(j) {
                            return Some(re_error(p, "missing flag", j));
                        }
                        while flag(j) {
                            off.extend(p.get(j));
                            j += 1;
                        }
                        if p.get(j) == Some(&')') {
                            return Some(re_error(p, "missing :", j));
                        }
                    }
                    if on.iter().any(|f| off.contains(f)) {
                        return Some(re_error(p, "bad inline flags: flag turned on and off", j));
                    }
                    i = j + 1;
                }
                alternatives.push(NEXT_ALTERNATIVE);
            }
            ')' => {
                alternatives.pop();
                read(&mut alternatives, false);
                i += 1;
            }
            '|' => {
                if let Some(top) = alternatives.last_mut() {
                    *top = NEXT_ALTERNATIVE;
                }
                i += 1;
            }
            '*' | '+' | '?' | '{' => {
                if alternatives.last().is_some_and(|a| a.empty || a.anchor) {
                    return Some(re_error(p, "nothing to repeat", i));
                }
                i = if c == '{' {
                    count_at(p, i).map_or(i + 1, |(_, _, _, end)| end)
                } else {
                    i + 1
                };
                if p.get(i) == Some(&'?') {
                    i += 1;
                }
                read(&mut alternatives, false);
            }
            '^' | '$' => {
                read(&mut alternatives, true);
                i += 1;
            }
            _ => {
                read(&mut alternatives, false);
                i += 1;
            }
        }
    }
    None
}
