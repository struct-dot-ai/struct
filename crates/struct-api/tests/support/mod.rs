//! A key store the tests steer: it holds key lookups until released, panics on them, holds the
//! first administrator-key insert, and counts calls. Everything else is the in-memory store.

#![allow(dead_code)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use struct_api::auth::signing::SigningSecret;
use struct_api::auth::KeyKind;
use struct_api::store::{
    AddGrant, GrantRecord, KeyPage, KeyQuery, KeyRecord, KeyStore, MemoryStore, Pair, RemoveGrant,
    StoreError,
};
use tokio::sync::Notify;

#[derive(Default)]
pub struct ControlledStore {
    pub inner: MemoryStore,
    /// While set, a key lookup waits for `release`.
    pub hold_lookups: AtomicBool,
    /// Notified when a key lookup starts waiting.
    pub lookup_held: Notify,
    /// While set, a key lookup panics.
    pub panic_lookups: AtomicBool,
    /// While set, the first administrator-key insert waits for `release`.
    pub hold_first_admin_insert: AtomicBool,
    /// Notified when that insert starts waiting.
    pub admin_insert_held: Notify,
    /// Wakes whatever waits.
    pub release: Notify,
    pub lookups: AtomicUsize,
    pub writes: AtomicUsize,
}

impl ControlledStore {
    pub fn lookups(&self) -> usize {
        self.lookups.load(Ordering::SeqCst)
    }

    pub fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }

    /// Stop holding, and wake everything held.
    pub fn release_all(&self) {
        self.hold_lookups.store(false, Ordering::SeqCst);
        self.hold_first_admin_insert.store(false, Ordering::SeqCst);
        self.release.notify_waiters();
    }

    fn wrote(&self) {
        self.writes.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl KeyStore for ControlledStore {
    async fn key_by_hash(&self, key_hash: &str) -> Result<Option<KeyRecord>, StoreError> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        if self.panic_lookups.load(Ordering::SeqCst) {
            panic!("the controlled store panics on a key lookup");
        }
        if self.hold_lookups.load(Ordering::SeqCst) {
            let released = self.release.notified();
            self.lookup_held.notify_one();
            released.await;
        }
        self.inner.key_by_hash(key_hash).await
    }

    async fn insert_key(&self, key: KeyRecord, grants: Vec<GrantRecord>) -> Result<(), StoreError> {
        self.wrote();
        self.inner.insert_key(key, grants).await
    }

    async fn admin_key(&self) -> Result<Option<KeyRecord>, StoreError> {
        self.inner.admin_key().await
    }

    async fn insert_admin_key_if_none(&self, key: KeyRecord) -> Result<bool, StoreError> {
        if self.hold_first_admin_insert.swap(false, Ordering::SeqCst) {
            let released = self.release.notified();
            self.admin_insert_held.notify_one();
            released.await;
        }
        self.wrote();
        self.inner.insert_admin_key_if_none(key).await
    }

    async fn replace_admin_key(&self, key: KeyRecord) -> Result<(), StoreError> {
        self.wrote();
        self.inner.replace_admin_key(key).await
    }

    async fn list_keys(&self, query: &KeyQuery) -> Result<KeyPage, StoreError> {
        self.inner.list_keys(query).await
    }

    async fn delete_key(&self, kind: KeyKind, key_id: &str) -> Result<bool, StoreError> {
        self.wrote();
        self.inner.delete_key(kind, key_id).await
    }

    async fn add_grant(
        &self,
        kind: KeyKind,
        key_id: &str,
        grant: GrantRecord,
        now: DateTime<Utc>,
    ) -> Result<AddGrant, StoreError> {
        self.wrote();
        self.inner.add_grant(kind, key_id, grant, now).await
    }

    async fn remove_grant(
        &self,
        kind: KeyKind,
        key_id: &str,
        grant_id: &str,
    ) -> Result<RemoveGrant, StoreError> {
        self.wrote();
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
