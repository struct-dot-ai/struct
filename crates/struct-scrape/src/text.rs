//! Read a scrape body: the Prometheus text format (version 0.0.4) and OpenMetrics text (1.0).
//!
//! The whole body fails on the first line that can't be read, as Prometheus fails a scrape: half a
//! body is never stored as if it were all of it. Errors name the line, never its content.
//!
//! - **Which format.** The endpoint's `Content-Type` decides when it sent one (`openmetrics` in
//!   it means OpenMetrics). Without one the body does: an OpenMetrics body ends with `# EOF`, so
//!   only a body whose last non-blank line is `# EOF` is read as OpenMetrics.
//! - **Names and numbers.** A metric name is `[a-zA-Z_:][a-zA-Z0-9_:]*`, a label name
//!   `[a-zA-Z_][a-zA-Z0-9_]*`. A number is an ASCII decimal with an optional sign and exponent, or
//!   `Inf`, `Infinity` (signed or not) or `NaN`, in any case. In Prometheus text a finite number
//!   too large to hold (`1e999`) fails, as Prometheus's own parser refuses it. A Prometheus text
//!   timestamp is whole milliseconds; an OpenMetrics one is seconds, read exactly to the nanosecond.
//! - **Series.** One sample name with the same labels twice fails the body. A label with an empty
//!   value is no label, so `x{a=""}` and `x` are one series. Labels are kept sorted by name.
//! - **Families.** A `# TYPE` line comes before its family's samples and gives it one type. Two
//!   families that would store one metric name fail the body.
//! - **Prometheus text** declares `counter`, `gauge`, `histogram`, `summary` or `untyped`;
//!   `# HELP` and `# TYPE` are its only special comments. It is read as widely as Prometheus reads
//!   it: blanks and tabs between tokens, blanks in a label set and a trailing comma, a family in
//!   several groups, a later `# HELP` replacing an earlier one. Nothing may follow a timestamp.
//! - **OpenMetrics** is read by its own, narrower grammar: `counter`, `gauge`, `histogram`,
//!   `gaugehistogram`, `summary`, `info`, `stateset` or `unknown`; no comment but `# HELP`,
//!   `# TYPE`, `# UNIT` and `# EOF`; no empty line; one space between tokens; each family one
//!   group, its metadata once each and first; suffix and unit rules; exemplars only after a
//!   counter's `_total` or a histogram's `_bucket`, checked and then left out. A body without
//!   `# EOF`, or with anything after it, may have been cut short and is refused.
//!
//! Native histograms never appear: Prometheus sends them only in its protobuf format, which a
//! scrape does not ask for.

use std::collections::{HashMap, HashSet};
use std::fmt;

/// Sorted `(name, value)` pairs.
pub type Labels = Vec<(String, String)>;

const PROMETHEUS_TYPES: [&str; 5] = ["counter", "gauge", "histogram", "summary", "untyped"];
const OPENMETRICS_TYPES: [&str; 8] = [
    "counter",
    "gauge",
    "histogram",
    "gaugehistogram",
    "summary",
    "info",
    "stateset",
    "unknown",
];
/// The sample-name suffixes that belong to a declared family, by the family's type.
const SUFFIXES: [(&str, &[&str]); 5] = [
    ("histogram", &["_bucket", "_sum", "_count", "_created"]),
    ("gaugehistogram", &["_bucket", "_gsum", "_gcount"]),
    ("summary", &["_sum", "_count", "_created"]),
    ("counter", &["_total", "_created"]),
    ("info", &["_info"]),
];
const EXEMPLAR_MAX_CHARACTERS: usize = 128;
const COUNTING: [&str; 6] = ["_total", "_sum", "_count", "_bucket", "_gcount", "_gsum"];
const NOT_BELOW_ZERO: [&str; 5] = ["_total", "_sum", "_count", "_bucket", "_gcount"];
/// The latest moment a sample may be stamped: what fits OTLP's nanoseconds in 64 bits.
const MAX_TIMESTAMP_NS: i128 = i64::MAX as i128;

fn suffixes(kind: &str) -> &'static [&'static str] {
    SUFFIXES
        .iter()
        .find(|(name, _)| *name == kind)
        .map(|(_, suffixes)| *suffixes)
        .unwrap_or(&[])
}

