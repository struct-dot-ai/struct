//! Every private CPython layout the adapter reads, and the check that they are what this file and
//! the compiled version's table (`super::version`) say. Nothing else knows these shapes.
//!
//! - `PyDictKeysObject` (`Include/internal/pycore_dict.h`): the entry count, and a shared-key
//!   table's entries.
//! - Where a `Py_TPFLAGS_MANAGED_DICT` instance keeps its dict or inline values, from the version
//!   table.
//! - `PyCodeObject` (`Include/cpython/code.h`): names, kinds and text fields. PyO3 keeps it opaque.
//! - `struct _frame` and `_PyInterpreterFrame` (`Include/internal/pycore_frame.h`): a frame's slots,
//!   from the version table.
//!
//! These exist because the public API can't answer without side effects. A default instance has no
//! dict object until something asks for one, and asking changes the object. `PyFrame_GetVar` reports
//! an unassigned local by formatting an error with `%R`, and `PyObject_Repr` starts with
//! `PyErr_CheckSignals`, which runs a scheduled collection and Python signal handlers. Attribute
//! lookup on a code object runs whatever a process patched into `CodeType`'s dictionary.
//!
//! [`verified_layout`] runs until it has a verdict, normally once per process. It checks the
//! interpreter is the version this build compiled. Then it compares the code and frame layouts with CPython's own member tables
//! and the frame that is already running, and builds a dict and three small classes through
//! `PyType_FromSpec` to confirm the dict shapes and identify the native fallback lookup slot. Building a code object or a frame would
//! fire watchers, and a class built by calling `type` would run hooks a process can patch into a
//! builtin's dictionary, so it does neither. It checks plain fields before it follows any pointer, so a wrong layout refuses
//! rather than crashes wherever the probe can tell. If anything disagrees there is no
//! [`VerifiedLayout`], and no read can start. The installer should call it at install time, so no
//! request pays for it.

use std::ffi::{c_int, c_void, CStr};
use std::mem::{offset_of, size_of};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use pyo3::ffi;
use pyo3::prelude::*;

use super::guard;
use super::object::Borrowed;
use super::text;
use super::types;
use super::version;

/// `DICT_KEYS_SPLIT` in `pycore_dict.h`.
const DICT_KEYS_SPLIT: u8 = 2;
/// The largest table `dk_log2_index_bytes` can describe on a real dictionary.
const MAX_LOG2_INDEX_BYTES: u8 = 40;

/// The fixed part of `struct _dictkeysobject`. `dk_indices` follows it.
#[repr(C)]
struct DictKeysHeader {
    dk_refcnt: ffi::Py_ssize_t,
    dk_log2_size: u8,
    dk_log2_index_bytes: u8,
    dk_kind: u8,
    dk_version: u32,
    dk_usable: ffi::Py_ssize_t,
    dk_nentries: ffi::Py_ssize_t,
}

/// `PyDictUnicodeEntry`.
#[repr(C)]
#[derive(Clone, Copy)]
struct UnicodeEntry {
    me_key: *mut ffi::PyObject,
    me_value: *mut ffi::PyObject,
}

/// The start of `struct PyCodeObject`, through `co_qualname`.
#[repr(C)]
struct CodeHeader {
    ob_base: ffi::PyVarObject,
    co_consts: *mut ffi::PyObject,
    co_names: *mut ffi::PyObject,
    co_exceptiontable: *mut ffi::PyObject,
    co_flags: c_int,
    co_argcount: c_int,
    co_posonlyargcount: c_int,
    co_kwonlyargcount: c_int,
    co_stacksize: c_int,
    co_firstlineno: c_int,
    co_nlocalsplus: c_int,
    co_framesize: c_int,
    co_nlocals: c_int,
    co_ncellvars: c_int,
    co_nfreevars: c_int,
    co_version: u32,
    co_localsplusnames: *mut ffi::PyObject,
    co_localspluskinds: *mut ffi::PyObject,
    co_filename: *mut ffi::PyObject,
    co_name: *mut ffi::PyObject,
    co_qualname: *mut ffi::PyObject,
}

/// `CO_FAST_HIDDEN`, `CO_FAST_LOCAL`, `CO_FAST_CELL` and `CO_FAST_FREE` in `pycore_code.h`. A hidden
/// slot belongs to an inlined comprehension, and `f_locals` leaves it out.
pub(super) const CO_FAST_HIDDEN: u8 = 0x10;
pub(super) const CO_FAST_LOCAL: u8 = 0x20;
pub(super) const CO_FAST_CELL: u8 = 0x40;
pub(super) const CO_FAST_FREE: u8 = 0x80;

/// Proof that this process passed [`verified_layout`]. Only that function can make one.
#[derive(Clone, Copy, Debug)]
pub struct VerifiedLayout(());

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayoutRefusal {
    /// Not the CPython version this build compiled.
    UnsupportedVersion,
    /// A probe object didn't look the way this file says. Final for this process.
    ProbeFailed,
    /// The probe couldn't finish or be sure: out of memory, no Python frame to check against, a
    /// running frame that doesn't look as expected, or a patched `object` that could intercept its
    /// attributes. No read can start, and the next call tries again.
    Interrupted,
}

/// Not a blocking once cell. `PyOnceLock` gives up the GIL and waits for it inside its cell, so a
/// fork in that window leaves the child a cell stuck "running", and the child hangs on its first
/// call. This is only written with the GIL held, and the check doesn't release it.
static VERIFICATION: AtomicU8 = AtomicU8::new(UNCHECKED);
// CPython's fallback dispatcher has no public exported symbol. Obtain its address from an
// unexposed throwaway class, never by inspecting or calling a customer's hook.
static GETATTR_HOOK: AtomicUsize = AtomicUsize::new(0);
const UNCHECKED: u8 = 0;
const VERIFIED: u8 = 1;
const REFUSED_VERSION: u8 = 2;
const REFUSED_PROBE: u8 = 3;

