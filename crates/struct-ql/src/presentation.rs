//! How a monitor's alert reads: the `presentation` block.
//!
//! The block is never evaluated. `check_presentation` names every slot, key or link that is
//! invalid (a stored document with one fails to decode, as Python's `validate_condition` fails
//! it). The alert's words are written with it in `struct-alerts`: its `presentation` module fills
//! a sentence from live values, reading slots with [`tokens`].

use std::collections::BTreeSet;

use crate::contract::{Presentation, PresentationLink};
use crate::pyfmt::{str_repr, strip};
use crate::pyunicode;

/// `presentation.HEADLINE_MAX`.
pub const HEADLINE_MAX: usize = 160;
/// `presentation.GROUP_NOUN_MAX`.
pub const GROUP_NOUN_MAX: usize = 40;
/// `presentation.SUBJECT_MAX`.
pub const SUBJECT_MAX: usize = 80;
/// `presentation.DETAIL_MAX`.
pub const DETAIL_MAX: usize = 160;
/// `presentation.NOTE_MAX`.
pub const NOTE_MAX: usize = 300;
/// `presentation.LINK_LABEL_MAX`.
pub const LINK_LABEL_MAX: usize = 40;
/// `presentation.LINK_URL_MAX`.
pub const LINK_URL_MAX: usize = 500;
/// `presentation.MAX_LINKS`.
pub const MAX_LINKS: usize = 3;
/// `presentation.VALUE_SLOT`: the slot of the compared value.
pub const VALUE_SLOT: &str = "value";
/// `presentation.GROUP_PREFIX`: a slot that names a group key starts with it.
pub const GROUP_PREFIX: &str = "group.";

/// `presentation.escape_literal`: escape literal `{` / `}` as `{{` / `}}` within `max_length`
/// characters, never splitting an escaped brace pair.
pub fn escape_literal(text: &str, max_length: usize) -> String {
    let mut out = String::new();
    let mut len = 0usize;
    for ch in text.chars() {
        let piece_len = if ch == '{' || ch == '}' { 2 } else { 1 };
        if len + piece_len > max_length {
            break;
        }
        if piece_len == 2 {
            out.push(ch);
            out.push(ch);
        } else {
            out.push(ch);
        }
        len += piece_len;
    }
    out
}

/// `presentation.Slot`: one `{...}` in a headline, its text stripped, and where it starts (a
/// character position).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    pub name: String,
    pub start: usize,
}

/// One match of `_TOKEN` (`\{\{|\}\}|\{([^{}]*)\}|[{}]`), the pattern every presentation text is
/// read with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Token {
    /// `{{` or `}}`: a literal brace.
    Literal(char),
    /// `{name}`, the name as written: Python strips it (`str.strip()`) before reading it.
    Slot(String),
    /// A brace that opens or closes no slot.
    Stray,
}

/// `_TOKEN.finditer(template)`: each match's start and end, in character positions (Python's
/// indices), and what it is.
pub fn tokens(template: &str) -> Vec<(usize, usize, Token)> {
    let chars: Vec<char> = template.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars.get(i).copied().unwrap_or(' ');
        let next = chars.get(i + 1).copied();
        if c == '{' && next == Some('{') {
            out.push((i, i + 2, Token::Literal('{')));
            i += 2;
        } else if c == '}' && next == Some('}') {
            out.push((i, i + 2, Token::Literal('}')));
            i += 2;
        } else if c == '{' {
            let close = chars
                .iter()
                .skip(i + 1)
                .position(|x| *x == '{' || *x == '}')
                .map(|p| p + i + 1);
            match close {
                Some(j) if chars.get(j) == Some(&'}') => {
                    let name: String = chars.get(i + 1..j).unwrap_or(&[]).iter().collect();
                    out.push((i, j + 1, Token::Slot(name)));
                    i = j + 1;
                }
                _ => {
                    out.push((i, i + 1, Token::Stray));
                    i += 1;
                }
            }
        } else if c == '}' {
            out.push((i, i + 1, Token::Stray));
            i += 1;
        } else {
            i += 1;
        }
    }
    out
}

