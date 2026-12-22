//! The typed serialiser: checked events become rows of `observation_events`, checked spans one row
//! per contribution of `observation_spans`, and the encodings, bindings and resource they name
//! become rows of the three catalogs, all in `RowBinaryWithNamesAndTypes`.
//!
//! Every row starts with the deployment's [`Prefix`] columns, if it has any, then the table's own
//! columns. One installation's tables have no prefix columns.
//!
//! Everything here is a pure function of the batch, its prefix and its definitions, so a replay
//! cuts at the same records and sends the same event- and span-insert bytes, and ClickHouse drops
//! the repeat. The ID hashes, the state codes and the row layout are part of [`SERIALISER_VERSION`]:
//! a change to any of them is a new version, said in the release notes, because a replay across
//! that release can store rows twice.
//!
//! Catalog inserts need not be byte-identical across replays (which rows a batch writes depends
//! on the writer's cache), and `ReplacingMergeTree(LastSeen)` collapses their repeats.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::ops::Range;

use sha2::{Digest, Sha256};

use crate::event_times::EventTimes;
use crate::native;
use struct_observation_codec::format2::{
    AttributeView, Attributes, Completion, Header, LogInput, TraceInput,
};
use struct_observation_codec::{
    Binding, EncodingDefinition, FieldValue, SpanDefinition, SpanKind, SpanName, Value, ValueType,
    SPAN_NAME_FIELD,
};

/// The serialiser's version: bump it with any change to the bytes a batch writes. 2 adds span rows
/// and span encodings' catalog columns; event rows and event catalog rows are unchanged. 3 stores
/// fields after the eighth in the tail columns; a batch whose records have at most eight fields
/// writes the same bytes as at 2.
pub const SERIALISER_VERSION: u32 = 3;
/// One batch's insert cap, whichever binds first: a batch's rows are split into inserts of at
/// most these. A combined group of whole batches is bounded by its bytes and wait instead
/// ([`crate::combine::Combine`]).
pub const MAX_INSERT_BYTES: usize = 16 << 20;
pub const MAX_INSERT_ROWS: usize = 65_536;
/// Most record days (partitions of a typed table, `PARTITION BY toDate(Timestamp)`) one
/// insert touches: ClickHouse refuses an insert over `max_partitions_per_insert_block` (100 by
/// default), which a batch from a skewed clock could otherwise reach on every retry.
pub const MAX_INSERT_DAYS: usize = 100;
/// Slots of each type. The first [`HEAD_FIELDS`] fields of an encoding sit in them, with their
/// states in `StatePack`, which holds [`STATE_BITS`] per field in 32 bits.
pub const SLOTS_PER_TYPE: usize = 8;
pub const STATE_BITS: u32 = 4;
pub const HEAD_FIELDS: usize = (u32::BITS / STATE_BITS) as usize;
/// The most fields an encoding can have in the typed tables. The fields after the head sit in the
/// tail columns, each with its state in `TailStates`. This is the codec's 128 attributes less the
/// 3 code location and 4 capture metadata attributes every native record also carries.
pub const MAX_FIELDS: usize = 121;
/// A field's state code in `StatePack`: 0 captured, the codec's `FieldState` discriminants
/// (1 `missing` to 7 `invalid_string`), and 8 `truncated`, a string sent cut whose kept start is
/// in its slot.
pub const TRUNCATED_STATE: u32 = 8;

pub const EVENTS: &str = "observation_events";
pub const SPANS: &str = "observation_spans";
pub const ENCODINGS: &str = "observation_encodings";
pub const BINDINGS: &str = "observation_bindings";
pub const RESOURCES: &str = "observation_resources";

const SECONDS_PER_DAY: u64 = 86_400;

// ---------------------------------------------------------------------------------------------
// RowBinary
// ---------------------------------------------------------------------------------------------

fn leb128(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn leb128_len(mut value: u64) -> usize {
    let mut len = 1;
    while value >= 0x80 {
        value >>= 7;
        len += 1;
    }
    len
}

fn string(out: &mut Vec<u8>, text: &str) {
    leb128(out, text.len() as u64);
    out.extend_from_slice(text.as_bytes());
}

fn string_len(text: &str) -> usize {
    leb128_len(text.len() as u64) + text.len()
}

fn nullable_string(out: &mut Vec<u8>, text: Option<&str>) {
    match text {
        None => out.push(1),
        Some(text) => {
            out.push(0);
            string(out, text);
        }
    }
}

/// `RowBinaryWithNamesAndTypes`'s header for the prefix's columns, then the table's: the column
/// count, the names, then the types.
pub fn names_and_types(prefix: &[(&str, &str)], columns: &[(&str, &str)]) -> Vec<u8> {
    let mut out = Vec::new();
    leb128(&mut out, (prefix.len() + columns.len()) as u64);
    for (name, _) in prefix.iter().chain(columns) {
        string(&mut out, name);
    }
    for (_, kind) in prefix.iter().chain(columns) {
        string(&mut out, kind);
    }
    out
}

/// The prefix's columns, then the table's: what an insert into it names.
pub fn columns<'c>(
    prefix: &[(&'c str, &'c str)],
    columns: &[(&'c str, &'c str)],
) -> Vec<(&'c str, &'c str)> {
    prefix.iter().chain(columns).copied().collect()
}

/// Columns a deployment writes before every typed row's own, and one batch's values for them,
/// already in RowBinary. One installation's tables have none ([`Prefix::none`]); a deployment whose
/// tables lead with more columns passes them here, and the row-building code stays the same.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Prefix {
    /// Each leading column's name and ClickHouse type.
    pub columns: &'static [(&'static str, &'static str)],
    /// This batch's values for them, in column order, in RowBinary.
    pub values: Vec<u8>,
}

impl Prefix {
    /// No leading columns: the tables' own columns only.
    pub const fn none() -> Self {
        Self {
            columns: &[],
            values: Vec::new(),
        }
    }
}

/// A string as RowBinary writes it, for a deployment's prefix values.
pub fn rowbinary_string(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    string(&mut out, text);
    out
}

/// The `INSERT` statement for `table` with these columns, in the format the body uses.
pub fn insert_statement(database: &str, table: &str, columns: &[(&str, &str)]) -> String {
    format!(
        "{} FORMAT RowBinaryWithNamesAndTypes",
        insert_into(database, table, columns)
    )
}

/// `INSERT INTO` `table` with these columns' names, without a source or format.
pub(crate) fn insert_into(database: &str, table: &str, columns: &[(&str, &str)]) -> String {
    let names: Vec<String> = columns
        .iter()
        .map(|(name, _)| format!("`{name}`"))
        .collect();
    format!("INSERT INTO `{database}`.`{table}` ({})", names.join(", "))
}

// ---------------------------------------------------------------------------------------------
// IDs
// ---------------------------------------------------------------------------------------------

/// `EncodingId`: the first 8 bytes of the 32-byte encoding ID as a little-endian `UInt64`, as the
/// API reads it.
pub fn encoding_number(encoding_id: &[u8; 32]) -> u64 {
    let mut first = [0u8; 8];
    first.copy_from_slice(&encoding_id[..8]);
    u64::from_le_bytes(first)
}

fn first_eight(digest: Sha256) -> u64 {
    let bytes = digest.finalize();
    let mut first = [0u8; 8];
    first.copy_from_slice(&bytes[..8]);
    u64::from_le_bytes(first)
}

/// A length-prefixed piece of a canonical form, so no two sequences of pieces hash alike.
fn piece(digest: &mut Sha256, bytes: &[u8]) {
    digest.update((bytes.len() as u64).to_le_bytes());
    digest.update(bytes);
}

fn optional(digest: &mut Sha256, text: Option<&str>) {
    match text {
        None => digest.update([0]),
        Some(text) => {
            digest.update([1]);
            piece(digest, text.as_bytes());
        }
    }
}

/// `BindingId`: the first 8 bytes of the SHA-256 of the encoding ID, Observation ID, owner,
/// publication revision and code location, in this canonical form.
pub fn binding_id(encoding_id: &[u8; 32], binding: &Binding<'_>) -> u64 {
    let mut digest = Sha256::new();
    piece(&mut digest, b"struct.observation.binding.v1");
    digest.update(encoding_id);
    piece(&mut digest, binding.observation_id.as_bytes());
    optional(&mut digest, binding.overlay_id);
    digest.update(binding.publication_revision.to_le_bytes());
    optional(&mut digest, binding.code_function_name);
    optional(&mut digest, binding.code_file_path);
    match binding.code_line_number {
        None => digest.update([0]),
        Some(line) => {
            digest.update([1]);
            digest.update(line.to_le_bytes());
        }
    }
    first_eight(digest)
}

/// The binding last hashed, kept while a batch's rows are written: its rows almost always name
/// one binding, so [`binding_id`] runs once for them, not once per row.
struct LastBinding<'a> {
    encoding_id: [u8; 32],
    binding: Binding<'a>,
    id: u64,
}

/// [`binding_id`], reusing `last` when the encoding and binding are the ones it was computed for.
fn binding_id_reusing<'a>(
    last: &mut Option<LastBinding<'a>>,
    encoding_id: &[u8; 32],
    binding: &Binding<'a>,
) -> u64 {
    match last {
        Some(known) if known.encoding_id == *encoding_id && known.binding == *binding => known.id,
        _ => {
            let id = binding_id(encoding_id, binding);
            *last = Some(LastBinding {
                encoding_id: *encoding_id,
                binding: *binding,
                id,
            });
            id
        }
    }
}

fn canonical_value(digest: &mut Sha256, value: Value<'_>) {
    match value {
        Value::Int(number) => {
            digest.update([ValueType::Int as u8]);
            digest.update(number.to_le_bytes());
        }
        Value::Float(number) => {
            digest.update([ValueType::Float as u8]);
            digest.update(number.to_bits().to_le_bytes());
        }
        Value::Bool(flag) => digest.update([ValueType::Bool as u8, u8::from(flag)]),
        Value::Str(text) => {
            digest.update([ValueType::String as u8]);
            piece(digest, text.as_bytes());
        }
    }
}

