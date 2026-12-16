//! Node's capture core: configuration, binding to guarded sites, captures at a site's enter and
//! exit, and the batches the runtime drains. Generic over the [`Host`], so the WebAssembly exports
//! (`wasm.rs`) and this crate's tests drive the same code.
//!
//! Only the main thread runs it, so the event loop serializes every call: a capture never meets
//! another capture or a drain halfway. The ring's one-writer proof is [`MainThread`], which only
//! the exports and the tests make.
#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value as Json;
use struct_capture_core::{
    CleanupObligation, FieldValue, InvocationId, InvocationTable, TerminalOutcome, TrackingLimits,
    TriggerInputs, ValueIssue,
};
use struct_observation_codec::format2::{
    refusals_len, Liveness, RefusalCounter, Refusals, Trailer, MAX_REFUSAL_BYTES,
};
use struct_observation_core::boundary_plan::{
    evaluate_trigger, ActionDecision, BoundaryPlan, Event, Trigger, TriggerOutcome,
};
use struct_observation_core::config_package::{
    self, Bytes, Declared, Entry, Limits, OverlayEntry, Staging,
};
use struct_observation_core::event_compact::{
    encode_batch, BatchRecord, CompactPlan, CompactRecord, CompactResource, Encoded,
    EncodingAllowance, RecordView,
};
use struct_observation_core::event_id::os_random;
use struct_observation_core::event_layout::{
    content_digest, encoding_blocks, event_layouts, fnmatch, is_event_path, EventPolicy,
    OfferedEncoding, TargetCode,
};
use struct_observation_core::event_ring::{OneWriter, Refusal, Ring, RingReader};
use struct_observation_core::metrics::binding::{
    prepare_artifact as prepare_metrics, Captured, MetricOutputs, NoCounters, PreparedMetric,
};
use struct_observation_core::metrics::encode::encode as encode_points;
use struct_observation_core::metrics::fold::{Folder, Point};
use struct_observation_core::metrics::owner::Metrics;
use struct_observation_core::plan_lowering::lower_record_with_redaction;
use struct_observation_core::selection::{
    self, Facts, Names, Offered, Proof, Prover, Report, State, Unreadable,
};
use struct_observation_core::span_record::SpanView;
use struct_observation_core::spans::capture::{
    bounded, contribution, new_span_id, new_trace_id, operand_value, ran, read_context, read_links,
    remote_bits, unix_now, HAS_IS_REMOTE, IS_REMOTE,
};
use struct_observation_core::spans::plan::{
    prepare_artifact as prepare_spans, OutputKind, Parent, SpanOutput, StatusCode as PlanStatus,
    Target,
};
use struct_observation_core::spans::table::{
    Contribution, EndedSpan, SpanRef, SpanStart, SpanTable, StatusCode as TableStatus, ENDED,
    EXPIRED,
};
use struct_observation_core::strict_json::Text;

use crate::access::NodeAccess;
use crate::host::{Handle, Host, UNDEFINED};
pub use crate::MainThread;

/// The runtime every artifact this core binds must be for.
pub const RUNTIME: &str = "node";

/// How a capture ended, as the guard reports it (`exit`'s `kind`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Return,
    Throw,
}

/// The configuration a runtime gives once, before any package.
#[derive(Deserialize)]
pub struct Options {
    /// The process resource every batch carries, as attribute pairs.
    #[serde(default)]
    pub resource: Vec<(String, Json)>,
    #[serde(default)]
    pub schema_url: String,
    /// Attribute keys to redact, as lowercase `fnmatch` patterns.
    #[serde(default)]
    pub redact: Vec<String>,
    /// The most records one drained batch holds.
    #[serde(default = "default_batch_records")]
    pub batch_records: usize,
}

fn default_batch_records() -> usize {
    1_000
}

/// One guarded function, as the transform listed it (Seam A's `SITES`).
#[derive(Clone, Debug, Deserialize)]
pub struct Site {
    pub symbol: String,
    #[serde(default)]
    pub line: Option<i32>,
    /// Parameter names in order; `null` for a destructured or rest parameter.
    #[serde(default)]
    pub params: Vec<Option<String>>,
    /// `function`, `arrow` or `method`. Only an arrow function has no `this`.
    #[serde(default)]
    pub kind: String,
}

/// A symbol the transform left unguarded, and why.
#[derive(Clone, Debug, Deserialize)]
pub struct Unguarded {
    pub symbol: String,
    pub reason: String,
}

/// A transformed module's registration.
#[derive(Clone, Debug, Deserialize)]
pub struct ModuleSites {
    /// The runtime file path, for `code.file.path`.
    #[serde(default)]
    pub file: Option<String>,
    pub sites: Vec<Site>,
    #[serde(default)]
    pub unguarded: Vec<Unguarded>,
}

struct Module {
    id: String,
    sites: ModuleSites,
}

/// A definition record, lowered once.
struct Definition {
    record: Arc<[u8]>,
    artifact: Option<Json>,
    plan: Result<Arc<BoundaryPlan>, &'static str>,
    version: Offered,
}

/// A baseline membership: the definitions an Observation offers, in priority order.
struct Observation {
    id: String,
    enabled: bool,
    revision: u64,
    offers: Vec<String>,
    /// The Observation incarnation and stop serial the record carried, and the package's scope
    /// incarnation: with the definition, what a binding's stop fence compares.
    incarnation: String,
    stop_serial: u64,
    scope: String,
}

/// A plan's identity across rebinds: Observation, definition, output path and site, and the
/// encoding it was prepared from. A package that keeps the definition but changes its encoding
/// (another ID, or other contents under the same ID) prepares and checks a new plan; the old one
/// keeps its slot for records already queued.
#[derive(Clone, PartialEq, Eq, Hash)]
struct PlanKey {
    observation: String,
    definition: String,
    path: String,
    site: SiteAt,
    encoding_id: String,
    /// The SHA-256 of the encoding document, not a copy of it: the key is kept by every binding
    /// and every call open on one.
    encoding: [u8; 32],
}

/// The compact plans the ring's records name, by slot, and the slot each binding's output already
/// has, so binding again (every module registration and configuration) prepares nothing twice.
///
/// A plan whose binding is gone is retired at the ring's write position: every record naming it
/// lies below that. Once the reader has passed it, the slot is freed for reuse. The encoding
/// allowance returns when the last plan reference drops; an open call can delay that release.
/// Bind and unbind cycles level off.
#[derive(Default)]
struct PlanTable {
    slots: Vec<Option<Arc<CompactPlan>>>,
    free: Vec<u32>,
    by_key: HashMap<PlanKey, u32>,
    /// Each span plan's prepared output, by slot: every binding of an unchanged output shares
    /// one, so a snapshot an open call keeps doesn't copy its encoding and literals.
    outputs: HashMap<u32, Arc<SpanOutput>>,
    /// Slots whose binding is gone, waiting for the reader to pass their last record.
    retired: Vec<u32>,
}

impl PlanTable {
    fn get(&self, slot: u32) -> Option<&Arc<CompactPlan>> {
        self.slots.get(usize::try_from(slot).ok()?)?.as_ref()
    }

    fn get_or_admit(
        &mut self,
        key: PlanKey,
        allowance: &Arc<EncodingAllowance>,
        prepare: impl FnOnce() -> Option<(CompactPlan, usize)>,
    ) -> Option<(Arc<CompactPlan>, u32)> {
        if let Some(slot) = self.by_key.get(&key) {
            return Some((Arc::clone(self.get(*slot)?), *slot));
        }
        let (prepared, bytes) = prepare()?;
        let admitted = allowance.admit(prepared, bytes)?;
        let slot = match self.free.pop() {
            Some(slot) => {
                *self.slots.get_mut(usize::try_from(slot).ok()?)? = Some(Arc::clone(&admitted));
                slot
            }
            None => {
                let slot = u32::try_from(self.slots.len()).ok()?;
                self.slots.push(Some(Arc::clone(&admitted)));
                slot
            }
        };
        self.by_key.insert(key, slot);
        Some((admitted, slot))
    }

    /// The shared span output for `slot`: the one already prepared for it, or `fresh`.
    fn span_output(&mut self, slot: u32, fresh: SpanOutput) -> Arc<SpanOutput> {
        Arc::clone(self.outputs.entry(slot).or_insert_with(|| Arc::new(fresh)))
    }

    /// Retires every plan whose key isn't in `live` (all of them with `None`), at the ring's
    /// write position `written`.
    fn retire_unbound(&mut self, live: Option<&HashSet<PlanKey>>, written: u64) {
        let gone: Vec<PlanKey> = self
            .by_key
            .keys()
            .filter(|key| live.is_none_or(|live| !live.contains(*key)))
            .cloned()
            .collect();
        for key in gone {
            let Some(slot) = self.by_key.remove(&key) else {
                continue;
            };
            if let Some(plan) = self.get(slot) {
                plan.retire_at(written);
            }
            self.retired.push(slot);
        }
    }

    /// Frees every retired plan the reader at `read` has passed.
    fn collect(&mut self, read: u64) {
        let mut kept = Vec::with_capacity(self.retired.len());
        for slot in std::mem::take(&mut self.retired) {
            let passed = self.get(slot).is_none_or(|plan| plan.retired_by(read));
            match (passed, usize::try_from(slot).ok()) {
                (true, Some(index)) => {
                    if let Some(entry) = self.slots.get_mut(index) {
                        *entry = None;
                    }
                    self.outputs.remove(&slot);
                    self.free.push(slot);
                }
                _ => kept.push(slot),
            }
        }
        self.retired = kept;
    }

    /// Plans alive: bound, or retired with records still queued.
    fn live(&self) -> usize {
        self.slots.iter().flatten().count()
    }
}

/// Where a plan's local read gets its value at a call.
#[derive(Clone, Copy)]
enum Local {
    This,
    Param(usize),
    /// Never bound at this site.
    Absent,
}

