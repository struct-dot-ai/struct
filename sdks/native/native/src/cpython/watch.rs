//! Notifications that something a target's lookup read has changed, so the SDK's once-a-second
//! pass looks again only at the targets a change can reach, as soon as it happens.
//!
//! CPython 3.12 calls three watchers, each a C callback registered once for the interpreter:
//!
//! - a dict watcher, on `sys.modules` and on every module and class dictionary a lookup scanned:
//!   a name bound, rebound or deleted, as by a patch, an assignment to a class or a reload. Only a
//!   key some target looked up in that dictionary counts, so a counter or cache held in a global
//!   costs nothing; an event with no key, a key that isn't an ASCII `str`, and any write beside a
//!   target whose refusal can depend on more than one name count for every name;
//! - a type watcher, on every class whose MRO a lookup read: `__bases__` assignment. CPython also
//!   calls it for every attribute set on the class, which counts only if the MRO tuple changed;
//!   and it calls it once and then not again until the type has a version tag, so each look
//!   watches the type again, which assigns one;
//! - a function watcher, on `__code__` assignment to a function a lookup found. It is called for
//!   every function created or destroyed in the process; anything but `__code__` returns at once.
//!
//! A callback runs inside the mutation, before CPython applies it, with the GIL held. It runs no
//! Python and allocates nothing: every vector it pushes to has its capacity reserved when targets
//! are recorded, for as many entries as can be pushed before the next [`changes`]. It takes
//! [`STATE`]'s lock with `try_lock`: when that fails, which only a callback reentering this
//! module's own work could cause, it counts a loss, and every owner owes every target a look.
//! It records what the change will write (the new value, or the new code), so [`changes`] keeps a
//! notification pending until the change is visible, however many times it is asked meanwhile.
//!
//! The state is one per process. Finalizing the interpreter and initializing it again in the same
//! process (an embedding host calling `Py_FinalizeEx` then `Py_Initialize`) is not supported: the
//! watcher IDs and held references would belong to the old interpreter.
//!
//! Each watched object is held by a strong reference until no owner records it, so its address
//! can't be reused while it is in the table. An owner is one `Discovery`; it records what each of
//! its targets read and is told which targets to look at again. When CPython has no watcher slot
//! left (eight of each kind per interpreter), nothing is watched and every call to [`changes`]
//! says that changes may have been missed.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::c_int;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError, TryLockError};

use pyo3::ffi;
use pyo3::prelude::*;

use super::dict;
use super::dict_changes::{self, Mark};
use super::layout::VerifiedLayout;
use super::object::Borrowed;
use super::targets::{Dependencies, Watched};
use super::version;

type DictCallback = unsafe extern "C" fn(
    c_int,
    *mut ffi::PyObject,
    *mut ffi::PyObject,
    *mut ffi::PyObject,
) -> c_int;
type TypeCallback = unsafe extern "C" fn(*mut ffi::PyTypeObject) -> c_int;
type FunctionCallback =
    unsafe extern "C" fn(c_int, *mut ffi::PyObject, *mut ffi::PyObject) -> c_int;

// Public CPython 3.12 functions PyO3 doesn't declare.
extern "C" {
    fn PyDict_AddWatcher(callback: DictCallback) -> c_int;
    fn PyDict_Unwatch(watcher_id: c_int, dict: *mut ffi::PyObject) -> c_int;
    fn PyType_AddWatcher(callback: TypeCallback) -> c_int;
    fn PyType_Watch(watcher_id: c_int, ty: *mut ffi::PyObject) -> c_int;
    fn PyType_Unwatch(watcher_id: c_int, ty: *mut ffi::PyObject) -> c_int;
    fn PyFunction_AddWatcher(callback: FunctionCallback) -> c_int;
}

/// `PyFunction_EVENT_MODIFY_CODE` in `Include/cpython/funcobject.h`.
const MODIFY_CODE: c_int = 2;

/// Maps keyed by an object's address, which a callback looks up inside a host's mutation, so
/// hashing it must cost next to nothing. Addresses are distinct while the table holds the objects.
type ByAddress<V> = HashMap<usize, V, BuildHasherDefault<AddressHasher>>;

#[derive(Default)]
struct AddressHasher(u64);

impl Hasher for AddressHasher {
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = (self.0.rotate_left(8) ^ u64::from(*byte)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }

