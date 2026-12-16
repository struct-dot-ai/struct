//! Deliver a `monitor_delivery` row for each committed transition that requires a notification.
//!
//! - **Claims** take only the oldest pending row of each firing, so a page goes before its
//!   all-clear, under a delivery lease of their own (60 s, renewed every 20 s, never revived), with
//!   `delivery_places` (4) rows at once per replica.
//! - **The fast path.** A check hands over the ids of the rows it wrote; they are claimed at once by
//!   id. The backstop poll, every 30 s per context (and at each row's next attempt), covers a
//!   crash or a row the fast path couldn't take yet.
//! - **A row handed over while every place is taken keeps its place in a queue** that gets the next
//!   free places, ahead of the polls, and stays awaited there ([`DeliveryLoop::awaits_any`]).
//!   A recovery that can merge with its pending page polls for delivery until its wait
//!   deadline, whichever replica holds the page.
//!   Queueing lets the page go out as soon as a place is free. The queue holds at most
//!   [`HANDED_ROWS_CAP`] rows. Additional rows wait for the backstop poll. Shutdown clears the queue.
//! - **The queue never takes every place**: while a listed context's poll is
//!   due and polled rows hold fewer than [`POLL_PLACES`] places, it leaves the polls that many, and
//!   the polls take no more until the queue is empty. Due polls go the longest overdue first. So
//!   hand-overs at or past the send capacity never stop retries, crash-recovered rows or other
//!   contexts' polls: a due poll gets the polls' next free place. A poll may take a row that waits
//!   in the queue: it leaves the queue and stays awaited until that attempt ends.
//! - **The installation's queue** accepts hand-overs only for its bound schema once the first
//!   refresh has published it. A row awaiting a place stays queued for the next free one.
//! - **A renewal's answer is for the lease it was asked for**: it is applied to
//!   a row only while this replica holds it under that token, never to a later lease of the same row.
//! - **Sending** uses the installation's native sender or the hosted API through [`DeliverySender`].
//! - **Retries follow the delivery schedule**, clamped to the 15-minute and 24-hour marks: flagged once
//!   after 15 minutes, exhausted after 24 hours.
//! - **Uncertain deliveries**: a claim of a row whose previous lease ran out before it recorded an
//!   outcome counts `monitor_delivery_uncertain_total`: that send may have landed.
//!
//! A send must finish within the lease used to start it.
//!
//! - **One request per lease**, under the lease the row is held under when it goes (the claim's or
//!   the last renewal's), answered by that lease's end or not at all. Renewals go on meanwhile, so an
//!   answer is recorded under a live lease.
//! - **Without an answer** (a timeout, a dropped connection, a 5xx) nothing is finished, retried or
//!   released: the row leaves this replica, its lease runs out, and the next claim counts it uncertain.
//!   A row whose send was asked for is never released on shutdown before its answer either.
//! - **A request the server never acted on** (it couldn't be reached, or turned the request away) is
//!   retried on the schedule, as a failed send: the retry frees the lease, nothing is released early.
//! - **Refusals record nothing.** `lease_too_short`: renew at once and ask again, once; refused again,
//!   retried on the schedule. `lease_expired`: nothing went out under that lease, so the row is handed
//!   back unsent (`release_delivery(sent=False)`) while the token still holds it. `lease_not_held`,
//!   `not_pending`, `not_found`: left as they are.
//! - **The 15-minute and 24-hour marks** go through the server's `/annotate`, which words them; the
//!   24-hour mark is asked for before the row is finished `exhausted` (Python finishes first, then
//!   writes the note), at most once per row: each `exhausted` request counts, so an uncertain row is
//!   finished without asking again. A `delayed` mark asked twice counts nothing. A mark that fails is
//!   logged, and the outcome is recorded all the same.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use futures::FutureExt;
use struct_monitors::words::Words;

use crate::backoff::DependencyBackoff;
use crate::clock::{add_seconds, seconds, seconds_between, Clock, Wall};
use crate::config::EvaluatorConfig;
use crate::delivery::{
    Annotated, Annotation, DeliveryNote, DeliverySender, Refusal, SendError, SendOutcome,
};
use crate::event::Event;
use crate::in_flight::{Claiming, InFlight};
use crate::installation::Refresh;
use crate::logline::{py_bool, py_opt, truncate};
use crate::model::{
    ClaimedDelivery, DeliveryStatus, LeaseToken, DELIVERY_ACTION_FIRING, DELIVERY_ACTION_REPEAT,
};
use crate::repository::{DeliveryClaim, EvaluatorRepository, RenewRequest, RepoError};
use crate::signals::{Metric, Signals};
use crate::timing::{
    dispatch_retry_delay, DISPATCH_DELAYED_AFTER_SECONDS, DISPATCH_RETRY_WINDOW_SECONDS,
};

const LEASE_SAFETY_SECONDS: f64 = 2.0;
/// A retry's poll waits this much past the row's next attempt, so it never wakes just before it.
const RETRY_POLL_MARGIN_SECONDS: f64 = 0.05;
/// How often a send refused `shutting_down` is asked again at once (another server answers).
const SHUTTING_DOWN_ASKS: u32 = 3;
/// How often a send refused `unavailable` is asked again, and the short wait before each.
const UNAVAILABLE_ASKS: u32 = 2;
const UNAVAILABLE_WAIT_SECONDS: f64 = 1.0;
/// The most handed-over rows that wait in the queue for a delivery place at once (about 100 bytes
/// each); a row past it is left to the backstop poll, unawaited, as Python leaves every such row.
pub const HANDED_ROWS_CAP: usize = 1024;
/// The delivery places the polls keep while handed-over rows wait in the queue: left to them when
/// one is due, and all they may take until the queue is empty. The queue has the others.
pub const POLL_PLACES: usize = 1;

/// The 15-minute flag's note on the firing (`delayed_note`).
pub fn delayed_note(delivery_id: &str) -> String {
    format!(
        "not delivered {} minutes after it was queued (delivery {delivery_id}); still retrying for up to 24 hours",
        (DISPATCH_DELAYED_AFTER_SECONDS / 60.0).floor() as i64
    )
}

/// Whether this row's 15-minute flag is on the firing already (`already_flagged_delayed`), from the
/// firing's `evaluation_details`: for a sender that reads the firing itself.
pub fn already_flagged_delayed(evaluation_details: &serde_json::Value, delivery_id: &str) -> bool {
    evaluation_details
        .get("notification_errors")
        .and_then(serde_json::Value::as_array)
        .map(|errors| {
            errors.iter().any(|entry| {
                entry.get("category").and_then(serde_json::Value::as_str) == Some("delayed")
                    && entry
                        .get("reason")
                        .map(|reason| match reason.as_str() {
                            Some(text) => text.contains(delivery_id),
                            None => reason.to_string().contains(delivery_id),
                        })
                        .unwrap_or(false)
            })
        })
        .unwrap_or(false)
}

/// The wait after this row's `attempts`-th failed attempt, kept so an attempt runs at the
/// 15-minute mark (if not flagged yet) and at the 24-hour mark (`next_attempt_in`).
pub fn next_attempt_in(attempts: i32, age_seconds: f64, flagged: bool) -> f64 {
    let mut delay = dispatch_retry_delay(attempts);
    if !flagged && age_seconds < DISPATCH_DELAYED_AFTER_SECONDS {
        delay = delay.min(DISPATCH_DELAYED_AFTER_SECONDS - age_seconds);
    }
    delay
        .min(DISPATCH_RETRY_WINDOW_SECONDS - age_seconds)
        .max(0.0)
}