/// One Observation bound at one site.
struct Bound {
    definition: Arc<str>,
    revision: u64,
    plan: Arc<BoundaryPlan>,
    locals: Vec<Local>,
    /// Each event output's action path, compact plan and ring slot.
    events: Vec<(String, Arc<CompactPlan>, u32)>,
    /// Each span output (the pair's `span`, every `span_update`), with its compact plan and slot.
    spans: Vec<(Arc<SpanOutput>, Arc<CompactPlan>, u32)>,
    /// The key its metric outputs are registered under, when it has any.
    metrics: Option<MetricKey>,
    /// The plan table's keys of those plans, so a rebind knows which are still bound.
    keys: Vec<PlanKey>,
    /// What this binding is. A rebind that keeps an identical binding keeps it live.
    identity: BindingIdentity,
    /// Cleared when a rebind no longer binds this identity (the Observation was disabled, stopped,
    /// reset or moved to another definition): a call that entered before then makes no more
    /// reads or captures through it.
    live: Arc<AtomicBool>,
}

/// A binding's identity, for its stop fence: a call's binding stays in place while a binding with
/// all of these is still bound.
#[derive(PartialEq, Eq, Hash)]
struct BindingIdentity {
    observation: String,
    definition: String,
    revision: u64,
    incarnation: String,
    stop_serial: u64,
    scope: String,
    site: SiteAt,
    /// Every output's plan key, with its encoding: a package that changes an output's encoding
    /// fences calls open on the old one, whose plans are retired.
    keys: Vec<PlanKey>,
    /// Each metric output's encoding ID: a changed metric encoding fences open calls too.
    metric_encodings: Vec<[u8; 32]>,
}

/// A binding's key in the metric outputs: (0, Observation, definition and site).
type MetricKey = (u64, String, String);

/// A pair's open Observation span: where it is in the table, and the plans its contributions
/// name, so its record is written only while they are all still bound.
struct OpenSpan {
    span: SpanRef,
    /// Every span plan of the binding (its creator and its updates): the span is written only
    /// while none is retired, so no record names a freed or reused slot.
    plans: Vec<Arc<CompactPlan>>,
    /// The binding's stop fence: rebind releases a fenced span immediately without writing;
    /// later exits and ticks cannot write it.
    live: Arc<AtomicBool>,
}

/// A site: its module index and its index among the module's sites.
type SiteAt = (usize, usize);

/// What `on_enter` keeps until the matching `on_exit`: the bindings it entered with, its values,
/// and each paired binding's invocation when its start passed.
struct Frame {
    bound: Arc<Vec<Bound>>,
    this: Handle,
    args: Vec<Handle>,
    invocations: Vec<Option<InvocationId>>,
    /// Each binding's open span, when its pair created one.
    spans: Vec<Option<OpenSpan>>,
}

/// A record taken from the ring for a batch: the position after it, the plans it names (one for
/// an event, one per contribution for a span) and its bytes.
type Gathered<'a> = (u64, Vec<Arc<CompactPlan>>, &'a [u8]);

/// What the records at the ring's read position make.
enum Next {
    Empty,
    /// A batch, and the ring position after its last record.
    Batch(Vec<u8>, u64),
    /// A batch over the caller's buffer, by its size; nothing leaves the ring.
    TooLarge(usize),
    /// The first record can never be encoded: the position after it.
    Unencodable(u64),
}

/// The records of the last package this core accepted, for checking the next one against.
#[derive(Default)]
struct Held {
    incarnation: Option<String>,
    definitions: HashMap<Text, Box<[u8]>>,
    observations: HashMap<Text, Box<[u8]>>,
    overlay_generations: HashMap<Text, i64>,
}

/// A staged table's records by ID, as plain bytes.
fn records(
    table: &struct_observation_core::ordered::OrderedMap<Text, Entry<Bytes, ()>>,
) -> HashMap<Text, Box<[u8]>> {
    table
        .keys()
        .filter_map(|id| {
            let entry = table.get(id)?;
            Some((id.clone(), Box::from(entry.value.as_slice())))
        })
        .collect()
}

/// One selection outcome, for health.
pub struct Selected {
    pub observation: String,
    pub report: Report,
    /// Why the selected definition didn't bind, when it didn't.
    pub unbound: Option<&'static str>,
}

/// The core. One per process; the exports keep it.
pub struct Core {
    options: Option<Options>,
    resource: Option<CompactResource>,
    definitions: HashMap<String, Definition>,
    observations: Vec<Observation>,
    held: Held,
    modules: Vec<Module>,
    /// Per bound site, in `plan_ref - 1` order: its module and site index, and what binds there.
    /// A call keeps the snapshot it entered with until its exit, whatever binds meanwhile.
    sites: Vec<(SiteAt, Arc<Vec<Bound>>)>,
    /// Paired invocations between their start and end: the capture core's table bounds them to
    /// 1,000 entries and 4 MiB. Reservation precedes reads; saved-byte admission follows them.
    invocations: InvocationTable<()>,
    /// The compact plans the ring's records name, by slot.
    plans: PlanTable,
    /// Open Observation spans. Node never makes one current: a pair's span lives in its frame.
    span_table: SpanTable,
    /// Metric outputs: the instruments' tables, the bindings' registrations, the series memory
    /// across intervals, points folded and not yet sent, and a batch too large for the last
    /// buffer, kept for the next drain.
    metrics: Metrics,
    metric_outputs: MetricOutputs,
    metric_keys: HashSet<MetricKey>,
    /// Metric registrations refused for a name or a slot, by key, with their definition: retried
    /// on each tick.
    metric_retry: HashMap<MetricKey, Arc<str>>,
    /// Each metric instrument's diagnostics by encoding ID and reason: (epoch, count), cumulative
    /// within the epoch. At most `MAX_COUNTER_ENCODINGS` encodings are kept; the least recently
    /// counted goes first, and one that comes back starts a new epoch. Consumers deduplicate
    /// within each epoch; counters evicted before a batch carries them lose their detail (the
    /// reason totals keep it).
    metric_counts: BTreeMap<([u8; 32], &'static str), (u64, u64)>,
    /// When each counted encoding last grew, by a counter that rises with every addition.
    counter_touched: HashMap<[u8; 32], u64>,
    counter_clock: u64,
    next_epoch: u64,
    /// `MAX_COUNTER_ENCODINGS`, or a test's smaller bound.
    counter_cap: usize,
    /// Where the next trailer's counters start, advanced by the number a built batch carried:
    /// a stable set is covered in a few batches. A batch rebuilt after an undersized drain
    /// starts at the same place, so it carries the same counters.
    counter_cursor: usize,
    counter_carried: std::cell::Cell<usize>,
    folder: Folder,
    points: VecDeque<Point>,
    ready: Option<Vec<u8>>,
    allowance: Arc<EncodingAllowance>,
    ring: Option<Arc<Ring>>,
    /// The ring's one reader, which only `drain` uses.
    reader: Option<RingReader>,
    stream: [u8; 16],
    sequence: u64,
    frames: HashMap<u32, Frame>,
    next_token: u32,
    selections: Vec<Selected>,
    /// Totals for the batch trailer and for health, by the event queue's cause names.
    refused: BTreeMap<&'static str, u64>,
    admitted: u64,
    batches: u64,
    faults: u64,
}

/// The encoding room every plan shares, as the CPython event owner's.
const ENCODING_ALLOWANCE: usize = 8 << 20;
/// The largest batch a drain encodes before the codec's own bound, in records.
const MAX_BATCH_RECORDS: usize = 10_000;

/// Interior points need source proof, which Node doesn't have.
struct NoInteriorProof;

impl Prover for NoInteriorProof {
    fn prove(&mut self, _: &str, _: &str, _: (usize, u32), _: &str) -> Proof {
        Proof::Refused("unsupported_capability".to_owned())
    }
}

impl Drop for Core {
    /// Stops the ring's keeper thread on a native host (tests); a WebAssembly build has none.
    fn drop(&mut self) {
        if let Some(ring) = &self.ring {
            ring.stop();
        }
    }
}

impl Default for Core {
    fn default() -> Self {
        Self::new()
    }
}

impl Core {
    pub fn new() -> Self {
        Self {
            options: None,
            resource: None,
            definitions: HashMap::new(),
            observations: Vec::new(),
            held: Held::default(),
            modules: Vec::new(),
            sites: Vec::new(),
            reader: None,
            invocations: InvocationTable::new(TrackingLimits::default()),
            plans: PlanTable::default(),
            span_table: SpanTable::standard(1),
            metrics: Metrics::new(struct_observation_core::generation::current(), 0, 0),
            metric_outputs: MetricOutputs::default(),
            metric_keys: HashSet::new(),
            metric_retry: HashMap::new(),
            metric_counts: BTreeMap::new(),
            counter_touched: HashMap::new(),
            counter_clock: 0,
            next_epoch: 0,
            counter_cap: MAX_COUNTER_ENCODINGS,
            counter_cursor: 0,
            counter_carried: std::cell::Cell::new(0),
            folder: Folder::default(),
            points: VecDeque::new(),
            ready: None,
            allowance: EncodingAllowance::new(ENCODING_ALLOWANCE),
            ring: None,
            stream: [0; 16],
            sequence: 0,
            frames: HashMap::new(),
            next_token: 1,
            selections: Vec::new(),
            refused: BTreeMap::new(),
            admitted: 0,
            batches: 0,
            faults: 0,
        }
    }

    /// The runtime's options: resource, redaction. Starts the ring. Options are set once: a call
    /// after one succeeded fails with `already_configured`, so no call already open meets a
    /// changed redaction. A failed call can be repeated.
    pub fn configure<H: Host>(&mut self, host: &mut H, options: &[u8]) -> Result<(), &'static str> {
        if self.options.is_some() {
            return Err("already_configured");
        }
        let options: Options = serde_json::from_slice(options).map_err(|_| "invalid_options")?;
        let resource = CompactResource::prepare(&options.resource, &options.schema_url)
            .ok_or("invalid_resource")?;
        if self.ring.is_none() {
            self.stream = os_random().ok_or("no_random_source")?;
            let ring = Ring::start().ok_or("ring_unavailable")?;
            self.reader = Some(ring.reader().ok_or("ring_unavailable")?);
            self.ring = Some(ring);
            // The tables count collection intervals from now; their spare set is made here, as
            // the CPython keeper makes it, since Node has no keeper thread.
            self.metrics = Metrics::new(
                struct_observation_core::generation::current(),
                unix_now(),
                host.now_mono_ns(),
            );
            self.metrics.provision();
        }
        self.resource = Some(resource);
        let relower = !options.redact.is_empty() && !has_unsupported_redaction(&options.redact);
        let redact = options.redact.clone();
        self.options = Some(options);
        if relower {
            for definition in self.definitions.values_mut() {
                let redacted = |key: &str| span_key_redacted(&redact, key);
                definition.plan =
                    lower_record_with_redaction(&definition.record, &redacted).map(Arc::new);
            }
        }
        // Definitions loaded before the options bind now, with them.
        self.rebind();
        Ok(())
    }

