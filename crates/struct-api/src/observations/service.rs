//! Drafts and the reads of scopes, Observations and definitions.
//!
//! A draft is immutable and changes nothing SDKs read. Publishing it ([`super::publication`]) repeats
//! every check that depends on the published state, under the scope's lock, so a draft's findings
//! are advisory. Definitions are shared across scopes: a document's definition reuses a stored ID
//! only when the stored content is exactly the same, never on a matching digest alone.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::artifacts::Builder;
use super::compiler::{self, CompileError, CompiledDocument};
use super::configuration::{self, baseline_states, Configuration};
use super::definitions::definition_content;
use super::drafts;
use super::error::{
    compiler_fault, definition_unreadable, draft_not_found, invalid_cursor, scope_not_found,
    stale_cursor, Failure, ObservationError,
};
use super::model::{
    DefinitionRow, DraftDefinition, DraftRow, DraftValidation, Observation, ObservationActor,
    ObservationDefinition, ObservationDefinitionContent, ObservationDefinitionList,
    ObservationDetail, ObservationDraft, ObservationMembership, ObservationOverlay,
    ObservationPage, ObservationPublication, ObservationRow, ObservationScope,
    ObservationScopeList, ObservationVersion, Owner, ScopeRow, Target, ValidateSilDocumentResponse,
};
use super::publication::REVIEW_PIN;
use super::request::CreateDraftRequest;
use super::restriction::DraftReview;
use super::store::{
    ArtifactBlobReader, DraftAdmission, ObservationStore, ObservationTx, StoreError,
};

fn draft_storage_error(error: StoreError) -> Failure {
    match error {
        StoreError::LockTimeout => ObservationError::new(
            503,
            "draft_busy",
            "Draft creation is busy. Retry the same request.",
        )
        .into(),
        other => other.into(),
    }
}

/// A draft carries the Observations it changes, not a whole configuration.
pub const MAX_DOCUMENT_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_PAGE_SIZE: i64 = 100;
pub const MAX_PAGE_SIZE: i64 = 500;
/// The most definitions one read returns, and Observations one page with definitions holds.
pub const MAX_DEFINITION_READS: usize = 50;
const STATE_READ_ATTEMPTS: usize = 3;

/// How the Observation services run in this process.
#[derive(Debug, Clone)]
pub struct ObservationsConfig {
    /// Compiles at once; compiling can take seconds and many times the document in memory.
    pub max_concurrent_compiles: usize,
    /// How long a caller waits for a compile slot.
    pub compile_wait: Duration,
    /// Publications at once.
    pub max_concurrent_publications: usize,
    /// How long a caller waits for a publication slot.
    pub publication_wait: Duration,
    /// The longest a publication waits for a row lock.
    pub lock_timeout_ms: u64,
    /// Build each publication's configuration right after it commits, in the background. Off in
    /// conformance tests, which build at chosen moments.
    pub build_in_background: bool,
    /// Whether built packages carry each definition's encodings, which SDKs need to send native
    /// Observation batches. The hosted service turns this on per environment; one installation
    /// sends native batches only, so it is on.
    pub snapshot_encodings: bool,
    /// Which SDK builds receive configuration.
    pub client_policy: super::runtime::ClientPolicy,
    pub go_prepared: Option<super::GoPreparedPublication>,
    pub ruby_preview: Option<super::RubyPreview>,
}

impl Default for ObservationsConfig {
    fn default() -> Self {
        Self {
            max_concurrent_compiles: 2,
            compile_wait: Duration::from_secs(30),
            max_concurrent_publications: 2,
            publication_wait: Duration::from_secs(1),
            lock_timeout_ms: 1000,
            build_in_background: true,
            snapshot_encodings: true,
            client_policy: super::runtime::ClientPolicy::standard(),
            go_prepared: None,
            ruby_preview: None,
        }
    }
}

impl ObservationsConfig {
    pub(super) fn ruby_preview_for(
        &self,
        service: &str,
        environment: &str,
    ) -> Option<&super::RubyPreview> {
        self.ruby_preview
            .as_ref()
            .filter(|rule| rule.allows_scope(service, environment))
    }
}

/// The Observation services of one installation.
pub struct Observations {
    pub(crate) store: Arc<dyn ObservationStore>,
    pub(crate) config: ObservationsConfig,
    compiles: Arc<Semaphore>,
    pub(crate) publications: Arc<Semaphore>,
    builder: Builder,
    pub(crate) recorded_runtimes: super::runtime::RecordedRuntimes,
    /// The encodings typed reads read, kept for the latest version across requests: shared with the
    /// telemetry routes' reads ([`Observations::shared_encodings`]).
    encodings: Arc<super::telemetry::Encodings>,
    /// Optional object-storage reader for Blob-backed artifacts (`blob_key IS NOT NULL`).
    pub(crate) artifact_blobs: Option<Arc<dyn ArtifactBlobReader>>,
    /// Tests' pause before each attempt to publish a preview ([`super::preview::PreviewAttemptHook`]).
    pub(crate) preview_attempt_hook: Option<super::preview::PreviewAttemptHook>,
}

/// An opaque cursor's contents: the revision it pins, the last ID shown, and when it stops being
/// good (the next overlay deadline).
#[derive(Debug, Clone, PartialEq)]
pub struct Cursor {
    pub revision: i64,
    pub after: String,
    pub valid_until: Option<DateTime<Utc>>,
}