struct RunningDelivery {
    context_key: String,
    row: ClaimedDelivery,
    /// The lease the row is held under now (renewals move it).
    lease_until: Wall,
    renewed_mono: f64,
    deadline: f64,
    sending: bool,
    shutting_down: bool,
    /// Its lease is gone and Python's `delivery_lease_lost` said so: a renewal found it gone, or the
    /// attempt outlived it ([`DeliveryLoop::lease_gone`]). Said once.
    lost: bool,
    /// A poll claimed it, not the queue: it holds one of the polls' places ([`POLL_PLACES`]).
    polled: bool,
    cancel: Arc<Event>,
    done: Arc<Event>,
}

/// A row a check handed over, waiting for a delivery place.
struct HandedRow {
    context_key: String,
    id: String,
}

#[derive(Default)]
struct DeliveryState {
    running: HashMap<String, RunningDelivery>,
    /// Rows handed over and not taken yet, in the order they came: the next free places are theirs,
    /// before the polls', but those the polls keep ([`POLL_PLACES`]). At most [`HANDED_ROWS_CAP`].
    handed: VecDeque<HandedRow>,
    /// Rows handed over whose first attempt here hasn't ended ([`DeliveryLoop::awaits_any`]): those
    /// queued, being claimed or being sent.
    awaited: HashSet<String>,
    next_poll_at: HashMap<String, f64>,
    /// Each context's retries this replica scheduled (monotonic, ascending): a poll runs at each.
    retry_polls: HashMap<String, Vec<f64>>,
    backoffs: HashMap<String, DependencyBackoff>,
    stopping: bool,
    claims_ok: bool,
}

/// An attempt ended in an error that leaves its lease to run out (`delivery_failed`).
struct AttemptFailed(String);

/// Why a claim's rows are handed back unsent, never started ([`DeliveryLoop::release_claimed`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HandBack {
    /// The claim was sent before shutdown began and returned after it.
    Stopping,
    /// The claim was sent while its context was on the delivery list and returned after it left.
    Left,
}

/// Where this replica stands with a context's deliveries ([`DeliveryLoop::delivering`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivering {
    /// The context is on its delivery list.
    Here,
    /// The context has left its delivery list: a move drains it.
    Left,
    /// Shutdown has begun: it claims no more deliveries anywhere.
    Stopping,
}

pub struct DeliveryLoop {
    repository: Arc<dyn EvaluatorRepository>,
    sender: Arc<dyn DeliverySender>,
    refresh: Arc<Refresh>,
    config: Arc<EvaluatorConfig>,
    clock: Arc<dyn Clock>,
    signals: Signals,
    wake: Event,
    /// Claims sent and not yet started or handed back: the drain waits for none.
    claims: InFlight,
    state: Mutex<DeliveryState>,
}

impl DeliveryLoop {
    pub(crate) fn for_owner(
        repository: Arc<dyn EvaluatorRepository>,
        sender: Arc<dyn DeliverySender>,
        refresh: Arc<Refresh>,
        config: Arc<EvaluatorConfig>,
        clock: Arc<dyn Clock>,
        signals: Signals,
    ) -> Arc<Self> {
        Arc::new(Self {
            repository,
            sender,
            refresh,
            config,
            clock,
            signals,
            wake: Event::new(),
            claims: InFlight::new(),
            state: Mutex::new(DeliveryState {
                claims_ok: true,
                ..DeliveryState::default()
            }),
        })
    }

    fn listed(&self, context_key: &str) -> bool {
        self.refresh.schema == context_key
    }