/// Attributes sorted by name (the order they were sent in does not change the ID), each name and
/// typed value length-prefixed or tagged.
fn canonical_attributes(digest: &mut Sha256, attributes: &Attributes<'_>) {
    let mut sorted: Vec<(&str, AttributeView<'_>)> = attributes.iter().collect();
    sorted.sort_by(|left, right| left.0.cmp(right.0));
    digest.update((sorted.len() as u64).to_le_bytes());
    for (name, view) in sorted {
        piece(digest, name.as_bytes());
        match view {
            AttributeView::Scalar(value) => {
                digest.update([0]);
                canonical_value(digest, value);
            }
            AttributeView::Array(array) => {
                digest.update([1, array.element() as u8]);
                digest.update((array.len() as u64).to_le_bytes());
                for value in array.iter() {
                    canonical_value(digest, value);
                }
            }
        }
    }
}

/// `ResourceId`: the first 8 bytes of the SHA-256 of the resource attributes, the resource schema
/// URL and the scope block (name, version, schema URL, attributes), so rows that share a resource
/// but not a scope get different IDs.
pub fn resource_id(header: &Header<'_>) -> u64 {
    let mut digest = Sha256::new();
    piece(&mut digest, b"struct.observation.resource.v1");
    canonical_attributes(&mut digest, &header.resource);
    piece(&mut digest, header.resource_schema_url.as_bytes());
    piece(&mut digest, header.scope.name.as_bytes());
    piece(&mut digest, header.scope.version.as_bytes());
    piece(&mut digest, header.scope.schema_url.as_bytes());
    canonical_attributes(&mut digest, &header.scope.attributes);
    first_eight(digest)
}

// ---------------------------------------------------------------------------------------------
// Text, as today's exporter stores an attribute (pcommon `AsString`)
// ---------------------------------------------------------------------------------------------

/// A double as the collector writes it: shortest round-trip digits (a tie between two shortest
/// candidates goes to the even one, as Go and Python choose), fixed notation from 1e-6 up to 1e21,
/// else `1e+21` / `1e-7`; the API and the tables' SQL agree. The format
/// carries only finite values.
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
    let sign = if value < 0.0 { "-" } else { "" };
    let magnitude = value.abs();
    let (digits, power) = shortest_digits(magnitude);
    if (1e-6..1e21).contains(&magnitude) {
        // Fixed notation: the point goes after digit `power + 1`.
        let point = power + 1;
        let text = if point <= 0 {
            format!("0.{}{digits}", "0".repeat(point.unsigned_abs() as usize))
        } else if point as usize >= digits.len() {
            format!("{digits}{}", "0".repeat(point as usize - digits.len()))
        } else {
            format!(
                "{}.{}",
                &digits[..point as usize],
                &digits[point as usize..]
            )
        };
        return format!("{sign}{text}");
    }
    let mantissa = if digits.len() > 1 {
        format!("{}.{}", &digits[..1], &digits[1..])
    } else {
        digits
    };
    format!(
        "{sign}{mantissa}e{}{}",
        if power >= 0 { '+' } else { '-' },
        power.unsigned_abs()
    )
}

/// The shortest digits that read back as `magnitude` (positive, finite), and the power of ten of
/// the first: `magnitude ≈ d.ddd × 10^power`. Rust's own shortest form can break a tie between
/// two equally near candidates upwards; this takes the even one.
fn shortest_digits(magnitude: f64) -> (String, i32) {
    let split = |text: &str| -> (String, i32) {
        let (mantissa, exponent) = text.split_once('e').unwrap_or((text, "0"));
        (mantissa.replace('.', ""), exponent.parse().unwrap_or(0))
    };
    let (digits, power) = split(&format!("{magnitude:e}"));
    // The exact value: a double has at most 767 significant decimal digits.
    let (exact, exact_power) = split(&format!("{magnitude:.800e}"));
    let exact = exact.trim_end_matches('0');
    let n = digits.len();
    if exact_power != power || exact.len() != n + 1 || !exact.ends_with('5') {
        return (digits, power);
    }
    // A tie: the value is exactly halfway between `floor` and the next number of `n` digits.
    let floor = exact[..n].to_string();
    let Some(ceil) = increment(&floor) else {
        return (digits, power);
    };
    let reads_back = |candidate: &str| {
        format!("0.{candidate}e{}", power + 1).parse::<f64>().ok() == Some(magnitude)
    };
    let even = |candidate: &str| candidate.as_bytes()[n - 1].is_multiple_of(2);
    for candidate in [&floor, &ceil] {
        if even(candidate) && reads_back(candidate) {
            return (candidate.trim_end_matches('0').to_string(), power);
        }
    }
    (digits, power)
}

/// `digits` plus one in its last place, at the same length; `None` when it would carry past the
/// first digit.
fn increment(digits: &str) -> Option<String> {
    let mut bytes = digits.as_bytes().to_vec();
    for byte in bytes.iter_mut().rev() {
        if *byte == b'9' {
            *byte = b'0';
        } else {
            *byte += 1;
            return String::from_utf8(bytes).ok();
        }
    }
    None
}

fn value_text(value: Value<'_>) -> String {
    match value {
        Value::Int(number) => number.to_string(),
        Value::Float(number) => float_text(number),
        Value::Bool(flag) => if flag { "true" } else { "false" }.into(),
        Value::Str(text) => text.to_string(),
    }
}

/// A JSON string as Go's `encoding/json` writes it, HTML escaping included.
fn json_string(out: &mut String, text: &str) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '<' | '>' | '&' | '\u{2028}' | '\u{2029}' => {
                let _ = write!(out, "\\u{:04x}", u32::from(character));
            }
            control if u32::from(control) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", u32::from(control));
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

/// An attribute's text: a scalar as its value's text, an array as its JSON text, as the
/// OpenTelemetry exporter for ClickHouse writes it.
pub fn attribute_text(view: AttributeView<'_>) -> String {
    match view {
        AttributeView::Scalar(value) => value_text(value),
        AttributeView::Array(array) => {
            let mut out = String::from("[");
            for (index, value) in array.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                match value {
                    Value::Str(text) => json_string(&mut out, text),
                    other => out.push_str(&value_text(other)),
                }
            }
            out.push(']');
            out
        }
    }
}

/// The batch's `service.name`, as today's exporter fills `ServiceName`; `''` without one.
pub fn service_name(header: &Header<'_>) -> String {
    header
        .resource
        .iter()
        .find(|(name, _)| *name == "service.name")
        .map(|(_, view)| attribute_text(view))
        .unwrap_or_default()
}

fn text_map(attributes: &Attributes<'_>) -> Vec<(String, String)> {
    attributes
        .iter()
        .map(|(name, view)| (name.to_string(), attribute_text(view)))
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Slots
// ---------------------------------------------------------------------------------------------

/// Where a field's value goes: among the first [`HEAD_FIELDS`], the j-th field of a type in slot j
/// (from 1), booleans in bit j-1 of `Bools`, as the API's slot assignment names them. After them,
/// the j-th field of a type in element j (from 1) of its tail column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    Int(usize),
    Float(usize),
    Bool(usize),
    Str(usize),
    TailInt(usize),
    TailFloat(usize),
    TailBool(usize),
    TailStr(usize),
}

impl Slot {
    /// The name the encoding catalog's `FieldSlots` holds: `Int3`, `Float1`, `Str2`, `Bools.2`,
    /// and in the tail `TailInts.1`, `TailFloats.2`, `TailBools.1`, `TailStrs.3`.
    pub fn name(self) -> String {
        match self {
            Self::Int(index) => format!("Int{}", index + 1),
            Self::Float(index) => format!("Float{}", index + 1),
            Self::Str(index) => format!("Str{}", index + 1),
            Self::Bool(bit) => format!("Bools.{bit}"),
            Self::TailInt(index) => format!("TailInts.{}", index + 1),
            Self::TailFloat(index) => format!("TailFloats.{}", index + 1),
            Self::TailBool(index) => format!("TailBools.{}", index + 1),
            Self::TailStr(index) => format!("TailStrs.{}", index + 1),
        }
    }
}

/// Each field's slot, in the encoding's field order: at most [`MAX_FIELDS`], held in place so a
/// row's slots cost no allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Slots {
    slots: [Slot; MAX_FIELDS],
    len: usize,
}

impl std::ops::Deref for Slots {
    type Target = [Slot];

    fn deref(&self) -> &[Slot] {
        &self.slots[..self.len]
    }
}

/// Each field's slot, in the encoding's field order; `None` when the encoding has more than
/// [`MAX_FIELDS`] fields, which the typed tables cannot store.
///
/// Any definition's fields, in order: a span encoding's name carrier keeps its slot and state
/// position, as the API's slot assignment gives it one.
pub fn slots_of(fields: &[(String, ValueType)]) -> Option<Vec<Slot>> {
    inline_slots(fields).map(|slots| slots.to_vec())
}

fn inline_slots(fields: &[(String, ValueType)]) -> Option<Slots> {
    if fields.len() > MAX_FIELDS {
        return None;
    }
    let mut out = Slots {
        slots: [Slot::Int(0); MAX_FIELDS],
        len: fields.len(),
    };
    let mut counts = [0usize; 4];
    let mut tail = [0usize; 4];
    for (position, (_, kind)) in fields.iter().enumerate() {
        let head = position < HEAD_FIELDS;
        let count = if head {
            &mut counts[*kind as usize]
        } else {
            &mut tail[*kind as usize]
        };
        let index = *count;
        *count += 1;
        out.slots[position] = match (head, kind) {
            (true, ValueType::Int) => Slot::Int(index),
            (true, ValueType::Float) => Slot::Float(index),
            (true, ValueType::Bool) => Slot::Bool(index),
            (true, ValueType::String) => Slot::Str(index),
            (false, ValueType::Int) => Slot::TailInt(index),
            (false, ValueType::Float) => Slot::TailFloat(index),
            (false, ValueType::Bool) => Slot::TailBool(index),
            (false, ValueType::String) => Slot::TailStr(index),
        };
    }
    Some(out)
}

/// Which columns a batch's inserts of one typed table name. `Head` is every column the tables had
/// before the tail; a batch with no record of more than [`HEAD_FIELDS`] fields writes exactly those,
/// in the same bytes as before. `Tail` adds the five tail columns after them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Layout {
    #[default]
    Head,
    Tail,
}

/// Whether the typed tables a writer inserts into have the tail columns, which migration 0042
/// adds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TailColumns {
    /// The tables have them: records of up to [`MAX_FIELDS`] fields are written.
    #[default]
    Available,
    /// The tables predate them: as before the tail existed, an event of more than
    /// [`HEAD_FIELDS`] fields, or a span with a contribution of more, is `signature_mismatch`
    /// whole, and no insert names a tail column.
    Absent,
}

static TAIL_COLUMNS_ABSENT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Set, for this process, whether the tables have the tail columns. A writer whose tables have not
/// run migration 0042 sets [`TailColumns::Absent`] once at startup; the default is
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

/// The tail columns, after every other column of a `Tail` insert.
pub const TAIL_COLUMNS: [(&str, &str); 5] = [
    ("TailStates", "Array(UInt8)"),
    ("TailInts", "Array(Int64)"),
    ("TailFloats", "Array(Float64)"),
    ("TailBools", "Array(Bool)"),
    ("TailStrs", "Array(String)"),
];

