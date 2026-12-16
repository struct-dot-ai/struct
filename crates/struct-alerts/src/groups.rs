//! How cards that list groups name them.
//!
//! - A group key reads as a noun: `http.route` → route, `host.name` → host. A monitor's
//!   `presentation.groupNoun` wins; an unknown key reads as its last part (`k8s.node` → node).
//! - A group reads as its values, not `k=v` pairs, with the key named once (`by route`).
//! - On a chart a long value is shortened (a call chain keeps its last function, a path its last
//!   part, anything else its end); the card then numbers the chart's labels and lists the full
//!   values in a code block under it, so nothing is cut off where it matters.
//!
//! A group's dimensions are `(key, value)` pairs in the order the group holds them, each key once;
//! a value is any JSON, written as Python's `str` writes it ([`py::str_of`]). Lengths count
//! characters, as Python counts them.

use std::collections::BTreeMap;

use struct_ql::json::Json;

use crate::{mrkdwn, py};

/// The longest chart label, in characters: [`short_label`]'s usual limit.
pub const LABEL_LIMIT: usize = 20;

/// The widest line of a group inside a card's bar, in characters: [`group_lines`]' usual width.
pub const LINE_WIDTH: usize = 60;

/// The longest code block [`fenced`] usually writes, in characters, its fences included.
pub const FENCED_LIMIT: usize = 2900;

/// What joins a group's values.
const VALUE_SEPARATOR: &str = " \u{b7} ";

/// The singular noun each well-known group key reads as. A caller adds nouns for keys of its own,
/// or gives a key here another noun, with the `extra_nouns` of [`noun_of`] and [`group_noun`].
pub const KEY_NOUN: [(&str, &str); 24] = [
    ("http.route", "route"),
    ("url.path", "path"),
    ("http.target", "path"),
    ("host.name", "host"),
    ("host", "host"),
    ("service.name", "service"),
    ("service", "service"),
    ("gen_ai.request.model", "model"),
    ("gen_ai.response.model", "model"),
    ("gen_ai.tool.name", "tool"),
    ("gen_ai.agent.name", "agent"),
    ("k8s.pod.name", "pod"),
    ("k8s.namespace.name", "namespace"),
    ("k8s.deployment.name", "deployment"),
    ("db.name", "database"),
    ("db.namespace", "database"),
    ("cloud.region", "region"),
    ("region", "region"),
    ("span.name", "operation"),
    ("deployment.environment", "environment"),
    ("user.id", "user"),
    ("enduser.id", "user"),
    ("queue", "queue"),
    ("messaging.destination.name", "queue"),
];

/// The noun `key` reads as: the caller's from `extra_nouns`, else [`KEY_NOUN`]'s, else none. The
/// key is compared exactly (`Host.Name` is not `host.name`).
pub fn noun_of<'a>(key: &str, extra_nouns: &'a BTreeMap<String, String>) -> Option<&'a str> {
    if let Some(noun) = extra_nouns.get(key) {
        return Some(noun);
    }
    KEY_NOUN
        .iter()
        .find(|(known, _)| *known == key)
        .map(|(_, noun)| *noun)
}

/// The singular noun for one group: `override_noun` (the monitor's `presentation.groupNoun`)
/// without its surrounding whitespace, when that leaves any text; else, for a single key, its noun
/// ([`noun_of`]) or its last dotted part with underscores read as spaces, unless that is empty,
/// `name` or `id`; else `group`.
pub fn group_noun<K: AsRef<str>>(
    keys: &[K],
    override_noun: Option<&str>,
    extra_nouns: &BTreeMap<String, String>,
) -> String {
    if let Some(noun) = override_noun.map(py::strip).filter(|noun| !noun.is_empty()) {
        return noun.to_string();
    }
    let [key] = keys else {
        return "group".to_string();
    };
    let key = key.as_ref();
    if let Some(noun) = noun_of(key, extra_nouns) {
        return noun.to_string();
    }
    let last = key
        .rsplit_once('.')
        .map_or(key, |(_, last)| last)
        .replace('_', " ");
    match py::strip(&last) {
        "" | "name" | "id" => "group".to_string(),
        last => last.to_string(),
    }
}

/// `noun` for `n` things: unchanged for one; with `es` after a final `s`, `x`, `sh` or `ch`; with
/// `ies` for a final `y` after anything but a lower-case vowel; else with `s`. Only lower-case
/// endings count (`BUS` becomes `BUSs`, `dAy` `dAies`), and a bare `y` takes `s`, as in Python,
/// where the empty text before it is in every text.
pub fn plural(noun: &str, n: i64) -> String {
    if n == 1 {
        return noun.to_string();
    }
    if ["s", "x", "sh", "ch"].iter().any(|end| noun.ends_with(end)) {
        return format!("{noun}es");
    }
    if let Some(stem) = noun.strip_suffix('y') {
        if stem
            .chars()
            .last()
            .is_some_and(|before| !"aeiou".contains(before))
        {
            return format!("{stem}ies");
        }
    }
    format!("{noun}s")
}

/// A group's values in the order of `keys`, joined with ` · `, leaving out a key the group does
/// not hold; when it holds none of them, every value in the order of its keys; `(none)` when it
/// holds nothing.
pub fn group_value<K: AsRef<str>>(dims: &[(String, Json)], keys: &[K]) -> String {
    let mut ordered: Vec<String> = keys
        .iter()
        .filter_map(|key| value_of(dims, key.as_ref()))
        .map(py::str_of)
        .collect();
    if ordered.is_empty() {
        let mut sorted: Vec<&(String, Json)> = dims.iter().collect();
        sorted.sort_by(|a, b| a.0.cmp(&b.0));
        ordered = sorted
            .into_iter()
            .map(|(_, value)| py::str_of(value))
            .collect();
    }
    if ordered.is_empty() {
        return "(none)".to_string();
    }
    ordered.join(VALUE_SEPARATOR)
}

