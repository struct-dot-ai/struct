//! Each binding's metric outputs, prepared from its definition record and added natively on the
//! caller's thread.
//!
//! A metric output is sent under its server-owned encoding: one per instrument and point
//! attributes, shared by every Observation that emits that instrument with those attributes, so
//! they share one table and one series, as they share one OpenTelemetry instrument today. The
//! instruments an SDK instance uses are kept in its registry: an encoding's table slot, and
//! today's rule that one name has one kind and unit. Preparation reads the record with the GIL
//! released; registering and adding hold it.

use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use struct_capture_core::SafeValue;
use struct_observation_codec::{Instrument as CodecInstrument, MetricDefinition, Value, ValueType};

use super::owner::{Metrics, MAX_INSTRUMENTS};
use super::table::{Added, Instrument, Kind, Num};
use crate::event_layout::OutputEncoding;
use crate::event_ring::OneWriter;

/// Where an instrument's per-definition refusal counters live: the CPython event queue, which
/// carries them in its batches' trailers. A runtime that keeps none uses [`NoCounters`].
pub trait MetricCounters {
    /// An instrument registered: keep its counters.
    fn hold_metric_counters(&self, id: [u8; 32]);
    /// An instrument released: keep its counters until the batch of collection `last`.
    fn release_metric_counters(&self, id: [u8; 32], last: u64);
}

/// No per-definition counters.
pub struct NoCounters;

impl MetricCounters for NoCounters {
    fn hold_metric_counters(&self, _: [u8; 32]) {}
    fn release_metric_counters(&self, _: [u8; 32], _: u64) {}
}

pub use crate::boundary_plan::Captured;

/// Attribute values a measurement's key holds in its usual stack buffer. A wider key, up to the
/// codec's limit, takes a larger one, so no key allocates on the caller.
const INLINE_KEY: usize = 16;
/// The most attribute values a metric encoding can name: the codec's limit.
const WIDE_KEY: usize = struct_observation_codec::MAX_ATTRIBUTES;

/// Where a metric's value comes from.
#[derive(Clone, Debug, PartialEq)]
enum Source {
    /// A captured field, by its key in the capture (its action's prefix and its name).
    Field(String),
    Literal(Num),
}

/// One metric output of one binding, ready to add to.
#[derive(Debug)]
struct Action {
    path: String,
    slot: usize,
    value: Source,
    /// Each encoding field's capture key and type, in the encoding's order.
    attributes: Box<[(String, ValueType)]>,
}

/// A metric output as read from the record, before its instrument is registered.
#[derive(Debug)]
pub struct PreparedMetric {
    path: String,
    instrument: Arc<Instrument>,
    name: String,
    unit: String,
    value: Source,
    attributes: Box<[(String, ValueType)]>,
}

impl PreparedMetric {
    /// The ID of the encoding this metric output was prepared from.
    pub fn encoding_id(&self) -> [u8; 32] {
        self.instrument.encoding_id
    }
}

/// A binding's metric outputs, as registered.
#[derive(Debug, Default)]
pub struct MetricBinding {
    actions: Vec<Action>,
}

/// What registering a binding's metrics did, for its counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Registered {
    pub metrics: usize,
    /// Refused: the name is already another kind or unit in this SDK instance.
    pub conflicts: usize,
    /// Refused: no table slot or table could be had.
    pub unprovisioned: usize,
}

struct Registration {
    slot: usize,
    bindings: usize,
    /// Its lowercased name, released with it.
    name: String,
}

#[derive(Default)]
struct Registry {
    by_encoding: HashMap<[u8; 32], Registration>,
    /// Lowercased name: its kind, unit and how many encodings use it.
    names: HashMap<String, (Kind, String, usize)>,
    /// Slots given up, with how many swaps had happened then: a slot is reused only after a later
    /// swap handed its old table over.
    free: Vec<(usize, Option<u64>)>,
    /// Encodings released since the last swap, by their slot and the swaps done then: registered
    /// again before that swap, an encoding takes its old slot and active table back, so one
    /// interval never has two tables of one encoding.
    retiring: HashMap<[u8; 32], (usize, u64)>,
    next: usize,
}

type Key = (u64, String, String);

impl Registry {
    /// A free slot whose old table a swap has handed over since it was freed.
    fn take_free(&mut self, swaps: u64) -> Option<usize> {
        let position = self
            .free
            .iter()
            .position(|(_, freed)| freed.is_none_or(|freed| freed < swaps))?;
        let slot = self.free.swap_remove(position).0;
        // A slot reused holds another instrument now: nothing can come back to it.
        self.retiring.retain(|_, (retired, _)| *retired != slot);
        Some(slot)
    }
}