const fn with_tail<const N: usize, const M: usize>(
    head: [(&'static str, &'static str); N],
) -> [(&'static str, &'static str); M] {
    let mut out = [("", ""); M];
    let mut index = 0;
    while index < N {
        out[index] = head[index];
        index += 1;
    }
    while index < M {
        out[index] = TAIL_COLUMNS[index - N];
        index += 1;
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Event rows
// ---------------------------------------------------------------------------------------------

/// Every column of `observation_events` but `IngestedAt` (its `DEFAULT`), after the prefix's.
pub const EVENT_COLUMNS: [(&str, &str); 37] = [
    ("ServiceName", "LowCardinality(String)"),
    ("EncodingId", "UInt64"),
    ("BindingId", "UInt64"),
    ("ResourceId", "UInt64"),
    ("Timestamp", "DateTime64(9)"),
    ("TraceId", "FixedString(16)"),
    ("SpanId", "FixedString(8)"),
    ("TraceFlags", "UInt8"),
    ("EnclosingSpanId", "FixedString(8)"),
    ("BatchSeed", "FixedString(16)"),
    ("Position", "UInt16"),
    ("StatePack", "UInt32"),
    ("Int1", "Int64"),
    ("Int2", "Int64"),
    ("Int3", "Int64"),
    ("Int4", "Int64"),
    ("Int5", "Int64"),
    ("Int6", "Int64"),
    ("Int7", "Int64"),
    ("Int8", "Int64"),
    ("Float1", "Float64"),
    ("Float2", "Float64"),
    ("Float3", "Float64"),
    ("Float4", "Float64"),
    ("Float5", "Float64"),
    ("Float6", "Float64"),
    ("Float7", "Float64"),
    ("Float8", "Float64"),
    ("Bools", "UInt8"),
    ("Str1", "String"),
    ("Str2", "String"),
    ("Str3", "String"),
    ("Str4", "String"),
    ("Str5", "String"),
    ("Str6", "String"),
    ("Str7", "String"),
    ("Str8", "String"),
];

/// [`EVENT_COLUMNS`] and the tail columns.
pub const EVENT_TAIL_COLUMNS: [(&str, &str); 42] = with_tail(EVENT_COLUMNS);

/// The columns of a batch's event inserts.
pub fn event_columns(layout: Layout) -> &'static [(&'static str, &'static str)] {
    match layout {
        Layout::Head => &EVENT_COLUMNS,
        Layout::Tail => &EVENT_TAIL_COLUMNS,
    }
}

/// What every row of one batch shares.
#[derive(Clone, Debug)]
pub struct BatchContext {
    pub prefix: Prefix,
    pub service_name: String,
    pub resource_id: u64,
    pub seed: [u8; 16],
}

impl BatchContext {
    pub fn new(prefix: Prefix, header: &Header<'_>) -> Self {
        Self {
            prefix,
            service_name: service_name(header),
            resource_id: resource_id(header),
            seed: header.seed,
        }
    }
}

/// One event's values in their slots and its `StatePack`, then the tail's values and states;
/// `None` when its definition does not fit the typed tables or a value does not match its field's
/// type. A record of at most [`HEAD_FIELDS`] fields has an empty tail, which allocates nothing.
struct Slotted<'a> {
    ints: [i64; SLOTS_PER_TYPE],
    floats: [f64; SLOTS_PER_TYPE],
    bools: u8,
    strs: [&'a str; SLOTS_PER_TYPE],
    state_pack: u32,
    tail: Tail<'a>,
}

/// The values of the fields after the head, in field order within each type, and every tail
/// field's state.
#[derive(Default)]
struct Tail<'a> {
    states: Vec<u8>,
    ints: Vec<i64>,
    floats: Vec<f64>,
    bools: Vec<bool>,
    strs: Vec<&'a str>,
}

fn slotted<'a>(input: &LogInput<'_, 'a>) -> Option<Slotted<'a>> {
    slotted_values(input.definition.fields(), &input.event.fields)
}

/// A record's values (an event's, or one span contribution's) in their slots and its `StatePack`;
/// `None` when the definition does not fit the typed tables or a value does not match its field.
fn slotted_values<'a>(
    fields: &[(String, ValueType)],
    values: &[FieldValue<'a>],
) -> Option<Slotted<'a>> {
    let slots = inline_slots(fields)?;
    if slots.len() != values.len() {
        return None;
    }
    let mut out = Slotted {
        ints: [0; SLOTS_PER_TYPE],
        floats: [0.0; SLOTS_PER_TYPE],
        bools: 0,
        strs: [""; SLOTS_PER_TYPE],
        state_pack: 0,
        tail: Tail::default(),
    };
    if let Some(tail) = slots.get(HEAD_FIELDS..) {
        let count = |want: fn(&Slot) -> bool| tail.iter().filter(|slot| want(slot)).count();
        out.tail = Tail {
            states: Vec::with_capacity(tail.len()),
            ints: Vec::with_capacity(count(|s| matches!(s, Slot::TailInt(_)))),
            floats: Vec::with_capacity(count(|s| matches!(s, Slot::TailFloat(_)))),
            bools: Vec::with_capacity(count(|s| matches!(s, Slot::TailBool(_)))),
            strs: Vec::with_capacity(count(|s| matches!(s, Slot::TailStr(_)))),
        };
    }
    for (position, (slot, field)) in slots.iter().zip(values).enumerate() {
        let state = match (slot, field) {
            (Slot::Int(index), FieldValue::Value(Value::Int(number))) => {
                out.ints[*index] = *number;
                0
            }
            (Slot::Float(index), FieldValue::Value(Value::Float(number))) => {
                out.floats[*index] = *number;
                0
            }
            (Slot::Bool(bit), FieldValue::Value(Value::Bool(flag))) => {
                out.bools |= u8::from(*flag) << bit;
                0
            }
            (Slot::Str(index), FieldValue::Value(Value::Str(text))) => {
                out.strs[*index] = text;
                0
            }
            (Slot::Str(index), FieldValue::Truncated(start)) => {
                out.strs[*index] = start;
                TRUNCATED_STATE
            }
            (Slot::TailInt(_), FieldValue::Value(Value::Int(number))) => {
                out.tail.ints.push(*number);
                0
            }
            (Slot::TailFloat(_), FieldValue::Value(Value::Float(number))) => {
                out.tail.floats.push(*number);
                0
            }
            (Slot::TailBool(_), FieldValue::Value(Value::Bool(flag))) => {
                out.tail.bools.push(*flag);
                0
            }
            (Slot::TailStr(_), FieldValue::Value(Value::Str(text))) => {
                out.tail.strs.push(text);
                0
            }
            (Slot::TailStr(_), FieldValue::Truncated(start)) => {
                out.tail.strs.push(start);
                TRUNCATED_STATE
            }
            // An unusable value keeps its element, so each later field of the type stays at its
            // own index: the type's zero value, or an empty string.
            (Slot::TailInt(_), FieldValue::Unusable(state)) => {
                out.tail.ints.push(0);
                *state as u32
            }
            (Slot::TailFloat(_), FieldValue::Unusable(state)) => {
                out.tail.floats.push(0.0);
                *state as u32
            }
            (Slot::TailBool(_), FieldValue::Unusable(state)) => {
                out.tail.bools.push(false);
                *state as u32
            }
            (Slot::TailStr(_), FieldValue::Unusable(state)) => {
                out.tail.strs.push("");
                *state as u32
            }
            (_, FieldValue::Unusable(state)) => *state as u32,
            _ => return None,
        };
        if position < HEAD_FIELDS {
            out.state_pack |= state << (STATE_BITS * position as u32);
        } else {
            // A state code is at most 8 (`TRUNCATED_STATE`).
            out.tail.states.push(state as u8);
        }
    }
    Some(out)
}

const ZERO_TRACE: [u8; 16] = [0; 16];
const ZERO_SPAN: [u8; 8] = [0; 8];

/// Append one event's row; `false`, writing nothing, when it cannot be stored (see [`slotted`]).
fn write_event_row<'a>(
    out: &mut Vec<u8>,
    batch: &BatchContext,
    input: &LogInput<'_, 'a>,
    last_binding: &mut Option<LastBinding<'a>>,
    layout: Layout,
) -> bool {
    let Some(values) = slotted(input) else {
        return false;
    };
    let event = input.event;
    out.extend_from_slice(&batch.prefix.values);
    string(out, &batch.service_name);
    out.extend_from_slice(&encoding_number(&input.entry.encoding_id).to_le_bytes());
    out.extend_from_slice(
        &binding_id_reusing(last_binding, &input.entry.encoding_id, &input.entry.binding)
            .to_le_bytes(),
    );
    out.extend_from_slice(&batch.resource_id.to_le_bytes());
    // DateTime64(9) is an Int64 of nanoseconds; a time past 2262 is stored at the type's end.
    let nanos = i64::try_from(event.time_unix_nano).unwrap_or(i64::MAX);
    out.extend_from_slice(&nanos.to_le_bytes());
    match event.trace {
        Some(trace) => {
            out.extend_from_slice(&trace.trace_id);
            out.extend_from_slice(&trace.span_id);
            out.push(trace.flags);
        }
        None => {
            out.extend_from_slice(&ZERO_TRACE);
            out.extend_from_slice(&ZERO_SPAN);
            out.push(0);
        }
    }
    out.extend_from_slice(&event.enclosing_span_id.unwrap_or(ZERO_SPAN));
    out.extend_from_slice(&batch.seed);
    // A batch holds at most 4,096 records, so a position always fits.
    let position = u16::try_from(input.position).unwrap_or(u16::MAX);
    out.extend_from_slice(&position.to_le_bytes());
    write_slots(out, &values);
    if layout == Layout::Tail {
        write_tail(out, &values.tail);
    }
    true
}

/// `StatePack`, then the slots in column order.
fn write_slots(out: &mut Vec<u8>, values: &Slotted<'_>) {
    out.extend_from_slice(&values.state_pack.to_le_bytes());
    for number in values.ints {
        out.extend_from_slice(&number.to_le_bytes());
    }
    for number in values.floats {
        out.extend_from_slice(&number.to_le_bytes());
    }
    out.push(values.bools);
    for text in values.strs {
        string(out, text);
    }
}

/// The tail columns, in [`TAIL_COLUMNS`] order: each an array, its length then its elements.
fn write_tail(out: &mut Vec<u8>, tail: &Tail<'_>) {
    leb128(out, tail.states.len() as u64);
    out.extend_from_slice(&tail.states);
    leb128(out, tail.ints.len() as u64);
    for number in &tail.ints {
        out.extend_from_slice(&number.to_le_bytes());
    }
    leb128(out, tail.floats.len() as u64);
    for number in &tail.floats {
        out.extend_from_slice(&number.to_le_bytes());
    }
    leb128(out, tail.bools.len() as u64);
    out.extend(tail.bools.iter().map(|flag| u8::from(*flag)));
    leb128(out, tail.strs.len() as u64);
    for text in &tail.strs {
        string(out, text);
    }
}

/// [`write_tail`]'s length.
fn tail_len(tail: &Tail<'_>) -> usize {
    leb128_len(tail.states.len() as u64)
        + tail.states.len()
        + leb128_len(tail.ints.len() as u64)
        + 8 * tail.ints.len()
        + leb128_len(tail.floats.len() as u64)
        + 8 * tail.floats.len()
        + leb128_len(tail.bools.len() as u64)
        + tail.bools.len()
        + leb128_len(tail.strs.len() as u64)
        + tail.strs.iter().map(|text| string_len(text)).sum::<usize>()
}

