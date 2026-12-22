//! Load a running struct-server with all-native (`SOC2`) Observation batches large enough for the
//! blocking checks, then read every accepted event back from ClickHouse. All data is synthetic.
//!
//! `tests/batch_check_load.sh` starts disposable stores and a server and runs this against them:
//! use it unless you have a server of your own to throw away. By hand:
//!
//! ```text
//! STRUCT_ADMIN_KEY_FILE=./admin-key STRUCT_POSTGRES_URL=postgresql://... \
//! STRUCT_CLICKHOUSE_URL=http://127.0.0.1:8123 STRUCT_CLICKHOUSE_USER=default \
//! STRUCT_CLICKHOUSE_PASSWORD=... STRUCT_CLICKHOUSE_DATABASE=default \
//!   cargo run --release -p struct-server --example batch_check_load -- \
//!     <server url> <events a second> <seconds>
//! ```
//!
//! It stores one event encoding, makes an ingest key through the API, and builds every batch
//! before the first is sent: about 27 KB each, so 736,000 events a second for 180 seconds needs
//! 7 GB. Batches go out at fixed times whatever the answers (open loop). A `429`, `500`, `502`,
//! `503`, `504` or a connection error is sent again after 0.2 s and then 0.4 s, three attempts in
//! all. Each event's fields and trace context are computed from its number, so the readback knows
//! the only right value of each one.
//!
//! It exits 0 only if every batch was accepted, and every accepted event is stored exactly once
//! with its own values.

use std::collections::BTreeMap;
use std::io::Write;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Bytes;
use serde_json::{json, Value as Json};
use sqlx::Connection;
use struct_observation_codec::format2::{
    AttributeValue, BatchEncoder, BatchHeader, Event, Liveness, Refusals, Scope, Trailer,
};
use struct_observation_codec::{Binding, EncodingDefinition, FieldValue, TraceContext, Value};

type Failure = Box<dyn std::error::Error + Send + Sync>;

const EVENTS: usize = 512;
const ATTEMPTS: usize = 3;
/// Batches this size or smaller are checked on the request's task and take no blocking check.
const INLINE: usize = struct_ingest::native_batches::INLINE_CHECK_MAX_BYTES;
const DRAIN: Duration = Duration::from_secs(180);
const DEFINITION: &str = r#"{"version":1,"kind":"event","definition_id":"def_load","output_id":"out_load","event_name":"load.sent","severity":"INFO","fields":[{"name":"number","type":"int"},{"name":"first","type":"int"},{"name":"second","type":"float"}],"static":[]}"#;

/// What event `number` holds besides its number.
#[derive(PartialEq)]
struct Expected {
    first: i64,
    second: f64,
    trace_id: [u8; 16],
    span_id: [u8; 8],
}

