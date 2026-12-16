//! Reads an exact `str` by its code points. `PyUnicode_AsUTF8AndSize` is avoided on purpose: it
//! caches a UTF-8 form on the customer's string, which grows the object.

use std::ffi::{c_uint, c_void};

use pyo3::ffi;
use struct_capture_core::StringRead;

use super::object::Borrowed;

enum CodePoints<'py> {
    Ascii(&'py [u8]),
    Latin1(&'py [u8]),
    Ucs2(&'py [u16]),
    Ucs4(&'py [u32]),
}

/// `None` for a kind CPython 3.12 doesn't have.
fn code_points<'py>(text: Borrowed<'py>) -> Option<CodePoints<'py>> {
    debug_assert!(text.is_exact_str());
    let object = text.as_ptr();
    // SAFETY: an exact, live `str`, and every string is ready in 3.12. `kind_and_data` reads its
    // header. The slices cover its `length` code points of the stated width, and the string can't
    // change or be freed during `'py` (module rule 2).
    unsafe {
        let length = usize::try_from(ffi::PyUnicode_GET_LENGTH(object)).ok()?;
        let (kind, data) = kind_and_data(object);
        match kind {
            ffi::PyUnicode_1BYTE_KIND => {
                let bytes = std::slice::from_raw_parts(data.cast::<u8>(), length);
                if is_ascii(object) {
                    Some(CodePoints::Ascii(bytes))
                } else {
                    Some(CodePoints::Latin1(bytes))
                }
            }
            ffi::PyUnicode_2BYTE_KIND => Some(CodePoints::Ucs2(std::slice::from_raw_parts(
                data.cast::<u16>(),
                length,
            ))),
            ffi::PyUnicode_4BYTE_KIND => Some(CodePoints::Ucs4(std::slice::from_raw_parts(
                data.cast::<u32>(),
                length,
            ))),
            _ => None,
        }
    }
}

/// A `str`'s kind and where its code points start, from its header.
///
/// # Safety
/// `object` is a live, exact `str`.
#[cfg(not(Py_3_14))]
pub(super) unsafe fn kind_and_data(object: *mut ffi::PyObject) -> (c_uint, *mut c_void) {
    // SAFETY: the caller's live exact `str`; the public macros read its header.
    unsafe { (ffi::PyUnicode_KIND(object), ffi::PyUnicode_DATA(object)) }
}

/// `kind:3` after `interned:2`, then `compact:1`, in a GIL build's `PyASCIIObject.state`
/// (`Include/cpython/unicodeobject.h:117-161` at v3.14.10, unchanged from 3.12).
#[cfg(Py_3_14)]
const STATE_KIND_SHIFT: u32 = 2;
#[cfg(Py_3_14)]
const STATE_KIND_MASK: u32 = 0b111;
#[cfg(Py_3_14)]
const STATE_COMPACT: u32 = 1 << 5;

/// A `str`'s kind and where its code points start, from its header, as CPython's own
/// `PyUnicode_KIND` macro and `_PyUnicode_DATA` read them (`unicodeobject.h:260-286` at
/// v3.14.10). PyO3 binds 3.14's `PyUnicode_KIND` and `PyUnicode_DATA` to the exported functions
/// instead, a call into libpython on every read. The layout check compares these reads with
/// those functions on a string of each kind.
///
/// # Safety
/// `object` is a live, exact `str`.
#[cfg(Py_3_14)]
pub(super) unsafe fn kind_and_data(object: *mut ffi::PyObject) -> (c_uint, *mut c_void) {
    // SAFETY: the caller's live exact `str` starts with a `PyASCIIObject`, whose `state` PyO3
    // declares at CPython's offset. A compact string's code points follow its header: the ASCII
    // header when the `ascii` bit is set, the longer compact header otherwise. A non-compact
    // string points to them from `PyUnicodeObject.data`.
    unsafe {
        let state = (*object.cast::<ffi::PyASCIIObject>()).state;
        let kind = (state >> STATE_KIND_SHIFT) & STATE_KIND_MASK;
        let data = if state & STATE_COMPACT == 0 {
            (*object.cast::<ffi::PyUnicodeObject>()).data.any
        } else if state & STATE_ASCII != 0 {
            object.cast::<ffi::PyASCIIObject>().add(1).cast::<c_void>()
        } else {
            object
                .cast::<ffi::PyCompactUnicodeObject>()
                .add(1)
                .cast::<c_void>()
        };
        (kind, data)
    }
}

/// Whether a one-byte string is ASCII, from its header's `ascii` bit.
///
/// # Safety
/// `object` is a live, exact `str`.
#[cfg(not(Py_3_14))]
pub(super) unsafe fn is_ascii(object: *mut ffi::PyObject) -> bool {
    // SAFETY: the caller's live exact `str`; the public macro reads its header.
    unsafe { ffi::PyUnicode_IS_ASCII(object) != 0 }
}

/// The `ascii` bit in a GIL build's `PyASCIIObject.state`: `interned:2`, `kind:3`, `compact:1`,
/// then `ascii:1` (`Include/cpython/unicodeobject.h:117-161` at v3.14.10, unchanged from 3.12).
#[cfg(Py_3_14)]
const STATE_ASCII: u32 = 1 << 6;

/// Whether a one-byte string is ASCII, from its header's `ascii` bit: one read, whatever the
/// length. PyO3 declares `state` for 3.14 but not `PyUnicode_IS_ASCII`, because a free-threaded
/// build lays the word out differently; the build gate refuses those. The layout check confirms
/// the bit on an ASCII and a Latin-1 string.
///
/// # Safety
/// `object` is a live, exact `str`.
#[cfg(Py_3_14)]
pub(super) unsafe fn is_ascii(object: *mut ffi::PyObject) -> bool {
    // SAFETY: the caller's live exact `str` starts with a `PyASCIIObject`, whose `state` PyO3
    // declares at CPython's offset.
    unsafe { (*object.cast::<ffi::PyASCIIObject>()).state & STATE_ASCII != 0 }
}

/// Copies an exact `str` as UTF-8, stopping before the next code point would pass `max_bytes`; a
/// longer string gives the start it copied. A lone surrogate has no UTF-8 form, and one past that
/// point is never reached.
pub(super) fn read_str<'a>(
    text: Borrowed<'_>,
    max_bytes: usize,
    scratch: &'a mut String,
) -> StringRead<'a> {
    scratch.clear();
    match append(text, max_bytes, scratch) {
        Appended::Fits => StringRead::Utf8(scratch.as_str()),
        Appended::TooLong => StringRead::TooLong(scratch.as_str()),
        Appended::NotUtf8 => StringRead::NotUtf8,
    }
}

