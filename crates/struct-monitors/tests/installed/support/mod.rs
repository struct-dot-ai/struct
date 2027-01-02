//! What the installed root's integration tests share: a ten-line executor, a frozen host, a scripted
//! reader, row builders for one installation's in-memory store, and a check runner over them, its
//! host bound to the scope the host reports.

#![allow(dead_code)]

pub mod interleave;
pub mod texts;

use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use struct_monitors::caches::Caches;
use struct_monitors::check_runner::{CheckConfig, CheckOutcome, CheckRunner};
use struct_monitors::host::{Host, WriteSlot};
use struct_monitors::monitor_activities::CheckFailure;
use struct_monitors::monitor_evaluator_repository::ClaimedCheck;
use struct_monitors::named_sets::NamedSetTimeline;
use struct_monitors::reader::{EvaluationCost, ReadAnswer, ReadErrorClass, ReadFailure, Reader};
use struct_monitors::signals::Recorded;
use struct_monitors::store::MonitorStore;
use struct_monitors::Installed;
use struct_monitors_test_store::{Cell, MemoryStore, Row, Tables};
use struct_ql::json::Json;
use struct_ql::parse::{Agg, FilterNode, Value};
use struct_ql::value::{Row as ChRow, RowValue};
use struct_ql::{ConditionError, ReadRequest, Timestamp, Trees};

/// Run a future that never waits (the in-memory store and the test host are always ready).
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..1_000_000 {
        if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return value;
        }
    }
    panic!("the future never finished");
}

pub fn t(text: &str) -> Timestamp {
    Timestamp::parse_iso(text).unwrap_or_else(|| panic!("not a time: {text}"))
}

pub fn plus(at: Timestamp, seconds: i64) -> Timestamp {
    struct_monitors::monitor_evaluator_repository::add_micros(at, i128::from(seconds) * 1_000_000)
}

/// What happened, in order: a journaling host's write slots and sleeps, and a journaling store's
/// calls ([`interleave::Interleaved::with_journal`]).
pub type Journal = Arc<Mutex<Vec<String>>>;

/// A host whose clocks are frozen until moved, whose sleeps advance only the monotonic clock.
pub struct TestHost {
    pub now: Mutex<Timestamp>,
    pub monotonic: Mutex<f64>,
    pub ids: AtomicU64,
    pub slept: Mutex<Vec<f64>>,
    /// The named-set timelines this host answers `named_set` from, at its clock's UTC date.
    pub timelines: Mutex<Vec<NamedSetTimeline>>,
    /// The pinned date used for named sets, instead of
    /// the clock's.
    pub named_set_day: Mutex<Option<struct_monitors::named_sets::Day>>,
    /// Where the host notes `write_slot begins`, `write_slot ends` and `sleep <seconds>`; none: its
    /// write slots bound nothing and note nothing.
    pub journal: Mutex<Option<Journal>>,
    /// How long each write slot, in turn, waits for a place before it begins (the monotonic clock
    /// moves on by it); none left: no wait.
    pub slot_waits: Mutex<Vec<f64>>,
    /// `Host::page_wait_until`: None skips waiting for a page.
    pub page_wait_until: Mutex<Option<f64>>,
    /// `Host::page_wait_cut`: whether the process ends every wait for a page at once.
    pub page_wait_cut: Mutex<bool>,
    /// `Host::read_scope`: the scope the host reports, which a world's checks are bound to.
    pub read_scope: Mutex<Option<struct_ql::scope::ReadScope>>,
}

/// A journaling host's write slot: notes its end when the check drops it.
struct SlotEnds(Journal);

impl Drop for SlotEnds {
    fn drop(&mut self) {
        self.0.lock().unwrap().push("write_slot ends".into());
    }
}

impl TestHost {
    pub fn new(now: Timestamp) -> TestHost {
        TestHost {
            now: Mutex::new(now),
            monotonic: Mutex::new(1000.0),
            ids: AtomicU64::new(1),
            slept: Mutex::new(Vec::new()),
            timelines: Mutex::new(Vec::new()),
            named_set_day: Mutex::new(None),
            journal: Mutex::new(None),
            slot_waits: Mutex::new(Vec::new()),
            page_wait_until: Mutex::new(None),
            page_wait_cut: Mutex::new(false),
            read_scope: Mutex::new(None),
        }
    }

