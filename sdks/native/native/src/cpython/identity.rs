//! Code and frame identity, weak references, and the slot table a binding step prepares. The
//! binding step and the installer use these. Nothing here keeps a code object alive or holds a
//! customer value past a callback.

use std::ffi::c_int;

use pyo3::ffi;
use pyo3::prelude::*;
use pyo3::types::{PyWeakrefMethods, PyWeakrefReference};
use struct_capture_core::{CaptureFault, RootLookup, StringRead};

pub use super::layout::PreparedLocal;
use super::layout::{
    self, FrameSlot, VerifiedLayout, CO_FAST_CELL, CO_FAST_FREE, CO_FAST_HIDDEN, CO_FAST_LOCAL,
};
use super::object::Borrowed;
use super::text;
use super::version::{OP_RESUME, OP_SEND, OP_YIELD_VALUE};

/// Bytes kept of one name or path in [`CodeFacts`].
const MAX_CODE_TEXT_BYTES: usize = 4096;

/// A frame for the length of one callback.
#[derive(Clone, Copy)]
pub struct FrameRef<'py> {
    frame: *mut ffi::PyFrameObject,
    _py: Python<'py>,
}

/// Which execution a callback belongs to, as process-local addresses. A running frame keeps both
/// addresses, including across a generator's suspensions. Neither is meaningful after the frame
/// ends, because the address can be reused, so these never leave the process or outlive tracking
/// of that frame.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct FrameIdentity {
    pub frame: usize,
    pub code: usize,
}

impl<'py> FrameRef<'py> {
    /// The running Python frame, which inside a `sys.monitoring` callback is the monitored one.
    /// `PyEval_GetFrame` creates the frame object the first time, but no locals dictionary. If that
    /// allocation fails it returns null and drops any pending error, and a monitoring callback has
    /// none pending.
    pub fn current(py: Python<'py>) -> Option<Self> {
        // SAFETY: the GIL is held, as `py` proves. The reference is borrowed from the thread
        // state, and the frame runs for at least as long as a callback it called.
        let frame = unsafe { ffi::PyEval_GetFrame() };
        (!frame.is_null()).then_some(Self { frame, _py: py })
    }

    pub fn identity(self) -> Option<FrameIdentity> {
        let code = self.code()?;
        Some(FrameIdentity {
            frame: self.frame as usize,
            code: code.as_ptr() as usize,
        })
    }

    /// The code object the frame runs, for checking against the one a binding recorded.
    pub fn code(self) -> Option<Borrowed<'py>> {
        // SAFETY: a live frame. The new reference goes back at once, and the frame still owns the
        // code object, so the decrement can't free it. This call has no failure path in 3.12.
        unsafe {
            let code = ffi::PyFrame_GetCode(self.frame);
            if code.is_null() {
                return None;
            }
            ffi::Py_DECREF(code.cast());
            Borrowed::new(code.cast())
        }
    }

    /// A weak reference, with no callback, to the generator, coroutine or async generator that
    /// owns this frame. `None` for an ordinary function's frame.
    pub fn owner(self, py: Python<'py>) -> Option<Py<PyAny>> {
        // SAFETY: a live frame. This returns a new reference to the object whose storage holds
        // the frame. For a frame no generator owns, 3.12 and 3.13 return null with no error set,
        // and 3.14 returns `None` (`frame_generator_get`).
        let owner =
            unsafe { Bound::from_owned_ptr_or_opt(py, ffi::PyFrame_GetGenerator(self.frame)) }?;
        if owner.is_none() {
            return None;
        }
        PyWeakrefReference::new(&owner)
            .ok()
            .map(|weak| weak.into_any().unbind())
    }

    pub fn line(self) -> i32 {
        // SAFETY: a live frame. This reads the code's location table.
        unsafe { ffi::PyFrame_GetLineNumber(self.frame) }
    }

    /// Reads a parameter, local or cell by its prepared slot. It doesn't search, build `f_locals` or
    /// raise, and an empty slot is an ordinary answer.
    pub(super) fn local(
        self,
        local: &PreparedLocal,
    ) -> Result<RootLookup<Borrowed<'py>>, CaptureFault> {
        match layout::frame_slot(self.frame, local) {
            FrameSlot::Value(value) => Ok(RootLookup::Object(value)),
            FrameSlot::Empty => Ok(RootLookup::Unbound),
            FrameSlot::Fault => Err(CaptureFault),
        }
    }
}

