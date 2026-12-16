//! A span's record in the compact ring, written when the span ends by the thread holding the
//! interpreter lock (a capture's terminal, the controller's stop, expiry or sweep, explicit
//! shutdown), and read back by the batcher under `taker`, which encodes it with the codec's
//! `add_span`.
//!
//! A span record starts with [`SPAN_MARKER`] where an event record starts with its plan slot, so
//! the batcher tells them apart without a second ring. Each contribution names its output's plan
//! slot, as an event does, and carries its own revision and overlay: the definition-table entry is
//! per output and per binding provenance.
//!
//! Field values use the event record's tags (`event_compact::TAG_*`), so a contribution's fields
//! are encoded once, at capture, into an owned blob the span table keeps until the span ends.
#![forbid(unsafe_code)]

use struct_capture_core::{SafeValue, ValueIssue};
use struct_observation_codec::{FieldState, FieldValue, Value, ValueType};

use crate::event_compact::{TAG_ABSENT, TAG_BOOL, TAG_FLOAT, TAG_INT, TAG_STR, TAG_TRUNCATED};

/// Where an event record has its plan slot. No plan table holds this many slots.
pub const SPAN_MARKER: u32 = u32::MAX;
/// A string's longest kept start, in bytes, as for events.
const MAX_STRING_BYTES: usize = 4096;
const NO_OVERLAY: u16 = u16::MAX;

fn state_byte(state: FieldState) -> u8 {
    match state {
        FieldState::Missing => 1,
        FieldState::Null => 2,
        FieldState::TypeMismatch => 3,
        FieldState::BlockedRead => 4,
        FieldState::LimitExceeded => 5,
        FieldState::Redacted => 6,
        FieldState::InvalidString => 7,
    }
}

fn state_of(byte: u8) -> Option<FieldState> {
    Some(match byte {
        1 => FieldState::Missing,
        2 => FieldState::Null,
        3 => FieldState::TypeMismatch,
        4 => FieldState::BlockedRead,
        5 => FieldState::LimitExceeded,
        6 => FieldState::Redacted,
        7 => FieldState::InvalidString,
        _ => return None,
    })
}

/// One contribution's capture-time values, encoded once: its revision and overlay, then each of
/// its output's fields in the encoding's order. `None` for a value the field can't hold (refused
/// as the capture's fault). A string the read cut at its bound is sent as its kept start, marked
/// `truncated` (decided 2026-11-18, as for events). A field `redacted` marks (by index; a
/// shorter slice marks none past its end) is sent with the `redacted` state, its value never
/// read.
pub fn encode_contribution<'a>(
    revision: u64,
    overlay: Option<&str>,
    fields: &[(String, ValueType)],
    redacted: &[bool],
    read: impl Fn(&str) -> Option<Result<&'a SafeValue, ValueIssue>>,
    cut: impl Fn(&str) -> Option<&'a str>,
) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(fields.len().saturating_mul(10).saturating_add(16));
    out.extend_from_slice(&revision.to_le_bytes());
    match overlay {
        None => out.extend_from_slice(&NO_OVERLAY.to_le_bytes()),
        Some(id) => {
            let len = u16::try_from(id.len())
                .ok()
                .filter(|len| *len != NO_OVERLAY)?;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(id.as_bytes());
        }
    }
    out.extend_from_slice(&u16::try_from(fields.len()).ok()?.to_le_bytes());
    for (index, (key, kind)) in fields.iter().enumerate() {
        if redacted.get(index).copied().unwrap_or(false) {
            out.extend_from_slice(&[TAG_ABSENT, state_byte(FieldState::Redacted)]);
            continue;
        }
        if let Some(start) = cut(key) {
            if *kind != ValueType::String || start.len() > MAX_STRING_BYTES {
                return None;
            }
            put_text(&mut out, TAG_TRUNCATED, start)?;
            continue;
        }
        let state = match read(key) {
            Some(Ok(value)) => {
                match (value, kind) {
                    (SafeValue::Int(v), ValueType::Int) => {
                        out.push(TAG_INT);
                        out.extend_from_slice(&v.to_le_bytes());
                    }
                    (SafeValue::Float(v), ValueType::Float) => {
                        out.push(TAG_FLOAT);
                        out.extend_from_slice(&v.get().to_bits().to_le_bytes());
                    }
                    (SafeValue::Bool(v), ValueType::Bool) => {
                        out.extend_from_slice(&[TAG_BOOL, u8::from(*v)])
                    }
                    (SafeValue::Str(v), ValueType::String) if v.len() <= MAX_STRING_BYTES => {
                        put_text(&mut out, TAG_STR, v)?;
                    }
                    _ => return None,
                }
                continue;
            }
            None | Some(Err(ValueIssue::Missing)) => FieldState::Missing,
            Some(Err(ValueIssue::Null)) => FieldState::Null,
            Some(Err(ValueIssue::TypeMismatch)) => FieldState::TypeMismatch,
            Some(Err(ValueIssue::BlockedRead)) => FieldState::BlockedRead,
            Some(Err(ValueIssue::LimitExceeded)) => FieldState::LimitExceeded,
            Some(Err(ValueIssue::InvalidString)) => FieldState::InvalidString,
        };
        out.extend_from_slice(&[TAG_ABSENT, state_byte(state)]);
    }
    Some(out)
}