    fn incoming(&self, context_key: &str) -> Option<&str> {
        if !self.listed(context_key) {
            return None;
        }
        self.refresh.current()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, DeliveryState> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    pub fn wake(&self) {
        self.wake.set();
    }

    pub fn claims_ok(&self) -> bool {
        self.state().claims_ok
    }

    /// Rows being sent now, by id.
    pub fn running(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.state().running.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Rows a check just committed (`hand_over`): claim them now instead of at the next poll. They
    /// join the queue, awaited, and take the next free places in order; a row offered again keeps
    /// its place. Past [`HANDED_ROWS_CAP`] a row is left to the backstop poll, unawaited, as Python
    /// leaves every row it has no place for. Rows of a context no longer on the delivery list are
    /// refused: they stay pending for its owner, and nobody here waits for them.
    pub fn hand_over(&self, context_key: &str, delivery_ids: &[String]) {
        let mut state = self.state();
        if state.stopping || delivery_ids.is_empty() {
            return;
        }
        let Some(context_key) = self.incoming(context_key) else {
            return;
        };
        let mut overflow = false;
        for id in delivery_ids {
            if state.running.contains_key(id) {
                // A poll took it before it was handed over: awaited until that attempt ends.
                state.awaited.insert(id.clone());
                continue;
            }
            if state.handed.iter().any(|row| row.id == *id) {
                continue;
            }
            if state.handed.len() >= HANDED_ROWS_CAP {
                overflow = true;
                continue;
            }
            state.handed.push_back(HandedRow {
                context_key: context_key.to_string(),
                id: id.clone(),
            });
            state.awaited.insert(id.clone());
        }
        if overflow {
            // The backstop poll takes it, in the polls' place while the queue holds rows.
            let now = self.clock.monotonic();
            state.next_poll_at.insert(context_key.to_string(), now);
        }
        drop(state);
        self.wake.set();
    }

    /// Whether any of `ids`, handed over, still waits for its first attempt here: queued for a place,
    /// being claimed or being sent; not once that attempt ended (answered, refused or failed), nor when
    /// it was claimed and not taken (it wasn't claimable then) or left to the backstop poll (past the
    /// queue's bound, a failed claim, its context left). None does once shutdown has begun. A check
    /// that waited for a page names it this replica's then ([`crate::join::CheckHost`]).
    pub fn awaits_any(&self, ids: &[String]) -> bool {
        let state = self.state();
        !state.stopping && ids.iter().any(|id| state.awaited.contains(id))
    }

    /// Where this replica stands with `context_key`'s deliveries now: a check waiting for a page there
    /// ends its wait at once when this replica is shutting down, or when the context has left its
    /// delivery list and the page is not being sent (`join::CheckHost::page_wait_cut`).
    pub fn delivering(&self, context_key: &str) -> Delivering {
        if self.state().stopping {
            Delivering::Stopping
        } else if self.incoming(context_key).is_some() {
            Delivering::Here
        } else {
            Delivering::Left
        }
    }

    /// `ids` are no longer awaited: their attempt ended, or a claim didn't take them.
    fn stop_awaiting<'a>(&self, ids: impl IntoIterator<Item = &'a String>) {
        let mut state = self.state();
        for id in ids {
            state.awaited.remove(id);
        }
    }

    pub fn free_places(&self) -> usize {
        self.config
            .delivery_places
            .saturating_sub(self.state().running.len())
    }

    fn stopping(&self) -> bool {
        self.state().stopping
    }

    /// Until shutdown: the fast path, then the polls that are due, then a wait.
    pub async fn run(self: Arc<Self>) {
        while self.refresh.current().is_none() && !self.stopping() {
            self.clock
                .wait(&self.wake, self.config.max_round_gap_seconds)
                .await;
            self.wake.clear();
        }
        while !self.stopping() {
            self.wake.clear();
            self.take_handed().await;
            self.poll_due().await;
            let delay = self.sleep_seconds();
            self.clock.wait(&self.wake, delay).await;
        }
    }

    /// The queue's rows, into the free places, oldest first: each claim takes the first rows of one
    /// context, no more than the places the queue may take ([`Self::queue_places`]), so a row it
    /// doesn't return wasn't claimable (another lease holds it, or its firing's earlier row is
    /// pending): the backstop poll covers it. With no place for it the rows stay queued, awaited,
    /// for the next.
    pub async fn take_handed(self: &Arc<Self>) {
        loop {
            let next = {
                let mut state = self.state();
                let places = self.queue_places(&state);
                if state.stopping || places == 0 {
                    None
                } else {
                    self.next_handed(&mut state, places)
                        .map(|(entry_key, ids)| (entry_key, ids, places))
                }
            };
            let Some((context_key, ids, places)) = next else {
                return;
            };
            self.claim(&context_key, Some(ids), places).await;
        }
    }

    /// The free places the queue may take now: every one, but while a listed context's poll is due
    /// and polled rows hold fewer than [`POLL_PLACES`], the rest of those are left to the polls.
    fn queue_places(&self, state: &DeliveryState) -> usize {
        let free = self
            .config
            .delivery_places
            .saturating_sub(state.running.len());
        let owed = POLL_PLACES.saturating_sub(polled_running(state));
        if free == 0 || owed == 0 {
            return free;
        }
        let now = self.clock.monotonic();
        let due = self
            .refresh
            .current()
            .is_some_and(|schema| poll_at(state, schema) <= now);
        if due {
            free.saturating_sub(owed)
        } else {
            free
        }
    }

    /// How many rows a poll may claim now: none while stopping; every free place while the queue is
    /// empty; while it holds rows, what the polls' own places ([`POLL_PLACES`]) have free.
    fn poll_places(&self, state: &DeliveryState) -> usize {
        if state.stopping {
            return 0;
        }
        let free = self
            .config
            .delivery_places
            .saturating_sub(state.running.len());
        if state.handed.is_empty() {
            free
        } else {
            free.min(POLL_PLACES.saturating_sub(polled_running(state)))
        }
    }

    /// The queue's next claim, taken under the state lock: the first rows of its first context still
    /// on the delivery list, at most `places` ([`first_of_one_context`]). The rows of a context
    /// outside the bound context leave the queue first,
    /// no longer awaited, and are never claimed here.
    fn next_handed(
        &self,
        state: &mut DeliveryState,
        places: usize,
    ) -> Option<(String, Vec<String>)> {
        while let Some(front) = state.handed.front() {
            if self.listed(&front.context_key) {
                break;
            }
            let context_key = front.context_key.clone();
            let DeliveryState {
                handed, awaited, ..
            } = state;
            handed.retain(|row| {
                let gone = row.context_key == context_key;
                if gone {
                    awaited.remove(&row.id);
                }
                !gone
            });
        }
        first_of_one_context(&mut state.handed, places)
    }

    /// The polls that are due, the longest overdue first, each claiming what [`Self::poll_places`]
    /// allows: a poll that fell due earlier is never passed by one that fell due after it (a
    /// context whose sends keep ending is due again at each end).
    pub async fn poll_due(self: &Arc<Self>) {
        let now = self.clock.monotonic();
        let due = {
            let state = self.state();
            self.refresh
                .current()
                .filter(|schema| poll_at(&state, schema) <= now)
        };
        if let Some(schema) = due {
            self.poll_one(schema, now).await;
        }
    }

    async fn poll_one(self: &Arc<Self>, context_key: &str, now: f64) -> bool {
        let places = {
            let mut state = self.state();
            let places = self.poll_places(&state);
            if places == 0 {
                return false;
            }
            // Left the list since this pass began, or polled meanwhile.
            if !self.listed(context_key) || poll_at(&state, context_key) > now {
                return true;
            }
            if let Some(retries) = state.retry_polls.get_mut(context_key) {
                retries.retain(|at| *at > now);
                if retries.is_empty() {
                    state.retry_polls.remove(context_key);
                }
            }
            state.next_poll_at.insert(
                context_key.to_string(),
                now + self.config.delivery_backstop_seconds,
            );
            places
        };
        self.claim(context_key, None, places).await;
        true
    }

    /// How long the loop waits before its next look: none while stopping or while a queued row has a
    /// free place (or a due poll the polls' place); with every place taken, until an attempt ends (it
    /// wakes the loop).
    pub fn sleep_seconds(&self) -> f64 {
        let state = self.state();
        if state.stopping {
            return 0.0;
        }
        let free = self
            .config
            .delivery_places
            .saturating_sub(state.running.len());
        if free > 0 && !state.handed.is_empty() {
            return 0.0;
        }
        let backstop = self.config.delivery_backstop_seconds;
        let Some(schema) = self.refresh.current() else {
            return backstop;
        };
        if free == 0 {
            return backstop;
        }
        let now = self.clock.monotonic();
        let soonest = f64::INFINITY.min(poll_at(&state, schema));
        (soonest - now).max(0.0).min(backstop)
    }

    /// Claim the rows `ids` (from the queue), or the context's pending rows (a poll), into at most
    /// `places` of the free places.
    async fn claim(self: &Arc<Self>, context_key: &str, ids: Option<Vec<String>>, places: usize) {
        InstallationClaim {
            delivery_loop: self,
            context_key,
        }
        .claim_deliveries(ids, places)
        .await;
    }
}

struct InstallationClaim<'a> {
    delivery_loop: &'a Arc<DeliveryLoop>,
    context_key: &'a str,
}

