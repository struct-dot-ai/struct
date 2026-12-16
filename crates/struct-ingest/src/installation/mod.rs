//! One installation: a key is valid or not.
//!
//! [`Installation`] is the [`Admission`] for a single installation of Struct. There is nobody to
//! tell apart: a request that carries one of the installation's ingest keys is admitted as `()`,
//! any other key gets `401`, and a key store that cannot answer gets the retryable `503`, never
//! `401`, so an outage never looks like a bad key. Nothing is refused for its volume: there is
//! no usage block and no `429`. The limits that protect the process (the declared and decoded
//! body sizes, gzip, the requests in flight) are the pipeline's and apply as they always do.
//!
//! The keys come from a [`KeyCheck`]: [`InMemoryKeys`] here, or the installation's database.
//! Compact Observation batches decode against a [`DefinitionStore<()>`](DefinitionStore):
//! [`InMemoryDefinitions`] here, or the database the definitions are published to.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    pin::Pin,
    sync::{Arc, RwLock},
    time::Duration,
};

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};
use struct_observation_codec::{EncodingDefinition, InvalidDefinition};
use tokio::time::Instant;
use tracing::{error, warn};

use crate::admission::{signed_prefix, Admission, KeyUsage, Screened};
use crate::limits::service_unavailable;
use crate::observations::{DefinitionFuture, DefinitionStore};
use crate::LOG_TARGET;

#[cfg(test)]
mod tests;

/// The longest a key check may take before the request gets the retryable `503`.
pub const KEY_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

pub type KeyCheckFuture<'a> = Pin<Box<dyn Future<Output = Result<bool, String>> + Send + 'a>>;

/// Where an installation's ingest keys are kept.
pub trait KeyCheck: Send + Sync + 'static {
    /// Whether `key` is one of the installation's active ingest keys, or an error when the store
    /// cannot say. The pipeline gives it at most [`KEY_CHECK_TIMEOUT`]. A store that reads a
    /// database on every call should keep what it read for a while: this is asked once per
    /// request.
    fn check<'a>(&'a self, key: &'a str) -> KeyCheckFuture<'a>;
}

/// An installation's ingest keys in memory, held as their SHA-256 hashes.
#[derive(Debug, Default)]
pub struct InMemoryKeys {
    hashes: RwLock<HashSet<[u8; 32]>>,
}

fn hash(key: &str) -> [u8; 32] {
    Sha256::digest(key.as_bytes()).into()
}

impl InMemoryKeys {
    pub fn new<K: AsRef<str>>(keys: impl IntoIterator<Item = K>) -> Self {
        Self {
            hashes: RwLock::new(keys.into_iter().map(|key| hash(key.as_ref())).collect()),
        }
    }

    /// Accept `key` from now on.
    pub fn add(&self, key: &str) {
        self.hashes.write().unwrap().insert(hash(key));
    }

    /// Refuse `key` from now on; whether it was accepted before.
    pub fn remove(&self, key: &str) -> bool {
        self.hashes.write().unwrap().remove(&hash(key))
    }

    pub fn len(&self) -> usize {
        self.hashes.read().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl KeyCheck for InMemoryKeys {
    fn check<'a>(&'a self, key: &'a str) -> KeyCheckFuture<'a> {
        let valid = self.hashes.read().unwrap().contains(&hash(key));
        Box::pin(async move { Ok(valid) })
    }
}

/// The admission for one installation: its ingest keys, and nothing else.
pub struct Installation {
    keys: Arc<dyn KeyCheck>,
    usage: KeyUsage,
}

impl Installation {
    pub fn new(keys: Arc<dyn KeyCheck>) -> Self {
        Self {
            keys,
            usage: KeyUsage::default(),
        }
    }
}

/// Only the scheme of a signed key, even if malformed; at most 8 bytes otherwise.
fn key_for_logs(key: &str) -> &str {
    signed_prefix(key).unwrap_or_else(|| &key[..key.floor_char_boundary(8)])
}

impl Admission for Installation {
    type Admitted = ();
    type Held = ();

    /// Every key goes on to the permit: a key check may wait on a database, and nothing that
    /// waits runs before the permit.
    async fn screen(&self, _key: Option<&str>) -> Screened<()> {
        Screened::Pass(())
    }

    async fn after_permit(&self, _held: ()) -> Result<(), Response> {
        Ok(())
    }

    async fn admit(&self, key: &str) -> Result<(), Response> {
        let checked = tokio::time::timeout(KEY_CHECK_TIMEOUT, self.keys.check(key))
            .await
            .unwrap_or_else(|_| {
                Err(format!(
                    "Key check timed out after {} s",
                    KEY_CHECK_TIMEOUT.as_secs()
                ))
            });
        if let Ok(valid) = checked {
            self.usage.record(key, valid);
        }
        match checked {
            Ok(true) => Ok(()),
            Ok(false) => {
                warn!(
                    target: LOG_TARGET,
                    api_key_prefix = key_for_logs(key),
                    error = "Not one of this installation's ingest keys",
                    "Auth failed"
                );
                Err((StatusCode::UNAUTHORIZED, "Invalid API key").into_response())
            }
            Err(e) => {
                error!(
                    target: LOG_TARGET,
                    api_key_prefix = key_for_logs(key),
                    error = %e,
                    "API key could not be checked"
                );
                Err(service_unavailable("API key could not be checked; retry"))
            }
        }
    }

    fn report_totals(&self) {
        self.usage.report();
    }
}

/// Encoding definitions in memory, by encoding ID: what compact Observation batches decode
/// against when nothing else stores them.
#[derive(Debug, Default)]
pub struct InMemoryDefinitions {
    /// Encoding ID (lowercase hex) → the definition's canonical JSON.
    by_id: RwLock<HashMap<String, String>>,
}

impl InMemoryDefinitions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep the definition `json` describes, under the encoding ID its canonical JSON hashes to,
    /// and return that ID.
    pub fn add(&self, json: &[u8]) -> Result<String, InvalidDefinition> {
        let definition = EncodingDefinition::from_json(json)?;
        let id = definition.encoding_id_hex();
        let canonical = String::from_utf8_lossy(definition.canonical_bytes()).into_owned();
        self.by_id.write().unwrap().insert(id.clone(), canonical);
        Ok(id)
    }

    pub fn len(&self) -> usize {
        self.by_id.read().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl DefinitionStore<()> for InMemoryDefinitions {
    /// Every ID at once, stopping after the answer that takes the text past `max_bytes`, as the
    /// trait asks. Memory never runs out of time, so `deadline` is not consulted.
    fn lookup<'a>(
        &'a self,
        _sender: &'a (),
        encoding_ids: &'a [String],
        max_bytes: usize,
        _deadline: Instant,
        found: &'a mut Vec<Option<String>>,
    ) -> DefinitionFuture<'a, ()> {
        let by_id = self.by_id.read().unwrap();
        let mut bytes = 0usize;
        for encoding_id in encoding_ids {
            if bytes > max_bytes {
                break;
            }
            let text = by_id.get(encoding_id).cloned();
            bytes = bytes.saturating_add(text.as_ref().map_or(0, String::len));
            found.push(text);
        }
        Box::pin(async { Ok(()) })
    }

    fn source(&self) -> &'static str {
        "memory"
    }
}
