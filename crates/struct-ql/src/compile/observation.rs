//! The Observation source: Struct QL over the typed Observation tables.
//!
//! Observation events and spans are stored as typed rows (`obs_events`, `obs_spans`) named by a
//! 64-bit encoding ID, with their values in typed slots and their field states in `StatePack`.
//! [`TypedRead`] turns the typed rows back into what today's views hold (rule 1), so every operator,
//! aggregate and result shape reads the same values on both sources; [`skip_reason`] and
//! [`pruning`] skip or narrow the typed read where that is proven (rule 2).
//!
//! The encodings come from PostgreSQL. Reading them, and rerunning a check when their
//! version changed during it (`evaluate.with_current_encodings`), is the caller's: it passes the
//! catalog it read ([`ObservationCatalog::from_encodings`]).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use crate::compile::spans::{Span, DT64};
use crate::compile::sql::Params;
use crate::contract::{Derived, Query, Signal};
use crate::errors::{ConditionError, Fail};
use crate::fields::{resolve, standard, Field, FieldKind};
use crate::json::Json;
use crate::parse::{having_aggregations, Agg, FilterNode, Operands, Value};
use crate::parser::{call, Parser};
use crate::scope::{sql_string as sql_text, Stamp};
use crate::value::ParamValue;

/// `observation.OBSERVATION_ID`: every set of the Observation's bindings a record carries.
pub const OBSERVATION_ID: &str = "struct.observation.id";
/// `observation.SPAN_NAME_FIELD`: the field a span encoding carries a captured name in.
pub const SPAN_NAME_FIELD: &str = "struct.span.name";
pub(crate) const CAPTURE_REFS: &str = "struct.capture.refs";
const FIELD_STATES: &str = "struct.capture.field_states";
/// `observation.CAPTURE_METADATA`.
pub const CAPTURE_METADATA: [&str; 2] = [CAPTURE_REFS, FIELD_STATES];
/// The names every typed record carries before the stamp (when its catalog has one) and after.
const TYPED_COMMON_BEFORE_STAMP: [&str; 4] = [
    "code.function.name",
    "code.file.path",
    "code.line.number",
    "struct.capture.metadata_version",
];
const TYPED_COMMON_AFTER_STAMP: [&str; 2] = [CAPTURE_REFS, FIELD_STATES];
/// `observation.READ_CUTOFF_DAYS`: no typed row older than this is read.
pub const READ_CUTOFF_DAYS: i64 = 30;
const STATES: [&str; 9] = [
    "captured",
    "missing",
    "null",
    "type_mismatch",
    "blocked_read",
    "limit_exceeded",
    "redacted",
    "invalid_string",
    "truncated",
];
const STATE_BITS: u32 = 4;
const TRUNCATED: usize = 8;
/// The codec's `MAX_FIELD_STATES_BYTES`: a record's `struct.capture.field_states` text past this
/// many UTF-8 bytes is left out, as OTLP leaves it out.
const MAX_FIELD_STATES_BYTES: usize = 16 * 1024;
/// The most states a span's merged field-state map holds before it is left out.
const MAX_SPAN_FIELD_STATES: usize = 128;
/// The fields at the head of an encoding: `StatePack` is a UInt32 with 4 bits a field, and their
/// values sit in the numbered slot columns.
const HEAD_FIELDS: usize = 8;
/// A record's `TailStates` when no read encoding has a field after the eighth: the read then names
/// no tail column, so it also runs on tables created before the tail columns existed.
const NO_TAIL_STATES: &str = "CAST([], 'Array(UInt8)')";

/// Whether the telemetry tables a reader queries have the tail columns (`TailStates`,
/// `TailInts`, `TailFloats`, `TailBools`, `TailStrs`), which migration 0042 adds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TailColumns {
    /// The tables have them: encodings of up to [`MAX_TYPED_FIELDS`] fields are read.
    #[default]
    Available,
    /// The tables predate them: as before the tail existed, an encoding of more than 8 fields is
    /// left out of the catalog with a warning, and no read names a tail column.
    Absent,
}

static TAIL_COLUMNS_ABSENT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Set, for this process, whether the tables have the tail columns: what
/// [`ObservationCatalog::from_encodings`] reads catalogs for. A reader whose tables have not run
/// migration 0042 sets [`TailColumns::Absent`] once at startup; the default is
/// [`TailColumns::Available`].
pub fn set_tail_columns(columns: TailColumns) {
    TAIL_COLUMNS_ABSENT.store(
        columns == TailColumns::Absent,
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// What [`set_tail_columns`] last set, [`TailColumns::Available`] by default.
pub fn tail_columns() -> TailColumns {
    if TAIL_COLUMNS_ABSENT.load(std::sync::atomic::Ordering::Relaxed) {
        TailColumns::Absent
    } else {
        TailColumns::Available
    }
}
/// A statement a typed read makes longer than this is built again with its attributes read from
/// lists of numbers ([`Wide`]): a quarter of ClickHouse's default 256 KiB `max_query_size`, so
/// what the lists leave (named attributes, catalog joins, the statement around the relation) keeps
/// it well below.
const LIST_STATEMENT_BYTES: usize = 256 * 1024 / 4;
/// The grouped column a wide map's merged entries travel in, by rank.
const WIDE_COLUMN: &str = "__wide";
/// `MAX_TYPED_FIELDS`: the most fields a typed row holds. Fields after the head sit in the tail
/// columns. The codec's 128 attributes, less the 3 code location and 4 capture metadata
/// attributes every native record also carries.
pub const MAX_TYPED_FIELDS: usize = 121;
const ZERO_TRACE: &str = "unhex('00000000000000000000000000000000')";
const ZERO_SPAN: &str = "unhex('0000000000000000')";
const MAP: &str = "Map(String, String)";
const EMPTY: &str = "''";
const HTTP_STATUS_CODE_KEYS: [&str; 2] = ["http.response.status_code", "http.status_code"];
const ENVIRONMENT_KEYS: [&str; 2] = ["deployment.environment.name", "deployment.environment"];
const NEVER_ABSENT_PREFIXES: [&str; 2] = ["struct.capture.", "resource."];
const SPECIAL: [&str; 4] = [
    OBSERVATION_ID,
    "log.record.uid",
    "scope.name",
    "scope.version",
];
/// `TYPED_ROW_ID`: a typed event's row ID, the same expression shape as today's `ROW_HASH`.
pub const TYPED_ROW_ID: &str =
    "lower(hex(cityHash64(r.o_EncodingId, r.o_Timestamp, r.o_BatchSeed, r.o_Position)))";
const RAW_EVENT_COLUMNS: [&str; 14] = [
    "Timestamp",
    "ServiceName",
    "EncodingId",
    "BindingId",
    "ResourceId",
    "TraceId",
    "SpanId",
    "TraceFlags",
    "EnclosingSpanId",
    "BatchSeed",
    "Position",
    "StatePack",
    "TailStates",
    "IngestedAt",
];
const RAW_SPAN_COLUMNS: [&str; 20] = [
    "Timestamp",
    "ServiceName",
    "EncodingId",
    "BindingId",
    "ResourceId",
    "Contribution",
    "Contributions",
    "Duration",
    "TraceId",
    "SpanId",
    "ParentSpanId",
    "TraceFlags",
    "TraceState",
    "StatusCode",
    "StatusMessage",
    "Completion",
    "ContributionCompletion",
    "StatePack",
    "TailStates",
    "IngestedAt",
];
const LINK_COLUMNS: [&str; 4] = [
    "`Links.TraceId`",
    "`Links.SpanId`",
    "`Links.TraceState`",
    "`Links.Attributes`",
];
const SLOT_COLUMNS: [&str; 25] = [
    "Int1", "Int2", "Int3", "Int4", "Int5", "Int6", "Int7", "Int8", "Float1", "Float2", "Float3",
    "Float4", "Float5", "Float6", "Float7", "Float8", "Bools", "Str1", "Str2", "Str3", "Str4",
    "Str5", "Str6", "Str7", "Str8",
];
/// The tail's value columns, one array element per tail field of the type, in field order. Each
/// tail field's state is its element of `TailStates`.
const TAIL_COLUMNS: [&str; 4] = ["TailInts", "TailFloats", "TailBools", "TailStrs"];
const RESOURCE_COLUMNS: [&str; 6] = [
    "ResourceAttributes",
    "ScopeName",
    "ScopeVersion",
    "ResourceSchemaUrl",
    "ScopeSchemaUrl",
    "ScopeAttributes",
];
const LOG_RELATION_COLUMNS: [&str; 11] = [
    "EventName",
    "SeverityText",
    "SeverityNumber",
    "ResourceAttributes",
    "ScopeName",
    "ScopeVersion",
    "LogAttributes",
    "ResourceSchemaUrl",
    "ScopeSchemaUrl",
    "ScopeAttributes",
    "RowId",
];
const TRACE_RELATION_COLUMNS: [&str; 9] = [
    "SpanKind",
    "ResourceAttributes",
    "ScopeName",
    "ScopeVersion",
    "SpanAttributes",
    "ResourceSchemaUrl",
    "ScopeSchemaUrl",
    "ScopeAttributes",
    "Links",
];

/// `_CODE_COLUMNS`: the binding catalog's code location columns.
fn code_column(name: &str) -> Option<&'static str> {
    match name {
        "code.function.name" => Some("CodeFunctionName"),
        "code.file.path" => Some("CodeFilePath"),
        "code.line.number" => Some("CodeLineNumber"),
        _ => None,
    }
}

fn typed_record_names(signal: Signal, stamp: Option<&Stamp>) -> Vec<&str> {
    let mut out: Vec<&str> = TYPED_COMMON_BEFORE_STAMP.to_vec();
    out.extend(stamp.map(|s| s.attribute.as_str()));
    out.extend(TYPED_COMMON_AFTER_STAMP);
    match signal {
        Signal::Logs => out.extend(["log.record.uid", "struct.capture.enclosing_span_id"]),
        _ => out.extend([
            "struct.capture.completion",
            "struct.capture.completion_reason",
        ]),
    }
    out
}

fn kind_value(text: &str) -> Option<&'static str> {
    Some(match text {
        "server" => "Server",
        "client" => "Client",
        "internal" => "Internal",
        "producer" => "Producer",
        "consumer" => "Consumer",
        "unspecified" => "Unspecified",
        _ => return None,
    })
}

// ------------------------------------------------------------------------------------ encodings

/// `observation.EncodedField`: a captured field of an encoding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncodedField {
    pub name: String,
    /// `int`, `float`, `bool` or `string`.
    pub kind: String,
    /// 0-based position in the field order: its state's 4 bits in `StatePack` for the first 8,
    /// element `position - 7` of `TailStates` after them.
    pub position: usize,
    /// `Int3`, `Float1`, `Str2`, or `Bools.2` for bit 2; after the head, the tail column's
    /// element, from 1: `TailInts.2`, `TailStrs.1`.
    pub slot: String,
}

/// `observation.ObservationEncoding`: one encoding as the compiler reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservationEncoding {
    /// ClickHouse's `EncodingId`.
    pub number: u64,
    pub signal: Signal,
    pub definition_id: String,
    pub output_id: String,
    pub event_name: String,
    pub severity_text: String,
    pub severity_number: i64,
    /// Today's stored text (`Server`, ...); empty for a `span_update`.
    pub span_kind: String,
    pub span_name_literal: String,
    /// Position of the captured field the span's name is taken from, or -1.
    pub span_name_field: i64,
    pub fields: Vec<EncodedField>,
    /// name -> the text today's exporter stores.
    pub statics: Vec<(String, String)>,
}

impl ObservationEncoding {
    fn blank(number: u64, signal: Signal) -> ObservationEncoding {
        ObservationEncoding {
            number,
            signal,
            definition_id: String::new(),
            output_id: String::new(),
            event_name: String::new(),
            severity_text: String::new(),
            severity_number: 0,
            span_kind: String::new(),
            span_name_literal: String::new(),
            span_name_field: -1,
            fields: Vec::new(),
            statics: Vec::new(),
        }
    }

    /// The captured fields that are attributes: all but a span name's carrier.
    pub fn attribute_fields(&self) -> impl Iterator<Item = &EncodedField> {
        self.fields.iter().filter(|f| f.name != SPAN_NAME_FIELD)
    }

    pub fn captured(&self, name: &str) -> Option<&EncodedField> {
        self.attribute_fields().find(|f| f.name == name)
    }

    pub fn static_value(&self, name: &str) -> Option<&str> {
        self.statics
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn attribute_names(&self) -> impl Iterator<Item = &str> {
        self.attribute_fields()
            .map(|f| f.name.as_str())
            .chain(self.statics.iter().map(|(k, _)| k.as_str()))
    }

    pub fn names(&self) -> BTreeSet<String> {
        self.attribute_names().map(str::to_owned).collect()
    }

    fn has_any(&self, names: &[&str]) -> bool {
        names
            .iter()
            .any(|n| self.captured(n).is_some() || self.static_value(n).is_some())
    }

    /// The value columns the fields use: the slots, and each tail column holding a field.
    fn slots(&self) -> BTreeSet<String> {
        self.fields
            .iter()
            .map(|f| match f.slot.split_once('.') {
                Some((column, _)) => column.to_string(),
                None => f.slot.clone(),
            })
            .collect()
    }
}

/// Why a stored definition makes Python's catalog read raise (anything but the `ValueError`,
/// `KeyError` and `TypeError` that leave one encoding out): the exception's class name, and the
/// encodings left out before it (Python logged them before it raised).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogReadError {
    pub class: String,
    pub skipped: Vec<SkippedEncoding>,
}

/// An encoding `observation._readable` leaves out of the catalog with a warning, because the typed
/// rows can't hold it. The caller logs [`SkippedEncoding::warning`] at WARNING when it reads the
/// catalog, as Python logs it each time it reads the encodings (once per encoding version:
/// `ObservationCatalogs` keeps the catalog until the version changes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkippedEncoding {
    /// The encoding's ID, as listed.
    pub id: String,
    pub reason: SkipReason,
}

/// Why typed rows can't hold an encoding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SkipReason {
    /// Reading the definition raised `ValueError`, `KeyError` or `TypeError`: Python's `str()` of
    /// it, such as `more than 8 fields of one type` or `unknown field type 'bytes'`.
    Unreadable(String),
    /// More fields than a typed row holds: how many.
    TooManyFields(usize),
    /// More than 8 fields where the tables have no tail columns ([`TailColumns::Absent`]): how
    /// many.
    NoTailColumns(usize),
    /// The definition isn't JSON this crate reads: Python's `JSONDecodeError` text where Python
    /// can't read it either. What Python reads and [`Json::parse`] refuses (`NaN`, the infinities, a
    /// lone surrogate, an integer past 128 bits, nesting past 128 levels) has this port's message
    /// instead, and Python would read that encoding. Publication stores none of these: it writes
    /// `json.dumps` of a definition it checked.
    NotJson(String),
}

impl SkippedEncoding {
    /// The line `_readable` logs: `Observation encoding <the ID's first 16 characters> can't be read
    /// as typed rows (<reason>)`, or `... has <n> fields; typed rows hold 8`.
    pub fn warning(&self) -> String {
        let id: String = self.id.chars().take(16).collect();
        match &self.reason {
            SkipReason::Unreadable(why) | SkipReason::NotJson(why) => {
                format!("Observation encoding {id} can't be read as typed rows ({why})")
            }
            SkipReason::TooManyFields(n) => format!(
                "Observation encoding {id} has {n} fields; typed rows hold {MAX_TYPED_FIELDS}"
            ),
            SkipReason::NoTailColumns(n) => {
                format!("Observation encoding {id} has {n} fields; typed rows hold {HEAD_FIELDS}")
            }
        }
    }
}

/// What reading one definition gave: an encoding, nothing (a kind the compiler doesn't read), or
/// an encoding `_readable` logs and leaves out.
enum Readable {
    Encoding(Box<ObservationEncoding>),
    NotTyped,
    Skipped(SkipReason),
}

/// `observation.assign_slots`: among the first 8 fields, the j-th field of a type goes to slot j
/// of that type (from 1) and booleans use bits 0 to 7 of `Bools`. After them, the j-th of a type
/// goes to element j of its tail column. Err: Python's `ValueError`.
pub fn assign_slots(fields: &[(String, String)]) -> Result<Vec<EncodedField>, String> {
    let mut slots = Slots::default();
    fields
        .iter()
        .enumerate()
        .map(|(position, (name, kind))| slots.assign(position, name, kind))
        .collect()
}

/// How many fields of each type `assign_slots` has placed in the head, then in the tail.
#[derive(Default)]
struct Slots {
    ints: usize,
    floats: usize,
    bools: usize,
    strings: usize,
    tail_ints: usize,
    tail_floats: usize,
    tail_bools: usize,
    tail_strings: usize,
    /// Tables without tail columns ([`TailColumns::Absent`]): every field takes a head slot, as
    /// before the tail existed.
    head_only: bool,
}

impl Slots {
    /// The next field, of type `kind`. Err: Python's `ValueError`.
    fn assign(&mut self, position: usize, name: &str, kind: &str) -> Result<EncodedField, String> {
        if position >= HEAD_FIELDS && !self.head_only {
            let (count, column) = match kind {
                "int" => (&mut self.tail_ints, "TailInts"),
                "float" => (&mut self.tail_floats, "TailFloats"),
                "bool" => (&mut self.tail_bools, "TailBools"),
                "string" => (&mut self.tail_strings, "TailStrs"),
                other => {
                    return Err(format!(
                        "unknown field type {}",
                        crate::pyfmt::str_repr(other)
                    ))
                }
            };
            *count += 1;
            return Ok(EncodedField {
                name: name.to_string(),
                kind: kind.to_string(),
                position,
                slot: format!("{column}.{count}"),
            });
        }
        let count = match kind {
            "int" => &mut self.ints,
            "float" => &mut self.floats,
            "bool" => &mut self.bools,
            "string" => &mut self.strings,
            other => {
                return Err(format!(
                    "unknown field type {}",
                    crate::pyfmt::str_repr(other)
                ))
            }
        };
        *count += 1;
        if *count > 8 {
            return Err("more than 8 fields of one type".into());
        }
        let slot = match kind {
            "int" => format!("Int{count}"),
            "float" => format!("Float{count}"),
            "string" => format!("Str{count}"),
            _ => format!("Bools.{}", *count - 1),
        };
        Ok(EncodedField {
            name: name.to_string(),
            kind: kind.to_string(),
            position,
            slot,
        })
    }
}

/// `observation.float_text`: a double in the collector's text (Go's JSON float form): shortest
/// round-trip digits, fixed notation from 1e-6 up to 1e21, else exponent form (`1e+21`, `1e-7`).
pub fn float_text(value: f64) -> String {
    if value.is_nan() {
        return "NaN".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0" } else { "0" }.into();
    }
    let (negative, digits, exponent) = crate::pyfmt::shortest_digits(value);
    let sign = if negative { "-" } else { "" };
    let magnitude = value.abs();
    if (1e-6..1e21).contains(&magnitude) {
        // Fixed notation of the digits, the first one at 10^exponent.
        let n = digits.len() as i32;
        let text = if exponent >= n - 1 {
            format!("{digits}{}", "0".repeat((exponent - (n - 1)) as usize))
        } else if exponent >= 0 {
            let (int_part, frac) = digits.split_at((exponent + 1) as usize);
            format!("{int_part}.{frac}")
        } else {
            format!("0.{}{digits}", "0".repeat((-exponent - 1) as usize))
        };
        return format!("{sign}{text}");
    }
    let mut chars = digits.chars();
    let first = chars.next().unwrap_or('0');
    let rest: String = chars.collect();
    let mantissa = if rest.is_empty() {
        first.to_string()
    } else {
        format!("{first}.{rest}")
    };
    let mut places = format!("{:02}", exponent.unsigned_abs());
    if exponent < 0 && places.len() == 2 && places.starts_with('0') {
        places = places.split_off(1);
    }
    let power_sign = if exponent >= 0 { "+" } else { "-" };
    format!("{sign}{mantissa}e{power_sign}{places}")
}

/// `observation.static_text`: a static attribute's value as today's exporter stores it. Err: the
/// `ValueError` or `TypeError` Python's `float()` raises, as `str()` of it.
fn static_text(kind: &Json, value: &Json) -> Result<String, String> {
    match kind {
        Json::Str(k) if k == "bool" => Ok(if value.truthy() { "true" } else { "false" }.into()),
        Json::Str(k) if k == "float" => {
            let x = match value {
                Json::Int(i) => *i as f64,
                Json::Float(f) => *f,
                Json::Bool(b) => f64::from(u8::from(*b)),
                Json::Str(s) => crate::pyfmt::parse_float(s).ok_or_else(|| {
                    format!(
                        "could not convert string to float: {}",
                        crate::pyfmt::str_repr(s)
                    )
                })?,
                other => {
                    return Err(format!(
                        "float() argument must be a string or a real number, not '{}'",
                        other.py_type()
                    ))
                }
            };
            Ok(float_text(x))
        }
        _ => Ok(value.py_str()),
    }
}

/// `encoding.encoding_number`: the ID's first 8 bytes, little-endian. Err:
/// Python's `ValueError` text.
fn encoding_number(encoding_id: &str) -> Result<u64, String> {
    // bytes.fromhex: pairs of hex digits, ASCII whitespace allowed between pairs. Text with a
    // character past ASCII fails at the first such character, wherever another error is.
    let invalid =
        |at: usize| format!("non-hexadecimal number found in fromhex() arg at position {at}");
    let chars: Vec<char> = encoding_id.chars().collect();
    if let Some(at) = chars.iter().position(|c| !c.is_ascii()) {
        return Err(invalid(at));
    }
    let mut raw: Vec<u8> = Vec::new();
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        if matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c') {
            i += 1;
            continue;
        }
        let hi = c.to_digit(16).ok_or_else(|| invalid(i))?;
        let lo = chars
            .get(i + 1)
            .and_then(|c| c.to_digit(16))
            .ok_or_else(|| invalid(i + 1))?;
        raw.push((hi * 16 + lo) as u8);
        i += 2;
    }
    if raw.len() != 32 {
        return Err("An encoding ID is 32 bytes of lowercase hex".into());
    }
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(raw.get(..8).unwrap_or(&[0; 8]));
    Ok(u64::from_le_bytes(bytes))
}