impl InstallationClaim<'_> {
    async fn claim_deliveries(&self, ids: Option<Vec<String>>, places: usize) {
        // Held until what this claim returns is started or handed back (`in_flight`).
        let _claiming = self.claiming();
        let started = self.monotonic();
        let polled = ids.is_none();
        let claimed = self.claim(ids.as_deref(), places).await;
        if let Ok(rows) = &claimed {
            self.report_over_limit(places, rows.len());
        }
        // Read again now the claim has answered. Sent before shutdown began and returned after, or
        // sent while the context was listed and returned after it left the delivery list: its
        // rows are handed back unsent, never started.
        let hand_back = if self.stopping() {
            Some(HandBack::Stopping)
        } else if !self.listed() {
            Some(HandBack::Left)
        } else {
            None
        };
        // Handed-over rows this claim doesn't start (it had a place for each, so they weren't
        // claimable; it failed; or they are handed back) aren't awaited: a poll takes them.
        if let Some(handed) = &ids {
            let starting: HashSet<&String> = match (&claimed, hand_back) {
                (Ok(rows), None) => rows.iter().map(|row| &row.id).collect(),
                _ => HashSet::new(),
            };
            self.stop_awaiting(handed.iter().filter(|id| !starting.contains(id)));
        }
        if let (Some(why), Ok(rows)) = (hand_back, &claimed) {
            self.hand_back(rows, why).await;
            return;
        }
        match claimed {
            Err(error) => self.failed(error),
            Ok(rows) => {
                self.succeeded(&rows, polled);
                for row in rows {
                    if self.running(&row.id) {
                        continue; // can't happen: the lease excludes it; never send twice regardless
                    }
                    self.start(row, started, polled);
                }
            }
        }
    }

    fn claiming(&self) -> Claiming<'_> {
        self.delivery_loop.claims.begin()
    }

    fn monotonic(&self) -> f64 {
        self.delivery_loop.clock.monotonic()
    }

    async fn claim(
        &self,
        ids: Option<&[String]>,
        places: usize,
    ) -> Result<Vec<ClaimedDelivery>, RepoError> {
        let claim = DeliveryClaim {
            context_key: self.context_key.to_string(),
            replica: self.delivery_loop.config.replica.clone(),
            free_deliveries: places,
            lease_seconds: self.delivery_loop.config.lease_seconds,
            ids: ids.map(<[String]>::to_vec),
        };
        self.delivery_loop.repository.claim_deliveries(claim).await
    }

    fn report_over_limit(&self, asked: usize, leased: usize) {
        self.delivery_loop
            .report_over_limit(self.context_key, asked, leased);
    }

    fn stopping(&self) -> bool {
        self.delivery_loop.stopping()
    }

    fn listed(&self) -> bool {
        self.delivery_loop.listed(self.context_key)
    }

    fn stop_awaiting<'a>(&self, ids: impl IntoIterator<Item = &'a String>) {
        self.delivery_loop.stop_awaiting(ids);
    }

    async fn hand_back(&self, rows: &[ClaimedDelivery], why: HandBack) {
        self.delivery_loop
            .release_claimed(self.context_key, rows, why)
            .await;
    }

    fn failed(&self, error: RepoError) {
        let context_key = self.context_key;
        let mut state = self.delivery_loop.state();
        let mut backoff = state.backoffs.remove(context_key).unwrap_or_default();
        let delay = backoff.failed();
        let failures = backoff.failures();
        state.claims_ok = false;
        // Kept only for a context still listed: one that left while its claim ran keeps nothing.
        if self.listed() {
            state.backoffs.insert(context_key.to_string(), backoff);
            state
                .next_poll_at
                .insert(context_key.to_string(), self.monotonic() + delay);
        }
        drop(state);
        tracing::warn!(
            exception.message = %error,
            "monitor_evaluator.delivery_claim_failed{} failures={} retry_in={}s",
            self.delivery_loop.config.words.field(self.context_key),
            failures,
            crate::logline::py_fixed(delay, 1)
        );
    }

    fn succeeded(&self, rows: &[ClaimedDelivery], polled: bool) {
        let mut state = self.delivery_loop.state();
        // Succeeded: a backoff with no failures is a fresh one (`DependencyBackoff::succeeded`).
        state.backoffs.remove(self.context_key);
        state.claims_ok = true;
        // A row a poll took while it waited in the queue leaves the queue: it stays awaited
        // until this attempt ends.
        if polled && !rows.is_empty() && !state.handed.is_empty() {
            let taken: HashSet<&String> = rows.iter().map(|row| &row.id).collect();
            state.handed.retain(|row| !taken.contains(&row.id));
        }
    }

    fn running(&self, id: &str) -> bool {
        self.delivery_loop.state().running.contains_key(id)
    }

    fn start(&self, row: ClaimedDelivery, started: f64, polled: bool) {
        self.delivery_loop
            .start(self.context_key, row, started, polled);
    }
}

impl DeliveryLoop {
    /// The delivery claim's tripwire: a committed claim returned more rows than the free
    /// places it asked for, as the claim did while PostgreSQL could run its pick again for each row of
    /// a nested loop. The pick runs once since, so this should never happen.
    ///
    /// The extra rows go where the others go, started or handed back: each is this replica's lease
    /// now, its attempt counted, so the replica runs more sends than its places until they finish,
    /// and claims nothing more meanwhile. Left unstarted, a row would sit leased and unsent until its
    /// lease ran out, and the next claim would count it uncertain.
    fn report_over_limit(&self, context_key: &str, asked: usize, leased: usize) {
        if leased <= asked {
            return;
        }
        tracing::error!(
            "monitor_evaluator.delivery_claim_over_limit{} replica={} asked={} leased={}: a committed \
             delivery claim leased more rows than it asked for; its rows are handled like any claim's",
            self.config.words.field(&context_key),
            self.config.replica,
            asked,
            leased
        );
        self.signals.count(
            Metric::DeliveryClaimOverLimitTotal,
            vec![("evaluation_context", context_key.to_string())],
            1.0,
        );
    }

    fn start(
        self: &Arc<Self>,
        context_key: &str,
        row: ClaimedDelivery,
        claim_started: f64,
        polled: bool,
    ) {
        let cancel = Arc::new(Event::new());
        let done = Arc::new(Event::new());
        let id = row.id.clone();
        self.state().running.insert(
            id.clone(),
            RunningDelivery {
                context_key: context_key.to_string(),
                lease_until: row.lease_until,
                row,
                renewed_mono: claim_started,
                deadline: claim_started + self.config.lease_seconds as f64 - LEASE_SAFETY_SECONDS,
                sending: false,
                shutting_down: false,
                lost: false,
                polled,
                cancel: cancel.clone(),
                done: done.clone(),
            },
        );
        let this = self.clone();
        tokio::spawn(async move {
            this.deliver(id, cancel).await;
            done.set();
        });
    }

    async fn deliver(self: Arc<Self>, delivery_id: String, cancel: Arc<Event>) {
        let Some((context_key, row)) = self
            .state()
            .running
            .get(&delivery_id)
            .map(|running| (running.context_key.clone(), running.row.clone()))
        else {
            return;
        };
        if row.uncertain {
            self.signals.count(
                Metric::DeliveryUncertainTotal,
                vec![
                    ("evaluation_context", context_key.clone()),
                    ("action", row.action.clone()),
                ],
                1.0,
            );
            tracing::warn!(
                "monitor_evaluator.delivery_uncertain{} delivery={} firing={} action={}: the previous \
                 attempt's lease ran out before it recorded an outcome; its send may have landed",
                self.config.words.field(&context_key),
                row.id,
                row.firing_id,
                row.action
            );
        }
        let attempt = std::panic::AssertUnwindSafe(self.attempt(&context_key, &row)).catch_unwind();
        tokio::select! {
            biased;
            _ = cancel.wait() => {}
            ended = attempt => match ended {
                Ok(Ok(())) => {}
                Ok(Err(AttemptFailed(error))) => {
                    // A dependency failed around the send: the lease runs out and the row is claimed
                    // again; receivers already in the ledger are not re-sent.
                    tracing::error!(exception.message = %error, "monitor_evaluator.delivery_failed{} delivery={}", self.config.words.field(&context_key), row.id);
                }
                Err(_) => {
                    tracing::error!(exception.message = "the attempt panicked", "monitor_evaluator.delivery_failed{} delivery={}", self.config.words.field(&context_key), row.id);
                }
            },
        }
        let now = self.clock.monotonic();
        let mut state = self.state();
        let shutting_down = state
            .running
            .get(&delivery_id)
            .map(|running| running.shutting_down)
            .unwrap_or(false);
        if !shutting_down {
            state.running.remove(&delivery_id);
            // The firing's next row (its all-clear after its page) may be claimable now, if the
            // context is still this replica's to poll.
            if self.listed(&context_key) {
                state.next_poll_at.insert(context_key, now);
            }
        }
        drop(state);
        self.stop_awaiting([&delivery_id]);
        self.wake.set();
    }