/// [`write_slots`]'s length, and [`write_tail`]'s in a `Tail` insert.
fn values_len(values: &Slotted<'_>, layout: Layout) -> usize {
    slots_len(values)
        + match layout {
            Layout::Head => 0,
            Layout::Tail => tail_len(&values.tail),
        }
}

/// [`write_slots`]'s length.
fn slots_len(values: &Slotted<'_>) -> usize {
    4 + 8 * SLOTS_PER_TYPE * 2
        + 1
        + values
            .strs
            .iter()
            .map(|text| string_len(text))
            .sum::<usize>()
}

/// One event row's length, measured with the code that writes it; `None` when it cannot be
/// stored.
fn event_row_len(batch: &BatchContext, input: &LogInput<'_, '_>, layout: Layout) -> Option<usize> {
    let values = slotted(input)?;
    let fixed = 8 * 3 + 8 + 16 + 8 + 1 + 8 + 16 + 2;
    Some(
        batch.prefix.values.len()
            + string_len(&batch.service_name)
            + fixed
            + values_len(&values, layout),
    )
}

/// Where each insert of one typed table starts and ends, and which inputs are refused alone. An
/// input is a record: an event's one row, or all of a span's contribution rows, which are never
/// split across inserts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InsertPlan {
    /// Each insert: a range of inputs, skipping any in `refused`.
    inserts: Vec<Range<usize>>,
    /// Each insert's body length, header included.
    bytes: Vec<usize>,
    /// Inputs whose rows alone are over the cap.
    too_large: Vec<usize>,
    /// Inputs the typed tables cannot store: a definition with more than [`MAX_FIELDS`] fields,
    /// or a value of another type than its field.
    unstorable: Vec<usize>,
    /// The columns every insert names.
    layout: Layout,
}

impl InsertPlan {
    /// The columns every insert of the plan names: the tail columns too when a record of the
    /// batch has fields after the head, whichever insert it is in.
    pub fn layout(&self) -> Layout {
        self.layout
    }

    pub fn insert_count(&self) -> usize {
        self.inserts.len()
    }

    /// Insert `index`'s body length, header included, as planned.
    pub fn insert_bytes(&self, index: usize) -> usize {
        self.bytes.get(index).copied().unwrap_or(0)
    }

    pub fn too_large(&self) -> &[usize] {
        &self.too_large
    }

    pub fn unstorable(&self) -> &[usize] {
        &self.unstorable
    }

    /// Both lists are in input order, so a lookup is a binary search.
    fn refused(&self, input: usize) -> bool {
        self.too_large.binary_search(&input).is_ok()
            || self.unstorable.binary_search(&input).is_ok()
    }

    /// The inputs insert `index` writes.
    pub fn insert_inputs(&self, index: usize) -> impl Iterator<Item = usize> + '_ {
        self.inserts
            .get(index)
            .cloned()
            .unwrap_or(0..0)
            .filter(move |input| !self.refused(*input))
    }

    /// Original batch positions in event row order, skipping both kinds of refusal.
    pub fn positions(&self, inputs: &[LogInput<'_, '_>]) -> Vec<u16> {
        (0..self.insert_count())
            .flat_map(|index| self.insert_inputs(index))
            .map(|i| u16::try_from(inputs[i].position).unwrap_or(u16::MAX))
            .collect()
    }

    /// Distinct UTC partitions of the accepted events in one insert.
    pub(crate) fn event_days(&self, inputs: &[LogInput<'_, '_>], index: usize) -> BTreeSet<u64> {
        self.insert_inputs(index)
            .map(|i| record_day(inputs[i].event.time_unix_nano))
            .collect()
    }

    /// When the accepted events in one insert happened.
    pub(crate) fn event_times(&self, inputs: &[LogInput<'_, '_>], index: usize) -> EventTimes {
        EventTimes::of(
            self.insert_inputs(index)
                .map(|i| inputs[i].event.time_unix_nano),
        )
    }

    /// Every input written, across every insert.
    pub fn written(&self) -> usize {
        (0..self.inserts.len())
            .map(|index| self.insert_inputs(index).count())
            .sum()
    }
}

/// Add a batch's partitions only if the whole batch fits in the current group.
pub(crate) fn try_add_days(group: &mut BTreeSet<u64>, batch: &BTreeSet<u64>) -> bool {
    let remaining = MAX_INSERT_DAYS.saturating_sub(group.len());
    if batch.len() > remaining && batch.difference(group).count() > remaining {
        return false;
    }
    group.extend(batch);
    true
}

/// Cut the inputs into inserts, in order: a new insert starts at the first input that would take
/// the current one past `max_bytes` (header included), `max_rows` or [`MAX_INSERT_DAYS`] record
/// days.
pub fn plan_events(
    batch: &BatchContext,
    inputs: &[LogInput<'_, '_>],
    max_bytes: usize,
    max_rows: usize,
) -> InsertPlan {
    plan_layout(
        inputs.len(),
        |layout| names_and_types(batch.prefix.columns, event_columns(layout)).len(),
        |index| inputs[index].definition.fields().len() > HEAD_FIELDS,
        |index, layout| {
            let input = &inputs[index];
            event_row_len(batch, input, layout)
                .map(|len| (len, 1, record_day(input.event.time_unix_nano)))
        },
        max_bytes,
        max_rows,
    )
}

/// Plan `count` records under the tail columns when a record with fields after the head is
/// written, and under the head columns otherwise: a wide record the tables refuse, for its
/// definition or for its size, writes no row and leaves the layout as it is. A batch with a wide
/// record is planned under the tail first; when none of its wide records is written, it is planned
/// again under the head, its wide records refused as before.
fn plan_layout(
    count: usize,
    header: impl Fn(Layout) -> usize,
    wide: impl Fn(usize) -> bool,
    measure: impl Fn(usize, Layout) -> Option<(usize, usize, u64)>,
    max_bytes: usize,
    max_rows: usize,
) -> InsertPlan {
    let head = |measure: &dyn Fn(usize) -> Option<(usize, usize, u64)>| {
        plan_inserts(
            header(Layout::Head),
            (0..count).map(measure),
            max_bytes,
            max_rows,
            Layout::Head,
        )
    };
    if !(0..count).any(&wide) {
        return head(&|index| measure(index, Layout::Head));
    }
    if tail_columns() == TailColumns::Absent {
        return head(&|index| {
            if wide(index) {
                None
            } else {
                measure(index, Layout::Head)
            }
        });
    }
    let tail = plan_inserts(
        header(Layout::Tail),
        (0..count).map(|index| measure(index, Layout::Tail)),
        max_bytes,
        max_rows,
        Layout::Tail,
    );
    if (0..count).any(|index| wide(index) && !tail.refused(index)) {
        return tail;
    }
    head(&|index| {
        if wide(index) {
            // Refused for the same reason: unstorable stays unstorable, too large stays too large.
            measure(index, Layout::Tail).map(|(_, rows, day)| (max_bytes, rows, day))
        } else {
            measure(index, Layout::Head)
        }
    })
}

/// The cuts for inputs measured as (bytes, rows, record day), `None` for one that cannot be
/// stored: a new insert starts at the first input that would take the current one past
/// `max_bytes` (the header included), `max_rows` or [`MAX_INSERT_DAYS`] record days; an input over
/// either cap alone is refused.
fn plan_inserts(
    header: usize,
    measured: impl Iterator<Item = Option<(usize, usize, u64)>>,
    max_bytes: usize,
    max_rows: usize,
    layout: Layout,
) -> InsertPlan {
    let mut plan = InsertPlan {
        layout,
        ..InsertPlan::default()
    };
    let mut start = 0;
    let (mut bytes, mut rows) = (header, 0usize);
    let mut days: BTreeSet<u64> = BTreeSet::new();
    let mut count = 0;
    for (index, measure) in measured.enumerate() {
        count = index + 1;
        let Some((len, input_rows, day)) = measure else {
            plan.unstorable.push(index);
            continue;
        };
        if header + len > max_bytes || input_rows > max_rows {
            plan.too_large.push(index);
            continue;
        }
        let new_day = !days.contains(&day);
        if rows > 0
            && (bytes + len > max_bytes
                || rows + input_rows > max_rows
                || (new_day && days.len() + 1 > MAX_INSERT_DAYS))
        {
            plan.inserts.push(start..index);
            plan.bytes.push(bytes);
            start = index;
            bytes = header;
            rows = 0;
            days.clear();
        }
        bytes += len;
        rows += input_rows;
        days.insert(day);
    }
    if rows > 0 {
        plan.inserts.push(start..count);
        plan.bytes.push(bytes);
    }
    plan
}

/// Insert `index`'s body without the rows whose position `skip` names, and how many rows it holds.
pub fn write_events_except(
    batch: &BatchContext,
    inputs: &[LogInput<'_, '_>],
    plan: &InsertPlan,
    index: usize,
    skip: impl Fn(u16) -> bool,
) -> (Vec<u8>, usize) {
    let mut out = names_and_types(batch.prefix.columns, event_columns(plan.layout));
    out.reserve_exact(plan.insert_bytes(index).saturating_sub(out.len()));
    let mut rows = 0;
    let mut last_binding = None;
    for input in plan.insert_inputs(index) {
        let position = u16::try_from(inputs[input].position).unwrap_or(u16::MAX);
        if !skip(position)
            && write_event_row(
                &mut out,
                batch,
                &inputs[input],
                &mut last_binding,
                plan.layout,
            )
        {
            rows += 1;
        }
    }
    (out, rows)
}

/// Insert `index`'s body, built now: the same bytes for the same batch every time.
pub fn write_events(
    batch: &BatchContext,
    inputs: &[LogInput<'_, '_>],
    plan: &InsertPlan,
    index: usize,
) -> Vec<u8> {
    let mut out = names_and_types(batch.prefix.columns, event_columns(plan.layout));
    out.reserve_exact(plan.insert_bytes(index).saturating_sub(out.len()));
    let mut last_binding = None;
    for input in plan.insert_inputs(index) {
        write_event_row(
            &mut out,
            batch,
            &inputs[input],
            &mut last_binding,
            plan.layout,
        );
    }
    out
}