fn get<'a>(object: &'a Json, key: &str) -> Option<&'a Json> {
    match object {
        Json::Object(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
        _ => None,
    }
}

const STRING_INDICES: &str = "string indices must be integers, not 'str'";

/// The items of `definition.get(key, [])`, each of which Python then indexes by a text
/// (`f["name"]`). A non-empty dict or text yields texts, which can't be indexed so. Err: Python's
/// `TypeError` text.
fn py_items(value: Option<&Json>) -> Result<&[Json], String> {
    match value {
        None => Ok(&[]),
        Some(Json::Array(items)) => Ok(items),
        Some(Json::Object(entries)) if entries.is_empty() => Ok(&[]),
        Some(Json::Str(text)) if text.is_empty() => Ok(&[]),
        Some(Json::Object(_) | Json::Str(_)) => Err(STRING_INDICES.into()),
        Some(other) => Err(format!("'{}' object is not iterable", other.py_type())),
    }
}

/// `item[key]`. Err: Python's `KeyError` (whose text is the key's repr) or `TypeError` text.
fn py_index<'a>(item: &'a Json, key: &str) -> Result<&'a Json, String> {
    match item {
        Json::Object(_) => get(item, key).ok_or_else(|| crate::pyfmt::str_repr(key)),
        Json::Str(_) => Err(STRING_INDICES.into()),
        Json::Array(_) => Err("list indices must be integers or slices, not str".into()),
        other => Err(format!("'{}' object is not subscriptable", other.py_type())),
    }
}

/// A field type `assign_slots` can look up. Err: Python's `TypeError` (a list or dict can't be
/// a dict key) or `ValueError` text.
fn field_type(kind: &Json) -> Result<&str, String> {
    match kind {
        Json::Str(k) => Ok(k),
        Json::Array(_) | Json::Object(_) => Err(format!("unhashable type: '{}'", kind.py_type())),
        Json::Float(f) => Err(format!(
            "unknown field type {}",
            crate::pyfmt::float_repr(*f)
        )),
        Json::Int(i) => Err(format!("unknown field type {i}")),
        Json::Bool(true) => Err("unknown field type True".into()),
        Json::Bool(false) => Err("unknown field type False".into()),
        Json::Null => Err("unknown field type None".into()),
    }
}

/// `observation.encoding_from_definition` wrapped by `_readable`, step by step in Python's order,
/// so an encoding left out has the reason Python logs.
fn readable(
    encoding_id: &str,
    definition_json: &str,
    columns: TailColumns,
) -> Result<Readable, CatalogReadError> {
    let fail = |class: &str| CatalogReadError {
        class: class.to_string(),
        skipped: Vec::new(),
    };
    let skip = |why: String| Ok(Readable::Skipped(SkipReason::Unreadable(why)));
    let definition = match Json::parse(definition_json) {
        Ok(d) => d,
        Err(e) => return Ok(Readable::Skipped(SkipReason::NotJson(e))),
    };
    let Json::Object(_) = definition else {
        return Err(fail("AttributeError")); // `definition.get` on a list or a scalar
    };
    let kind = get(&definition, "kind");
    // `assign_slots([(f["name"], f["type"]) for f in definition.get("fields", [])])`: every pair
    // first, then the slots. Python keeps a name that isn't text, which this port can't hold: such
    // an encoding is refused once nothing else would leave it out.
    let mut pairs = Vec::new();
    let items = match py_items(get(&definition, "fields")) {
        Ok(items) => items,
        Err(why) => return skip(why),
    };
    for f in items {
        let name = match py_index(f, "name") {
            Ok(n) => n,
            Err(why) => return skip(why),
        };
        match py_index(f, "type") {
            Ok(t) => pairs.push((name, t)),
            Err(why) => return skip(why),
        }
    }
    let mut names_are_text = true;
    let mut slots = Slots {
        head_only: columns == TailColumns::Absent,
        ..Slots::default()
    };
    let mut fields = Vec::with_capacity(pairs.len());
    for (position, (name, kind)) in pairs.into_iter().enumerate() {
        let kind = match field_type(kind) {
            Ok(k) => k,
            Err(why) => return skip(why),
        };
        let name = match name {
            Json::Str(n) => n.as_str(),
            _ => {
                names_are_text = false;
                ""
            }
        };
        match slots.assign(position, name, kind) {
            Ok(field) => fields.push(field),
            Err(why) => return skip(why),
        }
    }
    let mut statics = Vec::new();
    let items = match py_items(get(&definition, "static")) {
        Ok(items) => items,
        Err(why) => return skip(why),
    };
    for item in items {
        let looked_up = py_index(item, "name").and_then(|name| {
            let kind = py_index(item, "type")?;
            let value = py_index(item, "value")?;
            Ok((name, static_text(kind, value)?))
        });
        match looked_up {
            Ok((Json::Str(name), text)) => statics.push((name.clone(), text)),
            Ok(_) => names_are_text = false,
            Err(why) => return skip(why),
        }
    }
    let number = match encoding_number(encoding_id) {
        Ok(n) => n,
        Err(why) => return skip(why),
    };
    let signal = match kind {
        Some(Json::Str(k)) if k == "event" => Signal::Logs,
        Some(Json::Str(k)) if k == "span" => Signal::Traces,
        _ => return Ok(Readable::NotTyped),
    };
    let mut e = ObservationEncoding::blank(number, signal);
    e.definition_id = text_of_key(&definition, "definition_id");
    e.output_id = text_of_key(&definition, "output_id");
    e.fields = fields;
    e.statics = statics;
    let text_of = |key: &str| text_of_key(&definition, key);
    if signal == Signal::Logs {
        let severity = get(&definition, "severity")
            .map_or("INFO".to_string(), Json::py_str)
            .to_uppercase();
        e.event_name = text_of("event_name");
        e.severity_number = match severity.as_str() {
            "TRACE" => 1,
            "DEBUG" => 5,
            "INFO" => 9,
            "WARN" => 13,
            "ERROR" => 17,
            "FATAL" => 21,
            _ => 0,
        };
        e.severity_text = severity;
    } else {
        let name = match get(&definition, "span_name") {
            Some(n) if n.truthy() => n.clone(),
            _ => Json::Object(Vec::new()),
        };
        let Json::Object(_) = name else {
            return Err(fail("AttributeError"));
        };
        let field = get(&name, "field");
        e.span_name_field = e
            .fields
            .iter()
            .find(|f| matches!(field, Some(Json::Str(n)) if *n == f.name))
            .map_or(-1, |f| f.position as i64);
        e.span_name_literal = get(&name, "literal").map_or(String::new(), Json::py_str);
        e.span_kind = match get(&definition, "span_kind") {
            None | Some(Json::Null) => String::new(),
            Some(stated) => {
                let text = stated.py_str();
                let lower = text.to_lowercase();
                let key = lower.strip_prefix("span_kind_").unwrap_or(&lower);
                kind_value(key).map_or(text.clone(), str::to_string)
            }
        };
    }
    if e.fields.len() > MAX_TYPED_FIELDS {
        return Ok(Readable::Skipped(SkipReason::TooManyFields(e.fields.len())));
    }
    if columns == TailColumns::Absent && e.fields.len() > HEAD_FIELDS {
        return Ok(Readable::Skipped(SkipReason::NoTailColumns(e.fields.len())));
    }
    if !names_are_text {
        return Err(fail("UnsupportedFieldName"));
    }
    Ok(Readable::Encoding(Box::new(e)))
}

/// `str(definition.get(key, ""))`.
fn text_of_key(definition: &Json, key: &str) -> String {
    get(definition, key).map_or(String::new(), Json::py_str)
}

/// `observation.ObservationCatalog`: the encodings at one encoding version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservationCatalog {
    pub version: i64,
    /// Shared, so a run that stamps the catalog for its scope copies no encoding.
    pub encodings: std::sync::Arc<Vec<ObservationEncoding>>,
    /// What every typed record carries besides its encoded fields, read from a setting; set by
    /// the run from its scope ([`crate::scope::ReadScope::stamp`]).
    pub stamp: Option<Stamp>,
}

impl ObservationCatalog {
    /// `EMPTY_CATALOG`: version 0 has no encodings (none are read).
    pub fn empty() -> ObservationCatalog {
        ObservationCatalog {
            version: 0,
            encodings: std::sync::Arc::new(Vec::new()),
            stamp: None,
        }
    }

    /// This catalog, its typed records stamped with `stamp`.
    pub fn with_stamp(&self, stamp: Option<Stamp>) -> ObservationCatalog {
        ObservationCatalog {
            version: self.version,
            encodings: std::sync::Arc::clone(&self.encodings),
            stamp,
        }
    }

    /// `ObservationCatalogs.load` after its reads: the encodings the owner's version listed, each
    /// `(encoding ID, definition JSON)`. One the typed rows can't hold is left out of the catalog and
    /// returned beside it, in order, for the caller to log ([`SkippedEncoding::warning`]) as Python
    /// does; a kind the compiler doesn't read is left out quietly. Err: a definition that makes
    /// Python's read raise, by the exception's class (the caller fails the check with
    /// `encodings_unavailable_text_in`), with the encodings left out before it.
    /// Encodings are read for the tables [`set_tail_columns`] describes.
    pub fn from_encodings(
        version: i64,
        encodings: &[(String, String)],
    ) -> Result<(ObservationCatalog, Vec<SkippedEncoding>), CatalogReadError> {
        Self::from_encodings_for(version, encodings, tail_columns())
    }

    /// [`ObservationCatalog::from_encodings`] for tables with or without the tail columns.
    pub fn from_encodings_for(
        version: i64,
        encodings: &[(String, String)],
        columns: TailColumns,
    ) -> Result<(ObservationCatalog, Vec<SkippedEncoding>), CatalogReadError> {
        if version == 0 {
            return Ok((ObservationCatalog::empty(), Vec::new()));
        }
        let mut out = Vec::new();
        let mut skipped = Vec::new();
        for (id, definition) in encodings {
            match readable(id, definition, columns) {
                Ok(Readable::Encoding(e)) => out.push(*e),
                Ok(Readable::NotTyped) => {}
                Ok(Readable::Skipped(reason)) => skipped.push(SkippedEncoding {
                    id: id.clone(),
                    reason,
                }),
                Err(e) => return Err(CatalogReadError { skipped, ..e }),
            }
        }
        Ok((
            ObservationCatalog {
                version,
                encodings: std::sync::Arc::new(out),
                stamp: None,
            },
            skipped,
        ))
    }

    fn for_signal(&self, signal: Signal) -> impl Iterator<Item = &ObservationEncoding> {
        self.encodings.iter().filter(move |e| e.signal == signal)
    }

    fn has_encodings(&self, signal: Signal) -> bool {
        self.for_signal(signal).next().is_some()
    }

    pub fn of(&self, signal: Signal) -> Vec<&ObservationEncoding> {
        self.for_signal(signal).collect()
    }

    /// Every captured and static name of the signal's encodings, aliases included.
    pub fn names(&self, signal: Signal) -> BTreeSet<String> {
        // Many encodings share the same keys. Copy each distinct name only once.
        let mut names = BTreeSet::new();
        for encoding in self.for_signal(signal) {
            names.extend(encoding.attribute_names());
        }
        if signal == Signal::Traces && HTTP_STATUS_CODE_KEYS.iter().any(|k| names.contains(*k)) {
            names.extend(HTTP_STATUS_CODE_KEYS.iter().copied());
        }
        names.into_iter().map(str::to_owned).collect()
    }

    /// One signal's part of `catalog.load_typed_names`: the names its typed records carry, every
    /// captured and static name of its encodings (aliases included) and the names every typed
    /// record of the signal has (`TYPED_RECORD_NAMES`, the stamp's attribute among them only when
    /// the catalog is stamped); empty without encodings of the signal.
    pub fn record_names(&self, signal: Signal) -> BTreeSet<String> {
        if !self.has_encodings(signal) {
            return BTreeSet::new();
        }
        let mut names = self.names(signal);
        names.extend(
            typed_record_names(signal, self.stamp.as_ref())
                .into_iter()
                .map(str::to_string),
        );
        names
    }

    fn with_name(&self, signal: Signal, names: &[&str]) -> Vec<&ObservationEncoding> {
        self.for_signal(signal)
            .filter(|e| e.has_any(names))
            .collect()
    }
}

/// `errors.ENCODINGS_UNAVAILABLE` and `_encodings_read`'s text for a read that raised `class`, in
/// `words`.
pub fn encodings_unavailable_text_in(words: &crate::scope::Words, class: &str) -> String {
    format!(
        "Observation encodings unavailable: the {}'s Observation encodings couldn't be read ({class})",
        words.place
    )
}

/// `with_current_encodings`' text when every attempt saw a new publish before the deadline.
pub const PUBLISHED_DURING_EVERY_ATTEMPT: &str =
    "Observation encodings unavailable: an Observation was published during every attempt of this read; try again";

// ------------------------------------------------------------------------------------ SQL pieces

/// `observation.float_text_sql`.
fn float_text_sql(value: &str) -> String {
    format!(
        "multiIf(isNaN({value}), 'NaN', isInfinite({value}), if({value} > 0, 'Infinity', '-Infinity'), replaceRegexpOne(toString({value}), 'e([0-9])', 'e+\\\\1'))"
    )
}

fn slot_text_sql(slot: &str, row: &str) -> String {
    if let Some((column, element)) = slot.split_once('.').filter(|(c, _)| c.starts_with("Tail")) {
        let value = format!("{row}.o_{column}[{element}]");
        return match column {
            "TailInts" => format!("toString({value})"),
            "TailFloats" => float_text_sql(&value),
            "TailBools" => format!("if({value}, 'true', 'false')"),
            _ => value,
        };
    }
    if let Some(bit) = slot.strip_prefix("Bools.") {
        return format!("if(bitTest({row}.o_Bools, {bit}), 'true', 'false')");
    }
    let column = format!("{row}.o_{slot}");
    if slot.starts_with("Int") {
        return format!("toString({column})");
    }
    if slot.starts_with("Float") {
        return float_text_sql(&column);
    }
    column
}

fn state_sql(position: usize, row: &str) -> String {
    if position >= HEAD_FIELDS {
        return format!(
            "toUInt32({row}.o_TailStates[{}])",
            position - HEAD_FIELDS + 1
        );
    }
    format!(
        "bitAnd(bitShiftRight({row}.o_StatePack, {}), {})",
        STATE_BITS as usize * position,
        (1u32 << STATE_BITS) - 1
    )
}

/// The bytes a state's text takes in the field-state map, quotes included, by state code.
fn state_text_len(code: usize) -> usize {
    json_string(&STATES.get(code).map_or(code.to_string(), |s| s.to_string())).len()
}

/// Whether a record's field-state map is within [`MAX_FIELD_STATES_BYTES`], as SQL; `None` when
/// no combination of the fields' states can pass it. The map is `{` and `}` around one
/// `"name":"state"` entry per field with a state, joined by commas.
fn field_states_fit_sql(attributes: &[&EncodedField], row: &str) -> Option<String> {
    let codes = 1usize << STATE_BITS;
    let longest = (1..codes).map(state_text_len).max().unwrap_or(0);
    let entry = |f: &EncodedField| json_string(&f.name).len() + 2;
    let most: usize = 1 + attributes.iter().map(|f| entry(f) + longest).sum::<usize>();
    if most <= MAX_FIELD_STATES_BYTES {
        return None;
    }
    let lens: Vec<String> = (0..codes)
        .map(|code| if code == 0 { 0 } else { state_text_len(code) }.to_string())
        .collect();
    let lens = format!("[{}]", lens.join(", "));
    let terms: Vec<String> = attributes
        .iter()
        .map(|f| {
            let state = state_sql(f.position, row);
            format!("if({state} != 0, {} + {lens}[{state} + 1], 0)", entry(f))
        })
        .collect();
    Some(format!(
        "(1 + {} <= {MAX_FIELD_STATES_BYTES})",
        terms.join(" + ")
    ))
}

fn has_value_sql(position: usize, row: &str) -> String {
    format!("({} IN (0, {TRUNCATED}))", state_sql(position, row))
}

/// `observation._lit`.
fn lit(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// `_CONSTANT.fullmatch`: a string literal as [`lit`] writes it, or an integer.
fn is_constant(v: &str) -> bool {
    let bytes = v.as_bytes();
    if let Some(body) = v.strip_prefix('\'').and_then(|b| b.strip_suffix('\'')) {
        if bytes.len() < 2 {
            return false;
        }
        let mut chars = body.chars();
        while let Some(c) = chars.next() {
            match c {
                '\\' => {
                    if chars.next().is_none() {
                        return false;
                    }
                }
                '\'' => return false,
                _ => {}
            }
        }
        return true;
    }
    let digits = v.strip_prefix('-').unwrap_or(v);
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
}

/// A large discovery read can project the same encoding lists for the value and presence
/// of every field, in both arms of a span merge. Bind each distinct array just once, from
/// the version-checked definitions. A local replica need not have seen obs_encodings yet.
#[derive(Default)]
struct EncodingArrays<'p> {
    params: Option<&'p Params>,
    bound: Vec<(Vec<ParamValue>, String)>,
}

impl EncodingArrays<'_> {
    fn bind(&mut self, params: &Params, values: Vec<ParamValue>, ty: &str) -> String {
        if let Some((_, sql)) = self.bound.iter().find(|(v, _)| *v == values) {
            return sql.clone();
        }
        // clickhouse-connect sends large parameters as form fields. Keep even quoted,
        // escaped strings below the field size limit, concatenated in their original order.
        let mut parts = Vec::new();
        let mut part = Vec::new();
        let mut bytes = 0;
        for value in &values {
            let size = match value {
                ParamValue::Str(text) => 2 * text.len() + 4,
                _ => 22, // 20 digits of a UInt64 and a separator
            };
            if bytes + size > 96 * 1024 && !part.is_empty() {
                parts.push(params.add(ParamValue::Array(std::mem::take(&mut part)), ty));
                bytes = 0;
            }
            part.push(value.clone());
            bytes += size;
        }
        let last = params.add(ParamValue::Array(part), ty);
        let sql = if parts.is_empty() {
            last
        } else {
            parts.push(last);
            format!("arrayConcat({})", parts.join(", "))
        };
        self.bound.push((values, sql.clone()));
        sql
    }

    fn ids(&mut self, numbers: impl Iterator<Item = u64>) -> String {
        if let Some(params) = self.params {
            let ids = numbers.map(|n| ParamValue::Int(i128::from(n))).collect();
            return self.bind(params, ids, "Array(UInt64)");
        }
        let list: Vec<String> = numbers.map(|n| n.to_string()).collect();
        format!("CAST([{}], 'Array(UInt64)')", list.join(", "))
    }

    /// `values` as an `Array(UInt64)`: bound once when the read binds its arrays.
    fn numbers(&mut self, values: &[usize]) -> String {
        if let Some(params) = self.params {
            let values = values.iter().map(|n| ParamValue::Int(*n as i128)).collect();
            return self.bind(params, values, "Array(UInt64)");
        }
        let items: Vec<String> = values.iter().map(usize::to_string).collect();
        format!("CAST([{}], 'Array(UInt64)')", items.join(", "))
    }

    fn strings(&mut self, texts: impl Iterator<Item = impl AsRef<str>>) -> String {
        if let Some(params) = self.params {
            let values = texts.map(|text| ParamValue::str(text.as_ref())).collect();
            return self.bind(params, values, "Array(String)");
        }
        let values: Vec<_> = texts.map(|text| lit(text.as_ref())).collect();
        format!("[{}]", values.join(", "))
    }

    /// An attribute literal is present even if empty. The bound lookup therefore tests
    /// membership in its ID array independently of the returned text.
    fn field(
        &mut self,
        texts: Vec<(u64, String)>,
        sets: Vec<(u64, String)>,
        literals: Vec<(u64, &str)>,
        row: &str,
    ) -> (String, String) {
        if texts.is_empty() && literals.is_empty() {
            return ("''".into(), "0".into());
        }
        let (text, set) = if !literals.is_empty() {
            let ids = self.ids(literals.iter().map(|(id, _)| *id));
            let values = self.strings(literals.iter().map(|(_, value)| value));
            (
                format!("transform({row}.o_EncodingId, {ids}, {values}, '')"),
                format!("has({ids}, {row}.o_EncodingId)"),
            )
        } else {
            ("''".to_string(), "0".to_string())
        };
        (
            by_encoding(&texts, &text, row, self),
            format!("toUInt8({})", by_encoding(&sets, &set, row, self)),
        )
    }
}

/// The field holding a span encoding's name, when it names spans by a field.
fn span_name_field(e: &ObservationEncoding) -> Option<&EncodedField> {
    e.fields
        .iter()
        .find(|f| e.span_name_field >= 0 && f.position as i64 == e.span_name_field)
}

