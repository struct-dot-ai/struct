use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use futures::future::BoxFuture;

use crate::check::{CheckError, CheckOutcome, CheckRequest, CheckRunner};
use crate::clock::{add_seconds, Clock, Wall};
use crate::delivery::{Annotated, DeliveryNote, DeliverySender, SendError, SendOutcome};
use crate::event::Event;
use crate::heartbeats::HeartbeatStore;
use crate::housekeeping::{CleanupSteps, Orphan};
use crate::model::{
    ClaimRound, ClaimedDelivery, ClaimedJob, DeliveryIntent, DeliveryStatus, EvaluationHealth,
    LeaseToken, WriteBackResult,
};
use crate::repository::{
    ClaimRequest, DeliveryClaim, EvaluatorRepository, FinishCheck, HealthRequest, RenewRequest,
    RepoError, RepoResult,
};
use crate::watermark::{TelemetryWatermark, Watermark, WATERMARK_MARGIN_SECONDS};

pub const WORDS: struct_monitors::words::Words = struct_monitors::words::Words {
    field: " context=",
    prose: " for context ",
    aside: ", context ",
    whose: "context ",
    possessive: " context's",
    list: " contexts=",
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[derive(Default)]
pub struct FakeState {
    pub delivery_renewals: usize,
    pub events: Vec<String>,
    pub claimed_jobs: Vec<String>,
    pub claims: Vec<ClaimRequest>,
    pub rounds: HashMap<String, VecDeque<ClaimRound>>,
    pub claim_error: Option<String>,
    pub claim_hold: Option<Arc<Event>>,
    pub delivery_claim_hold: Option<Arc<Event>>,
    pub db_now: Option<Wall>,
    pub renewed: HashMap<LeaseToken, Wall>,
    pub renew_error: Option<RepoError>,
    pub renew_busy: HashSet<String>,
    pub renew_all: bool,
    pub renew_hold: Option<Arc<Event>>,
    pub renew_entered: Option<Arc<Event>>,
    pub renew_returned: Vec<String>,
    pub renewals: Vec<RenewRequest>,
    pub live: HashSet<LeaseToken>,
    pub live_reads: Vec<Vec<LeaseToken>>,
    pub live_error: Option<String>,
    pub live_hold: Option<Arc<Event>>,
    pub live_entered: Option<Arc<Event>>,
    pub released: Vec<(String, String, LeaseToken)>,
    pub finished_checks: Vec<FinishCheck>,
    pub write_back: Option<WriteBackResult>,
    pub delivery_rows: Vec<ClaimedDelivery>,
    pub delivery_contexts: HashMap<String, String>,
    pub leased: HashSet<String>,
    pub delivery_claims: Vec<Option<Vec<String>>>,
    pub delivery_claim_error: Option<String>,
    pub delivery_claim_extra: usize,
    pub finished_deliveries: Vec<(String, DeliveryStatus, Option<String>)>,
    pub retried: Vec<(String, f64, String)>,
    pub not_before: HashMap<String, f64>,
    pub released_deliveries: Vec<(String, bool)>,
    pub delivery_renewed: Option<HashSet<LeaseToken>>,
    pub delivery_renew_hold: Option<Arc<Event>>,
    pub deleted_deliveries: u64,
    pub enqueued: Vec<(String, Vec<DeliveryIntent>)>,
    pub job_due: bool,
    pub job_holder: Option<ClaimedJob>,
    pub job_finished: u32,
    pub job_released: u32,
    pub job_renewals: u32,
    pub health: HashMap<String, EvaluationHealth>,
    pub health_not_owned: HashSet<String>,
    pub health_requests: Vec<HealthRequest>,
    pub health_error: Option<String>,
}

#[derive(Default)]
pub struct FakeRepository {
    state: Mutex<FakeState>,
    clock: Option<Arc<dyn Clock>>,
}

impl FakeRepository {
    pub fn with_clock(clock: Arc<dyn Clock>) -> Self {
        Self {
            state: Mutex::new(FakeState::default()),
            clock: Some(clock),
        }
    }

    pub fn with<T>(&self, change: impl FnOnce(&mut FakeState) -> T) -> T {
        change(&mut lock(&self.state))
    }

    fn mono(&self) -> f64 {
        self.clock
            .as_ref()
            .map(|clock| clock.monotonic())
            .unwrap_or(0.0)
    }

    fn now(&self) -> Wall {
        self.clock
            .as_ref()
            .map(|clock| clock.now())
            .unwrap_or_default()
    }
}

impl EvaluatorRepository for FakeRepository {
    fn claim_round(&self, request: ClaimRequest) -> BoxFuture<'_, RepoResult<ClaimRound>> {
        let mut state = lock(&self.state);
        let context = request.context_key.clone();
        state.claims.push(request);
        let answer = match &state.claim_error {
            Some(error) => Err(RepoError::Failed(error.clone())),
            None => {
                let db_now = state.db_now.unwrap_or_else(|| self.now());
                Ok(state
                    .rounds
                    .get_mut(&context)
                    .and_then(VecDeque::pop_front)
                    .unwrap_or_else(|| ClaimRound::empty(db_now)))
            }
        };
        let hold = state.claim_hold.clone();
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.wait().await;
            }
            answer
        })
    }

    fn renew(&self, request: RenewRequest) -> BoxFuture<'_, RepoResult<HashMap<LeaseToken, Wall>>> {
        let until = add_seconds(self.now(), request.lease_seconds as f64);
        let mut state = lock(&self.state);
        let answer = if state.renew_busy.contains(&request.context_key) {
            Err(RepoError::ClaimLockBusy)
        } else {
            match &state.renew_error {
                Some(error) => Err(error.clone()),
                None if state.renew_all => {
                    Ok(request.tokens.iter().map(|token| (*token, until)).collect())
                }
                None => Ok(request
                    .tokens
                    .iter()
                    .filter_map(|token| state.renewed.get(token).map(|until| (*token, *until)))
                    .collect()),
            }
        };
        let context = request.context_key.clone();
        let (hold, entered) = (state.renew_hold.clone(), state.renew_entered.clone());
        state.renewals.push(request);
        drop(state);
        Box::pin(async move {
            if let Some(entered) = entered {
                entered.set();
            }
            if let Some(hold) = hold {
                hold.wait().await;
            }
            lock(&self.state).renew_returned.push(context);
            answer
        })
    }

    fn live_check_leases(
        &self,
        _key: String,
        _replica: String,
        tokens: Vec<LeaseToken>,
    ) -> BoxFuture<'_, RepoResult<HashSet<LeaseToken>>> {
        let mut state = lock(&self.state);
        let answer = match &state.live_error {
            Some(error) => Err(RepoError::Failed(error.clone())),
            None => Ok(tokens
                .iter()
                .filter(|token| state.live.contains(*token))
                .copied()
                .collect()),
        };
        state.live_reads.push(tokens);
        let (hold, entered) = (state.live_hold.clone(), state.live_entered.clone());
        drop(state);
        Box::pin(async move {
            if let Some(entered) = entered {
                entered.set();
            }
            if let Some(hold) = hold {
                hold.wait().await;
            }
            answer
        })
    }

    fn release(
        &self,
        key: String,
        monitor_id: String,
        token: LeaseToken,
    ) -> BoxFuture<'_, RepoResult<bool>> {
        let mut state = lock(&self.state);
        state.events.push(format!("release:{monitor_id}"));
        state.released.push((key, monitor_id, token));
        Box::pin(async { Ok(true) })
    }

    fn finish_check(&self, request: FinishCheck) -> BoxFuture<'_, RepoResult<WriteBackResult>> {
        let mut state = lock(&self.state);
        let answer = state.write_back.clone().unwrap_or_default();
        state.finished_checks.push(request);
        Box::pin(async move { Ok(answer) })
    }

    fn claim_deliveries(
        &self,
        request: DeliveryClaim,
    ) -> BoxFuture<'_, RepoResult<Vec<ClaimedDelivery>>> {
        let now = self.mono();
        let lease_until = self
            .clock
            .as_ref()
            .map(|clock| add_seconds(clock.now(), request.lease_seconds as f64));
        let mut state = lock(&self.state);
        state.delivery_claims.push(request.ids.clone());
        if let Some(error) = &state.delivery_claim_error {
            let error = error.clone();
            return Box::pin(async move { Err(RepoError::Failed(error)) });
        }
        let mut picked: Vec<ClaimedDelivery> = state
            .delivery_rows
            .iter()
            .filter(|row| !state.leased.contains(&row.id))
            .filter(|row| {
                state
                    .delivery_contexts
                    .get(&row.id)
                    .is_none_or(|context| *context == request.context_key)
            })
            .filter(|row| {
                request
                    .ids
                    .as_ref()
                    .map(|ids| ids.contains(&row.id))
                    .unwrap_or(true)
            })
            .filter(|row| state.not_before.get(&row.id).copied().unwrap_or(0.0) <= now)
            .take(request.free_deliveries + state.delivery_claim_extra)
            .cloned()
            .collect();
        for row in &mut picked {
            state.leased.insert(row.id.clone());
            row.lease_token = uuid::Uuid::new_v4();
            if let Some(lease_until) = lease_until {
                row.lease_until = lease_until;
            }
        }
        let hold = state.delivery_claim_hold.clone();
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.wait().await;
            }
            Ok(picked)
        })
    }

    fn renew_deliveries(
        &self,
        request: RenewRequest,
    ) -> BoxFuture<'_, RepoResult<HashMap<LeaseToken, Wall>>> {
        let until = add_seconds(self.now(), request.lease_seconds as f64);
        let mut state = lock(&self.state);
        state.delivery_renewals += 1;
        let renewed = request
            .tokens
            .iter()
            .filter(|token| {
                state
                    .delivery_renewed
                    .as_ref()
                    .map(|kept| kept.contains(token))
                    .unwrap_or(true)
            })
            .map(|token| (*token, until))
            .collect();
        let hold = state.delivery_renew_hold.clone();
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.wait().await;
            }
            Ok(renewed)
        })
    }

    fn finish_delivery(
        &self,
        _key: String,
        delivery_id: String,
        _token: LeaseToken,
        status: DeliveryStatus,
        error_kind: Option<String>,
    ) -> BoxFuture<'_, RepoResult<bool>> {
        let mut state = lock(&self.state);
        state.events.push(format!("finish:{delivery_id}"));
        state.delivery_rows.retain(|row| row.id != delivery_id);
        state.leased.remove(&delivery_id);
        state
            .finished_deliveries
            .push((delivery_id, status, error_kind));
        Box::pin(async { Ok(true) })
    }

    fn retry_delivery(
        &self,
        _key: String,
        delivery_id: String,
        _token: LeaseToken,
        retry_at_seconds: f64,
        error_kind: String,
    ) -> BoxFuture<'_, RepoResult<bool>> {
        let now = self.mono();
        let mut state = lock(&self.state);
        state.leased.remove(&delivery_id);
        if self.clock.is_some() {
            state
                .not_before
                .insert(delivery_id.clone(), now + retry_at_seconds);
        }
        state
            .retried
            .push((delivery_id, retry_at_seconds, error_kind));
        Box::pin(async { Ok(true) })
    }

    fn release_delivery(
        &self,
        _key: String,
        delivery_id: String,
        _token: LeaseToken,
        sent: bool,
    ) -> BoxFuture<'_, RepoResult<bool>> {
        let mut state = lock(&self.state);
        state.events.push(format!("release_delivery:{delivery_id}"));
        state.leased.remove(&delivery_id);
        state.released_deliveries.push((delivery_id, sent));
        Box::pin(async { Ok(true) })
    }

    fn delete_finished_deliveries(
        &self,
        _key: String,
        _older_than_seconds: i64,
    ) -> BoxFuture<'_, RepoResult<u64>> {
        let deleted = lock(&self.state).deleted_deliveries;
        Box::pin(async move { Ok(deleted) })
    }

    fn enqueue_resolutions(
        &self,
        key: String,
        intents: Vec<DeliveryIntent>,
    ) -> BoxFuture<'_, RepoResult<Vec<String>>> {
        let ids: Vec<String> = intents
            .iter()
            .map(|intent| format!("d_{}", intent.firing_id))
            .collect();
        lock(&self.state).enqueued.push((key, intents));
        Box::pin(async move { Ok(ids) })
    }

    fn claim_job(
        &self,
        name: String,
        _replica: String,
        lease_seconds: i64,
    ) -> BoxFuture<'_, RepoResult<Option<ClaimedJob>>> {
        let now = self.now();
        let mut state = lock(&self.state);
        state.claimed_jobs.push(name.clone());
        let job = if state.job_due && state.job_holder.is_none() {
            let job = ClaimedJob {
                name,
                lease_token: uuid::Uuid::new_v4(),
                lease_until: add_seconds(now, lease_seconds as f64),
            };
            state.job_holder = Some(job.clone());
            state.events.push("claim_job".to_string());
            Some(job)
        } else {
            None
        };
        Box::pin(async move { Ok(job) })
    }

    fn renew_job(
        &self,
        job: ClaimedJob,
        lease_seconds: i64,
    ) -> BoxFuture<'_, RepoResult<Option<Wall>>> {
        let now = self.now();
        let mut state = lock(&self.state);
        state.job_renewals += 1;
        let held = state
            .job_holder
            .as_ref()
            .map(|holder| holder.lease_token == job.lease_token)
            .unwrap_or(false);
        Box::pin(async move { Ok(held.then(|| add_seconds(now, lease_seconds as f64))) })
    }

    fn finish_job(
        &self,
        job: ClaimedJob,
        _next_run_in_seconds: i64,
    ) -> BoxFuture<'_, RepoResult<bool>> {
        let mut state = lock(&self.state);
        let held = state
            .job_holder
            .as_ref()
            .map(|holder| holder.lease_token == job.lease_token)
            .unwrap_or(false);
        if held {
            state.job_holder = None;
            state.job_due = false;
            state.job_finished += 1;
            state.events.push("finish_job".to_string());
        }
        Box::pin(async move { Ok(held) })
    }

    fn release_job(&self, job: ClaimedJob) -> BoxFuture<'_, RepoResult<()>> {
        let mut state = lock(&self.state);
        if state
            .job_holder
            .as_ref()
            .map(|holder| holder.lease_token == job.lease_token)
            .unwrap_or(false)
        {
            state.job_holder = None;
        }
        state.job_released += 1;
        state.events.push("release_job".to_string());
        Box::pin(async { Ok(()) })
    }

    fn evaluation_health(
        &self,
        request: HealthRequest,
    ) -> BoxFuture<'_, RepoResult<Option<EvaluationHealth>>> {
        let mut state = lock(&self.state);
        let answer = match &state.health_error {
            Some(error) => Err(RepoError::Failed(error.clone())),
            None if state.health_not_owned.contains(&request.context_key) => Ok(None),
            None => Ok(Some(
                state
                    .health
                    .get(&request.context_key)
                    .cloned()
                    .unwrap_or_default(),
            )),
        };
        state.health_requests.push(request);
        Box::pin(async move { answer })
    }
}

