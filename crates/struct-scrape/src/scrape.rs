//! The scrape itself: endpoints added, listed, tested and changed ([`Scrapes`]), and the
//! minute's scrape of every enabled endpoint ([`Scrapes::scrape_all`]).
//!
//! One scrape of one endpoint: fetch the URL through the outbound guard, read the Prometheus or
//! OpenMetrics text, turn it into OTLP, write it, and record how the scrape went. Whether or not
//! the endpoint answered, the scrape's own `up` series is written, so a monitor can fire when an
//! endpoint stops answering.
//!
//! A scrape is the endpoint's values at that moment. A minute nobody scraped can't be asked for
//! later, so there is nothing to catch up: an outage of the scrape is a gap in every series.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::fetch::Fetcher;
use crate::otlp::{
    scrape_requests, stored_families, EndpointIdentity, ScrapeOutcome, MAX_REQUEST_BYTES,
    POINTS_PER_REQUEST,
};
use crate::presets::{resolve, Auth, EndpointRequest, Invalid};
use crate::seal::{SealError, Sealer};
use crate::store::{EndpointRecord, ScrapeStore, StoreError};
use crate::text::{parse, Family};
use crate::writer::MetricSink;

/// How often every enabled endpoint is scraped.
pub const INTERVAL: Duration = Duration::from_secs(60);
/// How many endpoints an installation may have.
pub const MAX_ENDPOINTS: usize = 20;
/// The most samples one scrape reads.
pub const MAX_SAMPLES: usize = 50_000;
/// Endpoints scraped at once.
pub const CONCURRENCY: usize = 5;
/// One whole cycle, from the moment it is called, its lookups and its clean-up included: under
/// the interval, so a cycle always ends by itself and leaves nothing running into the next.
pub const CYCLE: Duration = Duration::from_secs(50);
/// The end of the cycle kept for stopping the scrapes still running ([`STOP`]), then marking the
/// endpoints the cycle did not get to ([`MARK`]).
pub const STOP: Duration = Duration::from_secs(2);
pub const MARK: Duration = Duration::from_secs(3);
/// What an endpoint the cycle did not get to records.
pub const OUT_OF_TIME: &str = "not scraped this minute: the scrape ran out of time";
/// An endpoint scraped within this long counts as scraping.
pub const RECENT: TimeDelta = TimeDelta::minutes(5);
/// The least time between two scrapes of one endpoint, whichever process makes them.
pub const CLAIM_GAP: TimeDelta = TimeDelta::seconds(45);
/// What a scrape stores when its points could not be written. The writer's own words go to the
/// log, since they can name where it writes.
pub const NOT_STORED: &str = "scraped but not stored: the telemetry pipeline did not take it";

/// What the clock reads.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// The installation's endpoints as listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    /// An endpoint was scraped within [`RECENT`].
    pub scraping: bool,
    pub endpoints: Vec<EndpointRecord>,
}

/// One metric a test scrape found, by the name it is stored under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestMetric {
    pub name: String,
    pub kind: String,
    pub samples: usize,
}

/// What one test scrape returned. Nothing is stored.
#[derive(Debug, Clone, PartialEq)]
pub struct TestResult {
    pub ok: bool,
    pub error: Option<String>,
    pub name: String,
    pub url: String,
    pub duration_seconds: f64,
    pub samples: usize,
    pub metric_count: usize,
    /// The first 100 metrics by name.
    pub metrics: Vec<TestMetric>,
    /// Summaries: stored, but monitors can't read them yet. The first 100.
    pub not_alertable: Vec<String>,
}

/// Why an add, change or removal was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    Invalid(Invalid),
    NameTaken(String),
    NotFound,
    Store(StoreError),
}

/// How one cycle went.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cycle {
    /// Whether the installation has an enabled endpoint.
    pub active: bool,
    /// Endpoints this cycle scraped (or marked as not scraped in time).
    pub endpoints: usize,
    pub failed: usize,
    /// Data points written.
    pub points: usize,
    /// Endpoints another scrape had this minute.
    pub skipped: usize,
    /// Why nothing was scraped: the writer can't store anything.
    pub unwritable: Option<&'static str>,
}

/// One scrape of one endpoint: what was read, and the requests to store.
struct Scraped {
    families: Vec<Family>,
    samples: usize,
    duration: f64,
    error: Option<String>,
    bodies: Vec<Vec<u8>>,
    points: usize,
}

/// What the scrape routes and the scrape loop are served from.
#[derive(Clone)]
pub struct Scrapes {
    pub store: Arc<dyn ScrapeStore>,
    pub sealer: Arc<dyn Sealer>,
    pub fetcher: Fetcher,
    clock: Clock,
    cycle: Duration,
}