/// A time as Python's `datetime.isoformat()` writes a UTC one: `+00:00`, microseconds only when
/// there are any.
pub(super) fn isoformat(at: &DateTime<Utc>) -> String {
    let micros = at.timestamp_subsec_micros();
    let base = at.format("%Y-%m-%dT%H:%M:%S").to_string();
    if micros == 0 {
        format!("{base}+00:00")
    } else {
        format!("{base}.{micros:06}+00:00")
    }
}

/// A JSON string as Python's `json.dumps` writes it by default: ASCII only.
fn ascii_string(text: &str) -> String {
    let mut out = String::from("\"");
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if c.is_ascii() && (c as u32) >= 0x20 => out.push(c),
            c => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
    out
}

/// An opaque cursor for one listing (a draft's diff or a scope's Observations). The hosted API writes
/// the last ID with ASCII escapes, which can pass the 2,048-character limit it then refuses.
pub fn encode_cursor(
    key: &str,
    revision: i64,
    after: &str,
    valid_until: Option<DateTime<Utc>>,
) -> String {
    let until = valid_until
        .as_ref()
        .map_or_else(|| "null".to_owned(), |at| ascii_string(&isoformat(at)));
    // The last ID is written as UTF-8, not ASCII escapes, so a cursor after the longest
    // non-ASCII Observation ID still fits the 2,048 characters a cursor may have.
    let mut after_text = String::new();
    super::definitions::write_string(after, &mut after_text);
    let text = format!(
        "{{\"v\":2,\"k\":{},\"r\":{revision},\"a\":{after_text},\"e\":{until}}}",
        ascii_string(key)
    );
    URL_SAFE_NO_PAD.encode(text.as_bytes())
}

/// The cursor's pinned revision and last ID. A cursor from another listing is refused.
pub fn decode_cursor(cursor: Option<&str>, key: &str) -> Result<Option<Cursor>, ObservationError> {
    let Some(cursor) = cursor else {
        return Ok(None);
    };
    let decoded = URL_SAFE_NO_PAD
        .decode(cursor.trim_end_matches('=').as_bytes())
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .ok_or_else(invalid_cursor)?;
    let fields = || -> Option<Cursor> {
        let object = decoded.as_object()?;
        if object.get("k")? != key {
            return None;
        }
        let revision = object.get("r")?.as_i64().filter(|r| *r >= 0)?;
        if !object.get("r")?.is_i64() && !object.get("r")?.is_u64() {
            return None;
        }
        let after = object.get("a")?.as_str()?;
        if after.is_empty()
            || after.chars().count() > 255
            || !crate::validation::exact_printable(after)
        {
            return None;
        }
        let valid_until = match object.get("e") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) if text.is_empty() => None,
            Some(Value::String(text)) => Some(
                DateTime::parse_from_rfc3339(text)
                    .ok()
                    .map(|at| at.with_timezone(&Utc))?,
            ),
            Some(_) => return None,
        };
        Some(Cursor {
            revision,
            after: after.to_owned(),
            valid_until,
        })
    };
    let cursor = fields().ok_or_else(invalid_cursor)?;
    if decoded.get("v") != Some(&json!(2)) {
        return Err(stale_cursor());
    }
    Ok(Some(cursor))
}

fn document_bytes(document: &str) -> Result<Vec<u8>, ObservationError> {
    if document.len() > MAX_DOCUMENT_BYTES {
        return Err(ObservationError::new(
            413,
            "document_too_large",
            format!("A draft's document is at most {MAX_DOCUMENT_BYTES} bytes."),
        ));
    }
    Ok(document.as_bytes().to_vec())
}

/// An API key may add Observations, and end an overlay; nothing else.
pub fn check_api_key_draft_operations(
    kinds: &[&str],
    overlay: bool,
) -> Result<(), ObservationError> {
    if !kinds.is_empty() && kinds.iter().all(|kind| *kind == "addObservation") {
        return Ok(());
    }
    if overlay && kinds == ["endOverlay"] {
        return Ok(());
    }
    Err(ObservationError::new(
        403,
        "api_key_observation_operation_not_permitted",
        "An API key may only add Observations or end an overlay.",
    ))
}

impl Observations {
    pub fn new(store: Arc<dyn ObservationStore>, config: ObservationsConfig) -> Self {
        Self {
            compiles: Arc::new(Semaphore::new(config.max_concurrent_compiles.max(1))),
            publications: Arc::new(Semaphore::new(config.max_concurrent_publications.max(1))),
            builder: Builder::new(store.clone(), config.snapshot_encodings),
            recorded_runtimes: super::runtime::RecordedRuntimes::default(),
            encodings: Arc::new(super::telemetry::Encodings::new(store.clone())),
            artifact_blobs: None,
            preview_attempt_hook: None,
            store,
            config,
        }
    }

    /// Attach an object-storage reader used to hydrate Blob-backed runtime artifacts
    /// (`blob_key IS NOT NULL`).
    pub fn with_artifact_blobs(mut self, artifact_blobs: Arc<dyn ArtifactBlobReader>) -> Self {
        self.artifact_blobs = Some(artifact_blobs);
        self
    }

    /// The installation's encodings, as typed reads read them.
    pub fn encodings(&self) -> &super::telemetry::Encodings {
        &self.encodings
    }

    /// The same encodings, to give the telemetry routes' reads
    /// ([`crate::store::telemetry::Telemetry::with_encodings`]), so every read keeps one copy of
    /// them and sees each publication's version.
    pub fn shared_encodings(&self) -> Arc<super::telemetry::Encodings> {
        self.encodings.clone()
    }

