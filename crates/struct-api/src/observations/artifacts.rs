//! The artifact build: each committed publication becomes a verified `struct-config/1` package
//! that SDKs download, and its definitions' encodings are stored for the Observation consumer.
//!
//! A publication writes build work in its own transaction (the outbox). A builder leases one entry
//! at a time, rebuilds the revision's records from the scope's history (the newest checkpoint, then
//! every change), writes the package (each definition, then each Observation and overlay, one JSON
//! record a line, gzip), checks it, and stores it with its encodings in one transaction. Then it
//! moves the scope's ready pointer forward, never back. A build that fails keeps its lease until it
//! expires and is tried again; one that never finishes never makes a package ready.
//!
//! The server runs the builder after each publication commits and on a timer
//! ([`Builder::sweep`]), in place of the hosted service's worker.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Duration;

use chrono::Duration as Span;
use flate2::write::GzEncoder;
use flate2::{Compression, GzBuilder};
use ring::digest;
use serde_json::Value;
use tokio::sync::{Mutex, OwnedMutexGuard};

use super::encoding::{
    derive_encodings, hex, snapshot_block, DEFINITION_PREFIX, ENCODING_KEY, MAX_RECORD_BYTES,
};
use super::model::{ArtifactRow, OutboxRow};
use super::store::{ObservationStore, StoreError};

/// How long a builder holds an entry.
pub const BUILD_LEASE: Duration = Duration::from_secs(120);
/// The longest one build may run.
pub const BUILD_TIMEOUT: Duration = Duration::from_secs(90);
/// A checkpoint every this many revisions, so a build seldom replays long history.
pub const CHECKPOINT_INTERVAL: i64 = 100;
/// History records a build reads at a time.
const HISTORY_PAGE: i64 = 500;
/// The SDK's limits on a package.
pub const MAX_COMPRESSED_BYTES: usize = 256 * 1024 * 1024;
pub const MAX_DECODED_BYTES: usize = 1024 * 1024 * 1024;
pub const MAX_OBSERVATIONS: usize = 10_000;
pub const MAX_OVERLAYS: usize = 100_000;
pub const FORMAT: &str = "struct-config/1";

/// Why a build failed. Nothing was made ready.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildError(pub String);

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<StoreError> for BuildError {
    fn from(error: StoreError) -> Self {
        BuildError(error.to_string())
    }
}

fn refuse<T>(reason: &str) -> Result<T, BuildError> {
    Err(BuildError(reason.to_owned()))
}

/// The build slot, shared with the blocking work of a build so the slot stays taken until that
/// work ends, also when the build timed out and its future is gone.
type Slot = Arc<OwnedMutexGuard<()>>;

/// Run CPU-bound build work (encoding, compression, verification) on a blocking thread, inside the
/// caller's span.
async fn blocking<T: Send + 'static>(
    slot: &Slot,
    work: impl FnOnce() -> Result<T, BuildError> + Send + 'static,
) -> Result<T, BuildError> {
    let slot = slot.clone();
    crate::logging::spawn_blocking_in_span(move || {
        let _slot = slot;
        work()
    })
    .await
    .map_err(|error| BuildError(format!("build work stopped: {error}")))?
}

/// A package being written: each record one line of JSON, gzip as it goes, its decoded digest.
struct SnapshotWriter {
    gzip: GzEncoder<Vec<u8>>,
    decoded_bytes: usize,
    digest: digest::Context,
}

impl SnapshotWriter {
    fn new() -> Self {
        Self {
            gzip: GzBuilder::new()
                .mtime(0)
                .write(Vec::new(), Compression::new(6)),
            decoded_bytes: 0,
            digest: digest::Context::new(&digest::SHA256),
        }
    }

    fn add(&mut self, line: &[u8]) -> Result<(), BuildError> {
        if line.len() > MAX_RECORD_BYTES {
            return refuse("Snapshot record exceeds the SDK limit");
        }
        let size = line.len() + 1;
        if self.decoded_bytes + size > MAX_DECODED_BYTES {
            return refuse("Snapshot exceeds the SDK decoded limit");
        }
        self.decoded_bytes += size;
        for chunk in [line, b"\n"] {
            self.digest.update(chunk);
            self.gzip
                .write_all(chunk)
                .map_err(|error| BuildError(error.to_string()))?;
        }
        if self.gzip.get_ref().len() > MAX_COMPRESSED_BYTES {
            return refuse("Snapshot exceeds the SDK compressed limit");
        }
        Ok(())
    }

