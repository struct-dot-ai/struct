//! What the Observation routes answer with, field for field and in the hosted API's order, and the
//! rows the store keeps.
//!
//! A field that can be absent is written as `null`, as the hosted API writes it. Times are UTC
//! (`crate::time::format_datetime`), except an overlay's requested deadline (`ObservationExpiry`),
//! which keeps the offset it was given, as the hosted API keeps it.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::time::{serialize_datetime, serialize_optional_datetime};

// ── Compiler answers ──

/// One problem the compiler found, in its own shape: a JSON path, or a line and column for syntax.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SilDiagnostic {
    pub code: String,
    pub stage: String,
    pub message: String,
    pub path: Option<String>,
    pub line: Option<u64>,
    pub column: Option<u64>,
    pub offset: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SilCompilerIdentity {
    pub language_version: String,
    pub normalization_version: String,
    pub artifact_format: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ValidateSilDocumentResponse {
    pub valid: bool,
    pub observation_count: Option<u64>,
    pub diagnostics: Vec<SilDiagnostic>,
    pub compiler: SilCompilerIdentity,
}

// ── Drafts ──

/// A problem with the draft itself, or with it against the published state.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftFinding {
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub observation_id: Option<String>,
}

impl DraftFinding {
    pub fn new(code: &str, message: impl Into<String>, observation_id: Option<&str>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            observation_id: observation_id.map(str::to_owned),
        }
    }
}

/// One offered version: a definition by ID, and its authoring description.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftVersion {
    pub definition_id: String,
    #[serde(default)]
    pub description: Option<String>,
}

/// An overlay's deadline: exactly one of an absolute time and a number of seconds from publication.
/// `expires_at` keeps the text the hosted API writes for the time it was given, offset included.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservationExpiry {
    pub expires_at: Option<(DateTime<Utc>, String)>,
    pub expires_after_seconds: Option<i64>,
}

impl ObservationExpiry {
    /// `{"expiresAt", "expiresAfterSeconds"}`, both present, as an answer writes it.
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "expiresAt": self.expires_at.as_ref().map(|(_, text)| text.clone()),
            "expiresAfterSeconds": self.expires_after_seconds,
        })
    }

    /// As a draft stores its own completion: without the field that is absent.
    pub fn to_stored_json(&self) -> Value {
        let mut object = serde_json::Map::new();
        if let Some((_, text)) = &self.expires_at {
            object.insert("expiresAt".into(), Value::String(text.clone()));
        }
        if let Some(seconds) = self.expires_after_seconds {
            object.insert("expiresAfterSeconds".into(), Value::from(seconds));
        }
        Value::Object(object)
    }

    /// Read back what [`Self::to_json`] or [`Self::to_stored_json`] wrote.
    pub fn from_json(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let expires_at = match object.get("expiresAt") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some((
                crate::observations::request::parse_aware_datetime(text)
                    .ok()?
                    .0,
                text.clone(),
            )),
            Some(_) => return None,
        };
        let expires_after_seconds = match object.get("expiresAfterSeconds") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.as_i64()?),
        };
        Some(Self {
            expires_at,
            expires_after_seconds,
        })
    }
}

impl Serialize for ObservationExpiry {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Shape<'a> {
            expires_at: Option<&'a str>,
            expires_after_seconds: Option<i64>,
        }
        Shape {
            expires_at: self.expires_at.as_ref().map(|(_, text)| text.as_str()),
            expires_after_seconds: self.expires_after_seconds,
        }
        .serialize(serializer)
    }
}

/// The particular baseline Observation reviewed before an overlay offers temporary versions of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BaselineDependency {
    pub observation_id: String,
    pub baseline_revision: i64,
}

/// A draft's target: the scope's baseline, or one temporary overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Baseline,
    Overlay(String),
}

impl Target {
    pub fn overlay_id(&self) -> Option<&str> {
        match self {
            Target::Baseline => None,
            Target::Overlay(id) => Some(id),
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Target::Baseline => "baseline",
            Target::Overlay(_) => "overlay",
        }
    }
}

