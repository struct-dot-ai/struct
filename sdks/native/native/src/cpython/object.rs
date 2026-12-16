//! The handle the capture core carries through a read, and exact-type classification.

use std::marker::PhantomData;
use std::ptr::NonNull;

use pyo3::ffi;
use struct_capture_core::ObjectClass;

use super::dict;

/// A borrowed reference to a live object, valid for one callback. Copying it touches no
/// reference count, and it isn't `Send`.
#[derive(Clone, Copy, Debug)]
pub struct Borrowed<'py> {
    pointer: NonNull<ffi::PyObject>,
    callback: PhantomData<(&'py (), *mut ())>,
}

impl<'py> Borrowed<'py> {
    /// `None` for a null pointer.
    ///
    /// # Safety
    ///
    /// The GIL is held for all of `'py`, and something other than this handle keeps the object
    /// alive for all of `'py`. Rule 2 in the module docs is why that holds for anything reachable
    /// from a live object during a callback.
    pub unsafe fn new(pointer: *mut ffi::PyObject) -> Option<Self> {
        NonNull::new(pointer).map(|pointer| Self {
            pointer,
            callback: PhantomData,
        })
    }

    pub fn as_ptr(self) -> *mut ffi::PyObject {
        self.pointer.as_ptr()
    }

    pub(super) fn type_ptr(self) -> *mut ffi::PyTypeObject {
        // SAFETY: the handle is live (`new`). Reading `ob_type` can't dispatch.
        unsafe { ffi::Py_TYPE(self.as_ptr()) }
    }

    /// Compares the object's real type by address, so `__class__` can't lie.
    pub(super) fn is_exactly(self, ty: *mut ffi::PyTypeObject) -> bool {
        std::ptr::eq(self.type_ptr(), ty)
    }

    pub(super) fn is_exact_str(self) -> bool {
        self.is_exactly(&raw mut ffi::PyUnicode_Type)
    }

    pub(super) fn is_exact_tuple(self) -> bool {
        self.is_exactly(&raw mut ffi::PyTuple_Type)
    }

    pub(super) fn is_exact_dict(self) -> bool {
        self.is_exactly(&raw mut ffi::PyDict_Type)
    }
}

/// Exact types only: a subclass, enum or custom mapping is `Other`.
pub(super) fn classify(object: Borrowed<'_>) -> ObjectClass {
    // SAFETY: comparing addresses of CPython's singletons.
    if std::ptr::eq(object.as_ptr(), unsafe { ffi::Py_None() }) {
        return ObjectClass::None;
    }
    if object.is_exactly(&raw mut ffi::PyBool_Type) {
        // SAFETY: as above.
        return ObjectClass::Bool(std::ptr::eq(object.as_ptr(), unsafe { ffi::Py_True() }));
    }
    if object.is_exactly(&raw mut ffi::PyLong_Type) {
        return classify_int(object);
    }
    if object.is_exactly(&raw mut ffi::PyFloat_Type) {
        // SAFETY: an exact float, and this macro reads its stored double.
        return ObjectClass::Float(unsafe { ffi::PyFloat_AS_DOUBLE(object.as_ptr()) });
    }
    if object.is_exact_str() {
        return ObjectClass::Str;
    }
    if object.is_exact_dict() {
        return ObjectClass::Dict {
            len: dict::scan_length(object),
        };
    }
    ObjectClass::Other
}

fn classify_int(object: Borrowed<'_>) -> ObjectClass {
    let mut overflow = 0;
    // SAFETY: an exact int, so this reads its digits and doesn't call `__index__`. It signals
    // overflow through the flag and sets no error for an int.
    let value = unsafe { ffi::PyLong_AsLongLongAndOverflow(object.as_ptr(), &raw mut overflow) };
    if overflow == 0 {
        ObjectClass::Int(value)
    } else {
        ObjectClass::IntOutOfRange
    }
}