/// SplitMix64: well-spread bits from a counter.
fn mix(value: u64) -> u64 {
    let mut z = value.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn expected(number: u64) -> Expected {
    let word = |index: u64| mix(number * 8 + index);
    let mut trace_id = [0; 16];
    trace_id[..8].copy_from_slice(&word(2).to_le_bytes());
    trace_id[8..].copy_from_slice(&(word(3) | 1).to_le_bytes());
    Expected {
        first: word(0) as i64,
        second: (word(1) >> 11) as f64 / 1024.0,
        trace_id,
        span_id: (word(4) | 1).to_le_bytes(),
    }
}

/// Batch `index`, gzipped, and its size before gzip.
fn batch(
    index: usize,
    service: &str,
    run: u64,
    interval_ns: u64,
) -> Result<(Bytes, usize), String> {
    let debug = |error| format!("{error:?}");
    let definition = EncodingDefinition::from_json(DEFINITION.as_bytes())
        .map_err(|error| format!("{error:?}"))?;
    let time = run + index as u64 * interval_ns;
    let mut seed = [0; 16];
    seed[..8].copy_from_slice(&run.to_le_bytes());
    seed[8..].copy_from_slice(&(index as u64).to_le_bytes());
    let mut stream_id = [9; 16];
    stream_id[..8].copy_from_slice(&run.to_le_bytes());
    let mut encoder = BatchEncoder::new(&BatchHeader {
        stream_id,
        sequence: index as u64 + 1,
        seed,
        base_time_ns: time,
        resource: &[("service.name", AttributeValue::Scalar(Value::Str(service)))],
        resource_schema_url: "",
        scope: Scope {
            name: "struct.capture",
            ..Scope::default()
        },
    })
    .map_err(debug)?;
    let slot = encoder
        .add_event_definition(
            &definition,
            &Binding {
                observation_id: "obs_load",
                overlay_id: None,
                publication_revision: 1,
                code_function_name: None,
                code_file_path: None,
                code_line_number: None,
            },
        )
        .map_err(debug)?;
    for position in 0..EVENTS {
        let number = (index * EVENTS + position) as u64;
        let event = expected(number);
        encoder
            .add_event(&Event {
                slot,
                time_unix_nano: time + position as u64,
                trace: Some(TraceContext {
                    trace_id: event.trace_id,
                    span_id: event.span_id,
                    flags: 1,
                }),
                enclosing_span_id: None,
                fields: &[
                    FieldValue::Value(Value::Int(number as i64)),
                    FieldValue::Value(Value::Int(event.first)),
                    FieldValue::Value(Value::Float(event.second)),
                ],
            })
            .map_err(debug)?;
    }
    let plain = encoder
        .finish(&Trailer {
            liveness: Liveness {
                tick_age_ns: Some(500_000_000),
                swap_age_ns: None,
            },
            refusals: Refusals::default(),
        })
        .map_err(debug)?;
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gzip.write_all(&plain).map_err(|error| error.to_string())?;
    let packed = gzip.finish().map_err(|error| error.to_string())?;
    Ok((Bytes::from(packed), plain.len()))
}

/// Every batch, built on as many threads as there are cores.
fn batches(count: usize, service: &str, run: u64, interval_ns: u64) -> Result<Vec<Bytes>, Failure> {
    let (sample, plain) = batch(0, service, run, interval_ns)?;
    if plain <= INLINE || plain > 1024 * 1024 {
        return Err(format!("a batch of {plain} bytes does not take a blocking check").into());
    }
    println!(
        "building {count} batches of {EVENTS} events: {plain} bytes each, {} gzipped",
        sample.len()
    );
    let next = AtomicUsize::new(0);
    let threads = std::thread::available_parallelism()?.get();
    let mut built = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| -> Result<Vec<(usize, Bytes)>, String> {
                    let mut mine = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        if index >= count {
                            return Ok(mine);
                        }
                        mine.push((index, batch(index, service, run, interval_ns)?.0));
                    }
                })
            })
            .collect();
        let mut all = Vec::with_capacity(count);
        for worker in workers {
            all.extend(worker.join().expect("a builder panicked")?);
        }
        Ok::<_, String>(all)
    })?;
    built.sort_unstable_by_key(|(index, _)| *index);
    Ok(built.into_iter().map(|(_, body)| body).collect())
}

/// One batch's attempts: each refusal's reason, and whether the last attempt got `202`.
async fn post(client: reqwest::Client, url: Arc<str>, key: Arc<str>, body: Bytes) -> Sent {
    let mut refusals = Vec::new();
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(100 << attempt)).await;
        }
        let answer = client
            .post(&*url)
            .header("content-type", "application/octet-stream")
            .header("content-encoding", "gzip")
            .header("x-struct-ingest-key", &*key)
            .body(body.clone())
            .send()
            .await;
        let (status, reason) = match answer {
            Ok(answer) => {
                let status = answer.status().as_u16();
                (status, answer.text().await.unwrap_or_default())
            }
            Err(_) => (0, "connection error".to_string()),
        };
        if status == 202 {
            return Sent {
                refusals,
                accepted: true,
            };
        }
        refusals.push(format!("{status} {}", reason.trim()));
        if !matches!(status, 0 | 429 | 500 | 502 | 503 | 504) {
            break;
        }
    }
    Sent {
        refusals,
        accepted: false,
    }
}

struct Sent {
    refusals: Vec<String>,
    accepted: bool,
}

