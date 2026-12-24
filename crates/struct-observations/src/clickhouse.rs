//! The typed writer's ClickHouse client: inserts over HTTP(S) as the writer's login, with the
//! writer's insert settings, at most [`INSERTS_IN_FLIGHT`] at once per process; and the cache of
//! catalog rows already written.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};

use crate::combine::{Attempt, Combine, Combiner};
use crate::shared::SharedSeeds;

/// Inserts one process holds in flight, whatever it reads; a login's concurrency caps derive from
/// it. Each insert waits for its flush, up to [`FLUSH_WINDOW_MS`], holding its permit and its
/// connection, so a process writes at most this many inserts per window when every permit is
/// taken: 64, the collector's connections per signal.
pub const INSERTS_IN_FLIGHT: usize = 64;
/// Bytes of insert bodies one process holds at once: an insert reserves its planned size before
/// its body is built and releases it with its permit. Four inserts at the 16 MiB cap
/// (`typed::MAX_INSERT_BYTES`), as many as the consumer held in flight before the fixed window:
/// ClickHouse holds about 49 MiB for each such insert while it waits in its window, so two
/// replicas stay under the writer login's 512 MB per server (revision 040), the same replicas x
/// per-process rule as its query cap. It bounds only when bodies are built, never their bytes or
/// their cuts.
pub const INSERT_BYTES_IN_FLIGHT: usize = 64 << 20;
/// How long ClickHouse holds a table's asynchronous insert buffer before it writes it as a part:
/// fixed, the collector's window, so one part takes every insert of the window.
pub const FLUSH_WINDOW_MS: &str = "3000";
/// The typed writer's insert settings (the writer's settings profile may hold them too; sending
/// them keeps an insert the same under any profile): deduplicated asynchronous inserts, flushed
/// a fixed [`FLUSH_WINDOW_MS`] after the buffer's first insert (the adaptive timer, which flushes
/// sooner when inserts are sparse, is off). Every insert into a table sends the same query and
/// settings, so ClickHouse buffers them together.
/// Also `throw_on_max_partitions_per_insert_block = 0`: inserts are cut at 100 record days
/// (`typed::MAX_INSERT_DAYS`), but an asynchronous flush can join several inserts into one block,
/// and a block over `max_partitions_per_insert_block` must not refuse every insert in it forever.
pub const INSERT_SETTINGS: [(&str, &str); 6] = [
    ("async_insert", "1"),
    ("wait_for_async_insert", "1"),
    ("async_insert_busy_timeout_max_ms", FLUSH_WINDOW_MS),
    ("async_insert_use_adaptive_busy_timeout", "0"),
    ("async_insert_deduplicate", "1"),
    ("throw_on_max_partitions_per_insert_block", "0"),
];
/// The combined writer's insert settings ([`ClickHouse::insert_direct`]): written as parts before
/// ClickHouse answers, with no asynchronous insert queue, and deduplicated by each block's hash
/// (`non_replicated_deduplication_window` on one server). Inserts are cut at 100 record days, as
/// in [`INSERT_SETTINGS`].
pub const DIRECT_INSERT_SETTINGS: [(&str, &str); 3] = [
    ("async_insert", "0"),
    ("insert_deduplicate", "1"),
    ("throw_on_max_partitions_per_insert_block", "0"),
];
/// An events attempt's statement reads its rows through `input()` under a deadline that calls
/// `now64()`, which ClickHouse counts as a SELECT whose result can change, so it would skip block
/// deduplication. A block that passes the deadline holds exactly the body's rows, so deduplication
/// stays sound: an attempt sent again with the same body is dropped as the plain insert's is.
const FENCED_DEDUPLICATION: (&str, &str) =
    ("deduplicate_insert_select", "enable_even_for_bad_queries");
/// When ClickHouse writes a table's buffered inserts as a part.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flush {
    /// A fixed [`FLUSH_WINDOW_MS`] after the buffer's first insert ([`INSERT_SETTINGS`]): the
    /// cloud's consumer.
    FixedWindow,
    /// ClickHouse's adaptive timer, which flushes sooner when inserts are sparse, waiting at most
    /// `max_ms` (`async_insert_busy_timeout_max_ms`), or as soon as the buffer holds `max_bytes`
    /// (`async_insert_max_data_size`): one installation's server.
    Adaptive { max_ms: u64, max_bytes: u64 },
}

impl Flush {
    /// The open-source server's default: up to 1 s or 64 MiB. Fewer, larger parts than
    /// ClickHouse's own 200 ms and 10 MiB, so less merge work per event at high rates.
    pub const OPEN_SOURCE: Flush = Flush::Adaptive {
        max_ms: OPEN_SOURCE_FLUSH_MAX_MS,
        max_bytes: OPEN_SOURCE_FLUSH_MAX_BYTES,
    };

