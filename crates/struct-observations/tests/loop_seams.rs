//! The shared loop (`run::run`) over fakes of every seam, with a finite source whose context is
//! `()`: sinks that refuse (`Full`, `Failed`), answer `false`, hold an answer, or fail
//! `write_once` before succeeding. Every output must be written once, to the place it was built
//! for and with the same bytes; the batch is acknowledged only after all of them; and when the
//! source ends, the loop logs its totals, stops the source once and returns, its stop signal
//! still pending. With several batches in flight, a partition's batches are acknowledged in the
//! order they were taken, and the window bounds how many of a partition run at once.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use struct_observation_codec::format2::{
    health, AttributeValue, BatchEncoder, BatchHeader, Event, Liveness, Refusals, Scope, Trailer,
};
use struct_observation_codec::{Binding, Definition, EncodingDefinition, FieldValue, Value};
use struct_observations::clickhouse::{CatalogCache, ClickHouse, Settings};
use struct_observations::collector::REQUESTS_IN_FLIGHT;
use struct_observations::deadletter::DeadLetter;
use struct_observations::definitions::{built_in, LookupFailed};
use struct_observations::process::{Origin, Processed};
use struct_observations::run::{self, Counts, Deployment, TypedWriter, Verdict, Window};
use struct_observations::settings::DEFINITION_BYTES_IN_FLIGHT;
use struct_observations::sink::{DeadLetterSink, OtlpSink, Refused, Signal};
use struct_observations::source::{Batch, BatchSource};
use struct_observations::typed::Prefix;
use tokio::sync::oneshot;

const UNKNOWN: &str = r#"{"version":1,"kind":"event","definition_id":"def_unknown","output_id":"out_unknown","event_name":"unknown","severity":"INFO","fields":[{"name":"status","type":"int"}],"static":[]}"#;
const BASE: u64 = 1_800_000_000_000_000_000;

/// What happened, in order.
type Log = Arc<Mutex<Vec<Outcome>>>;

#[derive(Clone, Debug, PartialEq)]
enum Outcome {
    /// One attempt at an output: where it went, its bytes, how and whether it was acknowledged.
    Attempt {
        to: &'static str,
        bytes: Vec<u8>,
        how: &'static str,
        acknowledged: bool,
    },
    Acknowledged(u64),
    Paused(u64),
    Resumed(u64),
    Totals,
    Stopped,
}

/// How a sink answers its next submit.
enum Plan {
    Full,
    Failed,
    Answer(bool),
    Hold(oneshot::Receiver<bool>),
}

type Delivery = Pin<Box<dyn Future<Output = bool> + Send>>;

/// One output's attempts: how, and whether each was acknowledged.
type Attempts = Vec<(&'static str, bool)>;

struct Script {
    full: AtomicBool,
    plans: Mutex<VecDeque<Plan>>,
    write_failures: AtomicUsize,
    log: Log,
}

impl Script {
    fn new(plans: Vec<Plan>, write_failures: usize, log: &Log) -> Self {
        Self {
            full: AtomicBool::new(false),
            plans: Mutex::new(plans.into()),
            write_failures: AtomicUsize::new(write_failures),
            log: log.clone(),
        }
    }

    fn attempt(&self, to: &'static str, bytes: &[u8], how: &'static str, acknowledged: bool) {
        self.log.lock().unwrap().push(Outcome::Attempt {
            to,
            bytes: bytes.to_vec(),
            how,
            acknowledged,
        });
    }

    fn submit(&self, to: &'static str, bytes: &[u8]) -> Result<Delivery, Refused> {
        let plan = if self.full.load(Ordering::SeqCst) {
            Some(Plan::Full)
        } else {
            self.plans.lock().unwrap().pop_front()
        };
        match plan.unwrap_or(Plan::Answer(true)) {
            Plan::Full => {
                self.attempt(to, bytes, "refused full", false);
                Err(Refused::Full)
            }
            Plan::Failed => {
                self.attempt(to, bytes, "refused failed", false);
                Err(Refused::Failed)
            }
            Plan::Answer(acknowledged) => {
                self.attempt(to, bytes, "delivered", acknowledged);
                Ok(Box::pin(async move { acknowledged }))
            }
            Plan::Hold(answer) => {
                let (log, bytes) = (self.log.clone(), bytes.to_vec());
                Ok(Box::pin(async move {
                    let acknowledged = answer.await.unwrap_or(false);
                    log.lock().unwrap().push(Outcome::Attempt {
                        to,
                        bytes,
                        how: "delivered after a hold",
                        acknowledged,
                    });
                    acknowledged
                }))
            }
        }
    }

    fn write_once(&self, to: &'static str, bytes: &[u8]) -> Result<(), String> {
        let fail = self
            .write_failures
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok();
        self.attempt(to, bytes, "written", !fail);
        if fail {
            Err("refused once".to_string())
        } else {
            Ok(())
        }
    }
}

fn signal_name(signal: Signal) -> &'static str {
    match signal {
        Signal::Logs => "otlp logs",
        Signal::Metrics => "otlp metrics",
    }
}

struct FakeOtlp(Script);

impl OtlpSink<()> for FakeOtlp {
    type Delivery = Delivery;

    fn submit(&self, _: &(), signal: Signal, request: &[u8]) -> Result<Delivery, Refused> {
        self.0.submit(signal_name(signal), request)
    }

    async fn write_once(&self, _: &(), signal: Signal, request: &[u8]) -> Result<(), String> {
        self.0.write_once(signal_name(signal), request)
    }

    fn name(&self, signal: Signal) -> &'static str {
        signal_name(signal)
    }
}

struct FakeDeadLetters(Script);

/// A dead letter's identity in the log: everything it keeps.
fn letter_bytes(letter: &DeadLetter<'_>) -> Vec<u8> {
    format!("{letter:?}").into_bytes()
}

impl DeadLetterSink<()> for FakeDeadLetters {
    type Delivery = Delivery;

    fn submit(&self, _: &(), letter: &DeadLetter<'_>) -> Result<Delivery, Refused> {
        self.0.submit("dead letters", &letter_bytes(letter))
    }

    async fn write_once(&self, _: &(), letter: &DeadLetter<'_>) -> Result<(), String> {
        self.0.write_once("dead letters", &letter_bytes(letter))
    }

    fn name(&self) -> &'static str {
        "dead letters"
    }
}