/// `observation.by_encoding`: the value of `cases` (encoding number, SQL) for a typed row's
/// encoding, else `default`. Encodings whose IDs share their first 8 bytes share a number: the
/// first case for a number is its value.
fn by_encoding(
    cases: &[(u64, String)],
    default: &str,
    row: &str,
    arrays: &mut EncodingArrays,
) -> String {
    if cases.is_empty() {
        return default.to_string();
    }
    let mut seen = BTreeSet::new();
    let cases: Vec<&(u64, String)> = cases.iter().filter(|(n, _)| seen.insert(*n)).collect();
    let column = format!("{row}.o_EncodingId");
    let constants: Vec<&(u64, String)> = cases
        .iter()
        .copied()
        .filter(|(_, v)| is_constant(v))
        .collect();
    let mut shared: Vec<(String, Vec<u64>)> = Vec::new();
    for (n, v) in cases {
        if !is_constant(v) {
            match shared.iter_mut().find(|(e, _)| e == v) {
                Some((_, ids)) => ids.push(*n),
                None => shared.push((v.clone(), vec![*n])),
            }
        }
    }
    let mut otherwise = default.to_string();
    if !constants.is_empty() {
        let values: Vec<&str> = constants.iter().map(|(_, v)| v.as_str()).collect();
        otherwise = format!(
            "transform({column}, {}, [{}], {default})",
            arrays.ids(constants.iter().map(|(n, _)| *n)),
            values.join(", ")
        );
    }
    if shared.is_empty() {
        return otherwise;
    }
    let branches: Vec<String> = shared
        .iter()
        .map(|(expr, ids)| format!("has({}, {column}), {expr}", arrays.ids(ids.iter().copied())))
        .collect();
    format!("multiIf({}, {otherwise})", branches.join(", "))
}

/// Where a [`Wide`] entry's text comes from: a slot of the row, or the encoding's static value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    Int = 1,
    Float = 2,
    Str = 3,
    Bool = 4,
    TailInt = 5,
    TailFloat = 6,
    TailBool = 7,
    TailStr = 8,
    Static = 9,
}

/// A slot's source and its index: the column's number, the bit of `Bools`, or the tail element.
fn slot_source(slot: &str) -> Option<(Source, usize)> {
    let (source, index) = if let Some((column, element)) = slot.split_once('.') {
        let source = match column {
            "Bools" => Source::Bool,
            "TailInts" => Source::TailInt,
            "TailFloats" => Source::TailFloat,
            "TailBools" => Source::TailBool,
            "TailStrs" => Source::TailStr,
            _ => return None,
        };
        (source, element)
    } else if let Some(n) = slot.strip_prefix("Int") {
        (Source::Int, n)
    } else if let Some(n) = slot.strip_prefix("Float") {
        (Source::Float, n)
    } else {
        (Source::Str, slot.strip_prefix("Str")?)
    };
    let index: usize = index.parse().ok()?;
    let head = matches!(source, Source::Int | Source::Float | Source::Str);
    (!head || (1..=HEAD_FIELDS).contains(&index)).then_some((source, index))
}

/// One [`Wide`] entry: the name's rank, where its text comes from, the index there, and the
/// field's position ([`NO_FIELD`] for a static).
type WideEntry = (usize, Source, usize, usize);

/// The attribute map of a span read of many wide encodings, built from arrays: each encoding's
/// entries (the rank of the name in the map's order, where the text comes from, and the field's
/// position for its state) are lists of numbers ([`encoding_lists`]), so the statement's size
/// doesn't grow with its fields.
struct Wide {
    /// Per encoding: its number and its entries. A static's index is into `statics`.
    encodings: Vec<(u64, Vec<WideEntry>)>,
    /// Every encoding's static texts, in order.
    statics: Vec<String>,
}

/// A position no field has: its state reads 0, as a static's does.
const NO_FIELD: usize = 4096;

/// The list of numbers of the encoding at place `at` (1-based, by [`encoding_places`]; 0 for
/// none, an empty list). A read that binds its arrays sends every list in one flat parameter
/// and writes each encoding's start and length; else they are constants.
fn encoding_lists(lists: &[Vec<usize>], ty: &str, at: &str, arrays: &mut EncodingArrays) -> String {
    if lists.iter().all(Vec::is_empty) {
        return format!("CAST([], 'Array({ty})')");
    }
    let Some(params) = arrays.params else {
        let constants: Vec<String> = lists
            .iter()
            .map(|list| {
                let items: Vec<String> = list.iter().map(usize::to_string).collect();
                format!("[{}]", items.join(", "))
            })
            .collect();
        return format!(
            "CAST([{}], 'Array(Array({ty}))')[{at}]",
            constants.join(", ")
        );
    };
    let (mut starts, mut lens, mut flat) = (Vec::new(), Vec::new(), Vec::new());
    for list in lists {
        starts.push(flat.len() + 1);
        lens.push(list.len());
        flat.extend(list.iter().map(|n| ParamValue::Int(*n as i128)));
    }
    // Bound as `Array(UInt64)`, which the client sends as request-local data when it is large.
    let flat = arrays.bind(params, flat, "Array(UInt64)");
    let starts = arrays.numbers(&starts);
    let lens = arrays.numbers(&lens);
    format!("CAST(arraySlice({flat}, {starts}[{at}], {lens}[{at}]), 'Array({ty})')")
}

/// `numbers` as a constant `Array(UInt32)`.
fn uint32_list(numbers: &[usize]) -> String {
    let items: Vec<String> = numbers.iter().map(usize::to_string).collect();
    format!("CAST([{}], 'Array(UInt32)')", items.join(", "))
}

/// One number per encoding, for the row's encoding at place `at` (0 for none).
fn encoding_numbers(values: &[usize], at: &str, arrays: &mut EncodingArrays) -> String {
    if values.iter().all(|v| *v == 0) {
        return "0".into();
    }
    format!("{}[{at}]", arrays.numbers(values))
}

/// The elements of a row's array `values` in the order each encoding's `picks` give, `values`
/// holding `lens` elements for the row's encoding at place `at`: `picks[e][i]` is the index (from
/// 0) of the `i`-th element to take. The row's elements are sorted by a key list, never indexed
/// from a lambda: a lambda copies every array it refers to once per element it maps, so indexing a
/// row's tail arrays per attribute grows as the attributes times the tail.
fn gather_sql(
    values: &str,
    lens: &[usize],
    picks: &[Vec<usize>],
    at: &str,
    arrays: &mut EncodingArrays,
) -> String {
    // An element picked more than once, as when encodings sharing a number read one slot under
    // two names, is picked from another copy of the values each time.
    let copies = picks
        .iter()
        .flat_map(|pick| {
            let mut times: BTreeMap<usize, usize> = BTreeMap::new();
            for j in pick {
                *times.entry(*j).or_default() += 1;
            }
            times.into_values()
        })
        .max()
        .unwrap_or(1)
        .max(1);
    let keys: Vec<Vec<usize>> = lens
        .iter()
        .zip(picks)
        .map(|(len, pick)| {
            let mut keys: Vec<usize> = (0..len * copies).map(|j| GATHER_UNPICKED + j).collect();
            let mut taken: BTreeMap<usize, usize> = BTreeMap::new();
            for (i, j) in pick.iter().enumerate() {
                let copy = taken.entry(*j).or_default();
                if let Some(key) = keys.get_mut(*copy * len + j) {
                    *key = i;
                }
                *copy += 1;
            }
            keys
        })
        .collect();
    let counts: Vec<usize> = picks.iter().map(Vec::len).collect();
    let values = if copies == 1 {
        values.to_string()
    } else {
        format!("arrayFlatten(arrayWithConstant({copies}, {values}))")
    };
    format!(
        "arraySlice(arraySort((v, k) -> k, {values}, {}), 1, {})",
        encoding_lists(&keys, "UInt32", at, arrays),
        encoding_numbers(&counts, at, arrays)
    )
}

/// A [`gather_sql`] key past every pick.
const GATHER_UNPICKED: usize = 1 << 20;

/// The states of the fields at `positions` of each encoding, in that order, `Array(UInt8)`, for
/// the row's encoding at place `at`: [`NO_FIELD`] reads 0, as a static's state does.
fn states_at_sql(
    positions: &[Vec<usize>],
    row: &str,
    at: &str,
    arrays: &mut EncodingArrays,
) -> String {
    let (mut lens, mut heads, mut tails, mut zeros, mut picks) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for list in positions {
        let tail = list
            .iter()
            .filter(|p| **p != NO_FIELD && **p >= HEAD_FIELDS)
            .map(|p| p - HEAD_FIELDS + 1)
            .max()
            .unwrap_or(0);
        let head = if list.is_empty() { 0 } else { HEAD_FIELDS };
        let statics = list.iter().filter(|p| **p == NO_FIELD).count();
        let mut seen = 0;
        let pick = list
            .iter()
            .map(|p| match *p {
                NO_FIELD => {
                    seen += 1;
                    head + tail + seen - 1
                }
                p => p,
            })
            .collect();
        lens.push(head + tail + statics);
        heads.push(head);
        tails.push(tail);
        zeros.push(statics);
        picks.push(pick);
    }
    let head: Vec<String> = (0..HEAD_FIELDS)
        .map(|p| {
            format!(
                "toUInt8(bitAnd(bitShiftRight({row}.o_StatePack, {}), {}))",
                STATE_BITS as usize * p,
                (1u32 << STATE_BITS) - 1
            )
        })
        .collect();
    let tail_states = if tails.iter().any(|tail| *tail > 0) {
        format!("{row}.o_TailStates")
    } else {
        NO_TAIL_STATES.to_string()
    };
    let values = format!(
        "arrayConcat(arraySlice([{}], 1, {}), CAST(arrayResize({tail_states}, {}), 'Array(UInt8)'), arrayWithConstant({}, toUInt8(0)))",
        head.join(", "),
        encoding_numbers(&heads, at, arrays),
        encoding_numbers(&tails, at, arrays),
        encoding_numbers(&zeros, at, arrays)
    );
    gather_sql(&values, &lens, &picks, at, arrays)
}

/// The right side of `EncodingId IN` for `ids`: a list of the numbers, or past [`LISTED_IDS`] of
/// them a bound array, so a statement doesn't grow with the encodings it keeps.
fn id_set(ids: impl Iterator<Item = u64>, params: &Params) -> String {
    let ids: Vec<u64> = ids.collect();
    if ids.len() <= LISTED_IDS {
        let list: Vec<String> = ids.iter().map(u64::to_string).collect();
        return format!("({})", list.join(", "));
    }
    let values = ids
        .into_iter()
        .map(|n| ParamValue::Int(i128::from(n)))
        .collect();
    params.add(ParamValue::Array(values), "Array(UInt64)")
}

/// The most encoding numbers an `EncodingId IN` lists in the statement.
const LISTED_IDS: usize = 64;

/// A row's encoding's place among `numbers` (1-based), else 0: its index in the bound list of
/// numbers when the read binds its arrays.
fn encoding_places(numbers: &[u64], row: &str, arrays: &mut EncodingArrays) -> String {
    if arrays.params.is_some() {
        let ids = arrays.ids(numbers.iter().copied());
        return format!("indexOf({ids}, {row}.o_EncodingId)");
    }
    let cases: Vec<(u64, String)> = numbers
        .iter()
        .enumerate()
        .map(|(index, number)| (*number, (index + 1).to_string()))
        .collect();
    by_encoding(&cases, "0", row, arrays)
}

/// An empty list of [`Wide`] entries, typed as [`Wide::entries`] writes them.
const NO_ENTRIES: &str = "CAST([], 'Array(Tuple(UInt32, String))')";

impl Wide {
    /// A row's set entries, `Array(Tuple(UInt32, String))`: each name's rank and text. Typed and
    /// empty when no encoding sets a name of the map (a stamp or the record's own columns can
    /// supply every name).
    fn entries(&self, row: &str, arrays: &mut EncodingArrays) -> String {
        if self.encodings.iter().all(|(_, entries)| entries.is_empty()) {
            return NO_ENTRIES.to_string();
        }
        let numbers: Vec<u64> = self.encodings.iter().map(|(n, _)| *n).collect();
        let at = encoding_places(&numbers, row, arrays);
        let most = |source: Source| {
            self.encodings
                .iter()
                .flat_map(|(_, entries)| entries.iter())
                .filter(|e| e.1 == source)
                .map(|e| e.2)
                .max()
                .unwrap_or(0)
        };
        // Each row's texts in one array: the head slots, then each tail column as far as an entry
        // reads it, then the encoding's statics. Each entry picks its text from it.
        let head = |text: &dyn Fn(usize) -> String, source: Source| -> Vec<String> {
            (1..=HEAD_FIELDS)
                .map(|n| {
                    if n <= most(source) {
                        text(n)
                    } else {
                        "''".into()
                    }
                })
                .collect()
        };
        let mut texts = head(&|n| format!("toString({row}.o_Int{n})"), Source::Int);
        texts.extend(head(
            &|n| float_text_sql(&format!("{row}.o_Float{n}")),
            Source::Float,
        ));
        texts.extend(head(&|n| format!("{row}.o_Str{n}"), Source::Str));
        let head_bools = most(Source::Bool) > 0
            || self
                .encodings
                .iter()
                .any(|(_, entries)| entries.iter().any(|e| e.1 == Source::Bool));
        texts.extend((0..HEAD_FIELDS).map(|b| {
            if head_bools {
                format!("if(bitAnd(bitShiftRight({row}.o_Bools, {b}), 1) = 1, 'true', 'false')")
            } else {
                "''".into()
            }
        }));
        let heads = texts.len();
        let per = |source: Source| -> Vec<usize> {
            self.encodings
                .iter()
                .map(|(_, entries)| {
                    entries
                        .iter()
                        .filter(|e| e.1 == source)
                        .map(|e| e.2)
                        .max()
                        .unwrap_or(0)
                })
                .collect()
        };
        let tails = [
            (Source::TailInt, "TailInts", "toString(x)".to_string()),
            (Source::TailFloat, "TailFloats", float_text_sql("x")),
            (
                Source::TailBool,
                "TailBools",
                "if(x, 'true', 'false')".to_string(),
            ),
            (Source::TailStr, "TailStrs", "x".to_string()),
        ];
        let mut blocks = vec![format!(
            "arraySlice([{}], 1, {})",
            texts.join(", "),
            encoding_numbers(
                &self
                    .encodings
                    .iter()
                    .map(|(_, entries)| if entries.is_empty() { 0 } else { heads })
                    .collect::<Vec<_>>(),
                &at,
                arrays
            )
        )];
        for (source, column, text) in &tails {
            let lens = per(*source);
            if lens.iter().all(|n| *n == 0) {
                continue;
            }
            let values = format!(
                "arrayResize({row}.o_{column}, {})",
                encoding_numbers(&lens, &at, arrays)
            );
            blocks.push(if text == "x" {
                values
            } else {
                format!("arrayMap(x -> {text}, {values})")
            });
        }
        let statics: Vec<usize> = self
            .encodings
            .iter()
            .map(|(_, entries)| entries.iter().filter(|e| e.1 == Source::Static).count())
            .collect();
        if statics.iter().any(|n| *n > 0) {
            let starts: Vec<usize> = self
                .encodings
                .iter()
                .map(|(_, entries)| {
                    entries
                        .iter()
                        .filter(|e| e.1 == Source::Static)
                        .map(|e| e.2)
                        .min()
                        .unwrap_or(0)
                })
                .collect();
            blocks.push(format!(
                "arraySlice({}, {}, {})",
                arrays.strings(self.statics.iter()),
                encoding_numbers(&starts, &at, arrays),
                encoding_numbers(&statics, &at, arrays)
            ));
        }
        let (mut lens, mut picks) = (Vec::new(), Vec::new());
        for (_, entries) in &self.encodings {
            if entries.is_empty() {
                lens.push(0);
                picks.push(Vec::new());
                continue;
            }
            let width = |source: Source| {
                entries
                    .iter()
                    .filter(|e| e.1 == source)
                    .map(|e| e.2)
                    .max()
                    .unwrap_or(0)
            };
            let ints = heads;
            let floats = ints + width(Source::TailInt);
            let bools = floats + width(Source::TailFloat);
            let strs = bools + width(Source::TailBool);
            let static_start = strs + width(Source::TailStr);
            let statics = entries.iter().filter(|e| e.1 == Source::Static);
            let first_static = statics.clone().map(|e| e.2).min().unwrap_or(0);
            lens.push(static_start + statics.count());
            picks.push(
                entries
                    .iter()
                    .map(|(_, source, index, _)| match source {
                        Source::Int => index - 1,
                        Source::Float => HEAD_FIELDS + index - 1,
                        Source::Str => 2 * HEAD_FIELDS + index - 1,
                        Source::Bool => 3 * HEAD_FIELDS + index,
                        Source::TailInt => ints + index - 1,
                        Source::TailFloat => floats + index - 1,
                        Source::TailBool => bools + index - 1,
                        Source::TailStr => strs + index - 1,
                        Source::Static => static_start + index - first_static,
                    })
                    .collect(),
            );
        }
        let values = if blocks.len() == 1 {
            blocks.remove(0)
        } else {
            format!("arrayConcat({})", blocks.join(", "))
        };
        let texts = gather_sql(&values, &lens, &picks, &at, arrays);
        let positions: Vec<Vec<usize>> = self
            .encodings
            .iter()
            .map(|(_, entries)| entries.iter().map(|e| e.3).collect())
            .collect();
        let states = states_at_sql(&positions, row, &at, arrays);
        let ranks = encoding_lists(
            &self
                .encodings
                .iter()
                .map(|(_, entries)| entries.iter().map(|e| e.0 + 1).collect())
                .collect::<Vec<_>>(),
            "UInt32",
            &at,
            arrays,
        );
        format!(
            "arrayMap(e -> tuple(e.1, e.2), arrayFilter(e -> e.3 IN (0, {TRUNCATED}), arrayZip({ranks}, {texts}, {states})))"
        )
    }

    /// The map from `entries`, a set of `(rank, text)` pairs, and the per-name columns of the
    /// names not built from them.
    fn map(&self, entries: &str, names: &str, columns: &[(usize, usize)]) -> String {
        let all = if columns.is_empty() {
            entries.to_string()
        } else {
            let others: Vec<String> = columns
                .iter()
                .map(|(rank, index)| {
                    format!("tuple(toUInt32({}), a{index}, toUInt8(p{index}))", rank + 1)
                })
                .collect();
            format!(
                "arrayConcat({entries}, arrayMap(e -> tuple(e.1, e.2), arrayFilter(e -> e.3 = 1, [{}])))",
                others.join(", ")
            )
        };
        format!(
            "CAST(arrayMap(es -> mapFromArrays(arrayMap(e -> {names}[e.1], es), arrayMap(e -> e.2, es)), [arraySort(e -> e.1, {all})])[1], '{MAP}')"
        )
    }
}

fn raw_alias(column: &str) -> String {
    column.trim_matches('`').replace('.', "")
}

fn id_text(column: &str, zero: &str) -> String {
    format!("if({column} = {zero}, '', lower(hex({column})))")
}

/// `observation.event_uid_sql`: `log.record.uid` from the batch seed and the record's position.
fn event_uid_sql(row: &str) -> String {
    let p = format!("toUInt32({row}.o_Position)");
    let varint = format!(
        "multiIf({p} < 128, char({p}), {p} < 16384, char(bitOr(bitAnd({p}, 127), 128), intDiv({p}, 128)), char(bitOr(bitAnd({p}, 127), 128), bitOr(bitAnd(intDiv({p}, 128), 127), 128), intDiv({p}, 16384)))"
    );
    let h = format!("SHA256(concat({row}.o_BatchSeed, {varint}))");
    format!(
        "lower(hex(concat(substring({h}, 1, 6), char(bitOr(bitAnd(reinterpretAsUInt8(substring({h}, 7, 1)), 15), 64)), substring({h}, 8, 1), char(bitOr(bitAnd(reinterpretAsUInt8(substring({h}, 9, 1)), 63), 128)), substring({h}, 10, 7))))"
    )
}

/// Python's `re.search(rf"\b{word}\b", sql)`.
fn has_word(sql: &str, word: &str) -> bool {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut from = 0;
    while let Some(i) = sql.get(from..).and_then(|s| s.find(word)) {
        let start = from + i;
        let end = start + word.len();
        let before = sql.get(..start).and_then(|s| s.chars().next_back());
        let after = sql.get(end..).and_then(|s| s.chars().next());
        if !before.is_some_and(is_word) && !after.is_some_and(is_word) {
            return true;
        }
        from = start + word.len().max(1);
    }
    false
}

fn time_param(params: &Params, t: crate::time::Timestamp) -> String {
    params.add(ParamValue::Str(t.ts()), DT64)
}

// ------------------------------------------------------------------------------------ TypedRead

/// What `_const` reads of an encoding.
#[derive(Clone, Copy)]
enum Const {
    EventName,
    SeverityText,
    SeverityNumber,
    SpanKind,
    SpanNameLiteral,
}

/// A required equality on a stored span attribute, with every encoding that can set it.
struct SpanCandidate {
    name: String,
    value: String,
    encodings: Vec<u64>,
}

struct EventSlots {
    slots: BTreeMap<String, String>,
    mask: String,
}

/// `observation.TypedRead`: one statement's Observation side (rule 1). Resolve names with
/// [`TypedRead::resolve`], compile the statement over [`TypedRead::RELATION`] as its table, then
/// [`TypedRead::bind`] builds the typed relation for exactly the names and columns it read.
pub struct TypedRead<'c> {
    signal: Signal,
    catalog: &'c ObservationCatalog,
    encodings: Vec<&'c ObservationEncoding>,
    span: Option<crate::compile::spans::Span>,
    prune: Option<BTreeSet<u64>>,
    shared_event_slots: Option<EventSlots>,
    span_aggregate: bool,
    trace_result: bool,
    span_candidates: Vec<SpanCandidate>,
    trace_ids: Vec<String>,
    span_ids: Vec<String>,
    extras: RefCell<BTreeSet<String>>,
    raw_where: Vec<String>,
    pub token: String,
    names: RefCell<Vec<String>>,
    catalogs_joined: RefCell<BTreeSet<&'static str>>,
    /// Whether the read builds its attributes from lists of numbers whatever their count, as a
    /// statement past [`LIST_STATEMENT_BYTES`] does.
    lists: Cell<bool>,
    /// Whether the statement fixes its filter order ([`TypedRead::pin_filter_order`]).
    pinned: bool,
}

