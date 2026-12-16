//! Cursor paging for a query document's `raw`, `table` and `trace_summary` results
//! (SEMANTICS §7).
//!
//! A result cut by its query's `limit` carries `nextCursor`; the same document with that value as
//! the `cursor` of the query it pages returns the rows that follow. The token is a keyset: the last
//! returned row's value for every `order` term, then what breaks its ties. It also carries the first
//! page's evaluation time, so every page reads one window, and a hash of its owner, that time, the
//! document without its `cursor` and, for a range anchored to a deployment, that deployment
//! ([`binding`]): a token sent with another document or range is refused.
//!
//! Tokens are written byte for byte as Python writes them (`json.dumps` without spaces, base64url
//! without padding), and read as Python reads them: `base64.urlsafe_b64decode`'s lenient decoding,
//! `json.loads` of bytes (its encoding detection), `datetime.strptime`'s patterns (a `\d` is any
//! Unicode decimal digit; `T` and `Z` in either case), and Python's equalities (`"v": 1.0` and
//! `"v": true` are version 1). What Python reads and this port can't hold (a lone surrogate, `NaN`,
//! an integer past 128 bits, nesting past 128 levels) is refused as unsupported, never taken for an
//! unreadable token.

use crate::contract::{QueryDoc, DEPLOYMENT_ID_LEN};
use crate::errors::{ConditionError, Fail, Refusal};
use crate::json::{object, Json, ParseFailure};
use crate::pyfmt::str_repr;
use crate::time::Timestamp;

/// `paging.MAX_COPIES`: the most copies of one row a cursor may say were returned.
pub const MAX_COPIES: i64 = 1_000;
/// `contract.MAX_CURSOR_CHARS`: the longest token a result returns.
pub const MAX_CURSOR_CHARS: usize = 16_384;
const VERSION: i128 = 1;

/// `paging.Key`: one order term's value in a cursor: a number, text, or no value.
#[derive(Clone, Debug, PartialEq)]
pub enum Key {
    None,
    Int(i64),
    Float(f64),
    Str(String),
}

impl Key {
    fn to_json(&self) -> Json {
        match self {
            Key::None => Json::Null,
            Key::Int(i) => Json::Int(i128::from(*i)),
            Key::Float(f) => Json::Float(*f),
            Key::Str(s) => Json::Str(s.clone()),
        }
    }

    /// `paging._is_key`: text, no value, an integer of 64 bits, or a finite float; never a bool.
    fn from_json(value: &Json) -> Option<Key> {
        match value {
            Json::Null => Some(Key::None),
            Json::Str(s) => Some(Key::Str(s.clone())),
            Json::Int(i) => i64::try_from(*i).ok().map(Key::Int),
            Json::Float(f) if f.is_finite() => Some(Key::Float(*f)),
            _ => None,
        }
    }
}

/// `paging.Anchor`: the deployment a range anchored to one resolved to on the first page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Anchor {
    pub id: String,
    pub deployed_at: Timestamp,
}

/// `paging.Cursor`: where a page ended.
#[derive(Clone, Debug, PartialEq)]
pub struct Cursor {
    pub eval_time: Timestamp,
    pub keys: Vec<Key>,
    /// A raw row's `id`, a table row's group key, a trace summary's trace id.
    pub row: String,
    /// A raw traces row's trace id.
    pub tie: String,
    /// The rows already returned at exactly the position and `content`.
    pub seen: i64,
    /// Set when a raw page ended between rows that share a whole position.
    pub content: Option<String>,
    pub anchor: Option<Anchor>,
}

/// `paging.paged_query`: the query whose `cursor` continues the document's result.
pub fn paged_query(doc: &QueryDoc) -> Option<&crate::contract::Query> {
    doc.queries.iter().find(|q| q.cursor.is_some())
}

/// `paging._binding`: the owner, the evaluation time, the document without its `cursor` and the
/// deployment its range resolved to, hashed (the first 32 hex digits of a SHA-256).
pub fn binding(
    doc: &QueryDoc,
    owner: &str,
    eval_time: Timestamp,
    anchor: Option<&Anchor>,
) -> String {
    let mut surface = doc.dump();
    if let Json::Object(items) = &mut surface {
        for (key, value) in items.iter_mut() {
            if key != "queries" {
                continue;
            }
            if let Json::Array(queries) = value {
                for q in queries.iter_mut() {
                    if let Json::Object(fields) = q {
                        fields.retain(|(k, _)| k != "cursor");
                    }
                }
            }
        }
    }
    let mut parts = vec![
        Json::Str(owner.to_string()),
        Json::Str(eval_time.iso_us()),
        surface,
    ];
    if let Some(a) = anchor {
        parts.push(Json::Array(vec![
            Json::Str(a.id.clone()),
            Json::Str(a.deployed_at.iso_us()),
        ]));
    }
    // The dumped document holds no float, so nothing here is refused for NaN.
    let text = Json::Array(parts)
        .python_dumps(true, false, true)
        .unwrap_or_default();
    let digest = crate::sha256::hex_digest(text.as_bytes());
    digest.get(..32).unwrap_or(&digest).to_string()
}

