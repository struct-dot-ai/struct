//! The Ruby value reader: [`ObjectAccess`] over borrowed CRuby values.
//!
//! Every call here runs on a Ruby thread of the main Ractor, holding the VM lock, inside one
//! call from Ruby into the extension, and reads only through C functions that call no Ruby
//! method: no `#hash`, `#==`, `#eql?`, `#to_s`, `#inspect`, getter or `method_missing`.
//! A value that would need one is a blocked read, as a custom `__getattr__` is on CPython.
//!
//! | Ruby value | Answer |
//! |---|---|
//! | `nil` | `None` |
//! | `true`, `false` | `Bool` |
//! | An `Integer` (Fixnum or Bignum) within signed 64 bits | `Int`; outside them `IntOutOfRange` |
//! | An exact `Float` | `Float` |
//! | An exact `String` | `Str`, read as UTF-8 when its encoding is UTF-8 and its bytes are valid, or it is US-ASCII or binary and all ASCII; anything else has no UTF-8 form |
//! | An exact `Hash` | `Dict`, scanned with `rb_hash_foreach` (a Hash that compares by identity is read by content: Ruby's C API offers no check for it) |
//! | Anything else (subclasses, `Struct`, `Data`, `Array`, `Symbol`, custom objects) | `Other`, whose every step is blocked |
//!
//! Values are borrowed: they are reachable from the call's own arguments (the argument array,
//! the returned value) for the whole call, and nothing here allocates a Ruby object, so no
//! collection can run and nothing is kept past the call.

use std::os::raw::{c_int, c_long, c_void};

use rb_sys::{ruby_value_type, VALUE};
use struct_capture_core::{
    CaptureFault, DictCursor, DictEntry, ExceptionField, ExceptionValue, KeyClass, ObjectAccess,
    ObjectClass, ObjectRoot, RootLookup, StoredField, StringRead,
};

/// What a trigger reads from: the method's arguments at its start or the value it produced.
#[derive(Clone, Copy)]
pub(crate) enum Frame {
    Arguments(VALUE),
    Returned(VALUE),
}

pub(crate) struct RubyAccess {
    frame: Frame,
    /// The entries of the hash `dict_next` last scanned, gathered in one `rb_hash_foreach` pass.
    scanned: Option<(VALUE, Vec<(VALUE, VALUE)>)>,
    /// A copy of the last string read, valid UTF-8, for a binary string's ASCII form.
    text: String,
}

impl RubyAccess {
    /// # Safety
    ///
    /// The caller holds the VM lock on a Ruby thread of the main Ractor for the life of the
    /// reader, and every `VALUE` in `frame` is a live object reachable from that call's
    /// arguments until the reader is dropped.
    pub(crate) unsafe fn new(frame: Frame) -> Self {
        Self {
            frame,
            scanned: None,
            text: String::new(),
        }
    }
}

fn class_of(object: VALUE) -> VALUE {
    // SAFETY: the reader's contract: a live object, the VM lock held. `rb_obj_class` reads the
    // class pointer and skips singleton and include classes; it calls no method.
    unsafe { rb_sys::rb_obj_class(object) }
}

fn exact(object: VALUE, class: VALUE) -> bool {
    class_of(object) == class
}

fn exact_string(object: VALUE) -> bool {
    // SAFETY: `rb_cString` is set when the VM starts, before any extension loads.
    exact(object, unsafe { rb_sys::rb_cString })
}

fn exact_hash(object: VALUE) -> bool {
    // SAFETY: as above, `rb_cHash`.
    exact(object, unsafe { rb_sys::rb_cHash })
}

pub(crate) fn collection_count(object: VALUE) -> Option<usize> {
    // SAFETY: a live object and the main Ractor's lock. The type checks read flags; the
    // lengths read metadata of a checked built-in collection, not its elements or methods.
    unsafe {
        if rb_sys::RB_TYPE_P(object, ruby_value_type::RUBY_T_ARRAY)
            && exact(object, rb_sys::rb_cArray)
        {
            usize::try_from(rb_sys::RARRAY_LEN(object)).ok()
        } else if rb_sys::RB_TYPE_P(object, ruby_value_type::RUBY_T_HASH) && exact_hash(object) {
            Some(rb_sys::RHASH_SIZE(object))
        } else {
            None
        }
    }
}

fn is_string(object: VALUE) -> bool {
    // SAFETY: a live object; the macro reads its flags.
    unsafe { rb_sys::RB_TYPE_P(object, ruby_value_type::RUBY_T_STRING) }
}

fn utf8(index: c_int) -> bool {
    // SAFETY: this returns the fixed index of a built-in encoding; no allocation.
    unsafe { index == rb_sys::rb_utf8_encindex() }
}

/// Encodings whose strings have a UTF-8 form only when every byte is ASCII: binary, and US-ASCII
/// (a byte above 0x7F is invalid there).
fn ascii_only(index: c_int) -> bool {
    // SAFETY: as above.
    unsafe { index == rb_sys::rb_ascii8bit_encindex() || index == rb_sys::rb_usascii_encindex() }
}

