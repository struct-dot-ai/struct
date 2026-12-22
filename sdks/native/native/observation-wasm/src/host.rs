//! What the core asks of Node's guard runtime: the host functions it imports (README, "Imports"),
//! as one trait, so the core runs against the real imports in WebAssembly and against a fake host
//! in this crate's tests.
//!
//! Every value the runtime hands the core is an opaque handle into the runtime's own table. A host
//! function never runs application code: no getter, Proxy trap, `toString`, `valueOf`,
//! `Symbol.toPrimitive` or species. When it can't answer without doing so, it says the read is
//! blocked.
#![forbid(unsafe_code)]

/// A value in the guard runtime's handle table. Handle 0 is always `undefined`.
pub type Handle = u32;

/// `undefined`, which the runtime passes for an absent `this` (an arrow function's).
pub const UNDEFINED: Handle = 0;
/// No such own data property, `Map` entry or private field.
pub const MISSING: Handle = u32::MAX;
/// An accessor, a Proxy, or anything else the runtime can't read without running app code.
pub const BLOCKED: Handle = u32::MAX - 1;

/// A value's kind, as `value_kind` classifies it with built-ins saved at startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Undefined,
    Null,
    Bool,
    Number,
    BigInt,
    String,
    Symbol,
    Function,
    /// An ordinary object.
    Object,
    Array,
    Map,
    Error,
    Promise,
    Proxy,
    Other,
}

impl Kind {
    /// The kind `value_kind` returns as a number; anything unknown is `Other`.
    pub fn from_code(code: u32) -> Self {
        match code {
            0 => Self::Undefined,
            1 => Self::Null,
            2 => Self::Bool,
            3 => Self::Number,
            4 => Self::BigInt,
            5 => Self::String,
            6 => Self::Symbol,
            7 => Self::Function,
            8 => Self::Object,
            9 => Self::Array,
            10 => Self::Map,
            11 => Self::Error,
            12 => Self::Promise,
            13 => Self::Proxy,
            _ => Self::Other,
        }
    }
}

/// What `read_string` wrote into the core's buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Text {
    /// The whole string, this many UTF-8 bytes.
    Whole(usize),
    /// Longer than the buffer: its longest start in whole code points that fits, this many bytes.
    Cut(usize),
    /// A lone surrogate before the buffer's end: the string has no UTF-8 form.
    NotUtf8,
}

/// The `exception` fields `error_field` reads, by number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorFieldName {
    /// The constructor's name, or the `typeof` name for a thrown non-Error.
    Type = 0,
    /// An own data `message` string.
    Message = 1,
    /// An own data `stack` string only; never V8's stack getter.
    Stack = 2,
    /// A `DOMException` named `AbortError` or `TimeoutError`, checked by brand.
    IsCancellation = 3,
}

/// What `error_field` found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorField {
    Text(usize),
    /// Longer than the buffer: the start that fits, in whole code points, this many bytes.
    Cut(usize),
    Bool(bool),
    /// The thrown value has no such field.
    Missing,
    /// The field is there but can't be read without running app code (an accessor `stack`).
    Blocked,
}

/// The guard runtime, as the core reads it. Handles the core gets back from `own_data_property`,
/// `map_get_string_key` and `list_element` are the core's to `release`; the runtime owns the
/// handles it passes in (`this`, the arguments, the returned or thrown value) and releases them
/// itself.
pub trait Host {
    fn value_kind(&mut self, handle: Handle) -> Kind;
    fn read_number(&mut self, handle: Handle) -> f64;
    /// A BigInt that fits in 64 signed bits, or `None`.
    fn read_bigint_i64(&mut self, handle: Handle) -> Option<i64>;
    fn read_bool(&mut self, handle: Handle) -> bool;
    /// Writes the string's UTF-8 into `out`, cut at `out.len()` bytes in whole code points.
    fn read_string(&mut self, handle: Handle, out: &mut [u8]) -> Text;
    /// An ordinary object's own data property: a new handle, [`MISSING`] or [`BLOCKED`].
    fn own_data_property(&mut self, handle: Handle, key: &str) -> Handle;
    /// A `Map`'s entry under a string key: a new handle, [`MISSING`] or [`BLOCKED`].
    fn map_get_string_key(&mut self, handle: Handle, key: &str) -> Handle;
    /// An own data element of a plain `Array` or built-in typed array: a new handle, [`MISSING`]
    /// for a hole or a position past the end, or [`BLOCKED`] for any other object, a subclass of
    /// either, or an accessor element.
    fn list_element(&mut self, handle: Handle, index: u32) -> Handle;
    fn error_field(&mut self, handle: Handle, field: ErrorFieldName, out: &mut [u8]) -> ErrorField;
    /// Nanoseconds on a monotonic clock (`process.hrtime.bigint()`).
    fn now_mono_ns(&mut self) -> u64;
    /// The active span context, read through the OpenTelemetry API (or `dd-trace`'s span when it
    /// is the tracer): trace ID, span ID and flags, or `None` with no span current.
    fn trace_context(&mut self) -> Option<(u128, u64, u32)>;
    fn release(&mut self, handle: Handle);
}
