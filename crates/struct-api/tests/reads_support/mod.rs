//! What the scenarios of the Observation routes that read telemetry share: a telemetry reader
//! that holds, fails and counts reads ([`Controlled`]), an Observation store that runs something
//! before chosen transactions or fails them ([`Hooked`]), Observations published in bulk, a server
//! over them, and the scenarios themselves, each run over whichever stores it is given. The
//! default suite runs them over memory (`observation_reads_scenarios.rs`); struct-store's ignored
//! suite includes this file and runs them over PostgreSQL and ClickHouse
//! (`observation_reads_stores.rs`).

#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use struct_api::auth::bootstrap::{ensure_admin_key, AdminKeySource};
use struct_api::auth::signing::SigningSecret;
use struct_api::conformance::{get, Answer, ADMIN_KEY};
use struct_api::observations::model::ObservationActor;
use struct_api::observations::publication::Publisher;
use struct_api::observations::request::create_draft;
use struct_api::observations::store::{read_time_left, StoreError, StoreResult};
use struct_api::observations::verify::HEALTH_EVENT_NAMES;
use struct_api::observations::{ObservationStore, ObservationTx, Observations, ObservationsConfig};
use struct_api::store::telemetry::{
    bound, Arrival, QueryReadError, Read, ReadError, Telemetry, TelemetryReader,
};
use struct_api::store::MemoryStore;
use struct_api::time::SystemClock;
use struct_api::{router, ApiConfig, App, AppParts, InstallationKeys, Limits};
use struct_ql::{ReadRequest, Row, RowValue, Timestamp};
use tokio::time::Instant;

/// What the verification answers when its budget runs out before a document starts.
pub const TIMED_OUT: &str =
    "Observation verification exceeded its time budget; narrow --since or pass --observation.";
const BUSY: &str = "Struct's telemetry reads are busy right now. Try again in 5 seconds.";

// ── The reader ──

type Matcher = Box<dyn Fn(&Read) -> bool + Send + Sync>;

/// What a [`Controlled`] reader does with a read a rule matches.
#[derive(Clone)]
pub enum Action {
    /// Never answers: the read waits until its caller drops it.
    Hold,
    /// Sends this statement instead, with the read's settings and these besides: a read the
    /// database runs, and is seen running, until its caller drops it (or its time limit ends it).
    Swap {
        sql: String,
        settings: Vec<(String, String)>,
    },
    /// Waits, then answers as the reader under it does.
    Delay(Duration),
    /// Waits, then fails.
    DelayThenFail(Duration, QueryReadError),
    /// Says it started (`entered`), waits until `release` is notified, then answers.
    Gate {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    },
}

struct Rule {
    matches: Matcher,
    action: Action,
    /// How many more reads it takes; none for every one.
    left: Option<usize>,
}

/// A telemetry reader over another that holds, delays or fails the reads its rules match, and
/// counts every read: how many started, how many run at once, and the most that ever did.
pub struct Controlled {
    inner: Arc<dyn TelemetryReader>,
    rules: Mutex<Vec<Rule>>,
    active: AtomicUsize,
    most_active: AtomicUsize,
    started: AtomicUsize,
    asked: Mutex<Vec<Read>>,
}

/// Counts a read out when it ends, answered or dropped.
struct Running<'a>(&'a Controlled);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Controlled {
    pub fn new(inner: Arc<dyn TelemetryReader>) -> Arc<Controlled> {
        Arc::new(Controlled {
            inner,
            rules: Mutex::new(Vec::new()),
            active: AtomicUsize::new(0),
            most_active: AtomicUsize::new(0),
            started: AtomicUsize::new(0),
            asked: Mutex::new(Vec::new()),
        })
    }

    /// Add a rule: the first rule that matches a read decides it.
    pub fn when(
        &self,
        matches: impl Fn(&Read) -> bool + Send + Sync + 'static,
        action: Action,
        times: Option<usize>,
    ) {
        self.rules.lock().unwrap().push(Rule {
            matches: Box::new(matches),
            action,
            left: times,
        });
    }

    /// Forget the rules and the counts, not the reads asked.
    pub fn reset(&self) {
        self.rules.lock().unwrap().clear();
        self.most_active.store(0, Ordering::SeqCst);
    }