    /// This flush's settings, sent with every insert after [`INSERT_SETTINGS`]' others.
    fn settings(self) -> Vec<(&'static str, String)> {
        match self {
            Flush::FixedWindow => INSERT_SETTINGS
                .iter()
                .filter(|(name, _)| FLUSH_SETTING_NAMES.contains(name))
                .map(|(name, value)| (*name, (*value).to_string()))
                .collect(),
            Flush::Adaptive { max_ms, max_bytes } => vec![
                ("async_insert_busy_timeout_max_ms", max_ms.to_string()),
                ("async_insert_use_adaptive_busy_timeout", "1".to_string()),
                ("async_insert_max_data_size", max_bytes.to_string()),
            ],
        }
    }
}

/// [`Flush::OPEN_SOURCE`]'s longest wait, in milliseconds.
pub const OPEN_SOURCE_FLUSH_MAX_MS: u64 = 1_000;
/// [`Flush::OPEN_SOURCE`]'s buffer size that flushes at once: 64 MiB.
pub const OPEN_SOURCE_FLUSH_MAX_BYTES: u64 = 64 << 20;
/// The settings of [`INSERT_SETTINGS`] that a [`Flush`] chooses.
const FLUSH_SETTING_NAMES: [&str; 2] = [
    "async_insert_busy_timeout_max_ms",
    "async_insert_use_adaptive_busy_timeout",
];

/// One insert attempt, flush wait included, before it is given up and retried.
pub const DEFAULT_INSERT_TIMEOUT: Duration = Duration::from_secs(30);
/// The furthest an events attempt's deadline lies after it is sent, whatever the insert timeout:
/// ClickHouse refuses an attempt that reaches it later. A writer starting without seeds shared
/// waits at least this long after its client was made ([`ClickHouse::fence`]), so an earlier run's
/// request still on its way, sent with any timeout, has started or can no longer start.
pub const MAX_ATTEMPT_DEADLINE: Duration = DEFAULT_INSERT_TIMEOUT;
/// Catalog rows remembered as written: (prefix values, table, ID, record day) entries.
pub const CATALOG_CACHE_ENTRIES: u64 = 200_000;
/// How long past its record day's end a cache entry is kept: a late record of that day still
/// finds it, and an entry for a past day is dropped before any current one is evicted.
pub const CATALOG_CACHE_GRACE: Duration = Duration::from_secs(3_600);

/// Where and as whom the typed writer inserts.
#[derive(Clone, Debug)]
pub struct Settings {
    /// e.g. `https://host:8443`.
    pub endpoint: String,
    pub username: String,
    pub password: String,
    pub database: String,
    pub timeout: Duration,
}

impl Settings {
    /// `CLICKHOUSE_ENDPOINT`, `CLICKHOUSE_USERNAME` (`observation_writer`), `CLICKHOUSE_PASSWORD`,
    /// `CLICKHOUSE_DATABASE` (default `default`) and `OBSERVATION_CLICKHOUSE_TIMEOUT_MS`
    /// (default 30 000), as the collector names the first four.
    pub fn from_env() -> Result<Self, String> {
        let required = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.is_empty())
                .ok_or_else(|| format!("{name} must be set for typed output"))
        };
        let timeout = match std::env::var("OBSERVATION_CLICKHOUSE_TIMEOUT_MS") {
            Err(_) => DEFAULT_INSERT_TIMEOUT,
            Ok(text) => Duration::from_millis(
                text.parse::<u64>()
                    .ok()
                    .filter(|ms| *ms > 0)
                    .ok_or_else(|| {
                        format!("OBSERVATION_CLICKHOUSE_TIMEOUT_MS must be a positive count of milliseconds, not {text:?}")
                    })?,
            ),
        };
        Ok(Self {
            endpoint: required("CLICKHOUSE_ENDPOINT")?
                .trim_end_matches('/')
                .to_string(),
            username: required("CLICKHOUSE_USERNAME")?,
            password: required("CLICKHOUSE_PASSWORD")?,
            database: std::env::var("CLICKHOUSE_DATABASE")
                .ok()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "default".into()),
            timeout,
        })
    }
}

/// The table of seeds a query sent by [`ClickHouse::select_among`] can read. Its format and
/// structure are parameters named after it.
pub(crate) const SEEDS_TABLE: &str = "batch_seeds";

