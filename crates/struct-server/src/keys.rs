//! Ingest's key check, over the same key store the API manages keys in.
//!
//! A signed API key for this installation needs `telemetry:write`. A legacy signed ingest key
//! keeps its existing access. Both require a matching live record; an opaque API key cannot send.
//!
//! - **No store read for a made-up key.** A key whose tag does not verify is refused before the
//!   store is read, so a flood of invented keys costs PostgreSQL nothing.
//! - **Answers kept a few seconds.** Ingest asks once per request, so an answer is kept for
//!   [`KEPT_FOR`]: a revoked key keeps sending for up to that long, and a key that expires
//!   stops at its expiry, kept or not. Only the key's hash is kept.
//! - **A store that cannot answer** gives an error, which ingest answers with a retryable 503,
//!   never 401.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use struct_api::auth::keys::key_hash;
use struct_api::auth::signing::{Verifier, SIGNED_API_PREFIX};
use struct_api::auth::{KeyKind, Scope};
use struct_api::store::KeyStore;
use struct_api::time::Clock;
use struct_ingest::installation::{KeyCheck, KeyCheckFuture};

/// How long an answer about a key is kept.
pub const KEPT_FOR: Duration = Duration::from_secs(10);

/// Keys whose answers are kept at once; past it the least used are dropped and read again.
const KEPT_KEYS: u64 = 10_000;

/// What is kept about a key, by its hash.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Known {
    /// Not one of this installation's live ingest keys.
    Refused,
    /// A live ingest key, until its expiry if it has one.
    Accepted { expires_at: Option<DateTime<Utc>> },
}

/// One installation's ingest keys, read from its key store.
pub struct IngestKeys {
    store: Arc<dyn KeyStore>,
    verifier: Verifier,
    installation_id: String,
    clock: Arc<dyn Clock>,
    known: moka::sync::Cache<String, Known>,
}

impl IngestKeys {
    pub fn new(
        store: Arc<dyn KeyStore>,
        verifier: Verifier,
        installation_id: String,
        clock: Arc<dyn Clock>,
    ) -> IngestKeys {
        IngestKeys::keeping_for(store, verifier, installation_id, clock, KEPT_FOR)
    }

    /// Keys whose answers are kept for `kept_for` rather than [`KEPT_FOR`]; for tests.
    pub fn keeping_for(
        store: Arc<dyn KeyStore>,
        verifier: Verifier,
        installation_id: String,
        clock: Arc<dyn Clock>,
        kept_for: Duration,
    ) -> IngestKeys {
        IngestKeys {
            store,
            verifier,
            installation_id,
            clock,
            known: moka::sync::Cache::builder()
                .max_capacity(KEPT_KEYS)
                .time_to_live(kept_for)
                .build(),
        }
    }

    async fn accepts(&self, key: &str) -> Result<bool, String> {
        let (kind, signed) = if key.starts_with(SIGNED_API_PREFIX) {
            (
                KeyKind::Api,
                self.verifier
                    .verify_api(key)
                    .filter(|parsed| parsed.installation == self.installation_id),
            )
        } else {
            (KeyKind::Ingest, self.verifier.verify(key))
        };
        let Some(signed) = signed else {
            return Ok(false);
        };
        let hash = key_hash(key);
        let now = self.clock.now();
        let known = match self.known.get(&hash) {
            Some(known) => known,
            None => {
                let record = self
                    .store
                    .key_by_hash(&hash)
                    .await
                    .map_err(|error| error.to_string())?;
                let known = match record {
                    Some(record)
                        if record.kind == kind
                            && (kind == KeyKind::Ingest
                                || record.scopes.contains(&Scope::TelemetryWrite))
                            && record.is_live(now)
                            && record.signing_key_id.as_deref() == Some(signed.key_id) =>
                    {
                        Known::Accepted {
                            expires_at: record.expires_at,
                        }
                    }
                    _ => Known::Refused,
                };
                self.known.insert(hash, known);
                known
            }
        };
        // The time now, after any read: a key whose lookup ran past its expiry is refused.
        Ok(match known {
            Known::Refused => false,
            Known::Accepted { expires_at } => expires_at.is_none_or(|at| at > self.clock.now()),
        })
    }
}