    pub fn set(&self, now: Timestamp) {
        *self.now.lock().unwrap() = now;
    }

    /// Note the host's write slots and sleeps in `journal`.
    pub fn journal_into(&self, journal: &Journal) {
        *self.journal.lock().unwrap() = Some(Arc::clone(journal));
    }
}

impl Host for TestHost {
    fn now(&self) -> Timestamp {
        *self.now.lock().unwrap()
    }

    fn named_set(&self, name: &str, _owner_str: &str) -> Option<Vec<String>> {
        let day = self
            .named_set_day
            .lock()
            .unwrap()
            .unwrap_or_else(|| struct_monitors::named_sets::utc_date(self.wall_now()));
        let timelines = self.timelines.lock().unwrap();
        let timeline = timelines.iter().find(|t| t.name == name)?;
        timeline.members_on(day).ok().map(<[String]>::to_vec)
    }

    fn monotonic(&self) -> f64 {
        *self.monotonic.lock().unwrap()
    }

    fn sleep(&self, seconds: f64) -> impl Future<Output = ()> + Send {
        *self.monotonic.lock().unwrap() += seconds;
        self.slept.lock().unwrap().push(seconds);
        if let Some(journal) = self.journal.lock().unwrap().as_ref() {
            journal.lock().unwrap().push(format!("sleep {seconds}"));
        }
        std::future::ready(())
    }

    fn write_slot(&self) -> impl Future<Output = WriteSlot> + Send {
        let wait = {
            let mut waits = self.slot_waits.lock().unwrap();
            if waits.is_empty() {
                0.0
            } else {
                waits.remove(0)
            }
        };
        *self.monotonic.lock().unwrap() += wait;
        let slot = match self.journal.lock().unwrap().as_ref() {
            Some(journal) => {
                journal.lock().unwrap().push("write_slot begins".into());
                WriteSlot::holding(SlotEnds(Arc::clone(journal)))
            }
            None => WriteSlot::unbounded(),
        };
        std::future::ready(slot)
    }

    fn random(&self) -> f64 {
        0.5
    }

    fn new_uuid(&self) -> String {
        let n = self.ids.fetch_add(1, Ordering::SeqCst);
        format!("00000000-0000-4000-8000-{n:012}")
    }

    fn page_wait_until(&self) -> Option<f64> {
        *self.page_wait_until.lock().unwrap()
    }

    fn read_scope(&self, _owner_str: &str) -> Option<struct_ql::scope::ReadScope> {
        self.read_scope.lock().unwrap().clone()
    }

    fn page_wait_cut(
        &self,
        _owner_str: &str,
        _pending: &struct_monitors::store::PagePending,
    ) -> bool {
        *self.page_wait_cut.lock().unwrap()
    }
}

/// One scripted answer to a condition read.
#[derive(Clone, Debug)]
pub enum Answer {
    /// Ungrouped: one row with this value (None: NULL).
    Value(Option<f64>),
    /// Grouped by one key: (group value, value) rows.
    Groups(Vec<(String, Option<f64>)>),
    /// A failure, with its class.
    Fail(String, ReadErrorClass),
    /// These rows as they are (the `IngestedAt` status, an each-new-row read).
    Rows(Vec<ChRow>),
}

/// Answers the rollup catalog with nothing and each condition read with the next scripted answer
/// (the last one repeats).
pub struct ScriptedReader {
    pub answers: Mutex<Vec<Answer>>,
    pub reads: Mutex<Vec<ReadRequest>>,
    /// Optional scripted answers for the 4 catalog reads (`overflow`, `refreshes`, `changes`,
    /// `cutovers`). When `None`, every catalog read returns empty rows.
    pub catalog_answers: Mutex<Option<Vec<ReadAnswer>>>,
    /// Where the reader notes `evaluation <monitor> begins`, each `read` and `evaluation ends` (with
    /// `raised: <text>` when it raised); none: it notes nothing and records no cost.
    pub journal: Mutex<Option<Journal>>,
}