struct ClickHouse {
    client: reqwest::Client,
    url: String,
    user: String,
    password: String,
    database: String,
}

impl ClickHouse {
    async fn query(&self, sql: String) -> Result<reqwest::Response, Failure> {
        let answer = self
            .client
            .post(&self.url)
            .query(&[("database", &self.database)])
            .basic_auth(&self.user, Some(&self.password))
            .body(sql)
            .send()
            .await?;
        if !answer.status().is_success() {
            return Err(format!("ClickHouse: {}", answer.text().await?).into());
        }
        Ok(answer)
    }

    async fn count(&self, table: &str, service: &str) -> Result<u64, Failure> {
        let sql = format!("SELECT count() FROM {table} WHERE ServiceName = '{service}'");
        Ok(self.query(sql).await?.text().await?.trim().parse()?)
    }
}

/// What the stored rows hold, beside what was accepted.
#[derive(Default, Debug)]
struct Readback {
    rows: u64,
    missing: u64,
    duplicate: u64,
    wrong: u64,
    /// Stored events of a batch whose last answer was not `202`, as when its answer was lost.
    not_accepted: u64,
}

async fn read_back(
    clickhouse: &ClickHouse,
    service: &str,
    sent: &[Sent],
) -> Result<Readback, Failure> {
    const ROW: usize = 48;
    let events = sent.len() * EVENTS;
    let mut seen = vec![0u64; events.div_ceil(64)];
    let mut found = Readback::default();
    let mut answer = clickhouse
        .query(format!(
            "SELECT Int1, Int2, Float1, TraceId, SpanId FROM observation_events \
             WHERE ServiceName = '{service}' FORMAT RowBinary"
        ))
        .await?;
    let mut left: Vec<u8> = Vec::new();
    while let Some(chunk) = answer.chunk().await? {
        left.extend_from_slice(&chunk);
        let whole = left.len() / ROW * ROW;
        for row in left[..whole].as_chunks::<ROW>().0 {
            let word = |at: usize| <[u8; 8]>::try_from(&row[at..at + 8]).expect("eight bytes");
            found.rows += 1;
            let number = i64::from_le_bytes(word(0));
            if number < 0 || number as usize >= events {
                found.wrong += 1;
                continue;
            }
            let stored = Expected {
                first: i64::from_le_bytes(word(8)),
                second: f64::from_le_bytes(word(16)),
                trace_id: row[24..40].try_into().expect("sixteen bytes"),
                span_id: word(40),
            };
            if stored != expected(number as u64) {
                found.wrong += 1;
                continue;
            }
            let (at, bit) = (number as usize / 64, 1 << (number % 64));
            if seen[at] & bit != 0 {
                found.duplicate += 1;
            } else if !sent[number as usize / EVENTS].accepted {
                found.not_accepted += 1;
            }
            seen[at] |= bit;
        }
        left.drain(..whole);
    }
    if !left.is_empty() {
        return Err(format!(
            "the readback was cut short: {}",
            String::from_utf8_lossy(&left)
        )
        .into());
    }
    for (index, _) in sent.iter().enumerate().filter(|(_, sent)| sent.accepted) {
        for number in index * EVENTS..(index + 1) * EVENTS {
            if seen[number / 64] & (1 << (number % 64)) == 0 {
                found.missing += 1;
            }
        }
    }
    Ok(found)
}

fn var(name: &str) -> Result<String, Failure> {
    std::env::var(name).map_err(|_| format!("{name} is not set").into())
}

/// Store the encoding as publishing does, its canonical text by its SHA-256, and make an ingest key.
async fn prepare(server: &str) -> Result<String, Failure> {
    let definition = EncodingDefinition::from_json(DEFINITION.as_bytes())
        .map_err(|error| format!("{error:?}"))?;
    let canonical = std::str::from_utf8(definition.canonical_bytes())?;
    let mut postgres = sqlx::PgConnection::connect(&var("STRUCT_POSTGRES_URL")?).await?;
    sqlx::query(
        "INSERT INTO struct.observation_encodings (encoding_id, definition_json) VALUES ($1, $2) \
         ON CONFLICT DO NOTHING",
    )
    .bind(struct_api::auth::keys::key_hash(canonical))
    .bind(canonical)
    .execute(&mut postgres)
    .await?;
    postgres.close().await?;
    let admin = std::fs::read_to_string(var("STRUCT_ADMIN_KEY_FILE")?)?;
    let made: Json = reqwest::Client::new()
        .post(format!("{server}/api/ingest-keys/"))
        .bearer_auth(admin.trim())
        .json(&json!({ "name": "batch check load" }))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    Ok(made["token"]
        .as_str()
        .ok_or("the API made no ingest key")?
        .to_string())
}