    fn write_usize(&mut self, address: usize) {
        // Fibonacci hashing; folding the high half in spreads aligned addresses' zero low bits.
        let mixed = (address as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.0 ^= mixed ^ (mixed >> 32);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

/// One target's name: its module and symbol.
pub type Name = (String, String);

/// A target's identity within one owner. 64 bits, so it can't wrap within a process's life.
type TargetId = u64;

struct Object {
    object: Py<PyAny>,
    /// `None` for a module, which is only kept alive so its address names it.
    watched: Option<Watched>,
    /// Owners recording it.
    owners: u32,
    /// A class whose type watcher fired for an attribute set, which spends it until the class
    /// has a version tag again. [`changes`] watches it again and compares each owner's MRO, so a
    /// later `__bases__` assignment can't go unannounced.
    stale: bool,
}

/// One key some target looked up in a dictionary.
#[derive(Default)]
struct Key {
    /// The key's UTF-8 bytes, empty while the slot is free.
    name: Vec<u8>,
    targets: HashSet<TargetId>,
    /// Written since the last [`changes`] that saw the write applied.
    hit: bool,
    /// What the last write puts under the key: the new value's address, or 0 for a deletion.
    /// The dict watcher runs before the write, so [`changes`] keeps the hit until the dictionary
    /// holds this.
    expect: Option<usize>,
    /// Calls this write has been pending. A write that never lands (it failed after the watchers
    /// ran) or whose watcher callbacks are still running stays pending; after `MAX_PENDING`
    /// calls its targets are also looked at on every call, so nothing is lost either way.
    pending: u8,
}

/// Entries and slots one visibility check may scan, as one discovery pass may
/// (`discovery_state.rs:DEFAULT_BUDGET`). A dictionary larger than this is not scanned: its
/// pending writes stay pending, and after `MAX_PENDING` calls their targets are looked at on
/// every call, which the bounded discovery look handles.
const SCAN_BUDGET: usize = 100_000;

/// After how many [`changes`] calls a pending change's targets are looked at on every call too.
/// A change is never dropped for being pending: only observing it clears it.
pub(super) const MAX_PENDING: u8 = 8;

/// The targets that read one object, and what about it they read.
#[derive(Default)]
struct Users {
    targets: HashSet<TargetId>,
    logged: bool,
    /// Every target here needs a look: a class's MRO or a function's code changed, or a dictionary
    /// changed by an event with no key (cleared, cloned) or a key that isn't an ASCII `str`.
    whole: bool,
    /// Targets a write to any key concerns (see `Dependencies::every_key`).
    every: HashSet<TargetId>,
    /// For a dictionary, each key a target looked up, as UTF-8 bytes, to an index in `keys`.
    names: HashMap<Vec<u8>, usize, BuildHasherDefault<AddressHasher>>,
    /// The longest name ever looked up here. A written key longer than this can't be one of
    /// `names`, which the callback tells with one length compare, before hashing a byte.
    longest_name: usize,
    keys: Vec<Key>,
    /// Slots of `keys` no target looks up any more, reused before `keys` grows, so the slots
    /// follow the names targets look up now, not every name ever looked up. The capacity is
    /// kept at least `keys.len()`, so freeing a slot never allocates: forgetting runs in paced
    /// batches with the GIL held, and growing this list there was an allocation of 1 KiB or
    /// more, which can first make the allocator merge every small block the batches before it
    /// freed (a 64-target batch took 0.3-0.4 ms instead of 0.08 ms on Linux).
    free: Vec<usize>,
    /// Indexes of `keys` hit since the last [`changes`]. Each key is pushed once until then, and
    /// the capacity is kept at least `keys.len()`, so a callback's push never allocates.
    hits: Vec<usize>,
    /// For a class, the MRO tuple this owner's last look read, held until its next record so no
    /// later tuple can take its address. Kept per owner: one owner's look must not hide a change
    /// from another. CPython calls a type watcher for any attribute set on the class too, which
    /// the dict watcher sees by key; only a new MRO is the type watcher's to report.
    mro: Option<Py<PyAny>>,
    /// For a function, the code object a `__code__` assignment is putting on it, or 0.
    code: usize,
    /// Calls that assignment has been pending (see `Key::pending`).
    code_pending: u8,
    /// For a dictionary, what its watcher callback saw of the last change no key covers: an
    /// event with no key (cleared, cloned), a key that isn't an ASCII `str`, or a key no target
    /// looked up while some target reads every key. The change is visible once
    /// [`dict_changes::landed`] says it was applied.
    mark: Option<Mark>,
    /// Calls that change has been pending (see `Key::pending`).
    mark_pending: u8,
}

struct Recorded {
    name: Name,
    module: usize,
    objects: Vec<usize>,
    /// The dictionary and key index of each name this target looked up.
    reads: Vec<(usize, usize)>,
    /// The dictionaries this target reads every key of.
    every: Vec<usize>,
    /// Looked at again on any change to `sys.modules` (see `Dependencies::registry`).
    registry: bool,
}

#[derive(Default)]
struct Owner {
    ids: HashMap<Name, TargetId>,
    targets: HashMap<TargetId, Box<Recorded>>,
    next: TargetId,
    /// Boxed, as `targets` is: growing a table moves each entry, and a pointer moves in a
    /// fraction of the time a whole entry does, so a growth late in a large install stays short.
    users: ByAddress<Box<Users>>,
    /// Objects changed since the last [`changes`]. Each is pushed once until then, and the
    /// capacity is kept at least `users.len()`, so a callback's push never allocates.
    log: Vec<usize>,
    modules_moved: bool,
    lost: bool,
    losses_seen: u64,
    /// What the registry's watcher callback saw of its last write: the write is visible once
    /// it has landed (see [`Users::mark`]).
    modules_mark: Option<Mark>,
    modules_polls: u8,
    /// Whether the last [`changes`] call found a change still not visible after `MAX_PENDING`
    /// calls: its targets are looked at on every call until it is, and watching is reported as
    /// incomplete meanwhile.
    stuck: bool,
    /// Consecutive [`changes`] calls that said a change may have been missed.
    lost_streak: u32,
    /// Changes still pending on an object or key no target reads any more (dropped by a pass
    /// that ran while the change was in flight). Kept, with the object, until the change is
    /// observed, then reported for whatever targets read it by then.
    orphans: Vec<Orphan>,
    /// Pending changes dropped because `MAX_ORPHANS` were already held.
    orphans_dropped: u64,
}

/// A change still pending when the last target reading it went away.
struct Orphan {
    address: usize,
    /// Keeps the address naming this object.
    object: Py<PyAny>,
    /// Keyed writes: the key and the value being written (0: deleted).
    keys: Vec<(Vec<u8>, usize)>,
    /// A change no key covers: what its watcher callback saw (see [`Users::mark`]).
    mark: Option<Mark>,
    /// A `__code__` assignment: the code being set.
    code: usize,
    polls: u8,
}

/// Once this many orphans are held, a new pending change is dropped, every target is owed a look,
/// and the drop is counted (`TargetWatch.stats`).
const MAX_ORPHANS: usize = 1024;
/// `MAX_ORPHANS`, which the adapter test surface can lower to reach the cap.
static ORPHAN_CAP: AtomicUsize = AtomicUsize::new(MAX_ORPHANS);
/// How many written keys the dict callback looked up in a name map, for the adapter test surface.
#[cfg(feature = "adapter-test-surface")]
static NAME_LOOKUPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// How many times freeing a key slot grew the free list, for the adapter test surface.
#[cfg(feature = "adapter-test-surface")]
static FREE_LIST_GROWTHS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Default)]
struct State {
    dict: Option<c_int>,
    ty: Option<c_int>,
    function: Option<c_int>,
    registry: Option<Py<PyAny>>,
    registry_address: usize,
    objects: ByAddress<Object>,
    owners: HashMap<u64, Owner>,
    next_owner: u64,
    /// Classes marked `stale`. Each is pushed once until [`changes`] takes it, and the capacity
    /// is kept at least `objects.len()`, so a callback's push never allocates.
    stale_types: Vec<usize>,
    /// Whether registration was tried, so a report can tell "not yet" from "no slot".
    attempted: bool,
    /// Proof the adapter's layout check passed, for reading a dict's version tag.
    layout: Option<VerifiedLayout>,
}

impl State {
    fn ids(&self) -> Option<(c_int, c_int, c_int)> {
        Some((self.dict?, self.ty?, self.function?))
    }
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));
/// Callbacks that couldn't record what changed.
static LOSSES: AtomicU64 = AtomicU64::new(0);
/// Callbacks CPython made into this module, for any watched object.
static NOTES: AtomicU64 = AtomicU64::new(0);

fn lock() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A new owner.
pub fn open() -> u64 {
    let mut state = lock();
    let id = state.next_owner;
    state.next_owner = id.wrapping_add(1);
    let owner = Owner {
        losses_seen: LOSSES.load(Ordering::Acquire),
        ..Owner::default()
    };
    state.owners.insert(id, owner);
    id
}

/// Whether `owner` is open: opened and not yet closed.
pub fn is_open(owner: u64) -> bool {
    lock().owners.contains_key(&owner)
}

/// Forgets an owner and everything it recorded. The GIL is held.
pub fn close(owner: u64) {
    let dropped = {
        let mut state = lock();
        let State {
            owners,
            objects,
            dict,
            ty,
            ..
        } = &mut *state;
        let mut dropped = Vec::new();
        if let Some(owner) = owners.remove(&owner) {
            dropped.extend(owner.orphans.into_iter().map(|orphan| orphan.object));
            for (address, users) in owner.users {
                if let Some(mro) = users.mro {
                    dropped.push(mro);
                }
                release_object(objects, address, (*dict, *ty), &mut dropped);
            }
        }
        dropped
    };
    // Outside the lock: a destructor can run Python, and a callback it triggers takes the lock.
    drop(dropped);
}