/// Insert `index`'s rows by column, without the header: the values [`write_events`] writes, in
/// the same rows, in one buffer sized before it is filled, with the batch's shared values kept
/// once ([`native::EventColumns`]). A value at its type's default is left as the buffer's zeros.
pub fn write_event_columns(
    batch: &BatchContext,
    inputs: &[LogInput<'_, '_>],
    plan: &InsertPlan,
    index: usize,
) -> native::EventColumns {
    let mut count = 0;
    let mut text = [0usize; SLOTS_PER_TYPE];
    for input in plan.insert_inputs(index) {
        if let Some(values) = slotted(&inputs[input]) {
            count += 1;
            for (len, value) in text.iter_mut().zip(values.strs) {
                *len += string_len(value);
            }
        }
    }
    let mut service = Vec::new();
    string(&mut service, &batch.service_name);
    // Each column's bytes: the batch's, or each row's (`count` times this width).
    let mut sizes = [(0usize, false); EVENT_COLUMNS.len()];
    for (size, (_, ty)) in sizes.iter_mut().zip(EVENT_COLUMNS) {
        let width = match ty {
            "UInt8" => 1,
            "UInt16" => 2,
            "UInt32" => 4,
            "FixedString(8)" => 8,
            "FixedString(16)" => 16,
            _ => 8,
        };
        *size = (width * count, false);
    }
    sizes[0] = (service.len(), true);
    sizes[3] = (8, true);
    sizes[9] = (16, true);
    for (size, len) in sizes[EVENT_COLUMNS.len() - SLOTS_PER_TYPE..]
        .iter_mut()
        .zip(text)
    {
        *size = (len, false);
    }
    let mut layout = Vec::with_capacity(sizes.len());
    let mut at = [0usize; EVENT_COLUMNS.len()];
    let mut end = 0;
    for ((size, constant), at) in sizes.iter().zip(&mut at) {
        *at = end;
        end += size;
        layout.push(if *constant {
            native::Layout::Constant(*at..end)
        } else {
            native::Layout::Each(*at..end)
        });
    }
    let mut data = vec![0u8; end];
    let mut put = |column: usize, bytes: &[u8]| {
        let start = at[column];
        at[column] = start + bytes.len();
        if bytes.iter().any(|byte| *byte != 0) {
            data[start..at[column]].copy_from_slice(bytes);
        }
    };
    put(0, &service);
    put(3, &batch.resource_id.to_le_bytes());
    put(9, &batch.seed);
    let mut last_binding = None;
    let mut length = Vec::with_capacity(10);
    for input in plan.insert_inputs(index) {
        let input = &inputs[input];
        let Some(values) = slotted(input) else {
            continue;
        };
        let (event, entry) = (input.event, input.entry);
        put(1, &encoding_number(&entry.encoding_id).to_le_bytes());
        let binding = binding_id_reusing(&mut last_binding, &entry.encoding_id, &entry.binding);
        put(2, &binding.to_le_bytes());
        // DateTime64(9) is an Int64 of nanoseconds; a time past 2262 is stored at the type's end.
        let nanos = i64::try_from(event.time_unix_nano).unwrap_or(i64::MAX);
        put(4, &nanos.to_le_bytes());
        let trace = event.trace;
        put(
            5,
            trace.as_ref().map_or(&ZERO_TRACE, |trace| &trace.trace_id),
        );
        put(6, trace.as_ref().map_or(&ZERO_SPAN, |trace| &trace.span_id));
        put(7, &[trace.map_or(0, |trace| trace.flags)]);
        put(8, &event.enclosing_span_id.unwrap_or(ZERO_SPAN));
        // A batch holds at most 4,096 records, so a position always fits.
        let position = u16::try_from(input.position).unwrap_or(u16::MAX);
        put(10, &position.to_le_bytes());
        put(11, &values.state_pack.to_le_bytes());
        for (slot, number) in values.ints.iter().enumerate() {
            put(12 + slot, &number.to_le_bytes());
        }
        for (slot, number) in values.floats.iter().enumerate() {
            put(12 + SLOTS_PER_TYPE + slot, &number.to_le_bytes());
        }
        put(12 + 2 * SLOTS_PER_TYPE, &[values.bools]);
        for (slot, value) in values.strs.iter().enumerate() {
            let column = 13 + 2 * SLOTS_PER_TYPE + slot;
            length.clear();
            leb128(&mut length, value.len() as u64);
            put(column, &length);
            put(column, value.as_bytes());
        }
    }
    native::EventColumns::new(count, batch.prefix.values.clone(), data, layout)
        .expect("every column within the buffer")
}

// ---------------------------------------------------------------------------------------------
// Span rows
// ---------------------------------------------------------------------------------------------

const COMPLETION_TYPE: &str = "Enum8('complete' = 0, 'stopped' = 1, 'expired' = 2, 'shutdown' = 3)";

/// Every column of `observation_spans` but `IngestedAt` (its `DEFAULT`), in the table's order,
/// after the prefix's.
pub const SPAN_COLUMNS: [(&str, &str); 47] = [
    ("ServiceName", "LowCardinality(String)"),
    ("EncodingId", "UInt64"),
    ("BindingId", "UInt64"),
    ("ResourceId", "UInt64"),
    ("Contribution", "UInt8"),
    ("Contributions", "UInt16"),
    ("Timestamp", "DateTime64(9)"),
    ("Duration", "UInt64"),
    ("TraceId", "FixedString(16)"),
    ("SpanId", "FixedString(8)"),
    ("ParentSpanId", "FixedString(8)"),
    ("TraceFlags", "UInt8"),
    ("TraceState", "String"),
    ("StatusCode", "Enum8('Unset' = 0, 'Ok' = 1, 'Error' = 2)"),
    ("StatusMessage", "String"),
    ("Completion", COMPLETION_TYPE),
    ("ContributionCompletion", COMPLETION_TYPE),
    ("StatePack", "UInt32"),
    ("Int1", "Int64"),
    ("Int2", "Int64"),
    ("Int3", "Int64"),
    ("Int4", "Int64"),
    ("Int5", "Int64"),
    ("Int6", "Int64"),
    ("Int7", "Int64"),
    ("Int8", "Int64"),
    ("Float1", "Float64"),
    ("Float2", "Float64"),
    ("Float3", "Float64"),
    ("Float4", "Float64"),
    ("Float5", "Float64"),
    ("Float6", "Float64"),
    ("Float7", "Float64"),
    ("Float8", "Float64"),
    ("Bools", "UInt8"),
    ("Str1", "String"),
    ("Str2", "String"),
    ("Str3", "String"),
    ("Str4", "String"),
    ("Str5", "String"),
    ("Str6", "String"),
    ("Str7", "String"),
    ("Str8", "String"),
    ("Links.TraceId", "Array(FixedString(16))"),
    ("Links.SpanId", "Array(FixedString(8))"),
    ("Links.TraceState", "Array(String)"),
    (
        "Links.Attributes",
        "Array(Map(LowCardinality(String), String))",
    ),
];

/// [`SPAN_COLUMNS`] and the tail columns.
pub const SPAN_TAIL_COLUMNS: [(&str, &str); 52] = with_tail(SPAN_COLUMNS);

/// The columns of a batch's span inserts.
pub fn span_columns(layout: Layout) -> &'static [(&'static str, &'static str)] {
    match layout {
        Layout::Head => &SPAN_COLUMNS,
        Layout::Tail => &SPAN_TAIL_COLUMNS,
    }
}

/// The `Completion` column's code: `complete` for a span its code ended, else why it ended early.
/// The codec's discriminants are the column's.
fn completion_code(completion: Completion) -> u8 {
    completion as u8
}

/// The most contributions a span's rows can number: `Contribution` is a `UInt8`. The codec
/// refuses a span with more (`MAX_CONTRIBUTIONS`), so this only guards the cast.
pub const MAX_SPAN_CONTRIBUTIONS: usize = u8::MAX as usize + 1;

/// One span's contributions in their slots, in contribution order; `None` when any contribution's
/// definition does not fit the typed tables, a value does not match its field, the span has more
/// contributions than `Contribution` numbers, or its inputs do not pair up.
fn slotted_span<'a>(input: &TraceInput<'_, 'a>) -> Option<Vec<Slotted<'a>>> {
    let contributions = &input.span.contributions;
    if contributions.len() != input.contributions.len()
        || contributions.is_empty()
        || contributions.len() > MAX_SPAN_CONTRIBUTIONS
    {
        return None;
    }
    input
        .contributions
        .iter()
        .zip(contributions)
        .map(|((_, definition), contribution)| {
            slotted_values(definition.fields(), &contribution.fields)
        })
        .collect()
}

/// A link attribute map's text, as the exporter writes it (arrays as their JSON text).
fn link_attributes(attributes: &Attributes<'_>) -> Vec<(String, String)> {
    text_map(attributes)
}

/// Append one span's rows, one per contribution in contribution order (`Contribution` 0 is the
/// creator's); the span columns repeat on each row and links are on row 0 only. `false`, writing
/// nothing, when it cannot be stored (see [`slotted_span`]).
fn write_span_rows(
    out: &mut Vec<u8>,
    batch: &BatchContext,
    input: &TraceInput<'_, '_>,
    layout: Layout,
) -> bool {
    let Some(rows) = slotted_span(input) else {
        return false;
    };
    let span = input.span;
    let count = u16::try_from(rows.len()).unwrap_or(u16::MAX);
    // DateTime64(9) is an Int64 of nanoseconds; a time past 2262 is stored at the type's end.
    let start = i64::try_from(span.start_unix_nano).unwrap_or(i64::MAX);
    for (index, (((entry, _), contribution), values)) in input
        .contributions
        .iter()
        .zip(&span.contributions)
        .zip(&rows)
        .enumerate()
    {
        out.extend_from_slice(&batch.prefix.values);
        string(out, &batch.service_name);
        out.extend_from_slice(&encoding_number(&entry.encoding_id).to_le_bytes());
        out.extend_from_slice(&binding_id(&entry.encoding_id, &entry.binding).to_le_bytes());
        out.extend_from_slice(&batch.resource_id.to_le_bytes());
        out.push(u8::try_from(index).unwrap_or(u8::MAX));
        out.extend_from_slice(&count.to_le_bytes());
        out.extend_from_slice(&start.to_le_bytes());
        out.extend_from_slice(&span.duration_ns.to_le_bytes());
        out.extend_from_slice(&span.trace_id);
        out.extend_from_slice(&span.span_id);
        out.extend_from_slice(&span.parent_span_id.unwrap_or(ZERO_SPAN));
        // W3C trace flags: OTLP's span flags keep them in their low byte.
        out.push((span.flags & 0xff) as u8);
        string(out, span.trace_state);
        out.push(span.status_code as u8);
        string(out, span.status_message);
        out.push(completion_code(span.completion));
        out.push(completion_code(contribution.completion));
        write_slots(out, values);
        let links: &[_] = if index == 0 { &span.links } else { &[] };
        leb128(out, links.len() as u64);
        for link in links {
            out.extend_from_slice(&link.trace_id);
        }
        leb128(out, links.len() as u64);
        for link in links {
            out.extend_from_slice(&link.span_id);
        }
        leb128(out, links.len() as u64);
        for link in links {
            string(out, link.trace_state);
        }
        leb128(out, links.len() as u64);
        for link in links {
            string_map(out, &link_attributes(&link.attributes));
        }
        if layout == Layout::Tail {
            write_tail(out, &values.tail);
        }
    }
    true
}