    /// One record per definition, with its `encodings` block when it has one and it fits.
    fn definitions(
        &mut self,
        artifacts: &[String],
        blocks: Option<&[Option<String>]>,
    ) -> Result<(), BuildError> {
        for (index, artifact) in artifacts.iter().enumerate() {
            let mut line = format!("{DEFINITION_PREFIX}{artifact}");
            if let Some(Some(block)) = blocks.and_then(|blocks| blocks.get(index)) {
                // An event's encoding is optional to every SDK, so a block that would not fit is
                // left out. A block with metric encodings always fits: publication refuses a
                // definition whose record would not. `<`: the closing brace takes one more byte.
                if line.len() + ENCODING_KEY.len() + block.len() < MAX_RECORD_BYTES {
                    line.push_str(ENCODING_KEY);
                    line.push_str(block);
                }
            }
            line.push('}');
            self.add(line.as_bytes())?;
        }
        Ok(())
    }

    /// The Observation and overlay records, without authoring descriptions.
    fn records(&mut self, records: &[Value]) -> Result<(), BuildError> {
        for row in records {
            let mut wire = row.clone();
            if let Some(object) = wire.as_object_mut() {
                object.remove("description");
                if row.get("kind").and_then(Value::as_str) == Some("observation") {
                    if let Some(Value::Array(members)) = object.get_mut("memberships") {
                        for member in members.iter_mut() {
                            if let Some(member) = member.as_object_mut() {
                                member.remove("description");
                            }
                        }
                    }
                }
            }
            let line = serde_json::to_vec(&wire).map_err(|error| BuildError(error.to_string()))?;
            self.add(&line)?;
        }
        Ok(())
    }

    fn finish(self) -> Result<(Vec<u8>, usize, String), BuildError> {
        let payload = self
            .gzip
            .finish()
            .map_err(|error| BuildError(error.to_string()))?;
        if payload.len() > MAX_COMPRESSED_BYTES {
            return refuse("Snapshot exceeds the SDK compressed limit");
        }
        Ok((
            payload,
            self.decoded_bytes,
            hex(self.digest.finish().as_ref()),
        ))
    }
}

/// Check a stored package against what was built: its sizes and digests, and that every line is a
/// record SDKs read, within their limits, naming only definitions it carries.
pub fn verify_package(artifact: &ArtifactRow, decoded_digest: &str) -> Result<(), BuildError> {
    let Some(payload) = &artifact.payload else {
        return refuse("Stored artifact has no payload");
    };
    if artifact.kind != "full" || artifact.base_artifact_id.is_some() || artifact.format != FORMAT {
        return refuse("Artifact scope or kind mismatch");
    }
    if payload.len() as i64 != artifact.compressed_bytes
        || hex(digest::digest(&digest::SHA256, payload).as_ref()) != artifact.payload_sha256
    {
        return refuse("Stored artifact differs from its descriptor");
    }
    let mut decoded = Vec::new();
    flate2::read::GzDecoder::new(payload.as_slice())
        .take(MAX_DECODED_BYTES as u64 + 1)
        .read_to_end(&mut decoded)
        .map_err(|error| BuildError(format!("Stored artifact is not gzip: {error}")))?;
    if decoded.len() as i64 != artifact.decoded_bytes
        || hex(digest::digest(&digest::SHA256, &decoded).as_ref()) != decoded_digest
    {
        return refuse("Stored artifact differs from its publication history");
    }
    let mut definitions = std::collections::HashSet::new();
    let (mut observations, mut overlays) = (0usize, 0usize);
    for line in decoded
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let record: Value = serde_json::from_slice(line)
            .map_err(|_| BuildError("A package record is not JSON".into()))?;
        match record.get("kind").and_then(Value::as_str) {
            Some("definition") => {
                let id = record
                    .pointer("/artifact/definition_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| BuildError("A definition record has no ID".into()))?;
                definitions.insert(id.to_owned());
            }
            Some("observation") => {
                observations += 1;
                for member in record
                    .get("memberships")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let id = member
                        .get("definitionId")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if !definitions.contains(id) {
                        return refuse("A membership names a definition the package lacks");
                    }
                }
            }
            Some("overlay") => overlays += 1,
            _ => return refuse("A package record has an unknown kind"),
        }
    }
    if observations > MAX_OBSERVATIONS || overlays > MAX_OVERLAYS {
        return refuse("History exceeds the SDK record count limits");
    }
    Ok(())
}

