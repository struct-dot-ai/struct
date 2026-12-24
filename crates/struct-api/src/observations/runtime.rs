//! What SDKs pull: the `struct-config/1` descriptor of a scope's newest built package, the package
//! itself, the approved-client policy, and the delivery status SDKs report.
//!
//! The descriptor's `scope` names whose configuration this is: `scopeId` (the installation's
//! configured `installation_id`), `service`, `environment`, and (on full descriptors)
//! `incarnation`. It is produced in one function, [`descriptor_scope`], with the identity of a
//! pair that has nothing published ([`empty_identity`]) beside it.

use std::collections::{BTreeMap, HashSet};
use std::str::FromStr;
use std::sync::Mutex;

use chrono::{DateTime, Utc};
use pep440_rs::Version;
use ring::digest;
use serde::Serialize;
use serde_json::Value;

use super::encoding::hex;
use super::model::{ArtifactRow, ScopeRow};
use super::store::RuntimeSnapshot;
use crate::time::format_datetime;

pub const CLIENT_HEADER: &str = "X-Struct-Client";
pub const NATIVE_HEADER: &str = "X-Struct-Native";
pub const CAPABILITIES_HEADER: &str = "X-Struct-Capabilities";
pub const DELIVERY_HEADER: &str = "X-Struct-Delivery";
pub const CLIENT_NOT_APPROVED: &str = "client_not_approved";
pub const GO_CLIENT: &str = "struct-sdk-go";
const PREPARED_GO_VERSION: &str = "0.0.0";
const PREPARED_GO_CAPABILITIES: [&str; 3] = [
    "config:struct-config/1",
    "artifact:sil-definition/1",
    "remote-disable",
];
/// The disabled descriptor's code, and the artifact route's 403, while the Observations switch is
/// off.
pub const OBSERVATIONS_TURNED_OFF: &str = "observations_turned_off";
pub const OBSERVATIONS_TURNED_OFF_MESSAGE: &str = "Observations are turned off.";
const MAX_CAPABILITIES: usize = 64;
/// The gzip of an empty package, byte for byte as the hosted API writes it.
pub const EMPTY_PAYLOAD: [u8; 20] = [
    31, 139, 8, 0, 0, 0, 0, 0, 0, 3, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// The runtime headers every answer of the runtime routes carries.
pub fn runtime_headers() -> [(&'static str, &'static str); 2] {
    [
        ("cache-control", "private, no-store"),
        (
            "vary",
            "Authorization, X-Struct-Base-Artifact, X-Struct-Client, X-Struct-Native, X-Struct-Capabilities",
        ),
    ]
}

// ── The configuration's identity ──

/// The descriptor's `scope`: whose configuration this is. `scopeId` carries the installation's
/// opaque `installation_id`; `incarnation` is left out of a disabled descriptor, which reads no
/// scope state.
pub fn descriptor_scope(
    scope_id: &str,
    service: &str,
    environment: &str,
    incarnation: Option<&str>,
) -> Value {
    let mut scope = serde_json::Map::new();
    scope.insert("scopeId".into(), Value::String(scope_id.to_owned()));
    scope.insert("service".into(), Value::String(service.to_owned()));
    scope.insert("environment".into(), Value::String(environment.to_owned()));
    if let Some(incarnation) = incarnation {
        scope.insert("incarnation".into(), Value::String(incarnation.to_owned()));
    }
    Value::Object(scope)
}

/// A JSON list of strings as Python's `json.dumps` writes it by default: `["a", "b"]`, ASCII only.
fn python_list(items: &[&str]) -> String {
    let mut out = String::from("[");
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        out.push('"');
        for character in item.chars() {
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
    }
    out.push(']');
    out
}

/// The 48 hex characters that name what a pair with nothing published is offered: an empty
/// scope and an empty package. `parts` follow the pair (service, environment), and for the package
/// the scope's incarnation and the payload's digest.
pub fn empty_identity(parts: &[&str]) -> String {
    let text = python_list(parts);
    hex(digest::digest(&digest::SHA256, text.as_bytes()).as_ref())[..48].to_owned()
}

/// A scope for a pair with nothing published, which reads no state and creates none.
pub fn empty_scope(service: &str, environment: &str, now: DateTime<Utc>) -> ScopeRow {
    let identity = empty_identity(&[service, environment]);
    ScopeRow {
        id: format!("empty_{identity}"),
        service: service.to_owned(),
        environment: environment.to_owned(),
        incarnation: format!("empty_{identity}"),
        head_revision: 0,
        baseline_revision: 0,
        ready_revision: None,
        ready_artifact_id: None,
        created_at: now,
        updated_at: now,
        archived_at: None,
        archive_version: 0,
    }
}

/// The empty package of a scope that has published nothing.
pub fn empty_artifact(scope: &ScopeRow) -> ArtifactRow {
    let payload_sha256 = hex(digest::digest(&digest::SHA256, &EMPTY_PAYLOAD).as_ref());
    let identity = empty_identity(&[
        &scope.service,
        &scope.environment,
        &scope.incarnation,
        &payload_sha256,
    ]);
    ArtifactRow {
        id: format!("empty_{identity}"),
        scope_id: scope.id.clone(),
        scope_incarnation: scope.incarnation.clone(),
        format: "struct-config/1".into(),
        kind: "full".into(),
        revision: 0,
        base_artifact_id: None,
        compressed_bytes: EMPTY_PAYLOAD.len() as i64,
        decoded_bytes: 0,
        payload_sha256,
        blob_key: None,
        payload: Some(EMPTY_PAYLOAD.to_vec()),
        created_at: scope.created_at,
    }
}

// ── Descriptors ──

/// A `struct-config/1` descriptor: a full package, or a disabled one.
#[derive(Debug, Clone, PartialEq)]
pub enum Descriptor {
    Full {
        scope: Value,
        revision: i64,
        artifact_id: String,
        head_revision: i64,
        compressed_bytes: i64,
        decoded_bytes: i64,
        payload_sha256: String,
        server_now: DateTime<Utc>,
    },
    Disabled {
        scope: Value,
        code: String,
        message: String,
        server_now: DateTime<Utc>,
    },
}

impl Descriptor {
    pub fn full(
        scope_id: &str,
        scope: &ScopeRow,
        artifact: &ArtifactRow,
        server_now: DateTime<Utc>,
    ) -> Self {
        Descriptor::Full {
            scope: descriptor_scope(
                scope_id,
                &scope.service,
                &scope.environment,
                Some(&artifact.scope_incarnation),
            ),
            revision: artifact.revision,
            artifact_id: artifact.id.clone(),
            head_revision: scope.head_revision,
            compressed_bytes: artifact.compressed_bytes,
            decoded_bytes: artifact.decoded_bytes,
            payload_sha256: artifact.payload_sha256.clone(),
            server_now,
        }
    }

    pub fn disabled(
        scope_id: &str,
        service: &str,
        environment: &str,
        code: &str,
        message: &str,
        server_now: DateTime<Utc>,
    ) -> Self {
        Descriptor::Disabled {
            scope: descriptor_scope(scope_id, service, environment, None),
            code: code.to_owned(),
            message: message.to_owned(),
            server_now,
        }
    }

    pub fn artifact_id(&self) -> Option<&str> {
        match self {
            Descriptor::Full { artifact_id, .. } => Some(artifact_id),
            Descriptor::Disabled { .. } => None,
        }
    }

    /// The answer's JSON text, in the hosted API's field order; without `serverNow` for the
    /// validator.
    fn text(&self, with_now: bool) -> String {
        let scope_text = |scope: &Value| {
            let object = scope.as_object().cloned().unwrap_or_default();
            let mut parts = Vec::new();
            for key in ["scopeId", "service", "environment", "incarnation"] {
                if let Some(value) = object.get(key) {
                    parts.push(format!("\"{key}\":{value}"));
                }
            }
            format!("{{{}}}", parts.join(","))
        };
        let now = |at: &DateTime<Utc>| {
            if with_now {
                format!(",\"serverNow\":{}", Value::String(format_datetime(at)))
            } else {
                String::new()
            }
        };
        match self {
            Descriptor::Full {
                scope,
                revision,
                artifact_id,
                head_revision,
                compressed_bytes,
                decoded_bytes,
                payload_sha256,
                server_now,
            } => format!(
                "{{\"format\":\"struct-config/1\",\"scope\":{},\"kind\":\"full\",\"base\":null,\"result\":{{\"revision\":{revision},\"artifactId\":{}}},\"head\":{{\"revision\":{head_revision}}},\"compressedBytes\":{compressed_bytes},\"decodedBytes\":{decoded_bytes},\"payloadSha256\":{}{}}}",
                scope_text(scope),
                Value::String(artifact_id.clone()),
                Value::String(payload_sha256.clone()),
                now(server_now)
            ),
            Descriptor::Disabled {
                scope,
                code,
                message,
                server_now,
            } => format!(
                "{{\"format\":\"struct-config/1\",\"scope\":{},\"kind\":\"disabled\",\"reason\":{{\"code\":{},\"message\":{}}}{}}}",
                scope_text(scope),
                Value::String(code.clone()),
                Value::String(message.clone()),
                now(server_now)
            ),
        }
    }

    /// The answer's body.
    pub fn body(&self) -> Vec<u8> {
        self.text(true).into_bytes()
    }

    /// A weak validator of the configuration's identity. `serverNow` changes on every answer, so it
    /// is left out; the head is in, so a new publication shows while its package is preparing.
    pub fn etag(&self) -> String {
        format!(
            "W/\"{}\"",
            hex(digest::digest(&digest::SHA256, self.text(false).as_bytes()).as_ref())
        )
    }
}

/// Whether a conditional request may be answered 304: the caller's base is the current package,
/// and one of its validators matches. A disabled client holds no base.
pub fn is_unchanged(
    etag: &str,
    if_none_match: Option<&str>,
    base: Option<&str>,
    artifact_id: Option<&str>,
) -> bool {
    let Some(if_none_match) = if_none_match.filter(|value| !value.is_empty()) else {
        return false;
    };
    if base != artifact_id {
        return false;
    }
    let ours = etag.strip_prefix("W/").unwrap_or(etag);
    if_none_match.split(',').any(|part| {
        let part = part.trim();
        part == "*" || part.strip_prefix("W/").unwrap_or(part) == ours
    })
}

// ── The approved-client policy ──

/// Who the SDK says it is, from its headers. A header that does not parse sets `malformed`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientIdentity {
    pub client: Option<String>,
    pub client_version: Option<String>,
    pub native_package_version: Option<String>,
    pub native_module_version: Option<String>,
    pub capabilities: HashSet<String>,
    pub malformed: Vec<&'static str>,
}