/// `paging.cursor_token`: the cursor as the opaque `nextCursor` text for `doc`, or None when it
/// can't be one (a non-finite key, more than [`MAX_COPIES`] copies, or a token over
/// [`MAX_CURSOR_CHARS`]).
pub fn cursor_token(doc: &QueryDoc, owner: &str, cursor: &Cursor) -> Option<String> {
    if cursor.seen > MAX_COPIES {
        return None;
    }
    let mut body: Vec<(&str, Json)> = vec![
        ("v", Json::Int(VERSION)),
        (
            "d",
            Json::Str(binding(
                doc,
                owner,
                cursor.eval_time,
                cursor.anchor.as_ref(),
            )),
        ),
        ("t", Json::Str(cursor.eval_time.iso_us())),
        (
            "k",
            Json::Array(cursor.keys.iter().map(Key::to_json).collect()),
        ),
        ("r", Json::Str(cursor.row.clone())),
    ];
    if let Some(a) = &cursor.anchor {
        body.push((
            "a",
            Json::Array(vec![
                Json::Str(a.id.clone()),
                Json::Str(a.deployed_at.iso_us()),
            ]),
        ));
    }
    if !cursor.tie.is_empty() {
        body.push(("e", Json::Str(cursor.tie.clone())));
    }
    if let Some(c) = &cursor.content {
        body.push(("c", Json::Str(c.clone())));
        body.push(("n", Json::Int(i128::from(cursor.seen))));
    }
    let text = object(body).python_dumps(false, false, false)?;
    let token = base64url_encode(text.as_bytes());
    (token.len() <= MAX_CURSOR_CHARS).then_some(token)
}

/// `paging.cursor_moved`: a cursor sent with a document, range or owner other than the one that
/// returned it.
pub fn cursor_moved(name: &str) -> ConditionError {
    ConditionError::new(
        format!(
            "the cursor on query {} was returned for a different query document or range",
            str_repr(name)
        ),
        "send the document that returned it, changing only `cursor`; remove `cursor` to read from the first row",
    )
}

/// What reading a token's text ended in, short of a cursor.
enum Unread {
    /// Python raises; the token isn't one a result returned.
    Unreadable,
    /// Python reads it, and this port can't hold what it reads.
    Unsupported(String),
}