pub fn verified_layout(py: Python<'_>) -> Result<VerifiedLayout, LayoutRefusal> {
    match VERIFICATION.load(Ordering::Relaxed) {
        VERIFIED => Ok(VerifiedLayout(())),
        REFUSED_VERSION => Err(LayoutRefusal::UnsupportedVersion),
        REFUSED_PROBE => Err(LayoutRefusal::ProbeFailed),
        _ => match verify(py) {
            Verdict::Verified => {
                VERIFICATION.store(VERIFIED, Ordering::Relaxed);
                Ok(VerifiedLayout(()))
            }
            Verdict::UnsupportedVersion => {
                VERIFICATION.store(REFUSED_VERSION, Ordering::Relaxed);
                Err(LayoutRefusal::UnsupportedVersion)
            }
            Verdict::Disagrees => {
                VERIFICATION.store(REFUSED_PROBE, Ordering::Relaxed);
                Err(LayoutRefusal::ProbeFailed)
            }
            Verdict::Interrupted => Err(LayoutRefusal::Interrupted),
        },
    }
}

enum Verdict {
    Verified,
    UnsupportedVersion,
    Disagrees,
    Interrupted,
}

fn verify(_py: Python<'_>) -> Verdict {
    // SAFETY: a public constant of the running interpreter.
    let running = unsafe { ffi::Py_Version };
    if running >> 16 != version::MAJOR_MINOR {
        return Verdict::UnsupportedVersion;
    }
    // SAFETY: the GIL is held, as the token proves. An error the host had pending goes aside, and
    // goes back after the probe clears any of its own.
    let pending = unsafe { ffi::PyErr_GetRaisedException() };
    let verdict = match guard::contain(probe) {
        Ok(Ok(true)) => Verdict::Verified,
        Ok(Ok(false)) => Verdict::Disagrees,
        Ok(Err(Interrupted)) | Err(_) => Verdict::Interrupted,
    };
    // SAFETY: as above. Setting a null exception would clear the indicator, so it is only set when
    // there was one.
    unsafe {
        ffi::PyErr_Clear();
        if !pending.is_null() {
            ffi::PyErr_SetRaisedException(pending);
        }
    }
    verdict
}

fn probe() -> Result<bool, Interrupted> {
    Ok(probe_code_and_frame()?
        && probe_inline_values()?
        && probe_sparse_dict()?
        && probe_dict_version()?
        && probe_str_header()?
        && probe_member_slot()?
        && probe_getattr_hook()?)
}

/// Whether this is CPython's known fallback dispatcher. This compares, never calls, the slot.
pub(super) fn uses_getattr_hook(_layout: VerifiedLayout, ty: *mut ffi::PyTypeObject) -> bool {
    // SAFETY: a live type, and a public slot. Verification set the address under the GIL.
    unsafe {
        (*ty)
            .tp_getattro
            .is_some_and(|slot| slot as usize == GETATTR_HOOK.load(Ordering::Relaxed))
    }
}

fn probe_getattr_hook() -> Result<bool, Interrupted> {
    let class = probe_class(
        size_of::<ffi::PyObject>(),
        0,
        &mut [ffi::PyMemberDef::default()],
    )?;
    // type_setattro consults the metaclass before updating the class dictionary. Prove that
    // neither it nor the slot update can reach a patched key or descriptor. The probe's own
    // dictionary has only builtin keys, and no caller can watch or mutate this unexposed class.
    match super::fields::class_attribute(&raw mut ffi::PyType_Type, "__getattr__", 1024) {
        Ok(None) => {}
        _ => return Err(Interrupted),
    }
    no_class_attribute(&class, "__getattr__")?;
    let placeholder = new_text(c"never called")?;
    set_attribute(&class, c"__getattr__", &placeholder)?;
    // SAFETY: the probe owns a type. Assigning __getattr__ installs the native generic fallback
    // dispatcher even when the value is not callable. No lookup on an instance is performed.
    let slot = unsafe { (*class.as_ptr().cast::<ffi::PyTypeObject>()).tp_getattro };
    let Some(slot) = slot else { return Ok(false) };
    if std::ptr::fn_addr_eq(slot, ffi::PyObject_GenericGetAttr as ffi::getattrofunc) {
        return Ok(false);
    }
    GETATTR_HOOK.store(slot as usize, Ordering::Relaxed);
    Ok(true)
}

/// The probe couldn't finish, see [`LayoutRefusal::Interrupted`]. A C API call failing here only
/// means out of memory, and PyO3's own constructors aren't used, because they panic when an
/// allocation fails.
struct Interrupted;

/// A strong reference the probe holds.
struct Owned(NonNull<ffi::PyObject>);

impl Owned {
    fn new(pointer: *mut ffi::PyObject) -> Result<Self, Interrupted> {
        NonNull::new(pointer).map(Self).ok_or(Interrupted)
    }

    fn as_ptr(&self) -> *mut ffi::PyObject {
        self.0.as_ptr()
    }

    fn view(&self) -> Result<Borrowed<'_>, Interrupted> {
        // SAFETY: this reference keeps the object alive for the borrow, and the GIL is held.
        unsafe { Borrowed::new(self.as_ptr()) }.ok_or(Interrupted)
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the probe runs with the GIL held, and owns this reference. Each object is one it
        // made from builtins, whose destructor runs no customer code, or the running frame's code,
        // which the frame still holds.
        unsafe { ffi::Py_DECREF(self.as_ptr()) };
    }
}

// SAFETY for the helpers below: the GIL is held throughout the probe, and each passes live objects
// or a static C string to a public C API function that reports failure by its return value.

fn new_text(text: &CStr) -> Result<Owned, Interrupted> {
    // SAFETY: see above.
    Owned::new(unsafe { ffi::PyUnicode_FromString(text.as_ptr()) })
}

fn new_dict() -> Result<Owned, Interrupted> {
    // SAFETY: see above.
    Owned::new(unsafe { ffi::PyDict_New() })
}

fn set_item(dict: &Owned, key: &CStr, value: &Owned) -> Result<(), Interrupted> {
    // SAFETY: see above. The keys are exact strings, and the dict is the probe's.
    let status = unsafe { ffi::PyDict_SetItemString(dict.as_ptr(), key.as_ptr(), value.as_ptr()) };
    if status == 0 {
        Ok(())
    } else {
        Err(Interrupted)
    }
}

