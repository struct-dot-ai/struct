//! The only values that survive a callback: owned scalars and the reason a value is
//! unusable. Application objects never appear here.

#![forbid(unsafe_code)]

use std::mem::size_of_val;

/// The type a capture declares.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScalarType {
    Bool,
    Int,
    Float,
    String,
}

/// A binary64 float that is neither NaN nor infinite.
#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
pub struct FiniteF64(f64);

impl FiniteF64 {
    pub fn new(value: f64) -> Option<Self> {
        value.is_finite().then_some(Self(value))
    }

    pub fn get(self) -> f64 {
        self.0
    }
}

/// An owned, type-exact scalar. There is no conversion between these types.
#[derive(Clone, Debug, PartialEq)]
pub enum SafeValue {
    Bool(bool),
    Int(i64),
    Float(FiniteF64),
    Str(Box<str>),
}

impl SafeValue {
    pub fn scalar_type(&self) -> ScalarType {
        match self {
            Self::Bool(_) => ScalarType::Bool,
            Self::Int(_) => ScalarType::Int,
            Self::Float(_) => ScalarType::Float,
            Self::Str(_) => ScalarType::String,
        }
    }

    /// Heap bytes this value owns.
    pub fn heap_bytes(&self) -> usize {
        match self {
            Self::Str(text) => text.len(),
            Self::Bool(_) | Self::Int(_) | Self::Float(_) => 0,
        }
    }
}

/// Why a read produced no usable value. `as_str` gives the names exported in
/// `struct.capture.field_states`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ValueIssue {
    Missing,
    Null,
    TypeMismatch,
    BlockedRead,
    LimitExceeded,
    /// A string that is not valid UTF-8 (a lone surrogate): it cannot be sent as text.
    InvalidString,
}

impl ValueIssue {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Null => "null",
            Self::TypeMismatch => "type_mismatch",
            Self::BlockedRead => "blocked_read",
            Self::LimitExceeded => "limit_exceeded",
            Self::InvalidString => "invalid_string",
        }
    }
}

/// What is safely known about whether a path exists. A found value of the wrong type is
/// still `Present`, and an inspection that could not finish is `Unknown`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Presence {
    Present,
    Absent,
    Unknown,
}

/// A captured field: its value or the reason it has none, plus what is known of presence.
#[derive(Clone, Debug, PartialEq)]
pub struct FieldValue {
    value: Result<SafeValue, ValueIssue>,
    presence: Presence,
    /// For a string over the read limit (`limit_exceeded`): the part kept within the limit, its
    /// longest start or, for an exception's stack trace, the innermost frames that fit.
    long_text: Option<Box<str>>,
}

impl FieldValue {
    pub(crate) fn valid(value: SafeValue) -> Self {
        Self {
            value: Ok(value),
            presence: Presence::Present,
            long_text: None,
        }
    }

    pub(crate) fn unusable(issue: ValueIssue, presence: Presence) -> Self {
        Self {
            value: Err(issue),
            presence,
            long_text: None,
        }
    }

    /// A string over the read limit: `limit_exceeded`, with the part that fits kept (its start, or
    /// a stack trace's innermost frames).
    pub(crate) fn over_limit_text(start: Box<str>) -> Self {
        Self {
            value: Err(ValueIssue::LimitExceeded),
            presence: Presence::Present,
            long_text: Some(start),
        }
    }

    pub(crate) const fn blocked() -> Self {
        Self {
            value: Err(ValueIssue::BlockedRead),
            presence: Presence::Unknown,
            long_text: None,
        }
    }

    pub fn value(&self) -> Option<&SafeValue> {
        self.value.as_ref().ok()
    }

    pub fn issue(&self) -> Option<ValueIssue> {
        self.value.as_ref().err().copied()
    }

    pub fn presence(&self) -> Presence {
        self.presence
    }

    /// For a `limit_exceeded` string: the part kept within the read limit, either its longest
    /// start or, for a stack trace, the innermost frames that fit. The whole string is longer
    /// than this, in UTF-8 bytes.
    pub fn long_text(&self) -> Option<&str> {
        self.long_text.as_deref()
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.value()
            .map_or(0, SafeValue::heap_bytes)
            .saturating_add(self.long_text.as_ref().map_or(0, |start| start.len()))
    }
}

/// The start values an admitted invocation owns. An end-phase `start['alias']` reads these
/// and never touches the application again.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StartSlots {
    values: Box<[FieldValue]>,
}

impl StartSlots {
    pub(crate) fn new(values: Vec<FieldValue>) -> Self {
        Self {
            values: values.into_boxed_slice(),
        }
    }

    pub fn get(&self, slot: usize) -> Option<&FieldValue> {
        self.values.get(slot)
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Bytes charged against the tracking allowance.
    pub fn owned_bytes(&self) -> usize {
        self.values
            .iter()
            .fold(size_of_val(&*self.values), |total, value| {
                total.saturating_add(value.heap_bytes())
            })
    }
}
