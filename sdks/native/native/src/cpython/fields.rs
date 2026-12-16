//! Stored-field hops. This answers the question `obj.name` would ask, in the order
//! `PyObject_GenericGetAttr` asks it, without calling anything that question could call:
//!
//! 1. A custom `__getattribute__` or `__getattr__` replaces the type's lookup slot, so anything
//!    but the generic slot is blocked.
//! 2. The class attribute comes from a by-hand scan of each dictionary in the MRO. A hash lookup
//!    such as `_PyType_Lookup` would call a colliding key's `__eq__`.
//! 3. A data descriptor wins over the instance. Only a verified object slot is read. Everything
//!    else, such as a property, is blocked.
//! 4. The instance's own storage comes next. A value there wins over a class attribute that isn't
//!    a data descriptor, as a dataclass default does.
//! 5. With nothing stored, a class attribute would be the answer or would be bound by a
//!    descriptor, so it is blocked. With no class attribute either, the field is absent.

use std::mem::{align_of, size_of};

use pyo3::ffi;
use struct_capture_core::StoredField;

use super::dict::{self, Scan};
use super::layout::{self, InstanceStorage, SharedLookup};
use super::object::Borrowed;
use super::types;

pub(super) fn stored_field<'py>(
    object: Borrowed<'py>,
    name: &str,
    max_entries: usize,
) -> StoredField<Borrowed<'py>> {
    let ty = object.type_ptr();
    if !uses_generic_getattr(ty) {
        return StoredField::Blocked;
    }
    let class_attribute = match class_attribute(ty, name, max_entries) {
        Ok(found) => found,
        Err(answer) => return answer,
    };
    if let Some(attribute) = class_attribute {
        if attribute.is_exactly(&raw mut ffi::PyMemberDescr_Type) {
            return member_slot(object, attribute);
        }
        if is_data_descriptor(attribute) {
            return StoredField::Blocked;
        }
    }
    let nothing_stored = if class_attribute.is_some() {
        StoredField::Blocked
    } else {
        StoredField::Absent
    };
    match layout::instance_storage(object) {
        InstanceStorage::Nothing => nothing_stored,
        InstanceStorage::Values(values) => match values.lookup(name, max_entries) {
            SharedLookup::Found(value) => StoredField::Value(value),
            SharedLookup::NotStored => nothing_stored,
            SharedLookup::OverLimit => StoredField::OverLimit,
            SharedLookup::Unverified => StoredField::Blocked,
        },
        InstanceStorage::Dict(instance_dict) => {
            if class_attribute.is_none() {
                return StoredField::InstanceDict(instance_dict);
            }
            shadowing_value(instance_dict, name, max_entries)
        }
        InstanceStorage::Unverified => StoredField::Blocked,
    }
}

fn uses_generic_getattr(ty: *mut ffi::PyTypeObject) -> bool {
    // SAFETY: a live object's real type. `tp_getattro` is in the public struct. Comparing the
    // address calls nothing.
    let slot = unsafe { (*ty).tp_getattro };
    let generic: ffi::getattrofunc = ffi::PyObject_GenericGetAttr;
    slot.is_some_and(|slot| std::ptr::fn_addr_eq(slot, generic))
}

/// The first class attribute with this name along the MRO, charged against one budget for the
/// whole walk. A custom key in any dictionary the walk visits blocks the read, because a hash
/// lookup could have matched it.
pub(super) fn class_attribute<'py>(
    ty: *mut ffi::PyTypeObject,
    name: &str,
    max_entries: usize,
) -> Result<Option<Borrowed<'py>>, StoredField<Borrowed<'py>>> {
    let mut mro = types::mro(ty).ok_or(StoredField::Blocked)?;
    // This also bounds `PyType_IsSubtype`, which walks the same MRO for a slot.
    if mro.len() > max_entries {
        return Err(StoredField::OverLimit);
    }
    let mut budget = max_entries;
    while let Some(class) = mro.next_class() {
        let class = class.ok_or(StoredField::Blocked)?;
        let class_dict = types::class_dict(class).ok_or(StoredField::Blocked)?;
        match dict::scan(class_dict, name, &mut budget) {
            Scan::Found {
                value,
                custom_key: false,
            } => return Ok(Some(value)),
            Scan::NotFound => {}
            Scan::OverBudget => return Err(StoredField::OverLimit),
            Scan::Found { .. } | Scan::CustomKey | Scan::Fault => return Err(StoredField::Blocked),
        }
    }
    Ok(None)
}

/// What `PyObject_GenericGetAttr` lets win over the instance: a descriptor with both slots. One with
/// only `__set__` has no getter to call, so a stored value still wins.
fn is_data_descriptor(attribute: Borrowed<'_>) -> bool {
    // SAFETY: the attribute's real type is live, and both slots are in the public struct.
    let ty = unsafe { &*attribute.type_ptr() };
    ty.tp_descr_get.is_some() && ty.tp_descr_set.is_some()
}

