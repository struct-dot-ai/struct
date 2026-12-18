//! Compact Observation batches: `POST /v1/observations/batches`.
//!
//! A Struct SDK sends a batch of Observation events as typed values against encoding
//! definitions the server stored when the Observation was published. Ingest rebuilds the OTLP
//! logs request the batch stands for and hands it to the sink exactly as if it had arrived on
//! `/v1/logs`. SDKs never upload definitions, so for a sender with none stored the route only
//! ever refuses.
//!
//! A definition is looked up for whoever admission let in (the sender, `S`; for one
//! installation, `()`) and its encoding ID, through three layers: this replica's
//! memory, an optional cache shared between replicas ([`SharedDefinitionCache`]), then the store
//! ([`DefinitionStore`]), the source of truth. Definitions are immutable and named by the SHA-256
//! of their content, so a cached one never goes stale; text from the shared cache or the store is
//! trusted only when it hashes to the ID it was asked for.
//!
//! A definition that cannot be resolved is a fault, not a normal flow: the batch gets a
//! retryable `503` that names the condition in `x-struct-observation-error`, is never
//! acknowledged and never decoded against anything else, and is counted.

use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use struct_observation_codec::{
    decode_to_otlp, DecodeError, DecodedBatch, EncodingDefinition, Limit,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::Instant,
};
use tracing::{debug, error};

use crate::admission::Admitted;
use crate::events::Event;

pub const BATCHES_PATH: &str = "/v1/observations/batches";
/// The only request content type; gzip is `Content-Encoding`, as for OTLP.
pub const CONTENT_TYPE: &str = "application/octet-stream";
/// How the route's totals are labelled in `Telemetry totals`, and the queued record's
/// `x-struct-encoding`.
pub const TOTALS_ENCODING: &str = "compact";
/// What an Observation batch is measured as (`Measures::signal`): what the sender sent, though a
/// compact batch's record is OTLP logs.
pub const MEASURED_SIGNAL: &str = "observations";
/// Names why a batch was refused, so a sender and an alert can tell an unresolved definition
/// from ordinary overload, which answers `503` without it.
pub const ERROR_HEADER: &str = "x-struct-observation-error";

/// In-memory definitions per replica, as a weight: each entry counts its canonical JSON bytes
/// plus `ENTRY_OVERHEAD`. A typical definition is a few hundred bytes, so this holds over ten
/// thousand; at the 64 KiB a definition may be, 127. Parsed definitions take a small multiple of
/// their JSON, which keeps the cache in the low tens of MiB of a 1 GiB replica. Past it the
/// cache evicts; an evicted definition is read again from the shared cache or the store.
const MEMORY_MAX_WEIGHT: u64 = 8 * 1024 * 1024;
const ENTRY_OVERHEAD: usize = 256;
/// Fetching every definition one batch is missing: the shared cache's reads, the store's lookups
/// and the shared cache's writes together. Past it the rest count as failed lookups and the batch is
/// answered retryable.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a store lets one definition query run before it cancels the query itself (Postgres's
/// `statement_timeout`). A query is started only while this much of the batch's
/// `RESOLVE_TIMEOUT` is left ([`query_may_start`]), so the store has cancelled a stalled query by
/// the time the fetch ends, and its connection goes back to its pool clean.
pub const STATEMENT_TIMEOUT: Duration = Duration::from_secs(3);
const _: () = assert!(STATEMENT_TIMEOUT.as_millis() < RESOLVE_TIMEOUT.as_millis());
/// The shared cache's reads for one batch, in total. Whatever it has not answered by then is
/// read from the store without asking it, and the batch writes nothing to it either, so that
/// slow answers cannot use up the time in which a store's query may still start: with this and
/// `STATEMENT_TIMEOUT`, the store always has a second of the batch's limit to start queries in.
const SHARED_READ_BUDGET: Duration = Duration::from_secs(1);
/// The shared cache's writes for one batch, in total (and never past `RESOLVE_TIMEOUT`). What is
/// not written by then is not shared.
const SHARED_WRITE_BUDGET: Duration = Duration::from_secs(1);
const _: () = assert!(
    SHARED_READ_BUDGET.as_millis() + STATEMENT_TIMEOUT.as_millis() < RESOLVE_TIMEOUT.as_millis()
);
/// Batches per replica that may be fetching definitions at once. A batch that needs
/// definitions while this many slots are taken gets `503` at once instead of waiting.
///
/// A slot is taken before the first decode's gzip permit is given back and is held by the
/// task that fetches (not by the request, so a sender that hangs up does not free it early)
/// through the shared cache's reads, the store's lookups, until the store's connection is back
/// in its pool or closed, and through the shared cache's writes. The request then gets it back
/// and gives it up only once it holds a gzip permit for its second decode, or is refused.
///
/// Two things rest on it. Each slot uses at most one of the store's connections at a time, so
/// a store that shares its pool with other lookups always leaves them the rest, however slow the
/// definitions are and whatever senders do (a store sharing a pool of five leaves the others
/// three). And a batch holds no gzip permit while its definitions
/// are fetched (so slow lookups cannot refuse gzip OTLP), which means only the slot bounds what
/// such a batch holds: its body (at most 1 MiB after gunzip) and the definitions it has pinned
/// (at most `MAX_BATCH_DEFINITION_BYTES`, about 3 MiB once parsed and with their fetched text),
/// so under 10 MiB per replica.
pub const MAX_CONCURRENT_RESOLUTIONS: usize = 2;
/// How long the shared cache keeps a definition one replica read from the store. Definitions
/// never change, so this only bounds what the cache holds: an expired one is read again.
pub const SHARED_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Encoding IDs named in one warning line.
const MAX_LOGGED_IDS: usize = 8;