/// `presentation.parse_slots`: the slots in order, or the position of a stray brace
/// (`SlotSyntaxError`).
pub fn parse_slots(template: &str) -> Result<Vec<Slot>, usize> {
    let mut out = Vec::new();
    for (start, _, token) in tokens(template) {
        match token {
            Token::Literal(_) => {}
            Token::Stray => return Err(start),
            Token::Slot(name) => out.push(Slot {
                name: strip(&name).to_string(),
                start,
            }),
        }
    }
    Ok(out)
}

fn valid_slots(names: &BTreeSet<String>, group_keys: &BTreeSet<String>) -> Vec<String> {
    let mut out: Vec<String> = names.iter().cloned().collect();
    if !names.contains(VALUE_SLOT) {
        out.push(VALUE_SLOT.into());
    }
    out.extend(group_keys.iter().map(|k| format!("{GROUP_PREFIX}{k}")));
    out
}

fn slot_problems(
    path: &str,
    template: &str,
    names: &BTreeSet<String>,
    group_keys: &BTreeSet<String>,
    noun: &str,
) -> Vec<(String, String, String)> {
    let slots = match parse_slots(template) {
        Ok(slots) => slots,
        Err(position) => {
            return vec![(
                path.into(),
                format!("the {noun} has an unmatched brace at position {position}"),
                "write a slot as {A}, {value} or {group.<key>}, and a literal brace as {{ or }}"
                    .into(),
            )]
        }
    };
    let valid: Vec<String> = valid_slots(names, group_keys)
        .iter()
        .map(|v| format!("{{{v}}}"))
        .collect();
    let mut out = Vec::new();
    for slot in slots {
        let name = slot.name;
        if names.contains(&name) || name == VALUE_SLOT {
            continue;
        }
        if let Some(key) = name.strip_prefix(GROUP_PREFIX) {
            if group_keys.contains(key) {
                continue;
            }
        }
        let problem = match name.strip_prefix(GROUP_PREFIX) {
            Some(key) if !group_keys.is_empty() => {
                format!(
                    "{{{name}}} names {}, which no query groups by",
                    str_repr(key)
                )
            }
            Some(_) => format!("{{{name}}} names a group, and no query has a groupBy"),
            None => format!("{{{name}}} isn't a query, trace operator or formula name"),
        };
        out.push((
            path.into(),
            problem,
            format!("use one of: {}", valid.join(", ")),
        ));
    }
    out
}

fn valid_port(port_text: &str) -> bool {
    !port_text.is_empty()
        && port_text.bytes().all(|b| b.is_ascii_digit())
        && port_text.parse::<u16>().is_ok_and(|p| p >= 1)
}

fn valid_host_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    if bytes.is_empty() || bytes.len() > 63 {
        return false;
    }
    bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'-')
}

/// What `urllib.parse.urlsplit` (Python 3.12) refuses in a network location beyond what
/// [`valid_link_url`] checks itself, so Python's check answers false: a bracket without its pair;
/// brackets before a host that has none (in the user name), unless the host reads as an IPvFuture
/// address (`v1.x`); and a character whose NFKC form holds a URL delimiter (U+2100 is `a/c`).
fn urlsplit_accepts(netloc: &str) -> bool {
    let open = netloc.contains('[');
    if open != netloc.contains(']') {
        return false;
    }
    let hostport = netloc.rsplit('@').next().unwrap_or("");
    if open && !hostport.contains('[') {
        // `_check_bracketed_host` on the host before its port: an IPv4 address is refused in
        // brackets and no text without a colon is an IPv6 address, so only IPvFuture passes.
        let host = hostport.split(':').next().unwrap_or("");
        if !ipvfuture(host) {
            return false;
        }
    }
    !netloc.chars().any(pyunicode::nfkc_has_url_delimiter)
}