impl<'c> TypedRead<'c> {
    /// `TypedRead.RELATION`.
    pub const RELATION: &'static str = "__observation_relation__";

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        signal: Signal,
        catalog: &'c ObservationCatalog,
        span: Option<Span>,
        prune: Option<BTreeSet<u64>>,
        trace_ids: Vec<String>,
        span_ids: Vec<String>,
        extras: &[&str],
        raw_where: Vec<String>,
        token: Option<&str>,
    ) -> Result<TypedRead<'c>, ConditionError> {
        if signal == Signal::Metrics {
            return Err(ConditionError::new(
                "metrics has no Observation records",
                "read traces or logs",
            ));
        }
        Ok(TypedRead {
            signal,
            catalog,
            encodings: catalog.of(signal),
            span,
            prune,
            shared_event_slots: None,
            span_aggregate: false,
            trace_result: false,
            span_candidates: Vec::new(),
            trace_ids,
            span_ids,
            extras: RefCell::new(extras.iter().map(|e| e.to_string()).collect()),
            raw_where,
            token: token.unwrap_or(Self::RELATION).to_string(),
            names: RefCell::new(Vec::new()),
            catalogs_joined: RefCell::new(BTreeSet::new()),
            lists: Cell::new(false),
            pinned: false,
        })
    }

    /// Write this read's filters in the order its statement tests them, for a statement read with
    /// `allow_reorder_prewhere_conditions = 0`: the encoding first, then the statement's own
    /// filter, then the time bounds, which the statement adds after its filter
    /// ([`TypedRead::outer_bounds`]). The primary key already narrows the read to the time range,
    /// so the row test of the time comes last.
    pub(crate) fn pin_filter_order(&mut self) {
        self.pinned = true;
    }

    /// Whether [`TypedRead::pin_filter_order`] was called.
    pub(crate) fn pinned(&self) -> bool {
        self.pinned
    }

    /// The time bounds a pinned read leaves to its statement, which writes them after its filter;
    /// none for any other read.
    pub(crate) fn outer_bounds(&self, params: &Params) -> Vec<String> {
        if self.pinned {
            self.bounds(params)
        } else {
            Vec::new()
        }
    }

    /// The catalog views this read's relation joined, as built.
    pub fn catalogs_joined(&self) -> BTreeSet<&'static str> {
        self.catalogs_joined.borrow().clone()
    }

    /// EventName is a catalog lookup with an empty default. For a positive,
    /// nonempty equality, omitted IDs still fail the original predicate. Keep
    /// all entries for each matching ID in order, even when IDs collide.
    pub(super) fn narrow_events(
        &mut self,
        filter: Option<&FilterNode>,
        derived: &[Derived],
        per_entity: bool,
    ) {
        if self.signal != Signal::Logs || derived.iter().any(|d| d.name == "log.event_name") {
            return;
        }
        let terms = match (filter, &self.prune) {
            (Some(FilterNode::And(terms)), Some(ids)) if ids.len() > 1 => terms.as_slice(),
            // Per-entity reads can skip unrelated entity and measure slots even
            // when the event name alone supplies no ID filter.
            (Some(term @ FilterNode::Cmp { .. }), None) if per_entity => std::slice::from_ref(term),
            _ => return,
        };
        let Some(name) = terms.iter().find_map(|term| match term {
            FilterNode::Cmp {
                key,
                op,
                value: Value::Str(name),
                negated: false,
            } if key == "log.event_name" && op == "=" && !name.is_empty() => Some(name),
            _ => None,
        }) else {
            return;
        };
        let matching: BTreeSet<u64> = self
            .encodings
            .iter()
            .filter(|e| {
                e.event_name == *name
                    && self
                        .prune
                        .as_ref()
                        .is_none_or(|ids| ids.contains(&e.number))
            })
            .map(|e| e.number)
            .collect();
        if !matching.is_empty() && self.prune.as_ref() != Some(&matching) {
            self.encodings.retain(|e| matching.contains(&e.number));
            if self.prune.is_some() {
                self.prune = Some(matching);
            }
        }
    }

    /// All fields are mandatory in this grouped count. A missing value makes the
    /// whole conjunction false, so one presence test can guard every comparison.
    pub(super) fn share_event_slots(&mut self, fields: &[(&str, &str)]) -> bool {
        let Some(allowed) = &self.prune else {
            return false;
        };
        let eligible: Vec<_> = self
            .encodings
            .iter()
            .copied()
            .filter(|e| allowed.contains(&e.number))
            .collect();
        // A physical ID can have multiple catalog entries. Preserve their original
        // dispatch order by declining the optimization in that case.
        if allowed.len() < 2
            || eligible.len() != allowed.len()
            || eligible.iter().map(|e| e.number).collect::<BTreeSet<_>>() != *allowed
        {
            return false;
        }
        let mut slots = BTreeMap::new();
        let mut masks = vec![0u32; eligible.len()];
        let mut different_positions = false;
        for &(key, kind) in fields {
            if never_absent(self.signal, key, self.catalog.stamp.as_ref()) {
                return false;
            }
            let name = key.strip_prefix("attributes.").unwrap_or(key);
            let Some(field) = eligible.first().and_then(|e| e.captured(name)) else {
                return false;
            };
            if !field.slot.starts_with(kind) {
                return false;
            }
            for (event, mask) in eligible.iter().zip(&mut masks) {
                let Some(other) = event.captured(name) else {
                    return false;
                };
                if other.slot != field.slot || event.static_value(name).is_some() {
                    return false;
                }
                if other.position >= HEAD_FIELDS {
                    return false;
                }
                // States 0 and 8 (truncated) alone have the low three bits clear.
                *mask |= (TRUNCATED as u32 - 1) << (STATE_BITS as usize * other.position);
                different_positions |= other.position != field.position;
            }
            slots.insert(name.to_string(), field.slot.clone());
        }
        if !different_positions {
            return false;
        }
        // EncodingId IN already excludes every unknown ID. Only list exceptions to
        // the most common layout, breaking ties by mask in both compilers.
        let mut counts = BTreeMap::new();
        for &mask in &masks {
            *counts.entry(mask).or_insert(0usize) += 1;
        }
        let Some((common, _)) = counts
            .into_iter()
            .max_by_key(|&(mask, n)| (n, std::cmp::Reverse(mask)))
        else {
            return false;
        };
        let exceptions: Vec<_> = eligible
            .iter()
            .zip(masks)
            .filter(|(_, mask)| *mask != common)
            .map(|(e, mask)| (e.number, mask.to_string()))
            .collect();
        let mask = by_encoding(
            &exceptions,
            &common.to_string(),
            "r",
            &mut EncodingArrays::default(),
        );
        self.shared_event_slots = Some(EventSlots { slots, mask });
        self.encodings = eligible;
        true
    }

    /// A single trace has a fixed projection. Reuse the version-checked encoding
    /// arrays across contributions without changing the span assembly rules.
    pub(crate) fn for_trace_result(mut self) -> Self {
        self.trace_result = true;
        self
    }

    /// Aggregates project explicit columns. When no single encoding can supply the
    /// required names, two mandatory text equalities can also narrow the merge.
    /// Bound the extra scans to two.
    pub(super) fn narrow_spans(&mut self, filter: Option<&FilterNode>, derived: &[Derived]) {
        self.span_aggregate = true;
        if self.signal != Signal::Traces || !self.prune.as_ref().is_some_and(BTreeSet::is_empty) {
            return;
        }
        let Some(FilterNode::And(terms)) = filter else {
            return;
        };
        let mut candidates: Vec<SpanCandidate> = Vec::new();
        for term in terms {
            let FilterNode::Cmp {
                key,
                op,
                value,
                negated: false,
            } = term
            else {
                continue;
            };
            if op != "="
                || never_absent(self.signal, key, self.catalog.stamp.as_ref())
                || derived.iter().any(|d| d.name == *key)
            {
                continue;
            }
            let value = match value {
                Value::Str(s) if !s.is_empty() => s.as_str(),
                Value::Bool(true) => "true",
                _ => continue,
            };
            let name = key.strip_prefix("attributes.").unwrap_or(key);
            if HTTP_STATUS_CODE_KEYS.contains(&name) {
                continue; // the resolved value can come from either alias
            }
            if candidates.iter().any(|c| c.name == name) {
                continue;
            }
            let carriers = self.catalog.with_name(self.signal, &[name]);
            if !carriers.iter().any(|e| e.captured(name).is_some()) {
                continue;
            }
            candidates.push(SpanCandidate {
                name: name.to_string(),
                value: value.to_string(),
                encodings: carriers.iter().map(|e| e.number).collect(),
            });
            if candidates.len() == 2 {
                self.span_candidates = candidates;
                return;
            }
        }
    }

    /// A winning value must occur on a contribution. Match keys only, once per
    /// equality, so even a replayed match keeps every sibling exactly once.
    /// An update can overwrite a match, so the full filter still runs after merging.
    /// Semi-joins keep these scans visible to EXPLAIN ESTIMATE for the raw-row budget.
    fn candidate_joins(
        &self,
        bounds: &[String],
        params: &Params,
        arrays: &mut EncodingArrays,
    ) -> String {
        let mut joins = String::new();
        for (i, candidate) in self.span_candidates.iter().enumerate() {
            let mut predicates = bounds.to_vec();
            predicates.push(format!(
                "EncodingId IN {}",
                id_set(candidate.encodings.iter().copied(), params)
            ));
            let rows = self.inner(
                "obs_spans",
                &["TraceId", "SpanId", "EncodingId", "StatePack", "TailStates"],
                &predicates,
            );
            let (text, _) = self.row_value(&candidate.name, "c", arrays, None);
            let value = params.add(ParamValue::Str(candidate.value.clone()), "String");
            joins.push_str(&format!(
                " LEFT SEMI JOIN (SELECT c.o_TraceId, c.o_SpanId FROM ({rows}) AS c WHERE {text} = {value}) AS k{i} ON r.o_TraceId = k{i}.o_TraceId AND r.o_SpanId = k{i}.o_SpanId"
            ));
        }
        joins
    }

    fn attr(&self, name: &str) -> Field {
        let index = {
            let mut names = self.names.borrow_mut();
            match names.iter().position(|n| n == name) {
                Some(i) => i,
                None => {
                    names.push(name.to_string());
                    names.len() - 1
                }
            }
        };
        Field {
            sql: format!("a{index}"),
            kind: FieldKind::Attribute,
            num_sql: format!("toFloat64OrNull(a{index})"),
            unit: "1",
            present_sql: Some(format!("(p{index} = 1)")),
        }
    }

    pub(crate) fn require_observation_ids(&self) {
        self.extras.borrow_mut().insert("ObservationIds".into());
    }

    /// `TypedRead.resolve`: `fields.resolve`'s answer on the typed relation.
    pub fn resolve(&self, signal: Signal, name: &str) -> Result<Field, ConditionError> {
        if signal != self.signal {
            return resolve(signal, name);
        }
        if name == OBSERVATION_ID {
            self.require_observation_ids();
            return Ok(Field {
                sql: "ObservationIds".into(),
                kind: FieldKind::Set,
                num_sql: "NULL".into(),
                unit: "1",
                present_sql: None,
            });
        }
        if let Some(std) = standard(signal, name) {
            if signal == Signal::Logs && name == "id" {
                self.extras.borrow_mut().insert("RowId".into());
                return Ok(Field {
                    sql: "RowId".into(),
                    kind: FieldKind::String,
                    num_sql: "NULL".into(),
                    unit: "1",
                    present_sql: None,
                });
            }
            return Ok(std);
        }
        if name.starts_with("resource.") {
            return resolve(signal, name);
        }
        let key = name.strip_prefix("attributes.").unwrap_or(name);
        if key.is_empty() {
            return resolve(signal, name);
        }
        if signal == Signal::Traces && HTTP_STATUS_CODE_KEYS.contains(&key) {
            let new = self.attr(HTTP_STATUS_CODE_KEYS[0]);
            let old = self.attr(HTTP_STATUS_CODE_KEYS[1]);
            let sql = format!("if(notEmpty({}), {}, {})", new.sql, new.sql, old.sql);
            return Ok(Field {
                num_sql: format!("toFloat64OrNull({sql})"),
                present_sql: Some(format!(
                    "({} OR {})",
                    new.present_sql.unwrap_or_default(),
                    old.present_sql.unwrap_or_default()
                )),
                sql,
                kind: FieldKind::Attribute,
                unit: "1",
            });
        }
        Ok(self.attr(key))
    }

    /// `_row_value`: (text, set) of attribute `name` on one typed row, per its encoding.
    fn row_value(
        &self,
        name: &str,
        row: &str,
        arrays: &mut EncodingArrays,
        allowed: Option<&BTreeSet<u64>>,
    ) -> (String, String) {
        let events = self.signal == Signal::Logs;
        if let Some(stamp) = self.catalog.stamp.as_ref().filter(|s| s.attribute == name) {
            return (stamp.value_sql.clone(), "1".into());
        }
        match name {
            "struct.capture.metadata_version" => return ("'1'".into(), "1".into()),
            "log.record.uid" if events => return (event_uid_sql(row), "1".into()),
            "struct.capture.enclosing_span_id" if events => {
                return (
                    id_text(&format!("{row}.o_EnclosingSpanId"), ZERO_SPAN),
                    format!("({row}.o_EnclosingSpanId != {ZERO_SPAN})"),
                )
            }
            "struct.capture.completion" if !events => {
                return (
                    format!("if({row}.o_Completion = 'complete', 'complete', 'incomplete')"),
                    "1".into(),
                )
            }
            "struct.capture.completion_reason" if !events => {
                return (
                    format!(
                        "if({row}.o_Completion = 'complete', '', toString({row}.o_Completion))"
                    ),
                    format!("({row}.o_Completion != 'complete')"),
                )
            }
            CAPTURE_REFS => return ("''".into(), "1".into()),
            FIELD_STATES => return ("''".into(), self.field_states_present(row, arrays)),
            _ => {}
        }
        if let Some(code) = code_column(name) {
            return (
                format!("ifNull(toString(b.{code}), '')"),
                format!("isNotNull(b.{code})"),
            );
        }
        let mut literals = Vec::new();
        let mut texts: Vec<(u64, String)> = Vec::new();
        let mut sets: Vec<(u64, String)> = Vec::new();
        // Encodings sharing a number: the first to capture the name supplies it, else the first
        // to hold it static.
        let mut carriers: BTreeMap<u64, (usize, bool)> = BTreeMap::new();
        for (index, e) in self.encodings.iter().enumerate() {
            if allowed.is_some_and(|ids| !ids.contains(&e.number)) {
                continue;
            }
            let captured = e.captured(name).is_some();
            if !captured && e.static_value(name).is_none() {
                continue;
            }
            match carriers.get(&e.number) {
                Some((_, true)) => {}
                Some((_, false)) if !captured => {}
                _ => {
                    carriers.insert(e.number, (index, captured));
                }
            }
        }
        for (index, e) in self.encodings.iter().enumerate() {
            if carriers.get(&e.number).map(|(at, _)| *at) != Some(index) {
                continue;
            }
            if let Some(f) = e.captured(name) {
                let captured = has_value_sql(f.position, row);
                texts.push((
                    e.number,
                    format!("if({captured}, {}, '')", slot_text_sql(&f.slot, row)),
                ));
                sets.push((e.number, captured));
                continue;
            }
            if let Some(text) = e.static_value(name) {
                if arrays.params.is_some() {
                    literals.push((e.number, text));
                } else {
                    texts.push((e.number, lit(text)));
                    sets.push((e.number, "1".into()));
                }
            }
        }
        arrays.field(texts, sets, literals, row)
    }

    /// The encodings whose refs and field states a record's metadata writes, one for each number
    /// of the read's encodings: an event's is the first catalog entry with the number, as
    /// [`typed_event_metadata`] finds it, and a span's the last, as [`span_metadata`] finds it.
    /// The field-state checks read these, so they agree with the metadata a read returns.
    fn metadata_encodings(&self) -> Vec<&'c ObservationEncoding> {
        let mut written: BTreeMap<u64, &'c ObservationEncoding> = BTreeMap::new();
        for e in self.catalog.encodings.iter() {
            if self.signal == Signal::Logs {
                written.entry(e.number).or_insert(e);
            } else {
                written.insert(e.number, e);
            }
        }
        let mut seen = BTreeSet::new();
        self.encodings
            .iter()
            .filter(|e| seen.insert(e.number))
            .filter_map(|e| written.get(&e.number).copied())
            .collect()
    }

    /// Whether a span of several contributions has `struct.capture.field_states`, when an
    /// encoding's map can pass [`MAX_FIELD_STATES_BYTES`]; `None` when none can, and each
    /// contribution's own presence decides. As `span_metadata` writes it, the map exists once a
    /// contribution with states leaves a merged map within the limits. Before then, that map is
    /// the contribution's own states less those an earlier or the same contribution captured (or
    /// holds static) since its last truncation, a truncated one named `truncated`. The groups
    /// hold each contribution's encoding and states only; the read numbers the names.
    fn merged_field_states_present(&self, arrays: &mut EncodingArrays) -> Option<String> {
        let encodings = self.metadata_encodings();
        let reaches_limit = encodings.iter().any(|e| {
            let attributes: Vec<&EncodedField> = e.attribute_fields().collect();
            field_states_fit_sql(&attributes, "r").is_some()
        });
        if !reaches_limit {
            return None;
        }
        // Each name gets a number for this read, so the grouped contributions hold only their
        // encoding and states; names and their lengths stay in constants.
        let mut numbers: BTreeMap<&str, usize> = BTreeMap::new();
        let mut name_lens: Vec<usize> = Vec::new();
        let mut ids: Vec<Vec<usize>> = Vec::new();
        let mut positions: Vec<Vec<usize>> = Vec::new();
        for e in &encodings {
            let names = e
                .attribute_fields()
                .map(|f| f.name.as_str())
                .chain(e.statics.iter().map(|(name, _)| name.as_str()));
            ids.push(
                names
                    .map(|name| {
                        let next = numbers.len() + 1;
                        *numbers.entry(name).or_insert_with(|| {
                            name_lens.push(json_string(name).len() + 2);
                            next
                        })
                    })
                    .collect(),
            );
            positions.push(
                e.attribute_fields()
                    .map(|f| f.position)
                    .chain(e.statics.iter().map(|_| NO_FIELD))
                    .collect(),
            );
        }
        let encoding_numbers: Vec<u64> = encodings.iter().map(|e| e.number).collect();
        let index = encoding_places(&encoding_numbers, "r", arrays);
        let (states, ids, name_lens) = if self.wide_fields() {
            let states = states_at_sql(&positions, "r", &index, arrays);
            let ids = encoding_lists(&ids, "UInt32", "c.2", arrays);
            let lens = name_lens
                .iter()
                .map(|n| ParamValue::Int(*n as i128))
                .collect();
            let name_lens = match arrays.params {
                Some(params) => format!(
                    "CAST({}, 'Array(UInt32)')",
                    arrays.bind(params, lens, "Array(UInt64)")
                ),
                None => uint32_list(&name_lens),
            };
            (states, ids, name_lens)
        } else {
            let states: Vec<(u64, String)> = encodings
                .iter()
                .map(|e| {
                    let codes: Vec<String> = e
                        .attribute_fields()
                        .map(|f| format!("toUInt8({})", state_sql(f.position, "r")))
                        .chain(e.statics.iter().map(|_| "toUInt8(0)".to_string()))
                        .collect();
                    (
                        e.number,
                        format!("CAST([{}], 'Array(UInt8)')", codes.join(", ")),
                    )
                })
                .collect();
            let states = by_encoding(&states, "CAST([], 'Array(UInt8)')", "r", arrays);
            let lists: Vec<String> = ids
                .iter()
                .map(|list| {
                    let items: Vec<String> = list.iter().map(usize::to_string).collect();
                    format!("[{}]", items.join(", "))
                })
                .collect();
            let ids = format!("CAST([{}], 'Array(Array(UInt32))')[c.2]", lists.join(", "));
            (states, ids, uint32_list(&name_lens))
        };
        let lens: Vec<String> = (0..1usize << STATE_BITS)
            .map(|code| state_text_len(code).to_string())
            .collect();
        let lens = format!("[{}]", lens.join(", "));
        let truncated = state_text_len(TRUNCATED);
        // One pass in contribution order over (name number, state) pairs. The accumulator holds
        // each name's last touch, 2 when a contribution truncated it and 1 when one captured it,
        // and whether a map was written.
        let touched = format!("arrayFilter(e -> e.2 = 0 OR e.2 = {TRUNCATED}, es)");
        let touches = format!(
            "mapUpdate(acc.1, mapFromArrays(arrayMap(e -> e.1, {touched}), arrayMap(e -> if(arrayExists(f -> f.1 = e.1 AND f.2 = {TRUNCATED}, es), 2, 1), {touched})))"
        );
        let kept = "x.2 != 0 AND m[x.1] != 1";
        let fits = format!(
            "notEmpty(arrayFilter(x -> x.2 != 0, es)) AND arrayCount(x -> {kept}, es) <= {MAX_SPAN_FIELD_STATES} AND 1 + arraySum(x -> if({kept}, {name_lens}[x.1] + if(m[x.1] = 2, {truncated}, {lens}[x.2 + 1]), 0), es) <= {MAX_FIELD_STATES_BYTES}"
        );
        Some(format!(
            "arrayFold((acc, c) -> arrayMap(es -> arrayMap(m -> tuple(m, toUInt8(acc.2 OR ({fits}))), [{touches}])[1], [arrayZip({ids}, c.3)])[1], arraySort(y -> y.1, groupArray(tuple(r.o_Contribution, toUInt32({index}), {states}))), CAST(tuple(map(), 0), 'Tuple(Map(UInt32, UInt8), UInt8)')).2"
        ))
    }

    fn field_states_present(&self, row: &str, arrays: &mut EncodingArrays) -> String {
        let encodings = self.metadata_encodings();
        let any = if self.tail() {
            format!("{row}.o_StatePack != 0 OR arrayExists(s -> s != 0, {row}.o_TailStates)")
        } else {
            format!("{row}.o_StatePack != 0")
        };
        if self.wide_fields() {
            // The attributes' positions and entry lengths are lists of numbers: the map exists
            // when one has a state, within the limit.
            let numbers: Vec<u64> = encodings.iter().map(|e| e.number).collect();
            let at = encoding_places(&numbers, row, arrays);
            let (positions, lens): (Vec<Vec<usize>>, Vec<Vec<usize>>) = encodings
                .iter()
                .map(|e| {
                    e.attribute_fields()
                        .map(|f| (f.position, json_string(&f.name).len() + 2))
                        .unzip()
                })
                .unzip();
            let states = states_at_sql(&positions, row, &at, arrays);
            let lens = encoding_lists(&lens, "UInt32", &at, arrays);
            let codes: Vec<String> = (0..1usize << STATE_BITS)
                .map(|code| if code == 0 { 0 } else { state_text_len(code) }.to_string())
                .collect();
            return format!(
                "toUInt8(if({at} = 0, ({any}), arrayExists(s -> s != 0, {states}) AND 1 + arraySum((s, l) -> if(s != 0, l + [{}][s + 1], 0), {states}, {lens}) <= {MAX_FIELD_STATES_BYTES}))",
                codes.join(", ")
            );
        }
        // A row of a number has a state for each field of its own encoding: any state is one of
        // the metadata encoding's attributes' only when no other encoding shares the number.
        let numbers: BTreeSet<u64> = encodings.iter().map(|e| e.number).collect();
        let mut sharing: BTreeMap<u64, usize> = BTreeMap::new();
        for e in self.catalog.encodings.iter() {
            if numbers.contains(&e.number) {
                *sharing.entry(e.number).or_default() += 1;
            }
        }
        let mut cases: Vec<(u64, String)> = Vec::new();
        for e in &encodings {
            let attributes: Vec<&EncodedField> = e.attribute_fields().collect();
            let fits = field_states_fit_sql(&attributes, row);
            let alone = sharing.get(&e.number) == Some(&1);
            if attributes.len() == e.fields.len() && fits.is_none() && alone {
                continue;
            }
            let mask: u64 = attributes
                .iter()
                .filter(|f| f.position < HEAD_FIELDS)
                .map(|f| ((1u64 << STATE_BITS) - 1) << (STATE_BITS as usize * f.position))
                .sum();
            let mut present = format!("bitAnd({row}.o_StatePack, {mask}) != 0");
            let mut parts = 1;
            for f in attributes.iter().filter(|f| f.position >= HEAD_FIELDS) {
                write!(present, " OR {} != 0", state_sql(f.position, row)).ok();
                parts += 1;
            }
            if let Some(fits) = fits {
                present = format!("({present}) AND {fits}");
                parts += 1;
            }
            if parts > 1 {
                present = format!("({present})");
            }
            cases.push((e.number, present));
        }
        if cases.is_empty() {
            return format!("({any})");
        }
        let default = if self.tail() { format!("({any})") } else { any };
        format!("toUInt8({})", by_encoding(&cases, &default, row, arrays))
    }

    /// `_const`: a constant per encoding (`transform(EncodingId, [ids], [values], default)`).
    fn constant(
        &self,
        what: Const,
        default: &str,
        row: &str,
        arrays: &mut EncodingArrays,
    ) -> String {
        if self.encodings.is_empty() {
            return default.to_string();
        }
        let ids = arrays.ids(self.encodings.iter().map(|e| e.number));
        let values = if matches!(what, Const::SeverityNumber) {
            if arrays.params.is_some() {
                let numbers: Vec<usize> = self
                    .encodings
                    .iter()
                    .map(|e| usize::try_from(e.severity_number).unwrap_or(0))
                    .collect();
                arrays.numbers(&numbers)
            } else {
                let numbers: Vec<_> = self
                    .encodings
                    .iter()
                    .map(|e| e.severity_number.to_string())
                    .collect();
                format!("[{}]", numbers.join(", "))
            }
        } else {
            arrays.strings(self.encodings.iter().map(|e| match what {
                Const::SeverityText => &e.severity_text,
                Const::SpanKind => &e.span_kind,
                Const::SpanNameLiteral => &e.span_name_literal,
                _ => &e.event_name,
            }))
        };
        format!("transform({row}.o_EncodingId, {ids}, {values}, {default})")
    }

    fn span_name_row(
        &self,
        row: &str,
        arrays: &mut EncodingArrays,
        literal: &str,
    ) -> (String, String) {
        let mut texts: Vec<(u64, String)> = Vec::new();
        let mut sets: Vec<(u64, String)> = Vec::new();
        // Encodings sharing a number: a name field wins over a literal, as a bound read's
        // literal is only the default.
        let fielded: BTreeSet<u64> = self
            .encodings
            .iter()
            .filter(|e| span_name_field(e).is_some())
            .map(|e| e.number)
            .collect();
        for e in &self.encodings {
            if e.span_name_field >= 0 {
                let Some(f) = span_name_field(e) else {
                    continue;
                };
                let text = slot_text_sql(&f.slot, row);
                let ok = if f.kind == "string" {
                    format!("({} AND {text} != '')", has_value_sql(f.position, row))
                } else {
                    "0".to_string()
                };
                texts.push((e.number, format!("if({ok}, {text}, '')")));
                sets.push((e.number, ok));
            } else if arrays.params.is_none()
                && !e.span_name_literal.is_empty()
                && !fielded.contains(&e.number)
            {
                texts.push((e.number, lit(&e.span_name_literal)));
                sets.push((e.number, "1".into()));
            }
        }
        if arrays.params.is_some() {
            // Reuse the starter's literal array. A name, unlike a static attribute, must be nonempty.
            let name = by_encoding(&texts, literal, row, arrays);
            let present = format!("({name} != '')");
            return (name, present);
        }
        arrays.field(texts, sets, Vec::new(), row)
    }

    fn needed(&self, sql: &str) -> BTreeSet<String> {
        let columns: &[&str] = match self.signal {
            Signal::Logs => &LOG_RELATION_COLUMNS,
            _ => &TRACE_RELATION_COLUMNS,
        };
        let mut out: BTreeSet<String> = columns
            .iter()
            .filter(|c| {
                if **c == "Links" {
                    sql.contains("`Links.")
                } else {
                    has_word(sql, c)
                }
            })
            .map(|c| c.to_string())
            .collect();
        out.extend(self.extras.borrow().iter().cloned());
        out
    }

    fn where_(&self, params: &Params) -> Vec<String> {
        let mut where_ = self.bounds(params);
        where_.extend(self.row_where(params));
        where_
    }

    /// The read's span and the read cutoff.
    fn bounds(&self, params: &Params) -> Vec<String> {
        let mut where_ = Vec::new();
        if let Some(span) = &self.span {
            let lower = if span.lo_inc { ">=" } else { ">" };
            let upper = if span.hi_inc { "<=" } else { "<" };
            let start = time_param(params, span.start);
            let end = time_param(params, span.end);
            where_.push(format!("Timestamp {lower} {start}"));
            where_.push(format!("Timestamp {upper} {end}"));
        }
        where_.push(format!(
            "Timestamp >= now64(9) - INTERVAL {READ_CUTOFF_DAYS} DAY"
        ));
        where_
    }

    /// [`TypedRead::where_`] without the bounds: the caller's conditions and the ID lists.
    fn row_where(&self, params: &Params) -> Vec<String> {
        let mut where_: Vec<String> = self.raw_where.to_vec();
        for (column, ids) in [("TraceId", &self.trace_ids), ("SpanId", &self.span_ids)] {
            if !ids.is_empty() {
                let list: Vec<String> = ids
                    .iter()
                    .map(|i| {
                        format!(
                            "unhex({})",
                            params.add(ParamValue::Str(i.clone()), "String")
                        )
                    })
                    .collect();
                where_.push(format!("{column} IN ({})", list.join(", ")));
            }
        }
        where_
    }

    /// Whether [`TypedRead::bind`] merges a span's contributions for `sql` (`TypedRead._spans`'s
    /// `merge`; `_needs_merge(_needed(sql), ...)` for a statement): never for events. The names a read
    /// of `SpanAttributes` adds first don't change it, since that read merges whenever anything does.
    pub fn merges(&self, sql: &str) -> bool {
        self.signal == Signal::Traces
            && (sql.is_empty() || self.needs_merge(&self.needed(sql), has_word(sql, "SpanName")))
    }

    /// `TypedRead.bind`: `sql` with this read's token replaced by the typed relation it needs.
    pub fn bind(&self, sql: &str, params: &Params) -> Result<String, Fail> {
        self.bind_with_picker(sql, params, None)
    }

    /// The creator picker must allocate its parameters after the outer relation's joins.
    pub(crate) fn bind_with_picker(
        &self,
        sql: &str,
        params: &Params,
        picker: Option<&dyn Fn() -> Result<Option<String>, Fail>>,
    ) -> Result<String, Fail> {
        self.sized(sql, params, &|| self.relation(sql, params, picker))
    }

    /// `sql` with this read's token replaced by the relation `build` makes; built again from lists
    /// of numbers when that statement is longer than [`LIST_STATEMENT_BYTES`].
    fn sized(
        &self,
        sql: &str,
        params: &Params,
        build: &dyn Fn() -> Result<String, Fail>,
    ) -> Result<String, Fail> {
        let (names, joined, bound) = (
            self.names.borrow().len(),
            self.catalogs_joined.borrow().clone(),
            params.len(),
        );
        let mut statement = sql.replace(&self.token, &format!("({})", build()?));
        if statement.len() > LIST_STATEMENT_BYTES && !self.lists.get() && self.can_list() {
            self.names.borrow_mut().truncate(names);
            *self.catalogs_joined.borrow_mut() = joined;
            params.truncate(bound);
            self.lists.set(true);
            statement = sql.replace(&self.token, &format!("({})", build()?));
        }
        Ok(statement)
    }

    fn relation(
        &self,
        sql: &str,
        params: &Params,
        picker: Option<&dyn Fn() -> Result<Option<String>, Fail>>,
    ) -> Result<String, Fail> {
        let mut needed = self.needed(sql);
        if self.signal == Signal::Logs {
            return Ok(self.events(&mut needed, params));
        }
        let merge = if sql.is_empty() { Some(true) } else { None };
        self.spans(
            &mut needed,
            merge,
            has_word(sql, "SpanName"),
            params,
            picker,
        )
    }

    /// The encodings a read's rows can be read with: its own, and those of another signal sharing
    /// their number that can supply a row's metadata ([`TypedRead::metadata_encodings`]).
    fn row_encodings(&self) -> impl Iterator<Item = &'c ObservationEncoding> + '_ {
        self.encodings
            .iter()
            .copied()
            .chain(self.metadata_encodings())
    }

    /// Whether an encoding a read's rows can be read with has a field after the eighth. Only then
    /// does the read name a tail column, or select `TailStates` for a record's metadata.
    pub(crate) fn tail(&self) -> bool {
        self.row_encodings()
            .any(|e| e.fields.iter().any(|f| f.position >= HEAD_FIELDS))
    }

    fn inner(&self, view: &str, raw_columns: &[&str], where_: &[String]) -> String {
        let slots: BTreeSet<String> = self.row_encodings().flat_map(|e| e.slots()).collect();
        let tail = self.tail();
        let cols: Vec<String> = raw_columns
            .iter()
            .filter(|c| tail || **c != "TailStates")
            .map(|c| c.to_string())
            .chain(
                SLOT_COLUMNS
                    .iter()
                    .chain(&TAIL_COLUMNS)
                    .filter(|s| slots.contains(**s))
                    .map(|s| s.to_string()),
            )
            .map(|c| format!("{c} AS o_{}", raw_alias(&c)))
            .collect();
        let mut sql = format!("SELECT {} FROM {view}", cols.join(", "));
        if !where_.is_empty() {
            sql.push_str(&format!(" WHERE {}", where_.join(" AND ")));
        }
        sql
    }

    /// A single nonempty event name has an exact inverse only when the catalog
    /// maps it to one physical ID and that ID to no other name. In particular,
    /// distinct definitions can share the first 64 bits of an encoding ID.
    /// Unknown IDs map to the empty name and can't match this equality.
    pub(super) fn event_number(&self, filter: &FilterNode) -> Option<u64> {
        let FilterNode::Cmp {
            key,
            op,
            value: Value::Str(name),
            negated: false,
        } = filter
        else {
            return None;
        };
        if self.signal != Signal::Logs
            || self.prune.is_some()
            || key != "log.event_name"
            || op != "="
            || name.is_empty()
        {
            return None;
        }
        let number = self
            .encodings
            .iter()
            .find(|e| e.event_name == *name)?
            .number;
        self.encodings
            .iter()
            .all(|e| (e.number == number) == (e.event_name == *name))
            .then_some(number)
    }

    /// The typed predicate and only possible measure of a guarded, ungrouped log count or sum.
    /// An absent value reads as empty text. It fails a nonempty equality and converts to NULL
    /// for a numeric comparison, so both slots must have a value on every matching row.
    pub(super) fn event_range(
        &self,
        filter: &FilterNode,
        agg: &Agg,
        params: &Params,
    ) -> Result<Option<(String, Field)>, Fail> {
        let FilterNode::And(terms) = filter else {
            return Ok(None);
        };
        let [event, label, range] = terms.as_slice() else {
            return Ok(None);
        };
        fn comparison(term: &FilterNode) -> Option<(&str, &str, &Value)> {
            match term {
                FilterNode::Cmp {
                    key,
                    op,
                    value,
                    negated: false,
                } => Some((key, op, value)),
                _ => None,
            }
        }
        let (
            Some(("log.event_name", "=", Value::Str(name))),
            Some((label, "=", Value::Str(text))),
            Some((key, op @ ("<" | "<=" | ">" | ">="), bound)),
        ) = (comparison(event), comparison(label), comparison(range))
        else {
            return Ok(None);
        };
        if name.is_empty() || text.is_empty() {
            return Ok(None);
        }
        let Some(bound) = bound.numeric() else {
            return Ok(None);
        };
        let Some((encoding, label, number, mask)) = self.event_range_slots(name, label, key) else {
            return Ok(None);
        };
        match (agg.func.as_str(), agg.arg.as_deref()) {
            ("count", None) => {}
            ("sum", Some(arg))
                if resolve(Signal::Logs, arg)?.sql == resolve(Signal::Logs, key)?.sql => {}
            _ => return Ok(None),
        }

        // Keep the ordinary conversion through text even for large Int64 values.
        let field = Field {
            sql: format!("toString({number})"),
            kind: FieldKind::Attribute,
            num_sql: format!("toFloat64OrNull(toString({number}))"),
            unit: "1",
            present_sql: None,
        };
        let (mut predicate, bounds) = self.event_id(encoding, params);
        let value = params.add(ParamValue::Str(text.clone()), "String");
        let limit = params.add(ParamValue::Float(bound), "Float64");
        predicate.extend([
            format!("{label} = {value}"),
            format!("bitAnd(StatePack, {mask}) = 0"),
            format!("{} {op} {limit}", field.num_sql),
        ]);
        predicate.extend(bounds);
        Ok(Some((predicate.join(" AND "), field)))
    }

    /// Two mandatory values from one unambiguous event, with their shared state test.
    fn event_range_slots(
        &self,
        event: &str,
        label: &str,
        key: &str,
    ) -> Option<(u64, &str, &str, u32)> {
        let ids = self.prune.as_ref()?;
        if self.signal != Signal::Logs || ids.len() != 1 {
            return None;
        }
        let mut records = self
            .encodings
            .iter()
            .copied()
            .filter(|e| ids.contains(&e.number));
        let record = records.next()?;
        if records.next().is_some() || record.event_name != event {
            return None;
        }
        let captured = |name: &str, prefix: &str| {
            if never_absent(self.signal, name, self.catalog.stamp.as_ref()) {
                return None;
            }
            let name = name.strip_prefix("attributes.").unwrap_or(name);
            let field = record.captured(name)?;
            (field.slot.starts_with(prefix)
                && SLOT_COLUMNS.contains(&field.slot.as_str())
                && field.position < HEAD_FIELDS
                && record.static_value(name).is_none())
            .then_some(field)
        };
        let text = captured(label, "Str")?;
        let number = captured(key, "Int")?;
        // A four-bit state is captured (0) or truncated (8) iff the three low bits are zero.
        let mask = (7 << (STATE_BITS as usize * text.position))
            | (7 << (STATE_BITS as usize * number.position));
        Some((record.number, &text.slot, &number.slot, mask))
    }

    /// Bounds for a native event projection with a proven encoding ID.
    pub(super) fn event_where(&self, number: u64, params: &Params) -> String {
        let (first, last) = self.event_id(number, params);
        [first, last].concat().join(" AND ")
    }

    /// [`TypedRead::event_where`] in two parts: the conditions before the statement's own, and
    /// the bounds a pinned read tests after them (none for any other read, whose first part holds
    /// them). Both orders add the same parameters in the same order.
    fn event_id(&self, number: u64, params: &Params) -> (Vec<String>, Vec<String>) {
        let mut bounds = self.where_(params);
        let id = params.add(ParamValue::Int(number.into()), "UInt64");
        let id = format!("EncodingId = {id}");
        if self.pinned {
            let rows = bounds.split_off(self.bounds_len());
            let mut first = vec![id];
            first.extend(rows);
            (first, bounds)
        } else {
            bounds.push(id);
            (bounds, Vec::new())
        }
    }

    /// How many of [`TypedRead::where_`]'s conditions are bounds.
    fn bounds_len(&self) -> usize {
        usize::from(self.span.is_some()) * 2 + 1
    }

    /// Positive membership can select a pair of events sharing one Float slot.
    /// Keep rows without a value, even when the whole group has no values.
    pub(super) fn event_pair(
        &self,
        filter: &FilterNode,
        measure: &str,
        params: &Params,
    ) -> Option<(String, Field)> {
        let FilterNode::In {
            key,
            values,
            negated: false,
        } = filter
        else {
            return None;
        };
        if self.signal != Signal::Logs
            || self.prune.is_some()
            || key != "log.event_name"
            || never_absent(self.signal, measure, self.catalog.stamp.as_ref())
        {
            return None;
        }
        let mut names = BTreeSet::new();
        for value in values {
            match value {
                Value::Str(name) if !name.is_empty() => {
                    names.insert(name);
                }
                _ => return None,
            }
        }
        let mut events = self
            .encodings
            .iter()
            .copied()
            .filter(|e| names.contains(&e.event_name));
        let (first, second) = (events.next()?, events.next()?);
        // Missing IDs map to the empty name. Reject collisions, including
        // with an event outside the list sharing the same physical ID.
        if events.next().is_some()
            || first.number == second.number
            || self
                .encodings
                .iter()
                .filter(|e| e.number == first.number || e.number == second.number)
                .count()
                != 2
        {
            return None;
        }
        let name = measure.strip_prefix("attributes.").unwrap_or(measure);
        let captured = |event: &'c ObservationEncoding| {
            event.captured(name).filter(|f| {
                f.slot.starts_with("Float")
                    && SLOT_COLUMNS.contains(&f.slot.as_str())
                    && f.position < HEAD_FIELDS
                    && event.static_value(name).is_none()
            })
        };
        let (a, b) = (captured(first)?, captured(second)?);
        let slot = &a.slot;
        if *slot != b.slot {
            return None;
        }

        let mut predicates = self.where_(params);
        let left = params.add(ParamValue::Int(first.number.into()), "UInt64");
        let right = params.add(ParamValue::Int(second.number.into()), "UInt64");
        let pair = format!("EncodingId IN ({left}, {right})");
        if self.pinned {
            predicates.rotate_left(self.bounds_len());
            predicates.insert(0, pair);
        } else {
            predicates.push(pair);
        }
        // The low three state bits are zero for states 0 and 8.
        let mask = |f: &EncodedField| 7u32 << (STATE_BITS as usize * f.position);
        let (a, b) = (mask(a), mask(b));
        let mask = if a == b {
            a.to_string()
        } else {
            format!("if(EncodingId = {left}, {a}, {b})")
        };
        let present = format!("bitAnd(StatePack, {mask}) = 0");
        // Retain the decimal round trip. Parsing accepts inf, nan and
        // positive exponents without the collector's explicit plus sign.
        let field = Field {
            sql: format!("if({present}, {}, '')", float_text_sql(slot)),
            kind: FieldKind::Attribute,
            num_sql: format!("toFloat64OrNull(if({present}, toString({slot}), ''))"),
            unit: "1",
            present_sql: None,
        };
        Some((predicates.join(" AND "), field))
    }

    fn seen_filter(&self, params: &Params) -> String {
        match &self.span {
            Some(span) => {
                let start = time_param(params, span.start);
                format!("LastSeen >= toStartOfDay(toDateTime({start}))")
            }
            None => "1".into(),
        }
    }

    fn catalog_joins(&self, needed: &BTreeSet<String>, params: &Params) -> String {
        let mut joins = String::new();
        let seen = self.seen_filter(params);
        let names = self.names.borrow();
        if needed.contains("ObservationIds") || names.iter().any(|n| code_column(n).is_some()) {
            joins.push_str(&format!(
                " INNER JOIN (SELECT BindingId, argMax(ObservationId, LastSeen) AS ObservationId, argMax(CodeFunctionName, LastSeen) AS CodeFunctionName, argMax(CodeFilePath, LastSeen) AS CodeFilePath, argMax(CodeLineNumber, LastSeen) AS CodeLineNumber, argMax(Owner, LastSeen) AS Owner, argMax(PublicationRevision, LastSeen) AS PublicationRevision FROM obs_bindings WHERE {seen} GROUP BY BindingId) AS b ON b.BindingId = r.o_BindingId"
            ));
            self.catalogs_joined.borrow_mut().insert("obs_bindings");
        }
        if RESOURCE_COLUMNS.iter().any(|c| needed.contains(*c)) {
            joins.push_str(&format!(
                " INNER JOIN (SELECT ResourceId, argMax(ResourceAttributes, LastSeen) AS ResourceAttributes, argMax(ResourceSchemaUrl, LastSeen) AS ResourceSchemaUrl, argMax(ScopeName, LastSeen) AS ScopeName, argMax(ScopeVersion, LastSeen) AS ScopeVersion, argMax(ScopeSchemaUrl, LastSeen) AS ScopeSchemaUrl, argMax(ScopeAttributes, LastSeen) AS ScopeAttributes FROM obs_resources WHERE {seen} GROUP BY ResourceId) AS rr ON rr.ResourceId = r.o_ResourceId"
            ));
            self.catalogs_joined.borrow_mut().insert("obs_resources");
        }
        joins
    }

    fn resource_cols(
        &self,
        needed: &BTreeSet<String>,
        agg: &dyn Fn(&str) -> String,
    ) -> Vec<String> {
        let mut out = Vec::new();
        if needed.contains("ResourceAttributes") {
            let stored = format!("CAST(rr.ResourceAttributes, '{MAP}')");
            let stamped = match &self.catalog.stamp {
                Some(stamp) => format!(
                    "mapUpdate({stored}, map({}, {}))",
                    sql_text(&stamp.attribute),
                    stamp.value_sql
                ),
                None => stored,
            };
            out.push(format!("{} AS ResourceAttributes", agg(&stamped)));
        }
        for c in [
            "ScopeName",
            "ScopeVersion",
            "ResourceSchemaUrl",
            "ScopeSchemaUrl",
        ] {
            if needed.contains(c) {
                out.push(format!("{} AS {c}", agg(&format!("rr.{c}"))));
            }
        }
        if needed.contains("ScopeAttributes") {
            let scope = format!("CAST(rr.ScopeAttributes, '{MAP}')");
            out.push(format!("{} AS ScopeAttributes", agg(&scope)));
        }
        out
    }

    /// Whether `name`'s value comes from an encoding's fields and statics alone
    /// ([`TypedRead::row_value`]), not from the binding, the record or the catalog's stamp.
    fn plain_attribute(&self, name: &str) -> bool {
        let event_record = ["log.record.uid", "struct.capture.enclosing_span_id"];
        !(code_column(name).is_some()
            || (self.signal == Signal::Logs && event_record.contains(&name))
            || [
                "struct.capture.completion",
                "struct.capture.completion_reason",
                "struct.capture.metadata_version",
                CAPTURE_REFS,
                FIELD_STATES,
            ]
            .contains(&name)
            || self
                .catalog
                .stamp
                .as_ref()
                .is_some_and(|s| s.attribute == name))
    }

    /// Whether the statement outgrew [`LIST_STATEMENT_BYTES`] and every slot is one
    /// [`slot_source`] reads: the read builds its attribute map and field states from lists of
    /// numbers, and binds its arrays.
    fn wide_fields(&self) -> bool {
        self.lists.get() && self.can_list()
    }

    /// Whether the read can build its attributes from lists: it reads encodings, and every slot is
    /// one [`slot_source`] reads.
    fn can_list(&self) -> bool {
        !self.encodings.is_empty()
            && self
                .encodings
                .iter()
                .flat_map(|e| e.attribute_fields())
                .all(|f| slot_source(&f.slot).is_some())
    }

    /// The attribute map from arrays, when the read builds from lists ([`Self::wide_fields`]);
    /// `None` to build it a column a name.
    fn wide(&self, names: &[String], allowed: Option<&BTreeSet<u64>>) -> Option<Wide> {
        if !self.wide_fields() {
            return None;
        }
        let names: Vec<(&String, bool)> =
            names.iter().map(|n| (n, self.plain_attribute(n))).collect();
        // One list per number: encodings whose IDs share their first 8 bytes merge, each name
        // from the first of them that captures it, else the first that holds it static, as
        // `row_value` reads it.
        type Carried<'a> = BTreeMap<usize, (Source, usize, usize, &'a str)>;
        let mut numbers: Vec<(u64, Carried)> = Vec::new();
        let mut places: BTreeMap<u64, usize> = BTreeMap::new();
        for e in &self.encodings {
            if allowed.is_some_and(|ids| !ids.contains(&e.number)) {
                continue;
            }
            let place = *places.entry(e.number).or_insert_with(|| {
                numbers.push((e.number, BTreeMap::new()));
                numbers.len() - 1
            });
            let Some((_, carried)) = numbers.get_mut(place) else {
                continue;
            };
            for (rank, (name, plain)) in names.iter().enumerate() {
                let open = match carried.get(&rank) {
                    None => true,
                    Some((source, ..)) => *source == Source::Static,
                };
                if !plain || !open {
                    continue;
                }
                if let Some(f) = e.captured(name) {
                    let (source, index) = slot_source(&f.slot)?;
                    carried.insert(rank, (source, index, f.position, ""));
                } else if let Some(text) = e.static_value(name) {
                    carried
                        .entry(rank)
                        .or_insert((Source::Static, 0, NO_FIELD, text));
                }
            }
        }
        let (mut encodings, mut statics) = (Vec::new(), Vec::new());
        for (number, carried) in numbers {
            let mut entries = Vec::new();
            for (rank, (source, index, position, text)) in carried {
                if source == Source::Static {
                    statics.push(text.to_string());
                    entries.push((rank, source, statics.len(), position));
                } else {
                    entries.push((rank, source, index, position));
                }
            }
            encodings.push((number, entries));
        }
        Some(Wide { encodings, statics })
    }

    /// The names of the attribute map: every name of the signal's encodings, but of an event read
    /// only those of the encodings it reads, as no other encoding's row is in its relation.
    fn map_names(&self) -> Vec<String> {
        let names = match (self.signal, self.events_read()) {
            (Signal::Logs, Some(read)) => read
                .iter()
                .flat_map(|e| e.attribute_names())
                .map(str::to_owned)
                .collect(),
            _ => self.catalog.names(self.signal),
        };
        let mut out: Vec<String> = names.iter().cloned().collect();
        out.extend(
            typed_record_names(self.signal, self.catalog.stamp.as_ref())
                .into_iter()
                .filter(|n| !names.contains(*n))
                .map(str::to_string),
        );
        out
    }

    /// The encodings an event read's rows can have, when its pruning or [`TypedRead::narrow_events`]
    /// left fewer than the catalog's: `None` when it reads every encoding of the signal.
    fn events_read(&self) -> Option<Vec<&'c ObservationEncoding>> {
        let read: Vec<&ObservationEncoding> = self
            .encodings
            .iter()
            .copied()
            .filter(|e| {
                self.prune
                    .as_ref()
                    .is_none_or(|ids| ids.contains(&e.number))
            })
            .collect();
        (read.len() < self.catalog.of(self.signal).len()).then_some(read)
    }

    fn prune_where(&self, params: &Params) -> Option<String> {
        self.prune.as_ref().map(|prune| {
            if prune.is_empty() {
                return "EncodingId IN (NULL)".to_string();
            }
            format!("EncodingId IN {}", id_set(prune.iter().copied(), params))
        })
    }

    fn events(&self, needed: &mut BTreeSet<String>, params: &Params) -> String {
        let where_ = if self.pinned {
            let mut where_: Vec<String> = self.prune_where(params).into_iter().collect();
            where_.extend(self.row_where(params));
            where_
        } else {
            let mut where_ = self.where_(params);
            where_.extend(self.prune_where(params));
            where_
        };
        let inner = self.inner("obs_events", &RAW_EVENT_COLUMNS, &where_);
        let map_names = if needed.contains("LogAttributes") {
            self.map_names()
        } else {
            Vec::new()
        };
        let wide = if needed.contains("LogAttributes") {
            self.wide(&map_names, self.prune.as_ref())
        } else {
            None
        };
        for name in &map_names {
            if wide.is_none() || !self.plain_attribute(name) {
                self.attr(name);
            }
        }
        let mut cols: Vec<String> = vec![
            "r.o_Timestamp AS Timestamp".into(),
            "toDateTime(r.o_Timestamp) AS TimestampTime".into(),
            "r.o_ServiceName AS ServiceName".into(),
            "r.o_IngestedAt AS IngestedAt".into(),
            "'' AS Body".into(),
            format!("{} AS TraceId", id_text("r.o_TraceId", ZERO_TRACE)),
            format!("{} AS SpanId", id_text("r.o_SpanId", ZERO_SPAN)),
            "toUInt8(r.o_TraceFlags) AS TraceFlags".into(),
            "r.o_EncodingId AS EncodingId".into(),
            "r.o_StatePack AS StatePack".into(),
            "r.o_BindingId AS BindingId".into(),
            "r.o_BatchSeed AS BatchSeed".into(),
            "r.o_Position AS Position".into(),
        ];
        if self.tail() {
            cols.insert(10, "r.o_TailStates AS TailStates".into());
        }
        let mut arrays = EncodingArrays {
            params: self.wide_fields().then_some(params),
            ..Default::default()
        };
        if needed.contains("EventName") {
            cols.push(format!(
                "{} AS EventName",
                self.constant(Const::EventName, EMPTY, "r", &mut arrays)
            ));
        }
        if needed.contains("SeverityText") {
            cols.push(format!(
                "{} AS SeverityText",
                self.constant(Const::SeverityText, EMPTY, "r", &mut arrays)
            ));
        }
        if needed.contains("SeverityNumber") {
            cols.push(format!(
                "toUInt8({}) AS SeverityNumber",
                self.constant(Const::SeverityNumber, "0", "r", &mut arrays)
            ));
        }
        if needed.contains("RowId") {
            cols.push(format!("{TYPED_ROW_ID} AS RowId"));
        }
        if needed.contains("ObservationIds") {
            cols.push("arrayFilter(x -> x != '', [b.ObservationId]) AS ObservationIds".into());
        }
        if needed.contains("LogAttributes") || needed.contains("ObservationIds") {
            cols.extend([
                "b.ObservationId AS BindingObservationId".to_string(),
                "b.Owner AS BindingOwner".to_string(),
                "b.PublicationRevision AS BindingRevision".to_string(),
            ]);
            needed.insert("ObservationIds".into());
        }
        cols.extend(self.resource_cols(needed, &|x: &str| x.to_string()));
        if let Some(shared) = &self.shared_event_slots {
            cols.push(format!(
                "bitAnd(r.o_StatePack, {}) = 0 AS slots_present",
                shared.mask
            ));
        }
        let names = self.names.borrow().clone();
        for (index, name) in names.iter().enumerate() {
            let (text, is_set) = if let Some(slot) = self
                .shared_event_slots
                .as_ref()
                .and_then(|shared| shared.slots.get(name))
            {
                (
                    format!("if(slots_present, {}, '')", slot_text_sql(slot, "r")),
                    "slots_present".to_string(),
                )
            } else {
                self.row_value(name, "r", &mut arrays, None)
            };
            cols.push(format!("{text} AS a{index}"));
            cols.push(format!("{is_set} AS p{index}"));
        }
        if let Some(wide) = &wide {
            let (names, columns) = self.wide_names(&map_names, params, &mut arrays);
            let entries = wide.entries("r", &mut arrays);
            cols.push(format!(
                "{} AS LogAttributes",
                wide.map(&entries, &names, &columns)
            ));
        } else if needed.contains("LogAttributes") {
            cols.push(format!("{} AS LogAttributes", self.attribute_map()));
        }
        let joins = self.catalog_joins(needed, params);
        format!("SELECT {} FROM ({inner}) AS r{joins}", cols.join(", "))
    }

    /// A wide map's names, bound as one parameter, and the rank and column of each name it reads
    /// from its own column ([`Wide::map`]).
    fn wide_names(
        &self,
        map_names: &[String],
        params: &Params,
        arrays: &mut EncodingArrays,
    ) -> (String, Vec<(usize, usize)>) {
        let texts = map_names.iter().map(ParamValue::str).collect();
        let names = arrays.bind(params, texts, "Array(String)");
        let index = |n: &str| self.names.borrow().iter().position(|x| x == n);
        let columns = map_names
            .iter()
            .enumerate()
            .filter(|(_, n)| !self.plain_attribute(n))
            .filter_map(|(rank, n)| index(n).map(|i| (rank, i)))
            .collect();
        (names, columns)
    }

    fn attribute_map(&self) -> String {
        let names = self.map_names();
        let index = |n: &str| self.names.borrow().iter().position(|x| x == n).unwrap_or(0);
        let keys: Vec<String> = names.iter().map(|n| lit(n)).collect();
        let values: Vec<String> = names.iter().map(|n| format!("a{}", index(n))).collect();
        let sets: Vec<String> = names.iter().map(|n| format!("p{}", index(n))).collect();
        let (keys, values, sets) = (
            format!("[{}]", keys.join(", ")),
            format!("[{}]", values.join(", ")),
            format!("[{}]", sets.join(", ")),
        );
        format!(
            "CAST(mapFromArrays(arrayFilter((k, p) -> p = 1, {keys}, {sets}), arrayFilter((v, p) -> p = 1, {values}, {sets})), '{MAP}')"
        )
    }

    fn needs_merge(&self, needed: &BTreeSet<String>, span_name_read: bool) -> bool {
        let updates: Vec<&&ObservationEncoding> = self
            .encodings
            .iter()
            .filter(|e| e.span_kind.is_empty())
            .collect();
        if updates.is_empty() {
            return false;
        }
        if needed.contains("SpanAttributes") || needed.contains("ObservationIds") {
            return true;
        }
        if span_name_read
            && updates
                .iter()
                .any(|e| e.span_name_field >= 0 || !e.span_name_literal.is_empty())
        {
            return true;
        }
        for name in self.names.borrow().iter() {
            if code_column(name).is_some() || name == CAPTURE_REFS || name == FIELD_STATES {
                return true;
            }
            if updates.iter().any(|e| e.has_any(&[name])) {
                return true;
            }
        }
        false
    }

    /// Filter and order get a fresh resolver so that selected fields cannot force a merge.
    pub(crate) fn creator_read(&self) -> Result<Self, ConditionError> {
        Self::new(
            Signal::Traces,
            self.catalog,
            self.span,
            self.prune.clone(),
            self.trace_ids.clone(),
            self.span_ids.clone(),
            &["RawIds"],
            Vec::new(),
            None,
        )
    }

    /// `results._span_top_creators.build`. One span's contributions arrive together, but
    /// catalog rows can lag. Exclude spans that would lose rows in the outer joins before
    /// the limit, so they cannot displace older eligible spans.
    pub(crate) fn pick_creators(
        mut self,
        sql: &str,
        params: &Params,
        joins: &BTreeSet<&str>,
        merge_keys: bool,
    ) -> Result<String, Fail> {
        let needed = self.needed(sql);
        let seen = self.seen_filter(params);
        let mut extra = Vec::new();
        let mut missing = Vec::new();
        for (table, id) in [
            ("obs_bindings", "BindingId"),
            ("obs_resources", "ResourceId"),
        ] {
            if !joins.contains(table) {
                continue;
            }
            let ids = format!("(SELECT {id} FROM {table} WHERE {seen})");
            if table != "obs_resources" || !RESOURCE_COLUMNS.iter().any(|c| needed.contains(*c)) {
                extra.push(format!("{id} IN {ids}"));
            }
            missing.push(format!("{id} NOT IN {ids}"));
        }
        // A merged picker checks completeness after catalog filters in HAVING.
        if !merge_keys && !missing.is_empty() {
            let mut bad = self.where_(params);
            bad.extend([
                "Contributions > 1".into(),
                "Contribution > 0".into(),
                format!("({})", missing.join(" OR ")),
            ]);
            extra.push(format!(
                "(TraceId, SpanId) NOT IN (SELECT TraceId, SpanId FROM obs_spans WHERE {})",
                bad.join(" AND ")
            ));
        }
        self.raw_where.extend(extra);
        self.sized(sql, params, &|| {
            self.spans(
                &mut needed.clone(),
                Some(merge_keys),
                has_word(sql, "SpanName"),
                params,
                None,
            )
        })
    }

    fn spans(
        &self,
        needed: &mut BTreeSet<String>,
        merge: Option<bool>,
        span_name_read: bool,
        params: &Params,
        picker: Option<&dyn Fn() -> Result<Option<String>, Fail>>,
    ) -> Result<String, Fail> {
        let map_names = self.map_names();
        let wide = if needed.contains("SpanAttributes") {
            self.wide(&map_names, None)
        } else {
            None
        };
        if needed.contains("SpanAttributes") {
            for name in &map_names {
                if wide.is_none() || !self.plain_attribute(name) {
                    self.attr(name);
                }
            }
        }
        let merge = merge.unwrap_or_else(|| self.needs_merge(needed, span_name_read));
        let mut raw_columns: Vec<&str> = RAW_SPAN_COLUMNS.to_vec();
        if needed.contains("Links") {
            raw_columns.extend(LINK_COLUMNS);
        }
        let mut single_where = if self.pinned {
            self.row_where(params)
        } else {
            self.where_(params)
        };
        let mut multi_where = if !self.span_candidates.is_empty() && !self.pinned {
            single_where.clone()
        } else {
            self.where_(params)
        };
        let contribution = if merge {
            "Contributions = 1"
        } else {
            "Contribution = 0"
        };
        if self.pinned {
            let rows = single_where;
            single_where = self.prune_where(params).into_iter().collect();
            single_where.push(contribution.into());
            single_where.extend(rows);
        } else {
            single_where.push(contribution.into());
            single_where.extend(self.prune_where(params));
        }
        multi_where.push("Contributions > 1".into());
        // In a large catalog even unused names and kinds repeat the whole encoding
        // ID list. Aggregates and discovery name the columns they need. Keep small,
        // recorded reads unchanged. Discovery and trace results bind repeated arrays.
        let large = self.encodings.len() > 64;
        let bind = (self.span.is_none() || self.trace_result) && large;
        let project_all = !(bind || (large && self.span_aggregate));
        let mut arrays = EncodingArrays {
            params: (bind || self.wide_fields()).then_some(params),
            ..Default::default()
        };
        let mut single: Vec<String> = vec![
            "r.o_Timestamp AS Timestamp".into(),
            "r.o_ServiceName AS ServiceName".into(),
        ];
        let mut grouped: Vec<String> = vec![
            "any(r.o_Timestamp) AS Timestamp".into(),
            "any(r.o_ServiceName) AS ServiceName".into(),
        ];
        if project_all || span_name_read {
            let literal = self.constant(Const::SpanNameLiteral, "''", "r", &mut arrays);
            let (name, name_set) = self.span_name_row("r", &mut arrays, &literal);
            if bind && name == literal {
                single.push(format!("{literal} AS SpanName"));
            } else {
                single.push(format!("if({name_set} = 1, {name}, {literal}) AS SpanName"));
            }
            grouped.push(format!("ifNull(nullIf(argMaxIf({name}, r.o_Contribution, {name_set} = 1), ''), argMin({literal}, r.o_Contribution)) AS SpanName"));
        }
        if project_all || needed.contains("SpanKind") {
            let kind = self.constant(Const::SpanKind, "''", "r", &mut arrays);
            single.push(format!("{kind} AS SpanKind"));
            grouped.push(format!("argMin({kind}, r.o_Contribution) AS SpanKind"));
        }
        let completion = "if(r.o_Completion = 'complete', 'complete', 'incomplete')";
        single.extend([
            "toString(r.o_StatusCode) AS StatusCode".into(),
            "r.o_StatusMessage AS StatusMessage".into(),
            "r.o_Duration AS Duration".into(),
            "r.o_Duration / 1000000 AS DurationMs".into(),
            format!("{completion} AS CaptureCompletion"),
            format!("{} AS TraceId", id_text("r.o_TraceId", ZERO_TRACE)),
            format!("{} AS SpanId", id_text("r.o_SpanId", ZERO_SPAN)),
            format!("{} AS ParentSpanId", id_text("r.o_ParentSpanId", ZERO_SPAN)),
            "r.o_TraceState AS TraceState".into(),
            "r.o_IngestedAt AS IngestedAt".into(),
            format!(
                "toUInt16({}) AS SpanContributions",
                if merge { "1" } else { "r.o_Contributions" }
            ),
            "toString(r.o_Completion) AS SpanCompletion".into(),
        ]);
        grouped.extend([
            "any(toString(r.o_StatusCode)) AS StatusCode".into(),
            "any(r.o_StatusMessage) AS StatusMessage".into(),
            "any(r.o_Duration) AS Duration".into(),
            "any(r.o_Duration) / 1000000 AS DurationMs".into(),
            format!("any({completion}) AS CaptureCompletion"),
            format!("{} AS TraceId", id_text("any(r.o_TraceId)", ZERO_TRACE)),
            format!("{} AS SpanId", id_text("any(r.o_SpanId)", ZERO_SPAN)),
            format!(
                "{} AS ParentSpanId",
                id_text("any(r.o_ParentSpanId)", ZERO_SPAN)
            ),
            "any(r.o_TraceState) AS TraceState".into(),
            "max(r.o_IngestedAt) AS IngestedAt".into(),
            "toUInt16(any(r.o_Contributions)) AS SpanContributions".into(),
            "any(toString(r.o_Completion)) AS SpanCompletion".into(),
        ]);
        if needed.contains("ObservationIds") {
            single.push("arrayFilter(x -> x != '', [b.ObservationId]) AS ObservationIds".into());
            grouped.push(
                "arrayFilter(x -> x != '', groupUniqArray(b.ObservationId)) AS ObservationIds"
                    .into(),
            );
        }
        if needed.contains("SpanAttributes") {
            let tail_states = if self.tail() { ", r.o_TailStates" } else { "" };
            single.push(format!("[tuple(toUInt8(0), r.o_EncodingId, r.o_StatePack, b.ObservationId, b.Owner, b.PublicationRevision, toString(r.o_ContributionCompletion){tail_states})] AS Contributed"));
            grouped.push(format!("arraySort(x -> x.1, groupUniqArray(tuple(r.o_Contribution, r.o_EncodingId, r.o_StatePack, b.ObservationId, b.Owner, b.PublicationRevision, toString(r.o_ContributionCompletion){tail_states}))) AS Contributed"));
            needed.insert("ObservationIds".into());
        }
        single.extend(self.resource_cols(needed, &|x: &str| x.to_string()));
        grouped.extend(
            self.resource_cols(needed, &|x: &str| format!("argMin({x}, r.o_Contribution)")),
        );
        if needed.contains("Links") {
            let links = [
                (
                    format!(
                        "arrayMap(x -> {}, r.o_LinksTraceId)",
                        id_text("x", ZERO_TRACE)
                    ),
                    "`Links.TraceId`",
                ),
                (
                    format!(
                        "arrayMap(x -> {}, r.o_LinksSpanId)",
                        id_text("x", ZERO_SPAN)
                    ),
                    "`Links.SpanId`",
                ),
                ("r.o_LinksTraceState".to_string(), "`Links.TraceState`"),
                (
                    format!("CAST(r.o_LinksAttributes, 'Array({MAP})')"),
                    "`Links.Attributes`",
                ),
            ];
            single.extend(links.iter().map(|(v, n)| format!("{v} AS {n}")));
            grouped.extend(
                links
                    .iter()
                    .map(|(v, n)| format!("argMin({v}, r.o_Contribution) AS {n}")),
            );
        }
        // Decide whether updates matter against the full catalog first. Only the
        // creator-only branch applies its ID filter to every row in the relation.
        let allowed = if large && self.span_aggregate && !merge {
            self.prune.as_ref().filter(|ids| !ids.is_empty())
        } else {
            None
        };
        let names = self.names.borrow().clone();
        for (index, name) in names.iter().enumerate() {
            let (text, is_set) = self.row_value(name, "r", &mut arrays, allowed);
            single.push(format!("{text} AS a{index}"));
            single.push(format!("{is_set} AS p{index}"));
            if let Some(column) = code_column(name) {
                grouped.push(format!("ifNull(toString(argMaxIf(b.{column}, r.o_Contribution, isNotNull(b.{column}))), '') AS a{index}"));
                grouped.push(format!(
                    "toUInt8(countIf(isNotNull(b.{column})) > 0) AS p{index}"
                ));
            } else if [
                "struct.capture.completion",
                "struct.capture.completion_reason",
                "struct.capture.metadata_version",
                CAPTURE_REFS,
            ]
            .contains(&name.as_str())
                || self
                    .catalog
                    .stamp
                    .as_ref()
                    .is_some_and(|s| s.attribute == *name)
            {
                grouped.push(format!("any({text}) AS a{index}"));
                grouped.push(format!("toUInt8(any({is_set})) AS p{index}"));
            } else {
                grouped.push(format!(
                    "argMaxIf({text}, r.o_Contribution, {is_set} = 1) AS a{index}"
                ));
                let merged = (name == FIELD_STATES)
                    .then(|| self.merged_field_states_present(&mut arrays))
                    .flatten();
                match merged {
                    Some(present) => grouped.push(format!("{present} AS p{index}")),
                    None => grouped.push(format!("toUInt8(max({is_set})) AS p{index}")),
                }
            }
        }
        // A wide map's names travel as a parameter, its per-name columns only for the others.
        let wide_map = wide
            .as_ref()
            .map(|_| self.wide_names(&map_names, params, &mut arrays));
        if let (Some(wide), Some((names, columns))) = (&wide, &wide_map) {
            let entries = wide.entries("r", &mut arrays);
            single.push(format!(
                "{} AS SpanAttributes",
                wide.map(&entries, names, columns)
            ));
            grouped.push(format!(
                "arrayFold((acc, c) -> mapUpdate(acc, mapFromArrays(arrayMap(e -> e.1, c.2), arrayMap(e -> e.2, c.2))), arraySort(y -> y.1, groupArray(tuple(r.o_Contribution, {entries}))), CAST(map(), 'Map(UInt32, String)')) AS {WIDE_COLUMN}"
            ));
        } else if needed.contains("SpanAttributes") {
            single.push(format!("{} AS SpanAttributes", self.attribute_map()));
            grouped.push(format!("{} AS SpanAttributes", self.attribute_map()));
        }
        if needed.contains("RawIds") {
            for column in ["r.o_TraceId AS RawTraceId", "r.o_SpanId AS RawSpanId"] {
                single.push(column.into());
                grouped.push(column.into());
            }
        }
        let joins = self.catalog_joins(needed, params);
        let mut one = format!(
            "SELECT {} FROM ({}) AS r{joins}",
            single.join(", "),
            self.inner("obs_spans", &raw_columns, &single_where)
        );
        let grouped_inner: Vec<&String> = grouped
            .iter()
            .filter(|c| !c.ends_with(" AS SpanAttributes"))
            .collect();
        if !merge {
            if needed.contains("SpanAttributes") {
                one = format!("SELECT * EXCEPT (SpanAttributes), SpanAttributes FROM ({one})");
            }
            return Ok(one);
        }
        // Rank creators or a narrow merge first. Expand every contribution of the
        // selected spans, including single-row spans.
        let picked = match picker {
            Some(build) => build()?,
            None => None,
        };
        let (source, candidates) = if let Some(sql) = &picked {
            let keys = format!("SELECT tuple(min(k_ts), max(k_ts), groupUniqArray(k_trace), groupUniqArray(tuple(k_trace, k_span))) FROM ({sql})");
            let mut eligible = self.where_(params);
            eligible.extend([
                "Timestamp >= __picked.1".into(),
                "Timestamp <= __picked.2".into(),
                "TraceId IN __picked.3".into(),
                "has(__picked.4, tuple(TraceId, SpanId))".into(),
            ]);
            (
                format!(
                    "WITH ({keys}) AS __picked {}",
                    self.inner("obs_spans", &raw_columns, &eligible)
                ),
                String::new(),
            )
        } else {
            (
                self.inner("obs_spans", &raw_columns, &multi_where),
                self.candidate_joins(&multi_where, params, &mut arrays),
            )
        };
        let grouped_inner: Vec<String> = grouped_inner.into_iter().cloned().collect();
        let mut many = format!(
            "SELECT {}, countIf(r.o_Contribution = 0) AS SpanCopies FROM ({source}) AS r{candidates}{joins} GROUP BY r.o_TraceId, r.o_SpanId HAVING uniqExact(r.o_Contribution) = any(r.o_Contributions)",
            grouped_inner.join(", ")
        );
        many = format!(
            "SELECT * EXCEPT (SpanCopies) FROM ({many}) ARRAY JOIN range(SpanCopies) AS SpanCopy"
        );
        if let (Some(wide), Some((names, columns))) = (&wide, &wide_map) {
            let entries = format!("arrayZip(mapKeys({WIDE_COLUMN}), mapValues({WIDE_COLUMN}))");
            many = format!(
                "SELECT * EXCEPT ({WIDE_COLUMN}), {} AS SpanAttributes FROM ({many})",
                wide.map(&entries, names, columns)
            );
            one = format!("SELECT * EXCEPT (SpanAttributes), SpanAttributes FROM ({one})");
        } else if needed.contains("SpanAttributes") {
            many = format!(
                "SELECT *, {} AS SpanAttributes FROM ({many})",
                self.attribute_map()
            );
            one = format!("SELECT * EXCEPT (SpanAttributes), SpanAttributes FROM ({one})");
        }
        if picked.is_some() || !self.span_candidates.is_empty() {
            return Ok(many);
        }
        Ok(format!("{one} UNION ALL {many}"))
    }
}

