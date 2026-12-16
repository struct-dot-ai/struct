//! Exact-dictionary scans. `PyDict_Next` walks the entry table in order, and never hashes or
//! compares a key, so a custom key's `__eq__` and `__hash__` can't run.

use pyo3::ffi;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use struct_capture_core::{DictCursor, DictEntry, KeyClass, StringRead};

use super::layout;
use super::object::Borrowed;
use super::text;

/// How many table entries a scan of this dictionary visits. A dictionary keeps a slot for every
/// deleted key until it next resizes, and one `PyDict_Next` call walks over all of them, so its
/// live count doesn't bound the work. The core refuses a dictionary whose length is over the
/// limit before it scans.
pub(super) fn scan_length(dict: Borrowed<'_>) -> usize {
    debug_assert!(dict.is_exact_dict());
    let dict = dict.as_ptr().cast::<ffi::PyDictObject>();
    // SAFETY: an exact, live dict, whose object layout is in CPython's public headers.
    let live = unsafe { (*dict).ma_used };
    usize::try_from(live)
        .unwrap_or(usize::MAX)
        .max(layout::dict_table_entries(dict))
}

pub(super) fn next<'py>(
    dict: Borrowed<'py>,
    cursor: &mut DictCursor,
) -> Result<Option<DictEntry<Borrowed<'py>>>, ()> {
    debug_assert!(dict.is_exact_dict());
    let mut position = ffi::Py_ssize_t::try_from(cursor.0).map_err(|_| ())?;
    let mut key = std::ptr::null_mut();
    let mut value = std::ptr::null_mut();
    // SAFETY: an exact, live dict that can't change during the callback, and a position this
    // function produced. The returned references are borrowed from the dict.
    let more = unsafe {
        ffi::PyDict_Next(
            dict.as_ptr(),
            &raw mut position,
            &raw mut key,
            &raw mut value,
        )
    };
    cursor.0 = usize::try_from(position).map_err(|_| ())?;
    if more == 0 {
        return Ok(None);
    }
    // SAFETY: the dict owns both for as long as it is live.
    let (key, value) = unsafe { (Borrowed::new(key), Borrowed::new(value)) };
    match (key, value) {
        (Some(key), Some(value)) => Ok(Some(DictEntry {
            key,
            key_class: key_class(key),
            value,
        })),
        _ => Err(()),
    }
}

/// Only builtins whose comparison with a `str` is decided without calling anything count as
/// unable to equal one. A `tuple` compares with a `str` before looking at its items.
pub fn key_class(key: Borrowed<'_>) -> KeyClass {
    if key.is_exact_str() {
        return KeyClass::ExactStr;
    }
    // SAFETY: comparing the address of CPython's singleton.
    let is_none = std::ptr::eq(key.as_ptr(), unsafe { ffi::Py_None() });
    let cannot_equal_str = is_none
        || key.is_exactly(&raw mut ffi::PyBool_Type)
        || key.is_exactly(&raw mut ffi::PyLong_Type)
        || key.is_exactly(&raw mut ffi::PyFloat_Type)
        || key.is_exactly(&raw mut ffi::PyBytes_Type)
        || key.is_exact_tuple();
    if cannot_equal_str {
        KeyClass::CannotEqualStr
    } else {
        KeyClass::Custom
    }
}

pub(super) enum Scan<'py> {
    /// An exact match. `custom_key` says the table holds a custom key too, which a hash lookup
    /// could have matched instead.
    Found {
        value: Borrowed<'py>,
        custom_key: bool,
    },
    NotFound,
    /// No exact match, and a custom key a hash lookup could have matched.
    CustomKey,
    /// The scan would pass the budget.
    OverBudget,
    Fault,
}

