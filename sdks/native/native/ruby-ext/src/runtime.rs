//! `StructSDK::Native::Runtime` and `StructSDK::Native::Plan`: one compact event queue and its
//! Rust delivery per worker process, and one prepared event output per Ruby binding.
//!
//! Ruby keeps everything that decides *whether* to record: hooks, bindings, liveness, the
//! worker lifecycle. A call here records one event that Ruby already decided to record, or
//! refuses and counts it. An SDK failure answers `nil` or `false`; only a Ruby interrupt
//! (`Thread#raise`, `Thread#kill`, a raising trap handler) is raised again: `fence_wait` and
//! `trust_wait` raise one that arrived while they waited once they hold the VM lock again, and
//! `finish` one that arrived during its wait after its cleanup.

use std::cell::RefCell;
use std::os::raw::c_void;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;

use magnus::{
    prelude::*, rb_sys::AsRawValue, Error, Float, Integer, Module, RArray, RHash, RModule, RString,
    Ruby, TryConvert, Value,
};
use rb_sys::VALUE;
use serde_json::Value as Json;
use struct_capture_core::{
    Evaluator, FieldId, FieldPlan, FieldValue, ReadExpr, ReadLimits, ReadPath, Root, ScalarType,
    Step, TriggerInputs, TriggerPlan, TriggerScratch,
};
use struct_delivery_core::delivery::host_trust::HostTrust;
use struct_delivery_core::delivery::{http, retry::Policy, status, Delivery};
use struct_delivery_core::event_queue::{EventQueue, Limits, PlanSlot, RingSource};
use struct_observation_core::event_budget::Budget;
use struct_observation_core::event_compact::{
    CompactPlan, CompactResource, EncodingAllowance, PlanSource,
};
use struct_observation_core::guard::contain;

use crate::access::{Frame, RubyAccess};
use crate::writer::VmLock;

/// OpenTelemetry's default attribute limits; a compact plan needs exactly these.
const ATTRIBUTE_COUNT_LIMIT: usize = 128;
const ATTRIBUTE_LENGTH_LIMIT: usize = 4096;
/// Sent on every batch request, as the Python wheels send `struct-sdk-python-native`.
const USER_AGENT: &str = "struct-sdk-ruby-native";
/// One plan's encoding, at most; a larger one registers nothing (as CPython's `MAX_ENCODING_BYTES`).
const MAX_ENCODING_BYTES: usize = 2 * 64 * 1024;
/// The encodings of every compact plan alive in a runtime: registered plans, and replaced ones
/// that queued records still hold. Past it a registration is refused (as CPython's
/// `MAX_ENCODING_TOTAL_BYTES`).
const MAX_ENCODING_TOTAL_BYTES: usize = 8 * 1024 * 1024;