/// Reads a `__slots__` entry from the instance. The descriptor is an exact `member_descriptor`,
/// so its `__get__` isn't customer code, but this reads what that `__get__` would read rather
/// than calling it.
fn member_slot<'py>(object: Borrowed<'py>, attribute: Borrowed<'py>) -> StoredField<Borrowed<'py>> {
    let descriptor = attribute.as_ptr().cast::<ffi::PyMemberDescrObject>();
    let ty = object.type_ptr();
    // SAFETY: an exact `member_descriptor`, from the public header. `d_member` points at static
    // or type-owned data, and is checked for null.
    let (member, owner) = unsafe {
        let member = (*descriptor).d_member;
        if member.is_null() {
            return StoredField::Blocked;
        }
        (*member, (*descriptor).d_common.d_type)
    };
    // A read with `Py_AUDIT_READ` would fire audit hooks, which are customer code.
    let refused_flags = ffi::Py_AUDIT_READ | ffi::Py_RELATIVE_OFFSET;
    if member.type_code != ffi::Py_T_OBJECT_EX || member.flags & refused_flags != 0 {
        return StoredField::Blocked;
    }
    // SAFETY: both are live types. `PyType_IsSubtype` walks `tp_mro` and dispatches nothing.
    if owner.is_null() || unsafe { ffi::PyType_IsSubtype(ty, owner) } == 0 {
        return StoredField::Blocked;
    }
    let Some(offset) = checked_slot_offset(member.offset, ty) else {
        return StoredField::Blocked;
    };
    // SAFETY: `object` is an instance of the type declaring this member, and the offset was just
    // checked to hold a pointer inside the instance. The instance owns what it points to.
    let value = unsafe {
        let slot = object
            .as_ptr()
            .cast::<u8>()
            .add(offset)
            .cast::<*mut ffi::PyObject>();
        Borrowed::new(*slot)
    };
    value.map_or(StoredField::Absent, StoredField::Value)
}

fn checked_slot_offset(offset: ffi::Py_ssize_t, ty: *mut ffi::PyTypeObject) -> Option<usize> {
    let offset = usize::try_from(offset).ok()?;
    // SAFETY: a live type, and `tp_basicsize` is in the public struct.
    let instance_size = usize::try_from(unsafe { (*ty).tp_basicsize }).ok()?;
    let end = offset.checked_add(size_of::<*mut ffi::PyObject>())?;
    let in_object = offset >= size_of::<ffi::PyObject>() && end <= instance_size;
    (in_object && offset.is_multiple_of(align_of::<*mut ffi::PyObject>())).then_some(offset)
}

/// A class attribute that isn't a data descriptor exists, and the instance has a dict. A stored
/// entry wins, even over a custom key, as in any dictionary read. Without one the class attribute
/// is the answer, which this doesn't read.
fn shadowing_value<'py>(
    instance_dict: Borrowed<'py>,
    name: &str,
    max_entries: usize,
) -> StoredField<Borrowed<'py>> {
    if !instance_dict.is_exact_dict() {
        return StoredField::Blocked;
    }
    let mut budget = max_entries;
    match dict::scan(instance_dict, name, &mut budget) {
        Scan::Found { value, .. } => StoredField::Value(value),
        Scan::OverBudget => StoredField::OverLimit,
        Scan::NotFound | Scan::CustomKey | Scan::Fault => StoredField::Blocked,
    }
}

/// What an instance itself stores under `name`, whatever its class defines. The native capture
/// policy read uses it to prove that nothing on an instance shadows a class attribute, without
/// building the instance's `__dict__` and without a lookup that could call a custom key's `__eq__`.
pub enum InstanceValue<'py> {
    Stored(Borrowed<'py>),
    NotStored,
    /// An unverified layout, a custom key, or more entries than the caller allows.
    Unknown,
}

pub fn instance_value<'py>(
    _layout: layout::VerifiedLayout,
    object: Borrowed<'py>,
    name: &str,
    max_entries: usize,
) -> InstanceValue<'py> {
    match layout::instance_storage(object) {
        InstanceStorage::Nothing => InstanceValue::NotStored,
        InstanceStorage::Values(values) => match values.lookup(name, max_entries) {
            SharedLookup::Found(value) => InstanceValue::Stored(value),
            SharedLookup::NotStored => InstanceValue::NotStored,
            SharedLookup::OverLimit | SharedLookup::Unverified => InstanceValue::Unknown,
        },
        InstanceStorage::Dict(instance_dict) => {
            dict_value(_layout, instance_dict, name, max_entries)
        }
        InstanceStorage::Unverified => InstanceValue::Unknown,
    }
}

/// What an exact dict holds under `name`, found by walking its table: no key is hashed or
/// compared, so a key with its own `__eq__` never runs. A dict holding such a key is `Unknown`
/// whether or not `name` is there, since a hash lookup could have matched that key instead, and so
/// is one with more than `max_entries` table slots, deleted ones included.
pub fn dict_value<'py>(
    _layout: layout::VerifiedLayout,
    dict: Borrowed<'py>,
    name: &str,
    max_entries: usize,
) -> InstanceValue<'py> {
    if !dict.is_exact_dict() {
        return InstanceValue::Unknown;
    }
    let mut budget = max_entries;
    match dict::scan(dict, name, &mut budget) {
        Scan::Found {
            value,
            custom_key: false,
        } => InstanceValue::Stored(value),
        Scan::NotFound => InstanceValue::NotStored,
        Scan::Found { .. } | Scan::CustomKey | Scan::OverBudget | Scan::Fault => {
            InstanceValue::Unknown
        }
    }
}

/// Whether `getattr` on an instance of `ty` answers from the instance alone for `name`: the type
/// uses the generic lookup and no class along its MRO defines `name`. `None` when that cannot be
/// proved within `max_entries` (a custom key, an unverified layout, a longer walk). The walk scans
/// every class dictionary, so callers prove it once per type version, not per read.
pub fn class_lacks(
    _layout: layout::VerifiedLayout,
    ty: *mut ffi::PyTypeObject,
    name: &str,
    max_entries: usize,
) -> Option<bool> {
    if !uses_generic_getattr(ty) {
        return Some(false);
    }
    match class_attribute(ty, name, max_entries) {
        Ok(None) => Some(true),
        Ok(Some(_)) => Some(false),
        Err(_) => None,
    }
}
