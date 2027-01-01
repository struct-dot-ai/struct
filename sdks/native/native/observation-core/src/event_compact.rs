//! Compact Observation events: the plan prepared once per eligible binding, the small owned
//! record a capture writes, and the batch the queue builds off the caller's thread.
//!
//! The server owns each encoding definition and sends it beside the definition artifact. A
//! binding is eligible only when the record Struct's event output has always sent (the OTLP log
//! record the consumer rebuilds) is exactly what the definition describes, with no export-side
//! transformation. Any other binding prepares no plan and does not register; an event a plan
//! cannot carry is not captured (refused and counted).
#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use serde_json::Value as Json;
use struct_capture_core::{SafeValue, ValueIssue};
use struct_observation_codec::format2::{
    Attribute, AttributeValue, BatchEncoder, BatchHeader, Completion, Contribution,
    EntryDefinition, Event, Link, RecordKind, Scope, Span, StatusCode, Trailer,
};
use struct_observation_codec::{
    Binding, EncodeError, EncodingDefinition, FieldState, FieldValue, Limit, TraceContext, Value,
    ValueType, MAX_DEFINITION_BYTES, MAX_FIELD_STATES_BYTES, MAX_STRING_CHARS,
};

use crate::span_encoding::SpanEncoding;
use crate::span_record::SpanView;

/// The instrumentation scope every compact record carries: the scope Struct's events have always
/// had, so their rows keep their shape.
const SCOPE_NAME: &str = "struct.capture";

/// The attributes the consumer writes on every record, which a redaction pattern can match: the
/// OTLP form writes `[REDACTED]` in their place, which the consumer cannot rebuild.
const METADATA_KEYS: [&str; 4] = [
    "struct.capture.metadata_version",
    "struct.capture.refs",
    "struct.capture.field_states",
    "log.record.uid",
];

/// How many refusal reasons a compact queue counts (`CAUSES` in `struct-delivery-core`'s
/// `event_queue.rs`, which asserts it): each plan keeps one counter per reason.
pub const REFUSAL_REASONS: usize = 23;

/// The epoch of the next per-definition counter set: process-local, incremented whenever one is
/// created. A definition that returns after its counters were dropped (an Observation stopped and
/// started again keeps its encoding ID) gets a new epoch, and a reader sums across epochs.
static NEXT_EPOCH: AtomicU64 = AtomicU64::new(0);

/// One definition's refusals in one compact queue, by reason: cumulative since the counter was
/// created, which is when the first plan of the definition registered (or registered again
/// after its counter was dropped). Every plan of the definition shares it. A capture adds with
/// one relaxed atomic add, beside the queue's reason total; the batcher reads them.
pub struct DefinitionRefusals {
    pub epoch: u64,
    counts: [AtomicU64; REFUSAL_REASONS],
}

impl Default for DefinitionRefusals {
    fn default() -> Self {
        Self::new()
    }
}

impl DefinitionRefusals {
    pub fn new() -> Self {
        Self {
            epoch: NEXT_EPOCH.fetch_add(1, Ordering::Relaxed).saturating_add(1),
            counts: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    pub fn add(&self, reason: usize, count: u64) {
        if let Some(counter) = self.counts.get(reason) {
            counter.fetch_add(count, Ordering::Relaxed);
        }
    }

    pub fn snapshot(&self) -> [u64; REFUSAL_REASONS] {
        std::array::from_fn(|reason| {
            self.counts
                .get(reason)
                .map_or(0, |counter| counter.load(Ordering::Relaxed))
        })
    }
}

/// The canonical JSON of all the distinct encoding definitions one batch may name. Ingest holds
/// every definition a batch names while it decodes, and refuses for good (`413`) a batch whose
/// distinct definitions pass this: `MAX_BATCH_DEFINITION_BYTES` in
/// `crates/struct-ingest/src/observations.rs`. Keep the two equal. A batch that would pass it ends
/// before the record that names the next definition, like any full batch.
pub const MAX_BATCH_DEFINITION_BYTES: usize = 1024 * 1024;

// One definition always fits a batch of its own, so a batch's first record is never refused
// for its definition's size.
const _: () = assert!(MAX_DEFINITION_BYTES <= MAX_BATCH_DEFINITION_BYTES);

/// OpenTelemetry's default attribute count limit, which is also the SDK's. A binding under any
/// other limit prepares no plan.
const DEFAULT_ATTRIBUTE_COUNT_LIMIT: usize = 128;

/// The attributes the decoder adds to every record: metadata version, refs, field states and
/// the event ID. They count against the attribute limit, as they always have.
const DECODER_ATTRIBUTES: usize = 4;

/// Longer overlay IDs than the server issues are refused before a record is queued, so a
/// definition-table entry always fits.
const MAX_OVERLAY_ID_BYTES: usize = 256;

enum Scalar {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(Box<str>),
}

impl Scalar {
    fn from_json(value: &Json) -> Option<Self> {
        Some(match value {
            Json::Bool(v) => Self::Bool(*v),
            Json::String(v) => Self::Str(v.as_str().into()),
            Json::Number(v) => {
                if let Some(i) = v.as_i64() {
                    Self::Int(i)
                } else if v.is_u64() {
                    return None;
                } else {
                    Self::Float(v.as_f64().filter(|v| v.is_finite())?)
                }
            }
            _ => return None,
        })
    }

    fn value(&self) -> Value<'_> {
        match self {
            Self::Int(v) => Value::Int(*v),
            Self::Float(v) => Value::Float(*v),
            Self::Bool(v) => Value::Bool(*v),
            Self::Str(v) => Value::Str(v),
        }
    }
}

impl Scalar {
    fn kind(&self) -> ValueType {
        match self {
            Self::Int(_) => ValueType::Int,
            Self::Float(_) => ValueType::Float,
            Self::Bool(_) => ValueType::Bool,
            Self::Str(_) => ValueType::String,
        }
    }
}

/// A resource attribute's value: a scalar, or an array whose elements share one type, as
/// OpenTelemetry's attribute arrays do (`process.command_args`).
enum ResourceValue {
    Scalar(Scalar),
    Array(ValueType, Vec<Scalar>),
}

impl ResourceValue {
    fn from_json(value: &Json) -> Option<Self> {
        let Json::Array(items) = value else {
            return Scalar::from_json(value).map(Self::Scalar);
        };
        let items: Vec<Scalar> = items.iter().map(Scalar::from_json).collect::<Option<_>>()?;
        // An empty array has no element type of its own; OpenTelemetry writes it as strings.
        let element = items.first().map_or(ValueType::String, Scalar::kind);
        items
            .iter()
            .all(|item| item.kind() == element)
            .then_some(Self::Array(element, items))
    }
}

/// The process resource as a batch carries it. Present only when every attribute is a scalar
/// or a one-type array the format can hold; anything else leaves the process with no event
/// owner.
pub struct CompactResource {
    attributes: Vec<(String, ResourceValue)>,
    schema_url: String,
    /// The bytes an empty batch with this resource takes, as the codec encodes it (its header).
    header_bytes: usize,
}

impl CompactResource {
    pub fn prepare(attributes: &[(String, Json)], schema_url: &str) -> Option<Self> {
        let resource = Self {
            attributes: attributes
                .iter()
                .map(|(key, value)| Some((key.clone(), ResourceValue::from_json(value)?)))
                .collect::<Option<_>>()?,
            schema_url: schema_url.into(),
            header_bytes: 0,
        };
        // Proves the header alone is encodable: no over-length string, and room left for records.
        let empty = resource.encoder([0; 16], u64::MAX, [0; 16], 0)?;
        Some(Self {
            header_bytes: empty.len(),
            ..resource
        })
    }

    /// The bytes an empty batch with this resource takes: its header, as the codec writes it.
    pub fn header_bytes(&self) -> usize {
        self.header_bytes
    }

    pub fn encoder(
        &self,
        stream_id: [u8; 16],
        sequence: u64,
        seed: [u8; 16],
        base_time_ns: u64,
    ) -> Option<BatchEncoder> {
        let arrays: Vec<Vec<Value<'_>>> = self
            .attributes
            .iter()
            .map(|(_, value)| match value {
                ResourceValue::Array(_, items) => items.iter().map(Scalar::value).collect(),
                ResourceValue::Scalar(_) => Vec::new(),
            })
            .collect();
        let resource: Vec<Attribute<'_>> = self
            .attributes
            .iter()
            .zip(&arrays)
            .map(|((key, value), values)| {
                let value = match value {
                    ResourceValue::Scalar(scalar) => AttributeValue::Scalar(scalar.value()),
                    ResourceValue::Array(element, _) => AttributeValue::Array {
                        element: *element,
                        values,
                    },
                };
                (key.as_str(), value)
            })
            .collect();
        BatchEncoder::new(&BatchHeader {
            stream_id,
            sequence,
            seed,
            base_time_ns,
            resource: &resource,
            resource_schema_url: &self.schema_url,
            scope: Scope {
                name: SCOPE_NAME,
                ..Scope::default()
            },
        })
        .ok()
    }
}

/// The room one owner's compact plans share: the bytes of the encodings they were prepared
/// from. A plan holds its share from the moment it is admitted until the plan itself is freed,
/// which is when its binding is gone *and* no queued record names it any more. Unregistering a
/// binding therefore gives nothing back while its records wait for delivery, so replaced
/// definitions behind a slow receiver stay inside the bound instead of beside it.
///
/// A plan is charged once however many records share it. Nothing here is on a capture's path:
/// the charge is taken at registration and returned by the plan's destructor.
pub struct EncodingAllowance {
    max: usize,
    held: AtomicUsize,
}

impl EncodingAllowance {
    pub fn new(max: usize) -> Arc<Self> {
        Arc::new(Self {
            max,
            held: AtomicUsize::new(0),
        })
    }

    /// The encoding bytes of every plan still alive, registered or only queued behind.
    pub fn held(&self) -> usize {
        self.held.load(Ordering::Acquire)
    }

    /// The plan with its share reserved, or `None` when the room is taken: the binding then
    /// does not register, as with any encoding that prepares no plan.
    /// Whether a plan charged `bytes` would fit now.
    pub fn has_room(&self, bytes: usize) -> bool {
        self.held()
            .checked_add(bytes)
            .is_some_and(|next| next <= self.max)
    }

    pub fn admit(
        self: &Arc<Self>,
        mut plan: CompactPlan,
        bytes: usize,
    ) -> Option<Arc<CompactPlan>> {
        self.held
            .try_update(Ordering::AcqRel, Ordering::Acquire, |held| {
                held.checked_add(bytes).filter(|next| *next <= self.max)
            })
            .ok()?;
        plan.charge = Some(EncodingCharge {
            allowance: self.clone(),
            bytes,
        });
        Some(Arc::new(plan))
    }
}

/// One plan's share of an [`EncodingAllowance`]. Its destructor is one atomic subtraction: no
/// lock, no Python, so it may run wherever the last reference to a plan is dropped.
struct EncodingCharge {
    allowance: Arc<EncodingAllowance>,
    bytes: usize,
}

impl Drop for EncodingCharge {
    fn drop(&mut self) {
        self.allowance.held.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

/// What registration knows about one binding: its layout, and the server's encoding for the
/// same definition.
pub struct PlanSource<'a> {
    pub observation: &'a str,
    pub definition_id: &'a str,
    pub output: &'a str,
    pub prefix: &'a str,
    pub name: &'a str,
    pub severity: &'a str,
    pub attributes: &'a [(String, Json)],
    pub code: &'a [(String, Json)],
    /// Whether an attribute key is redacted. A redacted field is sent with the `redacted` state
    /// and no value. A redacted static (which the OTLP form leaves out), code key or Struct key
    /// (which it writes as `[REDACTED]`) prepares no plan.
    pub redacted: &'a dyn Fn(&str) -> bool,
    pub count_limit: usize,
    pub length_limit: usize,
    pub encoding_id: &'a str,
    pub encoding: &'a [u8],
}

/// The encoding a plan's records name: an event output's, or a span output's (whose
/// contributions a span record carries).
pub enum PlanDefinition {
    Event(Arc<EncodingDefinition>),
    Span(Arc<SpanEncoding>),
}

impl PlanDefinition {
    pub fn encoding_id(&self) -> [u8; 32] {
        match self {
            Self::Event(definition) => definition.encoding_id(),
            Self::Span(encoding) => encoding.encoding_id(),
        }
    }

    /// The canonical JSON the encoding ID hashes: what ingest counts against a batch's bound.
    pub fn canonical_bytes(&self) -> &[u8] {
        match self {
            Self::Event(definition) => definition.canonical_bytes(),
            Self::Span(encoding) => encoding.canonical_bytes(),
        }
    }

    pub fn definition_id(&self) -> &str {
        match self {
            Self::Event(definition) => definition.definition_id(),
            Self::Span(encoding) => encoding.definition_id(),
        }
    }

    /// The event output's definition. Event capture and event records take only this: a span
    /// plan never reaches them.
    fn event(&self) -> Option<&EncodingDefinition> {
        match self {
            Self::Event(definition) => Some(definition),
            Self::Span(_) => None,
        }
    }

