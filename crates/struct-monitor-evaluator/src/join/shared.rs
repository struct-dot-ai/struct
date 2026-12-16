use std::future::Future;
use std::sync::{Arc, OnceLock};

use futures::future::BoxFuture;
use struct_monitors::host::WriteSlot;
use struct_monitors::monitor_evaluator_repository::ClaimedCheck as Claim;
use struct_monitors::named_sets::{utc_date, NamedSetTimeline};
use struct_monitors::reader::{
    EvaluationCost, ReadAnswer, ReadErrorClass, ReadFailure as CheckReadFailure,
};
use struct_monitors::signals::Level;
use struct_monitors::store::PagePending;
use struct_monitors::{Caches, CheckConfig, MonitorStore};
use struct_monitors_postgres::{InstallationStore, PgStore};
use struct_ql::scope::ReadScope;
use struct_ql::{Parser, ReadRequest, Timestamp};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::backoff::{Random, SystemRandom};
use crate::check::{CheckError, CheckOutcome, CheckRequest, CheckRunner, LeaseHandle};
use crate::clickhouse::budget::CheckBudget;
use crate::clickhouse::failure::ReadFailure;
use crate::clickhouse::Reader;
use crate::clock::{Clock, Wall};
use crate::config::EvaluatorConfig;
use crate::cost::{CheckCost, CostSpans};
use crate::delivery_loop::{Delivering, DeliveryLoop};
use crate::model::{ClaimedCheck, FenceRefusal, WriteBackResult};
use crate::signals::{Labels, Metric, Signals};

/// Where the check hands the delivery rows it wrote to the delivery loop's fast path.
pub type HandOver = Arc<dyn Fn(&str, &[String]) + Send + Sync>;

/// Whether any of the given handed-over rows still waits for its first attempt here: queued for a
/// delivery place, or being sent (`DeliveryLoop::awaits_any`). Where a page a check waited for is
/// ([`CheckHost::page_held_by`]).
pub type StillAwaited = Arc<dyn Fn(&[String]) -> bool + Send + Sync>;

/// Where this replica stands with a context's deliveries (`DeliveryLoop::delivering`): whether a
/// check's wait for a page there ends at once ([`CheckHost::page_wait_cut`]).
pub type DeliveringFor = Arc<dyn Fn(&str) -> Delivering + Send + Sync>;

/// A UTC time as Struct QL's microsecond timestamp, clamped to the years Python's `datetime` holds.
pub fn timestamp(at: Wall) -> Timestamp {
    const LAST: i64 = 253_402_300_799_999_999; // 9999-12-31T23:59:59.999999Z
    const FIRST: i64 = -62_135_596_800_000_000; // 0001-01-01T00:00:00Z
    let micros = at.timestamp_micros().clamp(FIRST, LAST);
    match Timestamp::from_unix_micros(micros) {
        Some(at) => at,
        None => timestamp_floor(),
    }
}

fn timestamp_floor() -> Timestamp {
    // Unreachable for a clamped time; the epoch keeps this total without a panic.
    Timestamp::from_unix_micros(0).unwrap_or_else(timestamp_floor)
}

/// A Struct QL timestamp as a UTC time.
pub fn wall(at: Timestamp) -> Option<Wall> {
    chrono::DateTime::from_timestamp_micros(at.unix_micros())
}

/// The check, joined: one per process, on PostgreSQL and ClickHouse.
pub struct JoinedChecks {
    store: Arc<PgStore>,
    reader: Arc<Reader>,
    /// Each evaluation's `monitor.evaluation` span, recorded by the check's reader.
    cost: CostSpans,
    joined: Joined,
}

impl JoinedChecks {
    /// Record each evaluation's `monitor.evaluation` span on `cost` (none: not recorded).
    pub fn with_cost(mut self, cost: CostSpans) -> JoinedChecks {
        self.cost = cost;
        self
    }

    /// The delivery loop's fast path, once it exists (it is built after the check loop).
    pub fn set_hand_over(&self, hand_over: HandOver) {
        self.joined.set_hand_over(hand_over);
    }