struct FakeBatch {
    payload: Vec<u8>,
    partition: u64,
    offset: u64,
    skipped: bool,
}

impl Batch for FakeBatch {
    type Context = ();

    fn payload(&self) -> &[u8] {
        &self.payload
    }

    fn origin(&self) -> Origin {
        Origin {
            partition: self.partition,
            offset: self.offset,
            arrival_time_unix_ms: 1_800_000_000_000,
        }
    }

    fn context(&self) -> &() {
        &()
    }

    fn skipped(&self) -> bool {
        self.skipped
    }
}

/// Hands out its batches, then ends.
struct FiniteSource {
    queued: Mutex<VecDeque<FakeBatch>>,
    log: Log,
}

impl BatchSource for FiniteSource {
    type Context = ();
    type Batch<'a> = FakeBatch;

    async fn next(&self) -> Result<Option<FakeBatch>, String> {
        Ok(self.queued.lock().unwrap().pop_front())
    }

    fn acknowledge(&self, batch: &FakeBatch) {
        self.log
            .lock()
            .unwrap()
            .push(Outcome::Acknowledged(batch.offset));
    }

    fn stop(&self) {
        self.log.lock().unwrap().push(Outcome::Stopped);
    }
}

/// Hands out its batches in order, skipping a paused partition's until it is resumed, then ends.
struct PausingSource {
    queued: Mutex<VecDeque<FakeBatch>>,
    paused: Mutex<Vec<u64>>,
    log: Log,
}

impl BatchSource for PausingSource {
    type Context = ();
    type Batch<'a> = FakeBatch;