/// A body that is not a readable scrape. The text names the line, never its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError(pub String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ParseError {}

fn at(line: usize, what: &str) -> ParseError {
    ParseError(format!("line {line}: {what}"))
}

/// One sample as read.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub name: String,
    pub labels: Labels,
    pub value: f64,
    /// Nanoseconds since the epoch, when the endpoint stamped the sample itself.
    pub timestamp_ns: Option<i64>,
    /// The body's line it was read from, for a message that must not quote it.
    pub line: usize,
}

/// One metric family: its declared type (`untyped` when none, or OpenMetrics `unknown`), help,
/// unit and samples.
#[derive(Debug, Clone, PartialEq)]
pub struct Family {
    pub name: String,
    pub kind: String,
    pub help: String,
    pub unit: String,
    pub samples: Vec<Sample>,
}

impl Family {
    fn new(name: &str) -> Family {
        Family {
            name: name.to_owned(),
            kind: "untyped".into(),
            help: String::new(),
            unit: String::new(),
            samples: Vec::new(),
        }
    }
}

fn is_label_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'a'..=b'z' | b'A'..=b'Z' | b'_'))
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_metric_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    matches!(bytes.next(), Some(b'a'..=b'z' | b'A'..=b'Z' | b'_' | b':'))
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b':')
}

/// The length of the metric name at the start of `text`.
fn metric_name_length(text: &str) -> usize {
    let bytes = text.as_bytes();
    match bytes.first() {
        Some(b'a'..=b'z' | b'A'..=b'Z' | b'_' | b':') => {}
        _ => return 0,
    }
    1 + bytes[1..]
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_' || **b == b':')
        .count()
}

fn is_unit(text: &str) -> bool {
    text.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b':')
}

fn all_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// `[+-]?(digits(.digits?)?|.digits)([eE][+-]?digits)?`, without the sign.
fn is_decimal(text: &str) -> bool {
    let (mantissa, exponent) = match text.find(['e', 'E']) {
        Some(at) => (&text[..at], Some(&text[at + 1..])),
        None => (text, None),
    };
    let mantissa_ok = match mantissa.split_once('.') {
        Some((whole, fraction)) => {
            (all_digits(whole) && (fraction.is_empty() || all_digits(fraction)))
                || (whole.is_empty() && all_digits(fraction))
        }
        None => all_digits(mantissa),
    };
    let exponent_ok = match exponent {
        None => true,
        Some(exponent) => all_digits(exponent.strip_prefix(['+', '-']).unwrap_or(exponent)),
    };
    mantissa_ok && exponent_ok
}

fn unsigned(token: &str) -> &str {
    token.strip_prefix(['+', '-']).unwrap_or(token)
}

/// Whether `token` is a number of the exposition formats.
fn is_number(token: &str) -> bool {
    if token.eq_ignore_ascii_case("nan") {
        return true;
    }
    let rest = unsigned(token);
    rest.eq_ignore_ascii_case("inf") || rest.eq_ignore_ascii_case("infinity") || is_decimal(rest)
}

