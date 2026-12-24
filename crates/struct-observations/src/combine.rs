//! The combined event writer, for one installation's server without Kafka: batches' event rows
//! go into one `observation_events` insert per group, whatever arrived within [`Combine::wait`]
//! up to [`Combine::max_bytes`], instead of one insert per batch. A group holds batches of one
//! column layout, and each layout has its own open group, so batches of different layouts
//! arriving interleaved never close each other's group.
//!
//! Each group is inserted directly ([`ClickHouse::insert_direct`]): ClickHouse writes it as parts
//! before it answers, with no asynchronous insert queue, so the group is the part. With
//! [`Combine::native`] its rows go as one `Native` block sorted by the table's key
//! ([`crate::native`]), which ClickHouse writes without parsing rows or sorting them. Building
//! the block reserves the output and scratch space from the writer's byte bound
//! only if they are free; otherwise the group goes as RowBinary rows. A batch is acknowledged only
//! once its group's insert is answered, so a wait of about a second keeps answers prompt.
//!
//! ClickHouse drops a re-sent insert by its body's hash, so a batch sent again inside another
//! group would be stored twice. Instead the writer drops it by the batch's seed: 16 random bytes
//! the SDK draws once per batch and resends unchanged, stored in every row as `BatchSeed`.
//! - A seed this process has stored is acknowledged without an insert; one being inserted is
//!   waited for.
//! - A stored seed is remembered for [`Combine::retain`], well past an SDK's retry budget, and
//!   the [`Combine::keep`] most recently stored seeds are remembered whatever their age. A batch
//!   resent after both, more than 300 s after it was stored and behind 10,000 newer batches, can be
//!   stored again.
//! - On first use without a [`SharedSeeds`], it waits for its fence: until ClickHouse's clock
//!   passes the moment its client was made plus the longer of
//!   [`crate::clickhouse::MAX_ATTEMPT_DEADLINE`] (30 s) and its insert timeout, as an earlier
//!   run's attempt carries a deadline no later than that: this version's at most 30 s after its
//!   sending, a version's before the cap at most its insert timeout after, when the timeout was
//!   not lowered across the upgrade. Then until ClickHouse runs no direct insert into this database's table that started
//!   before the fence, and holds no asynchronous insert entry or flush into it, whenever that
//!   arrived or started; only then does it load seeds. Direct inserts that start after the fence
//!   do not hold it up: a queue's consumer lets a partition go only once its inserts for it have
//!   settled ([`crate::fence`]), and combined writers never insert asynchronously. With one, it loads
//!   without waiting for the table to go idle: the [`SharedSeeds`] must keep each seed whose
//!   insert an earlier writer may still commit until that insert can no longer commit. It then
//!   reloads a bounded set of recent seeds and the newest seeds regardless of age. On overflow, misses are checked against storage during the retention
//!   window. The writer checks positions for a reloaded seed or a changed set of accepted
//!   records. One copy inserts any missing rows while the others wait.
//!   Its original byte reservation covers the entire recovery, including retries.
//! - Only a batch whose events fit one insert is combined; a larger one keeps its per-batch
//!   inserts and participates in the same seed and position checks.
//! - A combined insert is retried with the same body, so ClickHouse drops a retry it already
//!   stored by the body's hash. ClickHouse 26.6 can answer such a dropped retry with
//!   `Invalid partition key size: 0` (`LOGICAL_ERROR`, code 49) instead of success, every time it
//!   is sent again. On that answer the writer counts the group's rows stored under its seeds, and
//!   checks positions if the count falls short. On a lost acknowledgement it checks stored
//!   positions before retrying. A partially committed group repairs missing rows by seed.
//!
//! The seeds live in one process, so this holds only where one writer sees every batch. Writers
//! that share the table can share what they know through a [`SharedSeeds`]
//! ([`ClickHouse::sharing`]), asked once per group before its insert. Without one, a batch sent to
//! two writers is stored at least once.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch};

use crate::clickhouse::{ClickHouse, SEEDS_TABLE};
use crate::event_times::EventTimes;
use crate::shared::{Elsewhere, SharedSeeds, Taken};
use crate::typed;

/// How the combined writer groups and remembers batches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Combine {
    /// How long a group waits for more batches after its first reached the writer. Each group is
    /// one part per partition, and its batches are answered only after its insert.
    pub wait: Duration,
    /// A group's most bytes, its header included.
    pub max_bytes: usize,
    /// Whether a group goes as a sorted `Native` block rather than RowBinary rows.
    pub native: bool,
    /// How long a stored seed is remembered, and how far back the seeds are read on first use.
    pub retain: Duration,
    /// How many of the most recently stored seeds are remembered whatever their age.
    pub keep: usize,
    /// A group also closes once the batches of one source partition in it reach this many, or
    /// their bytes as the source handed them out reach `partition_bytes`. Unbounded without a
    /// queue. On a queue that holds a window of batches per partition in flight, at most that
    /// window: a busy partition closes its group once the window is in it instead of waiting out
    /// `wait`, so `wait` can be long at low rates without capping its batches per second.
    pub partition_batches: usize,
    pub partition_bytes: usize,
}

/// How long an open-source group waits for more batches after its first.
pub const GROUP_WAIT: Duration = Duration::from_secs(1);
/// An open-source group's most input bytes, before [`Combine::within`] caps them at a quarter of
/// the writer's budget. A group closes on this or on [`GROUP_WAIT`], whichever comes first, never
/// on a row count. It bounds what a group collects, not each part ClickHouse writes: a group
/// spanning several record days makes one part per day.
pub const GROUP_MAX_BYTES: usize = 64 << 20;

impl Combine {
    /// The open-source server's: [`GROUP_WAIT`], [`GROUP_MAX_BYTES`], sorted `Native` blocks,
    /// 300 s and the newest 10,000 seeds. 10,000 is the inserts a table's own deduplication
    /// remembers (`non_replicated_deduplication_window`, set by the migrations), which drops a
    /// batch resent as its own insert: one insert per batch without combining. Combined, a batch is
    /// still recognised among as many batches.
    pub const OPEN_SOURCE: Combine = Combine {
        wait: GROUP_WAIT,
        max_bytes: GROUP_MAX_BYTES,
        native: true,
        retain: Duration::from_secs(300),
        keep: 10_000,
        partition_batches: usize::MAX,
        partition_bytes: usize::MAX,
    };

    /// Limit grouping to one quarter of the writer's byte budget. A larger individual batch
    /// goes directly as RowBinary, with no wait for other batches or Native workspace.
    pub fn within(self, bytes: usize) -> Combine {
        Combine {
            max_bytes: self.max_bytes.min(bytes / 4),
            ..self
        }
    }
}

/// One batch's event rows, as [`crate::process::Processed::event_rows`] builds them.
pub struct Rows {
    pub seed: [u8; 16],
    /// How many rows `rows` holds.
    pub count: usize,
    /// Original batch positions in the same order as the accepted event rows.
    pub positions: Vec<u16>,
    /// Distinct UTC days touched by these rows.
    pub days: std::collections::BTreeSet<u64>,
    /// When its events happened: where rows an earlier copy stored would be.
    pub times: EventTimes,
    /// The rows' length as RowBinary, without the `RowBinaryWithNamesAndTypes` header.
    pub bytes: usize,
    /// The rows, by column.
    pub events: crate::native::EventColumns,
    /// The bytes these rows hold in the writer's bound ([`ClickHouse::reserve`]), taken before
    /// they were built and kept until their group's insert ends.
    pub held: Option<tokio::sync::OwnedSemaphorePermit>,
    /// The batch's partition in its source, and its bytes as the source handed it out
    /// ([`Combine::partition_batches`]).
    pub partition: u64,
    pub batch_bytes: usize,
    /// The batch's claim to its partition, on a queue that can move partitions between consumers:
    /// no insert of these rows starts once the partition is taken ([`crate::fence`]).
    pub lease: Option<crate::fence::Lease>,
}

/// What [`Combiner::write`] did with a batch.
#[derive(Debug)]
pub enum Written {
    /// Its rows are stored, by this call or an earlier one with the same seed.
    Stored,
    /// ClickHouse holds only some of its rows: write the missing ones, then call
    /// [`Recovery::stored`]. Until then this caller owns the seed, and a copy waits for it.
    Separately(Recovery),
}

type Signature = [u8; 32];

fn signature(positions: &[u16]) -> Signature {
    let mut digest = Sha256::new();
    for position in positions {
        digest.update(position.to_le_bytes());
    }
    digest.finalize().into()
}

/// Own a position check and any repair. The input rows are discarded before
/// rebuilding, but their reservation stays with this claim until it finishes.
pub struct Recovery {
    hold: Arc<Hold>,
    pub(crate) positions: Vec<u16>,
    /// When the batch's events happened.
    pub(crate) times: EventTimes,
    _held: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
    /// The seed, as the writers sharing the table gave it to this one, until the repair and any
    /// insert attempt it started have ended.
    taken: Option<Arc<Taken>>,
}

impl Recovery {
    #[allow(clippy::too_many_arguments)]
    fn new(
        seed: [u8; 16],
        previous: Option<State>,
        signature: Signature,
        seen: Arc<Mutex<Seen>>,
        claim: watch::Sender<Option<Signature>>,
        positions: Vec<u16>,
        times: EventTimes,
        held: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
        taken: Option<Arc<Taken>>,
    ) -> Recovery {
        Recovery {
            hold: Arc::new(Hold {
                seed,
                signature,
                seen,
                open: Mutex::new(Some((previous, claim))),
            }),
            positions,
            times,
            _held: held,
            taken,
        }
    }

    pub fn seed(&self) -> [u8; 16] {
        self.hold.seed
    }

    /// What one insert attempt of this repair holds until it ends, even if the repair is dropped
    /// first: this process's claim on the seed, the seed as the writers sharing the table gave
    /// it, and the reserved bytes.
    pub(crate) fn keep(&self) -> Keep {
        Keep {
            _hold: self.hold.clone(),
            _taken: self.taken.clone(),
            _held: self._held.clone(),
        }
    }