impl Scrapes {
    pub fn new(store: Arc<dyn ScrapeStore>, sealer: Arc<dyn Sealer>, fetcher: Fetcher) -> Scrapes {
        Scrapes {
            store,
            sealer,
            fetcher,
            clock: Arc::new(Utc::now),
            cycle: CYCLE,
        }
    }

    /// The same, reading time from `clock` (tests).
    pub fn with_clock(mut self, clock: Clock) -> Scrapes {
        self.clock = clock;
        self
    }

    /// The same, with a cycle of another length (tests).
    pub fn with_cycle(mut self, cycle: Duration) -> Scrapes {
        self.cycle = cycle;
        self
    }

    pub fn now(&self) -> DateTime<Utc> {
        (self.clock)()
    }

    pub async fn list(&self) -> Result<Listing, StoreError> {
        let endpoints = self.store.endpoints(false).await?;
        let now = self.now();
        let scraping = endpoints
            .iter()
            .any(|endpoint| endpoint.last_scrape_at.is_some_and(|at| now - at <= RECENT));
        Ok(Listing {
            scraping,
            endpoints,
        })
    }

    fn sealed(&self, id: &str, auth: &Auth) -> Result<Option<String>, Refused> {
        let plain = match auth {
            Auth::None => return Ok(None),
            Auth::Basic { username, password } => {
                serde_json::json!({ "username": username, "password": password }).to_string()
            }
            Auth::Bearer { token } => serde_json::json!({ "token": token }).to_string(),
        };
        if let Some(reason) = self.sealer.unconfigured() {
            return Err(Refused::Invalid(Invalid::Endpoint(reason.into())));
        }
        self.sealer
            .seal(id, &plain)
            .map(Some)
            .map_err(|_| Refused::Invalid(Invalid::Endpoint("The sign-in can't be stored.".into())))
    }

    fn opened(&self, endpoint: &EndpointRecord) -> Result<Auth, SealError> {
        let Some(sealed) = endpoint
            .credentials
            .as_deref()
            .filter(|_| endpoint.auth_type != "none")
        else {
            return Ok(Auth::None);
        };
        let plain = self.sealer.open(&endpoint.id, sealed)?;
        let stored: serde_json::Value = serde_json::from_str(&plain).map_err(|_| SealError)?;
        let text = |name: &str| {
            stored
                .get(name)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned()
        };
        match endpoint.auth_type.as_str() {
            "basic" => Ok(Auth::Basic {
                username: text("username"),
                password: text("password"),
            }),
            "bearer" => Ok(Auth::Bearer {
                token: text("token"),
            }),
            _ => Err(SealError),
        }
    }

    /// Store an endpoint. It is not scraped first: [`Scrapes::test`] checks one.
    pub async fn add(
        &self,
        request: &EndpointRequest,
        actor: Option<&str>,
    ) -> Result<EndpointRecord, Refused> {
        let resolved = resolve(request).map_err(Refused::Invalid)?;
        let id = uuid::Uuid::new_v4().to_string();
        let credentials = self.sealed(&id, &resolved.auth)?;
        let now = self.now();
        let record = EndpointRecord {
            id,
            name: resolved.name.clone(),
            url: resolved.url,
            preset: request.preset.clone(),
            auth_type: resolved.auth.kind().into(),
            credentials,
            enabled: request.enabled,
            created_by: actor.map(str::to_owned),
            last_scrape_at: None,
            last_success_at: None,
            last_error: None,
            last_samples: None,
            created_at: now,
            updated_at: now,
        };
        match self.store.add(record, MAX_ENDPOINTS).await {
            Ok(stored) => Ok(stored),
            Err(StoreError::NameTaken) => Err(Refused::NameTaken(resolved.name)),
            Err(StoreError::LimitReached) => Err(Refused::Invalid(Invalid::Endpoint(format!(
                "An installation can have {MAX_ENDPOINTS} scrape endpoints."
            )))),
            Err(error) => Err(Refused::Store(error)),
        }
    }

    pub async fn set_enabled(&self, id: &str, enabled: bool) -> Result<EndpointRecord, Refused> {
        match self.store.set_enabled(id, enabled, self.now()).await {
            Ok(Some(endpoint)) => Ok(endpoint),
            Ok(None) => Err(Refused::NotFound),
            Err(error) => Err(Refused::Store(error)),
        }
    }