    /// Which handed-over rows the delivery loop still awaits, once it exists.
    pub fn set_still_awaited(&self, still_awaited: StillAwaited) {
        self.joined.set_still_awaited(still_awaited);
    }

    /// Where the delivery loop stands with each context, once it exists.
    pub fn set_delivering(&self, delivering: DeliveringFor) {
        self.joined.set_delivering(delivering);
    }

    /// Connect the delivery loop, once it exists (it is built after the check loop): the rows a check
    /// writes go to its fast path ([`DeliveryLoop::hand_over`]), a recovery's check learns which of
    /// its pages the loop still sends ([`DeliveryLoop::awaits_any`]), and where the loop stands with
    /// each context ([`DeliveryLoop::delivering`]).
    pub fn connect_delivery_loop(&self, delivery_loop: &Arc<DeliveryLoop>) {
        let deliveries = delivery_loop.clone();
        self.set_hand_over(Arc::new(move |context_key: &str, ids: &[String]| {
            deliveries.hand_over(context_key, ids)
        }));
        let deliveries = delivery_loop.clone();
        self.set_still_awaited(Arc::new(move |ids: &[String]| deliveries.awaits_any(ids)));
        let deliveries = delivery_loop.clone();
        self.set_delivering(Arc::new(move |context_key: &str| {
            deliveries.delivering(context_key)
        }));
    }
}

impl Joined {
    /// The delivery loop's fast path, once it exists.
    pub fn set_hand_over(&self, hand_over: HandOver) {
        let _ = self.hand_over.set(hand_over);
    }

    /// Which handed-over rows the delivery loop still awaits, once it exists.
    pub fn set_still_awaited(&self, still_awaited: StillAwaited) {
        let _ = self.still_awaited.set(still_awaited);
    }

    /// Where the delivery loop stands with each context, once it exists.
    pub fn set_delivering(&self, delivering: DeliveringFor) {
        let _ = self.delivering.set(delivering);
    }

    /// The process's write slots.
    pub fn write_slots(&self) -> &WriteSlots {
        &self.write_slots
    }

    /// One check (`CheckRunner.run`) on `store`, reading through `reader`, with the check's own host:
    /// the process's, and its place among the write phases marking its lease.
    pub async fn run<S: MonitorStore, R: struct_monitors::Reader>(
        &self,
        store: &S,
        reader: &R,
        request: CheckRequest,
    ) -> Result<CheckOutcome, CheckError> {
        // Its last write-back that goes through ends its lease.
        let store = lease_ending::LeaseEnding::new(store, request.lease.clone());
        let claimed = claim(&request.claimed);
        let host = CheckHost {
            process: &self.host,
            write_slots: &self.write_slots,
            lease: &request.lease,
            // One renewal interval before its local deadline as it begins (see the module's notes).
            page_wait_until: request.lease.deadline() - self.renew_after_seconds,
            replica: &self.replica,
            still_awaited: self.still_awaited.get(),
            delivering: self.delivering.get(),
        };
        let lease = request.lease.clone();
        let alive = move || lease.alive();
        let hand_over = |context_key: &str, ids: &[String]| {
            if let Some(hand_over) = self.hand_over.get() {
                hand_over(context_key, ids);
            }
        };
        let outcome = self
            .check(
                &store, reader, &host, &request, &claimed, &alive, &hand_over,
            )
            .await
            .map_err(|failure| CheckError(failure_text(&failure)))?;
        Ok(CheckOutcome {
            outcome: outcome.outcome,
            write_back: outcome.write_back.map(write_back),
            delivery_ids: outcome.delivery_ids,
            as_of: outcome.as_of,
            refusal: outcome.refusal,
        })
    }
}

/// `EvaluatorConfig`'s numbers for one check.
pub fn check_config(config: &EvaluatorConfig) -> CheckConfig {
    CheckConfig {
        pipeline: config.pipeline.clone(),
        lease_seconds: config.lease_seconds,
        catch_up_horizon_seconds: config.catch_up_horizon_seconds,
        write_back_budget_seconds: config.write_back_budget_seconds,
        held_query_budget_seconds: config.held_query_budget_seconds,
    }
}