    pub fn active(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    pub fn most_active(&self) -> usize {
        self.most_active.load(Ordering::SeqCst)
    }

    pub fn started(&self) -> usize {
        self.started.load(Ordering::SeqCst)
    }

    /// Every read asked for, in order.
    pub fn asked(&self) -> Vec<Read> {
        self.asked.lock().unwrap().clone()
    }

    fn action(&self, read: &Read) -> Option<Action> {
        let mut rules = self.rules.lock().unwrap();
        let rule = rules
            .iter_mut()
            .find(|rule| rule.left != Some(0) && (rule.matches)(read))?;
        if let Some(left) = rule.left.as_mut() {
            *left -= 1;
        }
        Some(rule.action.clone())
    }

    async fn run<F>(&self, read: Read, answer: F) -> Result<Vec<Row>, QueryReadError>
    where
        F: Future<Output = Result<Vec<Row>, QueryReadError>>,
    {
        self.started.fetch_add(1, Ordering::SeqCst);
        let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_active.fetch_max(now, Ordering::SeqCst);
        let _running = Running(self);
        self.asked.lock().unwrap().push(read.clone());
        match self.action(&read) {
            None => answer.await,
            Some(Action::Hold) => std::future::pending().await,
            Some(Action::Swap { sql, settings }) => {
                let mut swapped = read.clone();
                swapped.sql = sql;
                swapped.parameters.clear();
                swapped.settings.extend(settings);
                self.inner.query_bound(&swapped).await
            }
            Some(Action::Delay(wait)) => {
                tokio::time::sleep(wait).await;
                answer.await
            }
            Some(Action::DelayThenFail(wait, failure)) => {
                tokio::time::sleep(wait).await;
                Err(failure)
            }
            Some(Action::Gate { entered, release }) => {
                entered.notify_one();
                release.notified().await;
                answer.await
            }
        }
    }
}

#[async_trait]
impl TelemetryReader for Controlled {
    async fn service_arrivals(
        &self,
        since: DateTime<Utc>,
        until: DateTime<Utc>,
        limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        self.inner.service_arrivals(since, until, limit).await
    }

    async fn query(&self, request: &ReadRequest) -> Result<Vec<Row>, QueryReadError> {
        self.run(bound(request), self.inner.query(request)).await
    }

    async fn query_bound(&self, read: &Read) -> Result<Vec<Row>, QueryReadError> {
        self.run(read.clone(), self.inner.query_bound(read)).await
    }

    fn scope(&self) -> &struct_ql::scope::ReadScope {
        self.inner.scope()
    }
}

/// A read with a parameter that is `text`: a capture read of the Observation `text`, or a metric
/// read of the metric `text`.
pub fn naming(text: &str) -> impl Fn(&Read) -> bool + Send + Sync + 'static {
    let text = text.to_owned();
    move |read: &Read| read.parameters.iter().any(|(_, value)| *value == text)
}

/// The list's delivery read, for targets that include the Observation `id`.
pub fn delivery_naming(id: &str) -> impl Fn(&Read) -> bool + Send + Sync + 'static {
    let quoted = format!("'{id}')");
    move |read: &Read| is_delivery(read) && read.parameters.iter().any(|(_, v)| v.contains(&quoted))
}

pub fn is_delivery(read: &Read) -> bool {
    read.sql.contains("'capture' AS kind")
}

/// The `(service, environment, Observation)` targets a delivery read binds.
pub fn delivery_targets(read: &Read) -> Vec<(String, String, String)> {
    let Some((_, list)) = read.parameters.first() else {
        return Vec::new();
    };
    list.split("('")
        .skip(1)
        .filter_map(|item| {
            let item = item.split("')").next()?;
            let parts: Vec<&str> = item.split("', '").collect();
            (parts.len() == 3).then(|| {
                (
                    parts[0].to_owned(),
                    parts[1].to_owned(),
                    parts[2].to_owned(),
                )
            })
        })
        .collect()
}

/// The reason each refused target gave, and when.
type Refusals = BTreeMap<(String, String, String), (String, DateTime<Utc>)>;

/// A reader that answers from no database: every count is 0, every time unknown, every read of
/// rows empty but a scope's health records, one for each target it was told is refused, and the
/// list's delivery read with one log record for each target it was told delivers.
pub struct Scripted {
    delivering: Mutex<BTreeMap<(String, String, String), DateTime<Utc>>>,
    refused: Mutex<Refusals>,
}

impl Scripted {
    pub fn new() -> Arc<Scripted> {
        Arc::new(Scripted {
            delivering: Mutex::new(BTreeMap::new()),
            refused: Mutex::new(BTreeMap::new()),
        })
    }

    fn answer(&self, read: &Read) -> Vec<Row> {
        if is_delivery(read) {
            let delivering = self.delivering.lock().unwrap();
            return delivery_targets(read)
                .into_iter()
                .filter_map(|target| {
                    let at = delivering.get(&target)?;
                    Some(Row::new(vec![
                        ("kind".into(), RowValue::Str("capture".into())),
                        ("service_name".into(), RowValue::Str(target.0.clone())),
                        ("environment".into(), RowValue::Str(target.1.clone())),
                        ("observation_id".into(), RowValue::Str(target.2.clone())),
                        ("events".into(), RowValue::Int(1)),
                        ("spans".into(), RowValue::Int(0)),
                        (
                            "timestamp".into(),
                            RowValue::DateTime(
                                Timestamp::from_unix_micros(at.timestamp_micros()).unwrap(),
                            ),
                        ),
                        ("attributes".into(), RowValue::Map(Vec::new())),
                    ]))
                })
                .collect();
        }
        if read.sql.contains(" AS __k0") {
            let bound = |text: &str| read.parameters.iter().any(|(_, value)| value == text);
            return self
                .refused
                .lock()
                .unwrap()
                .iter()
                .filter(|((service, environment, _), _)| bound(service) && bound(environment))
                .map(|((_, _, id), (reason, at))| {
                    let field = |name: &str, value: &str| {
                        (
                            format!("struct.observations.{name}"),
                            RowValue::Str(value.into()),
                        )
                    };
                    let at = at.timestamp_micros();
                    Row::new(vec![
                        ("id".into(), RowValue::Str(id.clone())),
                        (
                            "f0".into(),
                            RowValue::DateTime(Timestamp::from_unix_micros(at).unwrap()),
                        ),
                        ("f1".into(), RowValue::Str(HEALTH_EVENT_NAMES[0].into())),
                        (
                            "f2".into(),
                            RowValue::Map(vec![
                                field("stream_id", "s1"),
                                field("condition_key", &format!("bind:{id}")),
                                field("observation_id", id),
                                field("reason", reason),
                                field("process_sequence", "1"),
                            ]),
                        ),
                        ("__k0".into(), RowValue::Int(i128::from(at) * 1000)),
                    ])
                })
                .collect();
        }
        if read.sql.starts_with("SELECT count() AS value") {
            return vec![Row::new(vec![("value".into(), RowValue::Int(0))])];
        }
        if read.sql.starts_with("SELECT if(count() = 0, NULL") {
            return vec![Row::new(vec![("value".into(), RowValue::Null)])];
        }
        Vec::new()
    }
}