    /// What builds each publication's configuration. Start [`Builder::sweep`] once per process.
    pub fn builder(&self) -> &Builder {
        &self.builder
    }

    /// Build what waits, in the background.
    pub(crate) fn wake_builder(&self) {
        self.builder.wake();
    }

    pub fn store(&self) -> &dyn ObservationStore {
        self.store.as_ref()
    }

    pub fn store_handle(&self) -> Arc<dyn ObservationStore> {
        self.store.clone()
    }

    /// A compile slot, waiting at most `compile_wait` once every slot is taken.
    async fn compile_slot(&self) -> Result<OwnedSemaphorePermit, ObservationError> {
        let busy = || {
            ObservationError::new(
                503,
                "sil_compiler_busy",
                "The SIL compiler is busy on this server. Try again shortly.",
            )
        };
        match self.compiles.clone().try_acquire_owned() {
            Ok(permit) => Ok(permit),
            Err(_) => tokio::time::timeout(
                self.config.compile_wait,
                self.compiles.clone().acquire_owned(),
            )
            .await
            .map_err(|_| busy())?
            .map_err(|_| busy()),
        }
    }

    /// Run CPU-bound work in a compile slot on a blocking thread, inside the caller's span. The slot
    /// is held until the thread finishes, even if the caller stops waiting.
    pub(crate) async fn bounded<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, ObservationError> {
        let permit = self.compile_slot().await?;
        crate::logging::spawn_blocking_in_span(move || {
            let value = work();
            drop(permit);
            value
        })
        .await
        .map_err(|error| compiler_fault(&error.to_string()))
    }

    // ── Validation ──

    pub async fn validate(&self, document: &str) -> Result<ValidateSilDocumentResponse, Failure> {
        let bytes = document_bytes(document)?;
        let outcome = self.bounded(move || compiler::validate(&bytes)).await?;
        Ok(match outcome {
            Ok(count) => ValidateSilDocumentResponse {
                valid: true,
                observation_count: Some(count as u64),
                diagnostics: Vec::new(),
                compiler: compiler::identity(),
            },
            Err(diagnostics) => ValidateSilDocumentResponse {
                valid: false,
                observation_count: None,
                diagnostics,
                compiler: compiler::identity(),
            },
        })
    }

    pub(crate) async fn compile(
        &self,
        document: Option<&str>,
    ) -> Result<CompiledDocument, ObservationError> {
        let Some(document) = document else {
            return Ok(CompiledDocument {
                identity: compiler::identity(),
                observations: Vec::new(),
            });
        };
        let bytes = document_bytes(document)?;
        match self.bounded(move || compiler::compile(&bytes)).await? {
            Ok(compiled) => Ok(compiled),
            Err(CompileError::Refused(diagnostics)) => {
                Err(
                    ObservationError::new(422, "sil_refused", "The SIL document isn't valid.")
                        .with_diagnostics(diagnostics),
                )
            }
            Err(CompileError::Fault(cause)) => Err(compiler_fault(&cause)),
        }
    }

    // ── Drafts ──

    /// Validate the draft's SIL, register its new definitions and store it.
    pub async fn create_draft(
        &self,
        created_by: &ObservationActor,
        request: &CreateDraftRequest,
    ) -> Result<ObservationDraft, Failure> {
        let compiled = self.compile(request.document.as_deref()).await?;
        self.create_compiled_draft(created_by, request, compiled, false, None, None)
            .await
    }

    /// [`Self::create_draft`], created for `review`: the draft keeps the review's pin, with the
    /// scope's incarnation and the configuration's next deadline read in the draft's own
    /// transaction. Only a caller embedding this crate creates one; no route does.
    pub async fn create_reviewed_draft(
        &self,
        created_by: &ObservationActor,
        request: &CreateDraftRequest,
        review: &DraftReview,
    ) -> Result<ObservationDraft, Failure> {
        let compiled = self.compile(request.document.as_deref()).await?;
        self.create_compiled_draft(created_by, request, compiled, false, None, Some(review))
            .await
    }