impl ScriptedReader {
    pub fn new(answers: Vec<Answer>) -> ScriptedReader {
        ScriptedReader {
            answers: Mutex::new(answers),
            reads: Mutex::new(Vec::new()),
            catalog_answers: Mutex::new(None),
            journal: Mutex::new(None),
        }
    }

    /// Note the reader's evaluation scopes and reads in `journal`.
    pub fn journal_into(&self, journal: &Journal) {
        *self.journal.lock().unwrap() = Some(Arc::clone(journal));
    }

    pub fn push(&self, answer: Answer) {
        self.answers.lock().unwrap().push(answer);
    }

    pub fn condition_reads(&self) -> usize {
        self.reads
            .lock()
            .unwrap()
            .iter()
            .filter(|r| !catalog_read(&r.sql))
            .count()
    }
}

/// One of the rollup catalog's reads, in whichever database the scope names.
pub fn catalog_read(sql: &str) -> bool {
    sql.starts_with("SELECT RollupFamily, Dimension")
        || sql.starts_with("SELECT view, covered_until")
        || sql.starts_with("SELECT RawTable, Since")
}

fn f(v: Option<f64>) -> RowValue {
    v.map_or(RowValue::Null, RowValue::Float)
}

impl Reader for ScriptedReader {
    fn evaluation_cost(&self, monitor_id: &str) -> EvaluationCost {
        let Some(journal) = self.journal.lock().unwrap().clone() else {
            return EvaluationCost::none();
        };
        journal
            .lock()
            .unwrap()
            .push(format!("evaluation {monitor_id} begins"));
        EvaluationCost::ending(move |raised| {
            journal.lock().unwrap().push(match raised {
                Some(error) => format!("evaluation ends, raised: {error}"),
                None => "evaluation ends".into(),
            });
        })
    }

    fn read(&self, request: &ReadRequest, _budget: f64) -> impl Future<Output = ReadAnswer> + Send {
        self.reads.lock().unwrap().push(request.clone());
        if let Some(journal) = self.journal.lock().unwrap().as_ref() {
            journal.lock().unwrap().push("read".into());
        }
        let answer = if catalog_read(&request.sql) {
            let mut cat = self.catalog_answers.lock().unwrap();
            if let Some(list) = cat.as_mut() {
                if !list.is_empty() {
                    list.remove(0)
                } else {
                    ReadAnswer::Rows(Vec::new())
                }
            } else {
                ReadAnswer::Rows(Vec::new())
            }
        } else {
            let mut answers = self.answers.lock().unwrap();
            let next = if answers.len() > 1 {
                answers.remove(0)
            } else {
                answers[0].clone()
            };
            match next {
                Answer::Value(v) => {
                    ReadAnswer::Rows(vec![ChRow::new(vec![("value".into(), f(v))])])
                }
                Answer::Groups(groups) => ReadAnswer::Rows(
                    groups
                        .into_iter()
                        .map(|(g, v)| {
                            ChRow::new(vec![
                                ("g0".into(), RowValue::Str(g)),
                                ("value".into(), f(v)),
                            ])
                        })
                        .collect(),
                ),
                Answer::Fail(message, class) => ReadAnswer::Failed(ReadFailure {
                    sent: true,
                    message,
                    type_name: "DatabaseError".into(),
                    class,
                }),
                Answer::Rows(rows) => ReadAnswer::Rows(rows),
            }
        };
        std::future::ready(answer)
    }
}

/// The trees the test documents need: `count()`, `avg(duration)` and `service.name = 'svc'`.
pub fn trees() -> Trees {
    let mut trees = Trees::new();
    trees.insert_aggregation(
        "count()",
        Ok(Agg {
            func: "count".into(),
            arg: None,
            order_by: None,
        }),
    );
    trees.insert_aggregation(
        "avg(duration)",
        Ok(Agg {
            func: "avg".into(),
            arg: Some("duration".into()),
            order_by: None,
        }),
    );
    trees.insert_filter(
        "service.name = 'svc'",
        Ok::<FilterNode, ConditionError>(FilterNode::Cmp {
            key: "service.name".into(),
            op: "=".into(),
            value: Value::Str("svc".into()),
            negated: false,
        }),
    );
    trees
}