/// The canonical JSON of all the distinct definitions one batch names, at most. A request holds
/// (pins) every definition its batch names until it has decoded, whatever the cache evicts, so
/// this is what bounds a request's definitions in memory; the cache's own bound does not. Real
/// definitions are a few hundred bytes and a batch names at most 256, so this leaves room for
/// 4 KiB each. A batch over it is refused for good (`413`): the sender must split it.
pub const MAX_BATCH_DEFINITION_BYTES: usize = 1024 * 1024;
/// Gzip permits one batch holds whenever it is being decoded or forwarded, compressed or not
/// (none while its definitions are fetched: see `MAX_CONCURRENT_RESOLUTIONS`). One
/// permit stands for `GZIP_PERMIT_BYTES` (34 MiB). The decoder writes the rebuilt request once,
/// into a buffer of its exact size (16 MiB at most). It keeps bounded slot metadata and record
/// lengths but no encoded attribute tails per entry, so the worst batch this route admits holds
/// 19.2 MiB while it is
/// rebuilt: measured over the worst shapes by the hosted ingest's
/// `test_rebuilding_the_worst_batch_fits_the_memory_its_permits_stand_for`, and for the
/// decoder alone in the codec's `tests/memory.rs`. That fits one permit, so batches and gzip
/// bodies share the 8 permits one for one and, while decoding or forwarding, never exceed what
/// 8 gzip bodies are budgeted for (272 MiB). Batches whose definitions are being fetched hold
/// no permit and add the separate allowance described at `MAX_CONCURRENT_RESOLUTIONS`, under
/// 10 MiB per replica.
pub const REBUILD_PERMITS: u32 = 1;
/// The most rebuilding one admissible batch may hold: the measured 19.2 MiB plus 8.8 MiB
/// (46%) of margin for whatever combination of a batch's limits the test's shapes do not
/// reach. The memory test fails
/// if a rebuild passes it; the check below fails the build if it, plus the batch body, stops
/// fitting in what the permits stand for.
pub const REBUILD_PEAK_BYTES: usize = 28 * 1024 * 1024;
const _: () = assert!(
    REBUILD_PEAK_BYTES + struct_observation_codec::MAX_BATCH_BYTES
        <= REBUILD_PERMITS as usize * crate::limits::GZIP_PERMIT_BYTES
);

type EncodingId = [u8; 32];

/// The definitions one request holds on to while it decodes, and their size.
#[derive(Default)]
struct Pinned {
    definitions: HashMap<EncodingId, Arc<EncodingDefinition>>,
    /// Canonical JSON bytes of `definitions`.
    bytes: usize,
    /// The batch names more than the budget; nothing more is pinned.
    over_budget: bool,
}

impl Pinned {
    /// Hold `definition` for the request, unless that takes its definitions past `budget`.
    fn pin(&mut self, id: EncodingId, definition: Arc<EncodingDefinition>, budget: usize) -> bool {
        let bytes = self
            .bytes
            .saturating_add(definition.canonical_bytes().len());
        if bytes > budget {
            self.over_budget = true;
            return false;
        }
        self.bytes = bytes;
        self.definitions.insert(id, definition);
        true
    }
}

pub type DefinitionFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;

