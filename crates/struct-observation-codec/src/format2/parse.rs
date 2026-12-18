//! Checks a format 2 batch without definitions: the header, the definition table, the trace
//! table and every record's frame. Record bodies are left to `record.rs`.

use super::{
    Liveness, RecordKind, MAGIC, MAX_HEADER_OTLP_BYTES, MAX_REASONS, MAX_REASON_BYTES,
    MAX_REFUSAL_BYTES, MAX_RESOURCE_ATTRIBUTES, MAX_SMALL_ATTRIBUTES,
};
use crate::decode::{any_len, delimited_len, message_len, value};
use crate::wire::Reader;
use crate::{
    Binding, DecodeError, Limit, Value, ValueType, MAX_ATTRIBUTES, MAX_BATCH_BYTES,
    MAX_DEFINITIONS, MAX_RECORDS, MAX_TRACES,
};

type Decoded<T> = Result<T, DecodeError>;

const ARRAY_TAG: u8 = 4;

pub(crate) fn value_type(byte: u8) -> Option<ValueType> {
    [
        ValueType::Int,
        ValueType::Float,
        ValueType::Bool,
        ValueType::String,
    ]
    .into_iter()
    .find(|candidate| *candidate as u8 == byte)
}

fn tag_type(byte: u8) -> Decoded<ValueType> {
    value_type(byte).ok_or(DecodeError::Malformed("unknown type tag"))
}

/// The bytes `reader` moved past since `start`.
fn since<'a>(start: Reader<'a>, reader: Reader<'a>) -> &'a [u8] {
    let rest = start.rest();
    rest.get(..rest.len().saturating_sub(reader.len()))
        .unwrap_or_default()
}

/// An attribute value as a batch carries it: a scalar, or an array whose elements are read on
/// demand from bytes already checked.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum AttributeView<'a> {
    Scalar(Value<'a>),
    Array(ArrayView<'a>),
}

/// A homogeneous array, checked when the batch was parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArrayView<'a> {
    element: ValueType,
    count: usize,
    bytes: &'a [u8],
}

impl<'a> ArrayView<'a> {
    pub fn element(&self) -> ValueType {
        self.element
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = Value<'a>> + 'a {
        let element = self.element;
        let mut reader = Reader::new(self.bytes);
        (0..self.count).map_while(move |_| value(&mut reader, element).ok())
    }
}

/// What the rebuilt resource and scope may still take. Each attribute name and each scalar or
/// array element is charged its rebuilt size as it is read, so a header whose rebuilt form passes
/// [`MAX_HEADER_OTLP_BYTES`] is refused within the first walk: at most a limit's worth of
/// elements is read, never the batch. The charges leave out the nested length prefixes, so they
/// never exceed the exact total that [`header_otlp_len`] checks afterwards.
struct Budget(usize);

impl Budget {
    /// No limit: attributes read again from bytes already checked, and link attributes.
    fn unlimited() -> Budget {
        Budget(usize::MAX)
    }

    fn charge(&mut self, bytes: usize) -> Decoded<()> {
        self.0 = self
            .0
            .checked_sub(bytes)
            .ok_or(DecodeError::LimitExceeded(Limit::HeaderBytes))?;
        Ok(())
    }
}

/// The rebuilt `AnyValue`, framed, that one scalar or array element takes.
fn rebuilt(value: Value<'_>) -> usize {
    message_len(any_len(value))
}

fn attribute_value<'a>(reader: &mut Reader<'a>, budget: &mut Budget) -> Decoded<AttributeView<'a>> {
    let tag = reader.u8()?;
    if tag != ARRAY_TAG {
        let scalar = value(reader, tag_type(tag)?)?;
        budget.charge(rebuilt(scalar))?;
        return Ok(AttributeView::Scalar(scalar));
    }
    let element = tag_type(reader.u8()?)?;
    let count = reader.count()?;
    // Every element takes at least one byte.
    if count > reader.len() {
        return Err(DecodeError::Malformed("truncated"));
    }
    let start = *reader;
    for _ in 0..count {
        budget.charge(rebuilt(value(reader, element)?))?;
    }
    Ok(AttributeView::Array(ArrayView {
        element,
        count,
        bytes: since(start, *reader),
    }))
}

/// A list of attributes, checked when the batch was parsed and read again on demand.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Attributes<'a> {
    count: usize,
    bytes: &'a [u8],
}