pub fn ready(schema: &str, clock: Arc<dyn Clock>) -> Arc<crate::installation::Refresh> {
    let refresh = crate::installation::Refresh::new(schema.to_string(), clock, WORDS);
    refresh.refresh();
    refresh.record_progress(true);
    refresh
}

pub struct FakeWatermark {
    clock: Arc<dyn Clock>,
    pub lag_seconds: f64,
    pub lag_read: bool,
}

impl FakeWatermark {
    pub fn new(clock: Arc<dyn Clock>, lag_seconds: f64) -> Self {
        Self {
            clock,
            lag_seconds,
            lag_read: false,
        }
    }

    pub fn reading(&self) -> TelemetryWatermark {
        TelemetryWatermark {
            at: add_seconds(
                self.clock.now(),
                -(self.lag_seconds + WATERMARK_MARGIN_SECONDS),
            ),
            lag_seconds: self.lag_seconds,
            lag_read: self.lag_read,
            measured_lag_seconds: self.lag_read.then_some(self.lag_seconds),
        }
    }
}

impl Watermark for FakeWatermark {
    fn current(&self) -> BoxFuture<'_, TelemetryWatermark> {
        let reading = self.reading();
        Box::pin(async move { reading })
    }
}

struct OnDrop<F: FnMut()> {
    armed: bool,
    on_drop: F,
}