/// The HTTP client, with the in-flight bound. A clone shares the client and the bound.
#[derive(Clone)]
pub struct ClickHouse {
    client: reqwest::Client,
    settings: Settings,
    permits: Arc<Semaphore>,
    reads: Arc<Semaphore>,
    /// Reads that settle a sent events attempt ([`ClickHouse::select_settling`]), apart from
    /// [`ClickHouse::select`]'s: a revocation waits for that settling, and the reads that hold the
    /// shared permits can belong to the task the revocation blocks.
    settling: Arc<Semaphore>,
    /// [`INSERT_BYTES_IN_FLIGHT`] in KiB, and how many there are.
    kib: Arc<Semaphore>,
    kib_total: u32,
    flush: Flush,
    /// Milliseconds added to this process's clock when setting an attempt's deadline: 0 except in
    /// tests of clock differences ([`ClickHouse::skewing_deadlines`]).
    deadline_skew_ms: i64,
    /// When the client was made: milliseconds since the Unix epoch, by this process's clock.
    created_ms: u64,
    /// [`MAX_ATTEMPT_DEADLINE`], except in tests ([`ClickHouse::capping_deadlines`]).
    deadline_cap: Duration,
    /// The combined event writer, started on first use: one installation's server without Kafka.
    combine: Option<(Combine, Arc<Combining>)>,
}

/// One combined writer, shared by a client and its clones: what it shares with other writers of
/// the same tables, and the writer once started. Setting what it shares and starting it take the
/// same lock, so a writer never starts without what was set before it.
#[derive(Default)]
struct Combining {
    shared: Mutex<Sharing>,
    writer: OnceLock<Combiner>,
    /// The fence made for this writer ([`crate::fence::Fence::for_writer`]), while it lasts.
    fence: Mutex<std::sync::Weak<crate::fence::Fence>>,
}

#[derive(Default)]
struct Sharing {
    with: Option<Arc<dyn SharedSeeds>>,
    started: bool,
}

impl ClickHouse {
    /// A client holding at most [`INSERTS_IN_FLIGHT`] inserts in flight: the typed writer's.
    pub fn new(settings: Settings) -> Result<Self, String> {
        Self::with_permits(settings, INSERTS_IN_FLIGHT)
    }

    /// A client holding at most `permits` inserts in flight.
    pub fn with_permits(settings: Settings, permits: usize) -> Result<Self, String> {
        Self::with_bounds(settings, permits, INSERT_BYTES_IN_FLIGHT)
    }

    /// A client holding at most `permits` inserts in flight, with no bound of its own on their
    /// bodies' bytes: for a caller whose batches are already bounded by their bytes, as one
    /// installation's in-process queue bounds them.
    pub fn with_inserts(settings: Settings, permits: usize) -> Result<Self, String> {
        Self::with_bounds(settings, permits, (u32::MAX as usize) * 1024)
    }

    /// A client holding at most `permits` inserts and `bytes` of their bodies at once.
    pub fn with_bounds(settings: Settings, permits: usize, bytes: usize) -> Result<Self, String> {
        let kib_total = u32::try_from(bytes.div_ceil(1024).max(1)).unwrap_or(u32::MAX);
        let client = http_client(settings.timeout, &[])?;
        Ok(Self {
            client,
            settings,
            permits: Arc::new(Semaphore::new(permits)),
            reads: Arc::new(Semaphore::new(permits.clamp(1, 4))),
            settling: Arc::new(Semaphore::new(permits.clamp(1, 4))),
            kib: Arc::new(Semaphore::new(kib_total as usize)),
            kib_total,
            flush: Flush::FixedWindow,
            deadline_skew_ms: 0,
            created_ms: unix_ms(SystemTime::now()),
            deadline_cap: MAX_ATTEMPT_DEADLINE,
            combine: None,
        })
    }

    /// This client, its TLS trusting `roots` as well as the public certificate authorities built
    /// in: for a ClickHouse whose certificate a private authority signed. Its connections are made
    /// afresh; its bounds stay as they were, shared with its clones.
    pub fn trusting(mut self, roots: &[reqwest::Certificate]) -> Result<Self, String> {
        self.client = http_client(self.settings.timeout, roots)?;
        Ok(self)
    }

    /// This client, flushed by `flush` instead of the fixed window. Its bounds stay as they were,
    /// shared with its clones.
    pub fn flushing(mut self, flush: Flush) -> Self {
        self.flush = flush;
        self
    }

    /// This client, setting its events insert attempts' deadlines as if its clock were `skew_ms`
    /// milliseconds ahead (behind when negative): for tests of a writer whose clock differs from
    /// ClickHouse's.
    #[doc(hidden)]
    pub fn skewing_deadlines(mut self, skew_ms: i64) -> Self {
        self.deadline_skew_ms = skew_ms;
        self
    }

    /// This client, writing batches' event rows through one combined writer by `combine`
    /// ([`crate::combine`]). Exact for a process that sees every batch, such as one installation's
    /// server without Kafka; writers that share the table also need [`ClickHouse::sharing`].
    pub fn combining(mut self, combine: Combine) -> Self {
        self.combine = Some((combine, Arc::default()));
        self
    }