/// Room for `targets` targets in this owner's tables, and for the objects they read (about two
/// a target: the function and its namespace, measured on Saleor's layout), so recording doesn't
/// grow them late in a large install, when one growth moves thousands of entries in one stretch.
/// Reserved while the tables are small, this costs little; tables already that large are left.
pub fn reserve(owner: u64, targets: usize) {
    let mut state = lock();
    let objects = targets.saturating_mul(2);
    let room = state.objects.len();
    state.objects.reserve(objects.saturating_sub(room));
    let Some(owner) = state.owners.get_mut(&owner) else {
        return;
    };
    owner.ids.reserve(targets.saturating_sub(owner.ids.len()));
    owner
        .targets
        .reserve(targets.saturating_sub(owner.targets.len()));
    owner
        .users
        .reserve(objects.saturating_sub(owner.users.len()));
}

/// The selected code of each named target, from the functions the watch holds for it: for each,
/// the first recorded function whose code is still exactly what was selected (`expected`), or
/// `None`. No name is looked up: the watch reports any write to what a target read, so the
/// functions it holds are what the last look found, and the commit's check looks every target up
/// again anyway.
pub fn selected_codes(
    py: Python<'_>,
    owner: u64,
    targets: &[(&Name, (usize, u32))],
) -> Vec<Option<Py<PyAny>>> {
    // The functions, taken under the lock; their code read once it is released, since dropping
    // a reference can run Python, and a callback it triggers takes the lock.
    let (layout, functions) = {
        let state = lock();
        let (Some(layout), Some(owner)) = (state.layout, state.owners.get(&owner)) else {
            return targets.iter().map(|_| None).collect();
        };
        let functions: Vec<Vec<Py<PyAny>>> = targets
            .iter()
            .map(|(name, _)| {
                let Some(recorded) = owner.ids.get(*name).and_then(|id| owner.targets.get(id))
                else {
                    return Vec::new();
                };
                recorded
                    .objects
                    .iter()
                    .filter_map(|address| state.objects.get(address))
                    .filter(|object| object.watched == Some(Watched::Function))
                    .map(|object| object.object.clone_ref(py))
                    .collect()
            })
            .collect();
        (layout, functions)
    };
    targets
        .iter()
        .zip(functions)
        .map(|((_, expected), functions)| {
            functions.iter().find_map(|function| {
                super::targets::current_code(py, layout, function.bind(py), *expected)
            })
        })
        .collect()
}

/// Records what each target's lookup read, replacing what it read before, and watches each new
/// object. The addresses come from a lookup made in this GIL hold, with no Python run since.
///
/// With a `deadline`, recording stops before the first target it reaches after that time, though
/// it always records the first: returns how many targets it went through, the rest unrecorded
/// for the caller to defer (their lookups mustn't stand unwatched).
pub fn record(
    py: Python<'_>,
    layout: VerifiedLayout,
    owner: u64,
    names: &[Name],
    read: &[Dependencies],
    deadline: Option<std::time::Instant>,
) -> usize {
    let mut handled = names.len();
    let dropped = {
        let mut state = lock();
        state.layout = Some(layout);
        let ids = register(py, &mut state);
        let mut dropped = Vec::new();
        let State {
            owners,
            objects,
            registry_address,
            stale_types,
            ..
        } = &mut *state;
        let Some(owner) = owners.get_mut(&owner) else {
            return handled;
        };
        match ids {
            Some(ids) if *registry_address != 0 => {
                for (position, (name, read)) in names.iter().zip(read).enumerate() {
                    if position > 0
                        && deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline)
                    {
                        handled = position;
                        break;
                    }
                    replace(py, owner, objects, ids, name, read, &mut dropped);
                }
                let wanted = owner.users.len();
                owner.log.reserve(wanted);
                let wanted = objects.len();
                stale_types.reserve(wanted);
            }
            // Nothing can be watched, so nothing is recorded, and every look says so.
            _ => owner.lost = true,
        }
        dropped
    };
    drop(dropped);
    handled
}

/// The targets to look at again, each once: those whose recorded objects changed, and those
/// whose module `sys.modules` no longer holds, since the last call. A keyed write or a code
/// assignment counts once it is visible; until then it stays pending. `None` when changes may
/// have been missed, so every target is owed a look.
pub fn changes(py: Python<'_>, owner: u64) -> Option<Vec<Name>> {
    let mut dropped: Vec<Py<PyAny>> = Vec::new();
    let result = changes_locked(py, owner, &mut dropped);
    // Outside the lock: a destructor can run Python, and a callback it triggers takes the lock.
    drop(dropped);
    result
}

