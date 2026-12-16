//! Publication: what a pass's selection changed (`Installer.select_owed`), prepared and activated
//! a slice at a time. Native cuts the slices, builds each slice's lifecycle requests,
//! registers event layouts and span and metric outputs, and keeps the Observations native
//! holds, the publication generation, each installed membership's output binding key, and the
//! retired keys awaiting completion of admitted callbacks. The output owner retains any
//! registrations that an open paired invocation still needs.
//!
//! Python is asked, once a slice, only for what is Python's: the lifecycle's prepare and
//! activate (interior rewrites, mask synchronization), layout documents for paired and mixed
//! events, expiries, and health. The installer owns registration, activation and rollback.
//!
//! The layouts a publication registers are built and parsed ahead of the slices that register
//! them, a batch at a time in one stretch with the GIL released, each batch stopping once it
//! reaches what the registry itself can take (keeping the one layout, with its encoding, that
//! crosses it); the GIL is otherwise offered only once a burst of work reaches
//! `HOLD`: beside a busy thread each hand-back costs a switch interval to get the GIL back, so one
//! a slice (as the controller's loop paid) costs more than the work.
#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use pyo3::exceptions::{PyException, PyRuntimeError};
use pyo3::prelude::*;
use pyo3::types::PyBytes;

use super::{
    encoding_blocks, encoding_offer, has_encodings, Change, CodeTarget, Installer, Pacer, Target,
};
use crate::boundary_plan::BoundaryPlan;
use crate::cpython::{guard, targets, verified_layout};
use crate::event_layout;
use crate::event_output::{span_key_redacted, ParsedLayout, PreparedSpans};
use crate::lifecycle::{RequestMetadata, Requests};
use crate::output_binding_budget::BINDING_LIMITS;

/// What one installed membership was published as, to tell a binding that stays from one that
/// is replaced: the scope incarnation, Observation, incarnation, stop serial, membership token,
/// definition, code generation and owner.
pub(super) type Identity = (
    String,
    String,
    String,
    u64,
    String,
    String,
    (usize, u32),
    Option<String>,
);

/// An output binding's key: the publication generation, the Observation and the membership token.
pub(super) type Key = (u64, String, String);

/// Up to this many changes go in one slice: each slice's lifecycle preparation and activation
/// rescan the namespaces its targets live in (about 0.2 ms each for a 10,000-name module), plus
/// a few µs per membership.
const SLICE: usize = 128;

/// A slice also stops taking a new module once its native checks would read more names than
/// this, `sys.modules` included: about 0.5 ms at 20 ns a name.
const SLICE_NAMES: usize = 25_000;

/// The threshold for layout bytes (layouts and their compact encodings) prepared and not yet
/// registered: the registry's own limit. Preparation stops once it reaches this threshold,
/// retaining the one layout, including its encoding, that crosses it.
const LAYOUT_BATCH_BYTES: usize = crate::event_output::MAX_LAYOUT_TOTAL_BYTES;

/// Tests lower the batch limit with this (0: `LAYOUT_BATCH_BYTES`).
#[cfg(feature = "adapter-test-surface")]
pub(crate) static LAYOUT_BATCH_OVERRIDE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// The batch limit in force.
fn layout_batch_bytes() -> usize {
    #[cfg(feature = "adapter-test-surface")]
    {
        let set = LAYOUT_BATCH_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed);
        if set > 0 {
            return set;
        }
    }
    LAYOUT_BATCH_BYTES
}

/// The most layouts one batch fetches records for: bounds what a batch borrows before building.
const LAYOUT_BATCH_ITEMS: usize = 4096;

/// Layouts registered in one stretch with the GIL held: a quarter of a slice, since a whole
/// slice's could run past the hold budget.
const REGISTER_CHUNK: usize = 32;

/// An event Observation whose layout publication registers: Observation, membership token,
/// definition and target.
type Wanted = (String, String, String, CodeTarget);

/// One prepared layout: the layout document's size, the bytes it holds with its encoding, and
/// what parsing it gave.
type Prepared = (usize, usize, ParsedLayout);

/// Event Observations' layouts, prepared a batch at a time ahead of the slices that register
/// them, in the order they register.
#[derive(Default)]
struct Layouts {
    /// Not prepared yet, in registration order.
    queue: VecDeque<Wanted>,
    /// Which of them are queued, by Observation and token.
    queued: HashSet<(String, String)>,
    /// Prepared and not registered yet.
    ready: HashMap<(String, String), Prepared>,
    /// The bytes `ready` holds.
    held: usize,
}

/// The most layout bytes publication held prepared and not yet registered: for tests.
#[cfg(feature = "adapter-test-surface")]
pub(crate) static LAYOUT_PEAK: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// How many times publication registered a batch of native layouts: for tests.
#[cfg(feature = "adapter-test-surface")]
pub(crate) static LAYOUT_REGISTRATIONS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// One membership of a slice, as publication reads it.
struct Source<'a> {
    plan: &'a BoundaryPlan,
    identifier: String,
    identity: Identity,
    token: String,
    definition: String,
    /// The controller prepares layout documents for its events.
    python_event_layout: bool,
    target: CodeTarget,
}

/// What a published slice tells the SDK's health owner about its native signals.
#[derive(Default)]
struct SignalAvailability {
    metrics: Vec<(Key, Option<bool>)>,
    spans: Vec<(Key, bool)>,
}

/// What a slice prepared, bound and registered, released or withdrawn if it fails.
#[derive(Default)]
struct Made<'py> {
    /// The lifecycle's preparation token.
    prepared: Option<Bound<'py, PyAny>>,
    /// Each staged binding: Observation, identity and key.
    bound: Vec<(String, Identity, Key)>,
    signals: SignalAvailability,
    events: Vec<(String, bool)>,
    /// Why the slice failed before activation, when native refused it itself.
    code: Option<&'static str>,
}

