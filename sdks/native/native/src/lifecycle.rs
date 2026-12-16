//! Ordinary-function dispatch generations. Python stages physical masks; this module owns the
//! admission/terminal commit point. Locks cover Rust bookkeeping only, never the output consumer.
#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use pyo3::class::gc::{PyTraverseError, PyVisit};
use pyo3::prelude::*;
use pyo3::types::{PyCode, PyList};
use struct_capture_core::{
    CleanupObligation, ElapsedClock, ExpiryDeadline, InvocationId, InvocationTable, MonotonicClock,
    StartSlots, SuspendAwareClock, TerminalOutcome, TrackingLimits, TriggerInputs,
};

use crate::boundary_plan::{refusal, BoundaryPlan, Event, Trigger};
use crate::cpython::identity::{FrameIdentity, FrameRef};
use crate::cpython::targets::{self, Target};
use crate::cpython::{guard, verified_layout, VerifiedLayout};
use crate::event_output::ObservationEvents;
use crate::masks::{Journal, Masks, Refusal};
use crate::monitoring::{evaluate, Boundary, BoundaryCapture};
use crate::suppression::CallbackGuard;

#[path = "suspension.rs"]
mod suspension;

// These are internal typed inputs from an already-verified config/selection, not a wire parser.
pub(crate) type RawOwner = (String, String, u64, String, String, Option<String>, bool);
type Request = (Py<BoundaryPlan>, (usize, u32), RawOwner);
/// A request with its plan held in Rust: what native publication builds, with no Python object
/// per membership.
pub(crate) type NativeRequest = (Arc<BoundaryPlan>, (usize, u32), RawOwner);

/// Preparations that looked their targets up again rather than take the codes the installer
/// handed them: for tests.
#[cfg(feature = "adapter-test-surface")]
pub(crate) static PREPARE_LOOKUPS: AtomicU64 = AtomicU64::new(0);

/// A target's selected code and whether it is a verified context manager.
pub(crate) type SelectedCode = (Py<PyAny>, bool);

/// One slice's lifecycle requests as native publication builds them (`Installer.publish`), handed
/// to `LifecycleMonitor.prepare` through the controller as one object: no Python object is made
/// per membership. Taken once, by the first preparation that reads it.
#[pyclass(frozen, module = "struct_sdk_native._native")]
pub struct Requests {
    batch: Mutex<Option<NativeBatch>>,
    count: usize,
    publishing: usize,
}

struct NativeBatch {
    requests: Vec<NativeRequest>,
    codes: Vec<Option<SelectedCode>>,
    metadata: Result<RequestMetadata, &'static str>,
}

impl Requests {
    pub(crate) fn new(
        requests: Vec<NativeRequest>,
        codes: Vec<Option<SelectedCode>>,
        metadata: Result<RequestMetadata, &'static str>,
        publishing: usize,
    ) -> Self {
        Self {
            count: requests.len(),
            batch: Mutex::new(Some(NativeBatch {
                requests,
                codes,
                metadata,
            })),
            publishing,
        }
    }

    fn take(&self) -> Option<NativeBatch> {
        self.batch.lock().ok()?.take()
    }
}

#[pymethods]
impl Requests {
    /// How many requests this slice made, whether or not a preparation took them.
    fn __len__(&self) -> usize {
        self.count
    }

    /// The Observation each request names, in order, until a preparation takes them: for
    /// inspection.
    fn observations(&self) -> Vec<String> {
        self.batch
            .lock()
            .ok()
            .and_then(|batch| {
                batch.as_ref().map(|batch| {
                    batch
                        .requests
                        .iter()
                        .map(|(_, _, owner)| owner.0.clone())
                        .collect()
                })
            })
            .unwrap_or_default()
    }
}

/// `LifecycleMonitor.prepare`'s requests: native's, or a Python list (tests, and memberships
/// made in Python).
#[derive(FromPyObject)]
enum PreparedRequests<'py> {
    Native(Bound<'py, Requests>),
    Python(Vec<Request>),
}

/// A request's plan, shared until preparation accepts it: only then is it copied for its binding.
enum SharedPlan {
    Native(Arc<BoundaryPlan>),
    Python(Py<BoundaryPlan>),
}

impl SharedPlan {
    fn get(&self) -> &BoundaryPlan {
        match self {
            Self::Native(plan) => plan,
            Self::Python(plan) => plan.get(),
        }
    }

    /// The binding's own copy (native's last reference is taken as it is).
    fn into_owned(self) -> BoundaryPlan {
        match self {
            Self::Native(plan) => Arc::unwrap_or_clone(plan),
            Self::Python(plan) => plan.get().clone(),
        }
    }
}
type RawExpiry = (String, u64, u64, i64, i64);
/// A code whose hook need changed, by address: the code while it is still needed, and whether
/// it needs any hook, the entry hook, and the yield and resume hooks.
type MaskChange = (usize, Option<Py<PyAny>>, bool, bool, bool);
/// A desired membership's interior point: its owner, the code generation it must find, and
/// its target and selector.
struct Interior {
    owner: Owner,
    code: (usize, u32),
    module: String,
    symbol: String,
    selector: String,
}
/// What the code owner reads of a desired interior point: target, selector, code generation and
/// whether it is enabled.
type InteriorPoint = (String, String, String, (usize, u32), bool);
/// A desired membership and the code generation its binding must find.
type Membership = (Owner, (usize, u32));

/// Pure Rust inputs to a slice's state transition. Native publication prepares these before
/// entering the lifecycle. Fences, capacity and the generation are checked against live state.
pub(crate) struct RequestMetadata {
    owners: Vec<Membership>,
    changed: Vec<(String, Vec<Membership>)>,
    positions: HashMap<String, usize>,
    identities: HashMap<String, (String, u64, bool)>,
    interiors: HashMap<String, Vec<Interior>>,
    /// Each enabled binding's charge before adding its scope.
    sizes: Vec<usize>,
}