/// One span's rows' length and row count, measured with the code that writes them; `None` when
/// it cannot be stored.
fn span_rows_len(
    batch: &BatchContext,
    input: &TraceInput<'_, '_>,
    layout: Layout,
) -> Option<(usize, usize)> {
    let rows = slotted_span(input)?;
    let span = input.span;
    // IDs, contribution numbers, times, trace and span IDs, flags, status and completions.
    let fixed = 8 * 3 + 1 + 2 + 8 + 8 + 16 + 8 + 8 + 1 + 1 + 1 + 1;
    let shared = batch.prefix.values.len()
        + string_len(&batch.service_name)
        + fixed
        + string_len(span.trace_state)
        + string_len(span.status_message);
    let links = leb128_len(span.links.len() as u64) * 4
        + span
            .links
            .iter()
            .map(|link| {
                16 + 8
                    + string_len(link.trace_state)
                    + string_map_len(&link_attributes(&link.attributes))
            })
            .sum::<usize>();
    // Rows after the first carry four empty link arrays.
    let len = rows
        .iter()
        .map(|values| shared + values_len(values, layout))
        .sum::<usize>()
        + links
        + 4 * (rows.len() - 1);
    Some((len, rows.len()))
}

/// Cut the spans into inserts, as [`plan_events`] cuts events: a span's rows are measured
/// together and never split, so every row of a span lands in one insert.
pub fn plan_spans(
    batch: &BatchContext,
    inputs: &[TraceInput<'_, '_>],
    max_bytes: usize,
    max_rows: usize,
) -> InsertPlan {
    plan_layout(
        inputs.len(),
        |layout| names_and_types(batch.prefix.columns, span_columns(layout)).len(),
        |index| {
            inputs[index]
                .contributions
                .iter()
                .any(|(_, definition)| definition.fields().len() > HEAD_FIELDS)
        },
        |index, layout| {
            let input = &inputs[index];
            span_rows_len(batch, input, layout)
                .map(|(len, rows)| (len, rows, record_day(input.span.start_unix_nano)))
        },
        max_bytes,
        max_rows,
    )
}

/// Span insert `index`'s body, built now: the same bytes for the same batch every time.
pub fn write_spans(
    batch: &BatchContext,
    inputs: &[TraceInput<'_, '_>],
    plan: &InsertPlan,
    index: usize,
) -> Vec<u8> {
    let mut out = names_and_types(batch.prefix.columns, span_columns(plan.layout));
    out.reserve_exact(plan.insert_bytes(index).saturating_sub(out.len()));
    for input in plan.insert_inputs(index) {
        write_span_rows(&mut out, batch, &inputs[input], plan.layout);
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Catalogs
// ---------------------------------------------------------------------------------------------

/// A record time's UTC day, as days since 1970-01-01: its partition of `observation_events`.
fn record_day(time_unix_nano: u64) -> u64 {
    // DateTime64(9) stores at most i64::MAX nanoseconds, as `write_event_row` does.
    time_unix_nano.min(i64::MAX as u64) / 1_000_000_000 / SECONDS_PER_DAY
}

/// `LastSeen` for a record time: the end of its UTC day (the next midnight), so a catalog row ages
/// on the same clock as the rows that name it and never expires before any of them.
///
/// Capped at [`MAX_LAST_SEEN`]: the catalogs' TTL adds 30 days to `LastSeen`, a `DateTime` that
/// wraps past 2106, so a record from a broken clock would otherwise give its catalog rows a TTL in
/// 1970, and `ReplacingMergeTree(LastSeen)` would keep that version and drop it.
pub fn last_seen(time_unix_nano: u64) -> u32 {
    let day = record_day(time_unix_nano);
    u32::try_from((day + 1) * SECONDS_PER_DAY).map_or(MAX_LAST_SEEN, |seen| seen.min(MAX_LAST_SEEN))
}

/// The latest `LastSeen`: the last midnight whose 30-day TTL (with a day to spare) still fits a
/// `DateTime`.
pub const MAX_LAST_SEEN: u32 =
    ((u32::MAX as u64 - 31 * SECONDS_PER_DAY) / SECONDS_PER_DAY * SECONDS_PER_DAY) as u32;

/// One catalog row a batch needs: its table, ID and `LastSeen` (the writer's cache key, with the
/// prefix's values), and its bytes, prefix values included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogRow {
    pub table: &'static str,
    pub id: u64,
    pub last_seen: u32,
    pub row: Vec<u8>,
}

impl CatalogRow {
    pub fn key(&self) -> CatalogKey {
        CatalogKey {
            table: self.table,
            id: self.id,
            last_seen: self.last_seen,
        }
    }
}

/// A catalog row's table, ID and `LastSeen`, without its bytes: what the writer's cache keys and
/// claims, so a batch holds only these until it builds the rows it inserts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CatalogKey {
    pub table: &'static str,
    pub id: u64,
    pub last_seen: u32,
}

/// What a catalog row is built from.
#[derive(Clone, Copy)]
pub enum CatalogSource<'r> {
    Encoding(Encoded<'r>),
    Binding(&'r [u8; 32], &'r Binding<'r>),
    Resource,
}

pub const ENCODING_COLUMNS: [(&str, &str); 20] = [
    ("EncodingId", "UInt64"),
    ("DefinitionId", "String"),
    ("OutputId", "String"),
    ("EventName", "String"),
    ("SeverityText", "String"),
    ("SeverityNumber", "UInt8"),
    ("SpanKind", "String"),
    ("SpanNameLiteral", "String"),
    ("SpanNameField", "Int16"),
    ("MetricName", "String"),
    ("MetricKind", "LowCardinality(String)"),
    ("MetricUnit", "String"),
    ("MetricDescription", "String"),
    ("AggregationTemporality", "Int32"),
    ("IsMonotonic", "Bool"),
    ("ExplicitBounds", "Array(Float64)"),
    ("FieldNames", "Array(String)"),
    ("FieldSlots", "Array(LowCardinality(String))"),
    ("StaticAttributes", "Map(LowCardinality(String), String)"),
    ("LastSeen", "DateTime"),
];

pub const BINDING_COLUMNS: [(&str, &str); 9] = [
    ("BindingId", "UInt64"),
    ("EncodingId", "UInt64"),
    ("ObservationId", "String"),
    ("Owner", "String"),
    ("PublicationRevision", "UInt64"),
    ("CodeFunctionName", "Nullable(String)"),
    ("CodeFilePath", "Nullable(String)"),
    ("CodeLineNumber", "Nullable(UInt64)"),
    ("LastSeen", "DateTime"),
];

pub const RESOURCE_COLUMNS: [(&str, &str); 8] = [
    ("ResourceId", "UInt64"),
    ("ResourceSchemaUrl", "String"),
    ("ResourceAttributes", "Map(LowCardinality(String), String)"),
    ("ScopeName", "String"),
    ("ScopeVersion", "String"),
    ("ScopeSchemaUrl", "String"),
    ("ScopeAttributes", "Map(LowCardinality(String), String)"),
    ("LastSeen", "DateTime"),
];

/// A catalog table's own columns, after the prefix's.
pub fn catalog_columns(table: &str) -> &'static [(&'static str, &'static str)] {
    match table {
        ENCODINGS => &ENCODING_COLUMNS,
        BINDINGS => &BINDING_COLUMNS,
        _ => &RESOURCE_COLUMNS,
    }
}

fn string_map(out: &mut Vec<u8>, pairs: &[(String, String)]) {
    leb128(out, pairs.len() as u64);
    for (key, value) in pairs {
        string(out, key);
        string(out, value);
    }
}

fn string_map_len(pairs: &[(String, String)]) -> usize {
    leb128_len(pairs.len() as u64)
        + pairs
            .iter()
            .map(|(key, value)| string_len(key) + string_len(value))
            .sum::<usize>()
}

/// An encoding a typed row names: an event's or a span contribution's.
#[derive(Clone, Copy)]
pub enum Encoded<'r> {
    Event(&'r EncodingDefinition),
    Span(&'r SpanDefinition),
}

impl Encoded<'_> {
    fn encoding_id(self) -> [u8; 32] {
        match self {
            Self::Event(definition) => definition.encoding_id(),
            Self::Span(definition) => definition.encoding_id(),
        }
    }

    fn fields(&self) -> &[(String, ValueType)] {
        match self {
            Self::Event(definition) => definition.fields(),
            Self::Span(definition) => definition.fields(),
        }
    }

    fn statics(&self) -> Vec<(String, String)> {
        let text = |(name, value): (&str, Value<'_>)| (name.to_string(), value_text(value));
        match self {
            Self::Event(definition) => definition.static_attributes().map(text).collect(),
            Self::Span(definition) => definition.static_attributes().map(text).collect(),
        }
    }
}

/// A span kind as today's exporter stores `SpanKind` (`traceutil.SpanKindStr`): `Server`,
/// `Client` and the like.
fn span_kind_text(kind: SpanKind) -> &'static str {
    match kind {
        SpanKind::Internal => "Internal",
        SpanKind::Server => "Server",
        SpanKind::Client => "Client",
        SpanKind::Producer => "Producer",
        SpanKind::Consumer => "Consumer",
    }
}

fn encoding_row(prefix: &[u8], encoded: Encoded<'_>, last_seen: u32) -> Option<Vec<u8>> {
    let fields = encoded.fields();
    let slots = inline_slots(fields)?;
    let mut out = prefix.to_vec();
    out.extend_from_slice(&encoding_number(&encoded.encoding_id()).to_le_bytes());
    match encoded {
        Encoded::Event(definition) => {
            string(&mut out, definition.definition_id());
            string(&mut out, definition.output_id());
            string(&mut out, definition.event_name());
            string(&mut out, definition.severity().text());
            out.push(definition.severity().number());
            // Span columns, empty on an event encoding.
            string(&mut out, "");
            string(&mut out, "");
            out.extend_from_slice(&(-1i16).to_le_bytes());
        }
        Encoded::Span(definition) => {
            string(&mut out, definition.definition_id());
            string(&mut out, definition.output_id());
            // Event columns, empty on a span encoding.
            string(&mut out, "");
            string(&mut out, "");
            out.push(0);
            // The creator's kind; an update's encoding has none (the span's is row 0's).
            string(&mut out, definition.span_kind().map_or("", span_kind_text));
            let (literal, field) = match definition.span_name() {
                SpanName::None => ("", -1),
                SpanName::Literal(name) => (name.as_str(), -1),
                // The carrier's 0-based position in the encoding's field order.
                SpanName::Field => (
                    "",
                    fields
                        .iter()
                        .position(|(name, _)| name == SPAN_NAME_FIELD)
                        .and_then(|position| i16::try_from(position).ok())
                        .unwrap_or(-1),
                ),
            };
            string(&mut out, literal);
            out.extend_from_slice(&field.to_le_bytes());
        }
    }
    // Metric columns, empty on event and span encodings.
    for _ in 0..4 {
        string(&mut out, "");
    }
    out.extend_from_slice(&0i32.to_le_bytes());
    out.push(0);
    leb128(&mut out, 0);
    leb128(&mut out, fields.len() as u64);
    for (name, _) in fields {
        string(&mut out, name);
    }
    leb128(&mut out, slots.len() as u64);
    for slot in slots.iter() {
        string(&mut out, &slot.name());
    }
    string_map(&mut out, &encoded.statics());
    out.extend_from_slice(&last_seen.to_le_bytes());
    Some(out)
}

