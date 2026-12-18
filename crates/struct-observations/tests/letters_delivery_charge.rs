//! What a batch holds while its dead letters are delivered, against what it keeps of the
//! consumer's unpacked bound for them (`Processed::letters_charge`). The shared loop runs one
//! batch of 4,096 refused records on one thread, with a finite bound, a dead-letter sink whose
//! queue takes 256 letters and answers every one `false`, and a counting allocator. Every letter
//! is then written again with `write_once`. A test binary of its own, with one test, so the
//! counting allocator sees nothing else.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use struct_observation_codec::format2::{
    AttributeValue, BatchEncoder, BatchHeader, Event, Liveness, Refusals, Scope, Trailer,
};
use struct_observation_codec::{Binding, EncodingDefinition, Value, MAX_RECORDS};
use struct_observations::clickhouse::{CatalogCache, ClickHouse, Settings};
use struct_observations::deadletter::DeadLetter;
use struct_observations::definitions::LookupFailed;
use struct_observations::process::{self, Origin, Processed};
use struct_observations::run::{self, Counts, Deployment, TypedWriter, Verdict, Window};
use struct_observations::sink::{DeadLetterSink, OtlpSink, Refused, Signal};
use struct_observations::source::{Batch, BatchSource};
use struct_observations::typed::Prefix;

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size(), Ordering::SeqCst);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::SeqCst);
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if new_size > layout.size() {
            LIVE.fetch_add(new_size - layout.size(), Ordering::SeqCst);
        } else {
            LIVE.fetch_sub(layout.size() - new_size, Ordering::SeqCst);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const BASE: u64 = 1_800_000_000_000_000_000;
const UNKNOWN: &str = r#"{"version":1,"kind":"event","definition_id":"def_unknown","output_id":"out_unknown","event_name":"unknown","severity":"INFO","fields":[],"static":[]}"#;
/// What the dead-letter sink takes before it answers `Full`, as the table's queue does.
const QUEUED: usize = 256;

/// The most the heap held above `before`, sampled whenever the dead-letter sink is called or
/// answers.
struct Samples {
    before: AtomicUsize,
    most: AtomicUsize,
}

impl Samples {
    fn sample(&self) {
        let held = LIVE
            .load(Ordering::SeqCst)
            .saturating_sub(self.before.load(Ordering::SeqCst));
        self.most.fetch_max(held, Ordering::SeqCst);
    }
}

static SAMPLES: Samples = Samples {
    before: AtomicUsize::new(0),
    most: AtomicUsize::new(0),
};

struct OneBatch {
    payload: Vec<u8>,
}

impl Batch for OneBatch {
    type Context = ();

    fn payload(&self) -> &[u8] {
        &self.payload
    }

    fn origin(&self) -> Origin {
        Origin::default()
    }

    fn context(&self) -> &() {
        &()
    }

    fn skipped(&self) -> bool {
        false
    }
}

struct Source {
    queued: Mutex<VecDeque<OneBatch>>,
    acknowledged: AtomicUsize,
}

impl BatchSource for Source {
    type Context = ();
    type Batch<'a> = OneBatch;

    async fn next(&self) -> Result<Option<OneBatch>, String> {
        Ok(self.queued.lock().unwrap().pop_front())
    }

    fn acknowledge(&self, _: &OneBatch) {
        self.acknowledged.fetch_add(1, Ordering::SeqCst);
    }

    fn stop(&self) {}
}

struct NothingPublished;

impl Deployment for NothingPublished {
    type Context = ();

    async fn resolve(&self, _: &(), _: &[[u8; 32]]) -> Result<Verdict, LookupFailed> {
        Ok(Verdict::Check(HashMap::new()))
    }

    fn prefix(&self, _: &()) -> Prefix {
        Prefix::none()
    }
}

struct AdmitAll;

impl Counts<()> for AdmitAll {
    fn admit(&mut self, _: u64, _: &(), _: &'static str) -> bool {
        true
    }

    fn charge(&mut self, _: u64, _: &(), _: &'static str) {}

    fn add(&mut self, _: &(), _: &Processed<'_>) {}

    fn dropped(&mut self, _: &()) {}

    fn log_and_clear(&mut self) {}
}

type Delivery = Pin<Box<dyn Future<Output = bool> + Send>>;

struct Acknowledging;

impl OtlpSink<()> for Acknowledging {
    type Delivery = Delivery;

    fn submit(&self, _: &(), _: Signal, _: &[u8]) -> Result<Delivery, Refused> {
        Ok(Box::pin(async { true }))
    }

    async fn write_once(&self, _: &(), _: Signal, _: &[u8]) -> Result<(), String> {
        Ok(())
    }

    fn name(&self, _: Signal) -> &'static str {
        "otlp"
    }
}

/// Takes at most [`QUEUED`] letters, keeping none of their bytes, and answers each `false` a
/// millisecond later; `write_once` succeeds.
struct Failing {
    outstanding: Arc<AtomicUsize>,
    submitted: AtomicUsize,
    written: AtomicUsize,
}

impl DeadLetterSink<()> for Failing {
    type Delivery = Delivery;

    fn submit(&self, _: &(), _: &DeadLetter<'_>) -> Result<Delivery, Refused> {
        SAMPLES.sample();
        if self.outstanding.load(Ordering::SeqCst) >= QUEUED {
            return Err(Refused::Full);
        }
        self.outstanding.fetch_add(1, Ordering::SeqCst);
        self.submitted.fetch_add(1, Ordering::SeqCst);
        let outstanding = self.outstanding.clone();
        Ok(Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            SAMPLES.sample();
            outstanding.fetch_sub(1, Ordering::SeqCst);
            false
        }))
    }

    async fn write_once(&self, _: &(), _: &DeadLetter<'_>) -> Result<(), String> {
        SAMPLES.sample();
        self.written.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "dead letters"
    }
}