impl ClientIdentity {
    /// Whether these headers describe the prepared Go protocol, not whether the caller may read.
    pub fn supports_prepared_go_rules(&self) -> bool {
        self.client.as_deref() == Some(GO_CLIENT)
            && self.client_version.as_deref() == Some(PREPARED_GO_VERSION)
            && self.malformed.is_empty()
            && PREPARED_GO_CAPABILITIES
                .iter()
                .all(|token| self.capabilities.contains(*token))
    }

    fn label(&self) -> String {
        match (&self.client, &self.client_version) {
            (Some(client), Some(version)) => format!("{client}/{version}"),
            (Some(client), None) => format!("{client}/None"),
            _ => "unidentified client".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyDecision {
    pub allowed: bool,
    pub code: String,
    pub message: String,
}

fn is_name(text: &str) -> bool {
    let bytes = text.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn is_version_text(text: &str) -> bool {
    let bytes = text.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'!' | b'_' | b'-'))
}

fn is_token(text: &str) -> bool {
    let bytes = text.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..].iter().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b':' | b'/' | b'.' | b'_' | b'+' | b'-')
        })
}

fn split_product(value: &str) -> Option<(String, String)> {
    let (name, version) = value.trim().split_once('/')?;
    (is_name(name) && is_version_text(version)).then(|| (name.to_owned(), version.to_owned()))
}

/// Who the SDK says it is.
pub fn parse_client_identity(
    client: Option<&str>,
    native: Option<&str>,
    capabilities: Option<&str>,
) -> ClientIdentity {
    let mut identity = ClientIdentity::default();
    if let Some(client) = client {
        match split_product(client) {
            Some((name, version)) => {
                identity.client = Some(name);
                identity.client_version = Some(version);
            }
            None => identity.malformed.push(CLIENT_HEADER),
        }
    }
    if let Some(native) = native {
        let (package, rest) = native.split_once(';').unwrap_or((native, ""));
        let module = rest.trim();
        match split_product(package) {
            Some((_, version)) if module.is_empty() || module.starts_with("module=") => {
                identity.native_package_version = Some(version);
                if !module.is_empty() {
                    let module_version = module.strip_prefix("module=").unwrap_or(module).trim();
                    if is_version_text(module_version) {
                        identity.native_module_version = Some(module_version.to_owned());
                    } else {
                        identity.malformed.push(NATIVE_HEADER);
                    }
                }
            }
            _ => identity.malformed.push(NATIVE_HEADER),
        }
    }
    if let Some(capabilities) = capabilities {
        let tokens: Vec<&str> = capabilities.split_whitespace().collect();
        if tokens.len() > MAX_CAPABILITIES || !tokens.iter().all(|token| is_token(token)) {
            identity.malformed.push(CAPABILITIES_HEADER);
        } else {
            identity.capabilities = tokens.into_iter().map(str::to_owned).collect();
        }
    }
    identity
}

/// The runtime a known client captures in.
pub fn client_runtime(client: Option<&str>) -> Option<&'static str> {
    match client? {
        "struct-sdk-python" => Some("python"),
        "struct-sdk-node" => Some("node"),
        "struct-sdk-ruby" => Some("ruby"),
        "struct-sdk-rust" => Some("rust"),
        _ => None,
    }
}

/// How a client's registry spells versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scheme {
    Pep440,
    SemVer,
}

fn scheme(client: &str) -> Scheme {
    if matches!(client, "struct-sdk-node" | "struct-sdk-rust") {
        Scheme::SemVer
    } else {
        Scheme::Pep440
    }
}

/// How SemVer precedence orders versions: the release, then no pre-release above any, then the
/// pre-release's identifiers (numbers below text).
type SemVerKey = (u64, u64, u64, bool, Vec<(u8, u64, String)>);

/// A SemVer 2.0.0 version, ordered by precedence; build metadata never orders.
#[derive(Debug, Clone)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Vec<Result<u64, String>>,
    build: Option<String>,
}