impl CheckRunner for JoinedChecks {
    fn run(&self, request: CheckRequest) -> BoxFuture<'_, Result<CheckOutcome, CheckError>> {
        Box::pin(async move {
            let context_key = request.context_key.clone();
            let reader = CheckReader {
                reader: &self.reader,
                context_key: &context_key,
                cost: self.cost.check(),
            };
            let store = self.installation(&context_key);
            self.joined.run(&store, &reader, request).await
        })
    }
}

fn failure_text(failure: &struct_monitors::monitor_activities::CheckFailure) -> String {
    match failure {
        struct_monitors::monitor_activities::CheckFailure::Store(text)
        | struct_monitors::monitor_activities::CheckFailure::Raised(text) => text.clone(),
    }
}

/// This crate's claim as the check's.
pub fn claim(claimed: &ClaimedCheck) -> Claim {
    Claim {
        monitor_id: claimed.monitor_id.clone(),
        due_at: timestamp(claimed.due_at),
        retry_eval_at: claimed.retry_eval_at.map(timestamp),
        lease_token: claimed.lease_token.to_string(),
        lease_until: timestamp(claimed.lease_until),
        attempts: i64::from(claimed.attempts),
        lease_expired: claimed.lease_expired,
        cadence_seconds: claimed.cadence_seconds.map(i64::from),
        last_evaluated_at: claimed.last_evaluated_at.map(timestamp),
        poll_overdue: claimed.poll_overdue,
    }
}

fn write_back(result: struct_monitors::store::WriteBackResult) -> WriteBackResult {
    WriteBackResult {
        refusal: result.refusal.map(|refusal| match refusal {
            struct_monitors::store::FenceRefusal::PipelineMoved => FenceRefusal::PipelineMoved,
            struct_monitors::store::FenceRefusal::LeaseLost => FenceRefusal::LeaseLost,
        }),
        next_eval_at: result.next_eval_at.and_then(wall),
        delivery_ids: result.delivery_ids,
        db_now: result.db_now.and_then(wall),
    }
}

// -- ClickHouse -------------------------------------------------------------------------------------

/// The reader for one check's context: struct-ql's reads go out as the monitor login, through the
/// process's admission, each capped at what is left of the condition's budget. What each read read
/// counts in the evaluation open when it ends (`crate::cost`).
pub struct CheckReader<'a> {
    pub reader: &'a Reader,
    pub context_key: &'a str,
    pub cost: CheckCost,
}

/// The budget a read outside the condition's runs under (`struct_monitors::reader::OUTSIDE_THE_BUDGET`:
/// the rollup catalog, each new row's `IngestedAt` status): an hour, past every limit of the reader's own
/// (the wait for one of its 12 connections, 10 to 11 s as aiohttp's connect deadline; its 60 s read
/// timeout; three attempts; the admission's wait), so only those end it, as only clickhouse-connect's
/// limits end Python's.
pub const OUTSIDE_THE_BUDGET_SECONDS: f64 = 3600.0;

/// The reader's budget for a read handed `budget_seconds`: what is left of the condition's, or, for a read
/// outside it (infinite), [`OUTSIDE_THE_BUDGET_SECONDS`].
pub fn read_budget(budget_seconds: f64) -> CheckBudget {
    if budget_seconds.is_finite() {
        CheckBudget::start(budget_seconds)
    } else {
        CheckBudget::start(OUTSIDE_THE_BUDGET_SECONDS)
    }
}

impl struct_monitors::Reader for CheckReader<'_> {
    fn read(
        &self,
        request: &ReadRequest,
        budget_seconds: f64,
    ) -> impl Future<Output = ReadAnswer> + Send {
        let reader = self.reader;
        let context_key = self.context_key;
        let request = request.clone();
        let in_flight = self.cost.read();
        async move {
            let budget = read_budget(budget_seconds);
            match reader.read(context_key, &request, &budget).await.result {
                Ok(answered) => {
                    in_flight.answered(answered.summary.as_ref());
                    ReadAnswer::Rows(answered.rows)
                }
                // A failed read is unreported, as it ends.
                Err(failure) => {
                    drop(in_flight);
                    ReadAnswer::Failed(read_failure(failure))
                }
            }
        }
    }

    fn read_finished(&self, request: &ReadRequest, failure: Option<&ReadErrorClass>) {
        let Some(source) =
            struct_ql::compile::raw::attribute_aggregate_source(&request.sql, &request.settings)
        else {
            return;
        };
        let outcome = match failure {
            None => "success",
            Some(ReadErrorClass::Server { code: 241 }) => "memory_limit",
            Some(_) => "error",
        };
        tracing::info!(
            source,
            outcome,
            "monitor_evaluator.attribute_aggregate_read_outcome"
        );
    }

    fn evaluation_cost(&self, monitor_id: &str) -> EvaluationCost {
        self.cost.evaluation(monitor_id)
    }
}