impl<F: FnMut()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if self.armed {
            (self.on_drop)();
        }
    }
}

#[derive(Default)]
pub struct IdleRunner {
    pub release: Event,
    pub started: Mutex<Vec<String>>,
    pub cancelled: Mutex<Vec<String>>,
    pub events: Mutex<Option<Arc<FakeRepository>>>,
    pub requests: Mutex<Vec<CheckRequest>>,
    pub outcome: Mutex<Option<CheckOutcome>>,
}

impl IdleRunner {
    pub fn started(&self) -> Vec<String> {
        lock(&self.started).clone()
    }

    pub fn cancelled(&self) -> Vec<String> {
        lock(&self.cancelled).clone()
    }
}

impl CheckRunner for IdleRunner {
    fn run(&self, request: CheckRequest) -> BoxFuture<'_, Result<CheckOutcome, CheckError>> {
        let monitor_id = request.claimed.monitor_id.clone();
        lock(&self.started).push(monitor_id.clone());
        lock(&self.requests).push(request);
        Box::pin(async move {
            let mut guard = OnDrop {
                armed: true,
                on_drop: || {
                    lock(&self.cancelled).push(monitor_id.clone());
                    if let Some(repository) = lock(&self.events).as_ref() {
                        repository
                            .with(|state| state.events.push(format!("cancelled:{monitor_id}")));
                    }
                },
            };
            self.release.wait().await;
            guard.armed = false;
            Ok(lock(&self.outcome)
                .clone()
                .unwrap_or_else(|| CheckOutcome::new("completed")))
        })
    }
}