fn set_attribute(object: &Owned, name: &CStr, value: &Owned) -> Result<(), Interrupted> {
    // SAFETY: see above. Probe instances and classes use builtin generic/type setters. Callers
    // first scan the relevant MRO to rule out intercepting descriptors or custom keys.
    let status =
        unsafe { ffi::PyObject_SetAttrString(object.as_ptr(), name.as_ptr(), value.as_ptr()) };
    if status == 0 {
        Ok(())
    } else {
        Err(Interrupted)
    }
}

/// A probe instance is freed before the probe returns, and no collection can run inside the probe,
/// so nothing visits this while an instance is alive. A process that finds the class later and makes
/// its own instance only makes it look referenced to the collector.
unsafe extern "C" fn traverse_nothing(
    _object: *mut ffi::PyObject,
    _visit: ffi::visitproc,
    _argument: *mut c_void,
) -> c_int {
    0
}

/// Builds a class through `PyType_FromSpec` rather than by calling `type`. That path looks up neither
/// `__init_subclass__` nor `__set_name__`, and takes its slots from `object`'s C struct rather than
/// its dictionary, so nothing a process patched into that dictionary runs. `members` ends in a zeroed
/// entry.
fn probe_class(
    basic_size: usize,
    flags: std::ffi::c_ulong,
    members: &mut [ffi::PyMemberDef],
) -> Result<Owned, Interrupted> {
    let flags = flags | ffi::Py_TPFLAGS_DEFAULT | ffi::Py_TPFLAGS_HAVE_GC;
    let traverse: ffi::traverseproc = traverse_nothing;
    let mut slots = [
        ffi::PyType_Slot {
            slot: ffi::Py_tp_traverse,
            pfunc: traverse as *mut c_void,
        },
        ffi::PyType_Slot {
            slot: ffi::Py_tp_members,
            pfunc: members.as_mut_ptr().cast(),
        },
        ffi::PyType_Slot::default(),
    ];
    let mut spec = ffi::PyType_Spec {
        name: c"struct_sdk_native._probe._StructLayoutProbe".as_ptr(),
        basicsize: c_int::try_from(basic_size).map_err(|_| Interrupted)?,
        itemsize: 0,
        flags: std::ffi::c_uint::try_from(flags).map_err(|_| Interrupted)?,
        slots: slots.as_mut_ptr(),
    };
    // SAFETY: see above. The spec and slots live for this call, which copies what it keeps, and the
    // name is static.
    Owned::new(unsafe { ffi::PyType_FromSpec(&raw mut spec) })
}

/// Calls the class's `tp_new`, which is `object_new` from `object`'s C struct, directly. Going through
/// `type.__call__` would add a recursion check and an `__init__` slot, and neither is needed.
fn new_instance(class: &Owned) -> Result<Owned, Interrupted> {
    let ty = class.as_ptr().cast::<ffi::PyTypeObject>();
    // SAFETY: see above. `class` is a type, and `tp_new` with an empty tuple builds a plain instance.
    Owned::new(unsafe {
        let no_arguments = Owned::new(ffi::PyTuple_New(0))?;
        let new = (*ty).tp_new.ok_or(Interrupted)?;
        new(ty, no_arguments.as_ptr(), std::ptr::null_mut())
    })
}

/// Setting an attribute looks along the MRO first, which hashes into `object`'s dictionary and calls
/// any data descriptor it finds there. These names are the probe's own, so finding one, or a custom
/// key that could match, means a process patched `object`, and the probe stops.
fn no_class_attribute(class: &Owned, name: &str) -> Result<(), Interrupted> {
    let ty = class.as_ptr().cast::<ffi::PyTypeObject>();
    match super::fields::class_attribute(ty, name, 1024) {
        Ok(None) => Ok(()),
        Ok(Some(_)) | Err(_) => Err(Interrupted),
    }
}

/// A fresh instance holds inline values under shared keys, and building its dict moves them there.
fn probe_inline_values() -> Result<bool, Interrupted> {
    let class = probe_class(
        size_of::<ffi::PyObject>(),
        ffi::Py_TPFLAGS_MANAGED_DICT,
        &mut [ffi::PyMemberDef::default()],
    )?;
    let instance = new_instance(&class)?;
    let alpha = new_text(c"alpha value")?;
    let beta = new_text(c"beta value")?;
    no_class_attribute(&class, "_struct_probe_alpha")?;
    no_class_attribute(&class, "_struct_probe_beta")?;
    set_attribute(&instance, c"_struct_probe_alpha", &alpha)?;
    set_attribute(&instance, c"_struct_probe_beta", &beta)?;

    let view = instance.view()?;
    let InstanceStorage::Values(values) = instance_storage(view) else {
        return Ok(false);
    };
    if values.entries.len() != 2 {
        return Ok(false);
    }
    let holds = |name: &str, expected: &Owned| {
        matches!(values.lookup(name, 1024),
            SharedLookup::Found(found) if std::ptr::eq(found.as_ptr(), expected.as_ptr()))
    };
    if !holds("_struct_probe_alpha", &alpha) || !holds("_struct_probe_beta", &beta) {
        return Ok(false);
    }
    if !matches!(values.lookup("absent", 1024), SharedLookup::NotStored) {
        return Ok(false);
    }

    // SAFETY: see above. The public way to build an instance's dict, with the generic behaviour.
    let materialized = Owned::new(unsafe {
        ffi::PyObject_GenericGetDict(instance.as_ptr(), std::ptr::null_mut())
    })?;
    let InstanceStorage::Dict(instance_dict) = instance_storage(view) else {
        return Ok(false);
    };
    Ok(std::ptr::eq(instance_dict.as_ptr(), materialized.as_ptr()))
}