    /// This client's combined writer, and its clones', asking `shared` about each group's seeds
    /// before its insert ([`crate::shared`]): for several writers combining into one table. Set it
    /// after [`ClickHouse::combining`] and before the writer starts, on first use.
    ///
    /// # Panics
    ///
    /// Without [`ClickHouse::combining`], once the writer has started, or when it already shares.
    pub fn sharing(self, shared: Arc<dyn SharedSeeds>) -> Self {
        let (_, combining) = self
            .combine
            .as_ref()
            .expect("sharing configures the combined writer: call combining first");
        let mut sharing = combining
            .shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        assert!(
            !sharing.started,
            "set sharing before the combined writer starts"
        );
        assert!(
            sharing.with.is_none(),
            "the combined writer already shares seeds"
        );
        sharing.with = Some(shared);
        drop(sharing);
        self
    }

    /// Make `fence` this writer's and its clones' one fence, while it lasts
    /// ([`crate::fence::Fence::for_writer`]).
    pub(crate) fn register_fence(
        &self,
        fence: &Arc<crate::fence::Fence>,
    ) -> Result<(), &'static str> {
        let (_, combining) = self
            .combine
            .as_ref()
            .ok_or("a fence needs a combining writer: only its events inserts carry the deadline a revocation waits for")?;
        let mut registered = combining
            .fence
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if registered.strong_count() > 0 {
            return Err(
                "this writer already has a fence: one source's fence per writer and its clones",
            );
        }
        *registered = Arc::downgrade(fence);
        Ok(())
    }

    /// Whether `fence` is the one made for this writer.
    pub(crate) fn fenced_by(&self, fence: &Arc<crate::fence::Fence>) -> bool {
        self.combine.as_ref().is_some_and(|(_, combining)| {
            std::ptr::eq(
                combining
                    .fence
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_ptr(),
                Arc::as_ptr(fence),
            )
        })
    }

    /// The combined writer, started on first use, when [`ClickHouse::combining`] set one.
    pub fn combiner(&self) -> Option<&Combiner> {
        let (combine, combining) = self.combine.as_ref()?;
        Some(combining.writer.get_or_init(|| {
            let mut plain = self.clone();
            plain.combine = None;
            let shared = {
                let mut sharing = combining
                    .shared
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                sharing.started = true;
                sharing.with.clone()
            };
            match shared {
                Some(shared) => Combiner::start_sharing(plain, *combine, shared),
                None => Combiner::start(plain, *combine),
            }
        }))
    }

    /// How many inserts and KiB of insert bodies are free now, of this client's bounds.
    pub fn free(&self) -> (usize, usize) {
        (
            self.permits.available_permits(),
            self.kib.available_permits(),
        )
    }

    /// The latest deadline an events attempt sent before this client was made can carry
    /// (milliseconds since the Unix epoch, as deadlines are set): its making plus the longer of
    /// [`MAX_ATTEMPT_DEADLINE`] and its insert timeout. An earlier run of the process sent every
    /// attempt before: with this version, its deadlines lie at most [`MAX_ATTEMPT_DEADLINE`] after
    /// their sending, whatever its insert timeout; with a version before the cap, up to that run's
    /// insert timeout after, which this one covers while its own timeout is no shorter.
    pub(crate) fn fence(&self) -> u64 {
        let horizon = self.deadline_cap.max(self.settings.timeout);
        unix_ms(UNIX_EPOCH + Duration::from_millis(self.created_ms) + horizon)
            .saturating_add_signed(self.deadline_skew_ms)
    }

    /// This client, with events attempts' deadlines at most `cap` after they are sent instead of
    /// [`MAX_ATTEMPT_DEADLINE`], and so a start fenced by `cap`: for tests that start many writers.
    /// Every run of a writer against one table must use the same cap.
    #[doc(hidden)]
    pub fn capping_deadlines(mut self, cap: Duration) -> Self {
        self.deadline_cap = cap;
        self
    }

    pub fn database(&self) -> &str {
        &self.settings.database
    }

    /// One read query's TSV answer, as the writer's login. ClickHouse holds the answer until the
    /// query ends (`wait_end_of_query`), so a query that fails late answers with an error status
    /// rather than rows followed by the exception.
    pub async fn select(&self, sql: &str) -> Result<String, String> {
        self.read(&self.reads, |request| request.body(sql.to_string()))
            .await
    }

    /// [`Self::select`], where `sql` can also read `seeds`: the table [`SEEDS_TABLE`], one `seed` a
    /// row, sent beside the query. ClickHouse reads them far faster than as many values written
    /// into the query, and they do not count towards its largest query.
    pub(crate) async fn select_among(
        &self,
        sql: &str,
        seeds: &[[u8; 16]],
    ) -> Result<String, String> {
        // Random, as the seeds are, so it does not appear among them.
        let boundary = format!("{:032x}", rand::random::<u128>());
        let mut body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"{SEEDS_TABLE}\"; \
             filename=\"{SEEDS_TABLE}\"\r\nContent-Type: application/octet-stream\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(seeds.as_flattened());
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        self.read(&self.reads, |request| {
            request
                .query(&[
                    ("query", sql),
                    ("batch_seeds_format", "RowBinary"),
                    ("batch_seeds_structure", "seed FixedString(16)"),
                ])
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(body)
        })
        .await
    }

    /// [`ClickHouse::select`] for a read that settles a sent events attempt, in a lane of its own.
    /// Only the attempts' own tasks take its permits, and each gives its permit back when its read
    /// ends, so a revocation waiting for an attempt to settle never waits on a read that a task it
    /// blocks holds.
    pub(crate) async fn select_settling(&self, sql: &str) -> Result<String, String> {
        self.read(&self.settling, |request| request.body(sql.to_string()))
            .await
    }

    /// One read in `lane`, which bounds it independently of inserts, including after a restart.
    async fn read(
        &self,
        lane: &Semaphore,
        query: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    ) -> Result<String, String> {
        let _read = lane.acquire().await.map_err(|e| e.to_string())?;
        let request = self
            .client
            .post(format!("{}/", self.settings.endpoint))
            .basic_auth(&self.settings.username, Some(&self.settings.password))
            .query(&[("wait_end_of_query", "1")]);
        let response = query(request)
            .send()
            .await
            .map_err(|error| format!("select: {error}"))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|error| format!("select: {error}"))?;
        if status.is_success() && !text.contains("DB::Exception") {
            Ok(text)
        } else {
            Err(format!(
                "select: ClickHouse answered {status}: {}",
                text.chars().take(300).collect::<String>()
            ))
        }
    }

    /// One insert attempt into `table`, whose body is `bytes` long. It reserves the body's bytes
    /// in [`INSERT_BYTES_IN_FLIGHT`] before calling `body`, then waits for an insert permit in
    /// [`ClickHouse::insert_held`]. Both are released before the caller's backoff. The live writer
    /// builds every body, catalog, event and span, only inside `body`; the replay's catalog
    /// bodies are built beforehand and copied per attempt.
    pub async fn insert(
        &self,
        table: &str,
        columns: &[(&str, &str)],
        bytes: usize,
        body: impl FnOnce() -> Vec<u8>,
    ) -> Result<(), String> {
        let _bytes = self.reserve(bytes).await?;
        self.insert_held(table, columns, body().into()).await
    }

    /// Room for `bytes` of insert bodies in [`INSERT_BYTES_IN_FLIGHT`], held until dropped: for
    /// rows kept across attempts, which [`ClickHouse::insert_held`] then sends. Bytes are always
    /// taken before an insert permit, so a holder of bytes waits only for inserts that hold theirs.
    pub async fn reserve(&self, bytes: usize) -> Result<OwnedSemaphorePermit, String> {
        let kib = u32::try_from(bytes.div_ceil(1024))
            .unwrap_or(u32::MAX)
            .clamp(1, self.kib_total);
        self.kib
            .clone()
            .acquire_many_owned(kib)
            .await
            .map_err(|_| "insert permits closed".to_string())
    }

    /// Room for `bytes` in [`INSERT_BYTES_IN_FLIGHT`] if it is free now, without waiting: for
    /// working memory a caller can do without.
    pub fn try_reserve(&self, bytes: usize) -> Option<OwnedSemaphorePermit> {
        let kib = u32::try_from(bytes.div_ceil(1024)).ok()?.max(1);
        self.kib.clone().try_acquire_many_owned(kib).ok()
    }

    /// One insert attempt of a body whose bytes the caller holds under [`ClickHouse::reserve`]:
    /// it waits only for an insert permit.
    pub async fn insert_held(
        &self,
        table: &str,
        columns: &[(&str, &str)],
        body: reqwest::Body,
    ) -> Result<(), String> {
        let statement = crate::typed::insert_statement(&self.settings.database, table, columns);
        let flush = self.flush.settings();
        let mut query: Vec<(&str, &str)> = INSERT_SETTINGS
            .iter()
            .filter(|(name, _)| !FLUSH_SETTING_NAMES.contains(name))
            .copied()
            .collect();
        query.extend(flush.iter().map(|(name, value)| (*name, value.as_str())));
        self.send(table, |_| statement, &query, body, None).await
    }

    /// One direct insert attempt ([`DIRECT_INSERT_SETTINGS`]) of a body whose bytes the caller
    /// holds: a `Native` block when `native`, else RowBinary rows with their header. It waits
    /// only for an insert permit. ClickHouse answers once the rows are written as parts; an attempt
    /// sent again with the same body is dropped by its blocks' hashes.
    pub async fn insert_direct(
        &self,
        table: &str,
        columns: &[(&str, &str)],
        native: bool,
        body: reqwest::Body,
    ) -> Result<(), String> {
        self.insert_direct_as(None, table, columns, native, body)
            .await
    }

    /// [`ClickHouse::insert_direct`], as one events insert attempt when given ([`Attempt`]): the
    /// rows then pass through `input()` under a deadline ClickHouse checks when the query starts
    /// ([`direct_statement`]), so a request that reaches it after the deadline stores nothing. The
    /// deadline bounds when the insert may start, not how long it then runs. Its blocks are still
    /// deduplicated by their hashes ([`FENCED_DEDUPLICATION`]).
    pub(crate) async fn insert_direct_as(
        &self,
        attempt: Option<&Attempt>,
        table: &str,
        columns: &[(&str, &str)],
        native: bool,
        body: reqwest::Body,
    ) -> Result<(), String> {
        let database = &self.settings.database;
        let statement =
            |deadline: Option<u64>| direct_statement(database, table, columns, native, deadline);
        let mut query: Vec<(&str, &str)> = DIRECT_INSERT_SETTINGS.to_vec();
        if let Some(attempt) = attempt {
            query.push(("query_id", attempt.query_id.as_str()));
            query.push(FENCED_DEDUPLICATION);
        }
        self.send(table, statement, &query, body, attempt).await
    }

    /// One insert of `body`: the statement `statement` builds, given an events attempt's deadline,
    /// with `settings` as further query parameters.
    async fn send(
        &self,
        table: &str,
        statement: impl FnOnce(Option<u64>) -> String,
        settings: &[(&str, &str)],
        body: reqwest::Body,
        attempt: Option<&Attempt>,
    ) -> Result<(), String> {
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| "insert permits closed".to_string())?;
        if attempt.is_some_and(|attempt| !attempt.admit()) {
            return Err(format!(
                "insert into {table}: a partition of its batches was taken from this consumer"
            ));
        }
        // An events attempt keeps its permit until it has settled, past a timed-out answer, so a
        // query ClickHouse is still running counts against the bound.
        let _permit = match attempt {
            Some(attempt) => {
                attempt.hold(permit);
                None
            }
            None => Some(permit),
        };
        let mut deadline = None;
        if let Some(attempt) = attempt {
            let at = unix_ms(SystemTime::now() + self.settings.timeout.min(self.deadline_cap))
                .saturating_add_signed(self.deadline_skew_ms);
            attempt.sending(at);
            deadline = Some(at);
        }
        let statement = statement(deadline);
        let mut query = vec![("query", statement.as_str())];
        query.extend(settings);
        let response = self
            .client
            .post(format!("{}/", self.settings.endpoint))
            .basic_auth(&self.settings.username, Some(&self.settings.password))
            .query(&query)
            .body(body)
            .send()
            .await
            .map_err(|error| format!("insert into {table}: {error}"))?;
        // Only ClickHouse names the query it answers: a proxy's own error, such as a 504 while it
        // still holds the request, leaves the attempt unanswered, so the writer waits for its
        // deadline.
        if let Some(attempt) = attempt {
            let named = response.headers().get("x-clickhouse-query-id");
            if named.is_some_and(|id| id.as_bytes() == attempt.query_id.as_bytes()) {
                attempt.answered();
            }
        }
        let status = response.status();
        let exception = response
            .headers()
            .get("x-clickhouse-exception-code")
            .and_then(|code| code.to_str().ok())
            .map(str::to_string);
        if status.is_success() && exception.is_none() {
            // Read the (empty) body to its end, so the connection goes back to the pool rather
            // than being closed when a late final chunk is still in flight.
            response
                .bytes()
                .await
                .map_err(|error| format!("insert into {table}: {error}"))?;
            return Ok(());
        }
        let text = response.text().await.unwrap_or_default();
        let text: String = text.chars().take(500).collect();
        Err(format!(
            "insert into {table}: ClickHouse answered {status}{}: {}",
            exception
                .map(|code| format!(" (code {code})"))
                .unwrap_or_default(),
            text.trim()
        ))
    }
}