    /// Mark whether a request that may send is out for `delivery_id`; the lease it is held under now.
    fn mark_sending(&self, delivery_id: &str, sending: bool) -> Option<Wall> {
        let mut state = self.state();
        let running = state.running.get_mut(delivery_id)?;
        running.sending = sending;
        Some(running.lease_until)
    }

    /// One attempt at `row`: the caller's half of the send route's lease rule. Each request goes
    /// under the lease the row is held under at that moment (the claim's, or the last renewal's) and
    /// is answered by its end or not at all. An answer is recorded under the lease; a refusal records
    /// nothing; without an answer nothing is finished, retried or released.
    async fn attempt(&self, context_key: &str, row: &ClaimedDelivery) -> Result<(), AttemptFailed> {
        let mut renewed = false;
        let (mut shutting_down_asks, mut unavailable_asks) = (0, 0);
        loop {
            let Some(lease_until) = self.mark_sending(&row.id, true) else {
                return Ok(());
            };
            if lease_until <= self.clock.now() {
                // Nothing may be asked under a lease that has ended.
                self.mark_sending(&row.id, false);
                log_lease_lost(
                    self.config.words,
                    context_key,
                    row,
                    "the lease ended before the send was asked for",
                );
                return Ok(());
            }
            let answer = self
                .sender
                .send(context_key.to_string(), row.clone(), lease_until)
                .await;
            match answer {
                Ok(SendOutcome::Delivered) => {
                    return self
                        .finish(context_key, row, DeliveryStatus::Delivered, None)
                        .await
                }
                Ok(SendOutcome::Permanent) => {
                    // Every receiver failed for good (AGENT-NOTIFY-5): not retried.
                    return self
                        .finish(
                            context_key,
                            row,
                            DeliveryStatus::Delivered,
                            Some("permanent".to_string()),
                        )
                        .await;
                }
                Ok(SendOutcome::Dropped { reason }) => {
                    return self
                        .finish(context_key, row, DeliveryStatus::Dropped, Some(reason))
                        .await;
                }
                Ok(SendOutcome::Retry {
                    error_kind,
                    error,
                    flagged_delayed,
                }) => {
                    if error_kind == "retriable" {
                        log_retriable(
                            self.config.words,
                            context_key,
                            row,
                            error.as_deref().unwrap_or(&error_kind),
                        );
                    }
                    return self
                        .retry(context_key, row, flagged_delayed, &error_kind, error, 0.0)
                        .await;
                }
                Ok(SendOutcome::RetryAfter {
                    error_kind,
                    error,
                    retry_after_seconds,
                }) => {
                    // A native sender's receiver asked to be left alone this long: the schedule's
                    // next attempt, or later.
                    return self
                        .retry(
                            context_key,
                            row,
                            false,
                            &error_kind,
                            error,
                            retry_after_seconds,
                        )
                        .await;
                }
                Ok(SendOutcome::Refused(refusal)) => {
                    // The server did nothing for this request.
                    self.mark_sending(&row.id, false);
                    match refusal {
                        Refusal::LeaseTooShort if !renewed => {
                            renewed = true;
                            match self.renew_now(context_key, row).await {
                                Renewal::Renewed => continue,
                                Renewal::Lost => {
                                    log_lease_lost(
                                        self.config.words,
                                        context_key,
                                        row,
                                        "the renewal after lease_too_short found it gone",
                                    );
                                    return Ok(());
                                }
                                Renewal::Failed(error) => return Err(AttemptFailed(error)),
                            }
                        }
                        Refusal::LeaseTooShort => {
                            // A lease just renewed was still too short: the server needs more than one holds.
                            let error = "the API server refused the send under a lease just renewed (lease_too_short)"
                                .to_string();
                            tracing::error!(
                                "monitor_evaluator.delivery_lease_too_short{} delivery={}: {}",
                                self.config.words.field(&context_key),
                                row.id,
                                error
                            );
                            return self
                                .retry(context_key, row, true, "retriable", Some(error), 0.0)
                                .await;
                        }
                        Refusal::ShuttingDown if shutting_down_asks < SHUTTING_DOWN_ASKS => {
                            // That server is stopping: ask again at once, on a new connection, and another
                            // server answers.
                            shutting_down_asks += 1;
                            continue;
                        }
                        Refusal::Unavailable if unavailable_asks < UNAVAILABLE_ASKS => {
                            // The row couldn't be read within the server's budget: ask again after a short
                            // wait, while the lease allows (a lease grown too short is refused and renewed).
                            unavailable_asks += 1;
                            self.clock.sleep(UNAVAILABLE_WAIT_SECONDS).await;
                            continue;
                        }
                        Refusal::ShuttingDown | Refusal::Unavailable => {
                            // Asked again and refused again: nothing was done, so it waits for its next
                            // attempt on the schedule.
                            let error = format!(
                                "the API server did nothing for the send ({}), asked {} times",
                                refusal.as_str(),
                                1 + shutting_down_asks + unavailable_asks
                            );
                            log_retriable(self.config.words, context_key, row, &error);
                            return self
                                .retry(context_key, row, true, "retriable", Some(error), 0.0)
                                .await;
                        }
                        Refusal::LeaseExpired => {
                            // The lease ended by the database clock and nothing was sent under it: hand the
                            // row back unsent while this token still holds it, so its next claim is not
                            // counted uncertain.
                            log_lease_lost(
                                self.config.words,
                                context_key,
                                row,
                                "the server found the lease ended (lease_expired)",
                            );
                            self.release_unsent(context_key, row).await;
                            return Ok(());
                        }
                        Refusal::LeaseNotHeld | Refusal::NotPending | Refusal::NotFound => {
                            // Another lease holds it, it is finished, or it is gone: nothing to record.
                            tracing::warn!(
                                "monitor_evaluator.delivery_refused{} delivery={} refusal={}: the server did \
                                 nothing and the row is left as it is",
                                self.config.words.field(&context_key),
                                row.id,
                                refusal.as_str()
                            );
                            return Ok(());
                        }
                    }
                }
                Err(SendError::NotSent(error)) => {
                    // The server never acted on the request: retried on the schedule, its lease freed by
                    // the retry and never released early. Its 15-minute mark waits for an answer that can
                    // say whether the firing has it.
                    self.mark_sending(&row.id, false);
                    log_retriable(self.config.words, context_key, row, &error);
                    return self
                        .retry(context_key, row, true, "retriable", Some(error), 0.0)
                        .await;
                }
                Err(SendError::Unknown(error)) => {
                    // The send may have started: record nothing. The lease runs out and the next claim
                    // counts the row uncertain. When that lease is gone already (a renewal found it gone,
                    // or it ended while this process was frozen or starved, so no renewal ran, as in a
                    // drill), this is Python's lease lost, not a dependency that failed.
                    if self.lease_gone(context_key, row) {
                        return Ok(());
                    }
                    return Err(AttemptFailed(error));
                }
            }
        }
    }