impl KeyCheck for IngestKeys {
    fn check<'a>(&'a self, key: &'a str) -> KeyCheckFuture<'a> {
        Box::pin(self.accepts(key))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use chrono::{DateTime, Utc};
    use struct_api::auth::signing::SigningSecret;
    use struct_api::store::{
        AddGrant, GrantRecord, KeyPage, KeyQuery, KeyRecord, MemoryStore, Pair, RemoveGrant,
        StoreError,
    };
    use struct_api::time::SystemClock;

    use super::*;

    /// The in-memory store, counting reads of a key by its hash.
    struct Counting {
        inner: MemoryStore,
        reads: AtomicUsize,
    }

    #[async_trait]
    impl KeyStore for Counting {
        async fn key_by_hash(&self, key_hash: &str) -> Result<Option<KeyRecord>, StoreError> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            self.inner.key_by_hash(key_hash).await
        }
        async fn insert_key(
            &self,
            key: KeyRecord,
            grants: Vec<GrantRecord>,
        ) -> Result<(), StoreError> {
            self.inner.insert_key(key, grants).await
        }
        async fn admin_key(&self) -> Result<Option<KeyRecord>, StoreError> {
            self.inner.admin_key().await
        }
        async fn insert_admin_key_if_none(&self, key: KeyRecord) -> Result<bool, StoreError> {
            self.inner.insert_admin_key_if_none(key).await
        }
        async fn replace_admin_key(&self, key: KeyRecord) -> Result<(), StoreError> {
            self.inner.replace_admin_key(key).await
        }
        async fn list_keys(&self, query: &KeyQuery) -> Result<KeyPage, StoreError> {
            self.inner.list_keys(query).await
        }
        async fn delete_key(&self, kind: KeyKind, key_id: &str) -> Result<bool, StoreError> {
            self.inner.delete_key(kind, key_id).await
        }
        async fn add_grant(
            &self,
            kind: KeyKind,
            key_id: &str,
            grant: GrantRecord,
            now: DateTime<Utc>,
        ) -> Result<AddGrant, StoreError> {
            self.inner.add_grant(kind, key_id, grant, now).await
        }
        async fn remove_grant(
            &self,
            kind: KeyKind,
            key_id: &str,
            grant_id: &str,
        ) -> Result<RemoveGrant, StoreError> {
            self.inner.remove_grant(kind, key_id, grant_id).await
        }
        async fn read_permitted(
            &self,
            key_id: &str,
            pair: &Pair,
            now: DateTime<Utc>,
        ) -> Result<bool, StoreError> {
            self.inner.read_permitted(key_id, pair, now).await
        }
        async fn signing_secret(&self) -> Result<Option<SigningSecret>, StoreError> {
            self.inner.signing_secret().await
        }
        async fn insert_signing_secret_if_none(
            &self,
            secret: SigningSecret,
        ) -> Result<bool, StoreError> {
            self.inner.insert_signing_secret_if_none(secret).await
        }
        async fn ping(&self) -> Result<(), StoreError> {
            self.inner.ping().await
        }
    }

    fn record(key: &str, kind: KeyKind, signing_key_id: Option<&str>) -> KeyRecord {
        let now = Utc::now();
        KeyRecord {
            id: format!("id-{}", &key_hash(key)[..8]),
            kind,
            name: "a key".into(),
            description: None,
            prefix: key.chars().take(8).collect(),
            key_hash: key_hash(key),
            scopes: Vec::new(),
            signing_key_id: signing_key_id.map(str::to_string),
            reads_granted_pairs_only: false,
            observation_reads_all: false,
            issued_as_ingest: false,
            expires_at: None,
            created_by: "token:admin".into(),
            created_at: now,
            updated_at: now,
        }
    }

    fn setup() -> (Arc<Counting>, IngestKeys, SigningSecret) {
        let secret = SigningSecret::generate("k1").unwrap();
        let store = Arc::new(Counting {
            inner: MemoryStore::new(),
            reads: AtomicUsize::new(0),
        });
        let keys = IngestKeys::new(
            store.clone(),
            Verifier::new([secret.clone()]),
            "local".into(),
            Arc::new(SystemClock),
        );
        (store, keys, secret)
    }

    #[tokio::test]
    async fn a_stored_signed_ingest_key_is_accepted_and_kept() {
        let (store, keys, secret) = setup();
        let key = secret.mint("local", None).unwrap();
        store
            .insert_key(record(&key, KeyKind::Ingest, Some("k1")), Vec::new())
            .await
            .unwrap();
        assert_eq!(keys.accepts(&key).await, Ok(true));
        assert_eq!(keys.accepts(&key).await, Ok(true));
        assert_eq!(store.reads.load(Ordering::SeqCst), 1, "the answer is kept");
    }