fn changes_locked(_py: Python<'_>, owner: u64, dropped: &mut Vec<Py<PyAny>>) -> Option<Vec<Name>> {
    let mut state = lock();
    let complete = state.ids().is_some() && state.registry_address != 0;
    let losses = LOSSES.load(Ordering::Acquire);
    let registry = state.registry.as_ref().map(|r| r.as_ptr());
    let layout = state.layout;
    rearm_stale_types(&mut state);
    let owner = state.owners.get_mut(&owner)?;
    let mut changed: BTreeSet<TargetId> = BTreeSet::new();
    let mut stuck = false;
    // Copied, then cleared: clearing keeps the capacity the callbacks rely on.
    let logged: Vec<usize> = owner.log.clone();
    owner.log.clear();
    // One scan budget for this whole call, across dictionaries, orphans and the registry. What
    // doesn't fit waits for the next call, first-come: ahead of what this call scanned and found
    // still pending, which goes to the back, so a write that stays pending can't keep the budget.
    let mut waited = Vec::new();
    let mut served = Vec::new();
    let mut budget = SCAN_BUDGET;
    for address in logged {
        let Some(users) = owner.users.get_mut(&address) else {
            continue;
        };
        let scans = users.hits.iter().any(|&index| {
            users
                .keys
                .get(index)
                .is_some_and(|key| key.expect.is_some())
        });
        if scans && defers(address, budget) {
            waited.push(address);
            continue;
        }
        if take_visible(
            layout,
            address,
            users,
            &mut changed,
            &mut stuck,
            &mut budget,
        ) {
            users.logged = false;
        } else {
            served.push(address);
        }
    }
    // These were in the log already, so its reserved capacity still holds.
    owner.log.extend(waited);
    owner.log.extend(served);
    let mut served = Vec::new();
    for mut orphan in std::mem::take(&mut owner.orphans) {
        if !orphan.keys.is_empty() && orphan.polls < MAX_PENDING && defers(orphan.address, budget) {
            // Waits for the next call's budget. Counted as a poll, so waiting escalates like a
            // pending write instead of lasting while dictionaries ahead of it use the budget.
            orphan.polls = orphan.polls.saturating_add(1);
            owner.orphans.push(orphan);
            continue;
        }
        let visible = orphan_visible(layout, &orphan, &mut budget);
        let overdue = orphan.polls >= MAX_PENDING;
        if visible || overdue {
            stuck |= !visible;
            if let Some(users) = owner.users.get(&orphan.address) {
                if orphan.mark.is_some() || orphan.code != 0 {
                    changed.extend(users.targets.iter().copied());
                }
                for (name, _) in &orphan.keys {
                    if let Some(key) = users.names.get(name).and_then(|&i| users.keys.get(i)) {
                        changed.extend(key.targets.iter().copied());
                    }
                }
            }
        }
        if visible {
            dropped.push(orphan.object);
        } else {
            orphan.polls = orphan.polls.saturating_add(1);
            served.push(orphan);
        }
    }
    // Orphans that waited for the budget stay ahead of those scanned and still pending.
    owner.orphans.append(&mut served);
    let lost = std::mem::take(&mut owner.lost) || owner.losses_seen != losses || !complete;
    owner.losses_seen = losses;
    owner.lost_streak = if lost {
        owner.lost_streak.saturating_add(1)
    } else {
        0
    };
    if owner.modules_moved && !lost {
        // A `sys.modules` write counts once it has landed.
        let visible = match (owner.modules_mark, layout, registry) {
            (Some(mark), Some(layout), Some(registry)) => {
                // SAFETY: the table holds the registry, with the GIL held.
                unsafe { Borrowed::new(registry) }
                    .filter(|registry| registry.is_exact_dict())
                    .is_none_or(|registry| {
                        dict_changes::landed(layout, registry, mark, owner.modules_polls)
                    })
            }
            _ => true,
        };
        let due = visible || owner.modules_polls >= MAX_PENDING;
        // A scan that fits a call's budget but not what is left of this one waits for the next
        // call, counted as a poll so that waiting escalates too.
        let deferred = due
            && owner.modules_polls < MAX_PENDING
            && registry.is_some_and(|registry| defers(registry as usize, budget));
        if due && !deferred {
            moved_modules(registry, owner, &mut changed, &mut budget);
        }
        if visible && !deferred {
            owner.modules_moved = false;
            owner.modules_mark = None;
            owner.modules_polls = 0;
        } else {
            owner.modules_polls = owner.modules_polls.saturating_add(1);
            stuck |= owner.modules_polls > MAX_PENDING;
        }
    }
    owner.stuck = stuck;
    if lost {
        return None;
    }
    Some(
        changed
            .iter()
            .filter_map(|id| owner.targets.get(id).map(|recorded| recorded.name.clone()))
            .collect(),
    )
}

/// Moves what changed under one object into `changed`, and says whether nothing is left
/// pending. Each kind of change counts once it is observed: a keyed write once the dictionary
/// holds the value written, a `__code__` assignment once the function holds the code, any other
/// dictionary change once [`dict_changes::landed`] says it was applied. Until
/// then it stays pending; after `MAX_PENDING` calls its targets are also looked at on every call,
/// and `stuck` says so.
fn take_visible(
    layout: Option<VerifiedLayout>,
    address: usize,
    users: &mut Users,
    changed: &mut BTreeSet<TargetId>,
    stuck: &mut bool,
    budget: &mut usize,
) -> bool {
    let mut settled = true;
    if users.code != 0 {
        // SAFETY: the address is a function the table holds, with the GIL held; this reads a
        // stored field.
        let current = unsafe { ffi::PyFunction_GetCode(address as *mut ffi::PyObject) } as usize;
        if current == users.code {
            users.code = 0;
            users.code_pending = 0;
            changed.extend(users.targets.iter().copied());
        } else {
            settled = false;
            users.code_pending = users.code_pending.saturating_add(1);
            if users.code_pending > MAX_PENDING {
                *stuck = true;
                changed.extend(users.targets.iter().copied());
            }
        }
    }
    // SAFETY: a dictionary the table holds, with the GIL held.
    let dict = unsafe { Borrowed::new(address as *mut ffi::PyObject) }
        .filter(|object| object.is_exact_dict());
    let whole_visible = match (users.mark, layout, dict) {
        (Some(mark), Some(layout), Some(dict)) => {
            dict_changes::landed(layout, dict, mark, users.mark_pending)
        }
        _ => true,
    };
    if whole_visible {
        users.mark = None;
        users.mark_pending = 0;
        // A class's new MRO is visible when its watcher runs; a function's whole is its code.
        if std::mem::take(&mut users.whole) {
            changed.extend(users.targets.iter().copied());
        }
        changed.extend(users.every.iter().copied());
    } else {
        settled = false;
        users.mark_pending = users.mark_pending.saturating_add(1);
        if users.mark_pending > MAX_PENDING {
            *stuck = true;
            let targets = if users.whole {
                &users.targets
            } else {
                &users.every
            };
            changed.extend(targets.iter().copied());
        }
    }
    let hits = std::mem::take(&mut users.hits);
    let expected: Vec<(usize, String)> = hits
        .iter()
        .filter_map(|&index| {
            let key = users.keys.get(index)?;
            key.expect?;
            Some((index, String::from_utf8(key.name.clone()).ok()?))
        })
        .collect();
    // `None`: not a plain dictionary, so nothing can be observed. `Some(None)`: a scan over the
    // budget, or one that failed, so the writes stay pending.
    let found = dict.filter(|_| !expected.is_empty()).map(|dict| {
        let names: Vec<&str> = expected.iter().map(|(_, name)| name.as_str()).collect();
        dict::scan_names(dict, &names, budget).ok()
    });
    // Each hit's position among the names scanned, found once: a reload rebinds every name.
    let positions: HashMap<usize, usize> = expected
        .iter()
        .enumerate()
        .map(|(position, (index, _))| (*index, position))
        .collect();
    let mut kept = Vec::with_capacity(hits.len());
    for index in hits {
        let Some(key) = users.keys.get_mut(index) else {
            continue;
        };
        let visible = match key.expect {
            None => true,
            Some(expect) => match (&found, positions.get(&index)) {
                (Some(Some(found)), Some(&position)) => {
                    let now = found
                        .values
                        .get(position)
                        .copied()
                        .flatten()
                        .map_or(0, |value| value.as_ptr() as usize);
                    now == expect
                }
                // Too large to scan within the budget: not observed, so still pending.
                (Some(None), _) => false,
                // Not a plain dictionary any more: nothing can be observed, so it counts now.
                _ => true,
            },
        };
        if visible {
            key.hit = false;
            key.expect = None;
            key.pending = 0;
            changed.extend(key.targets.iter().copied());
        } else {
            key.pending = key.pending.saturating_add(1);
            if key.pending > MAX_PENDING {
                *stuck = true;
                changed.extend(key.targets.iter().copied());
            }
            settled = false;
            kept.push(index);
        }
    }
    let wanted = users.keys.len();
    users.hits = kept;
    users.hits.reserve(wanted);
    settled
}