impl RequestMetadata {
    pub(crate) fn build<'a>(
        requests: impl Iterator<Item = (&'a BoundaryPlan, (usize, u32), &'a RawOwner)>,
    ) -> Result<Self, &'static str> {
        let mut owners = Vec::new();
        let mut sizes = Vec::new();
        // The observations this change names, in order, with their new memberships.
        let mut changed: Vec<(String, Vec<Membership>)> = Vec::new();
        let mut positions: HashMap<String, usize> = HashMap::new();
        let mut memberships = HashSet::new();
        let mut identities = HashMap::new();
        let mut interiors: HashMap<String, Vec<Interior>> = HashMap::new();
        for (plan, code, raw) in requests {
            let owner = Owner::parse(raw.clone())?;
            if let Some(selector) = &plan.interior {
                interiors
                    .entry(owner.observation.clone())
                    .or_default()
                    .push(Interior {
                        owner: owner.clone(),
                        code,
                        module: plan.module.clone(),
                        symbol: plan.symbol.clone(),
                        selector: selector.clone(),
                    });
            }
            if !memberships.insert(owner.membership.clone()) {
                return Err("invalid_plan");
            }
            let identity = (owner.incarnation.clone(), owner.stop_serial, owner.enabled);
            if identities
                .insert(owner.observation.clone(), identity.clone())
                .is_some_and(|previous| previous != identity)
            {
                return Err("invalid_plan");
            }
            let position = *positions
                .entry(owner.observation.clone())
                .or_insert_with(|| {
                    changed.push((owner.observation.clone(), Vec::new()));
                    changed.len().saturating_sub(1)
                });
            let Some((_, list)) = changed.get_mut(position) else {
                return Err("invalid_plan");
            };
            list.push((owner.clone(), code));
            if list.len() > 4 {
                return Err("capacity_rejected");
            }
            if owner.enabled {
                sizes.push(Binding::storage_bytes(plan, &owner, ""));
            }
            owners.push((owner, code));
        }
        Ok(Self {
            owners,
            changed,
            positions,
            identities,
            interiors,
            sizes,
        })
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct Owner {
    observation: String,
    incarnation: String,
    stop_serial: u64,
    membership: String,
    definition: String,
    overlay: Option<String>,
    enabled: bool,
}
impl Owner {
    fn parse(raw: RawOwner) -> Result<Self, &'static str> {
        let (observation, incarnation, stop_serial, membership, definition, overlay, enabled) = raw;
        if [&observation, &incarnation, &membership, &definition]
            .into_iter()
            .chain(overlay.as_ref())
            .any(|v| v.is_empty() || v.len() > 4096)
        {
            return Err("invalid_plan");
        }
        Ok(Self {
            observation,
            incarnation,
            stop_serial,
            membership,
            definition,
            overlay,
            enabled,
        })
    }
    fn bytes(&self) -> usize {
        self.observation
            .len()
            .saturating_add(self.incarnation.len())
            .saturating_add(self.membership.len())
            .saturating_add(self.definition.len())
            .saturating_add(self.overlay.as_ref().map_or(0, String::len))
    }
}
struct Binding {
    boundary: Boundary,
    owner: Owner,
    scope: String,
    /// The generation that prepared this binding. A binding stays installed, under this
    /// generation, across later generations that leave its observation unchanged.
    generation: u64,
    index: usize,
    bytes: usize,
    /// Creation order, which orders a code's bindings in the dispatch index.
    order: u64,
    /// Set once the binding has left the active set; invocations admitted before can still run.
    retired: AtomicBool,
}
impl Binding {
    fn storage_bytes(plan: &BoundaryPlan, owner: &Owner, scope: &str) -> usize {
        // The standalone plan charge already includes the BoundaryPlan embedded in Boundary.
        plan.storage_bytes()
            .saturating_add(owner.bytes())
            .saturating_add(scope.len())
            .saturating_add(
                std::mem::size_of::<Self>().saturating_sub(std::mem::size_of::<BoundaryPlan>()),
            )
    }
    fn code_id(&self) -> usize {
        self.boundary.generation.0
    }
    fn yields(&self) -> bool {
        self.boundary.yields_context && self.boundary.plan.creates_span
    }
    /// A pair's start or an entry trigger: its code needs the entry hook.
    fn enters(&self) -> bool {
        self.boundary.plan.start.is_some()
            || self
                .boundary
                .plan
                .triggers
                .iter()
                .any(|trigger| trigger.event == Event::Enter)
    }
}
struct Invocation {
    binding: Arc<Binding>,
    frame: FrameIdentity,
    physical_code: Py<PyAny>,
    stopped: Arc<AtomicBool>,
    stop_reason: AtomicU8,
    /// A span-producing pair on a generator that gives its context back at item yields: the
    /// output consumer restores the driver's context there and reactivates this one on resume.
    span_context: bool,
    /// The invocation's context is attached for the current execution segment.
    active: AtomicBool,
    /// The terminal ran, or the entry was dropped.
    finished: AtomicBool,
    /// A weak reference to the generator, coroutine or async generator that owns the frame.
    /// CPython can free or close one with no return or unwind event; `sweep` finds those.
    owner: Option<Py<PyAny>>,
}
impl Invocation {
    /// Runs a rewrite of its binding's code (interior points), not that code itself.
    fn runs_rewritten(&self) -> bool {
        self.physical_code.as_ptr() as usize != self.binding.code_id()
    }
}
/// One prepared change: the observations it replaces, in order, and their new bindings.
struct Prepared {
    generation: u64,
    policy: u64,
    revision: u64,
    bindings: Vec<Arc<Binding>>,
    observations: Vec<String>,
    removed: Vec<String>,
    /// Every active observation outside this change leaves at commit.
    replace: bool,
    bytes: usize,
}
#[derive(Clone, Copy)]
struct Overlay {
    deadline: ExpiryDeadline,
    closed: bool,
}
/// How many prepared and active bindings and admitted invocations need one code hooked, and how
/// many of them need its entry hook and its yield and resume hooks.
#[derive(Default)]
struct Hook {
    users: usize,
    entering: usize,
    yielding: usize,
}
#[derive(Default)]
struct State {
    desired_generation: u64,
    desired_revision: u64,
    policy: u64,
    installed_revision: u64,
    installed_generation: u64,
    scope: String,
    /// Each observation's desired memberships, in priority order.
    desired: HashMap<String, Vec<Membership>>,
    /// The interior points of each desired observation, beside `desired` and changed with it:
    /// what the code owner rewrites for.
    interiors: HashMap<String, Vec<Interior>>,
    /// Which observation desires each membership token.
    memberships: HashMap<String, String>,
    /// Each observation's installed bindings, in priority order.
    active: HashMap<String, Vec<Arc<Binding>>>,
    active_bytes: usize,
    /// The binding each observation dispatches through, if any.
    chosen: HashMap<String, Arc<Binding>>,
    /// Every chosen binding on a code, conflicting span creators included.
    by_code: HashMap<usize, Vec<Arc<Binding>>>,
    index: HashMap<usize, Vec<Arc<Binding>>>,
    code_conflicts: HashMap<usize, usize>,
    pending: Option<Prepared>,
    next_order: u64,
    // Scope-lifetime high-water marks must outlive memberships and drained invocations.
    // Both registries are bounded by max_observations; capacity never evicts a fence.
    stop_fences: HashMap<(String, String), u64>,
    overlays: HashMap<String, Overlay>,
    invocations: HashMap<FrameIdentity, Vec<(InvocationId, Arc<Invocation>)>>,
    conflicts: usize,
    next_expiry: Option<u64>,
    tracked_codes: HashMap<usize, usize>,
    /// Tracked invocations running code other than their binding's: a rewrite an undo may
    /// since have taken off the function. Their code needs its mask until the last one ends.
    rewritten_calls: usize,
    hooks: HashMap<usize, Hook>,
    /// Codes whose hook need changed since the installer last asked, with the binding that
    /// last changed it. Weak: a queued change must not keep code alive past its bindings.
    mask_dirty: HashMap<usize, Weak<Binding>>,
    /// Prepared and active bindings that belong to an overlay. While there is one, every hooked
    /// code keeps its entry hook: the overlay's deadline may reveal a baseline that needs it.
    overlaid: usize,
    /// Active observations a prepare took out of the desired set (or replaced there) whose
    /// change may never be activated: the next commit retires any that are still not desired,
    /// so a released or failed change leaves no binding nothing desires.
    undesired: HashSet<String>,
    /// Whether any binding belonged to an overlay changed since the installer last asked: every
    /// hooked code's entry hook follows, so `mask_changes` reports them all.
    overlaid_changed: bool,
}
impl State {
    /// Room in the tables that grow with each slice a publication of `observations` prepares
    /// and activates: sized at its first slice, while they are small, rather than grown late,
    /// where one growth rehashes thousands of entries in one stretch of a slice's preparation.
    fn reserve(&mut self, observations: usize) {
        let room = |len: usize| observations.saturating_sub(len);
        self.desired.reserve(room(self.desired.len()));
        self.memberships.reserve(room(self.memberships.len()));
        self.active.reserve(room(self.active.len()));
        self.chosen.reserve(room(self.chosen.len()));
        self.by_code.reserve(room(self.by_code.len()));
        self.index.reserve(room(self.index.len()));
        self.tracked_codes.reserve(room(self.tracked_codes.len()));
        self.hooks.reserve(room(self.hooks.len()));
        self.stop_fences.reserve(room(self.stop_fences.len()));
    }
    fn expire(&mut self, now: u64) -> HashSet<String> {
        let mut expired = HashSet::new();
        if self.next_expiry.is_some_and(|deadline| now >= deadline) {
            for (id, overlay) in &mut self.overlays {
                if !overlay.closed && now >= overlay.deadline.deadline_ns() {
                    overlay.closed = true;
                    expired.insert(id.clone());
                }
            }
            if !expired.is_empty() {
                self.refresh_overlays(&expired);
            }
        }
        expired
    }
    fn open(&self, owner: &Owner) -> bool {
        owner.enabled
            && owner
                .overlay
                .as_ref()
                .is_none_or(|id| self.overlays.get(id).is_some_and(|v| !v.closed))
    }
    fn next_expiry(&mut self) {
        self.next_expiry = self
            .overlays
            .values()
            .filter(|o| !o.closed)
            .map(|o| o.deadline.deadline_ns())
            .min();
    }
    fn desires(&self, binding: &Binding) -> bool {
        self.desired
            .get(&binding.owner.observation)
            .is_some_and(|wanted| {
                wanted.iter().any(|(owner, code)| {
                    *owner == binding.owner && *code == binding.boundary.generation
                })
            })
    }
    /// Choose again for these observations: the first active binding still in scope, open and
    /// desired. Only the codes whose chosen bindings changed are indexed again.
    fn refresh<'a>(&mut self, observations: impl IntoIterator<Item = &'a String>) {
        let mut codes = HashSet::new();
        for observation in observations {
            let chosen = self.active.get(observation).and_then(|bindings| {
                bindings
                    .iter()
                    .find(|b| b.scope == self.scope && self.open(&b.owner) && self.desires(b))
                    .cloned()
            });
            let previous = self.chosen.remove(observation);
            if let (Some(old), Some(new)) = (&previous, &chosen) {
                if Arc::ptr_eq(old, new) {
                    self.chosen.insert(observation.clone(), Arc::clone(new));
                    continue;
                }
            }
            if let Some(old) = previous {
                let code = old.code_id();
                if let Some(list) = self.by_code.get_mut(&code) {
                    list.retain(|b| !Arc::ptr_eq(b, &old));
                    if list.is_empty() {
                        self.by_code.remove(&code);
                    }
                }
                codes.insert(code);
            }
            if let Some(new) = chosen {
                let code = new.code_id();
                self.by_code.entry(code).or_default().push(Arc::clone(&new));
                codes.insert(code);
                self.chosen.insert(observation.clone(), new);
            }
        }
        for code in codes {
            self.index_code(code);
        }
    }
    fn index_code(&mut self, code: usize) {
        let old = self.code_conflicts.remove(&code).unwrap_or(0);
        self.conflicts = self.conflicts.saturating_sub(old);
        self.index.remove(&code);
        let Some(chosen) = self.by_code.get(&code) else {
            return;
        };
        let spans = chosen
            .iter()
            .filter(|b| b.boundary.plan.creates_span)
            .count();
        let mut bindings: Vec<_> = chosen
            .iter()
            .filter(|b| !(b.boundary.plan.creates_span && spans > 1))
            .cloned()
            .collect();
        let conflicts = if spans > 1 { spans } else { 0 };
        if conflicts > 0 {
            self.code_conflicts.insert(code, conflicts);
            self.conflicts = self.conflicts.saturating_add(conflicts);
        }
        if bindings.is_empty() {
            return;
        }
        // The creator establishes context before sibling point/paired outputs run.
        bindings.sort_by_key(|b| (!b.boundary.plan.creates_span, b.order));
        self.index.insert(code, bindings);
    }
    /// Choose again for every observation, as after the scope changed.
    fn refresh_all(&mut self) {
        let observations: Vec<String> = self
            .active
            .keys()
            .chain(self.chosen.keys())
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        self.refresh(&observations);
        self.next_expiry();
    }
    /// Choose again for the observations an overlay that opened or closed contributes to.
    fn refresh_overlays(&mut self, overlays: &HashSet<String>) {
        let touched: Vec<String> = self
            .active
            .iter()
            .filter(|(_, bindings)| {
                bindings.iter().any(|b| {
                    b.owner
                        .overlay
                        .as_ref()
                        .is_some_and(|id| overlays.contains(id))
                })
            })
            .map(|(observation, _)| observation.clone())
            .collect();
        self.refresh(&touched);
        self.next_expiry();
    }
    /// A prepared or active binding gained or lost: its code's hook need, and whether any
    /// binding belongs to an overlay.
    fn hook_binding(&mut self, binding: &Arc<Binding>, added: bool) {
        if binding.owner.overlay.is_some() {
            let before = self.overlaid > 0;
            self.overlaid = if added {
                self.overlaid.saturating_add(1)
            } else {
                self.overlaid.saturating_sub(1)
            };
            if before != (self.overlaid > 0) {
                // Every hooked code's entry hook follows. Queued when the installer asks, not
                // here: a commit holds replacement bindings outside `pending` and `active`.
                self.overlaid_changed = !self.overlaid_changed;
            }
        }
        self.hook(binding, added);
    }
    fn hook(&mut self, binding: &Arc<Binding>, added: bool) {
        let code = binding.code_id();
        let yields = binding.yields();
        let enters = binding.enters();
        let (before, after) = {
            let hook = self.hooks.entry(code).or_default();
            let before = (hook.users > 0, hook.entering > 0, hook.yielding > 0);
            let step = |count: usize, counted: bool| match (counted, added) {
                (false, _) => count,
                (true, true) => count.saturating_add(1),
                (true, false) => count.saturating_sub(1),
            };
            hook.users = step(hook.users, true);
            hook.entering = step(hook.entering, enters);
            hook.yielding = step(hook.yielding, yields);
            (
                before,
                (hook.users > 0, hook.entering > 0, hook.yielding > 0),
            )
        };
        if !after.0 {
            self.hooks.remove(&code);
        }
        if before != after || self.mask_dirty.contains_key(&code) {
            self.mask_dirty.insert(code, Arc::downgrade(binding));
        }
    }
    /// Any prepared or active binding, or admitted invocation's binding, on this code.
    fn binding_on(&self, code: usize) -> Option<Arc<Binding>> {
        self.active
            .values()
            .flatten()
            .chain(self.pending.iter().flat_map(|p| p.bindings.iter()))
            .chain(
                self.invocations
                    .values()
                    .flat_map(|v| v.iter().map(|(_, inv)| &inv.binding)),
            )
            .find(|b| b.code_id() == code)
            .cloned()
    }
    fn take_pending(&mut self) -> Option<Prepared> {
        let pending = self.pending.take();
        if let Some(prepared) = &pending {
            for binding in &prepared.bindings {
                self.hook_binding(binding, false);
            }
        }
        pending
    }
    fn retire(&mut self, bindings: Vec<Arc<Binding>>) -> Vec<Arc<Binding>> {
        for binding in &bindings {
            binding.retired.store(true, Ordering::Release);
            self.active_bytes = self.active_bytes.saturating_sub(binding.bytes);
            self.hook_binding(binding, false);
        }
        bindings
    }
    fn clear_active(&mut self) -> Vec<Arc<Binding>> {
        let bindings: Vec<_> = std::mem::take(&mut self.active)
            .into_values()
            .flatten()
            .collect();
        self.chosen.clear();
        self.by_code.clear();
        self.index.clear();
        self.code_conflicts.clear();
        self.conflicts = 0;
        self.retire(bindings)
    }
    fn plan_bytes(&self) -> usize {
        let mut seen = HashSet::new();
        let draining = self
            .invocations
            .values()
            .flat_map(|v| v.iter().map(|(_, inv)| &inv.binding))
            .filter(|b| b.retired.load(Ordering::Acquire) && seen.insert(Arc::as_ptr(b)))
            .fold(0usize, |bytes, binding| bytes.saturating_add(binding.bytes));
        self.active_bytes
            .saturating_add(self.pending.as_ref().map_or(0, |p| p.bytes))
            .saturating_add(draining)
    }
    fn admit(
        &mut self,
        frame: FrameIdentity,
        code_id: usize,
        id: InvocationId,
        meta: &Arc<Invocation>,
    ) {
        self.invocations
            .entry(frame)
            .or_default()
            .push((id, Arc::clone(meta)));
        let count = self.tracked_codes.entry(code_id).or_default();
        *count = count.saturating_add(1);
        if meta.runs_rewritten() {
            self.rewritten_calls = self.rewritten_calls.saturating_add(1);
        }
        self.hook(&meta.binding, true);
    }
    fn forget(&mut self, id: InvocationId, meta: &Invocation) {
        meta.finished.store(true, Ordering::Release);
        let mut found = false;
        if let Some(entries) = self.invocations.get_mut(&meta.frame) {
            let before = entries.len();
            entries.retain(|(other, _)| *other != id);
            found = before != entries.len();
            if entries.is_empty() {
                self.invocations.remove(&meta.frame);
            }
        }
        if found {
            if let Some(count) = self
                .tracked_codes
                .get_mut(&meta.binding.boundary.generation.0)
            {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    self.tracked_codes
                        .remove(&meta.binding.boundary.generation.0);
                }
            }
            if meta.runs_rewritten() {
                self.rewritten_calls = self.rewritten_calls.saturating_sub(1);
            }
            self.hook(&meta.binding, false);
        }
    }
}

/// Signal-neutral lifecycle outcome. A completion closes the internal invocation; it does not
/// assert OTel emission. S2 owns span objects, output IDs, provider calls and context obligations.
#[pyclass(frozen, module = "struct_sdk_native._native")]
pub struct LifecycleRecord {
    #[pyo3(get)]
    observation_id: String,
    #[pyo3(get)]
    incarnation: String,
    #[pyo3(get)]
    stop_serial: u64,
    #[pyo3(get)]
    membership_token: String,
    #[pyo3(get)]
    definition_id: String,
    #[pyo3(get)]
    overlay_id: Option<String>,
    #[pyo3(get)]
    scope_incarnation: String,
    #[pyo3(get)]
    generation: u64,
    #[pyo3(get)]
    publication_revision: u64,
    #[pyo3(get)]
    invocation_id: Option<u64>,
    #[pyo3(get)]
    completion: &'static str,
    #[pyo3(get)]
    completion_reason: Option<&'static str>,
    #[pyo3(get)]
    capture: Option<Py<BoundaryCapture>>,
    stopped: Option<Arc<AtomicBool>>,
}

#[pymethods]
impl LifecycleRecord {
    /// Live fence for a start consumer delayed across stop; no cancellation tombstone is needed.
    #[getter]
    fn start_cancelled(&self) -> bool {
        self.stopped
            .as_ref()
            .is_some_and(|stopped| stopped.load(Ordering::Acquire))
    }
}

#[pyclass(module = "struct_sdk_native._native")]
pub struct LifecycleMonitor {
    armed: u64,
    child_cleanup_generation: AtomicU64,
    child_cleanup: Option<Py<PyList>>,
    state: Mutex<State>,
    table: InvocationTable<Arc<Invocation>>,
    sink: Option<Py<PyAny>>,
    capture_allowed: Option<Py<PyAny>>,
    native_policy: crate::policy_native::NativePolicy,
    native_events: Option<Py<ObservationEvents>>,
    layout: VerifiedLayout,
    monotonic: MonotonicClock,
    elapsed: Option<SuspendAwareClock>,
    cancelled: AtomicBool,
    faults: AtomicU64,
    shutdown_deadline: AtomicU64,
    shutdown_closed: AtomicU64,
    shutdown_notified: AtomicU64,
    shutdown_abandoned: AtomicU64,
    shutdown_unknown: AtomicU64,
    in_flight: AtomicU64,
    max_observations: usize,
    max_plan_bytes: usize,
    #[cfg(feature = "adapter-test-surface")]
    test_now: AtomicU64,
    #[cfg(feature = "adapter-test-surface")]
    fail_next: AtomicBool,
}

/// Whether a contained Python call into Struct's own consumer either succeeded or failed with the
/// host's exception (kept, and raised by the hook once its work is done: `host_interrupt`). False
/// for the consumer's own failure or a Rust panic, which the caller counts as a fault.
fn consumed(
    py: Python<'_>,
    result: Result<PyResult<()>, struct_capture_core::CaptureFault>,
) -> bool {
    match result {
        Ok(Ok(())) => true,
        Ok(Err(error)) => crate::host_interrupt::keep_if_hosts(py, &error),
        Err(_) => false,
    }
}

