//! `ObjectAccess` over the guard runtime's handles: the capture core's one reader, reading
//! JavaScript values with the record's "Definitions for Node" rules.
//!
//! | JavaScript value | Read as |
//! |---|---|
//! | `null` | `null` |
//! | `undefined`, or an absent property, `Map` entry or private field | `missing` |
//! | A finite Number | `float`, and `int` too when it is a safe integer |
//! | `NaN`, `Infinity` or `-Infinity` | `type_mismatch` |
//! | A BigInt within 64 signed bits, or past them | `int`, or `limit_exceeded` |
//! | A string | `string`, cut at the read limit in whole code points; a lone surrogate reached before the limit is `invalid_string` |
//! | `.k` or `['k']` on an ordinary object, array, function or Error | its own data property |
//! | `['k']` on a `Map` | its entry under the string key `k` |
//! | `[N]` on a plain array or built-in typed array | its own data element; a hole or a position past the end is missing |
//! | `[N]` on anything else that is an object, including a subclass, a `Map` or an iterator | `blocked_read` |
//! | A getter, a Proxy, anything the runtime can't read without running app code | `blocked_read` |
//!
//! `args['this']` is the receiver the guard passed (a non-arrow function's). Exceptions read
//! `type`, `message`, `stacktrace` (only an own data `stack` string) and `is_cancellation` through
//! `error_field`.
#![forbid(unsafe_code)]

use struct_capture_core::{
    CaptureFault, DictCursor, DictEntry, ExceptionField, ExceptionValue, ObjectAccess, ObjectClass,
    ObjectRoot, RootLookup, StoredField, StringRead,
};

use crate::host::{ErrorField, ErrorFieldName, Handle, Host, Kind, Text, BLOCKED, MISSING};

/// One execution point's values, read through the host. Handles the host makes for property
/// values while the trigger runs are released when this is dropped.
pub struct NodeAccess<'a, H: Host> {
    host: &'a mut H,
    /// Each local read of the plan (`args['name']`, `args['this']`) bound to a handle, or `None`
    /// where the function has no such value at this call.
    roots: &'a [Option<Handle>],
    result: Option<Handle>,
    raised: Option<Handle>,
    obtained: Vec<Handle>,
    text: Vec<u8>,
}

impl<'a, H: Host> NodeAccess<'a, H> {
    pub fn new(
        host: &'a mut H,
        roots: &'a [Option<Handle>],
        result: Option<Handle>,
        raised: Option<Handle>,
    ) -> Self {
        Self {
            host,
            roots,
            result,
            raised,
            obtained: Vec::new(),
            text: Vec::new(),
        }
    }

    /// A property step: `keyed` for `['k']`, which also reads a `Map`'s string-keyed entry.
    fn property(&mut self, object: Handle, key: &str, keyed: bool) -> StoredField<Handle> {
        let found = match self.host.value_kind(object) {
            Kind::Proxy => return StoredField::Blocked,
            Kind::Map if keyed => self.host.map_get_string_key(object, key),
            _ => self.host.own_data_property(object, key),
        };
        self.found(found)
    }

    /// A list position: an own element of a plain array or built-in typed array only.
    fn element(&mut self, object: Handle, index: u32) -> StoredField<Handle> {
        let found = match self.host.value_kind(object) {
            Kind::Proxy => return StoredField::Blocked,
            _ => self.host.list_element(object, index),
        };
        self.found(found)
    }

    /// What a host read returned, with the handle kept for release.
    fn found(&mut self, found: Handle) -> StoredField<Handle> {
        match found {
            MISSING => StoredField::Absent,
            BLOCKED => StoredField::Blocked,
            handle => {
                // `undefined` held in a property reads as missing, as an absent one does.
                if self.host.value_kind(handle) == Kind::Undefined {
                    self.host.release(handle);
                    return StoredField::Absent;
                }
                self.obtained.push(handle);
                StoredField::Value(handle)
            }
        }
    }
}

impl<H: Host> Drop for NodeAccess<'_, H> {
    fn drop(&mut self) {
        for handle in self.obtained.drain(..) {
            self.host.release(handle);
        }
    }
}

/// The UTF-8 the host wrote, checked: a host that wrote anything else is a fault, not a value.
fn utf8(bytes: &[u8], len: usize) -> Result<&str, CaptureFault> {
    std::str::from_utf8(bytes.get(..len).ok_or(CaptureFault)?).map_err(|_| CaptureFault)
}

/// The start of a V8 stack trace that keeps whole lines. V8 lists the innermost frame first, so
/// the frames kept are the innermost ones.
fn whole_lines(text: &str) -> &str {
    match text.rfind('\n') {
        Some(end) => text.get(..end).unwrap_or_default(),
        None => "",
    }
}