/// `re.match(r"\Av[a-fA-F0-9]+\..+\Z", host)`: the IPvFuture form `urlsplit` lets through. `.`
/// matches no newline, and a link with one never gets here.
fn ipvfuture(host: &str) -> bool {
    let Some(rest) = host.strip_prefix('v') else {
        return false;
    };
    let digits = rest.bytes().take_while(u8::is_ascii_hexdigit).count();
    digits > 0
        && rest
            .get(digits..)
            .and_then(|tail| tail.strip_prefix('.'))
            .is_some_and(|tail| !tail.is_empty())
}

/// `presentation._valid_link_url`: whether `url` is an `http://` or `https://` URL with a valid
/// authority (a host name or a bracketed IPv6 address, and an optional port), and one Python's
/// `urlsplit` reads.
///
/// Python raises, where this answers false, for a port of more than 4,300 digits (`int()`'s limit
/// on its text): a link is at most [`LINK_URL_MAX`] characters, so none reaches it.
pub fn valid_link_url(url: &str) -> bool {
    let after_scheme = if let Some(rest) = url.strip_prefix("https://") {
        rest
    } else if let Some(rest) = url.strip_prefix("http://") {
        rest
    } else {
        return false;
    };
    if url
        .chars()
        .any(|c| c.is_whitespace() || (c as u32) <= 0x1F || (c as u32) == 0x7F)
    {
        return false;
    }
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if !urlsplit_accepts(authority) {
        return false;
    }
    let hostport = authority.rsplit('@').next().unwrap_or("");
    if hostport.is_empty() {
        return false;
    }
    if let Some(rest) = hostport.strip_prefix('[') {
        let Some((ip_text, after_bracket)) = rest.split_once(']') else {
            return false;
        };
        if ip_text.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        if !after_bracket.is_empty() {
            let Some(port_text) = after_bracket.strip_prefix(':') else {
                return false;
            };
            return valid_port(port_text);
        }
        return true;
    }
    if hostport.contains('[') || hostport.contains(']') {
        return false;
    }
    let host = if let Some((h, port_text)) = hostport.rsplit_once(':') {
        if h.contains(':') || !valid_port(port_text) {
            return false;
        }
        h
    } else {
        hostport
    };
    if host.is_empty() || host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return false;
    }
    host.split('.').all(valid_host_label)
}

fn link_problems(links: &[PresentationLink]) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for (idx, link) in links.iter().enumerate() {
        if strip(&link.label).is_empty() {
            out.push((
                format!("presentation.links[{idx}].label"),
                "link label is blank".into(),
                "give the link a short label such as 'Runbook' or 'Dashboard'".into(),
            ));
        }
        if !valid_link_url(&link.url) {
            out.push((
                format!("presentation.links[{idx}].url"),
                "link url must be an http:// or https:// URL with a host".into(),
                "use a full URL such as https://example.com/runbook".into(),
            ));
        }
    }
    out
}