    pub fn stored(self, inserted: bool) {
        let hold = &self.hold;
        let Some((previous, claim)) = hold
            .open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return;
        };
        let mut seen = hold.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let prior = previous.as_ref().and_then(State::since);
        if let Some(at) = prior {
            seen.order.remove(&(at, hold.seed));
        }
        let now = Instant::now();
        if let Some(at) = if inserted { Some(now) } else { prior } {
            seen.remember(hold.seed, State::Stored(at, hold.signature));
        } else {
            // An overflow lookup found old data. A read is not a fresh insert:
            // leave it uncached rather than displacing a newer stored seed.
            seen.evicted = true;
            seen.states.remove(&hold.seed);
        }
        let _ = claim.send(Some(hold.signature));
    }
}

/// This process's claim on a seed under repair: a copy of the batch waits for it. A repair dropped
/// before [`Recovery::stored`] gives it up only once every insert attempt it started has ended.
struct Hold {
    seed: [u8; 16],
    signature: Signature,
    seen: Arc<Mutex<Seen>>,
    open: Mutex<Option<Open>>,
}

/// An unsettled claim: the seed's state before it, and the sender its waiters watch.
type Open = (Option<State>, watch::Sender<Option<Signature>>);

impl Drop for Hold {
    fn drop(&mut self) {
        let open = self
            .open
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some((previous, _claim)) = open {
            let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(previous) = previous {
                seen.remember(self.seed, previous);
            } else {
                // A cancelled repair may have committed a subset.
                seen.evicted = true;
                seen.states.remove(&self.seed);
            }
        }
    }
}

/// One repair insert attempt's hold on its claim, its seed and its bytes ([`Recovery::keep`]).
pub(crate) struct Keep {
    _hold: Arc<Hold>,
    _taken: Option<Arc<Taken>>,
    _held: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
}

impl Keep {
    /// The seed as the writers sharing the table gave it, if they did.
    pub(crate) fn taken(&self) -> Option<&Taken> {
        self._taken.as_deref()
    }
}

impl std::fmt::Debug for Recovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recovery")
            .field("seed", &hex::encode(self.hold.seed))
            .finish_non_exhaustive()
    }
}

struct Job {
    received: tokio::time::Instant,
    /// When it was handed to the group loop: its group closes [`Combine::wait`] after.
    arrived: tokio::time::Instant,
    repair: tokio::sync::oneshot::Sender<Recovery>,
    rows: Rows,
    columns: Vec<(&'static str, &'static str)>,
    claim: watch::Sender<Option<Signature>>,
    signature: Signature,
    /// The seed, as the writers sharing the table gave it to this one, until its insert ends.
    taken: Option<Taken>,
    /// How many times the writers sharing the table answered that another is writing it.
    asked: u32,
}

/// A group's insert: its body, the same bytes on every attempt (each attempt shares it rather
/// than copying it), and the bytes it holds.
struct Group {
    jobs: Vec<Job>,
    body: Body,
    _held: Option<tokio::sync::OwnedSemaphorePermit>,
}

enum Body {
    /// A sorted `Native` block of these columns, the group's columns without those left out.
    Native(bytes::Bytes, Vec<(&'static str, &'static str)>),
    /// RowBinary rows, written once from the batches' columns.
    Rows(bytes::Bytes),
}

enum State {
    /// Stored, remembered at that time.
    Stored(Instant, Signature),
    Writing(watch::Receiver<Option<Signature>>),
    /// Counts alone cannot distinguish two different subsets of the same batch.
    Reloaded(Instant),
}

impl State {
    fn since(&self) -> Option<Instant> {
        match self {
            State::Stored(at, _) | State::Reloaded(at) => Some(*at),
            State::Writing(_) => None,
        }
    }
}

struct Seen {
    states: HashMap<[u8; 16], State>,
    order: BTreeSet<(Instant, [u8; 16])>,
    retain: Duration,
    keep: usize,
    /// If the recent query filled its limit, check uncached seeds until
    /// even the newest omitted row is outside the retention interval.
    overflow: Option<Instant>,
    rebuilding: bool,
    evicted: bool,
    /// Until when batches another writer stored may arrive here unremembered: a queue moved some
    /// of its partitions to this writer ([`Combiner::handed_over`]).
    handed_over: Option<tokio::time::Instant>,
}

impl Seen {
    fn new(retain: Duration, keep: usize) -> Self {
        Self {
            states: HashMap::new(),
            order: BTreeSet::new(),
            retain,
            keep,
            overflow: None,
            rebuilding: false,
            evicted: false,
            handed_over: None,
        }
    }

    fn remember(&mut self, seed: [u8; 16], state: State) {
        let Some(at) = state.since() else {
            return;
        };
        self.forget_before(at);
        self.states.insert(seed, state);
        self.order.insert((at, seed));
        if self.order.len() >= self.keep {
            self.rebuilding = false;
        }
    }

    fn acknowledge(&mut self, seed: [u8; 16], signature: Signature, inserted: Option<Instant>) {
        if let Some(at) = inserted {
            self.remember(seed, State::Stored(at, signature));
        } else {
            // No new slot for a historical duplicate. Future misses must
            // check storage even if this was our first acknowledged group.
            self.evicted = true;
            self.states.remove(&seed);
        }
    }

    /// Forget the seeds remembered longer than `retain` ago, except the newest `keep` and one
    /// being written again.
    fn forget_before(&mut self, now: Instant) {
        while let Some((at, seed)) = self.order.first().copied() {
            if self.order.len() <= self.keep || now.duration_since(at) < self.retain {
                return;
            }
            self.order.pop_first();
            self.evicted = self.keep > 0;
            // Only the entry this one remembered: a seed remembered again later stays.
            if self.states.get(&seed).and_then(State::since) == Some(at) {
                self.states.remove(&seed);
            }
        }
    }
}

/// The process's combined writer. Its task starts with it, on the caller's runtime.
pub struct Combiner {
    jobs: mpsc::UnboundedSender<Job>,
    seen: Arc<Mutex<Seen>>,
    loaded: watch::Receiver<bool>,
    shared: Option<Arc<dyn SharedSeeds>>,
    /// The source partitions whose window is full: a group holding one of their batches closes a
    /// quarter of its wait after its earliest batch arrived, or at once if that time has passed
    /// ([`Combiner::window_full`]).
    full: watch::Sender<HashSet<u64>>,
}

impl Combiner {
    /// Start the writer on `clickhouse`, which must not combine itself.
    pub fn start(clickhouse: ClickHouse, combine: Combine) -> Self {
        Self::launch(clickhouse, combine, None)
    }

    /// Start the writer on `clickhouse`, which must not combine itself, for one of several
    /// writers combining into the same table: each group's seeds are asked about first.
    pub fn start_sharing(
        clickhouse: ClickHouse,
        combine: Combine,
        shared: Arc<dyn SharedSeeds>,
    ) -> Self {
        Self::launch(clickhouse, combine, Some(shared))
    }

    fn launch(
        clickhouse: ClickHouse,
        combine: Combine,
        shared: Option<Arc<dyn SharedSeeds>>,
    ) -> Self {
        let (jobs, receiver) = mpsc::unbounded_channel();
        let (loaded_tx, loaded) = watch::channel(false);
        let (full, flushed) = watch::channel(HashSet::new());
        let seen = Arc::new(Mutex::new(Seen::new(combine.retain, combine.keep)));
        tokio::spawn(serve(
            clickhouse,
            receiver,
            seen.clone(),
            loaded_tx,
            combine,
            shared.clone().map(|shared| (shared, jobs.downgrade())),
            flushed,
        ));
        Self {
            jobs,
            seen,
            loaded,
            shared,
            full,
        }
    }

    /// Store one batch's event rows once. Returns when they are stored, by this call or an
    /// earlier one with the same seed, or when the batch must be written separately. Cancelling
    /// it after the rows are handed over still marks the seed stored once their insert is.
    pub async fn write(&self, columns: &[(&'static str, &'static str)], rows: Rows) -> Written {
        self.write_received(columns, rows, tokio::time::Instant::now())
            .await
    }

    pub(crate) async fn write_received(
        &self,
        columns: &[(&'static str, &'static str)],
        rows: Rows,
        received: tokio::time::Instant,
    ) -> Written {
        self.claim(rows, Some((columns, received))).await
    }

    /// Claim the complete seed before writing a plan that spans multiple inserts.
    pub(crate) async fn claim_separate(
        &self,
        seed: [u8; 16],
        positions: Vec<u16>,
        times: EventTimes,
        held: tokio::sync::OwnedSemaphorePermit,
    ) -> Written {
        let rows = Rows {
            seed,
            count: positions.len(),
            positions,
            days: BTreeSet::new(),
            times,
            bytes: 0,
            events: crate::native::EventColumns::default(),
            held: Some(held),
            partition: 0,
            batch_bytes: 0,
            lease: None,
        };
        self.claim(rows, None).await
    }