/// Where encoding definitions are stored, for senders of type `S`: a database, memory, or a fake
/// in tests.
pub trait DefinitionStore<S>: Send + Sync {
    /// Look up `encoding_ids` (lowercase hex) for `sender`, in order, pushing onto `found`
    /// the stored `definition_json` of each, or `None` where `sender` has none. An error
    /// means the store could not answer for the next one. `found` is filled as answers arrive,
    /// so a caller that stops waiting keeps the answers it already has. The store stops, with
    /// `Ok`, after the answer that takes the text in `found` past `max_bytes`: that bounds the
    /// stored text one lookup holds, whatever is stored. The caller refuses the batch either
    /// way, for naming too much or, when the text read is not what its IDs name, as
    /// unresolved, and must not be handed the rest first.
    ///
    /// The caller drops the lookup at `deadline`. A store starts a query only while
    /// [`query_may_start`] says so, and whenever the lookup returns or is dropped, at any
    /// point, it holds nothing any more: the caller gives its fetch slot to another batch
    /// straight after.
    fn lookup<'a>(
        &'a self,
        sender: &'a S,
        encoding_ids: &'a [String],
        max_bytes: usize,
        deadline: Instant,
        found: &'a mut Vec<Option<String>>,
    ) -> DefinitionFuture<'a, ()>;

    /// What `Stored observation definition does not match its encoding ID` names as the text's
    /// `source` when it came from here.
    fn source(&self) -> &'static str {
        "store"
    }
}

/// Whether a definition query may still start for a batch that stops waiting at `deadline`:
/// only with `STATEMENT_TIMEOUT` left, so that the store ends the query before the batch does.
pub fn query_may_start(deadline: Instant) -> bool {
    Instant::now() + STATEMENT_TIMEOUT <= deadline
}

/// Definitions shared between replicas (Redis, say), a fake in tests, or none. Every
/// error means "treat as a miss"; a request never fails because of it.
pub trait SharedDefinitionCache<S>: Send + Sync {
    fn get<'a>(
        &'a self,
        sender: &'a S,
        encoding_id: &'a str,
    ) -> DefinitionFuture<'a, Option<String>>;
    /// Keep `definition_json` for `SHARED_TTL`.
    fn put<'a>(
        &'a self,
        sender: &'a S,
        encoding_id: &'a str,
        definition_json: &'a str,
    ) -> DefinitionFuture<'a, ()>;

    /// The `source` a mismatch line names for text from here.
    fn source(&self) -> &'static str {
        "shared"
    }
}

/// What went wrong with definitions since the last `Observation definition faults` line.
#[derive(Default)]
pub struct Faults {
    /// Batches answered with the retryable unresolved-definition response.
    pub unresolved_batches: AtomicU64,
    /// Stored texts refused because they do not hash to the ID they were stored under.
    pub id_mismatches: AtomicU64,
    /// Definition fetches that failed: the store's lookup failed or timed out (counted per
    /// fetch, also after the sender hung up and no batch was answered), or the fetching task
    /// died while the request still awaited its result.
    pub lookup_failures: AtomicU64,
    /// Batches refused because `MAX_CONCURRENT_RESOLUTIONS` others were fetching definitions.
    pub lookups_shed: AtomicU64,
}

/// Why a batch was not turned into OTLP.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Not a v1 batch: `400`.
    Malformed,
    /// A well-formed batch over a format limit, or one that rebuilds to more OTLP than a
    /// decoded body may be: `413`.
    TooLarge(Limit),
    /// The batch names more than `MAX_BATCH_DEFINITION_BYTES` of definitions: `413`.
    TooManyDefinitionBytes,
    /// Some definition is not stored for this sender: retryable `503`.
    UnknownDefinition,
    /// Some definition could not be looked up: retryable `503`.
    LookupFailed,
    /// Definitions are needed and `MAX_CONCURRENT_RESOLUTIONS` batches are already fetching
    /// theirs: retryable `503`, with nothing looked up.
    LookupBusy,
    /// No gzip permit was free for the decode that follows the lookups: the same retryable
    /// `503` a batch gets when none is free on arrival, without the observation header.
    Busy,
    /// The decode task itself failed: `500`.
    Internal,
}