#[async_trait]
impl TelemetryReader for Scripted {
    async fn service_arrivals(
        &self,
        _since: DateTime<Utc>,
        _until: DateTime<Utc>,
        _limit: usize,
    ) -> Result<Vec<Arrival>, ReadError> {
        Ok(Vec::new())
    }

    async fn query_bound(&self, read: &Read) -> Result<Vec<Row>, QueryReadError> {
        Ok(self.answer(read))
    }

    fn scope(&self) -> &struct_ql::scope::ReadScope {
        static SCOPE: std::sync::LazyLock<struct_ql::scope::ReadScope> =
            std::sync::LazyLock::new(|| struct_ql::scope::ReadScope::single("scripted"));
        &SCOPE
    }
}

// ── The store ──

type Run = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

/// What a [`Hooked`] store does before a chosen transaction.
#[derive(Clone)]
pub enum Hook {
    /// Never begins it: the caller waits until it drops the wait.
    Hold,
    /// Runs this first, then begins it.
    Run(Run),
    /// Fails it as PostgreSQL ends a statement waiting on a lock: at the deadline its reads were
    /// given (`reads_due_by`), with [`StoreError::TimedOut`]; never, for reads given none.
    TimeOut,
}

/// An Observation store over another that, once armed, does something before the transactions
/// it was armed for, counted from 1 at the arming.
pub struct Hooked {
    inner: Arc<dyn ObservationStore>,
    begun: AtomicUsize,
    armed: Mutex<Option<(BTreeSet<usize>, Hook)>>,
    fired: AtomicUsize,
}

impl Hooked {
    pub fn new(inner: Arc<dyn ObservationStore>) -> Arc<Hooked> {
        Arc::new(Hooked {
            inner,
            begun: AtomicUsize::new(0),
            armed: Mutex::new(None),
            fired: AtomicUsize::new(0),
        })
    }

    pub fn inner(&self) -> Arc<dyn ObservationStore> {
        self.inner.clone()
    }

    /// From now, before the transactions numbered `at` (the next one is 1), do `hook`.
    pub fn arm(&self, at: impl IntoIterator<Item = usize>, hook: Hook) {
        self.begun.store(0, Ordering::SeqCst);
        self.fired.store(0, Ordering::SeqCst);
        *self.armed.lock().unwrap() = Some((at.into_iter().collect(), hook));
    }

    /// Count from 1 again, doing nothing.
    pub fn disarm(&self) {
        self.begun.store(0, Ordering::SeqCst);
        *self.armed.lock().unwrap() = None;
    }

    /// Transactions begun since the last arming.
    pub fn begun(&self) -> usize {
        self.begun.load(Ordering::SeqCst)
    }