/// The parameter, local and cell slots of a function's code object, in the order given, or `None`
/// for a name the code doesn't have. The binding step reports that as a refused binding. An
/// unassigned name that the code does have is a runtime state, not a refusal. The outer `None` is
/// for anything but the code object of a function, or code CPython can't version.
pub fn prepare_locals(
    _layout: VerifiedLayout,
    code: Borrowed<'_>,
    names: &[&str],
) -> Option<Vec<Option<PreparedLocal>>> {
    let view = layout::code_view(code)?;
    // CPython's version counter stays at 0 once it runs out, and then it can't tell code apart.
    if view.flags & ffi::CO_OPTIMIZED == 0 || view.version == 0 {
        return None;
    }
    Some(
        names
            .iter()
            .map(|wanted| view.find_slot(code, wanted))
            .collect(),
    )
}

/// A code object's names, flags and counts, read from its fields, so a getter patched into
/// `CodeType` can't run. `None` where a text field can't be represented as bounded UTF-8.
#[derive(Clone, Debug, PartialEq)]
pub struct CodeFacts {
    pub name: Option<String>,
    pub qualname: Option<String>,
    pub filename: Option<String>,
    pub first_line: i32,
    pub flags: i32,
    pub positional_count: i32,
    pub positional_only_count: i32,
    pub keyword_only_count: i32,
    pub variable_names: Vec<Option<String>>,
    pub cell_names: Vec<Option<String>>,
    pub free_names: Vec<Option<String>>,
}

/// `None` for anything but an exact code object. Boundary preparation and rewrite slot-layout
/// validation use these facts in production; the adapter test surface also exposes them. Structural
/// discovery uses [`code_declaration`] and [`binding_names`]. The separate Python source prover
/// (`source_proof.py`) computes `py-code/1` and `py-location/1` fingerprints.
pub fn code_facts(_layout: VerifiedLayout, code: Borrowed<'_>) -> Option<CodeFacts> {
    let view = layout::code_view(code)?;
    let names_of = |mask: u8| -> Vec<Option<String>> {
        view.kinds
            .iter()
            .enumerate()
            .filter(|(_, &kind)| kind & mask != 0)
            .map(|(slot, _)| view.slot_name(slot).and_then(code_text))
            .collect()
    };
    Some(CodeFacts {
        name: code_text(view.name),
        qualname: code_text(view.qualname),
        filename: code_text(view.filename),
        first_line: view.first_line,
        flags: view.flags,
        positional_count: view.positional_count,
        positional_only_count: view.positional_only_count,
        keyword_only_count: view.keyword_only_count,
        variable_names: names_of(CO_FAST_LOCAL),
        cell_names: names_of(CO_FAST_CELL),
        free_names: names_of(CO_FAST_FREE),
    })
}

/// The names a SIL read can bind to in a function's code: `args['name']` needs a parameter, and
/// `locals['name']` any name `f_locals` would show. A name that isn't bounded UTF-8 is left out and
/// flagged, so that the binding step can tell a name it couldn't read from one that isn't there.
#[derive(Clone, Debug, PartialEq)]
pub struct BindingNames {
    /// In declaration order: positional, keyword-only, then `*args` and `**kwargs`.
    pub parameters: Vec<String>,
    /// Parameters, locals, cells and free variables, excluding slots marked hidden.
    pub locals: Vec<String>,
    /// A parameter's name couldn't be read as bounded UTF-8, so `parameters` is incomplete and a
    /// name missing from it may still exist.
    pub unreadable_parameters: bool,
    /// The same for `locals`.
    pub unreadable_locals: bool,
}

/// `None` for anything but a function's code object whose parameter slots are where CPython puts
/// them, first and marked local.
pub fn binding_names(_layout: VerifiedLayout, code: Borrowed<'_>) -> Option<BindingNames> {
    let view = layout::code_view(code)?;
    if view.flags & ffi::CO_OPTIMIZED == 0 {
        return None;
    }
    let count = |value: c_int| usize::try_from(value).ok();
    let flag = |mask: c_int| usize::from(view.flags & mask != 0);
    let parameter_count = count(view.positional_count)?
        .checked_add(count(view.keyword_only_count)?)?
        .checked_add(flag(ffi::CO_VARARGS))?
        .checked_add(flag(ffi::CO_VARKEYWORDS))?;
    let kinds = view.kinds.get(..parameter_count)?;
    if kinds.iter().any(|&kind| kind & CO_FAST_LOCAL == 0) {
        return None;
    }
    let read = |slot: usize| view.slot_name(slot).and_then(code_text);
    let parameter_names: Vec<Option<String>> = (0..parameter_count).map(read).collect();
    let local_names: Vec<Option<String>> = view
        .kinds
        .iter()
        .enumerate()
        .filter(|(_, &kind)| {
            kind & CO_FAST_HIDDEN == 0 && kind & (CO_FAST_LOCAL | CO_FAST_CELL | CO_FAST_FREE) != 0
        })
        .map(|(slot, _)| read(slot))
        .collect();
    let unreadable_parameters = parameter_names.iter().any(Option::is_none);
    let unreadable_locals = local_names.iter().any(Option::is_none);
    let parameters = parameter_names.into_iter().flatten().collect();
    let mut locals: Vec<String> = local_names.into_iter().flatten().collect();
    locals.sort_unstable();
    locals.dedup();
    Some(BindingNames {
        parameters,
        locals,
        unreadable_parameters,
        unreadable_locals,
    })
}

