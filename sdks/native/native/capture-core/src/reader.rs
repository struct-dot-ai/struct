//! Walks one path through application objects without running customer code. Every outcome
//! is an owned [`RawRead`], so no handle outlives the walk.

#![forbid(unsafe_code)]

use crate::access::{
    CaptureFault, DictCursor, ExceptionField, ExceptionValue, KeyClass, ObjectAccess, ObjectClass,
    ObjectRoot, RootLookup, StoredField, StringRead,
};
use crate::evaluator::TriggerInputs;
use crate::limits::ReadLimits;
use crate::plan::{ReadPath, Root, Step};
use crate::value::{FieldValue, FiniteF64, Presence, SafeValue, ScalarType, ValueIssue};

/// A path's result before a capture's declared type is applied. Captures of one path with
/// different declared types share this, and presence tests read it directly.
#[derive(Clone, Debug, PartialEq)]
pub enum RawRead {
    Value(SafeValue),
    /// A JavaScript Number: valid as `float`, and as `int` when it is a safe integer.
    Number(FiniteF64),
    /// A value of this type was found but is over a limit. It is `limit_exceeded` for a
    /// capture of that type and `type_mismatch` for any other.
    OverLimit(ScalarType),
    /// A string over the read limit, with the part kept of it: its longest start that fits, or,
    /// for a stack trace, its innermost frames that fit. It is `limit_exceeded` like
    /// `OverLimit(String)`; a native event sends the part kept, marked `truncated`, and `==` or
    /// `!=` against any usable string is still decided.
    LongText(Box<str>),
    /// A string that is not valid UTF-8 (a lone surrogate): `invalid_string` for a string
    /// capture and `type_mismatch` for any other.
    InvalidText,
    Unusable {
        issue: ValueIssue,
        presence: Presence,
    },
}

impl RawRead {
    fn unusable(issue: ValueIssue, presence: Presence) -> Self {
        Self::Unusable { issue, presence }
    }

    /// Applies a declared type. A CPython integer isn't a float; a finite JavaScript Number
    /// projects to float and, when safe, integer. Booleans remain distinct.
    pub(crate) fn project(&self, ty: ScalarType) -> FieldValue {
        match self {
            Self::Value(value) if value.scalar_type() == ty => FieldValue::valid(value.clone()),
            Self::Value(_) => FieldValue::unusable(ValueIssue::TypeMismatch, Presence::Present),
            Self::Number(number) => match ty {
                ScalarType::Float => FieldValue::valid(SafeValue::Float(*number)),
                ScalarType::Int => match safe_integer(number.get()) {
                    Some(integer) => FieldValue::valid(SafeValue::Int(integer)),
                    None => FieldValue::unusable(ValueIssue::TypeMismatch, Presence::Present),
                },
                ScalarType::Bool | ScalarType::String => {
                    FieldValue::unusable(ValueIssue::TypeMismatch, Presence::Present)
                }
            },
            Self::OverLimit(found) if *found == ty => {
                FieldValue::unusable(ValueIssue::LimitExceeded, Presence::Present)
            }
            Self::OverLimit(_) => FieldValue::unusable(ValueIssue::TypeMismatch, Presence::Present),
            Self::LongText(start) if ty == ScalarType::String => {
                FieldValue::over_limit_text(start.clone())
            }
            Self::LongText(_) => FieldValue::unusable(ValueIssue::TypeMismatch, Presence::Present),
            Self::InvalidText if ty == ScalarType::String => {
                FieldValue::unusable(ValueIssue::InvalidString, Presence::Present)
            }
            Self::InvalidText => FieldValue::unusable(ValueIssue::TypeMismatch, Presence::Present),
            Self::Unusable { issue, presence } => FieldValue::unusable(*issue, *presence),
        }
    }

    pub fn presence(&self) -> Presence {
        match self {
            Self::Value(_)
            | Self::Number(_)
            | Self::OverLimit(_)
            | Self::LongText(_)
            | Self::InvalidText => Presence::Present,
            Self::Unusable { presence, .. } => *presence,
        }
    }

    /// The reason this read has no value, or `None` for a value or an over-limit value,
    /// whose issue depends on the declared type.
    pub fn issue(&self) -> Option<ValueIssue> {
        match self {
            Self::Value(_)
            | Self::Number(_)
            | Self::OverLimit(_)
            | Self::LongText(_)
            | Self::InvalidText => None,
            Self::Unusable { issue, .. } => Some(*issue),
        }
    }
}