    /// How many times the hook ran since the last arming.
    pub fn fired(&self) -> usize {
        self.fired.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ObservationStore for Hooked {
    async fn begin(&self) -> StoreResult<Box<dyn ObservationTx>> {
        let number = self.begun.fetch_add(1, Ordering::SeqCst) + 1;
        let hook = self
            .armed
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(at, _)| at.contains(&number))
            .map(|(_, hook)| hook.clone());
        if let Some(hook) = hook {
            self.fired.fetch_add(1, Ordering::SeqCst);
            match hook {
                Hook::Hold => std::future::pending::<()>().await,
                Hook::Run(run) => run().await,
                Hook::TimeOut => {
                    match read_time_left() {
                        Some(left) => tokio::time::sleep(left).await,
                        None => std::future::pending::<()>().await,
                    }
                    return Err(StoreError::TimedOut);
                }
            }
        }
        self.inner.begin().await
    }
}

// ── Publishing ──

fn admin() -> Publisher {
    Publisher {
        actor: ObservationActor::key("admin"),
        key_id: "admin".into(),
        api_key: false,
        restriction: None,
    }
}

/// An Observation of `acme.jobs.run_<n>` counting each return in `metrics` metrics, named
/// `<id>.m1` and on.
pub fn counting(id: &str, metrics: usize) -> Value {
    let symbol = format!("run_{}", id.replace(['.', '-'], "_"));
    let emitted: Vec<Value> = (1..=metrics)
        .map(|n| json!({"type": "counter", "name": format!("{id}.m{n}"), "unit": "{job}", "value": 1}))
        .collect();
    json!({
        "id": id, "description": format!("Counts {id}"),
        "versions": [{"definition": {
            "target": {"module": "acme.jobs", "symbol": symbol}, "at": {"event": "return"},
            "emit": {"metrics": emitted}}}]
    })
}

/// Publish `observations` (SIL Observations) into the baseline of `service`/`environment`, and
/// return the scope's ID.
pub async fn publish(
    with: &Observations,
    service: &str,
    environment: &str,
    observations: Vec<Value>,
) -> String {
    let expected = match with
        .list_scopes(false)
        .await
        .unwrap()
        .scopes
        .into_iter()
        .find(|scope| scope.service_name == service && scope.environment == environment)
    {
        Some(scope) => scope.baseline_revision,
        None => 0,
    };
    let operations: Vec<Value> = observations
        .iter()
        .map(|o| json!({"kind": "addObservation", "observationId": o["id"]}))
        .collect();
    publish_draft(
        with,
        json!({
            "serviceName": service, "environment": environment,
            "target": {"kind": "baseline"}, "expectedTargetRevision": expected,
            "document": document(&observations), "operations": operations,
        }),
    )
    .await
}

/// `observations` as the SIL text a draft carries.
fn document(observations: &[Value]) -> String {
    json!({"version": "0.1.0", "runtime": "python", "observations": observations}).to_string()
}

/// Draft `request` and publish it, and return the scope's ID.
async fn publish_draft(with: &Observations, request: Value) -> String {
    let draft = with
        .create_draft(
            &ObservationActor::key("admin"),
            &create_draft(Some(&request)).unwrap(),
        )
        .await
        .unwrap();
    with.publish(&admin(), &draft.id).await.unwrap();
    draft.scope_id
}

/// `count` IDs `<prefix>.000` and on, in sorted order.
pub fn ids(prefix: &str, count: usize) -> Vec<String> {
    (0..count).map(|n| format!("{prefix}.{n:03}")).collect()
}

// ── The server ──

/// How a scenario's stores give an Observation delivery evidence, and see what still runs.
#[async_trait]
pub trait Seed: Send + Sync {
    /// Each target captured one log record at `at`.
    async fn deliver(&self, targets: &[(String, String, String)], at: DateTime<Utc>);

    /// The SDK said at `at` that it could not install `target`, for `reason`.
    async fn refuse(&self, target: (String, String, String), reason: &str, at: DateTime<Utc>);

    /// How many held reads the database still runs, a moment after their callers dropped them.
    async fn held_running(&self) -> usize {
        0
    }
}

#[async_trait]
impl Seed for Scripted {
    async fn deliver(&self, targets: &[(String, String, String)], at: DateTime<Utc>) {
        let mut delivering = self.delivering.lock().unwrap();
        for target in targets {
            delivering.insert(target.clone(), at);
        }
    }

    async fn refuse(&self, target: (String, String, String), reason: &str, at: DateTime<Utc>) {
        let mut refused = self.refused.lock().unwrap();
        refused.insert(target, (reason.to_owned(), at));
    }
}

/// A scenario's server and what it reads through.
pub struct Env {
    pub app: App,
    /// The limits of the router requests go through: the scenario's time limit.
    pub limits: Limits,
    pub reader: Arc<Controlled>,
    pub store: Arc<Hooked>,
    /// Publishes and builds beside the server, over the same store without its hook.
    pub side: Observations,
    pub seed: Arc<dyn Seed>,
    /// What a held read does: [`Action::Hold`], or a read the database is seen running.
    pub hold: Action,
    /// Whether waits for a budget run on a paused clock (nothing real to wait for).
    pub paused_waits: bool,
}

fn config() -> ObservationsConfig {
    ObservationsConfig {
        build_in_background: false,
        ..ObservationsConfig::default()
    }
}

impl Env {
    /// A server that lets a request run `request_timeout`, over `store` and `telemetry`.
    pub async fn new(
        store: Arc<dyn ObservationStore>,
        telemetry: Arc<dyn TelemetryReader>,
        seed: Arc<dyn Seed>,
        hold: Action,
        request_timeout: Duration,
    ) -> Env {
        let keys = Arc::new(MemoryStore::new());
        let clock = Arc::new(SystemClock);
        ensure_admin_key(
            keys.as_ref(),
            clock.as_ref(),
            AdminKeySource::Given(ADMIN_KEY.into()),
        )
        .await
        .unwrap();
        let hooked = Hooked::new(store.clone());
        let reader = Controlled::new(telemetry);
        let app = App::new(AppParts {
            store: keys,
            clock,
            signing_secret: SigningSecret::generate("k1").unwrap(),
            verify_only: Vec::new(),
            config: ApiConfig::default(),
        })
        .with_telemetry(Telemetry::new(reader.clone()))
        .with_observations(Observations::new(hooked.clone(), config()));
        let limits = Limits {
            request_timeout,
            ..Limits::default()
        };
        Env {
            app,
            limits,
            reader,
            store: hooked,
            side: Observations::new(store, config()),
            seed,
            hold,
            paused_waits: false,
        }
    }

