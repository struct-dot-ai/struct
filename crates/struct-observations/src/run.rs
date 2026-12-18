//! The consumer loop: take a batch, resolve its definitions, process it, write every output and
//! dead letter, and acknowledge the batch only once all of it is acknowledged. Events and spans
//! are ClickHouse inserts: the catalog rows first, then the event and span rows; health records,
//! metric points, the header's metrics and dead letters go to the consumer's sinks
//! ([`crate::sink`]). Where batches come from is a [`BatchSource`].
//!
//! Several batches are in flight at once ([`Window`]): up to 16 of each partition, within
//! 256 KiB of their bytes, and any number of partitions. Each is still written on its own, with
//! the same inserts as when it is alone, and the batches of a partition are acknowledged in the
//! order the source handed them out: a batch only once it and every batch before it are
//! acknowledged. A failed lookup or a failed write is systemic, never the batch's fault: the loop
//! waits and retries with backoff, logging at ERROR once the wait passes five minutes, and refuses
//! nothing. Nothing is ever dropped: if a dead letter cannot be written, the loop stops there and
//! retries.
//!
//! What the loop asks per batch (its definitions, the leading columns of its rows) is the
//! [`Deployment`]'s to answer, and what it counts is the [`Counts`]'; each is given the batch's
//! context. One installation answers the same for every batch.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::hash::Hash;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use struct_observation_codec::Definition;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::clickhouse::{CatalogCache, ClickHouse};
use crate::collector;
use crate::combine;
use crate::definitions::LookupFailed;
use crate::process::{self, Letter, Processed};
use crate::settings;
use crate::sink::{DeadLetterSink, OtlpSink, Refused, Signal};
use crate::source::{Batch, BatchSource};
use crate::typed::{self, Prefix};

/// What the deployment says about a batch before it is checked.
#[derive(Clone, Debug)]
pub enum Verdict {
    /// Check it against these definitions: only the IDs that are known; an ID missing here is
    /// `unknown_definition`.
    Check(HashMap<[u8; 32], Arc<Definition>>),
    /// Refuse the whole batch: write nothing, keep nothing, and count each of its records as
    /// refused for this reason.
    Refuse(&'static str),
}

/// What the consumer asks of the deployment it runs in, about each batch.
pub trait Deployment: Sync {
    /// What each batch carries for the deployment ([`crate::source::Batch::context`]).
    type Context;

    /// The definitions this batch's encoding IDs name, or that it is refused whole. A failure is
    /// systemic: the loop retries it with backoff and refuses nothing.
    fn resolve(
        &self,
        context: &Self::Context,
        ids: &[[u8; 32]],
    ) -> impl Future<Output = Result<Verdict, LookupFailed>> + Send;

    /// The leading columns of this batch's typed rows ([`Prefix::none`] for one installation).
    fn prefix(&self, context: &Self::Context) -> Prefix;
}

/// What the consumer counts, per whatever the deployment counts by: the dead-letter bound and the
/// totals line.
pub trait Counts<C> {
    /// Whether one more dead letter for `reason` may be written in `minute`, taking it if so.
    fn admit(&mut self, minute: u64, context: &C, reason: &'static str) -> bool;
    /// Count a dead letter admitted in an earlier minute against `minute`, when it was submitted.
    fn charge(&mut self, minute: u64, context: &C, reason: &'static str);
    /// A batch was written, or refused whole: count what it accepted and refused.
    fn add(&mut self, context: &C, processed: &Processed<'_>);
    /// A dead letter was over the bound and not written.
    fn dropped(&mut self, context: &C);
    /// Log the totals and start counting again.
    fn log_and_clear(&mut self);
}

/// The loop's counts, shared by the batches in flight. Each call takes the lock for itself and
/// never holds it across a wait.
struct Shared<'c, N>(Mutex<&'c mut N>);

impl<N> Shared<'_, N> {
    fn with<T>(&self, call: impl FnOnce(&mut N) -> T) -> T {
        let mut counts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        call(&mut counts)
    }
}

/// How many batches the loop keeps in flight. A partition (the batch's
/// [`crate::process::Origin::partition`]; one installation has one) runs up to `per_partition`
/// batches at once within `bytes_per_partition` of their bytes, and always at least one. When the
/// next batch's partition is full, the batch is set aside and its partition paused at the source
/// ([`BatchSource::pause`]) while the other partitions' batches are taken; it starts, before any
/// later batch of its partition, once there is room. A source that cannot pause a partition hands
/// out its next batch anyway, and the loop then waits for room before it takes another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub per_partition: usize,
    pub bytes_per_partition: usize,
}

impl Window {
    /// No window: every batch the source hands out starts at once. For a source that already
    /// bounds what its batches hold, as one installation's in-process queue does by its bytes.
    pub const UNBOUNDED: Window = Window {
        per_partition: usize::MAX,
        bytes_per_partition: usize::MAX,
    };
}

impl Default for Window {
    fn default() -> Self {
        Self {
            per_partition: settings::BATCHES_IN_FLIGHT,
            bytes_per_partition: settings::BATCH_BYTES_IN_FLIGHT,
        }
    }
}

/// Retry `attempt` until it succeeds, doubling the wait from one second to thirty and sleeping a
/// random half to all of it each time. Logs each failure at WARN, and at ERROR once the wait passes
/// [`settings::ALERT_AFTER`].
pub async fn until_ok<T, E: std::fmt::Display, F: Future<Output = Result<T, E>>>(
    what: &str,
    attempt: impl FnMut() -> F,
) -> T {
    until_ok_since(Instant::now(), what, attempt).await
}

/// [`until_ok`], with the wait counted from `started`, so a retry that follows other waiting for
/// the same batch alerts on the whole stall.
pub async fn until_ok_since<T, E: std::fmt::Display, F: Future<Output = Result<T, E>>>(
    started: Instant,
    what: &str,
    attempt: impl FnMut() -> F,
) -> T {
    until_ok_sampling(started, what, jitter, attempt).await
}

/// [`until_ok_since`], with each sleep's part of the wait drawn from `jitter` (tests pass fixed
/// parts).
pub async fn until_ok_sampling<T, E: std::fmt::Display, F: Future<Output = Result<T, E>>>(
    started: Instant,
    what: &str,
    jitter: impl FnMut() -> f64,
    mut attempt: impl FnMut() -> F,
) -> T {
    let mut retry = Retry::sampling(started, jitter);
    loop {
        match attempt().await {
            Ok(value) => return value,
            Err(error) => {
                let wait = retry.failed(what, &error);
                // Not held across the wait, so the loop's future stays `Send`.
                drop(error);
                tokio::time::sleep(wait).await;
            }
        }
    }
}

/// Backoff for one thing being retried: the wait doubles from one second to thirty, and each
/// failure is logged at WARN, or at ERROR once the wait passes [`settings::ALERT_AFTER`]. Each sleep
/// is the part of the wait `jitter` draws, from half of it to all of it, reducing the chance that
/// two writes that failed in one ClickHouse flush are sent again in the same flush and fail
/// together again.
struct Retry<J> {
    started: Instant,
    wait: Duration,
    jitter: J,
}

impl<J: FnMut() -> f64> Retry<J> {
    fn sampling(started: Instant, jitter: J) -> Self {
        Self {
            started,
            wait: settings::BACKOFF_FIRST,
            jitter,
        }
    }