    /// A full `struct-config/1` package: its descriptor (JSON) and its gzip'd payload. Verified and
    /// staged by the shared parser, exactly as the CPython SDK's; the new state replaces the old
    /// only when every record passed.
    pub fn load_config(&mut self, descriptor: &[u8], payload: &[u8]) -> Result<(), &'static str> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Descriptor {
            format: String,
            kind: String,
            compressed_bytes: i64,
            decoded_bytes: i64,
            payload_sha256: String,
            scope: Scope,
        }
        #[derive(Deserialize)]
        struct Scope {
            incarnation: String,
        }
        let descriptor: Descriptor =
            serde_json::from_slice(descriptor).map_err(|_| "invalid_descriptor")?;
        let incarnation = descriptor.scope.incarnation;
        if descriptor.format != "struct-config/1" {
            return Err("unsupported_format");
        }
        // A change package needs the state held before it; this first core takes full ones.
        if descriptor.kind != "full" {
            return Err("unsupported_capability");
        }
        let declared = Declared {
            compressed_bytes: descriptor.compressed_bytes,
            decoded_bytes: descriptor.decoded_bytes,
            sha256: descriptor.payload_sha256,
            changes: false,
        };
        // The Python SDK's `ConfigLimits` defaults.
        let limits = Limits {
            record_bytes: 1024 * 1024,
            observations: 10_000,
            offers: 4,
            overlays: 100_000,
            decoded_bytes: 1024 * 1024 * 1024,
        };
        // Checked against what this core holds, as the CPython SDK checks a full package: every held
        // definition (IDs are immutable within a scope), and, within the same incarnation, held
        // Observations (stop serials can't go back, membership tokens can't change) and overlay
        // generations. A new incarnation resets those.
        let mut staging: Staging = Staging::default();
        for (id, record) in &self.held.definitions {
            staging
                .known
                .definitions
                .insert(id.clone(), Bytes::Held(record.clone()));
        }
        if self.held.incarnation.as_deref() == Some(incarnation.as_str()) {
            for (id, record) in &self.held.observations {
                staging
                    .known
                    .observations
                    .insert(id.clone(), Bytes::Held(record.clone()));
            }
            staging.known.overlay_generations = self.held.overlay_generations.clone();
        }
        config_package::run(&mut staging, payload, &declared, &limits)
            .map_err(|rejection| rejection.code)?;
        let mut definitions = HashMap::new();
        let redact = self
            .options
            .as_ref()
            .map_or(&[][..], |options| options.redact.as_slice());
        for id in staging.definitions.keys() {
            let Some(entry) = staging.definitions.get(id) else {
                continue;
            };
            let id = String::from_utf8(id.to_vec()).map_err(|_| "invalid_record")?;
            definitions.insert(id, Definition::load(entry.value.as_slice(), redact));
        }
        let mut observations = Vec::new();
        for id in staging.observations.keys() {
            let Some(entry) = staging.observations.get(id) else {
                continue;
            };
            let mut parsed = Observation::parse(entry.value.as_slice())?;
            parsed.scope = incarnation.clone();
            observations.push(parsed);
        }
        self.held = Held {
            incarnation: Some(incarnation),
            definitions: records(&staging.definitions),
            observations: records(&staging.observations),
            overlay_generations: staging
                .overlays
                .keys()
                .filter_map(
                    |id| match staging.overlays.get(id).map(|entry| &entry.value) {
                        Some(OverlayEntry::New { generation, .. }) => {
                            Some((id.clone(), *generation))
                        }
                        _ => None,
                    },
                )
                .collect(),
        };
        self.definitions = definitions;
        self.observations = observations;
        self.rebind();
        Ok(())
    }

    /// One definition record (`{"kind": "definition", "artifact": ..., "encodings": [...]}`)
    /// offered alone by a baseline Observation, outside any package: for tests and tools.
    pub fn load_artifact(&mut self, observation: &str, record: &[u8]) -> Result<(), &'static str> {
        self.load_offers(observation, &[record])
    }

    /// Several definition records offered, in priority order, by one baseline Observation,
    /// outside any package: for tests and tools.
    pub fn load_offers(
        &mut self,
        observation: &str,
        records: &[&[u8]],
    ) -> Result<(), &'static str> {
        let redact = self
            .options
            .as_ref()
            .map_or(&[][..], |options| options.redact.as_slice());
        let mut offers = Vec::with_capacity(records.len());
        for record in records {
            let definition = Definition::load(record, redact);
            let id = match &definition.version {
                Ok(_) => serde_json::from_slice::<Json>(record)
                    .ok()
                    .and_then(|record| {
                        record
                            .get("artifact")?
                            .get("definition_id")?
                            .as_str()
                            .map(str::to_owned)
                    })
                    .ok_or("invalid_record")?,
                Err(Unreadable) => return Err("invalid_record"),
            };
            self.definitions.insert(id.clone(), definition);
            offers.push(id);
        }
        self.observations.retain(|known| known.id != observation);
        self.observations.push(Observation {
            id: observation.to_owned(),
            enabled: true,
            revision: 0,
            offers,
            incarnation: String::new(),
            stop_serial: 0,
            scope: String::new(),
        });
        self.rebind();
        Ok(())
    }

    /// Registers a transformed module's sites. Returns its index; binding happens now and after
    /// every configuration change.
    pub fn register_module(&mut self, id: &str, sites: &[u8]) -> Result<usize, &'static str> {
        // A module is registered once per process: its ID names one file, whose sites keep their
        // plan references for the life of the core.
        if self.modules.iter().any(|known| known.id == id) {
            return Err("duplicate_module");
        }
        let sites: ModuleSites = serde_json::from_slice(sites).map_err(|_| "invalid_sites")?;
        // A symbol names one guarded site: a module listing one twice is refused, rather than
        // leaving selection to guess.
        let mut symbols = HashSet::new();
        if !sites
            .sites
            .iter()
            .all(|site| symbols.insert(site.symbol.as_str()))
        {
            return Err("duplicate_symbol");
        }
        let index = self.modules.len();
        self.modules.push(Module {
            id: id.to_owned(),
            sites,
        });
        self.rebind();
        Ok(index)
    }

    /// The plan reference each of a module's sites holds now: 0 for a dormant site.
    pub fn plan_refs(&self, module: usize) -> Vec<u32> {
        let count = self.modules.get(module).map_or(0, |m| m.sites.sites.len());
        (0..count)
            .map(|site| {
                self.sites
                    .iter()
                    .position(|(at, bound)| *at == (module, site) && !bound.is_empty())
                    .and_then(|index| u32::try_from(index.saturating_add(1)).ok())
                    .unwrap_or(0)
            })
            .collect()
    }

    /// Selects every Observation again against the registered modules and binds what selects.
    fn rebind(&mut self) {
        // Plans already in the ring stay in `plans`: records naming them may still be queued.
        self.selections.clear();
        let (Some(resource), Some(options)) = (self.resource.as_ref(), self.options.as_ref())
        else {
            for (_, bound) in &mut self.sites {
                *bound = Arc::new(Vec::new());
            }
            return;
        };
        let policy = EventPolicy {
            patterns: options.redact.clone(),
            count_limit: 128,
            length_limit: 4096,
        };
        let modules = &self.modules;
        let lookup = |module: &str, symbol: &str| facts(modules, module, symbol);
        let mut binds: Vec<Binding> = Vec::new();
        for observation in &self.observations {
            let offered: Vec<Offered> = observation
                .offers
                .iter()
                .map(|id| match self.definitions.get(id) {
                    Some(definition) => definition.version.clone(),
                    None => Err(Unreadable),
                })
                .collect();
            let mut moved = Vec::new();
            // A definition Node can't bind yet is incompatible here, so a later offer is tried.
            let definitions = &self.definitions;
            let capable = |index: usize| {
                observation
                    .offers
                    .get(index)
                    .and_then(|id| definitions.get(id))
                    .map_or(Ok(()), Definition::supported)
            };
            let report = selection::select_for_runtime(
                Some(RUNTIME),
                observation.enabled,
                &offered,
                lookup,
                &capable,
                &mut NoInteriorProof,
                &mut moved,
            );
            let chosen = report
                .selected_index
                .and_then(|index| observation.offers.get(index))
                .and_then(|id| Some((id, self.definitions.get(id)?)));
            let mut unbound = None;
            if let Some((definition_id, definition)) = chosen {
                match bind(
                    observation,
                    definition_id,
                    definition,
                    modules,
                    resource,
                    &policy,
                    &self.allowance,
                    &mut self.plans,
                ) {
                    Ok(bound) => binds.push(bound),
                    Err(reason) => unbound = Some(reason),
                }
            }
            self.selections.push(Selected {
                observation: observation.id.clone(),
                report,
                unbound,
            });
        }
        // Metric outputs: each bound definition's registered (again: an unchanged registration keeps
        // its instruments and their tables), and each registration no longer bound released.
        self.metrics.provision();
        self.span_table.provision();
        // Registrations that disappear are released first, so a replacement can take their name
        // or their slot; then each bound definition's is registered (again: an unchanged one keeps
        // its instruments and their tables). One refused for a name or a slot is retried on later
        // ticks, once collection frees the slots it waits for.
        let metric_keys: HashSet<MetricKey> = binds
            .iter()
            .filter_map(|(_, bound, _)| bound.metrics.clone())
            .collect();
        for gone in self.metric_keys.difference(&metric_keys) {
            self.metric_outputs
                .unregister_owned(&mut self.metrics, &NoCounters, gone);
        }
        self.metric_retry.retain(|key, _| metric_keys.contains(key));
        for (_, bound, prepared) in &mut binds {
            let Some(key) = bound.metrics.clone() else {
                continue;
            };
            self.register_metrics(key, &bound.definition, std::mem::take(prepared));
        }
        self.metric_keys = metric_keys;
        let live: HashSet<PlanKey> = binds
            .iter()
            .flat_map(|(_, bound, _)| bound.keys.iter().cloned())
            .collect();
        let (read, written) = self
            .ring
            .as_ref()
            .map_or((0, 0), |ring| (ring.published().0, ring.written()));
        self.plans.retire_unbound(Some(&live), written);
        self.plans.collect(read);
        // A binding the new state doesn't have (by identity) is fenced: a call that entered through
        // it makes no more reads or captures. One the new state keeps stays live, with its flag.
        let kept: HashMap<&BindingIdentity, &Arc<AtomicBool>> = self
            .sites
            .iter()
            .flat_map(|(_, bound)| bound.iter())
            .map(|bound| (&bound.identity, &bound.live))
            .collect();
        for (_, bound, _) in &mut binds {
            if let Some(live) = kept.get(&bound.identity) {
                bound.live = Arc::clone(live);
            }
        }
        let wanted: HashSet<&BindingIdentity> =
            binds.iter().map(|(_, bound, _)| &bound.identity).collect();
        for bound in self.sites.iter().flat_map(|(_, bound)| bound.iter()) {
            if !wanted.contains(&bound.identity) {
                bound.live.store(false, Ordering::Relaxed);
            }
        }
        // A fenced binding's open invocations and spans are released now, not at their calls'
        // exits: a call that never returns (a hung async one) can't hold admission or span
        // storage. The frame and its handles stay until the exit, which then finds nothing.
        for frame in self.frames.values_mut() {
            for (index, binding) in frame.bound.iter().enumerate() {
                if binding.live.load(Ordering::Relaxed) {
                    continue;
                }
                if let Some(id) = frame.invocations.get_mut(index).and_then(Option::take) {
                    self.invocations.abandon(id);
                }
                if let Some(open) = frame.spans.get_mut(index).and_then(Option::take) {
                    if let Some(ended) = self.span_table.end(open.span, 0, ENDED) {
                        self.span_table.recycle(ended);
                    }
                }
            }
        }
        let mut lists: Vec<(SiteAt, Vec<Bound>)> = Vec::new();
        for (at, bound, _) in binds {
            match lists.iter_mut().find(|(known, _)| *known == at) {
                Some((_, list)) => list.push(bound),
                None => lists.push((at, vec![bound])),
            }
        }
        // The sites table only grows: every known site gets its new list (empty when nothing
        // binds there now), and a site bound for the first time is appended. No entry moves, so a
        // plan reference the runtime cached always names the same site.
        for (at, bound) in &mut self.sites {
            let index = lists.iter().position(|(known, _)| known == at);
            *bound = Arc::new(index.map_or_else(Vec::new, |index| lists.swap_remove(index).1));
        }
        for (at, list) in lists {
            self.sites.push((at, Arc::new(list)));
        }
    }

    /// A guarded call starts: runs every bound `enter` trigger (a point definition's, or a paired
    /// definition's start, which reserves its invocation first and saves its start values), and
    /// returns the token its exit passes back, or 0 when nothing waits for the exit.
    pub fn on_enter<H: Host, W: OneWriter>(
        &mut self,
        host: &mut H,
        writer: W,
        plan_ref: u32,
        this: Handle,
        args: &[Handle],
    ) -> u32 {
        let Some(bound) = usize::try_from(plan_ref)
            .ok()
            .and_then(|r| r.checked_sub(1))
            .and_then(|site| self.sites.get(site))
            .map(|(_, bound)| Arc::clone(bound))
        else {
            return 0;
        };
        let mut invocations: Vec<Option<InvocationId>> = vec![None; bound.len()];
        let mut spans: Vec<Option<OpenSpan>> = (0..bound.len()).map(|_| None).collect();
        let mut refusals = Vec::new();
        let mut faults = 0u64;
        for (index, binding) in bound.iter().enumerate() {
            let Some(trigger) = binding.trigger(Event::Enter) else {
                continue;
            };
            if binding.plan.start.is_none() {
                let outcome = evaluate(
                    host,
                    binding,
                    trigger,
                    (this, args),
                    None,
                    TriggerInputs::default(),
                );
                faults = faults.saturating_add(u64::from(outcome.faults));
                // A point definition's outputs go out at once, its records before the next
                // binding runs. No Observation span is open at a point, so its running span
                // updates are refused (`no_open_span`).
                for (record, slot) in event_records(host, binding, &outcome, &mut refusals) {
                    self.offer(host, writer, record, slot);
                }
                self.add_metrics(writer, binding, &outcome, &mut refusals);
                update_spans(&mut self.span_table, binding, &outcome, None, &mut refusals);
                continue;
            }
            // A pair reserves its slot before any read: a full table refuses here.
            let Ok(reservation) = self.invocations.reserve(()) else {
                refusals.push("invocation_limit");
                continue;
            };
            let mut outcome = evaluate(
                host,
                binding,
                trigger,
                (this, args),
                None,
                TriggerInputs::default(),
            );
            faults = faults.saturating_add(u64::from(outcome.faults));
            // The start's gate decides the whole pair, and its start outputs go out only once its
            // invocation is committed, as CPython's lifecycle orders them: a refused commit leaves
            // no start event, metric or span without the end that would follow it.
            let Some(saved) = outcome.saved.take() else {
                continue;
            };
            let started = host.now_mono_ns();
            let Ok(id) = reservation.commit(saved, 0, started, CleanupObligation::None) else {
                refusals.push("invocation_limit");
                continue;
            };
            if let Some(slot) = invocations.get_mut(index) {
                *slot = Some(id);
            }
            // Offered before the next binding runs: a call holds one binding's records at a time.
            for (record, slot) in event_records(host, binding, &outcome, &mut refusals) {
                self.offer(host, writer, record, slot);
            }
            self.add_metrics(writer, binding, &outcome, &mut refusals);
            match start_span(
                &mut self.span_table,
                host,
                binding,
                &outcome,
                started,
                &mut refusals,
            ) {
                Ok(open) => {
                    update_spans(
                        &mut self.span_table,
                        binding,
                        &outcome,
                        open.as_ref(),
                        &mut refusals,
                    );
                    if let Some(slot) = spans.get_mut(index) {
                        *slot = open;
                    }
                }
                Err(cause) => {
                    // No span opened: the start's running updates are refused as with no open
                    // span, as CPython dispatches them after the creator.
                    refusals.push(cause);
                    update_spans(&mut self.span_table, binding, &outcome, None, &mut refusals);
                }
            }
        }
        self.faults = self.faults.saturating_add(faults);
        for cause in refusals {
            self.refuse(cause);
        }
        let waits = bound.iter().zip(&invocations).any(|(binding, invocation)| {
            invocation.is_some()
                || (binding.plan.start.is_none() && binding.trigger(Event::Return).is_some())
                || (binding.plan.start.is_none() && binding.trigger(Event::Unwind).is_some())
        });
        if !waits {
            return 0;
        }
        // A nonzero token no open call holds: the counter wraps, and a token still open is skipped.
        let Some(token) = self.free_token() else {
            // Nothing will exit this call: what its starts committed is released unwritten.
            self.refuse("frame_limit");
            for id in invocations.iter().flatten() {
                self.invocations.abandon(*id);
            }
            let now = host.now_mono_ns();
            for open in spans.into_iter().flatten() {
                self.span_table.end(open.span, now, ENDED);
            }
            return 0;
        };
        self.frames.insert(
            token,
            Frame {
                bound,
                this,
                args: args.to_vec(),
                invocations,
                spans,
            },
        );
        token
    }

    /// The next nonzero token no open call holds, or `None` when every one is taken.
    fn free_token(&mut self) -> Option<u32> {
        for _ in 0..=self.frames.len() {
            let token = self.next_token;
            self.next_token = self.next_token.checked_add(1).unwrap_or(1).max(1);
            if !self.frames.contains_key(&token) {
                return Some(token);
            }
        }
        None
    }

    /// Tests only: the paired invocation table's limits, for an empty table.
    #[doc(hidden)]
    pub fn set_invocation_limits(&mut self, limits: TrackingLimits) {
        self.invocations = InvocationTable::new(limits);
    }

    /// Tests only: where the token counter is.
    #[doc(hidden)]
    pub fn set_next_token(&mut self, token: u32) {
        self.next_token = token.max(1);
    }

    /// The guarded call ended: runs every bound `return` or `unwind` trigger for its value. A
    /// pair's end runs only when its invocation completes, with its saved start values and its
    /// elapsed time.
    pub fn on_exit<H: Host, W: OneWriter>(
        &mut self,
        host: &mut H,
        writer: W,
        token: u32,
        exit: Exit,
        value: Handle,
    ) {
        let Some(mut frame) = self.frames.remove(&token) else {
            return;
        };
        let event = match exit {
            Exit::Return => Event::Return,
            Exit::Throw => Event::Unwind,
        };
        let mut refusals = Vec::new();
        let mut faults = 0u64;
        let mut ended = Vec::new();
        let mut stopped = Vec::new();
        for (index, (binding, invocation)) in frame.bound.iter().zip(&frame.invocations).enumerate()
        {
            let open = frame.spans.get_mut(index).and_then(Option::take);
            // A rebind stopped this binding after the call entered (its Observation was disabled,
            // stopped, reset or moved to another definition or revision): nothing more is read or
            // written for it, so a stop that won before the exit causes no reads. A pair's
            // invocation and open span are released unwritten.
            if !binding.live.load(Ordering::Relaxed) {
                refusals.push("binding_stopped");
                if let Some(id) = invocation {
                    self.invocations.abandon(*id);
                }
                stopped.extend(open);
                continue;
            }
            let completed = match (binding.plan.start.is_some(), invocation) {
                (false, _) => None,
                (true, Some(id)) => match self.invocations.complete(*id) {
                    TerminalOutcome::Completed(completed) => Some(completed),
                    TerminalOutcome::StoppedFirst(()) | TerminalOutcome::Stale => continue,
                },
                (true, None) => continue,
            };
            let Some(trigger) = binding.trigger(event) else {
                continue;
            };
            let now = host.now_mono_ns();
            let inputs = TriggerInputs {
                start: completed.as_ref().map(|completed| &completed.slots),
                elapsed_ns: completed
                    .as_ref()
                    .map(|completed| now.saturating_sub(completed.started_ns)),
            };
            let outcome = evaluate(
                host,
                binding,
                trigger,
                (frame.this, &frame.args),
                Some(value),
                inputs,
            );
            faults = faults.saturating_add(u64::from(outcome.faults));
            // Offered before the next binding runs: a call holds one binding's records at a time.
            for (record, slot) in event_records(host, binding, &outcome, &mut refusals) {
                self.offer(host, writer, record, slot);
            }
            self.add_metrics(writer, binding, &outcome, &mut refusals);
            update_spans(
                &mut self.span_table,
                binding,
                &outcome,
                open.as_ref(),
                &mut refusals,
            );
            if let Some(open) = open {
                ended.push((open, ENDED));
            }
        }
        self.faults = self.faults.saturating_add(faults);
        for cause in refusals {
            self.refuse(cause);
        }
        let now = host.now_mono_ns();
        for open in stopped {
            if let Some(ended) = self.span_table.end(open.span, now, ENDED) {
                self.span_table.recycle(ended);
            }
        }
        for (open, completion) in ended {
            self.end_span(host, writer, &open, now, completion);
        }
    }

    /// Registers one binding's metric outputs, keeping it for a retry when a name or a slot was
    /// refused. This core owns its metric tables and outputs outright: `&mut` on both is the proof.
    fn register_metrics(
        &mut self,
        key: MetricKey,
        definition: &Arc<str>,
        prepared: Vec<PreparedMetric>,
    ) {
        let registered = self.metric_outputs.register_owned(
            &mut self.metrics,
            &NoCounters,
            key.clone(),
            prepared,
        );
        if registered.conflicts > 0 || registered.unprovisioned > 0 {
            self.refused
                .entry("metric_unregistered")
                .and_modify(|count| *count = count.saturating_add(1))
                .or_insert(1);
            self.metric_retry.insert(key, Arc::clone(definition));
        } else {
            self.metric_retry.remove(&key);
        }
    }

    /// Registers again every binding whose metric outputs were refused, from its definition.
    fn retry_metrics(&mut self) {
        let waiting: Vec<(MetricKey, Arc<str>)> = self
            .metric_retry
            .iter()
            .map(|(key, definition)| (key.clone(), Arc::clone(definition)))
            .collect();
        for (key, definition_id) in waiting {
            let Some(definition) = self.definitions.get(definition_id.as_ref()) else {
                self.metric_retry.remove(&key);
                continue;
            };
            let (Some(artifact), Some(encodings)) = (
                definition.artifact.as_ref(),
                encoding_blocks(&definition.record),
            ) else {
                self.metric_retry.remove(&key);
                continue;
            };
            let redact = self
                .options
                .as_ref()
                .map_or(&[][..], |options| options.redact.as_slice());
            if has_unsupported_redaction(redact) {
                self.metric_retry.remove(&key);
                continue;
            }
            let redacted = |key: &str| span_key_redacted(redact, key);
            let prepared = prepare_metrics(artifact, &encodings, &redacted);
            self.register_metrics(key, &definition_id, prepared);
        }
    }

    /// Adds a trigger's running metric outputs to the tables.
    fn add_metrics<W: OneWriter>(
        &self,
        writer: W,
        binding: &Bound,
        outcome: &TriggerOutcome,
        refusals: &mut Vec<&'static str>,
    ) {
        let Some((generation, observation, membership)) = &binding.metrics else {
            return;
        };
        // A metric output that ran measures; one with an invalid or suppressed amount is counted
        // (`invalid_measurement`) with no measurement; one whose condition was false is nothing.
        let metric = |state: &str| {
            outcome
                .actions
                .iter()
                .any(|action| action.0.contains("/emit/metrics/") && action.1 == state)
        };
        let measures = metric("run");
        if !measures && !metric("invalid_measurement") && !metric("suppressed") {
            return;
        }
        // The clock only when something is measured. No wall clock: nothing is added, rather than
        // a series stamped at the epoch.
        let clock = if measures {
            struct_observation_core::wall_clock::unix_now_ns()
        } else {
            Some(0)
        };
        // With no clock, the running measurements are skipped (counted `snapshot_failed`) and
        // the invalid ones are still counted: the running actions are passed as not running.
        let skipped: Vec<ActionDecision>;
        let actions: &[ActionDecision] = match clock {
            Some(_) => &outcome.actions,
            None => {
                refusals.push("snapshot_failed");
                skipped = outcome
                    .actions
                    .iter()
                    .map(|action| {
                        let mut action = action.clone();
                        if action.1 == "run" {
                            action.1 = "skipped";
                        }
                        action
                    })
                    .collect();
                &skipped
            }
        };
        let now_unix = clock.unwrap_or(0);
        let captured = Captured {
            actions,
            fields: &outcome.fields,
        };
        // The clock was read above, once per trigger, before the tables are borrowed: no caller
        // code runs while a table is borrowed.
        self.metric_outputs.add_as(
            writer,
            &self.metrics,
            (*generation, observation, membership),
            &captured,
            now_unix,
        );
    }

    /// Ends an open span and writes its record, unless a plan its contributions name was retired
    /// meanwhile (a rebind dropped its binding): then nothing more may name it.
    fn end_span<H: Host, W: OneWriter>(
        &mut self,
        host: &mut H,
        writer: W,
        open: &OpenSpan,
        now: u64,
        completion: u8,
    ) {
        let Some(ended) = self.span_table.end(open.span, now, completion) else {
            return;
        };
        let bytes = if !open.live.load(Ordering::Relaxed) {
            Err("binding_stopped")
        } else if open.plans.iter().any(|plan| plan.is_retired()) {
            Err("binding_retired")
        } else {
            span_bytes(&ended).ok_or("record_too_large")
        };
        self.span_table.recycle(ended);
        match bytes {
            Ok(bytes) => self.offer_bytes(host, writer, &bytes),
            Err(cause) => self.refuse(cause),
        }
    }

    fn offer_bytes<H: Host, W: OneWriter>(&mut self, host: &mut H, writer: W, bytes: &[u8]) {
        let Some(ring) = self.ring.as_ref() else {
            self.refuse("compact_off");
            return;
        };
        let stamp = host.now_mono_ns();
        let pushed = ring.push(writer, bytes.len(), stamp, |out| {
            if out.len() != bytes.len() {
                return false;
            }
            out.copy_from_slice(bytes);
            true
        });
        match pushed {
            Ok(()) => self.admitted = self.admitted.saturating_add(1),
            Err(refusal) => self.refuse(refusal_cause(refusal)),
        }
    }

    /// The controller's tick, from the runtime's unref'd timer on the main thread: ends spans open
    /// longer than an hour, and swaps the metric tables every collection interval (or now, with
    /// `force`, at exit). True when a collected interval waits for `drain`.
    pub fn tick<H: Host, W: OneWriter>(&mut self, host: &mut H, writer: W, force: bool) -> bool {
        let now = host.now_mono_ns();
        let expired = self
            .span_table
            .expired(now, SPAN_MAX_AGE_NS, SPAN_EXPIRY_PER_TICK);
        // The open spans as their calls hold them, found in one pass over the frames: each with
        // its plans and its binding's fence, so a stopped binding's span is released unwritten
        // here too.
        let mut held: HashMap<SpanRef, OpenSpan> = HashMap::new();
        if !expired.is_empty() {
            let wanted: HashSet<SpanRef> = expired.iter().copied().collect();
            for open in self
                .frames
                .values()
                .flat_map(|frame| frame.spans.iter().flatten())
            {
                if wanted.contains(&open.span) {
                    held.insert(
                        open.span,
                        OpenSpan {
                            span: open.span,
                            plans: open.plans.clone(),
                            live: Arc::clone(&open.live),
                        },
                    );
                }
            }
        }
        for span in expired {
            let open = held.remove(&span).unwrap_or_else(|| OpenSpan {
                span,
                plans: Vec::new(),
                live: Arc::new(AtomicBool::new(false)),
            });
            self.end_span(host, writer, &open, now, EXPIRED);
        }
        // No wall clock: no collection now; the measurements stay in the active tables for a
        // later tick, rather than an interval ending at the epoch.
        let tick = match struct_observation_core::wall_clock::unix_now_ns() {
            Some(now_unix) => self.metrics.tick_as(writer, now_unix, now, force),
            None => {
                self.refuse("snapshot_failed");
                Default::default()
            }
        };
        self.retry_metrics();
        // Off the guarded calls: room for the next metric series and span slots.
        self.metrics.provision();
        self.span_table.provision();
        tick.swapped || self.metrics.has_collected()
    }

    fn offer<H: Host, W: OneWriter>(
        &mut self,
        host: &mut H,
        writer: W,
        record: Option<CompactRecord>,
        slot: u32,
    ) {
        let Some(record) = record else {
            self.refuse("snapshot_failed");
            return;
        };
        let Some(ring) = self.ring.as_ref() else {
            self.refuse("compact_off");
            return;
        };
        let size = record.encoded_len();
        let stamp = host.now_mono_ns();
        match ring.push(writer, size, stamp, |out| record.write(slot, out)) {
            Ok(()) => self.admitted = self.admitted.saturating_add(1),
            Err(refusal) => self.refuse(refusal_cause(refusal)),
        }
    }

    fn refuse(&mut self, cause: &'static str) {
        let count = self.refused.entry(cause).or_insert(0);
        *count = count.saturating_add(1);
    }

    /// The next format 2 batch, uncompressed, for the runtime to gzip and POST: `Ok(None)` when
    /// nothing is queued or randomness is unavailable (records stay queued). Only what fits
    /// `capacity` leaves the ring; a larger batch is reported with its size (`Err`) and stays
    /// queued.
    pub fn drain(&mut self, capacity: usize) -> Result<Option<Vec<u8>>, usize> {
        let Some(mut reader) = self.reader.take() else {
            return Ok(None);
        };
        let outcome = self.drain_with(&mut reader, capacity);
        self.reader = Some(reader);
        outcome
    }

    fn drain_with(
        &mut self,
        reader: &mut RingReader,
        capacity: usize,
    ) -> Result<Option<Vec<u8>>, usize> {
        // A batch too large for the last buffer goes first.
        if let Some(ready) = self.ready.take() {
            if ready.len() > capacity {
                let size = ready.len();
                self.ready = Some(ready);
                return Err(size);
            }
            return Ok(Some(ready));
        }
        if let Some(body) = self.metric_batch() {
            if body.len() > capacity {
                let size = body.len();
                self.ready = Some(body);
                return Err(size);
            }
            return Ok(Some(body));
        }
        loop {
            match self.next_batch(reader, capacity) {
                Next::Empty => return Ok(None),
                Next::TooLarge(size) => return Err(size),
                Next::Batch(body, end) => {
                    reader.consume(end);
                    self.plans.collect(end);
                    self.counter_cursor = self
                        .counter_cursor
                        .wrapping_add(self.counter_carried.take());
                    self.sequence = self.sequence.saturating_add(1);
                    self.batches = self.batches.saturating_add(1);
                    return Ok(Some(body));
                }
                // A first record nothing can encode leaves the ring alone, counted.
                Next::Unencodable(end) => {
                    reader.consume(end);
                    self.plans.collect(end);
                    self.refuse("encode_failed");
                }
            }
        }
    }

    /// Adds to one instrument's diagnostic, and to the reason's total.
    fn count_metric(&mut self, id: [u8; 32], reason: &'static str, count: u64) {
        let epoch = &mut self.next_epoch;
        let kept = self.metric_counts.entry((id, reason)).or_insert_with(|| {
            *epoch = epoch.saturating_add(1);
            (*epoch, 0)
        });
        kept.1 = kept.1.saturating_add(count);
        let total = self.refused.entry(reason).or_insert(0);
        *total = total.saturating_add(count);
        self.counter_clock = self.counter_clock.saturating_add(1);
        self.counter_touched.insert(id, self.counter_clock);
        // Past the bound, the least recently counted encodings go.
        while self.counter_touched.len() > self.counter_cap {
            let Some(oldest) = self
                .counter_touched
                .iter()
                .min_by_key(|(_, touched)| **touched)
                .map(|(id, _)| *id)
            else {
                break;
            };
            self.counter_touched.remove(&oldest);
            self.metric_counts.retain(|(id, _), _| *id != oldest);
        }
    }

    /// The reasons a batch's trailer and health report: this core's totals, with the metric
    /// owner's own (collections skipped, tables not had), which are already cumulative.
    fn reasons(&self) -> Vec<(&'static str, u64)> {
        let (skipped, unprovisioned) = self.metrics.process_counts();
        let mut reasons: Vec<(&'static str, u64)> =
            self.refused.iter().map(|(k, v)| (*k, *v)).collect();
        for (reason, count) in [
            ("metric_collection_skipped", skipped),
            ("metric_table_unprovisioned", unprovisioned),
        ] {
            if count > 0 {
                reasons.push((reason, count));
            }
        }
        reasons
    }

    /// Tests only: a smaller bound on the encodings the diagnostics keep.
    #[doc(hidden)]
    pub fn set_counter_encodings_cap(&mut self, cap: usize) {
        self.counter_cap = cap.max(1);
    }

    /// Tests only: how many encodings the diagnostics keep.
    #[doc(hidden)]
    pub fn counter_encodings(&self) -> usize {
        self.counter_touched.len()
    }

    /// The per-definition counters a trailer carries: every metric instrument's nonzero
    /// diagnostics, cumulative (a reader keeps the largest per definition, reason and epoch), as
    /// many as fit the trailer, starting at a point that moves with the batch sequence so each
    /// is carried in turn.
    fn trailer_counters(&self, reasons: &[(&str, u64)]) -> Vec<RefusalCounter> {
        let items: Vec<RefusalCounter> = self
            .metric_counts
            .iter()
            .filter_map(|((id, reason), (epoch, count))| {
                Some(RefusalCounter {
                    encoding_id: *id,
                    epoch: *epoch,
                    reason: reasons.iter().position(|(name, _)| name == reason)?,
                    count: *count,
                })
            })
            .collect();
        if items.is_empty() {
            return items;
        }
        let start = self.counter_cursor.checked_rem(items.len()).unwrap_or(0);
        let rotated: Vec<RefusalCounter> = items
            .get(start..)
            .unwrap_or_default()
            .iter()
            .chain(items.get(..start).unwrap_or_default())
            .copied()
            .collect();
        let fits = |counters: &[RefusalCounter]| {
            refusals_len(&Refusals { reasons, counters })
                .is_ok_and(|bytes| bytes <= MAX_REFUSAL_BYTES)
        };
        let (mut low, mut high) = (0_usize, rotated.len());
        while low < high {
            let middle = low.saturating_add(high).saturating_add(1) / 2;
            if fits(rotated.get(..middle).unwrap_or_default()) {
                low = middle;
            } else {
                high = middle.saturating_sub(1);
            }
        }
        self.counter_carried.set(low);
        rotated.get(..low).unwrap_or_default().to_vec()
    }

    /// Records one batch may hold: the configured count, 1,000 by default, within 1–10,000.
    fn batch_limit(&self) -> usize {
        self.options
            .as_ref()
            .map_or(1_000, |options| options.batch_records)
            .clamp(1, MAX_BATCH_RECORDS)
    }

    /// The next batch of metric points: a collected interval folded into points first, as the
    /// CPython batcher does. The points it takes leave the queue.
    fn metric_batch(&mut self) -> Option<Vec<u8>> {
        if self.points.is_empty() {
            let set = self.metrics.take_collected()?;
            let points = self.folder.fold(&set);
            // Each instrument's outcomes, from its table and fold, accumulate by encoding in
            // the bounded diagnostics set; trailers carry retained counters in turn.
            let mut found = Vec::new();
            for (_, table) in set.tables() {
                let id = table.instrument.encoding_id;
                let counts = table.counts;
                found.push((id, "invalid_measurement", counts.invalid_measurement));
                found.push((id, "series_limit", counts.series_limit));
                found.push((id, "series_unprovisioned", counts.series_unprovisioned));
                found.push((id, "integer_overflow", counts.integer_overflow));
            }
            for (instrument, counts) in self.folder.take_counts() {
                let id = instrument.encoding_id;
                found.push((id, "series_limit", counts.series_limit));
                found.push((id, "series_unprovisioned", counts.series_unprovisioned));
                found.push((id, "integer_overflow", counts.integer_overflow));
                found.push((id, "series_evicted", counts.series_evicted));
            }
            self.metrics.give_back(*set);
            for (id, reason, count) in found {
                if count > 0 {
                    self.count_metric(id, reason, count);
                }
            }
            self.points.extend(points);
        }
        let first = self.points.front()?.time_ns;
        let seed = os_random()?;
        let encoder = self
            .resource
            .as_ref()?
            .encoder(self.stream, self.sequence, seed, first)?;
        let reasons = self.reasons();
        let counters = self.trailer_counters(&reasons);
        let trailer = Trailer {
            liveness: Liveness {
                tick_age_ns: None,
                swap_age_ns: None,
            },
            refusals: Refusals {
                reasons: &reasons,
                counters: &counters,
            },
        };
        // At most the configured records a batch, as for events; what the encoder doesn't take
        // goes back to the front of the queue, in order.
        let take = self.batch_limit().min(self.points.len());
        let mut batch: VecDeque<Point> = self.points.drain(..take).collect();
        let encoded = encode_points(encoder, &mut batch, &trailer);
        while let Some(point) = batch.pop_back() {
            self.points.push_front(point);
        }
        if encoded.dropped > 0 {
            let count = self.refused.entry("encode_failed").or_insert(0);
            *count = count.saturating_add(u64::try_from(encoded.dropped).unwrap_or(u64::MAX));
        }
        let body = encoded.body?;
        self.counter_cursor = self
            .counter_cursor
            .wrapping_add(self.counter_carried.take());
        self.sequence = self.sequence.saturating_add(1);
        self.batches = self.batches.saturating_add(1);
        Some(body)
    }

    /// The batch the records at the ring's read position make, without consuming them.
    fn next_batch(&self, ring: &RingReader, capacity: usize) -> Next {
        let Some(resource) = self.resource.as_ref() else {
            return Next::Empty;
        };
        let limit = self.batch_limit();
        let (read, published, _) = ring.published();
        let mut gathered: Vec<Gathered<'_>> = Vec::new();
        let mut position = read;
        while gathered.len() < limit {
            let Some(record) = ring.record(position, published) else {
                break;
            };
            let found: Option<Vec<Arc<CompactPlan>>> = if SpanView::is_span(record.body) {
                SpanView::parse(record.body).and_then(|view| {
                    view.contributions
                        .iter()
                        .map(|contribution| self.plans.get(contribution.plan).map(Arc::clone))
                        .collect()
                })
            } else {
                RecordView::parse(record.body)
                    .and_then(|view| self.plans.get(view.slot))
                    .map(|plan| vec![Arc::clone(plan)])
            };
            match found {
                Some(plan) => gathered.push((record.next, plan, record.body)),
                None if gathered.is_empty() => return Next::Unencodable(record.next),
                None => break,
            }
            position = record.next;
        }
        if gathered.is_empty() {
            return Next::Empty;
        }
        let Some(seed) = os_random() else {
            return Next::Empty;
        };
        let reasons = self.reasons();
        let counters = self.trailer_counters(&reasons);
        let trailer = Trailer {
            liveness: Liveness {
                tick_age_ns: None,
                swap_age_ns: None,
            },
            refusals: Refusals {
                reasons: &reasons,
                counters: &counters,
            },
        };
        let records: Vec<BatchRecord<'_, '_>> = gathered
            .iter()
            .filter_map(|(_, plans, body)| {
                if SpanView::is_span(body) {
                    Some(BatchRecord::Span(SpanView::parse(body)?, plans.as_slice()))
                } else {
                    Some(BatchRecord::Event(
                        plans.first()?.as_ref(),
                        RecordView::parse(body)?,
                    ))
                }
            })
            .collect();
        match encode_batch(
            resource,
            self.stream,
            self.sequence,
            seed,
            &records,
            &trailer,
        ) {
            Encoded::Batch { body, taken, .. } if body.len() <= capacity => {
                let end = gathered
                    .get(taken.saturating_sub(1))
                    .map_or(read, |(next, _, _)| *next);
                Next::Batch(body, end)
            }
            Encoded::Batch { body, .. } => Next::TooLarge(body.len()),
            Encoded::Unencodable => {
                Next::Unencodable(gathered.first().map_or(read, |(next, _, _)| *next))
            }
        }
    }

    /// How many calls wait for their `on_exit`.
    pub fn open_frames(&self) -> usize {
        self.frames.len()
    }

    /// Counters and selection outcomes as JSON, for the runtime's health records.
    pub fn health(&self) -> Vec<u8> {
        let selections: Vec<Json> = self
            .selections
            .iter()
            .map(|selected| {
                serde_json::json!({
                    "observation": selected.observation,
                    "outcome": selected.report.outcome,
                    "code": selected.report.code,
                    "unbound": selected.unbound,
                    "candidates": selected.report.candidates.iter().map(|candidate| {
                        serde_json::json!({
                            "index": candidate.index,
                            "state": candidate.state.as_str(),
                            "code": candidate.code,
                            "detail": candidate.detail,
                        })
                    }).collect::<Vec<_>>(),
                })
            })
            .collect();
        serde_json::to_vec(&serde_json::json!({
            "admitted": self.admitted,
            "batches": self.batches,
            "faults": self.faults,
            "refused": self.reasons().into_iter().collect::<BTreeMap<_, _>>(),
            "metric_counter_encodings": self.counter_touched.len(),
            "bound_sites": self.sites.iter().filter(|(_, bound)| !bound.is_empty()).count(),
            "plans": self.plans.live(),
            "encoding_bytes": self.allowance.held(),
            "open_frames": self.frames.len(),
            "open_spans": self.span_table.open_count(),
            "metric_bindings": self.metric_keys.len(),
            "selections": selections,
        }))
        .unwrap_or_default()
    }
}