    /// Mark `delivery_id`'s lease under `token` gone (no other lease of the row); whether it wasn't
    /// marked yet (so the line is still to be said).
    fn first_to_find_lost(&self, delivery_id: &str, token: LeaseToken) -> bool {
        self.state()
            .running
            .get_mut(delivery_id)
            .filter(|running| running.row.lease_token == token)
            .is_some_and(|running| !std::mem::replace(&mut running.lost, true))
    }

    /// Whether `row`'s lease, as this replica holds it, is gone: a renewal found it gone, or it ended
    /// by this replica's clock, no renewal having moved it (the process was frozen or starved past it).
    /// The first to find it so says it in Python's line ([`log_python_lease_lost`]).
    fn lease_gone(&self, context_key: &str, row: &ClaimedDelivery) -> bool {
        let now = self.clock.now();
        let gone = self
            .state()
            .running
            .get(&row.id)
            .filter(|running| running.row.lease_token == row.lease_token)
            .is_some_and(|running| running.lost || running.lease_until <= now);
        if gone && self.first_to_find_lost(&row.id, row.lease_token) {
            log_python_lease_lost(self.config.words, context_key, &row.id);
        }
        gone
    }

    /// Renew this row's lease at once (a send refused with too little lease left).
    async fn renew_now(&self, context_key: &str, row: &ClaimedDelivery) -> Renewal {
        let started = self.clock.monotonic();
        let request = RenewRequest {
            context_key: context_key.to_string(),
            replica: self.config.replica.clone(),
            tokens: vec![row.lease_token],
            lease_seconds: self.config.lease_seconds,
        };
        match self.repository.renew_deliveries(request).await {
            Err(error) => Renewal::Failed(error.to_string()),
            Ok(renewed) => {
                if self
                    .apply_renewals(&renewed, &[(row.id.clone(), row.lease_token)], started)
                    .is_empty()
                {
                    Renewal::Renewed
                } else {
                    Renewal::Lost
                }
            }
        }
    }

    /// Hand a row back whose send never went out under this lease (`release_delivery(sent=False)`).
    async fn release_unsent(&self, context_key: &str, row: &ClaimedDelivery) {
        let released = self
            .repository
            .release_delivery(
                context_key.to_string(),
                row.id.clone(),
                row.lease_token,
                false,
            )
            .await;
        if let Err(error) = released {
            tracing::warn!(
                exception.message = %error,
                "monitor_evaluator.delivery_release_failed{} delivery={}: its lease runs out instead",
                self.config.words.field(&context_key),
                row.id
            );
        }
    }