    /// Log one failure and return how long to wait before the next attempt.
    fn failed(&mut self, what: &str, error: &dyn std::fmt::Display) -> Duration {
        if self.started.elapsed() >= settings::ALERT_AFTER {
            tracing::error!(waited_s = self.started.elapsed().as_secs(), %error, "Observation consumer stalled: {what}");
        } else {
            tracing::warn!(%error, "Observation consumer retrying: {what}");
        }
        let part = (self.jitter)().clamp(0.5, 1.0);
        let wait = self.wait.mul_f64(part);
        self.wait = (self.wait * 2).min(settings::BACKOFF_CAP);
        wait
    }
}

/// A random part of a backoff to sleep, from half of it to all of it.
pub fn jitter() -> f64 {
    rand::random_range(0.5..=1.0)
}

/// At most `per_minute` dead letters per key and reason per minute in this process; the rest are
/// counted `dead_letter_dropped`. The key is whatever its deployment bounds by (`()` for one
/// installation).
pub struct DeadLetterBound<K> {
    per_minute: u32,
    minute: u64,
    sent: HashMap<(K, &'static str), u32>,
}

impl<K: Hash + Eq> DeadLetterBound<K> {
    pub fn new(per_minute: u32) -> Self {
        Self {
            per_minute,
            minute: 0,
            sent: HashMap::new(),
        }
    }