    async fn claim(
        &self,
        rows: Rows,
        group: Option<(&[(&'static str, &'static str)], tokio::time::Instant)>,
    ) -> Written {
        let mut loaded = self.loaded.clone();
        loaded
            .wait_for(|done| *done)
            .await
            .expect("the combined writer stopped during startup");
        let seed = rows.seed;
        let signature = signature(&rows.positions);
        let mut rows = Some(rows);
        loop {
            let mut repair = None;
            let next = {
                let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
                let now = Instant::now();
                seen.forget_before(now);
                match (seen.states.get(&seed), group) {
                    (Some(State::Stored(_, saved)), _) if *saved == signature => {
                        return Written::Stored
                    }
                    (Some(State::Writing(receiver)), _) => Ok(receiver.clone()),
                    (None, Some((columns, received)))
                        if !seen.rebuilding && seen.overflow.is_none_or(|until| now >= until) =>
                    {
                        let (claim, receiver) = watch::channel(None);
                        seen.states.insert(seed, State::Writing(receiver.clone()));
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        repair = Some(rx);
                        let job = Job {
                            received,
                            arrived: tokio::time::Instant::now(),
                            repair: tx,
                            rows: rows.take().expect("rows are sent once"),
                            columns: columns.to_vec(),
                            claim,
                            signature,
                            taken: None,
                            asked: 0,
                        };
                        if self.jobs.send(job).is_err() {
                            seen.states.remove(&seed);
                            panic!("the combined writer stopped");
                        }
                        Ok(receiver)
                    }
                    _ => {
                        let (claim, receiver) = watch::channel(None);
                        let previous = seen.states.insert(seed, State::Writing(receiver));
                        let rows = rows.take().expect("recovery owns the input");
                        Err(Recovery::new(
                            seed,
                            previous,
                            signature,
                            self.seen.clone(),
                            claim,
                            rows.positions,
                            rows.times,
                            rows.held.map(Arc::new),
                            None,
                        ))
                    }
                }
            };
            let mut waiting = match next {
                Ok(waiting) => waiting,
                Err(mut recovery) => {
                    // The repair checks stored positions, so only another writer's write waits.
                    if let Some(shared) = &self.shared {
                        recovery.taken = Some(Arc::new(take(shared, seed).await));
                    }
                    return Written::Separately(recovery);
                }
            };
            if let Some(rx) = repair {
                let result = rx.await;
                if let Ok(recovery) = result {
                    return Written::Separately(recovery);
                }
            }
            // A concurrent copy may have used a different set of definitions.
            // Recheck under the lock if it did not store our exact positions.
            if let Ok(saved) = waiting.wait_for(Option::is_some).await {
                if *saved == Some(signature) {
                    return Written::Stored;
                }
                continue;
            }
            assert!(rows.is_some(), "the combined writer stopped");
        }
    }

    /// The source's window of batches in flight for `partition` is full, or has room again. While
    /// it is full, a group holding one of its batches closes a quarter of [`Combine::wait`] after
    /// its earliest batch arrived rather than wait it out: no later batch of the partition is
    /// acknowledged before it, so the partition would wait too.
    pub fn window_full(&self, partition: u64, full: bool) {
        self.full.send_if_modified(|partitions| {
            if full {
                partitions.insert(partition)
            } else {
                partitions.remove(&partition)
            }
        });
    }

    /// A queue moved partitions to this writer: batches another writer stored, which this one never
    /// saw, can now arrive here. Batches received within the retention interval have their
    /// unfamiliar seeds checked against the table even if processing finishes later.
    pub fn handed_over(&self) {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.handed_over = Some(tokio::time::Instant::now() + seen.retain);
    }

    /// Recover every stored position whose event happened within `times`, the batch's own, including
    /// seeds older than the recent window.
    pub async fn stored_positions(
        &self,
        clickhouse: &ClickHouse,
        seed: [u8; 16],
        times: &EventTimes,
    ) -> Result<HashSet<u16>, String> {
        positions_for(clickhouse, seed, times).await
    }
}

/// Read only where the table holds the batch's event times, as [`existing`] does. An earlier
/// copy's event at a position has the time this copy's has.
async fn positions_for(
    clickhouse: &ClickHouse,
    seed: [u8; 16],
    times: &EventTimes,
) -> Result<HashSet<u16>, String> {
    let sql = format!(
        "SELECT DISTINCT Position FROM `{database}`.`{table}` \
         WHERE ({times}) AND BatchSeed = unhex('{seed}') FORMAT TSV",
        database = clickhouse.database(),
        table = typed::EVENTS,
        times = times.condition(),
        seed = hex::encode(seed),
    );
    clickhouse
        .select(&sql)
        .await?
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            line.parse()
                .map_err(|_| format!("stored positions: not a position: {line}"))
        })
        .collect()
}

/// Once the cache starts evicting, an acknowledged batch can still be among
/// ClickHouse's newest writes. Commits and responses need not be in order,
/// and a dropped duplicate can look like a successful write. Check the seeds
/// together before constructing another group, only where the table holds these
/// batches' event times: a resent batch has the same ones, however late it comes,
/// so the read grows with the group's times and not with the table.
async fn existing<'a>(
    clickhouse: &ClickHouse,
    jobs: impl Iterator<Item = &'a Job> + Clone,
) -> Result<HashSet<[u8; 16]>, String> {
    let seeds: Vec<_> = jobs.clone().map(|job| job.rows.seed).collect();
    if seeds.is_empty() {
        return Ok(HashSet::new());
    }
    let query = format!(
        "SELECT DISTINCT hex(BatchSeed) FROM `{}`.`{}` \
         WHERE ({}) AND BatchSeed IN (SELECT seed FROM {SEEDS_TABLE}) FORMAT TSV",
        clickhouse.database(),
        typed::EVENTS,
        EventTimes::union(jobs.map(|job| &job.rows.times)).condition(),
    );
    let mut found = HashSet::new();
    for line in clickhouse.select_among(&query, &seeds).await?.lines() {
        let mut seed = [0; 16];
        hex::decode_to_slice(line, &mut seed).map_err(|e| e.to_string())?;
        found.insert(seed);
    }
    Ok(found)
}

/// Transfer the claim to its producer, which still has the original batch.
/// On a partial commit, keep the group's byte budget until all repairs end.
fn hand_back(
    job: Job,
    seen: &Arc<Mutex<Seen>>,
    held: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
) {
    let recovery = Recovery::new(
        job.rows.seed,
        None,
        job.signature,
        seen.clone(),
        job.claim,
        job.rows.positions,
        job.rows.times,
        held.or_else(|| job.rows.held.map(Arc::new)),
        job.taken.map(Arc::new),
    );
    let _ = job.repair.send(recovery);
}

/// The first wait for a seed another writer is writing; each wait doubles up to [`MOST_WAIT`].
const FIRST_WAIT: Duration = Duration::from_millis(50);
const MOST_WAIT: Duration = Duration::from_secs(1);

fn backoff(asked: u32) -> Duration {
    FIRST_WAIT.saturating_mul(1 << asked.min(5)).min(MOST_WAIT)
}

/// Ask the writers sharing the table about the group's seeds, in one call. A batch another may
/// have stored is handed back to check its stored positions. One another is writing joins a later
/// group after a wait, unwritten and unacknowledged meanwhile; so does the whole group on an error.
async fn ask_shared(
    shared: &Arc<dyn SharedSeeds>,
    requeue: &mpsc::WeakUnboundedSender<Job>,
    seen: &Arc<Mutex<Seen>>,
    jobs: &mut Vec<Job>,
) {
    let seeds: Vec<[u8; 16]> = jobs.iter().map(|job| job.rows.seed).collect();
    let answers = match shared.before_write(&seeds).await {
        Ok(answers) if answers.len() == seeds.len() => answers,
        Ok(answers) => {
            tracing::warn!(
                seeds = seeds.len(),
                answers = answers.len(),
                "the writers sharing the table answered for a different number of batch seeds; asking again"
            );
            give_back(shared, &seeds, &answers);
            vec![Elsewhere::Writing; seeds.len()]
        }
        Err(error) => {
            tracing::warn!(%error, seeds = seeds.len(), "could not ask the writers sharing the table about batch seeds; asking again");
            vec![Elsewhere::Writing; seeds.len()]
        }
    };
    let mut kept = Vec::with_capacity(jobs.len());
    for (mut job, answer) in jobs.drain(..).zip(answers) {
        match answer {
            Elsewhere::New => {
                job.taken = Some(Taken::new(job.rows.seed, shared.clone()));
                kept.push(job);
            }
            Elsewhere::MaybeStored => {
                job.taken = Some(Taken::new(job.rows.seed, shared.clone()));
                hand_back(job, seen, None);
            }
            Elsewhere::Writing => {
                let wait = backoff(job.asked);
                job.asked += 1;
                let requeue = requeue.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(wait).await;
                    if let Some(jobs) = requeue.upgrade() {
                        let _ = jobs.send(job);
                    }
                });
            }
        }
    }
    *jobs = kept;
}

/// After an answer this writer can't use: give back each seed it was given (answered `New` or
/// `MaybeStored` in its place), so none stays held. A seed another writer is writing stays theirs.
fn give_back(shared: &Arc<dyn SharedSeeds>, seeds: &[[u8; 16]], answers: &[Elsewhere]) {
    for (seed, answer) in seeds.iter().zip(answers) {
        if matches!(answer, Elsewhere::New | Elsewhere::MaybeStored) {
            shared.done(*seed);
        }
    }
}

/// Take `seed` from the writers sharing the table for a repair, once no other is writing it.
async fn take(shared: &Arc<dyn SharedSeeds>, seed: [u8; 16]) -> Taken {
    let mut asked = 0;
    loop {
        match shared.before_write(&[seed]).await {
            Ok(answer) if matches!(answer[..], [Elsewhere::New | Elsewhere::MaybeStored]) => {
                return Taken::new(seed, shared.clone());
            }
            Ok(answer) if answer.len() != 1 => {
                tracing::warn!(
                    answers = answer.len(),
                    "the writers sharing the table answered for a different number of batch seeds; asking again"
                );
                give_back(shared, &[seed], &answer);
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, "could not ask the writers sharing the table about a batch seed; asking again");
            }
        }
        tokio::time::sleep(backoff(asked)).await;
        asked += 1;
    }
}

async fn separate_known(clickhouse: &ClickHouse, seen: &Arc<Mutex<Seen>>, jobs: &mut Vec<Job>) {
    let (evicted, handed_over) = {
        let seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
        if !seen.evicted && seen.handed_over.is_none() {
            return;
        }
        (seen.evicted, seen.handed_over)
    };
    let batch = jobs
        .iter()
        .filter(|job| evicted || handed_over.is_some_and(|until| job.received < until));
    let found = crate::run::until_ok_since(Instant::now(), "check evicted seeds", || {
        existing(clickhouse, batch.clone())
    })
    .await;
    if found.is_empty() {
        return;
    }
    let mut fresh = Vec::with_capacity(jobs.len());
    for job in jobs.drain(..) {
        if found.contains(&job.rows.seed) {
            hand_back(job, seen, None);
        } else {
            fresh.push(job);
        }
    }
    *jobs = fresh;
}

