//! Byte-level primitives shared by the encoder and the decoder.

use crate::{DecodeError, Limit, MAX_STRING_CHARS};

type Decoded<T> = Result<T, DecodeError>;

const TRUNCATED: DecodeError = DecodeError::Malformed("truncated");

/// Whether a string is within [`MAX_STRING_CHARS`], counting characters only when the byte
/// length does not already settle it.
pub(crate) fn string_fits(text: &str) -> bool {
    text.len() <= MAX_STRING_CHARS
        || (text.len() <= MAX_STRING_CHARS.saturating_mul(4)
            && text.chars().count() <= MAX_STRING_CHARS)
}

/// Bytes an unsigned LEB128 varint takes.
pub(crate) fn varint_len(mut value: u64) -> usize {
    let mut len = 1;
    while value >= 0x80 {
        value >>= 7;
        len = usize::saturating_add(len, 1);
    }
    len
}

pub(crate) fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value & 0x7f) as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

pub(crate) const fn zigzag(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

pub(crate) fn put_string(out: &mut Vec<u8>, text: &str) {
    put_varint(out, text.len() as u64);
    out.extend_from_slice(text.as_bytes());
}

/// A cursor over untrusted bytes. Every read checks what is left first.
#[derive(Clone, Copy)]
pub(crate) struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    pub(crate) fn new(bytes: &'a [u8]) -> Self {
        Self { bytes }
    }

    /// The bytes not yet read.
    pub(crate) fn rest(&self) -> &'a [u8] {
        self.bytes
    }

    /// How many bytes not yet read.
    pub(crate) fn len(&self) -> usize {
        self.bytes.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub(crate) fn take(&mut self, len: usize) -> Decoded<&'a [u8]> {
        let (head, rest) = self.bytes.split_at_checked(len).ok_or(TRUNCATED)?;
        self.bytes = rest;
        Ok(head)
    }

    pub(crate) fn array<const N: usize>(&mut self) -> Decoded<[u8; N]> {
        self.take(N)?.try_into().map_err(|_| TRUNCATED)
    }

    pub(crate) fn u8(&mut self) -> Decoded<u8> {
        Ok(u8::from_le_bytes(self.array()?))
    }

    /// An unsigned LEB128 varint in its shortest form: at most ten bytes, no bits past 64, and
    /// no padding, so one value has one encoding.
    pub(crate) fn varint(&mut self) -> Decoded<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.u8()?;
            let bits = u64::from(byte & 0x7f);
            if shift == 63 && bits > 1 {
                break;
            }
            value |= bits << shift;
            if byte & 0x80 == 0 {
                if byte == 0 && shift != 0 {
                    break;
                }
                return Ok(value);
            }
        }
        Err(DecodeError::Malformed("invalid varint"))
    }

    /// A count or index, which must also fit the platform's `usize`.
    pub(crate) fn count(&mut self) -> Decoded<usize> {
        usize::try_from(self.varint()?).map_err(|_| DecodeError::Malformed("count out of range"))
    }

    pub(crate) fn zigzag(&mut self) -> Decoded<i64> {
        let value = self.varint()?;
        Ok(((value >> 1) as i64) ^ 0i64.wrapping_sub((value & 1) as i64))
    }

    /// A length-prefixed UTF-8 string within the string limit. The length is checked against
    /// the limit and the remaining input before anything is read.
    pub(crate) fn string(&mut self) -> Decoded<&'a str> {
        let len = self.count()?;
        if len > MAX_STRING_CHARS.saturating_mul(4) {
            return Err(DecodeError::LimitExceeded(Limit::StringChars));
        }
        let text = std::str::from_utf8(self.take(len)?)
            .map_err(|_| DecodeError::Malformed("string is not UTF-8"))?;
        if !string_fits(text) {
            return Err(DecodeError::LimitExceeded(Limit::StringChars));
        }
        Ok(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varints_round_trip_and_have_one_encoding() {
        for value in [
            0,
            1,
            127,
            128,
            300,
            u64::from(u32::MAX),
            u64::MAX - 1,
            u64::MAX,
        ] {
            let mut out = Vec::new();
            put_varint(&mut out, value);
            assert_eq!(out.len(), varint_len(value));
            let mut reader = Reader::new(&out);
            assert_eq!(reader.varint(), Ok(value));
            assert!(reader.is_empty());
        }
        for value in [0, 1, -1, 63, -64, i64::MAX, i64::MIN] {
            let mut out = Vec::new();
            put_varint(&mut out, zigzag(value));
            assert_eq!(Reader::new(&out).zigzag(), Ok(value));
        }
        let invalid = DecodeError::Malformed("invalid varint");
        // Padded zero, eleven bytes, and a tenth byte carrying bits past 64.
        assert_eq!(Reader::new(&[0x80, 0x00]).varint(), Err(invalid.clone()));
        assert_eq!(Reader::new(&[0xff; 11]).varint(), Err(invalid.clone()));
        let mut past = [0xff; 10];
        past[9] = 0x02;
        assert_eq!(Reader::new(&past).varint(), Err(invalid));
        assert_eq!(Reader::new(&[0x80]).varint(), Err(TRUNCATED));
    }

    #[test]
    fn strings_are_bounded_in_characters_not_bytes() {
        assert!(string_fits(&"é".repeat(MAX_STRING_CHARS)));
        assert!(!string_fits(&"é".repeat(MAX_STRING_CHARS + 1)));
        assert!(!string_fits(&"a".repeat(MAX_STRING_CHARS + 1)));
        // A declared length far past the input is refused before any read.
        let mut huge = Vec::new();
        put_varint(&mut huge, u64::from(u32::MAX));
        assert_eq!(
            Reader::new(&huge).string(),
            Err(DecodeError::LimitExceeded(Limit::StringChars))
        );
    }
}