/// `token` as a number of the exposition formats, or `None` when it is not one.
pub fn parse_number(token: &str) -> Option<f64> {
    if !is_number(token) {
        return None;
    }
    let negative = token.starts_with('-');
    let rest = unsigned(token);
    if token.eq_ignore_ascii_case("nan") {
        return Some(f64::NAN);
    }
    if rest.eq_ignore_ascii_case("inf") || rest.eq_ignore_ascii_case("infinity") {
        return Some(if negative {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    let parsed: f64 = rest.parse().ok()?;
    Some(if negative { -parsed } else { parsed })
}

fn value(token: &str, line: usize, openmetrics: bool) -> Result<f64, ParseError> {
    let Some(value) = parse_number(token) else {
        return Err(at(line, "value is not a number"));
    };
    let named_infinity = {
        let rest = unsigned(token);
        rest.eq_ignore_ascii_case("inf") || rest.eq_ignore_ascii_case("infinity")
    };
    if !openmetrics && value.is_infinite() && !named_infinity {
        return Err(at(line, "value is out of range"));
    }
    Ok(value)
}

/// `digits × 10^shift`, truncated toward zero, or `None` past `limit`.
fn scaled(digits: &str, shift: i64, limit: i128) -> Option<i128> {
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return Some(0);
    }
    let kept = if shift >= 0 {
        digits.len()
    } else {
        let dropped = usize::try_from(-shift).unwrap_or(usize::MAX);
        if dropped >= digits.len() {
            return Some(0);
        }
        digits.len() - dropped
    };
    let mut number: i128 = 0;
    for b in digits[..kept].bytes() {
        number = number.checked_mul(10)?.checked_add(i128::from(b - b'0'))?;
        if number > limit {
            return None;
        }
    }
    if shift > 0 {
        for _ in 0..shift {
            number = number.checked_mul(10)?;
            if number > limit {
                return None;
            }
        }
    }
    Some(number)
}

fn timestamp_ns(token: &str, line: usize, openmetrics: bool) -> Result<i64, ParseError> {
    let out_of_range = || at(line, "timestamp is out of range");
    let nanoseconds: i128 = if openmetrics {
        let rest = unsigned(token);
        if !is_decimal(rest) {
            return Err(at(line, "timestamp is not a number"));
        }
        let (mantissa, exponent) = match rest.find(['e', 'E']) {
            Some(at) => (&rest[..at], &rest[at + 1..]),
            None => (rest, "0"),
        };
        let exponent: i64 = match exponent.parse::<i64>() {
            Ok(exponent) => exponent,
            Err(_) => {
                // An exponent too long for 64 bits: far past any timestamp, or zero.
                if exponent.starts_with('-') || mantissa.bytes().all(|b| b == b'0' || b == b'.') {
                    0
                } else {
                    return Err(out_of_range());
                }
            }
        };
        let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
        let digits = format!("{whole}{fraction}");
        let shift = exponent
            .saturating_sub(fraction.len() as i64)
            .saturating_add(9);
        let magnitude = scaled(&digits, shift, MAX_TIMESTAMP_NS + 1).ok_or_else(out_of_range)?;
        if token.starts_with('-') {
            -magnitude
        } else {
            magnitude
        }
    } else {
        let rest = unsigned(token);
        if !all_digits(rest) {
            return Err(at(line, "timestamp is not a whole number of milliseconds"));
        }
        let magnitude = scaled(rest, 6, MAX_TIMESTAMP_NS + 1).ok_or_else(out_of_range)?;
        if token.starts_with('-') {
            -magnitude
        } else {
            magnitude
        }
    };
    if !(0..=MAX_TIMESTAMP_NS).contains(&nanoseconds) {
        return Err(out_of_range());
    }
    Ok(nanoseconds as i64)
}

/// `text` with its escapes read. `strict` (an OpenMetrics label value): an escape other than
/// `\\`, `\"` and `\n` fails the line, where Prometheus text keeps it as written.
fn unescape(text: &str, line: usize, strict: bool) -> Result<String, ParseError> {
    if !text.contains('\\') {
        return Ok(text.to_owned());
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            None => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('\\') => out.push('\\'),
            Some('"') => out.push('"'),
            Some(other) => {
                if strict {
                    return Err(at(
                        line,
                        "a label value escapes a character OpenMetrics does not escape",
                    ));
                }
                out.push('\\');
                out.push(other);
            }
        }
    }
    Ok(out)
}

/// Read `{name="value",...}` from `line[start]` (the brace): the labels, sorted by name, and the
/// index after `}`. A label with an empty value is left out. A label given twice, a missing comma
/// or a name that is not a label name fails the line. In Prometheus text blanks may stand around
/// each part and a comma may end the set; in OpenMetrics neither may.
fn labels(
    line: &str,
    start: usize,
    number: usize,
    openmetrics: bool,
) -> Result<(Labels, usize), ParseError> {
    let bytes = line.as_bytes();
    let length = bytes.len();
    let blanks = |mut position: usize| {
        while !openmetrics && position < length && matches!(bytes[position], b' ' | b'\t') {
            position += 1;
        }
        position
    };
    let malformed = || at(number, "malformed label");
    let mut found: Labels = Vec::new();
    let mut named: HashSet<String> = HashSet::new();
    let mut index = blanks(start + 1);
    let mut first = true;
    let finish = |mut found: Labels, after: usize| {
        found.sort();
        Ok((found, after))
    };
    loop {
        if index >= length {
            return Err(at(number, "unclosed label set"));
        }
        if bytes[index] == b'}' && (first || !openmetrics) {
            return finish(found, index + 1);
        }
        let Some(equals) = line[index..].find('=').map(|offset| index + offset) else {
            return Err(malformed());
        };
        let name = if openmetrics {
            &line[index..equals]
        } else {
            line[index..equals].trim_matches([' ', '\t'])
        };
        let opening = blanks(equals + 1);
        if !is_label_name(name) || opening >= length || bytes[opening] != b'"' {
            return Err(malformed());
        }
        let mut end = opening + 1;
        while end < length && bytes[end] != b'"' {
            end += if bytes[end] == b'\\' { 2 } else { 1 };
        }
        if end >= length {
            return Err(malformed());
        }
        if !named.insert(name.to_owned()) {
            return Err(at(number, "a label is given twice"));
        }
        let text = unescape(&line[opening + 1..end], number, openmetrics)?;
        if !text.is_empty() {
            found.push((name.to_owned(), text));
        }
        index = blanks(end + 1);
        first = false;
        if index < length && bytes[index] == b',' {
            index = blanks(index + 1);
        } else if index < length && bytes[index] == b'}' {
            return finish(found, index + 1);
        } else {
            return Err(malformed());
        }
    }
}

fn last_line(text: &str) -> &str {
    text.split('\n')
        .rev()
        .map(|raw| raw.trim_matches([' ', '\t']))
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

fn is_eof_line(line: &str) -> bool {
    line.strip_prefix("# EOF")
        .is_some_and(|rest| rest.bytes().all(|b| b == b' ' || b == b'\t'))
}

/// Whether a body is OpenMetrics text rather than Prometheus text: by the endpoint's
/// `Content-Type` when it sent one, else by a last line of `# EOF`.
pub fn is_openmetrics(text: &str, content_type: &str) -> bool {
    if !content_type.trim().is_empty() {
        return content_type.to_ascii_lowercase().contains("openmetrics");
    }
    is_eof_line(last_line(text))
}

fn split_blanks(text: &str) -> Vec<&str> {
    text.split([' ', '\t'])
        .filter(|part| !part.is_empty())
        .collect()
}

fn check_exemplar(text: &str, number: usize) -> Result<(), ParseError> {
    if !text.starts_with('{') {
        return Err(at(number, "malformed exemplar"));
    }
    let (found, after) = labels(text, 0, number, true)?;
    let characters: usize = found
        .iter()
        .map(|(name, value)| name.chars().count() + value.chars().count())
        .sum();
    if characters > EXEMPLAR_MAX_CHARACTERS {
        return Err(at(
            number,
            &format!("an exemplar's labels are longer than {EXEMPLAR_MAX_CHARACTERS} characters"),
        ));
    }
    let tokens: Vec<&str> = text[after..].split(' ').collect();
    if !tokens[0].is_empty()
        || !(2..=3).contains(&tokens.len())
        || tokens[1..].iter().any(|token| token.is_empty())
    {
        return Err(at(number, "malformed exemplar"));
    }
    value(tokens[1], number, true)?;
    if tokens.len() == 3 {
        timestamp_ns(tokens[2], number, true)?;
    }
    Ok(())
}

type SampleLine<'a> = (String, Labels, Vec<&'a str>, Option<&'a str>);

/// A Prometheus text sample line's name, labels and value tokens, read as Prometheus reads them.
fn prometheus_sample(line: &str, number: usize) -> Result<SampleLine<'_>, ParseError> {
    let brace = line.find('{');
    let space = line.find([' ', '\t']);
    let (name, found, rest) = match (brace, space) {
        (Some(brace), space) if space.is_none_or(|space| brace < space) => {
            let (found, after) = labels(line, brace, number, false)?;
            (&line[..brace], found, &line[after..])
        }
        (_, Some(space)) => (&line[..space], Vec::new(), &line[space..]),
        _ => return Err(at(number, "sample has no value")),
    };
    if rest.contains('#') {
        return Err(at(number, "malformed sample"));
    }
    let tokens = split_blanks(rest);
    if tokens.is_empty() || tokens.len() > 2 {
        return Err(at(number, "malformed sample"));
    }
    Ok((name.to_owned(), found, tokens, None))
}

/// An OpenMetrics sample line: `name[{labels}] value [timestamp] [# exemplar]`, one space
/// between each part.
fn openmetrics_sample(line: &str, number: usize) -> Result<SampleLine<'_>, ParseError> {
    let length = metric_name_length(line);
    if length == 0 {
        return Err(at(number, "malformed metric name"));
    }
    let name = &line[..length];
    let mut index = length;
    let mut found = Vec::new();
    if line.as_bytes().get(index) == Some(&b'{') {
        let (read, after) = labels(line, index, number, true)?;
        found = read;
        index = after;
    }
    let rest = &line[index..];
    let (value_part, exemplar) = match rest.find(" # ") {
        Some(at) => (&rest[..at], Some(&rest[at + 3..])),
        None => (rest, None),
    };
    if value_part.contains('#') {
        return Err(at(number, "malformed exemplar"));
    }
    let tokens: Vec<&str> = value_part.split(' ').collect();
    if !tokens[0].is_empty()
        || !(2..=3).contains(&tokens.len())
        || tokens[1..].iter().any(|token| token.is_empty())
    {
        return Err(at(number, "malformed sample"));
    }
    Ok((name.to_owned(), found, tokens[1..].to_vec(), exemplar))
}