/// A deleted key keeps its table entry, so the entry count stays above the live count.
fn probe_sparse_dict() -> Result<bool, Interrupted> {
    let dict = new_dict()?;
    let value = new_text(c"value")?;
    for key in [c"a", c"b", c"c", c"d"] {
        set_item(&dict, key, &value)?;
    }
    for key in [c"a", c"b", c"c"] {
        // SAFETY: see above. The dict is the probe's, and holds this key.
        if unsafe { ffi::PyDict_DelItemString(dict.as_ptr(), key.as_ptr()) } != 0 {
            return Err(Interrupted);
        }
    }
    let pointer = dict.as_ptr().cast::<ffi::PyDictObject>();
    // SAFETY: an exact dict. `ma_used` is in the public struct.
    let live = unsafe { (*pointer).ma_used };
    Ok(dict_table_entries(pointer) == 4 && live == 1)
}

/// A `str`'s header reads agree with CPython's: `text::is_ascii` says ASCII for an ASCII string
/// and not for a Latin-1 one, and `text::kind_and_data` gives the kind and the code points that
/// `PyUnicode_KIND` and `PyUnicode_DATA` give, on a string of each kind.
fn probe_str_header() -> Result<bool, Interrupted> {
    let ascii = new_text(c"value")?;
    let latin1 = new_text(c"caf\xc3\xa9")?;
    let ucs2 = new_text(c"\xe2\x82\xac")?;
    let ucs4 = new_text(c"\xf0\x9f\x98\x80")?;
    let strings = [
        (&ascii, ffi::PyUnicode_1BYTE_KIND),
        (&latin1, ffi::PyUnicode_1BYTE_KIND),
        (&ucs2, ffi::PyUnicode_2BYTE_KIND),
        (&ucs4, ffi::PyUnicode_4BYTE_KIND),
    ];
    // SAFETY: four live exact `str`s the probe made; these read their headers.
    Ok(unsafe {
        text::is_ascii(ascii.as_ptr())
            && !text::is_ascii(latin1.as_ptr())
            && strings.iter().all(|(string, expected)| {
                let (kind, data) = text::kind_and_data(string.as_ptr());
                kind == *expected
                    && kind == ffi::PyUnicode_KIND(string.as_ptr())
                    && std::ptr::eq(data, ffi::PyUnicode_DATA(string.as_ptr()))
            })
    })
}

/// 3.14 has no version tag. On a dict nothing watches, the watcher bits that
/// replaced it stay clear while a key is added, modified and deleted, and the struct's `ma_used`,
/// read beside them, counts the keys at each step. A watched dict's own bit is checked on every
/// read of a change (`dict_changes::announce`).
#[cfg(Py_3_14)]
fn probe_dict_version() -> Result<bool, Interrupted> {
    let dict = new_dict()?;
    let first = new_text(c"first")?;
    let second = new_text(c"second")?;
    let pointer = dict.as_ptr();
    let read = |keys: ffi::Py_ssize_t| {
        // SAFETY: the probe's live exact dict, with the GIL held; `ma_used` is a public field.
        let (watchers, used) = unsafe {
            (
                version::dict_watchers(pointer),
                (*pointer.cast::<ffi::PyDictObject>()).ma_used,
            )
        };
        watchers == 0 && used == keys
    };
    let empty = read(0);
    set_item(&dict, c"a", &first)?;
    let added = read(1);
    set_item(&dict, c"a", &second)?;
    let modified = read(1);
    // SAFETY: see above. The dict is the probe's, and holds this key.
    if unsafe { ffi::PyDict_DelItemString(pointer, c"a".as_ptr()) } != 0 {
        return Err(Interrupted);
    }
    let deleted = read(0);
    Ok(empty && added && modified && deleted)
}

/// The dict watchers watching `dict`, one bit per watcher ID, on 3.14, which has no version tag.
#[cfg(Py_3_14)]
pub(super) fn dict_watchers(_layout: VerifiedLayout, dict: Borrowed<'_>) -> u8 {
    debug_assert!(dict.is_exact_dict());
    // SAFETY: a live exact dict, with the GIL held; the probe checked where the bits are.
    unsafe { version::dict_watchers(dict.as_ptr()) }
}

/// A dict's key table and entry count, fields of the public `PyDictObject`, on 3.14.
#[cfg(Py_3_14)]
pub(super) fn dict_shape(dict: Borrowed<'_>) -> (usize, ffi::Py_ssize_t) {
    debug_assert!(dict.is_exact_dict());
    let pointer = dict.as_ptr().cast::<ffi::PyDictObject>();
    // SAFETY: a live exact dict, with the GIL held; `ma_keys` and `ma_used` are public fields.
    unsafe { ((*pointer).ma_keys as usize, (*pointer).ma_used) }
}

/// Every change to a dict moves its version tag, and nothing else does.
#[cfg(not(Py_3_14))]
fn probe_dict_version() -> Result<bool, Interrupted> {
    let dict = new_dict()?;
    let first = new_text(c"first")?;
    let second = new_text(c"second")?;
    let read = || raw_tag(dict.as_ptr());
    let empty = read();
    set_item(&dict, c"a", &first)?;
    let added = read();
    let unchanged = read();
    set_item(&dict, c"a", &second)?;
    let modified = read();
    // SAFETY: see above. The dict is the probe's, and holds this key.
    if unsafe { ffi::PyDict_DelItemString(dict.as_ptr(), c"a".as_ptr()) } != 0 {
        return Err(Interrupted);
    }
    let deleted = read();
    // Nothing watches the probe's dict, so its watcher bits are clear, and every change moves the
    // counter above them.
    let tags = [empty, added, modified, deleted];
    let low_bits = (1u64 << version::DICT_VERSION_SHIFT) - 1;
    Ok(tags.iter().all(|tag| tag & low_bits == 0)
        && empty < added
        && added == unchanged
        && added < modified
        && modified < deleted)
}