// ------------------------------------------------------------------------------ rule 2 and metadata

fn never_absent(signal: Signal, name: &str, stamp: Option<&Stamp>) -> bool {
    let stamped = |n: &str| stamp.is_some_and(|s| s.attribute == n);
    if standard(signal, name).is_some()
        || SPECIAL.contains(&name)
        || stamped(name)
        || code_column(name).is_some()
        || NEVER_ABSENT_PREFIXES.iter().any(|p| name.starts_with(p))
    {
        return true;
    }
    let key = name.strip_prefix("attributes.").unwrap_or(name);
    SPECIAL.contains(&key)
        || stamped(key)
        || code_column(key).is_some()
        || key.starts_with("struct.capture.")
        || (ENVIRONMENT_KEYS.contains(&key) && name.starts_with("resource."))
}

fn names_for(signal: Signal, name: &str) -> Vec<String> {
    let key = name.strip_prefix("attributes.").unwrap_or(name);
    if signal == Signal::Traces && HTTP_STATUS_CODE_KEYS.contains(&key) {
        return HTTP_STATUS_CODE_KEYS
            .iter()
            .map(|k| k.to_string())
            .collect();
    }
    vec![key.to_string()]
}

fn not_empty_or_false(v: &Value) -> bool {
    match v {
        Value::Str(s) => !s.is_empty(),
        Value::Bool(b) => *b,
        _ => true,
    }
}