/// One body's families, read line by line under one format's rules.
struct Reader {
    max_samples: usize,
    openmetrics: bool,
    families: Vec<Family>,
    index: HashMap<String, usize>,
    declared: HashSet<String>,
    series: HashMap<(String, Labels), usize>,
    count: usize,
    ended: usize,
    current: Option<String>,
    over: HashSet<String>,
    metadata: HashMap<String, HashSet<&'static str>>,
    unit_lines: HashMap<String, usize>,
    reserved: HashMap<String, String>,
    groups: HashMap<String, (Option<Labels>, HashSet<Labels>)>,
}

impl Reader {
    fn new(max_samples: usize, openmetrics: bool) -> Reader {
        Reader {
            max_samples,
            openmetrics,
            families: Vec::new(),
            index: HashMap::new(),
            declared: HashSet::new(),
            series: HashMap::new(),
            count: 0,
            ended: 0,
            current: None,
            over: HashSet::new(),
            metadata: HashMap::new(),
            unit_lines: HashMap::new(),
            reserved: HashMap::new(),
            groups: HashMap::new(),
        }
    }

    fn get(&self, name: &str) -> Option<&Family> {
        self.index.get(name).map(|at| &self.families[*at])
    }

    fn reserve(&mut self, family: &str, names: &[String], line: usize) -> Result<(), ParseError> {
        for name in names {
            let holder = self
                .reserved
                .entry(name.clone())
                .or_insert_with(|| family.to_owned());
            if holder != family {
                return Err(at(
                    line,
                    "two metric families that take the same metric name",
                ));
            }
        }
        Ok(())
    }