impl<H: Host> ObjectAccess for NodeAccess<'_, H> {
    type Object = Handle;

    fn root(&mut self, root: ObjectRoot) -> Result<RootLookup<Handle>, CaptureFault> {
        let handle = match root {
            ObjectRoot::Binding(slot) => usize::try_from(slot)
                .ok()
                .and_then(|slot| self.roots.get(slot).copied())
                .flatten(),
            ObjectRoot::Result => self.result,
        };
        Ok(match handle {
            None => RootLookup::Unbound,
            Some(handle) => match self.host.value_kind(handle) {
                Kind::Undefined => RootLookup::Unbound,
                // A Proxy root, or a value the runtime withholds (an async ending it can't read
                // without running app code), reads as `blocked_read`, never `type_mismatch`.
                Kind::Proxy => RootLookup::Blocked,
                _ => RootLookup::Object(handle),
            },
        })
    }

    fn classify(&mut self, object: Handle) -> Result<ObjectClass, CaptureFault> {
        Ok(match self.host.value_kind(object) {
            Kind::Null => ObjectClass::None,
            Kind::Bool => ObjectClass::Bool(self.host.read_bool(object)),
            Kind::Number => ObjectClass::Number(self.host.read_number(object)),
            Kind::BigInt => match self.host.read_bigint_i64(object) {
                Some(value) => ObjectClass::Int(value),
                None => ObjectClass::IntOutOfRange,
            },
            Kind::String => ObjectClass::Str,
            // `undefined` never reaches here: a root or property holding it reads as missing
            // first. Anything else is an object the core steps into only through the host.
            Kind::Undefined
            | Kind::Symbol
            | Kind::Function
            | Kind::Object
            | Kind::Array
            | Kind::Map
            | Kind::Error
            | Kind::Promise
            | Kind::Proxy
            | Kind::Other => ObjectClass::Other,
        })
    }

    fn string(&mut self, object: Handle, max_bytes: usize) -> Result<StringRead<'_>, CaptureFault> {
        let mut buffer = std::mem::take(&mut self.text);
        buffer.clear();
        buffer.resize(max_bytes, 0);
        let outcome = self.host.read_string(object, &mut buffer);
        self.text = buffer;
        Ok(match outcome {
            Text::Whole(len) => StringRead::Utf8(utf8(&self.text, len)?),
            Text::Cut(len) => StringRead::TooLong(utf8(&self.text, len)?),
            Text::NotUtf8 => StringRead::NotUtf8,
        })
    }

    fn dict_next(
        &mut self,
        _dict: Handle,
        _cursor: &mut DictCursor,
    ) -> Result<Option<DictEntry<Handle>>, CaptureFault> {
        // No JavaScript value classifies as a dictionary: keyed steps go through `keyed_field`.
        Ok(None)
    }

    fn key_equals(&mut self, _key: Handle, _literal: &str) -> Result<bool, CaptureFault> {
        Ok(false)
    }

    fn stored_field(
        &mut self,
        object: Handle,
        name: &str,
        _max_entries: usize,
    ) -> Result<StoredField<Handle>, CaptureFault> {
        Ok(self.property(object, name, false))
    }

    fn keyed_field(
        &mut self,
        object: Handle,
        key: &str,
        _max_entries: usize,
    ) -> Result<StoredField<Handle>, CaptureFault> {
        Ok(self.property(object, key, true))
    }

    fn indexed_field(
        &mut self,
        object: Handle,
        index: u32,
    ) -> Result<StoredField<Handle>, CaptureFault> {
        Ok(self.element(object, index))
    }

    fn exception(
        &mut self,
        field: ExceptionField,
        max_bytes: usize,
    ) -> Result<ExceptionValue<'_>, CaptureFault> {
        let Some(raised) = self.raised else {
            return Ok(ExceptionValue::Unavailable);
        };
        let name = match field {
            ExceptionField::Type => ErrorFieldName::Type,
            ExceptionField::Message => ErrorFieldName::Message,
            ExceptionField::Stacktrace => ErrorFieldName::Stack,
            ExceptionField::IsCancellation => ErrorFieldName::IsCancellation,
        };
        let mut buffer = std::mem::take(&mut self.text);
        buffer.clear();
        buffer.resize(max_bytes, 0);
        let found = self.host.error_field(raised, name, &mut buffer);
        self.text = buffer;
        Ok(match (field, found) {
            (_, ErrorField::Bool(value)) => ExceptionValue::Bool(value),
            (_, ErrorField::Missing) => ExceptionValue::Unavailable,
            (_, ErrorField::Blocked) => ExceptionValue::Blocked,
            (_, ErrorField::Text(len)) => ExceptionValue::Text(utf8(&self.text, len)?),
            // A type over the limit keeps nothing; a message keeps its start; a stack trace keeps
            // its innermost whole frames.
            (ExceptionField::Type, ErrorField::Cut(_)) => ExceptionValue::TextTooLong,
            (ExceptionField::Stacktrace, ErrorField::Cut(len)) => {
                ExceptionValue::TextCut(whole_lines(utf8(&self.text, len)?))
            }
            (_, ErrorField::Cut(len)) => ExceptionValue::TextCut(utf8(&self.text, len)?),
        })
    }
}