    async fn next(&self) -> Result<Option<FakeBatch>, String> {
        loop {
            {
                let mut queued = self.queued.lock().unwrap();
                if queued.is_empty() {
                    return Ok(None);
                }
                let paused = self.paused.lock().unwrap();
                if let Some(at) = queued.iter().position(|b| !paused.contains(&b.partition)) {
                    return Ok(queued.remove(at));
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn acknowledge(&self, batch: &FakeBatch) {
        self.log
            .lock()
            .unwrap()
            .push(Outcome::Acknowledged(batch.offset));
    }

    fn pause(&self, partition: u64) {
        self.paused.lock().unwrap().push(partition);
        self.log.lock().unwrap().push(Outcome::Paused(partition));
    }

    fn resume(&self, partition: u64) {
        self.paused.lock().unwrap().retain(|p| *p != partition);
        self.log.lock().unwrap().push(Outcome::Resumed(partition));
    }

    fn stop(&self) {
        self.log.lock().unwrap().push(Outcome::Stopped);
    }
}

/// One installation that has published nothing: only the codec's built-in definitions resolve.
struct NothingPublished;

impl Deployment for NothingPublished {
    type Context = ();

    async fn resolve(&self, context: &(), ids: &[[u8; 32]]) -> Result<Verdict, LookupFailed> {
        resolve_built_in(context, ids)
    }

    fn prefix(&self, _: &()) -> Prefix {
        Prefix::none()
    }
}

/// [`NothingPublished`], counting the batches it was asked about: each batch started.
#[derive(Default)]
struct CountingStarts(AtomicUsize);

impl Deployment for CountingStarts {
    type Context = ();

    async fn resolve(&self, context: &(), ids: &[[u8; 32]]) -> Result<Verdict, LookupFailed> {
        self.0.fetch_add(1, Ordering::SeqCst);
        resolve_built_in(context, ids)
    }

    fn prefix(&self, _: &()) -> Prefix {
        Prefix::none()
    }
}

/// [`CountingStarts`], where every batch also uses one large definition: the same copy, or one of
/// its own.
struct LargeDefinition {
    definition: Definition,
    shared: Option<Arc<Definition>>,
    starts: AtomicUsize,
}

impl Deployment for LargeDefinition {
    type Context = ();

    async fn resolve(&self, context: &(), ids: &[[u8; 32]]) -> Result<Verdict, LookupFailed> {
        self.starts.fetch_add(1, Ordering::SeqCst);
        let Verdict::Check(mut found) = resolve_built_in(context, ids)? else {
            unreachable!("built-in definitions are never refused");
        };
        let definition = match &self.shared {
            Some(shared) => shared.clone(),
            None => Arc::new(self.definition.clone()),
        };
        found.insert(definition.encoding_id(), definition);
        Ok(Verdict::Check(found))
    }

    fn prefix(&self, _: &()) -> Prefix {
        Prefix::none()
    }
}

fn resolve_built_in(_: &(), ids: &[[u8; 32]]) -> Result<Verdict, LookupFailed> {
    let found: HashMap<_, _> = ids
        .iter()
        .filter_map(|id| built_in(id).map(|definition| (*id, definition)))
        .collect();
    Ok(Verdict::Check(found))
}

/// Admits every dead letter, and logs each totals line.
struct LoggedCounts(Log);

impl Counts<()> for LoggedCounts {
    fn admit(&mut self, _: u64, _: &(), _: &'static str) -> bool {
        true
    }

    fn charge(&mut self, _: u64, _: &(), _: &'static str) {}

    fn add(&mut self, _: &(), _: &Processed<'_>) {}

    fn dropped(&mut self, _: &()) {}

    fn log_and_clear(&mut self) {
        self.0.lock().unwrap().push(Outcome::Totals);
    }
}

fn typed() -> TypedWriter {
    TypedWriter {
        // Never asked: these batches have no typed rows.
        clickhouse: ClickHouse::new(Settings {
            endpoint: "http://127.0.0.1:9".into(),
            username: "writer".into(),
            password: "secret".into(),
            database: "observations".into(),
            timeout: Duration::from_secs(1),
        })
        .unwrap(),
        catalogs: CatalogCache::default(),
    }
}

fn header() -> BatchHeader<'static> {
    BatchHeader {
        stream_id: [5; 16],
        sequence: 1,
        seed: [6; 16],
        base_time_ns: BASE,
        resource: &[(
            "service.name",
            AttributeValue::Scalar(Value::Str("acme-api")),
        )],
        resource_schema_url: "",
        scope: Scope {
            name: "struct.capture",
            ..Scope::default()
        },
    }
}

/// One health record (an OTLP logs request), three events under a definition nobody published
/// (three dead letters) and a tick age in the trailer (the header's OTLP metrics request).
fn batch() -> Vec<u8> {
    batch_with_sequence(3)
}

fn batch_with_sequence(sequence: i64) -> Vec<u8> {
    let unknown = EncodingDefinition::from_json(UNKNOWN.as_bytes()).unwrap();
    let mut encoder = BatchEncoder::new(&header()).unwrap();
    let condition = encoder
        .add_event_definition(health::condition(), &health::BINDING)
        .unwrap();
    let missing = encoder
        .add_event_definition(
            &unknown,
            &Binding {
                observation_id: "obs_unknown",
                overlay_id: None,
                publication_revision: 1,
                code_function_name: None,
                code_file_path: None,
                code_line_number: None,
            },
        )
        .unwrap();
    let text = |text: &'static str| FieldValue::Value(Value::Str(text));
    let failing = [
        text("obs_checkout"),
        text("bind:obs_checkout"),
        text("incompatible"),
        text("parameter_not_found"),
        FieldValue::Value(Value::Int(sequence)),
        FieldValue::Value(Value::Int(0)),
    ];
    encoder
        .add_event(&Event {
            slot: condition,
            time_unix_nano: BASE,
            trace: None,
            enclosing_span_id: None,
            fields: &failing,
        })
        .unwrap();
    for status in [1, 2, 3] {
        let fields = [FieldValue::Value(Value::Int(status))];
        encoder
            .add_event(&Event {
                slot: missing,
                time_unix_nano: BASE,
                trace: None,
                enclosing_span_id: None,
                fields: &fields,
            })
            .unwrap();
    }
    encoder
        .finish(&Trailer {
            liveness: Liveness {
                tick_age_ns: Some(500_000_000),
                swap_age_ns: None,
            },
            refusals: Refusals::default(),
        })
        .unwrap()
}

#[tokio::test]
async fn an_empty_source_ends_the_loop_with_its_totals_and_one_stop() {
    let log: Log = Arc::default();
    let source = FiniteSource {
        queued: Mutex::default(),
        log: log.clone(),
    };
    let otlp = FakeOtlp(Script::new(Vec::new(), 0, &log));
    let dead_letters = FakeDeadLetters(Script::new(Vec::new(), 0, &log));
    let mut counts = LoggedCounts(log.clone());
    tokio::time::timeout(
        Duration::from_secs(10),
        run::run(
            &source,
            &NothingPublished,
            &otlp,
            &dead_letters,
            &mut counts,
            &typed(),
            std::future::pending(),
        ),
    )
    .await
    .expect("the loop returns when its source ends, with its stop still pending");
    assert_eq!(*log.lock().unwrap(), [Outcome::Totals, Outcome::Stopped]);
}

#[tokio::test]
async fn the_last_batch_is_written_and_acknowledged_before_the_loop_ends() {
    let log: Log = Arc::default();
    let (release, held) = oneshot::channel();
    // OTLP: the logs request is refused for a full queue, then held; the metrics request is
    // answered `false`, and its first `write_once` fails.
    let otlp = FakeOtlp(Script::new(
        vec![Plan::Full, Plan::Hold(held), Plan::Answer(false)],
        1,
        &log,
    ));
    // Dead letters: the first fails outright, the second is delivered, the third is refused for
    // a full queue and then answered `false`; the first `write_once` fails.
    let dead_letters = FakeDeadLetters(Script::new(
        vec![
            Plan::Failed,
            Plan::Answer(true),
            Plan::Full,
            Plan::Answer(false),
        ],
        1,
        &log,
    ));
    let source = FiniteSource {
        queued: Mutex::new(VecDeque::from([FakeBatch {
            payload: batch(),
            partition: 0,
            offset: 0,
            skipped: false,
        }])),
        log: log.clone(),
    };
    let mut counts = LoggedCounts(log.clone());
    let typed = typed();
    let ended = AtomicUsize::new(0);
    let looping = async {
        run::run(
            &source,
            &NothingPublished,
            &otlp,
            &dead_letters,
            &mut counts,
            &typed,
            std::future::pending(),
        )
        .await;
        ended.fetch_add(1, Ordering::SeqCst);
    };
    let checks = async {
        // Everything is handed over, and only the held logs request is outstanding.
        for _ in 0..500 {
            if log.lock().unwrap().len() >= 6 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !log.lock().unwrap().contains(&Outcome::Acknowledged(0)),
            "acknowledged while an output is held"
        );
        assert_eq!(
            ended.load(Ordering::SeqCst),
            0,
            "ended with a batch unwritten"
        );
        release.send(true).unwrap();
    };
    tokio::time::timeout(
        Duration::from_secs(30),
        futures::future::join(looping, checks),
    )
    .await
    .expect("the loop ends once its last batch is written");
    assert_eq!(ended.load(Ordering::SeqCst), 1);

    let log = log.lock().unwrap().clone();
    let tail: Vec<&Outcome> = log.iter().rev().take(3).rev().collect();
    assert_eq!(
        tail,
        [
            &Outcome::Acknowledged(0),
            &Outcome::Totals,
            &Outcome::Stopped
        ],
        "acknowledged after every output, then the totals and one stop: {log:?}"
    );
    assert_eq!(
        log.iter()
            .filter(|outcome| **outcome == Outcome::Stopped)
            .count(),
        1
    );
    // Per output (its bytes): one destination, and exactly one acknowledged attempt.
    let mut outputs: Vec<(Vec<u8>, &'static str, Attempts)> = Vec::new();
    for outcome in &log {
        let Outcome::Attempt {
            to,
            bytes,
            how,
            acknowledged,
        } = outcome
        else {
            continue;
        };
        match outputs.iter_mut().find(|(seen, _, _)| seen == bytes) {
            Some((_, first_to, attempts)) => {
                assert_eq!(first_to, to, "an output was retried somewhere else");
                attempts.push((how, *acknowledged));
            }
            None => outputs.push((bytes.clone(), to, vec![(how, *acknowledged)])),
        }
    }
    let mut places: Vec<&str> = outputs.iter().map(|(_, to, _)| *to).collect();
    places.sort_unstable();
    assert_eq!(
        places,
        [
            "dead letters",
            "dead letters",
            "dead letters",
            "otlp logs",
            "otlp metrics"
        ]
    );
    for (_, to, attempts) in &outputs {
        let written = attempts.iter().filter(|(_, ok)| *ok).count();
        assert_eq!(written, 1, "{to}: {attempts:?}");
    }
    let retried = |to: &str, first: &str| {
        outputs.iter().any(|(_, place, attempts)| {
            *place == to && attempts.len() > 1 && attempts.first().map(|a| a.0) == Some(first)
        })
    };
    assert!(retried("otlp logs", "refused full"));
    assert!(retried("otlp metrics", "delivered"));
    assert!(retried("dead letters", "refused failed"));
    assert!(retried("dead letters", "refused full"));
    let failed_writes = outputs
        .iter()
        .flat_map(|(_, _, attempts)| attempts.iter())
        .filter(|(how, ok)| *how == "written" && !ok)
        .count();
    assert_eq!(failed_writes, 2);
}

/// Log lines written while a test runs, as text.
#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Lines {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn a_batch_waiting_on_one_held_dead_letter_alerts_once_writing_has_waited_five_minutes() {
    let lines = Lines::default();
    let writer = lines.clone();
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish(),
    );
    let stalled = || {
        let text = String::from_utf8_lossy(&lines.0.lock().unwrap()).into_owned();
        text.lines()
            .filter(|line| {
                line.contains("ERROR") && line.contains("stalled: writes not acknowledged")
            })
            .count()
    };
    let log: Log = Arc::default();
    let (release, held) = oneshot::channel();
    // One dead letter is held; the queue never fills, so only the wait for it can alert.
    let otlp = FakeOtlp(Script::new(Vec::new(), 0, &log));
    let dead_letters = FakeDeadLetters(Script::new(vec![Plan::Hold(held)], 0, &log));
    let source = FiniteSource {
        queued: Mutex::new(VecDeque::from([FakeBatch {
            payload: batch(),
            partition: 0,
            offset: 0,
            skipped: false,
        }])),
        log: log.clone(),
    };
    let mut counts = LoggedCounts(log.clone());
    let typed = typed();
    let looping = run::run(
        &source,
        &NothingPublished,
        &otlp,
        &dead_letters,
        &mut counts,
        &typed,
        std::future::pending(),
    );
    let checks = async {
        tokio::time::sleep(Duration::from_secs(299)).await;
        assert_eq!(stalled(), 0, "alerted before five minutes");
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(stalled(), 1, "no alert after five minutes");
        assert!(acknowledged(&log).is_empty());
        release.send(true).unwrap();
    };
    futures::future::join(looping, checks).await;
    assert_eq!(acknowledged(&log), [0]);
}

/// A batch whose logs request is held until 340 s and whose first dead letter is held until
/// 370 s: one stall clock covers both, so the alerts come at 300, 330 and 360 s and none at 340 s
/// when its dead letters start.
async fn one_stall_clock_covers_requests_and_dead_letters(unbounded: bool) {
    let lines = Lines::default();
    let writer = lines.clone();
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish(),
    );
    let stalled = || {
        let text = String::from_utf8_lossy(&lines.0.lock().unwrap()).into_owned();
        text.lines()
            .filter(|line| line.contains("ERROR") && line.contains("Observation consumer stalled"))
            .count()
    };
    let log: Log = Arc::default();
    let (release_logs, logs_held) = oneshot::channel();
    let (release_letter, letter_held) = oneshot::channel();
    let otlp = FakeOtlp(Script::new(vec![Plan::Hold(logs_held)], 0, &log));
    let dead_letters = FakeDeadLetters(Script::new(vec![Plan::Hold(letter_held)], 0, &log));
    let source = FiniteSource {
        queued: Mutex::new(VecDeque::from([FakeBatch {
            payload: batch(),
            partition: 0,
            offset: 0,
            skipped: false,
        }])),
        log: log.clone(),
    };
    let mut counts = LoggedCounts(log.clone());
    let typed = typed();
    let looping = async {
        if unbounded {
            run::run_window(
                &source,
                &NothingPublished,
                &otlp,
                &dead_letters,
                &mut counts,
                &typed,
                Window::UNBOUNDED,
                16 << 20,
                std::future::pending(),
            )
            .await;
        } else {
            run::run(
                &source,
                &NothingPublished,
                &otlp,
                &dead_letters,
                &mut counts,
                &typed,
                std::future::pending(),
            )
            .await;
        }
    };
    let letters = || letters_in(&log.lock().unwrap());
    let start = tokio::time::Instant::now();
    let sleep_until_second =
        |second: u64| tokio::time::sleep_until(start + Duration::from_secs(second));
    let checks = async {
        for (at, expected) in [(299, 0), (301, 1), (329, 1), (331, 2)] {
            sleep_until_second(at).await;
            assert_eq!(stalled(), expected, "alerts by {at} s");
        }
        sleep_until_second(340).await;
        assert_eq!(
            letters(),
            0,
            "no dead letter before the logs are acknowledged"
        );
        assert!(acknowledged(&log).is_empty());
        release_logs.send(true).unwrap();
        for (at, expected) in [(341, 2), (359, 2), (361, 3)] {
            sleep_until_second(at).await;
            assert_eq!(stalled(), expected, "alerts by {at} s");
        }
        assert!(
            acknowledged(&log).is_empty(),
            "not acknowledged before its dead letters"
        );
        sleep_until_second(370).await;
        release_letter.send(true).unwrap();
    };
    futures::future::join(looping, checks).await;
    assert_eq!(stalled(), 3);
    assert_eq!(letters_in(&log.lock().unwrap()), 3);
    assert_eq!(acknowledged(&log), [0]);
}

#[tokio::test(start_paused = true)]
async fn one_stall_clock_covers_requests_and_dead_letters_in_the_default_window() {
    one_stall_clock_covers_requests_and_dead_letters(false).await;
}

#[tokio::test(start_paused = true)]
async fn one_stall_clock_covers_requests_and_dead_letters_with_no_window() {
    one_stall_clock_covers_requests_and_dead_letters(true).await;
}

/// Admits the batch's first `initial` letters, then refuses every admission until `from`, on the
/// runtime's clock, recording when each was asked and the answer. The times keep their full
/// precision: an admission just after an alert would otherwise round down onto the alert's second.
struct AdmitFrom {
    initial: usize,
    from: tokio::time::Instant,
    start: tokio::time::Instant,
    asked: Arc<Mutex<Vec<(Duration, bool)>>>,
}

impl Counts<()> for AdmitFrom {
    fn admit(&mut self, _: u64, _: &(), _: &'static str) -> bool {
        let now = tokio::time::Instant::now();
        let mut asked = self.asked.lock().unwrap();
        let admitted = asked.len() < self.initial || now >= self.from;
        asked.push((now.duration_since(self.start), admitted));
        admitted
    }

    fn charge(&mut self, _: u64, _: &(), _: &'static str) {}

    fn add(&mut self, _: &(), _: &Processed<'_>) {}

    fn dropped(&mut self, _: &()) {}

    fn log_and_clear(&mut self) {}
}

/// A batch whose logs request is held until 310 s and whose first dead letter's delivery fails, so
/// the consumer writes it again itself, waiting for the per-minute allowance, which is refused
/// until 340 s. One stall clock covers the OTLP wait, the dead letters and the allowance wait:
/// alerts at 300 and 330 s and then every 30 s, none when the dead letters start, no write while
/// the allowance is refused, and the batch acknowledged once the letter is written.
async fn the_allowance_wait_alerts_on_the_batch_stall_clock(unbounded: bool) {
    let lines = Lines::default();
    let writer = lines.clone();
    let _logging = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish(),
    );
    let stalled = || {
        let text = String::from_utf8_lossy(&lines.0.lock().unwrap()).into_owned();
        text.lines()
            .filter(|line| line.contains("ERROR") && line.contains("Observation consumer stalled"))
            .count()
    };
    let log: Log = Arc::default();
    let (release_logs, logs_held) = oneshot::channel();
    let otlp = FakeOtlp(Script::new(vec![Plan::Hold(logs_held)], 0, &log));
    let dead_letters = FakeDeadLetters(Script::new(vec![Plan::Answer(false)], 0, &log));
    let source = FiniteSource {
        queued: Mutex::new(VecDeque::from([FakeBatch {
            payload: batch(),
            partition: 0,
            offset: 0,
            skipped: false,
        }])),
        log: log.clone(),
    };
    let start = tokio::time::Instant::now();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let mut counts = AdmitFrom {
        initial: 3,
        from: start + Duration::from_secs(340),
        start,
        asked: asked.clone(),
    };
    let typed = typed();
    let looping = async {
        if unbounded {
            run::run_window(
                &source,
                &NothingPublished,
                &otlp,
                &dead_letters,
                &mut counts,
                &typed,
                Window::UNBOUNDED,
                16 << 20,
                std::future::pending(),
            )
            .await;
        } else {
            run::run(
                &source,
                &NothingPublished,
                &otlp,
                &dead_letters,
                &mut counts,
                &typed,
                std::future::pending(),
            )
            .await;
        }
    };
    let written = || {
        log.lock()
            .unwrap()
            .iter()
            .filter(|outcome| {
                matches!(
                    outcome,
                    Outcome::Attempt {
                        to: "dead letters",
                        how: "written",
                        ..
                    }
                )
            })
            .count()
    };
    let sleep_until_second =
        |second: u64| tokio::time::sleep_until(start + Duration::from_secs(second));
    let checks = async {
        for (at, expected) in [(299, 0), (301, 1), (309, 1)] {
            sleep_until_second(at).await;
            assert_eq!(stalled(), expected, "alerts by {at} s");
        }
        sleep_until_second(310).await;
        release_logs.send(true).unwrap();
        for (at, expected) in [(311, 1), (329, 1), (331, 2), (339, 2)] {
            sleep_until_second(at).await;
            assert_eq!(stalled(), expected, "alerts by {at} s");
            assert_eq!(written(), 0, "no write while the allowance is refused");
            assert!(acknowledged(&log).is_empty());
        }
    };
    futures::future::join(looping, checks).await;
    let asked = asked.lock().unwrap().clone();
    let (admitted_at, _) = *asked
        .iter()
        .skip(3)
        .find(|(_, admitted)| *admitted)
        .expect("the refused letter is admitted again");
    assert!(asked
        .iter()
        .skip(3)
        .take_while(|(_, admitted)| !admitted)
        .all(|(at, _)| *at < Duration::from_secs(340)));
    assert!(
        admitted_at >= Duration::from_secs(340),
        "admitted at {admitted_at:?}: {asked:?}"
    );
    // One alert at 300 and 330 s, then one every 30 s while the allowance was refused.
    let later = (1..)
        .map(|n| Duration::from_secs(330 + 30 * n))
        .take_while(|at| *at < admitted_at)
        .count();
    assert_eq!(stalled(), 2 + later, "admissions asked {asked:?}");
    assert_eq!(
        written(),
        1,
        "the refused letter written once it was admitted"
    );
    assert_eq!(acknowledged(&log), [0]);
}

#[tokio::test(start_paused = true)]
async fn the_allowance_wait_alerts_on_the_batch_stall_clock_in_the_default_window() {
    the_allowance_wait_alerts_on_the_batch_stall_clock(false).await;
}

#[tokio::test(start_paused = true)]
async fn the_allowance_wait_alerts_on_the_batch_stall_clock_with_no_window() {
    the_allowance_wait_alerts_on_the_batch_stall_clock(true).await;
}

#[tokio::test]
async fn with_a_finite_bound_dead_letters_wait_until_every_otlp_request_is_acknowledged() {
    let log: Log = Arc::default();
    let (release, held) = oneshot::channel();
    // OTLP: the logs request is held; the metrics request is answered `false`, and its first
    // `write_once` fails too.
    let otlp = FakeOtlp(Script::new(
        vec![Plan::Hold(held), Plan::Answer(false)],
        1,
        &log,
    ));
    let dead_letters = FakeDeadLetters(Script::new(Vec::new(), 0, &log));
    let source = FiniteSource {
        queued: Mutex::new(VecDeque::from([FakeBatch {
            payload: batch(),
            partition: 0,
            offset: 0,
            skipped: false,
        }])),
        log: log.clone(),
    };
    let mut counts = LoggedCounts(log.clone());
    let typed = typed();
    let letters = |log: &Log| {
        log.lock()
            .unwrap()
            .iter()
            .filter(|outcome| {
                matches!(
                    outcome,
                    Outcome::Attempt {
                        to: "dead letters",
                        ..
                    }
                )
            })
            .count()
    };
    let looping = run::run_window(
        &source,
        &NothingPublished,
        &otlp,
        &dead_letters,
        &mut counts,
        &typed,
        Window::UNBOUNDED,
        16 << 20,
        std::future::pending(),
    );
    let checks = async {
        // The metrics request is answered `false`; the logs request stays held. Its retry, and
        // the dead letters, wait for the held request.
        until("the metrics request answered", || {
            log.lock().unwrap().iter().any(|outcome| {
                matches!(
                    outcome,
                    Outcome::Attempt {
                        to: "otlp metrics",
                        how: "delivered",
                        acknowledged: false,
                        ..
                    }
                )
            })
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            letters(&log),
            0,
            "a dead letter was submitted before every OTLP request was acknowledged"
        );
        assert!(acknowledged(&log).is_empty());
        release.send(true).unwrap();
    };
    tokio::time::timeout(
        Duration::from_secs(30),
        futures::future::join(looping, checks),
    )
    .await
    .expect("the loop ends once its batch is written");
    let log = log.lock().unwrap().clone();
    let last_otlp = log
        .iter()
        .rposition(
            |outcome| matches!(outcome, Outcome::Attempt { to, .. } if to.starts_with("otlp")),
        )
        .unwrap();
    let first_letter = log
        .iter()
        .position(|outcome| {
            matches!(
                outcome,
                Outcome::Attempt {
                    to: "dead letters",
                    ..
                }
            )
        })
        .unwrap();
    assert!(
        last_otlp < first_letter,
        "dead letters follow every OTLP attempt: {log:?}"
    );
    // The metrics request was written again, failing once, before any dead letter.
    let metrics: Vec<(&str, bool)> = log
        .iter()
        .filter_map(|outcome| match outcome {
            Outcome::Attempt {
                to: "otlp metrics",
                how,
                acknowledged,
                ..
            } => Some((*how, *acknowledged)),
            _ => None,
        })
        .collect();
    assert_eq!(
        metrics,
        [("delivered", false), ("written", false), ("written", true)]
    );
    assert_eq!(
        letters_in(&log),
        3,
        "each dead letter submitted once: {log:?}"
    );
    assert_eq!(acknowledged_in(&log), [0]);
}

fn letters_in(log: &[Outcome]) -> usize {
    log.iter()
        .filter(|outcome| {
            matches!(
                outcome,
                Outcome::Attempt {
                    to: "dead letters",
                    acknowledged: true,
                    ..
                }
            )
        })
        .count()
}

fn acknowledged_in(log: &[Outcome]) -> Vec<u64> {
    log.iter()
        .filter_map(|outcome| match outcome {
            Outcome::Acknowledged(offset) => Some(*offset),
            _ => None,
        })
        .collect()
}

fn acknowledged(log: &Log) -> Vec<u64> {
    log.lock()
        .unwrap()
        .iter()
        .filter_map(|outcome| match outcome {
            Outcome::Acknowledged(offset) => Some(*offset),
            _ => None,
        })
        .collect()
}

async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("never: {what}");
}

#[tokio::test]
async fn a_partitions_batches_are_acknowledged_in_order_and_partitions_run_together() {
    let log: Log = Arc::default();
    let (release, held) = oneshot::channel();
    // The first batch's logs request is held; every other output is acknowledged at once.
    let otlp = FakeOtlp(Script::new(vec![Plan::Hold(held)], 0, &log));
    let dead_letters = FakeDeadLetters(Script::new(Vec::new(), 0, &log));
    let fake = |partition, offset| FakeBatch {
        payload: batch(),
        partition,
        offset,
        skipped: false,
    };
    let source = FiniteSource {
        queued: Mutex::new(VecDeque::from([fake(0, 0), fake(0, 1), fake(1, 2)])),
        log: log.clone(),
    };
    let mut counts = LoggedCounts(log.clone());
    let typed = typed();
    let looping = run::run(
        &source,
        &NothingPublished,
        &otlp,
        &dead_letters,
        &mut counts,
        &typed,
        std::future::pending(),
    );
    let checks = async {
        // The other partition's batch is acknowledged while the first batch is held.
        until("partition 1 acknowledged", || acknowledged(&log) == [2]).await;
        // The second batch is written too, but waits for the first.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            acknowledged(&log),
            [2],
            "acknowledged past a batch in flight"
        );
        release.send(true).unwrap();
    };
    tokio::time::timeout(
        Duration::from_secs(30),
        futures::future::join(looping, checks),
    )
    .await
    .expect("the loop ends once every batch is acknowledged");
    assert_eq!(acknowledged(&log), [2, 0, 1]);
    assert_eq!(log.lock().unwrap().last(), Some(&Outcome::Stopped));
}

#[tokio::test]
async fn a_skipped_record_is_acknowledged_only_after_the_batches_before_it() {
    let log: Log = Arc::default();
    // Batch 0's logs request is held; every other output is acknowledged at once.
    let (release, held) = oneshot::channel();
    let otlp = FakeOtlp(Script::new(vec![Plan::Hold(held)], 0, &log));
    let dead_letters = FakeDeadLetters(Script::new(Vec::new(), 0, &log));
    let fake = |offset, skipped| FakeBatch {
        payload: batch(),
        partition: 0,
        offset,
        skipped,
    };
    let source = FiniteSource {
        queued: Mutex::new(VecDeque::from([
            fake(0, false),
            fake(1, true),
            fake(2, false),
        ])),
        log: log.clone(),
    };
    let starts = CountingStarts::default();
    let mut counts = LoggedCounts(log.clone());
    let typed = typed();
    let looping = run::run(
        &source,
        &starts,
        &otlp,
        &dead_letters,
        &mut counts,
        &typed,
        std::future::pending(),
    );
    let checks = async {
        until("both batches started", || {
            starts.0.load(Ordering::SeqCst) == 2
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        // Acknowledging the skipped record would commit past batch 0, still being written.
        assert_eq!(
            acknowledged(&log),
            Vec::<u64>::new(),
            "acknowledged past batch 0"
        );
        release.send(true).unwrap();
    };
    tokio::time::timeout(
        Duration::from_secs(30),
        futures::future::join(looping, checks),
    )
    .await
    .expect("the loop ends once every batch is acknowledged");
    assert_eq!(acknowledged(&log), [0, 1, 2]);
    assert_eq!(
        starts.0.load(Ordering::SeqCst),
        2,
        "nothing is resolved for the skipped record"
    );
}

#[tokio::test]
async fn a_full_partition_is_paused_while_the_others_are_read() {
    let log: Log = Arc::default();
    // Partition 0's first two batches have their logs requests held; every other output is
    // acknowledged at once.
    let (release_first, first) = oneshot::channel();
    let (release_second, second) = oneshot::channel();
    let otlp = FakeOtlp(Script::new(
        vec![Plan::Hold(first), Plan::Answer(true), Plan::Hold(second)],
        0,
        &log,
    ));
    let dead_letters = FakeDeadLetters(Script::new(Vec::new(), 0, &log));
    let fake = |partition, offset| FakeBatch {
        payload: batch(),
        partition,
        offset,
        skipped: false,
    };
    // As a queue hands out a backlog: a run of one partition, then the next.
    let source = PausingSource {
        queued: Mutex::new(VecDeque::from([
            fake(0, 0),
            fake(0, 1),
            fake(0, 2),
            fake(0, 3),
            fake(1, 4),
            fake(1, 5),
        ])),
        paused: Mutex::default(),
        log: log.clone(),
    };
    let mut counts = LoggedCounts(log.clone());
    let typed = typed();
    let looping = run::run_window(
        &source,
        &NothingPublished,
        &otlp,
        &dead_letters,
        &mut counts,
        &typed,
        run::Window {
            per_partition: 2,
            bytes_per_partition: 1 << 20,
        },
        usize::MAX,
        std::future::pending(),
    );
    let checks = async {
        // Partition 0 is full: its third batch is set aside and partition 1 is written meanwhile.
        until("partition 1 acknowledged", || acknowledged(&log) == [4, 5]).await;
        assert!(log.lock().unwrap().contains(&Outcome::Paused(0)));
        assert!(!log.lock().unwrap().contains(&Outcome::Resumed(0)));
        release_first.send(true).unwrap();
        release_second.send(true).unwrap();
    };
    tokio::time::timeout(
        Duration::from_secs(30),
        futures::future::join(looping, checks),
    )
    .await
    .expect("the loop ends once every batch is acknowledged");
    assert_eq!(acknowledged(&log), [4, 5, 0, 1, 2, 3]);
    let log = log.lock().unwrap();
    let at = |outcome: &Outcome| log.iter().position(|o| o == outcome).unwrap();
    assert!(at(&Outcome::Paused(0)) < at(&Outcome::Resumed(0)));
    assert_eq!(log.last(), Some(&Outcome::Stopped));
}

#[tokio::test]
async fn a_full_collector_bounds_built_requests_only_without_a_partition_window() {
    let batches = REQUESTS_IN_FLIGHT + 1;
    for (window, expected) in [
        (run::Window::UNBOUNDED, REQUESTS_IN_FLIGHT),
        (run::Window::default(), batches),
    ] {
        let log: Log = Arc::default();
        // Each batch has a distinct logs request followed by header metrics. Hold every
        // delivery once the queue opens to check that enqueue alone releases build capacity.
        let (releases, plans): (Vec<_>, Vec<_>) = (0..2 * batches)
            .map(|_| {
                let (release, held) = oneshot::channel();
                (release, Plan::Hold(held))
            })
            .unzip();
        let otlp = FakeOtlp(Script::new(plans, 0, &log));
        otlp.0.full.store(true, Ordering::SeqCst);
        let dead_letters = FakeDeadLetters(Script::new(Vec::new(), 0, &log));
        let source = FiniteSource {
            queued: Mutex::new(
                (0..batches)
                    .map(|i| FakeBatch {
                        payload: batch_with_sequence(i as i64 + 1),
                        // Independent Kafka partitions must still make progress together.
                        partition: if window == run::Window::UNBOUNDED {
                            0
                        } else {
                            i as u64
                        },
                        offset: i as u64,
                        skipped: false,
                    })
                    .collect(),
            ),
            log: log.clone(),
        };
        let starts = CountingStarts::default();
        let mut counts = LoggedCounts(log.clone());
        let typed = typed();
        let looping = run::run_window(
            &source,
            &starts,
            &otlp,
            &dead_letters,
            &mut counts,
            &typed,
            window,
            usize::MAX,
            std::future::pending(),
        );
        let checks = async {
            until("every batch started", || {
                starts.0.load(Ordering::SeqCst) == batches
            })
            .await;
            // A full queue can see the same request repeatedly.
            let attempted = log
                .lock()
                .unwrap()
                .iter()
                .filter_map(|outcome| match outcome {
                    Outcome::Attempt { bytes, .. } => Some(bytes),
                    _ => None,
                })
                .collect::<HashSet<_>>()
                .len();
            assert_eq!(attempted, expected, "{window:?}");
            otlp.0.full.store(false, Ordering::SeqCst);
            until("all requests enqueued", || {
                otlp.0.plans.lock().unwrap().is_empty()
            })
            .await;
            assert!(acknowledged(&log).is_empty());
            for release in releases {
                release.send(true).unwrap();
            }
        };
        tokio::time::timeout(
            Duration::from_secs(30),
            futures::future::join(looping, checks),
        )
        .await
        .expect("the loop drains when the collector recovers");
        assert_eq!(acknowledged(&log).len(), batches);
    }
}

#[tokio::test]
async fn the_window_bounds_a_partitions_batches_and_their_bytes() {
    for (window, at_once) in [
        (
            run::Window {
                per_partition: 2,
                bytes_per_partition: 1 << 20,
            },
            2,
        ),
        // Two batches' bytes would pass the bound: one at a time.
        (
            run::Window {
                per_partition: 16,
                bytes_per_partition: batch().len() * 2 - 1,
            },
            1,
        ),
    ] {
        let log: Log = Arc::default();
        // Each batch's logs request is held until its turn is released; its metrics request is
        // acknowledged.
        let mut releases = VecDeque::new();
        let mut plans = Vec::new();
        for _ in 0..4 {
            let (release, held) = oneshot::channel();
            releases.push_back(release);
            plans.extend([Plan::Hold(held), Plan::Answer(true)]);
        }
        let otlp = FakeOtlp(Script::new(plans, 0, &log));
        let dead_letters = FakeDeadLetters(Script::new(Vec::new(), 0, &log));
        let source = FiniteSource {
            queued: Mutex::new(
                (0..4)
                    .map(|offset| FakeBatch {
                        payload: batch(),
                        partition: 0,
                        offset,
                        skipped: false,
                    })
                    .collect(),
            ),
            log: log.clone(),
        };
        let starts = CountingStarts::default();
        let mut counts = LoggedCounts(log.clone());
        let typed = typed();
        let looping = run::run_window(
            &source,
            &starts,
            &otlp,
            &dead_letters,
            &mut counts,
            &typed,
            window,
            usize::MAX,
            std::future::pending(),
        );
        let checks = async {
            for done in 0..4 {
                let expected = (at_once + done).min(4);
                until("the window fills", || {
                    starts.0.load(Ordering::SeqCst) == expected
                })
                .await;
                tokio::time::sleep(Duration::from_millis(100)).await;
                assert_eq!(starts.0.load(Ordering::SeqCst), expected, "{window:?}");
                releases.pop_front().unwrap().send(true).unwrap();
                until("acknowledged", || acknowledged(&log).len() == done + 1).await;
            }
        };
        tokio::time::timeout(
            Duration::from_secs(30),
            futures::future::join(looping, checks),
        )
        .await
        .expect("the loop ends once every batch is acknowledged");
        assert_eq!(acknowledged(&log), [0, 1, 2, 3]);
    }
}

/// Hands out its batches in order, and signals a stop from inside its first acknowledgement, as a
/// Kafka commit that runs while the stop arrives would.
struct StopOnFirstAcknowledgement {
    inner: FiniteSource,
    stop: Mutex<Option<oneshot::Sender<()>>>,
}

impl BatchSource for StopOnFirstAcknowledgement {
    type Context = ();
    type Batch<'a> = FakeBatch;

    async fn next(&self) -> Result<Option<FakeBatch>, String> {
        self.inner.next().await
    }

    fn acknowledge(&self, batch: &FakeBatch) {
        self.inner.acknowledge(batch);
        if let Some(stop) = self.stop.lock().unwrap().take() {
            let _ = stop.send(());
        }
    }

    fn stop(&self) {
        self.inner.stop();
    }
}

#[tokio::test]
async fn a_stop_that_arrives_during_an_acknowledgement_starts_no_waiting_batch() {
    let log: Log = Arc::default();
    // Batch 0's logs request is held until batch 1 is taken and waits for room.
    let (release, held) = oneshot::channel();
    let otlp = FakeOtlp(Script::new(vec![Plan::Hold(held)], 0, &log));
    let dead_letters = FakeDeadLetters(Script::new(Vec::new(), 0, &log));
    let fake = |offset| FakeBatch {
        payload: batch(),
        partition: 0,
        offset,
        skipped: false,
    };
    let (stop, stopped) = oneshot::channel();
    let source = StopOnFirstAcknowledgement {
        inner: FiniteSource {
            queued: Mutex::new(VecDeque::from([fake(0), fake(1)])),
            log: log.clone(),
        },
        stop: Mutex::new(Some(stop)),
    };
    let starts = CountingStarts::default();
    let mut counts = LoggedCounts(log.clone());
    let typed = typed();
    // One batch per partition: batch 1 waits for batch 0's room.
    let looping = run::run_window(
        &source,
        &starts,
        &otlp,
        &dead_letters,
        &mut counts,
        &typed,
        run::Window {
            per_partition: 1,
            bytes_per_partition: 1 << 20,
        },
        usize::MAX,
        async {
            let _ = stopped.await;
        },
    );
    let checks = async {
        until("batch 1 taken", || {
            source.inner.queued.lock().unwrap().is_empty()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        release.send(true).unwrap();
    };
    tokio::time::timeout(
        Duration::from_secs(30),
        futures::future::join(looping, checks),
    )
    .await
    .expect("the loop stops");
    assert_eq!(
        starts.0.load(Ordering::SeqCst),
        1,
        "the waiting batch never reaches its lookup"
    );
    assert_eq!(acknowledged(&log), [0], "the waiting batch goes back");
}

#[tokio::test]
async fn batches_sharing_a_definition_start_past_what_a_copy_each_would_fill() {
    let statics: Vec<String> = (0..60)
        .map(|i| {
            let text = "x".repeat(1_000);
            format!(r#"{{"name":"text_{i}","type":"string","value":"{text}"}}"#)
        })
        .collect();
    let json = format!(
        r#"{{"version":1,"kind":"event","definition_id":"def_large","output_id":"out_large","event_name":"large","severity":"INFO","fields":[{{"name":"status","type":"int"}}],"static":[{}]}}"#,
        statics.join(",")
    );
    let definition = Definition::from_json(json.as_bytes()).unwrap();
    let copies = DEFINITION_BYTES_IN_FLIGHT / definition.canonical_bytes().len();
    let batches = copies + 100;
    for shared in [true, false] {
        let log: Log = Arc::default();
        // No batch finishes until the collector takes its request.
        let otlp = FakeOtlp(Script::new(Vec::new(), 0, &log));
        otlp.0.full.store(true, Ordering::SeqCst);
        let dead_letters = FakeDeadLetters(Script::new(Vec::new(), 0, &log));
        let source = FiniteSource {
            queued: Mutex::new(
                (0..batches)
                    .map(|i| FakeBatch {
                        payload: batch(),
                        partition: 0,
                        offset: i as u64,
                        skipped: false,
                    })
                    .collect(),
            ),
            log: log.clone(),
        };
        let deployment = LargeDefinition {
            definition: definition.clone(),
            shared: shared.then(|| Arc::new(definition.clone())),
            starts: AtomicUsize::new(0),
        };
        let mut counts = LoggedCounts(log.clone());
        let typed = typed();
        let looping = run::run_window(
            &source,
            &deployment,
            &otlp,
            &dead_letters,
            &mut counts,
            &typed,
            Window::UNBOUNDED,
            usize::MAX,
            std::future::pending(),
        );
        let checks = async {
            until("every batch taken", || {
                source.queued.lock().unwrap().is_empty()
            })
            .await;
            tokio::time::sleep(Duration::from_millis(200)).await;
            let started = deployment.starts.load(Ordering::SeqCst);
            if shared {
                assert_eq!(started, batches);
            } else {
                assert!(started <= copies, "{started} of {copies}");
            }
            assert!(acknowledged(&log).is_empty());
            otlp.0.full.store(false, Ordering::SeqCst);
        };
        tokio::time::timeout(
            Duration::from_secs(60),
            futures::future::join(looping, checks),
        )
        .await
        .expect("every batch is written once the collector recovers");
        assert_eq!(acknowledged(&log).len(), batches);
    }
}