impl SemVer {
    fn parse(text: &str) -> Option<Self> {
        let (core, build) = match text.split_once('+') {
            Some((core, build)) => (core, Some(build)),
            None => (text, None),
        };
        if let Some(build) = build {
            if build.is_empty()
                || !build.split('.').all(|p| {
                    !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
            {
                return None;
            }
        }
        let (numbers, prerelease) = match core.split_once('-') {
            Some((numbers, pre)) => (numbers, Some(pre)),
            None => (core, None),
        };
        let number = |part: &str| -> Option<u64> {
            if part.is_empty()
                || !part.bytes().all(|b| b.is_ascii_digit())
                || (part.len() > 1 && part.starts_with('0'))
            {
                return None;
            }
            part.parse().ok()
        };
        let mut parts = numbers.split('.');
        let (major, minor, patch) = (
            number(parts.next()?)?,
            number(parts.next()?)?,
            number(parts.next()?)?,
        );
        if parts.next().is_some() {
            return None;
        }
        let mut identifiers = Vec::new();
        if let Some(pre) = prerelease {
            for part in pre.split('.') {
                if part.is_empty() || !part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                {
                    return None;
                }
                if part.bytes().all(|b| b.is_ascii_digit()) {
                    identifiers.push(Ok(number(part)?));
                } else {
                    identifiers.push(Err(part.to_owned()));
                }
            }
        }
        Some(Self {
            major,
            minor,
            patch,
            prerelease: identifiers,
            build: build.map(str::to_owned),
        })
    }

    fn key(&self) -> SemVerKey {
        (
            self.major,
            self.minor,
            self.patch,
            self.prerelease.is_empty(),
            self.prerelease
                .iter()
                .map(|part| match part {
                    Ok(number) => (0, *number, String::new()),
                    Err(text) => (1, 0, text.clone()),
                })
                .collect(),
        )
    }
}

#[derive(Debug, Clone)]
enum AnyVersion {
    Pep440(Version),
    SemVer(SemVer),
}

impl AnyVersion {
    fn parse(text: &str, scheme: Scheme) -> Option<Self> {
        match scheme {
            Scheme::SemVer => SemVer::parse(text).map(AnyVersion::SemVer),
            Scheme::Pep440 => Version::from_str(text).ok().map(AnyVersion::Pep440),
        }
    }

    fn below(&self, bound: &AnyVersion) -> bool {
        match (self, bound) {
            (AnyVersion::Pep440(a), AnyVersion::Pep440(b)) => a < b,
            (AnyVersion::SemVer(a), AnyVersion::SemVer(b)) => a.key() < b.key(),
            _ => false,
        }
    }

    fn equals(&self, other: &AnyVersion) -> bool {
        match (self, other) {
            (AnyVersion::Pep440(a), AnyVersion::Pep440(b)) => a == b,
            (AnyVersion::SemVer(a), AnyVersion::SemVer(b)) => a.key() == b.key(),
            _ => false,
        }
    }

    fn is_release(&self) -> bool {
        match self {
            AnyVersion::SemVer(v) => v.prerelease.is_empty() && v.build.is_none(),
            AnyVersion::Pep440(v) => v.pre().is_none() && v.dev().is_none() && v.local().is_empty(),
        }
    }

    /// `N` of exactly `0.dev<N>` (PEP 440) or `0.0.0-dev.<N>` (SemVer).
    fn private_build(&self) -> Option<u64> {
        match self {
            AnyVersion::SemVer(v) => {
                if (v.major, v.minor, v.patch) != (0, 0, 0) || v.build.is_some() {
                    return None;
                }
                match v.prerelease.as_slice() {
                    [Err(dev), Ok(build)] if dev == "dev" => Some(*build),
                    _ => None,
                }
            }
            AnyVersion::Pep440(v) => {
                if v.epoch() != 0
                    || v.release() != [0]
                    || v.pre().is_some()
                    || v.post().is_some()
                    || !v.local().is_empty()
                {
                    return None;
                }
                v.dev()
            }
        }
    }
}

fn private_label(scheme: Scheme, build: u64) -> String {
    match scheme {
        Scheme::SemVer => format!("0.0.0-dev.{build}"),
        Scheme::Pep440 => format!("0.dev{build}"),
    }
}

/// Approval for private builds. `min_build` `None` admits every build not blocked.
#[derive(Debug, Clone, Default, Serialize)]
pub struct PrivateBuildRule {
    pub min_build: Option<u64>,
    pub blocked_builds: Vec<u64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct NativeRule {
    pub min_module_version: Option<String>,
    pub private_builds: Option<PrivateBuildRule>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ClientRule {
    pub min_version: Option<String>,
    pub max_version: Option<String>,
    pub blocked_versions: Vec<String>,
    pub native: Option<NativeRule>,
    pub required_capabilities: Vec<String>,
    pub allow_prerelease: bool,
    pub private_builds: Option<PrivateBuildRule>,
}

/// Which SDK builds receive configuration. Clients it does not name are refused.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ClientPolicy {
    pub clients: BTreeMap<String, ClientRule>,
}

impl ClientPolicy {
    /// The policy SDK releases are held to.
    pub fn standard() -> Self {
        let mut clients = BTreeMap::new();
        clients.insert(
            "struct-sdk-python".to_owned(),
            ClientRule {
                min_version: Some("0.5.23".into()),
                private_builds: Some(PrivateBuildRule::default()),
                native: Some(NativeRule {
                    min_module_version: Some("0.1.13".into()),
                    private_builds: Some(PrivateBuildRule::default()),
                }),
                required_capabilities: vec![
                    "config:struct-config/1".into(),
                    "artifact:sil-definition/1".into(),
                    "native:cpython312".into(),
                    "remote-disable".into(),
                ],
                ..ClientRule::default()
            },
        );
        clients.insert(
            "struct-sdk-node".to_owned(),
            ClientRule {
                private_builds: Some(PrivateBuildRule::default()),
                native: Some(NativeRule {
                    min_module_version: None,
                    private_builds: Some(PrivateBuildRule::default()),
                }),
                required_capabilities: vec![
                    "config:struct-config/1".into(),
                    "artifact:sil-definition/1".into(),
                    "native:node-js".into(),
                    "remote-disable".into(),
                ],
                ..ClientRule::default()
            },
        );
        Self { clients }
    }

    pub fn evaluate(&self, identity: &ClientIdentity) -> PolicyDecision {
        self.evaluate_with_ruby_preview(identity, None)
    }

    fn evaluate_with_ruby_preview(
        &self,
        identity: &ClientIdentity,
        ruby_preview: Option<&super::RubyPreview>,
    ) -> PolicyDecision {
        let deny = |code: &str, message: String| PolicyDecision {
            allowed: false,
            code: code.to_owned(),
            message,
        };
        if !identity.malformed.is_empty() {
            return deny(
                "client_malformed",
                format!("Malformed header(s): {}.", identity.malformed.join(", ")),
            );
        }
        let (Some(client), Some(client_version)) = (&identity.client, &identity.client_version)
        else {
            return deny(
                "client_missing",
                format!("{CLIENT_HEADER} is required for Observation delivery."),
            );
        };
        if client == GO_CLIENT {
            return deny(
                "client_unknown",
                "The Go publication enrollment does not enable runtime delivery.".into(),
            );
        }
        let label = identity.label();
        if client == "struct-sdk-ruby" {
            let Some(rule) = ruby_preview else {
                return deny(
                    "ruby_preview_not_enrolled",
                    "Ruby Observations are not enabled for this scope.".into(),
                );
            };
            if client_version != &rule.gem_version {
                return deny(
                    "ruby_preview_version_not_approved",
                    format!("{label} is not the approved Ruby preview build."),
                );
            }
            return capability_decision(
                identity,
                &label,
                [
                    "config:struct-config/1",
                    "artifact:sil-definition/1",
                    "remote-disable",
                    "proof:ruby-prepared-source/1",
                    "boundary:ruby-instance-method/1",
                    "delivery:struct-compact/2",
                ],
            );
        }
        let Some(rule) = self.clients.get(client) else {
            return deny(
                "client_unknown",
                format!("{client} is not an approved Observation client."),
            );
        };
        let scheme = scheme(client);
        let bound = |text: &str| AnyVersion::parse(text, scheme);
        if client == "struct-sdk-rust"
            && rule
                .min_version
                .iter()
                .chain(&rule.max_version)
                .chain(&rule.blocked_versions)
                .chain(
                    rule.native
                        .as_ref()
                        .and_then(|n| n.min_module_version.as_ref()),
                )
                .any(|text| bound(text).is_none())
        {
            return deny(
                "version_policy_invalid",
                format!("{client} has an invalid version restriction."),
            );
        }
        let Some(version) = AnyVersion::parse(client_version, scheme) else {
            return deny(
                "version_malformed",
                format!("{label} has an unparseable version."),
            );
        };
        match version.private_build() {
            Some(build) => {
                if let Some(denied) = check_private_build(
                    rule.private_builds.as_ref(),
                    build,
                    "version",
                    &label,
                    scheme,
                ) {
                    return deny(&denied.0, denied.1);
                }
            }
            None => {
                if !rule.allow_prerelease && !version.is_release() {
                    return deny(
                        "version_prerelease",
                        format!("{label} is a prerelease build; only releases are approved."),
                    );
                }
                if let Some(min) = &rule.min_version {
                    if bound(min).is_some_and(|min| version.below(&min)) {
                        return deny(
                            "version_below_minimum",
                            format!("{label} is below the minimum {min}."),
                        );
                    }
                }
                if let Some(max) = &rule.max_version {
                    if bound(max).is_some_and(|max| max.below(&version)) {
                        return deny(
                            "version_above_maximum",
                            format!("{label} is above the maximum {max}."),
                        );
                    }
                }
                if rule
                    .blocked_versions
                    .iter()
                    .any(|blocked| bound(blocked).is_some_and(|b| version.equals(&b)))
                {
                    return deny("version_blocked", format!("{label} is a blocked release."));
                }
            }
        }
        if let Some(native) = &rule.native {
            if native.min_module_version.is_some() || native.private_builds.is_some() {
                let Some(module_text) = &identity.native_module_version else {
                    return deny(
                        "native_module_missing",
                        format!("{label} reports no loaded native module."),
                    );
                };
                let Some(module) = AnyVersion::parse(module_text, scheme) else {
                    return deny(
                        "native_module_malformed",
                        format!("{label} has an unparseable native module version."),
                    );
                };
                match module.private_build() {
                    Some(build) => {
                        let subject_label = format!("{label} native module {module_text}");
                        if let Some(denied) = check_private_build(
                            native.private_builds.as_ref(),
                            build,
                            "native_module",
                            &subject_label,
                            scheme,
                        ) {
                            return deny(&denied.0, denied.1);
                        }
                    }
                    None => {
                        if !rule.allow_prerelease && !module.is_release() {
                            return deny(
                                "native_module_prerelease",
                                format!("{label} loads a prerelease native module."),
                            );
                        }
                        if let Some(min) = &native.min_module_version {
                            if bound(min).is_some_and(|min| module.below(&min)) {
                                return deny(
                                    "native_module_below_minimum",
                                    format!("{label} native module {module_text} is below the minimum {min}."),
                                );
                            }
                        }
                    }
                }
            }
        }
        capability_decision(
            identity,
            &label,
            rule.required_capabilities.iter().map(String::as_str),
        )
    }
}

fn capability_decision<'a>(
    identity: &ClientIdentity,
    label: &str,
    required: impl IntoIterator<Item = &'a str>,
) -> PolicyDecision {
    let mut missing: Vec<&str> = required
        .into_iter()
        .filter(|token| !identity.capabilities.contains(*token))
        .collect();
    missing.sort();
    if missing.is_empty() {
        PolicyDecision {
            allowed: true,
            code: "approved".into(),
            message: format!("{label} is approved."),
        }
    } else {
        PolicyDecision {
            allowed: false,
            code: "capability_missing".into(),
            message: format!(
                "{label} lacks required capabilities: {}.",
                missing.join(" ")
            ),
        }
    }
}

fn check_private_build(
    rule: Option<&PrivateBuildRule>,
    build: u64,
    subject: &str,
    label: &str,
    scheme: Scheme,
) -> Option<(String, String)> {
    let Some(rule) = rule else {
        return Some((
            format!("{subject}_private_not_approved"),
            format!("{label} is a private build; this policy does not approve it."),
        ));
    };
    if let Some(min) = rule.min_build.filter(|min| build < *min) {
        return Some((
            format!("{subject}_private_below_minimum"),
            format!(
                "{label} is below the minimum private build {}.",
                private_label(scheme, min)
            ),
        ));
    }
    if rule.blocked_builds.contains(&build) {
        return Some((
            format!("{subject}_private_blocked"),
            format!("{label} is a blocked private build."),
        ));
    }
    None
}

// ── Delivery status ──

/// The SDK's delivery readings from `X-Struct-Delivery`, version 1.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeliveryStatus {
    pub ok_age: Option<f64>,
    pub failure: Option<String>,
    pub failure_age: Option<f64>,
    pub probe: Option<String>,
    pub tick_age: Option<f64>,
    pub swap_age: Option<f64>,
    pub latest: Option<String>,
    pub refused: BTreeMap<String, u64>,
}

impl DeliveryStatus {
    /// Every refused count, added up without overflowing: Python's integers have no limit, and
    /// sixteen 20-digit counts can pass `u64`.
    pub fn refused_total(&self) -> u64 {
        self.refused.values().copied().fold(0, u64::saturating_add)
    }

