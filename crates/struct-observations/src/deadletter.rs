//! A dead letter: one refused record, or one parked batch, with everything needed to decode it
//! alone after its batch is gone. Its sink chooses the envelope; what is kept is written the same
//! way in every envelope:
//!
//! ```text
//! a record:
//!   original position varint
//!   record header: length varint, then its bytes as sent (no ages, no counts)
//!   entry count varint, then per entry: original slot varint, length varint, entry bytes as sent
//!   trace count varint, then per trace: original index varint, 16 bytes
//!   record kind u8, body length varint, the record body as sent
//! a parked batch:
//!   batch length varint, then the batch exactly as sent
//! ```
//!
//! Strings and lengths are varint-prefixed; varints are unsigned LEB128.
//!
//! One installation's envelope ([`envelope`], `SDL3`) carries a dead letter alone:
//!
//! ```text
//! magic "SDL3", kind u8 (0 record, 1 parked batch), reason string,
//! source partition varint, source offset varint, arrival_time_unix_ms varint,
//! then what is kept
//! ```

use struct_observation_codec::format2::{parse_record_header, Entry, RecordKind, Standalone};

use crate::process::Origin;

/// Most entries and traces one dead letter keeps: a batch has at most 256 entries, and a record
/// names one trace.
const MAX_ENTRIES: usize = struct_observation_codec::MAX_DEFINITIONS;
const MAX_TRACES: usize = 16;

/// A refused record and what it names, under their original numbers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeptRecord<'a> {
    pub position: u64,
    pub record_header: &'a [u8],
    pub entries: Vec<(u64, &'a [u8])>,
    pub traces: Vec<(u64, [u8; 16])>,
    pub kind: RecordKind,
    pub body: &'a [u8],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kept<'a> {
    Record(KeptRecord<'a>),
    /// A batch the decoder could not frame, kept whole.
    Batch(&'a [u8]),
}

/// One dead letter as the consumer hands it to its sink: why, where its batch came from, and what
/// is kept.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeadLetter<'a> {
    pub reason: &'a str,
    pub origin: Origin,
    pub kept: Kept<'a>,
}

/// One installation's envelope's magic.
const MAGIC: &[u8; 4] = b"SDL3";

/// One installation's envelope of a dead letter (`SDL3`): everything needed to decode it alone.
pub fn envelope(letter: &DeadLetter<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.push(letter.kept.kind());
    bytes(&mut out, letter.reason.as_bytes());
    varint(&mut out, letter.origin.partition);
    varint(&mut out, letter.origin.offset);
    varint(&mut out, letter.origin.arrival_time_unix_ms);
    letter.kept.encode_into(&mut out);
    out
}

/// Read one installation's envelope. Never panics on bad input.
pub fn decode(envelope: &[u8]) -> Result<DeadLetter<'_>, String> {
    let mut reader = Reader(envelope);
    if reader.take(4)? != MAGIC {
        return Err("not a dead-letter envelope".into());
    }
    let kind = reader.u8()?;
    let reason = reader.text()?;
    let origin = Origin {
        partition: reader.varint()?,
        offset: reader.varint()?,
        arrival_time_unix_ms: reader.varint()?,
    };
    let kept = Kept::decode(kind, &mut reader)?;
    if !reader.is_empty() {
        return Err("bytes after a dead letter".into());
    }
    Ok(DeadLetter {
        reason,
        origin,
        kept,
    })
}

/// Append `value` as an unsigned LEB128 varint.
pub fn varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8 & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// Append `data`, length first.
pub fn bytes(out: &mut Vec<u8>, data: &[u8]) {
    varint(out, data.len() as u64);
    out.extend_from_slice(data);
}

impl Kept<'_> {
    /// The kind byte an envelope writes before what is kept: 0 a record, 1 a parked batch.
    pub fn kind(&self) -> u8 {
        match self {
            Kept::Record(_) => 0,
            Kept::Batch(_) => 1,
        }
    }

    /// Append what is kept, as the module's layout says.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Kept::Record(record) => {
                varint(out, record.position);
                bytes(out, record.record_header);
                varint(out, record.entries.len() as u64);
                for (slot, entry) in &record.entries {
                    varint(out, *slot);
                    bytes(out, entry);
                }
                varint(out, record.traces.len() as u64);
                for (index, trace) in &record.traces {
                    varint(out, *index);
                    out.extend_from_slice(trace);
                }
                out.push(record.kind as u8);
                bytes(out, record.body);
            }
            Kept::Batch(batch) => bytes(out, batch),
        }
    }
}

impl<'a> Kept<'a> {
    /// Read what is kept, of `kind` (as [`Kept::kind`] wrote it), from `reader`. Never panics on
    /// bad input.
    pub fn decode(kind: u8, reader: &mut Reader<'a>) -> Result<Self, String> {
        Ok(match kind {
            0 => {
                let position = reader.varint()?;
                let record_header = reader.bytes()?;
                let mut entries = Vec::new();
                for _ in 0..reader.count(MAX_ENTRIES)? {
                    entries.push((reader.varint()?, reader.bytes()?));
                }
                let mut traces = Vec::new();
                for _ in 0..reader.count(MAX_TRACES)? {
                    let index = reader.varint()?;
                    let trace: [u8; 16] = reader.take(16)?.try_into().map_err(|_| "a trace ID")?;
                    traces.push((index, trace));
                }
                let kind = match reader.u8()? {
                    0 => RecordKind::Event,
                    1 => RecordKind::Span,
                    2 => RecordKind::MetricPoint,
                    _ => return Err("unknown record kind".into()),
                };
                Kept::Record(KeptRecord {
                    position,
                    record_header,
                    entries,
                    traces,
                    kind,
                    body: reader.bytes()?,
                })
            }
            1 => Kept::Batch(reader.bytes()?),
            _ => return Err("unknown dead-letter kind".into()),
        })
    }
}