#[derive(Default)]
pub struct RecordingRunner {
    pub requests: Mutex<Vec<CheckRequest>>,
    pub outcome: Mutex<Option<CheckOutcome>>,
}

impl RecordingRunner {
    pub fn requests(&self) -> Vec<CheckRequest> {
        lock(&self.requests).clone()
    }
}

impl CheckRunner for RecordingRunner {
    fn run(&self, request: CheckRequest) -> BoxFuture<'_, Result<CheckOutcome, CheckError>> {
        lock(&self.requests).push(request);
        let outcome = lock(&self.outcome)
            .clone()
            .unwrap_or_else(|| CheckOutcome::new("completed"));
        Box::pin(async move { Ok(outcome) })
    }
}

#[derive(Default)]
pub struct FakeSender {
    pub answers: Mutex<VecDeque<Result<SendOutcome, SendError>>>,
    pub sent: Mutex<Vec<(String, ClaimedDelivery, Wall)>>,
    pub notes: Mutex<Vec<DeliveryNote>>,
    pub note_answers: Mutex<VecDeque<Result<Annotated, String>>>,
    pub events: Mutex<Option<Arc<FakeRepository>>>,
    pub hold: Mutex<Option<Arc<Event>>>,
}

impl FakeSender {
    pub fn answering(answers: Vec<Result<SendOutcome, SendError>>) -> Self {
        Self {
            answers: Mutex::new(answers.into()),
            ..Self::default()
        }
    }