/// One slice's change, as the lifecycle and the bindings receive it.
#[derive(Clone, Copy)]
struct Work<'a, 'py> {
    generation: u64,
    replace: bool,
    /// Its lifecycle requests, one native object for the slice.
    requests: &'a Bound<'py, Requests>,
    /// The Observations it removes.
    removed: &'a [String],
    /// The overlay expiries it sends.
    expiries: &'a Bound<'py, PyAny>,
    /// Its memberships.
    sources: &'a [Source<'a>],
}

/// What publishing one slice did.
enum Outcome {
    Published,
    /// Activation refused interior rewrites at some of the slice's targets: nothing in it was
    /// published, its Observations stay owed, and selection now refuses those memberships
    /// (`Installer.refused`). The pass publishes nothing more: native took the refused
    /// memberships into its desired set, so a later slice would rewrite for them and fail. The
    /// next pass, run at once, sends their Observations' bare withdrawals first, then the rest.
    Refused,
    /// The controller is stopping: nothing more is published this pass.
    Stopped,
}

impl Installer {
    /// Publish what the last selection changed: withdrawals first, in slices of their own, then
    /// the rest. `host` is the controller's side (`runtime._Pass`). Returns early, with
    /// what it didn't reach still owed, when the controller stops.
    pub(super) fn publish_pending(
        &mut self,
        py: Python<'_>,
        host: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let mut pacer = Pacer::new();
        let mut changes = std::mem::take(&mut self.pending);
        let withdrawn = std::mem::take(&mut self.withdrawn).min(changes.len());
        // Sized for the whole publication while they are small: a table that grows rehashes
        // every entry it holds in one stretch, which late in a large install takes milliseconds.
        self.publishing = changes.len();
        self.held
            .reserve(changes.len().saturating_sub(self.held.len()));
        self.sources
            .reserve(changes.len().saturating_sub(self.sources.len()));
        self.installed
            .reserve(changes.len().saturating_sub(self.installed.len()));
        let groups = if withdrawn > 0 && changes.len() > withdrawn {
            let rest = changes.split_off(withdrawn);
            vec![changes, rest]
        } else {
            vec![changes]
        };
        let groups: Vec<Vec<Vec<Change>>> = groups
            .into_iter()
            .map(|group| self.cut(py, group, &mut pacer))
            .collect();
        let mut layouts = Layouts::default();
        if self.events.is_some() {
            for (identifier, _, items) in groups.iter().flatten().flatten() {
                for ((plan, _, _), _, (token, definition, _), python_event_layout, target) in items
                {
                    pacer.step(py);
                    if !*python_event_layout
                        && plan.has_events
                        && layouts.queued.insert((identifier.clone(), token.clone()))
                    {
                        layouts.queue.push_back((
                            identifier.clone(),
                            token.clone(),
                            definition.clone(),
                            target.clone(),
                        ));
                    }
                }
            }
        }
        let mut slices = groups
            .into_iter()
            .map(Vec::into_iter)
            .collect::<Vec<_>>()
            .into_iter();
        let result = self.publish_slices(py, host, &mut slices, &mut layouts, &mut pacer);
        // Changes hold Rust plans and owned strings. An interrupted pass may have thousands
        // left. Releasing those and the unused layouts needs no access to the interpreter.
        let Layouts {
            queue,
            queued,
            ready,
            held: _,
        } = layouts;
        py.detach(move || drop((slices, queue, queued, ready)));
        result
    }

    /// Publishes each group's slices in turn, telling the controller once a group is done.
    fn publish_slices(
        &mut self,
        py: Python<'_>,
        host: &Bound<'_, PyAny>,
        groups: &mut std::vec::IntoIter<std::vec::IntoIter<Vec<Change>>>,
        layouts: &mut Layouts,
        pacer: &mut Pacer,
    ) -> PyResult<()> {
        for slices in groups.by_ref() {
            let mut slices = slices;
            // Up to eight slices (1,024 Observations) share one detach. Only immutable request
            // metadata is prepared ahead. A slice still samples live code and commits in order.
            while !slices.as_slice().is_empty() {
                let batch = py.detach(|| {
                    slices
                        .by_ref()
                        .take(8)
                        .map(|part| {
                            let metadata =
                                RequestMetadata::build(part.iter().flat_map(|(_, _, items)| {
                                    items.iter().map(|((plan, code, owner), _, _, _, _)| {
                                        (&**plan, *code, owner)
                                    })
                                }));
                            (part, metadata)
                        })
                        .collect::<Vec<_>>()
                });
                pacer.reset();
                let mut batch = batch.into_iter();
                while let Some((part, metadata)) = batch.next() {
                    pacer.pace_now(py);
                    let outcome = match host
                        .call_method0("stopping")
                        .and_then(|value| value.is_truthy())
                    {
                        Ok(true) => Ok(Outcome::Stopped),
                        Ok(false) => self.publish_slice(py, host, part, metadata, layouts, pacer),
                        Err(error) => Err(error),
                    };
                    if !matches!(outcome, Ok(Outcome::Published)) {
                        py.detach(move || drop((slices, batch)));
                        return outcome.map(|_| ());
                    }
                }
            }
            host.call_method0("done")?;
        }
        Ok(())
    }