/// The integer a JavaScript Number holds when it is a safe integer: no fraction, and at most
/// `Number.MAX_SAFE_INTEGER` (2^53 - 1) from zero, so every integer up to it has its own Number.
fn safe_integer(number: f64) -> Option<i64> {
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    if number.fract() != 0.0 || number.abs() > MAX_SAFE_INTEGER {
        return None;
    }
    // Exact: an integral value within 2^53 converts without rounding.
    Some(number as i64)
}

/// Reads one path. A fault in the adapter leaves the value blocked and is counted in
/// `faults`, so it stays apart from what the application's data did.
pub(crate) fn read_path<A: ObjectAccess>(
    path: &ReadPath,
    access: &mut A,
    inputs: &TriggerInputs<'_>,
    limits: &ReadLimits,
    faults: &mut u32,
) -> RawRead {
    let outcome = match path.root {
        Root::Binding(slot) => walk(access, ObjectRoot::Binding(slot), &path.steps, limits),
        Root::Result => walk(access, ObjectRoot::Result, &path.steps, limits),
        Root::Start(slot) => Ok(read_start(inputs, usize::from(slot.0))),
        Root::DurationNs => Ok(read_duration_ns(inputs)),
        Root::DurationS => Ok(read_duration_s(inputs)),
        Root::Exception(field) => read_exception(access, field, limits),
    };
    outcome.unwrap_or_else(|CaptureFault| {
        *faults = faults.saturating_add(1);
        RawRead::unusable(ValueIssue::BlockedRead, Presence::Unknown)
    })
}

fn read_start(inputs: &TriggerInputs<'_>, slot: usize) -> RawRead {
    let saved = inputs.start.and_then(|slots| slots.get(slot));
    match saved {
        Some(field) => match (field.value(), field.issue()) {
            (Some(value), _) => RawRead::Value(value.clone()),
            // A string over the limit keeps the part kept of it, so `start['x']` is the same.
            (None, Some(_)) if field.long_text().is_some() => {
                RawRead::LongText(field.long_text().unwrap_or_default().into())
            }
            // A string with no UTF-8 form keeps its type too: `invalid_string` for a string
            // capture of `start['x']`, `type_mismatch` for any other.
            (None, Some(ValueIssue::InvalidString)) if field.presence() == Presence::Present => {
                RawRead::InvalidText
            }
            (None, Some(issue)) => RawRead::unusable(issue, field.presence()),
            (None, None) => RawRead::unusable(ValueIssue::BlockedRead, Presence::Unknown),
        },
        None => RawRead::unusable(ValueIssue::Missing, Presence::Absent),
    }
}

fn read_duration_ns(inputs: &TriggerInputs<'_>) -> RawRead {
    match inputs.elapsed_ns {
        Some(elapsed) => match i64::try_from(elapsed) {
            Ok(elapsed) => RawRead::Value(SafeValue::Int(elapsed)),
            Err(_) => RawRead::OverLimit(ScalarType::Int),
        },
        None => RawRead::unusable(ValueIssue::Missing, Presence::Absent),
    }
}

fn read_duration_s(inputs: &TriggerInputs<'_>) -> RawRead {
    let seconds = inputs
        .elapsed_ns
        .and_then(|elapsed| FiniteF64::new(elapsed as f64 / 1e9));
    match seconds {
        Some(seconds) => RawRead::Value(SafeValue::Float(seconds)),
        None => RawRead::unusable(ValueIssue::Missing, Presence::Absent),
    }
}

fn read_exception<A: ObjectAccess>(
    access: &mut A,
    field: ExceptionField,
    limits: &ReadLimits,
) -> Result<RawRead, CaptureFault> {
    Ok(match access.exception(field, limits.max_string_bytes)? {
        ExceptionValue::Bool(value) => RawRead::Value(SafeValue::Bool(value)),
        ExceptionValue::Text(text) => bounded_text(text, limits),
        ExceptionValue::TextTooLong => RawRead::OverLimit(ScalarType::String),
        ExceptionValue::TextCut(kept) => RawRead::LongText(kept.into()),
        ExceptionValue::Unavailable => RawRead::unusable(ValueIssue::Missing, Presence::Absent),
        ExceptionValue::Blocked => RawRead::unusable(ValueIssue::BlockedRead, Presence::Unknown),
    })
}

