//! A request's body: the content types and content encodings ingest accepts, and gzip undone
//! within a limit.

use std::io::Read;

use axum::http::HeaderMap;

use crate::otlp_check::Encoding;

/// Validate the Content-Type header. Returns Ok(()) for valid types.
/// Validate the Content-Type header with the same classification that picks
/// the queue topic, so the two can never disagree.
pub fn validate_content_type(content_type: &str) -> Result<(), &'static str> {
    Encoding::from_content_type(content_type)
        .map(drop)
        .ok_or("Content-Type must be application/json or application/x-protobuf")
}

/// Transport encodings the proxy accepts on an OTLP body.
#[derive(Debug, PartialEq, Eq)]
pub enum ContentEncoding {
    Identity,
    Gzip,
}

/// Read the Content-Encoding header. Absent or `identity` means a plain body;
/// `gzip` is the only compression the OTLP/HTTP specification requires.
pub fn parse_content_encoding(headers: &HeaderMap) -> Result<ContentEncoding, &'static str> {
    const UNSUPPORTED: &str = "Content-Encoding must be gzip or identity";
    let mut values = headers.get_all("content-encoding").iter();
    let Some(value) = values.next() else {
        return Ok(ContentEncoding::Identity);
    };
    if values.next().is_some() {
        return Err(UNSUPPORTED);
    }
    let value = value.to_str().map_err(|_| UNSUPPORTED)?.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("identity") {
        Ok(ContentEncoding::Identity)
    } else if value.eq_ignore_ascii_case("gzip") || value.eq_ignore_ascii_case("x-gzip") {
        Ok(ContentEncoding::Gzip)
    } else {
        Err(UNSUPPORTED)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum GunzipError {
    /// The body is not a complete, valid gzip stream.
    Invalid,
    /// The decompressed body is larger than the limit.
    TooLarge,
}

/// Decompress a gzip body, reading at most `limit + 1` bytes of output so a
/// highly compressed body (a "zip bomb") is refused without being expanded.
///
/// A body that is one plain gzip member is decoded in one call, into a buffer the size its
/// trailer states, by zlib-rs: a port of zlib, as strict about the data as the streaming decoder
/// and about a third faster. Anything else, or anything it refuses, goes through the streaming
/// decoder, which gives every answer: several members, header fields, a stated size over `limit`,
/// a trailer that does not match the data, or damaged data.
pub fn gunzip_limited(body: &[u8], limit: usize) -> Result<Vec<u8>, GunzipError> {
    match one_member(body, limit) {
        Some(plain) => Ok(plain),
        None => streaming(body, limit),
    }
}

/// [`gunzip_limited`] for every body: flate2's streaming decoder, several members included.
fn streaming(body: &[u8], limit: usize) -> Result<Vec<u8>, GunzipError> {
    let mut decoder = flate2::read::MultiGzDecoder::new(body).take(limit as u64 + 1);
    let mut plain = Vec::with_capacity(body.len().saturating_mul(4).min(limit));
    decoder
        .read_to_end(&mut plain)
        .map_err(|_| GunzipError::Invalid)?;
    if plain.len() > limit {
        return Err(GunzipError::TooLarge);
    }
    // Drop the doubling's spare capacity before the body waits on the forward.
    plain.shrink_to_fit();
    Ok(plain)
}

/// DEFLATE's largest ratio of output to input. One honest member never states more than this
/// many times its own length, so a trailer that does is refused without allocating for it.
const MAX_DEFLATE_RATIO: usize = 1032;

/// A gzip header with no optional fields: the magic bytes, DEFLATE, and no flags. The four
/// bytes of modification time, the extra flags and the operating system that follow are not
/// checked, as the streaming decoder does not check them.
const PLAIN_HEADER: [u8; 4] = [0x1f, 0x8b, 8, 0];
const HEADER_LEN: usize = 10;
const TRAILER_LEN: usize = 8;

/// The smallest gzip member: the header, a 2-byte empty DEFLATE stream and the trailer.
const MIN_MEMBER: usize = HEADER_LEN + 2 + TRAILER_LEN;

/// `body` decoded whole when it is exactly one gzip member with a plain header, whose DEFLATE
/// data ends exactly at the trailer and fills the size it states (1 to `limit`) with data
/// matching its CRC-32; `None` otherwise.
pub(crate) fn one_member(body: &[u8], limit: usize) -> Option<Vec<u8>> {
    if body.len() < MIN_MEMBER || body[..4] != PLAIN_HEADER {
        return None;
    }
    let (data, trailer) = body[HEADER_LEN..].split_at(body.len() - HEADER_LEN - TRAILER_LEN);
    let crc = u32::from_le_bytes(trailer[..4].try_into().ok()?);
    let stated = usize::try_from(u32::from_le_bytes(trailer[4..].try_into().ok()?)).ok()?;
    if stated == 0 || stated > limit || stated > body.len().saturating_mul(MAX_DEFLATE_RATIO) {
        return None;
    }
    let mut plain = vec![0u8; stated];
    let mut inflate = zlib_rs::Inflate::new(false, 15);
    let status = inflate
        .decompress(data, &mut plain, zlib_rs::InflateFlush::Finish)
        .ok()?;
    (status == zlib_rs::Status::StreamEnd
        && inflate.total_in() == data.len() as u64
        && inflate.total_out() == stated as u64
        && zlib_rs::crc32::crc32(0, &plain) == crc)
        .then_some(plain)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::{gunzip_limited, one_member, streaming, GunzipError};

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn data(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 7 % 251) as u8).collect()
    }

    /// Whatever the body, the answer is the streaming decoder's.
    fn same_answer(body: &[u8], limit: usize) -> Result<Vec<u8>, GunzipError> {
        let answer = gunzip_limited(body, limit);
        assert_eq!(answer, streaming(body, limit));
        answer
    }

    #[test]
    fn one_member_is_decoded_whole() {
        for len in [1, 100, 65_536, 300_000] {
            let body = gzip(&data(len));
            assert_eq!(one_member(&body, 1 << 20), Some(data(len)));
            assert_eq!(same_answer(&body, 1 << 20), Ok(data(len)));
        }
        let body = gzip(&data(4096));
        assert_eq!(same_answer(&body, 4096), Ok(data(4096)));
    }

    #[test]
    fn several_members_are_decoded_in_order_by_the_streaming_decoder() {
        let mut body = gzip(b"first member, ");
        body.extend(gzip(b"second member"));
        assert_eq!(one_member(&body, 1 << 20), None);
        assert_eq!(
            same_answer(&body, 1 << 20),
            Ok(b"first member, second member".to_vec())
        );
        // Two members of one size: the trailer states the second's size, which the first fills.
        let mut body = gzip(b"abcd");
        body.extend(gzip(b"wxyz"));
        assert_eq!(one_member(&body, 1 << 20), None);
        assert_eq!(same_answer(&body, 1 << 20), Ok(b"abcdwxyz".to_vec()));
    }

    #[test]
    fn a_body_over_the_limit_is_refused() {
        let body = gzip(&data(4097));
        assert_eq!(one_member(&body, 4096), None);
        assert_eq!(same_answer(&body, 4096), Err(GunzipError::TooLarge));
    }

    /// `data` as one member whose header carries `flags` and their fields: a name and a comment of
    /// `text_len` bytes each, and a header checksum, right or wrong.
    fn with_header(data: &[u8], flags: u8, text_len: usize, right_crc: bool) -> Vec<u8> {
        let plain = gzip(data);
        let mut header = plain[..10].to_vec();
        header[3] = flags;
        for flag in [0x08, 0x10] {
            if flags & flag != 0 {
                header.extend(std::iter::repeat_n(b'a', text_len));
                header.push(0);
            }
        }
        if flags & 0x02 != 0 {
            let mut crc = flate2::Crc::new();
            crc.update(&header);
            let sum = (crc.sum() & 0xffff) as u16 ^ u16::from(!right_crc);
            header.extend_from_slice(&sum.to_le_bytes());
        }
        header.extend_from_slice(&plain[10..]);
        header
    }

    #[test]
    fn header_checksums_names_and_comments_get_the_streaming_answer() {
        let plain = data(1000);
        let cases = [
            (0x02, 0, true),
            (0x02, 0, false),
            (0x08, 65_535, true),
            (0x08, 65_536, true),
            (0x10, 65_535, true),
            (0x10, 65_536, true),
            (0x02 | 0x08 | 0x10, 100, true),
            (0x02 | 0x08 | 0x10, 100, false),
        ];
        let mut answers = Vec::new();
        for (flags, text_len, right_crc) in cases {
            let body = with_header(&plain, flags, text_len, right_crc);
            assert_eq!(one_member(&body, 1 << 20), None);
            answers.push(same_answer(&body, 1 << 20).is_ok());
        }
        assert_eq!(
            answers,
            [true, false, true, false, true, false, true, false]
        );
        let mut extra = gzip(&plain);
        extra[3] = 0x04;
        extra.splice(10..10, [6, 0, b'x', b'y', 2, 0, 1, 2]);
        assert_eq!(one_member(&extra, 1 << 20), None);
        assert_eq!(same_answer(&extra, 1 << 20), Ok(plain));
    }

    /// DEFLATE's bit order: fields least significant bit first, Huffman codes most significant
    /// bit first.
    #[derive(Default)]
    struct Bits {
        out: Vec<u8>,
        used: u32,
    }

    impl Bits {
        fn field(&mut self, value: u32, len: u32) {
            for i in 0..len {
                self.bit(value >> i & 1);
            }
        }

        fn code(&mut self, code: u32, len: u32) {
            for i in (0..len).rev() {
                self.bit(code >> i & 1);
            }
        }

        fn bit(&mut self, bit: u32) {
            if self.used.is_multiple_of(8) {
                self.out.push(0);
            }
            *self.out.last_mut().unwrap() |= (bit as u8) << (self.used % 8);
            self.used += 1;
        }
    }

    /// One member holding `aaaa` as a dynamic block whose distance code has a single codeword,
    /// `0`, of length 1: the literal `a`, then a match of length 3 whose distance is read from
    /// `distance_bit`. `1` is no codeword at all.
    fn single_distance_code(distance_bit: u32) -> Vec<u8> {
        let mut bits = Bits::default();
        bits.field(1, 1); // the last block
        bits.field(2, 2); // with dynamic codes
        bits.field(1, 5); // 258 literal/length code lengths
        bits.field(0, 5); // 1 distance code length
        bits.field(14, 4); // 18 code-length code lengths
                           // The code-length code: 18 (a run of zeros) has length 1, the lengths 1 and 2 length 2.
        for symbol in [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1] {
            bits.field(
                match symbol {
                    18 => 1,
                    1 | 2 => 2,
                    _ => 0,
                },
                3,
            );
        }
        let (zeros, one, two) = ((0b0, 1), (0b10, 2), (0b11, 2));
        // Literal/length lengths: 97 zeros, `a` 1, 158 zeros, end of block 2, length 3 2; then
        // the distance code's single length, 1.
        bits.code(zeros.0, zeros.1);
        bits.field(97 - 11, 7);
        bits.code(one.0, one.1);
        bits.code(zeros.0, zeros.1);
        bits.field(138 - 11, 7);
        bits.code(zeros.0, zeros.1);
        bits.field(20 - 11, 7);
        bits.code(two.0, two.1);
        bits.code(two.0, two.1);
        bits.code(one.0, one.1);
        // Data: `a` (0), length 3 (11), the distance, end of block (10).
        bits.code(0b0, 1);
        bits.code(0b11, 2);
        bits.code(distance_bit, 1);
        bits.code(0b10, 2);
        let mut body = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255];
        body.extend(bits.out);
        let mut crc = flate2::Crc::new();
        crc.update(b"aaaa");
        body.extend(crc.sum().to_le_bytes());
        body.extend(4u32.to_le_bytes());
        body
    }

    #[test]
    fn a_single_distance_codeword_is_read_as_strictly_as_the_streaming_decoder_reads_it() {
        let valid = single_distance_code(0);
        assert_eq!(same_answer(&valid, 1 << 20), Ok(b"aaaa".to_vec()));
        assert_eq!(one_member(&valid, 1 << 20), Some(b"aaaa".to_vec()));
        let unused = single_distance_code(1);
        assert_eq!(one_member(&unused, 1 << 20), None);
        assert_eq!(same_answer(&unused, 1 << 20), Err(GunzipError::Invalid));
    }

    /// Bodies damaged at random, one to three bytes each: every one gets the streaming answer.
    #[test]
    fn damaged_bodies_get_the_streaming_answer() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let text: Vec<u8> = (0..4000).map(|i| b"struct otel gzip "[i % 17]).collect();
        let mut bodies = Vec::new();
        for level in [0, 1, 6, 9] {
            for plain in [&data(3000)[..], &text[..]] {
                let mut encoder =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(level));
                encoder.write_all(plain).unwrap();
                bodies.push(encoder.finish().unwrap());
            }
        }
        let mut decoded = 0;
        for round in 0..4000 {
            let mut body = bodies[round % bodies.len()].clone();
            for _ in 0..1 + next() % 3 {
                let at = (next() % body.len() as u64) as usize;
                body[at] ^= 1 << (next() % 8);
            }
            decoded += usize::from(same_answer(&body, 1 << 20).is_ok());
        }
        assert!(decoded > 0);
    }

    #[test]
    fn bodies_at_the_request_limit_get_the_streaming_answer() {
        const LIMIT: usize = 16 * 1024 * 1024;
        let at = |body: &mut Vec<u8>, size: u32| {
            let end = body.len();
            body[end - 4..].copy_from_slice(&size.to_le_bytes());
        };
        // One byte past the limit, its trailer forged to state the limit.
        let mut forged = gzip(&vec![b'x'; LIMIT + 1]);
        at(&mut forged, LIMIT as u32);
        assert_eq!(same_answer(&forged, LIMIT), Err(GunzipError::TooLarge));
        // Two members past the limit together, the last trailer stating the first's size.
        let mut two = gzip(&vec![b'x'; LIMIT / 2 + 1]);
        two.extend(gzip(&vec![b'x'; LIMIT / 2 + 1]));
        assert_eq!(one_member(&two, LIMIT), None);
        assert_eq!(same_answer(&two, LIMIT), Err(GunzipError::TooLarge));
        // Just under the limit with a wrong payload checksum.
        let mut bad_crc = gzip(&data(LIMIT - 1));
        let crc_at = bad_crc.len() - 8;
        bad_crc[crc_at] ^= 1;
        assert_eq!(one_member(&bad_crc, LIMIT), None);
        assert_eq!(same_answer(&bad_crc, LIMIT), Err(GunzipError::Invalid));
        // And exactly at the limit, intact.
        assert_eq!(same_answer(&gzip(&data(LIMIT)), LIMIT), Ok(data(LIMIT)));
    }

    #[test]
    fn damaged_bodies_and_lying_trailers_get_the_streaming_answer() {
        let good = gzip(&data(10_000));
        let mut flipped = good.clone();
        flipped[20] ^= 0xff;
        let mut crc = good.clone();
        let at = crc.len() - 8;
        crc[at] ^= 1;
        let mut short = good.clone();
        let at = short.len() - 4;
        short[at..].copy_from_slice(&9_999u32.to_le_bytes());
        let mut long = good.clone();
        long[at..].copy_from_slice(&10_001u32.to_le_bytes());
        let mut huge = good.clone();
        huge[at..].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut trailing = good.clone();
        trailing.extend_from_slice(b"junk after the member");
        let truncated = good[..good.len() - 1].to_vec();
        for body in [flipped, crc, short, long, huge, trailing, truncated] {
            assert_eq!(one_member(&body, 1 << 20), None);
            same_answer(&body, 1 << 20).ok();
        }
        for body in [&b""[..], b"\x1f\x8b", b"not gzip at all, but long enough"] {
            assert_eq!(same_answer(body, 1 << 20), Err(GunzipError::Invalid));
        }
    }
}