/// `paging.read_cursor`: the position the document's `cursor` names, or None when no query has
/// one. `ConditionError` for a token Python can't read or that belongs to another owner, document
/// or range; unsupported for one Python reads into a value this port can't hold.
pub fn read_cursor(doc: &QueryDoc, owner: &str) -> Result<Option<Cursor>, Fail> {
    let Some(query) = paged_query(doc) else {
        return Ok(None);
    };
    let Some(token) = query.cursor.as_deref() else {
        return Ok(None);
    };
    let unreadable = || {
        Fail::Condition(ConditionError::new(
            format!("the cursor on query {} isn't one a result returned", str_repr(&query.name)),
            "copy the previous result's nextCursor unchanged, or remove `cursor` to read from the first row",
        ))
    };
    let unread = |u: Unread| match u {
        Unread::Unreadable => unreadable(),
        Unread::Unsupported(why) => Fail::Refused(Refusal::Unsupported {
            feature: format!("a cursor Python reads and this port can't hold ({why})"),
        }),
    };
    let body = read_body(token).map_err(unread)?;
    let items = match &body {
        Json::Object(items) => items,
        _ => return Err(unreadable()),
    };
    let get = |key: &str| items.iter().find(|(k, _)| k == key).map(|(_, v)| v);
    // `body.get("v") != 1`: Python's `1 == 1.0 == True`.
    if !matches!(get("v"), Some(Json::Int(VERSION)) | Some(Json::Bool(true)))
        && !matches!(get("v"), Some(Json::Float(f)) if *f == 1.0)
    {
        return Err(unreadable());
    }
    let text = |value: Option<&Json>| match value {
        Some(Json::Str(s)) => Some(s.clone()),
        _ => None,
    };
    let (Some(binding_text), Some(at), Some(row)) =
        (text(get("d")), text(get("t")), text(get("r")))
    else {
        return Err(unreadable());
    };
    let tie = match get("e") {
        None => String::new(),
        Some(Json::Str(s)) => s.clone(),
        Some(_) => return Err(unreadable()),
    };
    let content = match get("c") {
        None | Some(Json::Null) => None,
        Some(Json::Str(s)) if s.chars().count() <= 64 => Some(s.clone()),
        Some(_) => return Err(unreadable()),
    };
    let keys = match get("k") {
        Some(Json::Array(items)) => items
            .iter()
            .map(Key::from_json)
            .collect::<Option<Vec<_>>>()
            .ok_or_else(unreadable)?,
        _ => return Err(unreadable()),
    };
    let seen = match get("n") {
        None => 0,
        Some(Json::Int(n)) if (0..=i128::from(MAX_COPIES)).contains(n) => {
            i64::try_from(*n).map_err(|_| unreadable())?
        }
        Some(_) => return Err(unreadable()),
    };
    let eval_time = token_time(&at, EARLIEST, LATEST).ok_or_else(unreadable)?;
    let anchor = match get("a") {
        None | Some(Json::Null) => None,
        Some(Json::Array(pair)) => match pair.as_slice() {
            [Json::Str(id), Json::Str(at)] if is_deployment_id(id) => Some(Anchor {
                id: id.clone(),
                deployed_at: token_time(at, DEPLOYED_EARLIEST, DEPLOYED_LATEST)
                    .ok_or_else(unreadable)?,
            }),
            _ => return Err(unreadable()),
        },
        Some(_) => return Err(unreadable()),
    };
    if anchor.is_none() != doc.range.deployment.is_none() {
        return Err(cursor_moved(&query.name).into());
    }
    if binding_text != binding(doc, owner, eval_time, anchor.as_ref()) {
        return Err(cursor_moved(&query.name).into());
    }
    Ok(Some(Cursor {
        eval_time,
        keys,
        row,
        tie,
        seen,
        content,
        anchor,
    }))
}

/// The JSON a token's text decodes to: `json.loads(base64.urlsafe_b64decode(token + padding))`.
fn read_body(token: &str) -> Result<Json, Unread> {
    // `_bytes_from_decode_data`: a str must be ASCII.
    if !token.is_ascii() {
        return Err(Unread::Unreadable);
    }
    let pad = (4 - token.chars().count() % 4) % 4;
    let mut data: Vec<u8> = token
        .bytes()
        .map(|b| match b {
            b'-' => b'+',
            b'_' => b'/',
            other => other,
        })
        .collect();
    data.extend(std::iter::repeat_n(b'=', pad));
    let bytes = a2b_base64(&data).ok_or(Unread::Unreadable)?;
    let text = json_bytes_text(&bytes)?;
    match Json::parse_typed(&text) {
        Ok(value) => Ok(value),
        Err(ParseFailure::Python(_)) => Err(Unread::Unreadable),
        Err(ParseFailure::Port(why)) => Err(Unread::Unsupported(why)),
    }
}

/// `binascii.a2b_base64(data, strict_mode=False)`: characters outside the alphabet are skipped,
/// padding ends the data once a quad has two or three characters, and a quad left with one, two or
/// three characters at the end is an error.
fn a2b_base64(data: &[u8]) -> Option<Vec<u8>> {
    let value = |c: u8| -> Option<u8> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        })
    };
    let mut out = Vec::with_capacity(data.len() / 4 * 3);
    let (mut quad_pos, mut leftchar, mut pads) = (0u8, 0u8, 0u8);
    for &c in data {
        if c == b'=' {
            if quad_pos >= 2 {
                pads += 1;
                if quad_pos + pads >= 4 {
                    return Some(out);
                }
            }
            continue;
        }
        let Some(v) = value(c) else { continue };
        pads = 0;
        match quad_pos {
            0 => {
                quad_pos = 1;
                leftchar = v;
            }
            1 => {
                quad_pos = 2;
                out.push((leftchar << 2) | (v >> 4));
                leftchar = v & 0x0f;
            }
            2 => {
                quad_pos = 3;
                out.push((leftchar << 4) | (v >> 2));
                leftchar = v & 0x03;
            }
            _ => {
                quad_pos = 0;
                out.push((leftchar << 6) | v);
                leftchar = 0;
            }
        }
    }
    (quad_pos == 0).then_some(out)
}