    /// Ask for a mark on the row's firing under its lease; whether the firing has it now. A mark that
    /// fails or is refused is logged, and the attempt's outcome is recorded all the same.
    async fn annotate(
        &self,
        context_key: &str,
        row: &ClaimedDelivery,
        mark: Annotation,
        error_kind: Option<&str>,
        error: Option<String>,
    ) -> bool {
        let note = || DeliveryNote {
            mark,
            context_key: context_key.to_string(),
            row: row.clone(),
            lease_until: self.lease_until(&row.id).unwrap_or(row.lease_until),
            error_kind: error_kind.map(str::to_string),
            error: error.clone(),
        };
        let mut answer = self.sender.annotate(note()).await;
        // Nothing was done: ask once more, at once after `shutting_down`, after a short wait after
        // `unavailable`.
        match answer {
            Ok(Annotated::Refused(Refusal::ShuttingDown)) => {
                answer = self.sender.annotate(note()).await;
            }
            Ok(Annotated::Refused(Refusal::Unavailable)) => {
                self.clock.sleep(UNAVAILABLE_WAIT_SECONDS).await;
                answer = self.sender.annotate(note()).await;
            }
            _ => {}
        }
        match answer {
            Ok(Annotated::Written | Annotated::NotWritten) => true,
            Ok(Annotated::Refused(refusal)) => {
                tracing::warn!(
                    "monitor_evaluator.delivery_annotate_refused{} delivery={} mark={} refusal={}",
                    self.config.words.field(&context_key),
                    row.id,
                    mark.as_str(),
                    refusal.as_str()
                );
                false
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "monitor_evaluator.delivery_annotate_failed{} delivery={} mark={}",
                    self.config.words.field(&context_key),
                    row.id,
                    mark.as_str()
                );
                false
            }
        }
    }

    async fn finish(
        &self,
        context_key: &str,
        row: &ClaimedDelivery,
        status: DeliveryStatus,
        error_kind: Option<String>,
    ) -> Result<(), AttemptFailed> {
        let recorded = self
            .repository
            .finish_delivery(
                context_key.to_string(),
                row.id.clone(),
                row.lease_token,
                status,
                error_kind.clone(),
            )
            .await
            .map_err(|error| AttemptFailed(error.to_string()))?;
        let outcome = status.as_str();
        self.signals.count(
            Metric::DeliveryAttemptsTotal,
            vec![
                ("evaluation_context", context_key.to_string()),
                ("action", row.action.clone()),
                ("outcome", outcome.to_string()),
            ],
            1.0,
        );
        let line = format!(
            "monitor_evaluator.delivery_{}{} delivery={} firing={} action={} attempts={} reason={} recorded={}",
            outcome,
            self.config.words.field(&context_key),
            row.id,
            row.firing_id,
            row.action,
            row.attempts,
            py_opt(error_kind.as_deref()),
            py_bool(recorded)
        );
        if status != DeliveryStatus::Delivered || error_kind.is_some() {
            tracing::warn!("{}", line);
        } else {
            tracing::info!("{}", line);
        }
        Ok(())
    }

    /// Retry on the schedule, no sooner than `at_least_seconds` from now (a receiver's own wait), and
    /// never past the 24-hour window.
    async fn retry(
        &self,
        retry_key: &str,
        row: &ClaimedDelivery,
        flagged_delayed: bool,
        error_kind: &str,
        error: Option<String>,
        at_least_seconds: f64,
    ) -> Result<(), AttemptFailed> {
        let age = seconds_between(row.created_at, self.clock.now()).max(0.0);
        // A receiver's own wait that reaches past the 24-hour window leaves no attempt it allows:
        // the row is finished now, as at the window, never retried early. The cloud's sender asks
        // for no wait (`at_least_seconds` 0), so its rows end as they always have.
        let waits_past_window =
            at_least_seconds > 0.0 && age + at_least_seconds >= DISPATCH_RETRY_WINDOW_SECONDS;
        if age >= DISPATCH_RETRY_WINDOW_SECONDS || waits_past_window {
            // The 24-hour mark goes first: once finished, the row is no longer under the lease the
            // mark is asked under. The server words it: `not delivered in 24 hours: <error or kind>`.
            // Each `exhausted` request appends a note and counts, so it is asked at most once per row:
            // a lease whose mark got no answer and whose row wasn't finished leaves the row uncertain,
            // and an uncertain row is finished without asking again (the mark may be written).
            if row.uncertain {
                tracing::warn!(
                    "monitor_evaluator.delivery_annotate_skipped{} delivery={} mark=exhausted: the \
                     previous attempt's lease ran out without an outcome, so its 24-hour mark may already be \
                     written; not asked again",
                    self.config.words.field(&retry_key),
                    row.id
                );
            } else {
                self.annotate(
                    retry_key,
                    row,
                    Annotation::Exhausted,
                    Some(error_kind),
                    error,
                )
                .await;
            }
            return self
                .finish(
                    retry_key,
                    row,
                    DeliveryStatus::Exhausted,
                    Some(error_kind.to_string()),
                )
                .await;
        }
        let mut flagged = flagged_delayed;
        if !flagged && age >= DISPATCH_DELAYED_AFTER_SECONDS {
            // Once per row: the server leaves a firing that already has this row's mark alone.
            flagged = self
                .annotate(retry_key, row, Annotation::Delayed, None, None)
                .await;
        }
        // No sooner than the receiver asked: within the window, as the check above made sure.
        let delay = next_attempt_in(row.attempts, age, flagged)
            .max(at_least_seconds)
            .max(0.0);
        self.repository
            .retry_delivery(
                retry_key.to_string(),
                row.id.clone(),
                row.lease_token,
                delay,
                error_kind.to_string(),
            )
            .await
            .map_err(|error| AttemptFailed(error.to_string()))?;
        self.signals.count(
            Metric::DeliveryAttemptsTotal,
            vec![
                ("evaluation_context", retry_key.to_string()),
                ("action", row.action.clone()),
                ("outcome", "retried".to_string()),
            ],
            1.0,
        );
        let at = self.clock.monotonic() + delay + RETRY_POLL_MARGIN_SECONDS;
        let mut state = self.state();
        // A context that left while this attempt ran is polled by its new owner, not here.
        if self.listed(retry_key) {
            let retries = state.retry_polls.entry(retry_key.to_string()).or_default();
            let position = retries.partition_point(|scheduled| *scheduled <= at);
            retries.insert(position, at);
        }
        Ok(())
    }

    // -- leases ----------------------------------------------------------------

    pub async fn renewals(self: Arc<Self>) {
        let interval = self.config.renewal_interval_seconds();
        loop {
            self.clock.sleep(interval).await;
            self.renew_once().await;
        }
    }

    pub async fn renew_once(&self) {
        let now = self.clock.monotonic();
        let mut due: Vec<(String, Vec<(String, LeaseToken)>)> = Vec::new();
        {
            let state = self.state();
            let mut by_context: HashMap<String, Vec<(String, LeaseToken)>> = HashMap::new();
            for (id, running) in &state.running {
                if !running.shutting_down
                    && now - running.renewed_mono >= self.config.renew_after_seconds
                {
                    by_context
                        .entry(running.context_key.clone())
                        .or_default()
                        .push((id.clone(), running.row.lease_token));
                }
            }
            let mut members: Vec<String> = by_context.keys().cloned().collect();
            members.sort();
            for entry_key in members {
                if let Some(rows) = by_context.remove(&entry_key) {
                    due.push((entry_key, rows));
                }
            }
        }
        for (context_key, rows) in due {
            let started = self.clock.monotonic();
            InstallationLeases {
                delivery_loop: self,
                context_key: &context_key,
            }
            .renew_deliveries(&rows, started)
            .await;
        }
    }

    /// Apply a renewal's answer to `rows`, each a row and the token the renewal was asked for: only to
    /// a row this replica still holds under that token, never to a later lease of the same row claimed
    /// while the renewal waited (its token is absent from the answer). The rows whose lease it did not
    /// renew.
    fn apply_renewals(
        &self,
        renewed: &HashMap<LeaseToken, Wall>,
        rows: &[(String, LeaseToken)],
        started: f64,
    ) -> Vec<(String, LeaseToken)> {
        let mut lost = Vec::new();
        let mut state = self.state();
        for (id, token) in rows {
            let Some(running) = state
                .running
                .get_mut(id)
                .filter(|running| running.row.lease_token == *token)
            else {
                continue;
            };
            match renewed.get(token) {
                Some(lease_until) => {
                    running.renewed_mono = started;
                    running.deadline =
                        started + self.config.lease_seconds as f64 - LEASE_SAFETY_SECONDS;
                    running.lease_until = *lease_until;
                }
                None => lost.push((id.clone(), *token)),
            }
        }
        lost
    }

    // -- shutdown --------------------------------------------------------------

    pub fn stop_claiming(&self) {
        {
            let mut state = self.state();
            state.stopping = true;
            state.handed.clear();
            state.awaited.clear();
        }
        self.wake.set();
    }

    /// Rows a claim returned once shutdown had begun, or once its context had left the delivery list:
    /// handed back unsent (`release_delivery(sent=False)`), never started.
    async fn release_claimed(&self, context_key: &str, rows: &[ClaimedDelivery], why: HandBack) {
        for row in rows {
            let released = self
                .repository
                .release_delivery(
                    context_key.to_string(),
                    row.id.clone(),
                    row.lease_token,
                    false,
                )
                .await;
            if let Err(error) = released {
                tracing::warn!(
                    exception.message = %error,
                    "monitor_evaluator.delivery_release_failed{} delivery={}: its lease runs out instead",
                    self.config.words.field(&context_key),
                    row.id
                );
            }
        }
        if rows.is_empty() {
            return;
        }
        match why {
            HandBack::Stopping => tracing::info!(
                "monitor_evaluator.delivery_claimed_after_stop{} released={}: a claim sent before shutdown \
                 began returned after it; its rows were handed back unsent, not started",
                self.config.words.field(&context_key),
                rows.len()
            ),
            HandBack::Left => tracing::info!(
                "monitor_evaluator.delivery_claimed_after_leaving{} released={}: a claim sent while the \
                 evaluation context was on this evaluator's delivery list returned after it left; its rows were handed \
                 back unsent, not started",
                self.config.words.field(&context_key),
                rows.len()
            ),
        }
    }

    /// Let sends already started finish until `deadline_mono`; cancel the rest, then release the
    /// leases of those whose send was never asked for. Claims already sent are waited for first
    /// (within the same budget), so a row one of them returns is either handed back or seen here.
    pub async fn drain(&self, deadline_mono: f64) {
        self.stop_claiming();
        self.claims
            .settled(deadline_mono - self.clock.monotonic())
            .await;
        let pending: Vec<Arc<Event>> = self
            .state()
            .running
            .values()
            .map(|running| running.done.clone())
            .collect();
        // With no budget left, nothing still waiting to start is let start.
        let remaining = deadline_mono - self.clock.monotonic();
        if !pending.is_empty() && remaining > 0.0 {
            let wait = futures::future::join_all(pending.iter().map(|done| done.wait()));
            let _ = tokio::time::timeout(seconds(remaining), wait).await;
        }
        let unfinished: Vec<(String, LeaseToken, Arc<Event>, Arc<Event>)> = {
            let mut state = self.state();
            state
                .running
                .iter_mut()
                .filter(|(_, running)| !running.done.is_set())
                .map(|(id, running)| {
                    running.shutting_down = true;
                    (
                        id.clone(),
                        running.row.lease_token,
                        running.cancel.clone(),
                        running.done.clone(),
                    )
                })
                .collect()
        };
        for (_, _, cancel, _) in &unfinished {
            cancel.set();
        }
        futures::future::join_all(unfinished.iter().map(|(_, _, _, done)| done.wait())).await;
        for (id, token, _, _) in unfinished {
            let held = {
                let mut state = self.state();
                match state.running.get(&id) {
                    Some(running) if running.row.lease_token == token => state.running.remove(&id),
                    _ => None,
                }
            };
            let Some(running) = held else {
                continue;
            };
            InstallationLeases {
                delivery_loop: self,
                context_key: &running.context_key,
            }
            .release_cancelled(&id, running.row.lease_token, running.sending)
            .await;
        }
    }

    /// When `row`'s lease, as this replica holds it, ends (for tests and the sender).
    pub fn lease_until(&self, delivery_id: &str) -> Option<Wall> {
        self.state()
            .running
            .get(delivery_id)
            .map(|running| running.lease_until)
    }

    /// The wall time `seconds` from now, for a sender bounding its work.
    pub fn wall_in(&self, value: f64) -> Wall {
        add_seconds(self.clock.now(), value)
    }

    /// Whether a page action (a page or a repeat) for the sender's pre-send rule (`closed_by_a_person`).
    pub fn is_page(action: &str) -> bool {
        action == DELIVERY_ACTION_FIRING || action == DELIVERY_ACTION_REPEAT
    }
}