    /// The next batch of queued layouts, built from their definitions' records and parsed for
    /// registration in one stretch with the GIL released: the records are fetched with it held,
    /// a `HOLD` at a time. A batch stops once what is prepared and not yet registered reaches
    /// `LAYOUT_BATCH_BYTES`, taking at least one layout. What it didn't reach stays queued.
    fn prepare_layouts(&self, py: Python<'_>, layouts: &mut Layouts, pacer: &mut Pacer) {
        let (Some((events, Ok(policy))), Some(definitions)) =
            (self.events.as_ref(), self.definitions.as_ref())
        else {
            layouts.queue.clear();
            layouts.queued.clear();
            return;
        };
        let definitions = definitions.bind(py);
        let take = layouts.queue.len().min(LAYOUT_BATCH_ITEMS);
        let batch: Vec<Wanted> = layouts.queue.drain(..take).collect();
        let mut documents: Vec<Option<Bound<'_, PyBytes>>> = Vec::with_capacity(batch.len());
        for (_, _, definition, _) in &batch {
            pacer.step(py);
            documents.push(
                definitions
                    .get_item(definition)
                    .ok()
                    .flatten()
                    .and_then(|document| document.cast_into::<PyBytes>().ok()),
            );
        }
        let events = events.bind(py).borrow();
        let events = &*events;
        let borrowed: Vec<Option<&[u8]>> = documents
            .iter()
            .map(|document| document.as_ref().map(|document| document.as_bytes()))
            .collect();
        let room = layout_batch_bytes().saturating_sub(layouts.held);
        let templates = &self.event_definitions;
        let encodings = &self.encodings;
        // Built, and filed with what is ready, in one stretch with the GIL released: filing a batch
        // of thousands is itself milliseconds of work, and all of it is Rust's.
        py.detach(|| {
            let built: Vec<Option<Prepared>> = fill(
                &batch,
                room,
                |index, (identifier, _, definition, target)| {
                    let document = (*borrowed.get(index)?)?;
                    let (layout, encoding) = guard::contain(|| {
                        let template = templates.get(definition)?;
                        let code = event_layout::TargetCode {
                            qualname: &target.0,
                            filename: target.1.as_deref(),
                            first_line: target.2,
                        };
                        let layout = template.layout(document, &code, policy)?;
                        let encoding = encodings
                            .get(definition)
                            .and_then(Option::as_ref)
                            .and_then(|encodings| encodings.event.as_ref())
                            .and_then(|encoding| encoding_offer(encoding, document, definition));
                        Some((layout, encoding))
                    })
                    .ok()
                    .flatten()?;
                    let bytes = layout
                        .len()
                        .saturating_add(encoding.as_ref().map_or(0, Vec::len));
                    let parsed = events.parse_layout(identifier, &layout, encoding.as_deref());
                    Some((bytes, (layout.len(), bytes, parsed)))
                },
            );
            let mut batch = batch.into_iter();
            for prepared in built {
                let Some((identifier, token, _, _)) = batch.next() else {
                    break;
                };
                let key = (identifier, token);
                layouts.queued.remove(&key);
                if let Some(prepared) = prepared {
                    layouts.held = layouts.held.saturating_add(prepared.1);
                    layouts.ready.insert(key, prepared);
                }
            }
            // What this batch didn't reach goes back to the front, in order.
            let rest: Vec<Wanted> = batch.collect();
            for wanted in rest.into_iter().rev() {
                layouts.queue.push_front(wanted);
            }
        });
        pacer.reset();
        drop(borrowed);
        #[cfg(feature = "adapter-test-surface")]
        LAYOUT_PEAK.fetch_max(layouts.held, std::sync::atomic::Ordering::Relaxed);
        for document in documents {
            pacer.step(py);
            drop(document);
        }
    }

    /// `changes` cut into slices: grouped by the first module each targets, each group where its
    /// module first appears, so one module's changes share slices however the configuration
    /// interleaves them. A slice ends at `SLICE` changes, or before a change whose modules not yet
    /// in it would take the namespaces its native checks read past the room `SLICE_NAMES` leaves
    /// after `sys.modules` (at least half of it). By count, in order, when the module registry
    /// can't be read safely. One empty slice for no changes: a replacement or new expiries are
    /// still published.
    fn cut(&self, py: Python<'_>, changes: Vec<Change>, pacer: &mut Pacer) -> Vec<Vec<Change>> {
        cut(py, changes, pacer, SLICE, SLICE_NAMES)
    }