    /// [`Self::create_draft`] with its document already compiled. `preview` is only for a
    /// preview's counting copy, the one writer of reserved preview IDs, which compiles each
    /// runtime's document on its own. With `review`, the draft is created for it
    /// ([`Self::create_reviewed_draft`]).
    pub(crate) async fn create_compiled_draft(
        &self,
        created_by: &ObservationActor,
        request: &CreateDraftRequest,
        compiled: CompiledDocument,
        preview: bool,
        preview_source_archive_version: Option<i64>,
        review: Option<&DraftReview>,
    ) -> Result<ObservationDraft, Failure> {
        let problems = drafts::structural_problems(request, &compiled.observations);
        if !problems.is_empty() {
            return Err(ObservationError::new(
                422,
                "invalid_draft",
                "The draft can't be read as written.",
            )
            .with_problems(problems)
            .into());
        }
        let mut named: Vec<&str> = compiled
            .observations
            .iter()
            .map(|o| o.id.as_str())
            .collect();
        named.extend(
            request
                .operations
                .iter()
                .filter_map(|op| op.observation_id()),
        );
        let kinds: Vec<&str> = request.operations.iter().map(|op| op.kind()).collect();
        if !preview && drafts::is_reserved(request.target.overlay_id(), &named, &kinds) {
            return Err(ObservationError::new(
                422,
                "reserved_id",
                "Overlay IDs starting preview- and Observation IDs starting observation_preview. are reserved for \
                 previews: start one with the preview command, and end one early with only an endOverlay operation.",
            )
            .into());
        }
        let listed: Vec<String> = request
            .operations
            .iter()
            .filter_map(|op| op.definition_ids())
            .flatten()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        // Before the scope exists, so a refused first draft doesn't create one. Definitions are
        // never deleted, so one found here is still there when the draft is written.
        self.require_definitions(&listed, request).await?;
        let mut tx = self.store.begin().await?;
        let admission = match tx.draft_admission().await {
            Err(error) => {
                tx.rollback().await?;
                return Err(draft_storage_error(error));
            }
            Ok(DraftAdmission::Forbidden) => {
                tx.rollback().await?;
                return Err(super::publication::forbidden().into());
            }
            Ok(admission) => admission,
        };
        let id = uuid::Uuid::new_v4().to_string();
        let incarnation = format!("scope_inc_{}", uuid::Uuid::new_v4().simple());
        let scope = match tx
            .get_or_create_scope(
                &request.service_name,
                &request.environment,
                &id,
                &incarnation,
            )
            .await
        {
            Ok(scope) => scope,
            Err(error) => {
                tx.rollback().await?;
                return Err(draft_storage_error(error));
            }
        };
        // A first scope commits on its own, unless the admission's lock must hold until the draft
        // is written too.
        if admission == DraftAdmission::Ordinary {
            tx.commit().await?;
            tx = self.store.begin().await?;
        }
        let (row, registered) = match self
            .write_draft(
                tx.as_mut(),
                &scope,
                created_by,
                request,
                &compiled,
                preview_source_archive_version,
                review,
            )
            .await
        {
            Ok(saved) => saved,
            Err(error) => {
                tx.rollback().await?;
                return Err(error);
            }
        };
        tx.commit().await.map_err(draft_storage_error)?;
        record_change("draft_created", &row, &scope, created_by, None);
        Ok(draft_view(&row, &scope, registered, None)?)
    }

    #[allow(clippy::too_many_arguments)]
    async fn write_draft(
        &self,
        tx: &mut dyn ObservationTx,
        scope: &ScopeRow,
        created_by: &ObservationActor,
        request: &CreateDraftRequest,
        compiled: &CompiledDocument,
        preview_source_archive_version: Option<i64>,
        review: Option<&DraftReview>,
    ) -> Result<(DraftRow, Vec<DraftDefinition>), Failure> {
        let (definition_ids, registered) = self.register_definitions(tx, compiled).await?;
        let overlay_id = request.target.overlay_id();
        let state = read_configuration(tx, &scope.id, overlay_id)
            .await
            .map_err(|error| match error {
                ConfigurationReadError::Store(error) => draft_storage_error(error),
                other => other.into(),
            })?;
        // A preview's counting copy keeps its source's archive state: it never moves across an
        // archive or a reopen.
        if let Some(source) = preview_source_archive_version {
            require_archive_version(source, state.archive_version)?;
        }
        let baseline = overlay_id.map(|_| state.owned(None));
        let operations = drafts::stored_operations(
            request,
            &compiled.observations,
            &definition_ids,
            &state.owned(overlay_id),
            baseline.as_ref(),
        );
        let projected = configuration::project(
            &state,
            &operations,
            overlay_id,
            request.expected_target_revision,
            request.completion.as_ref(),
            &request.dependencies,
        );
        let validation = DraftValidation {
            compiler: compiled.identity.clone(),
            validated_against_revision: state.head_revision,
            findings: projected.findings,
        };
        // Stored with the scope's archive version it was validated against, which publishing and
        // previewing it check; the draft's answer shows the validation without it.
        let mut stored_validation = serde_json::to_value(&validation).unwrap_or(Value::Null);
        let pin = match review {
            Some(review) => {
                let current = tx.scope(&scope.id).await?.ok_or_else(|| {
                    Failure::from(StoreError::Failed(format!(
                        "scope {} disappeared while a draft was created",
                        scope.id
                    )))
                })?;
                Some(review.pin(
                    &current.incarnation,
                    state.next_expiry().map(|at| isoformat(&at)),
                ))
            }
            None => None,
        };
        if let Some(fields) = stored_validation.as_object_mut() {
            fields.insert("archiveVersion".into(), Value::from(state.archive_version));
            if let Some(pin) = pin {
                fields.insert(REVIEW_PIN.into(), pin);
            }
        }
        let row = tx
            .create_draft(DraftRow {
                id: uuid::Uuid::new_v4().to_string(),
                scope_id: scope.id.clone(),
                target_kind: request.target.kind().to_owned(),
                target_overlay_id: overlay_id.map(str::to_owned),
                expected_target_revision: request.expected_target_revision,
                dependencies: serde_json::to_value(&request.dependencies)
                    .unwrap_or(Value::Array(Vec::new())),
                completion: request.completion.as_ref().map(|c| c.to_stored_json()),
                operations: Value::Array(operations.iter().map(|op| op.to_json()).collect()),
                validation: stored_validation,
                created_by: created_by.legacy_name(),
                creator: Some(created_by.stored()),
                created_at: state.now,
            })
            .await
            .map_err(draft_storage_error)?;
        Ok((row, registered))
    }

