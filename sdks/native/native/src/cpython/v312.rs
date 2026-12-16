//! CPython 3.12's table: every private shape and number the adapter reads that another CPython
//! version lays out differently. `mod.rs` compiles exactly one version's table, chosen from PyO3's
//! version flags, so a wheel only ever knows the interpreter it was built for. Shapes every
//! supported version shares stay in `layout.rs`.
//!
//! - `Py_Version`'s major and minor, which the layout check requires.
//! - `struct _frame` and `_PyInterpreterFrame` (`Include/internal/pycore_frame.h`).
//! - `PyDictOrValues` (`Include/internal/pycore_object.h`): where a `Py_TPFLAGS_MANAGED_DICT`
//!   instance keeps its dict or its inline values.
//! - `ma_version_tag` (`Include/cpython/dictobject.h`) and how many low bits it gives watchers.
//! - The opcode numbers of `SEND`, `YIELD_VALUE` and `RESUME` (`Include/opcode.h`).
//! - `_Py_IsFinalizing` (`Include/cpython/pylifecycle.h`).
//!
//! The adapter page's audit lists each of these for 3.12, checked against CPython v3.12.10.

use std::ffi::{c_char, c_int, c_ulong};
use std::mem::{offset_of, size_of};

use pyo3::ffi;

/// The major and minor version this table describes, as `Py_Version >> 16`.
pub(super) const MAJOR_MINOR: c_ulong = 0x030C;

/// The start of `struct _frame`, through the start of the frame data.
#[repr(C)]
struct FrameHeader {
    ob_base: ffi::PyObject,
    f_back: *mut ffi::PyFrameObject,
    f_frame: *mut InterpreterFrame,
    f_trace: *mut ffi::PyObject,
    f_lineno: c_int,
    f_trace_lines: c_char,
    f_trace_opcodes: c_char,
    f_fast_as_locals: c_char,
    f_frame_data: [*mut ffi::PyObject; 0],
}

/// `_PyInterpreterFrame`. `localsplus` holds each local, cell and free slot, then the stack.
#[repr(C)]
pub(super) struct InterpreterFrame {
    f_code: *mut ffi::PyCodeObject,
    previous: *mut InterpreterFrame,
    f_funcobj: *mut ffi::PyObject,
    f_globals: *mut ffi::PyObject,
    f_builtins: *mut ffi::PyObject,
    f_locals: *mut ffi::PyObject,
    frame_obj: *mut ffi::PyFrameObject,
    prev_instr: *mut u16,
    stacktop: c_int,
    return_offset: u16,
    owner: u8,
    localsplus: [*mut ffi::PyObject; 0],
}

/// `FRAME_OWNED_BY_CSTACK` in `pycore_frame.h`, the largest value of `owner`.
const LAST_FRAME_OWNER: u8 = 3;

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
/// `frame` is a live frame object with the GIL held; the runtime version and frame type tables
/// match this table.
pub(super) unsafe fn interpreter_frame(frame: *mut ffi::PyFrameObject) -> *mut InterpreterFrame {
    // SAFETY: the caller's frame object has this verified head.
    unsafe { (*frame.cast::<FrameHeader>()).f_frame }
}

/// The code a frame runs, which the frame owns.
///
/// # Safety
/// `data` is a live interpreter frame, from [`interpreter_frame`].
pub(super) unsafe fn running_code(data: *const InterpreterFrame) -> *mut ffi::PyObject {
    // SAFETY: the caller's live interpreter frame.
    unsafe { (*data).f_code.cast() }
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
            && (*data).owner <= LAST_FRAME_OWNER
            && stack_top_is_plausible((*data).stacktop, most)
    }
}

/// `-1` while a frame runs, or the saved count of slots and stack entries, which is `0` for a frame
/// with no slots and an empty stack. A function with no locals saves that before an instrumented
/// `RESUME`, and while the frame it just called is cleared.
fn stack_top_is_plausible(stack_top: c_int, most: usize) -> bool {
    stack_top == -1 || usize::try_from(stack_top).is_ok_and(|top| top <= most)
}

