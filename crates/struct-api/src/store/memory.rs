//! The key store in memory: for tests, and for trying the server without PostgreSQL. Everything is
//! lost when the process stops.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use super::{
    AddGrant, GrantRecord, KeyPage, KeyQuery, KeyRecord, KeyStore, Pair, RemoveGrant, StoreError,
};
use crate::auth::{signing::SigningSecret, KeyKind};

#[derive(Default)]
struct Inner {
    keys: HashMap<String, KeyRecord>,
    grants: HashMap<String, GrantRecord>,
    signing_secret: Option<SigningSecret>,
}

/// Keys, grants and the signing secret in memory.
#[derive(Default)]
pub struct MemoryStore {
    inner: Mutex<Inner>,
    unavailable: AtomicBool,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Make every call fail until set back, as a store that cannot be reached does.
    pub fn set_unavailable(&self, unavailable: bool) {
        self.unavailable.store(unavailable, Ordering::SeqCst);
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Inner>, StoreError> {
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(StoreError("the store is unavailable".into()));
        }
        Ok(self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    /// Every stored key, for tests.
    pub fn keys(&self) -> Vec<KeyRecord> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys
            .values()
            .cloned()
            .collect()
    }

    /// Every stored grant, for tests.
    pub fn grants(&self) -> Vec<GrantRecord> {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .grants
            .values()
            .cloned()
            .collect()
    }
}

fn grants_of(inner: &Inner, key_id: &str) -> Vec<GrantRecord> {
    let mut grants: Vec<GrantRecord> = inner
        .grants
        .values()
        .filter(|g| g.key_id == key_id)
        .cloned()
        .collect();
    grants.sort_by(|a, b| a.pair.cmp(&b.pair).then_with(|| a.id.cmp(&b.id)));
    grants
}

#[async_trait]
impl KeyStore for MemoryStore {
    async fn key_by_hash(&self, key_hash: &str) -> Result<Option<KeyRecord>, StoreError> {
        Ok(self
            .lock()?
            .keys
            .values()
            .find(|key| key.key_hash == key_hash)
            .cloned())
    }

    async fn insert_key(&self, key: KeyRecord, grants: Vec<GrantRecord>) -> Result<(), StoreError> {
        let mut inner = self.lock()?;
        if inner.keys.contains_key(&key.id)
            || inner.keys.values().any(|k| k.key_hash == key.key_hash)
        {
            return Err(StoreError("a key with this id or hash is stored".into()));
        }
        for grant in grants {
            inner.grants.insert(grant.id.clone(), grant);
        }
        inner.keys.insert(key.id.clone(), key);
        Ok(())
    }

    async fn admin_key(&self) -> Result<Option<KeyRecord>, StoreError> {
        Ok(self
            .lock()?
            .keys
            .values()
            .find(|key| key.kind == KeyKind::Admin)
            .cloned())
    }

    async fn insert_admin_key_if_none(&self, key: KeyRecord) -> Result<bool, StoreError> {
        let mut inner = self.lock()?;
        if inner.keys.values().any(|k| k.kind == KeyKind::Admin) {
            return Ok(false);
        }
        inner.keys.insert(key.id.clone(), key);
        Ok(true)
    }

    async fn replace_admin_key(&self, key: KeyRecord) -> Result<(), StoreError> {
        let mut inner = self.lock()?;
        inner.keys.retain(|_, k| k.kind != KeyKind::Admin);
        inner.keys.insert(key.id.clone(), key);
        Ok(())
    }

    async fn list_keys(&self, query: &KeyQuery) -> Result<KeyPage, StoreError> {
        let inner = self.lock()?;
        let mut keys: Vec<&KeyRecord> = inner
            .keys
            .values()
            .filter(|key| query.matches(key))
            .collect();
        keys.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let total = keys.len() as u64;
        let keys = keys
            .into_iter()
            .skip(query.offset as usize)
            .take(query.limit as usize)
            .map(|key| (key.clone(), grants_of(&inner, &key.id)))
            .collect();
        Ok(KeyPage { keys, total })
    }

    async fn delete_key(&self, kind: KeyKind, key_id: &str) -> Result<bool, StoreError> {
        let mut inner = self.lock()?;
        if inner
            .keys
            .get(key_id)
            .is_none_or(|key| !key.manageable_as(kind))
        {
            return Ok(false);
        }
        inner.keys.remove(key_id);
        inner.grants.retain(|_, grant| grant.key_id != key_id);
        Ok(true)
    }

    async fn add_grant(
        &self,
        kind: KeyKind,
        key_id: &str,
        grant: GrantRecord,
        now: DateTime<Utc>,
    ) -> Result<AddGrant, StoreError> {
        let mut inner = self.lock()?;
        let Some(key) = inner.keys.get(key_id) else {
            return Ok(AddGrant::KeyNotFound);
        };
        if let Some(refusal) = key.add_grant_refusal(kind, now) {
            return Ok(refusal);
        }
        if let Some(existing) = inner
            .grants
            .values()
            .find(|g| g.key_id == key_id && g.pair == grant.pair)
        {
            return Ok(AddGrant::Granted(existing.clone()));
        }
        let grant = GrantRecord {
            key_id: key_id.to_owned(),
            ..grant
        };
        inner.grants.insert(grant.id.clone(), grant.clone());
        Ok(AddGrant::Granted(grant))
    }

    async fn remove_grant(
        &self,
        kind: KeyKind,
        key_id: &str,
        grant_id: &str,
    ) -> Result<RemoveGrant, StoreError> {
        let mut inner = self.lock()?;
        let Some(key) = inner.keys.get(key_id).filter(|key| key.manageable_as(kind)) else {
            return Ok(RemoveGrant::NotFound);
        };
        if key.reads_every_pair() {
            return Ok(RemoveGrant::TakesNoPairs);
        }
        match inner.grants.entry(grant_id.to_owned()) {
            std::collections::hash_map::Entry::Occupied(entry) if entry.get().key_id == key_id => {
                Ok(RemoveGrant::Removed(entry.remove().pair))
            }
            _ => Ok(RemoveGrant::NotFound),
        }
    }

    async fn read_permitted(
        &self,
        key_id: &str,
        pair: &Pair,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let inner = self.lock()?;
        let Some(key) = inner.keys.get(key_id).filter(|key| key.is_live(now)) else {
            return Ok(false);
        };
        if key.reads_every_pair() {
            return Ok(true);
        }
        Ok(key.reads_granted_pairs()
            && inner
                .grants
                .values()
                .any(|g| g.key_id == key_id && &g.pair == pair))
    }

    async fn signing_secret(&self) -> Result<Option<SigningSecret>, StoreError> {
        Ok(self.lock()?.signing_secret.clone())
    }

    async fn insert_signing_secret_if_none(
        &self,
        secret: SigningSecret,
    ) -> Result<bool, StoreError> {
        let mut inner = self.lock()?;
        if inner.signing_secret.is_some() {
            return Ok(false);
        }
        inner.signing_secret = Some(secret);
        Ok(true)
    }

    async fn ping(&self) -> Result<(), StoreError> {
        self.lock().map(|_| ())
    }
}