/// `_pruning_key`: the name a top-level `AND` term reads when it is false for every absent value.
fn pruning_key(node: &FilterNode) -> Option<&str> {
    match node {
        FilterNode::Cmp {
            key,
            op,
            value,
            negated: false,
        } => match op.as_str() {
            "<" | "<=" | ">" | ">=" => {
                matches!(value, Value::Int(_) | Value::Float(_)).then_some(key.as_str())
            }
            "=" if not_empty_or_false(value) => Some(key),
            _ => None,
        },
        FilterNode::In {
            key,
            values,
            negated: false,
        } if values.iter().all(not_empty_or_false) => Some(key),
        FilterNode::Between {
            key,
            negated: false,
            ..
        } => Some(key),
        FilterNode::Exists {
            key,
            negated: false,
        } => Some(key),
        _ => None,
    }
}

/// `observation.pruning`: (the encodings a typed read may be limited to, or None; whether the typed
/// read finds nothing). A query's `derived` names never prune: one is computed, not stored, and a
/// map's `default` holds for an absent source.
pub fn pruning(
    signal: Signal,
    filter: Option<&FilterNode>,
    catalog: &ObservationCatalog,
    derived: &[Derived],
) -> (Option<BTreeSet<u64>>, bool) {
    let Some(node) = filter else {
        return (None, false);
    };
    let terms: Vec<&FilterNode> = match node {
        FilterNode::And(items) => items.iter().collect(),
        other => vec![other],
    };
    let mut allowed: Option<BTreeSet<u64>> = None;
    let mut missing = false;
    for term in terms {
        let Some(key) = pruning_key(term) else {
            continue;
        };
        if never_absent(signal, key, catalog.stamp.as_ref())
            || derived.iter().any(|d| d.name == key)
        {
            continue;
        }
        let names = names_for(signal, key);
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let having: BTreeSet<u64> = catalog
            .with_name(signal, &refs)
            .iter()
            .map(|e| e.number)
            .collect();
        missing = missing || having.is_empty();
        allowed = Some(match allowed {
            None => having,
            Some(a) => a.intersection(&having).copied().collect(),
        });
    }
    match allowed {
        None => (None, false),
        Some(a) => {
            let empty = if signal == Signal::Traces {
                missing
            } else {
                a.is_empty()
            };
            (Some(a), empty)
        }
    }
}