    /// The family named `name`, made when it is new.
    fn family(&mut self, name: &str, line: usize) -> Result<usize, ParseError> {
        if let Some(at) = self.index.get(name) {
            return Ok(*at);
        }
        self.families.push(Family::new(name));
        let at = self.families.len() - 1;
        self.index.insert(name.to_owned(), at);
        if self.openmetrics {
            self.reserve(name, &[name.to_owned()], line)?;
        }
        Ok(at)
    }

    /// The family a sample belongs to: its own name's, else a declared family it is a suffix of.
    fn owner(&mut self, sample: &str, line: usize) -> Result<usize, ParseError> {
        if let Some(at) = self.index.get(sample) {
            return Ok(*at);
        }
        for (kind, suffixes) in SUFFIXES {
            for suffix in suffixes {
                if let Some(base) = sample.strip_suffix(suffix) {
                    if let Some(at) = self.index.get(base) {
                        if self.families[*at].kind == kind {
                            return Ok(*at);
                        }
                    }
                }
            }
        }
        self.family(sample, line)
    }

    /// OpenMetrics: a line of another family ends the one being read, for good.
    fn enter(&mut self, at: usize, line: usize) -> Result<(), ParseError> {
        let name = self.families[at].name.clone();
        if !self.openmetrics || self.current.as_deref() == Some(name.as_str()) {
            return Ok(());
        }
        if let Some(current) = self.current.take() {
            self.close(&current)?;
        }
        if self.over.contains(&name) {
            return Err(at_line(
                line,
                "a metric family given in two parts, which OpenMetrics does not allow",
            ));
        }
        self.current = Some(name);
        Ok(())
    }