impl Definition {
    /// Whether this core can bind the definition at all: at least one output, and every output
    /// one Node captures (an event, a span, a span update or a metric). A definition it can't
    /// bind is incompatible at selection, so a later offer is tried. The reason is the
    /// candidate's detail.
    fn supported(&self) -> Result<(), &'static str> {
        let plan = self.plan.as_ref().map_err(|reason| *reason)?;
        let mut paths = plan
            .triggers
            .iter()
            .flat_map(|trigger| trigger.action_paths.iter().flatten())
            .peekable();
        if paths.peek().is_none() || !paths.all(|path| output_kind(path).is_some()) {
            return Err("unsupported_capability");
        }
        Ok(())
    }

    fn load(record: &[u8], patterns: &[String]) -> Self {
        let redacted =
            |key: &str| !has_unsupported_redaction(patterns) && span_key_redacted(patterns, key);
        let plan = lower_record_with_redaction(record, &redacted).map(Arc::new);
        let artifact: Option<Json> = serde_json::from_slice::<Json>(record)
            .ok()
            .and_then(|mut record| record.get_mut("artifact").map(Json::take));
        let version = artifact
            .as_ref()
            .and_then(|artifact| selection::artifact_requirements(artifact).ok())
            .map(Arc::new)
            .ok_or(Unreadable);
        Self {
            record: Arc::from(record),
            artifact,
            plan,
            version,
        }
    }
}