    /// Stop the clock for a wait on a budget, when this server's waits are paused: it moves on
    /// by itself to the next timer whenever nothing else can run.
    pub fn pause(&self) {
        if self.paused_waits {
            tokio::time::pause();
        }
    }

    pub fn resume(&self) {
        if self.paused_waits {
            tokio::time::resume();
        }
    }

    /// Over memory: the Observations in memory, every read answered by [`Scripted`].
    pub async fn memory(request_timeout: Duration) -> Env {
        let scripted = Scripted::new();
        let mut env = Env::new(
            Arc::new(struct_api::observations::MemoryObservations::new(Arc::new(
                SystemClock,
            ))),
            scripted.clone(),
            scripted,
            Action::Hold,
            request_timeout,
        )
        .await;
        env.paused_waits = true;
        env
    }

    pub async fn get(&self, path: &str) -> Answer {
        let router = router(InstallationKeys::new(self.app.clone()), self.limits.clone());
        get(&router, path, &format!("Bearer {ADMIN_KEY}"))
            .await
            .unwrap()
    }

    /// Build every publication's configuration.
    pub async fn build(&self) {
        self.side.builder().drain().await;
    }
}

pub fn body(answer: &Answer) -> Value {
    answer.json().unwrap_or(Value::Null)
}

fn detail(answer: &Answer) -> Value {
    body(answer)["detail"].clone()
}

/// A typed error's code and message.
fn refusal(answer: &Answer) -> (String, String) {
    let detail = detail(answer);
    (
        detail["code"].as_str().unwrap_or_default().to_owned(),
        detail["message"].as_str().unwrap_or_default().to_owned(),
    )
}

fn verify_path(scope_id: &str, query: &str) -> String {
    format!("/api/observations/scopes/{scope_id}/verify{query}")
}

fn checked(answer: &Answer) -> Vec<String> {
    body(answer)["observations"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| item["observationId"].as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

// ── The scenarios ──

/// Six enabled Observations, checked four at a time: three capture reads held, the fourth
/// failing after them. The check answers 502 naming the fourth, never starts the fifth and sixth,
/// and stops the held reads; three requests in a row leave nothing running, and each starts the
/// same reads as the one before it.
pub async fn four_checks_at_a_time_and_the_first_failure_stops_the_rest(env: &Env) {
    let ids = ids("held", 6);
    let observations = ids.iter().map(|id| counting(id, 1)).collect();
    let scope = publish(&env.side, "verify-held", "production", observations).await;
    let mut started = Vec::new();
    for round in 0..3 {
        env.reader.reset();
        for id in &ids[..3] {
            env.reader.when(naming(id), env.hold.clone(), None);
        }
        env.reader.when(
            naming(&ids[3]),
            Action::DelayThenFail(
                Duration::from_millis(300),
                QueryReadError::other("OperationalError", "connection reset by peer"),
            ),
            None,
        );
        let before = env.reader.started();
        let asked_before = env.reader.asked().len();
        let answer = env.get(&verify_path(&scope, "")).await;
        println!(
            "round {round}: {} {} (most reads at once {}, running after {})",
            answer.status,
            body(&answer),
            env.reader.most_active(),
            env.reader.active()
        );
        assert_eq!(answer.status, 502);
        assert_eq!(
            refusal(&answer),
            (
                "telemetry_query_failed".into(),
                "Capture query failed for observation 'held.003': Telemetry query failed.".into()
            )
        );
        assert_eq!(env.reader.most_active(), 4, "four checks at a time");
        assert_eq!(env.reader.active(), 0, "the held reads were dropped");
        assert_eq!(
            env.seed.held_running().await,
            0,
            "and stopped where they ran"
        );
        let asked = env.reader.asked();
        for id in &ids[4..] {
            assert!(
                !asked[asked_before..].iter().any(|read| naming(id)(read)),
                "{id} was never checked"
            );
        }
        started.push(env.reader.started() - before);
    }
    // The first request also reads the rollup catalog (three reads), which is kept a minute.
    println!("reads started per request: {started:?}");
    assert_eq!(started[0], started[1] + 3);
    assert!(started[1..].windows(2).all(|pair| pair[0] == pair[1]));
}

/// A metric read refused for capacity while three capture reads are held: 503 busy, try again in
/// 5 seconds, and nothing left running.
pub async fn a_read_refused_for_capacity_answers_busy(env: &Env) {
    let ids = ids("busy", 6);
    let observations = ids.iter().map(|id| counting(id, 1)).collect();
    let scope = publish(&env.side, "verify-busy", "production", observations).await;
    env.reader.reset();
    for id in &ids[..3] {
        env.reader.when(naming(id), env.hold.clone(), None);
    }
    env.reader.when(
        naming(&format!("{}.m1", ids[3])),
        Action::DelayThenFail(
            Duration::from_millis(300),
            QueryReadError::server(Some(202), "Too many simultaneous queries. Maximum: 100."),
        ),
        None,
    );
    let answer = env.get(&verify_path(&scope, "")).await;
    println!(
        "{} retry-after {:?} {} (most reads at once {}, running after {})",
        answer.status,
        answer.headers.get("retry-after"),
        body(&answer),
        env.reader.most_active(),
        env.reader.active()
    );
    assert_eq!(answer.status, 503);
    assert_eq!(answer.headers.get("retry-after").unwrap(), "5");
    assert_eq!(
        refusal(&answer),
        ("telemetry_query_busy".into(), BUSY.into())
    );
    assert_eq!(env.reader.most_active(), 4);
    assert_eq!(env.reader.active(), 0);
    assert_eq!(env.seed.held_running().await, 0);
}

/// A capture read still running when the budget ends (the server's limit less a second) fails
/// its document: 502 naming the Observation, as the hosted check answers, before the route's own
/// 504 and the server's limit.
pub async fn a_read_running_at_the_budget_end_fails_its_document(env: &Env, budget: Duration) {
    let scope = publish(
        &env.side,
        "verify-slow",
        "production",
        vec![counting("slow.read", 1)],
    )
    .await;
    env.reader.reset();
    env.reader.when(naming("slow.read"), env.hold.clone(), None);
    env.pause();
    let started = Instant::now();
    let answer = env.get(&verify_path(&scope, "")).await;
    let took = started.elapsed();
    env.resume();
    println!("{} {} after {took:?}", answer.status, body(&answer));
    // As the hosted check answers it: the read stopped at the budget fails the document's run
    // (`QueryFailed`), which the check answers as a failed read.
    assert_eq!(answer.status, 502);
    assert_eq!(
        refusal(&answer),
        (
            "telemetry_query_failed".into(),
            "Capture query failed for observation 'slow.read': Telemetry query failed.".into()
        )
    );
    assert!(took >= budget, "{took:?}");
    assert!(took < budget + Duration::from_millis(250), "{took:?}");
    assert_eq!(env.reader.active(), 0);
    assert_eq!(env.seed.held_running().await, 0);
}

/// An Observation store read that never ends: the route answers 504 with its own text when the
/// budget and a moment more run out, before the server's limit (`request_timeout`) answers 503.
pub async fn a_store_read_past_the_budget_answers_504(env: &Env, request_timeout: Duration) {
    let scope = publish(
        &env.side,
        "verify-stuck",
        "production",
        vec![counting("stuck.store", 1)],
    )
    .await;
    env.store.arm([1], Hook::Hold);
    env.pause();
    let started = Instant::now();
    let answer = env.get(&verify_path(&scope, "")).await;
    let took = started.elapsed();
    env.resume();
    env.store.disarm();
    println!("{} {} after {took:?}", answer.status, body(&answer));
    assert_eq!(answer.status, 504);
    assert_eq!(detail(&answer), json!(TIMED_OUT));
    assert!(took < request_timeout, "{took:?}");
    assert!(took >= request_timeout - Duration::from_secs(1), "{took:?}");
}

/// Publish an Observation `<prefix>.<n>` into the scope's baseline beside the server: a new
/// revision, for the hook to make while the check reads.
fn republisher(env: &Env, service: &'static str, prefix: &'static str) -> Run {
    let side = Observations::new(env.store.inner(), config());
    let side = Arc::new(side);
    let made = Arc::new(AtomicUsize::new(0));
    Arc::new(move || {
        let side = side.clone();
        let made = made.clone();
        Box::pin(async move {
            let n = made.fetch_add(1, Ordering::SeqCst) + 1;
            publish(
                &side,
                service,
                "production",
                vec![counting(&format!("{prefix}.{n}"), 1)],
            )
            .await;
        })
    })
}

/// 501 Observations, two pages of the scope's list: the last one found on the second page; found
/// again when a publication comes between the pages (the stale page reread from the start, no false
/// 404); 503 when one comes between the pages of every attempt; and the whole scope checked 25 at
/// most, said truncated.
pub async fn the_last_of_501_observations_and_publications_between_pages(env: &Env) {
    let ids = ids("many", 501);
    let mut observations: Vec<_> = ids.iter().map(|id| counting(id, 1)).collect();
    observations.last_mut().unwrap()["description"] = json!("[awaiting-code]\r\nNext release");
    let scope = publish(&env.side, "verify-many", "production", observations).await;
    let last = ids.last().unwrap();
    let path = verify_path(&scope, &format!("?observation_id={last}"));

    env.store.arm([], Hook::Hold);
    let answer = env.get(&path).await;
    println!(
        "the last one: {} {:?} after {} store transactions",
        answer.status,
        checked(&answer),
        env.store.begun()
    );
    assert_eq!(answer.status, 200, "{}", body(&answer));
    assert_eq!(checked(&answer), vec![last.clone()]);
    assert_eq!(body(&answer)["truncated"], false);

    // Before the 4th transaction: the second page's, after the first page was read.
    env.store
        .arm([4], Hook::Run(republisher(env, "verify-many", "zz.added")));
    let answer = env.get(&path).await;
    println!(
        "a publication between the pages: {} {:?} at revision {} (the hook ran {} time)",
        answer.status,
        checked(&answer),
        body(&answer)["scope"]["headRevision"],
        env.store.fired()
    );
    assert_eq!(env.store.fired(), 1);
    assert_eq!(answer.status, 200, "{}", body(&answer));
    assert_eq!(checked(&answer), vec![last.clone()]);
    assert_eq!(body(&answer)["scope"]["headRevision"], 2);
    assert_eq!(
        body(&answer)["observations"][0]["activationExpectation"],
        "awaiting_code"
    );

    // Between the pages of each of the three attempts.
    env.store.arm(
        [4, 9, 14],
        Hook::Run(republisher(env, "verify-many", "zz.again")),
    );
    let answer = env.get(&path).await;
    env.store.disarm();
    println!(
        "a publication between the pages of every attempt: {} {} (the hook ran {} times)",
        answer.status,
        body(&answer),
        env.store.fired()
    );
    assert_eq!(env.store.fired(), 3);
    assert_eq!(answer.status, 503);
    assert_eq!(
        refusal(&answer),
        (
            "scope_changing".into(),
            format!(
                "Scope {scope} changed repeatedly while reading its published observations; retry."
            )
        )
    );

    let answer = env.get(&verify_path(&scope, "")).await;
    let items = checked(&answer);
    println!(
        "the whole scope: {} {} items, truncated {}, summary {}",
        answer.status,
        items.len(),
        body(&answer)["truncated"],
        body(&answer)["summary"]
    );
    assert_eq!(answer.status, 200);
    assert_eq!(items, ids[..25].to_vec());
    assert_eq!(body(&answer)["truncated"], true);
    assert_eq!(body(&answer)["summary"]["total"], 25);
}

/// The IDs of a check's items that await code. Every other item says `current_code`.
fn awaiting(page: &Value) -> Vec<String> {
    let items = page["observations"].as_array().unwrap();
    items
        .iter()
        .filter(|item| match item["activationExpectation"].as_str() {
            Some("awaiting_code") => true,
            Some("current_code") => false,
            other => panic!("{other:?} in {item}"),
        })
        .map(|item| item["observationId"].as_str().unwrap().to_owned())
        .collect()
}

/// Each item says which code its author expects, beside its live status. A baseline whose
/// description starts with the line `[awaiting-code]` awaits code while its configuration is built,
/// once the SDK refuses it (whose reason stays), when stopped and under a temporary overlay. A
/// description that only resembles that line, and an Observation only an overlay offers, do not.
/// Clearing the line changes the expectation alone.
pub async fn a_baseline_awaiting_code_says_so_beside_its_status(env: &Env) {
    let (service, environment) = ("verify-awaiting", "production");
    let described = |id: &str, metrics: usize, description: &str| {
        let mut observation = counting(id, metrics);
        observation["description"] = json!(description);
        observation
    };
    let draft = |target: Value, revision: i64, operations: Value| {
        json!({
            "serviceName": service, "environment": environment, "target": target,
            "expectedTargetRevision": revision, "operations": operations,
        })
    };
    let marked = "[awaiting-code]\nCounts the next release";
    let scope = publish(
        &env.side,
        service,
        environment,
        vec![
            described("crlf", 1, "[awaiting-code]\r\nCounts the next release"),
            described("near.alone", 1, "[awaiting-code]"),
            described("near.case", 1, "[Awaiting-Code]\nCounts"),
            described("near.cr", 1, "[awaiting-code]\rCounts"),
            described("near.indented", 1, " [awaiting-code]\nCounts"),
            described("near.second", 1, "Counts\n[awaiting-code]\n"),
            described("near.spaced", 1, "[awaiting-code] \nCounts"),
            described("overlaid", 1, marked),
            described("refused", 1, marked),
            described("stopped", 1, marked),
        ],
    )
    .await;
    let path = verify_path(&scope, "");
    let building = body(&env.get(&path).await);
    println!("while it is built: {building}");
    assert_eq!(
        awaiting(&building),
        ["crlf", "overlaid", "refused", "stopped"]
    );
    assert_eq!(building["summary"]["artifactPending"], 10);

    let mut overlay = draft(
        json!({"kind": "overlay", "id": "triage"}),
        0,
        json!([{"kind": "prependVersions", "observationId": "overlaid"},
               {"kind": "addObservation", "observationId": "overlay.only"}]),
    );
    overlay["completion"] = json!({"expiresAfterSeconds": 3600});
    overlay["dependencies"] = json!([{"observationId": "overlaid", "baselineRevision": 1}]);
    overlay["document"] = json!(document(&[
        described("overlaid", 2, "Counts for triage"),
        described("overlay.only", 1, marked),
    ]));
    publish_draft(&env.side, overlay).await;
    let baseline = json!({"kind": "baseline"});
    let stop = json!([{"kind": "stopObservation", "observationId": "stopped"}]);
    publish_draft(&env.side, draft(baseline.clone(), 1, stop)).await;
    env.build().await;
    env.seed
        .refuse(
            (service.into(), environment.into(), "refused".into()),
            "incompatible",
            Utc::now() - chrono::Duration::minutes(10),
        )
        .await;
    let live = body(&env.get(&path).await);
    println!("once it is built: {live}");
    assert_eq!(awaiting(&live), ["crlf", "overlaid", "refused", "stopped"]);
    assert_eq!(
        live["summary"],
        json!({"total": 11, "delivering": 0, "unhealthy": 1, "noDataYet": 9,
               "artifactPending": 0, "stopped": 1})
    );
    let only = verify_path(&scope, "?observation_id=refused");
    let before = body(&env.get(&only).await)["observations"][0].clone();
    assert_eq!(before["status"], "unhealthy");
    assert_eq!(before["healthIssues"][0]["reason"], "incompatible");

    let clear = json!([{"kind": "setDescription", "observationId": "refused",
                        "description": "Counts the next release"}]);
    publish_draft(&env.side, draft(baseline, 2, clear)).await;
    env.build().await;
    let after = body(&env.get(&only).await)["observations"][0].clone();
    println!("once its line is cleared: {after}");
    let mut expected = before;
    expected["activationExpectation"] = json!("current_code");
    assert_eq!(after, expected);
}

/// An Observation declaring seven metrics: the first six are read, the seventh never, and the
/// item says so.
pub async fn seven_declared_metrics_check_the_first_six(env: &Env) {
    let scope = publish(
        &env.side,
        "verify-metrics",
        "production",
        vec![counting("seven", 7)],
    )
    .await;
    env.reader.reset();
    let before = env.reader.asked().len();
    let answer = env.get(&verify_path(&scope, "")).await;
    assert_eq!(answer.status, 200, "{}", body(&answer));
    let item = &body(&answer)["observations"][0];
    let names: BTreeSet<String> = env.reader.asked()[before..]
        .iter()
        .flat_map(|read| read.parameters.iter().map(|(_, value)| value.clone()))
        .filter(|value| value.starts_with("seven.m"))
        .collect();
    println!(
        "metrics read: {names:?}; metricsTruncated {}",
        item["metricsTruncated"]
    );
    assert_eq!(item["metricsTruncated"], true);
    assert_eq!(
        names,
        (1..=6)
            .map(|n| format!("seven.m{n}"))
            .collect::<BTreeSet<_>>()
    );
}

/// Every page of a listing from its first, following each cursor: the Observation IDs of each.
async fn pages(env: &Env, first: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut path = first.to_owned();
    loop {
        let answer = env.get(&path).await;
        assert_eq!(answer.status, 200, "{}", body(&answer));
        let page = body(&answer);
        out.push(
            page["rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    assert_eq!(row["status"], "delivering");
                    row["observationId"].as_str().unwrap().to_owned()
                })
                .collect(),
        );
        assert!(out.len() < 10, "the cursors go on: {out:?}");
        match page["nextCursor"].as_str() {
            Some(cursor) => path = format!("{first}&cursor={cursor}"),
            None => return out,
        }
    }
}

/// 450 Observations, 70 delivering: ten in the catalog's first 200 entries, sixty after them. A
/// delivering-only listing of 50 reads the catalog 200 at a time: every match once, in order,
/// whether every read succeeds, the second batch's read fails, or it runs past the listing's
/// budget (the page ends with what was checked, and its cursor resumes from the unchecked batch).
pub async fn a_status_filter_pages_over_batches(env: &Env, slow: Duration) {
    let ids = ids("listed", 450);
    let observations = ids.iter().map(|id| counting(id, 1)).collect();
    publish(&env.side, "list-batches", "production", observations).await;
    env.build().await;
    let delivering: Vec<String> = ids[10..20].iter().chain(&ids[250..310]).cloned().collect();
    let targets: Vec<(String, String, String)> = delivering
        .iter()
        .map(|id| ("list-batches".into(), "production".into(), id.clone()))
        .collect();
    env.seed
        .deliver(&targets, Utc::now() - chrono::Duration::minutes(10))
        .await;
    let first = "/api/observations?service=list-batches&status=delivering&limit=50";

    env.reader.reset();
    let every = pages(env, first).await;
    println!(
        "every read succeeds: {:?}",
        every.iter().map(Vec::len).collect::<Vec<_>>()
    );
    assert_eq!(
        every,
        vec![delivering[..50].to_vec(), delivering[50..].to_vec()]
    );

    env.reader.reset();
    env.reader.when(
        delivery_naming(&ids[200]),
        Action::DelayThenFail(
            Duration::ZERO,
            QueryReadError::other("OperationalError", "connection reset by peer"),
        ),
        Some(1),
    );
    let failed = pages(env, first).await;
    println!(
        "the second batch's read fails once: {:?}",
        failed.iter().map(Vec::len).collect::<Vec<_>>()
    );
    assert_eq!(
        failed,
        vec![
            delivering[..10].to_vec(),
            delivering[10..60].to_vec(),
            delivering[60..].to_vec()
        ]
    );

    env.reader.reset();
    env.reader
        .when(delivery_naming(&ids[200]), Action::Delay(slow), Some(1));
    env.pause();
    let late = pages(env, first).await;
    env.resume();
    println!(
        "the second batch's read runs past the budget once: {:?}",
        late.iter().map(Vec::len).collect::<Vec<_>>()
    );
    assert_eq!(late, failed);
}