/// `base64.urlsafe_b64encode(data).rstrip(b"=")`.
fn base64url_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let symbol = |i: u32| {
        ALPHABET
            .get(i as usize & 63)
            .map_or('A', |b| char::from(*b))
    };
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = |i: usize| u32::from(chunk.get(i).copied().unwrap_or(0));
        let n = (b(0) << 16) | (b(1) << 8) | b(2);
        out.push(symbol(n >> 18));
        out.push(symbol(n >> 12));
        if chunk.len() > 1 {
            out.push(symbol(n >> 6));
        }
        if chunk.len() > 2 {
            out.push(symbol(n));
        }
    }
    out
}

/// `bytes.decode(json.detect_encoding(b), "surrogatepass")`: UTF-8 (a BOM dropped), UTF-16 or
/// UTF-32 as the leading bytes say. Text that doesn't decode is unreadable; a lone surrogate, which
/// `surrogatepass` keeps, is unsupported.
fn json_bytes_text(b: &[u8]) -> Result<String, Unread> {
    let starts = |prefix: &[u8]| b.starts_with(prefix);
    let lone = || Unread::Unsupported("a lone surrogate".into());
    if starts(&[0, 0, 0xfe, 0xff]) {
        return utf32(b.get(4..).unwrap_or(&[]), true);
    }
    if starts(&[0xff, 0xfe, 0, 0]) {
        return utf32(b.get(4..).unwrap_or(&[]), false);
    }
    if starts(&[0xfe, 0xff]) {
        return utf16(b.get(2..).unwrap_or(&[]), true);
    }
    if starts(&[0xff, 0xfe]) {
        return utf16(b.get(2..).unwrap_or(&[]), false);
    }
    let utf8 = |bytes: &[u8]| match std::str::from_utf8(bytes) {
        Ok(text) => Ok(text.to_string()),
        Err(_) if utf8_with_surrogates(bytes) => Err(lone()),
        Err(_) => Err(Unread::Unreadable),
    };
    if starts(&[0xef, 0xbb, 0xbf]) {
        return utf8(b.get(3..).unwrap_or(&[]));
    }
    match (b.first(), b.get(1), b.get(2), b.get(3)) {
        (Some(0), Some(b1), Some(_), Some(_)) => {
            if *b1 != 0 {
                utf16(b, true)
            } else {
                utf32(b, true)
            }
        }
        (Some(_), Some(0), Some(b2), Some(b3)) => {
            if *b2 != 0 || *b3 != 0 {
                utf16(b, false)
            } else {
                utf32(b, false)
            }
        }
        (Some(0), Some(_), None, None) => utf16(b, true),
        (Some(_), Some(0), None, None) => utf16(b, false),
        _ => utf8(b),
    }
}

/// Whether `bytes` is UTF-8 once surrogates encoded as three bytes (`ED A0..BF ..`) are allowed, as
/// `surrogatepass` allows them.
fn utf8_with_surrogates(bytes: &[u8]) -> bool {
    let mut cleaned = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        let next = bytes.get(i + 1).copied();
        let last = bytes.get(i + 2).copied();
        if b == 0xed
            && next.is_some_and(|n| (0xa0..=0xbf).contains(&n))
            && last.is_some_and(|l| (0x80..=0xbf).contains(&l))
        {
            cleaned.push(b'?');
            i += 3;
            continue;
        }
        cleaned.push(b);
        i += 1;
    }
    std::str::from_utf8(&cleaned).is_ok()
}

fn utf16(bytes: &[u8], big_endian: bool) -> Result<String, Unread> {
    if !bytes.len().is_multiple_of(2) {
        return Err(Unread::Unreadable);
    }
    let units = bytes.chunks(2).map(|pair| match pair {
        [a, b] if big_endian => u16::from_be_bytes([*a, *b]),
        [a, b] => u16::from_le_bytes([*a, *b]),
        _ => 0,
    });
    char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .map_err(|_| Unread::Unsupported("a lone surrogate".into()))
}