impl Observation {
    fn parse(line: &[u8]) -> Result<Self, &'static str> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Owner {
            kind: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Membership {
            definition_id: String,
            owner: Owner,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Record {
            observation_id: String,
            enabled: bool,
            baseline_revision: u64,
            incarnation: String,
            stop_serial: u64,
            memberships: Vec<Membership>,
        }
        let record: Record = serde_json::from_slice(line).map_err(|_| "invalid_record")?;
        Ok(Self {
            id: record.observation_id,
            enabled: record.enabled,
            revision: record.baseline_revision,
            incarnation: record.incarnation,
            stop_serial: record.stop_serial,
            scope: String::new(),
            // Overlays are temporary: their expiry belongs to the runtime's configuration client,
            // which this first core doesn't have, so only baseline memberships bind.
            offers: record
                .memberships
                .into_iter()
                .filter(|membership| membership.owner.kind == "baseline")
                .map(|membership| membership.definition_id)
                .collect(),
        })
    }
}

/// Evaluates one binding's trigger over a call's values: `this` and the arguments, and the
/// returned or thrown value at an exit.
fn evaluate<H: Host>(
    host: &mut H,
    binding: &Bound,
    trigger: &Trigger,
    (this, args): (Handle, &[Handle]),
    value: Option<Handle>,
    inputs: TriggerInputs<'_>,
) -> TriggerOutcome {
    let (result, raised) = match trigger.event {
        Event::Return => (value, None),
        Event::Unwind => (None, value),
        _ => (None, None),
    };
    let roots: Vec<Option<Handle>> = binding
        .locals
        .iter()
        .map(|local| match local {
            Local::This => Some(this),
            Local::Param(index) => Some(args.get(*index).copied().unwrap_or(UNDEFINED)),
            Local::Absent => None,
        })
        .collect();
    let mut access = NodeAccess::new(host, &roots, result, raised);
    evaluate_trigger(&binding.plan, trigger, &mut access, inputs)
}

