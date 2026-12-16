//! The combined event writer, for one installation's server without Kafka: batches' event rows
//! go into one `observation_events` insert per group, whatever arrived within [`Combine::wait`]
//! up to [`Combine::max_bytes`], instead of one insert per batch.
//!
//! Each group is inserted directly ([`ClickHouse::insert_direct`]): ClickHouse writes it as parts
//! before it answers, with no asynchronous insert queue, so the group is the part. With
//! [`Combine::native`] its rows go as one `Native` block sorted by the table's key
//! ([`crate::native`]), which ClickHouse writes without parsing rows or sorting them. Building
//! the block takes as many bytes again as the group's rows, taken from the writer's byte bound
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
//! - On first use it waits until ClickHouse holds no insert into this database's table, in its
//!   queue or in progress, then reads the seeds stored in the last [`Combine::retain`] with their
//!   row counts, reading further back while it finds fewer than [`Combine::keep`], so a batch
//!   stored before a restart is still recognised after it. A batch with
//!   fewer rows stored than it holds is owned by its first copy, which writes only the missing
//!   rows ([`Written::Separately`]); the other copies wait for it.
//! - Only a batch whose events fit one insert is combined; a larger one keeps its per-batch
//!   inserts, every time, since the choice depends on the batch alone.
//! - A combined insert is retried with the same body, so ClickHouse drops a retry it already
//!   stored by the body's hash. ClickHouse 26.6 can answer such a dropped retry with
//!   `Invalid partition key size: 0` (`LOGICAL_ERROR`, code 49) instead of success, every time it
//!   is sent again. On that answer the writer counts the group's rows stored under its seeds, and
//!   takes the group as stored once they are all there.
//!
//! The seeds live in one process, so this holds only where one writer sees every batch: never
//! with Kafka, where the copies share the partitions.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::{mpsc, watch};

use crate::clickhouse::ClickHouse;
use crate::typed;

/// How the combined writer groups and remembers batches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Combine {
    /// How long a group waits for more batches after its first. Each group is one part per
    /// partition, and its batches are answered only after its insert.
    pub wait: Duration,
    /// A group's most bytes, its header included.
    pub max_bytes: usize,
    /// Whether a group goes as a sorted `Native` block rather than RowBinary rows.
    pub native: bool,
    /// How long a stored seed is remembered, and how far back the seeds are read on first use.
    pub retain: Duration,
    /// How many of the most recently stored seeds are remembered whatever their age.
    pub keep: usize,
}

impl Combine {
    /// The open-source server's: 1 s, 128 MiB, sorted `Native` blocks, 300 s and the newest
    /// 10,000 seeds. At high rates a group closes on its size before its wait. 10,000 is the
    /// inserts a table's own deduplication remembers (`non_replicated_deduplication_window`, set by
    /// the migrations), which drops a batch resent as its own insert: one insert per batch without
    /// combining. Combined, a batch is still recognised among as many batches.
    pub const OPEN_SOURCE: Combine = Combine {
        wait: Duration::from_secs(1),
        max_bytes: 128 << 20,
        native: true,
        retain: Duration::from_secs(300),
        keep: 10_000,
    };

    /// These groups, at most a quarter of a writer's byte bound of `bytes`: a group's rows and the
    /// room to build its block leave half the bound to the batches arriving meanwhile.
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
    /// The `RowBinaryWithNamesAndTypes` header every batch of the same columns shares.
    pub header: Vec<u8>,
    pub rows: Vec<u8>,
    /// The bytes these rows hold in the writer's bound ([`ClickHouse::reserve`]), taken before
    /// they were built and kept until their group's insert ends.
    pub held: Option<tokio::sync::OwnedSemaphorePermit>,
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

/// The ownership of a seed ClickHouse holds only some rows of, while its missing rows are written.
/// Dropped before [`Recovery::stored`] (its caller cancelled), the seed is as it was reloaded, and
/// the next copy owns it.
pub struct Recovery {
    seed: [u8; 16],
    reloaded: (usize, Instant),
    seen: Arc<Mutex<Seen>>,
    claim: Option<watch::Sender<bool>>,
}

impl Recovery {
    pub fn seed(&self) -> [u8; 16] {
        self.seed
    }

    /// The missing rows are stored: remember the seed, and let its copies go.
    pub fn stored(mut self) {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        seen.remember(self.seed, State::Stored(Instant::now()));
        if let Some(claim) = self.claim.take() {
            let _ = claim.send(true);
        }
    }
}

impl std::fmt::Debug for Recovery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recovery")
            .field("seed", &hex::encode(self.seed))
            .finish_non_exhaustive()
    }
}

impl Drop for Recovery {
    fn drop(&mut self) {
        if self.claim.is_some() {
            let (rows, at) = self.reloaded;
            let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
            seen.states.insert(self.seed, State::Reloaded(rows, at));
        }
    }
}