/// An object member is an exact `member_descriptor` naming a real offset in the instance.
fn probe_member_slot() -> Result<bool, Interrupted> {
    let mut members = [
        ffi::PyMemberDef {
            name: c"_struct_probe_held".as_ptr(),
            type_code: ffi::Py_T_OBJECT_EX,
            offset: ffi::Py_ssize_t::try_from(size_of::<ffi::PyObject>())
                .map_err(|_| Interrupted)?,
            flags: 0,
            doc: std::ptr::null(),
        },
        ffi::PyMemberDef::default(),
    ];
    let size = size_of::<ffi::PyObject>().saturating_add(size_of::<*mut ffi::PyObject>());
    let class = probe_class(size, 0, &mut members)?;
    let instance = new_instance(&class)?;
    let held = new_text(c"held value")?;

    let view = instance.view()?;
    let absent = super::fields::stored_field(view, "_struct_probe_held", 1024);
    match absent {
        struct_capture_core::StoredField::Absent => {}
        // What a replaced `tp_getattro` on `object` looks like. That says nothing about a layout.
        struct_capture_core::StoredField::Blocked => return Err(Interrupted),
        _ => return Ok(false),
    }
    set_attribute(&instance, c"_struct_probe_held", &held)?;
    let stored = super::fields::stored_field(view, "_struct_probe_held", 1024);
    Ok(matches!(stored,
        struct_capture_core::StoredField::Value(found) if std::ptr::eq(found.as_ptr(), held.as_ptr())))
}

/// Whether CPython's own member table puts each of these fields where `CodeHeader` or the version
/// table's frame header does. The tables are static data in the type structs, so nothing a process patched into a type's
/// dictionary reaches them.
fn members_match(table: *const ffi::PyMemberDef, expected: &[(&CStr, usize)]) -> bool {
    expected.iter().all(|(name, offset)| {
        let mut entry = table;
        for _ in 0..MAX_MEMBERS {
            // SAFETY: a static member table ends in an entry with no name, and this stops there.
            let member = unsafe { &*entry };
            if member.name.is_null() {
                return false;
            }
            // SAFETY: a member's name is a static C string.
            if unsafe { CStr::from_ptr(member.name) } == *name {
                return usize::try_from(member.offset).is_ok_and(|found| found == *offset);
            }
            // SAFETY: this entry had a name, so it isn't the last.
            entry = unsafe { entry.add(1) };
        }
        false
    })
}

/// Longer than either table this reads, so a wrong type can't send the walk far.
const MAX_MEMBERS: usize = 32;

/// `code_memberlist` and `frame_memberlist` pin every field they name, and the sizes pin the rest.
/// `co_framesize` is `co_nlocalsplus + co_stacksize + FRAME_SPECIALS_SIZE`, and the frame type's size
/// is its header plus the interpreter frame up to `localsplus`, so both have to agree with where
/// the version table puts the slots.
fn type_tables_match() -> bool {
    // SAFETY: static type objects, and these fields are in the public struct.
    let (code_members, code_size, frame_members, frame_size) = unsafe {
        let code = &raw const ffi::PyCode_Type;
        let frame = &raw const ffi::PyFrame_Type;
        (
            (*code).tp_members,
            (*code).tp_basicsize,
            (*frame).tp_members,
            (*frame).tp_basicsize,
        )
    };
    !code_members.is_null()
        && !frame_members.is_null()
        && usize::try_from(code_size).is_ok_and(|size| size >= size_of::<CodeHeader>())
        && usize::try_from(frame_size).is_ok_and(|size| size == version::FRAME_OBJECT_SIZE)
        && members_match(
            code_members,
            &[
                (c"co_consts", offset_of!(CodeHeader, co_consts)),
                (c"co_names", offset_of!(CodeHeader, co_names)),
                (
                    c"co_exceptiontable",
                    offset_of!(CodeHeader, co_exceptiontable),
                ),
                (c"co_flags", offset_of!(CodeHeader, co_flags)),
                (c"co_argcount", offset_of!(CodeHeader, co_argcount)),
                (
                    c"co_posonlyargcount",
                    offset_of!(CodeHeader, co_posonlyargcount),
                ),
                (
                    c"co_kwonlyargcount",
                    offset_of!(CodeHeader, co_kwonlyargcount),
                ),
                (c"co_stacksize", offset_of!(CodeHeader, co_stacksize)),
                (c"co_firstlineno", offset_of!(CodeHeader, co_firstlineno)),
                (c"co_nlocals", offset_of!(CodeHeader, co_nlocals)),
                (c"co_filename", offset_of!(CodeHeader, co_filename)),
                (c"co_name", offset_of!(CodeHeader, co_name)),
                (c"co_qualname", offset_of!(CodeHeader, co_qualname)),
            ],
        )
        && members_match(
            frame_members,
            &[(c"f_trace_lines", version::F_TRACE_LINES_OFFSET)],
        )
}

/// Checks the fields no table names against the frame that is running now and its code, without
/// changing or building either: the slot counts agree with the slot kinds, and the frame's data
/// points back at the frame and its code. Nothing here knows which code that is, so it can't compare
/// a slot's value with one it put there. `tests/` read real slots on every path.
///
/// Only the tables give a final answer. A running frame can be something this can't judge, such as
/// a compiled extension's own frame or hand-built code, so a mismatch here gives no token and the
/// next call, from another frame, tries again.
fn probe_code_and_frame() -> Result<bool, Interrupted> {
    if !type_tables_match() {
        return Ok(false);
    }
    // SAFETY: the GIL is held, and this returns a borrowed frame that is running on this thread.
    let frame = unsafe { ffi::PyEval_GetFrame() };
    if frame.is_null() {
        return Err(Interrupted);
    }
    // SAFETY: a live frame, and this returns a new reference to its code.
    let code = Owned::new(unsafe { ffi::PyFrame_GetCode(frame) }.cast())?;
    let Some(view) = code_view(code.view()?) else {
        return Err(Interrupted);
    };
    // SAFETY: an exact code object, with the fields the tables above just confirmed around these.
    let header = unsafe { &*code.as_ptr().cast::<CodeHeader>() };
    let count = |test: fn(u8) -> bool| view.kinds.iter().filter(|kind| test(**kind)).count();
    let slots = view.kinds.len();
    let matches =
        |field: c_int, expected: usize| usize::try_from(field).is_ok_and(|n| n == expected);
    let stack = usize::try_from(header.co_stacksize).unwrap_or(usize::MAX);
    // These count as `get_localsplus_counts` does, where a slot with `CO_FAST_LOCAL` or `CO_FAST_CELL`
    // never counts as free.
    let counts_match = matches(header.co_nlocals, count(|kind| kind & CO_FAST_LOCAL != 0))
        && matches(header.co_ncellvars, count(|kind| kind & CO_FAST_CELL != 0))
        && matches(
            header.co_nfreevars,
            count(|kind| kind & (CO_FAST_LOCAL | CO_FAST_CELL) == 0 && kind & CO_FAST_FREE != 0),
        )
        && matches(
            header.co_framesize,
            slots
                .saturating_add(stack)
                .saturating_add(version::FRAME_SPECIALS),
        );
    // SAFETY: a live frame, and the table check pinned `f_frame`. A running frame's data is live.
    let frame_matches = unsafe {
        let data = version::interpreter_frame(frame);
        !data.is_null()
            && version::points_back(data, frame, code.as_ptr(), slots.saturating_add(stack))
    };
    if counts_match && frame_matches {
        Ok(true)
    } else {
        Err(Interrupted)
    }
}