impl<'a> Attributes<'a> {
    /// The count and the checked bytes, for hashing what a writer reads.
    pub(crate) fn raw(&self) -> (usize, &'a [u8]) {
        (self.count, self.bytes)
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn iter(&self) -> impl Iterator<Item = (&'a str, AttributeView<'a>)> + 'a {
        let mut reader = Reader::new(self.bytes);
        (0..self.count).map_while(move |_| {
            let name = reader.string().ok()?;
            Some((
                name,
                attribute_value(&mut reader, &mut Budget::unlimited()).ok()?,
            ))
        })
    }
}

/// Read a count and that many attributes. `limit` bounds the count.
pub(crate) fn attributes<'a>(
    reader: &mut Reader<'a>,
    limit: Option<usize>,
) -> Decoded<Attributes<'a>> {
    bounded_attributes(reader, limit, &mut Budget::unlimited())
}

/// [`attributes`], refused with [`Limit::HeaderBytes`] as soon as `budget` runs out.
fn bounded_attributes<'a>(
    reader: &mut Reader<'a>,
    limit: Option<usize>,
    budget: &mut Budget,
) -> Decoded<Attributes<'a>> {
    let count = reader.count()?;
    if limit.is_some_and(|limit| count > limit) {
        return Err(DecodeError::Malformed("too many attributes"));
    }
    // Every attribute takes at least three bytes: name length, tag and value.
    if count > reader.len() {
        return Err(DecodeError::Malformed("truncated"));
    }
    let start = *reader;
    for _ in 0..count {
        budget.charge(delimited_len(reader.string()?.len()))?;
        attribute_value(reader, budget)?;
    }
    Ok(Attributes {
        count,
        bytes: since(start, *reader),
    })
}

/// The batch's instrumentation scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct ScopeView<'a> {
    pub name: &'a str,
    pub version: &'a str,
    pub schema_url: &'a str,
    pub attributes: Attributes<'a>,
}

/// One per-definition refusal counter, as carried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RefusalCounterView<'a> {
    pub encoding_id: [u8; 32],
    pub epoch: u64,
    pub reason: &'a str,
    pub count: u64,
}

/// What a batch says once, checked. The record header (format version to the scope block) is
/// what every record needs to be rebuilt; the liveness ages and refusal counts after it describe
/// the process, not any record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header<'a> {
    pub stream_id: [u8; 16],
    pub sequence: u64,
    pub seed: [u8; 16],
    pub base_time_ns: u64,
    pub resource: Attributes<'a>,
    pub resource_schema_url: &'a str,
    pub scope: ScopeView<'a>,
    pub liveness: Liveness,
    reason_count: usize,
    reasons: &'a [u8],
    counter_count: usize,
    counters: &'a [u8],
    record_header_len: usize,
    bytes: &'a [u8],
}

fn reason_name<'a>(reader: &mut Reader<'a>) -> Decoded<&'a str> {
    let name = reader.string()?;
    let valid = !name.is_empty()
        && name.len() <= MAX_REASON_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
    if !valid {
        return Err(DecodeError::Malformed(
            "a refusal reason is not a short snake_case name",
        ));
    }
    Ok(name)
}

/// The bytes one counter takes at least: ID, then three one-byte varints.
const MIN_COUNTER_BYTES: usize = 35;

/// The reason names of a checked header, by index.
fn reason_names(reasons: &[u8], count: usize) -> [&str; MAX_REASONS] {
    let mut names = [""; MAX_REASONS];
    let mut reader = Reader::new(reasons);
    for name in names.iter_mut().take(count) {
        match (reason_name(&mut reader), reader.varint()) {
            (Ok(read), Ok(_)) => *name = read,
            _ => break,
        }
    }
    names
}

impl<'a> Header<'a> {
    /// Every refusal reason the SDK names, with its total for the life of the process.
    pub fn refusal_reasons(&self) -> impl Iterator<Item = (&'a str, u64)> + 'a {
        let mut reader = Reader::new(self.reasons);
        (0..self.reason_count).map_while(move |_| {
            let name = reason_name(&mut reader).ok()?;
            Some((name, reader.varint().ok()?))
        })
    }

    pub fn refusal_reason_count(&self) -> usize {
        self.reason_count
    }

    /// The per-definition counters the batch carries.
    pub fn refusal_counters(&self) -> impl Iterator<Item = RefusalCounterView<'a>> + 'a {
        let names = reason_names(self.reasons, self.reason_count);
        let mut reader = Reader::new(self.counters);
        (0..self.counter_count).map_while(move |_| {
            let encoding_id = reader.array().ok()?;
            let epoch = reader.varint().ok()?;
            let reason = *names.get(reader.count().ok()?)?;
            let count = reader.varint().ok()?;
            Some(RefusalCounterView {
                encoding_id,
                epoch,
                reason,
                count,
            })
        })
    }

    pub fn refusal_counter_count(&self) -> usize {
        self.counter_count
    }

    /// The whole header exactly as sent, from the magic to the end of the refusal counts.
    /// [`parse_header`] reads it back alone.
    pub fn as_bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// The record header exactly as sent: the format version to the end of the scope block,
    /// without the liveness ages or refusal counts. A dead-lettered record keeps this, and
    /// [`parse_record_header`] reads it back alone, with no ages and no counts, so a replay can
    /// never forward a stale reading as fresh.
    pub fn record_header_bytes(&self) -> &'a [u8] {
        self.bytes.get(..self.record_header_len).unwrap_or_default()
    }
}

