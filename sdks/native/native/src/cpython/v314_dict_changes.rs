//! When a dictionary change no key covers has landed, on CPython 3.14, which removed the version
//! tag earlier versions read.
//!
//! CPython calls a dictionary's watchers in order of their IDs, lowest first, and applies the
//! change as soon as the last one returns, with no Python code and no release of the GIL in between
//! (`_PyDict_SendEvent` and every notifying path in `Objects/dictobject.c`). IDs 0 and 1 are
//! CPython's optimizer watchers, which run first and run no Python. So when no other program's
//! watcher has a higher ID than discovery's on that dictionary, the change has been applied by the
//! time anything else can run, `changes()` included: it is [`Mark::Applied`]. The bits read here
//! show which watchers are still to run only when no other program's watcher ran first: CPython
//! fixes the set before calling any (`_PyDict_NotifyEvent` copies the bits), so an earlier
//! callback that unwatches a later watcher clears its bit while it still runs. So every ID between
//! CPython's and discovery's must be Struct's own.
//!
//! Otherwise another program's callback runs before the write and could let `changes()` run first.
//! Such a change is [`Mark::Unproven`]: it counts once the dictionary's key table or entry count
//! has moved, which a clear, a clone, an addition and a deletion all do. A new value under an existing
//! key moves neither; it is looked at on every call once it has been pending `MAX_PENDING` calls, as
//! any change stuck pending is, and it counts after twice that many, since nothing will show it.

use std::ffi::c_int;

use pyo3::ffi;

use super::layout::{self, VerifiedLayout};
use super::object::Borrowed;
use super::watch::MAX_PENDING;

/// The first dict watcher ID `PyDict_AddWatcher` hands out; 0 and 1 are CPython's own.
const FIRST_FREE: c_int = 2;

/// After how many calls pending an unproven change that no shape shows counts as applied.
const GIVE_UP: u8 = MAX_PENDING.saturating_mul(2);

/// What the dict watcher saw of a change it announced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mark {
    /// No other program's watcher can run around discovery's, so the change lands before a poll.
    Applied,
    /// Another program's watcher may run before or after discovery's. The dictionary's key table
    /// and entry count before the change.
    Unproven { keys: usize, used: ffi::Py_ssize_t },
}

/// The mark for a change to `dict` being announced, read in discovery's watcher callback.
/// `discovery` is that watcher's ID and `policy` the policy plan's dict watcher's, the only
/// watchers besides discovery's that are Struct's own.
pub(super) fn announce(
    layout: VerifiedLayout,
    dict: Borrowed<'_>,
    discovery: Option<c_int>,
    policy: Option<c_int>,
) -> Mark {
    let bit = |id: Option<c_int>| {
        id.and_then(|id| u32::try_from(id).ok())
            .and_then(|id| 1_u8.checked_shl(id))
            .unwrap_or(0)
    };
    let own = bit(discovery);
    let watchers = layout::dict_watchers(layout, dict);
    // Discovery watches every dictionary that reaches this callback, so a read without its bit is
    // not a read of the watcher bits: nothing is proven.
    let later = watchers & !(own | own.wrapping_sub(1)) & !bit(policy);
    let first = discovery.is_some_and(|id| (FIRST_FREE..id).all(|other| Some(other) == policy));
    if first && own != 0 && watchers & own != 0 && later == 0 {
        return Mark::Applied;
    }
    let (keys, used) = layout::dict_shape(dict);
    Mark::Unproven { keys, used }
}

/// Whether the change behind `mark` has been applied to `dict`, after `polls` calls pending.
pub(super) fn landed(_layout: VerifiedLayout, dict: Borrowed<'_>, mark: Mark, polls: u8) -> bool {
    match mark {
        Mark::Applied => true,
        Mark::Unproven { keys, used } => {
            polls >= GIVE_UP || layout::dict_shape(dict) != (keys, used)
        }
    }
}