    fn count<Q>(&mut self, now_minute: u64, key: &Q, reason: &'static str) -> &mut u32
    where
        Q: ToOwned<Owned = K> + ?Sized,
    {
        if now_minute != self.minute {
            self.minute = now_minute;
            self.sent.clear();
        }
        self.sent.entry((key.to_owned(), reason)).or_insert(0)
    }

    pub fn admit<Q>(&mut self, now_minute: u64, key: &Q, reason: &'static str) -> bool
    where
        Q: ToOwned<Owned = K> + ?Sized,
    {
        let per_minute = self.per_minute;
        let sent = self.count(now_minute, key, reason);
        if *sent >= per_minute {
            return false;
        }
        *sent += 1;
        true
    }

    /// Count a letter admitted in an earlier minute against the minute it was submitted in.
    pub fn charge<Q>(&mut self, now_minute: u64, key: &Q, reason: &'static str)
    where
        Q: ToOwned<Owned = K> + ?Sized,
    {
        *self.count(now_minute, key, reason) += 1;
    }
}

/// Counts for the totals line: accepted per key, and refused per key, reason and definition. The
/// deployment logs them ([`Counts::log_and_clear`]).
pub struct Totals<K> {
    accepted: BTreeMap<K, u64>,
    refused: BTreeMap<(K, &'static str, String), u64>,
}

impl<K> Default for Totals<K> {
    fn default() -> Self {
        Self {
            accepted: BTreeMap::new(),
            refused: BTreeMap::new(),
        }
    }
}

/// What [`Totals::take`] hands back: accepted per key, and refused per key, reason and
/// definition.
pub type Taken<K> = (BTreeMap<K, u64>, BTreeMap<(K, &'static str, String), u64>);

impl<K: Ord> Totals<K> {
    pub fn add<Q>(&mut self, key: &Q, processed: &Processed<'_>)
    where
        Q: ToOwned<Owned = K> + ?Sized,
    {
        *self.accepted.entry(key.to_owned()).or_insert(0) += processed.accepted() as u64;
        for refusal in &processed.refused {
            let definition = refusal.encoding_id.map(hex::encode).unwrap_or_default();
            *self
                .refused
                .entry((key.to_owned(), refusal.reason, definition))
                .or_insert(0) += 1;
        }
    }

    pub fn dropped<Q>(&mut self, key: &Q)
    where
        Q: ToOwned<Owned = K> + ?Sized,
    {
        *self
            .refused
            .entry((key.to_owned(), "dead_letter_dropped", String::new()))
            .or_insert(0) += 1;
    }

    /// Everything counted since the last take, in key order; counting starts again.
    pub fn take(&mut self) -> Taken<K> {
        (
            std::mem::take(&mut self.accepted),
            std::mem::take(&mut self.refused),
        )
    }
}

/// The retrying writer. With `pace`, a refused record's dead letter: every attempt takes one of
/// the current minute's letters for its reason, waiting for the next minute when they are spent,
/// so retries are paced like new letters and an admitted letter is never dropped. Its waits, for
/// an attempt, a backoff or the allowance, count on the batch's `stall` clock.
async fn paced_write<C, N: Counts<C>, F: Future<Output = Result<(), String>>>(
    stall: &mut Stall,
    what: &str,
    context: &C,
    mut attempt: impl FnMut() -> F,
    pace: Option<(&Shared<'_, N>, &'static str)>,
) {
    let mut wait = settings::BACKOFF_FIRST;
    loop {
        if let Some((counts, reason)) = pace {
            while !counts.with(|counts| counts.admit(minute_now(), context, reason)) {
                stall
                    .alerting(what, tokio::time::sleep(until_next_minute()))
                    .await;
            }
        }
        match stall.alerting(what, attempt()).await {
            Ok(()) => return,
            Err(error) => {
                stall.failed(what, &error);
                // Not held across the wait, so the loop's future stays `Send`.
                drop(error);
                stall
                    .alerting(what, tokio::time::sleep(wait.mul_f64(jitter())))
                    .await;
                wait = (wait * 2).min(settings::BACKOFF_CAP);
            }
        }
    }
}

/// How long until the next wall-clock minute, when a new dead-letter allowance starts.
fn until_next_minute() -> Duration {
    let into = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() % 60_000);
    Duration::from_millis(u64::try_from(60_000 - into).unwrap_or(60_000) + 10)
}

/// What one queued write was, so a failed one can be built again and retried.
#[derive(Clone, Copy)]
enum Item {
    Request(usize),
    /// A metric point request.
    PointRequest(usize),
    Metrics,
    Letter(Letter),
}

/// The wall-clock minute, as the dead-letter bound counts.
pub fn minute_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() / 60)
}

type Outcome = std::pin::Pin<Box<dyn Future<Output = (Item, bool)> + Send>>;

/// One batch's stall alert across all of its writing: the typed inserts, its OTLP requests and its
/// dead letters, including waits for queue space. Once the writing has waited past
/// [`settings::ALERT_AFTER`], a wait is logged at ERROR at most every [`settings::BACKOFF_CAP`].
struct Stall {
    /// When the batch's writing began, and the next alert, on the runtime's clock.
    began: tokio::time::Instant,
    next_alert: tokio::time::Instant,
}

impl Stall {
    fn since(started: Instant) -> Self {
        let began = tokio::time::Instant::from_std(started);
        Self {
            began,
            next_alert: began + settings::ALERT_AFTER,
        }
    }

    /// `future`'s output. Each time the wait for it passes the next alert, the stall is logged.
    async fn alerting<F: Future>(&mut self, what: &str, future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        loop {
            match tokio::time::timeout_at(self.next_alert, future.as_mut()).await {
                Ok(output) => return output,
                Err(_) => self.waiting(what),
            }
        }
    }

    /// A failed write: logged at ERROR with its error if an alert is due, or else at WARN.
    fn failed(&mut self, what: &str, error: &dyn std::fmt::Display) {
        let now = tokio::time::Instant::now();
        if now >= self.next_alert {
            tracing::error!(
                waited_s = now.duration_since(self.began).as_secs(),
                %error,
                "Observation consumer stalled: {what}"
            );
            self.next_alert = now + settings::BACKOFF_CAP;
        } else {
            tracing::warn!(%error, "Observation consumer retrying: {what}");
        }
    }

    /// Log the stall at ERROR if the next alert is due.
    fn waiting(&mut self, what: &str) {
        let now = tokio::time::Instant::now();
        if now >= self.next_alert {
            tracing::error!(
                waited_s = now.duration_since(self.began).as_secs(),
                "Observation consumer stalled: {what}"
            );
            self.next_alert = now + settings::BACKOFF_CAP;
        }
    }
}

/// Deliveries not yet acknowledged. A failed delivery hands back a copy of its message; each is
/// taken and dropped as soon as it completes, also while a send waits for queue space, so
/// failures during an outage never hold payloads beyond the sink's own queue bound.
struct Pending<'s> {
    deliveries: FuturesUnordered<Outcome>,
    failed: Vec<Item>,
    stall: &'s mut Stall,
}

impl<'s> Pending<'s> {
    /// Deliveries of a batch whose writing `stall` alerts on.
    fn new(stall: &'s mut Stall) -> Self {
        Self {
            deliveries: FuturesUnordered::new(),
            failed: Vec::new(),
            stall,
        }
    }

    fn waiting(&mut self, what: &str) {
        self.stall.waiting(what);
    }

    fn push(&mut self, item: Item, delivery: impl Future<Output = bool> + Send + 'static) {
        self.deliveries
            .push(Box::pin(async move { (item, delivery.await) }));
    }

    /// Take every delivery that has completed, without waiting.
    fn take_completed(&mut self) {
        while let Some(Some((item, delivered))) = self.deliveries.next().now_or_never() {
            if !delivered {
                self.failed.push(item);
            }
        }
    }

    /// Wait for every delivery; the items that were not acknowledged. A wait past
    /// [`settings::ALERT_AFTER`] is logged at ERROR, however few deliveries remain.
    async fn finish(mut self) -> Vec<Item> {
        loop {
            match tokio::time::timeout_at(self.stall.next_alert, self.deliveries.next()).await {
                Ok(Some((item, delivered))) => {
                    if !delivered {
                        self.failed.push(item);
                    }
                }
                Ok(None) => return self.failed,
                Err(_) => self.waiting("writes not acknowledged"),
            }
        }
    }
}

/// Hand one record to its sink, which copies it into its own bounded queue, and return the
/// acknowledgement to wait for. While that queue is full, this batch holds one built request or
/// envelope and takes completed deliveries.
async fn enqueue<D>(
    mut submit: impl FnMut() -> Result<D, Refused>,
    pending: &mut Pending<'_>,
) -> Result<D, ()> {
    loop {
        // Completed deliveries are taken before every send, so a failure's returned copy never
        // outlives the queue capacity it freed.
        pending.take_completed();
        match submit() {
            Ok(delivery) => return Ok(delivery),
            Err(Refused::Full) => {
                pending.waiting("producer queue full");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(Refused::Failed) => return Err(()),
        }
    }
}

/// What [`deliver`] writes of a batch: its OTLP requests, or its dead letters.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    Requests,
    Letters,
}

/// Write one part of what a batch produced, and return once all of it is acknowledged. Each
/// request and dead letter is built only when it is written, and the rate bound is applied to each
/// letter at the moment it is written.
async fn deliver<C, O: OtlpSink<C>, L: DeadLetterSink<C>, N: Counts<C>>(
    otlp: &Otlp<'_, O>,
    dead_letters: &L,
    context: &C,
    processed: &Processed<'_>,
    counts: &Shared<'_, N>,
    stall: &mut Stall,
    part: Part,
) {
    let mut items: Vec<Item> = Vec::new();
    if part == Part::Requests {
        items.extend((0..processed.request_count()).map(Item::Request));
        items.extend((0..processed.point_request_count()).map(Item::PointRequest));
        if processed.deferred_metrics || processed.metrics.is_some() {
            items.push(Item::Metrics);
        }
    }
    let letters: &[Letter] = match part {
        Part::Requests => &[],
        Part::Letters => &processed.letters,
    };
    let mut pending = Pending::new(&mut *stall);
    let mut failed = Vec::new();
    for item in items {
        match send_otlp(otlp, context, processed, item, &mut pending).await {
            Ok(delivery) => pending.push(item, delivery),
            Err(()) => failed.push(item),
        }
    }
    for &letter in letters {
        // A parked batch is never dropped; the bound is for refused records.
        let admitted = minute_now();
        if !letter.parked && !counts.with(|counts| counts.admit(admitted, context, letter.reason)) {
            counts.with(|counts| counts.dropped(context));
            continue;
        }
        let item = Item::Letter(letter);
        let built = processed.dead_letter(&letter);
        match enqueue(|| dead_letters.submit(context, &built), &mut pending).await {
            Ok(delivery) => {
                // A wait for queue space can cross into the next minute: the letter then
                // counts against that minute's allowance too.
                let submitted = minute_now();
                if !letter.parked && submitted != admitted {
                    counts.with(|counts| counts.charge(submitted, context, letter.reason));
                }
                pending.push(item, delivery);
            }
            Err(()) => failed.push(item),
        }
    }
    failed.extend(pending.finish().await);
    // Anything not acknowledged is built again and written with the retrying writer, on the
    // batch's stall clock.
    for item in failed {
        match item {
            Item::Letter(letter) => {
                let built = processed.dead_letter(&letter);
                // A refused record's letter is paced again on every attempt; a parked batch never
                // is.
                let pace = (!letter.parked).then_some((counts, letter.reason));
                let what = format!("write to {}", dead_letters.name());
                paced_write(
                    stall,
                    &what,
                    context,
                    || dead_letters.write_once(context, &built),
                    pace,
                )
                .await;
            }
            otlp_item => {
                let Some(request) = otlp.build(processed, otlp_item).await else {
                    continue;
                };
                let what = format!("write to {}", otlp.sink.name(request.signal));
                paced_write::<C, N, _>(
                    stall,
                    &what,
                    context,
                    || {
                        otlp.sink
                            .write_once(context, request.signal, &request.bytes)
                    },
                    None,
                )
                .await;
            }
        }
    }
}

/// The typed writer: where it inserts, and the catalog rows this process has written.
pub struct TypedWriter {
    pub clickhouse: ClickHouse,
    pub catalogs: CatalogCache,
}

/// Write one batch's typed rows: every catalog row its events and spans name that this process
/// has not written for that record day, acknowledged first, then its event and span inserts, in
/// parallel within the process's insert bound. Each insert is retried with backoff until it is
/// acknowledged (a replay sends the same event and span bytes, which ClickHouse drops); the stall
/// alert counts from `started`.
pub async fn write_typed(writer: &TypedWriter, processed: &Processed<'_>, started: Instant) {
    write_typed_leased(writer, processed, started, None).await;
}

/// [`write_typed`] for a batch with a claim to its partition ([`crate::source::Batch::lease`]): no
/// events insert of it starts once the partition is taken from this consumer.
///
/// # Panics
///
/// With a lease, if `writer` does not combine: only the combined writer's events inserts carry the
/// deadline and settlement a partition's revocation waits for, so no other writer may write a
/// leased batch. Also when the lease's fence was not made for `writer`
/// ([`crate::fence::Fence::for_writer`]): a revocation waits only for the inserts its own fence
/// counts. Nothing is written then.
pub async fn write_typed_leased(
    writer: &TypedWriter,
    processed: &Processed<'_>,
    started: Instant,
    lease: Option<&crate::fence::Lease>,
) {
    assert!(
        lease.is_none() || writer.clickhouse.combiner().is_some(),
        "a batch whose partition can move to another consumer is written only by the combined writer"
    );
    assert!(
        lease.is_none_or(|lease| writer.clickhouse.fenced_by(lease.fence())),
        "a leased batch is written only by the writer its fence was made for"
    );
    // A batch with no typed rows (unreadable, or refused whole) has no prefix and nothing to write.
    let Some(prefix) = processed.prefix() else {
        return;
    };
    // Only the keys are held: a row is built once this batch owns its insert and has room for it
    // in the byte bound. Catalog rows another batch in flight is inserting are waited for,
    // holding no permit; a row whose insert ended unacknowledged is claimed again.
    let keys = processed.catalog_keys();
    let mut pending: Vec<&typed::CatalogKey> = keys.iter().collect();
    while !pending.is_empty() {
        let claimed = writer
            .catalogs
            .claim(&prefix.values, pending.iter().copied());
        let mine: Vec<typed::CatalogKey> = claimed.mine.iter().map(|key| **key).collect();
        write_owned_catalogs(writer, processed, prefix.columns, &mine, started).await;
        for key in &claimed.mine {
            writer.catalogs.acknowledged(&prefix.values, key);
        }
        claimed.claim.acknowledged();
        pending = Vec::new();
        for (row, mut insert) in claimed.others {
            if insert.wait_for(|written| *written).await.is_err() {
                pending.push(row);
            }
        }
    }
    let event_columns = typed::columns(prefix.columns, &typed::EVENT_COLUMNS);
    let span_columns = typed::columns(prefix.columns, &typed::SPAN_COLUMNS);
    let (event_columns, span_columns) = (&event_columns, &span_columns);
    let spans = (0..processed.span_insert_count()).map(|index| {
        until_ok_since(started, "insert into observation_spans", move || {
            writer.clickhouse.insert(
                typed::SPANS,
                span_columns,
                processed.span_insert_bytes(index),
                move || processed.span_insert(index),
            )
        })
    });
    let events = async {
        let count = processed.event_insert_count();
        if count == 0 {
            return;
        }
        let Some(combiner) = writer.clickhouse.combiner() else {
            futures::future::join_all((0..count).map(|index| {
                until_ok_since(started, "insert into observation_events", move || {
                    writer.clickhouse.insert(
                        typed::EVENTS,
                        event_columns,
                        processed.event_insert_bytes(index),
                        move || processed.event_insert(index),
                    )
                })
            }))
            .await;
            return;
        };

        // Reserve before claiming the seed. A duplicate can wait for us holding bytes,
        // so the owner must never need another reservation. Repairs build one insert at
        // a time and reuse this space, including across position checks and retries.
        let bytes = (0..count)
            .map(|index| processed.event_insert_bytes(index))
            .max()
            .expect("nonempty event plan");
        let held = until_ok_since(started, "reserve event rows", || {
            writer.clickhouse.reserve(bytes)
        })
        .await;
        // The whole plan owns the seed. Only a single insert can travel in a group.
        let written = if let Some(mut rows) = processed.event_rows() {
            rows.held = Some(held);
            rows.lease = lease.cloned();
            combiner.write(event_columns, rows).await
        } else {
            let (seed, positions) = processed.event_identity();
            combiner.claim_separate(seed, positions, held).await
        };
        if let combine::Written::Separately(recovery) = written {
            let inserted = write_missing(
                writer,
                combiner,
                processed,
                event_columns,
                &recovery,
                started,
                lease,
            )
            .await;
            recovery.stored(inserted);
        }
    };
    futures::future::join(events, futures::future::join_all(spans)).await;
}

/// After a partial commit, rebuild only the missing positions under the same reservation.
/// An empty flush can confirm only the current insert. Later inserts may still be missing.
async fn write_missing(
    writer: &TypedWriter,
    combiner: &combine::Combiner,
    processed: &Processed<'_>,
    columns: &[(&str, &str)],
    recovery: &combine::Recovery,
    started: Instant,
    lease: Option<&crate::fence::Lease>,
) -> bool {
    let seed = recovery.seed();
    let clickhouse = &writer.clickhouse;
    let mut stored = until_ok_since(started, "read stored positions", || {
        combiner.stored_positions(clickhouse, seed)
    })
    .await;
    let mut remaining = recovery.positions.as_slice();
    let mut inserted = false;
    for index in 0..processed.event_insert_count() {
        let (positions, rest) = remaining.split_at(processed.event_insert_rows(index));
        remaining = rest;
        while let Some(body) = processed.missing_event_insert(index, &stored) {
            let body = bytes::Bytes::from(body);
            let body = &body;
            let previous = &stored;
            let progress = until_ok_since(
                started,
                "insert into observation_events (missing rows)",
                || async move {
                    // The attempt runs to its end in a task of its own, holding the seed and its
                    // bytes, even if this repair's caller is cancelled: no other writer takes the
                    // seed and reads its positions while this insert can still commit.
                    // Counted as sent until the attempt settles, so a partition taken from this
                    // consumer is let go only after it; none starts once the partition is taken.
                    let Some(sending) = crate::fence::sending(lease) else {
                        return Err("its partition was taken from this consumer".to_string());
                    };
                    let attempt: reqwest::Body = body.clone().into();
                    let (writer, keep) = (clickhouse.clone(), recovery.keep());
                    let owned: Vec<(String, String)> = columns
                        .iter()
                        .map(|(name, kind)| (name.to_string(), kind.to_string()))
                        .collect();
                    let result = tokio::spawn(async move {
                        let columns: Vec<(&str, &str)> = owned
                            .iter()
                            .map(|(name, kind)| (name.as_str(), kind.as_str()))
                            .collect();
                        let send = |sending: Arc<combine::Attempt>| {
                            let (writer, columns) = (&writer, &columns);
                            async move {
                                writer
                                    .insert_direct_as(
                                        Some(&sending),
                                        typed::EVENTS,
                                        columns,
                                        false,
                                        attempt,
                                    )
                                    .await
                            }
                        };
                        let result = combine::send_events(&writer, keep.taken(), send).await;
                        drop(keep);
                        drop(sending);
                        result
                    })
                    .await
                    .unwrap_or_else(|error| Err(format!("repair insert task: {error}")));
                    let Err(error) = result else {
                        return Ok(None);
                    };
                    let saved = until_ok_since(started, "verify repaired positions", || {
                        combiner.stored_positions(clickhouse, seed)
                    })
                    .await;
                    if positions.iter().all(|p| saved.contains(p)) {
                        return Ok(None);
                    }
                    for position in positions {
                        if saved.contains(position) && !previous.contains(position) {
                            return Ok(Some(saved));
                        }
                    }
                    Err(error)
                },
            )
            .await;
            inserted = true;
            let Some(saved) = progress else {
                break;
            };
            stored.extend(saved);
        }
    }
    debug_assert!(remaining.is_empty());
    inserted
}

/// Insert the catalog rows of `keys` a batch owns, one insert per table, in parallel, each
/// retried until acknowledged. Each body is measured one row at a time, then built only once its
/// insert holds a permit and room for its bytes, as event and span bodies are.
async fn write_owned_catalogs(
    writer: &TypedWriter,
    processed: &Processed<'_>,
    prefix: &[(&str, &str)],
    keys: &[typed::CatalogKey],
    started: Instant,
) {
    let writes = [typed::ENCODINGS, typed::BINDINGS, typed::RESOURCES]
        .into_iter()
        .map(|table| {
            let keys: Vec<typed::CatalogKey> = keys
                .iter()
                .filter(|key| key.table == table)
                .copied()
                .collect();
            (table, keys)
        })
        .filter(|(_, keys)| !keys.is_empty())
        .map(|(table, keys)| async move {
            let what = format!("insert into {table}");
            let columns = typed::columns(prefix, typed::catalog_columns(table));
            let bytes = processed.catalog_insert_bytes(table, &keys);
            until_ok_since(started, &what, || {
                writer.clickhouse.insert(table, &columns, bytes, || {
                    processed.catalog_insert(table, &keys)
                })
            })
            .await
        });
    futures::future::join_all(writes).await;
}

/// Insert catalog rows built after `prefix`'s columns, one insert per table, in parallel, each
/// retried until acknowledged: the replay's path, whose rows are built beforehand.
pub async fn write_catalogs(
    clickhouse: &ClickHouse,
    prefix: &[(&str, &str)],
    rows: &[&typed::CatalogRow],
    started: Instant,
) {
    let inserts = typed::catalog_inserts(prefix, rows);
    let writes = inserts.iter().map(|(table, body)| {
        let what = format!("insert into {table}");
        let columns = typed::columns(prefix, typed::catalog_columns(table));
        async move {
            until_ok_since(started, &what, || {
                clickhouse.insert(table, &columns, body.len(), || body.clone())
            })
            .await
        }
    });
    futures::future::join_all(writes).await;
}

/// The collector limits the copies it accepts, but a full queue leaves the original with
/// the caller. Without a partition window, bound those originals across all batches too.
struct Otlp<'a, O> {
    sink: &'a O,
    builds: Option<Semaphore>,
}

struct Request<'a> {
    signal: Signal,
    bytes: Cow<'a, [u8]>,
    _permit: Option<SemaphorePermit<'a>>,
}

impl<O> Otlp<'_, O> {
    /// Reserve before expanding a request. Keep the permit for as long as we hold its bytes,
    /// including a wait for queue space or a rebuild for the retrying writer.
    async fn build<'a>(&'a self, processed: &'a Processed<'_>, item: Item) -> Option<Request<'a>> {
        let permit = match &self.builds {
            Some(builds) => Some(builds.acquire().await.expect("never closed")),
            None => None,
        };
        let built = match item {
            Item::Request(index) => processed
                .request(index)
                .map(|bytes| (Signal::Logs, Cow::Owned(bytes))),
            Item::PointRequest(index) => processed
                .point_request(index)
                .map(|bytes| (Signal::Metrics, Cow::Owned(bytes))),
            Item::Metrics if processed.deferred_metrics => processed
                .build_header_metrics()
                .map(|bytes| (Signal::Metrics, Cow::Owned(bytes))),
            Item::Metrics => processed
                .metrics
                .as_deref()
                .map(|bytes| (Signal::Metrics, Cow::Borrowed(bytes))),
            Item::Letter(_) => None,
        };
        let Some((signal, bytes)) = built else {
            tracing::error!("Observation consumer could not build a planned request");
            return None;
        };
        Some(Request {
            signal,
            bytes,
            _permit: permit,
        })
    }
}