impl Refusal {
    /// The stable value of `x-struct-observation-error`.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Malformed => "malformed-batch",
            Self::TooLarge(_) | Self::TooManyDefinitionBytes => "limit-exceeded",
            Self::UnknownDefinition => "unknown-definition",
            Self::LookupFailed => "definition-lookup-failed",
            Self::LookupBusy => "definition-lookup-busy",
            Self::Busy => "busy",
            Self::Internal => "decode-failed",
        }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let reason = [(ERROR_HEADER, self.reason())];
        let retryable = |message: &'static str| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                [("retry-after", crate::limits::RETRY_AFTER_SECONDS)],
                reason,
                message,
            )
                .into_response()
        };
        match self {
            Self::Malformed => (
                StatusCode::BAD_REQUEST,
                reason,
                "Request body is not a valid observation batch",
            )
                .into_response(),
            Self::TooLarge(Limit::OtlpBytes) => (
                StatusCode::PAYLOAD_TOO_LARGE,
                reason,
                "Rebuilt observation batch exceeds the decoded body limit",
            )
                .into_response(),
            Self::TooLarge(_) => (
                StatusCode::PAYLOAD_TOO_LARGE,
                reason,
                "Observation batch exceeds a format limit",
            )
                .into_response(),
            Self::TooManyDefinitionBytes => (
                StatusCode::PAYLOAD_TOO_LARGE,
                reason,
                "Observation batch names more than 1 MiB of encoding definitions",
            )
                .into_response(),
            Self::UnknownDefinition => {
                retryable("Observation encoding definition not found; retry")
            }
            Self::LookupFailed => {
                retryable("Observation encoding definition could not be looked up; retry")
            }
            // Overload, not a fault: come back sooner, as for a busy gzip permit.
            Self::LookupBusy => (
                StatusCode::SERVICE_UNAVAILABLE,
                [("retry-after", "1")],
                reason,
                "Too many observation definition lookups in progress; retry",
            )
                .into_response(),
            Self::Busy => (
                StatusCode::SERVICE_UNAVAILABLE,
                [("retry-after", "1")],
                BUSY,
            )
                .into_response(),
            Self::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                reason,
                "Observation batch decode failed",
            )
                .into_response(),
        }
    }
}

/// What a batch is told when no gzip permit is free, on arrival or for its second decode.
pub const BUSY: &str = "Too many observation batches in progress; retry";

/// True for `application/octet-stream`, with or without parameters.
pub fn is_batch_content_type(content_type: &str) -> bool {
    content_type
        .split(';')
        .next()
        .is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case(CONTENT_TYPE))
}

type Memory<S> = moka::sync::Cache<(S, EncodingId), Arc<EncodingDefinition>>;

/// Encoding definitions for every sender: memory, then the shared cache, then the store.
pub struct Definitions<S: Admitted> {
    layers: Layers<S>,
    /// One permit per batch whose definitions are being fetched (`MAX_CONCURRENT_RESOLUTIONS`).
    resolving: Arc<Semaphore>,
    pub faults: Arc<Faults>,
    /// Held by a test to keep a decode on the blocking pool for as long as it needs: while it is
    /// held, even a batch small enough to decode on its own task goes to the pool and waits.
    #[cfg(any(test, feature = "test-hooks"))]
    pub decode_gate: Arc<std::sync::Mutex<()>>,
}

/// The three layers and what a fetch counts, as the task that fetches owns them.
#[derive(Clone)]
struct Layers<S: Admitted> {
    memory: Memory<S>,
    shared: Option<Arc<dyn SharedDefinitionCache<S>>>,
    store: Arc<dyn DefinitionStore<S>>,
    /// `MAX_BATCH_DEFINITION_BYTES`; a test lifts it to measure what it saves.
    definition_budget: usize,
    faults: Arc<Faults>,
}

/// How one decode ended.
enum Decode {
    /// An answer for the sender, and the gzip permit if the decode task gave it back.
    Done(Result<DecodedBatch, Refusal>, Option<OwnedSemaphorePermit>),
    /// These definitions are not in memory; the rest the batch names are pinned. The permit
    /// is the decode's, for the caller to hold until it has a fetch slot.
    Missing(Vec<EncodingId>, Pinned, OwnedSemaphorePermit),
}

/// How fetching a batch's missing definitions ended.
enum Fetch {
    /// Every one is pinned.
    Resolved,
    /// With them the batch names more than the definition budget: definitions that are the
    /// ones it names, never stored text that is not.
    OverBudget,
    /// These are not pinned: not stored, or stored text that is not theirs, or not read
    /// because the store had returned all the text one lookup may, or, when `lookup_failed`,
    /// a lookup that the store did not answer.
    Unresolved {
        ids: Vec<EncodingId>,
        lookup_failed: bool,
    },
}

/// What the fetching task hands back to its request: the outcome, the request's pins and the
/// fetch slot, which the request keeps until it holds a gzip permit again or is refused.
struct Fetched {
    outcome: Fetch,
    pinned: Pinned,
    slot: OwnedSemaphorePermit,
}

impl<S: Admitted> Definitions<S> {
    pub fn new(
        store: Arc<dyn DefinitionStore<S>>,
        shared: Option<Arc<dyn SharedDefinitionCache<S>>>,
    ) -> Self {
        Self::with_memory_weight(store, shared, MEMORY_MAX_WEIGHT)
    }