/// `time` in milliseconds since the Unix epoch.
fn unix_ms(time: SystemTime) -> u64 {
    let millis = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    u64::try_from(millis).unwrap_or(u64::MAX)
}

/// A direct insert of `columns` into `table`: a `Native` block when `native`, else RowBinary rows
/// with their header. Given an events attempt's `deadline` (milliseconds since the Unix epoch, by
/// ClickHouse's clock), its rows are read through `input()` and refused whole, with an exception,
/// when ClickHouse starts the query after it. A request held up on its way, by a proxy or a busy
/// server, can then never store its rows once the writer has stopped waiting for it. The statement
/// is built from its parts, so no column name or type is read as SQL.
fn direct_statement(
    database: &str,
    table: &str,
    columns: &[(&str, &str)],
    native: bool,
    deadline: Option<u64>,
) -> String {
    let into = crate::typed::insert_into(database, table, columns);
    let format = if native {
        "Native"
    } else {
        "RowBinaryWithNamesAndTypes"
    };
    let Some(deadline) = deadline else {
        return format!("{into} FORMAT {format}");
    };
    let structure: Vec<String> = columns
        .iter()
        .map(|(name, kind)| format!("`{name}` {kind}"))
        .collect();
    // The structure is a string literal; types such as `DateTime64(9, 'UTC')` quote their own.
    let structure = structure
        .join(", ")
        .replace('\\', "\\\\")
        .replace('\'', "\\'");
    format!(
        "{into} SELECT * FROM input('{structure}') WHERE throwIf(toUnixTimestamp64Milli(now64(3)) > \
         {deadline}, 'insert attempt started after its deadline') = 0 \
         FORMAT {format}"
    )
}