/// A value short enough for a chart label of `limit` characters ([`LABEL_LIMIT`] usually); one
/// that fits is kept whole. Otherwise a call chain (`a -> b`) keeps its last call; then a value
/// with both `:` and `/` keeps what follows its last `:`, and a path its last part, after a `/`;
/// and what is still too long keeps its end behind `…`. As in Python, a limit of 1 keeps the
/// whole value behind the `…`, and a limit of 0 all of it but its first character.
pub fn short_label(name: &str, limit: usize) -> String {
    if py::len(name) <= limit {
        return name.to_string();
    }
    let name = match name.split(" -> ").last() {
        Some(last) if name.contains(" -> ") => last,
        _ => name,
    };
    let name = if name.contains(':') && name.contains('/') {
        name.rsplit_once(':')
            .map_or(name, |(_, last)| last)
            .to_string()
    } else if name.trim_matches('/').contains('/') {
        let trimmed = name.trim_end_matches('/');
        format!(
            "/{}",
            trimmed.rsplit_once('/').map_or(trimmed, |(_, last)| last)
        )
    } else {
        name.to_string()
    };
    if py::len(&name) <= limit {
        return name;
    }
    format!("\u{2026}{}", tail(&name, limit))
}

/// Python's `text[-(room - 1):]`: the last `room - 1` characters, the whole text for a room of 1,
/// and all but the first character for a room of 0.
fn tail(text: &str, room: usize) -> String {
    // Cannot overflow: `room` is taken as at most i64::MAX, so `1 - room` fits.
    #[allow(clippy::arithmetic_side_effects)]
    let start = 1 - i64::try_from(room).unwrap_or(i64::MAX);
    py::slice(text, Some(start), None)
}

/// Whether any of `names` must be shortened for a chart label of `limit` characters
/// ([`short_label`]), so the chart numbers its labels and the card lists them in full.
pub fn needs_numbers<N: AsRef<str>>(names: &[N], limit: usize) -> bool {
    names
        .iter()
        .any(|name| short_label(name.as_ref(), limit) != name.as_ref())
}

/// `rows` (raw text, aligned before escaping) in a Slack code block of at most `limit` characters
/// ([`FENCED_LIMIT`] usually), one row per line.
///
/// Every row is escaped ([`mrkdwn::escape`]), so a value can't mention anyone or form a link; the
/// padding is in the raw rows, so the visible alignment holds. Three backticks inside a value
/// become three modifier letters (`ˋˋˋ`), so they can't close the block, and a long body is cut
/// on an entity boundary inside the fence, so the block always closes. Below 6 characters the
/// block is its two fences alone.
pub fn fenced<R: AsRef<str>>(rows: &[R], limit: usize) -> String {
    let body = rows
        .iter()
        .map(|row| mrkdwn::escape(&row.as_ref().replace("```", "\u{2cb}\u{2cb}\u{2cb}")))
        .collect::<Vec<_>>()
        .join("\n");
    format!("```{}```", mrkdwn::truncate(&body, limit.saturating_sub(6)))
}

/// One call of a chain without its directories: `example/module:hold` → `module:hold`.
fn hop(part: &str) -> &str {
    let part = py::strip(part);
    part.rsplit_once('/').map_or(part, |(_, last)| last)
}

/// A group as the lines a card shows inside its bar: each value of `keys` the group holds (every
/// value, in the order of their keys, when it holds none) on its own line, as `key: value` when
/// there are several; a call chain (`a -> b`) one call per line, each after the first behind
/// `→ `, without directories; and a line still longer than `width` ([`LINE_WIDTH`] usually)
/// keeping its end behind `…`. The key or the arrow always stays: only the value is shortened,
/// and to at least one character, so a value whose key fills the line is kept whole.
pub fn group_lines<K: AsRef<str>>(
    dims: &[(String, Json)],
    keys: &[K],
    width: usize,
) -> Vec<String> {
    let mut ordered: Vec<&str> = keys
        .iter()
        .map(AsRef::as_ref)
        .filter(|key| value_of(dims, key).is_some())
        .collect();
    if ordered.is_empty() {
        ordered = dims.iter().map(|(key, _)| key.as_str()).collect();
        ordered.sort_unstable();
    }
    let several = ordered.len() > 1;
    let mut lines = Vec::new();
    for key in &ordered {
        let Some(value) = value_of(dims, key) else {
            continue;
        };
        let value = py::str_of(value);
        let hops: Vec<&str> = if value.contains(" -> ") {
            value.split(" -> ").map(hop).collect()
        } else {
            vec![value.as_str()]
        };
        for (index, body) in hops.into_iter().enumerate() {
            let prefix = match index {
                0 if several => format!("{key}: "),
                0 => String::new(),
                _ => "\u{2192} ".to_string(),
            };
            let room = width.saturating_sub(py::len(&prefix)).max(1);
            if py::len(body) <= room {
                lines.push(format!("{prefix}{body}"));
            } else {
                lines.push(format!("{prefix}\u{2026}{}", tail(body, room)));
            }
        }
    }
    lines
}

/// The value `dims` holds for `key`.
fn value_of<'a>(dims: &'a [(String, Json)], key: &str) -> Option<&'a Json> {
    dims.iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}