    fn span(&self) -> Option<&SpanEncoding> {
        match self {
            Self::Span(encoding) => Some(encoding),
            Self::Event(_) => None,
        }
    }
}

/// Prepared once at installation. Identifies one definition-table entry apart from the two
/// facts that can differ per call: the publication revision and the owning overlay.
pub struct CompactPlan {
    definition: PlanDefinition,
    observation: String,
    function: Option<String>,
    file: Option<String>,
    line: Option<u64>,
    /// The captured field each of the definition's fields reads, in the definition's order.
    sources: Vec<String>,
    /// Which of the definition's fields are redacted: sent with the `redacted` state, never read.
    redacted: Vec<bool>,
    /// The overlay this binding was first captured under, kept so a call clones a pointer.
    overlay: OnceLock<Arc<str>>,
    /// What each field adds to `struct.capture.field_states` when it has no value, apart from
    /// its reason: its name as a JSON string, the colon, the reason's quotes and a comma.
    state_entry_bytes: Vec<usize>,
    /// Whether that attribute stays within its bound even with every field absent. Nearly
    /// always true, and then a capture never measures it.
    states_always_fit: bool,
    /// This plan's share of the owner's encoding allowance, returned when the plan is freed.
    /// Only its destructor reads it.
    charge: Option<EncodingCharge>,
    /// The compact ring's write position when this plan's binding was dropped; `u64::MAX`
    /// while it is live. Every record naming the plan lies below it.
    retired_at: AtomicU64,
    /// Its definition's refusal counters in the queue it registered with, set at registration:
    /// what a refusal of one of its records adds to.
    pub counters: OnceLock<Arc<DefinitionRefusals>>,
}

/// The largest `struct.capture.field_states` or `struct.capture.refs` text a compact record may
/// decode to. They are string attributes like any other, so the OTLP form cuts them at the
/// attribute length limit (4,096 characters, the only limit a plan is prepared under) and
/// leaves `field_states` out past the codec's own 16 KiB bound. The format can express neither,
/// so a record that would need either is not captured (refused and counted). Counted in bytes,
/// which is never fewer than characters.
const MAX_METADATA_BYTES: usize = if MAX_STRING_CHARS < MAX_FIELD_STATES_BYTES {
    MAX_STRING_CHARS
} else {
    MAX_FIELD_STATES_BYTES
};

/// What `struct.capture.refs` holds besides the three IDs it is prepared with: its fixed JSON,
/// a 20-digit revision and the longest overlay ID a capture admits with every byte escaped.
const REFS_OVERHEAD_BYTES: usize = 200 + 6 * MAX_OVERLAY_ID_BYTES;

/// The longest reason a field can report: `limit_exceeded`.
const LONGEST_REASON_BYTES: usize = 14;

/// The bytes of `text` as a JSON string, as the codec and the OTLP form both write it: quotes,
/// two-character escapes for the seven short ones, `\u00xx` for other control characters, and
/// everything else as its UTF-8.
fn json_string_bytes(text: &str) -> usize {
    text.chars()
        .map(|character| match character {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            control if control < ' ' => 6,
            other => other.len_utf8(),
        })
        .fold(2usize, usize::saturating_add)
}

/// The size of the field-states JSON whose entries add up to `entries` bytes: the braces, and
/// one comma fewer than there are entries.
fn states_json_bytes(entries: usize) -> usize {
    entries.saturating_add(1)
}

/// A binding's code location as the format carries it: only the function, file and line keys,
/// unredacted, strings within the attribute bound. `None` for anything else.
type CodeLocation = (Option<String>, Option<String>, Option<u64>);

fn code_location(code: &[(String, Json)], redacted: &dyn Fn(&str) -> bool) -> Option<CodeLocation> {
    let (mut function, mut file, mut line) = (None, None, None);
    for (key, value) in code {
        if redacted(key)
            || value
                .as_str()
                .is_some_and(|text| text.len() > MAX_STRING_CHARS)
        {
            return None;
        }
        match key.as_str() {
            "code.function.name" => function = Some(value.as_str()?.to_owned()),
            "code.file.path" => file = Some(value.as_str()?.to_owned()),
            "code.line.number" => line = Some(value.as_u64()?),
            _ => return None,
        }
    }
    Some((function, file, line))
}

fn literal_matches(operand: &Json, expected: Value<'_>) -> bool {
    match (operand, expected) {
        (Json::Bool(a), Value::Bool(b)) => *a == b,
        (Json::String(a), Value::Str(b)) => a == b,
        (Json::Number(a), Value::Int(b)) => a.as_i64() == Some(b),
        (Json::Number(a), Value::Float(b)) => a.is_f64() && a.as_f64() == Some(b),
        _ => false,
    }
}

impl CompactPlan {
    /// The plan's encoding ID and the canonical bytes a batch counts against its 1 MiB of
    /// distinct definitions (`MAX_BATCH_DEFINITION_BYTES`).
    pub fn definition_size(&self) -> ([u8; 32], usize) {
        (
            self.definition.encoding_id(),
            self.definition.canonical_bytes().len(),
        )
    }

    /// At least the bytes a batch's entry for this plan takes under `overlay`, as the codec's
    /// `write_entry` writes it: the encoding ID, kind, signature, Observation, overlay, revision,
    /// code location flags, function and file, and line, each string with its length prefix.
    pub fn entry_bytes(&self, overlay: Option<&str>) -> usize {
        // A varint length prefix, at most this wide for a string within the codec's bound.
        const PREFIX: usize = 5;
        // The encoding ID (32), the kind (1), and the signature: its length and one byte a field.
        const HEAD: usize = 35 + struct_observation_codec::MAX_ATTRIBUTES;
        let text = |text: &str| PREFIX.saturating_add(text.len());
        [
            HEAD,
            text(&self.observation),
            overlay.map_or(1, |id| text(id).saturating_add(1)),
            // The revision's varint and the flags byte.
            11,
            self.function.as_deref().map_or(0, text),
            self.file.as_deref().map_or(0, text),
            // The line's varint.
            10,
        ]
        .into_iter()
        .fold(0usize, usize::saturating_add)
    }
}

impl CompactPlan {
    /// `None` means this binding has no plan, so it does not register. Nothing here is an
    /// error: a missing, stale or foreign encoding is simply not used.
    pub fn prepare(source: &PlanSource<'_>, resource: &CompactResource) -> Option<Self> {
        if source.length_limit != MAX_STRING_CHARS
            || source.count_limit != DEFAULT_ATTRIBUTE_COUNT_LIMIT
        {
            return None;
        }
        let definition = EncodingDefinition::from_json(source.encoding).ok()?;
        if definition.encoding_id_hex() != source.encoding_id
            || definition.definition_id() != source.definition_id
            || definition.output_id() != source.output
            || definition.event_name() != source.name
            || definition.severity().text() != source.severity
        {
            return None;
        }
        let attribute = |name: &str| {
            let mut found = source.attributes.iter().filter(|(key, _)| key == name);
            let operand = found.next().map(|(_, operand)| operand);
            // A repeated key would make "the attribute" ambiguous.
            found.next().is_none().then_some(operand).flatten()
        };
        let mut sources = Vec::with_capacity(definition.fields().len());
        let mut redacted = Vec::with_capacity(definition.fields().len());
        for (name, _) in definition.fields() {
            let operand = attribute(name)?.as_object()?;
            let field = operand.get("field")?.as_str()?;
            if operand.len() != 1 {
                return None;
            }
            sources.push(format!("{}{field}", source.prefix));
            redacted.push((source.redacted)(name));
        }
        // Struct's own attributes a pattern matches: the OTLP form writes `[REDACTED]` there,
        // which the consumer cannot rebuild.
        if METADATA_KEYS.iter().any(|key| (source.redacted)(key)) {
            return None;
        }
        let mut statics = 0usize;
        for (name, expected) in definition.static_attributes() {
            let operand = attribute(name)?;
            // The OTLP form cuts any value over the length limit in bytes and marks it truncated;
            // a static travels whole in the definition, so a longer one prepares no plan.
            if (source.redacted)(name)
                || operand
                    .as_str()
                    .is_some_and(|text| text.len() > MAX_STRING_CHARS)
                || !literal_matches(operand, expected)
            {
                return None;
            }
            statics = statics.saturating_add(1);
        }
        // Every emitted attribute is a field or a static of the definition, and nothing else.
        if source.attributes.len() != sources.len().saturating_add(statics) {
            return None;
        }
        let (function, file, line) = code_location(source.code, source.redacted)?;
        let emitted = source
            .attributes
            .len()
            .saturating_add(source.code.len())
            .saturating_add(DECODER_ATTRIBUTES);
        if emitted > source.count_limit {
            return None;
        }
        // The refs of any record of this plan stay within what the OTLP form emits whole.
        let refs = [
            definition.definition_id(),
            definition.output_id(),
            source.observation,
        ]
        .into_iter()
        .map(json_string_bytes)
        .fold(REFS_OVERHEAD_BYTES, usize::saturating_add);
        if refs > MAX_METADATA_BYTES {
            return None;
        }
        let state_entry_bytes: Vec<usize> = definition
            .fields()
            .iter()
            .map(|(name, _)| json_string_bytes(name).saturating_add(4))
            .collect();
        let worst = state_entry_bytes
            .iter()
            .map(|entry| entry.saturating_add(LONGEST_REASON_BYTES))
            .fold(0usize, usize::saturating_add);
        let plan = Self {
            definition: PlanDefinition::Event(Arc::new(definition)),
            observation: source.observation.into(),
            function,
            file,
            line,
            sources,
            redacted,
            overlay: OnceLock::new(),
            states_always_fit: states_json_bytes(worst) <= MAX_METADATA_BYTES,
            state_entry_bytes,
            charge: None,
            retired_at: AtomicU64::new(u64::MAX),
            counters: OnceLock::new(),
        };
        plan.fits_alone(resource).then_some(plan)
    }

    /// A plan for one of the codec's built-in definitions (the health records): no Observation,
    /// overlay or code location, so its entry carries the codec's empty binding. `None` if its
    /// largest record would not fit a batch of its own.
    pub fn builtin(definition: &EncodingDefinition, resource: &CompactResource) -> Option<Self> {
        let fields = definition.fields().len();
        let plan = Self {
            definition: PlanDefinition::Event(Arc::new(definition.clone())),
            observation: String::new(),
            function: None,
            file: None,
            line: None,
            sources: Vec::new(),
            redacted: vec![false; fields],
            overlay: OnceLock::new(),
            state_entry_bytes: Vec::new(),
            states_always_fit: true,
            charge: None,
            retired_at: AtomicU64::new(u64::MAX),
            counters: OnceLock::new(),
        };
        plan.fits_alone(resource).then_some(plan)
    }

    /// A plan for one span output (a `span` or `span_update`): a span record's contribution of
    /// this output names its slot, carrying its own revision and overlay, so the entry is per
    /// output and per binding provenance as an event's is. It has no field sources: the span
    /// table encodes a contribution's values when it captures them. The code location is read
    /// as [`CompactPlan::prepare`] reads it. `None` for a code location the format cannot carry,
    /// or an encoding whose entry could never fit a batch of its own.
    pub fn span(
        encoding: Arc<SpanEncoding>,
        observation: &str,
        code: &[(String, Json)],
        redacted: &dyn Fn(&str) -> bool,
    ) -> Option<Self> {
        if encoding.canonical_bytes().len() > MAX_DEFINITION_BYTES {
            return None;
        }
        // A redacted code key has no state to carry it: the output is refused, as an event's is.
        let (function, file, line) = code_location(code, redacted)?;
        let plan = Self {
            definition: PlanDefinition::Span(encoding),
            observation: observation.into(),
            function,
            file,
            line,
            sources: Vec::new(),
            redacted: Vec::new(),
            overlay: OnceLock::new(),
            state_entry_bytes: Vec::new(),
            states_always_fit: true,
            charge: None,
            retired_at: AtomicU64::new(u64::MAX),
            counters: OnceLock::new(),
        };
        plan.span_entry_fits_alone().then_some(plan)
    }

    /// Whether a span plan's entry, with the longest overlay a contribution carries, fits a
    /// batch: so a span record is never refused for its entries' bindings alone.
    fn span_entry_fits_alone(&self) -> bool {
        let Some(encoding) = self.definition.span() else {
            return false;
        };
        let overlay = "o".repeat(MAX_OVERLAY_ID_BYTES);
        let resource = CompactResource {
            attributes: Vec::new(),
            schema_url: String::new(),
            header_bytes: 0,
        };
        let Some(mut batch) = resource.encoder([0xff; 16], u64::MAX, [0xff; 16], 0) else {
            return false;
        };
        batch
            .add_entry(
                &EntryDefinition {
                    encoding_id: encoding.encoding_id(),
                    kind: RecordKind::Span,
                    signature: &encoding.signature(),
                },
                &self.binding(Some(&overlay), u64::MAX),
            )
            .is_ok()
    }

    /// A record of this built-in plan from its values, in the definition's field order, stamped
    /// now, with no trace context. `None` when a value is not its field's type, a string is over
    /// `MAX_STRING_CHARS` bytes, or the count differs.
    pub fn builtin_record(self: &Arc<Self>, values: &[BuiltinValue<'_>]) -> Option<CompactRecord> {
        let kinds = self.definition.event()?.fields();
        if values.len() != kinds.len() {
            return None;
        }
        let fields: Vec<Field> = kinds
            .iter()
            .zip(values)
            .map(|((_, kind), value)| match (kind, value) {
                (ValueType::Int, BuiltinValue::Int(number)) => Some(Field::Int(*number)),
                (ValueType::String, BuiltinValue::Str(text)) if text.len() <= MAX_STRING_CHARS => {
                    Some(Field::Str((*text).into()))
                }
                _ => None,
            })
            .collect::<Option<_>>()?;
        let time_ns = crate::wall_clock::unix_now_ns()?;
        Some(CompactRecord {
            #[cfg(any(test, feature = "test-support"))]
            plan: self.clone(),
            overlay: None,
            revision: 0,
            time_ns,
            trace: None,
            enclosing: None,
            fields: fields.into_boxed_slice(),
        })
    }

    /// Whether the largest record this plan can capture fits a batch of its own. With that
    /// proved here, a batch's first record is never refused later, off the caller's thread,
    /// after the capture that wrote it has returned.
    fn fits_alone(&self, resource: &CompactResource) -> bool {
        let Some(definition) = self.definition.event() else {
            return false;
        };
        let overlay = "o".repeat(MAX_OVERLAY_ID_BYTES);
        // Capture admits a string of at most `MAX_STRING_CHARS` bytes, checked again per record.
        let longest = "x".repeat(MAX_STRING_CHARS);
        let trace = TraceContext {
            trace_id: [0xff; 16],
            span_id: [0xff; 8],
            flags: 0xff,
        };
        let largest: Vec<FieldValue<'_>> = definition
            .fields()
            .iter()
            .map(|(_, kind)| {
                FieldValue::Value(match kind {
                    ValueType::Int => Value::Int(i64::MIN),
                    ValueType::Float => Value::Float(f64::MIN),
                    ValueType::Bool => Value::Bool(true),
                    ValueType::String => Value::Str(&longest),
                })
            })
            .collect();
        let Some(mut batch) = resource.encoder([0xff; 16], u64::MAX, [0xff; 16], 0) else {
            return false;
        };
        // A field with no value takes one byte on the wire, less than any value, so the largest
        // values cover every mix of values and absences. The codec keeps room for the largest
        // trailer in every batch, so a record that fits here always fits a batch of its own.
        batch
            .add_event_definition(definition, &self.binding(Some(&overlay), u64::MAX))
            .and_then(|slot| {
                batch.add_event(&Event {
                    slot,
                    time_unix_nano: i64::MAX as u64,
                    trace: Some(trace),
                    enclosing_span_id: Some([0xff; 8]),
                    fields: &largest,
                })
            })
            .is_ok()
    }

    /// The encoding ID its records name: its per-definition counters' key.
    pub fn encoding_id(&self) -> [u8; 32] {
        self.definition.encoding_id()
    }

    /// Its binding is gone; no record written from now on names this plan.
    pub fn retire_at(&self, written: u64) {
        self.retired_at.store(written, Ordering::Release);
    }

    /// Its binding is gone: no record may name it any more.
    pub fn is_retired(&self) -> bool {
        self.retired_at.load(Ordering::Acquire) != u64::MAX
    }

    /// Retired, and every record naming it has left the ring.
    pub fn retired_by(&self, read: u64) -> bool {
        read >= self.retired_at.load(Ordering::Acquire)
    }

    fn binding<'a>(&'a self, overlay: Option<&'a str>, revision: u64) -> Binding<'a> {
        Binding {
            observation_id: &self.observation,
            overlay_id: overlay,
            publication_revision: revision,
            code_function_name: self.function.as_deref(),
            code_file_path: self.file.as_deref(),
            code_line_number: self.line,
        }
    }

    /// Tests only: [`CompactPlan::capture_cut`] with no value cut at its bound and no enclosing
    /// span.
    #[cfg(any(test, feature = "test-support"))]
    pub fn capture<'a>(
        self: &Arc<Self>,
        definition: &str,
        overlay: Option<&str>,
        revision: u64,
        context: (u128, u64, u32),
        read: impl Fn(&str) -> Option<Result<&'a SafeValue, ValueIssue>>,
    ) -> Option<CompactRecord> {
        let (trace, span, flags) = context;
        self.capture_cut(
            definition,
            overlay,
            revision,
            (trace, span, flags, None),
            read,
            |_| None,
        )
    }