/// Looks for an exact-string key in an exact dict, charging every table entry to `budget`. The
/// whole table is checked, so a custom key anywhere in it is reported.
pub(super) fn scan<'py>(dict: Borrowed<'py>, name: &str, budget: &mut usize) -> Scan<'py> {
    let Some(left) = budget.checked_sub(scan_length(dict)) else {
        return Scan::OverBudget;
    };
    *budget = left;
    let mut cursor = DictCursor::default();
    let mut found = None;
    let mut custom = false;
    loop {
        match next(dict, &mut cursor) {
            Ok(Some(entry)) => match entry.key_class {
                KeyClass::ExactStr => {
                    if text::equals(entry.key, name) {
                        found = Some(entry.value);
                    }
                }
                KeyClass::CannotEqualStr => {}
                KeyClass::Custom => custom = true,
            },
            Ok(None) => break,
            Err(()) => return Scan::Fault,
        }
    }
    match found {
        Some(value) => Scan::Found {
            value,
            custom_key: custom,
        },
        None if custom => Scan::CustomKey,
        None => Scan::NotFound,
    }
}

/// What one pass over a dictionary found for several names.
pub(super) struct Found<'py> {
    /// One entry per name asked for, in that order.
    pub(super) values: Vec<Option<Borrowed<'py>>>,
    /// The table holds a key that isn't an exact `str` and could equal one, so a name with no
    /// exact match could still be in it.
    pub(super) custom_key: bool,
}

pub(super) enum ScanStop {
    OverBudget,
    Fault,
}

/// A multiply-and-rotate hasher, eight bytes a step (the scheme of rustc's `FxHasher`), for the
/// names a scan wants, which may be thousands for one module. Only those names are inserted, and
/// every hit is confirmed by comparing bytes, so a customer key can't flood the map: SipHash's
/// resistance buys nothing here.
#[derive(Default)]
struct NameHasher(u64);

impl NameHasher {
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

impl Hasher for NameHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for word in words {
            self.add(u64::from_le_bytes(*word));
        }
        if !rest.is_empty() {
            // The last few bytes as one word. The map hashes a key's length before its bytes, so
            // keys differing only in trailing zero bytes still hash apart.
            self.add(
                rest.iter()
                    .rev()
                    .fold(0, |word, &byte| word.wrapping_shl(8) | u64::from(byte)),
            );
        }
    }
}

/// [`scan`] for several names in one pass over the table, charged once to `budget`. Each exact `str`
/// key is looked up in a Rust map: an ASCII key in place, and only when its length matches a
/// name's; any other copied up to the longest name wanted. So a pass costs at most one lookup per
/// entry, however many names it wants, and none for an ASCII key of a length no name has. `names`
/// must be distinct.
pub(super) fn scan_names<'py>(
    dict: Borrowed<'py>,
    names: &[&str],
    budget: &mut usize,
) -> Result<Found<'py>, ScanStop> {
    let left = budget
        .checked_sub(scan_length(dict))
        .ok_or(ScanStop::OverBudget)?;
    *budget = left;
    let wanted: HashMap<&[u8], usize, BuildHasherDefault<NameHasher>> = names
        .iter()
        .enumerate()
        .map(|(index, name)| (name.as_bytes(), index))
        .collect();
    let longest = names.iter().map(|name| name.len()).max().unwrap_or(0);
    // The byte lengths some wanted name has: a key of any other length can't equal one.
    let mut lengths = vec![false; longest.saturating_add(1)];
    for name in names {
        if let Some(slot) = lengths.get_mut(name.len()) {
            *slot = true;
        }
    }
    let mut found = Found {
        values: vec![None; names.len()],
        custom_key: false,
    };
    let mut scratch = String::new();
    let mut cursor = DictCursor::default();
    while let Some(entry) = next(dict, &mut cursor).map_err(|()| ScanStop::Fault)? {
        match entry.key_class {
            KeyClass::ExactStr => {
                let index = match text::ascii(entry.key) {
                    // ASCII: its characters are its UTF-8 bytes, read in place.
                    Some(bytes) => {
                        if !lengths.get(bytes.len()).copied().unwrap_or(false) {
                            continue;
                        }
                        wanted.get(bytes).copied()
                    }
                    None => match text::read_str(entry.key, longest, &mut scratch) {
                        StringRead::Utf8(key) => wanted.get(key.as_bytes()).copied(),
                        StringRead::TooLong(_) | StringRead::NotUtf8 => None,
                    },
                };
                if let Some(slot) = index.and_then(|i| found.values.get_mut(i)) {
                    *slot = Some(entry.value);
                }
            }
            KeyClass::CannotEqualStr => {}
            KeyClass::Custom => found.custom_key = true,
        }
    }
    Ok(found)
}