/// `presentation.check_presentation`: `(path, problem, fix)` for every slot, key or link that is
/// invalid. `leaf_names` is each `all`/`any` leaf's `on` (None when the detect has no leaves).
pub fn check_presentation(
    presentation: Option<&Presentation>,
    names: &[String],
    group_keys: &[String],
    leaf_names: Option<&[String]>,
) -> Vec<(String, String, String)> {
    let Some(p) = presentation else {
        return Vec::new();
    };
    let empty = p.headline.is_none()
        && p.headlines.is_none()
        && p.resolved_headline.is_none()
        && p.detail.is_none()
        && p.note.is_none()
        && p.links.is_none()
        && p.group_noun.is_none()
        && p.subject.is_none();
    if empty {
        return Vec::new();
    }
    let known: BTreeSet<String> = names.iter().cloned().collect();
    let keys: BTreeSet<String> = group_keys.iter().cloned().collect();
    let mut out = Vec::new();
    if let Some(headline) = &p.headline {
        out.extend(slot_problems(
            "presentation.headline",
            headline,
            &known,
            &keys,
            "headline",
        ));
    }
    if let Some(headlines) = p.headlines.as_ref().filter(|h| !h.is_empty()) {
        let leaves: Vec<String> = leaf_names.map(<[String]>::to_vec).unwrap_or_default();
        for (on, text) in headlines {
            let path = format!("presentation.headlines[{on}]");
            if leaves.is_empty() {
                out.push((
                    path,
                    "headlines are per leaf of all/any, and this detect has one leaf".into(),
                    "write one sentence in presentation.headline instead".into(),
                ));
                continue;
            }
            if !leaves.contains(on) {
                let mut listed: Vec<&str> = Vec::new();
                for leaf in &leaves {
                    if !listed.contains(&leaf.as_str()) {
                        listed.push(leaf);
                    }
                }
                out.push((
                    path,
                    format!("{} isn't the `on` of a leaf of detect", str_repr(on)),
                    format!("key headlines by a leaf's `on`: {}", listed.join(", ")),
                ));
                continue;
            }
            out.extend(slot_problems(&path, text, &known, &keys, "headline"));
        }
    }
    if let Some(resolved) = &p.resolved_headline {
        out.extend(slot_problems(
            "presentation.resolvedHeadline",
            resolved,
            &known,
            &keys,
            "headline",
        ));
    }
    if let Some(detail) = &p.detail {
        out.extend(slot_problems(
            "presentation.detail",
            detail,
            &known,
            &keys,
            "detail",
        ));
    }
    if let Some(note) = &p.note {
        out.extend(slot_problems(
            "presentation.note",
            note,
            &known,
            &keys,
            "note",
        ));
    }
    if let Some(links) = &p.links {
        out.extend(link_problems(links));
    }
    out
}

/// `presentation.headline_for`: the sentence for the leaf whose `on` is `leaf` (the one that
/// fired), else `headline`.
pub fn headline_for<'p>(
    presentation: Option<&'p Presentation>,
    leaf: Option<&str>,
) -> Option<&'p str> {
    let p = presentation?;
    if let (Some(leaf), Some(headlines)) = (leaf, &p.headlines) {
        if let Some((_, text)) = headlines.iter().find(|(on, _)| on == leaf) {
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    p.headline.as_deref().filter(|h| !h.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_follow_the_token_pattern() {
        assert_eq!(
            parse_slots("{{a}} { A } {group.http.route}"),
            Ok(vec![
                Slot {
                    name: "A".into(),
                    start: 6
                },
                Slot {
                    name: "group.http.route".into(),
                    start: 12
                }
            ])
        );
        assert_eq!(parse_slots("a } b"), Err(2));
        assert_eq!(parse_slots("{a{b}"), Err(0));
    }

    #[test]
    fn valid_link_urls_accept_http_and_https_with_host() {
        assert!(valid_link_url("https://runbooks.example.com/cpu"));
        assert!(valid_link_url("http://localhost:8080/dash?x=1#top"));
        assert!(valid_link_url("https://[2001:db8::1]:8443/runbook"));
        assert!(valid_link_url("https://[::1]/dash"));
        assert!(!valid_link_url("https://[not-an-ip]/runbook"));
        assert!(!valid_link_url("https://[fe80::1%25eth0]/runbook"));
        assert!(!valid_link_url("https://example.com:abc/runbook"));
        assert!(!valid_link_url("https://example.com:99999/runbook"));
        assert!(!valid_link_url("https://example.com:/runbook"));
        assert!(!valid_link_url("https://[::1:8080/runbook"));
        assert!(!valid_link_url("javascript:alert(1)"));
        assert!(!valid_link_url("https://"));
        assert!(!valid_link_url("https://example.com/with space"));
    }
}
