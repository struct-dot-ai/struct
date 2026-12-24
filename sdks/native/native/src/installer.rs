//! The Observation install state native owns: each configuration's records and their diff, the
//! Observations owed a selection, stop and incarnation fences, the definitions' boundary plans,
//! the target index, and discovery. The SDK's controller thread drives it once per pass.
//!
//! Records and definitions are read and compared with the GIL released, and every plan a pass
//! needs is lowered in released stretches: giving the GIL up beside a busy thread costs a
//! switch interval to get it back, so each stretch is paid for once, not per record. Work that
//! needs the GIL (reading the configuration's dicts, looking at loaded code, handing results to
//! Python) offers it once it has held it for `HOLD`.
//!
//! The controller drives native discovery and selection; selecting an interior point may call
//! the Python source prover (`source_proof.prove_target`). Publication is native too
//! (`Installer.publish`, `installer_publication.rs`): slicing, pacing, the Observations native
//! holds and each installed membership's output binding key, with the controller asked, a
//! slice at a time, only for what is Python's.
#![forbid(unsafe_code)]

#[path = "installer_publication.rs"]
pub(crate) mod publication;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyDict, PyList, PySet, PyString, PyTuple};

use crate::boundary_plan::BoundaryPlan;
use crate::cpython::guard;
use crate::discovery::{PyProver, Watching};
use crate::discovery_state::OfferedObservation;
use crate::event_layout::{self, EventPolicy};
use crate::event_output::span_key_redacted;
use crate::event_output::ObservationEvents;
use crate::ordered::{OrderedMap, OrderedSet};
use crate::plan_lowering::{lower_parsed_with_redaction, lower_record_with_redaction};
use crate::selection::{self, Offered, Report, Unreadable};

/// One stop to send to the lifecycle: observation, incarnation, stop serial.
type Stop = (String, String, u64);
/// A target as discovery names it: module, symbol.
type Target = (String, String);
/// A membership as selection reads it: token, definition ID, overlay ID (none for the baseline).
pub(crate) type Membership = (String, String, Option<String>);
/// A health operation for the SDK's health owner: condition, phase (`None` to recover it), code,
/// reason, the Observation it names and optional target diagnostic.
type HealthOp = (
    String,
    Option<&'static str>,
    Option<&'static str>,
    Option<&'static str>,
    Option<String>,
    Option<selection::TargetDetail>,
);

/// A lifecycle preparation request, as `LifecycleMonitor.prepare` takes it: the plan, the code
/// generation it must find, and its owner (Observation, incarnation, stop serial, membership
/// token, definition, overlay, enabled).
pub(crate) type Request = crate::lifecycle::NativeRequest;

/// What an output binding reads of a selected target: its qualified name, file and first line.
/// Plain values, so installing an Observation makes no target object.
pub(crate) type CodeTarget = (String, Option<String>, Option<i32>);

/// One selected membership to install, as `select_owed` hands it to the controller: its
/// lifecycle request, built here so the controller makes no object of its own for it, the
/// owner, the membership, whether the controller must parse the artifact for a Python output
/// binding, and the selected target.
pub(crate) type Item = (Request, Option<String>, Membership, bool, CodeTarget);

/// What one installed membership was selected as: the scope incarnation, the record's
/// incarnation and stop serial, the membership token and definition, the target's code
/// generation and whether it was reached through a context manager, and the owner. An
/// Observation whose selection equals what is installed needs no new publication.
#[derive(Clone, PartialEq, Eq)]
struct Signature {
    scope: String,
    incarnation: String,
    stop_serial: u64,
    token: String,
    definition: String,
    code_generation: (usize, u32),
    context_manager: bool,
    owner: Option<String>,
    /// The encodings beside the definition, by output: one arriving or leaving binds the
    /// Observation again, which is how it reaches the event output and the metric tables.
    encoding: Option<String>,
}

/// The condition an Observation itself is reported under: its record unreadable, or stopped.
fn observation_condition(identifier: &str) -> String {
    format!("observation:{identifier}")
}

/// The condition one owner's binding is reported under.
fn binding_condition(identifier: &str, owner: Option<&str>) -> String {
    format!("binding:{identifier}:{}", owner.unwrap_or("baseline"))
}

/// One changed Observation, as selection leaves it for publication: its ID, whether anything
/// was selected, and its items (none for a removal).
pub(crate) type Change = (String, bool, Vec<Item>);

/// What one pass's selection decides (see `Installer.select_owed`).
#[derive(Default)]
struct PassOut {
    stops: Vec<Stop>,
    health: Vec<HealthOp>,
    expired: Vec<(String, String)>,
    changes: Vec<Change>,
    withdrawn: usize,
}

/// What one pass's selection hands the controller: the fences still due, the health reports and
/// recoveries to make, the expired overlay memberships, and what selection raised.
struct Selected {
    stops: Vec<Stop>,
    health: Vec<HealthOp>,
    expired: Vec<(String, String)>,
    raised: Option<PyErr>,
}

/// The longest the installer holds the GIL in one burst of its own work before offering it, just
/// under the 1 ms hold budget: beside a busy thread each offer costs a switch interval to get the
/// GIL back, so bursts are filled to the budget rather than cut short.
pub(crate) const HOLD: Duration = Duration::from_micros(900);

/// The hold a discovery look is fitted to: a look starts with the GIL just taken back when it
/// wouldn't fit in what is left of it (`Pacer::make_room`). Holding every stretch of native work
/// to it is deferred until preparation does less with the GIL held.
pub(crate) const BUDGET: Duration = Duration::from_millis(1);

/// Offers the GIL once a call has held it for `HOLD` since it last did.
#[derive(Clone, Copy)]
pub(crate) struct Pacer {
    since: Instant,
    steps: u32,
}

impl Pacer {
    pub(crate) fn new() -> Self {
        Self {
            since: Instant::now(),
            steps: 0,
        }
    }

    /// Whether the GIL has been held for `HOLD`: since this pacer last took it back, or since any
    /// installer call or the controller's own pacing did, whichever is later, so a callback that
    /// offered the GIL isn't followed by a second offer here.
    fn due(&self) -> bool {
        let since = last_taken_back().map_or(self.since, |taken| taken.max(self.since));
        since.elapsed() >= HOLD
    }

    /// The GIL was just taken back after being released.
    pub(crate) fn reset(&mut self) {
        self.since = Instant::now();
        taken_back(self.since);
    }

    fn pace(&mut self, py: Python<'_>) {
        if self.due() {
            offer(py);
            self.reset();
        }
    }

    /// Offers the GIL unless a stretch that can't be broken, taking about `next`, still fits in
    /// the 1 ms hold budget after what this call has already held.
    pub(crate) fn make_room(&mut self, py: Python<'_>, next: Duration) {
        let since = last_taken_back().map_or(self.since, |taken| taken.max(self.since));
        if since.elapsed().saturating_add(next) >= BUDGET {
            offer(py);
            self.reset();
        }
    }

    /// Offers the GIL if this call has held it for `HOLD`.
    pub(crate) fn pace_now(&mut self, py: Python<'_>) {
        self.pace(py);
    }

    /// One item of a long loop: paces every `STRIDE` items, so reading the clock costs little.
    pub(crate) fn step(&mut self, py: Python<'_>) {
        self.steps = self.steps.wrapping_add(1);
        if self.steps.is_multiple_of(STRIDE) {
            self.pace(py);
        }
    }
}

/// Items a paced loop handles between looks at the clock: few enough that items of tens of
/// microseconds each (freeing large entries, say) can't carry a burst far past `HOLD`, and many
/// enough that reading the clock (about 25 ns) costs little against even the cheapest.
const STRIDE: u32 = 8;