fn bounded_text(text: &str, limits: &ReadLimits) -> RawRead {
    if text.len() > limits.max_string_bytes {
        return RawRead::OverLimit(ScalarType::String);
    }
    RawRead::Value(SafeValue::Str(text.into()))
}

fn walk<A: ObjectAccess>(
    access: &mut A,
    root: ObjectRoot,
    steps: &[Step],
    limits: &ReadLimits,
) -> Result<RawRead, CaptureFault> {
    let mut object = match access.root(root)? {
        RootLookup::Object(object) => object,
        RootLookup::Unbound => return Ok(RawRead::unusable(ValueIssue::Missing, Presence::Absent)),
        RootLookup::Blocked => {
            return Ok(RawRead::unusable(
                ValueIssue::BlockedRead,
                Presence::Unknown,
            ))
        }
    };
    for step in steps {
        match hop(access, object, step, limits)? {
            Hop::Next(next) => object = next,
            Hop::Stop(read) => return Ok(read),
        }
    }
    finish(access, object, limits)
}

enum Hop<O> {
    Next(O),
    Stop(RawRead),
}

fn hop<A: ObjectAccess>(
    access: &mut A,
    object: A::Object,
    step: &Step,
    limits: &ReadLimits,
) -> Result<Hop<A::Object>, CaptureFault> {
    let no_such_path = RawRead::unusable(ValueIssue::TypeMismatch, Presence::Absent);
    match (access.classify(object)?, step) {
        // A step past None or a scalar proves the path doesn't exist, without touching
        // anything that could run code.
        (ObjectClass::None, _) => Ok(Hop::Stop(RawRead::unusable(
            ValueIssue::Missing,
            Presence::Absent,
        ))),
        (
            ObjectClass::Bool(_)
            | ObjectClass::Int(_)
            | ObjectClass::IntOutOfRange
            | ObjectClass::Float(_)
            | ObjectClass::Number(_)
            | ObjectClass::Str,
            _,
        ) => Ok(Hop::Stop(no_such_path)),
        (ObjectClass::Dict { .. }, Step::Stored(_)) => Ok(Hop::Stop(no_such_path)),
        (ObjectClass::Dict { .. }, Step::Index(_)) => Ok(Hop::Stop(RawRead::unusable(
            ValueIssue::BlockedRead,
            Presence::Unknown,
        ))),
        (ObjectClass::Dict { len }, Step::Key(key)) => {
            dict_lookup(access, object, len, key, limits)
        }
        // A keyed step on anything else goes through `keyed_field`, which CPython answers blocked:
        // indexing would dispatch `__getitem__`.
        (ObjectClass::Other, step) => {
            let found = match step {
                Step::Key(key) => access.keyed_field(object, key, limits.max_dict_entries)?,
                Step::Stored(name) => access.stored_field(object, name, limits.max_dict_entries)?,
                Step::Index(index) => access.indexed_field(object, *index)?,
            };
            match found {
                StoredField::Value(value) => Ok(Hop::Next(value)),
                StoredField::InstanceDict(dict) => match (access.classify(dict)?, step) {
                    (ObjectClass::Dict { len }, Step::Key(name) | Step::Stored(name)) => {
                        dict_lookup(access, dict, len, name, limits)
                    }
                    _ => Ok(Hop::Stop(RawRead::unusable(
                        ValueIssue::BlockedRead,
                        Presence::Unknown,
                    ))),
                },
                StoredField::Absent => Ok(Hop::Stop(RawRead::unusable(
                    ValueIssue::Missing,
                    Presence::Absent,
                ))),
                StoredField::OverLimit => Ok(Hop::Stop(RawRead::unusable(
                    ValueIssue::LimitExceeded,
                    Presence::Unknown,
                ))),
                StoredField::Blocked => Ok(Hop::Stop(RawRead::unusable(
                    ValueIssue::BlockedRead,
                    Presence::Unknown,
                ))),
            }
        }
    }
}