/// The HTTP client: each insert answered within `timeout`, its TLS trusting `roots` as well as the
/// public certificate authorities built in.
fn http_client(
    timeout: Duration,
    roots: &[reqwest::Certificate],
) -> Result<reqwest::Client, String> {
    roots
        .iter()
        .fold(reqwest::Client::builder(), |builder, root| {
            builder.add_root_certificate(root.clone())
        })
        .timeout(timeout)
        // Under ClickHouse's keep-alive timeout (10 s by default), so a quiet partition never
        // sends an insert on a connection the server has closed.
        .pool_idle_timeout(Duration::from_secs(5))
        .build()
        .map_err(|error| format!("ClickHouse client: {error}"))
}

/// A catalog row this process has had acknowledged: (its prefix values, table, ID, `LastSeen`).
/// Rows with other prefix values are other rows.
pub type CacheKey = (Vec<u8>, &'static str, u64, u32);

struct UntilDayEnds;

impl moka::Expiry<CacheKey, ()> for UntilDayEnds {
    fn expire_after_create(
        &self,
        key: &CacheKey,
        _value: &(),
        _created_at: std::time::Instant,
    ) -> Option<Duration> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        // The record day's end plus the grace, as a wall-clock deadline.
        let deadline = u64::from(key.3) + CATALOG_CACHE_GRACE.as_secs();
        Some(Duration::from_secs(deadline.saturating_sub(now)))
    }
}

