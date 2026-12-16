//! Readiness: `GET /readyz` answers 200 only while every role in this process is serving and what
//! they need answers; `GET /healthz` answers 200 while the process runs.
//!
//! - **Roles.** Each role in the process is `starting` until it serves, `serving`, then `stopping`
//!   once a stop begins. The process is ready only while every one of them is serving.
//! - **Checks.** PostgreSQL must answer a ping, when a role in the process reads keys from it, the
//!   collector must accept a connection, when ingest runs here without Kafka, and the brokers must
//!   answer with a topic's metadata, when ingest writes to Kafka, each within a second.
//! - **Stopping.** From the moment a stop begins `/readyz` answers 503, so a load balancer stops
//!   sending before the listeners close.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use struct_api::store::KeyStore;

use crate::kafka::KafkaQueue;

/// How long one check may take.
const CHECK_TIMEOUT: Duration = Duration::from_secs(1);

/// Where a role is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoleState {
    Starting,
    Serving,
    Stopping,
}

impl RoleState {
    fn name(self) -> &'static str {
        match self {
            RoleState::Starting => "starting",
            RoleState::Serving => "serving",
            RoleState::Stopping => "stopping",
        }
    }
}

struct Inner {
    roles: Mutex<BTreeMap<&'static str, RoleState>>,
    stopping: AtomicBool,
    keys: Option<Arc<dyn KeyStore>>,
    /// The collector's host and port, when ingest runs here without Kafka.
    collector: Option<(String, u16)>,
    /// Ingest's producer, when ingest writes to Kafka.
    kafka: Option<Arc<KafkaQueue>>,
}

/// The process's readiness, shared by the routes and the roles.
#[derive(Clone)]
pub struct Readiness(Arc<Inner>);

/// What one look found.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub ready: bool,
    pub body: Value,
}

impl Readiness {
    pub fn new(
        keys: Option<Arc<dyn KeyStore>>,
        collector: Option<(String, u16)>,
        kafka: Option<Arc<KafkaQueue>>,
    ) -> Readiness {
        Readiness(Arc::new(Inner {
            roles: Mutex::new(BTreeMap::new()),
            stopping: AtomicBool::new(false),
            keys,
            collector,
            kafka,
        }))
    }

    pub fn set(&self, role: &'static str, state: RoleState) {
        self.0
            .roles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(role, state);
    }

    /// A stop has begun: every role is stopping, and the process is no longer ready.
    pub fn stopping(&self) {
        self.0.stopping.store(true, Ordering::SeqCst);
        let mut roles = self.0.roles.lock().unwrap_or_else(PoisonError::into_inner);
        for state in roles.values_mut() {
            *state = RoleState::Stopping;
        }
    }

    pub fn is_stopping(&self) -> bool {
        self.0.stopping.load(Ordering::SeqCst)
    }

    /// Look at every role and check every store, now.
    pub async fn report(&self) -> Report {
        let roles: BTreeMap<&'static str, RoleState> = self
            .0
            .roles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut ready = !self.is_stopping()
            && !roles.is_empty()
            && roles.values().all(|state| *state == RoleState::Serving);
        let mut checks = Map::new();
        if let Some(keys) = &self.0.keys {
            let answered = matches!(
                tokio::time::timeout(CHECK_TIMEOUT, keys.ping()).await,
                Ok(Ok(()))
            );
            ready &= answered;
            checks.insert("postgres".into(), Value::from(outcome(answered)));
        }
        if let Some((host, port)) = &self.0.collector {
            let answered = matches!(
                tokio::time::timeout(
                    CHECK_TIMEOUT,
                    tokio::net::TcpStream::connect((host.as_str(), *port))
                )
                .await,
                Ok(Ok(_))
            );
            ready &= answered;
            checks.insert("collector".into(), Value::from(outcome(answered)));
        }
        if let Some(kafka) = &self.0.kafka {
            let answered = matches!(
                tokio::time::timeout(CHECK_TIMEOUT, kafka.answers(CHECK_TIMEOUT)).await,
                Ok(true)
            );
            ready &= answered;
            checks.insert("kafka".into(), Value::from(outcome(answered)));
        }
        // Read again after the checks: a stop that began while they ran makes the answer 503.
        let stopping = self.is_stopping();
        ready &= !stopping;
        let status = if stopping {
            "stopping"
        } else if ready {
            "ready"
        } else {
            "not_ready"
        };
        let roles: Map<String, Value> = roles
            .into_iter()
            .map(|(role, state)| (role.to_string(), Value::from(state.name())))
            .collect();
        Report {
            ready,
            body: json!({ "status": status, "roles": roles, "checks": checks }),
        }
    }

    /// `/readyz` and `/healthz`, for a listener's router.
    pub fn routes(&self) -> Router {
        Router::new()
            .route("/readyz", get(ready))
            .route("/healthz", get(live))
            .with_state(self.clone())
    }
}

fn outcome(answered: bool) -> &'static str {
    if answered {
        "ok"
    } else {
        "unavailable"
    }
}

async fn ready(State(readiness): State<Readiness>) -> Response {
    let report = readiness.report().await;
    let status = if report.ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, Json(report.body)).into_response()
}

