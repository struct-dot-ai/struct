//! CPython 3.14's table: every private shape and number the adapter reads that another CPython
//! version lays out differently. `mod.rs` compiles exactly one version's table, chosen from PyO3's
//! version flags, so a wheel only ever knows the interpreter it was built for. Shapes every
//! supported version shares stay in `layout.rs`.
//!
//! - `Py_Version`'s major and minor, which the layout check requires.
//! - `struct _frame` (`Include/internal/pycore_frame.h`) and `_PyInterpreterFrame`
//!   (`Include/internal/pycore_interpframe_structs.h`), whose code, function and slots are
//!   `_PyStackRef`s (`Include/internal/pycore_stackref.h`).
//! - `PyManagedDictPointer` and `_PyObject_InlineValues` (`Include/internal/pycore_object.h`), and
//!   `struct _dictvalues` (`Include/internal/pycore_dict.h`): where a `Py_TPFLAGS_MANAGED_DICT`
//!   instance keeps its dict or its inline values.
//! - The dictionary version: 3.14 has none. `ma_version_tag` became `_ma_watcher_tag`
//!   (`Include/cpython/dictobject.h`), which holds only watcher bits, the optimizer's mutation
//!   counter and a unique ID. [`dict_watchers`] reads the watcher bits, from which
//!   `v314_dict_changes.rs` tells when a change has landed.
//! - The opcode numbers of `SEND`, `YIELD_VALUE` and `RESUME` (`Include/opcode_ids.h`).
//! - `PyLong_AsNativeBytes` in place of 3.12's `_PyLong_AsByteArray`.
//!
//! Checked against CPython v3.14.10's headers. See "What changes on CPython 3.14" in the adapter
//! page's audit.

use std::ffi::{c_char, c_int, c_ulong};
use std::mem::{offset_of, size_of};

use pyo3::ffi;

/// The major and minor version this table describes, as `Py_Version >> 16`.
pub(super) const MAJOR_MINOR: c_ulong = 0x030E;

/// The start of `struct _frame`, through the start of the frame data. 3.14 adds
/// `f_overwritten_fast_locals` after 3.13's two locals-proxy pointers.
#[repr(C)]
struct FrameHeader {
    ob_base: ffi::PyObject,
    f_back: *mut ffi::PyFrameObject,
    f_frame: *mut InterpreterFrame,
    f_trace: *mut ffi::PyObject,
    f_lineno: c_int,
    f_trace_lines: c_char,
    f_trace_opcodes: c_char,
    f_extra_locals: *mut ffi::PyObject,
    f_locals_cache: *mut ffi::PyObject,
    f_overwritten_fast_locals: *mut ffi::PyObject,
    f_frame_data: [*mut ffi::PyObject; 0],
}

/// `_PyStackRef` in a GIL build: one word of tagged bits (`Include/internal/pycore_structs.h`).
type StackRef = usize;

/// `_PyInterpreterFrame` of a GIL, non-debug build. `localsplus` holds each local, cell and free
/// slot, then the stack. `f_executable` is the code object, or `None` for a shim frame.
/// `stackpointer` replaces 3.13's `stacktop` count, and `visited` follows `owner`.
#[repr(C)]
pub(super) struct InterpreterFrame {
    f_executable: StackRef,
    previous: *mut InterpreterFrame,
    f_funcobj: StackRef,
    f_globals: *mut ffi::PyObject,
    f_builtins: *mut ffi::PyObject,
    f_locals: *mut ffi::PyObject,
    frame_obj: *mut ffi::PyFrameObject,
    instr_ptr: *mut u16,
    stackpointer: *mut StackRef,
    return_offset: u16,
    owner: c_char,
    visited: u8,
    localsplus: [StackRef; 0],
}

/// `Py_INT_TAG` in `pycore_stackref.h`: both low bits set mark a tagged integer, which is not an
/// object. CPython 3.14.10 makes one only for the saved instruction offset its exception unwinding
/// pushes on the stack (`PyStackRef_TagInt(frame_lasti)`), never in a local, cell or free slot.
const INT_TAG: usize = 3;
/// `Py_TAG_REFCNT` of a GIL build: the low bit marks a deferred (borrowed or immortal) reference,
/// and `BITS_TO_PTR_MASKED` clears it (`pycore_stackref.h:249,467` at v3.14.10).
/// `PyStackRef_NULL` is the tag alone, so it untags to null.
const TAG_BITS: usize = 1;

/// The object a stack reference names, as `PyStackRef_AsPyObjectBorrow` reads it, or null for
/// `PyStackRef_NULL` or a tagged integer.
fn untag(bits: StackRef) -> *mut ffi::PyObject {
    if bits & INT_TAG == INT_TAG {
        return std::ptr::null_mut();
    }
    (bits & !TAG_BITS) as *mut ffi::PyObject
}

