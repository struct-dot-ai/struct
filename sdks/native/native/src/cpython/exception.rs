//! Built-in `exception.*` reads. They use the type's C struct and the stored `args`, so a custom
//! `__str__`, `args` property or metaclass can't run.

use std::ffi::CStr;
use std::fmt::Write as _;

use pyo3::ffi;
use struct_capture_core::{ExceptionField, ExceptionValue, StringRead};

use super::layout;
use super::object::Borrowed;
use super::text::{self, Appended};
use super::types::{self, ModuleName};

/// Entries in one class dictionary scanned to find `__module__`, and classes on a walked MRO.
const MAX_CLASS_ENTRIES: usize = 1024;
/// Retains the innermost traceback frames. The SIL specification's proposed starting limit.
const MAX_FRAMES: usize = 16;
/// Traceback entries walked. A loop that re-raises one exception object grows its chain.
const MAX_TRACEBACK_WALK: usize = 4096;

pub(super) fn read<'a>(
    exception: Borrowed<'_>,
    field: ExceptionField,
    max_bytes: usize,
    scratch: &'a mut String,
) -> ExceptionValue<'a> {
    // SAFETY: reads flags from the object's real type.
    let is_exception = unsafe {
        ffi::PyType_FastSubclass(exception.type_ptr(), ffi::Py_TPFLAGS_BASE_EXC_SUBCLASS)
    };
    if is_exception == 0 {
        return ExceptionValue::Blocked;
    }
    scratch.clear();
    let finished = match field {
        ExceptionField::IsCancellation => return is_cancellation(exception),
        ExceptionField::Message => return message(exception, max_bytes, scratch),
        ExceptionField::Type => type_name(exception, max_bytes, scratch),
        ExceptionField::Stacktrace => stacktrace(exception, max_bytes, scratch),
    };
    match finished {
        Finished::Text => ExceptionValue::Text(scratch.as_str()),
        Finished::TooLong => ExceptionValue::TextTooLong,
        Finished::Cut => ExceptionValue::TextCut(scratch.as_str()),
        Finished::Blocked => ExceptionValue::Blocked,
    }
}

enum Finished {
    Text,
    TooLong,
    /// Over the limit, with the part that fits left in the output.
    Cut,
    Blocked,
}

impl From<Appended> for Finished {
    fn from(appended: Appended) -> Self {
        match appended {
            Appended::Fits => Self::Text,
            Appended::TooLong => Self::TooLong,
            // A name with a lone surrogate has no UTF-8 form.
            Appended::NotUtf8 => Self::Blocked,
        }
    }
}

/// `module.qualname`, with no module for builtins, as OpenTelemetry's Python SDK writes
/// `exception.type`.
fn type_name(exception: Borrowed<'_>, max_bytes: usize, out: &mut String) -> Finished {
    let ty = exception.type_ptr();
    if !types::is_heap_type(ty) {
        return static_type_name(ty, max_bytes, out);
    }
    let Some(qualname) = types::heap_qualname(ty) else {
        return Finished::Blocked;
    };
    let mut budget = MAX_CLASS_ENTRIES;
    match types::heap_module(ty, &mut budget) {
        ModuleName::Text(module) if !text::equals(module, "builtins") => {
            match text::append(module, max_bytes, out) {
                Appended::Fits => {}
                other => return other.into(),
            }
            if out.len() >= max_bytes {
                return Finished::TooLong;
            }
            out.push('.');
        }
        ModuleName::Text(_) | ModuleName::Absent => {}
        ModuleName::OverLimit => return Finished::TooLong,
        ModuleName::Unreadable => return Finished::Blocked,
    }
    text::append(qualname, max_bytes, out).into()
}

/// A static type's `tp_name` already reads `module.name`, and has no module for a builtin.
fn static_type_name(ty: *mut ffi::PyTypeObject, max_bytes: usize, out: &mut String) -> Finished {
    // SAFETY: a static type's `tp_name` is a C string with static lifetime.
    let name = unsafe {
        let name = (*ty).tp_name;
        if name.is_null() {
            return Finished::Blocked;
        }
        CStr::from_ptr(name)
    };
    let Ok(name) = name.to_str() else {
        return Finished::Blocked;
    };
    if name.len() > max_bytes {
        return Finished::TooLong;
    }
    out.push_str(name);
    Finished::Text
}

