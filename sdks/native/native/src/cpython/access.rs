//! The core's window on one callback.

use pyo3::{ffi, Python};
use struct_capture_core::{
    CaptureFault, DictCursor, DictEntry, ExceptionField, ExceptionValue, ObjectAccess, ObjectClass,
    ObjectRoot, RootLookup, StoredField, StringRead,
};

use super::identity::{FrameRef, PreparedLocal};
use super::layout::VerifiedLayout;
use super::object::{self, Borrowed};
use super::{dict, exception, fields, text};

/// Read access for one callback. Build one when the callback starts and drop it before returning.
pub struct TriggerAccess<'py> {
    frame: Option<FrameRef<'py>>,
    bindings: &'py [PreparedLocal],
    result: Option<Borrowed<'py>>,
    exception: Option<Borrowed<'py>>,
    scratch: String,
}

impl<'py> TriggerAccess<'py> {
    /// `bindings` holds the names the binding step prepared, and `ObjectRoot::Binding(slot)`
    /// indexes it.
    ///
    /// # Safety
    ///
    /// `result` and `exception`, when present, are the objects the callback received, kept alive
    /// for all of `'py` by the caller. The caller runs no Python for all of `'py`, because handles
    /// from this value are `Copy` and can outlive it. `'py` must end before the callback returns.
    pub unsafe fn new(
        _py: Python<'py>,
        _layout: VerifiedLayout,
        frame: Option<FrameRef<'py>>,
        bindings: &'py [PreparedLocal],
        result: Option<Borrowed<'py>>,
        exception: Option<Borrowed<'py>>,
    ) -> Self {
        Self {
            frame,
            bindings,
            result,
            exception,
            scratch: String::new(),
        }
    }
}

impl<'py> ObjectAccess for TriggerAccess<'py> {
    type Object = Borrowed<'py>;

    fn root(&mut self, root: ObjectRoot) -> Result<RootLookup<Self::Object>, CaptureFault> {
        match root {
            ObjectRoot::Binding(slot) => {
                let index = usize::try_from(slot).map_err(|_| CaptureFault)?;
                let local = self.bindings.get(index).ok_or(CaptureFault)?;
                match self.frame {
                    Some(frame) => frame.local(local),
                    None => Ok(RootLookup::Blocked),
                }
            }
            ObjectRoot::Result => Ok(self.result.map_or(RootLookup::Unbound, RootLookup::Object)),
        }
    }

    fn classify(&mut self, object: Self::Object) -> Result<ObjectClass, CaptureFault> {
        Ok(object::classify(object))
    }

    fn string(
        &mut self,
        object: Self::Object,
        max_bytes: usize,
    ) -> Result<StringRead<'_>, CaptureFault> {
        if !object.is_exact_str() {
            return Err(CaptureFault);
        }
        Ok(text::read_str(object, max_bytes, &mut self.scratch))
    }

    fn dict_next(
        &mut self,
        dict: Self::Object,
        cursor: &mut DictCursor,
    ) -> Result<Option<DictEntry<Self::Object>>, CaptureFault> {
        if !dict.is_exact_dict() {
            return Err(CaptureFault);
        }
        dict::next(dict, cursor).map_err(|()| CaptureFault)
    }

    fn key_equals(&mut self, key: Self::Object, literal: &str) -> Result<bool, CaptureFault> {
        if !key.is_exact_str() {
            return Err(CaptureFault);
        }
        Ok(text::equals(key, literal))
    }

    fn stored_field(
        &mut self,
        object: Self::Object,
        name: &str,
        max_entries: usize,
    ) -> Result<StoredField<Self::Object>, CaptureFault> {
        Ok(fields::stored_field(object, name, max_entries))
    }

    fn indexed_field(
        &mut self,
        object: Self::Object,
        index: u32,
    ) -> Result<StoredField<Self::Object>, CaptureFault> {
        let index = isize::try_from(index).map_err(|_| CaptureFault)?;
        let ptr = object.as_ptr();
        // SAFETY: Only exact builtins, with the GIL held and no Python calls between
        // the bounds check and the slot read. The container keeps the item alive.
        unsafe {
            let item = if object.is_exactly(&raw mut ffi::PyList_Type) {
                if index >= ffi::PyList_GET_SIZE(ptr) {
                    return Ok(StoredField::Absent);
                }
                ffi::PyList_GET_ITEM(ptr, index)
            } else if object.is_exact_tuple() {
                if index >= ffi::PyTuple_GET_SIZE(ptr) {
                    return Ok(StoredField::Absent);
                }
                ffi::PyTuple_GET_ITEM(ptr, index)
            } else {
                return Ok(StoredField::Blocked);
            };
            Ok(Borrowed::new(item).map_or(StoredField::Blocked, StoredField::Value))
        }
    }

    fn exception(
        &mut self,
        field: ExceptionField,
        max_bytes: usize,
    ) -> Result<ExceptionValue<'_>, CaptureFault> {
        Ok(match self.exception {
            Some(raised) => exception::read(raised, field, max_bytes, &mut self.scratch),
            None => ExceptionValue::Unavailable,
        })
    }
}