/// `FRAME_OWNED_BY_CSTACK` in `pycore_interpframe_structs.h`, the largest value of `owner`.
const LAST_FRAME_OWNER: u8 = 4;

/// `FRAME_SPECIALS_SIZE`: the words of an interpreter frame before its slots.
pub(super) const FRAME_SPECIALS: usize =
    offset_of!(InterpreterFrame, localsplus) / size_of::<*mut ffi::PyObject>();

/// The frame type's `tp_basicsize`: its header plus the interpreter frame up to `localsplus`.
pub(super) const FRAME_OBJECT_SIZE: usize =
    offset_of!(FrameHeader, f_frame_data) + offset_of!(InterpreterFrame, localsplus);

/// Where `frame_memberlist` should say `f_trace_lines` is.
pub(super) const F_TRACE_LINES_OFFSET: usize = offset_of!(FrameHeader, f_trace_lines);

/// A frame object's interpreter frame.
///
/// # Safety
/// `frame` is a live frame object, with the GIL held, and the layout check passed.
pub(super) unsafe fn interpreter_frame(frame: *mut ffi::PyFrameObject) -> *mut InterpreterFrame {
    // SAFETY: the caller's frame object has this verified head.
    unsafe { (*frame.cast::<FrameHeader>()).f_frame }
}

/// What a frame runs, which the frame owns: its code object, or `None` for a shim frame, which no
/// binding ever names.
///
/// # Safety
/// `data` is a live interpreter frame, from [`interpreter_frame`].
pub(super) unsafe fn running_code(data: *const InterpreterFrame) -> *mut ffi::PyObject {
    // SAFETY: the caller's live interpreter frame.
    unsafe { untag((*data).f_executable) }
}

/// Whether the running frame's data points back at `frame` and `code`, with an owner and stack
/// depth that a frame of `most` slots and stack entries can have.
///
/// # Safety
/// As for [`running_code`], for the frame running on this thread.
pub(super) unsafe fn points_back(
    data: *const InterpreterFrame,
    frame: *mut ffi::PyFrameObject,
    code: *mut ffi::PyObject,
    most: usize,
) -> bool {
    // SAFETY: the caller's live interpreter frame, whose fields have this verified layout.
    unsafe {
        std::ptr::eq(running_code(data), code)
            && std::ptr::eq((*data).frame_obj, frame)
            && u8::try_from((*data).owner).is_ok_and(|owner| owner <= LAST_FRAME_OWNER)
            && stack_pointer_is_plausible(data, most)
    }
}

/// The first slot of a frame, where `stackpointer` points once the frame is cleared.
///
/// # Safety
/// As for [`running_code`].
unsafe fn first_slot(data: *const InterpreterFrame) -> *const StackRef {
    // SAFETY: the caller's live interpreter frame; this takes an address and reads nothing.
    unsafe { (&raw const (*data).localsplus).cast::<StackRef>() }
}

/// The saved top of the frame's slots and stack, from its first slot up to `most` entries past it.
/// A release build keeps the last saved pointer while the frame runs; a debug build sets it to
/// null then (`_PyFrame_GetStackPointer`), which is plausible too.
///
/// # Safety
/// As for [`running_code`].
unsafe fn stack_pointer_is_plausible(data: *const InterpreterFrame, most: usize) -> bool {
    // SAFETY: the caller's live interpreter frame. Only addresses are compared.
    let (base, top) = unsafe { (first_slot(data) as usize, (*data).stackpointer as usize) };
    top == 0
        || top.checked_sub(base).is_some_and(|used| {
            used.is_multiple_of(size_of::<StackRef>())
                && used
                    .checked_div(size_of::<StackRef>())
                    .is_some_and(|entries| entries <= most)
        })
}

/// Whether the frame was cleared, which releases its slots: `_PyFrame_ClearLocals` points
/// `stackpointer` at the first slot then. A frame with no slots and an empty stack looks the same,
/// and has no slot to read.
///
/// # Safety
/// As for [`running_code`].
pub(super) unsafe fn cleared(data: *const InterpreterFrame) -> bool {
    // SAFETY: the caller's live interpreter frame.
    unsafe { std::ptr::eq((*data).stackpointer.cast_const(), first_slot(data)) }
}

/// The object in slot `index`, or null for an empty slot. 3.14's slots are `_PyStackRef`s: an
/// unset local is `PyStackRef_NULL`, and a set one may carry the deferred tag.
///
/// # Safety
/// As for [`running_code`], for a frame that isn't [`cleared`], and `index` below the code's
/// `co_nlocalsplus`.
pub(super) unsafe fn slot(data: *const InterpreterFrame, index: usize) -> *mut ffi::PyObject {
    // SAFETY: the caller's live, uncleared frame holds at least `co_nlocalsplus` slots.
    unsafe { untag(first_slot(data).add(index).read()) }
}