/// Whether scanning this dictionary must wait for the next call: it fits one call's budget
/// (`SCAN_BUDGET`) but not what is left of this one. One larger than the whole budget is never
/// deferred: its writes stay pending and escalate instead.
fn defers(address: usize, budget: usize) -> bool {
    // SAFETY: an object the table holds, with the GIL held.
    unsafe { Borrowed::new(address as *mut ffi::PyObject) }
        .filter(|object| object.is_exact_dict())
        .is_some_and(|dict| {
            let size = dict::scan_length(dict);
            size <= SCAN_BUDGET && size > budget
        })
}

/// Whether everything an orphan was waiting for is observed, by the same rules as
/// [`take_visible`].
fn orphan_visible(layout: Option<VerifiedLayout>, orphan: &Orphan, budget: &mut usize) -> bool {
    if orphan.code != 0 {
        // SAFETY: the orphan holds the function, with the GIL held; a stored field read.
        let current =
            unsafe { ffi::PyFunction_GetCode(orphan.address as *mut ffi::PyObject) } as usize;
        if current != orphan.code {
            return false;
        }
    }
    // SAFETY: the orphan holds the object, with the GIL held.
    let dict = unsafe { Borrowed::new(orphan.address as *mut ffi::PyObject) }
        .filter(|object| object.is_exact_dict());
    if let (Some(mark), Some(layout), Some(dict)) = (orphan.mark, layout, dict) {
        if !dict_changes::landed(layout, dict, mark, orphan.polls) {
            return false;
        }
    }
    if orphan.keys.is_empty() {
        return true;
    }
    let Some(dict) = dict else {
        return true;
    };
    let mut names: Vec<&str> = Vec::with_capacity(orphan.keys.len());
    for (name, _) in &orphan.keys {
        let Ok(name) = std::str::from_utf8(name) else {
            // Keys are recorded only from ASCII `str` keys, so this can't happen; counting the
            // write now keeps the names and the values aligned if it ever did.
            return true;
        };
        names.push(name);
    }
    let Ok(found) = dict::scan_names(dict, &names, budget) else {
        // Too large to scan within the budget: not observed, so still pending.
        return false;
    };
    orphan
        .keys
        .iter()
        .zip(&found.values)
        .all(|((_, expect), now)| now.map_or(0, |value| value.as_ptr() as usize) == *expect)
}

/// Keeps what is still pending on an object, or one of its keys, that its last reader is
/// letting go of. `object` is the table's reference to it.
fn keep_orphan(
    owner: &mut Owner,
    address: usize,
    object: Option<&Py<PyAny>>,
    keys: Vec<(Vec<u8>, usize)>,
    mark: Option<Mark>,
    code: usize,
) {
    if keys.is_empty() && mark.is_none() && code == 0 {
        return;
    }
    let Some(object) = object else {
        // Not held, so not observable: count it now by owing every target a look.
        owner.lost = true;
        return;
    };
    if owner.orphans.len() >= ORPHAN_CAP.load(Ordering::Relaxed) {
        owner.lost = true;
        owner.orphans_dropped = owner.orphans_dropped.saturating_add(1);
        return;
    }
    // SAFETY: the GIL is held by every caller of the table's functions; taking a reference to an
    // object the table holds calls nothing.
    let object = object.clone_ref(unsafe { Python::assume_attached() });
    owner.orphans.push(Orphan {
        address,
        object,
        keys,
        mark,
        code,
        polls: 0,
    });
}

/// What an owner holds: targets, objects, the names looked up across its dictionaries, and the
/// key slots allocated for them, free ones included.
pub fn stats(owner: u64) -> Option<(usize, usize, usize, usize, u64)> {
    let state = lock();
    let owner = state.owners.get(&owner)?;
    let names = owner.users.values().map(|users| users.names.len()).sum();
    let slots = owner.users.values().map(|users| users.keys.len()).sum();
    Some((
        owner.targets.len(),
        owner.users.len(),
        names,
        slots,
        owner.orphans_dropped,
    ))
}

/// Whether this owner's last two [`changes`] calls both said a change may have been missed
/// although every watcher kind has a slot: a class with no version tag, an object that couldn't
/// be watched, or callbacks that couldn't record.
pub fn degraded(owner: u64) -> bool {
    let state = lock();
    state
        .owners
        .get(&owner)
        .is_some_and(|owner| owner.lost_streak >= 2 || owner.stuck)
}

/// How many callbacks CPython has made into this module.
pub fn notes() -> u64 {
    NOTES.load(Ordering::Acquire)
}

/// How many written keys the dict callback has looked up in a name map.
#[cfg(feature = "adapter-test-surface")]
pub fn name_lookups() -> u64 {
    NAME_LOOKUPS.load(Ordering::Relaxed)
}

/// How many times freeing a key slot grew the free list.
#[cfg(feature = "adapter-test-surface")]
pub fn free_list_growths() -> u64 {
    FREE_LIST_GROWTHS.load(Ordering::Relaxed)
}

/// Sets the orphan cap, `None` for `MAX_ORPHANS`.
#[cfg(feature = "adapter-test-surface")]
pub fn set_orphan_cap(cap: Option<usize>) {
    ORPHAN_CAP.store(cap.unwrap_or(MAX_ORPHANS), Ordering::Relaxed);
}

/// Counts one loss, as a callback that couldn't take the lock would.
#[cfg(feature = "adapter-test-surface")]
pub fn inject_loss() {
    LOSSES.fetch_add(1, Ordering::AcqRel);
}

/// Which watcher kinds this interpreter had no slot for, or `None` before discovery first asked.
pub fn unwatched() -> Option<Vec<&'static str>> {
    let state = lock();
    if !state.attempted {
        return None;
    }
    let mut missing = Vec::new();
    for (kind, id) in [
        ("dict", state.dict),
        ("type", state.ty),
        ("function", state.function),
    ] {
        if id.is_none() {
            missing.push(kind);
        }
    }
    if state.dict.is_some() && state.registry_address == 0 {
        missing.push("sys.modules");
    }
    Some(missing)
}

/// Watches again each class an attribute set spent the type watcher of. For each owner whose
/// recorded MRO is no longer the class's, it counts as changed, as the callback would have.
fn rearm_stale_types(state: &mut State) {
    let Some(ty) = state.ty else {
        return;
    };
    let State {
        stale_types,
        objects,
        owners,
        ..
    } = state;
    for address in stale_types.drain(..) {
        let Some(object) = objects.get_mut(&address) else {
            continue;
        };
        object.stale = false;
        let rearmed = watch_type(ty, address);
        for owner in owners.values_mut() {
            if !rearmed {
                owner.lost = true;
            }
            if let Some(users) = owner.users.get_mut(&address) {
                if rearmed && same_mro(address, users.mro.as_ref()) {
                    continue;
                }
                users.whole = true;
                if !users.logged {
                    users.logged = true;
                    owner.log.push(address);
                }
            }
        }
    }
}