/// Gives the GIL up for a moment. Released and taken straight back, it would go to no one: a
/// waiting thread needs a moment to take it, as the controller's pacer allows with a 1 µs sleep.
pub(crate) fn offer(py: Python<'_>) {
    py.detach(|| std::thread::sleep(Duration::from_micros(1)));
    taken_back(Instant::now());
    #[cfg(feature = "adapter-test-surface")]
    OFFERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

std::thread_local! {
    /// When this thread last took the GIL back after releasing it, in any installer call or the
    /// controller's own pacing (`Pace`): every pacer on the thread counts its hold from here at the
    /// latest, so a check right after another offer doesn't offer again. Per thread: another thread's
    /// offer (the configuration parser's, say) says nothing about how long this one has held the GIL.
    static TAKEN_BACK: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

fn taken_back(at: Instant) {
    TAKEN_BACK.with(|taken| taken.set(Some(at)));
}

fn last_taken_back() -> Option<Instant> {
    TAKEN_BACK.with(std::cell::Cell::get)
}

/// Tests make discovery fail with this: `refresh` then looks at nothing and says so.
#[cfg(feature = "adapter-test-surface")]
pub(crate) static DISCOVERY_FAILS: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// How many times the installer offered the GIL: for tests.
#[cfg(feature = "adapter-test-surface")]
pub(crate) static OFFERS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The controller's pacing for the loops it still runs itself between native calls (health
/// reports, overlays, Python bindings): calling it offers the GIL once the controller has held it
/// for `HOLD` since it was last taken back, by this or by any installer call, so the controller's
/// loops and native calls share one clock.
#[pyclass(frozen, module = "struct_sdk_native._native")]
pub struct Pace {}

#[pymethods]
impl Pace {
    #[new]
    fn new() -> Self {
        Self {}
    }

    /// Offers the GIL if the controller has held it for `HOLD` since it was last taken back.
    fn __call__(&self, py: Python<'_>) {
        match last_taken_back() {
            Some(since) if since.elapsed() < HOLD => {}
            Some(_) => offer(py),
            // Nothing offered yet in this process: start the clock here.
            None => taken_back(Instant::now()),
        }
    }

    /// Offers the GIL now: work that just ran (a look at changed targets, say) shouldn't add
    /// to what follows.
    fn offer(&self, py: Python<'_>) {
        offer(py);
    }
}

/// `items` as a Python list, offering the GIL between items once it has held it for `HOLD`.
fn paced_list<'py, T: IntoPyObject<'py>>(
    py: Python<'py>,
    items: impl IntoIterator<Item = T>,
    pacer: &mut Pacer,
) -> PyResult<Bound<'py, PyList>> {
    let list = PyList::empty(py);
    for item in items {
        list.append(item)?;
        pacer.pace(py);
    }
    Ok(list)
}

/// Each string an iterable of `str` yields, offering the GIL between them.
fn paced_strings(
    py: Python<'_>,
    identifiers: &Bound<'_, PyAny>,
    pacer: &mut Pacer,
) -> PyResult<Vec<String>> {
    if identifiers.is_instance_of::<PyString>() {
        return Err(pyo3::exceptions::PyTypeError::new_err(
            "expected IDs, not one str",
        ));
    }
    let mut out = Vec::new();
    for identifier in identifiers.try_iter()? {
        out.push(identifier?.extract::<String>()?);
        pacer.pace(py);
    }
    Ok(out)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordDocument {
    incarnation: String,
    stop_serial: u64,
    enabled: bool,
    memberships: Vec<MemberDocument>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct MemberDocument {
    token: String,
    definition_id: String,
    owner: OwnerDocument,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct OwnerDocument {
    #[serde(default)]
    overlay_id: Option<String>,
}

/// An observation record, read once per distinct bytes.
struct Record {
    incarnation: String,
    stop_serial: u64,
    enabled: bool,
    memberships: Vec<Membership>,
}

impl Record {
    fn read(raw: &[u8]) -> Option<Self> {
        let document: RecordDocument = guard::contain(|| serde_json::from_slice(raw).ok())
            .ok()
            .flatten()?;
        Some(Self {
            incarnation: document.incarnation,
            stop_serial: document.stop_serial,
            enabled: document.enabled,
            memberships: document
                .memberships
                .into_iter()
                .map(|m| (m.token, m.definition_id, m.owner.overlay_id))
                .collect(),
        })
    }
}

/// The current configuration's record for one Observation: its bytes, and what they say. None if
/// native can't read them (a lone surrogate, say, which Python's JSON accepts): the controller
/// withdraws such an Observation and reports it, rather than fail every pass on it.
struct Entry {
    raw: Arc<[u8]>,
    record: Option<Arc<Record>>,
}

/// The Observations owed a selection, insertion-ordered: what a pass handles first is what became
/// owed first.
#[derive(Default)]
struct Owed(OrderedSet<String>);

impl Owed {
    fn insert(&mut self, identifier: &str) {
        if !self.0.contains_key(identifier) {
            self.0.add(identifier.to_owned());
        }
    }

    fn remove(&mut self, identifier: &str) {
        self.0.remove(identifier);
    }

    /// Room for `count` Observations owed in all, so owing them doesn't grow the set late.
    fn reserve(&mut self, count: usize) {
        self.0.reserve(count.saturating_sub(self.0.len()));
    }

    fn ordered(&self) -> Vec<&str> {
        self.0.keys().map(String::as_str).collect()
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

/// A definition's plan: lowered, and shared by every membership that names it with no Python
/// object made for it, or refused.
enum Plan {
    Lowered(Arc<BoundaryPlan>),
    /// The refusal reason.
    Refused(&'static str),
}

/// What lowering one definition record found: its plan, and what its definition needs from
/// loaded code, for discovery and selection. A readable Python definition whose plan is refused
/// still names its target for discovery, so the failure reported is the plan's; a definition for
/// another runtime is never indexed or looked up (`prepare`, `Version::runs_on`).
fn lower(
    document: &[u8],
    redacted: &dyn Fn(&str) -> bool,
) -> (Plan, Offered, Option<event_layout::EventDefinition>) {
    let record = guard::contain(|| sil_core::parse(document))
        .ok()
        .and_then(Result::ok);
    let Some(artifact) = record.as_ref().and_then(|record| match record {
        sil_core::Value::Object(record) => record.get("artifact"),
        _ => None,
    }) else {
        // The artifact alone can fit the compiler's input limit when its envelope does not.
        // Preserve its plan verdict. Discovery still refuses a record the SIL reader couldn't read.
        return (
            plan_result(lower_record_with_redaction(document, redacted)),
            Err(Unreadable),
            None,
        );
    };
    let plan = plan_result(
        guard::contain(|| lower_parsed_with_redaction(artifact, redacted))
            .unwrap_or(Err("plan_failed")),
    );
    let (version, event) = guard::contain(|| {
        let artifact = selection::from_sil(artifact);
        let needs = selection::artifact_requirements(&artifact).ok()?;
        Some((
            Arc::new(needs),
            event_layout::EventDefinition::from_artifact(&artifact, document),
        ))
    })
    .ok()
    .flatten()
    .map_or((Err(Unreadable), None), |(needs, event)| (Ok(needs), event));
    (plan, version, event)
}

fn plan_result(
    result: Result<struct_observation_core::boundary_plan::BoundaryPlan, &'static str>,
) -> Plan {
    match result {
        Ok(plan) => Plan::Lowered(Arc::new(BoundaryPlan::from(plan))),
        Err(reason) => Plan::Refused(reason),
    }
}

pub(crate) use struct_observation_core::event_layout::{encoding_blocks, has_encodings};

/// The encodings that affect a binding's identity, with the compact event encoding kept
/// as byte offsets into the immutable definition record.
struct RecordEncodings {
    signature: String,
    event: Option<Encoding>,
}

struct Encoding {
    id: String,
    definition: std::ops::Range<usize>,
}

fn record_encodings(document: &[u8]) -> Option<RecordEncodings> {
    let items = encoding_blocks(document)?;
    if items.is_empty() {
        return None;
    }
    let signature = items
        .iter()
        .map(|item| format!("{}={}", item.path, item.id))
        .collect::<Vec<_>>()
        .join(",");
    let event = items
        .into_iter()
        .find(|item| item.path == "/emit/event")
        .and_then(|item| {
            let start =
                (item.definition.as_ptr() as usize).checked_sub(document.as_ptr() as usize)?;
            let end = start.checked_add(item.definition.len())?;
            Some(Encoding {
                id: item.id,
                definition: start..end,
            })
        });
    Some(RecordEncodings { signature, event })
}

/// The document the event output takes beside a layout: the record's compact encoding, named by
/// its definition. Registering a layout requires a usable encoding.
fn encoding_offer(encoding: &Encoding, document: &[u8], definition_id: &str) -> Option<Vec<u8>> {
    let definition = std::str::from_utf8(document.get(encoding.definition.clone())?).ok()?;
    serde_json::to_vec(&serde_json::json!({
        "definition_id": definition_id,
        "id": encoding.id,
        "definition": definition,
    }))
    .ok()
}

/// Which targets each Observation's versions name, and the reverse, for discovery.
#[derive(Default)]
struct Index {
    targets_of: HashMap<String, Vec<Target>>,
    observations_at: OrderedMap<Target, OrderedSet<String>>,
    /// Targets gained since discovery last looked, so it needn't scan for them.
    new: OrderedSet<Target>,
}

impl Index {
    fn set(&mut self, identifier: &str, targets: Vec<Target>) {
        let old = self.targets_of.remove(identifier).unwrap_or_default();
        for target in old.iter().filter(|t| !targets.contains(t)) {
            if let Some(users) = self.observations_at.get_mut(target) {
                users.remove(identifier);
                if users.is_empty() {
                    self.observations_at.remove(target);
                }
            }
        }
        for target in targets.iter().filter(|t| !old.contains(t)) {
            if !self.observations_at.contains_key(target) {
                self.observations_at
                    .insert(target.clone(), OrderedSet::default());
                self.new.add(target.clone());
            }
            if let Some(users) = self.observations_at.get_mut(target) {
                users.add(identifier.to_owned());
            }
        }
        if !targets.is_empty() {
            self.targets_of.insert(identifier.to_owned(), targets);
        }
    }

    fn clear(&mut self) {
        self.targets_of.clear();
        self.observations_at.clear();
        self.new.clear();
    }
}

/// Install state that never touches a Python object, so it can be worked on with the GIL
/// released.
#[derive(Default)]
struct Core {
    /// The current configuration's records.
    current: HashMap<String, Entry>,
    /// The record each Observation was last selected from, in the order first selected.
    selected: HashMap<String, (u64, Arc<[u8]>)>,
    selected_next: u64,
    /// Per Observation, the incarnation, stop serial and enabled flag the last selection saw.
    seen: HashMap<String, (String, u64, bool)>,
    owed: Owed,
    /// Observations an overlay contributes to, as last indexed.
    overlays: HashSet<String>,
    /// Owed Observations whose fences this pass already sent.
    fenced: HashSet<String>,
}

impl Core {
    /// Take a configuration's records. Owes every Observation whose record differs from the one
    /// it was last selected from, is new, or is gone, and every one a membership of which names a
    /// definition in `changed` (its record changed under the same ID).
    fn receive(&mut self, records: &[(&str, &[u8])], changed: &HashSet<String>) {
        let mut previous = std::mem::take(&mut self.current);
        let mut current = HashMap::with_capacity(records.len());
        for &(identifier, raw) in records {
            let entry = match previous.remove(identifier) {
                Some(entry) if *entry.raw == *raw => entry,
                _ => Entry {
                    raw: Arc::from(raw),
                    record: Record::read(raw).map(Arc::new),
                },
            };
            if self
                .selected
                .get(identifier)
                .is_none_or(|(_, old)| **old != *raw)
            {
                self.owed.insert(identifier);
            }
            current.insert(identifier.to_owned(), entry);
        }
        let mut gone: Vec<(&String, u64)> = self
            .selected
            .iter()
            .filter(|(identifier, _)| !current.contains_key(*identifier))
            .map(|(identifier, (order, _))| (identifier, *order))
            .collect();
        gone.sort_unstable_by_key(|(_, order)| *order);
        let gone: Vec<String> = gone.into_iter().map(|(i, _)| i.clone()).collect();
        for identifier in &gone {
            self.owed.insert(identifier);
        }
        if !changed.is_empty() {
            for &(identifier, _) in records {
                let uses = current
                    .get(identifier)
                    .and_then(|entry| entry.record.as_ref())
                    .is_some_and(|record| {
                        record.memberships.iter().any(|m| changed.contains(&m.1))
                    });
                if uses {
                    self.owed.insert(identifier);
                }
            }
        }
        self.current = current;
        // Dropped outside the loop, still with the GIL released: no Python object is in here.
        drop(previous);
    }

    fn record(&self, identifier: &str) -> Option<&Arc<Record>> {
        self.current.get(identifier).and_then(|e| e.record.as_ref())
    }

    /// `record`'s stop and incarnation fences: a stop of the incarnation last seen when it was
    /// replaced or its serial rose, and a stop of this one when disabled.
    fn fences(&self, identifier: &str, record: &Record) -> Vec<Stop> {
        let mut stops = Vec::new();
        if let Some((incarnation, serial, _)) = self.seen.get(identifier) {
            if *incarnation != record.incarnation || *serial < record.stop_serial {
                stops.push((
                    identifier.to_owned(),
                    incarnation.clone(),
                    (*serial).max(record.stop_serial),
                ));
            }
        }
        if !record.enabled {
            stops.push((
                identifier.to_owned(),
                record.incarnation.clone(),
                record.stop_serial,
            ));
        }
        stops
    }
}

/// The controller's install state for one SDK lifetime. Not shared between threads: the
/// controller thread alone calls it.
#[pyclass(module = "struct_sdk_native._native")]
#[derive(Default)]
pub struct Installer {
    core: Core,
    /// The current configuration's definition records, by ID: `dict[str, bytes]`.
    definitions: Option<Py<PyDict>>,
    /// Each current definition record's compact encoding ID, or `None` without one: read once,
    /// when the record arrives or changes, with the GIL released, for selection to compare.
    encodings: HashMap<String, Option<RecordEncodings>>,
    plans: HashMap<String, Plan>,
    /// What each definition with a plan needs from loaded code.
    versions: HashMap<String, Offered>,
    /// Target-independent fields of single-event definitions.
    event_definitions: HashMap<String, event_layout::EventDefinition>,
    /// Native event output, and the SDK's event policy, once the SDK has configured them.
    events: Option<(Py<ObservationEvents>, PyResult<EventPolicy>)>,
    index: Index,
    /// What is known about each offered target, and what to look at again.
    discovery: Watching,
    /// What the last `fence` found for `prepare`: the owed Observations, in order, and the
    /// definitions they name that have no plan yet.
    pass: (Vec<String>, Vec<String>),
    /// What the last `fence` found to withdraw with no look: records with every version retired
    /// and records native can't read.
    retiring: HashSet<String>,
    /// The health conditions each Observation holds (its owners' bindings, sorted, or its
    /// unreadable record), Observations in the order first reported.
    conditions: OrderedMap<String, Vec<String>>,
    /// Binding conditions reported as failing and not since recovered or retired: only these
    /// are recovered, so a pass that selects what it did before tells the health owner nothing.
    failing: HashSet<String>,
    /// What each Observation's activated publication installed.
    installed: HashMap<String, Vec<Signature>>,
    /// What the last selection chose for each Observation it changed, until it is installed.
    chosen: HashMap<String, Vec<Signature>>,
    /// The Observations native's lifecycle may hold, desired or active: named with memberships
    /// by a change that reached it, and not removed by one activated since. A withdrawal is sent
    /// to every one of them, whatever was last installed.
    held: HashSet<String>,
    /// The next publication replaces the whole installed set: a new scope (`reset`).
    replace: bool,
    /// The last publication generation a slice used.
    generation: u64,
    /// The scope incarnation of the last selection.
    scope: String,
    /// Each installed membership's output binding key, by Observation.
    sources: HashMap<String, Vec<(publication::Identity, publication::Key)>>,
    /// Output bindings replaced or withdrawn, unbound once no admitted callback is in flight.
    retired: HashSet<publication::Key>,
    /// What the last selection changed, until published, and how many lead as withdrawals.
    pending: Vec<Change>,
    /// How many Observations the publication under way publishes, so each slice's lifecycle
    /// preparation can size the lifecycle's tables for all of them at its first slice.
    publishing: usize,
    withdrawn: usize,
    /// The Observations the last selection failed for a reason that says nothing lasting: they
    /// stay owed when published.
    transient: HashSet<String>,
    /// Interior rewrites activation refused, by the definition a slice selected at that target:
    /// the target's code generation then, and the reason (`rewriter.TargetsRefused`). Selection
    /// refuses that membership for the same reason while its target keeps that code, so the
    /// refusal is not retried every pass; new code, or a new configuration (which clears these),
    /// tries again.
    refused: HashMap<String, ((usize, u32), &'static str)>,
    /// The Observations selection refused a membership of for one of `refused`: a new
    /// configuration clears `refused` and owes each of them a selection, so they are tried again
    /// even when their own records didn't change.
    refused_users: HashSet<String>,
    /// The Observations whose refused memberships native may still desire: a failed slice took
    /// them in, interior points included, and every activation rewrites for native's whole
    /// desired set. Until one is withdrawn (its next publication, always a bare withdrawal, sent
    /// first), any slice's activation would be refused again for it.
    uncleaned: HashSet<String>,
    /// A new configuration arrived while some refused memberships were still desired: the
    /// refusals are forgotten (and their Observations owed a selection) once none is.
    forget_refusals: bool,
    /// The last pass recorded a refusal, or withdrew refused memberships: what else it left owed
    /// is installed by the next pass, run at once.
    refusals_recorded: bool,
}

/// The reasons activation refuses an interior target with (`rewriter.TARGET_REASONS`), as the
/// code its binding condition reports; anything else reads as `install_failed`.
fn refusal_code(reason: &str) -> &'static str {
    match reason {
        "source_unverifiable" => "source_unverifiable",
        "code_changed" => "code_changed",
        "code_ownership_lost" => "code_ownership_lost",
        "limit_exceeded" => "limit_exceeded",
        "capacity_rejected" => "capacity_rejected",
        "unsupported_capability" => "unsupported_capability",
        _ => "install_failed",
    }
}

fn failed() -> PyErr {
    PyValueError::new_err("installer_failed")
}

/// A `dict[str, bytes]`'s items, owned: they stay alive while the GIL is released, and neither
/// type can change in place. An item that isn't `str` to `bytes` is skipped, as is a key with no
/// UTF-8 form (a lone surrogate): it can name no loaded code. The GIL is offered between items;
/// the configuration's dicts never change once received.
fn items<'py>(
    py: Python<'py>,
    mapping: &Bound<'py, PyDict>,
    pacer: &mut Pacer,
) -> Vec<(Bound<'py, PyString>, Bound<'py, PyBytes>)> {
    let mut out = Vec::with_capacity(mapping.len());
    for (key, value) in mapping.iter() {
        pacer.pace(py);
        let Ok(key) = key.cast_into::<PyString>() else {
            continue;
        };
        if key.to_str().is_err() {
            continue;
        }
        if let Ok(value) = value.cast_into::<PyBytes>() {
            out.push((key, value));
        }
    }
    out
}

/// Runs `body` under `guard::contain`: a panic becomes `installer_failed`, silently.
fn contained<T>(body: impl FnOnce() -> PyResult<T>) -> PyResult<T> {
    guard::contain(body).map_err(|_| failed())?
}

#[pymethods]
impl Installer {
    #[new]
    fn new() -> Self {
        Self::default()
    }

    /// A new scope: forget what was selected, seen, owed and indexed, owe a withdrawal to every
    /// Observation native holds, and replace the whole installed set at the next publication.
    /// Plans stay until a configuration no longer names their definition.
    /// Rust-only state, so it is cleared, all at once, with the GIL released.
    fn reset(&mut self, py: Python<'_>) -> PyResult<()> {
        let chosen = std::mem::take(&mut self.chosen);
        let pending = std::mem::take(&mut self.pending);
        drop(pending);
        py.detach(|| drop(chosen));
        self.replace = true;
        // The replacement's first preparation drops every point native desired.
        self.uncleaned.clear();
        contained(|| {
            let core = &mut self.core;
            let index = &mut self.index;
            let pass = &mut self.pass;
            let held = &self.held;
            py.detach(|| {
                guard::contain(|| {
                    core.selected.clear();
                    core.seen.clear();
                    core.owed.clear();
                    core.overlays.clear();
                    core.fenced.clear();
                    index.clear();
                    *pass = Default::default();
                    let mut held: Vec<&String> = held.iter().collect();
                    held.sort_unstable();
                    for identifier in held {
                        core.owed.insert(identifier);
                    }
                })
            })
            .map_err(|_| failed())
        })
    }

    /// Take a configuration: its observation and definition records, both `dict[str, bytes]`.
    /// Owes each Observation whose record changed since it was last selected, is new or is gone,
    /// and forgets plans for definitions it no longer names. Compares with the GIL released.
    fn receive(
        &mut self,
        py: Python<'_>,
        observations: &Bound<'_, PyDict>,
        definitions: &Bound<'_, PyDict>,
    ) -> PyResult<()> {
        contained(|| {
            let mut pacer = Pacer::new();
            let records = items(py, observations, &mut pacer);
            let mut borrowed: Vec<(&str, &[u8])> = Vec::with_capacity(records.len());
            for (key, value) in &records {
                if let Ok(key) = key.to_str() {
                    borrowed.push((key, value.as_bytes()));
                }
                pacer.pace(py);
            }
            // Plans no longer named are dropped a stretch at a time.
            self.plans.retain(|definition, _| {
                pacer.pace(py);
                definitions.contains(definition).unwrap_or(false)
            });
            let plans = &self.plans;
            self.versions.retain(|definition, _| {
                pacer.pace(py);
                plans.contains_key(definition)
            });
            self.event_definitions.retain(|definition, _| {
                pacer.pace(py);
                plans.contains_key(definition)
            });
            // A definition's ID names its artifact, so its record changes under the same ID only
            // when the compact encoding beside it arrives or leaves: what uses it binds again. A
            // record that is new or changed has its encoding ID read again, with the GIL released.
            let mut changed: HashSet<String> = HashSet::new();
            let mut fresh_ids: Vec<String> = Vec::new();
            let mut fresh: Vec<Bound<'_, PyBytes>> = Vec::new();
            let previous = self.definitions.as_ref().map(|d| d.bind(py).clone());
            for (key, value) in definitions.iter() {
                pacer.pace(py);
                let (Ok(identifier), Ok(record)) =
                    (key.extract::<String>(), value.cast_into::<PyBytes>())
                else {
                    continue;
                };
                let old = previous
                    .as_ref()
                    .and_then(|previous| previous.get_item(&key).ok().flatten());
                let known = self.encodings.contains_key(&identifier);
                if let Some(old) = old {
                    if old.is(&record) && known {
                        continue;
                    }
                    if let Ok(old) = old.cast::<PyBytes>() {
                        if old.as_bytes() == record.as_bytes() {
                            if known {
                                continue;
                            }
                        } else {
                            changed.insert(identifier.clone());
                        }
                    }
                }
                fresh_ids.push(identifier);
                fresh.push(record);
            }
            // Gone definitions leave the cache a stretch at a time, with the GIL held (each is
            // looked up in the configuration). The new or changed ones are read and cached with it
            // released: the cache holds no Python object.
            self.encodings.retain(|definition, _| {
                pacer.pace(py);
                definitions.contains(definition).unwrap_or(false)
            });
            {
                let documents: Vec<&[u8]> = fresh.iter().map(|r| r.as_bytes()).collect();
                let encodings = &mut self.encodings;
                let events = &mut self.event_definitions;
                py.detach(|| {
                    encodings.reserve(fresh_ids.len());
                    for (identifier, document) in fresh_ids.into_iter().zip(&documents) {
                        let encoding = guard::contain(|| record_encodings(document)).ok().flatten();
                        if events
                            .get_mut(&identifier)
                            .is_some_and(|event| event.relocate(document).is_none())
                        {
                            events.remove(&identifier);
                        }
                        encodings.insert(identifier, encoding);
                    }
                });
            }
            pacer.reset();
            // Their references, released a stretch at a time.
            for record in fresh {
                pacer.pace(py);
                drop(record);
            }
            self.definitions = Some(definitions.clone().unbind());
            let core = &mut self.core;
            py.detach(|| guard::contain(|| core.receive(&borrowed, &changed)))
                .map_err(|_| failed())?;
            pacer.reset();
            drop(borrowed);
            // The items' references, released a stretch at a time.
            for item in records {
                drop(item);
                pacer.pace(py);
            }
            Ok(())
        })
    }

    /// Owe these Observations a selection, after those already owed.
    fn owe(&mut self, py: Python<'_>, identifiers: &Bound<'_, PyAny>) -> PyResult<()> {
        contained(|| {
            let identifiers = paced_strings(py, identifiers, &mut Pacer::new())?;
            let owed = &mut self.core.owed;
            py.detach(|| {
                for identifier in &identifiers {
                    owed.insert(identifier);
                }
            });
            Ok(())
        })
    }

    /// Owe every Observation an overlay contributes to: overlays changed, the clock did, or a
    /// deadline passed.
    fn owe_overlays(&mut self, py: Python<'_>) -> PyResult<()> {
        contained(|| {
            let core = &mut self.core;
            py.detach(|| {
                guard::contain(|| {
                    let mut overlays: Vec<&String> = core.overlays.iter().collect();
                    overlays.sort_unstable();
                    for identifier in overlays {
                        core.owed.insert(identifier);
                    }
                })
            })
            .map_err(|_| failed())
        })
    }

    /// These Observations are no longer owed.
    fn settle(&mut self, py: Python<'_>, identifiers: &Bound<'_, PyAny>) -> PyResult<()> {
        contained(|| {
            let identifiers = paced_strings(py, identifiers, &mut Pacer::new())?;
            let owed = &mut self.core.owed;
            py.detach(|| {
                for identifier in &identifiers {
                    owed.remove(identifier);
                }
            });
            Ok(())
        })
    }

    /// The Observations owed a selection, in the order they became owed.
    fn owed<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        contained(|| paced_list(py, self.core.owed.ordered(), &mut Pacer::new()))
    }

    /// Start a pass over what is owed: the stop and incarnation fences due for owed records, to
    /// send before anything else (so a stop holds even if the pass fails later), and the owed
    /// withdrawals that need no look: records with no memberships (every version retired) and
    /// records native can't read. Works with the GIL released; it also finds the definitions
    /// `prepare` must lower.
    fn fence<'py>(
        &mut self,
        py: Python<'py>,
    ) -> PyResult<(Bound<'py, PyList>, Bound<'py, PyList>)> {
        contained(|| {
            let (stops, retiring) = self.fence_owed(py)?;
            let mut pacer = Pacer::new();
            Ok((
                paced_list(py, stops, &mut pacer)?,
                paced_list(py, retiring, &mut pacer)?,
            ))
        })
    }

    /// After `fence`: lower the owed definitions with the GIL released, cache what selection
    /// needs from each, index their targets for `refresh`, and record overlay membership for
    /// `owe_overlays`. Definition records are fetched in stretches of at most `HOLD`, each
    /// lowered before the next is fetched, so a large pass holds the GIL no longer than the
    /// controller's pacer does.
    fn prepare(&mut self, py: Python<'_>) -> PyResult<()> {
        contained(|| {
            let (owed, needed) = std::mem::take(&mut self.pass);
            self.lower(py, &needed);
            let core = &mut self.core;
            let versions = &self.versions;
            let index = &mut self.index;
            py.detach(|| {
                guard::contain(|| {
                    for identifier in owed {
                        let mut found: Vec<Target> = Vec::new();
                        let mut overlay = false;
                        if let Some(record) = core.record(&identifier).filter(|r| r.enabled) {
                            for (_, definition, owner) in &record.memberships {
                                overlay = overlay || owner.is_some();
                                // Only definitions this configuration names have a version, and
                                // one for another runtime names nothing this process could load:
                                // selection refuses it without looking its target up.
                                if let Some(Ok(version)) =
                                    versions.get(definition).filter(|version| {
                                        version.as_ref().is_ok_and(|v| v.runs_on(selection::PYTHON))
                                    })
                                {
                                    let target = (
                                        version.needs.module.clone(),
                                        version.needs.symbol.clone(),
                                    );
                                    if !found.contains(&target) {
                                        found.push(target);
                                    }
                                }
                            }
                        }
                        if overlay {
                            core.overlays.insert(identifier.clone());
                        } else {
                            core.overlays.remove(&identifier);
                        }
                        index.set(&identifier, found);
                    }
                })
            })
            .map_err(|_| failed())
        })
    }

    /// Bring what discovery knows about every indexed target up to date, owing a selection to
    /// each Observation at a target whose facts changed. False when discovery failed: nothing
    /// may be selected this pass.
    fn refresh(&mut self, py: Python<'_>) -> PyResult<bool> {
        #[cfg(feature = "adapter-test-surface")]
        if DISCOVERY_FAILS.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(false);
        }
        contained(|| {
            let mut pacer = Pacer::new();
            let mut new: Vec<Target> = Vec::with_capacity(self.index.new.len());
            for target in self.index.new.keys() {
                pacer.step(py);
                new.push(target.clone());
            }
            let keep = &self.index.observations_at;
            let refreshed = self.discovery.refresh(py, keep, Some(&new), &mut pacer);
            // The new targets, and once discovery has looked at them their index, are Rust's
            // alone: freed together with the GIL released, however many there are.
            let looked_at = if refreshed.is_some() {
                std::mem::take(&mut self.index.new)
            } else {
                OrderedSet::default()
            };
            py.detach(move || drop((new, looked_at)));
            pacer.reset();
            match refreshed {
                Some(changed) => {
                    let owed = &mut self.core.owed;
                    owed.reserve(self.core.current.len());
                    for target in changed {
                        // Each target is freed here, users or not: a step each.
                        pacer.step(py);
                        if let Some(users) = self.index.observations_at.get(&target) {
                            for identifier in users.keys() {
                                pacer.step(py);
                                owed.insert(identifier);
                            }
                        }
                    }
                    Ok(true)
                }
                None => {
                    let at = &self.index.observations_at;
                    self.index.new.retain(|target, _| {
                        pacer.step(py);
                        at.contains_key(target)
                    });
                    Ok(false)
                }
            }
        })
    }

    /// One pass's selection of every owed Observation, in the order the controller installs
    /// them: withdrawals first (gone, retiring, unreadable), then the rest in the order they
    /// became owed. An owed Observation that is gone and not `held` (never sent to native with
    /// memberships) is settled at once.
    ///
    /// `live_owners`: the overlays whose deadline hasn't passed, read once at the pass's start
    /// (`set[str]`, looked up in place rather than copied);
    /// a membership of any other overlay is skipped and reported as `(observation, overlay)` in
    /// `expired`. `looked`: whether this pass's discovery refresh succeeded; without it nothing
    /// with memberships is selected and it stays owed. `native_only`: whether native delivers
    /// event Observations regardless of the host's logging policy, so theirs need no Python binding.
    /// `scope`: the scope incarnation. Every selection is published, even one equal to what is
    /// installed, when the installed set is being replaced (a new scope, `reset`).
    ///
    /// Returns `(stops, health, expired, raised)`: the fences still due, the health reports and
    /// recoveries to make, the expired overlay memberships, and what selection raised, if
    /// anything: the pass stopped there, what it hadn't finished stays owed, and the controller
    /// raises it once it has applied the rest. What changed waits for `publish`, withdrawals
    /// first (`pending_changes` shows it). Settles every owed Observation that needs nothing
    /// published and counts the pass toward discovery's retry schedule.
    #[pyo3(signature = (*, live_owners, looked, native_only, scope))]
    fn select_owed<'py>(
        &mut self,
        py: Python<'py>,
        live_owners: &Bound<'py, PySet>,
        looked: bool,
        native_only: bool,
        scope: &str,
    ) -> PyResult<Bound<'py, PyTuple>> {
        contained(|| {
            let Selected {
                stops,
                health,
                expired,
                raised,
            } = self.select(py, live_owners, looked, native_only, scope)?;
            let mut pacer = Pacer::new();
            PyTuple::new(
                py,
                [
                    paced_list(py, stops, &mut pacer)?.into_any(),
                    paced_list(py, health, &mut pacer)?.into_any(),
                    paced_list(py, expired, &mut pacer)?.into_any(),
                    raised.map_or_else(
                        || py.None().into_bound(py),
                        |error| error.into_value(py).into_bound(py).into_any(),
                    ),
                ],
            )
        })
    }

    /// Owe a selection to every Observation with a health condition (`gone_only`: only those
    /// the configuration no longer offers), so a pass retires what they reported.
    #[pyo3(signature = (*, gone_only))]
    fn owe_conditioned(&mut self, py: Python<'_>, gone_only: bool) -> PyResult<()> {
        contained(|| {
            // Rust-only state: scanned with the GIL released, however many conditions there are.
            let conditions = &self.conditions;
            let core = &mut self.core;
            py.detach(|| {
                guard::contain(|| {
                    for identifier in conditions.keys() {
                        if !gone_only || !core.current.contains_key(identifier) {
                            core.owed.insert(identifier);
                        }
                    }
                })
            })
            .map_err(|_| failed())
        })
    }

    /// The binding and record health conditions held for `identifier`, in sorted order.
    fn conditions_of(&self, identifier: &str) -> Vec<String> {
        self.conditions.get(identifier).cloned().unwrap_or_default()
    }

    /// Native event output to register event Observations' layouts with, and the SDK's event
    /// policy: the attribute keys to redact (lowercase `fnmatch` patterns) and the attribute
    /// count and length limits. Until this is called, no definition is a native event.
    fn configure_events(
        &mut self,
        events: Py<ObservationEvents>,
        patterns: &Bound<'_, PyAny>,
        count_limit: i64,
        length_limit: i64,
    ) {
        // Without usable policy, standalone events cannot install. Keep the extraction error
        // for an encoded span that tries to register under that policy.
        let policy = patterns
            .extract::<Vec<String>>()
            .map(|patterns| EventPolicy {
                patterns,
                count_limit,
                length_limit,
            });
        self.events = Some((events, policy));
    }

    /// One controller pass in native, from the configuration to publication (the Rust-owned
    /// installer design's `step`): take a changed configuration (`receive`, after `reset` in a
    /// new scope), owe what changed overlays, the clock or a passed deadline make due, send stop
    /// fences, lower plans, look at changed targets, select every owed Observation and publish
    /// what changed.
    ///
    /// `host` is the controller's side (`runtime._Pass`). It carries the pass's inputs:
    /// `observations` and `definitions` when the configuration changed (else `None`),
    /// `new_scope`, `overlays_changed`, `owe_overlays`, `overlays_unsent`, `live_owners`,
    /// `native_only` and `scope`. It is told once native holds the configuration and what the
    /// clock made due (`received`), and asked only for what is Python's: each stop (`stop`),
    /// health report (`health`) and expired overlay membership (`expired`) individually after
    /// selection completes, and publication's callbacks (see `publish`); none of them may call
    /// into this installer.
    ///
    /// Returns `(raised, waiting_only)`: what selection raised, for the controller to raise once
    /// the rest is applied, and whether everything still owed only waits for discovery's retry
    /// schedule. Whether work remains for an immediate next pass is `unreached`: discovery's
    /// looks ran out of their budget. The GIL is offered once a burst of work reaches `HOLD`.
    fn step<'py>(
        &mut self,
        py: Python<'py>,
        host: &Bound<'py, PyAny>,
    ) -> PyResult<(Option<Bound<'py, PyAny>>, bool)> {
        contained(|| {
            let mut pacer = Pacer::new();
            self.refusals_recorded = false;
            let observations = host.getattr("observations")?;
            if !observations.is_none() {
                // A new configuration tries every refused rewrite again, below.
                self.forget_refusals = true;
                let definitions = host.getattr("definitions")?;
                let (observations, definitions) = (
                    observations.cast::<PyDict>()?,
                    definitions.cast::<PyDict>()?,
                );
                if host.getattr("new_scope")?.is_truthy()? {
                    // Owes a withdrawal to everything native holds and every Observation offered:
                    // nothing was selected in this scope yet. Conditions reported for
                    // Observations no longer offered are retired.
                    self.reset(py)?;
                    self.receive(py, observations, definitions)?;
                    self.owe_conditioned(py, false)?;
                } else {
                    // Owes what changed, is new or is gone; forgets plans no definition names.
                    self.receive(py, observations, definitions)?;
                    self.owe_conditioned(py, true)?;
                    if host.getattr("overlays_changed")?.is_truthy()? {
                        self.owe_overlays(py)?;
                    }
                }
            }
            // Forgotten only once native desires no refused membership (a new scope's
            // replacement drops them all): until then selection refuses them again, so their
            // withdrawals go out first and no other slice is refused for them.
            if self.forget_refusals && self.uncleaned.is_empty() {
                self.forget_refusals = false;
                self.refused.clear();
                // Unchanged records aren't owed by `receive`: an Observation a refused rewrite
                // left uninstalled is owed here, so its selection tries it again.
                for identifier in std::mem::take(&mut self.refused_users) {
                    self.core.owed.insert(&identifier);
                }
            }
            if host.getattr("owe_overlays")?.is_truthy()? {
                self.owe_overlays(py)?;
            }
            // Native holds the configuration and what the clock made due: the controller may now
            // count them as taken, so a pass that fails from here on doesn't send them again
            // (a new scope's reset would replay what this pass already published).
            // Each step of the pass below checks the pacer as it starts: a step may run long
            // on its own, and so may what came before it.
            pacer.pace_now(py);
            host.call_method0("received")?;
            pacer.pace_now(py);
            // Stop and incarnation fences reach the lifecycle first: a stop must hold even if
            // discovery or a slice below fails this pass.
            let (stops, _) = self.fence_owed(py)?;
            pacer.reset();
            for (observation, incarnation, serial) in stops {
                pacer.step(py);
                host.call_method1("stop", (observation, incarnation, serial))?;
            }
            // Every plan owed Observations need, lowered with the GIL released, and their targets
            // indexed; then discovery looks at what may have changed. When it fails, nothing is
            // selected, and what needs no look still goes out.
            pacer.pace_now(py);
            self.prepare(py)?;
            pacer.pace_now(py);
            let looked = self.refresh(py)?;
            pacer.pace_now(py);
            let live = host.getattr("live_owners")?;
            let native_only = host.getattr("native_only")?.is_truthy()?;
            let scope: String = host.getattr("scope")?.extract()?;
            let Selected {
                stops,
                health,
                expired,
                raised,
            } = self.select(py, live.cast::<PySet>()?, looked, native_only, &scope)?;
            pacer.reset();
            for (observation, incarnation, serial) in stops {
                pacer.step(py);
                host.call_method1("stop", (observation, incarnation, serial))?;
            }
            for operation in health {
                pacer.step(py);
                host.call_method1("health", operation)?;
            }
            for (identifier, owner) in expired {
                pacer.step(py);
                host.call_method1("expired", (identifier, owner))?;
            }
            // Withdrawals go first, in slices of their own; new expiries are published even with
            // no change.
            if self.publication_due() || host.getattr("overlays_unsent")?.is_truthy()? {
                self.publish_pending(py, host)?;
            }
            let raised = raised.map(|error| error.into_value(py).into_bound(py).into_any());
            Ok((raised, self.waiting_only(py)))
        })
    }

    /// Publish what the last selection changed (`select_owed`), withdrawals first, a slice at a
    /// time: each slice prepared in the lifecycle, bound and activated, and from then on
    /// capturing. A slice that fails leaves its Observations owed and raises; one the controller
    /// stops before leaves the rest owed. `host` is the controller's side
    /// (`runtime._Pass`), asked a slice at a time only for what is Python's; it must not
    /// call into this installer. The GIL is offered once a burst of work reaches `HOLD`.
    fn publish(&mut self, py: Python<'_>, host: &Bound<'_, PyAny>) -> PyResult<()> {
        contained(|| self.publish_pending(py, host))
    }

    /// Whether a publication is due whatever overlays did: the last selection changed something,
    /// or the installed set is being replaced.
    #[getter]
    fn publication_due(&self) -> bool {
        !self.pending.is_empty() || self.replace
    }

    /// What the last selection left for `publish`, as `(observation, selected, items)`, each item
    /// `(request, owner, (token, definition, overlay), python_event_layout, (qualname, filename,
    /// first_line))` (an empty `items` is a removal), how many lead as withdrawals, and the
    /// Observations whose selection failed for a reason that says nothing lasting, sorted. Built
    /// on request, for inspection: publication reads native's own copy.
    fn pending_changes<'py>(
        &self,
        py: Python<'py>,
    ) -> PyResult<(Bound<'py, PyList>, usize, Vec<String>)> {
        let changes = PyList::empty(py);
        for (identifier, selected, items) in &self.pending {
            let items_list = PyList::empty(py);
            for ((plan, code, owner_of), owner, member, python_event_layout, target) in items {
                items_list.append((
                    (
                        Py::new(py, BoundaryPlan::clone(plan))?,
                        *code,
                        owner_of.clone(),
                    ),
                    owner.clone(),
                    member.clone(),
                    *python_event_layout,
                    target.clone(),
                ))?;
            }
            changes.append((identifier.clone(), *selected, items_list))?;
        }
        let mut transient: Vec<String> = self.transient.iter().cloned().collect();
        transient.sort_unstable();
        Ok((changes, self.withdrawn, transient))
    }

    /// Whether everything still owed is owed only because its last selection failed for a reason
    /// that says nothing lasting: discovery's retry schedule decides when to look again.
    #[getter]
    fn waiting_only(&self, py: Python<'_>) -> bool {
        // Thousands of identifiers hashed: Rust's alone, read with the GIL released.
        let (owed, transient) = (&self.core.owed, &self.transient);
        let waiting = py.detach(|| {
            owed.0
                .keys()
                .all(|identifier| transient.contains(identifier))
        });
        taken_back(Instant::now());
        waiting
    }

    /// The Observations native's lifecycle may hold, sorted: for inspection.
    fn held(&self) -> Vec<String> {
        let mut held: Vec<String> = self.held.iter().cloned().collect();
        held.sort_unstable();
        held
    }

    /// Every installed output binding's key.
    fn bindings(&self) -> Vec<publication::Key> {
        self.sources
            .values()
            .flat_map(|installed| installed.iter().map(|(_, key)| key.clone()))
            .collect()
    }

    /// How many output bindings are retired and not yet unbound.
    #[getter]
    fn retired(&self) -> usize {
        self.retired.len()
    }

    /// The retired output bindings' keys, handed over to be unbound: call once no admitted
    /// callback is in flight. Made into Python objects a stretch at a time: a replaced
    /// configuration can retire a binding per Observation.
    fn take_retired<'py>(&mut self, py: Python<'py>) -> PyResult<Bound<'py, PyList>> {
        let keys = std::mem::take(&mut self.retired);
        paced_list(py, keys, &mut Pacer::new())
    }

    /// What discovery found at these targets proved stale: the next pass looks again.
    fn invalidate(&mut self, targets: Vec<Target>) {
        self.discovery.state.invalidate(targets);
    }

    /// Whether a pass could now find something its last didn't: a watcher reported a change
    /// that a look confirms, a pass is due, or a slow retry came round. True after a fault.
    fn changed(&mut self, py: Python<'_>) -> bool {
        self.discovery.changed(py)
    }

    /// The watcher kinds CPython had no free slot for (see `Discovery.unwatched`).
    #[getter]
    fn unwatched<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyTuple>>> {
        self.discovery
            .unwatched()
            .map(|kinds| PyTuple::new(py, kinds))
            .transpose()
    }

    /// Whether a selection keeps failing for a reason that says nothing lasting.
    #[getter]
    fn retrying_slowly(&self) -> bool {
        self.discovery.state.retrying_slowly()
    }

    /// Whether the last pass left targets its looks didn't reach (one ran out of budget), so the
    /// controller can run the next pass at once instead of at its next tick.
    #[getter]
    fn unreached(&self) -> bool {
        self.discovery.state.unreached()
    }

    /// Whether the last pass recorded an interior rewrite refused at some target: what else its
    /// slice held is still owed, and the controller runs the next pass at once to install it.
    #[getter]
    fn refusals_recorded(&self) -> bool {
        self.refusals_recorded
    }

    /// The refused interior rewrites selection now refuses, as `(definition, code_generation,
    /// reason)`, sorted: for inspection.
    fn refusals(&self) -> Vec<(String, (usize, u32), &'static str)> {
        let mut refused: Vec<_> = self
            .refused
            .iter()
            .map(|(definition, (code, reason))| (definition.clone(), *code, *reason))
            .collect();
        refused.sort_unstable();
        refused
    }

    /// Targets discovery has looked at in loaded code since it began.
    #[getter]
    fn targets_looked(&self) -> u64 {
        self.discovery.state.looked
    }

    /// The watch discovery is told about changes through, for `close_watch` at shutdown.
    #[getter]
    fn watch_owner(&self) -> u64 {
        self.discovery.owner()
    }
}