/// `Py_TPFLAGS_INLINE_VALUES` in `Include/object.h`, which PyO3 doesn't declare. 3.14's
/// `type_ready_managed_dict` sets it on every managed-dict type of no items, whatever its basic size.
const PY_TPFLAGS_INLINE_VALUES: c_ulong = 1 << 2;

/// The head of `struct _dictvalues`. `values` follows it.
#[repr(C)]
struct DictValuesHeader {
    capacity: u8,
    size: u8,
    embedded: u8,
    valid: u8,
    values: [*mut ffi::PyObject; 0],
}

/// Where a `Py_TPFLAGS_MANAGED_DICT` instance keeps its attributes.
pub(super) enum Managed {
    /// The instance's dict, or null when none was built.
    Dict(*mut ffi::PyObject),
    /// Inline values, laid out by the type's `ht_cached_keys`, and how many the array holds.
    Values {
        values: *mut *mut ffi::PyObject,
        capacity: usize,
    },
}

/// Reads the managed dict pointer three words before the object, `_PyObject_ManagedDictPointer`.
/// A dict wins: once built it owns the values, inline or not, as `_PyObject_GetManagedDict` callers
/// do. Without one, a type with `Py_TPFLAGS_INLINE_VALUES` keeps its values right after the object
/// fields, at `tp_basicsize` (`_PyObject_InlineValues`), until `valid` drops to 0 when they move to a dict. Values marked
/// moved with no dict mean nothing is stored: `del obj.__dict__` leaves exactly that
/// (`_PyObject_SetManagedDict` clears the values and the pointer). `None` for a type claiming the
/// flag with a shape CPython never gives one.
///
/// # Safety
/// `object` is live, with the GIL held, and `ty`, its type, has `Py_TPFLAGS_MANAGED_DICT`.
pub(super) unsafe fn managed(
    object: *mut ffi::PyObject,
    ty: *mut ffi::PyTypeObject,
) -> Option<Managed> {
    // SAFETY: `Py_TPFLAGS_MANAGED_DICT` means the pre-header holds the dict pointer three words
    // before the object. The type is live, and these fields are in its public struct.
    let (dict, flags, basic_size, item_size) = unsafe {
        (
            object.cast::<*mut ffi::PyObject>().sub(3).read(),
            (*ty).tp_flags,
            (*ty).tp_basicsize,
            (*ty).tp_itemsize,
        )
    };
    if !dict.is_null() || flags & PY_TPFLAGS_INLINE_VALUES == 0 {
        return Some(Managed::Dict(dict));
    }
    // `_PyObject_InlineValues` asserts a positive, word-aligned basic size, and CPython sets the
    // flag only with no items; a type claiming it with any other shape isn't one CPython made.
    let basic_size = usize::try_from(basic_size).ok()?;
    if item_size != 0
        || basic_size < size_of::<ffi::PyObject>()
        || !basic_size.is_multiple_of(size_of::<*mut ffi::PyObject>())
    {
        return None;
    }
    // SAFETY: a type with `Py_TPFLAGS_INLINE_VALUES` and that shape keeps a `_dictvalues` right
    // after the instance's fixed fields, which the instance owns.
    unsafe {
        let header = object
            .cast::<u8>()
            .add(basic_size)
            .cast::<DictValuesHeader>();
        if (*header).valid == 0 {
            return Some(Managed::Dict(std::ptr::null_mut()));
        }
        Some(Managed::Values {
            values: (&raw mut (*header).values).cast(),
            capacity: usize::from((*header).capacity),
        })
    }
}

/// The head of 3.14's `PyDictObject`, from its public header, up to `_ma_watcher_tag`, which
/// replaced `ma_version_tag` and which PyO3 keeps private.
#[repr(C)]
struct DictHeader {
    ob_base: ffi::PyObject,
    ma_used: ffi::Py_ssize_t,
    ma_watcher_tag: u64,
}

/// The dict watchers watching `dict`, one bit per watcher ID: the low 8 bits of
/// `_ma_watcher_tag` (`DICT_WATCHER_MASK` in `pycore_dict.h`). Above them sit the optimizer's
/// 4-bit mutation counter and, on free-threaded builds only, an object ID. No bit moves when a
/// change is applied.
///
/// # Safety
/// `dict` is a live exact dict, with the GIL held.
pub(super) unsafe fn dict_watchers(dict: *mut ffi::PyObject) -> u8 {
    // SAFETY: the caller's live exact dict, whose head is this public struct's.
    let tag = unsafe { (*dict.cast::<DictHeader>()).ma_watcher_tag };
    tag.to_le_bytes()[0]
}