/// Forgets every target not in `keep`.
pub fn retain(owner: u64, keep: &[Name]) {
    let gone: Vec<TargetId> = {
        let state = lock();
        match state.owners.get(&owner) {
            Some(owner) => {
                let keep: HashSet<&Name> = keep.iter().collect();
                owner
                    .targets
                    .iter()
                    .filter(|(_, recorded)| !keep.contains(&recorded.name))
                    .map(|(id, _)| *id)
                    .collect()
            }
            None => return,
        }
    };
    forget_ids(owner, &gone);
}

/// Targets one stretch of `forget_paced` forgets with the lock (and the GIL) held.
const FORGET_BATCH: usize = 64;

/// Forgets these targets, at most `FORGET_BATCH` at a time, calling `between` (which may offer
/// the GIL) between batches. Work grows with what is forgotten, not with what is watched. A
/// change recorded meanwhile for a target about to be forgotten only costs a look.
pub fn forget_paced(owner: u64, gone: &[Name], between: &mut dyn FnMut()) {
    for (number, batch) in gone.chunks(FORGET_BATCH).enumerate() {
        if number > 0 {
            between();
        }
        let ids: Vec<TargetId> = {
            let state = lock();
            match state.owners.get(&owner) {
                Some(owner) => batch
                    .iter()
                    .filter_map(|name| owner.ids.get(name).copied())
                    .collect(),
                None => return,
            }
        };
        forget_ids(owner, &ids);
    }
}

/// Forgets these targets of `owner`, with the lock held once.
fn forget_ids(owner: u64, gone: &[TargetId]) {
    let dropped = {
        let mut state = lock();
        let State {
            owners,
            objects,
            dict,
            ty,
            ..
        } = &mut *state;
        let mut dropped = Vec::new();
        // Closed meanwhile: it holds nothing any more.
        if let Some(owner) = owners.get_mut(&owner) {
            for id in gone {
                if let Some(recorded) = owner.targets.remove(id) {
                    owner.ids.remove(&recorded.name);
                    unlink(owner, objects, *id, &recorded, &[], &[]);
                    for address in recorded.objects {
                        release(owner, objects, (*dict, *ty), *id, address, &mut dropped);
                    }
                }
            }
        }
        dropped
    };
    // Outside the lock: a destructor can run Python, and a callback it triggers takes the lock.
    drop(dropped);
}

/// Registers the watchers this interpreter is missing, and watches `sys.modules`. A slot taken
/// once is kept for the interpreter's life, so a retry asks only for what is missing.
fn register(py: Python<'_>, state: &mut State) -> Option<(c_int, c_int, c_int)> {
    // SAFETY: the GIL is held. Each call registers a C callback for the interpreter's life, or
    // returns -1 with an error set when that kind's eight slots are taken, which is cleared.
    unsafe {
        if state.dict.is_none() {
            state.dict = taken(PyDict_AddWatcher(dict_changed));
        }
        if state.ty.is_none() {
            state.ty = taken(PyType_AddWatcher(type_changed));
        }
        if state.function.is_none() {
            state.function = taken(PyFunction_AddWatcher(function_changed));
        }
    }
    state.attempted = true;
    let ids = state.ids()?;
    if state.registry.is_none() && !version::finalizing() {
        // SAFETY: the GIL is held and the runtime isn't finalizing, so the registry is there. It
        // is returned borrowed; the interpreter owns it for its life.
        let registry = unsafe { ffi::PyImport_GetModuleDict() };
        // SAFETY: as above, and the interpreter keeps it alive.
        let exact = unsafe { Borrowed::new(registry) }.filter(|r| r.is_exact_dict());
        // SAFETY: an exact dict and a watcher this process registered.
        if exact.is_some() && unsafe { ffi::PyDict_Watch(ids.0, registry) } == 0 {
            // SAFETY: a live object, as above; the new reference keeps it so.
            state.registry = Some(unsafe { Bound::from_borrowed_ptr(py, registry).unbind() });
            state.registry_address = registry as usize;
        } else {
            // SAFETY: clears the error a failed call may have set.
            unsafe { ffi::PyErr_Clear() };
        }
    }
    Some(ids)
}

/// # Safety
///
/// The GIL is held.
unsafe fn taken(id: c_int) -> Option<c_int> {
    if id < 0 {
        // SAFETY: as the caller promises; clears the error the failed call set.
        unsafe { ffi::PyErr_Clear() };
        return None;
    }
    Some(id)
}

fn replace(
    py: Python<'_>,
    owner: &mut Owner,
    objects: &mut ByAddress<Object>,
    ids: (c_int, c_int, c_int),
    name: &Name,
    read: &Dependencies,
    dropped: &mut Vec<Py<PyAny>>,
) {
    let id = match owner.ids.get(name) {
        Some(&id) => id,
        None => {
            let id = owner.next;
            owner.next = id.saturating_add(1);
            owner.ids.insert(name.clone(), id);
            id
        }
    };
    let mut wanted: Vec<(usize, Option<Watched>)> = read
        .objects
        .iter()
        .map(|(address, watched)| (*address, Some(*watched)))
        .collect();
    if read.module != 0 {
        wanted.push((read.module, None));
    }
    let mut kept = Vec::with_capacity(wanted.len());
    for &(address, watched) in &wanted {
        let first = owner
            .users
            .get(&address)
            .is_none_or(|users| users.targets.is_empty());
        if first && !acquire(py, objects, ids, address, watched) {
            // Not recorded, so the next look tries again and says so again.
            owner.lost = true;
            continue;
        }
        let users = owner.users.entry(address).or_default();
        users.targets.insert(id);
        kept.push(address);
        // A type watcher is spent after one call until the type has a version tag again.
        if watched == Some(Watched::Type) {
            if !watch_type(ids.1, address) {
                owner.lost = true;
            }
            let current = class_mro(address);
            if !same_mro(address, users.mro.as_ref()) && current != 0 {
                // SAFETY: the class, held in the table, owns its live MRO tuple, and no Python
                // has run since the look read it. The new reference keeps it.
                let tuple = unsafe { Bound::from_borrowed_ptr(py, current as *mut ffi::PyObject) };
                if let Some(old) = users.mro.replace(tuple.unbind()) {
                    // Dropped outside the lock: the tuple owns classes with finalizers.
                    dropped.push(old);
                }
            }
        }
    }
    // The new reads are linked before the old ones are unlinked, so a key or dictionary this
    // target still reads keeps any change pending on it.
    let old = owner.targets.remove(&id);
    let mut reads = Vec::new();
    let mut every = Vec::new();
    for (address, name) in &read.names {
        let Some(users) = owner.users.get_mut(address) else {
            continue;
        };
        let index = match users.names.get(name.as_bytes()) {
            Some(&index) => index,
            None => {
                let index = match users.free.pop() {
                    Some(index) => index,
                    None => {
                        users.keys.push(Key::default());
                        users.keys.len().saturating_sub(1)
                    }
                };
                if let Some(key) = users.keys.get_mut(index) {
                    key.name = name.as_bytes().to_vec();
                }
                users.names.insert(name.as_bytes().to_vec(), index);
                users.longest_name = users.longest_name.max(name.len());
                let wanted = users.keys.len();
                users.hits.reserve(wanted);
                users.free.reserve(wanted.saturating_sub(users.free.len()));
                index
            }
        };
        if let Some(key) = users.keys.get_mut(index) {
            key.targets.insert(id);
            reads.push((*address, index));
        }
    }
    if read.every_key {
        for (address, watched) in &read.objects {
            if *watched == Watched::Dict {
                if let Some(users) = owner.users.get_mut(address) {
                    users.every.insert(id);
                    every.push(*address);
                }
            }
        }
    }
    if let Some(old) = &old {
        unlink(owner, objects, id, old, &reads, &every);
    }
    owner.targets.insert(
        id,
        Box::new(Recorded {
            name: name.clone(),
            module: read.module,
            objects: kept.clone(),
            reads,
            every,
            registry: read.registry,
        }),
    );
    for address in old.map(|old| old.objects).unwrap_or_default() {
        if !kept.contains(&address) {
            release(
                owner,
                objects,
                (Some(ids.0), Some(ids.1)),
                id,
                address,
                dropped,
            );
        }
    }
}