    fn with_memory_weight(
        store: Arc<dyn DefinitionStore<S>>,
        shared: Option<Arc<dyn SharedDefinitionCache<S>>>,
        max_weight: u64,
    ) -> Self {
        let memory = moka::sync::Cache::builder()
            .max_capacity(max_weight)
            .weigher(|_, definition: &Arc<EncodingDefinition>| {
                u32::try_from(definition.canonical_bytes().len() + ENTRY_OVERHEAD)
                    .unwrap_or(u32::MAX)
            })
            .build();
        let faults = Arc::new(Faults::default());
        Self {
            layers: Layers {
                memory,
                shared,
                store,
                definition_budget: MAX_BATCH_DEFINITION_BYTES,
                faults: faults.clone(),
            },
            resolving: Arc::new(Semaphore::new(MAX_CONCURRENT_RESOLUTIONS)),
            faults,
            #[cfg(any(test, feature = "test-hooks"))]
            decode_gate: Arc::default(),
        }
    }

    /// Batches refused since the last call because too many others were fetching definitions.
    pub fn take_shed(&self) -> u64 {
        self.faults.lookups_shed.swap(0, Ordering::Relaxed)
    }

    /// The faults counted since the last call: unresolved batches, ID mismatches, failed lookups.
    pub fn take_faults(&self) -> (u64, u64, u64) {
        (
            self.faults.unresolved_batches.swap(0, Ordering::Relaxed),
            self.faults.id_mismatches.swap(0, Ordering::Relaxed),
            self.faults.lookup_failures.swap(0, Ordering::Relaxed),
        )
    }

    /// Rebuild the OTLP logs request `batch` stands for, for `sender`.
    ///
    /// Decoding runs on the blocking pool and takes a gzip permit with it, as gunzip does, so a
    /// cancelled request cannot free the permit while a decode still holds the batch and its
    /// output. A permit is held only while something is being decoded or, afterwards, forwarded:
    ///
    /// 1. The first decode holds `permit`. If every definition is in memory, that is all.
    /// 2. Otherwise the batch takes one of the `MAX_CONCURRENT_RESOLUTIONS` fetch slots,
    ///    without waiting (`503` if none is free), and only then gives the permit back.
    ///    Fetching can take seconds when the store is slow, and eight batches waiting on it
    ///    must not refuse every gzip body meanwhile.
    /// 3. The missing definitions are fetched by a task of their own, which holds the slot. A
    ///    sender that hangs up drops this request, not that task: the fetch runs to its end,
    ///    what it read is cached for the retry, and the slot is free only once the store's
    ///    connection is back in its pool and the shared cache's writes are done.
    /// 4. The request gets the slot back with the answer, takes a permit again from
    ///    `permits`, without waiting, for the second decode, and then lets the slot go.
    ///
    /// So from its first decode on, a request that holds a batch always holds a gzip permit or
    /// a fetch slot. The permit that comes back is for the caller to hold through the forward.
    /// It is `None` whenever the batch was refused after step 1 or the decode task itself
    /// failed.
    pub async fn rebuild(
        &self,
        sender: &S,
        batch: Bytes,
        max_otlp_bytes: usize,
        permit: OwnedSemaphorePermit,
        permits: &Arc<Semaphore>,
    ) -> (Result<DecodedBatch, Refusal>, Option<OwnedSemaphorePermit>) {
        // Every definition this request has seen: the ones a decode read from memory and the
        // ones fetched for it. The cache may evict or not admit an entry at any time, so the
        // second decode reads from here and can never lose a definition the first one had.
        let pinned = Pinned::default();
        let (missing, pinned, permit) = match self
            .decode(sender, &batch, max_otlp_bytes, pinned, permit)
            .await
        {
            Decode::Done(answer, permit) => return (answer, permit),
            Decode::Missing(ids, pinned, permit) => (ids, pinned, permit),
        };
        let Ok(slot) = self.resolving.clone().try_acquire_owned() else {
            self.faults.lookups_shed.fetch_add(1, Ordering::Relaxed);
            return (Err(Refusal::LookupBusy), None);
        };
        // Nothing is being decoded, and the slot now bounds what this request holds.
        drop(permit);
        let deadline = Instant::now() + RESOLVE_TIMEOUT;
        let fetch = tokio::spawn(self.layers.clone().fetch(
            sender.clone(),
            missing.clone(),
            deadline,
            pinned,
            slot,
        ));
        let Fetched {
            outcome,
            pinned,
            slot,
        } = match fetch.await {
            Ok(fetched) => fetched,
            Err(e) => {
                // The task panicked or the runtime is stopping; its slot went with it.
                error!(error = %e, "Observation definition fetch task failed");
                self.faults.lookup_failures.fetch_add(1, Ordering::Relaxed);
                let refusal = self.unresolved(sender, Refusal::LookupFailed, &missing);
                return (Err(refusal), None);
            }
        };
        match outcome {
            Fetch::Resolved => {}
            Fetch::OverBudget => return (Err(self.over_budget(sender)), None),
            Fetch::Unresolved { ids, lookup_failed } => {
                let refusal = if lookup_failed {
                    Refusal::LookupFailed
                } else {
                    Refusal::UnknownDefinition
                };
                return (Err(self.unresolved(sender, refusal, &ids)), None);
            }
        }
        let Ok(permit) = permits.clone().try_acquire_many_owned(REBUILD_PERMITS) else {
            // What was fetched is in memory now, so a retry decodes at once while it stays there.
            sender.log(Event::RebuildBusy);
            #[cfg(feature = "bench")]
            crate::bench::refused(crate::bench::Refusal::GzipBusy);
            return (Err(Refusal::Busy), None);
        };
        // The permit bounds this request from here on.
        drop(slot);
        match self
            .decode(sender, &batch, max_otlp_bytes, pinned, permit)
            .await
        {
            Decode::Done(answer, permit) => (answer, permit),
            Decode::Missing(..) => {
                // Not reachable: the first decode looked up every definition the batch names,
                // and each is now pinned.
                sender.log(Event::StillUnresolved);
                (Err(Refusal::Internal), None)
            }
        }
    }