fn utf32(bytes: &[u8], big_endian: bool) -> Result<String, Unread> {
    if !bytes.len().is_multiple_of(4) {
        return Err(Unread::Unreadable);
    }
    let mut out = String::with_capacity(bytes.len() / 4);
    for quad in bytes.chunks(4) {
        let word = match quad {
            [a, b, c, d] if big_endian => u32::from_be_bytes([*a, *b, *c, *d]),
            [a, b, c, d] => u32::from_le_bytes([*a, *b, *c, *d]),
            _ => return Err(Unread::Unreadable),
        };
        if (0xd800..=0xdfff).contains(&word) {
            return Err(Unread::Unsupported("a lone surrogate".into()));
        }
        out.push(char::from_u32(word).ok_or(Unread::Unreadable)?);
    }
    Ok(out)
}

/// `contract.DEPLOYMENT_ID_PATTERN`, matched whole: a UUID's hex digits in any letter case.
fn is_deployment_id(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == DEPLOYMENT_ID_LEN
        && bytes.iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

// --------------------------------------------------------------------------- token times

const EARLIEST: (i64, u32, u32) = (2000, 1, 1);
const LATEST: (i64, u32, u32) = (9000, 1, 1);
const DEPLOYED_EARLIEST: (i64, u32, u32) = (1970, 1, 1);
const DEPLOYED_LATEST: (i64, u32, u32) = (9999, 12, 31);

/// `paging._time`: `datetime.strptime(text, "%Y-%m-%dT%H:%M:%S.%fZ")` read as UTC, between
/// `earliest` and `latest` inclusive (the latest of 9999-12-31 is its last microsecond).
fn token_time(text: &str, earliest: (i64, u32, u32), latest: (i64, u32, u32)) -> Option<Timestamp> {
    let at = strptime_token(text)?;
    let lo = Timestamp::from_civil(earliest.0, earliest.1, earliest.2, 0, 0, 0, 0)?;
    let hi = if latest == DEPLOYED_LATEST {
        Timestamp::from_civil(9999, 12, 31, 23, 59, 59, 999_999)?
    } else {
        Timestamp::from_civil(latest.0, latest.1, latest.2, 0, 0, 0, 0)?
    };
    (lo <= at && at <= hi).then_some(at)
}

/// One piece of `%Y-%m-%dT%H:%M:%S.%fZ` as `_strptime.TimeRE` compiles it.
#[derive(Clone, Copy)]
enum Piece {
    Year,
    Month,
    Day,
    Hour,
    Minute,
    Second,
    Fraction,
    /// A literal, matched without regard to case (`re.IGNORECASE`).
    Literal(char),
}

const TOKEN_TIME: [Piece; 14] = [
    Piece::Year,
    Piece::Literal('-'),
    Piece::Month,
    Piece::Literal('-'),
    Piece::Day,
    Piece::Literal('T'),
    Piece::Hour,
    Piece::Literal(':'),
    Piece::Minute,
    Piece::Literal(':'),
    Piece::Second,
    Piece::Literal('.'),
    Piece::Fraction,
    Piece::Literal('Z'),
];

/// The lengths `piece` can match at the start of `s`, in the order Python's regex tries them.
fn piece_lengths(piece: Piece, s: &[char]) -> Vec<usize> {
    let at = |i: usize| s.get(i).copied();
    let digit = |i: usize| at(i).is_some_and(|c| crate::pyunicode::decimal(c).is_some());
    let is = |i: usize, set: &str| at(i).is_some_and(|c| set.contains(c));
    let mut out = Vec::new();
    let mut alt = |ok: bool, len: usize| {
        if ok {
            out.push(len);
        }
    };
    match piece {
        // (?P<Y>\d\d\d\d)
        Piece::Year => alt(digit(0) && digit(1) && digit(2) && digit(3), 4),
        // (?P<m>1[0-2]|0[1-9]|[1-9])
        Piece::Month => {
            alt(is(0, "1") && is(1, "012"), 2);
            alt(is(0, "0") && is(1, "123456789"), 2);
            alt(is(0, "123456789"), 1);
        }
        // (?P<d>3[0-1]|[1-2]\d|0[1-9]|[1-9]| [1-9])
        Piece::Day => {
            alt(is(0, "3") && is(1, "01"), 2);
            alt(is(0, "12") && digit(1), 2);
            alt(is(0, "0") && is(1, "123456789"), 2);
            alt(is(0, "123456789"), 1);
            alt(is(0, " ") && is(1, "123456789"), 2);
        }
        // (?P<H>2[0-3]|[0-1]\d|\d)
        Piece::Hour => {
            alt(is(0, "2") && is(1, "0123"), 2);
            alt(is(0, "01") && digit(1), 2);
            alt(digit(0), 1);
        }
        // (?P<M>[0-5]\d|\d)
        Piece::Minute => {
            alt(is(0, "012345") && digit(1), 2);
            alt(digit(0), 1);
        }
        // (?P<S>6[0-1]|[0-5]\d|\d)
        Piece::Second => {
            alt(is(0, "6") && is(1, "01"), 2);
            alt(is(0, "012345") && digit(1), 2);
            alt(digit(0), 1);
        }
        // (?P<f>[0-9]{1,6}): greedy
        Piece::Fraction => {
            let run = s.iter().take(6).take_while(|c| c.is_ascii_digit()).count();
            for len in (1..=run).rev() {
                out.push(len);
            }
        }
        Piece::Literal(c) => alt(
            at(0).is_some_and(|x| x == c || x.to_ascii_uppercase() == c),
            1,
        ),
    }
    out
}

/// The first match of the pieces from `i` on, in backtracking order: each piece's matched length.
fn match_from(pieces: &[Piece], s: &[char], i: usize, taken: &mut Vec<usize>) -> bool {
    let Some((piece, rest)) = pieces.split_first() else {
        return true;
    };
    for len in piece_lengths(*piece, s.get(i..).unwrap_or(&[])) {
        taken.push(len);
        if match_from(rest, s, i + len, taken) {
            return true;
        }
        taken.pop();
    }
    false
}

/// `datetime.strptime(text, "%Y-%m-%dT%H:%M:%S.%fZ")`, as an instant (UTC), or None where Python
/// raises `ValueError` (no match, text left over, a date or time out of range).
fn strptime_token(text: &str) -> Option<Timestamp> {
    let s: Vec<char> = text.chars().collect();
    let mut taken = Vec::new();
    if !match_from(&TOKEN_TIME, &s, 0, &mut taken) || taken.iter().sum::<usize>() != s.len() {
        return None;
    }
    let mut fields: Vec<String> = Vec::new();
    let mut i = 0;
    for (piece, len) in TOKEN_TIME.iter().zip(&taken) {
        let part: String = s.get(i..i + len)?.iter().collect();
        i += len;
        if !matches!(piece, Piece::Literal(_)) {
            fields.push(part);
        }
    }
    let number = |text: &str| -> Option<u32> {
        text.trim_start_matches(' ').chars().try_fold(0u32, |n, c| {
            let d = crate::pyunicode::decimal(c)?;
            n.checked_mul(10)?.checked_add(d)
        })
    };
    let [year, month, day, hour, minute, second, fraction] = fields.as_slice() else {
        return None;
    };
    let mut micro = fraction.clone();
    while micro.chars().count() < 6 {
        micro.push('0');
    }
    Timestamp::from_civil(
        i64::from(number(year)?),
        number(month)?,
        number(day)?,
        number(hour)?,
        number(minute)?,
        number(second)?,
        number(&micro)?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_reads_as_python_s_lenient_decoder() {
        assert_eq!(a2b_base64(b"eyJ2IjoxfQ==").unwrap(), b"{\"v\":1}");
        // characters outside the alphabet are skipped; padding ends the data
        assert_eq!(a2b_base64(b"ey!J2IjoxfQ==garbage").unwrap(), b"{\"v\":1}");
        assert!(a2b_base64(b"eyJ").is_none());
        assert_eq!(base64url_encode(b"{\"v\":1}"), "eyJ2IjoxfQ");
    }

    #[test]
    fn token_times_read_as_strptime_reads_them() {
        let t = |s: &str| strptime_token(s).map(Timestamp::iso_us);
        assert_eq!(
            t("2026-10-28T12:00:00.000000Z").as_deref(),
            Some("2026-10-28T12:00:00.000000Z")
        );
        assert_eq!(
            t("2026-1-5t1:2:3.4z").as_deref(),
            Some("2026-01-05T01:02:03.400000Z")
        );
        assert_eq!(
            t("2026-10- 5T12:00:00.5Z").as_deref(),
            Some("2026-10-05T12:00:00.500000Z")
        );
        assert_eq!(t("2026-10-28T12:00:60.0Z"), None);
        assert_eq!(t("2026-02-30T12:00:00.0Z"), None);
        assert_eq!(t("2026-10-28T12:00:00.1234567Z"), None);
        assert_eq!(t("2026-10-28T12:00:00.0Zx"), None);
        assert_eq!(
            t("\u{662}\u{660}\u{662}\u{666}-10-28T12:00:00.0Z").as_deref(),
            Some("2026-10-28T12:00:00.000000Z")
        );
    }
}