const SERVER_ERROR: &str = "Received ClickHouse exception, code: ";

/// The reader's failure as the check's: its text and type as Python raises them, and its class.
pub fn read_failure(failure: ReadFailure) -> CheckReadFailure {
    let message = failure.error.message;
    let type_name = failure.error.type_name;
    let class = if type_name == "QueryCapacityBusy" {
        ReadErrorClass::Admission
    } else if type_name == "ConditionTimeBudgetError" {
        ReadErrorClass::Budget
    } else if let Some(code) = server_code(&message) {
        ReadErrorClass::Server { code }
    } else if network(&message) {
        ReadErrorClass::Network
    } else {
        ReadErrorClass::Other
    };
    CheckReadFailure {
        sent: failure.sent,
        message,
        type_name,
        class,
    }
}

fn server_code(message: &str) -> Option<u32> {
    let rest = message.strip_prefix(SERVER_ERROR)?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// `Network Error...` or a proxy's `HTTP driver received HTTP status 502/503/504`.
fn network(message: &str) -> bool {
    if message.starts_with("Network Error") {
        return true;
    }
    message
        .strip_prefix("HTTP driver received HTTP status 50")
        .and_then(|rest| rest.chars().next())
        .is_some_and(|digit| matches!(digit, '2' | '3' | '4'))
}

// -- the host ---------------------------------------------------------------------------------------

/// The process's clocks, sleeps, random numbers, ids and named sets, as a check sees them.
pub struct ProcessHost {
    clock: Arc<dyn Clock>,
    random: SystemRandom,
    timeline: Option<Arc<NamedSetTimeline>>,
    /// The process's read scope ([`EvaluatorConfig::read_scope`]); none: each check's own default.
    read_scope: Option<ReadScope>,
}

impl ProcessHost {
    pub fn new(clock: Arc<dyn Clock>, timeline: Option<Arc<NamedSetTimeline>>) -> ProcessHost {
        ProcessHost {
            clock,
            random: SystemRandom::new(),
            timeline,
            read_scope: None,
        }
    }

    /// This host, its checks reading in `scope`; a host with no reader may omit the scope.
    pub fn with_read_scope(mut self, scope: Option<ReadScope>) -> ProcessHost {
        self.read_scope = scope;
        self
    }

    /// `named_set` without the trait: the members of `name` on the wall clock's UTC date.
    pub fn members(&self, name: &str) -> Option<Vec<String>> {
        let timeline = self.timeline.as_ref()?;
        if timeline.name != name {
            return None;
        }
        timeline
            .members_on(utc_date(timestamp(self.clock.now())))
            .ok()
            .map(<[String]>::to_vec)
    }
}

impl struct_monitors::Host for ProcessHost {
    fn now(&self) -> Timestamp {
        timestamp(self.clock.now())
    }

    fn read_scope(&self, _context_key: &str) -> Option<ReadScope> {
        self.read_scope.clone()
    }

    fn monotonic(&self) -> f64 {
        self.clock.monotonic()
    }

    fn sleep(&self, seconds: f64) -> impl Future<Output = ()> + Send {
        self.clock.sleep(seconds)
    }

    fn random(&self) -> f64 {
        self.random.next()
    }

    fn new_uuid(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }

    fn named_set(&self, name: &str, _context_key: &str) -> Option<Vec<String>> {
        self.members(name)
    }
}

/// A semaphore limits concurrent write phases to `write_back_limit` checks.
#[derive(Clone, Debug)]
pub struct WriteSlots {
    places: Arc<Semaphore>,
}

impl WriteSlots {
    pub fn new(write_back_limit: usize) -> WriteSlots {
        WriteSlots {
            places: Arc::new(Semaphore::new(
                write_back_limit.clamp(1, Semaphore::MAX_PERMITS),
            )),
        }
    }

    /// Places free now.
    pub fn free(&self) -> usize {
        self.places.available_permits()
    }

    /// One try of a check's write phase (`_bounded_write_slot`): wait for a place, then mark the
    /// lease `writing` until the slot is dropped. Waiting is not writing: a check waiting here is
    /// still cancelled at its local deadline.
    pub async fn enter(&self, lease: &LeaseHandle) -> WriteSlot {
        // Never closed; a closed semaphore would let the phase run unbounded rather than fail it.
        let place = Arc::clone(&self.places).acquire_owned().await.ok();
        lease.set_writing(true);
        WriteSlot::holding(Writing {
            lease: lease.clone(),
            _place: place,
        })
    }
}

/// A place held: the lease stays `writing` until the place is given back (`_bounded_write_slot`'s
/// `finally`, before the semaphore's release).
struct Writing {
    lease: LeaseHandle,
    _place: Option<OwnedSemaphorePermit>,
}

impl Drop for Writing {
    fn drop(&mut self) {
        self.lease.set_writing(false);
    }
}

/// One check's host: the process's clocks, random numbers, ids and named sets, the check's place
/// among the process's write phases, marked on its lease, and how long it may wait for a page.
pub struct CheckHost<'a> {
    pub process: &'a ProcessHost,
    pub write_slots: &'a WriteSlots,
    pub lease: &'a LeaseHandle,
    /// The latest a recovery waits for its firing's page: one renewal interval before the
    /// check's local deadline as it began, so the check keeps that much of its lease whatever the
    /// renewals do.
    pub page_wait_until: f64,
    /// This replica's name, as its delivery leases name it.
    pub replica: &'a str,
    /// Which handed-over rows this replica's delivery loop still awaits; none before it exists.
    pub still_awaited: Option<&'a StillAwaited>,
    /// Where this replica's delivery loop stands with each context; none before it exists.
    pub delivering: Option<&'a DeliveringFor>,
}

