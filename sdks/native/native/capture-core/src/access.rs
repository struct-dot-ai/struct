//! The boundary to the running interpreter. The CPython adapter implements
//! [`ObjectAccess`]; everything the core can learn about an object goes through it.
//!
//! The contract for an implementation: no method may run customer code. A method that
//! cannot answer without doing so returns a blocked answer, never an attempt. An `Err`
//! is reserved for a fault in the adapter itself, which is reported apart from unusable
//! values.

#![forbid(unsafe_code)]

/// A fault in the capture machinery, not a property of the application's data.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CaptureFault;

/// A read root that resolves to an application object.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ObjectRoot {
    /// A parameter or local, by the slot the binding step resolved.
    Binding(u32),
    /// The value the target actually returned.
    Result,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RootLookup<O> {
    Object(O),
    /// Not assigned at this point, or no result exists here.
    Unbound,
    Blocked,
}

/// An object's exact type. `Int`, `Float`, `Str` and `Dict` mean exactly that builtin:
/// a subclass, enum or custom mapping is `Other`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ObjectClass {
    None,
    Bool(bool),
    Int(i64),
    /// An exact int that doesn't fit in signed 64 bits.
    IntOutOfRange,
    Float(f64),
    /// A JavaScript Number, which has one type for both: it projects to `float`, and to `int`
    /// when it is a safe integer (at most 2^53 - 1 from zero, with no fraction). The CPython
    /// adapter never answers this.
    Number(f64),
    Str,
    Dict {
        len: usize,
    },
    Other,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StringRead<'a> {
    Utf8(&'a str),
    /// Longer than `max_bytes`, found without building the whole encoding: the longest start of
    /// it, in whole code points, that fits in `max_bytes` of UTF-8.
    TooLong(&'a str),
    /// Lone surrogates: the string has no UTF-8 form.
    NotUtf8,
}

/// How a dictionary key relates to a string lookup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KeyClass {
    /// An exact `str`, compared with [`ObjectAccess::key_equals`].
    ExactStr,
    /// A builtin such as `int` or `None`, which can't equal a string.
    CannotEqualStr,
    /// A custom key or `str` subclass. Its `__eq__` is never called, so it can't be ruled
    /// out, and the lookup can't prove absence if nothing else matches.
    Custom,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DictEntry<O> {
    pub key: O,
    pub key_class: KeyClass,
    pub value: O,
}

/// Position in a dictionary scan, owned by the adapter's iteration.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DictCursor(pub usize);

/// The outcome of a stored-field hop on a non-builtin object. A class attribute,
/// `__getattr__` or custom `__getattribute__` can make `obj.name` resolve somewhere the layout
/// doesn't show, so the adapter answers `Blocked` when one of those could apply. A value stored on
/// the instance wins over a class attribute that isn't a data descriptor, so that case is `Value`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoredField<O> {
    /// A verified slot, an inline instance value or an instance dictionary entry held this value.
    Value(O),
    /// The field lives in this exact instance dictionary, which already exists. The core scans
    /// it under the same limits as any other dictionary. The adapter must not build one just
    /// to answer: fetching `__dict__` changes the object.
    InstanceDict(O),
    /// The verified layout proves the field doesn't exist.
    Absent,
    /// Proving the answer would mean scanning more than `max_entries` entries.
    OverLimit,
    /// A descriptor, custom `__getattribute__` or unverified layout.
    Blocked,
}

/// A built-in `exception.*` read.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExceptionField {
    Type,
    IsCancellation,
    Message,
    Stacktrace,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExceptionValue<'a> {
    Bool(bool),
    Text(&'a str),
    TextTooLong,
    /// Over the limit, with the part of it kept: a message's longest start that fits, or a stack
    /// trace's innermost frames that fit.
    TextCut(&'a str),
    /// No exception exists at this execution point.
    Unavailable,
    /// The value can't be read without running customer code, such as a custom `__str__`.
    Blocked,
}

/// Read-only, non-dispatching access to one trigger's application state. Handles are
/// borrowed for the callback and never retained past it.
pub trait ObjectAccess {
    type Object: Copy;

    fn root(&mut self, root: ObjectRoot) -> Result<RootLookup<Self::Object>, CaptureFault>;

    fn classify(&mut self, object: Self::Object) -> Result<ObjectClass, CaptureFault>;

    /// Called only on [`ObjectClass::Str`]. Checks the length before building an encoding, and
    /// doesn't cache a UTF-8 form on the customer's string.
    fn string(
        &mut self,
        object: Self::Object,
        max_bytes: usize,
    ) -> Result<StringRead<'_>, CaptureFault>;

    /// Next entry of an exact dictionary, called only on [`ObjectClass::Dict`].
    fn dict_next(
        &mut self,
        dict: Self::Object,
        cursor: &mut DictCursor,
    ) -> Result<Option<DictEntry<Self::Object>>, CaptureFault>;

    /// Compares an exact-string key to a literal, called only on [`KeyClass::ExactStr`].
    fn key_equals(&mut self, key: Self::Object, literal: &str) -> Result<bool, CaptureFault>;

    /// Called only on [`ObjectClass::Other`]. Inspects verified layout and nothing else. A
    /// lookup through `_PyType_Lookup` would call a colliding class-dictionary key's `__eq__`,
    /// so any scan of a class dictionary here is by hand and stays within `max_entries`.
    fn stored_field(
        &mut self,
        object: Self::Object,
        name: &str,
        max_entries: usize,
    ) -> Result<StoredField<Self::Object>, CaptureFault>;

    /// A `['name']` step on [`ObjectClass::Other`]. CPython has no such read: a custom mapping's
    /// `__getitem__` is customer code, so the default answers `Blocked`, as the core always has.
    /// Node reads an ordinary object's own data property and a `Map`'s string-keyed entry here,
    /// under the same rules as `stored_field`.
    fn keyed_field(
        &mut self,
        _object: Self::Object,
        _key: &str,
        _max_entries: usize,
    ) -> Result<StoredField<Self::Object>, CaptureFault> {
        Ok(StoredField::Blocked)
    }

    /// Read one position without dispatching or searching inherited properties.
    fn indexed_field(
        &mut self,
        _object: Self::Object,
        _index: u32,
    ) -> Result<StoredField<Self::Object>, CaptureFault> {
        Ok(StoredField::Blocked)
    }

    fn exception(
        &mut self,
        field: ExceptionField,
        max_bytes: usize,
    ) -> Result<ExceptionValue<'_>, CaptureFault>;
}