    /// The caller-thread half: read the captured values into an owned record. `None`: this one
    /// event is not captured, and the caller refuses and counts it; nothing has been queued or
    /// reserved. `cut` gives the kept start of a string the read cut at its bound (its read is
    /// then `LimitExceeded`): sent as the `truncated` state with that start. A cut value this
    /// cannot carry that way (a field the definition does not hold as a string, or a kept start
    /// over the bound) is not captured. The context is where the event happened: its trace ID,
    /// span ID and flags, and the ID of the open Observation span it fired in (`enclosing`),
    /// which is not necessarily its parent; an all-zero enclosing ID, which the format cannot
    /// carry, is not captured.
    pub fn capture_cut<'a>(
        self: &Arc<Self>,
        definition: &str,
        overlay: Option<&str>,
        revision: u64,
        (trace, span, flags, enclosing): (u128, u64, u32, Option<[u8; 8]>),
        read: impl Fn(&str) -> Option<Result<&'a SafeValue, ValueIssue>>,
        cut: impl Fn(&str) -> Option<&'a str>,
    ) -> Option<CompactRecord> {
        if definition != self.definition.definition_id() || enclosing == Some([0; 8]) {
            return None;
        }
        let event = self.definition.event()?;
        let trace = if trace == 0 {
            // Flags or a span ID with no trace ID: the format cannot carry them.
            if span != 0 || flags != 0 {
                return None;
            }
            None
        } else {
            Some(TraceContext {
                trace_id: trace.to_be_bytes(),
                span_id: span.to_be_bytes(),
                flags: u8::try_from(flags).ok()?,
            })
        };
        let overlay = match overlay {
            None => None,
            Some(id) if id.len() > MAX_OVERLAY_ID_BYTES => return None,
            Some(id) => {
                let known = self.overlay.get_or_init(|| Arc::from(id));
                Some(if known.as_ref() == id {
                    known.clone()
                } else {
                    Arc::from(id)
                })
            }
        };
        let mut fields = Vec::with_capacity(self.sources.len());
        // Measured only for the rare plan whose field states could pass their bound.
        let mut state_entries = 0usize;
        for (index, (source, (_, kind))) in self.sources.iter().zip(event.fields()).enumerate() {
            if self.redacted.get(index).copied().unwrap_or(false) {
                // Left out and said so: the value is never read.
                if !self.states_always_fit {
                    state_entries = state_entries
                        .saturating_add(self.state_entry_bytes.get(index).copied().unwrap_or(0))
                        .saturating_add(FieldState::Redacted.as_str().len());
                }
                fields.push(Field::Absent(FieldState::Redacted));
                continue;
            }
            let read = read(source);
            if let Some(start) = cut(source) {
                // A cut value goes as its kept start marked truncated; one this field cannot
                // carry that way is not captured.
                if *kind != ValueType::String || start.len() > MAX_STRING_CHARS {
                    return None;
                }
                if !self.states_always_fit {
                    state_entries = state_entries
                        .saturating_add(self.state_entry_bytes.get(index).copied().unwrap_or(0))
                        .saturating_add(struct_observation_codec::TRUNCATED.len());
                }
                fields.push(Field::Truncated(start.into()));
                continue;
            }
            let state = match read {
                Some(Ok(value)) => {
                    fields.push(match (value, kind) {
                        (SafeValue::Int(v), ValueType::Int) => Field::Int(*v),
                        (SafeValue::Float(v), ValueType::Float) => Field::Float(v.get()),
                        (SafeValue::Bool(v), ValueType::Bool) => Field::Bool(*v),
                        // Bytes, not characters: the capture core's own bound, and what the
                        // plan's largest record was sized with.
                        (SafeValue::Str(v), ValueType::String) if v.len() <= MAX_STRING_CHARS => {
                            Field::Str(v.clone())
                        }
                        // A value the definition's field cannot hold: an unexpected type, or
                        // a string over that bound.
                        _ => return None,
                    });
                    continue;
                }
                None | Some(Err(ValueIssue::Missing)) => FieldState::Missing,
                Some(Err(ValueIssue::Null)) => FieldState::Null,
                Some(Err(ValueIssue::TypeMismatch)) => FieldState::TypeMismatch,
                Some(Err(ValueIssue::BlockedRead)) => FieldState::BlockedRead,
                Some(Err(ValueIssue::LimitExceeded)) => FieldState::LimitExceeded,
                Some(Err(ValueIssue::InvalidString)) => FieldState::InvalidString,
            };
            if !self.states_always_fit {
                state_entries = state_entries
                    .saturating_add(self.state_entry_bytes.get(index).copied().unwrap_or(0))
                    .saturating_add(state.as_str().len());
            }
            fields.push(Field::Absent(state));
        }
        // The format holds at most `MAX_METADATA_BYTES` of `struct.capture.field_states`, so a
        // record that would need more is not captured, before it is queued.
        if state_entries > 0 && states_json_bytes(state_entries) > MAX_METADATA_BYTES {
            return None;
        }
        let time_ns = crate::wall_clock::unix_now_ns()?;
        Some(CompactRecord {
            #[cfg(any(test, feature = "test-support"))]
            plan: self.clone(),
            overlay,
            revision,
            time_ns,
            trace,
            enclosing,
            fields: fields.into_boxed_slice(),
        })
    }
}

/// One value of a built-in record, in its definition's field order.
pub enum BuiltinValue<'a> {
    Int(i64),
    Str(&'a str),
}

enum Field {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(Box<str>),
    Absent(FieldState),
    /// A string the read cut at its bound: the kept start, sent with the `truncated` state.
    Truncated(Box<str>),
}

/// One captured event: a reference to its definition-table entry, when and where it happened,
/// and each field's value or the reason there is none. No OTLP, no JSON, no event ID.
///
/// It lives only on the caller's thread: the capture writes it into the compact ring as bytes
/// ([`CompactRecord::write`]), naming its plan by the slot the ring's plan table gave it, and
/// the batcher reads it back as a [`RecordView`].
pub struct CompactRecord {
    /// Tests only: which plan a record came from. The ring names it by slot instead, and a
    /// capture takes no reference to it.
    #[cfg(any(test, feature = "test-support"))]
    plan: Arc<CompactPlan>,
    overlay: Option<Arc<str>>,
    revision: u64,
    time_ns: u64,
    trace: Option<TraceContext>,
    /// The open Observation span the event fired in: never all zero.
    enclosing: Option<[u8; 8]>,
    fields: Box<[Field]>,
}

pub const TAG_INT: u8 = 0;
pub const TAG_FLOAT: u8 = 1;
pub const TAG_BOOL: u8 = 2;
pub const TAG_STR: u8 = 3;
pub const TAG_ABSENT: u8 = 4;
pub const TAG_TRUNCATED: u8 = 5;
const HAS_TRACE: u8 = 1;
const HAS_OVERLAY: u8 = 2;
const HAS_ENCLOSING: u8 = 4;
/// slot (4), revision (8), time (8), flags (1), field count (2).
const RECORD_HEAD: usize = 23;
const TRACE_BYTES: usize = 25;
/// The enclosing span's ID, after the trace context.
const ENCLOSING_BYTES: usize = 8;

impl Field {
    fn borrowed(&self) -> FieldRef<'_> {
        match self {
            Field::Int(v) => FieldRef::Int(*v),
            Field::Float(v) => FieldRef::Float(*v),
            Field::Bool(v) => FieldRef::Bool(*v),
            Field::Str(text) => FieldRef::Str(text),
            Field::Absent(state) => FieldRef::Absent(*state),
            Field::Truncated(text) => FieldRef::Truncated(text),
        }
    }
}

/// One field's value as a record writes it, borrowed: from an owned [`CompactRecord`], or from
/// the caller of [`CompactPlan::single`], whose capture writes straight into the ring.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FieldRef<'a> {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(&'a str),
    Absent(FieldState),
    /// A string's kept start, sent with the `truncated` state.
    Truncated(&'a str),
}

/// What a capture offers the ring: its exact size, and its bytes naming its plan by slot.
pub trait RingRecord {
    /// The bytes [`RingRecord::write`] fills.
    fn encoded_len(&self) -> usize;
    /// Writes the record into `out`, exactly [`RingRecord::encoded_len`] bytes, naming its
    /// plan by `slot`. False if `out` is the wrong size or a length doesn't fit its field.
    fn write(&self, slot: u32, out: &mut [u8]) -> bool;
}

/// The bytes of a record with these parts: one layout for every kind of record.
fn record_len<'a>(
    trace: bool,
    enclosing: bool,
    overlay: Option<&str>,
    fields: impl Iterator<Item = FieldRef<'a>>,
) -> usize {
    let trace = if trace { TRACE_BYTES } else { 0 };
    let enclosing = if enclosing { ENCLOSING_BYTES } else { 0 };
    let overlay = overlay.map_or(0, |id| id.len().saturating_add(2));
    fields.fold(
        RECORD_HEAD
            .saturating_add(trace)
            .saturating_add(enclosing)
            .saturating_add(overlay),
        |total, field| {
            total.saturating_add(match field {
                FieldRef::Int(_) | FieldRef::Float(_) => 9,
                FieldRef::Bool(_) | FieldRef::Absent(_) => 2,
                FieldRef::Str(text) | FieldRef::Truncated(text) => text.len().saturating_add(5),
            })
        },
    )
}

/// What every record writes before its fields.
struct RecordHead<'a> {
    revision: u64,
    time_ns: u64,
    trace: Option<&'a TraceContext>,
    enclosing: Option<&'a [u8; 8]>,
    overlay: Option<&'a str>,
}

fn write_record<'a>(
    head: &RecordHead<'_>,
    count: usize,
    fields: impl Iterator<Item = FieldRef<'a>>,
    slot: u32,
    out: &mut [u8],
) -> bool {
    let mut writer = Writer { out, at: 0 };
    let flags = if head.trace.is_some() { HAS_TRACE } else { 0 }
        | if head.overlay.is_some() {
            HAS_OVERLAY
        } else {
            0
        }
        | if head.enclosing.is_some() {
            HAS_ENCLOSING
        } else {
            0
        };
    let Ok(count) = u16::try_from(count) else {
        return false;
    };
    let mut ok = writer.put(&slot.to_le_bytes())
        && writer.put(&head.revision.to_le_bytes())
        && writer.put(&head.time_ns.to_le_bytes())
        && writer.put(&[flags])
        && writer.put(&count.to_le_bytes());
    if let Some(trace) = head.trace {
        ok = ok
            && writer.put(&trace.trace_id)
            && writer.put(&trace.span_id)
            && writer.put(&[trace.flags]);
    }
    if let Some(enclosing) = head.enclosing {
        ok = ok && writer.put(enclosing);
    }
    if let Some(overlay) = head.overlay {
        let Ok(len) = u16::try_from(overlay.len()) else {
            return false;
        };
        ok = ok && writer.put(&len.to_le_bytes()) && writer.put(overlay.as_bytes());
    }
    for field in fields {
        ok = ok
            && match field {
                FieldRef::Int(v) => writer.put(&[TAG_INT]) && writer.put(&v.to_le_bytes()),
                FieldRef::Float(v) => {
                    writer.put(&[TAG_FLOAT]) && writer.put(&v.to_bits().to_le_bytes())
                }
                FieldRef::Bool(v) => writer.put(&[TAG_BOOL, u8::from(v)]),
                FieldRef::Str(text) => match u32::try_from(text.len()) {
                    Ok(len) => {
                        writer.put(&[TAG_STR])
                            && writer.put(&len.to_le_bytes())
                            && writer.put(text.as_bytes())
                    }
                    Err(_) => false,
                },
                FieldRef::Absent(state) => writer.put(&[TAG_ABSENT, state as u8]),
                FieldRef::Truncated(text) => match u32::try_from(text.len()) {
                    Ok(len) => {
                        writer.put(&[TAG_TRUNCATED])
                            && writer.put(&len.to_le_bytes())
                            && writer.put(text.as_bytes())
                    }
                    Err(_) => false,
                },
            };
    }
    ok && writer.at == writer.out.len()
}

impl CompactRecord {
    /// Preserve the original wall-clock time when the host captured values before draining them.
    pub fn with_capture_time(mut self, time_unix_nano: u64) -> Self {
        self.time_ns = time_unix_nano;
        self
    }

    /// The bytes [`CompactRecord::write`] fills.
    pub fn encoded_len(&self) -> usize {
        record_len(
            self.trace.is_some(),
            self.enclosing.is_some(),
            self.overlay.as_deref(),
            self.fields.iter().map(Field::borrowed),
        )
    }

    /// Whether a field was sent cut, as its kept start.
    pub fn truncated(&self) -> bool {
        self.fields
            .iter()
            .any(|field| matches!(field, Field::Truncated(_)))
    }