    /// Something a person may need to see: a failure more recent than the last success, a failed
    /// start probe, or records refused at admission.
    pub fn worth_reporting(&self) -> bool {
        let failing = match self.latest.as_deref() {
            Some(latest) => latest == "failure",
            None => self
                .failure_age
                .is_some_and(|failure| self.ok_age.is_none_or(|ok| failure < ok)),
        };
        let probe_failed =
            self.ok_age.is_none() && self.probe.as_deref().is_some_and(|probe| probe != "ok");
        failing || probe_failed || self.refused_total() > 0
    }
}

fn delivery_token(text: &str) -> bool {
    (1..=40).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn delivery_age(text: &str) -> Option<f64> {
    let age: f64 = text.parse().ok()?;
    (age.is_finite() && (0.0..=1e9).contains(&age)).then_some(age)
}

/// The header's readings, or `None` when it is absent or not version 1. What does not parse is left
/// out; the request never fails on this.
pub fn parse_delivery_status(value: Option<&str>) -> Option<DeliveryStatus> {
    let value = value.filter(|v| !v.is_empty())?;
    let mut pairs: BTreeMap<String, String> = BTreeMap::new();
    for part in value.split(';') {
        let (key, item) = part.trim().split_once('=').unwrap_or((part.trim(), ""));
        if !key.is_empty() && !item.is_empty() && !pairs.contains_key(key) {
            pairs.insert(key.to_owned(), item.trim().to_owned());
        }
    }
    if pairs.get("v").map(String::as_str) != Some("1") {
        return None;
    }
    let mut refused = BTreeMap::new();
    for entry in pairs
        .get("refused")
        .map(String::as_str)
        .unwrap_or("")
        .split(',')
        .take(16)
    {
        let (reason, count) = entry.split_once(':').unwrap_or((entry, ""));
        if delivery_token(reason)
            && (1..=20).contains(&count.len())
            && count.bytes().all(|b| b.is_ascii_digit())
        {
            refused.insert(reason.to_owned(), count.parse().unwrap_or(u64::MAX));
        }
    }
    let token = |key: &str| pairs.get(key).filter(|v| delivery_token(v)).cloned();
    Some(DeliveryStatus {
        ok_age: pairs.get("ok_age").and_then(|v| delivery_age(v)),
        failure: token("failure"),
        failure_age: pairs.get("failure_age").and_then(|v| delivery_age(v)),
        probe: token("probe"),
        tick_age: pairs.get("tick_age").and_then(|v| delivery_age(v)),
        swap_age: pairs.get("swap_age").and_then(|v| delivery_age(v)),
        latest: pairs
            .get("latest")
            .filter(|v| *v == "ok" || *v == "failure")
            .cloned(),
        refused,
    })
}

/// The (service, environment, runtime) triples this process has recorded, so polls skip repeat
/// writes. Concurrent first polls may each write; past the limit the memory starts over.
#[derive(Default)]
pub struct RecordedRuntimes(Mutex<HashSet<(String, String, String)>>);

pub const MAX_REMEMBERED_CLIENT_RUNTIMES: usize = 50_000;

impl RecordedRuntimes {
    pub fn contains(&self, key: &(String, String, String)) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(key)
    }

    pub fn insert(&self, key: (String, String, String)) {
        let mut seen = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if seen.len() >= MAX_REMEMBERED_CLIENT_RUNTIMES {
            seen.clear();
        }
        seen.insert(key);
    }
}

/// A log event when a poll's delivery status is worth a person's attention.
pub fn report_delivery(service: &str, environment: &str, status: &DeliveryStatus) {
    if !status.worth_reporting() {
        return;
    }
    let refused: Vec<String> = status
        .refused
        .iter()
        .map(|(reason, count)| format!("{reason}:{count}"))
        .collect();
    tracing::warn!(
        target: "struct_api::observations",
        service,
        environment,
        ok_age_s = status.ok_age,
        failure = status.failure.as_deref(),
        failure_age_s = status.failure_age,
        probe = status.probe.as_deref(),
        tick_age_s = status.tick_age,
        swap_age_s = status.swap_age,
        refused = status.refused_total(),
        refused_by_reason = %refused.join(","),
        latest = status.latest.as_deref(),
        "observation delivery status"
    );
}

// ── The runtime reads ──

/// Why a runtime read could not be answered.
fn configuration_unavailable(error: super::store::StoreError) -> super::error::ObservationError {
    configuration_unavailable_reason(error)
}

fn configuration_unavailable_reason(
    reason: impl std::fmt::Display,
) -> super::error::ObservationError {
    tracing::warn!(error = %reason, "Observation configuration storage is unavailable");
    super::error::ObservationError::new(
        503,
        "configuration_unavailable",
        "Configuration storage is temporarily unavailable.",
    )
}

/// Verify artifact payload bytes against the row's declared compressed size and SHA-256 digest.
///
/// Hashes in 1 MiB pieces and yields between chunks (matching Python's `_hash_chunk`) so large
/// payloads up to 256 MiB cannot monopolize a Tokio worker thread.
async fn validate_artifact_payload(artifact: &ArtifactRow, payload: &[u8]) -> Result<(), String> {
    const HASH_CHUNK_BYTES: usize = 1024 * 1024;
    let expected_size = usize::try_from(artifact.compressed_bytes).map_err(|_| {
        format!(
            "artifact {} has negative compressed_bytes ({})",
            artifact.id, artifact.compressed_bytes
        )
    })?;
    if expected_size > super::artifacts::MAX_COMPRESSED_BYTES {
        return Err(format!(
            "artifact {} compressed_bytes ({expected_size}) exceeds read limit",
            artifact.id
        ));
    }
    if payload.len() != expected_size {
        return Err(format!(
            "artifact {} payload length ({}) does not match compressed_bytes ({expected_size})",
            artifact.id,
            payload.len()
        ));
    }
    let mut ctx = digest::Context::new(&digest::SHA256);
    for (idx, chunk) in payload.chunks(HASH_CHUNK_BYTES).enumerate() {
        if idx > 0 {
            tokio::task::yield_now().await;
        }
        ctx.update(chunk);
    }
    let actual_sha256 = hex(ctx.finish().as_ref());
    if actual_sha256 != artifact.payload_sha256 {
        return Err(format!(
            "artifact {} payload SHA-256 mismatch (expected {}, got {actual_sha256})",
            artifact.id, artifact.payload_sha256
        ));
    }
    Ok(())
}

fn is_active_incarnation(scope: &ScopeRow, incarnation: &str) -> bool {
    scope.incarnation == incarnation && scope.archived_at.is_none()
}

fn runtime_descriptor(
    scope_id: &str,
    scope: ScopeRow,
    artifact: Option<ArtifactRow>,
    now: DateTime<Utc>,
) -> Result<Descriptor, super::error::ObservationError> {
    let artifact = match artifact {
        Some(artifact) => artifact,
        None if scope.head_revision == 0 => empty_artifact(&scope),
        None => {
            return Err(super::error::ObservationError::new(
                503,
                "configuration_preparing",
                "The first configuration is still preparing.",
            ));
        }
    };
    Ok(Descriptor::full(scope_id, &scope, &artifact, now))
}

impl super::service::Observations {
    /// The refusal for every SDK while the store withholds Observations
    /// ([`super::store::ObservationTx::withheld`]), read fresh on every request.
    pub async fn switch_refusal(
        &self,
    ) -> Result<Option<&'static str>, super::error::ObservationError> {
        let mut tx = self
            .store
            .begin()
            .await
            .map_err(configuration_unavailable)?;
        let off = tx
            .withheld(false)
            .await
            .map_err(configuration_unavailable)?;
        drop(tx);
        Ok(off.then_some(OBSERVATIONS_TURNED_OFF))
    }