struct InstallationLeases<'a> {
    delivery_loop: &'a DeliveryLoop,
    context_key: &'a str,
}

impl InstallationLeases<'_> {
    async fn renew_deliveries(&self, rows: &[(String, LeaseToken)], started: f64) {
        match self.renew(rows).await {
            Err(error) => self.report_failed(rows.len(), error),
            Ok(renewed) => {
                for (id, token) in self.apply_renewals(&renewed, rows, started) {
                    // Another replica may take the row now; this attempt's own outcome write will
                    // find the lease gone and record nothing. A send already made can't be recalled.
                    if self.first_to_find_lost(&id, token) {
                        self.report_lost(&id);
                    }
                }
            }
        }
    }

    async fn release_cancelled(&self, id: &str, token: LeaseToken, sending: bool) {
        if sending {
            self.report_skipped(id);
            return;
        }
        self.release_unsent(id, token).await;
    }

    async fn renew(
        &self,
        rows: &[(String, LeaseToken)],
    ) -> Result<HashMap<LeaseToken, Wall>, RepoError> {
        let request = RenewRequest {
            context_key: self.context_key.to_string(),
            replica: self.delivery_loop.config.replica.clone(),
            tokens: rows.iter().map(|(_, token)| *token).collect(),
            lease_seconds: self.delivery_loop.config.lease_seconds,
        };
        self.delivery_loop
            .repository
            .renew_deliveries(request)
            .await
    }

    fn apply_renewals(
        &self,
        renewed: &HashMap<LeaseToken, Wall>,
        rows: &[(String, LeaseToken)],
        started: f64,
    ) -> Vec<(String, LeaseToken)> {
        self.delivery_loop.apply_renewals(renewed, rows, started)
    }

    fn first_to_find_lost(&self, id: &str, token: LeaseToken) -> bool {
        self.delivery_loop.first_to_find_lost(id, token)
    }

    fn report_lost(&self, id: &str) {
        log_python_lease_lost(self.delivery_loop.config.words, self.context_key, id);
    }

    fn report_failed(&self, rows: usize, error: RepoError) {
        tracing::warn!(
            exception.message = %error,
            "monitor_evaluator.delivery_renew_failed{} rows={}",
            self.delivery_loop.config.words.field(self.context_key),
            rows
        );
    }

    fn report_skipped(&self, id: &str) {
        tracing::info!(
            "monitor_evaluator.delivery_release_skipped{} delivery={}: its send was asked for, so it \
             is not released before an answer; its lease runs out instead",
            self.delivery_loop.config.words.field(self.context_key),
            id
        );
    }

    async fn release_unsent(&self, id: &str, token: LeaseToken) {
        let released = self
            .delivery_loop
            .repository
            .release_delivery(self.context_key.to_string(), id.to_string(), token, false)
            .await;
        if let Err(error) = released {
            tracing::warn!(
                exception.message = %error,
                "monitor_evaluator.delivery_release_failed{} delivery={}: its lease runs out instead",
                self.delivery_loop.config.words.field(self.context_key),
                id
            );
        }
    }
}

#[cfg(test)]
impl DeliveryLoop {
    /// Handed-over rows not taken yet.
    pub(crate) fn queued(&self) -> usize {
        self.state().handed.len()
    }

    /// As if `context_key`'s backstop poll had just run: no poll of it is due for a backstop's time.
    pub(crate) fn mark_polled(&self, context_key: &str) {
        let at = self.clock.monotonic() + self.config.delivery_backstop_seconds;
        self.state()
            .next_poll_at
            .insert(context_key.to_string(), at);
    }

    /// How many contexts each per-context map holds: next polls, retry polls, backoffs.
    pub(crate) fn kept(&self) -> [usize; 3] {
        let state = self.state();
        [
            state.next_poll_at.len(),
            state.retry_polls.len(),
            state.backoffs.len(),
        ]
    }
}

/// The queue's first rows, all of the first row's context, at most `free` of them: one claim's
/// worth, in the order they came. `None` when the queue is empty.
fn first_of_one_context(
    handed: &mut VecDeque<HandedRow>,
    free: usize,
) -> Option<(String, Vec<String>)> {
    let first_key = handed.front()?.context_key.clone();
    let mut ids = Vec::new();
    while ids.len() < free
        && handed
            .front()
            .is_some_and(|row| row.context_key == first_key)
    {
        if let Some(row) = handed.pop_front() {
            ids.push(row.id);
        }
    }
    Some((first_key, ids))
}

/// How many of the rows being sent a poll claimed: the polls' places in use ([`POLL_PLACES`]).
fn polled_running(state: &DeliveryState) -> usize {
    state
        .running
        .values()
        .filter(|running| running.polled)
        .count()
}

/// The context's next poll: the backstop's, or an earlier retry's.
fn poll_at(state: &DeliveryState, context_key: &str) -> f64 {
    let backstop = state.next_poll_at.get(context_key).copied().unwrap_or(0.0);
    match state
        .retry_polls
        .get(context_key)
        .and_then(|retries| retries.first())
    {
        Some(retry) => backstop.min(*retry),
        None => backstop,
    }
}

/// What a lease renewal asked for at once came to.
enum Renewal {
    Renewed,
    /// The token no longer holds the row.
    Lost,
    Failed(String),
}

/// The warning always identifies the delivery. Include the context only when configured.
fn log_python_lease_lost(words: Words, context_key: &str, delivery_id: &str) {
    tracing::warn!(
        "monitor_evaluator.delivery_lease_lost{} delivery={}",
        words.field(&context_key),
        delivery_id
    );
}

/// The lease-lost line of a refusal or renewal only this process meets, with why.
fn log_lease_lost(words: Words, context_key: &str, row: &ClaimedDelivery, why: &str) {
    tracing::warn!(
        "monitor_evaluator.delivery_lease_lost{} delivery={}: {}; nothing recorded",
        words.field(&context_key),
        row.id,
        why
    );
}

fn log_retriable(words: Words, context_key: &str, row: &ClaimedDelivery, error: &str) {
    tracing::warn!(
        "monitor_evaluator.delivery_retriable{} delivery={} action={} attempts={}: {}",
        words.field(&context_key),
        row.id,
        row.action,
        row.attempts,
        truncate(error, 300)
    );
}

#[cfg(test)]
mod tests;