    async fn require_definitions(
        &self,
        listed: &[String],
        request: &CreateDraftRequest,
    ) -> Result<(), Failure> {
        if listed.is_empty() {
            return Ok(());
        }
        let found = {
            let mut tx = self.store.begin().await?;
            let found = tx.existing_definition_ids(listed).await?;
            tx.commit().await?;
            found
        };
        let missing: BTreeSet<&String> = listed.iter().filter(|id| !found.contains(*id)).collect();
        if missing.is_empty() {
            return Ok(());
        }
        let mut problems = Vec::new();
        for operation in &request.operations {
            let Some(ids) = operation.definition_ids() else {
                continue;
            };
            for id in ids.iter().filter(|id| missing.contains(id)) {
                problems.push(super::model::DraftFinding::new(
                    "definition_not_found",
                    format!("No definition {id} exists here."),
                    operation.observation_id(),
                ));
            }
        }
        Err(
            ObservationError::new(422, "invalid_draft", "The draft names unknown definitions.")
                .with_problems(problems)
                .into(),
        )
    }

    /// Store each new definition, or find the identical one: content digest to stored ID, and the
    /// draft's summary. Rows are written in digest order, so two drafts sharing definitions can't
    /// deadlock.
    async fn register_definitions(
        &self,
        tx: &mut dyn ObservationTx,
        compiled: &CompiledDocument,
    ) -> Result<(HashMap<String, String>, Vec<DraftDefinition>), Failure> {
        let mut unique: BTreeMap<&str, &compiler::CompiledVersion> = BTreeMap::new();
        for observation in &compiled.observations {
            for version in &observation.versions {
                unique
                    .entry(version.content_digest.as_str())
                    .or_insert(version);
            }
        }
        if unique.is_empty() {
            return Ok((HashMap::new(), Vec::new()));
        }
        let identity = &compiled.identity;
        let digests: Vec<String> = unique.keys().map(|d| d.to_string()).collect();
        let candidates: HashMap<String, DefinitionRow> = tx
            .definitions_by_digest(&identity.normalization_version, &digests)
            .await
            .map_err(draft_storage_error)?
            .into_iter()
            .map(|row| (row.content_digest.clone(), row))
            .collect();
        let mut ids = HashMap::new();
        let mut summary = Vec::new();
        for (digest, version) in unique {
            let stored = match candidates.get(digest) {
                Some(stored) => stored.clone(),
                None => tx
                    .create_or_get_definition(DefinitionRow {
                        id: version.definition_id.clone(),
                        content_digest: digest.to_owned(),
                        artifact_format: identity.artifact_format.clone(),
                        language_version: identity.language_version.clone(),
                        normalization_version: identity.normalization_version.clone(),
                        artifact_json: version.artifact_json.clone(),
                    })
                    .await
                    .map_err(draft_storage_error)?
                    .ok_or_else(|| {
                        compiler_fault(&format!(
                            "definition ID {} is taken by different content",
                            version.definition_id
                        ))
                    })?,
            };
            if !compiler::same_definition_content(&version.normalized_json, &stored.artifact_json) {
                return Err(compiler_fault(&format!(
                    "stored definition {} has digest {digest} but other content",
                    stored.id
                ))
                .into());
            }
            ids.insert(digest.to_owned(), stored.id.clone());
            summary.push(DraftDefinition {
                definition_id: stored.id.clone(),
                content_digest: digest.to_owned(),
                reused: stored.id != version.definition_id,
                output_paths: version.output_paths.clone(),
                points: version.points.clone(),
            });
        }
        Ok((ids, summary))
    }

    pub async fn get_draft(&self, draft_id: &str) -> Result<ObservationDraft, Failure> {
        let mut tx = self.store.begin().await?;
        let (row, scope) = load_draft(tx.as_mut(), draft_id).await?;
        let publication = tx.publication_for_draft(draft_id).await?;
        tx.commit().await?;
        let mut view = draft_view(
            &row,
            &scope,
            Vec::new(),
            publication.as_ref().map(|p| p.revision),
        )?;
        view.publication = publication.as_ref().map(ObservationPublication::view);
        Ok(view)
    }

    // ── Scopes ──

    pub async fn list_scopes(
        &self,
        include_archived: bool,
    ) -> Result<ObservationScopeList, Failure> {
        let mut tx = self.store.begin().await?;
        let scopes = tx.list_scopes(include_archived).await?;
        tx.commit().await?;
        Ok(ObservationScopeList {
            scopes: scopes.iter().map(ObservationScope::view).collect(),
        })
    }

    pub async fn get_scope(&self, scope_id: &str) -> Result<ObservationScope, Failure> {
        Ok(ObservationScope::view(&self.require_scope(scope_id).await?))
    }

    pub(super) async fn require_scope(&self, scope_id: &str) -> Result<ScopeRow, Failure> {
        let mut tx = self.store.begin().await?;
        let scope = tx.scope(scope_id).await?;
        tx.commit().await?;
        scope.ok_or_else(|| scope_not_found().into())
    }