async fn serve(
    clickhouse: ClickHouse,
    mut jobs: mpsc::UnboundedReceiver<Job>,
    seen: Arc<Mutex<Seen>>,
    loaded: watch::Sender<bool>,
    combine: Combine,
    shared: Option<(Arc<dyn SharedSeeds>, mpsc::WeakUnboundedSender<Job>)>,
    mut full: watch::Receiver<HashSet<u64>>,
) {
    load(&clickhouse, &seen, combine, shared.is_some()).await;
    let _ = loaded.send(true);
    let mut groups = Groups::new(combine);
    while let Some(group) = groups.next(&mut jobs, &mut full).await {
        send_group(&clickhouse, &seen, combine, shared.as_ref(), group).await;
    }
}

/// The groups being collected. One is open per column layout, so interleaved batches of different
/// columns each join their own group instead of closing the other's.
///
/// A group closes [`Combine::wait`] after the earliest of its batches reached the writer, so time
/// spent sending the groups before it, such as asking the writers sharing the table about their
/// seeds, counts against the wait, and it closes at once if one of its batches waited that long
/// (one put back after another writer was writing it). It closes sooner on its bytes, on one
/// partition's share of it ([`Collecting::push`]), on a batch of its columns it cannot take, or
/// once one of its partitions' windows is full and a quarter of the wait has passed since its
/// earliest batch arrived. That partition can take no batch until this group's are acknowledged,
/// so waiting longer only delays it; closing before the quarter would cut groups to a batch or two
/// whenever windows stay full under load, and the many small inserts would keep them full.
struct Groups {
    combine: Combine,
    open: Vec<Collecting>,
    /// Closed, in the order they are to be sent.
    closed: VecDeque<Collecting>,
}

impl Groups {
    fn new(combine: Combine) -> Self {
        Groups {
            combine,
            open: Vec::new(),
            closed: VecDeque::new(),
        }
    }

    /// The next group to send, or `None` once every batch is sent and no more can arrive.
    async fn next(
        &mut self,
        jobs: &mut mpsc::UnboundedReceiver<Job>,
        full: &mut watch::Receiver<HashSet<u64>>,
    ) -> Option<Collecting> {
        let mut flushing = true;
        loop {
            if let Some(group) = self.closed.pop_front() {
                return Some(group);
            }
            // First the batches that arrived while the last group was sent, no more than those, so
            // a steady stream never holds a group past its wait. Then every group that is due.
            for _ in 0..jobs.len() {
                let Ok(job) = jobs.try_recv() else { break };
                self.add(job);
            }
            let next = self.close_due(&full.borrow_and_update());
            if !self.closed.is_empty() {
                continue;
            }
            let received = tokio::select! {
                biased;
                changed = full.changed(), if flushing => {
                    // A writer dropped while its loop runs flushes nothing more.
                    flushing = changed.is_ok();
                    continue;
                }
                received = async {
                    match next {
                        Some(at) => tokio::time::timeout_at(at, jobs.recv()).await.ok(),
                        None => Some(jobs.recv().await),
                    }
                } => received,
            };
            match received {
                None => {}
                Some(Some(job)) => self.add(job),
                Some(None) if self.open.is_empty() => return None,
                Some(None) => self.closed.extend(self.open.drain(..)),
            }
        }
    }

    /// Put `job` in the open group of its columns, or in a new one if that group cannot take it.
    fn add(&mut self, job: Job) {
        let index = self
            .open
            .iter()
            .position(|group| group.jobs[0].columns == job.columns);
        let index = match index {
            Some(index) if self.open[index].join(&job, &self.combine) => {
                self.open[index].push(job, &self.combine);
                index
            }
            Some(index) => {
                let new = Collecting::new(job, &self.combine);
                self.closed
                    .push_back(std::mem::replace(&mut self.open[index], new));
                index
            }
            None => {
                self.open.push(Collecting::new(job, &self.combine));
                self.open.len() - 1
            }
        };
        if self.open[index].share || self.open[index].bytes >= self.combine.max_bytes {
            self.closed.push_back(self.open.swap_remove(index));
        }
    }

    /// Close every open group that is due now, and return when the next one is.
    fn close_due(&mut self, full: &HashSet<u64>) -> Option<tokio::time::Instant> {
        let now = tokio::time::Instant::now();
        let wait = self.combine.wait;
        let mut next = None;
        for group in std::mem::take(&mut self.open) {
            let at = group.closes(full, wait);
            if at <= now {
                self.closed.push_back(group);
            } else {
                next = Some(next.map_or(at, |next: tokio::time::Instant| next.min(at)));
                self.open.push(group);
            }
        }
        next
    }
}

/// A group of one column layout.
struct Collecting {
    jobs: Vec<Job>,
    /// Its insert's bytes so far, header included.
    bytes: usize,
    days: BTreeSet<u64>,
    /// [`Combine::wait`] after the earliest of its batches arrived.
    deadline: tokio::time::Instant,
    /// Each source partition's batches in it, and their bytes as the source handed them out.
    partitions: HashMap<u64, (usize, usize)>,
    /// One partition's share of it is full.
    share: bool,
}

impl Collecting {
    fn new(job: Job, combine: &Combine) -> Self {
        let mut group = Collecting {
            bytes: typed::names_and_types(&[], &job.columns).len(),
            days: job.rows.days.clone(),
            deadline: job.arrived + combine.wait,
            partitions: HashMap::new(),
            share: false,
            jobs: Vec::new(),
        };
        group.push(job, combine);
        group
    }

    /// Whether the group takes `job` (of the same columns): it arrived before the group's wait
    /// ended, however late the group is sent, and fits its bytes and record days, which then
    /// include the job's.
    fn join(&mut self, job: &Job, combine: &Combine) -> bool {
        job.arrived <= self.deadline
            && self.bytes + job.rows.bytes <= combine.max_bytes
            && typed::try_add_days(&mut self.days, &job.rows.days)
    }

    fn push(&mut self, job: Job, combine: &Combine) {
        self.bytes += job.rows.bytes;
        self.share |= fills_partition(&mut self.partitions, &job.rows, combine);
        self.deadline = self.deadline.min(job.arrived + combine.wait);
        self.jobs.push(job);
    }

    /// When it closes, while the windows of the partitions in `full` are.
    fn closes(&self, full: &HashSet<u64>, wait: Duration) -> tokio::time::Instant {
        if full
            .iter()
            .any(|partition| self.partitions.contains_key(partition))
        {
            self.deadline - wait + wait / 4
        } else {
            self.deadline
        }
    }
}

/// Count `rows` in its partition's share of the group: whether that share is now full.
fn fills_partition(
    partitions: &mut HashMap<u64, (usize, usize)>,
    rows: &Rows,
    combine: &Combine,
) -> bool {
    let (batches, bytes) = partitions.entry(rows.partition).or_default();
    *batches += 1;
    *bytes += rows.batch_bytes;
    *batches >= combine.partition_batches || *bytes >= combine.partition_bytes
}

/// Send a closed group: its seeds checked, then one insert, or each batch alone when there is no
/// room to join them.
async fn send_group(
    clickhouse: &ClickHouse,
    seen: &Arc<Mutex<Seen>>,
    combine: Combine,
    shared: Option<&(Arc<dyn SharedSeeds>, mpsc::WeakUnboundedSender<Job>)>,
    open: Collecting,
) {
    let Collecting {
        jobs: mut group,
        bytes,
        ..
    } = open;
    if let Some((shared, requeue)) = shared {
        ask_shared(shared, requeue, seen, &mut group).await;
        if group.is_empty() {
            return;
        }
    }
    separate_known(clickhouse, seen, &mut group).await;
    if group.is_empty() {
        return;
    }
    // Never wait while holding input permits. Under pressure, send each batch as its own
    // insert rather than joining them.
    let scratch = if group.len() > 1 {
        let Some(room) = clickhouse.try_reserve(bytes) else {
            for job in group {
                let single = assemble(clickhouse, None, None, vec![job]).await;
                tokio::spawn(insert(clickhouse.clone(), seen.clone(), single));
            }
            return;
        };
        Some(room)
    } else {
        None
    };
    let native = (combine.native && bytes <= combine.max_bytes).then_some(combine.max_bytes);
    let group = assemble(clickhouse, native, scratch, group).await;
    tokio::spawn(insert(clickhouse.clone(), seen.clone(), group));
}

/// The group's body, built here, one group at a time, and their held bytes become the body's.
/// With `native`, a sorted `Native` block when the room to build it is free in the writer's
/// bound, sharing `scratch`, the room a joined group took; the batches' columns are dropped once
/// it is built, and the output stays charged through retries. Otherwise, without waiting,
/// RowBinary rows written once from the batches' columns, a joined group's within the room it
/// took, and the columns dropped.
async fn assemble(
    clickhouse: &ClickHouse,
    native: Option<usize>,
    mut scratch: Option<tokio::sync::OwnedSemaphorePermit>,
    mut jobs: Vec<Job>,
) -> Group {
    let mut held: Option<tokio::sync::OwnedSemaphorePermit> = None;
    for job in &mut jobs {
        if let Some(permit) = job.rows.held.take() {
            match held.as_mut() {
                Some(all) => all.merge(permit),
                None => held = Some(permit),
            }
        }
    }
    let columns = jobs[0].columns.clone();
    let parts: Vec<crate::native::EventColumns> = jobs
        .iter_mut()
        .map(|job| std::mem::take(&mut job.rows.events))
        .collect();
    // The input permits cover the columns. Never wait for workspace here: other batches in the
    // queue can already own all remaining permits.
    let input: usize = parts
        .iter()
        .map(crate::native::EventColumns::heap_bytes)
        .sum();
    let covered = held.as_ref().map_or(0, |p| p.num_permits()) >= input.div_ceil(1024);
    let room = native.filter(|_| covered).and_then(|_| {
        let parts: Vec<&crate::native::EventColumns> = parts.iter().collect();
        crate::native::reservation(&columns, &parts).and_then(|bytes| {
            // Share the joined group's room and take only the extra Native space.
            let reserved = scratch.as_ref().map_or(0, |p| p.num_permits()) * 1024;
            if bytes <= reserved {
                return scratch.take();
            }
            let mut extra = clickhouse.try_reserve(bytes - reserved)?;
            if let Some(room) = scratch.take() {
                extra.merge(room);
            }
            Some(extra)
        })
    });
    let (Some(room), Some(limit)) = (room, native) else {
        let body = rows(&columns, parts);
        drop(scratch);
        return Group {
            jobs,
            body,
            _held: held,
        };
    };
    // A blocking task can outlive its caller. Keep both reservations with the allocations.
    let (built, columns, parts, permits, room) = tokio::task::spawn_blocking(move || {
        let views: Vec<&crate::native::EventColumns> = parts.iter().collect();
        match crate::native::block(&columns, &views, limit) {
            Some((block, kept)) => {
                drop(parts);
                let body = crate::native::retain_body(room, block.capacity());
                // Reserve enough to rebuild the original rows on partial success.
                let budget = held
                    .filter(|input| input.num_permits() > body.num_permits())
                    .unwrap_or(body);
                let sent = kept.iter().map(|&index| columns[index]).collect();
                (Some((block, sent)), columns, Vec::new(), Some(budget), None)
            }
            None => (None, columns, parts, held, Some(room)),
        }
    })
    .await
    .expect("the Native block builder does not panic");
    let body = match built {
        Some((block, sent)) => Body::Native(block.into(), sent),
        None => rows(&columns, parts),
    };
    drop(room);
    Group {
        jobs,
        body,
        _held: permits,
    }
}