struct Job {
    rows: Rows,
    columns: Vec<(&'static str, &'static str)>,
    claim: watch::Sender<bool>,
}

/// A group's insert: its body, built once and sent unchanged on every attempt (each attempt shares
/// it rather than copying it), and the bytes it holds.
struct Group {
    jobs: Vec<Job>,
    body: bytes::Bytes,
    native: bool,
    _held: Option<tokio::sync::OwnedSemaphorePermit>,
}

enum State {
    /// Stored, remembered at that time.
    Stored(Instant),
    Writing(watch::Receiver<bool>),
    /// Read from ClickHouse on first use, at that time: how many of the seed's rows it stores.
    Reloaded(usize, Instant),
}

impl State {
    fn since(&self) -> Option<Instant> {
        match self {
            State::Stored(at) | State::Reloaded(_, at) => Some(*at),
            State::Writing(_) => None,
        }
    }
}

struct Seen {
    states: HashMap<[u8; 16], State>,
    /// Stored and reloaded seeds, oldest first, with when they were remembered.
    order: VecDeque<([u8; 16], Instant)>,
    retain: Duration,
    keep: usize,
    /// How far back the first-use read went, and when.
    read: (Duration, Instant),
}

impl Seen {
    fn new(retain: Duration, keep: usize) -> Self {
        Self {
            states: HashMap::new(),
            order: VecDeque::new(),
            retain,
            keep,
            read: (retain, Instant::now()),
        }
    }

    fn remember(&mut self, seed: [u8; 16], state: State) {
        let Some(at) = state.since() else {
            return;
        };
        self.forget_before(at);
        self.states.insert(seed, state);
        self.order.push_back((seed, at));
    }

