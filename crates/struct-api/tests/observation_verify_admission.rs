//! A server in front of the router admitting each query document of an Observation verification
//! (`admitting_documents`): asked once for each document, just before its first read, and never
//! for a request refused before any document reads; a refusal ends the check with it, the refused
//! document never read, and the documents still running drop their permits; a document's permit
//! is given back once its run ends, however the run answered. The wait for a permit is the check's
//! time, not the document's, and an encodings read the store ends at the check's deadline answers
//! as a read still running would, with admission and without. Over memory (`reads_support`), with
//! every read answered at once unless a test holds, delays or fails it.

mod reads_support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use http::StatusCode;
use reads_support::*;
use serde_json::{json, Value};
use struct_api::conformance::{get, Answer, ADMIN_KEY};
use struct_api::error::ApiError;
use struct_api::observations::model::ObservationActor;
use struct_api::observations::publication::Publisher;
use struct_api::observations::request::create_draft;
use struct_api::observations::verify::{admitting_documents, DocumentAdmission, DocumentPermit};
use struct_api::observations::Observations;
use struct_api::store::telemetry::QueryReadError;
use struct_api::{router, InstallationKeys};
use struct_ql::limits::time_budget_error;

const SERVER_LIMIT: Duration = Duration::from_secs(60);

/// What an admission was asked, and what became of its permits.
#[derive(Default)]
struct Counts {
    /// The admissions refused, numbered from 1.
    refuse: Vec<usize>,
    /// The admissions given only after a wait, numbered from 1.
    late: Vec<(usize, Duration)>,
    asked: AtomicUsize,
    held: AtomicUsize,
    released: AtomicUsize,
    dropped: AtomicUsize,
}

impl Counts {
    fn refusing(numbers: &[usize]) -> Arc<Counts> {
        Arc::new(Counts {
            refuse: numbers.to_vec(),
            ..Counts::default()
        })
    }

    /// Asked, given back by an ended run, and dropped without that.
    fn seen(&self) -> (usize, usize, usize) {
        (
            self.asked.load(Ordering::SeqCst),
            self.released.load(Ordering::SeqCst),
            self.dropped.load(Ordering::SeqCst),
        )
    }
}

struct Admission(Arc<Counts>);

#[async_trait]
impl DocumentAdmission for Admission {
    async fn admit(&self) -> Result<Box<dyn DocumentPermit>, ApiError> {
        let number = self.0.asked.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some((_, wait)) = self.0.late.iter().find(|(late, _)| *late == number) {
            tokio::time::sleep(*wait).await;
        }
        if self.0.refuse.contains(&number) {
            return Err(ApiError::typed(
                StatusCode::TOO_MANY_REQUESTS,
                "document_refused",
                format!("Document {number} was refused."),
            ));
        }
        self.0.held.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Permit {
            counts: self.0.clone(),
            released: false,
        }))
    }
}

struct Permit {
    counts: Arc<Counts>,
    released: bool,
}

#[async_trait]
impl DocumentPermit for Permit {
    async fn release(self: Box<Self>) {
        // Given back only when its run awaits this.
        tokio::task::yield_now().await;
        let mut permit = self;
        permit.released = true;
        permit.counts.released.fetch_add(1, Ordering::SeqCst);
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.counts.held.fetch_sub(1, Ordering::SeqCst);
        if !self.released {
            self.counts.dropped.fetch_add(1, Ordering::SeqCst);
        }
    }
}

fn verify_path(scope_id: &str, query: &str) -> String {
    format!("/api/observations/scopes/{scope_id}/verify{query}")
}

/// `path` asked of `env`'s router with each document admitted by `counts`.
async fn admitted(env: &Env, counts: &Arc<Counts>, path: &str) -> Answer {
    let router = router(InstallationKeys::new(env.app.clone()), env.limits.clone());
    let authorization = format!("Bearer {ADMIN_KEY}");
    admitting_documents(
        Arc::new(Admission(counts.clone())),
        get(&router, path, &authorization),
    )
    .await
    .unwrap()
}

/// Stop the Observation `id` in the baseline of `service`/`environment`.
async fn stop(with: &Observations, service: &str, environment: &str, id: &str) {
    let expected = with
        .list_scopes(false)
        .await
        .unwrap()
        .scopes
        .into_iter()
        .find(|scope| scope.service_name == service && scope.environment == environment)
        .unwrap()
        .baseline_revision;
    let draft = with
        .create_draft(
            &ObservationActor::key("admin"),
            &create_draft(Some(&json!({
                "serviceName": service, "environment": environment,
                "target": {"kind": "baseline"}, "expectedTargetRevision": expected,
                "operations": [{"kind": "stopObservation", "observationId": id}],
            })))
            .unwrap(),
        )
        .await
        .unwrap();
    let publisher = Publisher {
        actor: ObservationActor::key("admin"),
        key_id: "admin".into(),
        api_key: false,
        restriction: None,
    };
    with.publish(&publisher, &draft.id).await.unwrap();
}

