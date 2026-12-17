//! Definitions by encoding ID, read through a [`Lookup`] with a read-through cache in front.
//!
//! A definition never changes (its ID is the SHA-256 of its canonical text), so it is cached
//! until evicted; an ID the lookup does not have is not cached, so it costs a lookup each time.
//! Every definition a lookup answers is parsed and its hash checked against the ID asked for: a
//! mismatch is a failed lookup, never "not found". Stored definitions describe events, metrics or
//! spans. The codec's built-in event definitions (health and the preview coverage receipt) and
//! self-metric definitions belong to every batch and are never looked up.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock};

use struct_observation_codec::format2::{health, metrics};
use struct_observation_codec::Definition;

use crate::settings;

/// The codec's built-in event and self-metric definitions, shared by every batch.
static BUILT_IN: LazyLock<Vec<Arc<Definition>>> = LazyLock::new(|| {
    health::all()
        .into_iter()
        .map(|definition| Definition::Event(definition.clone()))
        .chain(metrics::all().iter().cloned().map(Definition::Metric))
        .map(Arc::new)
        .collect()
});

/// The codec's built-in definition with this ID, if it is one.
pub fn built_in(id: &[u8; 32]) -> Option<Arc<Definition>> {
    BUILT_IN
        .iter()
        .find(|definition| definition.encoding_id() == *id)
        .cloned()
}

/// A lookup that could not be answered. Systemic, never the batch's fault: the consumer waits and
/// retries, and refuses nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookupFailed(pub String);

impl std::fmt::Display for LookupFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "definition lookup failed: {}", self.0)
    }
}

/// Where stored definitions are read: a store of the encodings published for this installation.
pub trait Lookup: Send + Sync {
    /// Among `ids`, the definitions stored, as canonical text. An ID left out is not stored.
    fn lookup(
        &self,
        ids: &[[u8; 32]],
    ) -> impl Future<Output = Result<Vec<([u8; 32], String)>, LookupFailed>> + Send;
}

/// One answered definition, checked: asked for, parsed, and hashing to its ID. `answerer` names
/// who answered, for the error.
pub fn check(
    asked: &[[u8; 32]],
    id: [u8; 32],
    text: &str,
    answerer: &str,
) -> Result<Arc<Definition>, LookupFailed> {
    if !asked.contains(&id) {
        return Err(LookupFailed(format!(
            "{answerer} answered an ID not asked for"
        )));
    }
    let definition = Definition::from_json(text.as_bytes())
        .map_err(|error| LookupFailed(format!("a stored definition: {error}")))?;
    if definition.encoding_id() != id {
        return Err(LookupFailed(
            "a stored definition does not hash to its ID".into(),
        ));
    }
    Ok(Arc::new(definition))
}

/// The read-through cache in front of a [`Lookup`].
pub struct Definitions<L> {
    lookup: L,
    cache: moka::sync::Cache<[u8; 32], Arc<Definition>>,
}

impl<L: Lookup> Definitions<L> {
    pub fn new(lookup: L) -> Self {
        Self {
            lookup,
            cache: moka::sync::Cache::new(settings::DEFINITION_CACHE_ENTRIES),
        }
    }

    /// Every definition among `ids` that is built in or stored. One lookup at most, for the IDs
    /// the cache misses; none when it misses nothing.
    pub async fn resolve(
        &self,
        ids: &[[u8; 32]],
    ) -> Result<HashMap<[u8; 32], Arc<Definition>>, LookupFailed> {
        let mut definitions = HashMap::new();
        let mut misses: Vec<[u8; 32]> = Vec::new();
        for id in ids {
            if definitions.contains_key(id) || misses.contains(id) {
                continue;
            }
            if let Some(definition) = built_in(id) {
                definitions.insert(*id, definition);
                continue;
            }
            match self.cache.get(id) {
                Some(definition) => {
                    definitions.insert(*id, definition);
                }
                None => misses.push(*id),
            }
        }
        if !misses.is_empty() {
            for (id, text) in self.lookup.lookup(&misses).await? {
                let definition = check(&misses, id, &text, "the lookup")?;
                self.cache.insert(id, definition.clone());
                definitions.insert(id, definition);
            }
        }
        Ok(definitions)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use struct_observation_codec::format2::preview;

    use super::*;

    pub const ONE_INT: &str = r#"{"version":1,"kind":"event","definition_id":"def_one","output_id":"out_one","event_name":"observed","severity":"INFO","fields":[{"name":"status","type":"int"}],"static":[]}"#;

    struct Fake {
        calls: AtomicUsize,
        asked: Mutex<Vec<Vec<[u8; 32]>>>,
        answer: Result<Vec<([u8; 32], String)>, LookupFailed>,
    }

    impl Lookup for Fake {
        async fn lookup(&self, ids: &[[u8; 32]]) -> Result<Vec<([u8; 32], String)>, LookupFailed> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.asked.lock().unwrap().push(ids.to_vec());
            // Like a store: only what was asked for.
            self.answer.clone().map(|found| {
                found
                    .into_iter()
                    .filter(|(id, _)| ids.contains(id))
                    .collect()
            })
        }
    }