/// [`MAX_RECORDS`] events under a definition nobody published: every one is refused and
/// dead-lettered.
fn refused_batch() -> Vec<u8> {
    let unknown = EncodingDefinition::from_json(UNKNOWN.as_bytes()).unwrap();
    let mut encoder = BatchEncoder::new(&BatchHeader {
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
    })
    .unwrap();
    let slot = encoder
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
    for _ in 0..MAX_RECORDS {
        encoder
            .add_event(&Event {
                slot,
                time_unix_nano: BASE,
                trace: None,
                enclosing_span_id: None,
                fields: &[],
            })
            .unwrap();
    }
    encoder
        .finish(&Trailer {
            liveness: Liveness {
                tick_age_ns: None,
                swap_age_ns: None,
            },
            refusals: Refusals::default(),
        })
        .unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn a_batch_delivering_its_dead_letters_holds_no_more_than_it_keeps_for_them() {
    let payload = refused_batch();
    let charge = {
        let mut processed = process::process(
            &payload,
            Origin::default(),
            Prefix::none(),
            &HashMap::new(),
            struct_observation_codec::MAX_OTLP_BYTES,
        );
        assert_eq!(processed.letters.len(), MAX_RECORDS);
        processed.release_decoded();
        processed.letters_charge()
    };
    let typed = TypedWriter {
        // Never asked: the batch has no typed rows.
        clickhouse: ClickHouse::new(Settings {
            endpoint: "http://127.0.0.1:9".into(),
            username: "writer".into(),
            password: "secret".into(),
            database: "observations".into(),
            timeout: Duration::from_secs(1),
        })
        .unwrap(),
        catalogs: CatalogCache::default(),
    };
    let dead_letters = Failing {
        outstanding: Arc::default(),
        submitted: AtomicUsize::new(0),
        written: AtomicUsize::new(0),
    };
    let source = Source {
        queued: Mutex::new(VecDeque::from([OneBatch { payload }])),
        acknowledged: AtomicUsize::new(0),
    };
    let mut counts = AdmitAll;
    SAMPLES
        .before
        .store(LIVE.load(Ordering::SeqCst), Ordering::SeqCst);
    tokio::time::timeout(
        Duration::from_secs(60),
        run::run_window(
            &source,
            &NothingPublished,
            &Acknowledging,
            &dead_letters,
            &mut counts,
            &typed,
            Window::UNBOUNDED,
            16 << 20,
            std::future::pending(),
        ),
    )
    .await
    .expect("the loop ends once its batch is written");
    assert_eq!(source.acknowledged.load(Ordering::SeqCst), 1);
    assert_eq!(dead_letters.submitted.load(Ordering::SeqCst), MAX_RECORDS);
    assert_eq!(dead_letters.written.load(Ordering::SeqCst), MAX_RECORDS);
    let held = SAMPLES.most.load(Ordering::SeqCst);
    println!("while its dead letters were delivered the batch held {held} bytes, charged {charge}");
    assert!(
        held <= charge,
        "while its dead letters were delivered the batch held {held} bytes, charged {charge}"
    );
}