/// Why a query's Observation statement is skipped (rule 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatementSkip {
    NoSource,
    NoEncodingOfSignal,
    NoEncodingHasName,
}

impl StatementSkip {
    /// `observation.skip_reason`'s text, in `words`.
    pub fn text(self, words: &crate::scope::Words) -> String {
        match self {
            StatementSkip::NoSource => "no Observation source".to_string(),
            StatementSkip::NoEncodingOfSignal => format!(
                "the {} has no Observation encoding of this signal",
                words.owner
            ),
            StatementSkip::NoEncodingHasName => {
                "no Observation encoding has a name the filter requires".to_string()
            }
        }
    }
}

/// `observation.skip_reason`: why a query's Observation statement is skipped (rule 2), or None.
pub fn skip_reason(
    signal: Signal,
    filter: Option<&FilterNode>,
    catalog: Option<&ObservationCatalog>,
    derived: &[Derived],
) -> Option<StatementSkip> {
    let Some(catalog) = catalog else {
        return Some(StatementSkip::NoSource);
    };
    if signal == Signal::Metrics {
        return Some(StatementSkip::NoSource);
    }
    if !catalog.has_encodings(signal) {
        return Some(StatementSkip::NoEncodingOfSignal);
    }
    if pruning(signal, filter, catalog, derived).1 {
        return Some(StatementSkip::NoEncodingHasName);
    }
    None
}

/// `re.match(r"^[0-9a-f]{n}$", v)`: `$` also matches before one trailing newline.
fn is_hex_id(v: &str, width: usize) -> bool {
    let body = v.strip_suffix('\n').unwrap_or(v);
    body.len() == width
        && body
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `observation.id_equalities`: top-level `trace_id = '<hex>'` and `span_id = '<hex>'` literals.
pub fn id_equalities(filter: Option<&FilterNode>) -> (Vec<String>, Vec<String>) {
    let Some(node) = filter else {
        return (Vec::new(), Vec::new());
    };
    let terms: Vec<&FilterNode> = match node {
        FilterNode::And(items) => items.iter().collect(),
        other => vec![other],
    };
    let mut traces = Vec::new();
    let mut spans = Vec::new();
    for term in terms {
        let FilterNode::Cmp {
            key,
            op,
            value: Value::Str(v),
            negated: false,
        } = term
        else {
            continue;
        };
        if op != "=" {
            continue;
        }
        let width = match key.as_str() {
            "trace_id" => 32,
            "span_id" => 16,
            _ => 0,
        };
        let all_zero = v.chars().all(|c| c == '0') && !v.is_empty();
        if width != 0 && is_hex_id(v, width) && !all_zero {
            if width == 32 {
                traces.push(v.clone());
            } else {
                spans.push(v.clone());
            }
        }
    }
    (traces, spans)
}

fn filter_uses(node: &FilterNode, out: &mut Vec<(String, bool)>) {
    match node {
        FilterNode::Or(items) | FilterNode::And(items) => {
            for item in items {
                filter_uses(item, out);
            }
        }
        FilterNode::Not(item) => filter_uses(item, out),
        other => {
            if let Some(key) = other.key() {
                out.push((key.to_string(), matches!(other, FilterNode::Exists { .. })));
            }
        }
    }
}

/// `observation.metadata_key`.
pub fn metadata_key(signal: Signal, name: &str) -> Option<&'static str> {
    let key = name.strip_prefix("attributes.").unwrap_or(name);
    let found = CAPTURE_METADATA.iter().find(|m| **m == key)?;
    standard(signal, name).is_none().then_some(*found)
}

/// `observation.check_capture_metadata` (without `selected` or a distribution field): refuse
/// `struct.capture.refs` and `field_states` beyond `EXISTS`/`NOT EXISTS` where there are encodings
/// of the query's signal, the sources of the derived fields the query uses included.
pub fn check_capture_metadata(
    query: &Query,
    catalog: Option<&ObservationCatalog>,
    parser: &dyn Parser,
) -> Result<(), Fail> {
    check_capture_metadata_of(query, catalog, parser, None, &[])
}

/// `observation.check_capture_metadata(query, catalog, distribution_field=..., selected=...)`: as
/// [`check_capture_metadata`], with a distribution's field as one more use, and `selected` (what a
/// result returns) checked only through the derived fields it names: selecting the metadata itself
/// is served (the server rebuilds its text), but a derived field selected over it would compute over
/// the typed row's empty text.
pub fn check_capture_metadata_of(
    query: &Query,
    catalog: Option<&ObservationCatalog>,
    parser: &dyn Parser,
    distribution_field: Option<&str>,
    selected: &[String],
) -> Result<(), Fail> {
    let Some(catalog) = catalog else {
        return Ok(());
    };
    if !catalog.has_encodings(query.signal) {
        return Ok(());
    }
    let mut uses: Vec<(String, bool)> = Vec::new();
    if let Some(text) = query.filter_text() {
        filter_uses(&call::filter(parser, text)?, &mut uses);
    }
    uses.extend(query.group_by.iter().map(|k| (k.clone(), false)));
    if let Some(pe) = &query.per_entity {
        uses.extend(pe.by.iter().map(|k| (k.clone(), false)));
    }
    let texts = [
        query.aggregation.as_deref(),
        query.per_entity.as_ref().map(|pe| pe.aggregation.as_str()),
    ];
    for text in texts.into_iter().flatten().filter(|t| !t.is_empty()) {
        let agg = call::aggregation(parser, text)?;
        uses.extend(
            [agg.arg, agg.order_by]
                .into_iter()
                .flatten()
                .filter(|k| !k.is_empty())
                .map(|k| (k, false)),
        );
    }
    if let Some(text) = query.having_text() {
        let having = call::having(parser, text)?;
        // `planner._having_aggregations`: the right operand of a comparison first.
        for agg in having_aggregations(&having, Operands::RightFirst) {
            uses.extend(
                [&agg.arg, &agg.order_by]
                    .into_iter()
                    .flatten()
                    .filter(|k| !k.is_empty())
                    .map(|k| (k.clone(), false)),
            );
        }
    }
    for o in query.order.iter().flatten() {
        uses.push((o.by.clone(), false));
    }
    if let Some(field) = distribution_field.filter(|f| !f.is_empty()) {
        uses.push((field.to_string(), false));
    }
    // A derived field the query uses reads its source on every typed row, whatever it is used for
    // (EXISTS included); so does one it selects.
    let sources: Vec<(String, bool)> = uses
        .iter()
        .map(|(name, _)| name)
        .chain(selected)
        .filter_map(|name| {
            query
                .derived
                .iter()
                .find(|d| d.name == *name)
                .filter(|d| d.signal == query.signal)
                .map(|d| (d.field.clone(), false))
        })
        .collect();
    uses.extend(sources);
    for (name, exists) in uses {
        if let Some(key) = metadata_key(query.signal, &name) {
            if !exists {
                let fix = if key == CAPTURE_REFS {
                    "filter by struct.observation.id instead of refs, e.g. struct.observation.id = '<observation id>'"
                } else {
                    "select struct.capture.field_states to read a field's state, or test it with EXISTS"
                };
                return Err(ConditionError::new(
                    format!(
                        "{key} on Observation records supports only EXISTS and NOT EXISTS here"
                    ),
                    fix,
                )
                .into());
            }
        }
    }
    Ok(())
}

/// `json.dumps(text, ensure_ascii=False)`.
fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Identity shared by span and event refs, in the codec's sorted key order.
fn ref_identity(encoding: &ObservationEncoding, observation_id: &str, owner: &str) -> String {
    let owner_json = if owner.is_empty() {
        r#"{"kind":"baseline"}"#.to_string()
    } else {
        format!(
            r#"{{"kind":"overlay","overlay_id":{}}}"#,
            json_string(owner)
        )
    };
    format!(
        r#""definition_id":{},"observation_id":{},"output_id":{},"owner":{owner_json}"#,
        json_string(&encoding.definition_id),
        json_string(observation_id),
        json_string(&encoding.output_id)
    )
}

/// `observation.event_refs`: `struct.capture.refs` of a typed event.
fn event_refs(
    encoding: &ObservationEncoding,
    observation_id: &str,
    owner: &str,
    revision: i128,
) -> String {
    let identity = ref_identity(encoding, observation_id, owner);
    format!(r#"[{{{identity},"publication_revision":{revision}}}]"#)
}

/// One record's field states: `StatePack` for the head, `TailStates` after it.
#[derive(Clone, Copy, Debug, Default)]
pub struct States<'a> {
    pub pack: i128,
    pub tail: &'a [i128],
}

impl States<'_> {
    /// The state of the field at `position`; 0 (captured) for a tail element the row lacks.
    fn at(&self, position: usize) -> i128 {
        if position < HEAD_FIELDS {
            return (self.pack >> (STATE_BITS as usize * position)) & ((1 << STATE_BITS) - 1);
        }
        self.tail.get(position - HEAD_FIELDS).copied().unwrap_or(0)
    }
}

/// `observation.field_states`: each field not captured whole, and why.
fn field_states(encoding: &ObservationEncoding, states: States<'_>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for f in encoding.attribute_fields() {
        let state = states.at(f.position);
        if state != 0 {
            let text = STATES
                .get(state as usize)
                .map_or(state.to_string(), |s| s.to_string());
            out.insert(f.name.clone(), text);
        }
    }
    out
}