/// Whether `bytes` start with format 2's magic. Ingest answers a batch that does not with
/// `400 unsupported_format_version`, apart from every other framing failure.
pub fn is_format2(bytes: &[u8]) -> bool {
    bytes.get(..4) == Some(MAGIC.as_slice())
}

/// The rebuilt OTLP size of the resource and scope, which every request of a batch repeats.
fn header_otlp_len(resource: &Attributes<'_>, scope: &ScopeView<'_>) -> usize {
    super::logs::resource_len(resource).saturating_add(super::logs::scope_view_len(scope))
}

/// Read a header. With `trailer` false it ends after the scope block (a record header).
fn header<'a>(reader: &mut Reader<'a>, trailer: bool) -> Decoded<Header<'a>> {
    let start = *reader;
    if reader.array::<4>().ok().as_ref() != Some(MAGIC) {
        return Err(DecodeError::Malformed("not a SOC2 batch"));
    }
    let stream_id = reader.array()?;
    let sequence = reader.varint()?;
    let seed = reader.array()?;
    let base_time_ns = u64::from_le_bytes(reader.array()?);
    // The resource and scope attributes are charged their rebuilt size as they are read, so a
    // crafted header costs at most a limit's worth of reading (the schema URLs are outside the
    // limit and are not charged); the exact check follows.
    let mut budget = Budget(MAX_HEADER_OTLP_BYTES);
    let resource = bounded_attributes(reader, Some(MAX_RESOURCE_ATTRIBUTES), &mut budget)?;
    let resource_schema_url = reader.string()?;
    let scope = ScopeView {
        name: reader.string()?,
        version: reader.string()?,
        schema_url: reader.string()?,
        attributes: bounded_attributes(reader, Some(MAX_SMALL_ATTRIBUTES), &mut budget)?,
    };
    if header_otlp_len(&resource, &scope) > MAX_HEADER_OTLP_BYTES {
        return Err(DecodeError::LimitExceeded(Limit::HeaderBytes));
    }
    let record_header_len = since(start, *reader).len();
    let mut header = Header {
        stream_id,
        sequence,
        seed,
        base_time_ns,
        resource,
        resource_schema_url,
        scope,
        liveness: Liveness::default(),
        reason_count: 0,
        reasons: &[],
        counter_count: 0,
        counters: &[],
        record_header_len,
        bytes: since(start, *reader),
    };
    if !trailer {
        return Ok(header);
    }

    let flags = reader.u8()?;
    if flags > 3 {
        return Err(DecodeError::Malformed("unknown liveness flags"));
    }
    if flags & 1 != 0 {
        header.liveness.tick_age_ns = Some(reader.varint()?);
    }
    if flags & 2 != 0 {
        header.liveness.swap_age_ns = Some(reader.varint()?);
    }

    let refusals_start = *reader;
    let reason_count = reader.count()?;
    if reason_count > MAX_REASONS {
        return Err(DecodeError::Malformed("too many refusal reasons"));
    }
    let reasons_start = *reader;
    let mut seen = [""; MAX_REASONS];
    for index in 0..reason_count {
        let name = reason_name(reader)?;
        reader.varint()?;
        if seen.iter().take(index).any(|earlier| *earlier == name) {
            return Err(DecodeError::Malformed("a refusal reason is repeated"));
        }
        if let Some(slot) = seen.get_mut(index) {
            *slot = name;
        }
    }
    let reasons = since(reasons_start, *reader);
    let counter_count = reader.count()?;
    if counter_count > MAX_REFUSAL_BYTES / MIN_COUNTER_BYTES {
        return Err(DecodeError::LimitExceeded(Limit::RefusalBytes));
    }
    let counters_start = *reader;
    for _ in 0..counter_count {
        reader.array::<32>()?;
        reader.varint()?;
        if reader.count()? >= reason_count {
            return Err(DecodeError::Malformed("a refusal counter names no reason"));
        }
        reader.varint()?;
    }
    let counters = since(counters_start, *reader);
    if since(refusals_start, *reader).len() > MAX_REFUSAL_BYTES {
        return Err(DecodeError::LimitExceeded(Limit::RefusalBytes));
    }
    header.reason_count = reason_count;
    header.reasons = reasons;
    header.counter_count = counter_count;
    header.counters = counters;
    header.bytes = since(start, *reader);
    Ok(header)
}