/// What a verification found, without its window.
fn found(answer: &Answer) -> (Value, Value) {
    let body = body(answer);
    (body["observations"].clone(), body["summary"].clone())
}

/// The scope's health records, and the capture and declared metric of its one enabled
/// Observation: three documents, each asked for once and given back when its run ended. Its stopped
/// Observation reads nothing and asks nothing. The answer is the one the check gives with no
/// admission.
#[tokio::test]
async fn each_document_that_reads_is_admitted_once_and_given_back_when_its_run_ends() {
    let env = Env::memory(SERVER_LIMIT).await;
    let scope = publish(
        &env.side,
        "admitted",
        "production",
        vec![counting("admitted.on", 1), counting("admitted.off", 1)],
    )
    .await;
    stop(&env.side, "admitted", "production", "admitted.off").await;
    let alone = env.get(&verify_path(&scope, "")).await;
    let counts = Counts::refusing(&[]);
    let answer = admitted(&env, &counts, &verify_path(&scope, "")).await;
    assert_eq!(answer.status, 200);
    assert_eq!(counts.seen(), (3, 3, 0));
    assert_eq!(counts.held.load(Ordering::SeqCst), 0);
    assert_eq!(found(&answer), found(&alone));
    let (observations, _) = found(&answer);
    let stopped = observations
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["observationId"] == "admitted.off")
        .unwrap();
    assert_eq!(stopped["status"], "stopped", "{observations}");
}

/// A request refused before any document reads asks nothing: its parameters' 422, an unknown
/// scope's 404, and an Observation its scope does not have, 404.
#[tokio::test]
async fn a_request_refused_before_any_document_reads_asks_nothing() {
    let env = Env::memory(SERVER_LIMIT).await;
    let scope = publish(
        &env.side,
        "unasked",
        "production",
        vec![counting("unasked.one", 1)],
    )
    .await;
    let counts = Counts::refusing(&[]);
    for (path, status) in [
        (verify_path(&scope, "?since_seconds=1"), 422),
        (verify_path("scope_unknown", ""), 404),
        (verify_path(&scope, "?observation_id=unasked.missing"), 404),
    ] {
        let answer = admitted(&env, &counts, &path).await;
        assert_eq!(answer.status, status, "{path}: {}", body(&answer));
    }
    assert_eq!(counts.seen(), (0, 0, 0));
}

/// The document refused ends the check with the refusal, unread: the scope's health records were
/// read and their permit given back; the Observation's capture was never read.
#[tokio::test]
async fn a_refused_document_ends_the_check_and_is_never_read() {
    let env = Env::memory(SERVER_LIMIT).await;
    let scope = publish(
        &env.side,
        "refused",
        "production",
        vec![counting("refused.one", 1)],
    )
    .await;
    let counts = Counts::refusing(&[2]);
    let answer = admitted(&env, &counts, &verify_path(&scope, "")).await;
    assert_eq!(answer.status, 429);
    assert_eq!(
        body(&answer),
        json!({"detail": {"code": "document_refused", "message": "Document 2 was refused."}})
    );
    assert_eq!(counts.seen(), (2, 1, 0));
    assert!(
        !env.reader
            .asked()
            .iter()
            .any(|read| naming("refused.one")(read)),
        "the capture was never read"
    );
}

/// A refusal stops the documents still running: the two captures admitted before it, their reads
/// held, are dropped with their permits, never given back as ended runs, and the Observations after
/// the refused one are never asked for.
#[tokio::test]
async fn a_refusal_drops_the_permits_of_the_documents_still_running() {
    let env = Env::memory(SERVER_LIMIT).await;
    let ids = ids("running", 6);
    let observations = ids.iter().map(|id| counting(id, 1)).collect();
    let scope = publish(&env.side, "running", "production", observations).await;
    env.reader.reset();
    for id in &ids {
        env.reader.when(naming(id), Action::Hold, None);
    }
    // The health records, two captures held, the third capture refused.
    let counts = Counts::refusing(&[4]);
    let answer = admitted(&env, &counts, &verify_path(&scope, "")).await;
    assert_eq!(answer.status, 429);
    assert_eq!(counts.seen(), (4, 1, 2));
    assert_eq!(counts.held.load(Ordering::SeqCst), 0);
    assert_eq!(env.reader.active(), 0, "the held reads were dropped");
}