fn put_text(out: &mut Vec<u8>, tag: u8, text: &str) -> Option<()> {
    out.push(tag);
    out.extend_from_slice(&u32::try_from(text.len()).ok()?.to_le_bytes());
    out.extend_from_slice(text.as_bytes());
    Some(())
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
        Some(*self.take(1)?.first()?)
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.array()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.array()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.array()?))
    }
    fn text(&mut self, len: usize) -> Option<&'a str> {
        std::str::from_utf8(self.take(len)?).ok()
    }
}

/// A contribution's blob, read back: its revision, overlay and field values.
pub struct ContributionView<'a> {
    pub plan: u32,
    pub completion: u8,
    pub revision: u64,
    pub overlay: Option<&'a str>,
    pub fields: Vec<FieldValue<'a>>,
}

fn parse_contribution(plan: u32, completion: u8, blob: &[u8]) -> Option<ContributionView<'_>> {
    let mut reader = Reader { bytes: blob };
    let revision = reader.u64()?;
    let overlay = match reader.u16()? {
        NO_OVERLAY => None,
        len => Some(reader.text(usize::from(len))?),
    };
    let count = usize::from(reader.u16()?);
    let mut fields = Vec::with_capacity(count);
    for _ in 0..count {
        fields.push(match reader.u8()? {
            TAG_INT => FieldValue::Value(Value::Int(i64::from_le_bytes(reader.array()?))),
            TAG_FLOAT => FieldValue::Value(Value::Float(f64::from_bits(reader.u64()?))),
            TAG_BOOL => FieldValue::Value(Value::Bool(reader.u8()? != 0)),
            TAG_STR => {
                let len = usize::try_from(reader.u32()?).ok()?;
                FieldValue::Value(Value::Str(reader.text(len)?))
            }
            TAG_TRUNCATED => {
                let len = usize::try_from(reader.u32()?).ok()?;
                FieldValue::Truncated(reader.text(len)?)
            }
            TAG_ABSENT => FieldValue::Unusable(state_of(reader.u8()?)?),
            _ => return None,
        });
    }
    reader.bytes.is_empty().then_some(ContributionView {
        plan,
        completion,
        revision,
        overlay,
        fields,
    })
}

/// A link attribute's value. The CPython span table keeps its links' attributes as these.
#[derive(Clone, Debug, PartialEq)]
pub enum AttributeValue {
    Int(i64),
    Float(f64),
    Bool(bool),
    Str(String),
}

impl AttributeValue {
    /// What it adds to a span's stored size.
    pub fn record_bytes(&self) -> usize {
        match self {
            Self::Int(_) | Self::Float(_) => 8,
            Self::Bool(_) => 1,
            Self::Str(value) => value.len(),
        }
    }
}

/// What a span's record holds, borrowed from the ended span.
pub struct SpanRecord<'a> {
    pub trace_id: u128,
    pub span_id: u64,
    pub parent_span_id: Option<u64>,
    pub flags: u32,
    pub trace_state: &'a str,
    pub start_unix_ns: u64,
    pub duration_ns: u64,
    pub status_code: u8,
    pub status_message: &'a str,
    pub completion: u8,
    pub links: Vec<LinkRecord<'a>>,
    /// (plan slot, completion, blob from [`encode_contribution`]).
    pub contributions: Vec<(u32, u8, &'a [u8])>,
}