fn binding_row(
    prefix: &[u8],
    encoding_id: &[u8; 32],
    binding: &Binding<'_>,
    last_seen: u32,
) -> Vec<u8> {
    let mut out = prefix.to_vec();
    out.extend_from_slice(&binding_id(encoding_id, binding).to_le_bytes());
    out.extend_from_slice(&encoding_number(encoding_id).to_le_bytes());
    string(&mut out, binding.observation_id);
    string(&mut out, binding.overlay_id.unwrap_or(""));
    out.extend_from_slice(&binding.publication_revision.to_le_bytes());
    nullable_string(&mut out, binding.code_function_name);
    nullable_string(&mut out, binding.code_file_path);
    match binding.code_line_number {
        None => out.push(1),
        Some(line) => {
            out.push(0);
            out.extend_from_slice(&line.to_le_bytes());
        }
    }
    out.extend_from_slice(&last_seen.to_le_bytes());
    out
}

fn resource_row(prefix: &[u8], header: &Header<'_>, id: u64, last_seen: u32) -> Vec<u8> {
    let mut out = prefix.to_vec();
    out.extend_from_slice(&id.to_le_bytes());
    string(&mut out, header.resource_schema_url);
    string_map(&mut out, &text_map(&header.resource));
    string(&mut out, header.scope.name);
    string(&mut out, header.scope.version);
    string(&mut out, header.scope.schema_url);
    string_map(&mut out, &text_map(&header.scope.attributes));
    out.extend_from_slice(&last_seen.to_le_bytes());
    out
}

/// The catalog rows the written events and spans name, each once, with `LastSeen` from the newest
/// record that names it (a span's record time is its start, its rows' `Timestamp`): encodings,
/// then bindings, then the batch's resource. Rows are in the order their IDs first appear, events
/// before spans; every contribution of a span names its own encoding and binding.
pub fn catalog_rows<'r>(
    batch: &BatchContext,
    header: &Header<'_>,
    event_inputs: &'r [LogInput<'r, '_>],
    written_events: impl Iterator<Item = usize>,
    span_inputs: &'r [TraceInput<'r, '_>],
    written_spans: impl Iterator<Item = usize>,
) -> Vec<CatalogRow> {
    catalog_sources(
        batch,
        event_inputs,
        written_events,
        span_inputs,
        written_spans,
    )
    .into_iter()
    .map(|(key, source)| CatalogRow {
        table: key.table,
        id: key.id,
        last_seen: key.last_seen,
        row: catalog_row(batch, header, key, source),
    })
    .collect()
}