    pub fn sent(&self) -> Vec<(String, ClaimedDelivery, Wall)> {
        lock(&self.sent).clone()
    }

    pub fn notes(&self) -> Vec<DeliveryNote> {
        lock(&self.notes).clone()
    }
}

impl DeliverySender for FakeSender {
    fn send(
        &self,
        key: String,
        row: ClaimedDelivery,
        lease_until: Wall,
    ) -> BoxFuture<'_, Result<SendOutcome, SendError>> {
        lock(&self.sent).push((key, row, lease_until));
        let answer = {
            let mut answers = lock(&self.answers);
            if answers.len() > 1 {
                answers.pop_front()
            } else {
                answers.front().cloned()
            }
        }
        .unwrap_or(Ok(SendOutcome::Delivered));
        let hold = lock(&self.hold).clone();
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.wait().await;
            }
            answer
        })
    }

    fn annotate(&self, note: DeliveryNote) -> BoxFuture<'_, Result<Annotated, String>> {
        if let Some(repository) = lock(&self.events).as_ref() {
            repository.with(|state| state.events.push(format!("mark:{}", note.row.id)));
        }
        lock(&self.notes).push(note);
        let answer = {
            let mut answers = lock(&self.note_answers);
            if answers.len() > 1 {
                answers.pop_front()
            } else {
                answers.front().cloned()
            }
        }
        .unwrap_or(Ok(Annotated::Written));
        Box::pin(async move { answer })
    }
}

#[derive(Default)]
pub struct FakeHeartbeats {
    pub recorded: Mutex<Vec<(String, bool)>>,
    pub draining: Mutex<Vec<String>>,
    pub others_healthy: Mutex<Option<usize>>,
    pub lease: Arc<Mutex<Option<String>>>,
}

impl HeartbeatStore for FakeHeartbeats {
    fn record(&self, replica: String, claims_ok: bool) -> BoxFuture<'_, ()> {
        lock(&self.recorded).push((replica, claims_ok));
        Box::pin(async {})
    }

    fn record_draining(&self, replica: String) -> BoxFuture<'_, ()> {
        lock(&self.draining).push(replica);
        Box::pin(async {})
    }

    fn others_healthy(&self, _replica: String) -> BoxFuture<'_, Option<usize>> {
        let others = *lock(&self.others_healthy);
        Box::pin(async move { others })
    }

    fn restart_lease_held(&self) -> BoxFuture<'_, Option<bool>> {
        let held = lock(&self.lease).is_some();
        Box::pin(async move { Some(held) })
    }

    fn take_restart_lease(&self, replica: String, _seconds: u64) -> BoxFuture<'_, Option<bool>> {
        let mut lease = lock(&self.lease);
        let taken = lease.is_none();
        if taken {
            *lease = Some(replica);
        }
        Box::pin(async move { Some(taken) })
    }
}