/// The catalog rows already written by this process: written at most once per ID and record day.
/// An entry is added only once its insert is acknowledged; an evicted one only costs a repeat
/// insert, which `ReplacingMergeTree(LastSeen)` collapses. A row another batch in flight is
/// inserting is waited for, not inserted again ([`CatalogCache::claim`]): after a restart every
/// batch in flight needs the same rows, and each insert waits out the flush window.
pub struct CatalogCache {
    written: moka::sync::Cache<CacheKey, ()>,
    /// Rows a batch is inserting now. Each waiter's receiver turns `true` once that insert is
    /// acknowledged, and closes still `false` if the batch's claim ends without it.
    inserting: Mutex<HashMap<CacheKey, watch::Sender<bool>>>,
}

impl Default for CatalogCache {
    fn default() -> Self {
        Self::new(CATALOG_CACHE_ENTRIES)
    }
}

/// A batch's catalog rows, sorted: those it inserts itself, and the inserts of other batches it
/// waits for before its event and span rows, each with its row.
pub struct Claimed<'c, 'r> {
    pub mine: Vec<&'r crate::typed::CatalogKey>,
    pub claim: Claim<'c>,
    pub others: Vec<(&'r crate::typed::CatalogKey, watch::Receiver<bool>)>,
}

/// The rows a batch is inserting. [`Claim::acknowledged`] tells the batches waiting on them that
/// they are written, whatever the cache keeps (a past day's entry expires at once); dropped
/// unacknowledged, it tells them to insert the rows themselves.
pub struct Claim<'c> {
    cache: &'c CatalogCache,
    keys: Vec<CacheKey>,
}

impl Claim<'_> {
    /// Every claimed row's insert is acknowledged.
    pub fn acknowledged(mut self) {
        let mut inserting = self
            .cache
            .inserting
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for key in self.keys.drain(..) {
            if let Some(insert) = inserting.remove(&key) {
                insert.send_replace(true);
            }
        }
    }
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let mut inserting = self
            .cache
            .inserting
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for key in &self.keys {
            inserting.remove(key);
        }
    }
}

impl CatalogCache {
    pub fn new(capacity: u64) -> Self {
        Self {
            written: moka::sync::Cache::builder()
                .max_capacity(capacity)
                .expire_after(UntilDayEnds)
                .build(),
            inserting: Mutex::new(HashMap::new()),
        }
    }

