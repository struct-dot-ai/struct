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
pub fn gunzip_limited(body: &[u8], limit: usize) -> Result<Vec<u8>, GunzipError> {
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