    /// Publish one slice: prepare its change in the lifecycle, bind it, and activate it. A slice
    /// that fails leaves its Observations owed, so the next pass tries again; the error is raised
    /// once what it registered and bound is withdrawn.
    fn publish_slice(
        &mut self,
        py: Python<'_>,
        host: &Bound<'_, PyAny>,
        part: Vec<Change>,
        metadata: Result<RequestMetadata, &'static str>,
        layouts: &mut Layouts,
        pacer: &mut Pacer,
    ) -> PyResult<Outcome> {
        let replace = self.replace;
        self.generation = self.generation.saturating_add(1);
        let generation = self.generation;
        let mut requests: Vec<crate::lifecycle::NativeRequest> = Vec::new();
        let mut sources = Vec::new();
        let mut removed: Vec<String> = Vec::new();
        let mut owners: Vec<String> = Vec::new();
        let mut moved: Vec<Target> = Vec::new();
        let mut managers: Vec<Option<bool>> = Vec::new();
        for (identifier, _, items) in &part {
            if items.is_empty() {
                removed.push(identifier.clone());
                continue;
            }
            for (
                (plan, code, owner_of),
                owner,
                (token, definition, _),
                python_event_layout,
                target,
            ) in items
            {
                pacer.step(py);
                if let Some(owner) = owner {
                    if !owners.contains(owner) {
                        owners.push(owner.clone());
                    }
                }
                moved.push((plan.module.clone(), plan.symbol.clone()));
                managers.push(self.chosen.get(identifier).and_then(|signatures| {
                    signatures
                        .iter()
                        .find(|signature| signature.token == *token)
                        .map(|signature| signature.context_manager)
                }));
                requests.push((Arc::clone(plan), *code, owner_of.clone()));
                sources.push(Source {
                    plan,
                    identifier: identifier.clone(),
                    identity: (
                        self.scope.clone(),
                        identifier.clone(),
                        owner_of.1.clone(),
                        owner_of.2,
                        token.clone(),
                        definition.clone(),
                        *code,
                        owner.clone(),
                    ),
                    token: token.clone(),
                    definition: definition.clone(),
                    python_event_layout: *python_event_layout,
                    target: target.clone(),
                });
            }
        }
        // Each target's selected code, from the functions discovery's watch holds: the lifecycle
        // then looks no target up to prepare this slice, and the commit's check looks each up
        // once more before any capture can start.
        let watched: Vec<(&Target, (usize, u32))> = moved
            .iter()
            .zip(&requests)
            .map(|(target, (_, code, _))| (target, *code))
            .collect();
        let codes: Vec<Option<crate::lifecycle::SelectedCode>> = self
            .discovery
            .selected_codes(py, &watched)
            .into_iter()
            .zip(&managers)
            .map(|(code, manager)| Some((code?, (*manager)?)))
            .collect();
        drop(watched);
        let requests = Bound::new(
            py,
            Requests::new(requests, codes, metadata, self.publishing),
        )?;
        let expiries = host.call_method1("expiries", (owners,))?;
        let ids: Vec<String> = part
            .iter()
            .map(|(identifier, _, _)| identifier.clone())
            .collect();
        // Native may change what it desires for these even when the change then fails, so
        // nothing here counts as installed until this slice is activated.
        self.uninstall(&ids);
        let mut newly_held: Vec<String> = Vec::new();
        for (identifier, _, items) in &part {
            if !items.is_empty() && self.held.insert(identifier.clone()) {
                newly_held.push(identifier.clone());
            }
        }
        let mut made = Made::default();
        let work = Work {
            generation,
            replace,
            requests: &requests,
            removed: &removed,
            expiries: &expiries,
            sources: &sources,
        };
        let outcome = self.bind_and_activate(py, host, &work, layouts, &mut made, pacer);
        let published = matches!(outcome, Ok(Outcome::Published));
        let mut outcome = outcome;
        if let Err(error) = &outcome {
            if error.is_instance_of::<PyException>(py) {
                // A target's code may have moved since discovery looked with no watcher saying
                // so (none free): look again at this slice's targets, or it could fail every pass.
                self.discovery.state.invalidate(moved);
                // Whether native never took this change in (what it first named isn't held
                // there), and the interior targets activation refused, if that is why it failed.
                type Failure = (bool, Vec<(String, String, (usize, u32), String)>);
                match host
                    .call_method1("failed", (generation,))
                    .and_then(|value| value.extract::<Failure>())
                {
                    Ok((not_taken, refused)) => {
                        if not_taken {
                            for identifier in &newly_held {
                                self.held.remove(identifier);
                            }
                        }
                        if self.record_refusals(&sources, &refused) {
                            // Only those memberships are refused: the slice's other Observations
                            // stay owed, and the next pass installs them.
                            outcome = Ok(Outcome::Refused);
                        } else {
                            // A failure of the whole slice: health hears its real reason and
                            // which Observations it held.
                            let code = refused.first().map(|(_, _, _, reason)| reason.as_str());
                            let code = code.or(made.code);
                            if let Err(failure) =
                                host.call_method1("slice_failed", (ids.clone(), code))
                            {
                                outcome = Err(failure);
                            }
                        }
                    }
                    Err(failure) => outcome = Err(failure),
                }
            }
        }
        let Made {
            prepared,
            bound,
            signals,
            events,
            code: _,
        } = made;
        if let Some(prepared) = prepared {
            pacer.pace_now(py);
            if let Err(error) = host.call_method1("release", (prepared,)) {
                outcome = outcome.and(Err(error));
            }
        }
        if !published {
            for (_, _, key) in &bound {
                if let Err(error) = host.call_method1("unbind", (key.clone(),)) {
                    outcome = outcome.and(Err(error));
                }
            }
        }
        if !published {
            return outcome;
        }
        // Published: the bindings this slice replaced retire once admitted callbacks finish.
        if replace {
            // Sized, like the set it replaces, for the whole publication: later slices add to it.
            let mut held: HashSet<String> =
                HashSet::with_capacity(self.held.capacity().max(self.publishing));
            held.extend(
                part.iter()
                    .filter(|(_, _, items)| !items.is_empty())
                    .map(|(identifier, _, _)| identifier.clone()),
            );
            // The set it replaces can hold every Observation of the old scope: freed with the
            // GIL released.
            let replaced = std::mem::replace(&mut self.held, held);
            py.detach(move || drop(replaced));
            pacer.reset();
        }
        for (identifier, _, items) in &part {
            if items.is_empty() {
                self.held.remove(identifier);
            }
        }
        self.replace = false;
        for identifier in &ids {
            if let Some(installed) = self.sources.remove(identifier) {
                self.retired
                    .extend(installed.into_iter().map(|(_, key)| key));
            }
        }
        for (identifier, identity, key) in bound {
            pacer.step(py);
            self.sources
                .entry(identifier)
                .or_default()
                .push((identity, key));
        }
        self.install(&ids);
        for identifier in &ids {
            if self.uncleaned.remove(identifier) {
                // Its refused memberships are withdrawn from native: it stays owed, and the next
                // pass, run at once, installs what it selects now.
                self.refusals_recorded = true;
                continue;
            }
            if !self.transient.contains(identifier) {
                self.core.owed.remove(identifier);
            }
        }
        host.call_method1("published", (signals.metrics, signals.spans, events, ids))?;
        self.release_retired(py, host, pacer)?;
        drop(part);
        Ok(Outcome::Published)
    }