/// The fields of a live code object. `None` unless it is exactly a code object whose names and
/// kinds have the shape CPython gives them.
pub(super) fn code_view<'py>(code: Borrowed<'py>) -> Option<CodeView<'py>> {
    if !code.is_exactly(&raw mut ffi::PyCode_Type) {
        return None;
    }
    // SAFETY: an exact code object, and the verified shape of `CodeHeader`. It owns these objects
    // for as long as it is live, and it is immutable.
    let (header, names, kinds, filename, name, qualname) = unsafe {
        let header = &*code.as_ptr().cast::<CodeHeader>();
        (
            header,
            Borrowed::new(header.co_localsplusnames)?,
            Borrowed::new(header.co_localspluskinds)?,
            Borrowed::new(header.co_filename)?,
            Borrowed::new(header.co_name)?,
            Borrowed::new(header.co_qualname)?,
        )
    };
    if !names.is_exact_tuple() || !kinds.is_exactly(&raw mut ffi::PyBytes_Type) {
        return None;
    }
    // SAFETY: an exact tuple and exact bytes, and the code object keeps them alive and unchanged.
    // `ob_sval` is the start of the bytes' storage, so its address covers all of `size`.
    let (name_count, kinds) = unsafe {
        let size = usize::try_from(ffi::PyBytes_Size(kinds.as_ptr())).ok()?;
        let data = (&raw const (*kinds.as_ptr().cast::<ffi::PyBytesObject>()).ob_sval).cast::<u8>();
        (
            usize::try_from(ffi::PyTuple_GET_SIZE(names.as_ptr())).ok()?,
            std::slice::from_raw_parts(data, size),
        )
    };
    let slots = usize::try_from(header.co_nlocalsplus).ok()?;
    if name_count != slots || kinds.len() != slots {
        return None;
    }
    Some(CodeView {
        names,
        kinds,
        filename,
        name,
        qualname,
        version: header.co_version,
        flags: header.co_flags,
        first_line: header.co_firstlineno,
        positional_count: header.co_argcount,
        positional_only_count: header.co_posonlyargcount,
        keyword_only_count: header.co_kwonlyargcount,
    })
}

/// A code object's constants: nested functions' code objects among them. `None` for anything
/// but an exact code object holding an exact tuple.
pub(super) fn code_consts<'py>(code: Borrowed<'py>) -> Option<Borrowed<'py>> {
    if !code.is_exactly(&raw mut ffi::PyCode_Type) {
        return None;
    }
    // SAFETY: an exact code object and the verified shape of `CodeHeader`. The code object owns
    // its constants for as long as it is live.
    let consts = unsafe { Borrowed::new((*code.as_ptr().cast::<CodeHeader>()).co_consts) }?;
    consts.is_exact_tuple().then_some(consts)
}

/// What an exact cell holds, or `None` for an empty cell or anything but an exact cell.
pub(super) fn cell_content<'py>(cell: Borrowed<'py>) -> Option<Borrowed<'py>> {
    if !cell.is_exactly(&raw mut ffi::PyCell_Type) {
        return None;
    }
    // SAFETY: an exact cell, from the public header. The cell owns its content.
    unsafe { Borrowed::new((*cell.as_ptr().cast::<ffi::PyCellObject>()).ob_ref) }
}

pub(super) struct CodeView<'py> {
    pub(super) names: Borrowed<'py>,
    pub(super) kinds: &'py [u8],
    pub(super) filename: Borrowed<'py>,
    pub(super) name: Borrowed<'py>,
    pub(super) qualname: Borrowed<'py>,
    pub(super) version: u32,
    pub(super) flags: c_int,
    pub(super) first_line: c_int,
    pub(super) positional_count: c_int,
    pub(super) positional_only_count: c_int,
    pub(super) keyword_only_count: c_int,
}

impl<'py> CodeView<'py> {
    /// The name in one slot.
    pub(super) fn slot_name(&self, slot: usize) -> Option<Borrowed<'py>> {
        let index = ffi::Py_ssize_t::try_from(slot).ok()?;
        if slot >= self.kinds.len() {
            return None;
        }
        // SAFETY: an exact tuple and an index in range, and the tuple owns its items.
        unsafe { Borrowed::new(ffi::PyTuple_GET_ITEM(self.names.as_ptr(), index)) }
    }

    /// The slot holding a name. CPython 3.12 and later can give one name two slots, a dead local or cell slot
    /// and the real free slot, when a comprehension reuses a name. `_PyFrame_GetLocals` visits every
    /// slot so the last wins, and this matches `f_locals` by looking from the end.
    pub(super) fn find_slot(&self, code: Borrowed<'_>, wanted: &str) -> Option<PreparedLocal> {
        self.kinds
            .iter()
            .enumerate()
            .rev()
            .find_map(|(slot, &kind)| {
                let name = self.slot_name(slot)?;
                (name.is_exact_str() && text::equals(name, wanted)).then_some(PreparedLocal {
                    code: code.as_ptr() as usize,
                    version: self.version,
                    slot,
                    kind,
                })
            })
    }
}

/// One slot a binding step resolved in a code object. Held by the plan, indexed by
/// `ObjectRoot::Binding`. It is only numbers. A read checks the frame runs this code by address and
/// by `co_version`, which CPython assigns from a global counter, because a freed code object's
/// address is often reused straight away.
#[derive(Clone, Copy, Debug)]
pub struct PreparedLocal {
    code: usize,
    version: u32,
    slot: usize,
    kind: u8,
}