    /// OpenMetrics: check a family's unit once all its metadata is known.
    fn close(&mut self, name: &str) -> Result<(), ParseError> {
        self.over.insert(name.to_owned());
        let Some(found) = self.get(name) else {
            return Ok(());
        };
        if found.unit.is_empty() {
            return Ok(());
        }
        let line = self.unit_lines.get(name).copied().unwrap_or(0);
        if !name.ends_with(&format!("_{}", found.unit)) {
            return Err(at(line, "a unit that is not the end of its family's name"));
        }
        if found.kind == "info" || found.kind == "stateset" {
            return Err(at(
                line,
                "a unit on an info or stateset family, which OpenMetrics does not allow",
            ));
        }
        Ok(())
    }

    fn line(&mut self, number: usize, raw: &str, last: bool) -> Result<(), ParseError> {
        let line = if self.openmetrics {
            raw
        } else {
            raw.trim_matches([' ', '\t'])
        };
        if line.is_empty() {
            // Prometheus text ignores an empty line. OpenMetrics has none: only the newline that
            // ends the body may leave an empty last one.
            if self.openmetrics && !(last && raw.is_empty()) {
                return Err(at(
                    number,
                    "an empty line, which OpenMetrics does not allow",
                ));
            }
            return Ok(());
        }
        if self.ended != 0 {
            return Err(at(number, "data after # EOF"));
        }
        if line.starts_with('#') {
            self.comment(number, line)
        } else {
            self.sample(number, line)
        }
    }