    pub async fn remove(&self, id: &str) -> Result<(), Refused> {
        match self.store.remove(id).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(Refused::NotFound),
            Err(error) => Err(Refused::Store(error)),
        }
    }

    /// Scrape once and say what came back. Nothing is stored and nothing is written. The scrape
    /// goes as far as a real one does before it writes, so `ok` means its metrics can be stored.
    pub async fn test(&self, request: &EndpointRequest) -> Result<TestResult, Invalid> {
        let resolved = resolve(request)?;
        let identity = EndpointIdentity {
            endpoint_id: "test".into(),
            name: resolved.name.clone(),
            url: resolved.url.clone(),
            preset: Some(request.preset.clone()),
        };
        let scraped = self.scrape(&identity, &resolved.auth, self.now()).await;
        let mut ordered = scraped.families;
        ordered.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(TestResult {
            ok: scraped.error.is_none(),
            error: scraped.error,
            name: resolved.name,
            url: resolved.url,
            duration_seconds: (scraped.duration * 1000.0).round() / 1000.0,
            samples: scraped.samples,
            metric_count: ordered.len(),
            metrics: ordered
                .iter()
                .take(100)
                .map(|family| TestMetric {
                    name: family.name.clone(),
                    kind: family.kind.clone(),
                    samples: family.samples.len(),
                })
                .collect(),
            not_alertable: ordered
                .iter()
                .filter(|family| family.kind == "summary")
                .take(100)
                .map(|family| family.name.clone())
                .collect(),
        })
    }

    /// Fetch, read and convert one endpoint. Every way this can fail ends as `error`.
    async fn scrape(&self, identity: &EndpointIdentity, auth: &Auth, at: DateTime<Utc>) -> Scraped {
        let at_ns = nanos(at);
        let fetched = match self.fetcher.fetch(&identity.url, auth).await {
            Ok(fetched) => fetched,
            Err(error) => return down(identity, at_ns, 0.0, error.to_string()),
        };
        let families = match parse(&fetched.text, MAX_SAMPLES, &fetched.content_type) {
            Ok(families) => stored_families(&families),
            Err(error) => return down(identity, at_ns, fetched.seconds, error.to_string()),
        };
        let samples = families.iter().map(|family| family.samples.len()).sum();
        let outcome = ScrapeOutcome {
            up: true,
            duration_seconds: fetched.seconds,
            samples,
            scraped_at_ns: at_ns,
            families: &families,
        };
        match scrape_requests(identity, &outcome, POINTS_PER_REQUEST, MAX_REQUEST_BYTES) {
            Ok((bodies, points)) => Scraped {
                families,
                samples,
                duration: fetched.seconds,
                error: None,
                bodies,
                points,
            },
            Err(error) => down(
                identity,
                at_ns,
                fetched.seconds,
                format!("the scrape holds a value that can't be stored: {error}"),
            ),
        }
    }

    /// Scrape every enabled endpoint once, all of it within the cycle's time of being called:
    /// five at a time, each claimed first so no two processes scrape one endpoint in one minute.
    pub async fn scrape_all(&self, writer: Arc<dyn MetricSink>) -> Result<Cycle, StoreError> {
        let started = Instant::now();
        let work_until = started + self.cycle.saturating_sub(STOP + MARK);
        let endpoints = match tokio::time::timeout_at(work_until, self.store.endpoints(true)).await
        {
            Ok(found) => found?,
            Err(_) => {
                return Err(StoreError::Failed(
                    "the endpoints could not be read within the scrape's time".into(),
                ))
            }
        };
        if endpoints.is_empty() {
            return Ok(Cycle::default());
        }
        if let Some(reason) = writer.unconfigured() {
            return Ok(Cycle {
                active: true,
                unwritable: Some(reason),
                ..Cycle::default()
            });
        }
        let at = self.now();
        let mut mine = Vec::with_capacity(endpoints.len());
        let mut skipped = 0;
        for endpoint in endpoints {
            let claimed =
                tokio::time::timeout_at(work_until, self.store.claim(&endpoint.id, at, CLAIM_GAP))
                    .await;
            match claimed {
                Ok(Ok(true)) => mine.push(endpoint),
                Ok(Ok(false)) => skipped += 1,
                Ok(Err(error)) => {
                    tracing::warn!(error = %error, "metric_scrape.claim_failed");
                    skipped += 1;
                }
                Err(_) => break,
            }
        }
        let slots = Arc::new(Semaphore::new(CONCURRENCY));
        let tasks: Vec<JoinHandle<(bool, usize)>> = mine
            .iter()
            .map(|endpoint| {
                let scrapes = self.clone();
                let endpoint = endpoint.clone();
                let slots = slots.clone();
                let writer = writer.clone();
                tokio::spawn(async move {
                    let _slot = slots.acquire_owned().await;
                    scrapes
                        .scrape_endpoint(&endpoint, at, writer.as_ref())
                        .await
                })
            })
            .collect();
        let mut tasks: Vec<Option<JoinHandle<(bool, usize)>>> =
            tasks.into_iter().map(Some).collect();
        let mut results: Vec<Option<(bool, usize)>> = vec![None; tasks.len()];
        for (index, task) in tasks.iter_mut().enumerate() {
            let Some(handle) = task.as_mut() else {
                continue;
            };
            match tokio::time::timeout_at(work_until, handle).await {
                Ok(Ok(result)) => {
                    results[index] = Some(result);
                    *task = None;
                }
                Ok(Err(_)) => *task = None,
                Err(_) => break,
            }
        }
        // Every way out: what this cycle started is stopped and waited for here, so nothing of it
        // writes after the cycle has ended.
        let running: Vec<(usize, JoinHandle<(bool, usize)>)> = tasks
            .into_iter()
            .enumerate()
            .filter_map(|(index, task)| task.map(|task| (index, task)))
            .collect();
        for (_, task) in &running {
            task.abort();
        }
        let stop_until = Instant::now() + STOP;
        for (index, task) in running {
            if let Ok(Ok(result)) = tokio::time::timeout_at(stop_until, task).await {
                results[index] = Some(result);
            }
        }
        let late: Vec<&EndpointRecord> = mine
            .iter()
            .zip(&results)
            .filter(|(_, result)| result.is_none())
            .map(|(endpoint, _)| endpoint)
            .collect();
        let mark_until = Instant::now() + MARK;
        for endpoint in &late {
            let marked = tokio::time::timeout_at(
                mark_until,
                self.store.record(&endpoint.id, at, Some(OUT_OF_TIME), None),
            )
            .await;
            if !matches!(marked, Ok(Ok(()))) {
                tracing::warn!(endpoints = late.len(), "metric_scrape.unmarked");
                break;
            }
        }
        let done: Vec<(bool, usize)> = results.into_iter().flatten().collect();
        Ok(Cycle {
            active: true,
            endpoints: mine.len(),
            failed: done.iter().filter(|(ok, _)| !ok).count() + late.len(),
            points: done.iter().map(|(_, points)| points).sum(),
            skipped,
            unwritable: None,
        })
    }

    async fn scrape_endpoint(
        &self,
        endpoint: &EndpointRecord,
        at: DateTime<Utc>,
        writer: &dyn MetricSink,
    ) -> (bool, usize) {
        let identity = EndpointIdentity {
            endpoint_id: endpoint.id.clone(),
            name: endpoint.name.clone(),
            url: endpoint.url.clone(),
            preset: Some(endpoint.preset.clone()),
        };
        let scraped = match self.opened(endpoint) {
            Ok(auth) => self.scrape(&identity, &auth, at).await,
            Err(SealError) => {
                tracing::error!(endpoint = %endpoint.id, "metric_scrape.credentials_unreadable");
                down(
                    &identity,
                    nanos(at),
                    0.0,
                    "stored credentials could not be read".into(),
                )
            }
        };
        let mut failure = scraped.error.clone();
        let mut points = scraped.points;
        for body in scraped.bodies {
            if let Err(error) = write_twice(writer, body).await {
                tracing::warn!(endpoint = %endpoint.id, error = %error, "metric_scrape.not_stored");
                failure.get_or_insert_with(|| NOT_STORED.to_owned());
                points = 0;
                break;
            }
        }
        let samples = if failure.is_none() {
            Some(i32::try_from(scraped.samples).unwrap_or(i32::MAX))
        } else {
            None
        };
        if let Err(error) = self
            .store
            .record(&endpoint.id, at, failure.as_deref(), samples)
            .await
        {
            tracing::warn!(endpoint = %endpoint.id, error = %error, "metric_scrape.record_failed");
        }
        (failure.is_none(), points)
    }
}