impl Bound {
    fn trigger(&self, event: Event) -> Option<&Trigger> {
        self.plan
            .triggers
            .iter()
            .find(|trigger| trigger.event == event)
    }
}

/// What a registered module holds at `module`/`symbol`, as selection reads it.
fn facts(modules: &[Module], module: &str, symbol: &str) -> Facts {
    let Some(found) = modules.iter().find(|known| known.id == module) else {
        return Facts::without(State::Pending, Some(format!("`{module}` is not loaded")));
    };
    if let Some(unguarded) = found
        .sites
        .unguarded
        .iter()
        .find(|item| item.symbol == symbol)
    {
        let state = if unguarded.reason == "operation_ambiguous" {
            State::Ambiguous
        } else {
            State::Unsupported
        };
        return Facts::without(state, Some(format!("`{symbol}` is not guarded")));
    }
    let mut matches = found
        .sites
        .sites
        .iter()
        .filter(|site| site.symbol == symbol);
    let (Some(site), None) = (matches.next(), matches.next()) else {
        return Facts::without(
            State::Pending,
            Some(format!("`{symbol}` has no guarded site in `{module}`")),
        );
    };
    let mut parameters: Vec<String> = site.params.iter().flatten().cloned().collect();
    if site.kind != "arrow" {
        parameters.push("this".to_owned());
    }
    Facts {
        names: Arc::new(Names::new(parameters, Vec::new(), false, false)),
        kind: Some("function"),
        qualname: Some(site.symbol.clone()),
        filename: found.sites.file.clone(),
        first_line: site.line,
        ..Facts::without(State::Function, None)
    }
}