/// A cursor over a dead letter's bytes.
pub struct Reader<'a>(pub &'a [u8]);

impl<'a> Reader<'a> {
    pub fn take(&mut self, len: usize) -> Result<&'a [u8], String> {
        let (head, rest) = self
            .0
            .split_at_checked(len)
            .ok_or_else(|| "a dead letter is truncated".to_string())?;
        self.0 = rest;
        Ok(head)
    }

    pub fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }

    pub fn varint(&mut self) -> Result<u64, String> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.u8()?;
            // The tenth byte holds only bit 63: anything more would be cut off silently.
            if shift == 63 && byte & 0x7f > 1 {
                return Err("a dead letter has a bad varint".into());
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err("a dead letter has a bad varint".into())
    }

    fn len(&mut self) -> Result<usize, String> {
        let len = usize::try_from(self.varint()?).map_err(|_| "a length is too large")?;
        if len > self.0.len() {
            return Err("a dead letter is truncated".into());
        }
        Ok(len)
    }

    pub fn bytes(&mut self) -> Result<&'a [u8], String> {
        let len = self.len()?;
        self.take(len)
    }

    pub fn text(&mut self) -> Result<&'a str, String> {
        std::str::from_utf8(self.bytes()?).map_err(|_| "a dead letter string is not UTF-8".into())
    }

    fn count(&mut self, limit: usize) -> Result<usize, String> {
        let count = usize::try_from(self.varint()?).map_err(|_| "a count is too large")?;
        if count > limit {
            return Err("a dead letter count is over its limit".into());
        }
        Ok(count)
    }

    /// Whether every byte has been read.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<'a> KeptRecord<'a> {
    /// The record's context: its record header and entries read back, under their original
    /// numbers, so it decodes as it would have in its batch.
    pub fn standalone(&self) -> Result<Standalone<'a>, String> {
        let header = parse_record_header(self.record_header).map_err(|error| error.to_string())?;
        let mut entries = Vec::with_capacity(self.entries.len());
        for (slot, bytes) in &self.entries {
            entries.push((
                *slot,
                Entry::parse(bytes).map_err(|error| error.to_string())?,
            ));
        }
        Ok(Standalone {
            header,
            entries,
            traces: self.traces.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_kept_reads_back_and_refuses_damage() {
        let record = Kept::Record(KeptRecord {
            position: 3,
            record_header: b"header",
            entries: vec![(200, b"entry")],
            traces: vec![(151, [9; 16])],
            kind: RecordKind::Span,
            body: b"body",
        });
        for kept in [record, Kept::Batch(b"SOC2...")] {
            let mut bytes = Vec::new();
            kept.encode_into(&mut bytes);
            let mut reader = Reader(&bytes);
            assert_eq!(Kept::decode(kept.kind(), &mut reader).unwrap(), kept);
            assert!(reader.is_empty());
            for cut in 0..bytes.len() {
                assert!(
                    Kept::decode(kept.kind(), &mut Reader(&bytes[..cut])).is_err(),
                    "cut at {cut}"
                );
            }
        }
        assert!(Kept::decode(2, &mut Reader(&[])).is_err());
    }

    #[test]
    fn an_envelope_reads_back_and_refuses_damage() {
        let letter = DeadLetter {
            reason: "value_type_mismatch",
            origin: Origin {
                partition: 0,
                offset: 41,
                arrival_time_unix_ms: 1_800_000_000_000,
            },
            kept: Kept::Record(KeptRecord {
                position: 3,
                record_header: b"header",
                entries: vec![(200, b"entry")],
                traces: vec![(151, [9; 16])],
                kind: RecordKind::Event,
                body: b"body",
            }),
        };
        let bytes = envelope(&letter);
        assert_eq!(&bytes[..4], b"SDL3");
        assert_eq!(decode(&bytes).unwrap(), letter);
        let batch = DeadLetter {
            kept: Kept::Batch(b"SOC2..."),
            ..letter.clone()
        };
        assert_eq!(decode(&envelope(&batch)).unwrap(), batch);
        for cut in 0..bytes.len() {
            assert!(decode(&bytes[..cut]).is_err(), "cut at {cut}");
        }
        let mut trailing = bytes.clone();
        trailing.push(0);
        assert!(decode(&trailing).is_err());
    }

    #[test]
    fn a_varint_past_64_bits_is_refused() {
        let mut reader = Reader(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x02]);
        assert!(reader.varint().is_err());
        let mut reader = Reader(&[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01]);
        assert_eq!(reader.varint(), Ok(u64::MAX));
    }
}