/// Release build capacity as soon as the sink copies the request, before its acknowledgement.
async fn send_otlp<C, O: OtlpSink<C>>(
    otlp: &Otlp<'_, O>,
    context: &C,
    processed: &Processed<'_>,
    item: Item,
    pending: &mut Pending<'_>,
) -> Result<O::Delivery, ()> {
    let request = otlp.build(processed, item).await.ok_or(())?;
    enqueue(
        || otlp.sink.submit(context, request.signal, &request.bytes),
        pending,
    )
    .await
}

/// Take, write and acknowledge batches until `stop` resolves or the source ends, with the default
/// [`Window`].
#[allow(clippy::too_many_arguments)]
pub async fn run<S, D, O, L, N>(
    source: &S,
    deployment: &D,
    otlp: &O,
    dead_letters: &L,
    counts: &mut N,
    typed: &TypedWriter,
    stop: impl Future<Output = ()>,
) where
    S: BatchSource,
    D: Deployment<Context = S::Context>,
    O: OtlpSink<S::Context>,
    L: DeadLetterSink<S::Context>,
    N: Counts<S::Context>,
{
    run_window(
        source,
        deployment,
        otlp,
        dead_letters,
        counts,
        typed,
        Window::default(),
        usize::MAX,
        stop,
    )
    .await;
}