    #[tokio::test]
    async fn signed_api_keys_need_a_matching_live_scoped_record() {
        let (store, keys, signer) = setup();
        let write = [Scope::TelemetryWrite].as_slice();
        let read = [Scope::ObservationsRead].as_slice();
        for (kind, id, scopes, expired, expected) in [
            (KeyKind::Api, Some("k1"), write, false, true),
            (KeyKind::Api, Some("k1"), &Scope::RUNTIME, false, true),
            (KeyKind::Api, Some("k1"), read, false, false),
            (KeyKind::Api, Some("k2"), write, false, false),
            (KeyKind::Api, None, write, false, false),
            (KeyKind::Api, Some("k1"), write, true, false),
            (KeyKind::Ingest, Some("k1"), &[], false, false),
        ] {
            let key = signer.mint_api("local", None).unwrap();
            let row = KeyRecord {
                scopes: scopes.to_vec(),
                expires_at: expired.then(Utc::now),
                ..record(&key, kind, id)
            };
            store.insert_key(row, vec![]).await.unwrap();
            assert_eq!(keys.accepts(&key).await, Ok(expected));
        }
        let opaque = struct_api::auth::keys::new_api_key();
        let row = KeyRecord {
            scopes: vec![Scope::TelemetryWrite],
            ..record(&opaque, KeyKind::Api, None)
        };
        store.insert_key(row, vec![]).await.unwrap();
        assert_eq!(keys.accepts(&opaque).await, Ok(false));
    }