/// Write one request, and once more if the first attempt fails: a connection the collector
/// closed while it sat idle between two minutes' writes fails the first attempt alone.
async fn write_twice(writer: &dyn MetricSink, body: Vec<u8>) -> Result<(), String> {
    match writer.write_metrics(body.clone()).await {
        Ok(()) => Ok(()),
        Err(first) => {
            tracing::debug!(error = %first, "metric_scrape.write_retried");
            writer.write_metrics(body).await
        }
    }
}

fn nanos(at: DateTime<Utc>) -> u64 {
    at.timestamp_nanos_opt().unwrap_or(0).max(0) as u64
}

/// A scrape that failed: no families, and requests that hold only its own series, `up` of 0.
fn down(identity: &EndpointIdentity, at_ns: u64, duration: f64, error: String) -> Scraped {
    let outcome = ScrapeOutcome {
        up: false,
        duration_seconds: duration,
        samples: 0,
        scraped_at_ns: at_ns,
        families: &[],
    };
    let (bodies, points) =
        scrape_requests(identity, &outcome, POINTS_PER_REQUEST, MAX_REQUEST_BYTES)
            .unwrap_or_default();
    Scraped {
        families: Vec::new(),
        samples: 0,
        duration,
        error: Some(error),
        bodies,
        points,
    }
}