    /// Records each refused target against the slice's memberships with an interior point there,
    /// selected at the code it was refused at: selection then refuses them (`Installer.refused`).
    /// Whether any was: a refusal that names none of them (a function another slice installed
    /// for, say) is not one this slice can drop, so the slice fails as a whole.
    fn record_refusals(
        &mut self,
        sources: &[Source<'_>],
        refused: &[(String, String, (usize, u32), String)],
    ) -> bool {
        let mut recorded = false;
        for (module, symbol, code, reason) in refused {
            for source in sources {
                if source.plan.interior.is_some()
                    && source.plan.module == *module
                    && source.plan.symbol == *symbol
                    && source.identity.6 == *code
                {
                    self.refused.insert(
                        source.definition.clone(),
                        (*code, super::refusal_code(reason)),
                    );
                    if self.held.contains(&source.identifier) {
                        // Native took its memberships in: they are withdrawn before anything else.
                        self.uncleaned.insert(source.identifier.clone());
                    }
                    recorded = true;
                }
            }
        }
        self.refusals_recorded |= recorded;
        recorded
    }

    /// The part of a slice that can fail: the lifecycle's preparation, the bindings it retires
    /// and makes, and activation. What it prepared, bound and registered is left in `made` for
    /// the caller to release or withdraw.
    fn bind_and_activate<'py>(
        &mut self,
        py: Python<'py>,
        host: &Bound<'py, PyAny>,
        work: &Work<'_, 'py>,
        layouts: &mut Layouts,
        made: &mut Made<'py>,
        pacer: &mut Pacer,
    ) -> PyResult<Outcome> {
        let Work {
            generation,
            replace,
            requests,
            removed,
            expiries,
            sources,
        } = *work;
        // The lifecycle's preparation of a slice runs as one stretch, often a few milliseconds:
        // it starts with the GIL just taken back, and ends with an offer.
        pacer.pace_now(py);
        let token = host.call_method1(
            "prepare",
            (requests, generation, replace, removed.to_vec(), expiries),
        )?;
        pacer.pace_now(py);
        if token.is_none() {
            return Err(PyRuntimeError::new_err("native preparation refused"));
        }
        made.prepared = Some(token);
        // Native has received the change and fenced every membership it no longer desires: those
        // bindings retire once admitted callbacks reach the output owner. Paired invocations
        // retain their bindings.
        let wanted: HashSet<&Identity> = sources.iter().map(|source| &source.identity).collect();
        let retire = |installed: &mut Vec<(Identity, Key)>, retired: &mut HashSet<Key>| {
            installed.retain(|(identity, key)| {
                let keep = wanted.contains(identity);
                if !keep {
                    retired.insert(key.clone());
                }
                keep
            });
        };
        if replace {
            // Every installed membership is touched: each moves back only if still wanted, so no
            // identifier is copied.
            // Drained into a table of the same size, so the publication's later slices don't
            // grow it.
            let capacity = self.sources.capacity();
            let drained = std::mem::replace(&mut self.sources, HashMap::with_capacity(capacity));
            for (identifier, mut installed) in drained {
                pacer.step(py);
                retire(&mut installed, &mut self.retired);
                if !installed.is_empty() {
                    self.sources.insert(identifier, installed);
                }
            }
        } else {
            let mut touched: Vec<&String> = Vec::new();
            for source in sources {
                if !touched.contains(&&source.identifier) {
                    touched.push(&source.identifier);
                }
            }
            touched.extend(removed.iter());
            for identifier in touched {
                pacer.step(py);
                let Some(installed) = self.sources.get_mut(identifier) else {
                    continue;
                };
                retire(installed, &mut self.retired);
                if installed.is_empty() {
                    self.sources.remove(identifier);
                }
            }
        }
        if replace {
            // Every installed selection, dropped with the GIL released.
            let capacity = self.installed.capacity();
            let installed =
                std::mem::replace(&mut self.installed, HashMap::with_capacity(capacity));
            py.detach(|| drop(installed));
            pacer.reset();
        }
        self.release_retired(py, host, pacer)?;
        // Standalone layouts use their own registry allowance. Keep only the accepted keys.
        let natives: Vec<_> = sources
            .iter()
            .filter(|source| !source.python_event_layout && source.plan.has_events)
            .collect();
        let taken = self.insert_layouts(py, generation, &natives, layouts, pacer);
        for (source, accepted) in natives.into_iter().zip(taken) {
            made.events.push((source.identifier.clone(), accepted));
            if accepted {
                made.bound.push((
                    source.identifier.clone(),
                    source.identity.clone(),
                    (generation, source.identifier.clone(), source.token.clone()),
                ));
            }
        }

        let mut mixed = Vec::new();
        for source in sources {
            if !source.python_event_layout && source.plan.has_events {
                continue;
            }
            pacer.step(py);
            let key = (generation, source.identifier.clone(), source.token.clone());
            made.bound.push((
                source.identifier.clone(),
                source.identity.clone(),
                key.clone(),
            ));
            if let Some((events, _)) = &self.events {
                let reuse = self.sources.get(&source.identifier).and_then(|installed| {
                    installed
                        .iter()
                        .find(|(identity, _)| *identity == source.identity)
                        .map(|(_, key)| key)
                });
                let size = self
                    .definition_record(py, &source.definition)
                    .map_or(0, |record| record.as_bytes().len());
                if !events
                    .borrow(py)
                    .reserve_binding(key, reuse, size, BINDING_LIMITS)
                {
                    made.code = Some("capacity_rejected");
                    return Err(PyRuntimeError::new_err("output binding refused"));
                }
                if source.python_event_layout {
                    mixed.push(source);
                }
            } else if source.python_event_layout {
                made.events.push((source.identifier.clone(), false));
            }
        }
        if !mixed.is_empty() {
            made.events
                .extend(self.register_mixed_events(py, host, generation, mixed)?);
        }
        made.signals = self.register_signals(py, generation, sources, pacer)?;
        pacer.pace_now(py);
        if host.call_method0("stopping")?.is_truthy()? {
            return Ok(Outcome::Stopped);
        }
        let Some(token) = made.prepared.as_ref() else {
            return Err(PyRuntimeError::new_err("native preparation refused"));
        };
        if !host.call_method1("activate", (token,))?.is_truthy()? {
            return Err(PyRuntimeError::new_err("native installation refused"));
        }
        // Activation, with its mask synchronization, is the slice's other long stretch.
        pacer.pace_now(py);
        Ok(Outcome::Published)
    }