pub(super) enum FrameSlot<'py> {
    Value(Borrowed<'py>),
    /// Not assigned here, deleted, or an empty cell.
    Empty,
    /// The binding belongs to other code, or the frame isn't in the shape it should be.
    Fault,
}

/// Reads one prepared slot the way `frame_get_var` does, with no search and no error path. The
/// frame has to run the code the binding was made for, which also means the slot is in range.
///
/// A cell slot holds the cell only once `MAKE_CELL` has run. In compiled code that is before
/// `PY_START` and any later event, so this assumes it has: an exact cell in a cell slot is
/// dereferenced. Hand-edited bytecode that resumes first could get the content of a parameter that
/// happens to hold a cell, which is a wrong value and nothing worse.
pub(super) fn frame_slot<'py>(
    frame: *mut ffi::PyFrameObject,
    binding: &PreparedLocal,
) -> FrameSlot<'py> {
    // SAFETY: a live frame object, with the verified frame shape. `f_frame` always points
    // at its interpreter frame, on the thread's stack, in a generator or in the frame object.
    let data = unsafe { version::interpreter_frame(frame) };
    if data.is_null() {
        return FrameSlot::Fault;
    }
    // SAFETY: as above. The frame owns its code. A cleared frame has `stacktop` 0 and its slots are
    // released, so nothing past that check is read for one.
    let raw = unsafe {
        let running_code = version::running_code(data);
        // The registry admits only verified equal slot layouts and retains the original.
        // This native read runs under the GIL without Python dispatch, including weak upgrade.
        let original = crate::rewrites::original(Python::assume_attached(), running_code as usize);
        let canonical = original.as_ref().map_or(running_code, |c| c.as_ptr());
        if canonical as usize != binding.code {
            return FrameSlot::Fault;
        }
        let header = &*running_code.cast::<CodeHeader>();
        if (*canonical.cast::<CodeHeader>()).co_version != binding.version
            || usize::try_from(header.co_nlocalsplus).map_or(true, |count| binding.slot >= count)
        {
            return FrameSlot::Fault;
        }
        if version::cleared(data) {
            return FrameSlot::Empty;
        }
        version::slot(data, binding.slot)
    };
    // SAFETY: the frame owns what its slots hold.
    let Some(value) = (unsafe { Borrowed::new(raw) }) else {
        return FrameSlot::Empty;
    };
    let is_cell = value.is_exactly(&raw mut ffi::PyCell_Type);
    if binding.kind & CO_FAST_FREE != 0 && !is_cell {
        return FrameSlot::Fault;
    }
    if is_cell && binding.kind & (CO_FAST_FREE | CO_FAST_CELL) != 0 {
        // SAFETY: an exact cell, from the public header. The cell owns its content.
        let content =
            unsafe { Borrowed::new((*value.as_ptr().cast::<ffi::PyCellObject>()).ob_ref) };
        return content.map_or(FrameSlot::Empty, FrameSlot::Value);
    }
    FrameSlot::Value(value)
}

/// A dict's version, which every change to it moves after its watchers ran (CPython sets it once
/// the change is applied). Only a comparison means anything. It leaves out the tag's watcher bits,
/// which `PyDict_Watch` and `PyDict_Unwatch` set and clear without changing the contents.
#[cfg(not(Py_3_14))]
pub(super) fn dict_version(_layout: VerifiedLayout, dict: Borrowed<'_>) -> u64 {
    debug_assert!(dict.is_exact_dict());
    version_of(dict.as_ptr())
}

#[cfg(not(Py_3_14))]
fn version_of(dict: *mut ffi::PyObject) -> u64 {
    raw_tag(dict) >> version::DICT_VERSION_SHIFT
}

#[cfg(not(Py_3_14))]
fn raw_tag(dict: *mut ffi::PyObject) -> u64 {
    // SAFETY: a live exact dict; the probe checked the tag moves with every change.
    unsafe { version::dict_tag(dict) }
}

/// How many table entries one `PyDict_Next` pass over `object` visits, deleted ones included:
/// one call skips every deleted slot before the next live entry, so the live count alone does not
/// bound the work. For `dict` and its subclasses, which keep `dict`'s object layout; `None` for
/// anything else.
pub fn dict_scan_entries(_layout: VerifiedLayout, object: Borrowed<'_>) -> Option<usize> {
    // SAFETY: a live object. `PyDict_Check` reads the type's flags; a dict subclass instance
    // starts with a `PyDictObject`, whose header layout is the one [`verified_layout`] checked.
    unsafe {
        if ffi::PyDict_Check(object.as_ptr()) == 0 {
            return None;
        }
        let dict = object.as_ptr().cast::<ffi::PyDictObject>();
        let live = usize::try_from((*dict).ma_used).ok()?;
        Some(live.max(dict_table_entries(dict)))
    }
}

/// `dk_nentries` of a live exact dict: the table entries a scan visits, deleted ones included.
pub(super) fn dict_table_entries(dict: *mut ffi::PyDictObject) -> usize {
    // SAFETY: a live dict always has a keys table, the shared empty table at the least. The
    // header layout is the one [`verified_layout`] checked.
    let entries = unsafe {
        let keys = (*dict).ma_keys.cast::<DictKeysHeader>();
        (*keys).dk_nentries
    };
    usize::try_from(entries).unwrap_or(usize::MAX)
}