/// Takes a target out of the keys and every-key sets it was in, and frees each key slot no target
/// looks up any more. A write still pending on a freed key is kept as an orphan. Its objects are
/// released apart.
fn unlink(
    owner: &mut Owner,
    objects: &ByAddress<Object>,
    id: TargetId,
    recorded: &Recorded,
    still_read: &[(usize, usize)],
    still_every: &[usize],
) {
    for (address, index) in &recorded.reads {
        if still_read.contains(&(*address, *index)) {
            continue;
        }
        let Some(users) = owner.users.get_mut(address) else {
            continue;
        };
        let mut pending = None;
        let freed = match users.keys.get_mut(*index) {
            Some(key) => {
                key.targets.remove(&id);
                if key.targets.is_empty() && !key.name.is_empty() {
                    users.names.remove(key.name.as_slice());
                    let old = std::mem::take(key);
                    if old.hit {
                        pending = old.expect.map(|expect| (old.name, expect));
                    }
                    true
                } else {
                    false
                }
            }
            None => false,
        };
        if freed {
            users.hits.retain(|hit| hit != index);
            #[cfg(feature = "adapter-test-surface")]
            let capacity = users.free.capacity();
            users.free.push(*index);
            #[cfg(feature = "adapter-test-surface")]
            if users.free.capacity() != capacity {
                FREE_LIST_GROWTHS.fetch_add(1, Ordering::Relaxed);
            }
        }
        if let Some(pending) = pending {
            let object = objects.get(address).map(|object| &object.object);
            keep_orphan(owner, *address, object, vec![pending], None, 0);
        }
    }
    for address in &recorded.every {
        if still_every.contains(address) {
            continue;
        }
        if let Some(users) = owner.users.get_mut(address) {
            users.every.remove(&id);
        }
    }
}

/// One more owner records this object; the first watches it. False when it couldn't be watched.
fn acquire(
    py: Python<'_>,
    objects: &mut ByAddress<Object>,
    ids: (c_int, c_int, c_int),
    address: usize,
    watched: Option<Watched>,
) -> bool {
    if let Some(object) = objects.get_mut(&address) {
        object.owners = object.owners.saturating_add(1);
        return true;
    }
    let pointer = address as *mut ffi::PyObject;
    let ok = match watched {
        // SAFETY: an exact dict a lookup in this GIL hold read, and a watcher this process
        // registered. Setting the watch bit sends no event.
        Some(Watched::Dict) => (unsafe { ffi::PyDict_Watch(ids.0, pointer) }) == 0,
        // Watched by `watch_type` on every record. The function watcher needs no per-object call.
        Some(Watched::Type | Watched::Function) | None => true,
    };
    if !ok {
        // SAFETY: the GIL is held; clears the error the failed call set.
        unsafe { ffi::PyErr_Clear() };
        return false;
    }
    // SAFETY: a live object a lookup in this GIL hold read, with no Python run since. The new
    // reference keeps it, so its address can't name another object while it is recorded.
    let object = unsafe { Bound::from_borrowed_ptr(py, pointer).unbind() };
    objects.insert(
        address,
        Object {
            object,
            watched,
            owners: 1,
            stale: false,
        },
    );
    true
}

/// Watches a class, which assigns it a version tag, without which CPython calls no type
/// watcher. False when it has none afterwards.
fn watch_type(id: c_int, address: usize) -> bool {
    let pointer = address as *mut ffi::PyObject;
    // SAFETY: a heap class a lookup in this GIL hold read, now held in the table. `PyType_Watch`
    // refuses anything else with an error, which is cleared.
    unsafe {
        if PyType_Watch(id, pointer) < 0 {
            ffi::PyErr_Clear();
            return false;
        }
        version::version_tag_valid(pointer.cast())
    }
}

/// One target no longer records this object. The last target of the last owner unwatches it.
fn release(
    owner: &mut Owner,
    objects: &mut ByAddress<Object>,
    ids: (Option<c_int>, Option<c_int>),
    id: TargetId,
    address: usize,
    dropped: &mut Vec<Py<PyAny>>,
) {
    let Some(users) = owner.users.get_mut(&address) else {
        return;
    };
    users.targets.remove(&id);
    if !users.targets.is_empty() {
        return;
    }
    if let Some(users) = owner.users.remove(&address) {
        if users.logged {
            owner.log.retain(|logged| *logged != address);
        }
        let keys = users
            .hits
            .iter()
            .filter_map(|&index| users.keys.get(index))
            .filter_map(|key| key.expect.map(|expect| (key.name.clone(), expect)))
            .collect();
        let object = objects.get(&address).map(|object| &object.object);
        keep_orphan(owner, address, object, keys, users.mark, users.code);
        if let Some(mro) = users.mro {
            dropped.push(mro);
        }
    }
    release_object(objects, address, ids, dropped);
}