    pub fn evaluate_client(
        &self,
        identity: &ClientIdentity,
        service: &str,
        environment: &str,
    ) -> PolicyDecision {
        let decision = self.config.client_policy.evaluate_with_ruby_preview(
            identity,
            self.config.ruby_preview_for(service, environment),
        );
        tracing::info!(
            target: "struct_api::observations",
            allowed = decision.allowed,
            decision = %decision.code,
            client = identity.client.as_deref(),
            client_version = identity.client_version.as_deref(),
            native_module_version = identity.native_module_version.as_deref(),
            capabilities = identity.capabilities.len(),
            "observation client policy decision"
        );
        decision
    }

    /// The newest built full package of a pair, as a descriptor. A pair with nothing published is
    /// offered an empty package.
    pub async fn runtime_config(
        &self,
        scope_id: &str,
        service: &str,
        environment: &str,
        now: DateTime<Utc>,
    ) -> Result<Descriptor, super::error::ObservationError> {
        let (scope, artifact, server_now) =
            match self.runtime_snapshot(service, environment).await? {
                None => (empty_scope(service, environment, now), None, now),
                Some(snapshot) => (snapshot.scope, snapshot.artifact, snapshot.now),
            };
        runtime_descriptor(scope_id, scope, artifact, server_now)
    }

    /// Read a descriptor for a particular lifetime of an already authorized scope.
    /// Missing, archived and replaced scopes return `None`, not a synthetic empty descriptor.
    pub async fn runtime_config_for_incarnation(
        &self,
        scope_id: &str,
        service: &str,
        environment: &str,
        incarnation: &str,
    ) -> Result<Option<Descriptor>, super::error::ObservationError> {
        self.runtime_snapshot(service, environment)
            .await?
            .filter(|snapshot| is_active_incarnation(&snapshot.scope, incarnation))
            .map(|snapshot| {
                runtime_descriptor(scope_id, snapshot.scope, snapshot.artifact, snapshot.now)
            })
            .transpose()
    }

    async fn runtime_snapshot(
        &self,
        service: &str,
        environment: &str,
    ) -> Result<Option<RuntimeSnapshot>, super::error::ObservationError> {
        let mut tx = self
            .store
            .begin()
            .await
            .map_err(configuration_unavailable)?;
        tx.runtime_snapshot(service, environment)
            .await
            .map_err(configuration_unavailable)
    }

    /// Note that an approved SDK of `runtime` polls this pair, once per process. Never fails the
    /// poll: trouble is logged and the next poll tries again.
    pub async fn record_client_runtime(&self, service: &str, environment: &str, runtime: &str) {
        let key = (
            service.to_owned(),
            environment.to_owned(),
            runtime.to_owned(),
        );
        if self.recorded_runtimes.contains(&key) {
            return;
        }
        let outcome = async {
            let mut tx = self.store.begin().await?;
            tx.record_client_runtime(service, environment, runtime)
                .await?;
            tx.commit().await
        }
        .await;
        match outcome {
            Ok(()) => self.recorded_runtimes.insert(key),
            Err(error) => tracing::warn!(%error, "couldn't record an Observation client runtime"),
        }
    }

    /// The exact stored bytes of a finished package of this pair's scope.
    pub async fn runtime_artifact(
        &self,
        service: &str,
        environment: &str,
        artifact_id: &str,
        now: DateTime<Utc>,
    ) -> Result<ArtifactRow, super::error::ObservationError> {
        self.read_runtime_artifact(service, environment, artifact_id, None, now)
            .await
    }

    /// Read a package only for the given active lifetime of an already authorized scope.
    pub async fn runtime_artifact_for_incarnation(
        &self,
        service: &str,
        environment: &str,
        artifact_id: &str,
        incarnation: &str,
        now: DateTime<Utc>,
    ) -> Result<ArtifactRow, super::error::ObservationError> {
        self.read_runtime_artifact(service, environment, artifact_id, Some(incarnation), now)
            .await
    }