    fn fake(answer: Result<Vec<([u8; 32], String)>, LookupFailed>) -> Fake {
        Fake {
            calls: AtomicUsize::new(0),
            asked: Mutex::new(Vec::new()),
            answer,
        }
    }

    #[tokio::test]
    async fn a_definition_is_read_once_and_an_unknown_id_every_time() {
        let one = Definition::from_json(ONE_INT.as_bytes()).unwrap();
        let known = one.encoding_id();
        let unknown = [7u8; 32];
        let definitions = Definitions::new(fake(Ok(vec![(known, ONE_INT.to_string())])));
        let first = definitions.resolve(&[known, unknown, known]).await.unwrap();
        assert!(first.contains_key(&known));
        assert!(!first.contains_key(&unknown));
        // The known ID is cached; the unknown one is asked for again, alone.
        definitions.resolve(&[known, unknown]).await.unwrap();
        assert_eq!(
            *definitions.lookup.asked.lock().unwrap(),
            vec![vec![known, unknown], vec![unknown]]
        );
        // All cached: no lookup at all.
        definitions.resolve(&[known]).await.unwrap();
        assert_eq!(definitions.lookup.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn built_in_definitions_are_never_asked_for() {
        let condition = health::condition().encoding_id();
        let representative_id = health::representative_id().encoding_id();
        let receipt = preview::receipt().encoding_id();
        let refused = metrics::named("struct.capture.refused")
            .unwrap()
            .encoding_id();
        let definitions = Definitions::new(fake(Ok(Vec::new())));
        let resolved = definitions
            .resolve(&[condition, representative_id, receipt, refused])
            .await
            .unwrap();
        for event in [condition, representative_id, receipt] {
            assert!(matches!(
                resolved.get(&event).map(|d| d.as_ref()),
                Some(Definition::Event(_))
            ));
        }
        assert!(matches!(
            resolved.get(&refused).map(|d| d.as_ref()),
            Some(Definition::Metric(_))
        ));
        assert_eq!(definitions.lookup.calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_definition_that_does_not_hash_to_its_id_is_a_failed_lookup() {
        let asked = [9u8; 32];
        let definitions = Definitions::new(fake(Ok(vec![(asked, ONE_INT.to_string())])));
        assert!(definitions.resolve(&[asked]).await.is_err());
        // Nothing was cached from it.
        assert!(definitions.cache.get(&asked).is_none());
    }

    #[tokio::test]
    async fn a_failed_lookup_is_returned_and_retried() {
        let definitions = Definitions::new(fake(Err(LookupFailed("down".into()))));
        assert_eq!(
            definitions.resolve(&[[1; 32]]).await.unwrap_err(),
            LookupFailed("down".into())
        );
        assert!(definitions.resolve(&[[1; 32]]).await.is_err());
        assert_eq!(definitions.lookup.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn an_answer_is_checked_against_what_was_asked() {
        let one = Definition::from_json(ONE_INT.as_bytes()).unwrap();
        let id = one.encoding_id();
        assert!(check(&[id], id, ONE_INT, "the lookup").is_ok());
        assert_eq!(
            check(&[], id, ONE_INT, "the lookup").unwrap_err().0,
            "the lookup answered an ID not asked for"
        );
        assert!(check(&[id], id, "{", "the lookup").is_err());
    }
}