#[derive(Default)]
pub struct FakeCleanup {
    pub failing: Mutex<HashSet<String>>,
    pub orphans: Mutex<Vec<Orphan>>,
    pub calls: Mutex<Vec<String>>,
    pub hold: Mutex<Option<Arc<Event>>>,
}

impl FakeCleanup {
    fn step(&self, name: &str, key: &str) -> BoxFuture<'_, Result<i64, String>> {
        lock(&self.calls).push(format!("{name}:{key}"));
        let fails = lock(&self.failing).contains(name);
        let hold = lock(&self.hold).clone();
        let error = format!("{name} failed");
        Box::pin(async move {
            if let Some(hold) = hold {
                hold.wait().await;
            }
            if fails {
                Err(error)
            } else {
                Ok(1)
            }
        })
    }
}

impl CleanupSteps for FakeCleanup {
    fn close_stale_pending(
        &self,
        key: String,
        _now: Wall,
        _pipeline: String,
    ) -> BoxFuture<'_, Result<i64, String>> {
        self.step("close_stale_pending", &key)
    }

    fn delete_old_notifications(
        &self,
        key: String,
        _cutoff: Wall,
    ) -> BoxFuture<'_, Result<i64, String>> {
        self.step("delete_old_notifications", &key)
    }

    fn delete_old_firings(&self, key: String, _cutoff: Wall) -> BoxFuture<'_, Result<i64, String>> {
        self.step("delete_old_firings", &key)
    }

    fn find_orphaned_all_clears(
        &self,
        key: String,
        _after: Wall,
        _before: Wall,
        _limit: i64,
    ) -> BoxFuture<'_, Result<Vec<Orphan>, String>> {
        lock(&self.calls).push(format!("find_orphaned_all_clears:{key}"));
        let orphans = lock(&self.orphans).clone();
        Box::pin(async move { Ok(orphans) })
    }
}

pub mod logs {
    use std::sync::{Arc, Mutex};

    use tracing::field::{Field, Visit};
    use tracing::{Event, Level, Subscriber};
    use tracing_subscriber::layer::{Context, SubscriberExt};
    use tracing_subscriber::Layer;

    #[derive(Clone, Debug, PartialEq)]
    pub struct Line {
        pub level: Level,
        pub message: String,
        pub fields: Vec<(String, String)>,
    }

    #[derive(Clone, Default)]
    pub struct Capture {
        lines: Arc<Mutex<Vec<Line>>>,
    }

    struct Fields {
        message: String,
        fields: Vec<(String, String)>,
    }

    impl Visit for Fields {
        fn record_str(&mut self, field: &Field, value: &str) {
            if field.name() == "message" {
                self.message = value.to_string();
            } else {
                self.fields
                    .push((field.name().to_string(), value.to_string()));
            }
        }

        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if field.name() == "message" {
                self.message = format!("{value:?}");
            } else {
                self.fields
                    .push((field.name().to_string(), format!("{value:?}")));
            }
        }
    }

    impl<S: Subscriber> Layer<S> for Capture {
        fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
            let mut fields = Fields {
                message: String::new(),
                fields: Vec::new(),
            };
            event.record(&mut fields);
            if let Ok(mut lines) = self.lines.lock() {
                lines.push(Line {
                    level: *event.metadata().level(),
                    message: fields.message,
                    fields: fields.fields,
                });
            }
        }
    }

    impl Capture {
        /// This thread's log lines while the guard lives. tracing keeps for the whole process whether
        /// a line is wanted, and may ask only the first thread to reach it. So a test that logs a line
        /// another test looks for listens too; otherwise the other test could miss that line.
        pub fn install() -> (Self, tracing::subscriber::DefaultGuard) {
            let capture = Self::default();
            let subscriber = tracing_subscriber::registry().with(capture.clone());
            let guard = tracing::subscriber::set_default(subscriber);
            (capture, guard)
        }

        pub fn lines(&self) -> Vec<Line> {
            self.lines
                .lock()
                .map(|lines| lines.clone())
                .unwrap_or_default()
        }

        pub fn starting(&self, prefix: &str) -> Vec<String> {
            self.lines()
                .into_iter()
                .filter(|line| line.message.starts_with(prefix))
                .map(|line| line.message)
                .collect()
        }
    }
}
