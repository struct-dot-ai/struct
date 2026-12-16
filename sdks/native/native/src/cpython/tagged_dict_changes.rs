//! When a dictionary change no key covers has landed, on CPython 3.12 and 3.13: once the
//! dictionary's version tag has moved past the value its watcher callback saw. CPython sets a new
//! tag only after it applies the change, so the tag read in the callback is the one before it.

use std::ffi::c_int;

use super::layout::{self, VerifiedLayout};
use super::object::Borrowed;

/// The dictionary's version when the change was announced.
pub(super) type Mark = u64;

/// The mark for a change to `dict` being announced, read in its watcher callback. The watcher
/// IDs only matter on 3.14.
pub(super) fn announce(
    layout: VerifiedLayout,
    dict: Borrowed<'_>,
    _discovery: Option<c_int>,
    _policy: Option<c_int>,
) -> Mark {
    layout::dict_version(layout, dict)
}

/// Whether the change behind `mark` has been applied to `dict`. `_polls` only matters on 3.14.
pub(super) fn landed(layout: VerifiedLayout, dict: Borrowed<'_>, mark: Mark, _polls: u8) -> bool {
    layout::dict_version(layout, dict) != mark
}