pub(super) enum InstanceStorage<'py> {
    /// No instance dictionary exists, and none can hold a value now.
    Nothing,
    Values(InlineValues<'py>),
    Dict(Borrowed<'py>),
    /// The type doesn't store its dict anywhere this reader has verified.
    Unverified,
}

/// Where an instance keeps its attributes, read the way attribute lookup finds them. No
/// `__dict__` descriptor is consulted, so a getter named `__dict__` can't run, and no dict is
/// built.
pub(super) fn instance_storage(object: Borrowed<'_>) -> InstanceStorage<'_> {
    let ty = object.type_ptr();
    // SAFETY: a live type. These fields are in the public struct.
    let (flags, dict_offset) = unsafe { ((*ty).tp_flags, (*ty).tp_dictoffset) };
    if flags & ffi::Py_TPFLAGS_MANAGED_DICT != 0 {
        return managed_storage(object, ty);
    }
    match usize::try_from(dict_offset) {
        Ok(0) => InstanceStorage::Nothing,
        Ok(offset) => stored_dict_pointer(object, ty, offset),
        // A negative offset counts back from the end of a variable-size object.
        Err(_) => InstanceStorage::Unverified,
    }
}

fn stored_dict_pointer<'py>(
    object: Borrowed<'py>,
    ty: *mut ffi::PyTypeObject,
    offset: usize,
) -> InstanceStorage<'py> {
    // SAFETY: a live type.
    let basic_size = usize::try_from(unsafe { (*ty).tp_basicsize }).unwrap_or(0);
    let Some(end) = offset.checked_add(size_of::<*mut ffi::PyObject>()) else {
        return InstanceStorage::Unverified;
    };
    if end > basic_size {
        return InstanceStorage::Unverified;
    }
    // SAFETY: `tp_dictoffset` is a positive offset to the instance's dict pointer, public API,
    // and it was just checked to lie inside the instance. The instance owns the dict.
    let dict = unsafe {
        let slot = object
            .as_ptr()
            .cast::<u8>()
            .add(offset)
            .cast::<*mut ffi::PyObject>();
        Borrowed::new(*slot)
    };
    dict.map_or(InstanceStorage::Nothing, InstanceStorage::Dict)
}

fn managed_storage<'py>(object: Borrowed<'py>, ty: *mut ffi::PyTypeObject) -> InstanceStorage<'py> {
    // A managed dict needs a heap type, whose `ht_cached_keys` names the values.
    if !types::is_heap_type(ty) {
        return InstanceStorage::Unverified;
    }
    // SAFETY: a live instance of a type with `Py_TPFLAGS_MANAGED_DICT`.
    let (values, capacity) = match unsafe { version::managed(object.as_ptr(), ty) } {
        Some(version::Managed::Dict(dict)) => {
            // SAFETY: the dict pointer or null. The instance owns the dict.
            let dict = unsafe { Borrowed::new(dict) };
            return dict.map_or(InstanceStorage::Nothing, InstanceStorage::Dict);
        }
        Some(version::Managed::Values { values, capacity }) => (values, capacity),
        None => return InstanceStorage::Unverified,
    };
    // SAFETY: a heap type is a `PyHeapTypeObject`, from the public header.
    let keys = unsafe { (*ty.cast::<ffi::PyHeapTypeObject>()).ht_cached_keys };
    let Some(entries) = shared_key_entries(keys.cast()) else {
        return InstanceStorage::Unverified;
    };
    // Assigning `__class__` materializes the dict first, so inline values were always laid out by
    // this type's keys.
    InstanceStorage::Values(InlineValues {
        entries,
        values,
        capacity,
    })
}

fn shared_key_entries<'py>(keys: *const DictKeysHeader) -> Option<&'py [UnicodeEntry]> {
    if keys.is_null() {
        return None;
    }
    // SAFETY: a type keeps its shared keys while it lives, and an instance keeps its type. The
    // entries follow the header and `2^dk_log2_index_bytes` bytes of indices,
    // `_DK_ENTRIES`, and exactly `dk_nentries` of them are initialized.
    unsafe {
        let header = &*keys;
        if header.dk_kind != DICT_KEYS_SPLIT || header.dk_log2_index_bytes > MAX_LOG2_INDEX_BYTES {
            return None;
        }
        let count = usize::try_from(header.dk_nentries).ok()?;
        let index_bytes = 1usize.checked_shl(u32::from(header.dk_log2_index_bytes))?;
        let first = keys
            .add(1)
            .cast::<u8>()
            .add(index_bytes)
            .cast::<UnicodeEntry>();
        Some(std::slice::from_raw_parts(first, count))
    }
}

/// Where an instance keeps its attributes right now, for tests that prove a read changed nothing.
#[cfg(feature = "adapter-test-surface")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StorageKind {
    Nothing,
    Values,
    Dict,
    Unverified,
}

#[cfg(feature = "adapter-test-surface")]
pub fn storage_kind(_layout: VerifiedLayout, object: Borrowed<'_>) -> StorageKind {
    match instance_storage(object) {
        InstanceStorage::Nothing => StorageKind::Nothing,
        InstanceStorage::Values(_) => StorageKind::Values,
        InstanceStorage::Dict(_) => StorageKind::Dict,
        InstanceStorage::Unverified => StorageKind::Unverified,
    }
}

pub(super) struct InlineValues<'py> {
    entries: &'py [UnicodeEntry],
    values: *mut *mut ffi::PyObject,
    /// How many values the array holds. A shared key at or past it isn't stored in this instance.
    capacity: usize,
}

pub(super) enum SharedLookup<'py> {
    Found(Borrowed<'py>),
    NotStored,
    OverLimit,
    Unverified,
}

impl<'py> InlineValues<'py> {
    /// Value `i` belongs to key `i`, and every shared key is an exact `str`, which is checked
    /// anyway.
    pub(super) fn lookup(&self, name: &str, max_entries: usize) -> SharedLookup<'py> {
        if self.entries.len() > max_entries {
            return SharedLookup::OverLimit;
        }
        for (index, entry) in self.entries.iter().enumerate() {
            // SAFETY: the shared keys hold their key strings.
            let Some(key) = (unsafe { Borrowed::new(entry.me_key) }) else {
                return SharedLookup::Unverified;
            };
            if !key.is_exact_str() {
                return SharedLookup::Unverified;
            }
            if text::equals(key, name) {
                if index >= self.capacity {
                    return SharedLookup::NotStored;
                }
                // SAFETY: `index` is below the array's capacity, from the version table. The
                // instance owns the value, and a null slot means it was never set or deleted.
                let value = unsafe { Borrowed::new(self.values.add(index).read()) };
                return value.map_or(SharedLookup::NotStored, SharedLookup::Found);
            }
        }
        SharedLookup::NotStored
    }
}