    #[tokio::test]
    async fn a_key_the_installation_never_signed_costs_no_read() {
        let (store, keys, signer) = setup();
        let other = SigningSecret::generate("k1")
            .unwrap()
            .mint("local", None)
            .unwrap();
        let foreign = signer.mint_api("other", None).unwrap();
        let forged = signer
            .mint("local", None)
            .unwrap()
            .replacen("pk-v2.", SIGNED_API_PREFIX, 1);
        for key in [
            other.as_str(),
            &foreign,
            &forged,
            "sk-v1.bad",
            "pk-anything",
            "sk-not-an-ingest-key",
            "",
        ] {
            assert_eq!(keys.accepts(key).await, Ok(false));
        }
        assert_eq!(store.reads.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn signed_but_not_stored_or_not_live_is_refused() {
        let (store, keys, secret) = setup();
        let unknown = secret.mint("local", None).unwrap();
        assert_eq!(keys.accepts(&unknown).await, Ok(false));

        let expired = secret.mint("local", None).unwrap();
        store
            .insert_key(
                KeyRecord {
                    expires_at: Some(Utc::now() - chrono::Duration::seconds(1)),
                    ..record(&expired, KeyKind::Ingest, Some("k1"))
                },
                Vec::new(),
            )
            .await
            .unwrap();
        assert_eq!(keys.accepts(&expired).await, Ok(false));

        // A record that is not an ingest key signed with this secret.
        let wrong_secret = secret.mint("local", None).unwrap();
        store
            .insert_key(
                record(&wrong_secret, KeyKind::Ingest, Some("k2")),
                Vec::new(),
            )
            .await
            .unwrap();
        assert_eq!(keys.accepts(&wrong_secret).await, Ok(false));
    }

    #[tokio::test]
    async fn an_accepted_key_stops_at_its_expiry_even_while_kept() {
        let (store, keys, secret) = setup();
        let key = secret.mint("local", None).unwrap();
        store
            .insert_key(
                KeyRecord {
                    expires_at: Some(Utc::now() + chrono::Duration::milliseconds(300)),
                    ..record(&key, KeyKind::Ingest, Some("k1"))
                },
                Vec::new(),
            )
            .await
            .unwrap();
        assert_eq!(keys.accepts(&key).await, Ok(true));
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(keys.accepts(&key).await, Ok(false));
        assert_eq!(store.reads.load(Ordering::SeqCst), 1);
    }

    /// A clock that stands still until moved, and a store whose reads move it: a lookup that
    /// takes long.
    struct Stepping(std::sync::Mutex<DateTime<Utc>>);

    impl Clock for Stepping {
        fn now(&self) -> DateTime<Utc> {
            *self.0.lock().unwrap()
        }
    }

    #[tokio::test]
    async fn a_key_that_expires_while_its_lookup_runs_is_refused() {
        let secret = SigningSecret::generate("k1").unwrap();
        let start = Utc::now();
        let clock = Arc::new(Stepping(std::sync::Mutex::new(start)));
        struct SlowStore {
            inner: MemoryStore,
            clock: Arc<Stepping>,
        }
        #[async_trait]
        impl KeyStore for SlowStore {
            async fn key_by_hash(&self, key_hash: &str) -> Result<Option<KeyRecord>, StoreError> {
                // The read takes two seconds, by the clock.
                {
                    let mut now = self.clock.0.lock().unwrap();
                    *now += chrono::Duration::seconds(2);
                }
                self.inner.key_by_hash(key_hash).await
            }
            async fn insert_key(
                &self,
                key: KeyRecord,
                grants: Vec<GrantRecord>,
            ) -> Result<(), StoreError> {
                self.inner.insert_key(key, grants).await
            }
            async fn admin_key(&self) -> Result<Option<KeyRecord>, StoreError> {
                self.inner.admin_key().await
            }
            async fn insert_admin_key_if_none(&self, key: KeyRecord) -> Result<bool, StoreError> {
                self.inner.insert_admin_key_if_none(key).await
            }
            async fn replace_admin_key(&self, key: KeyRecord) -> Result<(), StoreError> {
                self.inner.replace_admin_key(key).await
            }
            async fn list_keys(&self, query: &KeyQuery) -> Result<KeyPage, StoreError> {
                self.inner.list_keys(query).await
            }
            async fn delete_key(&self, kind: KeyKind, key_id: &str) -> Result<bool, StoreError> {
                self.inner.delete_key(kind, key_id).await
            }
            async fn add_grant(
                &self,
                kind: KeyKind,
                key_id: &str,
                grant: GrantRecord,
                now: DateTime<Utc>,
            ) -> Result<AddGrant, StoreError> {
                self.inner.add_grant(kind, key_id, grant, now).await
            }
            async fn remove_grant(
                &self,
                kind: KeyKind,
                key_id: &str,
                grant_id: &str,
            ) -> Result<RemoveGrant, StoreError> {
                self.inner.remove_grant(kind, key_id, grant_id).await
            }
            async fn read_permitted(
                &self,
                key_id: &str,
                pair: &Pair,
                now: DateTime<Utc>,
            ) -> Result<bool, StoreError> {
                self.inner.read_permitted(key_id, pair, now).await
            }
            async fn signing_secret(&self) -> Result<Option<SigningSecret>, StoreError> {
                self.inner.signing_secret().await
            }
            async fn insert_signing_secret_if_none(
                &self,
                secret: SigningSecret,
            ) -> Result<bool, StoreError> {
                self.inner.insert_signing_secret_if_none(secret).await
            }
            async fn ping(&self) -> Result<(), StoreError> {
                self.inner.ping().await
            }
        }
        let store = Arc::new(SlowStore {
            inner: MemoryStore::new(),
            clock: clock.clone(),
        });
        let key = secret.mint("local", None).unwrap();
        store
            .insert_key(
                KeyRecord {
                    expires_at: Some(start + chrono::Duration::seconds(1)),
                    ..record(&key, KeyKind::Ingest, Some("k1"))
                },
                Vec::new(),
            )
            .await
            .unwrap();
        let keys = IngestKeys::new(store, Verifier::new([secret]), "local".into(), clock);
        // Live when the lookup began, expired by the time it answered.
        assert_eq!(keys.accepts(&key).await, Ok(false));
    }

    #[tokio::test]
    async fn a_revoked_key_stops_once_its_kept_answer_runs_out() {
        let secret = SigningSecret::generate("k1").unwrap();
        let store = Arc::new(MemoryStore::new());
        let keys = IngestKeys::keeping_for(
            store.clone(),
            Verifier::new([secret.clone()]),
            "local".into(),
            Arc::new(SystemClock),
            Duration::from_millis(200),
        );
        let key = secret.mint("local", None).unwrap();
        let record = record(&key, KeyKind::Ingest, Some("k1"));
        store.insert_key(record.clone(), Vec::new()).await.unwrap();
        assert_eq!(keys.accepts(&key).await, Ok(true));
        assert!(store.delete_key(KeyKind::Ingest, &record.id).await.unwrap());
        // Still kept a moment, then read again and refused.
        assert_eq!(keys.accepts(&key).await, Ok(true));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(keys.accepts(&key).await, Ok(false));
    }

    #[tokio::test]
    async fn a_store_that_cannot_answer_is_an_error_not_a_refusal() {
        let (store, keys, secret) = setup();
        let key = secret.mint("local", None).unwrap();
        store.inner.set_unavailable(true);
        assert!(keys.accepts(&key).await.is_err());
        // Nothing was kept: once the store answers, the key is read again.
        store.inner.set_unavailable(false);
        store
            .insert_key(record(&key, KeyKind::Ingest, Some("k1")), Vec::new())
            .await
            .unwrap();
        assert_eq!(keys.accepts(&key).await, Ok(true));
    }
}