impl struct_monitors::Host for CheckHost<'_> {
    fn now(&self) -> Timestamp {
        struct_monitors::Host::now(self.process)
    }

    fn retry_now(&self) -> Timestamp {
        struct_monitors::Host::retry_now(self.process)
    }

    fn wall_now(&self) -> Timestamp {
        struct_monitors::Host::wall_now(self.process)
    }

    fn monotonic(&self) -> f64 {
        struct_monitors::Host::monotonic(self.process)
    }

    fn sleep(&self, seconds: f64) -> impl Future<Output = ()> + Send {
        struct_monitors::Host::sleep(self.process, seconds)
    }

    fn random(&self) -> f64 {
        struct_monitors::Host::random(self.process)
    }

    fn new_uuid(&self) -> String {
        struct_monitors::Host::new_uuid(self.process)
    }

    fn named_set(&self, name: &str, context_key: &str) -> Option<Vec<String>> {
        struct_monitors::Host::named_set(self.process, name, context_key)
    }

    fn read_scope(&self, context_key: &str) -> Option<ReadScope> {
        struct_monitors::Host::read_scope(self.process, context_key)
    }

    fn write_slot(&self) -> impl Future<Output = WriteSlot> + Send {
        self.write_slots.enter(self.lease)
    }

    fn page_wait_until(&self) -> Option<f64> {
        Some(self.page_wait_until)
    }

    /// `this_replica` while its send runs here or it waits in this replica's delivery queue;
    /// `replica:<name>` while another replica's send holds it; else `another_replica_or_poll`: queued
    /// for another replica's delivery place, or left to the backstop polls.
    fn page_held_by(&self, pending: &PagePending) -> String {
        let here = |ids: &[String]| self.still_awaited.is_some_and(|awaited| awaited(ids));
        match pending.sender.as_deref() {
            Some(sender) if sender == self.replica => "this_replica".into(),
            Some(sender) => format!("replica:{sender}"),
            None if here(std::slice::from_ref(&pending.delivery_id)) => "this_replica".into(),
            None => "another_replica_or_poll".into(),
        }
    }

    /// When to stop waiting (see the module's notes): at once when this replica is shutting down,
    /// and when the context has left its delivery list (a move drains it) while no send holds the
    /// page; a page being sent is still waited for until that attempt ends, within the bound.
    fn page_wait_cut(&self, context_key: &str, pending: &PagePending) -> bool {
        match self.delivering.map(|delivering| delivering(context_key)) {
            Some(Delivering::Stopping) => true,
            Some(Delivering::Left) => pending.sender.is_none(),
            Some(Delivering::Here) | None => false,
        }
    }
}