/// `observation.field_states_text`: sorted by name, no whitespace.
fn field_states_text(states: &BTreeMap<String, String>) -> String {
    let parts: Vec<String> = states
        .iter()
        .map(|(k, v)| format!("{}:{}", json_string(k), json_string(v)))
        .collect();
    format!("{{{}}}", parts.join(","))
}

/// `observation.typed_event_metadata`: a typed event's refs and field states.
pub fn typed_event_metadata(
    catalog: &ObservationCatalog,
    encoding_id: i128,
    observation_id: &str,
    owner: &str,
    revision: i128,
    states: States<'_>,
) -> Vec<(String, String)> {
    let Some(encoding) = catalog
        .encodings
        .iter()
        .find(|e| i128::from(e.number) == encoding_id)
    else {
        return Vec::new();
    };
    let mut out = vec![(
        CAPTURE_REFS.to_string(),
        event_refs(encoding, observation_id, owner, revision),
    )];
    let states = field_states(encoding, states);
    let text = field_states_text(&states);
    if !states.is_empty() && text.len() <= MAX_FIELD_STATES_BYTES {
        out.push((FIELD_STATES.to_string(), text));
    }
    out
}

/// A row of the typed span's `Contributed` column, in write order.
pub(crate) struct Contribution {
    pub creator: bool,
    pub encoding_id: i128,
    pub state_pack: i128,
    pub tail_states: Vec<i128>,
    pub observation_id: String,
    pub owner: String,
    pub revision: i128,
    pub completion: String,
}

fn span_ref(identity: &str, revision: i128, completion: &str) -> String {
    let status = if completion == "complete" {
        r#""completion":"complete""#.to_string()
    } else {
        format!(
            r#""completion":"incomplete","completion_reason":{}"#,
            json_string(completion)
        )
    };
    format!(r#"{{{status},{identity},"publication_revision":{revision}}}"#)
}

/// The last map the codec could write. A later value wins over a missing-field state,
/// even when a write exceeded the size limit and left the previous map in place.
#[derive(Default)]
struct SpanStates<'a> {
    cut: BTreeMap<&'a str, bool>,
    written: Option<BTreeMap<String, String>>,
}

impl<'a> SpanStates<'a> {
    fn write(&mut self, encoding: &'a ObservationEncoding, states: States<'_>) {
        let own = field_states(encoding, states);
        for f in encoding.attribute_fields() {
            match own.get(&f.name).map(String::as_str) {
                None => {
                    self.cut.insert(&f.name, false);
                }
                Some("truncated") => {
                    self.cut.insert(&f.name, true);
                }
                _ => {}
            }
        }
        for (name, _) in &encoding.statics {
            self.cut.insert(name, false);
        }
        self.settle(own);
    }

    fn settle(&mut self, own: BTreeMap<String, String>) {
        if own.is_empty() && self.written.is_none() {
            return;
        }
        let mut merged = self.written.clone().unwrap_or_default();
        merged.extend(own);
        merged.retain(|name, state| match self.cut.get(name.as_str()) {
            Some(false) => false,
            Some(true) => {
                *state = "truncated".into();
                true
            }
            None => true,
        });
        if merged.len() <= MAX_SPAN_FIELD_STATES
            && field_states_text(&merged).len() <= MAX_FIELD_STATES_BYTES
        {
            self.written = Some(merged);
        }
    }
}

/// `observation.span_metadata`: a repeated identity replaces the old ref and moves
/// to the end. The creator is always last and takes the span's final completion.
pub(crate) fn span_metadata(
    catalog: &ObservationCatalog,
    contributions: &[Contribution],
    completion: &str,
) -> Vec<(String, String)> {
    let mut states = SpanStates::default();
    let mut refs = BTreeMap::new();
    let mut creator = None;
    for (index, c) in contributions.iter().enumerate() {
        // Python keys by encoding number, so the last entry for a number wins.
        let Some(encoding) = catalog
            .encodings
            .iter()
            .rev()
            .find(|e| i128::from(e.number) == c.encoding_id)
        else {
            continue;
        };
        states.write(
            encoding,
            States {
                pack: c.state_pack,
                tail: &c.tail_states,
            },
        );
        let identity = ref_identity(encoding, &c.observation_id, &c.owner);
        if c.creator {
            creator = Some((identity, c.revision));
        } else {
            let text = span_ref(&identity, c.revision, &c.completion);
            refs.insert(identity, (index, text));
        }
    }
    if let Some((identity, revision)) = creator {
        let text = span_ref(&identity, revision, completion);
        refs.insert(identity, (contributions.len(), text));
    }
    let mut out = Vec::new();
    if !refs.is_empty() {
        let mut ordered: Vec<_> = refs.into_values().collect();
        ordered.sort_unstable_by_key(|(idx, _)| *idx);
        let text = ordered
            .into_iter()
            .map(|(_, text)| text)
            .collect::<Vec<_>>()
            .join(",");
        out.push((CAPTURE_REFS.to_string(), format!("[{text}]")));
    }
    states.settle(BTreeMap::new());
    if let Some(written) = &states.written {
        out.push((FIELD_STATES.to_string(), field_states_text(written)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_field_state_size_check_measures_the_text_the_metadata_writes() {
        let fields: Vec<(String, String)> = [
            "plain",
            "quote\"d",
            "tab\tand\\slash",
            "caf\u{e9} \u{1f600}",
            "ctl\u{1}",
        ]
        .iter()
        .map(|n| (n.to_string(), "string".to_string()))
        .collect();
        let fields = assign_slots(&fields).unwrap();
        for codes in [[1, 2, 3, 8, 12], [0, 0, 7, 0, 15], [5, 0, 0, 0, 0]] {
            let states: BTreeMap<String, String> = fields
                .iter()
                .zip(codes)
                .filter(|(_, code)| *code != 0)
                .map(|(f, code)| {
                    let text = STATES.get(code).map_or(code.to_string(), |s| s.to_string());
                    (f.name.clone(), text)
                })
                .collect();
            let measured: usize = 1 + fields
                .iter()
                .zip(codes)
                .filter(|(_, code)| *code != 0)
                .map(|(f, code)| json_string(&f.name).len() + 2 + state_text_len(code))
                .sum::<usize>();
            assert_eq!(measured, field_states_text(&states).len(), "{codes:?}");
        }
        let small: Vec<&EncodedField> = fields.iter().collect();
        assert_eq!(field_states_fit_sql(&small, "r"), None);
        let long: Vec<(String, String)> = (0..16)
            .map(|i| {
                (
                    format!("f{i:02}.{}", "a".repeat(1_100)),
                    "string".to_string(),
                )
            })
            .collect();
        let long = assign_slots(&long).unwrap();
        let long: Vec<&EncodedField> = long.iter().collect();
        let sql = field_states_fit_sql(&long, "r").unwrap();
        assert!(
            sql.contains("r.o_TailStates[8]") && sql.ends_with("<= 16384)"),
            "{sql}"
        );
    }

    #[test]
    fn span_states_keep_the_last_map_within_the_entry_and_utf8_limits() {
        let mut states = SpanStates::default();
        let previous = BTreeMap::from([("route".to_string(), "missing".to_string())]);
        states.settle(previous.clone());
        states.settle(
            (0..128)
                .map(|n| (n.to_string(), "missing".into()))
                .collect(),
        );
        assert_eq!(states.written.as_ref(), Some(&previous));
        states.settle(BTreeMap::from([("ø".repeat(8192), "missing".into())]));
        assert_eq!(states.written.as_ref(), Some(&previous));
        states.cut.insert("route", false);
        states.settle(BTreeMap::new());
        assert_eq!(states.written, Some(BTreeMap::new()));
    }

    #[test]
    fn span_end_clears_the_whole_field_after_a_129_state_write_was_rejected() {
        let mut encodings = Vec::new();
        let mut writes = Vec::new();
        for i in 0..=16 {
            let mut encoding = ObservationEncoding::blank(i, Signal::Traces);
            let names = if i == 16 {
                vec!["n0".to_string(), "m1".to_string(), "m2".to_string()]
            } else {
                (0..8).map(|j| format!("n{}", 8 * i + j)).collect()
            };
            let fields: Vec<_> = names.into_iter().map(|n| (n, "string".into())).collect();
            encoding.fields = assign_slots(&fields).unwrap();
            encodings.push(encoding);
            writes.push(Contribution {
                creator: i == 0,
                encoding_id: i.into(),
                state_pack: if i == 16 { 0x110 } else { 0x1111_1111 },
                tail_states: Vec::new(),
                observation_id: format!("obs{i}"),
                owner: String::new(),
                revision: 1,
                completion: "complete".into(),
            });
        }
        let catalog = ObservationCatalog {
            version: 1,
            encodings: std::sync::Arc::new(encodings),
            stamp: None,
        };
        let metadata = span_metadata(&catalog, &writes, "complete");
        let expected = (1..128)
            .map(|i| (format!("n{i}"), "missing".to_string()))
            .collect();
        assert_eq!(
            metadata[1],
            (FIELD_STATES.to_string(), field_states_text(&expected))
        );
    }

    #[test]
    fn discovery_deduplicates_names_but_keeps_every_carrier_in_catalog_order() {
        let mut span = ObservationEncoding::blank(9, Signal::Traces);
        span.fields = assign_slots(&[
            (SPAN_NAME_FIELD.into(), "string".into()),
            ("tier".into(), "string".into()),
        ])
        .unwrap();
        span.span_name_field = 0;
        let mut update = ObservationEncoding::blank(1, Signal::Traces);
        update.statics = vec![
            ("tier".into(), String::new()),
            ("http.status_code".into(), "200".into()),
        ];
        let mut event = ObservationEncoding::blank(4, Signal::Logs);
        event.statics = update.statics.clone();
        let catalog = ObservationCatalog {
            version: 1,
            encodings: std::sync::Arc::new(vec![span, event, update]),
            stamp: None,
        };

        let mut names = BTreeSet::from(["tier".to_string(), "http.status_code".to_string()]);
        assert_eq!(catalog.names(Signal::Logs), names);
        names.insert("http.response.status_code".to_string());
        assert_eq!(catalog.names(Signal::Traces), names);
        let carriers = |keys: &[&str]| {
            catalog
                .with_name(Signal::Traces, keys)
                .iter()
                .map(|e| e.number)
                .collect::<Vec<_>>()
        };
        assert_eq!(carriers(&["tier"]), [9, 1]);
        assert_eq!(carriers(&HTTP_STATUS_CODE_KEYS), [1]);
        assert_eq!(carriers(&["tier", "http.status_code"]), [9, 1]);
        assert!(carriers(&[SPAN_NAME_FIELD, "missing"]).is_empty());
        assert!(carriers(&[]).is_empty());
    }

    #[test]
    fn encodings_sharing_a_number_merge_their_lists_by_first_carrier() {
        let strings = |names: &[&str]| -> Vec<EncodedField> {
            let fields: Vec<(String, String)> = names
                .iter()
                .map(|n| (n.to_string(), "string".to_string()))
                .collect();
            assign_slots(&fields).unwrap()
        };
        let mut first = ObservationEncoding::blank(5, Signal::Logs);
        first.fields = strings(&["a0", "a1", "a2", "a3", "a4", "a5", "a6", "shared"]);
        first.statics = vec![("late".into(), "static".into())];
        let mut second = ObservationEncoding::blank(5, Signal::Logs);
        second.fields = strings(&["shared", "b1", "b2", "b3", "b4", "b5", "b6", "b7"]);
        second.statics = vec![("a0".into(), "later".into()), ("b8".into(), "kept".into())];
        let mut other = ObservationEncoding::blank(6, Signal::Logs);
        other.fields = strings(&["c0", "shared"]);
        let mut third = ObservationEncoding::blank(5, Signal::Logs);
        third.fields = strings(&["late"]);
        let catalog = ObservationCatalog {
            version: 1,
            encodings: std::sync::Arc::new(vec![first, other, second, third]),
            stamp: None,
        };
        let typed = TypedRead::new(
            Signal::Logs,
            &catalog,
            None,
            None,
            vec![],
            vec![],
            &[],
            vec![],
            None,
        )
        .unwrap();
        typed.lists.set(true);
        let names = typed.map_names();
        let wide = typed.wide(&names, None).unwrap();
        assert_eq!(
            wide.encodings.iter().map(|(n, _)| *n).collect::<Vec<_>>(),
            [5, 6]
        );
        let (_, entries) = wide.encodings.first().unwrap();
        let rank = |name: &str| names.iter().position(|n| n == name).unwrap();
        let carried: BTreeMap<&str, (Source, usize)> = names
            .iter()
            .filter_map(|n| {
                let e = entries.iter().find(|e| e.0 == rank(n))?;
                Some((n.as_str(), (e.1, e.2)))
            })
            .collect();
        let expected: BTreeMap<&str, (Source, usize)> = (0..7)
            .map(|i| {
                (
                    ["a0", "a1", "a2", "a3", "a4", "a5", "a6"][i],
                    (Source::Str, i + 1),
                )
            })
            .chain([("shared", (Source::Str, 8))])
            .chain((1..8).map(|i| {
                (
                    ["", "b1", "b2", "b3", "b4", "b5", "b6", "b7"][i],
                    (Source::Str, i + 1),
                )
            }))
            .chain([("b8", (Source::Static, 1)), ("late", (Source::Str, 1))])
            .collect();
        assert_eq!(carried, expected);
        assert_eq!(wide.statics, ["kept"]);
        assert!(entries.is_sorted_by_key(|e| e.0));
        let (late, _) = typed.row_value("late", "r", &mut EncodingArrays::default(), None);
        assert!(
            late.contains("r.o_Str1") && !late.contains("'static'"),
            "{late}"
        );
        let first_of_five = catalog.encodings.first().unwrap();
        let metadata = typed.metadata_encodings();
        assert_eq!(metadata.len(), 2);
        assert!(std::ptr::eq(*metadata.first().unwrap(), first_of_five));

        let cases = [
            (6, "r.o_Str2".to_string()),
            (5, "r.o_Str8".to_string()),
            (5, "r.o_Str2".to_string()),
        ];
        assert_eq!(
            by_encoding(&cases, "''", "r", &mut EncodingArrays::default()),
            "multiIf(has(CAST([6], 'Array(UInt64)'), r.o_EncodingId), r.o_Str2, has(CAST([5], 'Array(UInt64)'), r.o_EncodingId), r.o_Str8, '')"
        );

        let spans = ObservationCatalog {
            version: 1,
            encodings: std::sync::Arc::new(vec![
                ObservationEncoding::blank(5, Signal::Traces),
                ObservationEncoding::blank(6, Signal::Traces),
                ObservationEncoding::blank(5, Signal::Traces),
            ]),
            stamp: None,
        };
        let span = Span::window(
            crate::Timestamp::from_unix_micros(1_796_256_000_000_000).unwrap(),
            3_600,
        )
        .unwrap();
        let typed = TypedRead::new(
            Signal::Traces,
            &spans,
            Some(span),
            None,
            vec![],
            vec![],
            &[],
            vec![],
            None,
        )
        .unwrap();
        let metadata = typed.metadata_encodings();
        assert_eq!(metadata.len(), 2);
        assert!(std::ptr::eq(
            *metadata.first().unwrap(),
            spans.encodings.last().unwrap()
        ));

        let mut literal = ObservationEncoding::blank(7, Signal::Traces);
        literal.span_name_literal = "named by literal".into();
        let mut fielded = ObservationEncoding::blank(7, Signal::Traces);
        fielded.fields = assign_slots(&[(SPAN_NAME_FIELD.into(), "string".into())]).unwrap();
        fielded.span_name_field = 0;
        let named = ObservationCatalog {
            version: 1,
            encodings: std::sync::Arc::new(vec![literal, fielded]),
            stamp: None,
        };
        let typed = TypedRead::new(
            Signal::Traces,
            &named,
            Some(span),
            None,
            vec![],
            vec![],
            &[],
            vec![],
            None,
        )
        .unwrap();
        let (name, set) = typed.span_name_row("r", &mut EncodingArrays::default(), "''");
        assert!(
            name.contains("r.o_Str1") && !name.contains("named by literal"),
            "{name}"
        );
        assert!(set.contains("r.o_StatePack"), "{set}");
    }

    #[test]
    fn a_fieldless_log_encoding_still_has_log_record_names() {
        let catalog = ObservationCatalog {
            version: 1,
            encodings: std::sync::Arc::new(vec![ObservationEncoding::blank(1, Signal::Logs)]),
            stamp: None,
        };
        assert!(catalog.names(Signal::Logs).is_empty());
        assert!(catalog
            .record_names(Signal::Logs)
            .contains("log.record.uid"));
        assert!(catalog.record_names(Signal::Traces).is_empty());
    }

    #[test]
    fn large_span_aggregates_only_project_the_name_and_kind_when_used() {
        let span = Span::window(
            crate::Timestamp::from_unix_micros(1_796_256_000_000_000).unwrap(),
            3_600,
        )
        .unwrap();
        let read = |size, aggregate, columns: &str| {
            let catalog = ObservationCatalog {
                version: 1,
                stamp: None,
                encodings: std::sync::Arc::new(
                    (0..size)
                        .map(|i| {
                            let mut e = ObservationEncoding::blank(i, Signal::Traces);
                            if i == 0 {
                                e.span_name_field = 0;
                                e.fields =
                                    assign_slots(&[(SPAN_NAME_FIELD.into(), "string".into())])
                                        .unwrap();
                            } else {
                                e.span_kind = "Server".into();
                                e.span_name_literal = format!("checkout.{i}");
                            }
                            e
                        })
                        .collect(),
                ),
            };
            let mut typed = TypedRead::new(
                Signal::Traces,
                &catalog,
                Some(span),
                None,
                vec![],
                vec![],
                &[],
                vec![],
                None,
            )
            .unwrap();
            if aggregate {
                typed.narrow_spans(None, &[]);
            }
            let sql = format!("SELECT {columns} FROM {}", TypedRead::RELATION);
            typed.bind(&sql, &Params::new()).unwrap()
        };

        let service = read(3_880, true, "ServiceName");
        assert!(!service.contains(" AS SpanName") && !service.contains(" AS SpanKind"));
        assert!(service.contains("Contribution = 0") && service.len() < 4096);
        let named = read(65, true, "SpanName");
        assert!(named.contains("checkout.64") && named.contains("argMaxIf("));
        assert!(!named.contains(" AS SpanKind"));
        let kind = read(65, true, "SpanKind");
        assert!(kind.contains(" AS SpanKind") && !kind.contains(" AS SpanName"));
        for all in [read(64, true, "ServiceName"), read(65, false, "*")] {
            assert!(all.contains(" AS SpanName") && all.contains(" AS SpanKind"));
        }
    }

    #[test]
    fn trace_result_binds_a_large_catalog_and_preserves_name_updates() {
        let span = Span::window(
            crate::Timestamp::from_unix_micros(1_796_256_000_000_000).unwrap(),
            3_600,
        )
        .unwrap();
        let read = |size| {
            let catalog = ObservationCatalog {
                version: 1,
                stamp: None,
                encodings: std::sync::Arc::new(
                    (0..size)
                        .map(|i| {
                            let mut e = ObservationEncoding::blank(i, Signal::Traces);
                            if i == 0 {
                                e.span_name_field = 0;
                                e.fields =
                                    assign_slots(&[(SPAN_NAME_FIELD.into(), "string".into())])
                                        .unwrap();
                            } else {
                                e.span_kind = "Server".into();
                                e.span_name_literal = format!("checkout.{i}");
                            }
                            e
                        })
                        .collect(),
                ),
            };
            let typed = TypedRead::new(
                Signal::Traces,
                &catalog,
                Some(span),
                None,
                vec!["4bf92f3577b34da6a3ce929d0e0e4736".into()],
                vec![],
                &[],
                vec![],
                None,
            )
            .unwrap()
            .for_trace_result();
            let params = Params::new();
            let sql = format!(
                "SELECT TraceId, SpanId, SpanName FROM {}",
                TypedRead::RELATION
            );
            let statement = typed.bind(&sql, &params).unwrap();
            (statement, params.into_values())
        };
        let (large, values) = read(500);
        for part in [
            "TraceId IN (unhex(",
            "argMaxIf(",
            "uniqExact(r.o_Contribution)",
            " AS SpanName",
            "Array(UInt64)",
            "Array(String)",
        ] {
            assert!(large.contains(part), "{part}");
        }
        assert!(!large.contains(" AS SpanKind") && !large.contains("checkout.499"));
        assert!(values.iter().any(|(_, value)| matches!(value, ParamValue::Array(xs) if xs.contains(&ParamValue::str("checkout.499")))));
        let (small, _) = read(64);
        assert!(small.contains(" AS SpanKind") && small.contains("checkout.63"));
    }

    #[test]
    fn float_text_follows_go() {
        assert_eq!(float_text(1.0), "1");
        assert_eq!(float_text(100.0), "100");
        assert_eq!(float_text(1.5e-5), "0.000015");
        assert_eq!(float_text(1e21), "1e+21");
        assert_eq!(float_text(1e-7), "1e-7");
        assert_eq!(float_text(-2.5e-10), "-2.5e-10");
        assert_eq!(float_text(1.2345678901234568e20), "123456789012345680000");
        assert_eq!(float_text(-0.0), "-0");
        assert_eq!(float_text(0.1), "0.1");
    }

    #[test]
    fn constants_and_words() {
        assert!(is_constant("'a\\'b'"));
        assert!(is_constant("-12"));
        assert!(!is_constant("'a'b'"));
        assert!(!is_constant("toString(x)"));
        assert!(has_word("SELECT EventName FROM", "EventName"));
        assert!(!has_word("SELECT xEventName FROM", "EventName"));
        assert!(is_hex_id("0123456789abcdef\n", 16));
        assert_eq!(encoding_number(&"01".repeat(32)), Ok(0x0101_0101_0101_0101));
    }
}