/// One self-metric series as the controller reports it: built-in name, attributes, cumulative
/// value.
pub type SelfMetricEntry = (String, Vec<(String, String)>, u64);

#[derive(Default)]
struct Bindings(HashMap<String, Vec<(u64, String, Arc<MetricBinding>)>>);

impl Bindings {
    fn get(
        &self,
        generation: u64,
        observation: &str,
        membership: &str,
    ) -> Option<&Arc<MetricBinding>> {
        self.0
            .get(observation)?
            .iter()
            .find(|(g, m, _)| *g == generation && m == membership)
            .map(|(_, _, binding)| binding)
    }

    fn remove(&mut self, key: &Key) -> Option<Arc<MetricBinding>> {
        let (generation, observation, membership) = key;
        let list = self.0.get_mut(observation.as_str())?;
        let index = list
            .iter()
            .position(|(g, m, _)| g == generation && m == membership)?;
        let (_, _, binding) = list.swap_remove(index);
        if list.is_empty() {
            self.0.remove(observation.as_str());
        }
        Some(binding)
    }

    fn insert(&mut self, key: Key, binding: Arc<MetricBinding>) {
        let (generation, observation, membership) = key;
        self.0
            .entry(observation)
            .or_default()
            .push((generation, membership, binding));
    }
}

/// The binding map, touched only by the outputs' one writer (CPython: with the interpreter lock
/// held; Node: on the main thread): a capture reads it with no lock of the SDK's own.
#[derive(Default)]
struct GilBindings(UnsafeCell<Bindings>);

// SAFETY: every access is through `MetricOutputs::with_bindings`, whose contract is serialized,
// non-reentrant access by the outputs' one writer (CPython: the interpreter lock, the main
// interpreter only, so one holder at a time; Node: the main thread's one-writer proof or an
// exclusive borrow), and no reference into the map outlives that call. Preparation, which on
// CPython runs with the GIL released, never touches it.
unsafe impl Sync for GilBindings {}

/// Each binding's metric outputs and the SDK instance's instrument registry. Every holder of the
/// registry is the outputs' one writer, one at a time and never reentrantly (CPython: with the
/// interpreter lock; Node: on the main thread); captures never take its mutex.
#[derive(Default)]
pub struct MetricOutputs {
    /// By Observation ID, then (generation, membership): a capture looks its binding up with the
    /// borrowed IDs it has, allocating nothing.
    bindings: GilBindings,
    registry: Mutex<Registry>,
    self_metrics: Mutex<SelfMetrics>,
}

/// The SDK's own counters (the codec's built-in self-metric definitions), in the same tables:
/// each built-in's slot, and each series' last cumulative value the controller reported.
#[derive(Default)]
struct SelfMetrics {
    slots: Vec<(&'static str, usize)>,
    last: HashMap<(&'static str, Vec<String>), u64>,
}

/// The capture key of a field an action at `path` reads: a point definition's fields by name, a
/// paired definition's prefixed by where the action is (`/on/0/capture/` and so on).
fn capture_key(path: &str, field: &str) -> String {
    match path.split_once("/emit/") {
        Some((prefix, _)) if !prefix.is_empty() => format!("{prefix}/capture/{field}"),
        _ => field.to_owned(),
    }
}

/// The metric node an action path names in the artifact's definition.
fn metric_node<'a>(
    definition: &'a serde_json::Value,
    path: &str,
) -> Option<&'a serde_json::Map<String, serde_json::Value>> {
    let (prefix, index) = path.split_once("/emit/metrics/")?;
    let index: usize = index.parse().ok()?;
    let emit = if prefix.is_empty() {
        definition.get("emit")?
    } else {
        let rule: usize = prefix.strip_prefix("/on/")?.parse().ok()?;
        definition.get("on")?.get(rule)?.get("emit")?
    };
    emit.get("metrics")?.get(index)?.as_object()
}