    /// One decode of `batch`, on this task up to `INLINE_DECODE_MAX_BYTES` and on the blocking
    /// pool past it, holding `permit`, reading definitions from
    /// `pinned` and then from memory, and pinning what memory gave.
    async fn decode(
        &self,
        sender: &S,
        batch: &Bytes,
        max_otlp_bytes: usize,
        pinned: Pinned,
        permit: OwnedSemaphorePermit,
    ) -> Decode {
        let memory = self.layers.memory.clone();
        let owner = sender.clone();
        let body = batch.clone();
        let budget = self.layers.definition_budget;
        #[cfg(any(test, feature = "test-hooks"))]
        let gate = self.decode_gate.clone();
        let len = body.len();
        // A held gate sends any batch to the pool, where it waits for the gate.
        #[cfg(any(test, feature = "test-hooks"))]
        let len = if gate.try_lock().is_ok() {
            len
        } else {
            usize::MAX
        };
        let inline_max = crate::limits::INLINE_DECODE_MAX_BYTES;
        let decoded = crate::limits::on_task_or_blocking(len, inline_max, move || {
            #[cfg(any(test, feature = "test-hooks"))]
            let _gate = gate.lock().unwrap_or_else(|e| e.into_inner());
            // The codec's lookup is a shared function, so the pins go through a lock; one
            // thread decodes, so it is never contended.
            let pins = std::sync::Mutex::new(pinned);
            let result = decode_to_otlp(&body, max_otlp_bytes, |id| {
                let mut pins = pins.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(definition) = pins.definitions.get(id) {
                    return Some(definition.clone());
                }
                if pins.over_budget {
                    return None;
                }
                let definition = memory.get(&(owner.clone(), *id))?;
                pins.pin(*id, definition.clone(), budget)
                    .then_some(definition)
            });
            let pinned = pins.into_inner().unwrap_or_else(|e| e.into_inner());
            (result, pinned, permit)
        })
        .await;
        match decoded {
            // Whatever the decode made of it, a batch over the definition budget is
            // refused: once over, the lookup stops answering, so the result means nothing.
            Ok((_, pins, permit)) if pins.over_budget => {
                Decode::Done(Err(self.over_budget(sender)), Some(permit))
            }
            Ok((Ok(batch), _, permit)) => Decode::Done(Ok(batch), Some(permit)),
            Ok((Err(DecodeError::UnknownDefinitions(ids)), pins, permit)) => {
                Decode::Missing(ids, pins, permit)
            }
            Ok((Err(DecodeError::Malformed(reason)), _, permit)) => {
                sender.log(Event::MalformedCompactBatch { reason });
                Decode::Done(Err(Refusal::Malformed), Some(permit))
            }
            Ok((Err(DecodeError::LimitExceeded(limit)), _, permit)) => {
                sender.log(Event::CompactBatchOverLimit { limit });
                Decode::Done(Err(Refusal::TooLarge(limit)), Some(permit))
            }
            Err(e) => {
                error!(error = %e, "Observation batch decode task failed");
                Decode::Done(Err(Refusal::Internal), None)
            }
        }
    }