impl Serialize for Target {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("kind", self.kind())?;
        if let Target::Overlay(id) = self {
            map.serialize_entry("id", id)?;
        }
        map.end()
    }
}

/// An operation as a draft stores it: versions by definition ID, sorted by Observation ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftOperation {
    AddObservation {
        observation_id: String,
        description: String,
        enabled: bool,
        versions: Vec<DraftVersion>,
    },
    SetVersions {
        observation_id: String,
        versions: Vec<DraftVersion>,
    },
    PrependVersions {
        observation_id: String,
        versions: Vec<DraftVersion>,
    },
    RemoveObservation {
        observation_id: String,
    },
    StopObservation {
        observation_id: String,
    },
    RestoreObservation {
        observation_id: String,
    },
    SetDescription {
        observation_id: String,
        description: String,
    },
    SetOverlayExpiry {
        completion: ObservationExpiry,
    },
    EndOverlay,
}

impl DraftOperation {
    pub fn kind(&self) -> &'static str {
        match self {
            DraftOperation::AddObservation { .. } => "addObservation",
            DraftOperation::SetVersions { .. } => "setVersions",
            DraftOperation::PrependVersions { .. } => "prependVersions",
            DraftOperation::RemoveObservation { .. } => "removeObservation",
            DraftOperation::StopObservation { .. } => "stopObservation",
            DraftOperation::RestoreObservation { .. } => "restoreObservation",
            DraftOperation::SetDescription { .. } => "setDescription",
            DraftOperation::SetOverlayExpiry { .. } => "setOverlayExpiry",
            DraftOperation::EndOverlay => "endOverlay",
        }
    }

    /// The Observation it names; none for the two overlay lifecycle operations.
    pub fn observation_id(&self) -> Option<&str> {
        match self {
            DraftOperation::AddObservation { observation_id, .. }
            | DraftOperation::SetVersions { observation_id, .. }
            | DraftOperation::PrependVersions { observation_id, .. }
            | DraftOperation::RemoveObservation { observation_id }
            | DraftOperation::StopObservation { observation_id }
            | DraftOperation::RestoreObservation { observation_id }
            | DraftOperation::SetDescription { observation_id, .. } => Some(observation_id),
            DraftOperation::SetOverlayExpiry { .. } | DraftOperation::EndOverlay => None,
        }
    }

    pub fn is_lifecycle(&self) -> bool {
        matches!(
            self,
            DraftOperation::SetOverlayExpiry { .. } | DraftOperation::EndOverlay
        )
    }

    /// The versions it offers, for the operations that offer any.
    pub fn versions(&self) -> &[DraftVersion] {
        match self {
            DraftOperation::AddObservation { versions, .. }
            | DraftOperation::SetVersions { versions, .. }
            | DraftOperation::PrependVersions { versions, .. } => versions,
            _ => &[],
        }
    }

    /// As the hosted API writes it, in a draft's `operations` and in answers.
    pub fn to_json(&self) -> Value {
        use serde_json::json;
        let versions = |versions: &[DraftVersion]| {
            serde_json::to_value(versions).unwrap_or_else(|_| Value::Array(Vec::new()))
        };
        match self {
            DraftOperation::AddObservation {
                observation_id,
                description,
                enabled,
                versions: list,
            } => json!({
                "kind": "addObservation", "observationId": observation_id, "description": description,
                "enabled": enabled, "versions": versions(list),
            }),
            DraftOperation::SetVersions {
                observation_id,
                versions: list,
            }
            | DraftOperation::PrependVersions {
                observation_id,
                versions: list,
            } => {
                json!({"kind": self.kind(), "observationId": observation_id, "versions": versions(list)})
            }
            DraftOperation::RemoveObservation { observation_id }
            | DraftOperation::StopObservation { observation_id }
            | DraftOperation::RestoreObservation { observation_id } => {
                json!({"kind": self.kind(), "observationId": observation_id})
            }
            DraftOperation::SetDescription {
                observation_id,
                description,
            } => {
                json!({"kind": "setDescription", "observationId": observation_id, "description": description})
            }
            DraftOperation::SetOverlayExpiry { completion } => {
                json!({"kind": "setOverlayExpiry", "completion": completion.to_json()})
            }
            DraftOperation::EndOverlay => json!({"kind": "endOverlay"}),
        }
    }

    /// Read back what [`Self::to_json`] wrote.
    pub fn from_json(value: &Value) -> Option<Self> {
        let text = |key: &str| value.get(key)?.as_str().map(str::to_owned);
        let versions = || -> Option<Vec<DraftVersion>> {
            serde_json::from_value(value.get("versions")?.clone()).ok()
        };
        Some(match value.get("kind")?.as_str()? {
            "addObservation" => DraftOperation::AddObservation {
                observation_id: text("observationId")?,
                description: text("description")?,
                enabled: value.get("enabled")?.as_bool()?,
                versions: versions()?,
            },
            "setVersions" => DraftOperation::SetVersions {
                observation_id: text("observationId")?,
                versions: versions()?,
            },
            "prependVersions" => DraftOperation::PrependVersions {
                observation_id: text("observationId")?,
                versions: versions()?,
            },
            "removeObservation" => DraftOperation::RemoveObservation {
                observation_id: text("observationId")?,
            },
            "stopObservation" => DraftOperation::StopObservation {
                observation_id: text("observationId")?,
            },
            "restoreObservation" => DraftOperation::RestoreObservation {
                observation_id: text("observationId")?,
            },
            "setDescription" => DraftOperation::SetDescription {
                observation_id: text("observationId")?,
                description: text("description")?,
            },
            "setOverlayExpiry" => DraftOperation::SetOverlayExpiry {
                completion: ObservationExpiry::from_json(value.get("completion")?)?,
            },
            "endOverlay" => DraftOperation::EndOverlay,
            _ => return None,
        })
    }
}