/// Whether `asyncio.CancelledError` is on the MRO, by the class's module and qualified name.
/// Finding the real class would mean reading `sys.modules`, which a host can replace. A class
/// that copies both names gets a wrong label and nothing else.
fn is_cancellation<'a>(exception: Borrowed<'_>) -> ExceptionValue<'a> {
    let Some(mut mro) =
        types::mro(exception.type_ptr()).filter(|mro| mro.len() <= MAX_CLASS_ENTRIES)
    else {
        return ExceptionValue::Blocked;
    };
    let mut budget = MAX_CLASS_ENTRIES;
    while let Some(class) = mro.next_class() {
        let Some(class) = class else {
            return ExceptionValue::Blocked;
        };
        if !types::is_heap_type(class) {
            continue;
        }
        let named = types::heap_qualname(class)
            .is_some_and(|qualname| text::equals(qualname, "CancelledError"));
        if !named {
            continue;
        }
        match types::heap_module(class, &mut budget) {
            ModuleName::Text(module) if text::equals(module, "asyncio.exceptions") => {
                return ExceptionValue::Bool(true);
            }
            ModuleName::Text(_) | ModuleName::Absent => {}
            ModuleName::OverLimit | ModuleName::Unreadable => return ExceptionValue::Blocked,
        }
    }
    ExceptionValue::Bool(false)
}

/// Only when the effective `__str__` is `BaseException`'s own, and that method would return a
/// stored string as it is: zero args, or one exact `str`. Anything else would run code, so it is
/// blocked. `KeyError` and `OSError` have their own `__str__`.
fn message<'a>(
    exception: Borrowed<'_>,
    max_bytes: usize,
    scratch: &'a mut String,
) -> ExceptionValue<'a> {
    // SAFETY: `PyExc_BaseException` is a type object, and `tp_str` is in the public struct.
    // Comparing addresses calls neither.
    let unchanged = unsafe {
        let own = (*exception.type_ptr()).tp_str;
        let base = (*ffi::PyExc_BaseException.cast::<ffi::PyTypeObject>()).tp_str;
        matches!((own, base), (Some(own), Some(base)) if std::ptr::fn_addr_eq(own, base))
    };
    if !unchanged {
        return ExceptionValue::Blocked;
    }
    // SAFETY: a `BaseException` instance, whose struct is in the public header. `__getattribute__`
    // and an `args` property aren't involved. The exception owns the tuple.
    let args =
        unsafe { Borrowed::new((*exception.as_ptr().cast::<ffi::PyBaseExceptionObject>()).args) };
    let Some(args) = args.filter(|args| args.is_exact_tuple()) else {
        return ExceptionValue::Blocked;
    };
    // SAFETY: an exact tuple.
    match unsafe { ffi::PyTuple_GET_SIZE(args.as_ptr()) } {
        0 => {
            scratch.clear();
            ExceptionValue::Text(scratch.as_str())
        }
        1 => {
            // SAFETY: an exact tuple of one item, which it owns.
            let only = unsafe { Borrowed::new(ffi::PyTuple_GET_ITEM(args.as_ptr(), 0)) };
            match only.filter(|only| only.is_exact_str()) {
                Some(only) => match text::read_str(only, max_bytes, scratch) {
                    StringRead::Utf8(message) => ExceptionValue::Text(message),
                    StringRead::TooLong(kept) => ExceptionValue::TextCut(kept),
                    StringRead::NotUtf8 => ExceptionValue::Blocked,
                },
                None => ExceptionValue::Blocked,
            }
        }
        _ => ExceptionValue::Blocked,
    }
}