async fn run(server: &str, rate: u64, seconds: u64) -> Result<bool, Failure> {
    let count = (rate * seconds / EVENTS as u64) as usize;
    if count == 0 {
        return Err("the rate and time make no batch".into());
    }
    let clickhouse = ClickHouse {
        client: reqwest::Client::new(),
        url: var("STRUCT_CLICKHOUSE_URL")?,
        user: var("STRUCT_CLICKHOUSE_USER")?,
        password: var("STRUCT_CLICKHOUSE_PASSWORD")?,
        database: var("STRUCT_CLICKHOUSE_DATABASE")?,
    };
    let key: Arc<str> = prepare(server).await?.into();
    let started = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64;
    let service = format!("load-{started}");
    let interval = Duration::from_secs_f64(EVENTS as f64 / rate as f64);
    let bodies = batches(count, &service, started, interval.as_nanos() as u64)?;

    println!("sending {rate} events a second for {seconds} s");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()?;
    let url: Arc<str> = format!("{server}/v1/observations/batches").into();
    let start = Instant::now() + Duration::from_millis(250);
    let mut behind = Duration::ZERO;
    let mut posts = Vec::with_capacity(count);
    for (index, body) in bodies.into_iter().enumerate() {
        let due = start + interval.mul_f64(index as f64);
        tokio::time::sleep_until(due.into()).await;
        behind = behind.max(due.elapsed());
        posts.push(tokio::spawn(post(
            client.clone(),
            url.clone(),
            key.clone(),
            body,
        )));
    }
    let mut sent = Vec::with_capacity(count);
    for post in posts {
        sent.push(post.await?);
    }
    let took = start.elapsed().as_secs_f64();

    let accepted = sent.iter().filter(|sent| sent.accepted).count();
    let mut reasons: BTreeMap<&str, usize> = BTreeMap::new();
    for reason in sent.iter().flat_map(|sent| &sent.refusals) {
        *reasons.entry(reason).or_default() += 1;
    }
    println!(
        "sent in {took:.1} s, at most {:.3} s behind schedule",
        behind.as_secs_f64()
    );
    println!(
        "batches: {count} sent, {accepted} accepted, {} refused on their last attempt",
        count - accepted
    );
    println!("answers other than 202, retried ones included: {reasons:?}");

    let events = (accepted * EVENTS) as u64;
    let deadline = Instant::now() + DRAIN;
    while clickhouse.count("observation_events", &service).await? < events {
        if Instant::now() > deadline {
            println!("the queue did not drain within {} s", DRAIN.as_secs());
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let found = read_back(&clickhouse, &service, &sent).await?;
    println!("events: {events} accepted; {found:?}");
    let exact = found.missing == 0 && found.duplicate == 0 && found.wrong == 0;
    Ok(exact && accepted == count)
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let parsed = match args.as_slice() {
        [server, rate, seconds] => rate
            .parse()
            .ok()
            .zip(seconds.parse().ok())
            .map(|(rate, seconds)| (server.trim_end_matches('/'), rate, seconds)),
        _ => None,
    };
    let Some((server, rate, seconds)) = parsed else {
        eprintln!("usage: batch_check_load <server url> <events a second> <seconds>");
        return ExitCode::from(2);
    };
    match run(server, rate, seconds).await {
        Ok(true) => {
            println!("PASS");
            ExitCode::SUCCESS
        }
        Ok(false) => {
            println!("FAIL");
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("batch_check_load: {error}");
            ExitCode::FAILURE
        }
    }
}