#[magnus::wrap(class = "StructSDK::Native::Runtime", free_immediately, size)]
pub(crate) struct Runtime {
    /// The fork generation this runtime was made in. In a child it refuses everything.
    armed: u64,
    queue: Arc<EventQueue>,
    delivery: Delivery,
    /// The server chains senders ask Ruby to judge.
    trust: Arc<HostTrust>,
    /// The room this runtime's plans' encodings share; a plan holds its share until it is freed.
    encodings: Arc<EncodingAllowance>,
    /// Test surface only: each setting as `create` resolved it, for `_settings`.
    #[cfg(feature = "test-surface")]
    settings: Vec<(&'static str, f64)>,
    read_limits: ReadLimits,
    /// Per-call read cache; borrowed only inside `record`, which runs no Ruby code.
    scratch: RefCell<TriggerScratch>,
}

/// A runtime collected without `close`/`finish` stops its ring keeper and drops what it still
/// queues, as `finish` would; a `Plan` that outlives it keeps the queue's memory but nothing runs.
/// Ruby frees it during GC with the VM lock held, which `abandon` needs; nothing here waits.
impl Drop for Runtime {
    fn drop(&mut self) {
        if self.live() {
            let _ = contain(|| {
                self.queue.close();
                self.queue.abandon();
            });
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Start,
    Return,
    Snapshot,
}

#[magnus::wrap(class = "StructSDK::Native::Plan", free_immediately, size)]
pub(crate) struct Plan {
    queue: Arc<EventQueue>,
    kind: Kind,
    definition: String,
    compact: Arc<CompactPlan>,
    /// Dropping it retires the plan's slot once the ring has passed its records.
    slot: PlanSlot,
    trigger: TriggerPlan,
    /// The captured field each `FieldId` holds, by name.
    fields: Vec<String>,
}

/// The longest send permission `Runtime#permit_until` grants: far above the worker's 10-second
/// lease.
const MAX_PERMIT_SECONDS: f64 = 3600.0;

fn seconds(value: f64, low: f64, high: f64) -> Duration {
    Duration::from_secs_f64(if value.is_nan() {
        high
    } else {
        value.clamp(low, high)
    })
}

/// A limit by name, under a Symbol key or a String key (the Symbol wins when both are set).
/// `default` when it is missing, not an Integer or a Float, or NaN.
fn limit(ruby: &Ruby, limits: RHash, key: &str, default: f64) -> f64 {
    limits
        .get(ruby.to_symbol(key))
        .or_else(|| limits.get(key))
        .and_then(number)
        .filter(|value| !value.is_nan())
        .unwrap_or(default)
}

/// An Integer or a Float as an `f64`, read without Ruby's numeric conversion (which warns for an
/// Integer past a Float's range, through `Warning.warn`): an Integer past 64 bits is an infinity
/// of its sign, which the callers clamp.
fn number(value: Value) -> Option<f64> {
    if let Some(float) = Float::from_value(value) {
        return Some(float.to_f64());
    }
    let integer = Integer::from_value(value)?;
    if let Some(small) = crate::access::integer(integer.as_raw()) {
        return Some(small as f64);
    }
    // SAFETY: a Bignum (a Fixnum always fits 64 bits); reads its sign flag, calling no method.
    Some(if unsafe { rb_sys::rb_big_sign(integer.as_raw()) } != 0 {
        f64::INFINITY
    } else {
        f64::NEG_INFINITY
    })
}

/// A whole-number limit: below 1 is `default`, above `max` (infinity too) is `max`, and a
/// fraction rounds down.
fn count(ruby: &Ruby, limits: RHash, key: &str, default: usize, max: usize) -> usize {
    let value = limit(ruby, limits, key, default as f64);
    if value >= 1.0 {
        (value as usize).min(max)
    } else {
        default
    }
}

// Arguments are read only as the exact kinds they must be (`from_value`), never converted:
// `try_convert` would call a `to_str`, `to_ary`, `to_hash` or `to_int` method, running Ruby code
// that could change the input or collect while Rust still holds a value read from it. Each value is
// turned into an owned Rust value while it is on the stack, where Ruby's GC sees and pins it.

/// A String's text (a subclass's too), or `None`.
fn string(value: Value) -> Option<String> {
    RString::from_value(value)?.to_string().ok()
}

/// `[[key, value], ...]` with String keys, each value converted by `value` as it is read.
fn pairs<T>(array: Value, value: impl Fn(Value) -> Option<T>) -> Option<Vec<(String, T)>> {
    let array = RArray::from_value(array)?;
    let mut out = Vec::with_capacity(array.len());
    for item in array {
        let pair = RArray::from_value(item)?;
        if pair.len() != 2 {
            return None;
        }
        let key = string(pair.entry(0).ok()?)?;
        let converted = value(pair.entry(1).ok()?)?;
        out.push((key, converted));
    }
    Some(out)
}

fn json_scalar(value: Value) -> Option<Json> {
    if RString::from_value(value).is_some() {
        return Some(Json::String(string(value)?));
    }
    if let Some(number) = Integer::from_value(value) {
        return Some(Json::from(number.to_i64().ok()?));
    }
    None
}

impl Runtime {
    /// `Runtime.create(resource, url, headers, limits)`: `resource` is `[[key, value], ...]`
    /// with String or Integer values, `headers` `[[name, value], ...]`, `limits` a Hash with
    /// Symbol or String keys (`batch_records`, `batch_bytes`, `delay`, `max_records`, `max_bytes`,
    /// `record_bytes`, `retry_budget`, `initial_backoff`, `attempt_timeout`). `nil` when any is
    /// unusable, without a ring or random bytes, or when forks can't be detected in this process
    /// (the `pthread_atfork` handlers did not register).
    fn create(
        ruby: &Ruby,
        resource: Value,
        url: Value,
        headers: Value,
        limits: Value,
    ) -> Option<Self> {
        let resource = pairs(resource, json_scalar)?;
        let headers = pairs(headers, string)?;
        let url = string(url)?;
        let limits = RHash::from_value(limits)?;
        let queue_limits = Limits {
            record_bytes: count(ruby, limits, "record_bytes", 64 * 1024, 1 << 24),
            batch_records: count(ruby, limits, "batch_records", 512, 10_000),
            batch_bytes: count(ruby, limits, "batch_bytes", 1024 * 1024, 1 << 28),
            delay: seconds(limit(ruby, limits, "delay", 1.0), 0.0, 3600.0),
        };
        let max_records = count(ruby, limits, "max_records", 10_000, 10_000_000);
        let max_bytes = count(ruby, limits, "max_bytes", 32 * 1024 * 1024, 1 << 40);
        let budget = Arc::new(Budget::new(max_records, max_bytes));
        let policy = Policy {
            budget: seconds(limit(ruby, limits, "retry_budget", 60.0), 0.0, 3600.0),
            initial_backoff: seconds(limit(ruby, limits, "initial_backoff", 1.0), 0.001, 30.0),
            attempt_base: seconds(limit(ruby, limits, "attempt_timeout", 10.0), 0.01, 300.0),
        };
        #[cfg(feature = "test-surface")]
        let settings = vec![
            ("record_bytes", queue_limits.record_bytes as f64),
            ("batch_records", queue_limits.batch_records as f64),
            ("batch_bytes", queue_limits.batch_bytes as f64),
            ("delay", queue_limits.delay.as_secs_f64()),
            ("max_records", max_records as f64),
            ("max_bytes", max_bytes as f64),
            ("retry_budget", policy.budget.as_secs_f64()),
            ("initial_backoff", policy.initial_backoff.as_secs_f64()),
            ("attempt_timeout", policy.attempt_base.as_secs_f64()),
        ];
        contain(|| {
            if !struct_delivery_core::fork::guarded() {
                return None;
            }
            let resource = CompactResource::prepare(&resource, "")?;
            let route = http::Route::new(&url, &headers, http::COMPACT)?;
            let queue = EventQueue::new_compact(
                budget,
                queue_limits,
                resource,
                Arc::new(AtomicU64::new(0)),
                |_| {},
            )?;
            queue.connect_reader();
            let delivery = Delivery::new(Arc::new(RingSource(Arc::clone(&queue))), route, policy);
            Some(Self {
                armed: struct_delivery_core::fork::generation(),
                queue,
                delivery,
                trust: Arc::new(HostTrust::default()),
                encodings: EncodingAllowance::new(MAX_ENCODING_TOTAL_BYTES),
                #[cfg(feature = "test-surface")]
                settings,
                read_limits: ReadLimits::default(),
                scratch: RefCell::new(TriggerScratch::default()),
            })
        })
        .ok()
        .flatten()
    }

    fn live(&self) -> bool {
        self.armed == struct_delivery_core::fork::generation()
    }

    /// `routing(version, https, proxy = nil)`: a new client for the batch URL. Ruby resolves
    /// the optional HTTP proxy before calling this method. Over TLS, Ruby judges each
    /// server chain (`trust_wait`, `trust_answer`) with Net::HTTP's own OpenSSL store and name
    /// check and its security level, so the native sender trusts no chain the Ruby sender would
    /// refuse; `https` false (a
    /// test's plain `http://` receiver) builds one without TLS. Building it with the VM lock held
    /// keeps `ureq`'s read of the environment from racing Ruby's writes to `ENV`. False when no
    /// client can be built.
    fn routing(&self, args: &[Value]) -> bool {
        let [version, https, proxy @ ..] = args else {
            return false;
        };
        let Some(version) = Integer::from_value(*version).and_then(|v| v.to_u64().ok()) else {
            return false;
        };
        if !self.live() {
            return false;
        }
        let proxy = match proxy {
            [] => None,
            [value] if value.is_nil() => None,
            [value] => match string(*value) {
                Some(url) if url.starts_with("http://") => Some(url),
                _ => return false,
            },
            _ => return false,
        };
        let routing = http::Routing {
            proxy,
            ..Default::default()
        };
        contain(|| {
            let client = if https.to_bool() {
                routing.host_trusted_client(Arc::clone(&self.trust), USER_AGENT)
            } else {
                routing.client(Vec::new(), false, USER_AGENT)
            };
            let client = Arc::new(client);
            let usable = client.usable();
            self.delivery.set_routing(version, client);
            usable
        })
        .unwrap_or(false)
    }

    /// `trust_wait(seconds)`: waits, without the VM lock, up to `seconds` (at most 1) for a
    /// sender's question: `[number, host, chain]`, `chain` the server's certificates as DER
    /// Strings, server certificate first. nil on timeout, or once `finish` has ended. A sender
    /// waits `HOST_TRUST_WAIT` (2 s), or until its attempt ends if sooner, for `trust_answer`;
    /// none in time refuses its connection, or times the attempt out. An
    /// interrupt that reaches this thread meanwhile is raised on return.
    fn trust_wait(ruby: &Ruby, rb_self: &Self, wait: Value) -> Result<Option<RArray>, Error> {
        if !rb_self.live() {
            return Ok(None);
        }
        let wait = seconds(number(wait).unwrap_or(0.0), 0.0, 1.0);
        let trust = Arc::clone(&rb_self.trust);
        let (question, interrupt) =
            without_vm_lock(move || contain(|| trust.wait(wait)).unwrap_or(None));
        if let Some(interrupt) = interrupt {
            return Err(interrupt);
        }
        let Some(question) = question else {
            return Ok(None);
        };
        let chain = ruby.ary_new_capa(question.chain.len());
        for cert in &question.chain {
            chain.push(ruby.str_from_slice(cert))?;
        }
        let asked = ruby.ary_new_capa(3);
        asked.push(question.number)?;
        asked.push(ruby.str_new(&question.host))?;
        asked.push(chain)?;
        Ok(Some(asked))
    }

    /// `trust_answer(number, trusted)`: Ruby's answer to the question `trust_wait` returned.
    fn trust_answer(&self, asked: Value, trusted: bool) {
        let Some(asked) = Integer::from_value(asked).and_then(|v| v.to_u64().ok()) else {
            return;
        };
        if self.live() {
            let _ = contain(|| self.trust.answer(asked, trusted));
        }
    }

    /// `versions_refused`: handshakes refused so far because the server does not speak TLS 1.3,
    /// the only version the native client offers. Ruby then sends with its own sender.
    fn versions_refused(&self) -> u64 {
        if !self.live() {
            return 0;
        }
        contain(|| self.trust.versions_refused()).unwrap_or(0)
    }

    /// Starts the two senders, or any that could not start before. The count running.
    fn start(&self) -> usize {
        if !self.live() {
            return 0;
        }
        contain(|| self.delivery.start()).unwrap_or(0)
    }

    /// `register(spec)`: prepares one binding's event output. `nil` when it can't be prepared.
    fn register(ruby: &Ruby, rb_self: &Self, spec: Value) -> Option<Plan> {
        let _ = ruby;
        if !rb_self.live() {
            return None;
        }
        let spec = RHash::from_value(spec)?;
        let text = |key: &str| -> Option<String> { string(spec.get(key)?) };
        let kind = match text("kind")?.as_str() {
            "start" => Kind::Start,
            "return" => Kind::Return,
            "snapshot" => Kind::Snapshot,
            _ => return None,
        };
        // The source's length first, so an oversized String is refused before it is copied; the
        // text again after, as transcoding to UTF-8 can lengthen it.
        let encoding = spec
            .get("encoding")
            .and_then(RString::from_value)
            .filter(|raw| raw.len() <= MAX_ENCODING_BYTES)
            .and_then(|raw| raw.to_string().ok())
            .filter(|text| text.len() <= MAX_ENCODING_BYTES)?;
        let encoding_id = text("encoding_id")?;
        let definition = text("definition_id")?;
        let output = text("output_id")?;
        let observation = text("observation")?;
        let event_name = text("event_name")?;
        let severity = text("severity")?;
        let function = text("function")?;
        let file = text("file")?;
        let line = Integer::from_value(spec.get("line")?)?.to_u64().ok()?;
        let attributes = pairs(spec.get("attributes")?, |field| {
            Some(serde_json::json!({ "field": string(field)? }))
        })?;
        let mut reads: Vec<ReadPath> = Vec::new();
        let mut fields: Vec<String> = Vec::new();
        let mut plans: Vec<FieldPlan> = Vec::new();
        for read in RArray::from_value(spec.get("reads")?)? {
            let read = RArray::from_value(read)?;
            if read.len() != 3 {
                return None;
            }
            let field = string(read.entry(0).ok()?)?;
            let ty = match string(read.entry(1).ok()?)?.as_str() {
                "int" => ScalarType::Int,
                "bool" => ScalarType::Bool,
                "float" => ScalarType::Float,
                "string" => ScalarType::String,
                _ => return None,
            };
            let root_value: Value = read.entry(2).ok()?;
            let root = match (kind, Integer::from_value(root_value)) {
                (Kind::Start | Kind::Snapshot, Some(index)) => Root::Binding(index.to_u32().ok()?),
                (Kind::Return, None) if string(root_value)? == "result" => Root::Result,
                _ => return None,
            };
            let path = ReadPath {
                root,
                steps: Box::<[Step]>::default(),
            };
            let id = match reads.iter().position(|known| *known == path) {
                Some(id) => id,
                None => {
                    reads.push(path);
                    reads.len().checked_sub(1)?
                }
            };
            if fields.contains(&field) {
                return None;
            }
            fields.push(field);
            plans.push(FieldPlan {
                read: ReadExpr::Path(struct_capture_core::ReadId(u16::try_from(id).ok()?)),
                ty,
            });
        }
        let code = [
            ("code.function.name".to_owned(), Json::String(function)),
            ("code.file.path".to_owned(), Json::String(file)),
            ("code.line.number".to_owned(), Json::from(line)),
        ];
        contain(|| {
            let trigger =
                TriggerPlan::new(reads, plans, None, Vec::new(), &rb_self.read_limits).ok()?;
            let source = PlanSource {
                observation: &observation,
                definition_id: &definition,
                output: &output,
                prefix: "",
                name: &event_name,
                severity: &severity,
                attributes: &attributes,
                code: &code,
                redacted: &|_| false,
                count_limit: ATTRIBUTE_COUNT_LIMIT,
                length_limit: ATTRIBUTE_LENGTH_LIMIT,
                encoding_id: &encoding_id,
                encoding: encoding.as_bytes(),
            };
            let plan = CompactPlan::prepare(&source, rb_self.queue.compact_resource())?;
            // Plans whose bindings are gone and whose records were all sent give their room back
            // here, before a registration that needs it. Holding the VM lock, this skips a batcher
            // that holds the plan table (it frees them itself) rather than wait for it.
            if !rb_self.encodings.has_room(encoding.len()) || rb_self.queue.plan_slots_full() {
                rb_self.queue.collect_retired_plans(false);
            }
            let compact = rb_self.encodings.admit(plan, encoding.len())?;
            let slot = rb_self.queue.register_plan(Arc::clone(&compact))?;
            Some(Plan {
                queue: Arc::clone(&rb_self.queue),
                kind,
                definition,
                compact,
                slot,
                trigger,
                fields,
            })
        })
        .ok()
        .flatten()
    }

    /// `record(plan, overlay, revision, value)`: one event. `value` is the argument Array for
    /// a start, the worker's flattened Array for a snapshot, or the produced value for a
    /// return. True once the queue handled it (admitted or counted).
    fn record(
        ruby: &Ruby,
        rb_self: &Self,
        plan: Value,
        overlay: Value,
        revision: Value,
        value: Value,
    ) -> bool {
        Self::record_value(ruby, rb_self, plan, overlay, revision, value, None)
    }

    fn record_captured(
        ruby: &Ruby,
        rb_self: &Self,
        plan: Value,
        overlay: Value,
        revision: Value,
        value: Value,
        timestamp_ns: Value,
    ) -> bool {
        let Some(timestamp_ns) =
            Integer::from_value(timestamp_ns).and_then(|time| time.to_u64().ok())
        else {
            return false;
        };
        Self::record_value(
            ruby,
            rb_self,
            plan,
            overlay,
            revision,
            value,
            Some(timestamp_ns),
        )
    }

    fn record_value(
        ruby: &Ruby,
        rb_self: &Self,
        plan: Value,
        overlay: Value,
        revision: Value,
        value: Value,
        timestamp_ns: Option<u64>,
    ) -> bool {
        // A typed-data check, which calls no method; anything but a `Plan` answers false.
        let Ok(plan) = <&Plan>::try_convert(plan) else {
            return false;
        };
        let Some(revision) = Integer::from_value(revision).and_then(|r| r.to_u64().ok()) else {
            return false;
        };
        let overlay = match RString::from_value(overlay) {
            Some(text) => Some(text),
            None if overlay.is_nil() => None,
            None => return false,
        };
        if !rb_self.live() || !Arc::ptr_eq(&rb_self.queue, &plan.queue) {
            return false;
        }
        let writer = VmLock::held(ruby);
        let overlay = match &overlay {
            None => None,
            // SAFETY: the string is this call's argument; nothing changes it while the call runs
            // Rust code only, and the borrow ends before the call returns.
            Some(text) => match unsafe { text.as_str() } {
                Ok(text) => Some(text),
                Err(_) => return false,
            },
        };
        let frame = match plan.kind {
            Kind::Start | Kind::Snapshot => match RArray::from_value(value) {
                Some(arguments) if arguments.is_kind_of(ruby.class_array()) => {
                    Frame::Arguments(arguments.as_raw())
                }
                _ => return false,
            },
            Kind::Return => Frame::Returned(value.as_raw()),
        };
        let Ok(mut scratch) = rb_self.scratch.try_borrow_mut() else {
            return false;
        };
        contain(|| {
            // SAFETY: this call holds the VM lock on the main Ractor (a method of a non-Ractor-safe
            // extension), and every value in `frame` is one of its own arguments.
            let mut access = unsafe { RubyAccess::new(frame) };
            let values: Vec<FieldValue> = {
                let mut evaluator = Evaluator::new(
                    &plan.trigger,
                    &mut access,
                    TriggerInputs::default(),
                    &rb_self.read_limits,
                    &mut scratch,
                );
                (0..plan.fields.len())
                    .map(|id| evaluator.field(FieldId(id as u16)).clone())
                    .collect()
            };
            scratch.clear();
            let find = |name: &str| plan.fields.iter().position(|field| field == name);
            let record = plan.compact.capture_cut(
                &plan.definition,
                overlay,
                revision,
                (0, 0, 0, None),
                |name| {
                    let value = values.get(find(name)?)?;
                    Some(value.value().ok_or_else(|| {
                        value
                            .issue()
                            .unwrap_or(struct_capture_core::ValueIssue::BlockedRead)
                    }))
                },
                |name| values.get(find(name)?)?.long_text(),
            );
            match record {
                Some(record) => {
                    let record = match timestamp_ns {
                        Some(timestamp_ns) => record.with_capture_time(timestamp_ns),
                        None => record,
                    };
                    rb_self.queue.offer_compact_as(
                        writer,
                        &record,
                        plan.slot.slot(),
                        &plan.compact,
                    );
                    true
                }
                None => {
                    rb_self.queue.refuse_for(&plan.compact, "snapshot_failed");
                    true
                }
            }
        })
        .unwrap_or(false)
    }

    /// Counters by cause, and the queue's and delivery's state, as a Hash of String to Integer.
    fn stats(ruby: &Ruby, rb_self: &Self) -> RHash {
        let hash = ruby.hash_new();
        if !rb_self.live() {
            return hash;
        }
        if let Ok(stats) = contain(|| rb_self.queue.stats()) {
            for (key, value) in stats {
                let _ = hash.aset(key, value);
            }
        }
        let _ = hash.aset("compact_encoding_bytes", rb_self.encodings.held());
        if let Ok(delivery) = contain(|| rb_self.delivery.stats()) {
            #[cfg(feature = "test-surface")]
            let _ = hash.aset("delivery.acceptance_unknown", delivery.acceptance_unknown);
            for (key, value) in delivery.counters {
                let _ = hash.aset(format!("delivery.{key}"), value);
            }
            for (outcome, cause, count) in delivery.outcomes {
                let key = if cause.is_empty() {
                    format!("delivery.{outcome}")
                } else {
                    format!("delivery.{outcome}.{cause}")
                };
                let _ = hash.aset(key, count);
            }
        }
        hash
    }

    /// What the configuration request reports about delivery (the `X-Struct-Delivery` header),
    /// from the same read the Python SDK makes: `ok_age`, `failure`, `failure_age`, `probe`
    /// when known, and `refused`, the records refused at admission by reason.
    fn delivery_status(ruby: &Ruby, rb_self: &Self) -> RHash {
        let hash = ruby.hash_new();
        if !rb_self.live() {
            return hash;
        }
        let tick = AtomicU64::new(0);
        let Ok(status) =
            contain(|| status::status(&tick, None, Some(&rb_self.delivery), Some(&rb_self.queue)))
        else {
            return hash;
        };
        if let Some(senders) = status.senders {
            if let Some(age) = senders.ok_age {
                let _ = hash.aset("ok_age", age);
            }
            if let Some(age) = senders.failure_age {
                let _ = hash.aset("failure_age", age);
            }
            if let Some(failure) = senders.failure {
                let _ = hash.aset("failure", failure);
            }
            if let Some(probe) = senders.probe {
                let _ = hash.aset("probe", probe);
            }
        }
        let refused = ruby.hash_new();
        for (cause, count) in status.refused {
            let _ = refused.aset(cause, count);
        }
        let _ = hash.aset("refused", refused);
        hash
    }

    /// `withdraw`: what Ruby recorded so far is no longer approved (a stop, a replacement or
    /// withdrawal of its configuration, or a lapsed lease). Nothing recorded before this call
    /// is sent: what is queued settles `retired`, and so does a batch a sender holds, before its
    /// next attempt. A request already on the wire is not recalled.
    fn withdraw(&self) {
        if self.live() {
            let _ = contain(|| self.queue.withdraw());
        }
    }

    /// `permit_until(deadline)`: batches may be sent until `deadline`, in seconds on the clock
    /// that counts system suspend (`Process::CLOCK_BOOTTIME` on Linux, Ruby's own lease clock),
    /// Ruby's lease on its configuration. An absolute end, so a pause between Ruby's reading and
    /// this call does not lengthen it. Each call replaces the last. Anything but a positive
    /// Integer or Float (`nil`, a negative, NaN) permits nothing, and no end is later than
    /// `MAX_PERMIT_SECONDS` from now.
    fn permit_until(&self, deadline: Value) {
        if !self.live() {
            return;
        }
        let until = number(deadline)
            .filter(|s| s.is_finite() && *s > 0.0)
            .map_or(0, |s| (s * 1e9).min(u64::MAX as f64) as u64);
        let cap = seconds(MAX_PERMIT_SECONDS, 0.0, MAX_PERMIT_SECONDS);
        let _ = contain(|| self.queue.permit_until(until, cap));
    }

    /// `fence_on(bool)`: while true, each event batch's first write waits for Ruby's answer to
    /// `fence_wait` (`fence_answer`), and one not answered within `FENCE_WAIT` (2 s) is retired;
    /// one the attempt's end cuts short times the attempt out, and the batch is retried.
    fn fence_on(&self, on: bool) {
        if self.live() {
            let _ = contain(|| self.queue.fence_on(on));
        }
    }

    /// `fence_wait(seconds)`: waits, without the VM lock, up to `seconds` (at most 1) for a
    /// sender's question. The Integer that `fence_answer` takes, or nil on timeout or once
    /// `finish` ends the drain. An interrupt that reaches this thread meanwhile is raised on
    /// return.
    fn fence_wait(&self, wait: Value) -> Result<Option<u64>, Error> {
        if !self.live() {
            return Ok(None);
        }
        let wait = seconds(number(wait).unwrap_or(0.0), 0.0, 1.0);
        let queue = Arc::clone(&self.queue);
        let (asked, interrupt) =
            without_vm_lock(move || contain(|| queue.fence_wait(wait)).unwrap_or(None));
        interrupt.map_or(Ok(asked), Err)
    }

    /// `fence_answer(asked, allowed)`: Ruby's answer to every question up to `asked`, a
    /// non-negative Integer as `fence_wait` returned it; anything else is ignored, never
    /// converted. Ruby withdraws before it refuses.
    fn fence_answer(&self, asked: Value, allowed: bool) {
        let Some(asked) = Integer::from_value(asked).and_then(|v| v.to_u64().ok()) else {
            return;
        };
        if self.live() {
            let _ = contain(|| self.queue.fence_answer(asked, allowed));
        }
    }

    /// Shutdown's first half: admits nothing more, and what is queued is still sent until
    /// `timeout` seconds from now.
    fn close(&self, timeout: Value) {
        // An Integer or a Float; anything else closes at once.
        let timeout = number(timeout).unwrap_or(0.0);
        if self.live() {
            let _ = contain(|| {
                self.queue.close();
                self.delivery.close(seconds(timeout, 0.0, 3600.0));
            });
        }
    }

    /// Shutdown's second half: waits, without the VM lock, until the senders end or the
    /// deadline `close` set, then gives up on what they still hold. True if they ended.
    /// Afterwards, with the VM lock held again, what is still queued is dropped and counted
    /// `shutdown_abandoned` (a batch a sender still holds stays that sender's to count), and the
    /// routing client is released, so its connection pool closes once no sender holds it.
    /// A `Thread#raise`, `Thread#kill` or raising trap handler that reaches this thread meanwhile
    /// is raised only after all of that is done.
    fn finish(&self) -> Result<bool, Error> {
        if !self.live() {
            return Ok(true);
        }
        let delivery: *const Delivery = &self.delivery;
        let (ended, interrupt) = without_vm_lock(|| {
            // SAFETY: `self` outlives this call; the closure runs before it returns.
            contain(|| unsafe { &*delivery }.finish()).unwrap_or(false)
        });
        let _ = contain(|| {
            self.queue.abandon();
            self.delivery.release_routing();
            self.trust.close();
        });
        interrupt.map_or(Ok(ended), Err)
    }

    /// Test surface only: each setting as `create` resolved it, seconds as a Float.
    #[cfg(feature = "test-surface")]
    fn settings(ruby: &Ruby, rb_self: &Self) -> RHash {
        let hash = ruby.hash_new();
        for (key, value) in &rb_self.settings {
            let _ = hash.aset(*key, *value);
        }
        hash
    }

    /// The worker's periodic tick: gives spare ring headroom left from a burst back toward the
    /// quiet target. It needs the one-writer proof, so delivery threads never call it.
    fn tick(ruby: &Ruby, rb_self: &Self) {
        if rb_self.live() {
            let writer = VmLock::held(ruby);
            let _ = contain(|| rb_self.queue.retire_as(writer));
        }
    }
}

/// Runs `body` once with the VM lock released, so other Ruby threads keep running while Rust
/// waits. `body` touches no Ruby object. Ruby handles this thread's pending interrupts
/// (`Thread#raise`, `Thread#kill`, a raising trap handler) as it releases and retakes the lock:
/// each is caught here rather than unwinding through Rust, and one caught before `body` ran is
/// followed by another try. Returns `body`'s result and the first interrupt caught, which the
/// caller raises once its own work is done.
fn without_vm_lock<F: FnOnce() -> T, T>(body: F) -> (T, Option<Error>) {
    struct Call<F, T> {
        body: Option<F>,
        result: Option<T>,
    }
    unsafe extern "C" fn run<F: FnOnce() -> T, T>(data: *mut c_void) -> *mut c_void {
        // SAFETY: `data` is the `Call` below, alive until `rb_thread_call_without_gvl` returns.
        let call = unsafe { &mut *data.cast::<Call<F, T>>() };
        if let Some(body) = call.body.take() {
            call.result = Some(body());
        }
        std::ptr::null_mut()
    }
    let mut call = Call {
        body: Some(body),
        result: None,
    };
    let data = std::ptr::addr_of_mut!(call).cast::<c_void>();
    let mut interrupt = None;
    loop {
        let entered = magnus::rb_sys::protect(|| {
            // SAFETY: no unblocking function: the body ends by its own deadline. It runs no Ruby
            // code. `data` outlives the call.
            unsafe {
                rb_sys::rb_thread_call_without_gvl(
                    Some(run::<F, T>),
                    data,
                    None,
                    std::ptr::null_mut(),
                );
            }
            rb_sys::Qnil as VALUE
        });
        if let Err(error) = entered {
            interrupt.get_or_insert(error);
        }
        if let Some(result) = call.result.take() {
            return (result, interrupt);
        }
    }
}

impl Plan {
    /// Test surface only: the counters of the queue this plan holds, as `Runtime#stats` has them.
    #[cfg(feature = "test-surface")]
    fn queue_stats(ruby: &Ruby, rb_self: &Self) -> RHash {
        let hash = ruby.hash_new();
        if let Ok(stats) = contain(|| rb_self.queue.stats()) {
            for (key, value) in stats {
                let _ = hash.aset(key, value);
            }
        }
        hash
    }

    fn kind(&self) -> &'static str {
        match self.kind {
            Kind::Start => "start",
            Kind::Return => "return",
            Kind::Snapshot => "snapshot",
        }
    }
}

pub(crate) fn define(ruby: &Ruby, module: RModule) -> Result<(), Error> {
    let runtime = module.define_class("Runtime", ruby.class_object())?;
    runtime.undef_default_alloc_func();
    runtime.define_singleton_method("create", magnus::function!(Runtime::create, 4))?;
    runtime.define_method("routing", magnus::method!(Runtime::routing, -1))?;
    runtime.define_method("trust_wait", magnus::method!(Runtime::trust_wait, 1))?;
    runtime.define_method("trust_answer", magnus::method!(Runtime::trust_answer, 2))?;
    runtime.define_method(
        "versions_refused",
        magnus::method!(Runtime::versions_refused, 0),
    )?;
    runtime.define_method("start", magnus::method!(Runtime::start, 0))?;
    runtime.define_method("register", magnus::method!(Runtime::register, 1))?;
    runtime.define_method("record", magnus::method!(Runtime::record, 4))?;
    runtime.define_method(
        "record_captured",
        magnus::method!(Runtime::record_captured, 5),
    )?;
    runtime.define_method("stats", magnus::method!(Runtime::stats, 0))?;
    runtime.define_method(
        "delivery_status",
        magnus::method!(Runtime::delivery_status, 0),
    )?;
    runtime.define_method("withdraw", magnus::method!(Runtime::withdraw, 0))?;
    runtime.define_method("permit_until", magnus::method!(Runtime::permit_until, 1))?;
    runtime.define_method("fence_on", magnus::method!(Runtime::fence_on, 1))?;
    runtime.define_method("fence_wait", magnus::method!(Runtime::fence_wait, 1))?;
    runtime.define_method("fence_answer", magnus::method!(Runtime::fence_answer, 2))?;
    runtime.define_method("close", magnus::method!(Runtime::close, 1))?;
    runtime.define_method("finish", magnus::method!(Runtime::finish, 0))?;
    runtime.define_method("tick", magnus::method!(Runtime::tick, 0))?;
    #[cfg(feature = "test-surface")]
    runtime.define_method("_settings", magnus::method!(Runtime::settings, 0))?;
    let plan = module.define_class("Plan", ruby.class_object())?;
    plan.undef_default_alloc_func();
    plan.define_method("kind", magnus::method!(Plan::kind, 0))?;
    #[cfg(feature = "test-surface")]
    plan.define_method("_queue_stats", magnus::method!(Plan::queue_stats, 0))?;
    let _ = VALUE::default();
    Ok(())
}