/// What the binding step checks before it copies any slot name. Copies only the qualified name and
/// the file name, so a function refused here costs nothing per slot.
pub(super) struct CodeDeclaration {
    pub(super) qualname: Option<String>,
    pub(super) filename: Option<String>,
    pub(super) first_line: i32,
    pub(super) flags: i32,
    /// `co_version`, assigned from a process-wide counter. With the address it tells this code
    /// object apart from any other, including one later allocated at the same address. `0` means
    /// the counter ran out, and then it tells nothing apart.
    pub(super) version: u32,
    /// Parameter, local, cell and free slots. The budget charges one for each. [`binding_names`]
    /// copies each name at most twice, since a parameter is also a local.
    pub(super) slots: usize,
}

/// `None` for anything but an exact code object.
pub(super) fn code_declaration(code: Borrowed<'_>) -> Option<CodeDeclaration> {
    let view = layout::code_view(code)?;
    Some(CodeDeclaration {
        qualname: code_text(view.qualname),
        filename: code_text(view.filename),
        first_line: view.first_line,
        flags: view.flags,
        version: view.version,
        slots: view.kinds.len(),
    })
}

fn code_text(value: Borrowed<'_>) -> Option<String> {
    if !value.is_exact_str() {
        return None;
    }
    let mut out = String::new();
    match text::read_str(value, MAX_CODE_TEXT_BYTES, &mut out) {
        StringRead::Utf8(_) => Some(out),
        StringRead::TooLong(_) | StringRead::NotUtf8 => None,
    }
}

extern "C" {
    // `Include/cpython/code.h`. PyO3 doesn't declare it.
    fn PyCode_GetCode(code: *mut ffi::PyCodeObject) -> *mut ffi::PyObject;
}

/// Whether the code awaits or delegates (`await`, `async for`, `async with`, `yield from`): each
/// is one `SEND` loop. `None` for anything but an exact code object, or when CPython can't
/// allocate its copy of the instructions.
pub fn delegates(_layout: VerifiedLayout, code: Borrowed<'_>) -> Option<bool> {
    instructions(code, has_send)
}

/// Whether the yield at this byte offset hands an item to the consumer, as opposed to one inside
/// an await's `SEND` loop. `None` as for [`delegates`].
pub fn item_yield(code: Borrowed<'_>, offset: usize) -> Option<bool> {
    instructions(code, |units| yields_item(units, offset))
}

/// Reads the code's own instructions, without specialization or instrumentation.
fn instructions<T>(code: Borrowed<'_>, read: impl FnOnce(&[[u8; 2]]) -> T) -> Option<T> {
    if !code.is_exactly(&raw mut ffi::PyCode_Type) {
        return None;
    }
    // SAFETY: an exact code object. This returns a new reference to an exact `bytes` copy of the
    // instructions, which the code object caches and so keeps alive, or null with `MemoryError`.
    let bytes = unsafe { PyCode_GetCode(code.as_ptr().cast()) };
    if bytes.is_null() {
        // SAFETY: the GIL is held, and the only error this call sets is its own allocation failure.
        unsafe { ffi::PyErr_Clear() };
        return None;
    }
    // SAFETY: exact bytes this call owns a reference to. `ob_sval` starts its storage, which
    // covers all of `size`. The code object's cache holds another reference, so returning ours
    // can't free it.
    unsafe {
        let found = usize::try_from(ffi::PyBytes_Size(bytes)).ok().map(|size| {
            let data = (&raw const (*bytes.cast::<ffi::PyBytesObject>()).ob_sval).cast::<u8>();
            let (units, _) = std::slice::from_raw_parts(data, size).as_chunks::<2>();
            read(units)
        });
        ffi::Py_DECREF(bytes);
        found
    }
}