    /// Register the event documents the controller prepared for mixed and paired definitions.
    /// The caller staged these keys already, so any later failure withdraws every registration.
    fn register_mixed_events(
        &self,
        py: Python<'_>,
        host: &Bound<'_, PyAny>,
        generation: u64,
        sources: Vec<&Source<'_>>,
    ) -> PyResult<Vec<(String, bool)>> {
        let Some((events, _)) = &self.events else {
            return Ok(Vec::new());
        };
        let items: Vec<_> = sources
            .iter()
            .map(|source| {
                (
                    source.identifier.clone(),
                    source.token.clone(),
                    source.definition.clone(),
                    source.target.clone(),
                )
            })
            .collect();
        type Documents<'py> = (Option<Bound<'py, PyBytes>>, Option<Bound<'py, PyBytes>>);
        let documents: Vec<Documents<'_>> = host
            .call_method1("event_layouts", (generation, items))?
            .extract()?;
        let mut outcomes: Vec<_> = sources
            .iter()
            .map(|source| (source.identifier.clone(), false))
            .collect();
        let mut positions = Vec::new();
        let mut entries = Vec::new();
        for (position, (source, (layout, encoding))) in sources.iter().zip(&documents).enumerate() {
            if let Some(layout) = layout {
                positions.push(position);
                entries.push((
                    generation,
                    source.identifier.clone(),
                    source.token.clone(),
                    layout.as_bytes(),
                    encoding.as_ref().map(|encoding| encoding.as_bytes()),
                ));
            }
        }
        if !entries.is_empty() {
            let accepted = events.borrow(py).register_all(py, entries);
            for (position, accepted) in positions.into_iter().zip(accepted) {
                if let Some(outcome) = outcomes.get_mut(position) {
                    outcome.1 = accepted;
                }
            }
        }
        Ok(outcomes)
    }