fn whole<'a>(bytes: &'a [u8], trailer: bool) -> Decoded<Header<'a>> {
    if bytes.len() > MAX_BATCH_BYTES {
        return Err(DecodeError::LimitExceeded(Limit::BatchBytes));
    }
    let mut reader = Reader::new(bytes);
    let header = header(&mut reader, trailer)?;
    if !reader.is_empty() {
        return Err(DecodeError::Malformed("trailing bytes"));
    }
    Ok(header)
}

/// Read a whole header that is the entire input, as [`Header::as_bytes`] gives it.
pub fn parse_header(bytes: &[u8]) -> Decoded<Header<'_>> {
    whole(bytes, true)
}

/// Read a record header that is the entire input, as [`Header::record_header_bytes`] gives it.
/// It has no liveness ages and no refusal counts.
pub fn parse_record_header(bytes: &[u8]) -> Decoded<Header<'_>> {
    whole(bytes, false)
}

/// Read the header at the front of a batch, whatever follows it. A batch that [`parse`]
/// refuses still forwards its refusal counts and liveness when its header reads.
pub fn read_header(batch: &[u8]) -> Decoded<Header<'_>> {
    if batch.len() > MAX_BATCH_BYTES {
        return Err(DecodeError::LimitExceeded(Limit::BatchBytes));
    }
    header(&mut Reader::new(batch), true)
}

/// A definition-table entry, checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry<'a> {
    pub encoding_id: [u8; 32],
    pub kind: RecordKind,
    signature: &'a [u8],
    pub binding: Binding<'a>,
    bytes: &'a [u8],
}

impl<'a> Entry<'a> {
    /// The type of each value a record of this entry carries, in order.
    pub fn signature(&self) -> impl Iterator<Item = ValueType> + 'a {
        self.signature.iter().filter_map(|byte| value_type(*byte))
    }

    pub fn signature_len(&self) -> usize {
        self.signature.len()
    }

    /// The entry's bytes exactly as sent. [`Entry::parse`] reads them back alone.
    pub fn as_bytes(&self) -> &'a [u8] {
        self.bytes
    }

    /// Read an entry that is the whole input, as [`Entry::as_bytes`] gives it.
    pub fn parse(bytes: &'a [u8]) -> Decoded<Self> {
        let mut reader = Reader::new(bytes);
        let entry = entry(&mut reader)?;
        if !reader.is_empty() {
            return Err(DecodeError::Malformed("trailing bytes"));
        }
        Ok(entry)
    }
}

fn entry<'a>(reader: &mut Reader<'a>) -> Decoded<Entry<'a>> {
    let start = *reader;
    let encoding_id = reader.array()?;
    let kind =
        RecordKind::from_byte(reader.u8()?).ok_or(DecodeError::Malformed("unknown record kind"))?;
    let field_count = reader.count()?;
    if field_count > MAX_ATTRIBUTES {
        return Err(DecodeError::Malformed("a signature has too many fields"));
    }
    let signature = reader.take(field_count)?;
    if signature.iter().any(|byte| value_type(*byte).is_none()) {
        return Err(DecodeError::Malformed("unknown type tag"));
    }
    let observation_id = reader.string()?;
    let overlay_id = match reader.u8()? {
        0 => None,
        1 => Some(reader.string()?),
        _ => return Err(DecodeError::Malformed("unknown owner kind")),
    };
    let publication_revision = reader.varint()?;
    let code_present = reader.u8()?;
    if code_present > 7 {
        return Err(DecodeError::Malformed("unknown code flags"));
    }
    let code_function_name = if code_present & 1 == 0 {
        None
    } else {
        Some(reader.string()?)
    };
    let code_file_path = if code_present & 2 == 0 {
        None
    } else {
        Some(reader.string()?)
    };
    let code_line_number = if code_present & 4 == 0 {
        None
    } else {
        let line = reader.varint()?;
        if i64::try_from(line).is_err() {
            return Err(DecodeError::Malformed(
                "a line number is over the signed 64-bit range",
            ));
        }
        Some(line)
    };
    Ok(Entry {
        encoding_id,
        kind,
        signature,
        binding: Binding {
            observation_id,
            overlay_id,
            publication_revision,
            code_function_name,
            code_file_path,
            code_line_number,
        },
        bytes: since(start, *reader),
    })
}