/// Finds a literal key by scanning, because a hash lookup would call a colliding custom
/// key's `__eq__`. A dictionary over the limit is refused before the scan, even when it
/// holds the key. An exact-string match wins over any custom key. With no match, a custom
/// key seen on the way means absence can't be proved.
fn dict_lookup<A: ObjectAccess>(
    access: &mut A,
    dict: A::Object,
    len: usize,
    key: &str,
    limits: &ReadLimits,
) -> Result<Hop<A::Object>, CaptureFault> {
    if len > limits.max_dict_entries {
        return Ok(Hop::Stop(RawRead::unusable(
            ValueIssue::LimitExceeded,
            Presence::Unknown,
        )));
    }
    let mut cursor = DictCursor::default();
    let mut saw_custom_key = false;
    let mut scanned = 0usize;
    while let Some(entry) = access.dict_next(dict, &mut cursor)? {
        scanned = scanned.saturating_add(1);
        if scanned > limits.max_dict_entries {
            // The dictionary doesn't match the length it reported, so nothing it says can
            // be relied on.
            return Ok(Hop::Stop(RawRead::unusable(
                ValueIssue::BlockedRead,
                Presence::Unknown,
            )));
        }
        match entry.key_class {
            KeyClass::ExactStr => {
                if access.key_equals(entry.key, key)? {
                    return Ok(Hop::Next(entry.value));
                }
            }
            KeyClass::CannotEqualStr => {}
            KeyClass::Custom => saw_custom_key = true,
        }
    }
    Ok(Hop::Stop(if saw_custom_key {
        RawRead::unusable(ValueIssue::BlockedRead, Presence::Unknown)
    } else {
        RawRead::unusable(ValueIssue::Missing, Presence::Absent)
    }))
}

/// Copies the final value. Its reference isn't retained.
fn finish<A: ObjectAccess>(
    access: &mut A,
    object: A::Object,
    limits: &ReadLimits,
) -> Result<RawRead, CaptureFault> {
    let wrong_type = RawRead::unusable(ValueIssue::TypeMismatch, Presence::Present);
    Ok(match access.classify(object)? {
        ObjectClass::None => RawRead::unusable(ValueIssue::Null, Presence::Present),
        ObjectClass::Bool(value) => RawRead::Value(SafeValue::Bool(value)),
        ObjectClass::Int(value) => RawRead::Value(SafeValue::Int(value)),
        ObjectClass::IntOutOfRange => RawRead::OverLimit(ScalarType::Int),
        ObjectClass::Float(value) => match FiniteF64::new(value) {
            Some(value) => RawRead::Value(SafeValue::Float(value)),
            None => wrong_type,
        },
        ObjectClass::Number(value) => match FiniteF64::new(value) {
            Some(value) => RawRead::Number(value),
            None => wrong_type,
        },
        ObjectClass::Str => match access.string(object, limits.max_string_bytes)? {
            StringRead::Utf8(text) => bounded_text(text, limits),
            StringRead::TooLong(start) => RawRead::LongText(start.into()),
            StringRead::NotUtf8 => RawRead::InvalidText,
        },
        ObjectClass::Dict { .. } | ObjectClass::Other => wrong_type,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(value: f64) -> RawRead {
        RawRead::Number(FiniteF64::new(value).unwrap())
    }

    #[test]
    fn a_javascript_number_is_a_float_and_an_int_only_when_it_is_a_safe_integer() {
        // Node's Numbers have one type: every finite one is a valid `float`, and one with no
        // fraction within 2^53 - 1 of zero is also a valid `int`.
        assert_eq!(
            number(2.5).project(ScalarType::Float).value(),
            Some(&SafeValue::Float(FiniteF64::new(2.5).unwrap()))
        );
        assert_eq!(
            number(2.5).project(ScalarType::Int).issue(),
            Some(ValueIssue::TypeMismatch)
        );
        assert_eq!(
            number(-7.0).project(ScalarType::Int).value(),
            Some(&SafeValue::Int(-7))
        );
        let largest = 9_007_199_254_740_991.0;
        assert_eq!(
            number(largest).project(ScalarType::Int).value(),
            Some(&SafeValue::Int(9_007_199_254_740_991))
        );
        assert_eq!(
            number(largest + 1.0).project(ScalarType::Int).issue(),
            Some(ValueIssue::TypeMismatch)
        );
        assert_eq!(
            number(-largest - 1.0).project(ScalarType::Int).issue(),
            Some(ValueIssue::TypeMismatch)
        );
        assert_eq!(
            number(1.0).project(ScalarType::String).issue(),
            Some(ValueIssue::TypeMismatch)
        );
        assert_eq!(number(0.0).presence(), Presence::Present);
        assert_eq!(number(0.0).issue(), None);
    }
}