async fn live() -> Response {
    Json(json!({ "status": "ok" })).into_response()
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Utc};
    use struct_api::auth::signing::SigningSecret;
    use struct_api::auth::KeyKind;
    use struct_api::store::{
        AddGrant, GrantRecord, KeyPage, KeyQuery, KeyRecord, MemoryStore, Pair, RemoveGrant,
        StoreError,
    };

    use super::*;

    #[tokio::test]
    async fn ready_only_while_every_role_serves_and_the_store_answers() {
        let store = Arc::new(MemoryStore::new());
        let readiness = Readiness::new(Some(store.clone()), None, None);
        assert!(!readiness.report().await.ready, "no role yet");
        readiness.set("api", RoleState::Serving);
        readiness.set("ingest", RoleState::Starting);
        let report = readiness.report().await;
        assert!(!report.ready);
        assert_eq!(report.body["status"], "not_ready");
        assert_eq!(report.body["roles"]["ingest"], "starting");
        readiness.set("ingest", RoleState::Serving);
        let report = readiness.report().await;
        assert!(report.ready);
        assert_eq!(
            report.body,
            json!({
                "status": "ready",
                "roles": { "api": "serving", "ingest": "serving" },
                "checks": { "postgres": "ok" }
            })
        );
        store.set_unavailable(true);
        let report = readiness.report().await;
        assert!(!report.ready);
        assert_eq!(report.body["checks"]["postgres"], "unavailable");
        store.set_unavailable(false);
        readiness.stopping();
        let report = readiness.report().await;
        assert!(!report.ready);
        assert_eq!(report.body["status"], "stopping");
        assert_eq!(report.body["roles"]["api"], "stopping");
    }

    /// The in-memory store, whose ping waits until it is let go.
    struct SlowPing {
        inner: MemoryStore,
        go: tokio::sync::Notify,
        waiting: tokio::sync::Notify,
    }

    #[async_trait::async_trait]
    impl KeyStore for SlowPing {
        async fn key_by_hash(&self, h: &str) -> Result<Option<KeyRecord>, StoreError> {
            self.inner.key_by_hash(h).await
        }
        async fn insert_key(&self, k: KeyRecord, g: Vec<GrantRecord>) -> Result<(), StoreError> {
            self.inner.insert_key(k, g).await
        }
        async fn admin_key(&self) -> Result<Option<KeyRecord>, StoreError> {
            self.inner.admin_key().await
        }
        async fn insert_admin_key_if_none(&self, k: KeyRecord) -> Result<bool, StoreError> {
            self.inner.insert_admin_key_if_none(k).await
        }
        async fn replace_admin_key(&self, k: KeyRecord) -> Result<(), StoreError> {
            self.inner.replace_admin_key(k).await
        }
        async fn list_keys(&self, q: &KeyQuery) -> Result<KeyPage, StoreError> {
            self.inner.list_keys(q).await
        }
        async fn delete_key(&self, k: KeyKind, id: &str) -> Result<bool, StoreError> {
            self.inner.delete_key(k, id).await
        }
        async fn add_grant(
            &self,
            k: KeyKind,
            id: &str,
            g: GrantRecord,
            now: DateTime<Utc>,
        ) -> Result<AddGrant, StoreError> {
            self.inner.add_grant(k, id, g, now).await
        }
        async fn remove_grant(
            &self,
            k: KeyKind,
            id: &str,
            g: &str,
        ) -> Result<RemoveGrant, StoreError> {
            self.inner.remove_grant(k, id, g).await
        }
        async fn read_permitted(
            &self,
            id: &str,
            p: &Pair,
            now: DateTime<Utc>,
        ) -> Result<bool, StoreError> {
            self.inner.read_permitted(id, p, now).await
        }
        async fn signing_secret(&self) -> Result<Option<SigningSecret>, StoreError> {
            self.inner.signing_secret().await
        }
        async fn insert_signing_secret_if_none(
            &self,
            s: SigningSecret,
        ) -> Result<bool, StoreError> {
            self.inner.insert_signing_secret_if_none(s).await
        }
        async fn ping(&self) -> Result<(), StoreError> {
            self.waiting.notify_one();
            self.go.notified().await;
            self.inner.ping().await
        }
    }

    #[tokio::test]
    async fn a_stop_that_begins_during_the_checks_makes_the_answer_503() {
        let store = Arc::new(SlowPing {
            inner: MemoryStore::new(),
            go: tokio::sync::Notify::new(),
            waiting: tokio::sync::Notify::new(),
        });
        let readiness = Readiness::new(Some(store.clone()), None, None);
        readiness.set("api", RoleState::Serving);
        let report = tokio::spawn({
            let readiness = readiness.clone();
            async move { readiness.report().await }
        });
        // The ping is in progress: the stop begins, then the ping answers.
        store.waiting.notified().await;
        readiness.stopping();
        store.go.notify_one();
        let report = report.await.unwrap();
        assert!(!report.ready);
        assert_eq!(report.body["status"], "stopping");
    }

    #[tokio::test]
    async fn the_collector_must_accept_a_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let readiness = Readiness::new(None, Some(("127.0.0.1".into(), port)), None);
        readiness.set("ingest", RoleState::Serving);
        assert!(readiness.report().await.ready);
        drop(listener);
        let report = readiness.report().await;
        assert!(!report.ready);
        assert_eq!(report.body["checks"]["collector"], "unavailable");
    }
}