/// The group's RowBinary body, written once from `parts`, which are then dropped.
fn rows(columns: &[(&'static str, &'static str)], parts: Vec<crate::native::EventColumns>) -> Body {
    let header = typed::names_and_types(&[], columns);
    Body::Rows(crate::native::rowbinary_body(&header, columns, &parts).into())
}

/// One events insert attempt: its own query ID, its deadline, and whether its request may be in
/// ClickHouse. It is marked sent once it holds an insert permit and its request can leave, with a
/// deadline ClickHouse enforces when the query starts ([`ClickHouse::insert_direct`]), and settled
/// once its end is known. While it is sent and not settled, the seeds it holds are not given back
/// ([`Taken`]), so dropping it there, as a runtime shutting down does, leaves them held.
///
/// Only once it holds its permit is it checked against its batches' leases and counted as sent in
/// their fence, in one step ([`Attempt::admit`]): a revocation waits for the attempts already sent,
/// never for one still waiting for a permit, which other inserts can hold until the revocation
/// itself returns. Such an attempt is refused when it gets its permit.
pub(crate) struct Attempt {
    pub(crate) query_id: String,
    leases: Vec<crate::fence::Lease>,
    /// Counted as sent in the leases' fence, from its admission until it has settled.
    counted: std::sync::Mutex<Option<crate::fence::Sending>>,
    /// Not sent: one of its batches' partitions was taken from this consumer first.
    refused: std::sync::atomic::AtomicBool,
    sent: Arc<std::sync::atomic::AtomicBool>,
    /// Milliseconds since the Unix epoch, by ClickHouse's clock, after which the query is refused.
    deadline: std::sync::atomic::AtomicU64,
    /// ClickHouse answered, so the query has ended there.
    answered: std::sync::atomic::AtomicBool,
    /// The insert permit the attempt was sent under, held until the attempt has settled: a query
    /// still running after its answer timed out keeps its slot.
    permit: std::sync::Mutex<Option<tokio::sync::OwnedSemaphorePermit>>,
}

impl Attempt {
    /// Whether the attempt may be sent: this consumer still owns every one of its batches'
    /// partitions under the lease it read the batch with. If so, it is counted as sent for them
    /// until it has settled ([`send_events`]); if not, it is refused.
    pub(crate) fn admit(&self) -> bool {
        let Some(counted) = crate::fence::sending(self.leases.iter()) else {
            self.refused
                .store(true, std::sync::atomic::Ordering::SeqCst);
            return false;
        };
        *self
            .counted
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(counted);
        true
    }

    pub(crate) fn sending(&self, deadline: u64) {
        use std::sync::atomic::Ordering::SeqCst;
        self.deadline.store(deadline, SeqCst);
        self.answered.store(false, SeqCst);
        self.sent.store(true, SeqCst);
    }

    pub(crate) fn answered(&self) {
        self.answered
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    /// Keep `permit` until the attempt has settled ([`send_events`]).
    pub(crate) fn hold(&self, permit: tokio::sync::OwnedSemaphorePermit) {
        *self
            .permit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(permit);
    }
}

/// One events insert attempt of the seeds in `taken`, sent by `send`. A timeout can leave later
/// partitions of a block committing after the first are already visible, and a request held up on
/// its way can still reach ClickHouse. So after a result ClickHouse did not give, this waits until
/// ClickHouse's clock is past the attempt's deadline, after which it refuses the request, and it no
/// longer holds the attempt, queued or running, before anything reads its positions. After an
/// answer from ClickHouse it waits only for the attempt to leave. Other inserts into the table,
/// this process's or another writer's, do not hold it up. `None` when the attempt was refused
/// before it was sent, because one of `leases`' partitions was taken ([`Attempt::admit`]).
pub(crate) async fn send_events<'t, 'l, F, Fut>(
    clickhouse: &ClickHouse,
    taken: impl IntoIterator<Item = &'t Taken>,
    leases: impl IntoIterator<Item = &'l crate::fence::Lease>,
    send: F,
) -> Option<Result<(), String>>
where
    F: FnOnce(Arc<Attempt>) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let attempt = Arc::new(Attempt {
        query_id: attempt_id(),
        leases: leases.into_iter().cloned().collect(),
        counted: Default::default(),
        refused: Default::default(),
        sent: Arc::default(),
        deadline: Default::default(),
        answered: Default::default(),
        permit: Default::default(),
    });
    for taken in taken {
        taken.follow(&attempt.sent);
    }
    let query_id = attempt.query_id.clone();
    let result = send(attempt.clone()).await;
    let sent = attempt.sent.load(std::sync::atomic::Ordering::SeqCst);
    if result.is_err() && sent {
        let fence = if attempt.answered.load(std::sync::atomic::Ordering::SeqCst) {
            0
        } else {
            attempt.deadline.load(std::sync::atomic::Ordering::SeqCst)
        };
        let sql = attempt_query(&query_id, fence);
        crate::run::until_ok_since(Instant::now(), "wait for an uncertain insert", || async {
            let held = clickhouse.select_settling(&sql).await?;
            if held.trim() == "0" {
                Ok(())
            } else {
                Err(format!("insert {query_id} still in ClickHouse"))
            }
        })
        .await;
    }
    attempt
        .permit
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    attempt
        .sent
        .store(false, std::sync::atomic::Ordering::SeqCst);
    attempt
        .counted
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if attempt.refused.load(std::sync::atomic::Ordering::SeqCst) {
        return None;
    }
    Some(result)
}

/// A query ID no other insert attempt shares: this process's random prefix and a count.
fn attempt_id() -> String {
    static PROCESS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let process = *PROCESS.get_or_init(rand::random);
    let count = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("struct-observations-{process:016x}-{count}")
}

/// How many reasons the insert `query_id` may still store rows: 1 while ClickHouse's clock has not
/// passed `deadline` (milliseconds since the Unix epoch), plus each place ClickHouse holds it,
/// running or queued for an asynchronous flush. 0 once it can store nothing more.
fn attempt_query(query_id: &str, deadline: u64) -> String {
    format!(
        "SELECT (toUnixTimestamp64Milli(now64(3)) <= {deadline}) + \
         (SELECT count() FROM system.processes WHERE query_id = '{query_id}') + \
         (SELECT count() FROM system.asynchronous_inserts WHERE has(entries.query_id, '{query_id}'))"
    )
}

async fn insert(clickhouse: ClickHouse, seen: Arc<Mutex<Seen>>, group: Group) {
    let started = Instant::now();
    let Group {
        jobs: group,
        body,
        _held: budget,
    } = group;
    // Rows this group's insert stores are ingested after its first attempt; a minute's margin
    // covers clock differences. Fixed for the group, so a long outage still finds them.
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_secs())
        .saturating_sub(60);
    let count: usize = group.iter().map(|job| job.rows.count).sum();
    let seeds: Vec<[u8; 16]> = group.iter().map(|job| job.rows.seed).collect();
    let (payload, clickhouse, seeds) = (&body, &clickhouse, &seeds);
    let all = &group[0].columns;
    let jobs = &group;
    let outcome = crate::run::until_ok_since(
        started,
        "insert into observation_events (combined)",
        || async move {
            let send = |sending: Arc<Attempt>| async move {
                let (columns, native, attempt): (&[(&str, &str)], bool, reqwest::Body) =
                    match payload {
                        Body::Native(block, sent) => (sent, true, block.clone().into()),
                        Body::Rows(rows) => (all, false, rows.clone().into()),
                    };
                clickhouse
                    .insert_direct_as(Some(&sending), typed::EVENTS, columns, native, attempt)
                    .await
            };
            let taken = jobs.iter().filter_map(|job| job.taken.as_ref());
            let leases = jobs.iter().filter_map(|job| job.rows.lease.as_ref());
            // A batch whose partition was taken from this consumer is not sent again: each copy
            // goes back to check what is stored, and its caller ends with the partition.
            let Some(result) = send_events(clickhouse, taken, leases, send).await else {
                return Ok(None);
            };
            match result {
                Err(error) => {
                    // A lost HTTP acknowledgement can outlive ClickHouse's
                    // block cache. Never replay before checking the records.
                    let confirmed = crate::run::until_ok_since(started, "verify insert", || {
                        stored(clickhouse, seeds, since)
                    })
                    .await;
                    if !dropped_as_stored(&error) || confirmed < count {
                        // ClickHouse can remember an insert longer than the
                        // seed cache. Its original rows can predate this retry.
                        let mut any = false;
                        let mut all = true;
                        for job in jobs {
                            let saved = crate::run::until_ok_since(started, "verify seed", || {
                                positions_for(clickhouse, job.rows.seed, &job.rows.times)
                            })
                            .await;
                            any |= job.rows.positions.iter().any(|p| saved.contains(p));
                            all &= job.rows.positions.iter().all(|p| saved.contains(p));
                        }
                        if !any {
                            return Err(error);
                        }
                        // Missing positions must be repaired individually.
                        return Ok(all.then_some(confirmed >= count));
                    }
                    Ok(Some(true))
                }
                Ok(()) => Ok(Some(true)),
            }
        },
    )
    .await;
    // A producer can start rebuilding rows on another worker as soon as
    // hand_back wakes it. Free the old body before reusing its reservation.
    drop(body);
    let Some(recent) = outcome else {
        let held = budget.map(Arc::new);
        for job in group {
            hand_back(job, &seen, held.clone());
        }
        return;
    };
    let now = Instant::now();
    let mut taken = Vec::with_capacity(group.len());
    let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
    for job in group {
        seen.acknowledge(job.rows.seed, job.signature, recent.then_some(now));
        let _ = job.claim.send(Some(job.signature));
        taken.extend(job.taken);
    }
    drop(seen);
    // Each seed goes back to the writers sharing the table with the seed cache unlocked.
    drop(taken);
}