pub fn json(text: &str) -> Json {
    Json::parse(text).unwrap_or_else(|e| panic!("{e}: {text}"))
}

/// What a test monitor looks like.
#[derive(Clone, Debug)]
pub struct MonitorSpec {
    pub id: &'static str,
    pub aggregation: &'static str,
    pub op: &'static str,
    pub value: f64,
    pub group_by: Option<&'static str>,
    pub cadence_seconds: i64,
    pub for_seconds: i64,
    pub recovery_for_seconds: i64,
    pub no_data_behavior: &'static str,
    pub no_data_threshold_seconds: i64,
    pub group_expiry_seconds: i64,
    pub delivery_configs: &'static str,
}

impl Default for MonitorSpec {
    fn default() -> MonitorSpec {
        MonitorSpec {
            id: "m1",
            aggregation: "count()",
            op: ">",
            value: 10.0,
            group_by: None,
            cadence_seconds: 300,
            for_seconds: 0,
            recovery_for_seconds: 0,
            no_data_behavior: "ignore",
            no_data_threshold_seconds: 600,
            group_expiry_seconds: 86_400,
            delivery_configs: r#"[{"type":"slack","config":{"channel":"C1"},"repeat_interval_seconds":600}]"#,
        }
    }
}

pub const INSTALLATION: &str = "i1";
pub const PIPELINE: &str = "evaluator_rust";