/// Formats file, line and function from the traceback, in Python's layout. No source is loaded
/// and no local or message is read. Past [`MAX_FRAMES`], an explicit line says how many outer
/// frames were left out.
fn stacktrace(exception: Borrowed<'_>, max_bytes: usize, out: &mut String) -> Finished {
    // SAFETY: a `BaseException` instance, whose struct is in the public header. It owns its
    // traceback, and each traceback owns the next one and its frame.
    let head = unsafe { (*exception.as_ptr().cast::<ffi::PyBaseExceptionObject>()).traceback };
    let mut kept = [std::ptr::null_mut::<ffi::PyTracebackObject>(); MAX_FRAMES];
    let mut walked = 0usize;
    let mut node = head.cast::<ffi::PyTracebackObject>();
    // A null field or None means the exception was never raised.
    // SAFETY: comparing the address of CPython's singleton.
    if std::ptr::eq(head, unsafe { ffi::Py_None() }) {
        node = std::ptr::null_mut();
    }
    while !node.is_null() {
        if walked >= MAX_TRACEBACK_WALK {
            return Finished::TooLong;
        }
        // SAFETY: `node` is non-null and owned by the chain.
        let Some(entry) = (unsafe { Borrowed::new(node.cast()) }) else {
            return Finished::Blocked;
        };
        if !entry.is_exactly(&raw mut ffi::PyTraceBack_Type) {
            return Finished::Blocked;
        }
        if let Some(slot) = kept.get_mut(walked % MAX_FRAMES) {
            *slot = node;
        }
        walked = walked.saturating_add(1);
        // SAFETY: an exact traceback, whose struct is in the public header.
        node = unsafe { (*node).tb_next };
    }
    // The lines go straight into `out`, innermost last, each held to the limit on its own; only
    // where each starts is kept aside. A trace within the limit is done there. One over it keeps
    // the innermost frames that fit (where it was raised) and says how many outer ones it left out.
    const HEADER: &str = "Traceback (most recent call last):\n";
    let kept_from = walked.saturating_sub(MAX_FRAMES);
    out.push_str(HEADER);
    if kept_from > 0 {
        let _ = writeln!(out, "  [{kept_from} earlier frames omitted]");
    }
    let mut starts = [0usize; MAX_FRAMES];
    let mut lines = 0usize;
    for position in kept_from..walked {
        let Some(&entry) = kept.get(position % MAX_FRAMES) else {
            return Finished::Blocked;
        };
        if let Some(start) = starts.get_mut(lines) {
            *start = out.len();
        }
        lines = lines.saturating_add(1);
        match frame_line(entry, out.len().saturating_add(max_bytes), out) {
            // A line alone over the limit stops where it reached it.
            Finished::Text | Finished::TooLong => {}
            other => return other,
        }
    }
    if out.len() <= max_bytes {
        return Finished::Text;
    }
    if lines == 0 {
        return Finished::TooLong;
    }
    // The omitted-frames line for `count` frames, by length, without building it.
    let omitted = |count: usize| -> usize {
        if count == 0 {
            0
        } else {
            let digits = count
                .checked_ilog10()
                .map_or(1, |log| log.saturating_add(1));
            "  [ earlier frames omitted]\n"
                .len()
                .saturating_add(usize::try_from(digits).unwrap_or(usize::MAX))
        }
    };
    let end = out.len();
    let first = (0..lines).find(|&first| {
        let kept = end.saturating_sub(starts.get(first).copied().unwrap_or(end));
        HEADER
            .len()
            .saturating_add(omitted(kept_from.saturating_add(first)))
            .saturating_add(kept)
            <= max_bytes
    });
    // Not even the innermost frame fits: its line is kept, cut at the limit.
    let first = first.unwrap_or(lines.saturating_sub(1));
    let from = starts.get(first).copied().unwrap_or(end);
    let left_out = kept_from.saturating_add(first);
    out.replace_range(
        HEADER.len()..from,
        &format!("  [{left_out} earlier frames omitted]\n"),
    );
    out.truncate(out.floor_char_boundary(max_bytes));
    Finished::Cut
}

/// Appends one frame's line, stopping once `out` would pass `limit` bytes in all.
fn frame_line(entry: *mut ffi::PyTracebackObject, limit: usize, out: &mut String) -> Finished {
    // SAFETY: `entry` is an exact traceback the exception owns, and it owns its frame.
    // `PyFrame_GetCode` returns a new reference to the frame's code, which goes back at once with
    // the frame still owning it.
    let (code, last_instruction, stored_line) = unsafe {
        let frame = (*entry).tb_frame;
        if frame.is_null() {
            return Finished::Blocked;
        }
        let code = ffi::PyFrame_GetCode(frame);
        if code.is_null() {
            return Finished::Blocked;
        }
        ffi::Py_DECREF(code.cast());
        (code, (*entry).tb_lasti, (*entry).tb_lineno)
    };
    // SAFETY: the frame owns its code for as long as the exception owns the frame.
    let Some(view) = (unsafe { Borrowed::new(code.cast()) }).and_then(layout::code_view) else {
        return Finished::Blocked;
    };
    if !view.filename.is_exact_str() || !view.name.is_exact_str() {
        return Finished::Blocked;
    }
    let line = if stored_line == -1 {
        // SAFETY: a live code object. This reads its location table.
        unsafe { ffi::PyCode_Addr2Line(code, last_instruction) }
    } else {
        stored_line
    };
    out.push_str("  File \"");
    match text::append(view.filename, limit, out) {
        Appended::Fits => {}
        other => return other.into(),
    }
    let _ = write!(out, "\", line {line}, in ");
    match text::append(view.name, limit, out) {
        Appended::Fits => {}
        other => return other.into(),
    }
    if out.len() >= limit {
        return Finished::TooLong;
    }
    out.push('\n');
    Finished::Text
}