impl Serialize for DraftOperation {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("kind", self.kind())?;
        match self {
            DraftOperation::AddObservation {
                observation_id,
                description,
                enabled,
                versions,
            } => {
                map.serialize_entry("observationId", observation_id)?;
                map.serialize_entry("description", description)?;
                map.serialize_entry("enabled", enabled)?;
                map.serialize_entry("versions", versions)?;
            }
            DraftOperation::SetVersions {
                observation_id,
                versions,
            }
            | DraftOperation::PrependVersions {
                observation_id,
                versions,
            } => {
                map.serialize_entry("observationId", observation_id)?;
                map.serialize_entry("versions", versions)?;
            }
            DraftOperation::RemoveObservation { observation_id }
            | DraftOperation::StopObservation { observation_id }
            | DraftOperation::RestoreObservation { observation_id } => {
                map.serialize_entry("observationId", observation_id)?;
            }
            DraftOperation::SetDescription {
                observation_id,
                description,
            } => {
                map.serialize_entry("observationId", observation_id)?;
                map.serialize_entry("description", description)?;
            }
            DraftOperation::SetOverlayExpiry { completion } => {
                map.serialize_entry("completion", completion)?;
            }
            DraftOperation::EndOverlay => {}
        }
        map.end()
    }
}

/// A definition a draft's document brought: reused when identical content is already stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftDefinition {
    pub definition_id: String,
    pub content_digest: String,
    pub reused: bool,
    pub output_paths: Vec<String>,
    pub points: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftValidation {
    pub compiler: SilCompilerIdentity,
    pub validated_against_revision: i64,
    #[serde(default)]
    pub findings: Vec<DraftFinding>,
}

/// Who created a draft or published it.
///
/// One installation's callers are keys: the administrator key and API keys each act as
/// `{"kind": "api_key", "channel": "api", "credentialId": <key id>}`. The other kinds are the
/// hosted service's and are read back as stored; a caller another sign-in vouches for acts as
/// that sign-in names it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationActor {
    pub kind: String,
    pub channel: String,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub client_name: Option<String>,
    #[serde(default)]
    pub credential_id: Option<String>,
    #[serde(default)]
    pub agent_type: Option<String>,
    #[serde(default)]
    pub agent_id: Option<String>,
}