/// Binds a selected definition at its site: each local read to `this` or a parameter, and each
/// event output to a compact plan. A definition with an output Node can't capture yet doesn't
/// bind, none of its outputs.
/// A binding, where it binds, and its metric outputs prepared but not yet registered.
type Binding = (SiteAt, Bound, Vec<PreparedMetric>);

#[allow(clippy::too_many_arguments)] // The binding's inputs, borrowed from the core.
fn bind(
    observation: &Observation,
    definition_id: &str,
    definition: &Definition,
    modules: &[Module],
    resource: &CompactResource,
    policy: &EventPolicy,
    allowance: &Arc<EncodingAllowance>,
    plans: &mut PlanTable,
) -> Result<Binding, &'static str> {
    let plan = definition.plan.as_ref().map_err(|reason| *reason)?;
    definition.supported()?;
    let paths: Vec<&String> = plan
        .triggers
        .iter()
        .flat_map(|trigger| trigger.action_paths.iter().flatten())
        .collect();
    let count = |kind: Output| {
        paths
            .iter()
            .filter(|path| output_kind(path) == Some(kind))
            .count()
    };
    let module = modules
        .iter()
        .position(|known| known.id == plan.module)
        .ok_or("module_not_registered")?;
    let sites = &modules.get(module).ok_or("module_not_registered")?.sites;
    let site_index = sites
        .sites
        .iter()
        .position(|site| site.symbol == plan.symbol)
        .ok_or("site_not_found")?;
    let site = sites.sites.get(site_index).ok_or("site_not_found")?;
    let locals = plan
        .locals
        .iter()
        .map(|local| {
            if !local.parameter {
                return Local::Absent;
            }
            if local.name == "this" && site.kind != "arrow" {
                return Local::This;
            }
            site.params
                .iter()
                .position(|param| param.as_deref() == Some(local.name.as_str()))
                .map_or(Local::Absent, Local::Param)
        })
        .collect();
    let code = TargetCode {
        qualname: &site.symbol,
        filename: sites.file.as_deref(),
        first_line: site.line,
    };
    let artifact = definition
        .artifact
        .as_ref()
        .ok_or("unsupported_capability")?;
    // Unsupported bracket patterns cannot be enforced for events, spans, or metrics, so refuse
    // before preparing any signal output. Valid patterns that only match event/span metadata
    // (such as `code.*`) remain scoped to event/span layout checks below.
    if has_unsupported_redaction(&policy.patterns) {
        return Err("layout_refused");
    }
    let layouts = if count(Output::Event) == 0 && count(Output::Span) == 0 {
        Vec::new()
    } else {
        event_layouts(artifact, &code, policy).ok_or("layout_refused")?
    };
    if layouts.len() != count(Output::Event) {
        return Err("layout_refused");
    }
    let encodings = encoding_blocks(&definition.record).ok_or("encoding_missing")?;
    let mut events = Vec::new();
    let mut keys = Vec::new();
    for layout in &layouts {
        let item = encodings
            .iter()
            .find(|item| item.path == layout.path)
            .ok_or("encoding_missing")?;
        let offered = OfferedEncoding {
            definition_id,
            id: &item.id,
            definition: item.definition.as_ref(),
        };
        let key = PlanKey {
            observation: observation.id.clone(),
            definition: definition_id.to_owned(),
            path: layout.path.clone(),
            site: (module, site_index),
            encoding_id: item.id.clone(),
            encoding: content_digest(item.definition.as_bytes()),
        };
        keys.push(key.clone());
        let (admitted, slot) = plans
            .get_or_admit(key, allowance, || {
                let prepared = layout.compact_plan(&observation.id, &offered, resource)?;
                Some((prepared, item.definition.len()))
            })
            .ok_or("encoding_refused")?;
        events.push((layout.path.clone(), admitted, slot));
    }
    // Span outputs, prepared by the shared span plans, each under a compact plan of its encoding.
    let redacted = |key: &str| span_key_redacted(&policy.patterns, key);
    let code_pairs: Vec<(String, Json)> = code
        .fields(&plan.module)
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
    let outputs = prepare_spans(artifact, &encodings, &redacted);
    if outputs.len() != count(Output::Span) {
        return Err("encoding_refused");
    }
    let mut spans = Vec::new();
    for output in outputs {
        let canonical = output.encoding.canonical_bytes();
        let key = PlanKey {
            observation: observation.id.clone(),
            definition: definition_id.to_owned(),
            path: output.path.clone(),
            site: (module, site_index),
            encoding_id: output.encoding.encoding_id_hex(),
            encoding: content_digest(canonical),
        };
        keys.push(key.clone());
        let bytes = canonical.len();
        let (admitted, slot) = plans
            .get_or_admit(key, allowance, || {
                let prepared = CompactPlan::span(
                    Arc::clone(&output.encoding),
                    &observation.id,
                    &code_pairs,
                    &redacted,
                )?;
                Some((prepared, bytes))
            })
            .ok_or("encoding_refused")?;
        let output = plans.span_output(slot, output);
        spans.push((output, admitted, slot));
    }
    // Metric outputs, registered by the core after binding.
    let prepared = prepare_metrics(artifact, &encodings, &redacted);
    if prepared.len() != count(Output::Metric) {
        return Err("encoding_refused");
    }
    let metrics = (!prepared.is_empty()).then(|| {
        (
            0,
            observation.id.clone(),
            format!("{definition_id}@{module}:{site_index}"),
        )
    });
    Ok((
        (module, site_index),
        Bound {
            definition: Arc::from(definition_id),
            revision: observation.revision,
            plan: Arc::clone(plan),
            locals,
            events,
            spans,
            metrics,
            keys: keys.clone(),
            identity: BindingIdentity {
                observation: observation.id.clone(),
                definition: definition_id.to_owned(),
                revision: observation.revision,
                incarnation: observation.incarnation.clone(),
                stop_serial: observation.stop_serial,
                scope: observation.scope.clone(),
                site: (module, site_index),
                keys,
                metric_encodings: prepared.iter().map(PreparedMetric::encoding_id).collect(),
            },
            live: Arc::new(AtomicBool::new(true)),
        },
        prepared,
    ))
}