/// An exact `int` as 16 little-endian unsigned bytes, or `None` for a negative value or one wider
/// than 128 bits, with no exception left set. `PyLong_AsNativeBytes` copies an exact int's digits
/// without calling `__index__` (no `Py_ASNATIVEBYTES_ALLOW_INDEX`), sets `ValueError`, a static
/// type, for a negative value, and returns the bytes it needs, more than 16 for a wider value.
///
/// # Safety
/// `int` is a live exact `int`, with the GIL held.
pub(crate) unsafe fn unsigned_128(int: *mut ffi::PyObject) -> Option<[u8; 16]> {
    let mut bytes = [0_u8; 16];
    let flags = ffi::Py_ASNATIVEBYTES_LITTLE_ENDIAN
        | ffi::Py_ASNATIVEBYTES_UNSIGNED_BUFFER
        | ffi::Py_ASNATIVEBYTES_REJECT_NEGATIVE;
    // SAFETY: the caller's live exact int, with the GIL held; the buffer holds 16 bytes.
    let needed = unsafe { ffi::PyLong_AsNativeBytes(int, bytes.as_mut_ptr().cast(), 16, flags) };
    if needed < 0 {
        // SAFETY: the GIL is held, and the only error this call sets is its own `ValueError`.
        unsafe { ffi::PyErr_Clear() };
        return None;
    }
    (needed <= 16).then_some(bytes)
}

/// Whether a class's `tp_version_tag` is valid, which is when CPython calls its type watchers and
/// when a cached answer keyed by the tag holds. As in 3.13, 3.14 doesn't set `Py_TPFLAGS_VALID_VERSION_TAG`:
/// a tag of 0 means none, and `type_modified_unlocked` notifies watchers only for a nonzero tag.
///
/// # Safety
/// `ty` is a live type, with the GIL held.
pub(crate) unsafe fn version_tag_valid(ty: *mut ffi::PyTypeObject) -> bool {
    // SAFETY: the caller's live type; reads `tp_version_tag` from the public struct.
    unsafe { (*ty).tp_version_tag != 0 }
}

/// The thread's running loop, from `_asyncio._get_running_loop`'s own C function. 3.14, as 3.13,
/// keeps the loop in the thread state's `asyncio_running_loop` field, and
/// `_asyncio__get_running_loop_impl` only returns a new reference to that field, or `None`. The
/// proof pinned `get_running_loop` to that exact builtin; a `METH_NOARGS` C function is called
/// with its module and no argument, as CPython would call it.
///
/// # Safety
/// The GIL is held, `get_running_loop` is the live proof-pinned builtin, and the caller runs no
/// Python while it uses the answer.
pub(crate) unsafe fn running_loop<'a>(
    _layout: super::VerifiedLayout,
    get_running_loop: *mut ffi::PyObject,
) -> super::RunningLoop<'a> {
    use super::RunningLoop;
    // SAFETY: see the contract. The type and flag checks read fields; the call runs only the
    // builtin's C body, and the new reference it returns goes straight back while the thread
    // state still holds the loop, so the decrement can't free it.
    unsafe {
        if ffi::Py_TYPE(get_running_loop) != &raw mut ffi::PyCFunction_Type
            || ffi::PyCFunction_GetFlags(get_running_loop) & ffi::METH_NOARGS == 0
        {
            return RunningLoop::Unknown;
        }
        let Some(function) = ffi::PyCFunction_GetFunction(get_running_loop) else {
            return RunningLoop::Unknown;
        };
        let running = function(
            ffi::PyCFunction_GetSelf(get_running_loop),
            std::ptr::null_mut(),
        );
        if running.is_null() {
            ffi::PyErr_Clear();
            return RunningLoop::Unknown;
        }
        ffi::Py_DECREF(running);
        if running == ffi::Py_None() {
            return RunningLoop::NotRunning;
        }
        super::Borrowed::new(running).map_or(RunningLoop::Unknown, RunningLoop::Running)
    }
}

/// CPython 3.14 opcode numbers (`Include/opcode_ids.h`). `tests/test_suspension.py` pins them
/// against `dis.opmap`.
pub(super) const OP_SEND: u8 = 106;
pub(super) const OP_YIELD_VALUE: u8 = 120;
pub(super) const OP_RESUME: u8 = 128;

/// Whether the runtime is finalizing, when asking for the module registry would abort.
/// `Py_IsFinalizing`, public since 3.13: the runtime's flag, which a subinterpreter's own shutdown
/// doesn't set.
pub(super) fn finalizing() -> bool {
    // SAFETY: reads the runtime's finalizing flag, and calls nothing.
    unsafe { ffi::Py_IsFinalizing() != 0 }
}