pub const ACTOR_KEY: &str = "api_key";
const LEGACY_CREDENTIAL: &str = "legacy_credential";
const TOKEN_PREFIX: &str = "token:";
const AGENT_PREFIX: &str = "agent:";

impl ObservationActor {
    /// The actor of a key that signed a request in.
    pub fn key(key_id: &str) -> Self {
        Self {
            kind: ACTOR_KEY.into(),
            channel: "api".into(),
            credential_id: Some(key_id.to_owned()),
            ..Self::default()
        }
    }

    /// As a row stores it: only the fields that are set.
    pub fn stored(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("kind".into(), Value::String(self.kind.clone()));
        object.insert("channel".into(), Value::String(self.channel.clone()));
        for (key, value) in [
            ("userId", &self.user_id),
            ("clientId", &self.client_id),
            ("clientName", &self.client_name),
            ("credentialId", &self.credential_id),
            ("agentType", &self.agent_type),
            ("agentId", &self.agent_id),
        ] {
            if let Some(value) = value {
                object.insert(key.into(), Value::String(value.clone()));
            }
        }
        Value::Object(object)
    }

    /// The string the previous format stored beside the actor (`token:<id>`), which the shared
    /// tables still carry.
    pub fn legacy_name(&self) -> Option<String> {
        if self.kind == "struct_agent" {
            return Some(format!(
                "{AGENT_PREFIX}{}:{}",
                self.agent_type.as_deref().unwrap_or(""),
                self.agent_id.as_deref().unwrap_or("")
            ));
        }
        if let Some(id) = &self.credential_id {
            return Some(format!("{TOKEN_PREFIX}{id}"));
        }
        self.user_id.clone()
    }

    /// The stored actor, or, for a row with only the previous format's string, the actor it names.
    pub fn loaded(value: Option<&Value>, legacy: Option<&str>) -> Option<Self> {
        if let Some(value) = value.filter(|value| value.as_object().is_some_and(|o| !o.is_empty()))
        {
            return serde_json::from_value(value.clone()).ok();
        }
        let legacy = legacy.filter(|text| !text.is_empty())?;
        if let Some(rest) = legacy.strip_prefix(AGENT_PREFIX) {
            if let Some((agent_type, agent_id)) = rest.split_once(':') {
                if !agent_type.is_empty() && !agent_id.is_empty() {
                    return Some(Self {
                        kind: "struct_agent".into(),
                        channel: "agent".into(),
                        agent_type: Some(agent_type.into()),
                        agent_id: Some(agent_id.into()),
                        ..Self::default()
                    });
                }
            }
        }
        if let Some(id) = legacy.strip_prefix(TOKEN_PREFIX) {
            return Some(Self {
                kind: LEGACY_CREDENTIAL.into(),
                channel: "unknown".into(),
                credential_id: Some(id.into()),
                ..Self::default()
            });
        }
        Some(Self {
            kind: "person".into(),
            channel: "unknown".into(),
            user_id: Some(legacy.into()),
            ..Self::default()
        })
    }

    /// Whether a stored actor is this caller: how the rules for API keys find what a caller made.
    ///
    /// A key is matched by kind and credential, never by name; a legacy credential (`token:<id>`)
    /// matches only the same credential. Any other caller, as the sign-in that vouches for it
    /// names it, matches a legacy credential whose id is its credential id: a legacy row names
    /// nothing else. Otherwise it is matched by its kind and by every field that names it (the
    /// user, the client, the credential and the agent), at least one of which is set. Its channel
    /// and its client's display name are not compared.
    pub fn same_actor(stored: Option<&Self>, caller: &Self) -> bool {
        let Some(stored) = stored else {
            return false;
        };
        if caller.kind == ACTOR_KEY {
            return (stored.kind == ACTOR_KEY || stored.kind == LEGACY_CREDENTIAL)
                && stored.credential_id.is_some()
                && stored.credential_id == caller.credential_id;
        }
        if stored.kind == LEGACY_CREDENTIAL
            && stored.credential_id.is_some()
            && stored.credential_id == caller.credential_id
        {
            return true;
        }
        fn names(actor: &ObservationActor) -> [Option<&str>; 5] {
            [
                actor.user_id.as_deref(),
                actor.client_id.as_deref(),
                actor.credential_id.as_deref(),
                actor.agent_type.as_deref(),
                actor.agent_id.as_deref(),
            ]
        }
        let named = names(caller);
        stored.kind == caller.kind && named.iter().any(Option::is_some) && names(stored) == named
    }
}