/// One partition's batches in flight, in the order they were taken, each `Some` once everything
/// it produced is acknowledged; their bytes; and the batch set aside while the partition is full.
struct Lane<B> {
    batches: VecDeque<(u64, Option<B>)>,
    bytes: usize,
    parked: Option<B>,
    /// Whether the newest batch started was queued more than [`settings::BEHIND_AFTER`] before.
    behind: bool,
    /// What the event writer was last told: whether this partition's window is full, and behind.
    told: (bool, bool),
}

impl<B> Default for Lane<B> {
    fn default() -> Self {
        Self {
            batches: VecDeque::new(),
            bytes: 0,
            parked: None,
            behind: false,
            told: (false, false),
        }
    }
}

impl<B: Batch> Lane<B> {
    /// Whether a batch of `bytes` may start beside what the partition has in flight.
    fn has_room(&self, bytes: usize, window: Window) -> bool {
        let (count, room) = self.limits(window);
        self.batches.is_empty() || (self.batches.len() < count && self.bytes + bytes <= room)
    }

    /// The window's count and bytes for this partition: [`settings::BEHIND_WINDOW`] times both
    /// while it is behind, so a backlog clears with more of its batches in flight.
    fn limits(&self, window: Window) -> (usize, usize) {
        let times = if self.behind {
            settings::BEHIND_WINDOW
        } else {
            1
        };
        (
            window.per_partition.saturating_mul(times),
            window.bytes_per_partition.saturating_mul(times),
        )
    }