    async fn read_runtime_artifact(
        &self,
        service: &str,
        environment: &str,
        artifact_id: &str,
        incarnation: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<ArtifactRow, super::error::ObservationError> {
        let mut tx = self
            .store
            .begin()
            .await
            .map_err(configuration_unavailable)?;
        let artifact = if artifact_id.starts_with("empty_") {
            let snapshot = tx
                .runtime_snapshot(service, environment)
                .await
                .map_err(configuration_unavailable)?;
            let scope = match snapshot {
                None if incarnation.is_none() => Some(empty_scope(service, environment, now)),
                Some(snapshot)
                    if snapshot.scope.head_revision == 0
                        && snapshot.artifact.is_none()
                        && incarnation
                            .is_none_or(|value| is_active_incarnation(&snapshot.scope, value)) =>
                {
                    Some(snapshot.scope)
                }
                _ => None,
            };
            scope
                .map(|scope| empty_artifact(&scope))
                .filter(|artifact| artifact.id == artifact_id)
        } else {
            let artifact = tx
                .runtime_artifact(service, environment, artifact_id)
                .await
                .map_err(configuration_unavailable)?;
            match (incarnation, artifact) {
                (Some(incarnation), Some(artifact))
                    if artifact.scope_incarnation == incarnation
                        && tx
                            .scope(&artifact.scope_id)
                            .await
                            .map_err(configuration_unavailable)?
                            .is_some_and(|scope| is_active_incarnation(&scope, incarnation)) =>
                {
                    Some(artifact)
                }
                (Some(_), _) => None,
                (None, artifact) => artifact,
            }
        };
        drop(tx);
        let mut artifact = artifact.ok_or_else(|| {
            super::error::ObservationError::new(
                404,
                "artifact_not_found",
                "No verified artifact matches this scope.",
            )
        })?;
        // Hydrate Blob-backed artifacts outside the database transaction so remote object-storage
        // I/O never holds a pool connection. Copied rows with `blob_key` set always read from Blob.
        if artifact.blob_key.is_some() {
            let reader = self.artifact_blobs.as_ref().ok_or_else(|| {
                configuration_unavailable_reason(format!(
                    "artifact {} is Blob-backed but no artifact blob reader is configured",
                    artifact.id
                ))
            })?;
            let bytes = reader.read_artifact(&artifact).await.map_err(|reason| {
                configuration_unavailable_reason(format!(
                    "artifact {} Blob hydration failed: {reason}",
                    artifact.id
                ))
            })?;
            artifact.payload = Some(bytes);
        }
        let payload = artifact.payload.as_deref().ok_or_else(|| {
            configuration_unavailable_reason(format!(
                "artifact {} has neither inline payload nor Blob bytes",
                artifact.id
            ))
        })?;
        validate_artifact_payload(&artifact, payload)
            .await
            .map_err(configuration_unavailable_reason)?;
        Ok(artifact)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(client: &str, native: Option<&str>, capabilities: &str) -> ClientIdentity {
        parse_client_identity(Some(client), native, Some(capabilities))
    }

    const PYTHON_CAPS: &str =
        "config:struct-config/1 artifact:sil-definition/1 native:cpython312 remote-disable";

    #[test]
    fn the_policy_decides_as_the_hosted_api_does() {
        let policy = ClientPolicy::standard();
        let decide = |client: &str, native: Option<&str>, caps: &str| {
            policy.evaluate(&identity(client, native, caps)).code
        };
        assert_eq!(
            decide(
                "struct-sdk-python/0.5.23",
                Some("struct-sdk-native/0.1.13; module=0.1.13"),
                PYTHON_CAPS
            ),
            "approved"
        );
        assert_eq!(
            decide(
                "struct-sdk-python/0.5.22",
                Some("struct-sdk-native/0.1.13; module=0.1.13"),
                PYTHON_CAPS
            ),
            "version_below_minimum"
        );
        assert_eq!(
            decide(
                "struct-sdk-python/0.dev120",
                Some("struct-sdk-native/0.dev7; module=0.dev7"),
                PYTHON_CAPS
            ),
            "approved"
        );
        assert_eq!(
            decide(
                "struct-sdk-python/0.6.0rc1",
                Some("struct-sdk-native/0.1.13; module=0.1.13"),
                PYTHON_CAPS
            ),
            "version_prerelease"
        );
        assert_eq!(
            decide("struct-sdk-python/0.6.0", None, PYTHON_CAPS),
            "native_module_missing"
        );
        assert_eq!(
            decide(
                "struct-sdk-python/0.6.0",
                Some("struct-sdk-native/0.1.13; module=0.1.12"),
                PYTHON_CAPS
            ),
            "native_module_below_minimum"
        );
        assert_eq!(
            decide(
                "struct-sdk-python/0.6.0",
                Some("struct-sdk-native/0.1.13; module=0.1.13"),
                "remote-disable"
            ),
            "capability_missing"
        );
        assert_eq!(decide("someone-else/1.0", None, ""), "client_unknown");
        assert_eq!(decide("Not A Client", None, ""), "client_malformed");
        let node = "config:struct-config/1 artifact:sil-definition/1 native:node-js remote-disable";
        assert_eq!(
            decide(
                "struct-sdk-node/0.0.0-dev.5",
                Some("struct-sdk-node/0.0.0-dev.5; module=0.0.0-dev.5"),
                node
            ),
            "approved"
        );
        assert_eq!(
            decide(
                "struct-sdk-node/1.2.3-beta",
                Some("struct-sdk-node/0.0.0-dev.5; module=0.0.0-dev.5"),
                node
            ),
            "version_prerelease"
        );
        assert_eq!(
            policy
                .evaluate(&parse_client_identity(None, None, None))
                .message,
            "X-Struct-Client is required for Observation delivery."
        );
    }

    #[test]
    fn recognizing_the_rust_runtime_does_not_approve_the_client() {
        assert_eq!(client_runtime(Some("struct-sdk-rust")), Some("rust"));
        let policy = ClientPolicy::standard();
        for client in ["struct-sdk-rust/1.0.0", "struct-sdk-rust/0.0.0-dev.12"] {
            let result = policy.evaluate(&identity(client, None, ""));
            assert!(!result.allowed);
            assert_eq!(result.code, "client_unknown");
        }
    }

    #[test]
    fn an_explicit_rust_rule_uses_semver() {
        let mut policy = ClientPolicy::standard();
        let private = identity("struct-sdk-rust/0.0.0-dev.12", None, "");
        policy
            .clients
            .insert("struct-sdk-rust".into(), ClientRule::default());
        assert_eq!(
            policy.evaluate(&private).code,
            "version_private_not_approved"
        );

        policy
            .clients
            .get_mut("struct-sdk-rust")
            .unwrap()
            .private_builds = Some(PrivateBuildRule::default());
        for (version, code) in [
            ("0.0.0-dev.12", "approved"),
            ("1.0.0", "approved"),
            ("1.0.0-rc.1", "version_prerelease"),
            ("0.dev12", "version_malformed"),
            ("1.0", "version_malformed"),
        ] {
            let client = format!("struct-sdk-rust/{version}");
            assert_eq!(
                policy.evaluate(&identity(&client, None, "")).code,
                code,
                "{client}"
            );
        }
    }

    #[test]
    fn an_invalid_rust_version_restriction_refuses_the_whole_rule() {
        let mut policy = ClientPolicy::standard();
        for mut rule in [
            ClientRule {
                min_version: Some("2.0".into()),
                ..ClientRule::default()
            },
            ClientRule {
                max_version: Some("0.9".into()),
                ..ClientRule::default()
            },
            ClientRule {
                blocked_versions: vec!["1.5.0".into(), "1.0".into()],
                ..ClientRule::default()
            },
            ClientRule {
                native: Some(NativeRule {
                    min_module_version: Some("2.0".into()),
                    ..NativeRule::default()
                }),
                ..ClientRule::default()
            },
        ] {
            rule.private_builds = Some(PrivateBuildRule::default());
            policy.clients.insert("struct-sdk-rust".into(), rule);
            for client in ["struct-sdk-rust/1.0.0", "struct-sdk-rust/0.0.0-dev.12"] {
                let result =
                    policy.evaluate(&identity(client, Some("example/1.0.0; module=1.0.0"), ""));
                assert!(!result.allowed);
                assert_eq!(result.code, "version_policy_invalid");
            }
        }
    }

    #[test]
    fn rust_release_private_and_native_rules_are_enforced_together() {
        let private = PrivateBuildRule {
            min_build: Some(12),
            blocked_builds: vec![13],
        };
        let mut rule = ClientRule {
            min_version: Some("1.0.0".into()),
            max_version: Some("2.0.0".into()),
            blocked_versions: vec!["1.5.0".into()],
            private_builds: Some(private.clone()),
            native: Some(NativeRule {
                min_module_version: Some("3.0.0".into()),
                private_builds: None,
            }),
            required_capabilities: vec!["remote-disable".into()],
            ..ClientRule::default()
        };
        let mut policy = ClientPolicy::standard();
        policy
            .clients
            .insert("struct-sdk-rust".into(), rule.clone());
        let check = |policy: &ClientPolicy, version, module, caps, expected: &str| {
            let client = format!("struct-sdk-rust/{version}");
            let native = format!("example/1.0.0; module={module}");
            let decision = policy.evaluate(&identity(&client, Some(&native), caps));
            assert_eq!(decision.code, expected, "{client} {native} {caps}");
            assert_eq!(decision.allowed, expected == "approved");
        };
        for (version, expected) in [
            ("0.9.9", "version_below_minimum"),
            ("1.0.0", "approved"),
            ("1.5.0", "version_blocked"),
            ("2.0.0", "approved"),
            ("2.0.1", "version_above_maximum"),
            ("1.1.0-rc.1", "version_prerelease"),
            ("0.0.0-dev.11", "version_private_below_minimum"),
            ("0.0.0-dev.12", "approved"),
            ("0.0.0-dev.13", "version_private_blocked"),
        ] {
            check(&policy, version, "3.0.0", "remote-disable", expected);
        }
        check(&policy, "1.0.0", "3.0.0", "", "capability_missing");
        for (module, expected) in [
            ("2.9.9", "native_module_below_minimum"),
            ("3.1.0-rc.1", "native_module_prerelease"),
            ("0.0.0-dev.12", "native_module_private_not_approved"),
            ("3.0", "native_module_malformed"),
        ] {
            check(&policy, "1.0.0", module, "remote-disable", expected);
        }
        rule.allow_prerelease = true;
        rule.native.as_mut().unwrap().private_builds = Some(private);
        policy.clients.insert("struct-sdk-rust".into(), rule);
        for (module, expected) in [
            ("3.1.0-rc.1", "approved"),
            ("0.0.0-dev.11", "native_module_private_below_minimum"),
            ("0.0.0-dev.12", "approved"),
            ("0.0.0-dev.13", "native_module_private_blocked"),
        ] {
            check(&policy, "1.1.0-rc.1", module, "remote-disable", expected);
        }
    }

    #[test]
    fn a_general_client_rule_does_not_approve_go_delivery() {
        let mut policy = ClientPolicy::standard();
        assert!(!policy.clients.contains_key("struct-sdk-go"));
        policy
            .clients
            .insert("struct-sdk-go".into(), ClientRule::default());
        let result = policy.evaluate(&identity("struct-sdk-go/0.1.0", None, ""));
        assert!(!result.allowed);
        assert_eq!(result.code, "client_unknown");
    }

    #[test]
    fn prepared_go_protocol_requires_the_exact_version_and_all_capabilities() {
        let capabilities = PREPARED_GO_CAPABILITIES.join(" ");
        let client = identity("struct-sdk-go/0.0.0", None, &capabilities);
        assert!(client.supports_prepared_go_rules());
        assert!(!ClientPolicy::standard().evaluate(&client).allowed);
        assert!(identity(
            "struct-sdk-go/0.0.0",
            None,
            &format!("{capabilities} extra")
        )
        .supports_prepared_go_rules());
        assert!(!identity("struct-sdk-go/0.0.1", None, &capabilities).supports_prepared_go_rules());
        assert!(!identity("struct-sdk-go/", None, &capabilities).supports_prepared_go_rules());
        assert!(!identity("struct-sdk-go/0.0.0", Some("bad"), &capabilities)
            .supports_prepared_go_rules());
        for missing in PREPARED_GO_CAPABILITIES {
            let remaining = PREPARED_GO_CAPABILITIES
                .into_iter()
                .filter(|token| *token != missing)
                .collect::<Vec<_>>()
                .join(" ");
            assert!(!identity("struct-sdk-go/0.0.0", None, &remaining).supports_prepared_go_rules());
        }
    }

    #[test]
    fn delivery_status_reads_version_one_and_ignores_what_does_not_parse() {
        let status = parse_delivery_status(Some("v=1; ok_age=12.3; failure=tls_untrusted; failure_age=3.2; probe=ok; refused=queue_full:12,BAD:1")).unwrap();
        assert_eq!(status.ok_age, Some(12.3));
        assert_eq!(status.refused.get("queue_full"), Some(&12));
        assert!(!status.refused.contains_key("BAD"));
        assert!(status.worth_reporting());
        assert!(parse_delivery_status(Some("v=2; ok_age=1")).is_none());
        assert!(!parse_delivery_status(Some("v=1; ok_age=1; failure_age=5"))
            .unwrap()
            .worth_reporting());
    }

    #[test]
    fn refused_counts_add_up_without_overflowing() {
        let status = parse_delivery_status(Some("v=1; refused=a:18446744073709551615,b:1"))
            .expect("two counts that are each valid");
        assert_eq!(status.refused_total(), u64::MAX);
        assert!(status.worth_reporting());
    }

    #[test]
    fn the_validator_matches_only_with_the_current_base() {
        let etag = "W/\"abc\"";
        assert!(is_unchanged(etag, Some("\"abc\""), Some("a1"), Some("a1")));
        assert!(is_unchanged(etag, Some("x, *"), Some("a1"), Some("a1")));
        assert!(!is_unchanged(etag, Some("W/\"abc\""), None, Some("a1")));
        assert!(is_unchanged(etag, Some("W/\"abc\""), None, None));
        assert!(!is_unchanged(etag, None, Some("a1"), Some("a1")));
    }

    #[test]
    fn the_empty_package_is_the_hosted_api_s_bytes() {
        assert_eq!(
            hex(digest::digest(&digest::SHA256, &EMPTY_PAYLOAD).as_ref()),
            "59869db34853933b239f1e2219cf7d431da006aa919635478511fabbfc8849d2"
        );
        assert_eq!(
            python_list(&["a", "b\u{e9}", "c"]),
            "[\"a\", \"b\\u00e9\", \"c\"]"
        );
    }

    #[test]
    fn descriptors_emit_scope_id_and_include_it_in_their_validator() {
        let now = DateTime::parse_from_rfc3339("2026-12-03T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let scope = empty_scope("checkout", "production", now);
        let artifact = empty_artifact(&scope);

        let full_local = Descriptor::full("local", &scope, &artifact, now);
        let full_prod = Descriptor::full("prod-eu", &scope, &artifact, now);
        let full_text = String::from_utf8(full_local.body()).unwrap();
        assert!(
            full_text.contains(
                "\"scope\":{\"scopeId\":\"local\",\"service\":\"checkout\",\"environment\":\"production\",\"incarnation\":"
            ),
            "{full_text}"
        );
        let parsed_full: Value = serde_json::from_str(&full_text).unwrap();
        assert_eq!(parsed_full["scope"]["scopeId"], "local");
        assert_ne!(full_local.etag(), full_prod.etag());

        let disabled_local = Descriptor::disabled(
            "local",
            "checkout",
            "production",
            OBSERVATIONS_TURNED_OFF,
            OBSERVATIONS_TURNED_OFF_MESSAGE,
            now,
        );
        let disabled_prod = Descriptor::disabled(
            "prod-eu",
            "checkout",
            "production",
            OBSERVATIONS_TURNED_OFF,
            OBSERVATIONS_TURNED_OFF_MESSAGE,
            now,
        );
        let disabled_text = String::from_utf8(disabled_local.body()).unwrap();
        assert!(
            disabled_text.contains(
                "\"scope\":{\"scopeId\":\"local\",\"service\":\"checkout\",\"environment\":\"production\"}"
            ),
            "{disabled_text}"
        );
        let parsed_disabled: Value = serde_json::from_str(&disabled_text).unwrap();
        assert_eq!(parsed_disabled["scope"]["scopeId"], "local");
        assert!(parsed_disabled["scope"].get("incarnation").is_none());
        assert_ne!(disabled_local.etag(), disabled_prod.etag());
    }

    #[tokio::test]
    async fn runtime_artifact_hydrates_blobs_validates_integrity_and_never_returns_empty_on_faults()
    {
        use std::collections::HashMap;
        use std::sync::Arc;

        use async_trait::async_trait;

        use super::super::memory::MemoryObservations;
        use super::super::model::{OutboxRow, PublicationRow};
        use super::super::service::{Observations, ObservationsConfig};
        use super::super::store::{ArtifactBlobReader, ObservationStore};
        use crate::time::SystemClock;

        struct MapBlobReader {
            blobs: HashMap<String, Result<Vec<u8>, String>>,
        }

        #[async_trait]
        impl ArtifactBlobReader for MapBlobReader {
            async fn read_artifact(&self, artifact: &ArtifactRow) -> Result<Vec<u8>, String> {
                let key = artifact
                    .blob_key
                    .as_deref()
                    .ok_or_else(|| "missing blob_key".to_owned())?;
                self.blobs
                    .get(key)
                    .cloned()
                    .unwrap_or_else(|| Err("blob not found".to_owned()))
            }
        }

        let now = Utc::now();
        let store = Arc::new(MemoryObservations::new(Arc::new(SystemClock)));

        let seed_artifact = |store: Arc<MemoryObservations>,
                             revision: i64,
                             artifact_id: String,
                             compressed_bytes: i64,
                             payload_sha256: String,
                             blob_key: Option<String>,
                             payload: Option<Vec<u8>>| async move {
            let mut tx = store.begin().await.unwrap();
            let scope = tx
                .get_or_create_scope("checkout", "production", "scope-1", "inc-1")
                .await
                .unwrap();
            let pub_row = PublicationRow {
                id: format!("pub-{revision}"),
                scope_id: scope.id.clone(),
                draft_id: format!("draft-{revision}"),
                revision,
                target_revision: revision,
                expires_at: None,
                published_by: None,
                publisher: None,
                created_at: now,
            };
            let (pub_row, _) = tx.record_publication(pub_row).await.unwrap();
            let outbox_id = format!("outbox-{revision}");
            tx.enqueue_outbox(&pub_row, &outbox_id).await.unwrap();
            let outbox = OutboxRow {
                id: outbox_id,
                scope_id: scope.id.clone(),
                publication_id: pub_row.id.clone(),
                revision,
                attempts: 0,
                lease_expires_at: None,
                completed_at: None,
                created_at: now,
            };
            let row = ArtifactRow {
                id: artifact_id.clone(),
                scope_id: scope.id.clone(),
                scope_incarnation: scope.incarnation.clone(),
                format: "struct-config/1".into(),
                kind: "full".into(),
                revision,
                base_artifact_id: None,
                compressed_bytes,
                decoded_bytes: 10,
                payload_sha256,
                blob_key,
                payload,
                created_at: now,
            };
            tx.create_artifact(row, &[]).await.unwrap();
            tx.finish_artifact_build(&outbox, &artifact_id)
                .await
                .unwrap();
            tx.commit().await.unwrap();
        };

        let good_bytes = EMPTY_PAYLOAD.to_vec();
        let good_sha = hex(digest::digest(&digest::SHA256, &good_bytes).as_ref());

        // 1. Blob-only row (payload = None, blob_key = Some) -> hydrates to exact bytes.
        seed_artifact(
            store.clone(),
            1,
            "art_blob_ok".into(),
            good_bytes.len() as i64,
            good_sha.clone(),
            Some("observations/v1/ok.gz".into()),
            None,
        )
        .await;
        // 2. Copied row (both blob_key and inline payload) -> Blob takes precedence over inline.
        seed_artifact(
            store.clone(),
            2,
            "art_copied".into(),
            good_bytes.len() as i64,
            good_sha.clone(),
            Some("observations/v1/copied.gz".into()),
            Some(vec![0u8; good_bytes.len()]),
        )
        .await;
        // 3. Missing blob -> 503 configuration_unavailable.
        seed_artifact(
            store.clone(),
            3,
            "art_blob_missing".into(),
            good_bytes.len() as i64,
            good_sha.clone(),
            Some("observations/v1/missing.gz".into()),
            None,
        )
        .await;
        // 4. Size mismatch from blob -> 503 configuration_unavailable.
        seed_artifact(
            store.clone(),
            4,
            "art_blob_short".into(),
            good_bytes.len() as i64,
            good_sha.clone(),
            Some("observations/v1/short.gz".into()),
            None,
        )
        .await;
        // 5. SHA-256 mismatch from blob -> 503 configuration_unavailable.
        seed_artifact(
            store.clone(),
            5,
            "art_blob_bad_sha".into(),
            good_bytes.len() as i64,
            good_sha.clone(),
            Some("observations/v1/bad_sha.gz".into()),
            None,
        )
        .await;
        // 6. Both payload and blob_key are None -> 503 configuration_unavailable.
        seed_artifact(
            store.clone(),
            6,
            "art_null_both".into(),
            good_bytes.len() as i64,
            good_sha.clone(),
            None,
            None,
        )
        .await;
        // 7. Inline payload valid -> 200 with exact bytes.
        seed_artifact(
            store.clone(),
            7,
            "art_inline_ok".into(),
            good_bytes.len() as i64,
            good_sha.clone(),
            None,
            Some(good_bytes.clone()),
        )
        .await;
        // 8. Inline payload with wrong SHA-256 -> 503 configuration_unavailable.
        seed_artifact(
            store.clone(),
            8,
            "art_inline_bad_sha".into(),
            good_bytes.len() as i64,
            "0".repeat(64),
            None,
            Some(good_bytes.clone()),
        )
        .await;

        let mut blobs = HashMap::new();
        blobs.insert("observations/v1/ok.gz".into(), Ok(good_bytes.clone()));
        blobs.insert("observations/v1/copied.gz".into(), Ok(good_bytes.clone()));
        blobs.insert(
            "observations/v1/short.gz".into(),
            Ok(good_bytes[..5].to_vec()),
        );
        let mut flipped = good_bytes.clone();
        flipped[0] ^= 0xff;
        blobs.insert("observations/v1/bad_sha.gz".into(), Ok(flipped));

        let obs = Observations::new(store.clone(), ObservationsConfig::default())
            .with_artifact_blobs(Arc::new(MapBlobReader { blobs }));

        let ok = obs
            .runtime_artifact("checkout", "production", "art_blob_ok", now)
            .await
            .expect("blob-backed artifact should hydrate");
        assert_eq!(ok.payload.as_deref(), Some(good_bytes.as_slice()));

        let copied = obs
            .runtime_artifact("checkout", "production", "art_copied", now)
            .await
            .expect("copied artifact should hydrate from blob");
        assert_eq!(copied.payload.as_deref(), Some(good_bytes.as_slice()));

        // MemoryTx::artifact(..., true) matches PgObservations::artifact by suppressing retained
        // inline bytes whenever blob_key is set.
        {
            let mut tx = store.begin().await.unwrap();
            let raw_copied = tx.artifact("art_copied", true).await.unwrap().unwrap();
            assert_eq!(
                raw_copied.blob_key.as_deref(),
                Some("observations/v1/copied.gz")
            );
            assert!(raw_copied.payload.is_none());
            let raw_inline = tx.artifact("art_inline_ok", true).await.unwrap().unwrap();
            assert_eq!(raw_inline.payload.as_deref(), Some(good_bytes.as_slice()));
            tx.commit().await.unwrap();
        }

        let inline = obs
            .runtime_artifact("checkout", "production", "art_inline_ok", now)
            .await
            .expect("inline artifact should remain readable");
        assert_eq!(inline.payload.as_deref(), Some(good_bytes.as_slice()));

        for bad_id in [
            "art_blob_missing",
            "art_blob_short",
            "art_blob_bad_sha",
            "art_null_both",
            "art_inline_bad_sha",
        ] {
            let err = obs
                .runtime_artifact("checkout", "production", bad_id, now)
                .await
                .expect_err(&format!("{bad_id} must fail with 503"));
            assert_eq!(err.status.as_u16(), 503, "{bad_id}");
            assert_eq!(err.code, "configuration_unavailable", "{bad_id}");
        }

        // Without any blob reader configured, blob-backed artifacts return 503 while inline works.
        let obs_no_blob = Observations::new(store, ObservationsConfig::default());
        let err = obs_no_blob
            .runtime_artifact("checkout", "production", "art_blob_ok", now)
            .await
            .expect_err("blob artifact without reader must fail");
        assert_eq!(err.status.as_u16(), 503);
        assert_eq!(err.code, "configuration_unavailable");
        assert!(obs_no_blob
            .runtime_artifact("checkout", "production", "art_inline_ok", now)
            .await
            .is_ok());
    }
}