    /// Forget the seeds remembered longer than `retain` ago, except the newest `keep` and one
    /// being written again.
    fn forget_before(&mut self, now: Instant) {
        while let Some((seed, at)) = self.order.front().copied() {
            if self.order.len() <= self.keep || now.duration_since(at) < self.retain {
                return;
            }
            self.order.pop_front();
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
}

impl Combiner {
    /// Start the writer on `clickhouse`, which must not combine itself.
    pub fn start(clickhouse: ClickHouse, combine: Combine) -> Self {
        let (jobs, receiver) = mpsc::unbounded_channel();
        let (loaded_tx, loaded) = watch::channel(false);
        let seen = Arc::new(Mutex::new(Seen::new(combine.retain, combine.keep)));
        tokio::spawn(serve(
            clickhouse,
            receiver,
            seen.clone(),
            loaded_tx,
            combine,
        ));
        Self { jobs, seen, loaded }
    }

    /// Store one batch's event rows once. Returns when they are stored, by this call or an
    /// earlier one with the same seed, or when the batch must be written separately. Cancelling
    /// it after the rows are handed over still marks the seed stored once their insert is.
    pub async fn write(&self, columns: &[(&'static str, &'static str)], rows: Rows) -> Written {
        let mut loaded = self.loaded.clone();
        let _ = loaded.wait_for(|done| *done).await;
        let seed = rows.seed;
        let mut rows = Some(rows);
        loop {
            let mut waiting = {
                let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
                seen.forget_before(Instant::now());
                match seen.states.get(&seed) {
                    Some(State::Stored(_)) => return Written::Stored,
                    Some(State::Reloaded(stored, at)) => {
                        let count = rows.as_ref().map_or(0, |rows| rows.count);
                        if *stored >= count {
                            return Written::Stored;
                        }
                        let reloaded = (*stored, *at);
                        let (claim, receiver) = watch::channel(false);
                        seen.states.insert(seed, State::Writing(receiver));
                        return Written::Separately(Recovery {
                            seed,
                            reloaded,
                            seen: self.seen.clone(),
                            claim: Some(claim),
                        });
                    }
                    Some(State::Writing(receiver)) => receiver.clone(),
                    None => {
                        let (claim, receiver) = watch::channel(false);
                        seen.states.insert(seed, State::Writing(receiver.clone()));
                        let job = Job {
                            rows: rows.take().expect("rows are sent once"),
                            columns: columns.to_vec(),
                            claim,
                        };
                        if self.jobs.send(job).is_err() {
                            seen.states.remove(&seed);
                            panic!("the combined writer stopped");
                        }
                        receiver
                    }
                }
            };
            if waiting.wait_for(|stored| *stored).await.is_ok() {
                return Written::Stored;
            }
            // The insert ended without storing the rows: only when the writer's task is gone.
            if rows.is_none() {
                panic!("the combined writer stopped");
            }
            let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
            if matches!(seen.states.get(&seed), Some(State::Writing(receiver)) if receiver.has_changed().is_err())
            {
                seen.states.remove(&seed);
            }
        }
    }

    /// The positions of `seed`'s event rows ClickHouse stores, among those ingested as far back
    /// as the first-use read went, and a minute more. Read whole, or an error.
    pub async fn stored_positions(
        &self,
        clickhouse: &ClickHouse,
        seed: [u8; 16],
    ) -> Result<HashSet<u16>, String> {
        let (back, at) = self
            .seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .read;
        let sql = format!(
            "SELECT DISTINCT Position FROM `{database}`.`{table}` WHERE BatchSeed = unhex('{seed}') \
             AND IngestedAt >= now64(9) - INTERVAL {window} SECOND FORMAT TSV",
            database = clickhouse.database(),
            table = typed::EVENTS,
            seed = hex::encode(seed),
            window = (back + at.elapsed()).as_secs() + 60,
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
}

async fn serve(
    clickhouse: ClickHouse,
    mut jobs: mpsc::UnboundedReceiver<Job>,
    seen: Arc<Mutex<Seen>>,
    loaded: watch::Sender<bool>,
    combine: Combine,
) {
    load(&clickhouse, &seen, combine).await;
    let _ = loaded.send(true);
    let mut carry: Option<Job> = None;
    loop {
        let first = match carry.take() {
            Some(job) => job,
            None => match jobs.recv().await {
                Some(job) => job,
                None => return,
            },
        };
        let deadline = tokio::time::Instant::now() + combine.wait;
        let mut bytes = first.rows.header.len() + first.rows.rows.len();
        let mut group = vec![first];
        while bytes < combine.max_bytes {
            match tokio::time::timeout_at(deadline, jobs.recv()).await {
                Ok(Some(job))
                    if job.rows.header == group[0].rows.header
                        && bytes + job.rows.rows.len() <= combine.max_bytes =>
                {
                    bytes += job.rows.rows.len();
                    group.push(job);
                }
                Ok(Some(job)) => {
                    carry = Some(job);
                    break;
                }
                _ => break,
            }
        }
        let group = assemble(&clickhouse, combine.native, group).await;
        tokio::spawn(insert(clickhouse.clone(), seen.clone(), group));
    }
}

/// The group's body, built here, one group at a time, and their held bytes become the body's.
/// With `native`, a sorted `Native` block when the room to build it is free in the writer's
/// bound (held only while it is built); otherwise RowBinary rows, each batch's freed once copied.
/// Either way the body is within the bound its rows were.
async fn assemble(clickhouse: &ClickHouse, native: bool, mut jobs: Vec<Job>) -> Group {
    let rows: usize = jobs.iter().map(|job| job.rows.rows.len()).sum();
    let total = jobs[0].rows.header.len() + rows;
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
    let room = (native && crate::native::supports(&columns))
        .then(|| clickhouse.try_reserve(rows))
        .flatten();
    if let Some(room) = room {
        let pieces: Vec<Vec<u8>> = jobs
            .iter_mut()
            .map(|job| std::mem::take(&mut job.rows.rows))
            .collect();
        let built = tokio::task::spawn_blocking(move || crate::native::block(&columns, pieces))
            .await
            .expect("the Native block builder does not panic");
        drop(room);
        match built {
            Ok(block) => {
                return Group {
                    jobs,
                    body: block.into(),
                    native: true,
                    _held: held,
                }
            }
            Err(pieces) => {
                for (job, rows) in jobs.iter_mut().zip(pieces) {
                    job.rows.rows = rows;
                }
            }
        }
    }
    let mut body = Vec::with_capacity(total);
    body.extend_from_slice(&jobs[0].rows.header);
    for job in &mut jobs {
        body.extend_from_slice(&std::mem::take(&mut job.rows.rows));
    }
    Group {
        jobs,
        body: body.into(),
        native: false,
        _held: held,
    }
}

async fn insert(clickhouse: ClickHouse, seen: Arc<Mutex<Seen>>, group: Group) {
    let started = Instant::now();
    let Group {
        jobs: group,
        body,
        native,
        _held,
    } = group;
    let columns = &group[0].columns;
    // Rows this group's insert stores are ingested after its first attempt; a minute's margin
    // covers clock differences. Fixed for the group, so a long outage still finds them.
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_secs())
        .saturating_sub(60);
    let count: usize = group.iter().map(|job| job.rows.count).sum();
    let seeds: Vec<[u8; 16]> = group.iter().map(|job| job.rows.seed).collect();
    let (body, clickhouse, seeds) = (&body, &clickhouse, &seeds);
    crate::run::until_ok_since(
        started,
        "insert into observation_events (combined)",
        || async move {
            let attempt = body.clone().into();
            match clickhouse
                .insert_direct(typed::EVENTS, columns, native, attempt)
                .await
            {
                Err(error) if dropped_as_stored(&error) => {
                    if stored(clickhouse, seeds, since).await? >= count {
                        Ok(())
                    } else {
                        Err(error)
                    }
                }
                other => other,
            }
        },
    )
    .await;
    let now = Instant::now();
    let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
    for job in group {
        seen.remember(job.rows.seed, State::Stored(now));
        let _ = job.claim.send(true);
    }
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

/// The query counting the inserts into this database's events table that ClickHouse still holds,
/// queued or running.
fn busy_query(database: &str) -> String {
    let table = typed::EVENTS;
    format!(
        "SELECT (SELECT count() FROM system.asynchronous_inserts WHERE database = '{database}' \
         AND table = '{table}') + (SELECT count() FROM system.processes WHERE query_kind = 'Insert' \
         AND position(query, 'INSERT INTO `{database}`.`{table}`') > 0)"
    )
}

/// The farthest back the first-use read goes for [`Combine::keep`] seeds: a week.
const READ_BACK_MOST: Duration = Duration::from_secs(7 * 24 * 3_600);

/// The seeds stored in the last `back`, with their rows and their newest row's age in ms.
fn seeds_query(database: &str, back: Duration) -> String {
    format!(
        "SELECT hex(BatchSeed), count(), toUInt64(greatest(0, dateDiff('millisecond', \
         max(IngestedAt), now64(3)))) FROM `{database}`.`{table}` WHERE IngestedAt >= \
         now64(9) - INTERVAL {back} SECOND GROUP BY BatchSeed FORMAT TSV",
        table = typed::EVENTS,
        back = back.as_secs()
    )
}

/// Wait until ClickHouse holds no insert into this database's events table, then remember the
/// seeds it stored in the last `combine.retain`, with their row counts. While that finds fewer
/// than `combine.keep` seeds, it reads four times further back, up to [`READ_BACK_MOST`], and
/// remembers the newest `keep` of them as well.
async fn load(clickhouse: &ClickHouse, seen: &Mutex<Seen>, combine: Combine) {
    let database = clickhouse.database().to_string();
    let busy = busy_query(&database);
    let started = Instant::now();
    let (back, reloaded) =
        crate::run::until_ok_since(started, "combined writer: read stored seeds", || async {
            let busy = clickhouse.select(&busy).await?;
            if busy.trim() != "0" {
                return Err(format!(
                    "{} inserts into the events table still in ClickHouse",
                    busy.trim()
                ));
            }
            let mut back = combine.retain;
            let mut found: HashMap<[u8; 16], (usize, Duration)> = HashMap::new();
            loop {
                let text = clickhouse.select(&seeds_query(&database, back)).await?;
                for (seed, rows, age) in parse_seeds(&text)? {
                    let entry = found.entry(seed).or_insert((rows, age));
                    *entry = (entry.0.max(rows), entry.1.min(age));
                }
                if found.len() >= combine.keep || back >= READ_BACK_MOST {
                    return Ok((back, found));
                }
                back = (back * 4).min(READ_BACK_MOST);
            }
        })
        .await;
    let now = Instant::now();
    let mut reloaded: Vec<_> = reloaded.into_iter().collect();
    reloaded.sort_by_key(|(_, (_, age))| std::cmp::Reverse(*age));
    let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
    seen.read = (back, now);
    let count = reloaded.len();
    for (seed, (rows, age)) in reloaded {
        let at = now.checked_sub(age).unwrap_or(now);
        seen.remember(seed, State::Reloaded(rows, at));
    }
    seen.forget_before(now);
    tracing::info!(
        seeds = count,
        remembered = seen.order.len(),
        back_s = back.as_secs(),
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
        seen.remember([1; 16], State::Stored(start));
        seen.remember([2; 16], State::Stored(start + Duration::from_secs(200)));
        seen.forget_before(start + Duration::from_secs(299));
        assert!(matches!(seen.states.get(&[1; 16]), Some(State::Stored(_))));
        seen.forget_before(start + Duration::from_secs(300));
        assert!(!seen.states.contains_key(&[1; 16]));
        assert!(matches!(seen.states.get(&[2; 16]), Some(State::Stored(_))));
    }

    #[test]
    fn the_newest_seeds_are_remembered_past_the_retention() {
        let mut seen = Seen::new(Duration::from_secs(300), 2);
        let start = Instant::now();
        for n in 1..=3u8 {
            seen.remember(
                [n; 16],
                State::Stored(start + Duration::from_secs(u64::from(n))),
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
                State::Stored(start + Duration::from_micros(u64::from(n))),
            );
        }
        assert_eq!(seen.states.len(), 200_000);
    }

    #[test]
    fn only_this_databases_inserts_hold_the_start() {
        let query = busy_query("installation_a");
        assert!(query.contains("database = 'installation_a'"));
        assert!(query.contains("INSERT INTO `installation_a`.`observation_events`"));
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