pub(super) enum Appended {
    Fits,
    TooLong,
    NotUtf8,
}

/// The bytes [`read_str`] encoded before it stopped, so a test can see it stopped at the limit.
#[cfg(feature = "adapter-test-surface")]
pub fn encoded_bytes_after_read(text: Borrowed<'_>, max_bytes: usize) -> (&'static str, usize) {
    let mut scratch = String::new();
    let outcome = match read_str(text, max_bytes, &mut scratch) {
        StringRead::Utf8(_) => "fits",
        StringRead::TooLong(_) => "too_long",
        StringRead::NotUtf8 => "not_utf8",
    };
    (outcome, scratch.len())
}

/// Adds a string's UTF-8 form to `out`, as long as `out` stays within `max_bytes`. A string that
/// would pass it adds the start that fits, in whole code points, and answers `TooLong`.
pub(super) fn append(text: Borrowed<'_>, max_bytes: usize, out: &mut String) -> Appended {
    let Some(points) = code_points(text) else {
        return Appended::NotUtf8;
    };
    match points {
        CodePoints::Ascii(bytes) => {
            // Before validating, because validating scans the whole string. ASCII is one byte a
            // code point, so any cut is on a boundary.
            let room = max_bytes.saturating_sub(out.len());
            if bytes.len() > room {
                let start = bytes.get(..room).unwrap_or_default();
                return match std::str::from_utf8(start) {
                    Ok(ascii) => {
                        out.push_str(ascii);
                        Appended::TooLong
                    }
                    Err(_) => Appended::NotUtf8,
                };
            }
            match std::str::from_utf8(bytes) {
                Ok(ascii) => {
                    out.push_str(ascii);
                    Appended::Fits
                }
                Err(_) => Appended::NotUtf8,
            }
        }
        CodePoints::Latin1(units) => {
            encode(units.iter().map(|&unit| u32::from(unit)), max_bytes, out)
        }
        CodePoints::Ucs2(units) => {
            encode(units.iter().map(|&unit| u32::from(unit)), max_bytes, out)
        }
        CodePoints::Ucs4(units) => encode(units.iter().copied(), max_bytes, out),
    }
}

fn encode(units: impl Iterator<Item = u32>, max_bytes: usize, out: &mut String) -> Appended {
    for unit in units {
        // The width a code point takes in UTF-8, a lone surrogate's (three) included, checked
        // first: one whose width would pass the limit is never reached.
        let width = match unit {
            0..=0x7F => 1,
            0x80..=0x7FF => 2,
            0x800..=0xFFFF => 3,
            _ => 4,
        };
        if out.len().saturating_add(width) > max_bytes {
            return Appended::TooLong;
        }
        let Some(point) = char::from_u32(unit) else {
            return Appended::NotUtf8;
        };
        out.push(point);
    }
    Appended::Fits
}

/// Compares an exact `str` with a literal by code point, with no encoding and no allocation.
pub(super) fn equals(text: Borrowed<'_>, literal: &str) -> bool {
    match code_points(text) {
        Some(CodePoints::Ascii(bytes)) => bytes == literal.as_bytes(),
        Some(CodePoints::Latin1(units)) => same(units.iter().map(|&unit| u32::from(unit)), literal),
        Some(CodePoints::Ucs2(units)) => same(units.iter().map(|&unit| u32::from(unit)), literal),
        Some(CodePoints::Ucs4(units)) => same(units.iter().copied(), literal),
        None => false,
    }
}

fn same(units: impl Iterator<Item = u32>, literal: &str) -> bool {
    units.eq(literal.chars().map(u32::from))
}

/// An exact `str`'s characters when it is ASCII, which are then also its UTF-8 bytes. Reads the
/// string in place: no allocation, no encoding and no call.
pub(super) fn ascii(text: Borrowed<'_>) -> Option<&[u8]> {
    match code_points(text)? {
        CodePoints::Ascii(bytes) => Some(bytes),
        CodePoints::Latin1(_) | CodePoints::Ucs2(_) | CodePoints::Ucs4(_) => None,
    }
}
