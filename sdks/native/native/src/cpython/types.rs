//! Facts about a type read from its C struct, never through its metaclass.

use pyo3::ffi;

use super::dict::{self, Scan};
use super::object::Borrowed;

/// The type's method resolution order, as attribute lookup itself reads it.
pub(super) fn mro<'py>(ty: *mut ffi::PyTypeObject) -> Option<Mro<'py>> {
    // SAFETY: `ty` is a live type: an object's real type or an entry in an MRO. A live object
    // keeps its type alive for `'py`, and a type keeps its MRO. `tp_mro` is in the public struct.
    let tuple = unsafe { Borrowed::new((*ty).tp_mro) }?;
    if !tuple.is_exact_tuple() {
        return None;
    }
    // SAFETY: an exact tuple.
    let size = unsafe { ffi::PyTuple_GET_SIZE(tuple.as_ptr()) };
    Some(Mro {
        tuple,
        size,
        next: 0,
    })
}

pub(super) struct Mro<'py> {
    tuple: Borrowed<'py>,
    size: ffi::Py_ssize_t,
    next: ffi::Py_ssize_t,
}

impl Mro<'_> {
    /// How many classes a walk would visit. A custom `mro()` can repeat a class any number of times.
    pub(super) fn len(&self) -> usize {
        usize::try_from(self.size).unwrap_or(usize::MAX)
    }

    /// The next class, `Some(None)` for an entry that isn't a type.
    pub(super) fn next_class(&mut self) -> Option<Option<*mut ffi::PyTypeObject>> {
        if self.next >= self.size {
            return None;
        }
        // SAFETY: an exact tuple and an index in range. The tuple owns its items.
        let item = unsafe { Borrowed::new(ffi::PyTuple_GET_ITEM(self.tuple.as_ptr(), self.next)) };
        self.next = self.next.saturating_add(1);
        Some(item.and_then(|item| {
            // SAFETY: reads flags from the item's real type.
            let is_type =
                unsafe { ffi::PyType_FastSubclass(item.type_ptr(), ffi::Py_TPFLAGS_TYPE_SUBCLASS) };
            (is_type != 0).then(|| item.as_ptr().cast::<ffi::PyTypeObject>())
        }))
    }
}

/// A class's own dictionary. In 3.12 a static builtin's `tp_dict` is null and its dictionary is
/// held per interpreter, so this asks `PyType_GetDict`, which never dispatches.
pub(super) fn class_dict<'py>(class: *mut ffi::PyTypeObject) -> Option<Borrowed<'py>> {
    // SAFETY: a live type, see `mro`. The new reference goes straight back, and the type or
    // interpreter still owns the dictionary, so the decrement can't free it.
    let dict = unsafe {
        let dict = ffi::PyType_GetDict(class);
        if !dict.is_null() {
            ffi::Py_DECREF(dict);
        }
        Borrowed::new(dict)
    }?;
    dict.is_exact_dict().then_some(dict)
}

pub(super) fn is_heap_type(ty: *mut ffi::PyTypeObject) -> bool {
    // SAFETY: a live type, and `tp_flags` is in the public struct.
    unsafe { (*ty).tp_flags & ffi::Py_TPFLAGS_HEAPTYPE != 0 }
}

/// The original type.__getattribute__ wrapper, including an explicit alias to it. Inspect the
/// public descriptor struct rather than trusting a mutable dictionary's spelling.
pub(super) fn is_type_getattribute(value: Borrowed<'_>) -> bool {
    if !value.is_exactly(&raw mut ffi::PyWrapperDescr_Type) {
        return false;
    }
    // SAFETY: an exact wrapper descriptor and the static builtin type's public slot.
    unsafe {
        let descriptor = &*value.as_ptr().cast::<ffi::PyWrapperDescrObject>();
        std::ptr::eq(descriptor.d_common.d_type, &raw mut ffi::PyType_Type)
            && ffi::PyType_Type
                .tp_getattro
                .is_some_and(|slot| descriptor.d_wrapped == slot as *mut _)
    }
}

/// The original type.mro method descriptor. CPython's static method table is independent of
/// changes to type's dictionary. The fixed bound also protects this metadata walk.
pub(super) fn is_type_mro(value: Borrowed<'_>) -> bool {
    if !value.is_exactly(&raw mut ffi::PyMethodDescr_Type) {
        return false;
    }
    // SAFETY: an exact method descriptor and a static null-terminated builtin method table.
    unsafe {
        let descriptor = &*value.as_ptr().cast::<ffi::PyMethodDescrObject>();
        if !std::ptr::eq(descriptor.d_common.d_type, &raw mut ffi::PyType_Type) {
            return false;
        }
        let mut entry = ffi::PyType_Type.tp_methods;
        for _ in 0..128 {
            if entry.is_null() || (*entry).ml_name.is_null() {
                break;
            }
            if std::ffi::CStr::from_ptr((*entry).ml_name) == c"mro" {
                return std::ptr::eq(descriptor.d_method, entry);
            }
            entry = entry.add(1);
        }
    }
    false
}

pub(super) enum ModuleName<'py> {
    Text(Borrowed<'py>),
    Absent,
    /// The class dictionary is over the limit.
    OverLimit,
    /// Not an exact `str`, or a custom key in the dictionary could have held it.
    Unreadable,
}

/// What `type.__module__` would give a heap type, from the type's own dictionary.
pub(super) fn heap_module<'py>(ty: *mut ffi::PyTypeObject, budget: &mut usize) -> ModuleName<'py> {
    let Some(class_dict) = class_dict(ty) else {
        return ModuleName::Unreadable;
    };
    match dict::scan(class_dict, "__module__", budget) {
        Scan::Found {
            value,
            custom_key: false,
        } if value.is_exact_str() => ModuleName::Text(value),
        Scan::NotFound => ModuleName::Absent,
        Scan::OverBudget => ModuleName::OverLimit,
        Scan::Found { .. } | Scan::CustomKey | Scan::Fault => ModuleName::Unreadable,
    }
}

/// A heap type's `__qualname__`, when it is an exact `str`.
pub(super) fn heap_qualname<'py>(ty: *mut ffi::PyTypeObject) -> Option<Borrowed<'py>> {
    debug_assert!(is_heap_type(ty));
    // SAFETY: a heap type is a `PyHeapTypeObject`, from the public header, and owns this string.
    let qualname = unsafe { Borrowed::new((*ty.cast::<ffi::PyHeapTypeObject>()).ht_qualname) }?;
    qualname.is_exact_str().then_some(qualname)
}