    /// Sort `rows`, written after `prefix`, into those already acknowledged (left out), those
    /// another batch is inserting (waited for) and the rest, which the caller inserts.
    pub fn claim<'r>(
        &self,
        prefix: &[u8],
        rows: impl IntoIterator<Item = &'r crate::typed::CatalogKey>,
    ) -> Claimed<'_, 'r> {
        let mut inserting = self
            .inserting
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut claimed = Claimed {
            mine: Vec::new(),
            claim: Claim {
                cache: self,
                keys: Vec::new(),
            },
            others: Vec::new(),
        };
        for row in rows {
            let key = Self::key(prefix, row);
            if self.written.contains_key(&key) {
                continue;
            }
            if let Some(insert) = inserting.get(&key) {
                claimed.others.push((row, insert.subscribe()));
                continue;
            }
            inserting.insert(key.clone(), watch::channel(false).0);
            claimed.claim.keys.push(key);
            claimed.mine.push(row);
        }
        claimed
    }

    fn key(prefix: &[u8], row: &crate::typed::CatalogKey) -> CacheKey {
        (prefix.to_vec(), row.table, row.id, row.last_seen)
    }

    /// Whether `row`, written after `prefix` (its prefix's values), is already acknowledged.
    pub fn written(&self, prefix: &[u8], row: &crate::typed::CatalogKey) -> bool {
        self.written.contains_key(&Self::key(prefix, row))
    }

    pub fn acknowledged(&self, prefix: &[u8], row: &crate::typed::CatalogKey) {
        self.written.insert(Self::key(prefix, row), ());
    }

    /// Rows other batches are waiting for, counted once per waiting batch.
    pub fn waiting(&self) -> usize {
        self.inserting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .map(watch::Sender::receiver_count)
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::typed::CatalogKey;

    /// Types that quote their own parameters keep them inside `input()`'s structure literal.
    #[test]
    fn a_fenced_statement_escapes_quoted_types_in_its_structure() {
        let columns = [
            ("At", "DateTime64(9, 'UTC')"),
            ("Kind", r"Enum8('it\'s' = 1, 'back\\slash' = 2)"),
        ];
        let fenced = direct_statement("db", "t", &columns, false, Some(1));
        assert!(
            fenced.contains(
                r"input('`At` DateTime64(9, \'UTC\'), `Kind` Enum8(\'it\\\'s\' = 1, \'back\\\\slash\' = 2)')"
            ),
            "{fenced}"
        );
    }

    /// Column names that read like SQL, or like the deadline's placeholder, stay names: each part
    /// of the statement is placed, never searched for in the assembled text.
    #[test]
    fn a_direct_statement_keeps_column_names_that_read_like_its_own_parts() {
        let columns = [
            ("Owner FORMAT Label", "LowCardinality(String)"),
            ("Owner {deadline}", "String"),
        ];
        let into = "INSERT INTO `db`.`t` (`Owner FORMAT Label`, `Owner {deadline}`)";
        let structure = "`Owner FORMAT Label` LowCardinality(String), `Owner {deadline}` String";
        let condition = "WHERE throwIf(toUnixTimestamp64Milli(now64(3)) > 1797000000000, \
                         'insert attempt started after its deadline') = 0";
        for (native, format) in [(true, "Native"), (false, "RowBinaryWithNamesAndTypes")] {
            assert_eq!(
                direct_statement("db", "t", &columns, native, None),
                format!("{into} FORMAT {format}")
            );
            assert_eq!(
                direct_statement("db", "t", &columns, native, Some(1_797_000_000_000)),
                format!("{into} SELECT * FROM input('{structure}') {condition} FORMAT {format}")
            );
        }
    }

    /// A catalog row of a day long past: its cache entry expires as soon as it is added.
    fn old_row() -> CatalogKey {
        CatalogKey {
            table: "observation_encodings",
            id: 7,
            last_seen: 1_600_000_000,
        }
    }

    #[tokio::test]
    async fn a_waiter_knows_an_acknowledged_insert_even_when_the_cache_has_let_it_go() {
        let cache = CatalogCache::default();
        let row = old_row();
        let owner = cache.claim(b"t", [&row]);
        assert_eq!(owner.mine.len(), 1);
        let waiter = cache.claim(b"t", [&row]);
        assert!(waiter.mine.is_empty());
        cache.acknowledged(b"t", &row);
        owner.claim.acknowledged();
        assert!(
            !cache.written(b"t", &row),
            "a past day's entry expires at once"
        );
        for (_, mut insert) in waiter.others {
            assert!(insert.wait_for(|written| *written).await.is_ok());
        }
    }

    #[tokio::test]
    async fn a_waiter_inserts_a_row_whose_owner_ended_unacknowledged() {
        let cache = CatalogCache::default();
        let row = old_row();
        let owner = cache.claim(b"t", [&row]);
        let waiter = cache.claim(b"t", [&row]);
        drop(owner);
        for (_, mut insert) in waiter.others {
            assert!(insert.wait_for(|written| *written).await.is_err());
        }
        let again = cache.claim(b"t", [&row]);
        assert_eq!(again.mine.len(), 1, "the row is claimed again");
    }
}