/// The wait for admission is the check's time, not the document's: a document's 60 seconds count
/// from its admission, as Python's `run_query_document` starts its deadline inside the gate. The
/// capture's admission waits 8 seconds and its four statements take 14 each: 56 of its 60
/// seconds, 64 in all, within the check's 90. On a paused clock.
#[tokio::test(start_paused = true)]
async fn the_wait_for_admission_is_not_the_document_s_time() {
    let env = Env::memory(Duration::from_secs(120)).await;
    let scope = publish(
        &env.side,
        "waited",
        "production",
        vec![counting("waited.one", 1)],
    )
    .await;
    env.reader.when(
        naming("waited.one"),
        Action::Delay(Duration::from_secs(14)),
        None,
    );
    let counts = Arc::new(Counts {
        late: vec![(2, Duration::from_secs(8))],
        ..Counts::default()
    });
    let started = tokio::time::Instant::now();
    let answer = admitted(&env, &counts, &verify_path(&scope, "")).await;
    let took = started.elapsed();
    assert_eq!(answer.status, 200, "{}", body(&answer));
    assert_eq!(counts.seen(), (3, 3, 0));
    assert_eq!(counts.held.load(Ordering::SeqCst), 0);
    let statements = env
        .reader
        .asked()
        .iter()
        .filter(|read| naming("waited.one")(read))
        .count();
    assert_eq!(statements, 4, "the capture's statements");
    assert!(took >= Duration::from_secs(64), "{took:?}");
    assert!(took < Duration::from_secs(65), "{took:?}");
}

/// A document admitted after the check's deadline gives its permit back unread, and the check
/// answers 504, as Python's whole-check timeout does. The server lets a request run 60 seconds,
/// so the check has 59; the capture is admitted a tenth of a second after them, before the
/// route's own stop. On a paused clock.
#[tokio::test(start_paused = true)]
async fn a_document_admitted_after_the_check_s_deadline_gives_its_permit_back_unread() {
    let env = Env::memory(SERVER_LIMIT).await;
    let scope = publish(
        &env.side,
        "late",
        "production",
        vec![counting("late.one", 1)],
    )
    .await;
    let counts = Arc::new(Counts {
        late: vec![(2, Duration::from_millis(59_100))],
        ..Counts::default()
    });
    let answer = admitted(&env, &counts, &verify_path(&scope, "")).await;
    assert_eq!(answer.status, 504, "{}", body(&answer));
    assert_eq!(body(&answer), json!({"detail": TIMED_OUT}));
    assert_eq!(counts.seen(), (2, 2, 0));
    assert_eq!(counts.held.load(Ordering::SeqCst), 0);
    assert!(
        !env.reader
            .asked()
            .iter()
            .any(|read| naming("late.one")(read)),
        "the capture was never read"
    );
}

/// A document still reading when the check's time runs out stops with the check: the route
/// answers 504 a moment after the check's 59 seconds, and the capture, admitted after an 8-second
/// wait with its read held, drops its permit, never given back as an ended run. Its own 59
/// seconds, counted from its admission, would have run 8 seconds longer. On a paused clock.
#[tokio::test(start_paused = true)]
async fn a_document_still_reading_when_the_check_s_time_runs_out_drops_its_permit() {
    let env = Env::memory(SERVER_LIMIT).await;
    let scope = publish(
        &env.side,
        "overrun",
        "production",
        vec![counting("overrun.one", 1)],
    )
    .await;
    env.reader.when(naming("overrun.one"), Action::Hold, None);
    let counts = Arc::new(Counts {
        late: vec![(2, Duration::from_secs(8))],
        ..Counts::default()
    });
    let answer = admitted(&env, &counts, &verify_path(&scope, "")).await;
    assert_eq!(answer.status, 504, "{}", body(&answer));
    assert_eq!(body(&answer), json!({"detail": TIMED_OUT}));
    assert_eq!(counts.seen(), (2, 1, 1));
    assert_eq!(counts.held.load(Ordering::SeqCst), 0);
    assert_eq!(env.reader.active(), 0, "the held read was dropped");
}