fn release_object(
    objects: &mut ByAddress<Object>,
    address: usize,
    (dict, ty): (Option<c_int>, Option<c_int>),
    dropped: &mut Vec<Py<PyAny>>,
) {
    let Some(object) = objects.get_mut(&address) else {
        return;
    };
    object.owners = object.owners.saturating_sub(1);
    if object.owners > 0 {
        return;
    }
    let Some(object) = objects.remove(&address) else {
        return;
    };
    let pointer = object.object.as_ptr();
    // SAFETY: the table's reference keeps the object alive, the GIL is held, and these watcher
    // IDs watched it. Clearing a watch bit sends no event.
    unsafe {
        let result = match (object.watched, dict, ty) {
            (Some(Watched::Dict), Some(dict), _) => PyDict_Unwatch(dict, pointer),
            (Some(Watched::Type), _, Some(ty)) => PyType_Unwatch(ty, pointer),
            _ => 0,
        };
        if result < 0 {
            ffi::PyErr_Clear();
        }
    }
    dropped.push(object.object);
}
/// Adds every target whose module `sys.modules` no longer holds, by one scan of the registry,
/// which never hashes or compares a key. A registry it can't read moves every target.
fn moved_modules(
    registry: Option<*mut ffi::PyObject>,
    owner: &Owner,
    changed: &mut BTreeSet<TargetId>,
    budget: &mut usize,
) {
    let mut names: Vec<&str> = Vec::new();
    let mut positions: HashMap<&str, usize> = HashMap::new();
    for recorded in owner.targets.values() {
        let module = recorded.name.0.as_str();
        positions.entry(module).or_insert_with(|| {
            names.push(module);
            names.len().saturating_sub(1)
        });
    }
    // SAFETY: the table's reference keeps the registry alive, and the GIL is held.
    let registry = registry
        .and_then(|registry| unsafe { Borrowed::new(registry) })
        .filter(|registry| registry.is_exact_dict());
    // A registry too large to scan within the budget makes every target owed a look, as one
    // that can't be read does.
    let found = registry.and_then(|registry| dict::scan_names(registry, &names, budget).ok());
    for (id, recorded) in &owner.targets {
        if recorded.registry {
            changed.insert(*id);
            continue;
        }
        let now = found.as_ref().and_then(|found| {
            if found.custom_key {
                return None;
            }
            let position = positions.get(recorded.name.0.as_str())?;
            Some(
                found
                    .values
                    .get(*position)
                    .copied()
                    .flatten()
                    .map_or(0, |module| module.as_ptr() as usize),
            )
        });
        if now != Some(recorded.module) {
            changed.insert(*id);
        }
    }
}

/// What a change touched.
#[derive(Clone, Copy)]
enum Touched<'a> {
    /// One key of a dictionary, by its ASCII bytes, and what the write puts there (0: deleted).
    Key(&'a [u8], usize),
    /// A class was modified: everything, for an owner whose recorded MRO it no longer has.
    Mro,
    /// A function's `__code__` is being set to this code object.
    Code(usize),
    Everything,
}

fn note(address: usize, touched: Touched<'_>) {
    NOTES.fetch_add(1, Ordering::AcqRel);
    let mut state = match STATE.try_lock() {
        Ok(state) => state,
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(TryLockError::WouldBlock) => {
            LOSSES.fetch_add(1, Ordering::AcqRel);
            return;
        }
    };
    let State {
        dict: discovery,
        registry_address,
        objects,
        owners,
        stale_types,
        layout,
        ..
    } = &mut *state;
    // What the change looks like before CPython applies it, to tell later that it has.
    let policy = crate::policy_native::registered_dict_watcher();
    let mark_before = || {
        let layout = (*layout)?;
        // SAFETY: CPython passes the dictionary being changed, live for the call, with the GIL
        // held; the mark is read from its fields.
        let dict = unsafe { Borrowed::new(address as *mut ffi::PyObject) }?;
        dict.is_exact_dict()
            .then(|| dict_changes::announce(layout, dict, *discovery, policy))
    };
    if address == *registry_address {
        let mark = mark_before();
        for owner in owners.values_mut() {
            owner.modules_moved = true;
            owner.modules_mark = mark;
            owner.modules_polls = 0;
        }
        return;
    }
    let Some(object) = objects.get_mut(&address) else {
        return;
    };
    let is_dict = object.watched == Some(Watched::Dict);
    let mut unchanged_mro = false;
    for owner in owners.values_mut() {
        let Some(users) = owner.users.get_mut(&address) else {
            continue;
        };
        let relevant = match touched {
            Touched::Mro if same_mro(address, users.mro.as_ref()) => {
                // An attribute set, which the dict watcher counts by key.
                unchanged_mro = true;
                false
            }
            Touched::Mro => {
                users.whole = true;
                true
            }
            Touched::Everything => {
                users.whole = true;
                if is_dict {
                    users.mark = mark_before();
                    users.mark_pending = 0;
                }
                true
            }
            Touched::Code(code) => {
                users.code = code;
                users.code_pending = 0;
                true
            }
            Touched::Key(bytes, value) => match (bytes.len() <= users.longest_name)
                .then(|| {
                    #[cfg(feature = "adapter-test-surface")]
                    NAME_LOOKUPS.fetch_add(1, Ordering::Relaxed);
                    users.names.get(bytes)
                })
                .flatten()
            {
                Some(&index) => {
                    if let Some(key) = users.keys.get_mut(index) {
                        key.expect = Some(value);
                        key.pending = 0;
                        if !key.hit {
                            key.hit = true;
                            users.hits.push(index);
                        }
                    }
                    true
                }
                // A key no target looked up: only targets that read every key care.
                None if users.every.is_empty() => false,
                None => {
                    users.mark = mark_before();
                    users.mark_pending = 0;
                    true
                }
            },
        };
        if relevant && !users.logged {
            users.logged = true;
            owner.log.push(address);
        }
    }
    if unchanged_mro && !object.stale {
        // CPython has spent this type watcher, so `changes` arms it again.
        object.stale = true;
        stale_types.push(address);
    }
}

unsafe extern "C" fn dict_changed(
    event: c_int,
    dict: *mut ffi::PyObject,
    key: *mut ffi::PyObject,
    value: *mut ffi::PyObject,
) -> c_int {
    // Called before the change with the GIL held: only bookkeeping, and nothing that can unwind.
    // `PyDict_EVENT_ADDED`, `_MODIFIED` and `_DELETED` (0 to 2) carry the key being written and,
    // for the first two, the new value; the others (cloned, cleared, deallocated) change every key.
    let touched = if (0..=2).contains(&event) {
        // SAFETY: CPython passes the key it is writing, alive for the call, with the GIL held.
        // Reading an exact `str`'s characters in place runs nothing and allocates nothing.
        unsafe { Borrowed::new(key) }
            .filter(|key| key.is_exact_str())
            .and_then(super::text::ascii)
            .map_or(Touched::Everything, |bytes| {
                Touched::Key(bytes, if event == 2 { 0 } else { value as usize })
            })
    } else {
        Touched::Everything
    };
    note(dict as usize, touched);
    0
}

unsafe extern "C" fn type_changed(ty: *mut ffi::PyTypeObject) -> c_int {
    note(ty as usize, Touched::Mro);
    0
}

/// Whether a class's MRO is still the tuple recorded for it.
fn same_mro(address: usize, recorded: Option<&Py<PyAny>>) -> bool {
    recorded.is_some_and(|tuple| tuple.as_ptr() as usize == class_mro(address))
}

/// A class's MRO tuple's address. The class is held in the table, and `tp_mro` is in the public
/// struct.
fn class_mro(address: usize) -> usize {
    // SAFETY: a live type the table holds a reference to, with the GIL held.
    unsafe { (*(address as *mut ffi::PyTypeObject)).tp_mro as usize }
}

unsafe extern "C" fn function_changed(
    event: c_int,
    function: *mut ffi::PyObject,
    value: *mut ffi::PyObject,
) -> c_int {
    if event == MODIFY_CODE {
        note(function as usize, Touched::Code(value as usize));
    }
    0
}