    /// One page of a scope's visible Observations. With definitions, a page holds at most
    /// [`MAX_DEFINITION_READS`] Observations; the cursor continues either way.
    pub async fn list_observations(
        &self,
        scope_id: &str,
        cursor: Option<&str>,
        limit: i64,
        include_definitions: bool,
    ) -> Result<ObservationPage, Failure> {
        let pinned = decode_cursor(cursor, scope_id)?;
        let scope = self.require_scope(scope_id).await?;
        let state = {
            let mut tx = self.store.begin().await?;
            let state = read_configuration(tx.as_mut(), &scope.id, None).await?;
            tx.commit().await?;
            state
        };
        if let Some(pinned) = &pinned {
            if pinned.revision != state.head_revision
                || pinned.valid_until.is_some_and(|until| until <= state.now)
            {
                return Err(stale_cursor().into());
            }
        }
        let limit = if include_definitions {
            limit.min(MAX_DEFINITION_READS as i64)
        } else {
            limit
        } as usize;
        let mut visible = state.visible_observations();
        visible.sort_by(|a, b| a.logical_id.cmp(&b.logical_id));
        let rows: Vec<&ObservationRow> = visible
            .into_iter()
            .filter(|row| pinned.as_ref().is_none_or(|p| row.logical_id > p.after))
            .take(limit + 1)
            .collect();
        let page: Vec<&ObservationRow> = rows.iter().take(limit).copied().collect();
        let (mut observations, overlays) = observation_views(&state, &page);
        if include_definitions {
            self.attach_definitions(&mut observations).await?;
        }
        let next_cursor = (rows.len() > limit)
            .then(|| page.last())
            .flatten()
            .map(|last| {
                encode_cursor(
                    &scope.id,
                    state.head_revision,
                    &last.logical_id,
                    state.next_expiry(),
                )
            });
        Ok(ObservationPage {
            scope_id: scope.id,
            revision: state.head_revision,
            observations,
            overlays,
            next_cursor,
        })
    }

    /// One visible Observation with every version's definition.
    pub async fn get_observation(
        &self,
        scope_id: &str,
        observation_id: &str,
    ) -> Result<ObservationDetail, Failure> {
        let scope = self.require_scope(scope_id).await?;
        let state = {
            let mut tx = self.store.begin().await?;
            let state = read_configuration(tx.as_mut(), &scope.id, None).await?;
            tx.commit().await?;
            state
        };
        let visible = state.visible_observations();
        let Some(row) = visible.iter().find(|row| row.logical_id == observation_id) else {
            return Err(ObservationError::new(
                404,
                "observation_not_found",
                "This scope has no observation with this ID.",
            )
            .into());
        };
        let (mut observations, overlays) = observation_views(&state, &[row]);
        self.attach_definitions(&mut observations).await?;
        // The scope row was read before the configuration; its revisions must describe the same
        // snapshot.
        let mut view = ObservationScope::view(&scope);
        view.head_revision = state.head_revision;
        view.baseline_revision = state.baseline_revision;
        Ok(ObservationDetail {
            scope: view,
            observation: observations.remove(0),
            overlays,
        })
    }

    /// Stored definitions by ID, in the order asked; repeated IDs are read once.
    pub async fn get_definitions(
        &self,
        ids: &[String],
    ) -> Result<ObservationDefinitionList, Failure> {
        let mut wanted: Vec<String> = Vec::new();
        for id in ids {
            if !wanted.contains(id) {
                wanted.push(id.clone());
            }
        }
        if wanted.len() > MAX_DEFINITION_READS {
            return Err(ObservationError::new(
                400,
                "too_many_definitions",
                format!("Ask for at most {MAX_DEFINITION_READS} definitions at a time."),
            )
            .into());
        }
        let found: HashMap<String, DefinitionRow> = {
            let mut tx = self.store.begin().await?;
            let rows = tx.definitions(&wanted).await?;
            tx.commit().await?;
            rows.into_iter().map(|row| (row.id.clone(), row)).collect()
        };
        let mut definitions = Vec::new();
        let mut missing = Vec::new();
        for id in wanted {
            match found.get(&id) {
                Some(row) => definitions.push(ObservationDefinition {
                    definition_id: id,
                    content: content(row)?,
                }),
                None => missing.push(id),
            }
        }
        Ok(ObservationDefinitionList {
            definitions,
            missing,
        })
    }