/// One record's frame: its kind, its position in the batch and its body as sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordFrame<'a> {
    pub kind: RecordKind,
    pub position: usize,
    pub body: &'a [u8],
}

/// A batch whose header, tables and record frames are checked. Holds at most 256 entries and
/// 4,096 frames that borrow from the input, and nothing else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch<'a> {
    pub header: Header<'a>,
    pub entries: Vec<Entry<'a>>,
    pub traces: &'a [[u8; 16]],
    pub records: Vec<RecordFrame<'a>>,
}

/// The least bytes one definition-table entry takes.
const MIN_ENTRY_BYTES: usize = 38;
/// The least bytes one record frame takes: its kind and a zero length.
const MIN_FRAME_BYTES: usize = 2;

/// The most [`parse`] allocates for an input of `len` bytes: its entry and frame lists, each as
/// long as the format's limit and the input allow. Each list is sized for the entries or frames
/// the bytes left can hold and never grows past that, so this holds for any input, whether it
/// parses or not. A batch of 4,096 empty records frames 8 KiB into 128 KiB of frames.
pub fn parse_heap_bytes(len: usize) -> usize {
    let entries = MAX_DEFINITIONS.min(len / MIN_ENTRY_BYTES);
    let frames = MAX_RECORDS.min(len / MIN_FRAME_BYTES);
    entries
        .saturating_mul(std::mem::size_of::<Entry<'_>>())
        .saturating_add(frames.saturating_mul(std::mem::size_of::<RecordFrame<'_>>()))
}

/// Check a batch without definitions: format version, the header, the definition table, the
/// trace table and every record's frame, against the format's limits. Record bodies are not
/// read, so a bad value refuses one record later, not the batch.
///
/// Never panics, and allocates only the entry and frame lists, each checked against its limit
/// before it grows.
pub fn parse(bytes: &[u8]) -> Decoded<Batch<'_>> {
    if bytes.len() > MAX_BATCH_BYTES {
        return Err(DecodeError::LimitExceeded(Limit::BatchBytes));
    }
    let mut reader = Reader::new(bytes);
    let header = header(&mut reader, true)?;

    let entry_count = reader.count()?;
    if entry_count > MAX_DEFINITIONS {
        return Err(DecodeError::LimitExceeded(Limit::Definitions));
    }
    // The declared count never sizes more than the input can hold.
    let mut entries = Vec::with_capacity(entry_count.min(reader.len() / MIN_ENTRY_BYTES));
    for _ in 0..entry_count {
        entries.push(entry(&mut reader)?);
    }

    let trace_count = reader.count()?;
    if trace_count > MAX_TRACES {
        return Err(DecodeError::LimitExceeded(Limit::Traces));
    }
    let (traces, _) = reader
        .take(trace_count.saturating_mul(16))?
        .as_chunks::<16>();
    if traces.contains(&[0; 16]) {
        return Err(DecodeError::Malformed("a trace ID is all zero"));
    }

    let record_count = reader.count()?;
    if record_count > MAX_RECORDS {
        return Err(DecodeError::LimitExceeded(Limit::Records));
    }
    if record_count == 0 {
        return Err(DecodeError::Malformed("a batch needs at least one record"));
    }
    let mut records = Vec::with_capacity(record_count.min(reader.len() / MIN_FRAME_BYTES));
    for position in 0..record_count {
        let kind = RecordKind::from_byte(reader.u8()?)
            .ok_or(DecodeError::Malformed("unknown record kind"))?;
        let len = reader.count()?;
        let body = reader.take(len)?;
        records.push(RecordFrame {
            kind,
            position,
            body,
        });
    }
    if !reader.is_empty() {
        return Err(DecodeError::Malformed("trailing bytes"));
    }
    Ok(Batch {
        header,
        entries,
        traces,
        records,
    })
}

impl<'a> super::RecordContext<'a> for Batch<'a> {
    fn base_time_ns(&self) -> u64 {
        self.header.base_time_ns
    }

    fn entry(&self, slot: u64) -> Option<&Entry<'a>> {
        self.entries.get(usize::try_from(slot).ok()?)
    }

    fn trace(&self, index: u64) -> Option<[u8; 16]> {
        self.traces.get(usize::try_from(index).ok()?).copied()
    }
}