fn has_send(units: &[[u8; 2]]) -> bool {
    units.iter().any(|[opcode, _]| *opcode == OP_SEND)
}

/// The compiler follows every yield with `RESUME`, whose low bits say what resumed: 1 after a
/// `yield`, 2 after `yield from`, 3 after `await`.
fn yields_item(units: &[[u8; 2]], offset: usize) -> bool {
    let index = offset / 2;
    offset.is_multiple_of(2)
        && units
            .get(index)
            .is_some_and(|[opcode, _]| *opcode == OP_YIELD_VALUE)
        && units
            .get(index.saturating_add(1))
            .is_some_and(|[next, argument]| *next == OP_RESUME && argument & 3 == 1)
}

#[cfg(test)]
mod suspension_tests {
    use super::*;

    #[test]
    fn item_yields_and_delegations_are_told_apart() {
        // RESUME 0; YIELD_VALUE; RESUME 1 (item); SEND; YIELD_VALUE; RESUME 3 (await).
        let code = [
            [OP_RESUME, 0],
            [OP_YIELD_VALUE, 1],
            [OP_RESUME, 1],
            [OP_SEND, 3],
            [OP_YIELD_VALUE, 2],
            [OP_RESUME, 3],
        ];
        assert!(has_send(&code));
        assert!(yields_item(&code, 2));
        assert!(!yields_item(&code, 8));
        assert!(!yields_item(&code, 3));
        assert!(!yields_item(&code, 400));
        // A cache entry's second byte is data, never an opcode.
        assert!(!has_send(&[[0, OP_SEND], [OP_RESUME, 0]]));
    }
}

/// A weak reference with no callback, so its clearing runs no code. For code objects and functions
/// a binding must recognize without keeping them alive.
#[derive(Debug)]
pub struct WeakHandle {
    reference: Py<PyWeakrefReference>,
}

impl WeakHandle {
    /// `None` when the object's type has no weak reference support. That is checked first, because
    /// `PyWeakref_NewRef` would build a `TypeError`, and if that allocation failed CPython would reach
    /// `PyObject_Repr` and so `PyErr_CheckSignals`. A negative offset is a managed weak reference.
    pub fn new(object: &Bound<'_, PyAny>) -> Option<Self> {
        // SAFETY: a live object's real type, and this field is in the public struct.
        if unsafe { (*ffi::Py_TYPE(object.as_ptr())).tp_weaklistoffset } == 0 {
            return None;
        }
        PyWeakrefReference::new(object).ok().map(|reference| Self {
            reference: reference.unbind(),
        })
    }

    pub fn is_alive(&self, py: Python<'_>) -> bool {
        self.reference.bind(py).upgrade().is_some()
    }

    /// Whether this still refers to exactly `candidate`. The upgrade's strong reference goes back
    /// with the object still owned elsewhere, so no destructor can run: it was alive before the
    /// upgrade, and nothing can run in between.
    pub fn refers_to(&self, py: Python<'_>, candidate: *mut ffi::PyObject) -> bool {
        self.reference
            .bind(py)
            .upgrade()
            .is_some_and(|object| std::ptr::eq(object.as_ptr(), candidate))
    }
}

/// Own the currently handled exception without formatting or changing the thread's state.
pub fn handled_exception(py: Python<'_>) -> Option<Py<PyAny>> {
    // SAFETY: GIL held. CPython returns a new reference to the stored handled exception,
    // or null when none is handled; no normalization, attribute lookup or Python dispatch.
    unsafe { Bound::from_owned_ptr_or_opt(py, ffi::PyErr_GetHandledException()) }.map(Bound::unbind)
}

/// Validate the slot layout before a physical code object can alias an original's readers.
pub fn same_slots(
    layout: VerifiedLayout,
    original: &Bound<'_, pyo3::types::PyCode>,
    physical: &Bound<'_, pyo3::types::PyCode>,
) -> bool {
    // SAFETY: both arguments are exact live code objects, kept alive by the caller under GIL.
    let facts = unsafe {
        (
            Borrowed::new(original.as_ptr()),
            Borrowed::new(physical.as_ptr()),
        )
    };
    let (Some(a), Some(b)) = facts else {
        return false;
    };
    let (Some(a), Some(b)) = (code_facts(layout, a), code_facts(layout, b)) else {
        return false;
    };
    a.variable_names
        .iter()
        .chain(&a.cell_names)
        .chain(&a.free_names)
        .all(Option::is_some)
        && a == b
}