// -- signals ----------------------------------------------------------------------------------------

/// The check's log lines and metrics through this process's: Python's texts and names, plus
/// `engine=rust` on every metric (added by [`Signals`]).
pub struct CheckSignals {
    pub signals: Signals,
}

/// The label names the check's metrics carry.
fn static_key(key: &str) -> Option<&'static str> {
    Some(match key {
        CHECK_CONTEXT_KEY => CHECK_CONTEXT_KEY,
        "outcome" => "outcome",
        "reason" => "reason",
        "severity" => "severity",
        "state" => "state",
        "template_id" => "template_id",
        "result" => "result",
        "monitor_id" => "monitor_id",
        "action" => "action",
        _ => return None,
    })
}

fn labels(attributes: &[(&str, &str)]) -> Labels {
    attributes
        .iter()
        .filter_map(|(key, value)| static_key(key).map(|key| (key, (*value).to_string())))
        .collect()
}

impl struct_monitors::Signals for CheckSignals {
    fn log(&self, level: Level, line: &str) {
        match level {
            Level::Debug => tracing::debug!("{}", line),
            Level::Info => tracing::info!("{}", line),
            Level::Warning => tracing::warn!("{}", line),
            Level::Error => tracing::error!("{}", line),
        }
    }

    fn count(&self, metric: &str, attributes: &[(&str, &str)], value: f64) {
        match Metric::from_name(metric) {
            Some(metric) => self.signals.count(metric, labels(attributes), value),
            None => tracing::debug!("monitor_evaluator.unknown_metric name={}", metric),
        }
    }

    /// The check's own histogram, `monitor_evaluation_duration_ms`, with Python's labels: the
    /// evaluator's gauges' `replica` and `source` are not the check's.
    fn histogram(&self, metric: &str, value: f64, attributes: &[(&str, &str)]) {
        match Metric::from_name(metric) {
            Some(metric) => self.signals.histogram(metric, value, labels(attributes)),
            None => tracing::debug!("monitor_evaluator.unknown_metric name={}", metric),
        }
    }

    /// `emit_app_event(name, **attributes)`: Python's INFO record on the `struct.app_events` logger,
    /// whose message is the event's name and whose `microsoft.custom_event.name` makes it an
    /// Application Insights custom event; its attributes are the record's fields. The check emits one
    /// event when its lifecycle refuses a check. Each root uses its own context key.
    fn app_event(&self, name: &str, attributes: &[(&str, &str)]) {
        let field = |key: &str| {
            attributes
                .iter()
                .find(|(attribute, _)| *attribute == key)
                .map(|(_, value)| (*value).to_string())
        };
        emit_check_event(name, field);
    }

    /// A line Python logs with a traceback: its exception goes as `exception.message`, which stdout
    /// prints on the next line and which makes the line an `exceptions` record in Application
    /// Insights, as Python's is.
    fn log_exception(&self, level: Level, line: &str, exception: &str) {
        match level {
            Level::Debug => tracing::debug!(exception.message = exception, "{}", line),
            Level::Info => tracing::info!(exception.message = exception, "{}", line),
            Level::Warning => tracing::warn!(exception.message = exception, "{}", line),
            Level::Error => tracing::error!(exception.message = exception, "{}", line),
        }
    }

    fn words(&self) -> struct_monitors::words::Words {
        self.signals.words()
    }
}