    /// Whether the set-aside batch may start.
    fn parked_ready(&self, window: Window) -> bool {
        self.parked
            .as_ref()
            .is_some_and(|batch| self.has_room(batch.payload().len(), window))
    }

    /// Count `batch` in flight as the loop's `id`th.
    fn start(&mut self, batch: &B, id: u64) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |now| u64::try_from(now.as_millis()).unwrap_or(u64::MAX));
        let queued = batch.origin().arrival_time_unix_ms;
        self.behind = queued > 0
            && u128::from(now.saturating_sub(queued)) > settings::BEHIND_AFTER.as_millis();
        self.bytes += batch.payload().len();
        self.batches.push_back((id, None));
    }

    /// Tell the event writer whether `partition`'s window is full: its batches in flight reach the
    /// window's count or bytes, or a batch waits for room; and whether the partition is behind
    /// ([`crate::combine::Combiner::window_full`]).
    fn report(&mut self, partition: u64, window: Window, typed: &TypedWriter) {
        let (count, room) = self.limits(window);
        let full = self.parked.is_some() || self.batches.len() >= count || self.bytes >= room;
        let told = (full, full && self.behind);
        if told != self.told {
            self.told = told;
            if let Some(combiner) = typed.clickhouse.combiner() {
                combiner.window_full(partition, full, told.1);
            }
        }
    }
}

/// The run's lanes. However the run ends (a stop, the source's end, or its future dropped), the
/// event writer is told that the windows it last heard were full are not: the writer can outlive
/// the run, and another run on it starts with every window empty.
struct Lanes<'w, B> {
    lanes: HashMap<u64, Lane<B>>,
    typed: &'w TypedWriter,
}

impl<B> std::ops::Deref for Lanes<'_, B> {
    type Target = HashMap<u64, Lane<B>>;

    fn deref(&self) -> &Self::Target {
        &self.lanes
    }
}

impl<B> std::ops::DerefMut for Lanes<'_, B> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.lanes
    }
}

impl<B> Drop for Lanes<'_, B> {
    fn drop(&mut self) {
        if let Some(combiner) = self.typed.clickhouse.combiner() {
            for (&partition, lane) in &self.lanes {
                if lane.told.0 {
                    combiner.window_full(partition, false, false);
                }
            }
        }
    }
}

