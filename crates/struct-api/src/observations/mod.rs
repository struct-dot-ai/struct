//! Observations for one installation: SIL drafts, their publication, the configuration SDKs pull,
//! and the encodings the Observation consumer reads. `OBSERVATIONS.md`, beside this crate's
//! manifest, lists each route, its credentials and its storage requirements.
//!
//! - [`service::Observations`] holds the store, the compile and publication slots, and the
//!   [`artifacts::Builder`] that builds each publication's configuration.
//! - [`store::ObservationStore`] is where the state lives; [`memory::MemoryObservations`] keeps it
//!   in memory, and `struct-store` keeps it in PostgreSQL.
//! - The rules themselves are plain functions: [`drafts`] (a draft's structure and operations),
//!   [`configuration`] (what a draft makes of the published state), [`definitions`] (stored
//!   definitions read back), [`encoding`] (the encodings of a compiled definition).

pub mod archive;
pub mod artifacts;
pub mod catalog;
pub mod compiler;
pub mod configuration;
pub mod definitions;
pub mod delivery;
pub mod diff;
pub mod drafts;
pub mod encoding;
pub mod error;
mod go_publication;
pub mod guide;
pub mod history;
pub mod listing;
pub mod memory;
pub mod model;
pub mod preview;
pub mod preview_status;
pub mod publication;
pub mod request;
pub mod restriction;
mod ruby_preview;
pub mod runtime;
pub mod service;
pub mod store;
pub mod telemetry;
pub mod verify;

pub use error::{Failure, ObservationError};
pub use go_publication::GoPreparedPublication;
pub use memory::MemoryObservations;
pub use ruby_preview::RubyPreview;
pub use service::{Observations, ObservationsConfig};
pub use store::{ArtifactBlobReader, ObservationStore, ObservationTx, StoreError};

/// The stored encoding definitions among `ids` (32-byte encoding IDs), as canonical text: what the
/// Observation consumer reads to decode a batch. An ID left out is not stored.
pub async fn encodings_by_id(
    store: &dyn ObservationStore,
    ids: &[[u8; 32]],
) -> Result<Vec<([u8; 32], String)>, StoreError> {
    let by_hex: std::collections::HashMap<String, [u8; 32]> =
        ids.iter().map(|id| (encoding::hex(id), *id)).collect();
    let hexes: Vec<String> = by_hex.keys().cloned().collect();
    let mut tx = store.begin().await?;
    let found = tx.encodings(&hexes).await?;
    tx.commit().await?;
    Ok(found
        .into_iter()
        .filter_map(|(id, text)| Some((*by_hex.get(&id)?, text)))
        .collect())
}