/// Whether the frame was cleared, which releases its slots: `stacktop` is 0 then.
///
/// # Safety
/// As for [`running_code`].
pub(super) unsafe fn cleared(data: *const InterpreterFrame) -> bool {
    // SAFETY: the caller's live interpreter frame.
    unsafe { (*data).stacktop == 0 }
}

/// The object in slot `index`, or null for an empty slot.
///
/// # Safety
/// As for [`running_code`], for a frame that isn't [`cleared`], and `index` below the code's
/// `co_nlocalsplus`.
pub(super) unsafe fn slot(data: *const InterpreterFrame, index: usize) -> *mut ffi::PyObject {
    // SAFETY: the caller's live, uncleared frame holds at least `co_nlocalsplus` slots.
    unsafe {
        (&raw const (*data).localsplus)
            .cast::<*mut ffi::PyObject>()
            .add(index)
            .read()
    }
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

/// Reads the `PyDictOrValues` word three words before the object,
/// `_PyObject_DictOrValuesPointer`. Its low bit tags a pointer to the values,
/// `_PyDictOrValues_GetValues`. Never `None` on 3.12.
///
/// # Safety
/// `object` is live, with the GIL held, and `_ty`, its type, has `Py_TPFLAGS_MANAGED_DICT`.
pub(super) unsafe fn managed(
    object: *mut ffi::PyObject,
    _ty: *mut ffi::PyTypeObject,
) -> Option<Managed> {
    // SAFETY: `Py_TPFLAGS_MANAGED_DICT` means the pre-header holds this word.
    let word = unsafe { object.cast::<*mut u8>().sub(3).read() };
    Some(if word as usize & 1 == 0 {
        Managed::Dict(word.cast())
    } else {
        // An instance's values array is sized from `dk_nentries + dk_usable` when it is made.
        // Inserting a key moves one from usable to entries, and a new instance only lowers
        // usable, so that sum never rises and a live array covers every shared-key entry.
        Managed::Values {
            values: word.wrapping_add(1).cast(),
            capacity: usize::MAX,
        }
    })
}

/// `DICT_MAX_WATCHERS` in `pycore_dict_state.h`: the low bits of `ma_version_tag` hold one flag per
/// dict watcher watching that dict, and the counter moves in steps of `1 << DICT_MAX_WATCHERS`
/// (`DICT_VERSION_INCREMENT` in `pycore_dict.h`).
pub(super) const DICT_VERSION_SHIFT: u32 = 8;

/// The head of 3.12's `PyDictObject`, from its public header, up to `ma_version_tag`. The tag is
/// deprecated there, so it is read through this copy, which the probe checks.
#[repr(C)]
struct DictHeader {
    ob_base: ffi::PyObject,
    ma_used: ffi::Py_ssize_t,
    ma_version_tag: u64,
}

/// A dict's whole `ma_version_tag`, watcher bits included.
///
/// # Safety
/// `dict` is a live exact dict, with the GIL held.
pub(super) unsafe fn dict_tag(dict: *mut ffi::PyObject) -> u64 {
    // SAFETY: the caller's live exact dict, whose head is this public struct's.
    unsafe { (*dict.cast::<DictHeader>()).ma_version_tag }
}

/// An exact `int` as 16 little-endian unsigned bytes, or `None` for a negative value or one wider
/// than 128 bits, with no exception left set. `_PyLong_AsByteArray` copies the digits and, for
/// those two cases, sets `OverflowError`, a static type built without running Python.
///
/// # Safety
/// `int` is a live exact `int`, with the GIL held.
pub(crate) unsafe fn unsigned_128(int: *mut ffi::PyObject) -> Option<[u8; 16]> {
    let mut bytes = [0_u8; 16];
    // SAFETY: the caller's live exact int, with the GIL held; the buffer holds 16 bytes.
    unsafe {
        if ffi::_PyLong_AsByteArray(int.cast(), bytes.as_mut_ptr(), 16, 1, 0) < 0 {
            ffi::PyErr_Clear();
            return None;
        }
    }
    Some(bytes)
}

/// Whether a class's `tp_version_tag` is valid, which is when CPython calls its type watchers and
/// when a cached answer keyed by the tag holds: 3.12 marks it with `Py_TPFLAGS_VALID_VERSION_TAG`.
///
/// # Safety
/// `ty` is a live type, with the GIL held.
pub(crate) unsafe fn version_tag_valid(ty: *mut ffi::PyTypeObject) -> bool {
    // SAFETY: the caller's live type; reads `tp_flags`.
    unsafe { ffi::PyType_GetFlags(ty) & ffi::Py_TPFLAGS_VALID_VERSION_TAG != 0 }
}

/// Where `_asyncio._set_running_loop` stores the thread's running loop in the thread-state dict.
const RUNNING_LOOP_KEY: &str = "__asyncio_running_event_loop__";
/// How many table slots of the thread-state dict the read may walk, deleted ones included. The
/// dict holds what C extensions keep per thread and one entry for each `threading.local` the thread
/// has touched; past the limit the read is unproven and the capture refused.
const MAX_THREAD_STATE_ENTRIES: usize = 256;

/// The thread's running loop. `_asyncio._get_running_loop()` would look it up with
/// `PyDict_GetItemWithError` on a thread whose cached answer is another thread's, and that lookup
/// calls the `__eq__` of a key with the same hash. So this walks the thread-state dict itself
/// (`dict_value`): `_asyncio._set_running_loop` writes the loop there and its cache only mirrors
/// that entry. `None` or no entry is no running loop, as the C function answers.
/// `_get_running_loop` is never called on 3.12.
///
/// # Safety
/// The GIL is held, and the caller runs no Python while it uses the answer.
pub(crate) unsafe fn running_loop<'a>(
    layout: super::VerifiedLayout,
    _get_running_loop: *mut ffi::PyObject,
) -> super::RunningLoop<'a> {
    use super::{InstanceValue, RunningLoop};
    // SAFETY: `PyThreadState_GetDict` returns the thread's dict, borrowed, making an empty one if
    // the thread has none: an allocation, which runs no Python (a collection it makes due is only
    // scheduled). The loop is borrowed from that dict.
    let Some(state) = (unsafe { super::Borrowed::new(ffi::PyThreadState_GetDict()) }) else {
        return RunningLoop::Unknown;
    };
    match super::dict_value(layout, state, RUNNING_LOOP_KEY, MAX_THREAD_STATE_ENTRIES) {
        // SAFETY: comparing with a static singleton.
        InstanceValue::Stored(running) if running.as_ptr() != unsafe { ffi::Py_None() } => {
            RunningLoop::Running(running)
        }
        InstanceValue::Stored(_) | InstanceValue::NotStored => RunningLoop::NotRunning,
        InstanceValue::Unknown => RunningLoop::Unknown,
    }
}

/// CPython 3.12 opcode numbers. `tests/test_suspension.py` pins them against `dis.opmap`.
pub(super) const OP_SEND: u8 = 123;
pub(super) const OP_YIELD_VALUE: u8 = 150;
pub(super) const OP_RESUME: u8 = 151;

extern "C" {
    // `Include/cpython/pylifecycle.h` in 3.12. 3.13 renames it `Py_IsFinalizing`. It is the
    // runtime's flag: a subinterpreter's own shutdown doesn't set it. PyO3 refuses to load in a
    // subinterpreter today, so supporting one means revisiting this.
    fn _Py_IsFinalizing() -> c_int;
}

/// Whether the runtime is finalizing, when asking for the module registry would abort.
pub(super) fn finalizing() -> bool {
    // SAFETY: reads the runtime's finalizing flag, and calls nothing.
    unsafe { _Py_IsFinalizing() != 0 }
}