pub struct LinkRecord<'a> {
    pub trace_id: u128,
    pub span_id: u64,
    pub trace_state: &'a str,
    pub flags: u32,
    pub attributes: &'a [(String, AttributeValue)],
}

impl SpanRecord<'_> {
    /// The record's bytes, or `None` for a length a field can't hold.
    pub fn encode(&self) -> Option<Vec<u8>> {
        let mut out = Vec::with_capacity(128);
        out.extend_from_slice(&SPAN_MARKER.to_le_bytes());
        out.extend_from_slice(&self.trace_id.to_be_bytes());
        out.extend_from_slice(&self.span_id.to_be_bytes());
        match self.parent_span_id {
            None => out.push(0),
            Some(parent) => {
                out.push(1);
                out.extend_from_slice(&parent.to_be_bytes());
            }
        }
        out.extend_from_slice(&self.flags.to_le_bytes());
        put_short(&mut out, self.trace_state)?;
        out.extend_from_slice(&self.start_unix_ns.to_le_bytes());
        out.extend_from_slice(&self.duration_ns.to_le_bytes());
        out.push(self.status_code);
        out.extend_from_slice(&u32::try_from(self.status_message.len()).ok()?.to_le_bytes());
        out.extend_from_slice(self.status_message.as_bytes());
        out.push(self.completion);
        out.push(u8::try_from(self.links.len()).ok()?);
        for link in &self.links {
            out.extend_from_slice(&link.trace_id.to_be_bytes());
            out.extend_from_slice(&link.span_id.to_be_bytes());
            put_short(&mut out, link.trace_state)?;
            out.extend_from_slice(&link.flags.to_le_bytes());
            out.push(u8::try_from(link.attributes.len()).ok()?);
            for (name, value) in link.attributes {
                put_short(&mut out, name)?;
                match value {
                    AttributeValue::Int(v) => {
                        out.push(TAG_INT);
                        out.extend_from_slice(&v.to_le_bytes());
                    }
                    AttributeValue::Float(v) => {
                        out.push(TAG_FLOAT);
                        out.extend_from_slice(&v.to_bits().to_le_bytes());
                    }
                    AttributeValue::Bool(v) => out.extend_from_slice(&[TAG_BOOL, u8::from(*v)]),
                    AttributeValue::Str(v) => put_text(&mut out, TAG_STR, v)?,
                }
            }
        }
        out.extend_from_slice(&u16::try_from(self.contributions.len()).ok()?.to_le_bytes());
        for (plan, completion, blob) in &self.contributions {
            out.extend_from_slice(&plan.to_le_bytes());
            out.push(*completion);
            out.extend_from_slice(&u32::try_from(blob.len()).ok()?.to_le_bytes());
            out.extend_from_slice(blob);
        }
        Some(out)
    }
}

fn put_short(out: &mut Vec<u8>, text: &str) -> Option<()> {
    out.extend_from_slice(&u16::try_from(text.len()).ok()?.to_le_bytes());
    out.extend_from_slice(text.as_bytes());
    Some(())
}

/// A link read back.
pub struct LinkView<'a> {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub trace_state: &'a str,
    pub flags: u32,
    pub attributes: Vec<(&'a str, Value<'a>)>,
}

/// A span record read back from the ring.
pub struct SpanView<'a> {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub parent_span_id: Option<[u8; 8]>,
    pub flags: u32,
    pub trace_state: &'a str,
    pub start_unix_ns: u64,
    pub duration_ns: u64,
    pub status_code: u8,
    pub status_message: &'a str,
    pub completion: u8,
    pub links: Vec<LinkView<'a>>,
    pub contributions: Vec<ContributionView<'a>>,
}

impl<'a> SpanView<'a> {
    /// Whether ring bytes are a span record rather than an event's.
    pub fn is_span(bytes: &[u8]) -> bool {
        bytes.get(..4) == Some(&SPAN_MARKER.to_le_bytes()[..])
    }

