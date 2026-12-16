//! A monitor's `presentation` sentences written out with live values.
//!
//! Whoever writes a monitor says what its alert means in a `presentation` block: a `headline` with
//! `{slots}` for live values, one per `all`/`any` leaf (`headlines`), a `resolvedHeadline`, a
//! `detail` and a `note`. A slot is `{<name>}`, a query's, trace operator's or formula's value for
//! the group; `{value}`, the compared value; or `{group.<key>}`, the group's value for a `groupBy`
//! key. `{{` and `}}` write literal braces.
//!
//! This module writes those sentences: [`fill_headline`], and the two lints a preview gives
//! ([`find_redundant_units`], [`has_live_value_slot`]). The checks a stored document is decoded with
//! (`check_presentation`, `parse_slots`, `escape_literal`, `headline_for`, `valid_link_url` and the
//! length limits) are Struct QL's, in [`struct_ql::presentation`], which reads slots with the same
//! [`tokens`].
//!
//! A unit an author writes right after a slot that already ends in it is dropped (`{value}%` reads
//! `14.4%`, not `14.4%%`). Which words count as such a unit follows Python's patterns, with their
//! `re.IGNORECASE` rules: a pattern's `i` also matches `İ` and `ı`, its `s` matches `ſ`, its `k` the
//! Kelvin sign and its `µ` the Greek `μ` and `Μ`; `\s` is [`py::is_space`] and a word's end is where
//! [`py::is_word`] stops.

use std::collections::BTreeMap;

use struct_ql::presentation::{parse_slots, tokens, Token, GROUP_PREFIX, VALUE_SLOT};

use crate::py;

/// `_TIME_SUFFIXES`: a formatted time ends in one of these ([`crate::format::with_unit`]'s units).
const TIME_SUFFIXES: [&str; 6] = [" ns", " \u{b5}s", " ms", " s", " min", " h"];
/// `_BYTE_SUFFIXES`: a formatted size ends in one of these.
const BYTE_SUFFIXES: [&str; 4] = [" B", " KB", " MB", " GB"];
/// `_RATE_SUFFIXES`: a formatted rate ends in one of these.
const RATE_SUFFIXES: [&str; 2] = ["/s", "/min"];

/// `_TRAILING_TIME`'s words, in the pattern's order: `?` makes the letter before it optional.
const TIME_WORDS: [&str; 16] = [
    "nanoseconds?",
    "ns",
    "microseconds?",
    "us",
    "\u{b5}s",
    "milliseconds?",
    "ms",
    "seconds?",
    "secs?",
    "s",
    "minutes?",
    "mins?",
    "min",
    "hours?",
    "hrs?",
    "h",
];
/// `_TRAILING_BYTES`'s words.
const BYTE_WORDS: [&str; 8] = ["bytes?", "kb", "mb", "gb", "kib", "mib", "gib", "b"];
/// `_TRAILING_RATE`'s words: a space stands for `\s+`.
const RATE_WORDS: [&str; 4] = ["/s", "per second", "/min", "per minute"];

/// Writes a slot's number with its unit, given the slot's name (`"value"` for the compared value);
/// `None` where Python's formatter raises.
pub type FormatValue<'f> = &'f dyn Fn(&str, f64) -> Option<String>;
/// A slot's unit, given the slot's name (`"value"` for the compared value); `None` when it has none.
pub type UnitOf<'f> = &'f dyn Fn(&str) -> Option<String>;
/// Writes a number without a unit; `None` where Python's formatter raises.
pub type FormatRaw<'f> = &'f dyn Fn(f64) -> Option<String>;