    fn definition_record<'py>(
        &self,
        py: Python<'py>,
        definition: &str,
    ) -> Option<Bound<'py, PyBytes>> {
        self.definitions
            .as_ref()?
            .bind(py)
            .get_item(definition)
            .ok()??
            .cast_into::<PyBytes>()
            .ok()
    }

    /// Read the slice's signal encodings and artifact off the GIL. Register under the same key
    /// as the lifecycle requests, after event registration and before activation. The caller
    /// releases every staged key if a metric conflicts or activation fails.
    fn register_signals(
        &self,
        py: Python<'_>,
        generation: u64,
        sources: &[Source<'_>],
        pacer: &mut Pacer,
    ) -> PyResult<SignalAvailability> {
        let mut candidates = Vec::new();
        let mut records = Vec::new();
        for source in sources {
            if !source.python_event_layout && source.plan.has_events {
                continue; // A single independent event.
            }
            pacer.step(py);
            let mut spans = 0usize;
            let mut metrics = 0usize;
            for path in source
                .plan
                .triggers
                .iter()
                .flat_map(|trigger| trigger.action_paths.iter().flatten())
            {
                spans = spans.saturating_add(usize::from(
                    path.ends_with("/emit/span") || path.ends_with("/emit/span_update"),
                ));
                metrics = metrics.saturating_add(usize::from(path.contains("/emit/metrics/")));
            }
            if spans > 0 || metrics > 0 {
                candidates.push((source, spans, metrics));
                records.push(self.definition_record(py, &source.definition));
            }
        }
        if candidates.is_empty() {
            return Ok(SignalAvailability::default());
        }
        let owner = self.events.as_ref();
        let has_owner = owner.is_some();
        let patterns = owner
            .and_then(|(_, policy)| policy.as_ref().ok())
            .map(|policy| policy.patterns.as_slice())
            .filter(|patterns| !patterns.iter().any(|p| p.contains('[')));
        let redacted =
            |key: &str| patterns.is_some_and(|patterns| span_key_redacted(patterns, key));
        let documents: Vec<_> = records
            .iter()
            .map(|record| record.as_ref().map(|record| record.as_bytes()))
            .collect();
        if let Some((_, Err(error))) = owner {
            if py.detach(|| {
                candidates
                    .iter()
                    .zip(&documents)
                    .any(|((_, spans, metrics), document)| {
                        (*spans > 0 || *metrics > 0) && document.is_some_and(has_encodings)
                    })
            }) {
                return Err(error.clone_ref(py));
            }
        }
        let (span_expected, spans, metric_expected, metrics) = py.detach(|| {
            let mut span_expected = Vec::new();
            let mut spans = Vec::new();
            let mut metric_expected = Vec::new();
            let mut metrics = Vec::new();
            for ((source, span_count, metric_count), document) in
                candidates.into_iter().zip(documents)
            {
                let key = (generation, source.identifier.clone(), source.token.clone());
                let metric_offer = metric_count > 0 && document.is_some_and(has_encodings);
                let (span_plans, metric_plans): (PreparedSpans, _) = guard::contain(|| {
                    let Some(document) = document.filter(|_| has_owner) else {
                        return Default::default();
                    };
                    let Some(encodings) =
                        encoding_blocks(document).filter(|items| !items.is_empty())
                    else {
                        return Default::default();
                    };
                    let Ok(record) = serde_json::from_slice::<serde_json::Value>(document) else {
                        return Default::default();
                    };
                    let Some(artifact) = record.get("artifact") else {
                        return Default::default();
                    };
                    let spans = if span_count > 0 && patterns.is_some() {
                        let outputs =
                            crate::spans::plan::prepare_artifact(artifact, &encodings, &redacted);
                        let target = event_layout::TargetCode {
                            qualname: &source.target.0,
                            filename: source.target.1.as_deref(),
                            first_line: source.target.2,
                        };
                        let code = target
                            .fields(&source.plan.module)
                            .into_iter()
                            .map(|(key, value)| (key.to_owned(), value))
                            .collect();
                        (outputs, code)
                    } else {
                        PreparedSpans::default()
                    };
                    let metrics = if metric_offer && patterns.is_some() {
                        crate::metrics::binding::prepare_artifact(artifact, &encodings, &redacted)
                    } else {
                        Vec::new()
                    };
                    (spans, metrics)
                })
                .unwrap_or_default();
                if span_count > 0 {
                    span_expected.push((key.clone(), span_count));
                    spans.push((key.clone(), span_plans));
                }
                if metric_offer {
                    metric_expected.push((key.clone(), metric_count));
                    metrics.push((key, metric_plans));
                }
            }
            (span_expected, spans, metric_expected, metrics)
        });
        pacer.reset();
        let Some((events, _)) = owner else {
            return Ok(SignalAvailability {
                spans: span_expected
                    .into_iter()
                    .map(|(key, _)| (key, false))
                    .collect(),
                metrics: metric_expected
                    .into_iter()
                    .map(|(key, _)| (key, Some(false)))
                    .collect(),
            });
        };
        let events = events.borrow(py);
        let registered_spans = events.register_prepared_spans(py, spans, &redacted);
        let registered_metrics = events.register_prepared_metrics(py, metrics);
        let mut availability = SignalAvailability {
            spans: span_expected
                .into_iter()
                .zip(registered_spans)
                .map(|((key, expected), registered)| (key, registered == expected))
                .collect(),
            metrics: Vec::with_capacity(metric_expected.len()),
        };
        for ((key, expected), (registered, refused, unavailable)) in
            metric_expected.into_iter().zip(registered_metrics)
        {
            if refused > 0 {
                return Err(PyRuntimeError::new_err("output binding refused"));
            }
            let available = Some(unavailable == 0 && registered == expected);
            availability.metrics.push((key, available));
        }
        Ok(availability)
    }

    /// Register these event Observations' layouts under this slice's generation, a prepared batch
    /// at a time: whether native took each. None without native event output.
    fn insert_layouts(
        &self,
        py: Python<'_>,
        generation: u64,
        natives: &[&Source<'_>],
        layouts: &mut Layouts,
        pacer: &mut Pacer,
    ) -> Vec<bool> {
        let Some((events, _)) = self.events.as_ref() else {
            return vec![false; natives.len()];
        };
        let mut taken = vec![false; natives.len()];
        let mut next = 0usize;
        // Prepare a batch, register what of this slice is ready, then prepare the next: what is
        // prepared and not registered stays within a batch, however large the slice.
        while next < natives.len() {
            if layouts.queue.is_empty() {
                // Nothing left to prepare: whatever is still marked queued never will be.
                layouts.queued.clear();
            }
            let Some(source) = natives.get(next) else {
                break;
            };
            if layouts
                .queued
                .contains(&(source.identifier.clone(), source.token.clone()))
            {
                self.prepare_layouts(py, layouts, pacer);
            }
            let mut positions: Vec<usize> = Vec::new();
            let mut entries = Vec::new();
            while let Some(source) = natives.get(next) {
                pacer.step(py);
                let key = (source.identifier.clone(), source.token.clone());
                if layouts.queued.contains(&key) {
                    // Not prepared yet: the next batch.
                    break;
                }
                if let Some((size, bytes, parsed)) = layouts.ready.remove(&key) {
                    layouts.held = layouts.held.saturating_sub(bytes);
                    positions.push(next);
                    entries.push((
                        generation,
                        source.identifier.clone(),
                        source.token.clone(),
                        size,
                        parsed,
                    ));
                }
                next = next.saturating_add(1);
            }
            if entries.is_empty() {
                continue;
            }
            #[cfg(feature = "adapter-test-surface")]
            LAYOUT_REGISTRATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // Registered `REGISTER_CHUNK` at a time, the pacer checked between chunks.
            let events = events.bind(py).borrow();
            let mut entries = entries.into_iter();
            let mut positions = positions.into_iter();
            loop {
                let chunk: Vec<_> = entries.by_ref().take(REGISTER_CHUNK).collect();
                if chunk.is_empty() {
                    break;
                }
                pacer.pace_now(py);
                let inserted = events.insert_layouts(chunk);
                // `inserted` first: a zip stops at its first side, so no position is taken
                // past this chunk's end.
                for (accepted, position) in inserted.into_iter().zip(positions.by_ref()) {
                    if let Some(slot) = taken.get_mut(position) {
                        *slot = accepted;
                    }
                }
            }
        }
        taken
    }

    /// Unbind the retired output bindings once no admitted callback is in flight: after the
    /// desired-set fence, no new start or point can use a retired key.
    fn release_retired(
        &mut self,
        py: Python<'_>,
        host: &Bound<'_, PyAny>,
        pacer: &mut Pacer,
    ) -> PyResult<()> {
        if self.retired.is_empty() || !host.call_method0("idle")?.is_truthy()? {
            return Ok(());
        }
        for key in std::mem::take(&mut self.retired) {
            pacer.step(py);
            host.call_method1("unbind", (key,))?;
        }
        Ok(())
    }
}

/// Builds `items` in order until what was built reaches `room` bytes, always building at least
/// one: each result is `None` for an item that couldn't be built (it counts no bytes), and the
/// results cover the items reached, a prefix.
fn fill<T, R>(
    items: &[T],
    room: usize,
    mut build: impl FnMut(usize, &T) -> Option<(usize, R)>,
) -> Vec<Option<R>> {
    let mut built = Vec::new();
    let mut total = 0usize;
    for (index, item) in items.iter().enumerate() {
        if index > 0 && total >= room {
            break;
        }
        built.push(build(index, item).map(|(bytes, result)| {
            total = total.saturating_add(bytes);
            result
        }));
    }
    built
}

/// `changes` cut into slices of at most `count`, and past a slice's first module at most `names`
/// names, as `Installer::cut` describes.
pub(crate) fn cut(
    py: Python<'_>,
    changes: Vec<Change>,
    pacer: &mut Pacer,
    count: usize,
    names: usize,
) -> Vec<Vec<Change>> {
    if changes.is_empty() {
        return vec![Vec::new()];
    }
    // Each change's modules: those its requests' plans name, distinct and in order.
    let mut touched: Vec<Vec<String>> = Vec::with_capacity(changes.len());
    for (_, _, items) in &changes {
        pacer.step(py);
        let mut modules: Vec<String> = Vec::new();
        for ((plan, _, _), _, _, _, _) in items {
            if !modules.contains(&plan.module) {
                modules.push(plan.module.clone());
            }
        }
        touched.push(modules);
    }
    let order = slice_order(&touched, count, names, &mut || pacer.step(py), |distinct| {
        let layout = verified_layout(py).ok()?;
        targets::namespace_sizes(py, layout, distinct)
    });
    let mut slots: Vec<Option<Change>> = changes.into_iter().map(Some).collect();
    order
        .into_iter()
        .map(|part| {
            part.into_iter()
                .filter_map(|index| slots.get_mut(index).and_then(Option::take))
                .collect()
        })
        .collect()
}

/// Which changes go in each slice, by index, given each change's modules (`touched`): grouped by
/// first module, each group where its module first appears, a slice ending at `count` changes or
/// before a change whose new modules would take its namespaces past the room `names` leaves after
/// `sys.modules` (at least half of `names`). `sizes` reads `sys.modules`' size and each module's;
/// when it can't (the registry can't be read safely), slices go by count, in order.
fn slice_order(
    touched: &[Vec<String>],
    count: usize,
    names: usize,
    step: &mut dyn FnMut(),
    sizes: impl FnOnce(&[&str]) -> Option<(usize, Vec<Option<usize>>)>,
) -> Vec<Vec<usize>> {
    let by_count = || {
        (0..touched.len())
            .collect::<Vec<_>>()
            .chunks(count.max(1))
            .map(<[usize]>::to_vec)
            .collect()
    };
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut group_of: HashMap<Option<&str>, usize> = HashMap::new();
    let mut distinct: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for (index, modules) in touched.iter().enumerate() {
        step();
        let key = modules.first().map(String::as_str);
        let group = *group_of.entry(key).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len().saturating_sub(1)
        });
        if let Some(members) = groups.get_mut(group) {
            members.push(index);
        }
        for module in modules {
            if seen.insert(module.as_str()) {
                distinct.push(module.as_str());
            }
        }
    }
    let Some((registry, sizes)) = sizes(&distinct) else {
        return by_count();
    };
    let size: HashMap<&str, usize> = distinct
        .iter()
        .zip(sizes)
        .map(|(module, size)| (*module, size.unwrap_or(0)))
        .collect();
    let room = names.saturating_sub(registry).max(names.div_euclid(2));
    let cost = |modules: &[&str]| {
        modules
            .iter()
            .map(|module| size.get(module).copied().unwrap_or(0))
            .fold(0usize, usize::saturating_add)
    };
    let mut slices: Vec<Vec<usize>> = vec![Vec::new()];
    let mut counted: HashSet<&str> = HashSet::new();
    let mut read = 0usize;
    for index in groups.iter().flatten() {
        step();
        let Some(modules) = touched.get(*index) else {
            continue;
        };
        let mut new: Vec<&str> = modules
            .iter()
            .map(String::as_str)
            .filter(|module| !counted.contains(module))
            .collect();
        let held = slices.last().map_or(0, Vec::len);
        if held > 0
            && (held >= count || (!new.is_empty() && read.saturating_add(cost(&new)) > room))
        {
            slices.push(Vec::new());
            counted.clear();
            read = 0;
            new = modules.iter().map(String::as_str).collect();
        }
        read = read.saturating_add(cost(&new));
        counted.extend(new);
        if let Some(part) = slices.last_mut() {
            part.push(*index);
        }
    }
    slices
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_changes_still_publish_one_empty_slice() {
        Python::initialize();
        Python::attach(|py| {
            let slices = cut(py, Vec::new(), &mut Pacer::new(), SLICE, SLICE_NAMES);
            assert_eq!(slices.len(), 1);
            assert!(slices.first().is_some_and(Vec::is_empty));
        });
    }

    #[test]
    fn a_layout_batch_stops_once_it_fills_its_room_and_always_takes_one() {
        let sizes = [3usize, 4, 5, 6];
        let built = fill(&sizes, 7, |_, size| Some((*size, *size)));
        assert_eq!(built, vec![Some(3), Some(4)]);
        // One larger than the room is still built, alone.
        assert_eq!(
            fill(&[10usize, 1], 7, |_, size| Some((*size, *size))),
            vec![Some(10)]
        );
        // One that can't be built counts nothing.
        let built = fill(&sizes, 7, |index, size| {
            (index != 0).then_some((*size, *size))
        });
        assert_eq!(built, vec![None, Some(4), Some(5)]);
    }

    #[test]
    fn an_unreadable_registry_slices_by_count_in_order() {
        let touched: Vec<Vec<String>> = ["a", "b", "a", "b", "a"]
            .iter()
            .map(|module| vec![(*module).to_owned()])
            .collect();
        let order = slice_order(&touched, 2, SLICE_NAMES, &mut || {}, |_| None);
        assert_eq!(order, vec![vec![0, 1], vec![2, 3], vec![4]]);
        // Readable, the same changes group by module.
        let order = slice_order(&touched, 128, SLICE_NAMES, &mut || {}, |distinct| {
            Some((0, distinct.iter().map(|_| Some(10)).collect()))
        });
        assert_eq!(order, vec![vec![0, 2, 4, 1, 3]]);
    }

    #[test]
    fn removals_are_cut_by_count_in_order() {
        Python::initialize();
        Python::attach(|py| {
            let changes: Vec<Change> = (0..5)
                .map(|i| (format!("o{i}"), false, Vec::new()))
                .collect();
            let slices = cut(py, changes, &mut Pacer::new(), 2, SLICE_NAMES);
            let ids: Vec<Vec<&str>> = slices
                .iter()
                .map(|part| part.iter().map(|(id, _, _)| id.as_str()).collect())
                .collect();
            assert_eq!(ids, vec![vec!["o0", "o1"], vec!["o2", "o3"], vec!["o4"]]);
        });
    }
}