    /// `None` for bytes [`SpanRecord::encode`] didn't produce.
    pub fn parse(bytes: &'a [u8]) -> Option<Self> {
        let mut reader = Reader { bytes };
        if reader.u32()? != SPAN_MARKER {
            return None;
        }
        let trace_id = reader.array()?;
        let span_id = reader.array()?;
        let parent_span_id = match reader.u8()? {
            0 => None,
            1 => Some(reader.array()?),
            _ => return None,
        };
        let flags = reader.u32()?;
        let len = usize::from(reader.u16()?);
        let trace_state = reader.text(len)?;
        let start_unix_ns = reader.u64()?;
        let duration_ns = reader.u64()?;
        let status_code = reader.u8()?;
        let len = usize::try_from(reader.u32()?).ok()?;
        let status_message = reader.text(len)?;
        let completion = reader.u8()?;
        let link_count = reader.u8()?;
        let mut links = Vec::with_capacity(usize::from(link_count));
        for _ in 0..link_count {
            let trace_id = reader.array()?;
            let span_id = reader.array()?;
            let len = usize::from(reader.u16()?);
            let trace_state = reader.text(len)?;
            let flags = reader.u32()?;
            let count = reader.u8()?;
            let mut attributes = Vec::with_capacity(usize::from(count));
            for _ in 0..count {
                let len = usize::from(reader.u16()?);
                let name = reader.text(len)?;
                let value = match reader.u8()? {
                    TAG_INT => Value::Int(i64::from_le_bytes(reader.array()?)),
                    TAG_FLOAT => Value::Float(f64::from_bits(reader.u64()?)),
                    TAG_BOOL => Value::Bool(reader.u8()? != 0),
                    TAG_STR => {
                        let len = usize::try_from(reader.u32()?).ok()?;
                        Value::Str(reader.text(len)?)
                    }
                    _ => return None,
                };
                attributes.push((name, value));
            }
            links.push(LinkView {
                trace_id,
                span_id,
                trace_state,
                flags,
                attributes,
            });
        }
        let count = usize::from(reader.u16()?);
        let mut contributions = Vec::with_capacity(count);
        for _ in 0..count {
            let plan = reader.u32()?;
            let completion = reader.u8()?;
            let len = usize::try_from(reader.u32()?).ok()?;
            contributions.push(parse_contribution(plan, completion, reader.take(len)?)?);
        }
        reader.bytes.is_empty().then_some(Self {
            trace_id,
            span_id,
            parent_span_id,
            flags,
            trace_state,
            start_unix_ns,
            duration_ns,
            status_code,
            status_message,
            completion,
            links,
            contributions,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_int(_: &str) -> Option<Result<&'static SafeValue, ValueIssue>> {
        Some(Err(ValueIssue::Null))
    }

    #[test]
    fn a_span_record_reads_back_as_written() {
        let blob = encode_contribution(
            7,
            Some("ov_1"),
            &[
                ("a".into(), ValueType::Int),
                ("b".into(), ValueType::String),
            ],
            &[],
            read_int,
            |key| (key == "b").then_some("kept start"),
        );
        let Some(blob) = blob else {
            panic!("the contribution encodes");
        };
        let attributes = [("k".to_owned(), AttributeValue::Str("v".into()))];
        let record = SpanRecord {
            trace_id: 0x0102,
            span_id: 0x0304,
            parent_span_id: Some(0x05),
            flags: 0x101,
            trace_state: "a=b",
            start_unix_ns: 1_000,
            duration_ns: 250,
            status_code: 2,
            status_message: "failed",
            completion: 2,
            links: vec![LinkRecord {
                trace_id: 9,
                span_id: 8,
                trace_state: "",
                flags: 1,
                attributes: &attributes,
            }],
            contributions: vec![(3, 0, &blob)],
        };
        let Some(bytes) = record.encode() else {
            panic!("the record encodes");
        };
        assert!(SpanView::is_span(&bytes));
        let Some(view) = SpanView::parse(&bytes) else {
            panic!("the record parses");
        };
        assert_eq!(view.span_id, 0x0304u64.to_be_bytes());
        assert_eq!(view.parent_span_id, Some(5u64.to_be_bytes()));
        assert_eq!((view.trace_state, view.status_message), ("a=b", "failed"));
        assert_eq!(view.links.len(), 1);
        let [contribution] = view.contributions.as_slice() else {
            panic!("one contribution");
        };
        assert_eq!((contribution.plan, contribution.revision), (3, 7));
        assert_eq!(contribution.overlay, Some("ov_1"));
        assert!(matches!(
            contribution.fields.as_slice(),
            [
                FieldValue::Unusable(FieldState::Null),
                FieldValue::Truncated("kept start")
            ]
        ));
        // An event record never starts with the marker.
        assert!(!SpanView::is_span(&0u32.to_le_bytes()));
    }
}