/// The capture's encodings reads: its first, just after its admission, and its last, after its
/// statements; the check's last two store transactions, as its declared metric's run reads none.
async fn capture_s_encodings_reads(env: &Env, scope: &str) -> [(&'static str, usize); 2] {
    env.store.disarm();
    let answer = env.get(&verify_path(scope, "")).await;
    assert_eq!(answer.status, 200, "{}", body(&answer));
    let reads = env.store.begun();
    [("first", reads - 1), ("last", reads)]
}

/// An encodings read PostgreSQL ends at the check's deadline (its `statement_timeout`), its
/// connection given back, is still a read that can't end in time. The capture's own 59 seconds,
/// counted from its admission after an 8-second wait, would run 8 seconds past the check's, so the
/// route answers 504 a moment after the check's 59 seconds, as Python's whole-check timeout does,
/// and the capture drops its permit. Its first encodings read and its last. On a paused clock.
#[tokio::test(start_paused = true)]
async fn an_encodings_read_ended_at_the_check_s_deadline_after_a_wait_answers_504() {
    let env = Env::memory(SERVER_LIMIT).await;
    let scope = publish(
        &env.side,
        "ended",
        "production",
        vec![counting("ended.one", 1)],
    )
    .await;
    for (read, at) in capture_s_encodings_reads(&env, &scope).await {
        env.store.arm([at], Hook::TimeOut);
        let counts = Arc::new(Counts {
            late: vec![(2, Duration::from_secs(8))],
            ..Counts::default()
        });
        let started = tokio::time::Instant::now();
        let answer = admitted(&env, &counts, &verify_path(&scope, "")).await;
        let took = started.elapsed();
        assert_eq!(answer.status, 504, "its {read} read: {}", body(&answer));
        assert_eq!(body(&answer), json!({"detail": TIMED_OUT}));
        assert_eq!(env.store.fired(), 1, "its {read} read");
        assert_eq!(counts.seen(), (2, 1, 1), "its {read} read");
        assert_eq!(counts.held.load(Ordering::SeqCst), 0);
        assert!(
            took > Duration::from_secs(59) && took < SERVER_LIMIT,
            "its {read} read: {took:?}"
        );
    }
}

/// Without admission a document's time is the check's: the capture's own 59 seconds end with the
/// check's, so an encodings read PostgreSQL ends at that deadline is ended by its document's
/// budget, a 502 with the budget's error, as Python's `_encodings_read` raises it, before the
/// route's stop. Its first encodings read and its last. On a paused clock.
#[tokio::test(start_paused = true)]
async fn without_admission_an_encodings_read_ended_at_the_check_s_deadline_fails_its_document() {
    let env = Env::memory(SERVER_LIMIT).await;
    let scope = publish(
        &env.side,
        "alone",
        "production",
        vec![counting("alone.one", 1)],
    )
    .await;
    for (read, at) in capture_s_encodings_reads(&env, &scope).await {
        env.store.arm([at], Hook::TimeOut);
        let started = tokio::time::Instant::now();
        let answer = env.get(&verify_path(&scope, "")).await;
        let took = started.elapsed();
        assert_eq!(answer.status, 502, "its {read} read: {}", body(&answer));
        let detail = &body(&answer)["detail"];
        assert_eq!(detail["code"], "telemetry_query_failed");
        assert_eq!(
            detail["message"],
            format!(
                "Capture query failed for observation 'alone.one': {}",
                time_budget_error(59.0)
            )
        );
        assert_eq!(env.store.fired(), 1, "its {read} read");
        assert_eq!(took, Duration::from_secs(59), "its {read} read");
    }
}

/// A document whose read fails gives its permit back before the check answers: a read refused for
/// capacity (503) and a failed read (502).
#[tokio::test]
async fn a_document_whose_read_fails_gives_its_permit_back() {
    let env = Env::memory(SERVER_LIMIT).await;
    let scope = publish(
        &env.side,
        "failing",
        "production",
        vec![counting("failing.one", 1)],
    )
    .await;
    for (failure, status) in [
        (
            QueryReadError::server(Some(202), "Too many simultaneous queries. Maximum: 100."),
            503,
        ),
        (
            QueryReadError::other("OperationalError", "connection reset by peer"),
            502,
        ),
    ] {
        env.reader.reset();
        env.reader.when(
            naming("failing.one"),
            Action::DelayThenFail(Duration::ZERO, failure),
            None,
        );
        let counts = Counts::refusing(&[]);
        let answer = admitted(&env, &counts, &verify_path(&scope, "")).await;
        assert_eq!(answer.status, status, "{}", body(&answer));
        assert_eq!(counts.seen(), (2, 2, 0), "{status}");
    }
}