/// What [`catalog_rows`] builds its rows from: each row's key and source, in the same order,
/// without building a row.
pub fn catalog_sources<'r>(
    batch: &BatchContext,
    event_inputs: &'r [LogInput<'r, '_>],
    written_events: impl Iterator<Item = usize>,
    span_inputs: &'r [TraceInput<'r, '_>],
    written_spans: impl Iterator<Item = usize>,
) -> Vec<(CatalogKey, CatalogSource<'r>)> {
    // ID -> (what to write it from, newest LastSeen), in first-seen order.
    let mut encodings: Vec<(u64, Encoded<'r>, u32)> = Vec::new();
    let mut bindings: Vec<(u64, &'r [u8; 32], &'r Binding<'r>, u32)> = Vec::new();
    let mut resource: Option<u32> = None;
    let mut last_binding = None;
    let mut note =
        |encoded: Encoded<'r>, encoding_id: &'r [u8; 32], binding: &'r Binding<'r>, seen: u32| {
            let number = encoding_number(encoding_id);
            match encodings.iter_mut().find(|(known, _, _)| *known == number) {
                Some(entry) => entry.2 = entry.2.max(seen),
                None => encodings.push((number, encoded, seen)),
            }
            let id = binding_id_reusing(&mut last_binding, encoding_id, binding);
            match bindings.iter_mut().find(|(known, _, _, _)| *known == id) {
                Some(entry) => entry.3 = entry.3.max(seen),
                None => bindings.push((id, encoding_id, binding, seen)),
            }
            resource = Some(resource.map_or(seen, |known: u32| known.max(seen)));
        };
    for index in written_events {
        let input = &event_inputs[index];
        let seen = last_seen(input.event.time_unix_nano);
        note(
            Encoded::Event(input.definition),
            &input.entry.encoding_id,
            &input.entry.binding,
            seen,
        );
    }
    for index in written_spans {
        let input = &span_inputs[index];
        let seen = last_seen(input.span.start_unix_nano);
        for (entry, definition) in input.contributions {
            note(
                Encoded::Span(definition),
                &entry.encoding_id,
                &entry.binding,
                seen,
            );
        }
    }
    let mut sources = Vec::new();
    for (id, encoded, seen) in encodings {
        // An encoding whose fields have no slots has no row (`encoding_row`).
        if inline_slots(encoded.fields()).is_some() {
            sources.push((
                CatalogKey {
                    table: ENCODINGS,
                    id,
                    last_seen: seen,
                },
                CatalogSource::Encoding(encoded),
            ));
        }
    }
    for (id, encoding_id, binding, seen) in bindings {
        sources.push((
            CatalogKey {
                table: BINDINGS,
                id,
                last_seen: seen,
            },
            CatalogSource::Binding(encoding_id, binding),
        ));
    }
    if let Some(seen) = resource {
        sources.push((
            CatalogKey {
                table: RESOURCES,
                id: batch.resource_id,
                last_seen: seen,
            },
            CatalogSource::Resource,
        ));
    }
    sources
}

/// One catalog row's bytes, prefix values included.
pub fn catalog_row(
    batch: &BatchContext,
    header: &Header<'_>,
    key: CatalogKey,
    source: CatalogSource<'_>,
) -> Vec<u8> {
    let prefix = &batch.prefix.values;
    match source {
        CatalogSource::Encoding(encoded) => {
            encoding_row(prefix, encoded, key.last_seen).unwrap_or_default()
        }
        CatalogSource::Binding(encoding_id, binding) => {
            binding_row(prefix, encoding_id, binding, key.last_seen)
        }
        CatalogSource::Resource => resource_row(prefix, header, key.id, key.last_seen),
    }
}

/// One insert body per catalog table, in the table order encodings, bindings, resources. `prefix`
/// names the leading columns the rows were built with.
pub fn catalog_inserts(
    prefix: &[(&str, &str)],
    rows: &[&CatalogRow],
) -> Vec<(&'static str, Vec<u8>)> {
    let mut by_table: BTreeMap<usize, (&'static str, Vec<u8>)> = BTreeMap::new();
    for row in rows {
        let order = [ENCODINGS, BINDINGS, RESOURCES]
            .iter()
            .position(|table| *table == row.table)
            .unwrap_or(2);
        by_table
            .entry(order)
            .or_insert_with(|| {
                (
                    row.table,
                    names_and_types(prefix, catalog_columns(row.table)),
                )
            })
            .1
            .extend_from_slice(&row.row);
    }
    by_table.into_values().collect()
}

#[cfg(test)]
mod cuts {
    use super::plan_inserts;

    /// A record's rows (a span's contributions) are cut as one: never split across inserts, and
    /// refused alone when they are over the row cap by themselves.
    #[test]
    fn a_spans_rows_stay_in_one_insert() {
        // (bytes, rows, day) per record; the header is 10 bytes.
        let measured = [
            Some((10, 2, 1)),
            Some((10, 2, 1)),
            Some((10, 4, 1)),
            None,
            Some((10, 1, 1)),
        ];
        let plan = plan_inserts(10, measured.into_iter(), 1_000, 3, super::Layout::Head);
        assert_eq!(plan.too_large(), [2]);
        assert_eq!(plan.unstorable(), [3]);
        let inserts: Vec<Vec<usize>> = (0..plan.insert_count())
            .map(|index| plan.insert_inputs(index).collect())
            .collect();
        assert_eq!(inserts, [vec![0], vec![1, 4]]);
        // Bytes cut the same way: the third 10-byte record would pass 35 with the header.
        let plan = plan_inserts(
            10,
            [Some((10, 1, 1)); 3].into_iter(),
            35,
            100,
            super::Layout::Head,
        );
        assert_eq!(plan.insert_count(), 2);
    }

    #[test]
    fn combined_batches_share_the_limit_on_distinct_days() {
        use super::{try_add_days, BTreeSet, MAX_INSERT_DAYS};

        let mut group: BTreeSet<u64> = (0..60).collect();
        assert!(try_add_days(&mut group, &(40..100).collect()));
        assert_eq!(group.len(), MAX_INSERT_DAYS);
        assert!(try_add_days(&mut group, &BTreeSet::from([0, 59, 99])));

        // Keep the next batch whole even when only its last day would cross the limit.
        let next = BTreeSet::from([99, 100]);
        assert!(!try_add_days(&mut group, &next));
        assert_eq!(group, (0..100).collect::<BTreeSet<_>>());
        let mut carried = next;
        assert!(try_add_days(&mut carried, &(100..199).collect()));
        assert_eq!(carried.len(), MAX_INSERT_DAYS);
        assert!(!try_add_days(&mut carried, &BTreeSet::from([199])));
    }

    #[test]
    fn only_written_events_contribute_positions_and_days() {
        use struct_observation_codec::format2::{
            decode_event, parse, BatchEncoder, BatchHeader, Event, LogInput, Scope, Trailer,
        };
        use struct_observation_codec::{Binding, EncodingDefinition, FieldValue, Value};

        let definition = EncodingDefinition::from_json(
            br#"{"version":1,"kind":"event","definition_id":"def_one","output_id":"out_one",
                "event_name":"observed","severity":"INFO",
                "fields":[{"name":"status","type":"int"}],"static":[]}"#,
        )
        .unwrap();
        let binding = Binding {
            observation_id: "obs_one",
            overlay_id: None,
            publication_revision: 1,
            code_function_name: None,
            code_file_path: None,
            code_line_number: None,
        };
        let day = super::SECONDS_PER_DAY * 1_000_000_000;
        let mut encoder = BatchEncoder::new(&BatchHeader {
            stream_id: [1; 16],
            sequence: 1,
            seed: [2; 16],
            base_time_ns: day,
            resource: &[],
            resource_schema_url: "",
            scope: Scope::default(),
        })
        .unwrap();
        let slot = encoder.add_event_definition(&definition, &binding).unwrap();
        for time_unix_nano in [day, 2 * day, 3 * day, 4 * day, 4 * day + 1] {
            encoder
                .add_event(&Event {
                    slot,
                    time_unix_nano,
                    trace: None,
                    enclosing_span_id: None,
                    fields: &[FieldValue::Value(Value::Int(1))],
                })
                .unwrap();
        }
        let bytes = encoder.finish(&Trailer::default()).unwrap();
        let batch = parse(&bytes).unwrap();
        let events: Vec<_> = batch
            .records
            .iter()
            .map(|record| decode_event(&batch, record.body).unwrap())
            .collect();
        let inputs: Vec<_> = events
            .iter()
            .enumerate()
            .map(|(i, event)| LogInput {
                position: 2 * i + 1,
                event,
                entry: &batch.entries[0],
                definition: &definition,
            })
            .collect();
        let measured = [
            Some((10, 1, 1)),
            None,
            Some((101, 1, 3)),
            Some((10, 1, 4)),
            Some((10, 1, 4)),
        ];
        let plan = plan_inserts(0, measured.into_iter(), 100, 100, super::Layout::Head);
        assert_eq!(plan.positions(&inputs), [1, 7, 9]);
        assert_eq!(plan.event_days(&inputs, 0), super::BTreeSet::from([1, 4]));
    }
}

#[cfg(test)]
mod tail {
    use super::{slots_of, Slot, ValueType, MAX_FIELDS};

    fn fields(width: usize) -> Vec<(String, ValueType)> {
        let kinds = [
            ValueType::Int,
            ValueType::Float,
            ValueType::Bool,
            ValueType::String,
        ];
        (0..width)
            .map(|i| (format!("f{}", i + 1), kinds[i % 4]))
            .collect()
    }

    /// The first eight fields keep the head slots they always had; each later field takes the
    /// next element of its type's tail column, so the API's slot names match the writer's.
    #[test]
    fn fields_after_the_eighth_go_to_the_tail_up_to_121() {
        let names = |width| -> Vec<String> {
            slots_of(&fields(width))
                .unwrap()
                .into_iter()
                .map(Slot::name)
                .collect()
        };
        let head = [
            "Int1", "Float1", "Bools.0", "Str1", "Int2", "Float2", "Bools.1", "Str2",
        ];
        assert_eq!(names(8), head);
        assert_eq!(names(9)[..8], head);
        assert_eq!(names(9)[8], "TailInts.1");
        assert_eq!(
            names(25)[20..],
            [
                "TailInts.4",
                "TailFloats.4",
                "TailBools.4",
                "TailStrs.4",
                "TailInts.5"
            ]
        );
        let wide = names(64);
        assert_eq!(wide.last().unwrap(), "TailStrs.14");
        assert_eq!(names(MAX_FIELDS).last().unwrap(), "TailInts.29");
        assert_eq!(MAX_FIELDS, 121);
        assert!(slots_of(&fields(MAX_FIELDS + 1)).is_none());

        // Eight fields of one type now fit too: the ninth goes to the tail.
        let ints = vec![(String::new(), ValueType::Int); 9];
        let ints: Vec<String> = slots_of(&ints)
            .unwrap()
            .into_iter()
            .map(Slot::name)
            .collect();
        assert_eq!(ints[7..], ["Int8", "TailInts.1"]);
    }
}

#[cfg(test)]
mod reuse {
    use struct_observation_codec::{Binding, ValueType};

    use super::{binding_id_reusing, slots_of, Slot};

    // Only the last byte of the encoding changes. Comparing the UInt64 catalog
    // number alone would incorrectly reuse the first ID. These are fixed v1 hashes.
    #[test]
    fn reuse_checks_all_32_encoding_bytes() {
        let binding = Binding {
            observation_id: "obs_a",
            overlay_id: None,
            publication_revision: 3,
            code_function_name: Some("charge"),
            code_file_path: Some("app/pay.py"),
            code_line_number: Some(10),
        };
        let mut last = None;
        let mut encoding = [1; 32];
        for (tail, expected) in [
            (1, 5_694_780_865_990_317_780),
            (1, 5_694_780_865_990_317_780),
            (2, 4_886_148_383_612_810_756),
            (1, 5_694_780_865_990_317_780),
        ] {
            encoding[31] = tail;
            assert_eq!(binding_id_reusing(&mut last, &encoding, &binding), expected);
        }
    }

    #[test]
    fn slots_are_numbered_per_type_in_field_order() {
        let fields: Vec<(String, ValueType)> = [
            ValueType::String,
            ValueType::Int,
            ValueType::Bool,
            ValueType::Int,
            ValueType::Float,
            ValueType::String,
        ]
        .into_iter()
        .enumerate()
        .map(|(i, kind)| (format!("f{i}"), kind))
        .collect();
        let slots: Vec<Slot> = slots_of(&fields).unwrap();
        assert_eq!(
            slots,
            [
                Slot::Str(0),
                Slot::Int(0),
                Slot::Bool(0),
                Slot::Int(1),
                Slot::Float(0),
                Slot::Str(1),
            ]
        );
        let nine_ints: Vec<(String, ValueType)> =
            (0..9).map(|i| (format!("i{i}"), ValueType::Int)).collect();
        assert_eq!(
            slots_of(&nine_ints).unwrap()[7..],
            [Slot::Int(7), Slot::TailInt(0)]
        );
    }
}

#[cfg(test)]
mod wide_cuts {
    use struct_observation_codec::format2::{
        decode_event, parse, BatchEncoder, BatchHeader, Event, LogInput, Scope, Trailer,
    };
    use struct_observation_codec::{
        Binding, EncodingDefinition, FieldState, FieldValue, Value, ValueType,
    };

    use super::{
        event_columns, names_and_types, plan_events, record_day, write_events, write_events_except,
        BatchContext, Layout, Prefix, MAX_FIELDS, MAX_INSERT_DAYS,
    };

    fn definition(width: usize) -> EncodingDefinition {
        let kinds = ["int", "float", "bool", "string"];
        let fields: Vec<String> = (0..width)
            .map(|i| format!(r#"{{"name":"f{i}","type":"{}"}}"#, kinds[i % 4]))
            .collect();
        EncodingDefinition::from_json(
            format!(
                r#"{{"version":1,"kind":"event","definition_id":"def_{width}","output_id":"out_{width}",
                    "event_name":"observed","severity":"INFO","fields":[{}],"static":[]}}"#,
                fields.join(",")
            )
            .as_bytes(),
        )
        .unwrap()
    }

    /// 121-field and 1-field events over 101 days, cut under a byte cap that forces several
    /// inserts: every insert stays within the cap and 100 days, is as long as planned and names
    /// the tail columns, the positions come out once each in order, and a repair that leaves out
    /// every wide row keeps the tail header.
    #[test]
    fn wide_and_narrow_events_cut_by_bytes_and_days_keep_the_tail_header() {
        let wide = definition(MAX_FIELDS);
        let narrow = definition(1);
        assert_eq!(wide.fields().len(), 121);
        let binding = Binding {
            observation_id: "obs_wide",
            overlay_id: None,
            publication_revision: 1,
            code_function_name: None,
            code_file_path: None,
            code_line_number: None,
        };
        let day = super::SECONDS_PER_DAY * 1_000_000_000;
        let header = BatchHeader {
            stream_id: [1; 16],
            sequence: 1,
            seed: [2; 16],
            base_time_ns: day,
            resource: &[],
            resource_schema_url: "",
            scope: Scope::default(),
        };
        let mut encoder = BatchEncoder::new(&header).unwrap();
        let wide_slot = encoder.add_event_definition(&wide, &binding).unwrap();
        let narrow_slot = encoder.add_event_definition(&narrow, &binding).unwrap();
        let text = "x".repeat(200);
        let values: Vec<FieldValue<'_>> = wide
            .fields()
            .iter()
            .enumerate()
            .map(|(i, (_, kind))| match (i, kind) {
                (29, _) => FieldValue::Unusable(FieldState::Null),
                (_, ValueType::Int) => FieldValue::Value(Value::Int(i as i64)),
                (_, ValueType::Float) => FieldValue::Value(Value::Float(i as f64)),
                (_, ValueType::Bool) => FieldValue::Value(Value::Bool(i % 2 == 0)),
                (_, ValueType::String) => FieldValue::Value(Value::Str(&text)),
            })
            .collect();
        let one = [FieldValue::Value(Value::Int(7))];
        // Two events a day for 101 days: wide first, then narrow; the last 20 days narrow only.
        let mut is_wide = Vec::new();
        for n in 0..202u64 {
            let wide_event = n % 2 == 0 && n < 162;
            is_wide.push(wide_event);
            encoder
                .add_event(&Event {
                    slot: if wide_event { wide_slot } else { narrow_slot },
                    time_unix_nano: day * (1 + n / 2),
                    trace: None,
                    enclosing_span_id: None,
                    fields: if wide_event { &values } else { &one },
                })
                .unwrap();
        }
        let bytes = encoder.finish(&Trailer::default()).unwrap();
        let batch = parse(&bytes).unwrap();
        let events: Vec<_> = batch
            .records
            .iter()
            .map(|record| decode_event(&batch, record.body).unwrap())
            .collect();
        let inputs: Vec<LogInput<'_, '_>> = events
            .iter()
            .enumerate()
            .map(|(position, event)| LogInput {
                position,
                event,
                entry: &batch.entries[usize::from(!is_wide[position])],
                definition: if is_wide[position] { &wide } else { &narrow },
            })
            .collect();
        let context = BatchContext::new(Prefix::none(), &batch.header);
        let whole = plan_events(&context, &inputs, usize::MAX, usize::MAX);
        assert_eq!(whole.layout(), Layout::Tail);
        // Day 101 alone forces a second insert; the cap forces about seven more.
        assert_eq!(whole.insert_count(), 2);
        let cap = whole.insert_bytes(0) / 7;
        let plan = plan_events(&context, &inputs, cap, usize::MAX);
        assert!(plan.insert_count() >= 8, "{}", plan.insert_count());
        assert!(plan.too_large().is_empty() && plan.unstorable().is_empty());
        let header = names_and_types(&[], event_columns(Layout::Tail));
        let mut seen = Vec::new();
        for index in 0..plan.insert_count() {
            let body = write_events(&context, &inputs, &plan, index);
            assert_eq!(body.len(), plan.insert_bytes(index));
            assert!(body.len() <= cap, "{} > {cap}", body.len());
            assert!(body.starts_with(&header));
            let days: std::collections::BTreeSet<u64> = plan
                .insert_inputs(index)
                .map(|i| record_day(inputs[i].event.time_unix_nano))
                .collect();
            assert!(days.len() <= MAX_INSERT_DAYS);
            let (same, rows) = write_events_except(&context, &inputs, &plan, index, |_| false);
            assert_eq!(same, body);
            assert_eq!(rows, plan.insert_inputs(index).count());
            // A repair of the narrow rows alone: the wide ones are stored.
            let (repair, rows) =
                write_events_except(&context, &inputs, &plan, index, |p| is_wide[usize::from(p)]);
            let narrow_rows = plan.insert_inputs(index).filter(|i| !is_wide[*i]).count();
            assert_eq!(rows, narrow_rows);
            assert!(
                repair.starts_with(&header),
                "the repair keeps the tail header"
            );
            seen.extend(plan.insert_inputs(index).map(|i| inputs[i].position));
        }
        assert_eq!(seen, (0..202).collect::<Vec<_>>());
    }
}