/// What selecting one owed Observation did.
struct Step {
    /// It went through selection (counts toward discovery's retry schedule).
    selecting: bool,
    /// Nothing to publish: settle it unless its selection was transient.
    processed: bool,
}

/// The pass-wide inputs to `select_one`: live owners, whether discovery looked, whether native
/// delivers events, whether to republish everything, and the scope incarnation.
type PassInputs<'a> = (&'a mut dyn FnMut(&str) -> bool, bool, bool, bool, &'a str);

impl Installer {
    /// `select_owed`'s work: selection's results as Rust values, its changes left for `publish`.
    fn select<'py>(
        &mut self,
        py: Python<'py>,
        live_owners: &Bound<'py, PySet>,
        looked: bool,
        native_only: bool,
        scope: &str,
    ) -> PyResult<Selected> {
        let owners = live_owners.as_unbound();
        py.detach(|| {
            // The controller supplies one fixed overlay snapshot for the pass. Consult it only
            // for overlays the owed records name. Baseline memberships need no Python access.
            let mut live = HashMap::new();
            let mut is_live = |id: &str| {
                if let Some(&found) = live.get(id) {
                    return found;
                }
                let found = Python::attach(|py| owners.bind(py).contains(id).unwrap_or(false));
                live.insert(id.to_owned(), found);
                found
            };
            self.select_changes(&mut is_live, looked, native_only, scope)
        })
    }

    /// Prepare change requests, signatures and health from the discovery snapshot off the GIL.
    /// Only an interior-point proof and the supplied overlay lookup need the interpreter.
    fn select_changes(
        &mut self,
        is_live: &mut dyn FnMut(&str) -> bool,
        looked: bool,
        native_only: bool,
        scope: &str,
    ) -> PyResult<Selected> {
        let mut out = PassOut::default();
        let replace = self.replace;
        self.pending.clear();
        self.withdrawn = 0;
        self.transient.clear();
        self.scope = scope.to_owned();

        let mut owed: Vec<String> = Vec::new();
        for identifier in self.core.owed.ordered() {
            owed.push(identifier.to_owned());
        }
        // Gone and never held: nothing to withdraw from native, so settled now, before a
        // later failure could end the pass with it still owed. The rest, withdrawals (gone or
        // retiring) first.
        let mut withdrawals: Vec<String> = Vec::new();
        let mut rest: Vec<String> = Vec::new();
        for identifier in owed {
            if !self.core.current.contains_key(&identifier) {
                if self.held.contains(&identifier) {
                    withdrawals.push(identifier);
                } else {
                    self.retire_conditions(&identifier, &mut out.health);
                    self.core.selected.remove(&identifier);
                    self.core.seen.remove(&identifier);
                    self.core.owed.remove(&identifier);
                    self.chosen.remove(&identifier);
                }
            } else if self.retiring.contains(&identifier) {
                withdrawals.push(identifier);
            } else {
                rest.push(identifier);
            }
        }
        let count = withdrawals.len();
        // Sized for every Observation this pass selects before the loop starts: a table that
        // grows rehashes every entry it holds in one stretch, which late in a large install takes
        // milliseconds (several tables grew at once at the 7,168th Observation, where tables of
        // 8,192 buckets fill).
        let selecting_now = count.saturating_add(rest.len());
        out.changes.reserve(selecting_now);
        self.chosen
            .reserve(selecting_now.saturating_sub(self.chosen.len()));
        self.core
            .seen
            .reserve(selecting_now.saturating_sub(self.core.seen.len()));
        self.core
            .selected
            .reserve(selecting_now.saturating_sub(self.core.selected.len()));
        self.conditions
            .reserve(selecting_now.saturating_sub(self.conditions.len()));
        let mut processed: Vec<String> = Vec::with_capacity(selecting_now);
        let mut transient: HashSet<String> = HashSet::new();
        let mut selecting = false;
        let mut reached_rest = false;
        // What the host raised (a proof's `KeyboardInterrupt`, say) or a Python failure
        // ends the pass there, but what it already decided still reaches the controller,
        // which raises this after applying it: native has recorded those reports as made.
        let mut raised: Option<PyErr> = None;
        for (position, identifier) in withdrawals.into_iter().chain(rest).enumerate() {
            if position == count {
                out.withdrawn = out.changes.len();
                reached_rest = true;
            }
            let step = match self.select_one(
                &identifier,
                (is_live, looked, native_only, replace, scope),
                &mut out,
                &mut transient,
            ) {
                Ok(step) => step,
                Err(error) => {
                    raised = Some(error);
                    break;
                }
            };
            selecting |= step.selecting;
            if step.processed {
                processed.push(identifier);
            }
        }
        if !reached_rest {
            // Every change is a withdrawal: there was no other, or the pass ended first.
            out.withdrawn = out.changes.len();
        }
        if !self.uncleaned.is_empty() {
            // The bare withdrawals of Observations whose refused memberships native still desires
            // go out first, ahead of the other withdrawals (all of them removals, so no addition
            // overtakes a removal): until they do, every activation, of any slice, would rewrite
            // for those interior points and be refused again.
            let uncleaned = &self.uncleaned;
            let mut changes = std::mem::take(&mut out.changes);
            let rest = changes.split_off(out.withdrawn);
            let (mut front, withdrawals): (Vec<Change>, Vec<Change>) = changes
                .into_iter()
                .partition(|(identifier, _, _)| uncleaned.contains(identifier));
            let (cleanups, rest): (Vec<Change>, Vec<Change>) = rest
                .into_iter()
                .partition(|(identifier, _, _)| uncleaned.contains(identifier));
            front.extend(cleanups);
            front.extend(withdrawals);
            out.withdrawn = front.len();
            front.extend(rest);
            out.changes = front;
        }
        if selecting {
            // The retry schedule advances once a pass, however many it selected.
            self.discovery.state.record_pass(!transient.is_empty());
        }
        for identifier in processed {
            if !transient.contains(&identifier) {
                self.core.owed.remove(&identifier);
            }
        }
        let PassOut {
            stops,
            health,
            expired,
            changes,
            withdrawn,
        } = out;
        self.pending = changes;
        self.withdrawn = withdrawn;
        self.transient = transient;
        Ok(Selected {
            stops,
            health,
            expired,
            raised,
        })
    }

    /// `fence`'s work: the stops still due and the records to withdraw with no look, as Rust
    /// values.
    fn fence_owed(&mut self, py: Python<'_>) -> PyResult<(Vec<Stop>, Vec<String>)> {
        let core = &mut self.core;
        let plans = &self.plans;
        let (fenced, pass) = py
            .detach(|| {
                guard::contain(|| {
                    core.fenced.clear();
                    let mut stops = Vec::new();
                    let mut retiring = Vec::new();
                    let mut needed = Vec::new();
                    let mut wanted: HashSet<String> = HashSet::new();
                    let owed: Vec<String> =
                        core.owed.ordered().into_iter().map(str::to_owned).collect();
                    for identifier in &owed {
                        let Some(entry) = core.current.get(identifier) else {
                            continue;
                        };
                        let Some(record) = entry.record.clone() else {
                            // Withdrawn without a look, first, like a retired one.
                            retiring.push(identifier.clone());
                            continue;
                        };
                        let due = core.fences(identifier, &record);
                        if !due.is_empty() {
                            core.fenced.insert(identifier.clone());
                            stops.extend(due);
                        }
                        if record.memberships.is_empty() {
                            retiring.push(identifier.clone());
                        }
                        for (_, definition, _) in &record.memberships {
                            if !plans.contains_key(definition) && wanted.insert(definition.clone())
                            {
                                needed.push(definition.clone());
                            }
                        }
                    }
                    ((stops, retiring), (owed, needed))
                })
            })
            .map_err(|_| failed())?;
        self.pass = pass;
        let (stops, retiring) = fenced;
        // Built, and the previous set dropped, with the GIL released: IDs can be long.
        let native_retiring = &mut self.retiring;
        py.detach(|| *native_retiring = retiring.iter().cloned().collect());
        Ok((stops, retiring))
    }

    /// What these Observations had installed is no longer known to be: native may change what it
    /// desires for them even if their change then fails.
    fn uninstall(&mut self, identifiers: &[String]) {
        for identifier in identifiers {
            self.installed.remove(identifier);
        }
    }

    /// The publication of these Observations activated: what the last selection chose for each
    /// is installed (nothing, for a removal).
    fn install(&mut self, identifiers: &[String]) {
        for identifier in identifiers {
            match self.chosen.remove(identifier) {
                Some(signature) if !signature.is_empty() => {
                    self.installed.insert(identifier.clone(), signature);
                }
                _ => {
                    self.installed.remove(identifier);
                }
            }
        }
    }

    /// Selects the first of `definitions` that binds, from what discovery last found, and
    /// whether the selection learned nothing lasting.
    fn choose(&mut self, definitions: &[String]) -> PyResult<(Report, bool)> {
        let versions: Vec<Offered> = definitions
            .iter()
            .map(|definition| {
                self.versions
                    .get(definition)
                    .cloned()
                    .unwrap_or(Err(Unreadable))
            })
            .collect();
        let observation = OfferedObservation {
            enabled: true,
            versions: &versions,
        };
        let mut prover = PyProver::new(None);
        let state = &self.discovery.state;
        let chosen = guard::contain(|| state.select(&observation, &mut prover))
            .unwrap_or_else(|_| (selection::failed(), true));
        prover.raise()?;
        Ok(chosen)
    }

    /// Retires every condition `identifier` reported: the health owner hears `stopped`, never a
    /// recovery, since a withdrawal proves nothing was repaired. Named for its Observation, as
    /// the report was, so the record keeps the Observation it is about.
    fn retire_conditions(&mut self, identifier: &str, health: &mut Vec<HealthOp>) {
        for condition in self.conditions.remove(identifier).unwrap_or_default() {
            self.failing.remove(&condition);
            health.push((
                condition,
                Some("lifecycle"),
                Some("stopped"),
                None,
                Some(identifier.to_owned()),
                None,
            ));
        }
    }

    /// Reports `condition` failing for `identifier`.
    fn fail(
        &mut self,
        health: &mut Vec<HealthOp>,
        condition: String,
        code: &'static str,
        reason: Option<&'static str>,
        identifier: &str,
        detail: Option<selection::TargetDetail>,
    ) {
        self.failing.insert(condition.clone());
        health.push((
            condition,
            Some("binding"),
            Some(code),
            reason,
            Some(identifier.to_owned()),
            detail,
        ));
    }

    /// Selection for one owed Observation (see `select_owed`).
    fn select_one(
        &mut self,
        identifier: &str,
        (is_live, looked, native_only, replace, scope): PassInputs<'_>,
        out: &mut PassOut,
        transient: &mut HashSet<String>,
    ) -> PyResult<Step> {
        let unchanged = Step {
            selecting: false,
            processed: false,
        };
        let unreadable = observation_condition(identifier);
        let Some(record) = self.core.record(identifier).cloned() else {
            if self.core.current.contains_key(identifier) {
                // Offered, but native can't read the record (the configuration's parser accepts
                // more than native's): withdrawn and reported, not retried each pass. Kept as a
                // condition, so a removal retires it and a readable record recovers it; one
                // already reported stays reported, never retired between.
                for condition in self.conditions.remove(identifier).unwrap_or_default() {
                    self.failing.remove(&condition);
                    if condition != unreadable {
                        out.health.push((
                            condition,
                            Some("lifecycle"),
                            Some("stopped"),
                            None,
                            Some(identifier.to_owned()),
                            None,
                        ));
                    }
                }
                out.health.push((
                    unreadable.clone(),
                    Some("lifecycle"),
                    Some("invalid_record"),
                    Some("installation_failed"),
                    Some(identifier.to_owned()),
                    None,
                ));
                self.conditions
                    .insert(identifier.to_owned(), vec![unreadable]);
            } else {
                self.retire_conditions(identifier, &mut out.health);
            }
            self.core.selected.remove(identifier);
            self.core.seen.remove(identifier);
            self.chosen.remove(identifier);
            if !self.held.contains(identifier) {
                // Never sent to native with memberships: nothing to withdraw, nothing owed.
                return Ok(Step {
                    selecting: false,
                    processed: true,
                });
            }
            // Native may hold it as desired from a change that didn't activate, so the removal
            // is sent whatever is installed, until one is activated.
            self.chosen.insert(identifier.to_owned(), Vec::new());
            out.changes.push((identifier.to_owned(), false, Vec::new()));
            return Ok(unchanged);
        };
        if let Some(held) = self.conditions.get_mut(identifier) {
            if let Some(position) = held.iter().position(|c| *c == unreadable) {
                // Its record reads now: the `invalid_record` report is over.
                held.remove(position);
                out.health.push((unreadable, None, None, None, None, None));
                if held.is_empty() {
                    self.conditions.remove(identifier);
                }
            }
        }
        // Fences not sent by `fence` (it became owed since), and whether this record's
        // incarnation, stop serial or enabled flag is new to selection.
        if !self.core.fenced.contains(identifier) {
            out.stops.extend(self.core.fences(identifier, &record));
        }
        let now = (
            record.incarnation.clone(),
            record.stop_serial,
            record.enabled,
        );
        let seen_changed = self.core.seen.get(identifier) != Some(&now);
        self.core.seen.insert(identifier.to_owned(), now);
        if !record.enabled {
            self.retire_conditions(identifier, &mut out.health);
            if seen_changed {
                out.health.push((
                    observation_condition(identifier),
                    Some("lifecycle"),
                    Some("stopped"),
                    None,
                    Some(identifier.to_owned()),
                    None,
                ));
            }
            // Remembered, so a later revision with the same record owes it nothing. Native
            // already disabled it in its desired set (the stop); only what is installed needs a
            // removal.
            self.mark_selected(identifier);
            if self.held.contains(identifier) {
                self.chosen.insert(identifier.to_owned(), Vec::new());
                out.changes.push((identifier.to_owned(), false, Vec::new()));
                return Ok(unchanged);
            }
            return Ok(Step {
                selecting: false,
                processed: true,
            });
        }
        if self.uncleaned.contains(identifier) && self.held.contains(identifier) {
            // Native still desires this Observation's refused memberships (a failed slice took
            // them in): first a bare withdrawal, sent ahead of the rest, which leaves it owed.
            // It needs no look, so it goes out even when discovery failed; selection runs for it
            // at the next pass.
            self.chosen.insert(identifier.to_owned(), Vec::new());
            out.changes.push((identifier.to_owned(), false, Vec::new()));
            return Ok(unchanged);
        }
        if !looked && !record.memberships.is_empty() {
            // Selection waits for discovery: what is installed stays, and this stays owed. A
            // record with no memberships (every version retired) needs no look.
            return Ok(unchanged);
        }
        // Each owner's memberships, in record order; an expired overlay's are skipped.
        let mut owners: Vec<(Option<String>, Vec<Membership>)> = Vec::new();
        for member in &record.memberships {
            let owner = member.2.clone();
            if let Some(overlay) = &owner {
                if !is_live(overlay) {
                    out.expired.push((identifier.to_owned(), overlay.clone()));
                    continue;
                }
            }
            match owners.iter_mut().find(|(o, _)| *o == owner) {
                Some((_, members)) => members.push(member.clone()),
                None => owners.push((owner, vec![member.clone()])),
            }
        }
        let mut wanted: Vec<String> = owners
            .iter()
            .map(|(owner, _)| binding_condition(identifier, owner.as_deref()))
            .collect();
        wanted.sort_unstable();
        for condition in self.conditions.get(identifier).cloned().unwrap_or_default() {
            if !wanted.contains(&condition) {
                // Withdrawal retires reporting; it does not prove the failed target was
                // repaired. Consumers must not interpret it as an all-clear.
                self.failing.remove(&condition);
                out.health.push((
                    condition,
                    Some("lifecycle"),
                    Some("stopped"),
                    None,
                    Some(identifier.to_owned()),
                    None,
                ));
            }
        }
        if wanted.is_empty() {
            self.conditions.remove(identifier);
        } else {
            self.conditions.insert(identifier.to_owned(), wanted);
        }
        let mut items: Vec<Item> = Vec::new();
        let mut signature: Vec<Signature> = Vec::new();
        for (owner, members) in owners {
            let condition = binding_condition(identifier, owner.as_deref());
            let definitions: Vec<String> = members.iter().map(|m| m.1.clone()).collect();
            // Interior points are proved through `source_proof.prove_target`.
            let (report, moved) = self.choose(&definitions)?;
            if moved {
                transient.insert(identifier.to_owned());
            }
            let found = report
                .selected_index
                .zip(report.target.as_ref())
                .and_then(|(index, facts)| Some((index, facts, facts.code_generation?)));
            let Some((index, facts, code_generation)) = found else {
                if let Some(code) = report.code {
                    let detail = report
                        .candidates
                        .first()
                        .filter(|candidate| candidate.code == Some(code))
                        .and_then(|candidate| candidate.target_detail);
                    self.fail(&mut out.health, condition, code, None, identifier, detail);
                }
                continue;
            };
            let Some(member) = members.get(index).cloned() else {
                continue;
            };
            let target = (
                facts.qualname.clone().unwrap_or_default(),
                facts.filename.clone(),
                facts.first_line,
            );
            let context_manager = facts.scope;
            let (plan, refused) = self.plan(&member.1);
            let Some(plan) = plan else {
                self.fail(
                    &mut out.health,
                    condition,
                    refused.unwrap_or("install_failed"),
                    Some("installation_failed"),
                    identifier,
                    None,
                );
                continue;
            };
            if let Some(reason) = self.rewrite_refusal(&member.1, code_generation) {
                // Activation refused this rewrite at this code: refused again, not retried.
                self.fail(
                    &mut out.health,
                    condition,
                    reason,
                    Some("installation_failed"),
                    identifier,
                    None,
                );
                self.refused_users.insert(identifier.to_owned());
                continue;
            }
            let standalone = self.event_definitions.contains_key(&member.1);
            if standalone {
                let unavailable = if !(native_only && self.native_event(&member.1)) {
                    Some("events_unavailable")
                } else if self.encoding_id(&member.1).is_none() {
                    Some("encoding_unavailable")
                } else {
                    None
                };
                if let Some(code) = unavailable {
                    self.fail(
                        &mut out.health,
                        condition,
                        code,
                        Some("incompatible"),
                        identifier,
                        None,
                    );
                    continue;
                }
            }
            let python_event_layout = plan.has_events && !standalone;
            if self.failing.remove(&condition) {
                out.health.push((condition, None, None, None, None, None));
            }
            signature.push(Signature {
                scope: scope.to_owned(),
                incarnation: record.incarnation.clone(),
                stop_serial: record.stop_serial,
                token: member.0.clone(),
                definition: member.1.clone(),
                code_generation,
                context_manager,
                owner: owner.clone(),
                encoding: self.encoding_id(&member.1),
            });
            let request = (
                plan,
                code_generation,
                (
                    identifier.to_owned(),
                    record.incarnation.clone(),
                    record.stop_serial,
                    member.0.clone(),
                    member.1.clone(),
                    owner.clone(),
                    true,
                ),
            );
            items.push((request, owner, member, python_event_layout, target));
        }
        self.mark_selected(identifier);
        let installed = self
            .installed
            .get(identifier)
            .map_or(&[][..], Vec::as_slice);
        if signature == installed && !replace {
            return Ok(Step {
                selecting: true,
                processed: true,
            });
        }
        let selected = !signature.is_empty();
        self.chosen.insert(identifier.to_owned(), signature);
        out.changes.push((identifier.to_owned(), selected, items));
        Ok(Step {
            selecting: true,
            processed: false,
        })
    }

    /// Why activation refused the rewrite `definition` needs at a target whose code is
    /// `code_generation`, if it did at that code.
    fn rewrite_refusal(
        &self,
        definition: &str,
        code_generation: (usize, u32),
    ) -> Option<&'static str> {
        self.refused
            .get(definition)
            .and_then(|(code, reason)| (*code == code_generation).then_some(*reason))
    }

    /// The encodings beside `definition`'s record, by output, if any, as `receive` read them:
    /// a native layout and a Python-bound one both carry them.
    fn encoding_id(&self, definition: &str) -> Option<String> {
        self.encodings
            .get(definition)?
            .as_ref()
            .map(|encoding| encoding.signature.clone())
    }

    /// Whether this is a standalone event and the native owner has a usable layout policy.
    fn native_event(&self, definition: &str) -> bool {
        self.events
            .as_ref()
            .is_some_and(|(_, policy)| policy.is_ok())
            && self.event_definitions.contains_key(definition)
    }

    /// The definition's boundary plan, or why there is none. Selection reads only definitions
    /// `prepare` lowered, so one with no entry is one the configuration doesn't name.
    fn plan(&self, definition: &str) -> (Option<Arc<BoundaryPlan>>, Option<&'static str>) {
        match self.plans.get(definition) {
            None => (None, Some("invalid_plan")),
            Some(Plan::Lowered(plan)) => (Some(Arc::clone(plan)), None),
            Some(Plan::Refused(reason)) => (None, Some(*reason)),
        }
    }

    /// `identifier` was selected from its current record: a later configuration owes it a
    /// selection only if that record changes.
    fn mark_selected(&mut self, identifier: &str) {
        let Some(raw) = self
            .core
            .current
            .get(identifier)
            .map(|e| Arc::clone(&e.raw))
        else {
            return;
        };
        match self.core.selected.get_mut(identifier) {
            Some((_, old)) => *old = raw,
            None => {
                self.core
                    .selected
                    .insert(identifier.to_owned(), (self.core.selected_next, raw));
                self.core.selected_next = self.core.selected_next.wrapping_add(1);
            }
        }
    }

    /// A definition whose record can't be read as `bytes`: no plan, and nothing to select.
    fn refuse(&mut self, definition: &str) {
        self.plans
            .insert(definition.to_owned(), Plan::Refused("plan_failed"));
        self.versions.insert(definition.to_owned(), Err(Unreadable));
        self.event_definitions.remove(definition);
    }

    /// Lower these definitions' records with the GIL released: fetched from the configuration
    /// with the GIL held for at most `HOLD` at a time, then lowered together. A definition the
    /// configuration doesn't name gets no plan; one whose record isn't `bytes` is refused
    /// (`plan_failed`), never raised.
    fn lower(&mut self, py: Python<'_>, needed: &[String]) {
        let Some(definitions) = self.definitions.as_ref().map(|d| d.bind(py).clone()) else {
            return;
        };
        // One timer for every interval with the GIL held, from the call or the last time it was
        // taken back: fetching, inserting what was lowered, and dropping a batch's references.
        let mut pacer = Pacer::new();
        // Grown once here, not rehashed in the middle of a stretch.
        self.plans.reserve(needed.len());
        self.versions.reserve(needed.len());
        let mut remaining = needed.iter().peekable();
        while remaining.peek().is_some() {
            let mut documents: Vec<(&str, Bound<'_, PyBytes>)> = Vec::new();
            for definition in remaining.by_ref() {
                match definitions.get_item(definition) {
                    Ok(Some(document)) => match document.cast_into::<PyBytes>() {
                        Ok(document) => documents.push((definition, document)),
                        Err(_) => self.refuse(definition),
                    },
                    Ok(None) => {}
                    Err(_) => self.refuse(definition),
                }
                if pacer.due() {
                    break;
                }
            }
            let patterns = self
                .events
                .as_ref()
                .and_then(|(_, policy)| policy.as_ref().ok())
                .map(|policy| policy.patterns.as_slice())
                .filter(|patterns| !patterns.iter().any(|p| p.contains('[')));
            let redacted =
                |key: &str| patterns.is_some_and(|patterns| span_key_redacted(patterns, key));
            let borrowed: Vec<(&str, &[u8])> = documents
                .iter()
                .map(|(definition, document)| (*definition, document.as_bytes()))
                .collect();
            let lowered = py.detach(|| {
                borrowed
                    .iter()
                    .map(|(definition, document)| (*definition, lower(document, &redacted)))
                    .collect::<Vec<_>>()
            });
            pacer.reset();
            for (definition, (plan, version, event)) in lowered {
                self.plans.insert(definition.to_owned(), plan);
                self.versions.insert(definition.to_owned(), version);
                if let Some(event) = event {
                    self.event_definitions.insert(definition.to_owned(), event);
                } else {
                    self.event_definitions.remove(definition);
                }
                pacer.pace(py);
            }
            drop(borrowed);
            for document in documents {
                drop(document);
                pacer.pace(py);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(incarnation: &str, serial: u64, enabled: bool, members: &[(&str, &str)]) -> Vec<u8> {
        let memberships: Vec<serde_json::Value> = members
            .iter()
            .map(|(token, definition)| {
                serde_json::json!({
                    "token": token, "definitionId": definition, "retirementGeneration": 0,
                    "owner": {"kind": "baseline"},
                })
            })
            .collect();
        serde_json::to_vec(&serde_json::json!({
            "kind": "observation", "observationId": "x", "incarnation": incarnation,
            "stopSerial": serial, "baselineRevision": 1, "enabled": enabled,
            "memberships": memberships,
        }))
        .unwrap()
    }

    #[test]
    fn a_record_is_owed_until_selected_from_and_again_when_it_changes() {
        let mut core = Core::default();
        let a = record("i1", 0, true, &[("t", "d")]);
        let b = record("i1", 0, true, &[("t", "d")]);
        core.receive(&[("a", &a), ("b", &b)], &HashSet::new());
        assert_eq!(core.owed.ordered(), vec!["a", "b"]);
        core.owed.clear();
        core.selected.insert("a".into(), (0, Arc::from(&a[..])));
        core.selected.insert("b".into(), (1, Arc::from(&b[..])));
        core.receive(&[("a", &a), ("b", &b)], &HashSet::new());
        assert!(core.owed.ordered().is_empty());
        let changed = record("i1", 1, true, &[("t", "d")]);
        core.receive(&[("a", &a), ("b", &changed)], &HashSet::new());
        assert_eq!(core.owed.ordered(), vec!["b"]);
        core.owed.clear();
        core.receive(&[("b", &changed)], &HashSet::new());
        // `a` is gone; `b` was never selected from its new record, so it is owed again.
        assert_eq!(core.owed.ordered(), vec!["b", "a"]);
    }

    #[test]
    fn a_definition_whose_record_changed_owes_every_observation_that_uses_it() {
        let mut core = Core::default();
        let a = record("i1", 0, true, &[("t", "d")]);
        let b = record("i1", 0, true, &[("t", "other")]);
        let c = record("i1", 0, true, &[("t", "e"), ("u", "d")]);
        for (order, (identifier, raw)) in [("a", &a), ("b", &b), ("c", &c)].into_iter().enumerate()
        {
            core.selected
                .insert(identifier.into(), (order as u64, Arc::from(&raw[..])));
        }
        let changed: HashSet<String> = ["d".to_owned()].into_iter().collect();
        core.receive(&[("a", &a), ("b", &b), ("c", &c)], &changed);
        assert_eq!(core.owed.ordered(), vec!["a", "c"]);
    }

    #[test]
    fn encodings_are_read_from_their_record_by_output() {
        let artifact = r#""artifact":{"outputs":[{"action_path":"/emit/event","output_id":"oe"},{"action_path":"/emit/metrics/0","output_id":"om"}]}"#;
        let with = format!(
            r#"{{"kind":"definition",{artifact},"encodings":[{{"output":"oe","id":"abc","definition":{{"b":1,"a":"x"}}}},{{"output":"om","id":"m1","definition":{{"v":0.00021659939713061338}}}},{{"output":"gone","id":"x","definition":{{}}}}]}}"#
        );
        let items = encoding_blocks(with.as_bytes()).unwrap();
        assert_eq!(items.len(), 2, "an item naming no output is left out");
        assert_eq!(
            (items[1].path.as_str(), items[1].id.as_str()),
            ("/emit/metrics/0", "m1")
        );
        // Passed on as written: a long float keeps every digit.
        assert_eq!(items[1].definition, r#"{"v":0.00021659939713061338}"#);
        let encodings = record_encodings(with.as_bytes()).unwrap();
        let encoding = encodings.event.unwrap();
        let definition =
            std::str::from_utf8(&with.as_bytes()[encoding.definition.clone()]).unwrap();
        assert_eq!(encoding.id, "abc");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(definition).unwrap(),
            serde_json::json!({"a": "x", "b": 1})
        );
        let offer: serde_json::Value =
            serde_json::from_slice(&encoding_offer(&encoding, with.as_bytes(), "def").unwrap())
                .unwrap();
        assert_eq!(offer["definition_id"], "def");
        assert_eq!(offer["id"], "abc");
        assert!(offer["definition"].is_string());
        assert_eq!(encodings.signature, "/emit/event=abc,/emit/metrics/0=m1");
        // No list, or items that aren't an output, an ID and a definition object: nothing.
        for document in [
            r#"{"kind":"definition","artifact":{}}"#.to_owned(),
            format!(r#"{{{artifact},"encodings":[{{"output":"oe","id":1,"definition":{{}}}}]}}"#),
            format!(
                r#"{{{artifact},"encodings":[{{"output":"oe","id":"a","definition":"text"}}]}}"#
            ),
            format!(r#"{{{artifact},"encodings":"abc"}}"#),
            r#"{"encodings": not json"#.to_owned(),
        ] {
            assert!(record_encodings(document.as_bytes()).is_none());
        }
    }

    #[test]
    fn fences_stop_the_incarnation_seen_and_a_disabled_record() {
        let mut core = Core::default();
        let replaced = Record::read(&record("i2", 3, false, &[])).unwrap();
        assert_eq!(
            core.fences("x", &replaced),
            vec![("x".into(), "i2".into(), 3)]
        );
        core.seen.insert("x".into(), ("i1".into(), 5, true));
        assert_eq!(
            core.fences("x", &replaced),
            vec![("x".into(), "i1".into(), 5), ("x".into(), "i2".into(), 3)]
        );
        let same = Record::read(&record("i1", 5, true, &[])).unwrap();
        assert!(core.fences("x", &same).is_empty());
    }

    #[test]
    fn an_oversized_envelope_only_refuses_the_discovery_read() {
        let definition = br#"{"target":{"module":"app","symbol":"run"},"at":{"event":"enter"},"emit":{"event":{"name":"run"}}}"#;
        let artifact = sil_core::compile_definition(
            &sil_core::parse(definition).unwrap(),
            sil_core::Runtime::Python,
        )
        .unwrap()
        .new_artifact()
        .unwrap()
        .to_value()
        .to_json();
        let mut record = format!(r#"{{"kind":"definition","artifact":{artifact}}}"#).into_bytes();
        assert!(matches!(
            lower(&record, &|_| false),
            (Plan::Lowered(_), Ok(_), Some(_))
        ));
        record.resize(sil_core::MAX_PARSE_BYTES + 1, b' ');
        assert!(matches!(
            lower(&record, &|_| false),
            (Plan::Lowered(_), Err(_), None)
        ));
    }

    #[test]
    fn a_refused_definition_still_names_its_target_when_it_can() {
        let document = br#"{"kind":"definition","artifact":{"definition":{"target":{"module":"m","symbol":"f"},"at":{"event":"return"}}}}"#;
        let (plan, version, eventable) = lower(document, &|_| false);
        assert!(matches!(plan, Plan::Refused(_)));
        assert!(eventable.is_none(), "no outputs");
        let version = version.unwrap();
        assert_eq!(
            (version.needs.module.as_str(), version.needs.symbol.as_str()),
            ("m", "f")
        );
        assert!(matches!(
            lower(b"{}", &|_| false),
            (Plan::Refused(_), Err(_), None)
        ));
    }

    /// A Python process refuses a definition written for another runtime, both as a plan and in
    /// selection, with the reason health reports as `incompatible`.
    #[test]
    fn a_definition_for_another_runtime_is_refused_as_unsupported() {
        let definition = br#"{"target":{"module":"@acme/agent/src/run.ts","symbol":"run"},"at":{"event":"enter"},"emit":{"event":{"name":"run"}}}"#;
        let artifact = sil_core::compile_definition(
            &sil_core::parse(definition).unwrap(),
            sil_core::Runtime::Node,
        )
        .unwrap()
        .new_artifact()
        .unwrap()
        .to_value()
        .to_json();
        let record = format!(r#"{{"kind":"definition","artifact":{artifact}}}"#).into_bytes();
        let (plan, version, _) = lower(&record, &|_| false);
        assert!(matches!(plan, Plan::Refused("unsupported_capability")));
        let version = version.unwrap();
        assert_eq!(version.runtime.as_deref(), Some("node"));
        let mut looked = Vec::new();
        let report = selection::select(
            true,
            &[Ok(version)],
            |module, symbol| {
                looked.push((module.to_owned(), symbol.to_owned()));
                selection::Facts::without(selection::State::Pending, None)
            },
            &mut selection::NoProver,
            &mut Vec::new(),
        );
        assert!(looked.is_empty(), "a Node target is never looked up");
        assert_eq!(report.outcome, "unavailable");
        assert_eq!(report.code, Some("unsupported_capability"));
    }
}