    fn comment(&mut self, number: usize, line: &str) -> Result<(), ParseError> {
        let (keyword, name, rest): (&'static str, &str, &str);
        if self.openmetrics {
            if line == "# EOF" {
                self.ended = number;
                return Ok(());
            }
            let parsed = ["HELP", "TYPE", "UNIT"].into_iter().find_map(|word| {
                let body = line
                    .strip_prefix("# ")?
                    .strip_prefix(word)?
                    .strip_prefix(' ')?;
                let (name, rest) = body.split_once(' ')?;
                (!name.is_empty()).then_some((word, name, rest))
            });
            match parsed {
                Some(found) => (keyword, name, rest) = found,
                None => {
                    if ["# HELP", "# TYPE", "# UNIT", "# EOF"]
                        .iter()
                        .any(|prefix| line.starts_with(prefix))
                    {
                        return Err(at(number, "malformed metadata"));
                    }
                    return Err(at(number, "a comment, which OpenMetrics does not allow"));
                }
            }
        } else {
            // Split on runs of blanks at most three times, as Prometheus reads metadata.
            let mut parts: Vec<&str> = Vec::with_capacity(4);
            let mut remaining = line;
            while parts.len() < 3 {
                match remaining.find([' ', '\t']) {
                    Some(at) => {
                        parts.push(&remaining[..at]);
                        remaining = remaining[at..].trim_start_matches([' ', '\t']);
                    }
                    None => {
                        parts.push(remaining);
                        remaining = "";
                        break;
                    }
                }
            }
            let has_rest = parts.len() == 3 && !remaining.is_empty();
            let word = match parts.get(1) {
                Some(&"HELP") => "HELP",
                Some(&"TYPE") => "TYPE",
                _ => return Ok(()),
            };
            if parts.len() < 3 || parts[0] != "#" {
                return Ok(());
            }
            keyword = word;
            name = parts[2];
            rest = if has_rest { remaining } else { "" };
        }
        if !is_metric_name(name) {
            return Err(at(number, "malformed metric name"));
        }
        let at_family = self.family(name, number)?;
        self.enter(at_family, number)?;
        let family_name = self.families[at_family].name.clone();
        if self.openmetrics {
            if !self.families[at_family].samples.is_empty() {
                return Err(at(
                    number,
                    "a metric family's metadata given after its samples",
                ));
            }
            let seen = self.metadata.entry(family_name.clone()).or_default();
            if !seen.insert(keyword) {
                return Err(at(
                    number,
                    &format!(
                        "a metric family's {keyword} given twice, which OpenMetrics does not allow"
                    ),
                ));
            }
        }
        match keyword {
            "HELP" => self.families[at_family].help = unescape(rest, number, false)?,
            "UNIT" => {
                if !is_unit(rest) {
                    return Err(at(number, "malformed unit"));
                }
                self.families[at_family].unit = rest.to_owned();
                self.unit_lines.insert(family_name, number);
            }
            _ => {
                let types: &[&str] = if self.openmetrics {
                    &OPENMETRICS_TYPES
                } else {
                    &PROMETHEUS_TYPES
                };
                if !types.contains(&rest) {
                    return Err(at(number, "unknown metric type"));
                }
                let kind = if rest == "unknown" { "untyped" } else { rest };
                if self.declared.contains(&family_name) && self.families[at_family].kind != kind {
                    return Err(at(number, "a metric family given two types"));
                }
                let suffixed_samples = suffixes(kind).iter().any(|suffix| {
                    self.get(&format!("{family_name}{suffix}"))
                        .is_some_and(|found| !found.samples.is_empty())
                });
                if !self.families[at_family].samples.is_empty() || suffixed_samples {
                    return Err(at(number, "a metric type given after its samples"));
                }
                self.families[at_family].kind = kind.to_owned();
                self.declared.insert(family_name.clone());
                if self.openmetrics {
                    let names: Vec<String> = suffixes(kind)
                        .iter()
                        .map(|suffix| format!("{family_name}{suffix}"))
                        .collect();
                    self.reserve(&family_name, &names, number)?;
                }
            }
        }
        Ok(())
    }

    fn sample(&mut self, number: usize, line: &str) -> Result<(), ParseError> {
        let (name, found, tokens, exemplar) = if self.openmetrics {
            openmetrics_sample(line, number)?
        } else {
            prometheus_sample(line, number)?
        };
        if !is_metric_name(&name) {
            return Err(at(number, "malformed metric name"));
        }
        let key = (name.clone(), found.clone());
        if let Some(first) = self.series.get(&key) {
            return Err(at(
                number,
                &format!("a series given twice, first on line {first}"),
            ));
        }
        self.series.insert(key, number);
        self.count += 1;
        if self.count > self.max_samples {
            return Err(ParseError(format!(
                "more than {} samples",
                self.max_samples
            )));
        }
        let at_family = self.owner(&name, number)?;
        self.enter(at_family, number)?;
        let read = value(tokens[0], number, self.openmetrics)?;
        if self.openmetrics {
            self.openmetrics_rules(at_family, &name, &found, read, number)?;
        }
        if let Some(exemplar) = exemplar {
            let family = &self.families[at_family];
            let allowed: &[&str] = match family.kind.as_str() {
                "counter" => &["_total"],
                "histogram" | "gaugehistogram" => &["_bucket"],
                _ => &[],
            };
            if !allowed
                .iter()
                .any(|suffix| name == format!("{}{suffix}", family.name))
            {
                return Err(at(number, "an exemplar on a sample that can't have one"));
            }
            check_exemplar(exemplar, number)?;
        }
        let stamp = match tokens.get(1) {
            Some(token) => Some(timestamp_ns(token, number, self.openmetrics)?),
            None => None,
        };
        self.families[at_family].samples.push(Sample {
            name,
            labels: found,
            value: read,
            timestamp_ns: stamp,
            line: number,
        });
        Ok(())
    }

    fn openmetrics_rules(
        &mut self,
        at_family: usize,
        name: &str,
        found: &Labels,
        value: f64,
        number: usize,
    ) -> Result<(), ParseError> {
        let family = &self.families[at_family];
        let kind = family.kind.clone();
        let family_name = family.name.clone();
        if matches!(kind.as_str(), "counter" | "info" | "gaugehistogram") && name == family_name {
            return Err(at(
                number,
                &format!("an OpenMetrics {kind} sample without its suffix"),
            ));
        }
        if kind == "stateset" && !found.iter().any(|(label, _)| *label == family_name) {
            return Err(at(number, "a stateset sample without its state label"));
        }
        let suffix = name.get(family_name.len()..).unwrap_or("");
        if COUNTING.contains(&suffix) && value.is_nan() {
            return Err(at(
                number,
                "a total, count, sum or bucket that is not a number",
            ));
        }
        if NOT_BELOW_ZERO.contains(&suffix) && value < 0.0 {
            return Err(at(number, "a total, count, sum or bucket below zero"));
        }
        if kind == "summary" && name == family_name && value < 0.0 {
            return Err(at(number, "a summary quantile below zero"));
        }
        if kind == "info" {
            return Ok(());
        }
        let mut apart: Option<&str> = None;
        if name == family_name {
            apart = match kind.as_str() {
                "summary" => Some("quantile"),
                "stateset" => Some(family_name.as_str()),
                _ => None,
            };
        }
        if matches!(kind.as_str(), "histogram" | "gaugehistogram")
            && name == format!("{family_name}_bucket")
        {
            apart = Some("le");
        }
        let group: Labels = found
            .iter()
            .filter(|(label, _)| Some(label.as_str()) != apart)
            .cloned()
            .collect();
        let entry = self
            .groups
            .entry(family_name)
            .or_insert_with(|| (None, HashSet::new()));
        if let Some(current) = &entry.0 {
            if *current != group && entry.1.contains(&group) {
                return Err(at(
                    number,
                    "a metric's samples given in two parts, which OpenMetrics does not allow",
                ));
            }
        }
        entry.1.insert(group.clone());
        entry.0 = Some(group);
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<Family>, ParseError> {
        if self.openmetrics {
            if let Some(current) = self.current.take() {
                self.close(&current)?;
            }
            if self.ended == 0 {
                return Err(ParseError(
                    "the OpenMetrics answer does not end with # EOF, so it may be cut short".into(),
                ));
            }
        } else {
            self.one_name_one_family()?;
        }
        Ok(self
            .families
            .into_iter()
            .filter(|family| !family.samples.is_empty())
            .collect())
    }

    /// Prometheus text: two families that would store one metric name fail the body.
    fn one_name_one_family(&self) -> Result<(), ParseError> {
        let mut stored: HashMap<&str, &str> = HashMap::new();
        for family in &self.families {
            let names: Vec<&str> = if family.kind == "histogram" || family.kind == "summary" {
                if family.samples.is_empty() {
                    Vec::new()
                } else {
                    vec![family.name.as_str()]
                }
            } else {
                let created = format!("{}_created", family.name);
                let mut names: Vec<&str> = family
                    .samples
                    .iter()
                    .filter(|sample| !(family.kind == "counter" && sample.name == created))
                    .map(|sample| sample.name.as_str())
                    .collect();
                names.sort_unstable();
                names.dedup();
                names
            };
            for name in names {
                let holder = stored.entry(name).or_insert(family.name.as_str());
                if *holder != family.name {
                    let line = family
                        .samples
                        .iter()
                        .map(|sample| sample.line)
                        .min()
                        .unwrap_or(0);
                    return Err(at(
                        line,
                        "two metric families that would store the same metric name",
                    ));
                }
            }
        }
        Ok(())
    }
}

fn at_line(line: usize, what: &str) -> ParseError {
    at(line, what)
}

/// The metric families of a scrape body, in the order they first appear. `content_type` is the
/// header the endpoint sent it under (`""` when none).
pub fn parse(
    text: &str,
    max_samples: usize,
    content_type: &str,
) -> Result<Vec<Family>, ParseError> {
    let mut reader = Reader::new(max_samples, is_openmetrics(text, content_type));
    let lines: Vec<&str> = text.split('\n').collect();
    let total = lines.len();
    for (index, raw) in lines.into_iter().enumerate() {
        reader.line(index + 1, raw, index + 1 == total)?;
    }
    reader.finish()
}