    /// Definitions are immutable and never deleted, so reading them after the state is consistent.
    async fn attach_definitions(&self, observations: &mut [Observation]) -> Result<(), Failure> {
        let ids: Vec<String> = observations
            .iter()
            .flat_map(|o| o.versions.iter().map(|v| v.definition_id.clone()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if ids.is_empty() {
            return Ok(());
        }
        let found: HashMap<String, DefinitionRow> = {
            let mut tx = self.store.begin().await?;
            let rows = tx.definitions(&ids).await?;
            tx.commit().await?;
            rows.into_iter().map(|row| (row.id.clone(), row)).collect()
        };
        for observation in observations.iter_mut() {
            for version in observation.versions.iter_mut() {
                let Some(stored) = found.get(&version.definition_id) else {
                    return Err(definition_unreadable(
                        &version.definition_id,
                        &format!(
                            "missing, offered by observation {}",
                            observation.observation_id
                        ),
                    )
                    .into());
                };
                version.content = Some(content(stored)?);
            }
        }
        Ok(())
    }
}

/// What a stored definition does, or a 500 that says nothing about it.
pub(crate) fn content(
    row: &DefinitionRow,
) -> Result<ObservationDefinitionContent, ObservationError> {
    definition_content(&row.artifact_json)
        .map_err(|reason| definition_unreadable(&row.id, reason.0))
}

/// Why a configuration could not be read.
#[derive(Debug)]
pub enum ConfigurationReadError {
    Store(StoreError),
    /// The scope's head revision or archive version kept moving while it was read.
    ScopeBusy,
    /// The scope is gone.
    ScopeMissing(String),
}

impl From<StoreError> for ConfigurationReadError {
    fn from(error: StoreError) -> Self {
        ConfigurationReadError::Store(error)
    }
}

impl From<ConfigurationReadError> for Failure {
    fn from(error: ConfigurationReadError) -> Self {
        match error {
            ConfigurationReadError::Store(error) => Failure::from(error),
            ConfigurationReadError::ScopeBusy => ObservationError::new(
                503,
                "scope_busy",
                "The scope kept changing while it was read. Try again.",
            )
            .into(),
            ConfigurationReadError::ScopeMissing(scope_id) => {
                Failure::from(StoreError::Failed(format!("scope {scope_id} disappeared")))
            }
        }
    }
}

/// A scope's configuration at one moment. The scope's head is read before and after, so the rows
/// belong to one revision; three attempts, then `scope_busy`.
pub async fn read_configuration(
    tx: &mut dyn ObservationTx,
    scope_id: &str,
    overlay_id: Option<&str>,
) -> Result<Configuration, ConfigurationReadError> {
    for _ in 0..STATE_READ_ATTEMPTS {
        let Some(before) = tx.scope(scope_id).await? else {
            return Err(ConfigurationReadError::ScopeMissing(scope_id.to_owned()));
        };
        let now = tx.now().await?;
        let rows = tx.read_configuration(scope_id, overlay_id, now).await?;
        let again = tx.scope(scope_id).await?;
        if again.is_some_and(|again| {
            again.head_revision == before.head_revision
                && again.archive_version == before.archive_version
        }) {
            return Ok(Configuration {
                head_revision: before.head_revision,
                baseline_revision: before.baseline_revision,
                archive_version: before.archive_version,
                rows,
                now,
            });
        }
    }
    Err(ConfigurationReadError::ScopeBusy)
}

/// The scope's archive version a draft was validated against (`validation.archiveVersion`). A draft
/// stored without one counts as made at version 0, as the hosted API reads it.
pub(crate) fn draft_archive_version(validation: &Value) -> i64 {
    validation
        .get("archiveVersion")
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

/// Refuses a draft whose scope has been archived or reopened since it was validated.
pub(crate) fn require_archive_version(expected: i64, current: i64) -> Result<(), ObservationError> {
    if expected == current {
        return Ok(());
    }
    Err(ObservationError::new(
        409,
        "scope_archive_state_stale",
        "This scope was archived or reopened since the draft. Create a new draft.",
    ))
}

pub(crate) async fn load_draft(
    tx: &mut dyn ObservationTx,
    draft_id: &str,
) -> Result<(DraftRow, ScopeRow), Failure> {
    let row = tx.draft(draft_id).await?.ok_or_else(draft_not_found)?;
    let scope = tx.scope(&row.scope_id).await?.ok_or_else(|| {
        Failure::from(StoreError::Failed(format!(
            "draft {draft_id} refers to a missing scope"
        )))
    })?;
    Ok((row, scope))
}

/// The views of some of a configuration's Observations, and the overlays they involve.
pub(crate) fn observation_views(
    state: &Configuration,
    rows: &[&ObservationRow],
) -> (Vec<Observation>, Vec<ObservationOverlay>) {
    let ids: BTreeSet<&str> = rows.iter().map(|r| r.logical_id.as_str()).collect();
    let offered: Vec<_> = state
        .offered()
        .into_iter()
        .filter(|m| ids.contains(m.logical_id.as_str()))
        .collect();
    let effective = baseline_states(rows.iter().copied(), offered.iter().copied());
    let active = state.active_ids();
    let owners: HashMap<&str, &str> = state
        .rows
        .reservations
        .iter()
        .filter(|r| ids.contains(r.logical_id.as_str()) && active.contains(r.overlay_id.as_str()))
        .map(|r| (r.logical_id.as_str(), r.overlay_id.as_str()))
        .collect();
    let mut members: HashMap<&str, Vec<ObservationMembership>> = HashMap::new();
    for member in &offered {
        members
            .entry(member.logical_id.as_str())
            .or_default()
            .push(ObservationMembership {
                token: member.token.clone(),
                definition_id: member.definition_id.clone(),
                owner: match &member.overlay_id {
                    None => Owner::Baseline,
                    Some(id) => Owner::Overlay(id.clone()),
                },
                retirement_generation: member.retirement_generation,
                description: member.description.clone(),
            });
    }
    let mut overlay_ids: BTreeSet<&str> = offered
        .iter()
        .filter_map(|m| m.overlay_id.as_deref())
        .collect();
    overlay_ids.extend(owners.values().copied());
    let observations = rows
        .iter()
        .map(|row| Observation {
            observation_id: row.logical_id.clone(),
            overlay_id: owners.get(row.logical_id.as_str()).map(|id| id.to_string()),
            incarnation: row.incarnation.clone(),
            enabled: row.enabled,
            stop_serial: row.stop_serial,
            baseline_revision: row.baseline_revision,
            description: row.description.clone(),
            versions: effective
                .get(&row.logical_id)
                .map(|state| {
                    state
                        .versions
                        .iter()
                        .map(|v| ObservationVersion {
                            definition_id: v.definition_id.clone(),
                            description: v.description.clone(),
                            content: None,
                        })
                        .collect()
                })
                .unwrap_or_default(),
            memberships: members.remove(row.logical_id.as_str()).unwrap_or_default(),
        })
        .collect();
    let overlays = state
        .rows
        .overlays
        .iter()
        .filter(|row| overlay_ids.contains(row.overlay_id.as_str()))
        .map(ObservationOverlay::view)
        .collect();
    (observations, overlays)
}

/// A stored draft as the routes answer it.
pub(crate) fn draft_view(
    row: &DraftRow,
    scope: &ScopeRow,
    definitions: Vec<DraftDefinition>,
    published_revision: Option<i64>,
) -> Result<ObservationDraft, ObservationError> {
    let unreadable = || {
        tracing::error!(draft_id = %row.id, "a stored draft can't be read back");
        ObservationError::new(
            500,
            "draft_unreadable",
            "A stored draft can't be read back.",
        )
    };
    let operations = row.operations().ok_or_else(unreadable)?;
    let validation: DraftValidation =
        serde_json::from_value(row.validation.clone()).map_err(|_| unreadable())?;
    Ok(ObservationDraft {
        id: row.id.clone(),
        scope_id: scope.id.clone(),
        service_name: scope.service.clone(),
        environment: scope.environment.clone(),
        target: match &row.target_overlay_id {
            None => Target::Baseline,
            Some(id) => Target::Overlay(id.clone()),
        },
        completion: row.completion(),
        dependencies: row.dependencies(),
        expected_target_revision: row.expected_target_revision,
        operations,
        definitions,
        validation,
        created_by: row.creator(),
        created_at: row.created_at,
        published_revision,
        publication: None,
    })
}

/// One log event per Observation change, in place of the hosted service's audit record.
pub(crate) fn record_change(
    action: &str,
    draft: &DraftRow,
    scope: &ScopeRow,
    actor: &ObservationActor,
    revision: Option<i64>,
) {
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for operation in draft.operations.as_array().into_iter().flatten() {
        let kind = operation
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("None");
        *counts.entry(kind.to_owned()).or_insert(0) += 1;
    }
    tracing::info!(
        target: "struct_api::audit",
        action,
        scope_id = %scope.id,
        service_name = %scope.service,
        environment = %scope.environment,
        target_kind = %draft.target_kind,
        overlay_id = draft.target_overlay_id.as_deref(),
        revision,
        operation_counts = %serde_json::to_string(&counts).unwrap_or_default(),
        actor = %actor.stored(),
        draft_id = %draft.id,
        "observation change"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn compile_work_runs_inside_the_callers_span() {
        use tracing::Instrument;
        let _writer = tracing::subscriber::set_default(tracing_subscriber::registry());
        let store =
            super::super::memory::MemoryObservations::new(Arc::new(crate::time::SystemClock));
        let observations = Observations::new(Arc::new(store), ObservationsConfig::default());
        let span = tracing::info_span!("request");
        let inside = observations
            .bounded(|| tracing::Span::current().id())
            .instrument(span.clone())
            .await
            .unwrap();
        assert!(inside.is_some());
        assert_eq!(inside, span.id());
    }

    #[test]
    fn a_cursor_after_the_longest_non_ascii_id_fits_the_limit() {
        let after = "\u{1d518}".repeat(255);
        let key = "8c1d6f0e-1b7a-4a8e-9f60-3f2d8e0b5c11";
        let cursor = encode_cursor(key, 7, &after, None);
        assert!(cursor.len() <= 2048, "{} characters", cursor.len());
        let decoded = decode_cursor(Some(&cursor), key).unwrap().unwrap();
        assert_eq!((decoded.revision, decoded.after), (7, after));
    }

    #[test]
    fn cursors_round_trip_and_refuse_another_listing() {
        let at = DateTime::parse_from_rfc3339("2026-12-03T00:05:00.5Z")
            .unwrap()
            .with_timezone(&Utc);
        let cursor = encode_cursor("scope-1", 4, "job.done", Some(at));
        let decoded = decode_cursor(Some(&cursor), "scope-1").unwrap().unwrap();
        assert_eq!(
            decoded,
            Cursor {
                revision: 4,
                after: "job.done".into(),
                valid_until: Some(at)
            }
        );
        assert_eq!(
            decode_cursor(Some(&cursor), "scope-2").unwrap_err().code,
            "invalid_cursor"
        );
        assert_eq!(
            decode_cursor(Some("bm90IGEga2V5"), "x").unwrap_err().code,
            "invalid_cursor"
        );
        let old = URL_SAFE_NO_PAD.encode(br#"{"v":1,"k":"s","r":1,"a":"x","e":null}"#);
        assert_eq!(
            decode_cursor(Some(&old), "s").unwrap_err().code,
            "cursor_stale"
        );
        let text = String::from_utf8(URL_SAFE_NO_PAD.decode(cursor).unwrap()).unwrap();
        assert_eq!(
            text,
            r#"{"v":2,"k":"scope-1","r":4,"a":"job.done","e":"2026-12-03T00:05:00.500000+00:00"}"#
        );
    }

    #[test]
    fn an_api_key_may_add_and_end_an_overlay_only() {
        assert!(check_api_key_draft_operations(&["addObservation"], false).is_ok());
        assert!(check_api_key_draft_operations(&["endOverlay"], true).is_ok());
        assert!(check_api_key_draft_operations(&["endOverlay"], false).is_err());
        assert!(
            check_api_key_draft_operations(&["addObservation", "stopObservation"], false).is_err()
        );
        assert!(check_api_key_draft_operations(&[], false).is_err());
    }
}