    fn over_budget(&self, sender: &S) -> Refusal {
        sender.log(Event::TooManyDefinitionBytes {
            limit_bytes: self.layers.definition_budget,
        });
        Refusal::TooManyDefinitionBytes
    }

    /// Count and log a batch refused for definitions that could not be resolved.
    fn unresolved(&self, sender: &S, refusal: Refusal, ids: &[EncodingId]) -> Refusal {
        self.faults
            .unresolved_batches
            .fetch_add(1, Ordering::Relaxed);
        let named: Vec<String> = ids.iter().take(MAX_LOGGED_IDS).map(hex::encode).collect();
        sender.log(Event::DefinitionsUnresolved {
            reason: refusal.reason(),
            unresolved: ids.len(),
            encoding_ids: &named.join(","),
        });
        refusal
    }
}

impl<S: Admitted> Layers<S> {
    /// Fetch exactly `ids` through the shared cache then the store into `pinned`, all before
    /// `deadline`, holding `slot` throughout. Runs as its own task: nothing here is dropped half
    /// way when the request that asked goes away, so every definition read is verified and
    /// cached, the store's connection is given back before the slot is, and the slot goes back
    /// to the request (or, if that is gone, is freed) only when all of it is done.
    async fn fetch(
        self,
        sender: S,
        ids: Vec<EncodingId>,
        deadline: Instant,
        mut pinned: Pinned,
        slot: OwnedSemaphorePermit,
    ) -> Fetched {
        let outcome = self.fetch_into(&sender, &ids, deadline, &mut pinned).await;
        Fetched {
            outcome,
            pinned,
            slot,
        }
    }

    async fn fetch_into(
        &self,
        sender: &S,
        ids: &[EncodingId],
        deadline: Instant,
        pinned: &mut Pinned,
    ) -> Fetch {
        // The shared cache first, for at most `SHARED_READ_BUDGET` in all, which keeps the store
        // its time to start queries in. After one error or timeout of the shared cache, or once
        // that budget is spent, the rest of this batch skips it, reads and writes, instead of
        // waiting on it once per definition.
        let mut use_shared = self.shared.is_some();
        let shared_until = deadline.min(Instant::now() + SHARED_READ_BUDGET);
        let mut missing = Vec::new();
        for id in ids {
            use_shared = use_shared && Instant::now() < shared_until;
            if let Some(shared) = self.shared.as_ref().filter(|_| use_shared) {
                let encoding_id = hex::encode(id);
                let read = shared.get(sender, &encoding_id);
                match tokio::time::timeout_at(shared_until, read).await {
                    Ok(Ok(Some(text))) => {
                        if let Some(definition) = self.verified(sender, id, &text, shared.source())
                        {
                            if !pinned.pin(*id, definition, self.definition_budget) {
                                return Fetch::OverBudget;
                            }
                            continue;
                        }
                        // Not that definition: the store's answer overwrites it.
                    }
                    Ok(Ok(None)) => {}
                    Ok(Err(e)) => {
                        debug!(error = %e, "Shared definition cache read failed");
                        use_shared = false;
                    }
                    // The budget ran out during this read.
                    Err(_) => use_shared = false,
                }
            }
            missing.push(*id);
        }

        // Then the store, for what the shared cache did not have: one call, answers kept as they
        // arrive, so what was answered before a failure or the deadline is still used and cached.
        // When the call returns or is dropped at the deadline, the store holds no connection.
        let encoding_ids: Vec<String> = missing.iter().map(hex::encode).collect();
        let mut answers = Vec::new();
        let mut failure = None;
        if !missing.is_empty() {
            // What the batch may still name, and so the most stored text worth reading: one
            // answer past it and the batch is refused, whatever that text turns out to be.
            let room = self.definition_budget.saturating_sub(pinned.bytes);
            let lookup = self
                .store
                .lookup(sender, &encoding_ids, room, deadline, &mut answers);
            failure = match tokio::time::timeout_at(deadline, lookup).await {
                Ok(Ok(())) => None,
                Ok(Err(e)) => Some(e),
                Err(_) => Some("timed out".to_string()),
            };
        }
        let answered = answers.len();
        if answered == missing.len() {
            // Every ID was answered before the call ended badly (a commit that failed, the
            // deadline while the connection went back): nothing is unknown, so nothing failed.
            failure = None;
        }
        let mut unresolved = Vec::new();
        // Definitions the store answered, to write to the shared cache once the lookups are done.
        let mut to_share = Vec::new();
        for (id, answer) in missing.iter().zip(answers) {
            let definition = answer
                .as_deref()
                .and_then(|text| self.verified(sender, id, text, self.store.source()));
            match (definition, answer) {
                (Some(definition), Some(text)) => {
                    if !pinned.pin(*id, definition, self.definition_budget) {
                        return Fetch::OverBudget;
                    }
                    to_share.push((*id, text));
                }
                _ => unresolved.push(*id),
            }
        }
        if failure.is_none() {
            // The store stopped by itself, which it does only once the text it returned is
            // past the room it was given. Every pin above fit, so that text is not all
            // definitions the batch names: some of it was refused, and stored text that does
            // not hash to its ID says nothing about the size of the definition that should be
            // there. The batch is over its budget only when definitions that are its own say
            // so (a pin that does not fit, above); here the IDs not read are unresolved like
            // the refused ones, and the batch may be retried. A retry reads the same bounded
            // amount again, and gets through once the stored text is put right.
            unresolved.extend(missing.iter().skip(answered));
        }
        // Sharing is a courtesy to other replicas and never changes this batch's answer: it
        // runs after the lookups, for at most `SHARED_WRITE_BUDGET` of what is left of the
        // same limit, and whatever it does not finish is simply not shared. The slot is still
        // held: a batch waiting on the shared cache here is waiting without a gzip permit.
        if use_shared && !to_share.is_empty() {
            let until = deadline.min(Instant::now() + SHARED_WRITE_BUDGET);
            let _ = tokio::time::timeout_at(until, self.share(sender, &to_share)).await;
        }
        if let Some(error) = failure {
            // The store is not answering, so the batch is refused whatever the rest would
            // find. A failed lookup may hide a stored definition, so it decides the answer.
            self.faults.lookup_failures.fetch_add(1, Ordering::Relaxed);
            sender.log(Event::DefinitionLookupFailed { error: &error });
            unresolved.extend(missing.get(answered));
            return Fetch::Unresolved {
                ids: unresolved,
                lookup_failed: true,
            };
        }
        if unresolved.is_empty() {
            return Fetch::Resolved;
        }
        Fetch::Unresolved {
            ids: unresolved,
            lookup_failed: false,
        }
    }