/// [`run`], keeping up to `window` batches in flight, and the unpacked copies of the batches being
/// processed and written within `unpacked_bytes` across the process.
///
/// Each batch reserves [`process::unpacked_charge`] before it is decoded (the larger of 12 times its
/// packed size, what framing it allocates, and 640 bytes a record or span contribution plus 32 a
/// value, plus 4 KiB), keeps it through its typed inserts and OTLP requests and their retries,
/// then keeps only [`process::Processed::letters_charge`] while its dead letters are written, and
/// gives that back once they are written or the batch is dropped (a stop, say). A batch over
/// the bound reserves all of it. While a batch waits for room it keeps its place in its source, so
/// a source that bounds what it holds (the in-process queue) fills, and turns new batches away.
#[allow(clippy::too_many_arguments)]
pub async fn run_window<'s, S, D, O, L, N>(
    source: &'s S,
    deployment: &D,
    otlp: &O,
    dead_letters: &L,
    counts: &mut N,
    typed: &TypedWriter,
    window: Window,
    unpacked_bytes: usize,
    stop: impl Future<Output = ()>,
) where
    S: BatchSource,
    D: Deployment<Context = S::Context>,
    O: OtlpSink<S::Context>,
    L: DeadLetterSink<S::Context>,
    N: Counts<S::Context>,
{
    let otlp = Otlp {
        sink: otlp,
        builds: (window == Window::UNBOUNDED)
            .then(|| Semaphore::new(collector::REQUESTS_IN_FLIGHT)),
    };
    let counts = Shared(Mutex::new(counts));
    let bounds = Bounds {
        definitions: ByteBound::new(settings::DEFINITION_BYTES_IN_FLIGHT),
        unpacked: ByteBound::new(unpacked_bytes),
    };
    let mut lanes = Lanes {
        lanes: HashMap::new(),
        typed,
    };
    let mut in_flight = FuturesUnordered::new();
    // A batch taken that could not start or be set aside: no other batch is taken until it starts.
    let mut waiting: Option<S::Batch<'s>> = None;
    let mut taken: u64 = 0;
    // Why the loop ends once everything taken is acknowledged: a stop or the source's end.
    let mut ending: Option<&'static str> = None;
    // A stop starts nothing more; the source's end still writes every batch it handed out.
    let mut stopping = false;
    let mut read_paused_until: Option<tokio::time::Instant> = None;
    let mut last_totals = tokio::time::Instant::now();
    let mut stop = std::pin::pin!(stop);
    loop {
        // A stop that arrived meanwhile (during an acknowledgement, say: a Kafka commit runs then)
        // is seen before any waiting batch starts.
        if !stopping && stop.as_mut().now_or_never().is_some() {
            stopping = true;
            source.stopping();
            ending = Some(stop_ending(in_flight.is_empty()));
        }
        if !stopping {
            // A batch set aside starts first once its partition has room, and the partition is
            // read again.
            for (&partition, lane) in lanes.iter_mut() {
                if !lane.parked_ready(window) {
                    continue;
                }
                if let Some(batch) = lane.parked.take() {
                    lane.start(&batch, taken);
                    in_flight.push(written(
                        deployment,
                        &otlp,
                        dead_letters,
                        &counts,
                        typed,
                        &bounds,
                        batch,
                        (partition, taken),
                    ));
                    taken += 1;
                    source.resume(partition);
                    lane.report(partition, window, typed);
                }
            }
            if let Some(batch) = waiting.take() {
                let partition = batch.origin().partition;
                let lane = lanes.entry(partition).or_default();
                if lane.parked.is_some() {
                    waiting = Some(batch);
                } else if lane.has_room(batch.payload().len(), window) {
                    lane.start(&batch, taken);
                    in_flight.push(written(
                        deployment,
                        &otlp,
                        dead_letters,
                        &counts,
                        typed,
                        &bounds,
                        batch,
                        (partition, taken),
                    ));
                    taken += 1;
                    lane.report(partition, window, typed);
                } else {
                    // Its partition is full: set it aside and read the other partitions meanwhile.
                    lane.parked = Some(batch);
                    source.pause(partition);
                    lane.report(partition, window, typed);
                }
            }
        }
        // A stop drains: no new batch is taken or started, every batch started is finished and
        // acknowledged, and the source reports what it acknowledged; the batches taken but not
        // started are then handed back unacknowledged. A batch waiting out an outage holds the
        // stop until the platform's grace period ends the process; it and the batches after it in
        // its partition are then not acknowledged, and its source hands them out again.
        if let Some(ending) = ending {
            let all_started = waiting.is_none() && lanes.values().all(|lane| lane.parked.is_none());
            if in_flight.is_empty() && (stopping || all_started) {
                counts.with(|counts| counts.log_and_clear());
                tracing::info!("{ending}");
                source.stop();
                drop(waiting);
                return;
            }
        }
        let next_totals = last_totals + settings::TOTALS_INTERVAL;
        let read_paused = read_paused_until.is_some();
        tokio::select! {
            biased;
            () = &mut stop, if !stopping => {
                stopping = true;
                source.stopping();
                ending = Some(stop_ending(in_flight.is_empty()));
            }
            Some(((partition, id), batch)) = in_flight.next(), if !in_flight.is_empty() => {
                let Some(lane) = lanes.get_mut(&partition) else {
                    continue;
                };
                // A lane holds its batches in the order they were taken, so by ascending ID.
                if let Ok(slot) = lane.batches.binary_search_by_key(&id, |(taken, _)| *taken) {
                    lane.batches[slot].1 = Some(batch);
                }
                // Acknowledge the partition's written batches up to the first that is not.
                while lane.batches.front().is_some_and(|(_, batch)| batch.is_some()) {
                    if let Some((_, Some(batch))) = lane.batches.pop_front() {
                        lane.bytes -= batch.payload().len();
                        if batch.lease().is_none_or(crate::fence::Lease::current) {
                            source.acknowledge(&batch);
                        }
                    }
                }
                lane.report(partition, window, typed);
                if lane.batches.is_empty() && lane.parked.is_none() {
                    lanes.remove(&partition);
                }
            }
            // An idle source still logs the last batches' totals on time.
            () = tokio::time::sleep_until(next_totals) => {
                counts.with(|counts| counts.log_and_clear());
                last_totals = tokio::time::Instant::now();
            }
            () = tokio::time::sleep_until(read_paused_until.unwrap_or_else(tokio::time::Instant::now)), if read_paused => {
                read_paused_until = None;
            }
            received = source.next(), if ending.is_none() && waiting.is_none() && !read_paused => {
                match received {
                    Ok(Some(batch)) => {
                        if source.handed_over() {
                            if let Some(combiner) = typed.clickhouse.combiner() {
                                combiner.handed_over();
                            }
                        }
                        waiting = Some(batch);
                    }
                    Ok(None) => ending = Some("Observation consumer stopping: its source has ended"),
                    Err(error) => {
                        tracing::warn!(%error, "Observation consumer read failed");
                        read_paused_until = Some(tokio::time::Instant::now() + settings::BACKOFF_FIRST);
                    }
                }
            }
        }
    }
}

/// Why the loop ends on a stop, logging the drain when batches are still in flight.
fn stop_ending(nothing_in_flight: bool) -> &'static str {
    if nothing_in_flight {
        "Observation consumer stopping"
    } else {
        tracing::info!("Observation consumer draining: finishing the batches in flight");
        "Observation consumer stopping after its batches in flight"
    }
}

/// What the batches in flight across one process hold at once.
struct Bounds {
    /// Definitions' canonical bytes: [`settings::DEFINITION_BYTES_IN_FLIGHT`].
    definitions: ByteBound,
    /// Unpacked copies of batches being processed and written.
    unpacked: ByteBound,
}

/// Room for what the batches in flight hold (definitions, unpacked copies), counted in KiB.
pub struct ByteBound {
    kib: tokio::sync::Semaphore,
    total: u32,
}

impl ByteBound {
    pub fn new(bytes: usize) -> Self {
        let total = u32::try_from(bytes.div_ceil(1024).max(1)).unwrap_or(u32::MAX);
        Self {
            kib: tokio::sync::Semaphore::new(total as usize),
            total,
        }
    }

    /// Wait for `bytes` of room (all of it for more than there is).
    pub async fn reserve(&self, bytes: usize) -> Held<'_> {
        let kib = Self::kib(bytes, self.total);
        // The semaphore is never closed.
        if let Ok(permit) = self.kib.acquire_many(kib).await {
            permit.forget();
        }
        Held { bound: self, kib }
    }

    fn kib(bytes: usize, total: u32) -> u32 {
        u32::try_from(bytes.div_ceil(1024))
            .unwrap_or(u32::MAX)
            .clamp(1, total)
    }
}

/// Room held in a [`ByteBound`], released when dropped.
pub struct Held<'b> {
    bound: &'b ByteBound,
    kib: u32,
}

impl Held<'_> {
    /// Keep only `bytes` of the room held, releasing the rest now.
    pub fn keep(&mut self, bytes: usize) {
        let keep = ByteBound::kib(bytes, self.bound.total).min(self.kib);
        self.bound.kib.add_permits((self.kib - keep) as usize);
        self.kib = keep;
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.bound.kib.add_permits(self.kib as usize);
    }
}