/// The builder of one process: one build at a time.
#[derive(Clone)]
pub struct Builder {
    store: Arc<dyn ObservationStore>,
    slot: Arc<Mutex<()>>,
    /// Whether packages carry each definition's `encodings` block, which SDKs need to send native
    /// Observation batches. Encodings are stored either way.
    snapshot_encodings: bool,
}

impl Builder {
    pub fn new(store: Arc<dyn ObservationStore>, snapshot_encodings: bool) -> Self {
        Self {
            store,
            slot: Arc::new(Mutex::new(())),
            snapshot_encodings,
        }
    }

    /// Build one leased entry. `false` when this process is already building or nothing waits.
    pub async fn build_next(&self) -> bool {
        let Ok(slot) = self.slot.clone().try_lock_owned() else {
            return false;
        };
        let slot: Slot = Arc::new(slot);
        let entry = match self.claim().await {
            Ok(Some(entry)) => entry,
            Ok(None) => return false,
            Err(error) => {
                tracing::warn!(%error, "could not claim Observation build work");
                return false;
            }
        };
        match tokio::time::timeout(BUILD_TIMEOUT, self.build(&entry, &slot)).await {
            Ok(Ok(artifact)) => {
                tracing::info!(
                    target: "struct_api::observations",
                    scope_id = %entry.scope_id,
                    revision = entry.revision,
                    artifact_id = %artifact.id,
                    "observation artifact ready"
                );
            }
            Ok(Err(error)) => {
                // The lease expires and the entry is tried again.
                tracing::error!(scope_id = %entry.scope_id, revision = entry.revision, attempts = entry.attempts, %error, "Observation artifact build failed");
            }
            Err(_) => {
                tracing::error!(scope_id = %entry.scope_id, revision = entry.revision, "Observation artifact build timed out");
            }
        }
        true
    }

    /// Build until nothing waits.
    pub async fn drain(&self) {
        while self.build_next().await {}
    }

    /// Start building in the background now.
    pub fn wake(&self) {
        let builder = self.clone();
        tokio::spawn(async move { builder.drain().await });
    }