/// Encodings whose diagnostics the trailer keeps: the most instruments, and as many retired ones.
const MAX_COUNTER_ENCODINGS: usize = 2_000;

/// Spans open longer than this end as `expired`, as on CPython.
const SPAN_MAX_AGE_NS: u64 = 3_600_000_000_000;
/// Spans one tick ends for expiry.
const SPAN_EXPIRY_PER_TICK: usize = 1024;

fn refusal_cause(refusal: Refusal) -> &'static str {
    match refusal {
        Refusal::Full => "queue_full",
        Refusal::Unprovisioned => "queue_unprovisioned",
        Refusal::TooLarge => "record_too_large",
        Refusal::Reentrant => "queue_reentrant",
        Refusal::Encode => "encode_failed",
    }
}

/// Opens a pair's Observation span when its `span` output ran, with the shared capture helpers
/// CPython's span owner uses. The parent is the definition's: a new trace (`root`), a context the
/// capture read, or (`current`) the active span the guard read through the OpenTelemetry API.
/// Node never makes the span current.
fn start_span<H: Host>(
    table: &mut SpanTable,
    host: &mut H,
    binding: &Bound,
    outcome: &TriggerOutcome,
    started_mono: u64,
    refusals: &mut Vec<&'static str>,
) -> Result<Option<OpenSpan>, &'static str> {
    let Some((creator, _, slot)) = binding
        .spans
        .iter()
        .find(|(output, _, _)| matches!(output.kind, OutputKind::Create { .. }))
    else {
        return Ok(None);
    };
    if !ran(outcome, &creator.path) {
        return Ok(None);
    }
    let OutputKind::Create { parent, links, .. } = &creator.kind else {
        return Ok(None);
    };
    // A link whose context doesn't read is left out and counted; the span keeps its valid links.
    let (authored_links, invalid) = read_links(outcome, links);
    for _ in 0..invalid {
        refusals.push("invalid_link");
    }
    let (trace_id, parent_span_id, flags, trace_state) = match parent {
        Parent::Root => (new_trace_id(), None, HAS_IS_REMOTE, String::new()),
        Parent::Explicit(context) => {
            let context = read_context(outcome, context).ok_or("invalid_parent")?;
            (
                Some(context.trace_id),
                Some(context.span_id),
                HAS_IS_REMOTE | if context.remote { IS_REMOTE } else { 0 },
                context.trace_state,
            )
        }
        Parent::Current => match host.trace_context() {
            Some((trace, span, _)) if trace != 0 && span != 0 => {
                (Some(trace), Some(span), remote_bits(None), String::new())
            }
            _ => (new_trace_id(), None, HAS_IS_REMOTE, String::new()),
        },
    };
    let (Some(trace_id), Some(span_id)) = (trace_id, new_span_id()) else {
        return Err("span_ids_unavailable");
    };
    let fields = contribution(outcome, creator, binding.revision, None).ok_or("encode_failed")?;
    // No wall clock: refused before a slot is claimed, rather than a span dated at the epoch.
    // The start time as of `started_mono`: the outputs prepared since then don't shift the span.
    let start_unix_ns = struct_observation_core::wall_clock::unix_now_ns()
        .ok_or("snapshot_failed")?
        .saturating_sub(host.now_mono_ns().saturating_sub(started_mono));
    let expected = table.peek().ok_or("span_limit")?;
    let span = table
        .start(
            expected,
            SpanStart {
                trace_id,
                span_id,
                parent_span_id,
                flags,
                trace_state: &trace_state,
                start_unix_ns,
                start_mono_ns: started_mono,
            },
            Contribution {
                plan: *slot,
                completion: ENDED,
                fields,
            },
            authored_links,
        )
        .map_err(|refusal| refusal.as_str())?;
    Ok(Some(OpenSpan {
        span,
        plans: binding
            .spans
            .iter()
            .map(|(_, plan, _)| Arc::clone(plan))
            .collect(),
        live: Arc::clone(&binding.live),
    }))
}

/// A rule's `span_update` outputs that ran, contributed to the pair's span. An update aimed at
/// the current Observation span finds none on Node, where no Observation span is ever current.
fn update_spans(
    table: &mut SpanTable,
    binding: &Bound,
    outcome: &TriggerOutcome,
    open: Option<&OpenSpan>,
    refusals: &mut Vec<&'static str>,
) {
    for (output, _, slot) in &binding.spans {
        let OutputKind::Update {
            target,
            status,
            links,
        } = &output.kind
        else {
            continue;
        };
        if !ran(outcome, &output.path) {
            continue;
        }
        let span = match (target, open) {
            (Target::Observation, Some(open)) => open.span,
            _ => {
                refusals.push("no_open_span");
                continue;
            }
        };
        let Some(fields) = contribution(outcome, output, binding.revision, None) else {
            refusals.push("encode_failed");
            continue;
        };
        if let Err(refusal) = table.contribute(
            span,
            Contribution {
                plan: *slot,
                completion: ENDED,
                fields,
            },
        ) {
            refusals.push(refusal.as_str());
            continue;
        }
        if let Some(status) = status {
            let message = status
                .description
                .as_ref()
                .and_then(|operand| operand_value(outcome, operand))
                .and_then(|value| value.text().map(bounded))
                .unwrap_or_default();
            let code = match status.code {
                PlanStatus::Unset => TableStatus::Unset,
                PlanStatus::Ok => TableStatus::Ok,
                PlanStatus::Error => TableStatus::Error,
            };
            if let Err(refusal) = table.set_status(span, code, &message) {
                refusals.push(refusal.as_str());
            }
        }
        let (links, invalid) = read_links(outcome, links);
        for _ in 0..invalid {
            refusals.push("invalid_link");
        }
        for link in links {
            if let Err(refusal) = table.add_link(span, link) {
                refusals.push(refusal.as_str());
            }
        }
    }
}

/// An ended span's ring record, as CPython's span owner writes it.
fn span_bytes(ended: &EndedSpan) -> Option<Vec<u8>> {
    ended.record_bytes()
}

/// The kinds of output Node captures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Output {
    Event,
    Span,
    Metric,
}

/// What an action path is: `/emit/event`, `/emit/span`, `.../emit/span_update` or
/// `.../emit/metrics/<i>`, each possibly under `/on/<i>`.
fn output_kind(path: &str) -> Option<Output> {
    let (_, output) = path.split_once("/emit/")?;
    if output == "event" {
        Some(Output::Event)
    } else if output == "span" || output == "span_update" {
        Some(Output::Span)
    } else if output.starts_with("metrics/") {
        Some(Output::Metric)
    } else {
        None
    }
}

fn has_unsupported_redaction(patterns: &[String]) -> bool {
    patterns.iter().any(|pattern| pattern.contains('['))
}

/// Whether a span attribute key is redacted: as the CPython event owner decides, with any
/// non-ASCII key counted redacted once a pattern is set.
fn span_key_redacted(patterns: &[String], key: &str) -> bool {
    if patterns.is_empty() {
        return false;
    }
    if !key.is_ascii() {
        return true;
    }
    let lower = key.to_ascii_lowercase();
    patterns.iter().any(|pattern| fnmatch(&lower, pattern))
}

/// The compact records one trigger's running event outputs produce: `None` for an event the
/// format can't carry (refused and counted by the caller).
type Pending = (Option<CompactRecord>, u32);

fn event_records<H: Host>(
    host: &mut H,
    bound: &Bound,
    outcome: &TriggerOutcome,
    refusals: &mut Vec<&'static str>,
) -> Vec<Pending> {
    let running: Vec<&(String, Arc<CompactPlan>, u32)> = outcome
        .actions
        .iter()
        .filter(|action| is_event_path(&action.0) && action.1 == "run")
        .filter_map(|action| bound.events.iter().find(|(path, _, _)| *path == action.0))
        .filter(|(_, plan, _)| {
            // A call that entered before a rebind dropped this binding: its plan may be freed
            // once the reader passes its retirement, so nothing more may name it.
            let retired = plan.is_retired();
            if retired {
                refusals.push("binding_retired");
            }
            !retired
        })
        .collect();
    if running.is_empty() {
        return Vec::new();
    }
    let (trace, span, flags) = host.trace_context().unwrap_or((0, 0, 0));
    let field = |name: &str| -> Option<&FieldValue> {
        outcome
            .fields
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value)
    };
    running
        .into_iter()
        .map(|(_, plan, slot)| {
            let record = plan.capture_cut(
                &bound.definition,
                None,
                bound.revision,
                (trace, span, flags, None),
                |name| {
                    let field = field(name)?;
                    Some(
                        field
                            .value()
                            .ok_or_else(|| field.issue().unwrap_or(ValueIssue::Missing)),
                    )
                },
                |name| field(name).and_then(FieldValue::long_text),
            );
            (record, *slot)
        })
        .collect()
}
