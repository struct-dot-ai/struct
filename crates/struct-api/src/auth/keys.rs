//! Keys: their kinds, their scopes, how a new one is made and what is stored of it.
//!
//! | Kind | Looks like | Does |
//! |---|---|---|
//! | Administrator key | `ak-` and 43 characters | Everything; one per installation, made at first start |
//! | API key | `sk-v1.<installation>.<key id>.<nonce>.<tag>` or legacy `sk-` and 43 characters | What its scopes allow |
//! | Ingest key | `pk-v2.<installation>.<key id>.<nonce>.<tag>` | Sends telemetry, and reads Observation configuration |
//!
//! Only the SHA-256 of a key is stored, as lowercase hex. A key is shown once, when it is made.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ring::digest;
use ring::rand::{SecureRandom, SystemRandom};

use super::signing;

/// What a key is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyKind {
    Admin,
    Api,
    Ingest,
}

impl KeyKind {
    /// The `tokenType` the hosted API names this kind with.
    pub fn token_type(self) -> &'static str {
        match self {
            KeyKind::Admin => "admin_key",
            KeyKind::Api => "api_key",
            KeyKind::Ingest => "ingest_key",
        }
    }

    pub fn from_token_type(text: &str) -> Option<Self> {
        Some(match text {
            "admin_key" => KeyKind::Admin,
            "api_key" => KeyKind::Api,
            "ingest_key" => KeyKind::Ingest,
            _ => return None,
        })
    }

    /// The kind a presented key claims to be, from how it starts.
    pub fn of_presented(key: &str) -> Option<Self> {
        if key.starts_with(ADMIN_KEY_PREFIX) {
            Some(KeyKind::Admin)
        } else if key.starts_with(API_KEY_PREFIX) {
            Some(KeyKind::Api)
        } else if key.starts_with("pk-") {
            Some(KeyKind::Ingest)
        } else {
            None
        }
    }
}

pub const ADMIN_KEY_PREFIX: &str = "ak-";
pub const API_KEY_PREFIX: &str = "sk-";

/// What an API key may do. A key can do nothing its scopes do not name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Scope {
    DeploymentsWrite,
    TelemetryWrite,
    ObservationsRead,
    TelemetryRead,
    MonitorsRead,
    MonitorsWrite,
    ObservationsPublish,
    DashboardsRead,
    DashboardsWrite,
}

impl Scope {
    /// Every scope, in the order the hosted API lists them.
    pub const ALL: [Scope; 9] = [
        Scope::DeploymentsWrite,
        Scope::TelemetryWrite,
        Scope::ObservationsRead,
        Scope::TelemetryRead,
        Scope::MonitorsRead,
        Scope::MonitorsWrite,
        Scope::ObservationsPublish,
        Scope::DashboardsRead,
        Scope::DashboardsWrite,
    ];

    /// The scopes used by runtime SDKs. Cannot be combined with automation scopes (`OPENING_ROUTES`).
    pub const RUNTIME: [Scope; 2] = [Scope::TelemetryWrite, Scope::ObservationsRead];

    /// The scopes that open API routes. A key with one of them that calls a route needing another
    /// is told which is missing (`api_key_scope_required`); a key with none of them gets 401, as
    /// in the hosted API.
    pub const OPENING_ROUTES: [Scope; 6] = [
        Scope::TelemetryRead,
        Scope::MonitorsRead,
        Scope::MonitorsWrite,
        Scope::ObservationsPublish,
        Scope::DashboardsRead,
        Scope::DashboardsWrite,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Scope::DeploymentsWrite => "deployments:write",
            Scope::TelemetryWrite => "telemetry:write",
            Scope::ObservationsRead => "observations:read",
            Scope::TelemetryRead => "telemetry:read",
            Scope::MonitorsRead => "monitors:read",
            Scope::MonitorsWrite => "monitors:write",
            Scope::ObservationsPublish => "observations:publish",
            Scope::DashboardsRead => "dashboards:read",
            Scope::DashboardsWrite => "dashboards:write",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Scope::ALL.into_iter().find(|scope| scope.as_str() == text)
    }

    /// Every scope's text, for validation messages.
    pub fn names() -> Vec<&'static str> {
        Scope::ALL.iter().map(|scope| scope.as_str()).collect()
    }
}

/// 32 bytes from the system's secure random generator.
pub fn random_bytes() -> [u8; 32] {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("the system random generator works");
    bytes
}

/// 32 random bytes as base64url without padding: 43 characters.
pub fn random_text() -> String {
    URL_SAFE_NO_PAD.encode(random_bytes())
}

/// A new administrator key.
pub fn new_admin_key() -> String {
    format!("{ADMIN_KEY_PREFIX}{}", random_text())
}

/// A new API key.
pub fn new_api_key() -> String {
    format!("{API_KEY_PREFIX}{}", random_text())
}

/// Whether text has the shape of an administrator key this server makes.
pub fn is_admin_key_shape(text: &str) -> bool {
    text.strip_prefix(ADMIN_KEY_PREFIX).is_some_and(|rest| {
        rest.len() == 43
            && rest
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

/// What is stored of a key: the lowercase hex SHA-256 of its text.
pub fn key_hash(key: &str) -> String {
    let digest = digest::digest(&digest::SHA256, key.as_bytes());
    digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// What key lists show of a key: its first 8 characters, or for a signed key its scheme and
/// the first 4 characters of its nonce, since every signed key of an installation starts alike.
pub fn display_prefix(key: &str) -> String {
    if let Some(parsed) = signing::parse_api(key) {
        return format!("{}{}", signing::SIGNED_API_PREFIX, &parsed.nonce[..4]);
    }
    if let Some(parsed) = signing::parse(key) {
        return format!("{}{}", signing::SIGNED_PREFIX, &parsed.nonce[..4]);
    }
    key.chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_keys_have_their_kinds_shape() {
        let admin = new_admin_key();
        assert!(is_admin_key_shape(&admin));
        assert_eq!(KeyKind::of_presented(&admin), Some(KeyKind::Admin));
        let api = new_api_key();
        assert_eq!(api.len(), 46);
        assert_eq!(KeyKind::of_presented(&api), Some(KeyKind::Api));
        assert_ne!(new_api_key(), api);
    }

    #[test]
    fn the_stored_hash_is_the_hex_sha256_of_the_key() {
        assert_eq!(
            key_hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            key_hash(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn lists_show_eight_characters_of_a_key() {
        assert_eq!(display_prefix("sk-abcdefghijk"), "sk-abcde");
        assert_eq!(display_prefix("ak-abcdefghijk"), "ak-abcde");
    }

    #[test]
    fn scopes_read_and_write_their_names() {
        for scope in Scope::ALL {
            assert_eq!(Scope::parse(scope.as_str()), Some(scope));
        }
        assert_eq!(Scope::parse("unknown:scope"), None);
    }
}