    /// Writes the record into `out`, exactly [`CompactRecord::encoded_len`] bytes, naming its
    /// plan by `slot`. False if `out` is the wrong size or a length doesn't fit its field.
    pub fn write(&self, slot: u32, out: &mut [u8]) -> bool {
        let head = RecordHead {
            revision: self.revision,
            time_ns: self.time_ns,
            trace: self.trace.as_ref(),
            enclosing: self.enclosing.as_ref(),
            overlay: self.overlay.as_deref(),
        };
        write_record(
            &head,
            self.fields.len(),
            self.fields.iter().map(Field::borrowed),
            slot,
            out,
        )
    }
}

impl RingRecord for CompactRecord {
    fn encoded_len(&self) -> usize {
        CompactRecord::encoded_len(self)
    }

    fn write(&self, slot: u32, out: &mut [u8]) -> bool {
        CompactRecord::write(self, slot, out)
    }
}

/// A one-field event record that borrows its overlay and value: what a host whose captures may
/// not allocate writes, such as a recorder compiled into a Rust program. It writes the same bytes an owned
/// [`CompactRecord`] with the same parts would, with no trace context or enclosing span.
#[derive(Debug)]
pub struct SingleRecord<'a> {
    overlay: Option<&'a str>,
    revision: u64,
    time_ns: u64,
    field: FieldRef<'a>,
}

impl RingRecord for SingleRecord<'_> {
    fn encoded_len(&self) -> usize {
        record_len(false, false, self.overlay, std::iter::once(self.field))
    }

    fn write(&self, slot: u32, out: &mut [u8]) -> bool {
        let head = RecordHead {
            revision: self.revision,
            time_ns: self.time_ns,
            trace: None,
            enclosing: None,
            overlay: self.overlay,
        };
        write_record(&head, 1, std::iter::once(self.field), slot, out)
    }
}

impl CompactPlan {
    /// The caller-thread half for a plan with exactly one field, from a value the caller holds,
    /// allocating nothing: [`CompactPlan::capture_cut`]'s rules for one value. A redacted field
    /// is sent with the `redacted` state whatever `field` holds. `None`: this event is not
    /// captured (the caller refuses and counts it): another definition, a value the field's type
    /// cannot hold (a float must be finite), a string or kept start over `MAX_STRING_CHARS` bytes, an overlay ID longer
    /// than the server issues, or field states past their bound.
    pub fn single<'a>(
        &self,
        definition: &str,
        overlay: Option<&'a str>,
        revision: u64,
        time_ns: u64,
        field: FieldRef<'a>,
    ) -> Option<SingleRecord<'a>> {
        if definition != self.definition.definition_id()
            || overlay.is_some_and(|id| id.len() > MAX_OVERLAY_ID_BYTES)
        {
            return None;
        }
        let [(_, kind)] = self.definition.event()?.fields() else {
            return None;
        };
        let field = if self.redacted.first().copied().unwrap_or(false) {
            FieldRef::Absent(FieldState::Redacted)
        } else {
            match (field, kind) {
                (FieldRef::Float(v), ValueType::Float) if v.is_finite() => field,
                (FieldRef::Int(_), ValueType::Int)
                | (FieldRef::Bool(_), ValueType::Bool)
                | (FieldRef::Absent(_), _) => field,
                (FieldRef::Str(text) | FieldRef::Truncated(text), ValueType::String)
                    if text.len() <= MAX_STRING_CHARS =>
                {
                    field
                }
                _ => return None,
            }
        };
        if !self.states_always_fit {
            let state = match field {
                FieldRef::Absent(state) => Some(state.as_str().len()),
                FieldRef::Truncated(_) => Some(struct_observation_codec::TRUNCATED.len()),
                _ => None,
            };
            if let Some(reason) = state {
                let entry = self
                    .state_entry_bytes
                    .first()
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(reason);
                if states_json_bytes(entry) > MAX_METADATA_BYTES {
                    return None;
                }
            }
        }
        Some(SingleRecord {
            overlay,
            revision,
            time_ns,
            field,
        })
    }
}

struct Writer<'a> {
    out: &'a mut [u8],
    at: usize,
}

impl Writer<'_> {
    fn put(&mut self, bytes: &[u8]) -> bool {
        let Some(end) = self.at.checked_add(bytes.len()) else {
            return false;
        };
        let Some(target) = self.out.get_mut(self.at..end) else {
            return false;
        };
        target.copy_from_slice(bytes);
        self.at = end;
        true
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.bytes.split_at_checked(n)?;
        self.bytes = rest;
        Some(head)
    }
    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.array::<1>()?[0])
    }
}

/// A record read back from the ring by the batcher: its plan's slot and borrowed values.
pub struct RecordView<'a> {
    pub slot: u32,
    revision: u64,
    time_ns: u64,
    trace: Option<TraceContext>,
    enclosing: Option<[u8; 8]>,
    overlay: Option<&'a str>,
    fields: Vec<FieldValue<'a>>,
}

impl<'a> RecordView<'a> {
    /// `None` for bytes no [`CompactRecord::write`] produced.
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        let mut reader = Reader { bytes };
        let slot = u32::from_le_bytes(reader.array()?);
        let revision = u64::from_le_bytes(reader.array()?);
        let time_ns = u64::from_le_bytes(reader.array()?);
        let flags = reader.u8()?;
        let count = usize::from(u16::from_le_bytes(reader.array()?));
        let trace = if flags & HAS_TRACE != 0 {
            Some(TraceContext {
                trace_id: reader.array()?,
                span_id: reader.array()?,
                flags: reader.u8()?,
            })
        } else {
            None
        };
        let enclosing = if flags & HAS_ENCLOSING != 0 {
            Some(reader.array()?)
        } else {
            None
        };
        let overlay = if flags & HAS_OVERLAY != 0 {
            let len = usize::from(u16::from_le_bytes(reader.array()?));
            Some(std::str::from_utf8(reader.take(len)?).ok()?)
        } else {
            None
        };
        let mut fields = Vec::with_capacity(count);
        for _ in 0..count {
            fields.push(match reader.u8()? {
                TAG_INT => FieldValue::Value(Value::Int(i64::from_le_bytes(reader.array()?))),
                TAG_FLOAT => FieldValue::Value(Value::Float(f64::from_bits(u64::from_le_bytes(
                    reader.array()?,
                )))),
                TAG_BOOL => FieldValue::Value(Value::Bool(reader.u8()? != 0)),
                TAG_STR => {
                    let len = usize::try_from(u32::from_le_bytes(reader.array()?)).ok()?;
                    FieldValue::Value(Value::Str(std::str::from_utf8(reader.take(len)?).ok()?))
                }
                TAG_TRUNCATED => {
                    let len = usize::try_from(u32::from_le_bytes(reader.array()?)).ok()?;
                    FieldValue::Truncated(std::str::from_utf8(reader.take(len)?).ok()?)
                }
                TAG_ABSENT => FieldValue::Unusable(match reader.u8()? {
                    1 => FieldState::Missing,
                    2 => FieldState::Null,
                    3 => FieldState::TypeMismatch,
                    4 => FieldState::BlockedRead,
                    5 => FieldState::LimitExceeded,
                    6 => FieldState::Redacted,
                    7 => FieldState::InvalidString,
                    _ => return None,
                }),
                _ => return None,
            });
        }
        reader.bytes.is_empty().then_some(Self {
            slot,
            revision,
            time_ns,
            trace,
            enclosing,
            overlay,
            fields,
        })
    }
}

pub enum Encoded {
    /// The first `taken` records, in order. The rest stay in the ring for the next batch.
    /// `counted`: the trailer carries the per-definition counters it was given.
    Batch {
        body: Vec<u8>,
        taken: usize,
        counted: bool,
    },
    /// The first record can never be encoded. Preparation rules this out for an event; for a
    /// span it also covers a contribution whose plan is gone. It is counted.
    Unencodable,
}

/// A record the batcher gathered from the ring, with the plans it names.
pub enum BatchRecord<'p, 'b> {
    /// An event and its plan.
    Event(&'p CompactPlan, RecordView<'b>),
    /// A span and each contribution's plan, in contribution order.
    Span(SpanView<'b>, &'p [Arc<CompactPlan>]),
}

impl BatchRecord<'_, '_> {
    /// When it happened: an event's time, a span's start.
    fn time_ns(&self) -> u64 {
        match self {
            Self::Event(_, view) => view.time_ns,
            Self::Span(view, _) => view.start_unix_ns,
        }
    }
}

fn completion_of(byte: u8) -> Option<Completion> {
    Some(match byte {
        0 => Completion::Ended,
        1 => Completion::Stopped,
        2 => Completion::Expired,
        3 => Completion::Shutdown,
        _ => return None,
    })
}

fn status_code_of(byte: u8) -> Option<StatusCode> {
    Some(match byte {
        0 => StatusCode::Unset,
        1 => StatusCode::Ok,
        2 => StatusCode::Error,
        _ => return None,
    })
}

/// The definition-table entries of the batch being built: two records share one when
/// everything the entry holds is equal (plan, revision, overlay). Also the distinct definitions
/// they name, by encoding ID, and their canonical bytes, as ingest counts them.
#[derive(Default)]
struct Entries<'p, 'b> {
    slots: Vec<(&'p CompactPlan, u64, Option<&'b str>, u64)>,
    named: Vec<[u8; 32]>,
    named_bytes: usize,
}

impl<'p, 'b> Entries<'p, 'b> {
    /// The slot of the entry a record of `kind` names, added to the batch if new (and then
    /// `added` is set). `None` when the batch is full: past ingest's bound for the definitions
    /// one batch names, or refused by the codec, so this record starts the next one; or when the
    /// plan is not of `kind`, which no preparation produces.
    fn slot(
        &mut self,
        batch: &mut BatchEncoder,
        plan: &'p CompactPlan,
        kind: RecordKind,
        revision: u64,
        overlay: Option<&'b str>,
        added: &mut bool,
    ) -> Option<u64> {
        if let Some((_, _, _, slot)) =
            self.slots.iter().rev().find(|(known, r, o, _)| {
                std::ptr::eq(*known, plan) && *r == revision && *o == overlay
            })
        {
            return Some(*slot);
        }
        let id = plan.definition.encoding_id();
        let new = !self.named.contains(&id);
        let with_this = if new {
            self.named_bytes
                .saturating_add(plan.definition.canonical_bytes().len())
        } else {
            self.named_bytes
        };
        if with_this > MAX_BATCH_DEFINITION_BYTES {
            return None;
        }
        let binding = plan.binding(overlay, revision);
        let slot = match (&plan.definition, kind) {
            (PlanDefinition::Event(definition), RecordKind::Event) => {
                batch.add_event_definition(definition, &binding)
            }
            (PlanDefinition::Span(encoding), RecordKind::Span) => batch.add_entry(
                &EntryDefinition {
                    encoding_id: id,
                    kind: RecordKind::Span,
                    signature: &encoding.signature(),
                },
                &binding,
            ),
            _ => return None,
        }
        .ok()?;
        if new {
            self.named.push(id);
            self.named_bytes = with_this;
        }
        self.slots.push((plan, revision, overlay, slot));
        *added = true;
        Some(slot)
    }
}

/// Builds a batch from the front of `records`, stopping where it is full. Also says whether the
/// batch holds an entry with no record: one added for the record that was then refused.
/// `None` for a first record too large for any batch.
fn build_batch(
    resource: &CompactResource,
    stream_id: [u8; 16],
    sequence: u64,
    seed: [u8; 16],
    records: &[BatchRecord<'_, '_>],
) -> Option<(BatchEncoder, bool)> {
    let first = records.first()?;
    let mut batch = resource.encoder(stream_id, sequence, seed, first.time_ns())?;
    let mut entries = Entries::default();
    for (index, record) in records.iter().enumerate() {
        // Whether this record added an entry: if the record is then refused, the entry has no
        // record in this batch.
        let mut added = false;
        let result = match record {
            BatchRecord::Event(plan, view) => {
                let Some(slot) = entries.slot(
                    &mut batch,
                    plan,
                    RecordKind::Event,
                    view.revision,
                    view.overlay,
                    &mut added,
                ) else {
                    return Some((batch, added));
                };
                batch.add_event(&Event {
                    slot,
                    time_unix_nano: view.time_ns,
                    trace: view.trace,
                    enclosing_span_id: view.enclosing,
                    fields: &view.fields,
                })
            }
            BatchRecord::Span(view, plans) => {
                let (Some(status_code), Some(completion)) = (
                    status_code_of(view.status_code),
                    completion_of(view.completion),
                ) else {
                    return Some((batch, added));
                };
                if plans.len() != view.contributions.len() {
                    return Some((batch, added));
                }
                // The codec on this branch refuses a truncated span field; the codec's span
                // encodings carry it. Until they land here, a string the read
                // cut is sent as `limit_exceeded`, so the rest of the span still arrives.
                let carried: Vec<Vec<FieldValue<'_>>> = view
                    .contributions
                    .iter()
                    .map(|contribution| {
                        contribution
                            .fields
                            .iter()
                            .map(|field| match field {
                                FieldValue::Truncated(_) => {
                                    FieldValue::Unusable(FieldState::LimitExceeded)
                                }
                                other => *other,
                            })
                            .collect()
                    })
                    .collect();
                let mut contributions = Vec::with_capacity(view.contributions.len());
                for ((contribution, plan), fields) in
                    view.contributions.iter().zip(plans.iter()).zip(&carried)
                {
                    let Some(completion) = completion_of(contribution.completion) else {
                        return Some((batch, added));
                    };
                    let Some(slot) = entries.slot(
                        &mut batch,
                        plan,
                        RecordKind::Span,
                        contribution.revision,
                        contribution.overlay,
                        &mut added,
                    ) else {
                        return Some((batch, added));
                    };
                    contributions.push(Contribution {
                        slot,
                        completion,
                        fields,
                    });
                }
                let attributes: Vec<Vec<Attribute<'_>>> = view
                    .links
                    .iter()
                    .map(|link| {
                        link.attributes
                            .iter()
                            .map(|(name, value)| (*name, AttributeValue::Scalar(*value)))
                            .collect()
                    })
                    .collect();
                let links: Vec<Link<'_>> = view
                    .links
                    .iter()
                    .zip(&attributes)
                    .map(|(link, attributes)| Link {
                        trace_id: link.trace_id,
                        span_id: link.span_id,
                        trace_state: link.trace_state,
                        flags: link.flags,
                        attributes,
                    })
                    .collect();
                batch.add_span(&Span {
                    trace_id: view.trace_id,
                    span_id: view.span_id,
                    parent_span_id: view.parent_span_id,
                    flags: view.flags,
                    trace_state: view.trace_state,
                    start_unix_nano: view.start_unix_ns,
                    duration_ns: view.duration_ns,
                    status_code,
                    status_message: view.status_message,
                    completion,
                    links: &links,
                    contributions: &contributions,
                })
            }
        };
        match result {
            Ok(()) => {}
            // Too large even alone: preparation proves every event plan's largest record fits,
            // and the ring refuses a span record past its limit, so this is a fault, never a
            // full batch.
            Err(EncodeError::LimitExceeded(Limit::RecordBytes)) if index == 0 => return None,
            // Full, or a record the codec refuses: it starts the next batch, where a refusal
            // as the first record makes it unencodable. An entry just added for it has no
            // record in this batch.
            Err(_) => return Some((batch, added)),
        }
    }
    Some((batch, false))
}