/// ClickHouse's answer to an asynchronous insert whose every row it dropped as already stored
/// (ClickHouse 26.6: the flush's empty block has no partition key).
pub fn dropped_as_stored(error: &str) -> bool {
    error.contains("Code: 49.") && error.contains("Invalid partition key size: 0")
}

/// Seeds per count query: about 43 bytes each, well under ClickHouse's 256 KiB query size.
const SEEDS_PER_COUNT: usize = 1_000;

/// How many event rows ClickHouse stores under `seeds`, ingested since `since` (Unix seconds),
/// counted [`SEEDS_PER_COUNT`] seeds at a time. `IngestedAt`'s index limits the scan to that time.
async fn stored(clickhouse: &ClickHouse, seeds: &[[u8; 16]], since: u64) -> Result<usize, String> {
    let mut total = 0;
    for chunk in seeds.chunks(SEEDS_PER_COUNT) {
        total += clickhouse
            .select(&count_query(clickhouse.database(), chunk, since))
            .await
            .and_then(|text| {
                text.trim()
                    .parse::<usize>()
                    .map_err(|_| format!("stored rows: not a count: {}", text.trim()))
            })?;
    }
    Ok(total)
}

fn count_query(database: &str, seeds: &[[u8; 16]], since: u64) -> String {
    let list = seeds
        .iter()
        .map(|seed| format!("unhex('{}')", hex::encode(seed)))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "SELECT count() FROM `{database}`.`{table}` WHERE IngestedAt >= toDateTime64({since}, 9) \
         AND BatchSeed IN ({list}) FORMAT TSV",
        table = typed::EVENTS
    )
}

/// The query counting what may still store events an earlier run of this writer sent: 1 while
/// ClickHouse's clock has not passed `fence` (milliseconds since the Unix epoch), plus each insert
/// into this database's events table that ClickHouse holds, queued or running, and started before
/// `fence`. The fence is when the writer's client was made plus the furthest any attempt's
/// deadline lies after its sending ([`ClickHouse::fence`]): an earlier run's attempt carries a deadline no later than that, which ClickHouse checks when the query starts
/// ([`ClickHouse::insert_direct`]), so a request a proxy still held when that run ended either
/// starts before the fence or stores nothing. Other writers' direct inserts that start after it do
/// not count, so a busy table holds up the start only as long as its inserts from before.
///
/// Every entry in ClickHouse's asynchronous insert queue counts, and every asynchronous flush,
/// whenever they arrived or started: ClickHouse records no arrival time for a queued entry (its
/// `first_update` is when its flush is due), and entries queued before `started` leave the queue
/// when their flush begins and are not visible until it ends. The combined writers insert events
/// directly, so only a writer that still inserts them asynchronously (a version before combining)
/// keeps the queue busy. An asynchronous flush has its own query kind and ClickHouse
/// may format its identifiers without the backticks used by the original request.
fn busy_query(database: &str, fence: u64) -> String {
    let table = typed::EVENTS;
    format!(
        "SELECT (SELECT count() FROM system.asynchronous_inserts WHERE database = '{database}' \
         AND table = '{table}') + \
         (SELECT count() FROM system.processes \
         WHERE (query_kind = 'AsyncInsertFlush' \
         OR (query_kind = 'Insert' AND toUnixTimestamp64Milli(now64(3)) - elapsed * 1000 < {fence})) \
         AND position(replaceAll(query, '`', ''), 'INSERT INTO {database}.{table}') > 0) + \
         (toUnixTimestamp64Milli(now64(3)) <= {fence})"
    )
}

/// Milliseconds until ClickHouse's clock passes `fence`, or 0.
fn fence_query(fence: u64) -> String {
    format!(
        "SELECT greatest(0, toInt64({fence}) - toInt64(toUnixTimestamp64Milli(now64(3)))) \
         FORMAT TSV"
    )
}

/// Bound the startup response even after a burst of single-event batches.
const RECENT_LIMIT: usize = 50_000;

fn seeds_query(database: &str, back: Option<Duration>, limit: usize) -> String {
    let filter = back.map_or_else(String::new, |window| {
        format!(
            "WHERE IngestedAt >= now64(9) - INTERVAL {} SECOND ",
            window.as_secs()
        )
    });
    format!(
        "SELECT hex(BatchSeed), count(), toUInt64(greatest(0, dateDiff('millisecond', \
         max(IngestedAt), now64(3)))) FROM `{database}`.`{table}` {filter}\
         GROUP BY BatchSeed ORDER BY max(IngestedAt) DESC, BatchSeed LIMIT {limit} \
         SETTINGS max_rows_to_group_by = 100000, max_execution_time = 10 FORMAT TSV",
        table = typed::EVENTS,
    )
}

/// Retry a transient failure once. Repeated aggregation failures switch to
/// bounded point lookups while the in-memory floor is rebuilt.
async fn read_seeds(clickhouse: &ClickHouse, query: &str) -> Result<String, String> {
    match clickhouse.select(query).await {
        Ok(rows) => Ok(rows),
        Err(_) => clickhouse.select(query).await,
    }
}

/// The recent window can be sparse. Fetch the newest seeds across the retained
/// table in that case. Limiting both responses avoids loading an entire older burst.
///
/// Alone, the writer first waits until ClickHouse's clock is past its client's making plus the
/// longer of [`crate::clickhouse::MAX_ATTEMPT_DEADLINE`] and its insert timeout, and ClickHouse
/// holds no insert into the events table that started before then, nor any asynchronous entry or
/// flush into it ([`busy_query`]), so the read sees every row an earlier run of this process sent, a request
/// still held on its way when that run ended included. Inserts that start after, another copy's on
/// a queue whose partitions move between copies, do not hold it up: such a copy lets a partition go only once its inserts for it have settled
/// ([`crate::fence`]). With writers sharing the table it does not wait: any seed whose insert may
/// still be in ClickHouse, an earlier run's included, is held by the [`SharedSeeds`] until that
/// insert ends, so the writer is told to wait for it or to check its stored positions.
async fn load(clickhouse: &ClickHouse, seen: &Mutex<Seen>, combine: Combine, sharing: bool) {
    let database = clickhouse.database().to_string();
    let limit = RECENT_LIMIT.max(combine.keep);
    let recent = seeds_query(&database, Some(combine.retain), limit + 1);
    let floor = seeds_query(&database, None, combine.keep);
    let started = Instant::now();
    let (mut reloaded, overflow, rebuilding) =
        crate::run::until_ok_since(started, "combined writer: read stored seeds", || async {
            if !sharing {
                let fence = clickhouse.fence();
                let left = clickhouse.select(&fence_query(fence)).await?;
                let left: u64 = left
                    .trim()
                    .parse()
                    .map_err(|_| format!("ClickHouse's clock: not a wait: {}", left.trim()))?;
                if left > 0 {
                    tokio::time::sleep(Duration::from_millis(left + 1)).await;
                }
                let busy = clickhouse.select(&busy_query(&database, fence)).await?;
                if busy.trim() != "0" {
                    return Err(format!(
                        "{} inserts into the events table still in ClickHouse",
                        busy.trim()
                    ));
                }
            }
            // A dense table may exceed the bounded aggregation. Keep
            // malformed responses retryable, but fall back to exact lookups
            // on a failed query instead of blocking all writes at startup.
            let Ok(recent_rows) = read_seeds(clickhouse, &recent).await else {
                return Ok((Vec::new(), true, true));
            };
            let mut rows = parse_seeds(&recent_rows)?;
            if rows.len() < combine.keep {
                let Ok(floor_rows) = read_seeds(clickhouse, &floor).await else {
                    return Ok((Vec::new(), true, true));
                };
                rows = parse_seeds(&floor_rows)?;
            }
            let overflow = rows.len() > limit;
            rows.truncate(limit);
            Ok((rows, overflow, false))
        })
        .await;
    let now = Instant::now();
    reloaded.sort_by_key(|(_, _, age)| std::cmp::Reverse(*age));
    let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
    seen.evicted = combine.keep > 0 && (rebuilding || overflow || reloaded.len() >= combine.keep);
    seen.rebuilding = rebuilding && combine.keep > 0;
    if overflow {
        seen.overflow = Some(now + combine.retain);
    }
    for (seed, _, age) in reloaded {
        let at = now.checked_sub(age).unwrap_or(now);
        seen.remember(seed, State::Reloaded(at));
    }
    seen.forget_before(now);
    tracing::info!(
        remembered = seen.order.len(),
        overflow,
        ms = started.elapsed().as_millis() as u64,
        "the combined Observation writer read the batches ClickHouse stored recently"
    );
}