pub fn monitor_row(spec: &MonitorSpec, next_eval_at: Timestamp) -> Row {
    let group_by = spec
        .group_by
        .map(|g| format!(r#","groupBy":["{g}"]"#))
        .unwrap_or_default();
    let condition = format!(
        r#"{{"condition":{{"version":"struct-condition/1","kind":"monitor","window":"5m","cadence":"5m","queries":[{{"name":"A","signal":"traces","filter":"service.name = 'svc'","aggregation":"{}"{group_by}}}],"detect":{{"kind":"threshold","on":"A","op":"{}","value":{}}}}},"preset":null}}"#,
        spec.aggregation, spec.op, spec.value
    );
    let keys = spec
        .group_by
        .map(|g| format!(r#"["{g}"]"#))
        .unwrap_or_else(|| "[]".into());
    let created = t("2026-10-01T00:00:00Z");
    vec![
        ("id".into(), Cell::Text(spec.id.into())),
        ("name".into(), Cell::Text(format!("monitor {}", spec.id))),
        ("severity".into(), Cell::Text("warning".into())),
        ("source_type".into(), Cell::Text("condition".into())),
        ("source_config".into(), Cell::Json(json(&condition))),
        ("evaluation_window_seconds".into(), Cell::Int(300)),
        ("cadence_seconds".into(), Cell::Int(spec.cadence_seconds)),
        (
            "threshold".into(),
            Cell::Json(json(r#"{"comparator":"gt","value":10}"#)),
        ),
        ("for_seconds".into(), Cell::Int(spec.for_seconds)),
        (
            "recovery_for_seconds".into(),
            Cell::Int(spec.recovery_for_seconds),
        ),
        ("enabled".into(), Cell::Bool(true)),
        ("silenced_until".into(), Cell::Null),
        ("current_state".into(), Cell::Text("inactive".into())),
        ("next_eval_at".into(), Cell::Time(next_eval_at)),
        ("last_evaluated_at".into(), Cell::Null),
        (
            "evaluation_revision".into(),
            Cell::Uuid("0bd86a2f-3bf4-59e4-af11-2e957b2c1317".into()),
        ),
        ("retry_eval_at".into(), Cell::Null),
        ("failed_checks_in_a_row".into(), Cell::Int(0)),
        ("last_check_error".into(), Cell::Null),
        ("unhealthy_since".into(), Cell::Null),
        ("counted_check_ids".into(), Cell::Null),
        ("lease_owner".into(), Cell::Null),
        ("lease_token".into(), Cell::Null),
        ("lease_until".into(), Cell::Null),
        ("attempts".into(), Cell::Int(0)),
        ("claimed_at".into(), Cell::Null),
        ("labels".into(), Cell::Json(json(r#"{"team":"core"}"#))),
        ("group_by_keys".into(), Cell::Json(json(&keys))),
        (
            "delivery_configs".into(),
            Cell::Json(json(spec.delivery_configs)),
        ),
        ("notification_group_ids".into(), Cell::Json(json("[]"))),
        (
            "no_data_behavior".into(),
            Cell::Text(spec.no_data_behavior.into()),
        ),
        (
            "no_data_threshold_seconds".into(),
            Cell::Int(spec.no_data_threshold_seconds),
        ),
        (
            "group_expiry_seconds".into(),
            Cell::Int(spec.group_expiry_seconds),
        ),
        ("group_last_seen".into(), Cell::Null),
        ("deleted_at".into(), Cell::Null),
        ("created_at".into(), Cell::Time(created)),
        ("updated_at".into(), Cell::Time(created)),
    ]
}

/// An installation with one monitor, its lifecycle active.
pub fn store_with(spec: &MonitorSpec, due: Timestamp, db_now: Timestamp) -> MemoryStore {
    let mut tables = Tables::default();
    tables.rows_mut("monitors").push(monitor_row(spec, due));
    MemoryStore::new(INSTALLATION, tables, db_now)
}

pub fn cells<'r>(row: &'r Row, column: &str) -> &'r Cell {
    struct_monitors_test_store::cell(row, column)
}

/// The world one test drives: a store, a reader, a host, signals.
pub struct World {
    pub store: MemoryStore,
    pub reader: ScriptedReader,
    pub host: TestHost,
    pub signals: Recorded,
    pub monitor_id: String,
    pub handed: Mutex<Vec<Vec<String>>>,
    pub lease_lost: Mutex<bool>,
    pub caches: Caches,
}

impl World {
    pub fn new(spec: MonitorSpec, due: &str, answers: Vec<Answer>) -> World {
        let due = t(due);
        let now = plus(due, 150);
        let host = TestHost::new(now);
        *host.read_scope.lock().unwrap() = Some(struct_ql::scope::ReadScope::single("struct"));
        World {
            store: store_with(&spec, due, now),
            reader: ScriptedReader::new(answers),
            host,
            signals: Recorded::default(),
            monitor_id: spec.id.into(),
            handed: Mutex::new(Vec::new()),
            caches: Caches::new(),
            lease_lost: Mutex::new(false),
        }
    }

    /// Lease the monitor as a claim would, at the database clock: its due point, a 60 s lease.
    pub fn claim(&self) -> ClaimedCheck {
        let now = self.store.db_now().unwrap();
        let token = self.host.new_uuid();
        let mut claimed = None;
        self.store.edit(|tables| {
            for row in tables.rows_mut("monitors").iter_mut() {
                if cells(row, "id").text() != Some(&self.monitor_id) {
                    continue;
                }
                let attempts = cells(row, "attempts").int().unwrap_or(0) + 1;
                struct_monitors_test_store::set(row, "lease_owner", Cell::Text("replica-a".into()));
                struct_monitors_test_store::set(row, "lease_token", Cell::Uuid(token.clone()));
                struct_monitors_test_store::set(row, "lease_until", Cell::Time(plus(now, 60)));
                struct_monitors_test_store::set(row, "attempts", Cell::Int(attempts));
                struct_monitors_test_store::set(row, "claimed_at", Cell::Time(now));
                claimed = Some(ClaimedCheck {
                    monitor_id: self.monitor_id.clone(),
                    due_at: cells(row, "next_eval_at").time().unwrap(),
                    retry_eval_at: cells(row, "retry_eval_at").time(),
                    lease_token: token.clone(),
                    lease_until: plus(now, 60),
                    attempts,
                    lease_expired: false,
                    cadence_seconds: cells(row, "cadence_seconds").int(),
                    last_evaluated_at: cells(row, "last_evaluated_at").time(),
                    poll_overdue: false,
                });
            }
        });
        claimed.unwrap()
    }

    /// The host bound to the scope it reports, as the installation's checks are.
    pub fn bound(&self) -> Installed<'_, TestHost> {
        let scope = self.host.read_scope.lock().unwrap().clone();
        Installed::new(&self.host, scope.expect("a world's host reports its scope"))
    }

    /// Claim and run one check at `clock` (the database clock and the evaluator's).
    pub fn check_at(&self, clock: Timestamp) -> Result<CheckOutcome, CheckFailure> {
        let hand_over = |_: &str, ids: &[String]| self.handed.lock().unwrap().push(ids.to_vec());
        self.check_on(&self.store, clock, &hand_over)
    }

    /// Claim and run one check at `clock` through `store` (this world's store, or a wrapper of it),
    /// handing the delivery rows it wrote to `hand_over`.
    pub fn check_on<S: MonitorStore>(
        &self,
        store: &S,
        clock: Timestamp,
        hand_over: &(dyn Fn(&str, &[String]) + Sync),
    ) -> Result<CheckOutcome, CheckFailure> {
        self.store.set_db_now(clock);
        self.host.set(clock);
        let claimed = self.claim();
        let bound = self.bound();
        let runner = CheckRunner {
            store,
            reader: &self.reader,
            host: &bound,
            signals: &self.signals,
            parser: Arc::new(trees()),
            caches: &self.caches,
            config: CheckConfig::default(),
        };
        let lost = *self.lease_lost.lock().unwrap();
        let alive = move || !lost;
        block_on(runner.run(INSTALLATION, &claimed, &alive, Some(150.0), None, hand_over))
    }

    /// Claim and check the monitor's due point 150 s after it.
    pub fn check(&self) -> CheckOutcome {
        let due = self
            .monitor()
            .map(|m| cells(&m, "next_eval_at").time().unwrap())
            .unwrap();
        self.check_at(plus(due, 150)).expect("the check failed")
    }

    pub fn monitor(&self) -> Option<Row> {
        self.store.dump().rows("monitors").first().cloned()
    }

    pub fn firings(&self) -> Vec<Row> {
        self.store.dump().rows("monitor_firings").to_vec()
    }

    pub fn deliveries(&self) -> Vec<Row> {
        self.store.dump().rows("monitor_delivery").to_vec()
    }

    pub fn state(&self) -> String {
        self.monitor()
            .map(|m| cells(&m, "current_state").text().unwrap().to_string())
            .unwrap()
    }

    /// A delivery loop that delivers every pending row to one Slack receiver, recording its ledger
    /// row (as dispatch does).
    pub fn deliver_all(&self) {
        let now = self.store.db_now().unwrap();
        self.store.edit(|tables| {
            let mut ledger = Vec::new();
            for row in tables.rows_mut("monitor_delivery").iter_mut() {
                if cells(row, "status").text() != Some("pending") {
                    continue;
                }
                struct_monitors_test_store::set(row, "status", Cell::Text("delivered".into()));
                let bucket = if cells(row, "action").text() == Some("DISPATCH_RESOLVED") {
                    "resolved"
                } else {
                    "firing"
                };
                ledger.push(vec![
                    (
                        "id".into(),
                        Cell::Text(format!("n-{}", cells(row, "id").text().unwrap())),
                    ),
                    ("monitor_id".into(), cells(row, "monitor_id").clone()),
                    ("firing_id".into(), cells(row, "firing_id").clone()),
                    ("receiver_type".into(), Cell::Text("slack".into())),
                    (
                        "receiver_key".into(),
                        Cell::Text(format!("slack:C1:{bucket}")),
                    ),
                    ("sent_at".into(), Cell::Time(now)),
                ]);
            }
            tables.rows_mut("monitor_notifications").extend(ledger);
        });
    }

    pub fn lines(&self, prefix: &str) -> Vec<String> {
        self.signals.lines_starting(prefix)
    }
}

pub fn assert_skipped(world: &World, reason: &str) {
    let events = world.signals.events.lock().unwrap();
    assert_eq!(events.len(), 1);
    let (name, attributes) = &events[0];
    assert_eq!(name, "monitor_evaluation_skipped");
    assert_eq!(attributes.len(), 4);
    for (key, value) in [
        ("evaluation_context", INSTALLATION),
        ("monitor_id", world.monitor_id.as_str()),
        ("reason", reason),
    ] {
        assert!(
            attributes.contains(&(key.into(), value.into())),
            "{events:?}"
        );
    }
    assert!(attributes
        .iter()
        .any(|(key, value)| key == "evaluation_id" && !value.is_empty()));
}
