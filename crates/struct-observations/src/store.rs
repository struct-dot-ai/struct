//! The encodings one installation has published, kept in memory: a [`Lookup`] backed by a store.
//! The installation's PostgreSQL store answers the same lookup from its `observation_encodings`
//! table (`SELECT encoding_id, definition_json FROM observation_encodings WHERE encoding_id =
//! ANY($1)`, IDs as lowercase hex, in the installation's schema); this one serves tests, and a
//! consumer whose definitions are given when it starts.

use std::collections::HashMap;
use std::sync::{PoisonError, RwLock};

use struct_observation_codec::Definition;

use crate::definitions::{Lookup, LookupFailed};

/// Encodings by ID, as canonical text.
#[derive(Default)]
pub struct MemoryEncodings {
    by_id: RwLock<HashMap<[u8; 32], String>>,
}

impl MemoryEncodings {
    pub fn new() -> Self {
        Self::default()
    }

    /// Store one definition's canonical text under its encoding ID (the SHA-256 of its canonical
    /// form), and return the ID. `Err` when it is not a definition.
    pub fn insert(&self, text: &str) -> Result<[u8; 32], String> {
        let id = Definition::from_json(text.as_bytes())
            .map_err(|error| format!("not a definition: {error}"))?
            .encoding_id();
        self.by_id
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, text.to_string());
        Ok(id)
    }

    /// How many encodings are stored.
    pub fn len(&self) -> usize {
        self.by_id
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Lookup for MemoryEncodings {
    async fn lookup(&self, ids: &[[u8; 32]]) -> Result<Vec<([u8; 32], String)>, LookupFailed> {
        let by_id = self.by_id.read().unwrap_or_else(PoisonError::into_inner);
        Ok(ids
            .iter()
            .filter_map(|id| Some((*id, by_id.get(id)?.clone())))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definitions::Definitions;

    const ONE_INT: &str = r#"{"version":1,"kind":"event","definition_id":"def_one","output_id":"out_one","event_name":"observed","severity":"INFO","fields":[{"name":"status","type":"int"}],"static":[]}"#;
    const COUNTER: &str = r#"{"version":1,"kind":"metric","instrument":"counter","name":"refunds.settled","unit":"","temporality":"delta","monotonic":true,"fields":[],"static":[]}"#;

    #[tokio::test]
    async fn the_consumer_reads_what_the_store_holds_and_only_that() {
        let store = MemoryEncodings::new();
        let one = store.insert(ONE_INT).unwrap();
        let counter = store.insert(COUNTER).unwrap();
        assert_eq!(store.len(), 2);
        assert!(store.insert("{").is_err());
        let unknown = [7u8; 32];
        let definitions = Definitions::new(store);
        let found = definitions.resolve(&[one, unknown, counter]).await.unwrap();
        assert!(matches!(
            found.get(&one).map(|d| d.as_ref()),
            Some(Definition::Event(_))
        ));
        assert!(matches!(
            found.get(&counter).map(|d| d.as_ref()),
            Some(Definition::Metric(_))
        ));
        assert!(
            !found.contains_key(&unknown),
            "an ID the store lacks is unknown"
        );
    }

    #[tokio::test]
    async fn a_definition_stored_later_is_found_then() {
        let store = MemoryEncodings::new();
        let later = Definition::from_json(ONE_INT.as_bytes())
            .unwrap()
            .encoding_id();
        assert!(store.lookup(&[later]).await.unwrap().is_empty());
        store.insert(ONE_INT).unwrap();
        assert_eq!(store.lookup(&[later]).await.unwrap()[0].0, later);
    }
}