impl LifecycleMonitor {
    /// Forgets the queued changes: a full synchronization from `local_events` covers them.
    fn discard_mask_changes(&self) {
        if !self.owns_process() {
            return;
        }
        let dirty = {
            let mut state = self.lock();
            state.overlaid_changed = false;
            std::mem::take(&mut state.mask_dirty)
        };
        drop(dirty);
    }
    /// The codes whose hook need changed since the last call, each once, by address: whether
    /// any prepared or active binding or admitted invocation still needs it hooked, its entry
    /// hook, and the yield and resume hooks. A code still needed comes with the object; one no
    /// longer needed may be gone, and the installer clears it through its own journal. Taking
    /// them clears them, so the installer applies exactly these after the full synchronization
    /// `local_events` gave it.
    fn mask_changes(&self, py: Python<'_>) -> Vec<MaskChange> {
        if !self.owns_process() {
            return Vec::new();
        }
        let changes: Vec<_> = {
            let mut state = self.lock();
            let mut dirty = std::mem::take(&mut state.mask_dirty);
            if std::mem::take(&mut state.overlaid_changed) {
                // Every hooked code, with a binding on it where one is at hand.
                let mut on: HashMap<usize, Weak<Binding>> = state
                    .active
                    .values()
                    .flatten()
                    .chain(state.pending.iter().flat_map(|p| p.bindings.iter()))
                    .chain(
                        state
                            .invocations
                            .values()
                            .flat_map(|v| v.iter().map(|(_, inv)| &inv.binding)),
                    )
                    .map(|b| (b.code_id(), Arc::downgrade(b)))
                    .collect();
                for code in state.hooks.keys() {
                    dirty
                        .entry(*code)
                        .or_insert_with(|| on.remove(code).unwrap_or_default());
                }
            }
            let overlaid = state.overlaid > 0;
            dirty
                .into_iter()
                .map(|(code, binding)| {
                    let (wanted, entering, yielding) =
                        state
                            .hooks
                            .get(&code)
                            .map_or((false, false, false), |hook| {
                                (
                                    hook.users > 0,
                                    hook.entering > 0 || overlaid,
                                    hook.yielding > 0,
                                )
                            });
                    let binding = if wanted {
                        binding.upgrade().or_else(|| state.binding_on(code))
                    } else {
                        None
                    };
                    (code, binding, wanted, entering, yielding)
                })
                .collect()
        };
        // Bindings are released outside the lock: a code object's last reference can run a
        // weak reference callback.
        changes
            .into_iter()
            .map(|(code, binding, wanted, entering, yielding)| {
                (
                    code,
                    binding.map(|b| b.boundary.code.clone_ref(py)),
                    wanted,
                    entering,
                    yielding,
                )
            })
            .collect()
    }
    /// The subset of `local_events` code that also needs yield and resume hooks: span-producing
    /// pairs on generators that give their context back at item yields, prepared, active or
    /// still admitted.
    fn suspension_codes(&self, py: Python<'_>) -> Vec<Py<PyAny>> {
        self.hooked_codes(py, true)
    }
    /// Armed in this process, not in an ancestor it was forked from: one relaxed atomic load.
    fn owns_process(&self) -> bool {
        self.armed == crate::fork::generation()
    }
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
    fn now(&self) -> u64 {
        #[cfg(feature = "adapter-test-surface")]
        {
            let now = self.test_now.load(Ordering::Relaxed);
            if now != 0 {
                return now;
            }
        }
        self.elapsed.as_ref().map_or(u64::MAX, ElapsedClock::now_ns)
    }
    fn read(
        &self,
        py: Python<'_>,
        binding: &Binding,
        trigger: &Trigger,
        value: Option<&Bound<'_, PyAny>>,
        inputs: TriggerInputs<'_>,
    ) -> Option<(BoundaryCapture, Option<StartSlots>)> {
        match guard::contain(|| {
            #[cfg(feature = "adapter-test-surface")]
            if self.fail_next.swap(false, Ordering::Relaxed) {
                panic!("injected lifecycle read failure");
            }
            evaluate(
                self.layout,
                py,
                &binding.boundary,
                trigger,
                binding.index,
                value,
                inputs,
            )
        }) {
            Ok(Ok(outcome)) => Some(outcome),
            _ => {
                self.faults.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }
    fn send(
        &self,
        py: Python<'_>,
        binding: &Binding,
        identity: Option<(InvocationId, Arc<AtomicBool>)>,
        completion: &'static str,
        reason: Option<&'static str>,
        capture: Option<BoundaryCapture>,
    ) -> bool {
        if !self.owns_process() {
            return false;
        }
        let _suppression = CallbackGuard::suppress();
        // Shutdown's optional incomplete notification has a delivery deadline. Original-thread
        // cleanup and terminals committed before cancellation must still finish their ownership.
        let shutdown = completion == "incomplete" && reason == Some("shutdown");
        if shutdown && self.monotonic.now_ns() >= self.shutdown_deadline.load(Ordering::Acquire) {
            self.shutdown_abandoned.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let mut attempted = false;
        // Record allocation can run Python finalizers before sink.call1. Keep delivery
        // visible from that point so the owner cannot retire its output dispatch alias.
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        // A paired invocation is counted open under its binding's key from its start record to
        // its last, so its metric and span registrations outlive an unbind until it ends.
        let serial = identity.as_ref().map(|(id, _)| id.serial());
        if let (Some(events), Some(serial), "started") = (&self.native_events, serial, completion) {
            let key = (
                binding.generation,
                binding.owner.observation.clone(),
                binding.owner.membership.clone(),
            );
            let _ = guard::contain(|| events.borrow(py).invocation_opened(serial, key));
        }
        let result = guard::contain(|| -> PyResult<()> {
            let revision = self.lock().installed_revision;
            let owner = &binding.owner;
            // Native Observation spans: the span a pair's start creates, before its other start
            // outputs (SIL-054's order), and every `span_update` the capture ran, without the
            // Python output consumer.
            let mut span_actions = 0usize;
            if let (Some(events), Some(captured)) = (&self.native_events, &capture) {
                span_actions = captured
                    .actions
                    .iter()
                    .filter(|action| {
                        action.0.ends_with("/emit/span") || action.0.ends_with("/emit/span_update")
                    })
                    .count();
                if span_actions > 0 {
                    let key = (
                        binding.generation,
                        owner.observation.clone(),
                        owner.membership.clone(),
                    );
                    let at = crate::spans::owner::Capture {
                        key: &key,
                        revision,
                        overlay: owner.overlay.as_deref(),
                        capture: captured,
                        mono_now: crate::event_queue::monotonic_nanos(),
                        queue: None,
                        stopped: identity.as_ref().map(|(_, stopped)| stopped.as_ref()),
                    };
                    let serial = identity.as_ref().map(|(id, _)| id.serial());
                    let events = events.borrow(py);
                    let _ = guard::contain(|| {
                        if completion == "started" && binding.boundary.plan.creates_span {
                            if let Some(serial) = serial {
                                events.span_start(py, &at, serial);
                            }
                        }
                        events.span_update(py, &at, serial);
                    });
                }
            }
            // Metric outputs, of point and paired definitions alike, aggregate natively here on the
            // caller's thread. The original consumer handles the record's other outputs and
            // lifecycle cleanup; it does no metric aggregation.
            if let (Some(events), Some(captured)) = (&self.native_events, &capture) {
                let metrics = guard::contain(|| {
                    events.borrow(py).consume_metrics(
                        py,
                        binding.generation,
                        &owner.observation,
                        &owner.membership,
                        captured,
                    )
                })
                .unwrap_or(0);
                if metrics > 0
                    && metrics.saturating_add(span_actions) == captured.actions.len()
                    && completion == "point"
                    && identity.is_none()
                {
                    attempted = true;
                    return Ok(());
                }
            }
            // A point whose only outputs are span updates is done.
            if let Some(captured) = &capture {
                if span_actions > 0
                    && span_actions == captured.actions.len()
                    && completion == "point"
                    && identity.is_none()
                {
                    attempted = true;
                    return Ok(());
                }
            }
            // A pair's events go through their outputs' native layouts. A pair whose every output
            // is native (spans, span updates and metrics always; events once the binding has a
            // layout for each) is done here: its key's registrations are kept natively while it
            // is open, so no record reaches the Python consumer.
            if let Some(events) = &self.native_events {
                let plan = &binding.boundary.plan;
                if identity.is_some() {
                    let key = (
                        binding.generation,
                        owner.observation.clone(),
                        owner.membership.clone(),
                    );
                    let events_native = !plan.has_events
                        || guard::contain(|| events.borrow(py).has_event_layouts(&key))
                            .unwrap_or(false);
                    if events_native {
                        // A stop that won before this record fences its events too, as it
                        // fences the span's start.
                        let stopped = identity
                            .as_ref()
                            .is_some_and(|(_, stopped)| stopped.load(Ordering::Acquire));
                        if let (true, false, Some(captured)) = (plan.has_events, stopped, &capture)
                        {
                            let written = guard::contain(|| {
                                events.borrow(py).consume_events(
                                    py,
                                    binding.generation,
                                    &owner.observation,
                                    &owner.membership,
                                    &owner.definition,
                                    owner.overlay.as_deref(),
                                    revision,
                                    captured,
                                    identity.as_ref().map(|(_, stopped)| stopped.as_ref()),
                                )
                            });
                            if written.is_err() {
                                let _ = guard::contain(|| events.borrow(py).refuse_fault());
                            }
                        }
                        attempted = true;
                        return Ok(());
                    }
                }
            }
            // A point's events: a native binding writes them (or refuses and counts them)
            // natively, whatever else the point emits; only events with no native binding reach
            // the original consumer.
            if completion == "point" && identity.is_none() {
                if let (Some(events), Some(captured)) = (&self.native_events, &capture) {
                    let handled = guard::contain(|| {
                        events.borrow(py).consume_events(
                            py,
                            binding.generation,
                            &owner.observation,
                            &owner.membership,
                            &owner.definition,
                            owner.overlay.as_deref(),
                            revision,
                            captured,
                            None,
                        )
                    });
                    match handled {
                        Ok(true) => {
                            attempted = true;
                            return Ok(());
                        }
                        Ok(false) => {}
                        Err(_) => {
                            let _ = guard::contain(|| events.borrow(py).refuse_fault());
                            attempted = true;
                            return Ok(());
                        }
                    }
                }
            }
            let record = LifecycleRecord {
                observation_id: owner.observation.clone(),
                incarnation: owner.incarnation.clone(),
                stop_serial: owner.stop_serial,
                membership_token: owner.membership.clone(),
                definition_id: owner.definition.clone(),
                overlay_id: owner.overlay.clone(),
                scope_incarnation: binding.scope.clone(),
                generation: binding.generation,
                publication_revision: revision,
                invocation_id: identity.as_ref().map(|(id, _)| id.serial()),
                completion,
                completion_reason: reason,
                capture: capture.map(|v| Py::new(py, v)).transpose()?,
                stopped: identity.map(|(_, stopped)| stopped),
            };
            if let Some(sink) = &self.sink {
                let record = Py::new(py, record)?;
                // Allocation can run GC/finalizers. Recheck immediately before handing off.
                if !self.owns_process()
                    || (shutdown
                        && self.monotonic.now_ns()
                            >= self.shutdown_deadline.load(Ordering::Acquire))
                {
                    self.shutdown_abandoned.fetch_add(1, Ordering::Relaxed);
                    return Ok(());
                }
                attempted = true;
                sink.call1(py, (record,))?;
            }
            Ok(())
        });
        self.in_flight.fetch_sub(1, Ordering::Relaxed);
        // Any record after the start is the invocation's end: completed, stopped or cleaned up.
        if let (Some(events), Some(serial)) = (&self.native_events, serial) {
            if completion != "started" {
                let _ = guard::contain(|| events.borrow(py).invocation_closed(py, serial));
            }
        }
        if shutdown && attempted {
            if matches!(result, Ok(Ok(()))) {
                self.shutdown_notified.fetch_add(1, Ordering::Relaxed);
            } else {
                // A consumer can emit and then raise: its outcome is unknown, not a known loss.
                self.shutdown_unknown.fetch_add(1, Ordering::Relaxed);
            }
        }
        if !consumed(py, result) {
            self.faults.fetch_add(1, Ordering::Relaxed);
        }
        attempted
    }
    fn stop_matching(
        &self,
        py: Python<'_>,
        matches: impl FnMut(&Arc<Invocation>) -> bool,
        reason: &'static str,
    ) -> usize {
        let stopped = self.table.stop_where(matches);
        {
            let mut state = self.lock();
            for item in &stopped {
                item.meta
                    .stop_reason
                    .store(if reason == "expired" { 2 } else { 1 }, Ordering::Release);
                item.meta.stopped.store(true, Ordering::Release);
                if !item.cleanup_retained {
                    state.forget(item.id, &item.meta);
                }
            }
        }
        for item in &stopped {
            self.send(
                py,
                &item.meta.binding,
                Some((item.id, Arc::clone(&item.meta.stopped))),
                "incomplete",
                Some(reason),
                None,
            );
            if item.meta.binding.boundary.plan.creates_span {
                self.span_close(py, item.id, reason);
            }
        }
        stopped.len()
    }
    fn expire_inner(&self, py: Python<'_>) -> usize {
        if !self.owns_process() {
            return 0;
        }
        let expired = self.lock().expire(self.now());
        self.stop_expired(py, &expired)
    }
    fn stop_expired(&self, py: Python<'_>, expired: &HashSet<String>) -> usize {
        if expired.is_empty() {
            return 0;
        }
        self.stop_matching(
            py,
            |inv| {
                inv.binding
                    .owner
                    .overlay
                    .as_ref()
                    .is_some_and(|id| expired.contains(id))
            },
            "expired",
        )
    }
    fn capture_permitted(&self, py: Python<'_>) -> bool {
        if !self.owns_process() || self.cancelled.load(Ordering::Acquire) {
            return false;
        }
        // Read natively, with no Python call: a state the read cannot prove refuses and counts
        // `policy_unproven`. The plan is proved outside any hook (`arm_policy`).
        let _ = py;
        let allowed = self
            .capture_allowed
            .as_ref()
            .is_none_or(crate::policy_native::permitted);
        allowed && self.owns_process() && !self.cancelled.load(Ordering::Acquire)
    }
    /// Notifications can change context or cross deadlines. No Python may run between a
    /// positive result and capture/terminal commit. Expired owners never revive in this call.
    fn owner_open_after_expiry(&self, py: Python<'_>, owner: &Owner) -> bool {
        // A preceding contributor or an expiry consumer can change the current context.
        if !self.capture_permitted(py) {
            return false;
        }
        self.expire_inner(py);
        if !self.capture_permitted(py) {
            return false;
        }
        let Some(id) = &owner.overlay else {
            return true;
        };
        let newly_expired = {
            let mut state = self.lock();
            let Some(overlay) = state.overlays.get_mut(id) else {
                return false;
            };
            if overlay.closed {
                return false;
            }
            if self.now() >= overlay.deadline.deadline_ns() {
                overlay.closed = true;
                state.refresh_overlays(&HashSet::from([id.clone()]));
                true
            } else {
                false
            }
        };
        if newly_expired {
            self.stop_matching(
                py,
                |inv| inv.binding.owner.overlay.as_ref() == Some(id),
                "expired",
            );
        }
        !newly_expired
    }
    fn finish_without_capture(
        &self,
        py: Python<'_>,
        id: InvocationId,
        meta: &Arc<Invocation>,
        outcome: TerminalOutcome<Arc<Invocation>>,
    ) {
        let (completion, reason) = match outcome {
            TerminalOutcome::Completed(_) if self.cancelled.load(Ordering::Acquire) => {
                // The original function can return after disarm but before the cleanup worker
                // stops its table entry. Its own thread must finish the output/context now.
                meta.stopped.store(true, Ordering::Release);
                self.shutdown_closed.fetch_add(1, Ordering::Relaxed);
                self.shutdown_abandoned.fetch_add(1, Ordering::Relaxed);
                ("cleanup", Some("shutdown"))
            }
            TerminalOutcome::Completed(_) if meta.binding.boundary.plan.creates_span => {
                ("complete", None)
            }
            TerminalOutcome::Completed(_) => ("cleanup", Some("capture_failed")),
            TerminalOutcome::StoppedFirst(_) => (
                "cleanup",
                match meta.stop_reason.load(Ordering::Acquire) {
                    1 => Some("stopped"),
                    2 => Some("expired"),
                    3 => Some("shutdown"),
                    _ => None,
                },
            ),
            TerminalOutcome::Stale => return,
        };
        self.send(
            py,
            &meta.binding,
            Some((id, Arc::clone(&meta.stopped))),
            completion,
            reason,
            None,
        );
        if meta.binding.boundary.plan.creates_span {
            let span_completion = match reason {
                Some("expired") => crate::spans::table::EXPIRED,
                Some("shutdown") => crate::spans::table::SHUTDOWN,
                None => crate::spans::table::ENDED,
                Some(_) => crate::spans::table::STOPPED,
            };
            self.span_end(py, id, span_completion);
        }
    }
    /// The invocation's span ends (if still open) and its context resets, on its own thread.
    fn span_end(&self, py: Python<'_>, id: InvocationId, completion: u8) {
        if let Some(events) = &self.native_events {
            let events = events.borrow(py);
            let _ = guard::contain(|| {
                events.span_end(
                    py,
                    id.serial(),
                    completion,
                    crate::event_queue::monotonic_nanos(),
                );
            });
        }
    }
    /// Stop, expiry or shutdown from any thread: the span ends; its context stays until the
    /// frame exits.
    fn span_close(&self, py: Python<'_>, id: InvocationId, reason: &str) {
        if let Some(events) = &self.native_events {
            let completion = match reason {
                "expired" => crate::spans::table::EXPIRED,
                "shutdown" => crate::spans::table::SHUTDOWN,
                _ => crate::spans::table::STOPPED,
            };
            let _ = guard::contain(|| {
                events.borrow(py).span_close(
                    id.serial(),
                    completion,
                    crate::event_queue::monotonic_nanos(),
                );
            });
        }
    }
    /// Suppression stops selected reads and authored outputs, not terminal cleanup. Frame
    /// addresses can be reused as soon as this callback returns, so never retain this pair.
    /// A callback inside SDK-suppressed work captures nothing, but still settles what is
    /// tracked for its frame: a terminal ends it, and a start proves it belongs to a frame
    /// that is gone, whose address this one reuses.
    fn abandon_terminal(&self, py: Python<'_>, code_id: usize, event: Event) -> PyResult<()> {
        if !matches!(event, Event::Enter | Event::Return | Event::Unwind)
            || !self.lock().tracked_codes.contains_key(&code_id)
        {
            return Ok(());
        }
        let frame = FrameRef::current(py)
            .and_then(FrameRef::identity)
            .filter(|frame| crate::rewrites::identity(py, frame.code) == code_id)
            .ok_or_else(|| refusal("capture_failed"))?;
        if event == Event::Enter {
            self.close_stale(py, frame);
            return Ok(());
        }
        let entries = self
            .lock()
            .invocations
            .get(&frame)
            .cloned()
            .unwrap_or_default();
        for (id, meta) in entries {
            let outcome = self.table.complete(id);
            self.lock().forget(id, &meta);
            self.finish_without_capture(py, id, &meta, outcome);
        }
        Ok(())
    }
    fn capture(
        &self,
        py: Python<'_>,
        code: &Bound<'_, PyAny>,
        event: Event,
        value: Option<&Bound<'_, PyAny>>,
        point: Option<&str>,
    ) -> PyResult<()> {
        if !self.owns_process() {
            return Ok(());
        }
        let code_id = crate::rewrites::identity(py, code.as_ptr() as usize);
        // PY_UNWIND is global: no clock scan or frame materialization for unrelated code.
        let relevant = {
            let state = self.lock();
            state.index.get(&code_id).is_some_and(|bindings| {
                // A pending overlay deadline can replace these bindings with alternatives that
                // select a different event, such as a paired baseline that needs this entry.
                // Until that deadline is settled, every hook on bound code runs the expiry scan.
                state.next_expiry.is_some()
                    || bindings.iter().any(|binding| {
                        binding
                            .boundary
                            .plan
                            .triggers
                            .iter()
                            .any(|trigger| trigger.event == event)
                    })
            }) || state.tracked_codes.contains_key(&code_id)
        };
        if !relevant {
            return Ok(());
        }
        if event == Event::Enter {
            // Before any gate: a disarmed, suppressed or refused start still proves that an
            // entry tracked under this frame identity belongs to a frame that is gone.
            if let Some(frame) = FrameRef::current(py).and_then(FrameRef::identity) {
                if crate::rewrites::identity(py, frame.code) == code_id {
                    self.close_stale(py, frame);
                }
            }
            if self.cancelled.load(Ordering::Acquire) {
                return Ok(());
            }
        }
        // This SDK-owned policy checks OTel suppression and Temporal workflow context before
        // any selected read, read natively with no Python call (`policy_native.rs`).
        let allowed = self.capture_permitted(py);
        if !self.owns_process() {
            return Ok(());
        }
        if !allowed {
            return self.abandon_terminal(py, code_id, event);
        }
        self.expire_inner(py);
        let frame = FrameRef::current(py)
            .and_then(FrameRef::identity)
            .ok_or_else(|| refusal("capture_failed"))?;
        if crate::rewrites::identity(py, frame.code) != code_id {
            return Err(refusal("capture_failed"));
        }
        let mut span_terminal = None;
        if matches!(event, Event::Return | Event::Unwind) {
            let entries = self
                .lock()
                .invocations
                .get(&frame)
                .cloned()
                .unwrap_or_default();
            for (id, meta) in entries {
                // Expiry may close this invocation, but its terminal still owns cleanup.
                let allowed = self.owner_open_after_expiry(py, &meta.binding.owner);
                if !self.owns_process() {
                    return Ok(());
                }
                // Commit before any terminal selected read or consumer call. A stop that runs
                // from a consumer cannot revoke this completed invocation's evidence.
                let outcome = self.table.complete(id);
                self.lock().forget(id, &meta);
                if !allowed {
                    self.finish_without_capture(py, id, &meta, outcome);
                    continue;
                }
                if let TerminalOutcome::Completed(completed) = outcome {
                    let binding = &meta.binding;
                    let trigger = binding
                        .boundary
                        .plan
                        .triggers
                        .iter()
                        .find(|t| t.event == event)
                        .ok_or_else(|| refusal("invalid_plan"))?;
                    let inputs = TriggerInputs {
                        start: Some(&completed.slots),
                        elapsed_ns: Some(
                            self.monotonic.now_ns().saturating_sub(completed.started_ns),
                        ),
                    };
                    let capture = self.read(py, binding, trigger, value, inputs).map(|v| v.0);
                    if binding.boundary.plan.creates_span {
                        span_terminal = Some((id, Arc::clone(&meta), capture));
                    } else if capture.is_none() {
                        self.send(
                            py,
                            binding,
                            Some((id, Arc::clone(&meta.stopped))),
                            "cleanup",
                            Some("capture_failed"),
                            None,
                        );
                    } else {
                        self.send(
                            py,
                            binding,
                            Some((id, Arc::clone(&meta.stopped))),
                            "complete",
                            None,
                            capture,
                        );
                    }
                } else {
                    self.finish_without_capture(py, id, &meta, outcome);
                }
            }
        }
        let current = self.lock().index.get(&code_id).cloned().unwrap_or_default();
        for binding in current {
            if binding.boundary.plan.interior.as_deref() != point {
                continue;
            }
            let Some(trigger) = binding
                .boundary
                .plan
                .triggers
                .iter()
                .find(|t| t.event == event)
            else {
                continue;
            };
            // A preceding contributor's consumer may publish, stop or expire this contributor.
            if !self.owner_open_after_expiry(py, &binding.owner) {
                continue;
            }
            let eligible = self
                .lock()
                .index
                .get(&code_id)
                .is_some_and(|items| items.iter().any(|item| Arc::ptr_eq(item, &binding)));
            if !eligible || self.cancelled.load(Ordering::Acquire) {
                continue;
            }
            if binding.boundary.plan.start.is_some() {
                if event != Event::Enter {
                    continue;
                }
                let span_context =
                    binding.boundary.yields_context && binding.boundary.plan.creates_span;
                let meta = Arc::new(Invocation {
                    binding: Arc::clone(&binding),
                    frame,
                    physical_code: code.clone().unbind(),
                    stopped: Arc::new(AtomicBool::new(false)),
                    stop_reason: AtomicU8::new(0),
                    span_context,
                    active: AtomicBool::new(span_context),
                    finished: AtomicBool::new(false),
                    owner: binding
                        .boundary
                        .suspending
                        .then(|| FrameRef::current(py).and_then(|frame| frame.owner(py)))
                        .flatten(),
                });
                let Ok(reservation) = self.table.reserve(Arc::clone(&meta)) else {
                    continue;
                };
                let started = self.monotonic.now_ns();
                let Some((capture, saved)) =
                    self.read(py, &binding, trigger, value, TriggerInputs::default())
                else {
                    continue;
                };
                if capture.gate != "passed" {
                    continue;
                }
                let Some(saved) = saved else {
                    continue;
                };
                let charge = std::mem::size_of::<Invocation>()
                    .saturating_add(std::mem::size_of::<(usize, usize, AtomicBool)>())
                    .saturating_add(binding.owner.bytes());
                let cleanup = if binding.boundary.plan.creates_span {
                    CleanupObligation::ContextRestore
                } else {
                    CleanupObligation::None
                };
                if let Ok(id) = reservation.commit(saved, charge, started, cleanup) {
                    {
                        self.lock().admit(frame, code_id, id, &meta);
                    }
                    self.send(
                        py,
                        &binding,
                        Some((id, Arc::clone(&meta.stopped))),
                        "started",
                        None,
                        Some(capture),
                    );
                }
            } else {
                let Some((capture, _)) =
                    self.read(py, &binding, trigger, value, TriggerInputs::default())
                else {
                    continue;
                };
                self.send(py, &binding, None, "point", None, Some(capture));
            }
        }
        // Independent return/unwind annotations still see the invocation's current span.
        if let Some((id, meta, capture)) = span_terminal {
            self.send(
                py,
                &meta.binding,
                Some((id, Arc::clone(&meta.stopped))),
                "complete",
                None,
                capture,
            );
            // After the definition's other end outputs: the span ends and its context resets.
            self.span_end(py, id, crate::spans::table::ENDED);
        }
        Ok(())
    }
    /// Code that needs physical hooks: prepared, active and admitted, in both its original and
    /// installed physical forms. `yielding` keeps only span pairs that give their context back at item yields.
    fn hooked_codes(&self, py: Python<'_>, yielding: bool) -> Vec<Py<PyAny>> {
        if !self.owns_process() {
            return Vec::new();
        }
        let state = self.lock();
        let wanted = |binding: &Binding| {
            !yielding || (binding.boundary.yields_context && binding.boundary.plan.creates_span)
        };
        let physical = self.rewritten_physical(py, &bindings_where(&state, wanted));
        codes_where(py, &state, &physical, wanted)
    }
    /// The code now on the function of each binding whose original code has a live rewrite,
    /// keyed by that original's address and then by target and generation: two functions can
    /// share one original code object (one module's code run into two namespaces), and only one
    /// of them may be rewritten. Only these can run code other than their original, which is
    /// hooked anyway, so the look reads just their namespaces, each target once however many
    /// bindings or admitted calls share it, under one discovery budget per target.
    fn rewritten_physical(&self, py: Python<'_>, bindings: &[&Binding]) -> RewrittenPhysical {
        if bindings.is_empty() {
            return HashMap::new();
        }
        let rewritten = crate::rewrites::rewritten_originals(py);
        let mut seen = HashSet::new();
        let looked: Vec<&Binding> = bindings
            .iter()
            .copied()
            .filter(|b| {
                rewritten.contains(&(b.boundary.code.as_ptr() as usize))
                    && seen.insert((
                        b.boundary.plan.module.as_str(),
                        b.boundary.plan.symbol.as_str(),
                        b.boundary.generation,
                    ))
            })
            .collect();
        if looked.is_empty() {
            return HashMap::new();
        }
        let targets: Vec<_> = looked
            .iter()
            .map(|b| Target {
                module: &b.boundary.plan.module,
                symbol: &b.boundary.plan.symbol,
            })
            .collect();
        let expected: Vec<_> = looked.iter().map(|b| b.boundary.generation).collect();
        let mut physical: RewrittenPhysical = HashMap::new();
        for (b, code) in looked.iter().zip(targets::physical_codes(
            py,
            self.layout,
            &targets,
            &expected,
        )) {
            if let Some(code) = code {
                physical
                    .entry(b.boundary.code.as_ptr() as usize)
                    .or_default()
                    .push((
                        b.boundary.plan.module.clone(),
                        b.boundary.plan.symbol.clone(),
                        b.boundary.generation,
                        code,
                    ));
            }
        }
        physical
    }
    /// A frame object's address can be reused once its generator is freed. CPython frees a
    /// generator that ignored `GeneratorExit` with no return or unwind event, so an entry still
    /// tracked when the same frame identity starts again belongs to a frame that is gone.
    fn close_stale(&self, py: Python<'_>, frame: FrameIdentity) {
        let stale = self.lock().invocations.get(&frame).cloned();
        for (id, meta) in stale.into_iter().flatten() {
            self.close_gone(py, id, &meta);
        }
    }
    /// Retire an invocation whose frame is gone. No terminal read is possible, so its span
    /// ends incomplete and its output state is released.
    fn close_gone(&self, py: Python<'_>, id: InvocationId, meta: &Arc<Invocation>) {
        let outcome = self.table.complete(id);
        self.lock().forget(id, meta);
        // A terminal that won the race already owns this invocation's outcome.
        if !matches!(outcome, TerminalOutcome::Stale) {
            meta.stop_reason
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .ok();
            meta.stopped.store(true, Ordering::Release);
            self.send(
                py,
                &meta.binding,
                Some((id, Arc::clone(&meta.stopped))),
                "cleanup",
                Some("stopped"),
                None,
            );
        }
        if meta.binding.boundary.plan.creates_span {
            if let Some(events) = &self.native_events {
                let _ = guard::contain(|| {
                    events
                        .borrow(py)
                        .span_forget(id.serial(), crate::event_queue::monotonic_nanos());
                });
            }
        }
    }
    /// Whether the generator, coroutine or async generator that owned this invocation's frame
    /// was collected, or is alive with its frame cleared. A terminal event retires the entry
    /// before CPython clears the frame, so anything still tracked here ended without one.
    fn frame_gone(py: Python<'_>, meta: &Invocation) -> bool {
        let Some(owner) = &meta.owner else {
            return false;
        };
        let Ok(weak) = owner.bind(py).cast::<pyo3::types::PyWeakrefReference>() else {
            return false;
        };
        let Some(owner) = weak.upgrade() else {
            return true;
        };
        // These three builtin types can't be subclassed. Each getter reads the stored frame
        // state and raises no audit event, unlike the `*_frame` getters, which a host hook
        // may refuse. A frame that is neither suspended nor executing has ended; while a
        // throw or close is being delegated CPython marks it executing.
        let prefix = match owner
            .get_type()
            .name()
            .ok()
            .as_ref()
            .and_then(|n| n.to_str().ok())
        {
            Some("generator") => "gi",
            Some("coroutine") => "cr",
            Some("async_generator") => "ag",
            _ => return false,
        };
        let state = |name: &str| -> Option<bool> {
            owner
                .getattr(format!("{prefix}_{name}"))
                .ok()?
                .extract()
                .ok()
        };
        // A failed read never counts as ended: that would retire a live frame.
        matches!(
            (state("suspended"), state("running")),
            (Some(false), Some(false))
        )
    }
    /// What `commit` proves before publishing a prepared change: the code each binding found is
    /// still the code at its target, in the same context-manager form and physical rewrite.
    fn commit_checks(
        &self,
        py: Python<'_>,
        prepared: &Prepared,
        expected_codes: Option<&[(Py<PyCode>, Py<PyCode>)]>,
    ) -> bool {
        let targets: Vec<_> = prepared
            .bindings
            .iter()
            .map(|b| Target {
                module: &b.boundary.plan.module,
                symbol: &b.boundary.plan.symbol,
            })
            .collect();
        let expected: Vec<_> = prepared
            .bindings
            .iter()
            .map(|b| b.boundary.generation)
            .collect();
        // The code generation alone doesn't show a context manager rebound to the bare
        // generator it wraps, or the reverse. Its yield would be treated the wrong way. The exact
        // physical rewrite is rechecked in the same look, after every mask/audit callback and
        // expiry consumer: no Python executes between this proof and logical publication.
        let Some(selected) = targets::selected_with_physical(py, self.layout, &targets, &expected)
        else {
            return false;
        };
        if prepared
            .bindings
            .iter()
            .zip(&selected)
            .any(|(binding, (_, manager, _))| binding.boundary.manager != *manager)
        {
            return false;
        }
        let physical: Vec<_> = selected.iter().map(|(_, _, physical)| physical).collect();
        for (binding, installed) in prepared.bindings.iter().zip(physical) {
            let required = expected_codes.and_then(|pairs| {
                pairs
                    .iter()
                    .find(|(original, _)| original.as_ptr() == binding.boundary.code.as_ptr())
            });
            if let Some((_, rewritten)) = required {
                if rewritten.as_ptr() != installed.as_ptr() {
                    return false;
                }
            } else if binding.boundary.plan.interior.is_some() {
                return false;
            }
        }
        true
    }
    fn dispatch(
        &self,
        py: Python<'_>,
        code: &Bound<'_, PyAny>,
        event: Event,
        value: Option<&Bound<'_, PyAny>>,
        point: Option<&str>,
    ) {
        // Check before TLS, clocks or locks, including callbacks in earlier child fork hooks.
        if !self.owns_process() {
            // Explicit child init may retain only Context-token cleanup on the already
            // installed return/unwind masks. Never touch parent capture state or values.
            let cleanup =
                self.child_cleanup_generation.load(Ordering::Acquire) == crate::fork::generation();
            // Entry, return and point hooks are set only on bound code, so each is a refused
            // capture, unless this child initialized its own lifecycle and kept these hooks for
            // cleanup alone. PY_UNWIND is global: without this owner's index, which sits behind
            // a lock a parent thread may have held at fork, an unwind cannot be told apart from
            // one in unrelated code, so it is not counted.
            if !cleanup && event != Event::Unwind {
                crate::fork::refuse_unarmed();
            }
            if cleanup && matches!(event, Event::Return | Event::Unwind) {
                let Some(_callback) = CallbackGuard::enter() else {
                    return;
                };
                if let Some(cleanup) = &self.child_cleanup {
                    let result = guard::contain(|| -> PyResult<()> {
                        let callbacks = cleanup.bind(py);
                        if callbacks.get_item(0)?.call0()?.is_truthy()? {
                            self.child_cleanup_generation.store(0, Ordering::Release);
                            callbacks.set_item(0, py.None())?;
                        }
                        Ok(())
                    });
                    if !consumed(py, result) {
                        self.faults.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            return;
        }
        let Some(_callback) = CallbackGuard::enter() else {
            if !matches!(
                guard::contain(|| self.abandon_terminal(
                    py,
                    crate::rewrites::identity(py, code.as_ptr() as usize),
                    event
                )),
                Ok(Ok(()))
            ) {
                self.faults.fetch_add(1, Ordering::Relaxed);
            }
            return;
        };
        if !matches!(
            guard::contain(|| self.capture(py, code, event, value, point)),
            Ok(Ok(()))
        ) {
            self.faults.fetch_add(1, Ordering::Relaxed);
        }
    }
}

#[pymethods]
impl LifecycleMonitor {
    #[new]
    #[allow(clippy::too_many_arguments)] // Preserve the existing positional internal constructor.
    #[pyo3(signature = (sink, max_entries, max_bytes, max_observations, max_plan_bytes, capture_allowed=None, native_events=None))]
    fn new(
        py: Python<'_>,
        sink: Py<PyAny>,
        max_entries: usize,
        max_bytes: usize,
        max_observations: usize,
        max_plan_bytes: usize,
        capture_allowed: Option<Py<PyAny>>,
        native_events: Option<Py<ObservationEvents>>,
    ) -> PyResult<Self> {
        guard::contain(|| {
            let layout = verified_layout(py).map_err(|_| refusal("unsupported_capability"))?;
            // A forked child could not tell this owner's state from its parent's.
            if !crate::fork::guarded() {
                return Err(refusal("unsupported_capability"));
            }
            if max_observations == 0
                || max_observations > 10_000
                || max_entries == 0
                || max_bytes == 0
                || max_plan_bytes == 0
            {
                return Err(refusal("invalid_plan"));
            }
            Ok(Self {
                armed: crate::fork::generation(),
                child_cleanup_generation: AtomicU64::new(0),
                child_cleanup: Some(PyList::new(py, [py.None()])?.unbind()),
                state: Mutex::new(State::default()),
                table: InvocationTable::new(TrackingLimits {
                    max_entries,
                    max_bytes,
                }),
                sink: Some(sink),
                capture_allowed,
                native_events,
                layout,
                monotonic: MonotonicClock::new(),
                elapsed: SuspendAwareClock::new().ok(),
                cancelled: AtomicBool::new(false),
                faults: AtomicU64::new(0),
                shutdown_deadline: AtomicU64::new(u64::MAX),
                shutdown_closed: AtomicU64::new(0),
                shutdown_notified: AtomicU64::new(0),
                shutdown_abandoned: AtomicU64::new(0),
                shutdown_unknown: AtomicU64::new(0),
                in_flight: AtomicU64::new(0),
                max_observations,
                max_plan_bytes,
                native_policy: crate::policy_native::NativePolicy::default(),
                #[cfg(feature = "adapter-test-surface")]
                test_now: AtomicU64::new(0),
                #[cfg(feature = "adapter-test-surface")]
                fail_next: AtomicBool::new(false),
            })
        })
        .unwrap_or_else(|_| Err(refusal("install_failed")))
    }
    fn request_time_ns(&self) -> Option<u64> {
        self.owns_process()
            .then(|| self.elapsed.map(|_| self.now()))
            .flatten()
    }

    fn retain_fork_cleanup(&self, py: Python<'_>, consumer: Py<PyAny>) -> PyResult<()> {
        if self.owns_process() || !consumer.bind(py).is_callable() {
            return Err(refusal("invalid_plan"));
        }
        let callbacks = self
            .child_cleanup
            .as_ref()
            .ok_or_else(|| refusal("install_failed"))?;
        // Python's GIL protects the single owned callback slot. No inherited Rust
        // lock is acquired, including when another parent thread held one at fork.
        callbacks.bind(py).set_item(0, consumer)?;
        self.child_cleanup_generation
            .store(crate::fork::generation(), Ordering::Release);
        Ok(())
    }

    /// Receive valid policy before resolving code. Failed staging must not postpone fences or
    /// continue admission under a removed definition. Newest request generation wins.
    ///
    /// `requests` holds every membership of each observation it names, in priority order; those
    /// observations' desired memberships are replaced, the ones in `removed` are dropped, and
    /// every other observation keeps what it has. With `replace`, or in a new scope, nothing else
    /// is desired. Only the named observations' targets are resolved and only their bindings are
    /// prepared, so a change costs its own size, not the installed set's.
    #[allow(clippy::too_many_arguments)]
    #[pyo3(signature = (generation, revision, scope, policy, requests, expiries, replace=true, removed=Vec::new()))]
    fn prepare(
        &self,
        py: Python<'_>,
        generation: u64,
        revision: u64,
        scope: String,
        policy: u64,
        requests: PreparedRequests<'_>,
        expiries: Vec<RawExpiry>,
        replace: bool,
        removed: Vec<String>,
    ) -> PyResult<u64> {
        // Shared either way until the checks below accept them: only then is each enabled plan
        // copied for its binding. Native's requests are taken, so a preparation consumes them,
        // even one refused.
        let mut publishing = 0;
        let mut metadata = None;
        let mut given: Vec<Option<SelectedCode>> = Vec::new();
        let requests: Vec<(SharedPlan, (usize, u32), RawOwner)> = match requests {
            PreparedRequests::Native(requests) => {
                publishing = requests.get().publishing;
                let native = requests.get().take().map_or_else(Vec::new, |batch| {
                    given = batch.codes;
                    metadata = Some(batch.metadata);
                    batch.requests
                });
                native
                    .into_iter()
                    .map(|(plan, code, owner)| (SharedPlan::Native(plan), code, owner))
                    .collect()
            }
            PreparedRequests::Python(requests) => requests
                .into_iter()
                .map(|(plan, code, owner)| (SharedPlan::Python(plan), code, owner))
                .collect(),
        };
        let result = (|| {
            if !self.owns_process() {
                return Err(refusal("started_before_fork"));
            }
            let _suppression = CallbackGuard::suppress();
            guard::contain(|| {
                if self.cancelled.load(Ordering::Acquire)
                    || generation == 0
                    || scope.is_empty()
                    || scope.len() > 4096
                {
                    return Err(refusal("superseded"));
                }
                if requests.len() > self.max_observations.saturating_mul(4)
                    || expiries.len() > self.max_observations
                    || removed.len() > self.max_observations
                {
                    return Err(refusal("capacity_rejected"));
                }
                let RequestMetadata {
                    owners,
                    changed,
                    positions,
                    identities,
                    mut interiors,
                    sizes,
                } = metadata
                    .unwrap_or_else(|| {
                        RequestMetadata::build(
                            requests
                                .iter()
                                .map(|(plan, code, raw)| (plan.get(), *code, raw)),
                        )
                    })
                    .map_err(refusal)?;
                let removed: HashSet<String> = removed
                    .into_iter()
                    .filter(|id| !positions.contains_key(id))
                    .collect();
                let mut updates = HashMap::new();
                for (id, expiry_generation, started, expires, server) in expiries {
                    if id.is_empty() || id.len() > 4096 || updates.contains_key(&id) {
                        return Err(refusal("invalid_plan"));
                    }
                    if self.elapsed.is_none() {
                        return Err(refusal("unsupported_capability"));
                    }
                    updates.insert(
                        id,
                        ExpiryDeadline::from_server_times(
                            expiry_generation,
                            started,
                            expires,
                            server,
                        ),
                    );
                }
                if owners.iter().any(|(owner, _)| {
                    owner
                        .overlay
                        .as_ref()
                        .is_some_and(|id| !updates.contains_key(id))
                }) {
                    return Err(refusal("invalid_plan"));
                }
                let received_generation = self.lock().desired_generation;
                let (old_pending, fences_full, cleared) = loop {
                    let mut state = self.lock();
                    state.reserve(publishing.min(self.max_observations));
                    if self.cancelled.load(Ordering::Acquire)
                        || state.desired_generation != received_generation
                        || generation <= state.desired_generation
                        || policy < state.policy
                        || (scope == state.scope && revision < state.desired_revision)
                    {
                        return Err(refusal("superseded"));
                    }
                    // Close old work before applying extensions. Consumers can advance time or
                    // publish a newer request, so recheck both after every notification batch.
                    // Each pass closes at least one retained owner; any prepare that could reopen
                    // one supersedes this request. No Python runs between the final check and
                    // applying extensions under this lock.
                    let expired = state.expire(self.now());
                    if !expired.is_empty() {
                        drop(state);
                        self.stop_expired(py, &expired);
                        continue;
                    }
                    let same_scope = state.scope == scope;
                    let cleared = replace || !same_scope;
                    // Every membership token belongs to one observation of the resulting set.
                    if !cleared
                        && owners.iter().any(|(owner, _)| {
                            state
                                .memberships
                                .get(&owner.membership)
                                .is_some_and(|other| {
                                    !positions.contains_key(other) && !removed.contains(other)
                                })
                        })
                    {
                        return Err(refusal("invalid_plan"));
                    }
                    // What stays desired besides this change, without scanning what isn't named.
                    let kept = if cleared {
                        0
                    } else {
                        let named = positions
                            .keys()
                            .chain(&removed)
                            .filter(|id| state.desired.contains_key(*id))
                            .count();
                        state.desired.len().saturating_sub(named)
                    };
                    if kept.saturating_add(changed.len()) > self.max_observations {
                        return Err(refusal("capacity_rejected"));
                    }
                    let fences_full = if same_scope {
                        if owners.iter().any(|(owner, _)| {
                            state
                                .stop_fences
                                .get(&(owner.observation.clone(), owner.incarnation.clone()))
                                .is_some_and(|serial| *serial > owner.stop_serial)
                        }) || updates.iter().any(|(id, update)| {
                            state
                                .overlays
                                .get(id)
                                .is_some_and(|old| old.deadline.generation() > update.generation())
                        }) {
                            return Err(refusal("superseded"));
                        }
                        let new_identities = identities
                            .iter()
                            .filter(|(id, (inc, _, _))| {
                                !state
                                    .stop_fences
                                    .contains_key(&((*id).clone(), inc.clone()))
                            })
                            .count();
                        let new_owners = updates
                            .keys()
                            .filter(|id| !state.overlays.contains_key(*id))
                            .count();
                        state.stop_fences.len().saturating_add(new_identities)
                            > self.max_observations
                            || state.overlays.len().saturating_add(new_owners)
                                > self.max_observations
                    } else {
                        // The old scope is retired below before any replacement can admit.
                        state.stop_fences.clear();
                        state.overlays.clear();
                        false
                    };
                    for (id, (incarnation, serial, _)) in &identities {
                        let key = (id.clone(), incarnation.clone());
                        if !fences_full || state.stop_fences.contains_key(&key) {
                            state.stop_fences.insert(key, *serial);
                        }
                    }
                    // Overlays that open or close here change what their observations dispatch.
                    let mut flipped: HashSet<String> = HashSet::new();
                    for (id, update) in &updates {
                        let before = state.overlays.get(id).map(|old| old.closed);
                        let value = if let Some(old) = state.overlays.get(id) {
                            Overlay {
                                deadline: old.deadline.reconcile(*update),
                                closed: old.closed
                                    && update.generation() <= old.deadline.generation(),
                            }
                        } else {
                            if fences_full {
                                continue;
                            }
                            Overlay {
                                deadline: *update,
                                closed: false,
                            }
                        };
                        if before != Some(value.closed) {
                            flipped.insert(id.clone());
                        }
                        state.overlays.insert(id.clone(), value);
                    }
                    state.desired_generation = generation;
                    state.desired_revision = revision;
                    state.policy = policy;
                    state.scope = scope.clone();
                    let mut touched: Vec<String> = Vec::new();
                    if cleared {
                        state.desired.clear();
                        state.memberships.clear();
                        state.interiors.clear();
                        let installed: Vec<String> = state.active.keys().cloned().collect();
                        state.undesired.extend(installed);
                    } else {
                        for id in removed.iter().chain(changed.iter().map(|(id, _)| id)) {
                            if state.active.contains_key(id) {
                                state.undesired.insert(id.clone());
                            }
                            if let Some(old) = state.desired.remove(id) {
                                for (owner, _) in old {
                                    state.memberships.remove(&owner.membership);
                                }
                            }
                            state.interiors.remove(id);
                            touched.push(id.clone());
                        }
                    }
                    for (id, list) in &changed {
                        for (owner, _) in list {
                            state
                                .memberships
                                .insert(owner.membership.clone(), id.clone());
                        }
                        state.desired.insert(id.clone(), list.clone());
                    }
                    // Taken once: the loop only goes round again before the desired set changes.
                    state.interiors.extend(std::mem::take(&mut interiors));
                    // A membership no longer desired leaves dispatch now, before the replacement
                    // is resolved, as the fence above requires.
                    if cleared {
                        state.refresh_all();
                    } else {
                        // Only overlays that opened or closed change what is chosen elsewhere.
                        if !flipped.is_empty() {
                            state.refresh_overlays(&flipped);
                        }
                        state.refresh(&touched);
                        state.next_expiry();
                    }
                    break (state.take_pending(), fences_full, cleared);
                };
                drop(old_pending);
                // No locks while emitting incomplete outcomes. Reentrant updates can supersede this prepare.
                self.stop_matching(
                    py,
                    |inv| {
                        let old = &inv.binding;
                        // Dropping a pending code reference can run a finalizer that installs
                        // newer work. This request still fences older work, even if a newer
                        // snapshot omits it, but cannot stop that newer generation's invocations.
                        old.generation < generation
                            && (old.scope != scope
                                || owners.iter().any(|(new, _)| {
                                    new.observation == old.owner.observation
                                        && (new.incarnation != old.owner.incarnation
                                            || new.stop_serial > old.owner.stop_serial
                                            || !new.enabled)
                                }))
                    },
                    "stopped",
                );
                self.expire_inner(py);
                // Refusing unseen identities cannot defer a valid stop/incarnation change for
                // existing work. Apply those fences and suspend changed admissions first, while
                // retaining no new registry entries beyond either bound.
                if fences_full {
                    return Err(refusal("capacity_rejected"));
                }
                let mut given = given.into_iter();
                let live: Vec<_> = requests
                    .into_iter()
                    .zip(owners)
                    .map(|request| (request, given.next().flatten()))
                    .filter(|((_, (owner, _)), _)| owner.enabled)
                    .collect();
                // Check storage before cloning prepared plans. Active and admitted old bindings share
                // one allowance with staging; refusing a replacement never evicts old invocations.
                let retained = self.lock().plan_bytes();
                let mut sizes = sizes;
                let mut requested = 0usize;
                for size in &mut sizes {
                    *size = size.saturating_add(scope.len());
                    requested = requested.saturating_add(*size);
                }
                if retained.saturating_add(requested) > self.max_plan_bytes {
                    return Err(refusal("capacity_rejected"));
                }
                let mut plans: Vec<BoundaryPlan> = Vec::with_capacity(live.len());
                let mut live_owned = Vec::with_capacity(live.len());
                let mut selected: Vec<Option<SelectedCode>> = Vec::with_capacity(live.len());
                for (((plan, code, raw), owner), code_given) in live {
                    plans.push(plan.into_owned());
                    live_owned.push(((code, raw), owner));
                    selected.push(code_given);
                }
                let live = live_owned;
                let targets: Vec<_> = plans
                    .iter()
                    .map(|plan| Target {
                        module: &plan.module,
                        symbol: &plan.symbol,
                    })
                    .collect();
                let expected: Vec<_> = live.iter().map(|(_, (_, code))| *code).collect();
                // The codes the installer took from discovery's watch, each still exactly the
                // selected one, when it has every one; else each target looked up again.
                let codes = if selected.iter().all(Option::is_some) {
                    selected.into_iter().flatten().collect()
                } else {
                    #[cfg(feature = "adapter-test-surface")]
                    PREPARE_LOOKUPS.fetch_add(1, Ordering::Relaxed);
                    targets::selected_targets(py, self.layout, &targets, &expected)
                        .ok_or_else(|| refusal("code_changed"))?
                };
                let first = self.lock().next_order;
                let mut bindings = Vec::new();
                for (index, (((plan, (code, manager)), (_, (owner, expected))), bytes)) in plans
                    .into_iter()
                    .zip(codes)
                    .zip(live)
                    .zip(sizes)
                    .enumerate()
                {
                    bindings.push(Arc::new(Binding {
                        boundary: Boundary::prepare(
                            self.layout,
                            plan,
                            expected,
                            code,
                            Some(manager),
                        )?,
                        owner,
                        scope: scope.clone(),
                        generation,
                        index,
                        bytes,
                        order: first.saturating_add(index as u64),
                        retired: AtomicBool::new(false),
                    }));
                }
                let mut state = self.lock();
                if self.cancelled.load(Ordering::Acquire)
                    || state.desired_generation != generation
                    || state.policy != policy
                {
                    return Err(refusal("superseded"));
                }
                state.next_order = first.saturating_add(bindings.len() as u64);
                for binding in &bindings {
                    state.hook_binding(binding, true);
                }
                // What the bindings themselves are charged, which retiring them gives back.
                let bytes = bindings
                    .iter()
                    .fold(0usize, |total, binding| total.saturating_add(binding.bytes));
                state.pending = Some(Prepared {
                    generation,
                    policy,
                    revision,
                    bytes,
                    bindings,
                    observations: changed.into_iter().map(|(id, _)| id).collect(),
                    removed: removed.into_iter().collect(),
                    replace: cleared,
                });
                Ok(generation)
            })
            .unwrap_or_else(|_| Err(refusal("install_failed")))
        })();
        crate::host_interrupt::hand_back(py, None)?;
        result
    }
    fn release(&self, generation: u64) {
        if !self.owns_process() {
            return;
        }
        let _suppression = CallbackGuard::suppress();
        let old = {
            let mut state = self.lock();
            if state
                .pending
                .as_ref()
                .is_some_and(|p| p.generation == generation)
            {
                state.take_pending()
            } else {
                None
            }
        };
        drop(old);
    }
    /// Physical Installation calls this before the first logical publication.
    fn activate(&self) -> bool {
        self.owns_process() && !self.cancelled.load(Ordering::Acquire)
    }
    #[pyo3(signature = (generation, expected_codes=None))]
    fn commit(
        &self,
        py: Python<'_>,
        generation: u64,
        expected_codes: Option<Vec<(Py<PyCode>, Py<PyCode>)>>,
    ) -> PyResult<bool> {
        // What a consumer kept for the host is handed back once the capture guard is gone,
        // as a hook's callback would (`host_interrupt`).
        let value = (|| {
            if !self.owns_process() {
                return false;
            }
            let _suppression = CallbackGuard::suppress();
            guard::contain(|| {
                self.expire_inner(py);
                let prepared = {
                    let mut state = self.lock();
                    if self.cancelled.load(Ordering::Acquire)
                        || state.desired_generation != generation
                        || !state
                            .pending
                            .as_ref()
                            .is_some_and(|p| p.generation == generation && p.policy == state.policy)
                    {
                        return false;
                    }
                    state.pending.take()
                };
                let Some(prepared) = prepared else {
                    return false;
                };
                // A change that fails its checks gives back the hooks `prepare` counted for it.
                let checked =
                    guard::contain(|| self.commit_checks(py, &prepared, expected_codes.as_deref()))
                        .unwrap_or(false);
                if !checked {
                    let mut state = self.lock();
                    for binding in &prepared.bindings {
                        state.hook_binding(binding, false);
                    }
                    drop(state);
                    drop(prepared);
                    return false;
                }
                let old = {
                    let mut state = self.lock();
                    state.installed_generation = generation;
                    state.installed_revision = prepared.revision;
                    let Prepared {
                        bindings,
                        observations,
                        removed,
                        replace,
                        bytes,
                        ..
                    } = prepared;
                    let mut old = if replace {
                        state.undesired.clear();
                        state.clear_active()
                    } else {
                        Vec::new()
                    };
                    // What an earlier change took out of the desired set and never activated:
                    // retired now unless something desires it again.
                    let named: HashSet<&String> = removed.iter().chain(&observations).collect();
                    let debts: Vec<String> = std::mem::take(&mut state.undesired)
                        .into_iter()
                        .filter(|id| !named.contains(id))
                        .collect();
                    // Each indebted observation keeps only its bindings still desired in this
                    // scope; the rest are retired.
                    let mut stale = Vec::new();
                    for id in debts {
                        let Some(bindings) = state.active.remove(&id) else {
                            continue;
                        };
                        let (kept, obsolete): (Vec<_>, Vec<_>) = bindings
                            .into_iter()
                            .partition(|b| b.scope == state.scope && state.desires(b));
                        if !obsolete.is_empty() {
                            old.extend(state.retire(obsolete));
                            stale.push(id.clone());
                        }
                        if !kept.is_empty() {
                            state.active.insert(id, kept);
                        }
                    }
                    let mut grouped: HashMap<String, Vec<Arc<Binding>>> = HashMap::new();
                    for binding in bindings {
                        grouped
                            .entry(binding.owner.observation.clone())
                            .or_default()
                            .push(binding);
                    }
                    state.active_bytes = state.active_bytes.saturating_add(bytes);
                    for id in removed.iter().chain(&observations) {
                        if let Some(previous) = state.active.remove(id) {
                            old.extend(state.retire(previous));
                        }
                    }
                    for id in &observations {
                        if let Some(new) = grouped.remove(id) {
                            state.active.insert(id.clone(), new);
                        }
                    }
                    state.refresh(removed.iter().chain(&observations).chain(&stale));
                    old
                };
                drop(old);
                true
            })
            .unwrap_or(false)
        })();
        crate::host_interrupt::hand_back(py, None)?;
        Ok(value)
    }
    /// The physical-mask union contains prepared, active and admitted old code only. Every such
    /// code gets a return hook. It gets an entry hook only when a binding on it needs one: a
    /// pair's start, an entry trigger, or a tracked pair still draining. While any binding
    /// belongs to an overlay, whose deadline may reveal a baseline that needs this entry, every
    /// code keeps its entry hook.
    #[getter]
    fn local_events(&self, py: Python<'_>) -> Vec<(Py<PyAny>, bool, bool)> {
        if !self.owns_process() {
            return Vec::new();
        }
        let state = self.lock();
        // One look serves both lists: the entry hooks are a subset of every binding's.
        let physical = self.rewritten_physical(py, &bindings_where(&state, |_| true));
        let all = codes_where(py, &state, &physical, |_| true);
        let entered: HashSet<usize> = if state.overlaid > 0 {
            all.iter().map(|code| code.as_ptr() as usize).collect()
        } else {
            codes_where(py, &state, &physical, Binding::enters)
                .iter()
                .map(|code| code.as_ptr() as usize)
                .collect()
        };
        all.into_iter()
            .map(|code| {
                let enter = entered.contains(&(code.as_ptr() as usize));
                (code, enter, true)
            })
            .collect()
    }
    /// The interior points of the desired set, as native holds it now: what the code owner
    /// rewrites for. A change takes its interior points in or out when it is prepared, whether
    /// or not it is then activated, and a stop disables them, as with the desired memberships.
    fn desired_interiors(&self) -> Vec<InteriorPoint> {
        if !self.owns_process() {
            return Vec::new();
        }
        let now = self.now();
        let state = self.lock();
        // Open, and not past a deadline nothing has closed yet: expiry runs later, in commit.
        let enabled = |owner: &Owner| {
            state.open(owner)
                && owner.overlay.as_ref().is_none_or(|id| {
                    state
                        .overlays
                        .get(id)
                        .is_some_and(|o| now < o.deadline.deadline_ns())
                })
        };
        state
            .interiors
            .values()
            .flatten()
            .map(|point| {
                (
                    point.module.clone(),
                    point.symbol.clone(),
                    point.selector.clone(),
                    point.code,
                    enabled(&point.owner),
                )
            })
            .collect()
    }
    /// Sets or clears the mask of each code queued since the last synchronization, and nothing
    /// else (see `mask_changes`), through the installer's journal. A code gets its entry hook
    /// only while a binding on it needs one, as `local_events` says in full. Returns why it
    /// stopped short, if it did, and whether a code got yield and resume hooks, which need the
    /// tool's `PY_THROW` too.
    fn apply_mask_changes<'py>(
        &self,
        py: Python<'py>,
        api: &Bound<'py, PyAny>,
        tool: u8,
        journal: &Bound<'py, Journal>,
        check: &Bound<'py, PyAny>,
    ) -> PyResult<(Option<Refusal>, bool)> {
        let changes = self.mask_changes(py);
        let masks = Masks::new(api, tool, journal, check)?;
        let mut yielding_seen = false;
        // Python may already run between two codes' writes (a host wrapper around a mask
        // function), so the GIL is offered between them too, every `HOLD`.
        let mut pacer = crate::installer::Pacer::new();
        for (identity, live, wanted, entering, yielding) in changes {
            pacer.step(py);
            masks.each()?;
            let journaled = masks.journaled(identity)?;
            let known = journaled.is_some();
            let Some(code) = live.map(|live| live.into_bound(py)).or(journaled) else {
                if wanted {
                    // Native found no binding to name a code still needed.
                    return Ok((masks.refuse("install_failed")?, yielding_seen));
                }
                continue;
            };
            if !wanted && !known {
                // Never hooked, so nothing to clear.
                continue;
            }
            let actual = masks.get(&code)?;
            if wanted {
                if let Some(refusal) = masks.adopt(identity, &code, actual)? {
                    return Ok((masks.refuse(refusal)?, yielding_seen));
                }
            }
            let required = if wanted {
                masks.returned
                    | if entering { masks.start } else { 0 }
                    | if yielding { masks.suspension } else { 0 }
            } else {
                0
            };
            if !masks.require(&code, actual, required)? {
                return Ok((masks.refuse("install_failed")?, yielding_seen));
            }
            if wanted {
                yielding_seen |= yielding;
            } else {
                masks.unjournal(identity)?;
            }
        }
        masks.finish()?;
        Ok((None, yielding_seen))
    }
    /// The full synchronization: every code `local_events` names (plus `committed`, rewrites a
    /// failed publication restores, kept with both hooks until a commit prunes them) gets exactly
    /// its mask, and every other journaled code is cleared first, which keeps the journal bounded
    /// even if a host keeps refusing removals. It supersedes the queued changes. Returns why it
    /// stopped short, if it did, and whether any code got yield and resume hooks.
    fn synchronize_masks<'py>(
        &self,
        py: Python<'py>,
        api: &Bound<'py, PyAny>,
        tool: u8,
        journal: &Bound<'py, Journal>,
        check: &Bound<'py, PyAny>,
        committed: Vec<Py<PyAny>>,
    ) -> PyResult<(Option<Refusal>, bool)> {
        self.discard_mask_changes();
        let mut wanted = self.local_events(py);
        let suspending: HashSet<usize> = self
            .suspension_codes(py)
            .iter()
            .map(|code| code.as_ptr() as usize)
            .collect();
        wanted.extend(committed.into_iter().map(|code| (code, true, true)));
        let masks = Masks::new(api, tool, journal, check)?;
        masks.prune(
            &wanted
                .iter()
                .map(|(code, _, _)| code.as_ptr() as usize)
                .collect(),
        )?;
        let mut pacer = crate::installer::Pacer::new();
        for (code, enter, returned) in &wanted {
            pacer.step(py);
            masks.each()?;
            let code = code.bind(py);
            let identity = code.as_ptr() as usize;
            let actual = masks.get(code)?;
            if let Some(refusal) = masks.adopt(identity, code, actual)? {
                return Ok((masks.refuse(refusal)?, false));
            }
            let required = if *enter { masks.start } else { 0 }
                | if *returned { masks.returned } else { 0 }
                | if suspending.contains(&identity) {
                    masks.suspension
                } else {
                    0
                };
            if !masks.require(code, actual, required)? {
                return Ok((masks.refuse("install_failed")?, false));
            }
        }
        masks.finish()?;
        Ok((None, !suspending.is_empty()))
    }
    /// After a commit in a full synchronization: the masks the committed set needs, from
    /// `local_events` again. Staging took the union of the old and new plans, so kept code that
    /// no longer needs an entry hook loses it (a pair replaced by a return-only event would
    /// otherwise keep a hook that only costs its caller; a tracked pair still draining keeps
    /// it), and journaled code nothing needs is cleared.
    fn settle_masks<'py>(
        &self,
        py: Python<'py>,
        api: &Bound<'py, PyAny>,
        tool: u8,
        journal: &Bound<'py, Journal>,
        check: &Bound<'py, PyAny>,
    ) -> PyResult<()> {
        self.discard_mask_changes();
        let wanted = self.local_events(py);
        let masks = Masks::new(api, tool, journal, check)?;
        let mut pacer = crate::installer::Pacer::new();
        for (code, enter, _) in &wanted {
            pacer.step(py);
            if *enter {
                continue;
            }
            masks.each()?;
            let code = code.bind(py);
            let actual = masks.get(code)?;
            if actual & masks.start != 0 {
                masks.set(code, actual & !masks.start)?;
            }
        }
        masks.prune(
            &wanted
                .iter()
                .map(|(code, _, _)| code.as_ptr() as usize)
                .collect(),
        )?;
        masks.finish()
    }
    /// Retire invocations whose suspended frame CPython freed or closed with no return or unwind
    /// event: CPython 3.12.3 and 3.12.4 close or collect a generator suspended outside any `try`
    /// that way, as does any 3.12 for a generator that ignores `GeneratorExit` or an async
    /// generator collected after its loop closed. Returns how many it retired.
    fn sweep(&self, py: Python<'_>) -> PyResult<usize> {
        // What a consumer kept for the host is handed back once the capture guard is gone,
        // as a hook's callback would (`host_interrupt`).
        let value = (|| {
            if !self.owns_process() {
                return 0;
            }
            let _suppression = CallbackGuard::suppress();
            guard::contain(|| {
                let tracked: Vec<_> = self
                    .lock()
                    .invocations
                    .values()
                    .flatten()
                    .filter(|(_, meta)| meta.owner.is_some())
                    .cloned()
                    .collect();
                let mut retired = 0usize;
                for (id, meta) in tracked {
                    if Self::frame_gone(py, &meta) {
                        self.close_gone(py, id, &meta);
                        retired = retired.saturating_add(1);
                    }
                }
                retired
            })
            .unwrap_or(0)
        })();
        crate::host_interrupt::hand_back(py, None)?;
        Ok(value)
    }
    fn on_resume(
        slf: PyRef<'_, Self>,
        py: Python<'_>,
        code: &Bound<'_, PyAny>,
        _offset: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        slf.context(py, code, None);
        crate::host_interrupt::hand_back(py, None)
    }
    fn on_throw(
        slf: PyRef<'_, Self>,
        py: Python<'_>,
        code: &Bound<'_, PyAny>,
        _offset: &Bound<'_, PyAny>,
        exception: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        slf.context(py, code, None);
        crate::host_interrupt::hand_back(py, Some(exception))
    }
    fn on_yield(
        slf: PyRef<'_, Self>,
        py: Python<'_>,
        code: &Bound<'_, PyAny>,
        offset: &Bound<'_, PyAny>,
        _value: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        slf.context(py, code, Some(offset.extract().unwrap_or(usize::MAX)));
        crate::host_interrupt::hand_back(py, None)
    }
    #[getter]
    fn has_unwind(&self) -> bool {
        true
    }
    #[getter]
    fn faults(&self) -> u64 {
        if self.owns_process() {
            self.faults.load(Ordering::Relaxed)
        } else {
            0
        }
    }
    fn stop(
        &self,
        py: Python<'_>,
        observation: String,
        incarnation: String,
        serial: u64,
    ) -> PyResult<usize> {
        // What a consumer kept for the host is handed back once the capture guard is gone,
        // as a hook's callback would (`host_interrupt`).
        let value = (|| {
            if !self.owns_process() {
                return 0;
            }
            let _suppression = CallbackGuard::suppress();
            guard::contain(|| {
                let pending = {
                    let mut state = self.lock();
                    let Some(previous) = state
                        .stop_fences
                        .get_mut(&(observation.clone(), incarnation.clone()))
                    else {
                        return 0;
                    };
                    if serial < *previous {
                        return 0;
                    }
                    *previous = serial;
                    if let Some(owners) = state.desired.get_mut(&observation) {
                        for (owner, _) in owners {
                            if owner.incarnation == incarnation {
                                owner.stop_serial = serial;
                                owner.enabled = false;
                            }
                        }
                    }
                    if let Some(points) = state.interiors.get_mut(&observation) {
                        for point in points {
                            if point.owner.incarnation == incarnation {
                                point.owner.stop_serial = serial;
                                point.owner.enabled = false;
                            }
                        }
                    }
                    state.refresh([&observation]);
                    state.take_pending()
                };
                drop(pending);
                self.stop_matching(
                    py,
                    |inv| {
                        inv.binding.owner.observation == observation
                            && inv.binding.owner.incarnation == incarnation
                            && inv.binding.owner.stop_serial <= serial
                    },
                    "stopped",
                )
            })
            .unwrap_or(0)
        })();
        crate::host_interrupt::hand_back(py, None)?;
        Ok(value)
    }
    fn stop_owner(&self, py: Python<'_>, overlay: String, generation: u64) -> PyResult<usize> {
        // What a consumer kept for the host is handed back once the capture guard is gone,
        // as a hook's callback would (`host_interrupt`).
        let value = (|| {
            if !self.owns_process() {
                return 0;
            }
            let _suppression = CallbackGuard::suppress();
            guard::contain(|| {
                {
                    let mut state = self.lock();
                    let Some(owner) = state.overlays.get_mut(&overlay) else {
                        return 0;
                    };
                    if generation != owner.deadline.generation() {
                        return 0;
                    }
                    owner.closed = true;
                    state.refresh_overlays(&HashSet::from([overlay.clone()]));
                }
                self.stop_matching(
                    py,
                    |inv| inv.binding.owner.overlay.as_ref() == Some(&overlay),
                    "stopped",
                )
            })
            .unwrap_or(0)
        })();
        crate::host_interrupt::hand_back(py, None)?;
        Ok(value)
    }
    fn expire(&self, py: Python<'_>) -> PyResult<usize> {
        // What a consumer kept for the host is handed back once the capture guard is gone,
        // as a hook's callback would (`host_interrupt`).
        let value = (|| {
            if !self.owns_process() {
                return 0;
            }
            let _suppression = CallbackGuard::suppress();
            guard::contain(|| self.expire_inner(py)).unwrap_or(0)
        })();
        crate::host_interrupt::hand_back(py, None)?;
        Ok(value)
    }
    fn snapshot(&self) -> HashMap<&'static str, u64> {
        if !self.owns_process() {
            return HashMap::new();
        }
        let tracking = self.table.snapshot();
        let state = self.lock();
        HashMap::from([
            ("plan_bytes", state.plan_bytes() as u64),
            ("stop_fences", state.stop_fences.len() as u64),
            ("owner_fences", state.overlays.len() as u64),
            ("entries", tracking.entries as u64),
            ("bytes", tracking.bytes as u64),
            ("active", tracking.active as u64),
            ("awaiting_cleanup", tracking.awaiting_cleanup as u64),
            // Tracked invocations of a binding that a later activation replaced: a diagnostic
            // count. A mask follows the hook-change queue (`mask_changes`), not this count: the
            // last such call ending queues its code only if nothing else still needs it hooked.
            (
                "draining",
                state
                    .invocations
                    .values()
                    .flatten()
                    .filter(|(_, inv)| inv.binding.retired.load(Ordering::Acquire))
                    .count() as u64,
            ),
            // Tracked calls running rewritten code; the installer synchronizes in full when this
            // falls with no rewrite live, which is when such code can lose its last user.
            ("rewritten_calls", state.rewritten_calls as u64),
            // Codes whose hook need changed since the installer last took them.
            // A pending overlay-wide change counts too: `mask_changes` expands it lazily.
            (
                "mask_changes",
                (state
                    .mask_dirty
                    .len()
                    .saturating_add(usize::from(state.overlaid_changed))) as u64,
            ),
            ("admitted", tracking.admitted_total),
            ("refused_count", tracking.refused_count_total),
            // Process-wide: policy checks refused because no proof covered the state.
            ("policy_unproven", crate::policy_native::unproven_checks()),
            ("refused_bytes", tracking.refused_bytes_total),
            ("conflicts", state.conflicts as u64),
            ("generation", state.installed_generation),
            ("desired_generation", state.desired_generation),
            (
                "shutdown_closed",
                self.shutdown_closed.load(Ordering::Relaxed),
            ),
            (
                "shutdown_notified",
                self.shutdown_notified.load(Ordering::Relaxed),
            ),
            (
                "shutdown_abandoned",
                self.shutdown_abandoned.load(Ordering::Relaxed),
            ),
            ("in_flight", self.in_flight.load(Ordering::Relaxed)),
            (
                "shutdown_unknown",
                self.shutdown_unknown.load(Ordering::Relaxed),
            ),
        ])
    }
    /// Lock-free cancellation is safe in an after_in_child handler. It calls no consumer.
    fn disarm(&self) {
        self.cancelled.store(true, Ordering::Release);
    }
    /// Set the earliest deadline before handing potentially blocking cleanup to a worker.
    fn begin_shutdown(&self, remaining_ns: u64) {
        self.disarm();
        if self.owns_process() {
            self.shutdown_deadline.fetch_min(
                self.monotonic.now_ns().saturating_add(remaining_ns),
                Ordering::AcqRel,
            );
        }
    }
    fn finish_shutdown(&self, py: Python<'_>) -> PyResult<()> {
        // What a consumer kept for the host is handed back once the capture guard is gone,
        // as a hook's callback would (`host_interrupt`).
        (|| {
            if !self.owns_process() {
                return;
            }
            self.disarm();
            let _suppression = CallbackGuard::suppress();
            let _ = guard::contain(|| {
                let stopped = self.table.stop_where(|_| true);
                self.shutdown_closed
                    .fetch_add(stopped.len() as u64, Ordering::Relaxed);
                let old = {
                    let mut state = self.lock();
                    for item in &stopped {
                        item.meta.stop_reason.store(3, Ordering::Release);
                        item.meta.stopped.store(true, Ordering::Release);
                        if !item.cleanup_retained {
                            state.forget(item.id, &item.meta);
                        }
                    }
                    (state.clear_active(), state.take_pending())
                };
                for item in stopped {
                    if item.meta.binding.boundary.plan.creates_span {
                        self.span_close(py, item.id, "shutdown");
                    }
                    let attempted = self.send(
                        py,
                        &item.meta.binding,
                        Some((item.id, Arc::clone(&item.meta.stopped))),
                        "incomplete",
                        Some("shutdown"),
                        None,
                    );
                    if !attempted && !item.cleanup_retained {
                        // Non-span outputs have no original-thread context obligation. Release
                        // their adapter bookkeeping even when the shutdown outcome was abandoned.
                        self.send(
                            py,
                            &item.meta.binding,
                            Some((item.id, Arc::clone(&item.meta.stopped))),
                            "cleanup",
                            Some("capture_failed"),
                            None,
                        );
                    }
                }
                drop(old);
            });
        })();
        crate::host_interrupt::hand_back(py, None)
    }
    fn deactivate(&self, py: Python<'_>) -> PyResult<()> {
        // What a consumer kept for the host is handed back once the capture guard is gone,
        // as a hook's callback would (`host_interrupt`).
        (|| {
            self.cancelled.store(true, Ordering::Release);
            if !self.owns_process() {
                return;
            }
            let _suppression = CallbackGuard::suppress();
            let _ = guard::contain(|| self.stop_matching(py, |_| true, "stopped"));
            let old = {
                let mut state = self.lock();
                (state.clear_active(), state.take_pending())
            };
            drop(old);
        })();
        crate::host_interrupt::hand_back(py, None)
    }
    fn on_enter(
        slf: PyRef<'_, Self>,
        py: Python<'_>,
        code: &Bound<'_, PyAny>,
        _offset: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        slf.dispatch(py, code, Event::Enter, None, None);
        crate::host_interrupt::hand_back(py, None)
    }
    fn on_return(
        slf: PyRef<'_, Self>,
        py: Python<'_>,
        code: &Bound<'_, PyAny>,
        _offset: &Bound<'_, PyAny>,
        value: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        slf.dispatch(py, code, Event::Return, Some(value), None);
        crate::host_interrupt::hand_back(py, None)
    }
    fn on_unwind(
        slf: PyRef<'_, Self>,
        py: Python<'_>,
        code: &Bound<'_, PyAny>,
        _offset: &Bound<'_, PyAny>,
        exception: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        slf.dispatch(py, code, Event::Unwind, Some(exception), None);
        crate::host_interrupt::hand_back(py, Some(exception))
    }
    /// Inserted call: no Python wrapper/frame between the application and safe native reads.
    fn on_point(
        slf: PyRef<'_, Self>,
        py: Python<'_>,
        code: &Bound<'_, PyAny>,
        event: &str,
        point: &str,
    ) -> PyResult<()> {
        let Ok(event) = Event::parse(event) else {
            return Ok(());
        };
        if matches!(event, Event::Enter | Event::Return | Event::Unwind) {
            return Ok(());
        }
        if !slf.owns_process() {
            // As in `dispatch`: a child that initialized its own lifecycle and kept these hooks
            // only for context cleanup is not refusing a capture of its own.
            if slf.child_cleanup_generation.load(Ordering::Acquire) != crate::fork::generation() {
                crate::fork::refuse_unarmed();
            }
            return Ok(());
        }
        let exception = if event == Event::Except {
            crate::cpython::identity::handled_exception(py)
        } else {
            None
        };
        slf.dispatch(
            py,
            code,
            event,
            exception.as_ref().map(|e| e.bind(py)),
            Some(point),
        );
        crate::host_interrupt::hand_back(py, None)
    }
    /// Proves the native capture policy read when no plan stands for this monitor's policy, or the
    /// standing one no longer holds. Called at `init()` on the thread that calls it, on every controller tick and
    /// in `drain`; Python (the proof) runs here and never in a hook. True when a plan stands afterwards.
    fn arm_policy(&self, py: Python<'_>, prover: Py<PyAny>) -> bool {
        if !self.owns_process() || self.cancelled.load(Ordering::Acquire) {
            return false;
        }
        let Some(policy) = &self.capture_allowed else {
            return true;
        };
        guard::contain(|| self.native_policy.arm(py, prover, policy)).unwrap_or(false)
    }
    #[cfg(feature = "adapter-test-surface")]
    fn _test_clock(&self, now: u64) {
        self.test_now.store(now, Ordering::Relaxed);
    }
    #[cfg(feature = "adapter-test-surface")]
    fn _test_fail_next(&self) {
        self.fail_next.store(true, Ordering::Relaxed);
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        if let Some(cleanup) = &self.child_cleanup {
            visit.call(cleanup)?;
        }
        if let Some(sink) = &self.sink {
            visit.call(sink)?;
        }
        if let Some(allowed) = &self.capture_allowed {
            visit.call(allowed)?;
        }
        if let Some(events) = &self.native_events {
            visit.call(events)?;
        }
        if !self.owns_process() {
            return Ok(());
        }
        let state = self.lock();
        let mut seen = HashSet::new();
        for binding in state
            .active
            .values()
            .flatten()
            .chain(state.pending.iter().flat_map(|p| p.bindings.iter()))
            .chain(
                state
                    .invocations
                    .values()
                    .flat_map(|v| v.iter().map(|(_, inv)| &inv.binding)),
            )
        {
            if seen.insert(Arc::as_ptr(binding)) {
                visit.call(&binding.boundary.code)?;
            }
        }
        for (_, inv) in state.invocations.values().flatten() {
            visit.call(&inv.physical_code)?;
            if let Some(owner) = &inv.owner {
                visit.call(owner)?;
            }
        }
        Ok(())
    }
    fn __clear__(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.sink = None;
        self.capture_allowed = None;
        self.native_events = None;
        self.child_cleanup_generation.store(0, Ordering::Release);
        self.child_cleanup = None;
        if self.owns_process() {
            let _ = self.table.stop_where(|_| true);
        }
        *self.state.get_mut().unwrap_or_else(PoisonError::into_inner) = State::default();
    }
}

/// The code now on each rewritten binding's function, by its original code's address: each
/// target (module, symbol and generation) sharing that original, with the code found for it.
type RewrittenPhysical = HashMap<usize, Vec<(String, String, (usize, u32), Py<PyAny>)>>;

/// The prepared, active and admitted bindings that `wanted` keeps.
fn bindings_where(state: &State, wanted: impl Fn(&Binding) -> bool) -> Vec<&Binding> {
    state
        .active
        .values()
        .flatten()
        .chain(state.pending.iter().flat_map(|p| p.bindings.iter()))
        .chain(
            state
                .invocations
                .values()
                .flat_map(|v| v.iter().map(|(_, inv)| &inv.binding)),
        )
        .map(|binding| &**binding)
        .filter(|binding| wanted(binding))
        .collect()
}

/// The physical codes of the bindings that `wanted` keeps: the code now on each rewritten one's
/// function (`physical`, from `rewritten_physical`), every original, and the code each admitted
/// call is running, each once.
fn codes_where(
    py: Python<'_>,
    state: &State,
    physical: &RewrittenPhysical,
    wanted: impl Fn(&Binding) -> bool,
) -> Vec<Py<PyAny>> {
    let bindings = bindings_where(state, &wanted);
    let mut codes = HashSet::new();
    let mut out = Vec::new();
    let mut keep = |code: &Py<PyAny>| {
        if codes.insert(code.as_ptr() as usize) {
            out.push(code.clone_ref(py));
        }
    };
    for binding in &bindings {
        let boundary = &binding.boundary;
        let found = physical
            .get(&(boundary.code.as_ptr() as usize))
            .into_iter()
            .flatten()
            .find(|(module, symbol, generation, _)| {
                *module == boundary.plan.module
                    && *symbol == boundary.plan.symbol
                    && *generation == boundary.generation
            });
        if let Some((_, _, _, code)) = found {
            keep(code);
        }
    }
    for binding in &bindings {
        keep(&binding.boundary.code);
    }
    for (_, invocation) in state.invocations.values().flat_map(|v| v.iter()) {
        if wanted(&invocation.binding) {
            keep(&invocation.physical_code);
        }
    }
    out
}