/// One batch from a run of records and the plans each names, events and spans mixed in ring
/// order, stopping where the codec says the batch is full. The bytes returned are final: the
/// caller never rebuilds, splits or merges them.
pub fn encode_batch(
    resource: &CompactResource,
    stream_id: [u8; 16],
    sequence: u64,
    seed: [u8; 16],
    records: &[BatchRecord<'_, '_>],
    trailer: &Trailer<'_>,
) -> Encoded {
    let build =
        |records: &[BatchRecord<'_, '_>]| build_batch(resource, stream_id, sequence, seed, records);
    let Some((mut batch, unused_entry)) = build(records) else {
        return Encoded::Unencodable;
    };
    let taken = batch.record_count();
    if unused_entry && taken > 0 {
        // The codec cannot take an entry back, and ingest looks up every entry, used or not.
        // Nothing has been sent, so build the same batch again from the records that fit.
        match build(records.get(..taken).unwrap_or_default()) {
            Some((rebuilt, false)) if rebuilt.record_count() == taken => batch = rebuilt,
            _ => return Encoded::Unencodable,
        }
    }
    if taken == 0 {
        return Encoded::Unencodable;
    }
    // The trailer's refusal counts are cumulative, so one that does not fit (more per-definition
    // counters than its room) loses nothing by going without its counters this time.
    let without_counters = Trailer {
        refusals: struct_observation_codec::format2::Refusals {
            counters: &[],
            ..trailer.refusals
        },
        ..*trailer
    };
    match batch.finish(trailer) {
        Ok(body) => Encoded::Batch {
            body,
            taken,
            counted: true,
        },
        Err(_) => match batch.finish(&without_counters) {
            Ok(body) => Encoded::Batch {
                body,
                taken,
                counted: false,
            },
            Err(_) => Encoded::Unencodable,
        },
    }
}

/// A batch decoded and rebuilt as OTLP logs, as ingest's consumer does: the request bytes (each
/// request the consumer would write, concatenated, which protobuf reads as one merged request),
/// the record count, the stream ID and the sequence. For tests and the benchmark harness.
pub struct Rebuilt {
    pub otlp: Vec<u8>,
    pub record_count: usize,
    pub stream_id: [u8; 16],
    pub sequence: u64,
}

pub fn rebuild_batch(
    raw: &[u8],
    known: &dyn Fn(&[u8; 32]) -> Option<Arc<EncodingDefinition>>,
) -> Result<Rebuilt, String> {
    use struct_observation_codec::format2::{
        check_signature, decode_event, parse, plan_logs, write_logs, LogInput, RecordKind,
    };
    let batch = parse(raw).map_err(|error| format!("{error:?}"))?;
    let mut decoded = Vec::new();
    for record in &batch.records {
        // Metric points rebuild to OTLP metrics (`decode_metric_batch`) and span records are
        // read by `decode_observation_spans`, never as logs; both share batches with events.
        if matches!(record.kind, RecordKind::MetricPoint | RecordKind::Span) {
            continue;
        }
        if record.kind != RecordKind::Event {
            return Err("a record that is not an event".into());
        }
        let event = decode_event(&batch, record.body).map_err(|error| format!("{error:?}"))?;
        decoded.push((record.position, event));
    }
    // One lookup and one signature check per entry, as the consumer does.
    let mut by_entry: Vec<Option<Arc<EncodingDefinition>>> = vec![None; batch.entries.len()];
    let mut definitions = Vec::new();
    for (_, event) in &decoded {
        let slot = usize::try_from(event.slot).map_err(|_| "no such entry")?;
        let entry = batch.entries.get(slot).ok_or("no such entry")?;
        let cached = by_entry.get_mut(slot).ok_or("no such entry")?;
        let definition = match cached {
            Some(definition) => Arc::clone(definition),
            None => {
                // The codec's built-ins (health) need no lookup, as the consumer knows them.
                let definition =
                    struct_observation_codec::format2::health::builtin(&entry.encoding_id)
                        .map(|builtin| Arc::new(builtin.clone()))
                        .or_else(|| known(&entry.encoding_id))
                        .ok_or("unknown definition")?;
                check_signature(entry, &definition).map_err(|error| format!("{error:?}"))?;
                *cached = Some(Arc::clone(&definition));
                definition
            }
        };
        definitions.push((entry, definition));
    }
    let inputs: Vec<LogInput<'_, '_>> = decoded
        .iter()
        .zip(&definitions)
        .map(|((position, event), (entry, definition))| LogInput {
            position: *position,
            event,
            entry,
            definition,
        })
        .collect();
    let plan = plan_logs(
        &batch.header,
        &inputs,
        struct_observation_codec::MAX_OTLP_BYTES,
    )
    .map_err(|error| format!("{error:?}"))?;
    if plan.too_large().next().is_some() {
        return Err("a record over the request limit".into());
    }
    let mut otlp = Vec::new();
    for index in 0..plan.request_count() {
        otlp.extend(
            write_logs(&batch.header, &inputs, &plan, index)
                .map_err(|error| format!("{error:?}"))?,
        );
    }
    Ok(Rebuilt {
        otlp,
        record_count: inputs.len(),
        stream_id: batch.header.stream_id,
        sequence: batch.header.sequence,
    })
}

/// This crate's compact fixtures, and its tests. A crate that links this one reaches the fixtures
/// through the `test-support` feature.
#[cfg(any(test, feature = "test-support"))]
#[cfg_attr(not(test), allow(dead_code, unused_imports))]
#[allow(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used
)]
pub mod tests {
    use super::*;
    use serde_json::json;

    /// [`encode_batch`] over captured records, through the bytes the ring holds.
    pub fn encode_owned(
        resource: &CompactResource,
        stream_id: [u8; 16],
        sequence: u64,
        seed: [u8; 16],
        records: &[&CompactRecord],
    ) -> Encoded {
        let bytes: Vec<Vec<u8>> = records
            .iter()
            .map(|record| {
                let mut out = vec![0; record.encoded_len()];
                assert!(record.write(7, &mut out));
                out
            })
            .collect();
        let views: Vec<BatchRecord<'_, '_>> = records
            .iter()
            .zip(&bytes)
            .map(|(record, bytes)| {
                BatchRecord::Event(record.plan.as_ref(), RecordView::parse(bytes).unwrap())
            })
            .collect();
        encode_batch(
            resource,
            stream_id,
            sequence,
            seed,
            &views,
            &Trailer::default(),
        )
    }

    /// An event plan's definition, as a receiver knows it.
    pub fn event_definition(plan: &CompactPlan) -> Arc<EncodingDefinition> {
        match &plan.definition {
            PlanDefinition::Event(definition) => Arc::clone(definition),
            PlanDefinition::Span(_) => panic!("an event plan"),
        }
    }

    #[test]
    fn a_record_reads_back_from_its_ring_bytes_as_written() {
        let plan = plan();
        let (count, label) = (SafeValue::Int(-5), SafeValue::Str("héllo".into()));
        let record = plan
            .capture(
                "def_1",
                Some("ovl_1"),
                9,
                (0x1234, 0x56, 1),
                |name| match name {
                    "n" => Some(Ok(&count)),
                    "text" => Some(Ok(&label)),
                    _ => None,
                },
            )
            .unwrap();
        let mut out = vec![0; record.encoded_len()];
        assert!(record.write(3, &mut out));
        let view = RecordView::parse(&out).unwrap();
        assert_eq!(view.slot, 3);
        assert_eq!(view.revision, 9);
        assert_eq!(view.overlay, Some("ovl_1"));
        assert_eq!(view.trace.map(|t| t.flags), Some(1));
        assert_eq!(
            view.fields,
            vec![
                FieldValue::Value(Value::Int(-5)),
                FieldValue::Value(Value::Str("héllo"))
            ]
        );
        // A wrong size is refused, and so are bytes cut short or with anything left over.
        assert!(!record.write(3, &mut vec![0; out.len() + 1]));
        assert!(RecordView::parse(&out[..out.len() - 1]).is_none());
        let mut longer = out.clone();
        longer.push(0);
        assert!(RecordView::parse(&longer).is_none());
        let absent = counted(&plan, 1);
        let mut out = vec![0; absent.encoded_len()];
        assert!(absent.write(0, &mut out));
        assert_eq!(
            RecordView::parse(&out).unwrap().fields[1],
            FieldValue::Unusable(FieldState::Missing)
        );
    }

    pub const ENCODING: &str = r#"{"definition_id":"def_1","event_name":"done","fields":[{"name":"count","type":"int"},{"name":"label","type":"string"}],"kind":"event","output_id":"out_1","severity":"INFO","static":[{"name":"region","type":"string","value":"us"}],"version":1}"#;

    pub fn resource() -> CompactResource {
        CompactResource::prepare(&[("service.name".into(), json!("api"))], "").unwrap()
    }

    fn attributes() -> Vec<(String, Json)> {
        vec![
            ("count".into(), json!({"field": "n"})),
            ("label".into(), json!({"field": "text"})),
            ("region".into(), json!("us")),
        ]
    }

    fn code() -> Vec<(String, Json)> {
        vec![
            ("code.function.name".into(), json!("app.run")),
            ("code.file.path".into(), json!("/app/run.py")),
            ("code.line.number".into(), json!(7)),
        ]
    }