/// The bytes of an exact `String`. Valid for as long as the string is not changed, which nothing
/// can do while the VM lock is held by this call.
fn bytes<'s>(string: VALUE) -> &'s [u8] {
    // SAFETY: `string` is a live `T_STRING` (callers check); its pointer and length describe
    // its own buffer, which stays put while this call holds the VM lock and runs no Ruby code.
    unsafe {
        let len = usize::try_from(rb_sys::RSTRING_LEN(string)).unwrap_or(0);
        let ptr = rb_sys::RSTRING_PTR(string).cast::<u8>();
        if ptr.is_null() || len == 0 {
            &[]
        } else {
            std::slice::from_raw_parts(ptr, len)
        }
    }
}

fn encoding_index(object: VALUE) -> c_int {
    // SAFETY: reads the encoding index stored in the object's flags or ivar table; calls no
    // method and does not allocate.
    unsafe { rb_sys::rb_enc_get_index(object) }
}

/// The UTF-8 form of at most the first `max_bytes` bytes, and whether the string was longer.
/// Only those bytes are checked, so the work is bounded by the limit, not the string: a prefix
/// that ends inside a character is cut back to that character's start, and bytes past the limit
/// are never read. `None` when the string has no UTF-8 form within the limit.
fn utf8_prefix(string: VALUE, max_bytes: usize) -> Option<(&'static str, bool)> {
    let raw = bytes(string);
    let index = encoding_index(string);
    let truncated = raw.len() > max_bytes;
    let head = raw.get(..raw.len().min(max_bytes)).unwrap_or_default();
    if ascii_only(index) {
        return head
            .is_ascii()
            .then(|| std::str::from_utf8(head).ok())
            .flatten()
            .map(|text| (text, truncated));
    }
    if !utf8(index) {
        return None;
    }
    match std::str::from_utf8(head) {
        Ok(text) => Some((text, truncated)),
        Err(error) if truncated && error.error_len().is_none() => {
            let valid = head.get(..error.valid_up_to())?;
            std::str::from_utf8(valid).ok().map(|text| (text, true))
        }
        Err(_) => None,
    }
}

/// An Integer as a signed 64-bit value, `None` when it does not fit.
pub(crate) fn integer(object: VALUE) -> Option<i64> {
    if rb_sys::FIXNUM_P(object) {
        // SAFETY: a Fixnum.
        return Some(unsafe { rb_sys::FIX2LONG(object) });
    }
    let mut bytes = [0_u8; 8];
    // SAFETY: `object` is a Bignum; `rb_integer_pack` writes at most one 8-byte word into
    // `bytes`, least significant byte first, as two's complement, and reports overflow in its
    // result; it calls no method.
    let sign = unsafe {
        rb_sys::rb_integer_pack(
            object,
            bytes.as_mut_ptr().cast::<c_void>(),
            1,
            8,
            0,
            (rb_sys::INTEGER_PACK_2COMP
                | rb_sys::INTEGER_PACK_LSWORD_FIRST
                | rb_sys::INTEGER_PACK_LSBYTE_FIRST) as c_int,
        )
    };
    let word = u64::from_le_bytes(bytes);
    // -2 and 2 report overflow. A positive value with the top bit set doesn't fit either.
    match sign {
        0 => Some(0),
        1 if word <= i64::MAX as u64 => Some(word as i64),
        -1 => Some(word as i64).filter(|value| *value < 0),
        _ => None,
    }
}

unsafe extern "C" fn gather(key: VALUE, value: VALUE, into: VALUE) -> c_int {
    // SAFETY: `into` is the `Vec` pointer `entries` passed, alive for the iteration.
    let entries = unsafe { &mut *(into as *mut Vec<(VALUE, VALUE)>) };
    entries.push((key, value));
    rb_sys::st_retval::ST_CONTINUE as c_int
}

/// Every entry of an exact Hash, in its order.
fn entries(hash: VALUE) -> Vec<(VALUE, VALUE)> {
    // SAFETY: a live Hash with no more than the scan limit of entries (`classify` reports its
    // length first). The callback only copies the two words; it raises nothing and calls no
    // Ruby method, so the iteration cannot see the hash change.
    unsafe {
        let mut entries = Vec::with_capacity(rb_sys::RHASH_SIZE(hash));
        let pointer: *mut Vec<(VALUE, VALUE)> = &mut entries;
        rb_sys::rb_hash_foreach(hash, Some(gather), pointer as VALUE);
        entries
    }
}

impl ObjectAccess for RubyAccess {
    type Object = VALUE;

    fn root(&mut self, root: ObjectRoot) -> Result<RootLookup<VALUE>, CaptureFault> {
        Ok(match (root, self.frame) {
            (ObjectRoot::Binding(index), Frame::Arguments(arguments)) => {
                let index = c_long::from(index);
                // SAFETY: an Array or a subclass of it (checked in `record`); its length and
                // entries are read without calling a method.
                let len = unsafe { rb_sys::RARRAY_LEN(arguments) };
                if index < len {
                    // SAFETY: within bounds.
                    RootLookup::Object(unsafe { rb_sys::rb_ary_entry(arguments, index) })
                } else {
                    RootLookup::Unbound
                }
            }
            (ObjectRoot::Result, Frame::Returned(value)) => RootLookup::Object(value),
            _ => RootLookup::Unbound,
        })
    }