    /// Every `every`, build whatever waits: a build that failed, or one a stopped process left.
    pub fn sweep(&self, every: Duration) -> tokio::task::JoinHandle<()> {
        let builder = self.clone();
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(every);
            loop {
                ticks.tick().await;
                builder.drain().await;
            }
        })
    }

    async fn claim(&self) -> Result<Option<OutboxRow>, StoreError> {
        let mut tx = self.store.begin().await?;
        let lease = Span::from_std(BUILD_LEASE).unwrap_or_else(|_| Span::seconds(120));
        let mut entries = tx.claim_outbox(1, lease).await?;
        tx.commit().await?;
        Ok(entries.pop())
    }

    /// The records of the entry's revision, rebuilt from history: the newest checkpoint, then
    /// every change after it, in order, by (kind, ID).
    /// The records of the configuration at `entry`'s revision: its newest checkpoint and the
    /// changes after it, replayed a page at a time, each page in a transaction of its own (the
    /// history up to a published revision never changes), so memory holds the state and a page.
    async fn records(&self, entry: &OutboxRow) -> Result<Vec<Value>, BuildError> {
        let checkpoint = {
            let mut tx = self.store.begin().await?;
            let checkpoint = tx
                .history_checkpoint(&entry.scope_id, entry.revision)
                .await?;
            tx.commit().await?;
            checkpoint
        };
        let Some(checkpoint) = checkpoint else {
            return refuse("Publication history is incomplete");
        };
        let mut current: Option<i64> = None;
        let mut records: BTreeMap<(String, String), Value> = BTreeMap::new();
        let mut counts = (0usize, 0usize);
        let check = |counts: (usize, usize), multiplier: usize| {
            if counts.0 > multiplier * MAX_OBSERVATIONS || counts.1 > multiplier * MAX_OVERLAYS {
                refuse("History exceeds the SDK record count limits")
            } else {
                Ok(())
            }
        };
        let mut after = (checkpoint, -1);
        loop {
            let page = {
                let mut tx = self.store.begin().await?;
                let page = tx
                    .history_page(
                        &entry.scope_id,
                        checkpoint,
                        entry.revision,
                        after,
                        HISTORY_PAGE,
                    )
                    .await?;
                tx.commit().await?;
                page
            };
            let Some(&(last_revision, last_sequence, _)) = page.last() else {
                break;
            };
            after = (last_revision, last_sequence);
            for (revision, _, row) in page {
                let Some(at) = current else {
                    if row != serde_json::json!({"kind": "checkpointStart"})
                        || revision > entry.revision
                    {
                        return refuse("Publication has no valid checkpoint");
                    }
                    current = Some(revision);
                    continue;
                };
                if revision != at && revision != at + 1 {
                    return refuse("Publication history is incomplete");
                }
                if revision != at {
                    check(counts, 1)?;
                }
                current = Some(revision);
                let Some(kind) = row.get("kind").and_then(Value::as_str) else {
                    return refuse("History record has no kind");
                };
                let removed = matches!(kind, "removeObservation" | "removeOverlay");
                let record_kind = match kind {
                    "removeObservation" | "observation" => "observation",
                    "removeOverlay" | "overlay" => "overlay",
                    _ => return refuse("Unknown publication history record"),
                };
                let identity_key = if record_kind == "observation" {
                    "observationId"
                } else {
                    "overlayId"
                };
                let Some(identifier) = row
                    .get(identity_key)
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                else {
                    return refuse("History record has no identity");
                };
                let key = (record_kind.to_owned(), identifier.to_owned());
                let count = if record_kind == "observation" {
                    &mut counts.0
                } else {
                    &mut counts.1
                };
                if removed {
                    if records.remove(&key).is_none() {
                        return refuse("History removes a missing record");
                    }
                    *count -= 1;
                } else {
                    if !records.contains_key(&key) {
                        *count += 1;
                    }
                    records.insert(key, row);
                }
                // A revision can replace every identity, adding new records before removals.
                check(counts, 2)?;
            }
        }
        if current != Some(entry.revision) {
            return refuse("Publication history is incomplete");
        }
        check(counts, 1)?;
        Ok(records.into_values().collect())
    }

    async fn build(&self, entry: &OutboxRow, slot: &Slot) -> Result<ArtifactRow, BuildError> {
        let (publication, scope) = {
            let mut tx = self.store.begin().await?;
            let publication = tx.publication(&entry.scope_id, entry.revision).await?;
            let scope = tx.scope(&entry.scope_id).await?;
            tx.commit().await?;
            (publication, scope)
        };
        if publication.is_none_or(|p| p.id != entry.publication_id) {
            return refuse("Outbox has no matching publication");
        }
        let Some(scope) = scope.filter(|s| s.head_revision >= entry.revision) else {
            return refuse("Publication has no matching scope head");
        };
        let records = self.records(entry).await?;
        let ids: Vec<String> = records
            .iter()
            .filter(|row| row.get("kind").and_then(Value::as_str) == Some("observation"))
            .flat_map(|row| {
                row.get("memberships")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|m| {
                        m.get("definitionId")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        // Refuse oversize definitions before reading them, by the SDK's limits.
        let mut size = 0usize;
        for batch in ids.chunks(64) {
            let sizes = {
                let mut tx = self.store.begin().await?;
                let sizes = tx.definition_sizes(batch).await?;
                tx.commit().await?;
                sizes
            };
            if sizes.len() != batch.len() {
                return refuse("Publication references a missing definition");
            }
            for value in sizes.values() {
                let value = *value as usize;
                if value + DEFINITION_PREFIX.len() + 1 > MAX_RECORD_BYTES {
                    return refuse("Definition exceeds the SDK record limit");
                }
                size += value + DEFINITION_PREFIX.len() + 2;
            }
            if size > MAX_DECODED_BYTES {
                return refuse("Definitions exceed the SDK decoded limit");
            }
        }
        let mut writer = SnapshotWriter::new();
        let mut encodings: BTreeMap<String, String> = BTreeMap::new();
        for batch in ids.chunks(64) {
            let mut rows = {
                let mut tx = self.store.begin().await?;
                let rows = tx.definitions(batch).await?;
                tx.commit().await?;
                rows
            };
            rows.sort_by(|a, b| a.id.cmp(&b.id));
            let artifacts: Vec<String> = rows.into_iter().map(|row| row.artifact_json).collect();
            let snapshot_encodings = self.snapshot_encodings;
            let (returned, found) = blocking(slot, move || {
                let mut blocks = Vec::with_capacity(artifacts.len());
                let mut found = Vec::new();
                for artifact in &artifacts {
                    let items = derive_encodings(artifact);
                    blocks.push((!items.is_empty()).then(|| snapshot_block(&items)));
                    found.extend(
                        items
                            .into_iter()
                            .map(|item| (item.encoding.id, item.encoding.canonical)),
                    );
                }
                writer.definitions(&artifacts, snapshot_encodings.then_some(blocks.as_slice()))?;
                Ok((writer, found))
            })
            .await?;
            writer = returned;
            for (id, canonical) in found {
                encodings.entry(id).or_insert(canonical);
            }
        }
        let (records, payload, decoded_bytes, decoded_digest, payload_sha256) =
            blocking(slot, move || {
                writer.records(&records)?;
                let (payload, decoded_bytes, decoded_digest) = writer.finish()?;
                let payload_sha256 = hex(digest::digest(&digest::SHA256, &payload).as_ref());
                Ok((
                    records,
                    payload,
                    decoded_bytes,
                    decoded_digest,
                    payload_sha256,
                ))
            })
            .await?;
        let artifact = ArtifactRow {
            id: format!("artifact_{}", uuid::Uuid::new_v4().simple()),
            scope_id: scope.id.clone(),
            scope_incarnation: scope.incarnation.clone(),
            format: FORMAT.into(),
            kind: "full".into(),
            revision: entry.revision,
            base_artifact_id: None,
            compressed_bytes: payload.len() as i64,
            decoded_bytes: decoded_bytes as i64,
            payload_sha256,
            blob_key: None,
            payload: Some(payload),
            created_at: scope.updated_at,
        };
        let (artifact, decoded_digest) = blocking(slot, move || {
            verify_package(&artifact, &decoded_digest)?;
            Ok((artifact, decoded_digest))
        })
        .await?;
        // Encodings commit with the package row, before anything can download it.
        let encodings: Vec<(String, String)> = encodings.into_iter().collect();
        let stored = {
            let mut tx = self.store.begin().await?;
            let stored = tx.create_artifact(artifact, &encodings).await?;
            tx.commit().await?;
            stored.artifact
        };
        if stored.revision != entry.revision {
            return refuse("Stored artifact revision mismatch");
        }
        // Read back, also when another builder stored the package first.
        let retrieved = {
            let mut tx = self.store.begin().await?;
            let retrieved = tx.artifact(&stored.id, true).await?;
            tx.commit().await?;
            retrieved
        };
        let Some(retrieved) = retrieved else {
            return refuse("Stored artifact is not retrievable");
        };
        let retrieved = blocking(slot, move || {
            verify_package(&retrieved, &decoded_digest)?;
            Ok(retrieved)
        })
        .await?;
        let mut tx = self.store.begin().await?;
        if entry.revision % CHECKPOINT_INTERVAL == 0 {
            tx.create_checkpoint(&entry.scope_id, entry.revision, &records)
                .await?;
        }
        tx.finish_artifact_build(entry, &stored.id).await?;
        tx.commit().await?;
        Ok(retrieved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_package_reads_back_and_its_records_hold_no_descriptions() {
        let mut writer = SnapshotWriter::new();
        writer
            .definitions(
                &[r#"{"definition_id":"def_1"}"#.to_owned()],
                Some(&[Some("[]".to_owned())]),
            )
            .unwrap();
        writer
            .records(&[
                serde_json::json!({"kind": "observation", "observationId": "a", "description": "x",
                "memberships": [{"definitionId": "def_1", "description": "y"}]}),
            ])
            .unwrap();
        let (payload, decoded, digest_text) = writer.finish().unwrap();
        let mut text = String::new();
        flate2::read::GzDecoder::new(payload.as_slice())
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(
            text,
            "{\"kind\":\"definition\",\"artifact\":{\"definition_id\":\"def_1\"},\"encodings\":[]}\n{\"kind\":\"observation\",\"memberships\":[{\"definitionId\":\"def_1\"}],\"observationId\":\"a\"}\n"
        );
        let artifact = ArtifactRow {
            id: "artifact_1".into(),
            scope_id: "s".into(),
            scope_incarnation: "i".into(),
            format: FORMAT.into(),
            kind: "full".into(),
            revision: 1,
            base_artifact_id: None,
            compressed_bytes: payload.len() as i64,
            decoded_bytes: decoded as i64,
            payload_sha256: hex(digest::digest(&digest::SHA256, &payload).as_ref()),
            blob_key: None,
            payload: Some(payload),
            created_at: chrono::Utc::now(),
        };
        verify_package(&artifact, &digest_text).unwrap();
        assert!(verify_package(&artifact, "0").is_err());
    }
}