/// An immutable commit receipt. It does not say the configuration is built or installed.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationPublication {
    pub id: String,
    pub draft_id: String,
    pub scope_id: String,
    pub publication_revision: i64,
    pub target_revision: i64,
    pub publication_status: &'static str,
    pub published_by: Option<ObservationActor>,
    #[serde(serialize_with = "serialize_datetime")]
    pub published_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    pub expires_at: Option<DateTime<Utc>>,
}

impl ObservationPublication {
    pub fn view(row: &PublicationRow) -> Self {
        Self {
            id: row.id.clone(),
            draft_id: row.draft_id.clone(),
            scope_id: row.scope_id.clone(),
            publication_revision: row.revision,
            target_revision: row.target_revision,
            publication_status: "published",
            published_by: ObservationActor::loaded(
                row.publisher.as_ref(),
                row.published_by.as_deref(),
            ),
            published_at: row.created_at,
            expires_at: row.expires_at,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationDraft {
    pub id: String,
    pub scope_id: String,
    pub service_name: String,
    pub environment: String,
    pub target: Target,
    pub completion: Option<ObservationExpiry>,
    pub dependencies: Vec<BaselineDependency>,
    pub expected_target_revision: i64,
    pub operations: Vec<DraftOperation>,
    pub definitions: Vec<DraftDefinition>,
    pub validation: DraftValidation,
    pub created_by: Option<ObservationActor>,
    #[serde(serialize_with = "serialize_datetime")]
    pub created_at: DateTime<Utc>,
    pub published_revision: Option<i64>,
    pub publication: Option<ObservationPublication>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationState {
    pub enabled: bool,
    pub description: String,
    pub versions: Vec<DraftVersion>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftChange {
    pub observation_id: String,
    pub operation: String,
    pub before: Option<ObservationState>,
    pub after: Option<ObservationState>,
    pub findings: Vec<DraftFinding>,
}

/// One field of a definition that differs between two versions, as exact JSON text.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DefinitionFieldChange {
    pub path: Vec<Value>,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// One version a change replaces, adds or removes.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionContentChange {
    pub before_definition_id: Option<String>,
    pub after_definition_id: Option<String>,
    pub fields: Vec<DefinitionFieldChange>,
}

// ── Scopes and Observations ──

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationScope {
    pub id: String,
    pub service_name: String,
    pub environment: String,
    pub incarnation: String,
    pub head_revision: i64,
    pub baseline_revision: i64,
    pub ready_revision: Option<i64>,
    #[serde(serialize_with = "serialize_datetime")]
    pub created_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_optional_datetime")]
    pub archived_at: Option<DateTime<Utc>>,
    pub archive_version: i64,
}

impl ObservationScope {
    pub fn view(row: &ScopeRow) -> Self {
        Self {
            id: row.id.clone(),
            service_name: row.service.clone(),
            environment: row.environment.clone(),
            incarnation: row.incarnation.clone(),
            head_revision: row.head_revision,
            baseline_revision: row.baseline_revision,
            ready_revision: row.ready_revision,
            created_at: row.created_at,
            archived_at: row.archived_at,
            archive_version: row.archive_version,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ObservationScopeList {
    pub scopes: Vec<ObservationScope>,
}

/// What a stored definition does, read back.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationDefinitionContent {
    pub content_digest: Value,
    pub language_version: Value,
    pub runtime: Option<String>,
    pub definition: Value,
    pub source: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationDefinition {
    pub definition_id: String,
    #[serde(flatten)]
    pub content: ObservationDefinitionContent,
}

#[derive(Debug, Clone, Serialize)]
pub struct ObservationDefinitionList {
    pub definitions: Vec<ObservationDefinition>,
    pub missing: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationVersion {
    pub definition_id: String,
    pub description: Option<String>,
    pub content: Option<ObservationDefinitionContent>,
}

/// A membership's owner: the baseline, or an overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    Baseline,
    Overlay(String),
}

impl Serialize for Owner {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(None)?;
        match self {
            Owner::Baseline => map.serialize_entry("kind", "baseline")?,
            Owner::Overlay(id) => {
                map.serialize_entry("kind", "overlay")?;
                map.serialize_entry("overlayId", id)?;
            }
        }
        map.end()
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationMembership {
    pub token: String,
    pub definition_id: String,
    pub owner: Owner,
    pub retirement_generation: i64,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Observation {
    pub observation_id: String,
    pub overlay_id: Option<String>,
    pub incarnation: String,
    pub enabled: bool,
    pub stop_serial: i64,
    pub baseline_revision: i64,
    pub description: String,
    pub versions: Vec<ObservationVersion>,
    pub memberships: Vec<ObservationMembership>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservationOverlay {
    pub overlay_id: String,
    pub revision: i64,
    pub expires_at: DateTime<Utc>,
    /// How an answer writes `expires_at` when a request gave it with an offset of its own (a
    /// draft's projected overlay keeps the text it was given, as the hosted API does); `None`
    /// writes it in UTC.
    pub expires_at_text: Option<String>,
    pub expiry_generation: i64,
    pub ended_at: Option<DateTime<Utc>>,
    pub preview_id: Option<String>,
}

impl Serialize for ObservationOverlay {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(6))?;
        map.serialize_entry("overlayId", &self.overlay_id)?;
        map.serialize_entry("revision", &self.revision)?;
        match &self.expires_at_text {
            Some(text) => map.serialize_entry("expiresAt", text)?,
            None => {
                map.serialize_entry("expiresAt", &crate::time::format_datetime(&self.expires_at))?
            }
        }
        map.serialize_entry("expiryGeneration", &self.expiry_generation)?;
        map.serialize_entry(
            "endedAt",
            &self.ended_at.as_ref().map(crate::time::format_datetime),
        )?;
        map.serialize_entry("previewId", &self.preview_id)?;
        map.end()
    }
}

impl ObservationOverlay {
    pub fn view(row: &OverlayRow) -> Self {
        Self {
            overlay_id: row.overlay_id.clone(),
            revision: row.revision,
            expires_at: row.expires_at,
            expires_at_text: None,
            expiry_generation: row.expiry_generation,
            ended_at: row.ended_at,
            preview_id: row.preview_id.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationPage {
    pub scope_id: String,
    pub revision: i64,
    pub observations: Vec<Observation>,
    pub overlays: Vec<ObservationOverlay>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ObservationDetail {
    pub scope: ObservationScope,
    pub observation: Observation,
    pub overlays: Vec<ObservationOverlay>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ObservationPublicationStatus {
    pub publication: ObservationPublication,
    pub delivery_status: &'static str,
    pub artifact_id: Option<String>,
}

// ── Rows ──

/// One service and environment pair, and its revision pointers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeRow {
    pub id: String,
    pub service: String,
    pub environment: String,
    pub incarnation: String,
    pub head_revision: i64,
    pub baseline_revision: i64,
    pub ready_revision: Option<i64>,
    pub ready_artifact_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub archived_at: Option<DateTime<Utc>>,
    pub archive_version: i64,
}

/// A logical Observation's current state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservationRow {
    pub scope_id: String,
    pub logical_id: String,
    pub incarnation: String,
    pub baseline_revision: i64,
    pub enabled: bool,
    pub stop_serial: i64,
    pub description: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One entry of an owner's ordered version list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MembershipRow {
    pub token: String,
    pub scope_id: String,
    pub logical_id: String,
    pub definition_id: String,
    /// `None` for the baseline.
    pub overlay_id: Option<String>,
    pub position: i32,
    pub retirement_generation: i64,
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayRow {
    pub scope_id: String,
    pub overlay_id: String,
    pub revision: i64,
    pub expires_at: DateTime<Utc>,
    pub expiry_generation: i64,
    pub ended_at: Option<DateTime<Utc>>,
    pub preview_id: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservationRow {
    pub scope_id: String,
    pub logical_id: String,
    pub overlay_id: String,
}

/// An immutable compiled `sil-definition/1` artifact, as text: its numbers' spellings are part of
/// its identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefinitionRow {
    pub id: String,
    pub content_digest: String,
    pub artifact_format: String,
    pub language_version: String,
    pub normalization_version: String,
    pub artifact_json: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DraftRow {
    pub id: String,
    pub scope_id: String,
    pub target_kind: String,
    pub target_overlay_id: Option<String>,
    pub expected_target_revision: i64,
    pub dependencies: Value,
    pub completion: Option<Value>,
    pub operations: Value,
    pub validation: Value,
    pub created_by: Option<String>,
    pub creator: Option<Value>,
    pub created_at: DateTime<Utc>,
}

impl DraftRow {
    pub fn operations(&self) -> Option<Vec<DraftOperation>> {
        self.operations
            .as_array()?
            .iter()
            .map(DraftOperation::from_json)
            .collect()
    }

    pub fn dependencies(&self) -> Vec<BaselineDependency> {
        serde_json::from_value(self.dependencies.clone()).unwrap_or_default()
    }

    pub fn completion(&self) -> Option<ObservationExpiry> {
        self.completion
            .as_ref()
            .and_then(ObservationExpiry::from_json)
    }

    pub fn creator(&self) -> Option<ObservationActor> {
        ObservationActor::loaded(self.creator.as_ref(), self.created_by.as_deref())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PublicationRow {
    pub id: String,
    pub scope_id: String,
    pub draft_id: String,
    pub revision: i64,
    pub target_revision: i64,
    pub expires_at: Option<DateTime<Utc>>,
    pub published_by: Option<String>,
    pub publisher: Option<Value>,
    pub created_at: DateTime<Utc>,
}

/// A publication whose configuration is still to be built.
#[derive(Debug, Clone, PartialEq)]
pub struct OutboxRow {
    pub id: String,
    pub scope_id: String,
    pub publication_id: String,
    pub revision: i64,
    pub attempts: i32,
    pub lease_expires_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

/// A built `struct-config/1` package. `payload` is read only when it is sent; when `blob_key` is
/// set, the bytes live in object storage rather than PostgreSQL.
#[derive(Debug, Clone, PartialEq)]
pub struct ArtifactRow {
    pub id: String,
    pub scope_id: String,
    pub scope_incarnation: String,
    pub format: String,
    pub kind: String,
    pub revision: i64,
    pub base_artifact_id: Option<String>,
    pub compressed_bytes: i64,
    pub decoded_bytes: i64,
    pub payload_sha256: String,
    pub blob_key: Option<String>,
    pub payload: Option<Vec<u8>>,
    pub created_at: DateTime<Utc>,
}

/// Everything that decides a scope's configuration, read at one moment.
#[derive(Debug, Clone, Default)]
pub struct ConfigurationRows {
    pub observations: Vec<ObservationRow>,
    pub memberships: Vec<MembershipRow>,
    pub overlays: Vec<OverlayRow>,
    pub reservations: Vec<ReservationRow>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(user_id: &str, channel: &str) -> ObservationActor {
        ObservationActor {
            kind: "person".into(),
            channel: channel.into(),
            user_id: Some(user_id.into()),
            ..ObservationActor::default()
        }
    }

    #[test]
    fn a_key_is_found_by_its_credential_and_a_caller_another_sign_in_names_by_what_names_it() {
        let key = ObservationActor::key("k1");
        // A key: the same key, or the legacy credential of it, and nothing else.
        assert!(ObservationActor::same_actor(Some(&key), &key));
        let legacy = ObservationActor::loaded(None, Some("token:k1"));
        assert!(ObservationActor::same_actor(legacy.as_ref(), &key));
        assert!(!ObservationActor::same_actor(
            Some(&ObservationActor::key("k2")),
            &key
        ));
        let named_like_the_key = ObservationActor {
            kind: "person".into(),
            credential_id: Some("k1".into()),
            ..ObservationActor::default()
        };
        assert!(!ObservationActor::same_actor(
            Some(&named_like_the_key),
            &key
        ));
        assert!(!ObservationActor::same_actor(None, &key));

        // Any other caller: its kind and the fields that name it, whatever its channel.
        let ada = person("ada", "web");
        assert!(ObservationActor::same_actor(
            Some(&person("ada", "api")),
            &ada
        ));
        let stored = ObservationActor::loaded(Some(&ada.stored()), ada.legacy_name().as_deref());
        assert!(ObservationActor::same_actor(stored.as_ref(), &ada));
        assert!(!ObservationActor::same_actor(
            Some(&person("bea", "web")),
            &ada
        ));
        let through_a_client = ObservationActor {
            client_id: Some("c1".into()),
            ..person("ada", "web")
        };
        assert!(!ObservationActor::same_actor(Some(&through_a_client), &ada));
        let agent = ObservationActor {
            kind: "agent".into(),
            user_id: Some("ada".into()),
            ..ObservationActor::default()
        };
        assert!(!ObservationActor::same_actor(Some(&agent), &ada));
        // A caller its sign-in names by nothing is never anyone's.
        let nameless = ObservationActor {
            kind: "person".into(),
            ..ObservationActor::default()
        };
        assert!(!ObservationActor::same_actor(Some(&nameless), &nameless));
        // A key's actor is never a person's.
        assert!(!ObservationActor::same_actor(Some(&key), &ada));
    }

    #[test]
    fn a_legacy_credential_s_row_is_found_by_its_credential_whatever_the_caller_s_kind() {
        let legacy = |id: &str| ObservationActor::loaded(None, Some(&format!("token:{id}")));
        // A key another sign-in vouches for, under an actor kind of its own.
        let outside = |credential: Option<&str>| ObservationActor {
            kind: "outside_key".into(),
            channel: "api".into(),
            credential_id: credential.map(str::to_owned),
            ..ObservationActor::default()
        };
        let x = outside(Some("x"));
        assert!(ObservationActor::same_actor(legacy("x").as_ref(), &x));
        assert!(!ObservationActor::same_actor(legacy("y").as_ref(), &x));
        let no_credential = ObservationActor {
            kind: LEGACY_CREDENTIAL.into(),
            channel: "unknown".into(),
            ..ObservationActor::default()
        };
        assert!(!ObservationActor::same_actor(Some(&no_credential), &x));
        // A caller with no credential id never matches a legacy row.
        let none = outside(None);
        assert!(!ObservationActor::same_actor(legacy("x").as_ref(), &none));
        assert!(!ObservationActor::same_actor(Some(&no_credential), &none));
        // Only a legacy row is matched by the credential alone: another kind's row still needs the
        // caller's kind.
        let same_credential_other_kind = ObservationActor {
            kind: "person".into(),
            credential_id: Some("x".into()),
            ..ObservationActor::default()
        };
        assert!(!ObservationActor::same_actor(
            Some(&same_credential_other_kind),
            &x
        ));
        assert!(!ObservationActor::same_actor(
            Some(&ObservationActor::key("x")),
            &x
        ));
        // A key, as before.
        let key = ObservationActor::key("x");
        assert!(ObservationActor::same_actor(legacy("x").as_ref(), &key));
        assert!(!ObservationActor::same_actor(legacy("y").as_ref(), &key));
        assert!(!ObservationActor::same_actor(Some(&no_credential), &key));
        assert!(!ObservationActor::same_actor(Some(&x), &key));
    }
}