    fn source<'a>(
        attributes: &'a [(String, Json)],
        code: &'a [(String, Json)],
        encoding_id: &'a str,
    ) -> PlanSource<'a> {
        PlanSource {
            observation: "obs",
            definition_id: "def_1",
            output: "out_1",
            prefix: "",
            name: "done",
            severity: "INFO",
            attributes,
            code,
            redacted: &|_| false,
            count_limit: 128,
            length_limit: 4096,
            encoding_id,
            encoding: ENCODING.as_bytes(),
        }
    }

    fn encoding_id() -> String {
        EncodingDefinition::from_json(ENCODING.as_bytes())
            .unwrap()
            .encoding_id_hex()
    }

    pub fn plan() -> Arc<CompactPlan> {
        let (attributes, code, id) = (attributes(), code(), encoding_id());
        Arc::new(CompactPlan::prepare(&source(&attributes, &code, &id), &resource()).unwrap())
    }

    /// A plan of another definition: the same fields, its static `region` set to `region`.
    pub fn plan_in(region: &str) -> Arc<CompactPlan> {
        Arc::new(prepared_in(region).unwrap())
    }

    fn prepared_in(region: &str) -> Option<CompactPlan> {
        let encoding = ENCODING.replace(r#""value":"us""#, &format!(r#""value":"{region}""#));
        let id = EncodingDefinition::from_json(encoding.as_bytes())
            .unwrap()
            .encoding_id_hex();
        let mut attributes = attributes();
        if let Some(static_value) = attributes.get_mut(2) {
            static_value.1 = json!(region);
        }
        let code = code();
        let source = PlanSource {
            encoding: encoding.as_bytes(),
            ..source(&attributes, &code, &id)
        };
        CompactPlan::prepare(&source, &resource())
    }

    pub fn record(plan: &Arc<CompactPlan>, count: i64, revision: u64) -> CompactRecord {
        let (count, label) = (SafeValue::Int(count), SafeValue::Str("x".into()));
        plan.capture("def_1", None, revision, (0, 0, 0), |name| match name {
            "n" => Some(Ok(&count)),
            "text" => Some(Ok(&label)),
            _ => None,
        })
        .unwrap()
    }

    /// The same binding as registration sees it: the prepared plan not yet admitted, and the
    /// size of the encoding it came from.
    pub fn large_offer(index: usize) -> (CompactPlan, usize, Arc<EncodingDefinition>) {
        let statics: Vec<(String, String)> = (0..15)
            .map(|i| {
                (
                    format!("s{i:02}"),
                    format!("{index:04}{}", "v".repeat(3900)),
                )
            })
            .collect();
        let listed: Vec<String> = statics
            .iter()
            .map(|(name, value)| {
                format!(r#"{{"name":"{name}","type":"string","value":"{value}"}}"#)
            })
            .collect();
        let encoding = format!(
            r#"{{"definition_id":"def_1","event_name":"done","fields":[{{"name":"count","type":"int"}}],"kind":"event","output_id":"out_1","severity":"INFO","static":[{}],"version":1}}"#,
            listed.join(",")
        );
        let definition = EncodingDefinition::from_json(encoding.as_bytes()).unwrap();
        let id = definition.encoding_id_hex();
        let mut attributes: Vec<(String, Json)> = vec![("count".into(), json!({"field": "n"}))];
        attributes.extend(
            statics
                .into_iter()
                .map(|(name, value)| (name, json!(value))),
        );
        let mut source = source(&attributes, &[], &id);
        source.encoding = encoding.as_bytes();
        let plan = CompactPlan::prepare(&source, &resource()).unwrap();
        (plan, encoding.len(), Arc::new(definition))
    }

    /// A record of `plan` whose `count` is `count` and whose other fields are absent.
    pub fn counted(plan: &Arc<CompactPlan>, count: i64) -> CompactRecord {
        let count = SafeValue::Int(count);
        plan.capture("def_1", None, 1, (0, 0, 0), |name| {
            (name == "n").then_some(Ok(&count))
        })
        .unwrap()
    }

    /// A record with a 4 kB string, so a few hundred of them fill a batch.
    pub fn big_record(plan: &Arc<CompactPlan>, count: i64) -> CompactRecord {
        let (count, label) = (
            SafeValue::Int(count),
            SafeValue::Str("y".repeat(4000).into()),
        );
        plan.capture("def_1", None, 1, (0, 0, 0), |name| match name {
            "n" => Some(Ok(&count)),
            _ => Some(Ok(&label)),
        })
        .unwrap()
    }

    /// A record as `record` makes it, stamped `time_ns` instead of now.
    pub fn record_at(plan: &Arc<CompactPlan>, count: i64, time_ns: u64) -> CompactRecord {
        let mut record = record(plan, count, 1);
        record.time_ns = time_ns;
        record
    }

    /// A plan of `fields` string fields, all read from the capture `text`, and a record of it
    /// with a 4,000-byte string in each: twenty of them are past the ring's 64 KiB.
    pub fn wide_record(fields: usize) -> (Arc<CompactPlan>, CompactRecord) {
        let names: Vec<String> = (0..fields).map(|i| format!("s{i:02}")).collect();
        let listed: Vec<String> = names
            .iter()
            .map(|name| format!(r#"{{"name":{},"type":"string"}}"#, json!(name)))
            .collect();
        let encoding = format!(
            r#"{{"definition_id":"def_1","event_name":"done","fields":[{}],"kind":"event","output_id":"out_1","severity":"INFO","static":[],"version":1}}"#,
            listed.join(",")
        );
        let id = EncodingDefinition::from_json(encoding.as_bytes())
            .unwrap()
            .encoding_id_hex();
        let attributes: Vec<(String, Json)> = names
            .iter()
            .map(|name| (name.clone(), json!({"field": "text"})))
            .collect();
        let mut source = source(&attributes, &[], &id);
        source.encoding = encoding.as_bytes();
        let plan = Arc::new(CompactPlan::prepare(&source, &resource()).unwrap());
        let value = SafeValue::Str("y".repeat(4000).into());
        let record = plan
            .capture("def_1", None, 1, (0, 0, 0), |_| Some(Ok(&value)))
            .unwrap();
        (plan, record)
    }

    /// A plan of one field `f` of `kind`, read from the capture `v`, with no code location.
    pub fn one_field(kind: &str) -> Arc<CompactPlan> {
        one_field_with(kind, "f", false)
    }

    /// [`one_field`] with the field and its attribute named `name`, redacted when `redacted`.
    pub fn one_field_with(kind: &str, name: &str, redacted: bool) -> Arc<CompactPlan> {
        let encoding = format!(
            r#"{{"definition_id":"def_1","event_name":"done","fields":[{{"name":{},"type":"{kind}"}}],"kind":"event","output_id":"out_1","severity":"INFO","static":[],"version":1}}"#,
            json!(name)
        );
        let id = EncodingDefinition::from_json(encoding.as_bytes())
            .unwrap()
            .encoding_id_hex();
        let attributes = vec![(name.to_owned(), json!({"field": "v"}))];
        let mut source = source(&attributes, &[], &id);
        source.encoding = encoding.as_bytes();
        let field = |key: &str| key == name;
        if redacted {
            source.redacted = &field;
        }
        Arc::new(CompactPlan::prepare(&source, &resource()).unwrap())
    }

    fn ring_bytes(record: &impl RingRecord) -> Vec<u8> {
        let mut out = vec![0; record.encoded_len()];
        assert!(record.write(7, &mut out));
        out
    }

    #[test]
    fn a_single_record_writes_the_bytes_an_owned_capture_writes() {
        let cases: [(&str, SafeValue, FieldRef<'_>); 4] = [
            ("int", SafeValue::Int(-3), FieldRef::Int(-3)),
            ("bool", SafeValue::Bool(true), FieldRef::Bool(true)),
            (
                "float",
                SafeValue::Float(struct_capture_core::FiniteF64::new(2.5).unwrap()),
                FieldRef::Float(2.5),
            ),
            (
                "string",
                SafeValue::Str("héllo".into()),
                FieldRef::Str("héllo"),
            ),
        ];
        for (kind, value, field) in cases {
            let plan = one_field(kind);
            let owned = plan
                .capture("def_1", Some("ovl_1"), 4, (0, 0, 0), |_| Some(Ok(&value)))
                .unwrap()
                .with_capture_time(99);
            let single = plan.single("def_1", Some("ovl_1"), 4, 99, field).unwrap();
            assert_eq!(ring_bytes(&owned), ring_bytes(&single), "{kind}");
        }
        let plan = one_field("string");
        let owned = plan
            .capture_cut(
                "def_1",
                None,
                1,
                (0, 0, 0, None),
                |_| Some(Err(ValueIssue::LimitExceeded)),
                |_| Some("ab"),
            )
            .unwrap()
            .with_capture_time(5);
        let single = plan
            .single("def_1", None, 1, 5, FieldRef::Truncated("ab"))
            .unwrap();
        assert_eq!(ring_bytes(&owned), ring_bytes(&single));
        let owned = plan
            .capture("def_1", None, 1, (0, 0, 0), |_| Some(Err(ValueIssue::Null)))
            .unwrap()
            .with_capture_time(5);
        let single = plan
            .single("def_1", None, 1, 5, FieldRef::Absent(FieldState::Null))
            .unwrap();
        assert_eq!(ring_bytes(&owned), ring_bytes(&single));
    }

    #[test]
    fn a_single_record_refuses_what_its_field_cannot_hold() {
        let plan = one_field("int");
        assert!(plan.single("def_2", None, 1, 1, FieldRef::Int(1)).is_none());
        assert!(plan
            .single("def_1", None, 1, 1, FieldRef::Bool(true))
            .is_none());
        assert!(plan
            .single("def_1", None, 1, 1, FieldRef::Str("1"))
            .is_none());
        let long = "o".repeat(MAX_OVERLAY_ID_BYTES + 1);
        assert!(plan
            .single("def_1", Some(&long), 1, 1, FieldRef::Int(1))
            .is_none());
        let text = "x".repeat(MAX_STRING_CHARS + 1);
        let strings = one_field("string");
        assert!(strings
            .single("def_1", None, 1, 1, FieldRef::Str(&text))
            .is_none());
        assert!(strings
            .single(
                "def_1",
                None,
                1,
                1,
                FieldRef::Str(&text[..MAX_STRING_CHARS])
            )
            .is_some());
        // The codec carries finite floats only, as the owned capture's `FiniteF64` does.
        let floats = one_field("float");
        assert!(floats
            .single("def_1", None, 1, 1, FieldRef::Float(1.5))
            .is_some());
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(floats
                .single("def_1", None, 1, 1, FieldRef::Float(value))
                .is_none());
        }
        // A plan of several fields has no single record.
        assert!(super::tests::plan()
            .single("def_1", None, 1, 1, FieldRef::Int(1))
            .is_none());
    }

    /// A redacted field is sent `redacted` from a single record too, whatever the caller holds:
    /// a value of the field's type and one it could not hold alike, and neither is written.
    #[test]
    fn a_single_record_of_a_redacted_field_is_sent_redacted_whatever_it_holds() {
        let plan = one_field_with("int", "f", true);
        for field in [FieldRef::Int(7_654_321), FieldRef::Str("secret-value")] {
            let record = plan
                .single("def_1", None, 1, 1, field)
                .expect("redacted, not refused");
            let bytes = ring_bytes(&record);
            assert!(!bytes.windows(12).any(|w| w == b"secret-value"));
            assert!(!bytes.windows(8).any(|w| w == 7_654_321_i64.to_le_bytes()));
            assert_eq!(
                decoded_states(&plan, &record).as_deref(),
                Some(r#"{"f":"redacted"}"#)
            );
            assert_eq!(decoded_string(&plan, &record, "f"), None);
        }
    }

    /// A single record's field state is held to the same bound as an owned capture's, to the
    /// byte: with a 4,082-byte name, "missing" is exactly 4,096 bytes of JSON and is sent,
    /// "type_mismatch" is over it and refused.
    #[test]
    fn a_single_records_field_state_is_held_to_the_metadata_bound() {
        let name = "n".repeat(4082);
        let plan = one_field_with("int", &name, false);
        assert!(!plan.states_always_fit);
        let missing = plan
            .single("def_1", None, 1, 1, FieldRef::Absent(FieldState::Missing))
            .expect("exactly the bound is carried");
        let states = decoded_states(&plan, &missing).unwrap();
        assert_eq!(states.len(), MAX_METADATA_BYTES);
        assert_eq!(states, format!(r#"{{"{name}":"missing"}}"#));
        assert!(plan
            .single(
                "def_1",
                None,
                1,
                1,
                FieldRef::Absent(FieldState::TypeMismatch)
            )
            .is_none());
    }

    /// A kept start of exactly `MAX_STRING_CHARS` bytes is sent marked truncated; one byte more
    /// is refused.
    #[test]
    fn a_single_records_kept_start_is_held_to_the_string_bound() {
        let plan = one_field("string");
        let text = "y".repeat(MAX_STRING_CHARS + 1);
        let kept = plan
            .single(
                "def_1",
                None,
                1,
                1,
                FieldRef::Truncated(&text[..MAX_STRING_CHARS]),
            )
            .expect("the bound is carried");
        assert_eq!(
            decoded_states(&plan, &kept).as_deref(),
            Some(r#"{"f":"truncated"}"#)
        );
        assert_eq!(
            decoded_string(&plan, &kept, "f").as_deref(),
            Some(&text[..MAX_STRING_CHARS])
        );
        assert!(plan
            .single("def_1", None, 1, 1, FieldRef::Truncated(&text))
            .is_none());
    }

    #[test]
    fn a_full_batch_carries_no_definition_entry_without_a_record() {
        let (first, second) = (plan(), plan());
        let all: Vec<CompactRecord> = (0..400).map(|i| big_record(&first, i)).collect();
        let borrowed: Vec<&CompactRecord> = all.iter().collect();
        let Encoded::Batch { taken: fits, .. } =
            encode_owned(&resource(), [1; 16], 0, [2; 16], &borrowed)
        else {
            panic!("the batch must encode");
        };
        // The record after the last one that fits belongs to another binding. Its entry is
        // small enough to be added before its record is refused.
        let other = big_record(&second, 0);
        let mut records: Vec<&CompactRecord> = all.iter().take(fits).collect();
        records.push(&other);
        let Encoded::Batch { body, taken, .. } =
            encode_owned(&resource(), [1; 16], 0, [2; 16], &records)
        else {
            panic!("the batch must encode");
        };
        assert_eq!(taken, fits);
        // Ingest looks up every entry in the table. There is exactly one.
        let lookups = std::sync::atomic::AtomicUsize::new(0);
        let definition = event_definition(&first);
        let decoded = crate::event_compact::rebuild_batch(&body, &|_| {
            lookups.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Some(definition.clone())
        })
        .unwrap();
        assert_eq!(decoded.record_count, fits);
        assert_eq!(lookups.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn a_binding_is_eligible_only_when_it_emits_exactly_what_the_encoding_describes() {
        let (attributes, code, id) = (attributes(), code(), encoding_id());
        let resource = resource();
        let prepared = |change: &dyn Fn(&mut PlanSource<'_>)| {
            let mut source = source(&attributes, &code, &id);
            change(&mut source);
            CompactPlan::prepare(&source, &resource).is_some()
        };
        assert!(prepared(&|_| ()));
        // Each of these prepares no plan, and none of them is an error.
        // A redacted static is omitted; a redacted code key is replaced with `[REDACTED]`.
        assert!(!prepared(&|s| s.redacted = &|key| key == "region"));
        assert!(!prepared(
            &|s| s.redacted = &|key| key == "code.function.name"
        ));
        // A redacted field goes compact, with the `redacted` state.
        assert!(prepared(&|s| s.redacted = &|key| key == "label"));
        assert!(!prepared(&|s| s.length_limit = 64));
        assert!(!prepared(&|s| s.length_limit = 8192));
        assert!(!prepared(&|s| s.count_limit = 64));
        assert!(!prepared(&|s| s.definition_id = "def_2"));
        assert!(!prepared(&|s| s.output = "out_2"));
        assert!(!prepared(&|s| s.name = "other"));
        assert!(!prepared(&|s| s.severity = "WARN"));
        assert!(!prepared(&|s| s.encoding = b"{}"));
        assert!(!prepared(&|s| s.encoding = b"not json"));
        assert!(!prepared(&|s| s.encoding_id = "0000"));
        let cases: [Vec<(String, Json)>; 5] = [
            attributes[..2].to_vec(),
            [attributes.clone(), vec![("extra".into(), json!(1))]].concat(),
            vec![
                attributes[0].clone(),
                attributes[1].clone(),
                ("region".into(), json!("eu")),
            ],
            vec![
                ("count".into(), json!(1)),
                attributes[1].clone(),
                attributes[2].clone(),
            ],
            vec![
                attributes[0].clone(),
                attributes[1].clone(),
                ("region".into(), json!(["us"])),
            ],
        ];
        for changed in &cases {
            assert!(CompactPlan::prepare(&source(changed, &code, &id), &resource).is_none());
        }
        let foreign = vec![("code.namespace".into(), json!("app"))];
        assert!(CompactPlan::prepare(&source(&attributes, &foreign, &id), &resource).is_none());
    }

    #[test]
    fn a_resource_the_format_cannot_carry_has_no_compact_path_and_one_type_arrays_go_compact() {
        let prepared =
            |value: Json| CompactResource::prepare(&[("key".into(), value)], "").is_some();
        assert!(prepared(json!("text")) && prepared(json!(1)) && prepared(json!(1.5)));
        assert!(prepared(json!(true)));
        // Arrays whose elements share one type, as OpenTelemetry's do; an empty one too.
        assert!(prepared(json!(["a", "b"])) && prepared(json!([1, 2])) && prepared(json!([])));
        assert!(!prepared(json!(["a", 1])));
        assert!(!prepared(json!([["nested"]])));
        assert!(!prepared(json!(u64::MAX)));
        assert!(!prepared(json!("x".repeat(MAX_STRING_CHARS + 1))));
        assert!(!prepared(json!(null)));
    }

    #[test]
    fn capture_keeps_values_and_reasons_and_refuses_what_a_field_cannot_hold() {
        let plan = plan();
        let (count, label) = (SafeValue::Int(7), SafeValue::Str("seven".into()));
        let captured = plan
            .capture("def_1", Some("ovl"), 3, (9, 8, 1), |name| match name {
                "n" => Some(Ok(&count)),
                "text" => Some(Err(ValueIssue::BlockedRead)),
                _ => None,
            })
            .unwrap();
        assert!(matches!(captured.fields[0], Field::Int(7)));
        assert!(matches!(
            captured.fields[1],
            Field::Absent(FieldState::BlockedRead)
        ));
        assert_eq!(captured.overlay.as_deref(), Some("ovl"));
        assert_eq!(captured.trace.unwrap().flags, 1);
        let missing = plan.capture("def_1", None, 3, (0, 0, 0), |_| None).unwrap();
        assert!(missing
            .fields
            .iter()
            .all(|field| matches!(field, Field::Absent(FieldState::Missing))));
        // Per-record fallbacks: another definition, a value of the wrong type, a context the
        // format cannot express, an overlay ID past the bound.
        assert!(plan
            .capture("def_2", None, 3, (0, 0, 0), |_| None)
            .is_none());
        assert!(plan
            .capture("def_1", None, 3, (0, 0, 0), |_| Some(Ok(&label)))
            .is_none());
        let long = SafeValue::Str("x".repeat(MAX_STRING_CHARS + 1).into());
        assert!(plan
            .capture("def_1", None, 3, (0, 0, 0), |name| match name {
                "n" => Some(Ok(&count)),
                _ => Some(Ok(&long)),
            })
            .is_none());
        assert!(plan
            .capture("def_1", None, 3, (0, 5, 0), |_| None)
            .is_none());
        assert!(plan
            .capture("def_1", None, 3, (0, 0, 1), |_| None)
            .is_none());
        assert!(plan
            .capture("def_1", None, 3, (1, 0, 256), |_| None)
            .is_none());
        let long = "o".repeat(MAX_OVERLAY_ID_BYTES + 1);
        assert!(plan
            .capture("def_1", Some(&long), 3, (0, 0, 0), |_| None)
            .is_none());
        // A second overlay on the same binding gets its own ID, not the remembered one.
        let other = plan
            .capture("def_1", Some("ovl_2"), 3, (0, 0, 0), |_| None)
            .unwrap();
        assert_eq!(other.overlay.as_deref(), Some("ovl_2"));
    }

    /// A plan with one field per name, all read from the capture `n`.
    fn wide_plan(names: &[String]) -> Arc<CompactPlan> {
        let fields: Vec<String> = names
            .iter()
            .map(|name| format!(r#"{{"name":{},"type":"int"}}"#, json!(name)))
            .collect();
        let encoding = format!(
            r#"{{"definition_id":"def_1","event_name":"done","fields":[{}],"kind":"event","output_id":"out_1","severity":"INFO","static":[],"version":1}}"#,
            fields.join(",")
        );
        let id = EncodingDefinition::from_json(encoding.as_bytes())
            .unwrap()
            .encoding_id_hex();
        let attributes: Vec<(String, Json)> = names
            .iter()
            .map(|name| (name.clone(), json!({"field": "n"})))
            .collect();
        let mut source = source(&attributes, &[], &id);
        source.encoding = encoding.as_bytes();
        Arc::new(CompactPlan::prepare(&source, &resource()).unwrap())
    }

    /// The decoded `struct.capture.field_states` text of a one-record batch, if it has one.
    #[cfg(test)]
    fn decoded_states(plan: &Arc<CompactPlan>, record: &impl RingRecord) -> Option<String> {
        decoded_string(plan, record, "struct.capture.field_states")
    }

    /// One attribute of the record as the consumer rebuilds it, when it is a string.
    #[cfg(test)]
    fn decoded_string(
        plan: &Arc<CompactPlan>,
        record: &impl RingRecord,
        key: &str,
    ) -> Option<String> {
        let bytes = ring_bytes(record);
        let views = [BatchRecord::Event(
            plan.as_ref(),
            RecordView::parse(&bytes).unwrap(),
        )];
        let Encoded::Batch { body, taken: 1, .. } = encode_batch(
            &resource(),
            [1; 16],
            0,
            [2; 16],
            &views,
            &Trailer::default(),
        ) else {
            panic!("a queued record must always encode");
        };
        let definition = event_definition(plan);
        let decoded =
            crate::event_compact::rebuild_batch(&body, &|_| Some(definition.clone())).unwrap();
        use opentelemetry_proto::tonic::{
            collector::logs::v1::ExportLogsServiceRequest, common::v1::any_value::Value as Any,
        };
        use prost::Message;
        let request = ExportLogsServiceRequest::decode(decoded.otlp.as_slice()).unwrap();
        let record = &request.resource_logs[0].scope_logs[0].log_records[0];
        let states = record
            .attributes
            .iter()
            .find(|attribute| attribute.key == key)?;
        match states.value.as_ref()?.value.as_ref()? {
            Any::StringValue(text) => Some(text.clone()),
            _ => None,
        }
    }

    #[test]
    fn a_redacted_field_goes_compact_marked_redacted_and_left_out() {
        let (attributes, code, id) = (attributes(), code(), encoding_id());
        let mut source = source(&attributes, &code, &id);
        source.redacted = &|key| key == "label";
        let plan = Arc::new(CompactPlan::prepare(&source, &resource()).unwrap());
        let count = SafeValue::Int(3);
        let record = plan
            .capture("def_1", None, 1, (0, 0, 0), |name| match name {
                "n" => Some(Ok(&count)),
                other => panic!("a redacted field was read: {other}"),
            })
            .unwrap();
        assert_eq!(
            decoded_states(&plan, &record).as_deref(),
            Some(r#"{"label":"redacted"}"#)
        );
        assert_eq!(decoded_string(&plan, &record, "label"), None);
        assert_eq!(
            decoded_string(&plan, &record, "region").as_deref(),
            Some("us")
        );
    }

    #[test]
    fn a_redacted_static_code_key_or_struct_metadata_key_prepares_no_plan() {
        // The OTLP form leaves a redacted static out and writes "[REDACTED]" for code and
        // Struct's own keys; the compact plan carries none of them, so it takes no such binding.
        let (attributes, code, id) = (attributes(), code(), encoding_id());
        for key in [
            "region",
            "code.function.name",
            "struct.capture.metadata_version",
            "struct.capture.refs",
            "struct.capture.field_states",
            "log.record.uid",
        ] {
            let mut source = source(&attributes, &code, &id);
            let matches = move |candidate: &str| candidate == key;
            source.redacted = &matches;
            assert!(
                CompactPlan::prepare(&source, &resource()).is_none(),
                "{key}"
            );
        }
    }

    #[test]
    fn a_static_longer_than_the_attribute_bound_prepares_no_plan() {
        // 1,500 characters, 4,500 bytes: the OTLP form cuts it at 4,096 bytes and marks it.
        assert!(prepared_in(&"東".repeat(1500)).is_none());
        assert!(prepared_in(&"東".repeat(1365)).is_some());
    }

    #[test]
    fn a_string_that_is_not_utf8_goes_compact_marked_invalid_string() {
        let plan = plan();
        let count = SafeValue::Int(3);
        let record = plan
            .capture("def_1", None, 1, (0, 0, 0), |name| match name {
                "n" => Some(Ok(&count)),
                _ => Some(Err(ValueIssue::InvalidString)),
            })
            .unwrap();
        assert_eq!(
            decoded_states(&plan, &record).as_deref(),
            Some(r#"{"label":"invalid_string"}"#)
        );
        assert_eq!(decoded_string(&plan, &record, "label"), None);
    }

    #[test]
    fn a_string_cut_at_its_bound_goes_compact_as_its_kept_start_marked_truncated() {
        let plan = plan();
        let (count, start) = (SafeValue::Int(3), "y".repeat(MAX_STRING_CHARS));
        let record = plan
            .capture_cut(
                "def_1",
                None,
                1,
                (0, 0, 0, None),
                |name| match name {
                    "n" => Some(Ok(&count)),
                    _ => Some(Err(ValueIssue::LimitExceeded)),
                },
                |name| (name == "text").then_some(start.as_str()),
            )
            .unwrap();
        assert!(record.truncated());
        // Rebuilt as the OTLP form writes it: the kept start, and the state named.
        assert_eq!(
            decoded_states(&plan, &record).as_deref(),
            Some(r#"{"label":"truncated"}"#)
        );
        assert_eq!(decoded_string(&plan, &record, "label"), Some(start.clone()));
        // A kept start of multi-byte characters, at the bound in bytes, is carried whole.
        let wide = "é".repeat(MAX_STRING_CHARS / 2);
        let record = plan
            .capture_cut(
                "def_1",
                None,
                1,
                (0, 0, 0, None),
                |name| match name {
                    "n" => Some(Ok(&count)),
                    _ => Some(Err(ValueIssue::LimitExceeded)),
                },
                |name| (name == "text").then_some(wide.as_str()),
            )
            .unwrap();
        assert_eq!(decoded_string(&plan, &record, "label"), Some(wide.clone()));
        // A kept start past the bound cannot be carried as one: the event is not captured.
        let over = "y".repeat(MAX_STRING_CHARS + 1);
        assert!(plan
            .capture_cut(
                "def_1",
                None,
                1,
                (0, 0, 0, None),
                |name| match name {
                    "n" => Some(Ok(&count)),
                    _ => Some(Err(ValueIssue::LimitExceeded)),
                },
                |name| (name == "text").then_some(over.as_str()),
            )
            .is_none());
        // With no kept start (a value cut where none is kept), the state stays limit_exceeded.
        let record = plan
            .capture_cut(
                "def_1",
                None,
                1,
                (0, 0, 0, None),
                |name| match name {
                    "n" => Some(Ok(&count)),
                    _ => Some(Err(ValueIssue::LimitExceeded)),
                },
                |_| None,
            )
            .unwrap();
        assert!(!record.truncated());
        assert_eq!(
            decoded_states(&plan, &record).as_deref(),
            Some(r#"{"label":"limit_exceeded"}"#)
        );
    }

    #[test]
    fn field_states_past_their_bound_are_not_captured_before_the_record_is_queued() {
        // Sixteen attributes of one null capture, with 1,200-character names: 19,361 bytes of
        // JSON, which the OTLP form leaves out altogether.
        let wide: Vec<String> = (0..16)
            .map(|i| format!("{i:02}{}", "a".repeat(1198)))
            .collect();
        let plan = wide_plan(&wide);
        assert!(!plan.states_always_fit);
        let value = SafeValue::Int(7);
        assert!(plan
            .capture("def_1", None, 1, (0, 0, 0), |_| Some(Ok(&value)))
            .is_some());
        assert!(plan
            .capture("def_1", None, 1, (0, 0, 0), |_| Some(Err(ValueIssue::Null)))
            .is_none());

        // The bound a record is held to is the attribute length limit, because the OTLP form
        // cuts the attribute there. The measure is the codec's own, to the byte: four names
        // sized so that "missing" on every field is exactly 4,096 bytes of JSON, and
        // "type_mismatch", six bytes longer per field, is over it.
        // Entry: name + 2 quotes + colon + 2 quotes + comma = name + 6.
        let names: Vec<String> = [1010, 1011, 1011, 1011]
            .iter()
            .enumerate()
            .map(|(i, length)| format!("{i:02}{}", "b".repeat(length - 2)))
            .collect();
        let plan = wide_plan(&names);
        assert!(!plan.states_always_fit);
        let at_bound = plan
            .capture("def_1", None, 1, (0, 0, 0), |_| {
                Some(Err(ValueIssue::Missing))
            })
            .expect("exactly the bound is carried");
        let states = decoded_states(&plan, &at_bound).unwrap();
        assert_eq!(states.len(), MAX_METADATA_BYTES);
        assert_eq!(MAX_METADATA_BYTES, 4096);
        assert!(plan
            .capture("def_1", None, 1, (0, 0, 0), |_| Some(Err(
                ValueIssue::TypeMismatch
            )))
            .is_none());
        // Identifiers too long for the refs to be emitted whole prepare no plan at all.
        let (attributes, code, id) = (attributes(), code(), encoding_id());
        let mut long = source(&attributes, &code, &id);
        let observation = "o".repeat(MAX_METADATA_BYTES);
        long.observation = &observation;
        assert!(CompactPlan::prepare(&long, &resource()).is_none());
        // Escapes are counted as the codec writes them.
        assert_eq!(
            json_string_bytes("a\"b\\c\n\u{1}é🚀"),
            2 + 1 + 2 + 1 + 2 + 1 + 2 + 6 + 2 + 4
        );

        // An ordinary plan never measures anything: its worst case is far below the bound.
        let ordinary = super::tests::plan();
        assert!(ordinary.states_always_fit);
        let all_absent = ordinary
            .capture("def_1", None, 1, (0, 0, 0), |_| {
                Some(Err(ValueIssue::LimitExceeded))
            })
            .unwrap();
        assert_eq!(
            decoded_states(&ordinary, &all_absent).unwrap(),
            r#"{"count":"limit_exceeded","label":"limit_exceeded"}"#
        );
    }

    #[test]
    fn a_batch_gives_each_provenance_its_own_entry_and_decodes_in_order() {
        let plan = plan();
        let overlay = plan
            .capture("def_1", Some("ovl"), 2, (0, 0, 0), |_| None)
            .unwrap();
        let records = [
            record(&plan, 1, 1),
            record(&plan, 2, 2),
            overlay,
            record(&plan, 3, 1),
        ];
        let borrowed: Vec<&CompactRecord> = records.iter().collect();
        let Encoded::Batch { body, taken, .. } =
            encode_owned(&resource(), [1; 16], 5, [2; 16], &borrowed)
        else {
            panic!("the batch must encode");
        };
        assert_eq!(taken, 4);
        let definition = event_definition(&plan);
        let decoded =
            crate::event_compact::rebuild_batch(&body, &|_| Some(definition.clone())).unwrap();
        assert_eq!((decoded.record_count, decoded.sequence), (4, 5));
        assert_eq!(decoded.stream_id, [1; 16]);
        // Three entries: revision 1, revision 2, and the overlay at revision 2.
        let text = String::from_utf8_lossy(&decoded.otlp);
        assert_eq!(text.matches(r#""publication_revision":1"#).count(), 2);
        assert_eq!(text.matches(r#""publication_revision":2"#).count(), 2);
        assert_eq!(text.matches(r#""overlay_id":"ovl""#).count(), 1);
    }

    #[test]
    fn a_full_batch_stops_at_the_record_that_does_not_fit() {
        let plan = plan();
        let big = SafeValue::Str("y".repeat(4000).into());
        let count = SafeValue::Int(1);
        let records: Vec<CompactRecord> = (0..400)
            .map(|_| {
                plan.capture("def_1", None, 1, (0, 0, 0), |name| match name {
                    "n" => Some(Ok(&count)),
                    _ => Some(Ok(&big)),
                })
                .unwrap()
            })
            .collect();
        let borrowed: Vec<&CompactRecord> = records.iter().collect();
        let Encoded::Batch { body, taken, .. } =
            encode_owned(&resource(), [1; 16], 0, [2; 16], &borrowed)
        else {
            panic!("the batch must encode");
        };
        // 400 records of 4 kB pass the 1 MiB batch limit; the batch holds what fits.
        assert!(taken > 200 && taken < 400, "{taken}");
        assert!(body.len() <= struct_observation_codec::MAX_BATCH_BYTES);
        let definition = event_definition(&plan);
        let decoded =
            crate::event_compact::rebuild_batch(&body, &|_| Some(definition.clone())).unwrap();
        assert_eq!(decoded.record_count, taken);
    }

    /// A span creator's encoding: one string field, a literal name, a static.
    pub const SPAN_CREATOR: &str = r#"{"definition_id":"def_1","fields":[{"name":"job.id","type":"string"}],"kind":"span","output_id":"out_span","span_kind":"consumer","span_name":{"literal":"job.run"},"static":[{"name":"region","type":"string","value":"us"}],"version":1}"#;
    /// A span update's encoding: a captured name and a count.
    pub const SPAN_UPDATE: &str = r#"{"definition_id":"def_1","fields":[{"name":"struct.span.name","type":"string"},{"name":"retries","type":"int"}],"kind":"span","output_id":"out_update","span_kind":null,"span_name":{"field":"struct.span.name"},"static":[],"version":1}"#;

    /// A span output's plan, bound to Observation `obs` at the usual code location.
    pub fn span_plan(encoding: &str) -> Arc<CompactPlan> {
        let encoding = SpanEncoding::from_json(encoding.as_bytes()).unwrap();
        Arc::new(CompactPlan::span(Arc::new(encoding), "obs", &code(), &|_| false).unwrap())
    }

    /// A contribution's values for a span plan, by field name; a field not named is missing.
    pub fn contribution(
        plan: &CompactPlan,
        revision: u64,
        overlay: Option<&str>,
        values: &[(&str, Result<&SafeValue, ValueIssue>)],
    ) -> Vec<u8> {
        let fields = plan.definition.span().expect("a span plan").fields();
        crate::span_record::encode_contribution(
            revision,
            overlay,
            fields,
            &[],
            |name| {
                values
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| *value)
            },
            |_| None,
        )
        .unwrap()
    }

    /// The link attributes every test span carries: one of each type.
    pub fn link_attributes() -> Vec<(String, crate::span_record::AttributeValue)> {
        use crate::span_record::AttributeValue as Link;
        vec![
            ("peer".into(), Link::Str("queue-a".into())),
            ("hops".into(), Link::Int(-3)),
            ("weight".into(), Link::Float(0.5)),
            ("direct".into(), Link::Bool(true)),
        ]
    }

    pub const SPAN_START_NS: u64 = 1_700_000_000_000_000_000;

    /// An ended span's ring bytes: trace `trace_id`, span 0x0a0b, parent 0x0c, ended with an
    /// error status saying `status`, one link, and each contribution as (plan slot, completion,
    /// values).
    pub fn span_bytes(trace_id: u128, status: &str, contributions: &[(u32, u8, &[u8])]) -> Vec<u8> {
        use crate::span_record::{LinkRecord, SpanRecord};
        let attributes = link_attributes();
        SpanRecord {
            trace_id,
            span_id: 0x0a0b,
            parent_span_id: Some(0x0c),
            flags: 0x301,
            trace_state: "vendor=1",
            start_unix_ns: SPAN_START_NS,
            duration_ns: 2_500,
            status_code: 2,
            status_message: status,
            completion: 0,
            links: vec![LinkRecord {
                trace_id: 0x77,
                span_id: 0x88,
                trace_state: "other=2",
                flags: 0x101,
                attributes: &attributes,
            }],
            contributions: contributions.to_vec(),
        }
        .encode()
        .unwrap()
    }

    #[test]
    fn a_batch_carries_events_and_spans_in_ring_order_and_every_field_decodes() {
        use struct_observation_codec::format2::{decode_event, decode_span, parse, AttributeView};
        let event_plan = plan();
        let (creator, update) = (span_plan(SPAN_CREATOR), span_plan(SPAN_UPDATE));
        let (count, label) = (SafeValue::Int(4), SafeValue::Str("x".into()));
        let inside = event_plan
            .capture_cut(
                "def_1",
                None,
                1,
                (0x1234, 0x56, 1, Some([7; 8])),
                |name| match name {
                    "n" => Some(Ok(&count)),
                    "text" => Some(Ok(&label)),
                    _ => None,
                },
                |_| None,
            )
            .unwrap();
        let outside = record(&event_plan, 5, 1);
        let events: Vec<Vec<u8>> = [&inside, &outside]
            .iter()
            .map(|record| {
                let mut out = vec![0; record.encoded_len()];
                assert!(record.write(0, &mut out));
                out
            })
            .collect();
        let (job, name, retries) = (
            SafeValue::Str("job-1".into()),
            SafeValue::Str("retry".into()),
            SafeValue::Int(2),
        );
        // Two plans at different revisions, the update's under an overlay; one field is null.
        let first = contribution(&creator, 3, None, &[("job.id", Ok(&job))]);
        let second = contribution(
            &update,
            5,
            Some("ovl"),
            &[
                ("struct.span.name", Ok(&name)),
                ("retries", Err(ValueIssue::Null)),
            ],
        );
        let third = contribution(&update, 5, Some("ovl"), &[("retries", Ok(&retries))]);
        let span = span_bytes(0x1234, "failed", &[(1, 0, &first), (2, 1, &second)]);
        // A second span whose contributions share both entries of the first.
        let again = span_bytes(0x9999, "", &[(1, 2, &first), (2, 3, &third)]);
        let span_plans = [Arc::clone(&creator), Arc::clone(&update)];
        let records = vec![
            BatchRecord::Event(&event_plan, RecordView::parse(&events[0]).unwrap()),
            BatchRecord::Span(SpanView::parse(&span).unwrap(), &span_plans),
            BatchRecord::Span(SpanView::parse(&again).unwrap(), &span_plans),
            BatchRecord::Event(&event_plan, RecordView::parse(&events[1]).unwrap()),
        ];
        let Encoded::Batch { body, taken, .. } = encode_batch(
            &resource(),
            [1; 16],
            0,
            [2; 16],
            &records,
            &Trailer::default(),
        ) else {
            panic!("the batch must encode");
        };
        assert_eq!(taken, 4);
        let batch = parse(&body).unwrap();
        assert_eq!(
            batch.records.iter().map(|r| r.kind).collect::<Vec<_>>(),
            [
                RecordKind::Event,
                RecordKind::Span,
                RecordKind::Span,
                RecordKind::Event
            ]
        );
        // One entry per distinct (plan, revision, overlay): the event's, the creator's at
        // revision 3, the update's at revision 5 under its overlay.
        assert_eq!(batch.entries.len(), 3);

        let event = decode_event(&batch, batch.records[0].body).unwrap();
        assert_eq!(event.enclosing_span_id, Some([7; 8]));
        assert_eq!(
            event.trace,
            Some(TraceContext {
                trace_id: 0x1234u128.to_be_bytes(),
                span_id: 0x56u64.to_be_bytes(),
                flags: 1,
            })
        );
        assert_eq!(
            event.fields,
            [
                FieldValue::Value(Value::Int(4)),
                FieldValue::Value(Value::Str("x"))
            ]
        );
        assert_eq!(batch.entries[event.slot as usize].kind, RecordKind::Event);
        let last = decode_event(&batch, batch.records[3].body).unwrap();
        assert_eq!((last.enclosing_span_id, last.trace), (None, None));
        assert_eq!(last.slot, event.slot);

        let decoded = decode_span(&batch, batch.records[1].body).unwrap();
        assert_eq!(decoded.trace_id, 0x1234u128.to_be_bytes());
        assert_eq!(decoded.span_id, 0x0a0bu64.to_be_bytes());
        assert_eq!(decoded.parent_span_id, Some(0x0cu64.to_be_bytes()));
        assert_eq!(decoded.flags, 0x301);
        assert_eq!(decoded.trace_state, "vendor=1");
        assert_eq!(
            (decoded.start_unix_nano, decoded.duration_ns),
            (SPAN_START_NS, 2_500)
        );
        assert_eq!(decoded.status_code, StatusCode::Error);
        assert_eq!(decoded.status_message, "failed");
        assert_eq!(decoded.completion, Completion::Ended);
        let [link] = decoded.links.as_slice() else {
            panic!("one link");
        };
        assert_eq!(link.trace_id, 0x77u128.to_be_bytes());
        assert_eq!(link.span_id, 0x88u64.to_be_bytes());
        assert_eq!((link.trace_state, link.flags), ("other=2", 0x101));
        assert_eq!(
            link.attributes.iter().collect::<Vec<_>>(),
            [
                ("peer", AttributeView::Scalar(Value::Str("queue-a"))),
                ("hops", AttributeView::Scalar(Value::Int(-3))),
                ("weight", AttributeView::Scalar(Value::Float(0.5))),
                ("direct", AttributeView::Scalar(Value::Bool(true))),
            ]
        );
        let [made, updated] = decoded.contributions.as_slice() else {
            panic!("two contributions");
        };
        assert_eq!(made.completion, Completion::Ended);
        assert_eq!(made.fields, [FieldValue::Value(Value::Str("job-1"))]);
        assert_eq!(updated.completion, Completion::Stopped);
        assert_eq!(
            updated.fields,
            [
                FieldValue::Value(Value::Str("retry")),
                FieldValue::Unusable(FieldState::Null)
            ]
        );
        // Each contribution's entry: its output's encoding, its own revision and overlay, and
        // the binding's code location.
        for (contribution, plan, revision, overlay) in [
            (made, &creator, 3, None),
            (updated, &update, 5, Some("ovl")),
        ] {
            let entry = &batch.entries[contribution.slot as usize];
            assert_eq!(entry.kind, RecordKind::Span);
            assert_eq!(entry.encoding_id, plan.encoding_id());
            assert_eq!(
                entry.signature().collect::<Vec<_>>(),
                plan.definition.span().unwrap().signature()
            );
            let binding = &entry.binding;
            assert_eq!(binding.observation_id, "obs");
            assert_eq!(
                (binding.overlay_id, binding.publication_revision),
                (overlay, revision)
            );
            assert_eq!(
                (
                    binding.code_function_name,
                    binding.code_file_path,
                    binding.code_line_number
                ),
                (Some("app.run"), Some("/app/run.py"), Some(7))
            );
        }
        let shared = decode_span(&batch, batch.records[2].body).unwrap();
        assert_eq!(shared.trace_id, 0x9999u128.to_be_bytes());
        assert_eq!(
            shared
                .contributions
                .iter()
                .map(|c| (c.slot, c.completion))
                .collect::<Vec<_>>(),
            [
                (made.slot, Completion::Expired),
                (updated.slot, Completion::Shutdown)
            ]
        );
        assert_eq!(
            shared.contributions[1].fields,
            [
                FieldValue::Unusable(FieldState::Missing),
                FieldValue::Value(Value::Int(2))
            ]
        );
    }

    #[test]
    fn a_span_the_codec_refuses_ends_the_batch_and_alone_is_unencodable() {
        let event_plan = plan();
        let creator = span_plan(SPAN_CREATOR);
        let job = SafeValue::Str("job-1".into());
        let values = contribution(&creator, 1, None, &[("job.id", Ok(&job))]);
        // A trace ID of all zero: the codec refuses the span whatever the batch.
        let refused = span_bytes(0, "", &[(0, 0, &values)]);
        let event = record(&event_plan, 1, 1);
        let mut event_bytes = vec![0; event.encoded_len()];
        assert!(event.write(0, &mut event_bytes));
        let plans = [Arc::clone(&creator)];
        let encode = |records: &[BatchRecord<'_, '_>]| {
            encode_batch(
                &resource(),
                [1; 16],
                0,
                [2; 16],
                records,
                &Trailer::default(),
            )
        };
        let after_an_event = [
            BatchRecord::Event(&event_plan, RecordView::parse(&event_bytes).unwrap()),
            BatchRecord::Span(SpanView::parse(&refused).unwrap(), &plans),
        ];
        let Encoded::Batch { body, taken, .. } = encode(&after_an_event) else {
            panic!("the event's batch must encode");
        };
        assert_eq!(taken, 1);
        // The span's entry, added before the span was refused, was built out again.
        let parsed = struct_observation_codec::format2::parse(&body).unwrap();
        assert_eq!(parsed.entries.len(), 1);
        assert_eq!(parsed.entries[0].kind, RecordKind::Event);
        let alone = [BatchRecord::Span(
            SpanView::parse(&refused).unwrap(),
            &plans,
        )];
        assert!(matches!(encode(&alone), Encoded::Unencodable));
        // A contribution naming an event plan is a fault too, never a batch.
        let wrong = [Arc::clone(&event_plan)];
        let good = span_bytes(1, "", &[(0, 0, &values)]);
        let mismatched = [BatchRecord::Span(SpanView::parse(&good).unwrap(), &wrong)];
        assert!(matches!(encode(&mismatched), Encoded::Unencodable));
    }

    #[test]
    fn a_span_plan_reads_its_code_location_and_refuses_one_the_format_cannot_carry() {
        let encoding = || Arc::new(SpanEncoding::from_json(SPAN_CREATOR.as_bytes()).unwrap());
        let none = |_: &str| false;
        assert!(CompactPlan::span(encoding(), "obs", &code(), &none).is_some());
        assert!(CompactPlan::span(encoding(), "obs", &[], &none).is_some());
        let foreign = vec![("code.namespace".into(), json!("app"))];
        assert!(CompactPlan::span(encoding(), "obs", &foreign, &none).is_none());
        let long = vec![(
            "code.file.path".into(),
            json!("p".repeat(MAX_STRING_CHARS + 1)),
        )];
        assert!(CompactPlan::span(encoding(), "obs", &long, &none).is_none());
        // A redacted code key has no state to carry it.
        let function = |key: &str| key == "code.function.name";
        assert!(CompactPlan::span(encoding(), "obs", &code(), &function).is_none());
        // A span plan never captures an event or makes a built-in record.
        let plan = span_plan(SPAN_CREATOR);
        assert!(plan
            .capture("def_1", None, 1, (0, 0, 0), |_| None)
            .is_none());
        assert!(plan.builtin_record(&[]).is_none());
    }

    #[test]
    fn an_all_zero_enclosing_span_is_not_captured() {
        let plan = plan();
        assert!(plan
            .capture_cut(
                "def_1",
                None,
                1,
                (0, 0, 0, Some([0; 8])),
                |_| None,
                |_| None
            )
            .is_none());
        let kept = plan
            .capture_cut(
                "def_1",
                None,
                1,
                (0, 0, 0, Some([1; 8])),
                |_| None,
                |_| None,
            )
            .unwrap();
        let mut out = vec![0; kept.encoded_len()];
        assert!(kept.write(0, &mut out));
        assert_eq!(RecordView::parse(&out).unwrap().enclosing, Some([1; 8]));
    }
}