/// `presentation.fill_headline`: `template` with every slot written out.
///
/// - `values` holds each query's, trace operator's and formula's value for the group (`None`: it
///   has none this time), `value` the compared value and `labels` the group's key values.
/// - `format_value(name, number)` writes a number with its unit: `name` is the slot's name, or
///   `"value"` for the compared value. The alert words pass [`crate::format::with_unit`] with the
///   slot's unit.
/// - `unit_of(name)` is a slot's unit, and `format_raw(number)` writes a number without one (the
///   alert words pass [`crate::format::number`]). A slot whose unit is `1`, a ratio written as a
///   percentage, followed by `x` or `×` is written with `format_raw`, so a multiplier reads `1.5x`
///   and not `150%x`. Either may be left out.
/// - A unit the template writes right after a number already written with it is dropped:
///   `{value}%` writes `14.4%`, `{Age} seconds` writes `16.2 h`, `{value} per second` writes
///   `3.5/s`. A `$` right before a number written in dollars is dropped too: `${value}` writes
///   `$41.20`.
///
/// Returns `Some(None)` when a slot has no value this time (a brace that opens or closes no slot,
/// a name nothing fills, a group key with no value or an empty one), so the card falls back to its
/// rules; `None` where Python raises, which only a formatter does (`with_unit` and `number` raise on
/// a number whose three significant figures round past the largest float); else the sentence. The
/// sentence is plain text: the caller escapes it for its destination.
pub fn fill_headline(
    template: &str,
    values: &BTreeMap<String, Option<f64>>,
    value: Option<f64>,
    labels: &BTreeMap<String, String>,
    format_value: FormatValue<'_>,
    unit_of: Option<UnitOf<'_>>,
    format_raw: Option<FormatRaw<'_>>,
) -> Option<Option<String>> {
    let chars: Vec<char> = template.chars().collect();
    let mut parts: Vec<String> = Vec::new();
    let mut last = 0;
    for (start, end, token) in tokens(template) {
        parts.push(text(&chars, last, start));
        last = end;
        let raw = match token {
            Token::Literal(brace) => {
                parts.push(brace.to_string());
                continue;
            }
            Token::Stray => return Some(None),
            Token::Slot(raw) => raw,
        };
        let name = py::strip(&raw);
        let after = chars.get(last..).unwrap_or(&[]);
        let (slot_name, number) = if let Some(number) = values.get(name) {
            let Some(number) = *number else {
                return Some(None);
            };
            (name, number)
        } else if name == VALUE_SLOT {
            let Some(value) = value else {
                return Some(None);
            };
            (VALUE_SLOT, value)
        } else if let Some(key) = name.strip_prefix(GROUP_PREFIX) {
            match labels.get(key) {
                Some(label) if !label.is_empty() => parts.push(label.clone()),
                _ => return Some(None),
            }
            continue;
        } else {
            return Some(None);
        };
        let slot_unit = unit_of.and_then(|unit_of| unit_of(slot_name));
        let formatted = match format_raw {
            Some(format_raw) if slot_unit.as_deref() == Some("1") && multiplier_follows(after) => {
                format_raw(number)?
            }
            _ => format_value(slot_name, number)?,
        };
        if formatted.starts_with('$') || formatted.starts_with("-$") {
            if let Some(before) = parts.last_mut().filter(|before| before.ends_with('$')) {
                before.pop();
            }
        }
        // Cannot overflow: the suffix is part of `after`, the template's rest, so `last` stays
        // within the template.
        #[allow(clippy::arithmetic_side_effects)]
        {
            last += redundant_suffix_len(&formatted, after);
        }
        parts.push(formatted);
    }
    parts.push(text(&chars, last, chars.len()));
    Some(Some(parts.concat()))
}

/// `presentation.find_redundant_units`: `(slot name, the unit written after it)` for each slot the
/// template follows with a unit its number is already written with (`{value}%` when the unit is
/// `%`, `{Age} seconds` when it is `s`, `${value}` when it is `USD`), in the template's order.
/// `unit_of(name)` is a slot's unit (`name` is `"value"` for the compared value); a slot with none,
/// a group key and a brace that opens or closes no slot are passed over.
pub fn find_redundant_units(template: &str, unit_of: UnitOf<'_>) -> Vec<(String, String)> {
    let chars: Vec<char> = template.chars().collect();
    let mut findings = Vec::new();
    for (start, end, token) in tokens(template) {
        let Token::Slot(raw) = token else {
            continue;
        };
        let name = py::strip(&raw);
        if name.starts_with(GROUP_PREFIX) {
            continue;
        }
        let Some(unit) = unit_of(name).filter(|unit| !unit.is_empty()) else {
            continue;
        };
        let after = chars.get(end..).unwrap_or(&[]);
        let dollar_before = start
            .checked_sub(1)
            .and_then(|at| chars.get(at))
            .is_some_and(|c| *c == '$');
        if unit == "USD" && dollar_before {
            findings.push((name.to_string(), "$".to_string()));
            continue;
        }
        let matched = match unit.as_str() {
            "%" | "1" => trailing_percent(after),
            "ns" | "us" | "ms" | "s" | "min" | "h" => trailing_word(after, &TIME_WORDS),
            "By" | "KiBy" | "MiBy" | "GiBy" => trailing_word(after, &BYTE_WORDS),
            rate if rate.ends_with("/s") || rate.ends_with("/min") => {
                trailing_word(after, &RATE_WORDS)
            }
            _ => None,
        };
        if let Some(length) = matched {
            let written = text(after, 0, length);
            findings.push((name.to_string(), py::strip(&written).to_string()));
        }
    }
    findings
}

/// `presentation.has_live_value_slot`: whether `template` writes `{value}` or a query's, trace
/// operator's or formula's value, not only group keys. A template with a brace that opens or
/// closes no slot has none.
pub fn has_live_value_slot(template: &str) -> bool {
    parse_slots(template).is_ok_and(|slots| {
        slots
            .iter()
            .any(|slot| !slot.name.starts_with(GROUP_PREFIX))
    })
}

/// `template[start:stop]` in characters, empty where `start` is past `stop`, as Python slices.
fn text(chars: &[char], start: usize, stop: usize) -> String {
    chars.get(start..stop).unwrap_or(&[]).iter().collect()
}