/// Every metric output of a definition record that has an encoding, read with the GIL released.
/// An output whose encoding is missing, unreadable or not of its metric, or whose static
/// attribute matches `redacted`, is left out: it is not captured.
pub fn prepare(
    document: &[u8],
    encodings: &[OutputEncoding<'_>],
    redacted: &dyn Fn(&str) -> bool,
) -> Vec<PreparedMetric> {
    let Ok(record) = serde_json::from_slice::<serde_json::Value>(document) else {
        return Vec::new();
    };
    record.get("artifact").map_or_else(Vec::new, |artifact| {
        prepare_artifact(artifact, encodings, redacted)
    })
}

pub fn prepare_artifact(
    artifact: &serde_json::Value,
    encodings: &[OutputEncoding<'_>],
    redacted: &dyn Fn(&str) -> bool,
) -> Vec<PreparedMetric> {
    let Some(definition) = artifact.get("definition") else {
        return Vec::new();
    };
    encodings
        .iter()
        .filter(|item| item.path.contains("/emit/metrics/"))
        .filter_map(|item| prepare_one(definition, item, redacted))
        .collect()
}

fn prepare_one(
    definition: &serde_json::Value,
    item: &OutputEncoding<'_>,
    redacted: &dyn Fn(&str) -> bool,
) -> Option<PreparedMetric> {
    // The codec checks the definition is exactly the v1 metric shape; its ID is the hash of the
    // text, which must be the one the server named.
    let encoding = MetricDefinition::from_json(item.definition.as_bytes()).ok()?;
    if encoding.encoding_id_hex() != item.id {
        return None;
    }
    // A static attribute travels in the encoding itself, with no per-point field state to mark it
    // redacted, so a matching static attribute refuses this metric output.
    if encoding.static_attributes().any(|(name, _)| redacted(name)) {
        return None;
    }
    let node = metric_node(definition, &item.path)?;
    let value = match node.get("value")? {
        serde_json::Value::Object(operand) => {
            Source::Field(capture_key(&item.path, operand.get("field")?.as_str()?))
        }
        serde_json::Value::Number(number) => Source::Literal(match number.as_i64() {
            Some(int) => Num::Int(int),
            None => Num::Float(number.as_f64().filter(|value| value.is_finite())?),
        }),
        _ => return None,
    };
    let empty = serde_json::Map::new();
    let operands = match node.get("attributes") {
        Some(serde_json::Value::Object(map)) => map,
        None => &empty,
        Some(_) => return None,
    };
    let mut attributes = Vec::with_capacity(encoding.fields().len());
    let mut masked = Vec::with_capacity(encoding.fields().len());
    let mut any_masked = false;
    for (name, kind) in encoding.fields() {
        let source = operands.get(name)?.get("field")?.as_str()?;
        if redacted(name) {
            masked.push(true);
            any_masked = true;
        } else {
            masked.push(false);
            attributes.push((capture_key(&item.path, source), *kind));
        }
    }
    let masked = if any_masked {
        masked.into_boxed_slice()
    } else {
        Box::new([])
    };
    let kind = match encoding.instrument() {
        CodecInstrument::Counter => Kind::Counter,
        CodecInstrument::UpDownCounter => Kind::UpDownCounter,
        CodecInstrument::Gauge => Kind::Gauge,
        CodecInstrument::Histogram => Kind::Histogram,
    };
    Some(PreparedMetric {
        path: item.path.clone(),
        name: encoding.name().to_owned(),
        unit: encoding.unit().to_owned(),
        instrument: Arc::new(Instrument {
            kind,
            self_metric: false,
            encoding_id: encoding.encoding_id(),
            definition: Some(Arc::new(encoding)),
            masked,
        }),
        value,
        attributes: attributes.into_boxed_slice(),
    })
}

impl MetricOutputs {
    /// Runs `body` on the binding map.
    ///
    /// # Safety
    /// The caller is the outputs' one writer for the whole call (CPython: the interpreter lock;
    /// Node: the main thread's proof or an exclusive borrow), and `body` does not call back into
    /// anything that touches the map.
    unsafe fn with_bindings<R>(&self, body: impl FnOnce(&mut Bindings) -> R) -> R {
        // SAFETY: see the function contract.
        body(unsafe { &mut *self.bindings.0.get() })
    }

    /// Registers one binding's prepared metrics, installing each instrument new to this owner.
    /// A metric whose name is already another kind or unit here is refused, as today.
    ///
    /// # Safety
    /// The caller is the outputs' one writer for the whole call (CPython: the interpreter lock,
    /// which serialises every holder of these mutexes and `Metrics::install`; Node: the main
    /// thread's proof or an exclusive borrow), and `queue` doesn't reach the map or the tables.
    pub unsafe fn register(
        &self,
        metrics: &Metrics,
        queue: &dyn MetricCounters,
        key: Key,
        prepared: Vec<PreparedMetric>,
    ) -> Registered {
        let mut outcome = Registered::default();
        let Ok(mut registry) = self.registry.lock() else {
            return outcome;
        };
        // The old registration is released only after the new one holds its instruments, so an
        // instrument both use keeps its table and the interval it has gathered.
        // SAFETY: the GIL is held, per this function's contract.
        let old = unsafe { self.with_bindings(|bindings| bindings.remove(&key)) };
        let mut binding = MetricBinding::default();
        for metric in prepared {
            let id = metric.instrument.encoding_id;
            if let Some(registration) = registry.by_encoding.get_mut(&id) {
                registration.bindings = registration.bindings.saturating_add(1);
                binding.actions.push(Action {
                    path: metric.path,
                    slot: registration.slot,
                    value: metric.value,
                    attributes: metric.attributes,
                });
                outcome.metrics = outcome.metrics.saturating_add(1);
                continue;
            }
            let lowered = metric.name.to_lowercase();
            match registry.names.get(&lowered) {
                Some((kind, unit, _))
                    if *kind != metric.instrument.kind || *unit != metric.unit =>
                {
                    outcome.conflicts = outcome.conflicts.saturating_add(1);
                    continue;
                }
                _ => {}
            }
            // Released since the last swap: its table is still the active set's, so it comes back.
            if let Some((slot, freed)) = registry.retiring.remove(&id) {
                let revived = freed == metrics.swaps_done()
                    // SAFETY: the GIL is held, per this function's contract.
                    && unsafe { metrics.revive(slot, Arc::clone(&metric.instrument)) };
                if revived {
                    registry.free.retain(|(free, _)| *free != slot);
                    let name = registry.names.entry(lowered).or_insert((
                        metric.instrument.kind,
                        metric.unit.clone(),
                        0,
                    ));
                    name.2 = name.2.saturating_add(1);
                    queue.hold_metric_counters(id);
                    registry.by_encoding.insert(
                        id,
                        Registration {
                            slot,
                            bindings: 1,
                            name: metric.name.to_lowercase(),
                        },
                    );
                    binding.actions.push(Action {
                        path: metric.path,
                        slot,
                        value: metric.value,
                        attributes: metric.attributes,
                    });
                    outcome.metrics = outcome.metrics.saturating_add(1);
                    continue;
                }
            }
            let slot = match registry.take_free(metrics.swaps_done()) {
                Some(slot) => slot,
                None if registry.next < MAX_INSTRUMENTS => {
                    let slot = registry.next;
                    registry.next = slot.saturating_add(1);
                    slot
                }
                None => {
                    outcome.unprovisioned = outcome.unprovisioned.saturating_add(1);
                    continue;
                }
            };
            // SAFETY: the GIL is held, per this function's contract.
            if !unsafe { metrics.install(slot, Arc::clone(&metric.instrument)) } {
                registry.free.push((slot, None));
                outcome.unprovisioned = outcome.unprovisioned.saturating_add(1);
                continue;
            }
            let name = registry.names.entry(lowered).or_insert((
                metric.instrument.kind,
                metric.unit.clone(),
                0,
            ));
            name.2 = name.2.saturating_add(1);
            queue.hold_metric_counters(id);
            registry.by_encoding.insert(
                id,
                Registration {
                    slot,
                    bindings: 1,
                    name: metric.name.to_lowercase(),
                },
            );
            binding.actions.push(Action {
                path: metric.path,
                slot,
                value: metric.value,
                attributes: metric.attributes,
            });
            outcome.metrics = outcome.metrics.saturating_add(1);
        }
        if !binding.actions.is_empty() {
            // SAFETY: as above.
            unsafe { self.with_bindings(|bindings| bindings.insert(key, Arc::new(binding))) };
        }
        if let Some(old) = old {
            // SAFETY: the GIL is held, per this function's contract.
            unsafe { Self::release(&mut registry, metrics, queue, &old) };
        }
        outcome
    }

    /// Unregisters a binding's metrics; an instrument no binding uses leaves the tables.
    ///
    /// # Safety
    /// As `register`.
    pub unsafe fn unregister(&self, metrics: &Metrics, queue: &dyn MetricCounters, key: &Key) {
        let Ok(mut registry) = self.registry.lock() else {
            return;
        };
        // SAFETY: the GIL is held, per this function's contract.
        if let Some(old) = unsafe { self.with_bindings(|bindings| bindings.remove(key)) } {
            // SAFETY: the GIL is held, per this function's contract.
            unsafe { Self::release(&mut registry, metrics, queue, &old) };
        }
    }

    /// # Safety
    /// As `register`.
    unsafe fn release(
        registry: &mut Registry,
        metrics: &Metrics,
        queue: &dyn MetricCounters,
        binding: &MetricBinding,
    ) {
        for action in &binding.actions {
            let Some((id, registration)) = registry
                .by_encoding
                .iter_mut()
                .find(|(_, registration)| registration.slot == action.slot)
            else {
                continue;
            };
            registration.bindings = registration.bindings.saturating_sub(1);
            if registration.bindings > 0 {
                continue;
            }
            let id = *id;
            let Some(gone) = registry.by_encoding.remove(&id) else {
                continue;
            };
            // SAFETY: the GIL is held, per this function's contract.
            unsafe { metrics.remove(gone.slot) };
            // The active set keeps its table until the next swap, which gives it the next
            // collection sequence: its counters stay until the batcher has folded that set.
            queue.release_metric_counters(id, metrics.swaps_done().saturating_add(1));
            registry.free.push((gone.slot, Some(metrics.swaps_done())));
            registry
                .retiring
                .insert(id, (gone.slot, metrics.swaps_done()));
            // The name's count follows its encodings; the last one frees the name.
            if let Some(entry) = registry.names.get_mut(&gone.name) {
                entry.2 = entry.2.saturating_sub(1);
                if entry.2 == 0 {
                    registry.names.remove(&gone.name);
                }
            }
        }
    }

    /// Adds a capture's metric outputs, on the caller's thread with the GIL held, with no Python
    /// call and no allocation for any supported attribute count. Returns how many of the
    /// capture's actions it handled (added, or counted `invalid_measurement`), so the caller
    /// knows whether anything is left for Python.
    ///
    /// # Safety
    /// The caller is the outputs' one writer for the whole call (CPython: the interpreter lock;
    /// Node: the main thread's proof), and `now` doesn't reach the binding map or the tables.
    pub unsafe fn add(
        &self,
        metrics: &Metrics,
        key: (u64, &str, &str),
        capture: &Captured<'_>,
        adding: bool,
        now: impl Fn() -> u64,
    ) -> usize {
        // No lock: the map is the GIL's, and the binding is retained before that access ends.
        // SAFETY: the GIL is held, per this function's contract.
        let binding =
            unsafe { self.with_bindings(|bindings| bindings.get(key.0, key.1, key.2).cloned()) };
        let Some(binding) = binding else {
            return 0;
        };
        let mut handled = 0usize;
        for (path, state, _, _) in capture.actions {
            let Some(action) = binding.actions.iter().find(|action| action.path == *path) else {
                continue;
            };
            handled = handled.saturating_add(1);
            if !adding {
                // Metrics stopped for this owner: handled, so Python is not called, and the
                // caller counts it.
                continue;
            }
            let added = match *state {
                // SAFETY: the GIL is held, per this function's contract.
                "run" => Self::measure(action, capture, |value, values| unsafe {
                    metrics.add(action.slot, values, value, &now)
                }),
                // A missing or negative amount: nothing is added, and it is counted.
                "invalid_measurement" | "suppressed" => None,
                // The metric's own condition was false or unknown: no measurement at all.
                _ => continue,
            };
            if added.is_none() {
                // SAFETY: as above.
                unsafe { metrics.count_invalid(action.slot) };
            }
        }
        handled
    }

    /// `register` for the sole owner of these outputs and their tables: `&mut` on both proves
    /// nothing else touches them while it runs.
    pub fn register_owned(
        &mut self,
        metrics: &mut Metrics,
        queue: &dyn MetricCounters,
        key: Key,
        prepared: Vec<PreparedMetric>,
    ) -> Registered {
        // SAFETY: exclusive borrows of the outputs and the tables: no other holder exists.
        unsafe { self.register(metrics, queue, key, prepared) }
    }

    /// `unregister` for the sole owner, as `register_owned`.
    pub fn unregister_owned(
        &mut self,
        metrics: &mut Metrics,
        queue: &dyn MetricCounters,
        key: &Key,
    ) {
        // SAFETY: as `register_owned`.
        unsafe { self.unregister(metrics, queue, key) }
    }

    /// `register` for a caller holding the one-writer proof (Node's main thread), whose contract
    /// makes it the only caller of these outputs and `metrics`.
    pub fn register_as<W: OneWriter>(
        &self,
        _writer: W,
        metrics: &Metrics,
        queue: &dyn MetricCounters,
        key: Key,
        prepared: Vec<PreparedMetric>,
    ) -> Registered {
        // SAFETY: the proof makes its holder the one writer every holder of these is.
        unsafe { self.register(metrics, queue, key, prepared) }
    }

    /// `unregister` for a caller holding the one-writer proof.
    pub fn unregister_as<W: OneWriter>(
        &self,
        _writer: W,
        metrics: &Metrics,
        queue: &dyn MetricCounters,
        key: &Key,
    ) {
        // SAFETY: as `register_as`.
        unsafe { self.unregister(metrics, queue, key) }
    }

    /// `add` for a caller holding the one-writer proof. `now_unix` is read before the call, so
    /// no caller code runs while a table is borrowed.
    pub fn add_as<W: OneWriter>(
        &self,
        _writer: W,
        metrics: &Metrics,
        key: (u64, &str, &str),
        capture: &Captured<'_>,
        now_unix: u64,
    ) -> usize {
        // SAFETY: as `register_as`; the clock is a value, so nothing reenters the tables.
        unsafe { self.add(metrics, key, capture, true, move || now_unix) }
    }

    /// Installs the built-in self-metrics, once, when the tables are made: each in its own slot,
    /// its name reserved, its counters held like any instrument's.
    ///
    /// # Safety
    /// The caller is the one writer (CPython: it holds the interpreter lock).
    pub unsafe fn install_builtins_unchecked(&self, metrics: &Metrics, queue: &dyn MetricCounters) {
        let (Ok(mut registry), Ok(mut own)) = (self.registry.lock(), self.self_metrics.lock())
        else {
            return;
        };
        if !own.slots.is_empty() {
            return;
        }
        for definition in struct_observation_codec::format2::metrics::all() {
            let Some(slot) = registry.take_free(metrics.swaps_done()).or_else(|| {
                let slot = registry.next;
                (slot < MAX_INSTRUMENTS).then(|| {
                    registry.next = slot.saturating_add(1);
                    slot
                })
            }) else {
                return;
            };
            let instrument = Arc::new(Instrument {
                kind: Kind::Counter,
                self_metric: true,
                encoding_id: definition.encoding_id(),
                definition: Some(Arc::new(definition.clone())),
                masked: Box::new([]),
            });
            // SAFETY: the caller is the one writer, per this function's contract.
            if !unsafe { metrics.install(slot, instrument) } {
                registry.free.push((slot, None));
                continue;
            }
            queue.hold_metric_counters(definition.encoding_id());
            registry.names.insert(
                definition.name().to_owned(),
                (Kind::Counter, definition.unit().to_owned(), 1),
            );
            own.slots.push((definition.name(), slot));
        }
    }

    /// The controller's report of the SDK's own cumulative counters, by built-in name and
    /// attributes: what each grew by since its last report is added to its series. An unknown
    /// name or attribute is left out; a counter that went back (a reset) adds its whole value.
    ///
    /// # Safety
    /// The caller is the one writer (CPython: it holds the interpreter lock).
    pub unsafe fn report_unchecked(&self, metrics: &Metrics, entries: &[SelfMetricEntry]) {
        let Ok(mut own) = self.self_metrics.lock() else {
            return;
        };
        let SelfMetrics { slots, last } = &mut *own;
        for (name, attributes, value) in entries {
            let Some(&(builtin, slot)) = slots.iter().find(|(known, _)| *known == name) else {
                continue;
            };
            let Some(definition) = struct_observation_codec::format2::metrics::named(builtin)
            else {
                continue;
            };
            if attributes
                .iter()
                .any(|(key, _)| !definition.fields().iter().any(|(field, _)| field == key))
            {
                continue;
            }
            // In the definition's field order; an absent one (no `error.type`) is sent `missing`.
            let values: Vec<String> = definition
                .fields()
                .iter()
                .map(|(field, _)| {
                    attributes
                        .iter()
                        .find(|(key, _)| key == field)
                        .map(|(_, value)| value.clone())
                        .unwrap_or_default()
                })
                .collect();
            let previous = last.insert((builtin, values.clone()), *value).unwrap_or(0);
            let grown = if *value >= previous {
                value.saturating_sub(previous)
            } else {
                *value
            };
            if grown == 0 {
                continue;
            }
            let key: Vec<Value<'_>> = values.iter().map(|value| Value::Str(value)).collect();
            let amount = Num::Int(i64::try_from(grown).unwrap_or(i64::MAX));
            // SAFETY: the caller is the one writer, per this function's contract.
            let _: Added = unsafe { metrics.add(slot, &key, amount, super::table::unix_now) };
        }
    }

    /// Calls `add` with the measurement's value and key values, or returns `None` when the value
    /// is not a number or an attribute field was not captured as its type (today's rule: the
    /// measurement adds nothing). The key is built on the stack, never allocated.
    fn measure<R>(
        action: &Action,
        capture: &Captured<'_>,
        add: impl FnOnce(Num, &[Value<'_>]) -> R,
    ) -> Option<R> {
        let field = |key: &str| {
            capture
                .fields
                .iter()
                .find(|(name, _)| name == key)
                .and_then(|(_, value)| value.value())
        };
        let value = match &action.value {
            Source::Literal(value) => *value,
            Source::Field(key) => match field(key)? {
                SafeValue::Int(value) => Num::Int(*value),
                SafeValue::Float(value) => Num::Float(value.get()),
                _ => return None,
            },
        };
        if action.attributes.len() <= INLINE_KEY {
            let mut key = [Value::Bool(false); INLINE_KEY];
            let values = Self::fill(action, &field, &mut key)?;
            Some(add(value, values))
        } else {
            let mut key = [Value::Bool(false); WIDE_KEY];
            let values = Self::fill(action, &field, &mut key)?;
            Some(add(value, values))
        }
    }

    /// The action's key values, written into `key` in attribute order.
    fn fill<'c, 'k>(
        action: &Action,
        field: &impl Fn(&str) -> Option<&'c SafeValue>,
        key: &'k mut [Value<'c>],
    ) -> Option<&'k [Value<'c>]> {
        for (index, (name, kind)) in action.attributes.iter().enumerate() {
            let value = match (field(name)?, kind) {
                (SafeValue::Int(value), ValueType::Int) => Value::Int(*value),
                (SafeValue::Float(value), ValueType::Float) => Value::Float(value.get()),
                (SafeValue::Bool(value), ValueType::Bool) => Value::Bool(*value),
                (SafeValue::Str(value), ValueType::String) => Value::Str(value),
                _ => return None,
            };
            *key.get_mut(index)? = value;
        }
        key.get(..action.attributes.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha(text: &str) -> String {
        struct_observation_codec::MetricDefinition::from_json(text.as_bytes())
            .map(|definition| definition.encoding_id_hex())
            .unwrap_or_default()
    }

    const COUNTER: &str = r#"{"fields":[{"name":"route","type":"string"}],"instrument":"counter","kind":"metric","monotonic":true,"name":"calls","static":[],"temporality":"delta","unit":"1","version":1}"#;

    fn item<'a>(path: &str, id: &str, definition: &'a str) -> OutputEncoding<'a> {
        OutputEncoding {
            path: path.into(),
            id: id.into(),
            definition: definition.into(),
        }
    }

    #[test]
    fn a_rule_reads_its_own_capture_and_a_point_its_bare_fields() {
        assert_eq!(capture_key("/emit/metrics/0", "route"), "route");
        assert_eq!(
            capture_key("/on/2/emit/metrics/1", "rows"),
            "/on/2/capture/rows"
        );
        let definition = serde_json::json!({
            "emit": {"metrics": [{"value": 1}]},
            "on": [{}, {"emit": {"metrics": [{"value": 2}, {"value": 3}]}}],
        });
        assert_eq!(
            metric_node(&definition, "/emit/metrics/0").unwrap()["value"],
            1
        );
        assert_eq!(
            metric_node(&definition, "/on/1/emit/metrics/1").unwrap()["value"],
            3
        );
        assert!(metric_node(&definition, "/on/0/emit/metrics/0").is_none());
        assert!(metric_node(&definition, "/emit/event").is_none());
    }

    #[test]
    fn a_metric_is_prepared_from_its_record_only_under_its_own_encoding() {
        let record = serde_json::json!({
            "kind": "definition",
            "artifact": {"definition": {"emit": {"metrics": [
                {"type": "counter", "name": "Calls", "unit": "1", "value": {"field": "n"},
                 "attributes": {"route": {"field": "path"}}}
            ]}}},
        })
        .to_string();
        let good = item("/emit/metrics/0", &sha(COUNTER), COUNTER);
        let [prepared] = prepare(record.as_bytes(), std::slice::from_ref(&good), &|_| false)
            .try_into()
            .unwrap();
        assert_eq!(prepared.value, Source::Field("n".into()));
        assert_eq!(
            &*prepared.attributes,
            &[("path".to_owned(), ValueType::String)]
        );
        assert!(prepared.instrument.masked.is_empty());
        assert_eq!(prepared.instrument.kind, Kind::Counter);
        assert_eq!(prepared.name, "calls");
        // An ID that is not the definition's, an event path, or a definition naming an attribute
        // the metric does not have: nothing prepared.
        assert!(prepare(
            record.as_bytes(),
            &[item("/emit/metrics/0", &"0".repeat(64), COUNTER)],
            &|_| false
        )
        .is_empty());
        assert!(prepare(
            record.as_bytes(),
            &[item("/emit/event", &sha(COUNTER), COUNTER)],
            &|_| false
        )
        .is_empty());
        let other = COUNTER.replace("\"route\"", "\"other\"");
        assert!(prepare(
            record.as_bytes(),
            &[item("/emit/metrics/0", &sha(&other), &other)],
            &|_| false
        )
        .is_empty());
    }

    #[test]
    fn redacted_metric_labels_are_dropped_from_key_and_static_matches_refuse() {
        let with_two = r#"{"fields":[{"name":"password","type":"string"},{"name":"route","type":"string"}],"instrument":"counter","kind":"metric","monotonic":true,"name":"calls","static":[{"name":"region","type":"string","value":"eu"}],"temporality":"delta","unit":"1","version":1}"#;
        let record = serde_json::json!({
            "kind": "definition",
            "artifact": {"definition": {"emit": {"metrics": [
                {"type": "counter", "name": "Calls", "unit": "1", "value": 1,
                 "attributes": {"password": {"field": "secret"}, "route": {"field": "path"}, "region": "eu"}}
            ]}}},
        })
        .to_string();
        let good = item("/emit/metrics/0", &sha(with_two), with_two);

        let [prepared] = prepare(record.as_bytes(), std::slice::from_ref(&good), &|key| {
            key == "password"
        })
        .try_into()
        .unwrap();
        assert_eq!(
            &*prepared.attributes,
            &[("path".to_owned(), ValueType::String)]
        );
        assert_eq!(&*prepared.instrument.masked, &[true, false]);

        // A matching static attribute has no per-point slot and refuses the metric.
        assert!(
            prepare(record.as_bytes(), std::slice::from_ref(&good), &|key| key
                == "region",)
            .is_empty()
        );
    }

    #[test]
    fn masked_metric_points_merge_series_and_encode_redacted_state() {
        use std::collections::VecDeque;
        use struct_observation_codec::format2::{
            decode_metric_point, parse, BatchEncoder, BatchHeader, FieldState, FieldValue,
            RecordKind, Scope, Trailer,
        };

        let def_json = r#"{"fields":[{"name":"password","type":"string"},{"name":"route","type":"string"}],"instrument":"counter","kind":"metric","monotonic":true,"name":"calls","static":[],"temporality":"delta","unit":"1","version":1}"#;
        let record = serde_json::json!({
            "kind": "definition",
            "artifact": {"definition": {"emit": {"metrics": [
                {"type": "counter", "name": "Calls", "unit": "1", "value": 1,
                 "attributes": {"password": {"field": "secret"}, "route": {"field": "path"}}}
            ]}}},
        })
        .to_string();
        let good = item("/emit/metrics/0", &sha(def_json), def_json);
        let [prepared] = prepare(record.as_bytes(), &[good], &|key| key == "password")
            .try_into()
            .unwrap();
        assert_eq!(
            &*prepared.attributes,
            &[("path".to_owned(), ValueType::String)]
        );
        assert_eq!(&*prepared.instrument.masked, &[true, false]);

        let metrics = Metrics::new(crate::generation::current(), 1_000, 1);
        // SAFETY: sole thread touching `metrics` in this test.
        unsafe {
            assert!(metrics.install(0, Arc::clone(&prepared.instrument)));
            // Only the unmasked label enters the table key; distinct secrets merge into one series.
            assert_eq!(
                metrics.add(0, &[Value::Str("/pay")], Num::Int(1), || 100),
                Added::New
            );
            assert_eq!(
                metrics.add(0, &[Value::Str("/pay")], Num::Int(1), || 200),
                Added::Existing
            );
        }
        metrics.provision();
        // SAFETY: sole thread touching `metrics` in this test.
        assert!(unsafe { metrics.tick(2_000, 1_000_000_000, true) }.swapped);
        let collected = metrics.take_collected().expect("collected");
        let mut folder = super::super::fold::Folder::default();
        let mut pending: VecDeque<_> = folder.fold(&collected).into();
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].value,
            super::super::fold::PointValue::Sum(Num::Int(2))
        );

        let header = BatchHeader {
            stream_id: [1; 16],
            sequence: 1,
            seed: [2; 16],
            base_time_ns: 1_000,
            resource: &[],
            resource_schema_url: "",
            scope: Scope {
                name: "struct.capture",
                ..Scope::default()
            },
        };
        let encoder = BatchEncoder::new(&header).unwrap();
        let encoded = super::super::encode::encode(encoder, &mut pending, &Trailer::default());
        assert_eq!(encoded.taken, 1);
        assert_eq!(encoded.dropped, 0);
        let body = encoded.body.expect("batch bytes");

        let batch = parse(&body).unwrap();
        assert_eq!(batch.records.len(), 1);
        assert_eq!(batch.records[0].kind, RecordKind::MetricPoint);
        let decoded = decode_metric_point(&batch, batch.records[0].body).unwrap();
        assert_eq!(
            decoded.attributes,
            vec![
                FieldValue::Unusable(FieldState::Redacted),
                FieldValue::Value(Value::Str("/pay")),
            ]
        );
        // Consumer OTLP rebuild accepts the point and skips the redacted attribute.
        let rebuilt =
            super::super::encode::rebuild_metrics(&body, &[def_json.as_bytes().to_vec()]).unwrap();
        assert_eq!(rebuilt.points, 1);
        assert_eq!(rebuilt.requests.len(), 1);
    }
}