/// Every line of the seed read, or an error: a line that is not a seed, a count and an age means
/// the answer is not whole, and the read is retried before any seed is used.
fn parse_seeds(text: &str) -> Result<Vec<([u8; 16], usize, Duration)>, String> {
    text.lines()
        .filter(|line| !line.is_empty())
        .map(|line| {
            let mut fields = line.split('\t');
            let (Some(hex_seed), Some(rows), Some(age), None) =
                (fields.next(), fields.next(), fields.next(), fields.next())
            else {
                return Err(format!(
                    "stored seeds: not a seed, a count and an age: {line}"
                ));
            };
            let mut seed = [0u8; 16];
            hex::decode_to_slice(hex_seed, &mut seed)
                .map_err(|_| format!("stored seeds: not a seed: {line}"))?;
            let rows = rows
                .parse()
                .map_err(|_| format!("stored seeds: not a count: {line}"))?;
            let age = age
                .parse()
                .map(Duration::from_millis)
                .map_err(|_| format!("stored seeds: not an age: {line}"))?;
            Ok((seed, rows, age))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A job for the group loop: one row of `seed` on `partition`, handed over at `arrived`.
    fn job(seed: u8, partition: u64, arrived: tokio::time::Instant) -> Job {
        let (repair, _) = tokio::sync::oneshot::channel();
        let (claim, _) = watch::channel(None);
        Job {
            received: arrived,
            arrived,
            repair,
            rows: Rows {
                seed: [seed; 16],
                count: 1,
                positions: vec![0],
                days: BTreeSet::from([20_000]),
                times: EventTimes::default(),
                bytes: 10,
                events: crate::native::EventColumns::default(),
                held: None,
                partition,
                batch_bytes: 10,
                lease: None,
            },
            columns: Vec::new(),
            claim,
            signature: [0; 32],
            taken: None,
            asked: 0,
        }
    }

    const SECOND: Combine = Combine {
        wait: Duration::from_secs(1),
        ..Combine::OPEN_SOURCE
    };

    /// Form one group from `first` and what arrives after; the seeds in it and when it closed.
    async fn formed(
        first: Job,
        jobs: &mut mpsc::UnboundedReceiver<Job>,
        flush: &mut watch::Receiver<HashSet<u64>>,
    ) -> (Vec<u8>, tokio::time::Instant) {
        let mut groups = Groups::new(SECOND);
        groups.add(first);
        let group = groups.next(jobs, flush).await.unwrap();
        assert!(groups.open.is_empty() && groups.closed.is_empty());
        (seeds(&group), tokio::time::Instant::now())
    }

    fn seeds(group: &Collecting) -> Vec<u8> {
        group.jobs.iter().map(|job| job.rows.seed[0]).collect()
    }

    /// The group loop's clock is the test's: time moves only when every task waits.
    #[tokio::test(start_paused = true)]
    async fn a_group_closes_its_wait_after_its_first_batch_arrived_whatever_came_before() {
        let (send, mut jobs) = mpsc::unbounded_channel();
        let (_flush, mut flush) = watch::channel(HashSet::new());
        let start = tokio::time::Instant::now();
        let at = move |ms: u64| start + Duration::from_millis(ms);

        // Idle: the group waits the whole second, and takes what arrives within it.
        let late = send.clone();
        tokio::spawn(async move {
            tokio::time::sleep_until(at(900)).await;
            late.send(job(2, 0, at(900))).unwrap();
            tokio::time::sleep_until(at(1100)).await;
            late.send(job(3, 0, at(1100))).unwrap();
        });
        let (seeds, closed) = formed(job(1, 0, at(0)), &mut jobs, &mut flush).await;
        assert_eq!((seeds, closed), (vec![1, 2], at(1000)));

        // Batch 3 arrived at 1.1 s, while the previous group's shared check ran until 1.4 s: its
        // group waits the 700 ms left of its second.
        tokio::time::sleep_until(at(1400)).await;
        let (seeds, closed) = formed(jobs.recv().await.unwrap(), &mut jobs, &mut flush).await;
        assert_eq!((seeds, closed), (vec![3], at(2100)));
        tokio::time::sleep_until(at(3000)).await;
        send.send(job(4, 0, at(3000))).unwrap();
        tokio::time::sleep_until(at(3400)).await;
        send.send(job(5, 0, at(3400))).unwrap();
        let first = jobs.recv().await.unwrap();
        let (seeds, closed) = formed(first, &mut jobs, &mut flush).await;
        assert_eq!((seeds, closed), (vec![4, 5], at(4000)));

        // A check longer than the wait: the group closes at once, with the batches already there.
        send.send(job(6, 0, at(4000))).unwrap();
        send.send(job(7, 0, at(4100))).unwrap();
        tokio::time::sleep_until(at(5500)).await;
        let first = jobs.recv().await.unwrap();
        let (seeds, closed) = formed(first, &mut jobs, &mut flush).await;
        assert_eq!((seeds, closed), (vec![6, 7], at(5500)));

        // After an idle minute, the next group waits the whole second again.
        tokio::time::sleep_until(at(65_500)).await;
        send.send(job(8, 0, at(65_500))).unwrap();
        let first = jobs.recv().await.unwrap();
        let (seeds, closed) = formed(first, &mut jobs, &mut flush).await;
        assert_eq!((seeds, closed), (vec![8], at(66_500)));
    }

    /// A batch put back behind a fresher one joins its group and closes it at once: neither waits
    /// longer than the wait after it arrived.
    #[tokio::test(start_paused = true)]
    async fn an_earlier_batch_joining_a_group_brings_its_close_forward() {
        let (send, mut jobs) = mpsc::unbounded_channel();
        let (_flush, mut flush) = watch::channel(HashSet::new());
        let start = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let fresh = tokio::time::Instant::now();
        send.send(job(1, 0, fresh)).unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            send.send(job(2, 0, start)).unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
        let first = jobs.recv().await.unwrap();
        let (seeds, closed) = formed(first, &mut jobs, &mut flush).await;
        assert_eq!(
            (seeds, closed - fresh),
            (vec![1, 2], Duration::from_millis(200))
        );
    }

    /// A seed another writer is writing goes back to the queue after its backoff, and keeps the
    /// time it first arrived: it waits no second full wait, and is stored once it is this writer's.
    #[tokio::test(start_paused = true)]
    async fn a_requeued_batch_is_grouped_after_its_backoff_without_another_full_wait() {
        struct Busy(Mutex<u32>);
        impl SharedSeeds for Busy {
            fn before_write<'a>(
                &'a self,
                seeds: &'a [[u8; 16]],
            ) -> crate::shared::BoxFuture<'a, Result<Vec<Elsewhere>, String>> {
                Box::pin(async move {
                    // Each answer takes 300 ms; the first two say another writer has the seeds,
                    // the third fails, and later ones give them to this writer.
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    let mut asked = self.0.lock().unwrap();
                    *asked += 1;
                    match *asked {
                        1 | 2 => Ok(vec![Elsewhere::Writing; seeds.len()]),
                        3 => Err("unavailable".into()),
                        _ => Ok(vec![Elsewhere::New; seeds.len()]),
                    }
                })
            }
            fn done(&self, _: [u8; 16]) {}
        }
        let shared: Arc<dyn SharedSeeds> = Arc::new(Busy(Mutex::new(0)));
        let (send, mut jobs) = mpsc::unbounded_channel();
        let (_flush, mut flush) = watch::channel(HashSet::new());
        let seen = Arc::new(Mutex::new(Seen::new(Duration::from_secs(300), 0)));
        let start = tokio::time::Instant::now();
        send.send(job(1, 0, start)).unwrap();
        let mut rounds = Vec::new();
        loop {
            let first = jobs.recv().await.unwrap();
            let formed_at = tokio::time::Instant::now();
            let mut groups = Groups::new(SECOND);
            groups.add(first);
            let mut group = groups.next(&mut jobs, &mut flush).await.unwrap().jobs;
            let closed = tokio::time::Instant::now();
            ask_shared(&shared, &send.downgrade(), &seen, &mut group).await;
            rounds.push((formed_at - start, closed - formed_at, group.len()));
            if !group.is_empty() {
                assert!(group[0].taken.is_some(), "the seed is this writer's");
                break;
            }
        }
        let ms = |d: Duration| d.as_millis() as u64;
        let rounds: Vec<(u64, u64, usize)> = rounds
            .into_iter()
            .map(|(at, waited, kept)| (ms(at), ms(waited), kept))
            .collect();
        // Formed at once each time: the batch arrived at 0. Requeued after each answer (300 ms)
        // and its backoff (50, 100 then 200 ms).
        assert_eq!(
            rounds,
            vec![(0, 1000, 0), (1350, 0, 0), (1750, 0, 0), (2250, 0, 1)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_group_holding_a_batch_of_a_full_window_closes_at_once() {
        let (send, mut jobs) = mpsc::unbounded_channel();
        let (full, mut flush) = watch::channel(HashSet::new());
        let start = tokio::time::Instant::now();
        send.send(job(1, 0, start)).unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            full.send_modify(|full| {
                full.insert(5);
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
            full.send_modify(|full| {
                full.insert(0);
            });
            tokio::time::sleep(Duration::from_millis(100)).await;
            full.send_modify(|full| {
                full.remove(&0);
            });
            tokio::time::sleep(Duration::from_secs(10)).await;
        });
        let first = jobs.recv().await.unwrap();
        let (seeds, closed) = formed(first, &mut jobs, &mut flush).await;
        assert_eq!(
            (seeds, closed - start),
            (vec![1], Duration::from_millis(300)),
            "another partition's full window does not close it; its own does"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        // With room again, a batch of the partition waits as usual.
        let now = tokio::time::Instant::now();
        send.send(job(2, 0, now)).unwrap();
        let first = jobs.recv().await.unwrap();
        let (seeds, done) = formed(first, &mut jobs, &mut flush).await;
        assert_eq!((seeds, done - now), (vec![2], Duration::from_secs(1)));
    }

    /// A window that fills right after its batch arrived closes the group only a quarter of the
    /// wait after that batch, and takes what arrives meanwhile, so windows full under load still
    /// make groups of many batches.
    #[tokio::test(start_paused = true)]
    async fn a_full_window_closes_its_group_a_quarter_of_the_wait_after_its_first_batch() {
        let (send, mut jobs) = mpsc::unbounded_channel();
        let (full, mut flush) = watch::channel(HashSet::from([0]));
        let start = tokio::time::Instant::now();
        send.send(job(1, 0, start)).unwrap();
        let later = send.clone();
        tokio::spawn(async move {
            for (seed, ms) in [(2, 100), (3, 200), (4, 300)] {
                tokio::time::sleep_until(start + Duration::from_millis(ms)).await;
                later
                    .send(job(seed, seed.into(), tokio::time::Instant::now()))
                    .unwrap();
            }
        });
        let first = jobs.recv().await.unwrap();
        let (seeds, closed) = formed(first, &mut jobs, &mut flush).await;
        assert_eq!(
            (seeds, closed - start),
            (vec![1, 2, 3], Duration::from_millis(250))
        );
        // A batch that already waited a quarter of the wait closes its group at once.
        drop(full);
        let (_full, mut flush) = watch::channel(HashSet::from([0]));
        let first = jobs.recv().await.unwrap();
        let now = tokio::time::Instant::now();
        send.send(job(5, 0, now)).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let arrived = tokio::time::Instant::now();
        let (seeds, closed) = formed(first, &mut jobs, &mut flush).await;
        assert_eq!((seeds, closed - arrived), (vec![4, 5], Duration::ZERO));
    }

    /// [`job`], of the wide column layout.
    fn wide(seed: u8, partition: u64, arrived: tokio::time::Instant) -> Job {
        Job {
            columns: vec![("TailStates", "String")],
            ..job(seed, partition, arrived)
        }
    }

    /// Batches of both layouts queue while a group is sent for longer than the wait. Each layout's
    /// batches that arrived within one wait go together, not one insert a batch, and one that
    /// arrived after its group's wait ended starts the next group, with its own wait.
    #[tokio::test(start_paused = true)]
    async fn batches_queued_through_a_long_send_are_grouped_by_layout_and_arrival() {
        let (send, mut jobs) = mpsc::unbounded_channel();
        let (_full, mut full) = watch::channel(HashSet::new());
        let start = tokio::time::Instant::now();
        let at = move |ms: u64| start + Duration::from_millis(ms);
        for (seed, ms) in [(1, 0), (3, 400), (5, 1000), (7, 1900)] {
            send.send(job(seed, 0, at(ms))).unwrap();
            send.send(wide(seed + 1, 0, at(ms + 50))).unwrap();
        }
        tokio::time::sleep_until(at(2000)).await;
        let mut groups = Groups::new(SECOND);
        let mut sent = Vec::new();
        for _ in 0..4 {
            let group = groups.next(&mut jobs, &mut full).await.unwrap();
            sent.push((seeds(&group), tokio::time::Instant::now()));
        }
        assert_eq!(
            sent,
            [
                (vec![1, 3, 5], at(2000)),
                (vec![2, 4, 6], at(2000)),
                (vec![7], at(2900)),
                (vec![8], at(2950)),
            ]
        );
        drop(send);
        assert!(groups.next(&mut jobs, &mut full).await.is_none());
    }

    /// A partition whose full window is split between the layouts closes both their groups a
    /// quarter of the wait after each one's first batch; another partition's group waits on.
    #[tokio::test(start_paused = true)]
    async fn a_full_window_closes_every_layouts_group_that_holds_its_batches() {
        let (send, mut jobs) = mpsc::unbounded_channel();
        let (_full, mut full) = watch::channel(HashSet::from([5]));
        let start = tokio::time::Instant::now();
        let at = move |ms: u64| start + Duration::from_millis(ms);
        let mut other = wide(3, 6, at(0));
        other.columns.clear();
        other.columns.push(("Other", "String"));
        for job in [job(1, 5, at(0)), wide(2, 5, at(0)), other] {
            send.send(job).unwrap();
        }
        let mut groups = Groups::new(SECOND);
        for (seed, closes) in [(1, 250), (2, 250), (3, 1000)] {
            let group = groups.next(&mut jobs, &mut full).await.unwrap();
            assert_eq!(
                (seeds(&group), tokio::time::Instant::now()),
                (vec![seed], at(closes))
            );
        }
    }

    /// One partition's share closes the group of its own layout at once and leaves the other open.
    /// The channel closing sends what is left.
    #[tokio::test(start_paused = true)]
    async fn a_partitions_share_closes_only_the_layouts_group_it_fills() {
        let (send, mut jobs) = mpsc::unbounded_channel();
        let (_full, mut full) = watch::channel(HashSet::new());
        let start = tokio::time::Instant::now();
        for job in [wide(1, 0, start), job(2, 0, start), job(3, 0, start)] {
            send.send(job).unwrap();
        }
        let mut groups = Groups::new(Combine {
            partition_batches: 2,
            ..SECOND
        });
        let group = groups.next(&mut jobs, &mut full).await.unwrap();
        assert_eq!(seeds(&group), [2, 3]);
        drop(send);
        let group = groups.next(&mut jobs, &mut full).await.unwrap();
        assert_eq!(seeds(&group), [1]);
        assert_eq!(tokio::time::Instant::now(), start);
        assert!(groups.next(&mut jobs, &mut full).await.is_none());
    }

    #[test]
    fn a_seed_read_with_anything_but_seeds_and_counts_is_not_used() {
        let whole = format!("{}\t3\t10\n{}\t1\t0\n", "AB".repeat(16), "CD".repeat(16));
        assert_eq!(parse_seeds(&whole).unwrap().len(), 2);
        let cut = format!(
            "{}\t3\t0\nCode: 241. DB::Exception: memory limit",
            "AB".repeat(16)
        );
        assert!(parse_seeds(&cut).is_err());
    }

    #[test]
    fn a_count_query_stays_under_clickhouses_query_size_and_names_its_time() {
        let seeds = vec![[7u8; 16]; SEEDS_PER_COUNT];
        let query = count_query("db", &seeds, 1_800_000_000);
        assert!(query.len() < 256 * 1024 / 4, "{} bytes", query.len());
        assert!(query.contains("IngestedAt >= toDateTime64(1800000000, 9)"));
    }

    #[test]
    fn a_stored_seed_is_remembered_for_the_retention_and_forgotten_after() {
        let mut seen = Seen::new(Duration::from_secs(300), 0);
        let start = Instant::now();
        seen.remember([1; 16], State::Stored(start, [0; 32]));
        seen.remember(
            [2; 16],
            State::Stored(start + Duration::from_secs(200), [0; 32]),
        );
        seen.forget_before(start + Duration::from_secs(299));
        assert!(matches!(seen.states.get(&[1; 16]), Some(State::Stored(..))));
        seen.forget_before(start + Duration::from_secs(300));
        assert!(!seen.states.contains_key(&[1; 16]));
        assert!(matches!(seen.states.get(&[2; 16]), Some(State::Stored(..))));
    }

    #[test]
    fn the_open_source_group_closes_after_a_second_or_64_mib() {
        assert_eq!(Combine::OPEN_SOURCE.wait, Duration::from_secs(1));
        assert_eq!(Combine::OPEN_SOURCE.max_bytes, 64 << 20);
        assert_eq!(Combine::OPEN_SOURCE.within(1 << 30).max_bytes, 64 << 20);
        assert_eq!(Combine::OPEN_SOURCE.within(64 << 20).max_bytes, 16 << 20);
    }

    #[test]
    fn a_historical_confirmation_does_not_evict_a_newer_batch() {
        let mut seen = Seen::new(Duration::from_secs(300), 1);
        let start = Instant::now();
        seen.acknowledge([2; 16], [0; 32], Some(start));
        seen.acknowledge([1; 16], [0; 32], None);
        seen.forget_before(start + Duration::from_secs(600));
        assert!(seen.states.contains_key(&[2; 16]));
        assert!(!seen.states.contains_key(&[1; 16]));
    }

    #[test]
    fn the_newest_seeds_are_remembered_past_the_retention() {
        let mut seen = Seen::new(Duration::from_secs(300), 2);
        let start = Instant::now();
        for n in 1..=3u8 {
            seen.remember(
                [n; 16],
                State::Stored(start + Duration::from_secs(u64::from(n)), [0; 32]),
            );
        }
        seen.forget_before(start + Duration::from_secs(3_600));
        assert!(!seen.states.contains_key(&[1; 16]));
        assert!(seen.states.contains_key(&[2; 16]) && seen.states.contains_key(&[3; 16]));
    }

    #[test]
    fn however_many_seeds_arrive_none_is_forgotten_within_the_retention() {
        let mut seen = Seen::new(Duration::from_secs(300), 0);
        let start = Instant::now();
        for n in 0..200_000u32 {
            let mut seed = [0; 16];
            seed[..4].copy_from_slice(&n.to_be_bytes());
            seen.remember(
                seed,
                State::Stored(start + Duration::from_micros(u64::from(n)), [0; 32]),
            );
        }
        assert_eq!(seen.states.len(), 200_000);
    }

    #[test]
    fn only_this_databases_inserts_from_before_the_start_hold_it() {
        let query = busy_query("installation_a", 1_800_000_000_000);
        assert!(query.contains("elapsed * 1000 < 1800000000000"));
        assert!(query.contains("(toUnixTimestamp64Milli(now64(3)) <= 1800000000000)"));
        assert!(query.contains("database = 'installation_a'"));
        assert!(query.contains("query_kind = 'AsyncInsertFlush' OR (query_kind = 'Insert'"));
        assert!(query.contains("replaceAll(query, '`', '')"));
        assert!(query.contains("INSERT INTO installation_a.observation_events"));
    }

    #[test]
    fn only_clickhouses_empty_flush_error_counts_as_dropped() {
        let empty =
            "insert into observation_events: ClickHouse answered 500 Internal Server Error \
                     (code 49): Code: 49. DB::Exception: Invalid partition key size: 0: While \
                     executing WaitForAsyncInsert. (LOGICAL_ERROR)";
        assert!(dropped_as_stored(empty));
        assert!(!dropped_as_stored(
            "insert into observation_events: ClickHouse answered 500 Internal Server Error \
             (code 241): memory limit exceeded"
        ));
    }
}