/// `_redundant_suffix_len`: the characters of `after` to skip because `formatted` already ends in
/// the same kind of unit.
fn redundant_suffix_len(formatted: &str, after: &[char]) -> usize {
    let ends_in = |suffixes: &[&str]| suffixes.iter().any(|suffix| formatted.ends_with(suffix));
    let matched = if formatted.ends_with('%') {
        trailing_percent(after)
    } else if ends_in(&RATE_SUFFIXES) {
        trailing_word(after, &RATE_WORDS)
    } else if ends_in(&TIME_SUFFIXES) {
        trailing_word(after, &TIME_WORDS)
    } else if ends_in(&BYTE_SUFFIXES) {
        trailing_word(after, &BYTE_WORDS)
    } else {
        None
    };
    matched.unwrap_or(0)
}

/// `_TRAILING_PERCENT.match(text)` (`^(?:%|\s+percent\b)`, ignoring case): how many characters it
/// matches.
fn trailing_percent(text: &[char]) -> Option<usize> {
    if text.first() == Some(&'%') {
        return Some(1);
    }
    word_ends(" percent", text, 0)
        .into_iter()
        .find(|end| at_word_boundary(text, *end))
}

/// `re.match(r"^\s*(?:<word>|<word>|...)\b", text, re.IGNORECASE)` for one of the trailing-unit
/// patterns: how many characters it matches. The words are tried in order, and each word's ways
/// of matching in the order Python's backtracking tries them; no word starts with a space, so
/// giving back leading spaces never helps.
fn trailing_word(text: &[char], words: &[&str]) -> Option<usize> {
    let lead = text.iter().take_while(|c| py::is_space(**c)).count();
    words.iter().find_map(|word| {
        word_ends(word, text, lead)
            .into_iter()
            .find(|end| at_word_boundary(text, *end))
    })
}

/// `_TRAILING_MULTIPLIER.match(text)` (`^\s*[x×](?![A-Za-z0-9_])`, case kept): whether `text`
/// starts with a multiplier sign.
// Cannot overflow: `lead` counts characters of `text`.
#[allow(clippy::arithmetic_side_effects)]
fn multiplier_follows(text: &[char]) -> bool {
    let lead = text.iter().take_while(|c| py::is_space(**c)).count();
    matches!(text.get(lead), Some('x' | '\u{d7}'))
        && !text
            .get(lead + 1)
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
}

/// Where `word` matched at `start` of `text` can end, in the order Python's backtracking tries
/// them: an optional letter (`s?`) taken before it is left out, and a space (`\s+`) taking as many
/// spaces as follow, then fewer.
fn word_ends(word: &str, text: &[char], start: usize) -> Vec<usize> {
    // Cannot overflow: one is added only past a character of `text` at `at`, and `taken` is at
    // most the spaces from `at`, so `at` stays within `text`'s length (or `start`).
    #[allow(clippy::arithmetic_side_effects)]
    fn go(pattern: &[char], text: &[char], at: usize, ends: &mut Vec<usize>) {
        match pattern {
            [] => ends.push(at),
            [' ', rest @ ..] => {
                let run = text
                    .iter()
                    .skip(at)
                    .take_while(|c| py::is_space(**c))
                    .count();
                for taken in (1..=run).rev() {
                    go(rest, text, at + taken, ends);
                }
            }
            [letter, '?', rest @ ..] => {
                if text.get(at).is_some_and(|c| same_letter(*c, *letter)) {
                    go(rest, text, at + 1, ends);
                }
                go(rest, text, at, ends);
            }
            [letter, rest @ ..] => {
                if text.get(at).is_some_and(|c| same_letter(*c, *letter)) {
                    go(rest, text, at + 1, ends);
                }
            }
        }
    }
    let pattern: Vec<char> = word.chars().collect();
    let mut ends = Vec::new();
    go(&pattern, text, start, &mut ends);
    ends
}

/// Whether `c` matches the pattern's character `letter` under `re.IGNORECASE`: Python lowers `c`
/// (Unicode's simple lower case) and compares it with `letter` and the letters its table of case
/// equivalences adds (`ı` to `i`, `ſ` to `s`, `μ` to `µ`). The patterns' letters are lower-case
/// ASCII and `µ`.
fn same_letter(c: char, letter: char) -> bool {
    if c == letter {
        return true;
    }
    match letter {
        'i' => matches!(c, 'I' | '\u{130}' | '\u{131}'),
        's' => matches!(c, 'S' | '\u{17f}'),
        'k' => matches!(c, 'K' | '\u{212a}'),
        '\u{b5}' => matches!(c, '\u{3bc}' | '\u{39c}'),
        letter if letter.is_ascii_lowercase() => c == letter.to_ascii_uppercase(),
        _ => false,
    }
}

/// `\b` at `at` in `text`: a word character on exactly one side of it.
fn at_word_boundary(text: &[char], at: usize) -> bool {
    let before = at
        .checked_sub(1)
        .and_then(|before| text.get(before))
        .is_some_and(|c| py::is_word(*c));
    let after = text.get(at).is_some_and(|c| py::is_word(*c));
    before != after
}