    fn classify(&mut self, object: VALUE) -> Result<ObjectClass, CaptureFault> {
        if rb_sys::NIL_P(object) {
            return Ok(ObjectClass::None);
        }
        if object == rb_sys::special_consts::Qtrue as VALUE {
            return Ok(ObjectClass::Bool(true));
        }
        if object == rb_sys::special_consts::Qfalse as VALUE {
            return Ok(ObjectClass::Bool(false));
        }
        // SAFETY: a live object; the type macros read its flags.
        let builtin = unsafe {
            if rb_sys::SPECIAL_CONST_P(object)
                && !rb_sys::FIXNUM_P(object)
                && !rb_sys::FLONUM_P(object)
            {
                None
            } else {
                Some(rb_sys::RB_TYPE(object))
            }
        };
        Ok(match builtin {
            Some(ruby_value_type::RUBY_T_FIXNUM | ruby_value_type::RUBY_T_BIGNUM) => {
                integer(object).map_or(ObjectClass::IntOutOfRange, ObjectClass::Int)
            }
            Some(ruby_value_type::RUBY_T_FLOAT) => {
                // SAFETY: a Float (flonum or heap); `rb_float_value` reads it.
                ObjectClass::Float(unsafe { rb_sys::rb_float_value(object) })
            }
            Some(ruby_value_type::RUBY_T_STRING) if exact_string(object) => ObjectClass::Str,
            Some(ruby_value_type::RUBY_T_HASH) if exact_hash(object) => {
                // SAFETY: a live Hash; its size is a field read.
                let len = unsafe { rb_sys::RHASH_SIZE(object) };
                ObjectClass::Dict { len }
            }
            _ => ObjectClass::Other,
        })
    }

    fn string(&mut self, object: VALUE, max_bytes: usize) -> Result<StringRead<'_>, CaptureFault> {
        let Some((text, truncated)) = utf8_prefix(object, max_bytes) else {
            return Ok(StringRead::NotUtf8);
        };
        self.text.clear();
        self.text.push_str(text);
        Ok(if truncated {
            StringRead::TooLong(&self.text)
        } else {
            StringRead::Utf8(&self.text)
        })
    }

    fn dict_next(
        &mut self,
        dict: VALUE,
        cursor: &mut DictCursor,
    ) -> Result<Option<DictEntry<VALUE>>, CaptureFault> {
        if self.scanned.as_ref().is_none_or(|(held, _)| *held != dict) {
            self.scanned = Some((dict, entries(dict)));
        }
        let Some((_, entries)) = &self.scanned else {
            return Err(CaptureFault);
        };
        let Some(&(key, value)) = entries.get(cursor.0) else {
            return Ok(None);
        };
        cursor.0 = cursor.0.saturating_add(1);
        let key_class = if rb_sys::NIL_P(key)
            || rb_sys::FIXNUM_P(key)
            || rb_sys::FLONUM_P(key)
            || key == rb_sys::special_consts::Qtrue as VALUE
            || key == rb_sys::special_consts::Qfalse as VALUE
            // SAFETY: a live key; the type check reads its flags.
            || unsafe { rb_sys::RB_SYMBOL_P(key) }
        {
            KeyClass::CannotEqualStr
        } else if is_string(key) && exact_string(key) {
            KeyClass::ExactStr
        } else {
            KeyClass::Custom
        };
        Ok(Some(DictEntry {
            key,
            key_class,
            value,
        }))
    }

    fn key_equals(&mut self, key: VALUE, literal: &str) -> Result<bool, CaptureFault> {
        // Ruby's `String#eql?`: equal bytes in compatible encodings. A UTF-8 literal is
        // compatible with an empty key, a UTF-8 key, and a key in an ASCII-compatible encoding
        // whose bytes are all ASCII (not UTF-16, say).
        let raw = bytes(key);
        Ok(raw == literal.as_bytes()
            && (raw.is_empty()
                || utf8(encoding_index(key))
                // SAFETY: `key` is a live String no longer than the literal; this reads its
                // encoding and scans its bytes, calling no method and allocating nothing.
                || unsafe { rb_sys::rb_enc_str_asciionly_p(key) } != 0))
    }

    fn stored_field(
        &mut self,
        _object: VALUE,
        _name: &str,
        _max_entries: usize,
    ) -> Result<StoredField<VALUE>, CaptureFault> {
        // A `.name` step is a method call in Ruby. Reading an instance variable instead would
        // not be what the application sees, so every such step is blocked.
        Ok(StoredField::Blocked)
    }

    fn exception(
        &mut self,
        _field: ExceptionField,
        _max_bytes: usize,
    ) -> Result<ExceptionValue<'_>, CaptureFault> {
        Ok(ExceptionValue::Unavailable)
    }
}