/// [`handle`] one batch, and hand it back with its partition and its place in the loop's order.
#[allow(clippy::too_many_arguments)]
async fn written<B, D, O, L, N>(
    deployment: &D,
    otlp: &Otlp<'_, O>,
    dead_letters: &L,
    counts: &Shared<'_, N>,
    typed: &TypedWriter,
    bounds: &Bounds,
    batch: B,
    place: (u64, u64),
) -> ((u64, u64), B)
where
    B: Batch,
    D: Deployment<Context = B::Context>,
    O: OtlpSink<B::Context>,
    L: DeadLetterSink<B::Context>,
    N: Counts<B::Context>,
{
    if !batch.skipped() {
        let handled = handle(
            deployment,
            otlp,
            dead_letters,
            &batch,
            counts,
            typed,
            bounds,
        );
        // A batch whose partition is taken from this consumer is left to the consumer it moves to:
        // its writing ends here, and the loop does not acknowledge it.
        match batch.lease() {
            Some(lease) => {
                tokio::select! {
                    biased;
                    () = handled => {}
                    () = lease.lost() => {}
                }
            }
            None => handled.await,
        }
    }
    (place, batch)
}

/// Resolve, process and write one batch; the loop acknowledges it in its partition's order.
async fn handle<B, D, O, L, N>(
    deployment: &D,
    otlp: &Otlp<'_, O>,
    dead_letters: &L,
    batch: &B,
    counts: &Shared<'_, N>,
    typed: &TypedWriter,
    bounds: &Bounds,
) where
    B: Batch,
    D: Deployment<Context = B::Context>,
    O: OtlpSink<B::Context>,
    L: DeadLetterSink<B::Context>,
    N: Counts<B::Context>,
{
    let context = batch.context();
    let payload = batch.payload();
    // Reserved before the definitions' room, as every batch does, so no two wait on each other;
    // given back when the batch is written, or when this future is dropped. Framing the batch to
    // count its records happens within the size's share, which is given back before the batch
    // waits for its whole charge: a batch never holds room while it waits for more.
    let mut unpacked = {
        let framing = bounds
            .unpacked
            .reserve(process::framing_charge(payload))
            .await;
        let charge = process::unpacked_charge(payload);
        drop(framing);
        bounds.unpacked.reserve(charge).await
    };
    let ids = process::encoding_ids(payload);
    // Each attempt reserves room for the largest definitions the IDs could name, and keeps only
    // what they weigh once read; a failed attempt releases it before its backoff.
    let (verdict, _held) = until_ok("definition lookup", || async {
        let mut held = bounds
            .definitions
            .reserve(ids.len() * struct_observation_codec::MAX_DEFINITION_BYTES)
            .await;
        let verdict = deployment.resolve(context, &ids).await?;
        held.keep(match &verdict {
            Verdict::Check(definitions) => definitions
                .values()
                .map(|definition| definition.canonical_bytes().len())
                .sum(),
            Verdict::Refuse(_) => 0,
        });
        Ok::<_, LookupFailed>((verdict, held))
    })
    .await;
    let mut processed = match verdict {
        Verdict::Check(definitions) => process::process_for_delivery(
            payload,
            batch.origin(),
            deployment.prefix(context),
            &definitions,
            settings::MAX_REQUEST_BYTES,
            otlp.builds.is_some(),
        ),
        Verdict::Refuse(why) => process::refuse_whole(payload, batch.origin(), why),
    };
    // One stall clock for the whole batch's writing: the typed inserts and the deliveries.
    let started = Instant::now();
    write_typed_leased(typed, &processed, started, batch.lease()).await;
    let mut stall = Stall::since(started);
    let parts = (otlp, dead_letters, context, counts);
    deliver(
        parts.0,
        parts.1,
        parts.2,
        &processed,
        parts.3,
        &mut stall,
        Part::Requests,
    )
    .await;
    // Written and handed on: the batch keeps only what its dead letters are built from, so a
    // batch of refused records waiting on them does not hold back the batches behind it.
    processed.release_decoded();
    unpacked.keep(processed.letters_charge());
    deliver(
        parts.0,
        parts.1,
        parts.2,
        &processed,
        parts.3,
        &mut stall,
        Part::Letters,
    )
    .await;
    counts.with(|counts| counts.add(context, &processed));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_comes_back_when_a_holder_is_dropped_and_a_cancelled_wait_takes_none() {
        let bound = ByteBound::new(4 * 1024);
        let held = bound.reserve(3 * 1024).now_or_never().unwrap();
        // No room for 2 KiB beside 3: the wait is pending, then cancelled.
        let mut waiting = Box::pin(bound.reserve(2 * 1024));
        assert!((&mut waiting).now_or_never().is_none());
        drop(waiting);
        // The cancelled wait took nothing: 1 KiB is still free, and 4 once the holder is gone.
        drop(bound.reserve(1024).now_or_never().unwrap());
        assert!(bound.reserve(2 * 1024).now_or_never().is_none());
        drop(held);
        let all = bound.reserve(4 * 1024).now_or_never().unwrap();
        // A reservation over the bound takes all of it, and waits for all of it.
        assert!(bound.reserve(64 * 1024).now_or_never().is_none());
        drop(all);
        drop(bound.reserve(64 * 1024).now_or_never().unwrap());
    }

    #[test]
    fn dead_letters_are_bounded_per_key_and_reason_per_minute() {
        let mut bound = DeadLetterBound::new(500);
        for _ in 0..500 {
            assert!(bound.admit(1, "a", "value_type_mismatch"));
        }
        assert!(!bound.admit(1, "a", "value_type_mismatch"));
        // Another reason and another key have their own allowance.
        assert!(bound.admit(1, "a", "unknown_definition"));
        assert!(bound.admit(1, "b", "value_type_mismatch"));
        // A new minute starts again.
        assert!(bound.admit(2, "a", "value_type_mismatch"));
        // One installation bounds by reason alone.
        let mut one = DeadLetterBound::<()>::new(1);
        assert!(one.admit(1, &(), "value_type_mismatch"));
        assert!(!one.admit(1, &(), "value_type_mismatch"));
    }

    #[test]
    fn a_letter_submitted_in_the_next_minute_counts_there() {
        let mut bound = DeadLetterBound::new(2);
        assert!(bound.admit(1, "a", "value_type_mismatch"));
        // Its wait for queue space ran into minute 2.
        bound.charge(2, "a", "value_type_mismatch");
        assert!(bound.admit(2, "a", "value_type_mismatch"));
        assert!(!bound.admit(2, "a", "value_type_mismatch"));
    }
}