    /// Write definitions the store answered to the shared cache, stopping at the first error.
    async fn share(&self, sender: &S, definitions: &[(EncodingId, String)]) {
        let Some(shared) = &self.shared else {
            return;
        };
        for (id, text) in definitions {
            if let Err(e) = shared.put(sender, &hex::encode(id), text).await {
                debug!(error = %e, "Shared definition cache write failed");
                return;
            }
        }
    }

    /// `text` as a definition, only if it is the one named `id`; then it is also cached in
    /// memory. The decoder trusts what a lookup returns, so this is the check that a batch is
    /// never decoded against a different definition.
    fn verified(
        &self,
        sender: &S,
        id: &EncodingId,
        text: &str,
        source: &'static str,
    ) -> Option<Arc<EncodingDefinition>> {
        match EncodingDefinition::from_json(text.as_bytes()) {
            Ok(definition) if definition.encoding_id() == *id => {
                let definition = Arc::new(definition);
                self.memory
                    .insert((sender.clone(), *id), definition.clone());
                Some(definition)
            }
            _ => {
                self.faults.id_mismatches.fetch_add(1, Ordering::Relaxed);
                sender.log(Event::DefinitionMismatch {
                    encoding_id: &hex::encode(id),
                    source,
                });
                None
            }
        }
    }
}

#[cfg(any(test, feature = "test-hooks"))]
impl<S: Admitted> Definitions<S> {
    pub fn with_memory_weight_for_test(
        store: Arc<dyn DefinitionStore<S>>,
        max_weight: u64,
    ) -> Self {
        Self::with_memory_weight(store, None, max_weight)
    }

    /// Without the per-batch definition bound, to measure what it saves.
    pub fn without_definition_budget(mut self) -> Self {
        self.layers.definition_budget = usize::MAX;
        self
    }

    /// Drop one definition from memory, as eviction would.
    pub fn evict(&self, sender: &S, id: &[u8; 32]) {
        self.layers.memory.invalidate(&(sender.clone(), *id));
    }

    /// Entries in memory, after the cache applied any pending eviction.
    pub fn memory_entries(&self) -> u64 {
        self.layers.memory.run_pending_tasks();
        self.layers.memory.entry_count()
    }

    /// Fetch slots nobody holds.
    pub fn free_fetch_slots(&self) -> usize {
        self.resolving.available_permits()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_octet_stream_is_a_batch() {
        assert!(is_batch_content_type("application/octet-stream"));
        assert!(is_batch_content_type(
            "Application/Octet-Stream; charset=binary"
        ));
        assert!(!is_batch_content_type("application/x-protobuf"));
        assert!(!is_batch_content_type("application/json"));
        assert!(!is_batch_content_type(""));
    }
}
