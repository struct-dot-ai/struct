//! Sign-in with keys.
//!
//! Every request names its key in `Authorization: Bearer <key>`. The route's contract says which
//! keys it takes ([`Credential`]); [`check`] finds the key, makes sure it is live and of a kind the
//! route takes, and returns the following errors.
//!
//! | Situation | Answer |
//! |---|---|
//! | No key, an unknown or expired key, or a kind of key the route does not take | 401 `Unauthorized` |
//! | An API key that has a scope opening routes, but not this route's | 403 `api_key_scope_required` |
//! | An API key with no scope opening routes, on a route that needs a scope | 401 |
//! | On a config route: an ingest key this installation did not sign, or the administrator key | 403 `observation_configuration_not_permitted` |
//! | On a config route: an API key without `observations:read` | 403 `api_key_scope_required` |
//! | The key store cannot be read | 503 `credential_store_unavailable` |
//!
//! All routes distinguish a store outage (503) from a rejected key (401 or 403).
//!
//! A server can sign callers in some other way too ([`crate::sign_in`]). Such a sign-in returns a
//! [`Caller::Vouched`]: it has checked the caller against the route itself, and gives the routes
//! what they record of it.

pub mod bootstrap;
pub mod keys;
pub mod signing;

pub use keys::{KeyKind, Scope};

use std::sync::Arc;

use chrono::{DateTime, Utc};
use http::HeaderValue;

use crate::contract::Credential;
use crate::error::ApiError;
use crate::observations::model::ObservationActor;
use crate::store::{KeyStore, Pair};
use signing::Verifier;

/// Who called: the key that signed the request in, or a caller another sign-in vouches for.
#[derive(Debug, Clone, PartialEq)]
pub enum Caller {
    Admin {
        key_id: String,
    },
    ApiKey {
        key_id: String,
        scopes: Vec<Scope>,
    },
    IngestKey {
        key_id: String,
    },
    /// A caller a sign-in other than this installation's keys found, and vouches may call the
    /// route it asked for: [`authorize`] lets it through every route.
    Vouched(Arc<Vouched>),
}

/// What the routes need of a caller that is not one of the installation's keys.
#[derive(Debug, Clone, PartialEq)]
pub struct Vouched {
    /// How a change records who made it, where a key is recorded as `token:<key id>`.
    pub actor: String,
    /// Its id wherever a key's id goes: the request log, the binding of a read's cursor, and the
    /// recheck of a publication under its lock.
    pub credential_id: String,
    /// Whether the rules for API keys apply to it, with their refusals: it attaches existing
    /// notification groups rather than configuring a monitor's delivery; its drafts only add
    /// Observations or end an overlay; it publishes and previews only drafts it created, and
    /// changes, ends and stops only the overlays and previews it published.
    pub key_rules: bool,
    /// Whether its sign-in found an administrator of the workspace: one may choose the home
    /// dashboard, and delete or restore a team dashboard someone else owns.
    pub admin: bool,
    /// How Observations record it, and how what it made is found again: by its kind and the
    /// fields that name it, or, for what a legacy credential made, by its credential id alone
    /// ([`ObservationActor::same_actor`]).
    pub observation_actor: ObservationActor,
}

impl Caller {
    /// The key's id; for a vouched caller, its credential id.
    pub fn key_id(&self) -> &str {
        match self {
            Caller::Admin { key_id }
            | Caller::ApiKey { key_id, .. }
            | Caller::IngestKey { key_id } => key_id,
            Caller::Vouched(vouched) => &vouched.credential_id,
        }
    }

    /// The kind of key; none for a vouched caller.
    pub fn kind(&self) -> Option<KeyKind> {
        match self {
            Caller::Admin { .. } => Some(KeyKind::Admin),
            Caller::ApiKey { .. } => Some(KeyKind::Api),
            Caller::IngestKey { .. } => Some(KeyKind::Ingest),
            Caller::Vouched(_) => None,
        }
    }

    /// Changes identify the caller as `token:<key id>`.
    pub fn actor(&self) -> String {
        match self {
            Caller::Vouched(vouched) => vouched.actor.clone(),
            _ => format!("token:{}", self.key_id()),
        }
    }

    /// Whether the rules for API keys apply ([`Vouched::key_rules`]).
    pub fn key_rules(&self) -> bool {
        match self {
            Caller::ApiKey { .. } => true,
            Caller::Vouched(vouched) => vouched.key_rules,
            Caller::Admin { .. } | Caller::IngestKey { .. } => false,
        }
    }

    /// How Observations record the caller: a key by its id.
    pub fn observation_actor(&self) -> ObservationActor {
        match self {
            Caller::Vouched(vouched) => vouched.observation_actor.clone(),
            _ => ObservationActor::key(self.key_id()),
        }
    }

    fn has_scope(&self, scope: Scope) -> bool {
        matches!(self, Caller::ApiKey { scopes, .. } if scopes.contains(&scope))
    }
}

/// The key in an `Authorization` header: `Bearer <key>`, the scheme in any case.
pub fn bearer(header: Option<&HeaderValue>) -> Option<&str> {
    let text = header?.to_str().ok()?;
    let (scheme, key) = text.split_once(' ')?;
    let key = key.trim();
    (scheme.eq_ignore_ascii_case("bearer") && !key.is_empty()).then_some(key)
}

/// The kinds of key a route can take; any other is refused with 401 before the store is read.
fn takes(credential: Credential, kind: KeyKind) -> bool {
    match credential {
        Credential::None | Credential::Person => false,
        Credential::Admin | Credential::PersonOrAdmin => kind == KeyKind::Admin,
        Credential::Scope(_) | Credential::AnyKey => kind != KeyKind::Ingest,
        Credential::ConfigReader => true,
    }
}

/// Check the request's key against what the route takes. `Ok(None)` only for a route that takes
/// no key, which ignores any key it is sent.
pub async fn check(
    credential: Credential,
    authorization: Option<&HeaderValue>,
    store: &dyn KeyStore,
    verifier: &Verifier,
    installation_id: &str,
    now: DateTime<Utc>,
) -> Result<Option<Caller>, ApiError> {
    if credential == Credential::None {
        return Ok(None);
    }
    let key = bearer(authorization).ok_or_else(ApiError::unauthorized)?;
    let kind = KeyKind::of_presented(key)
        .filter(|kind| takes(credential, *kind))
        .ok_or_else(ApiError::unauthorized)?;
    // Legacy opaque keys contain no dots. A versioned key must verify before any store read;
    // it must never fall through to an unsigned lookup, even with no verification secrets.
    let signed_with = match kind {
        KeyKind::Api if key.contains('.') => Some(
            verifier
                .verify_api(key)
                .filter(|parsed| parsed.installation == installation_id)
                .ok_or_else(ApiError::unauthorized)?
                .key_id,
        ),
        // Legacy signed ingest keys survive a change of installation id.
        KeyKind::Ingest => Some(
            verifier
                .verify(key)
                .ok_or_else(ApiError::observation_configuration_not_permitted)?
                .key_id,
        ),
        _ => None,
    };
    let record = store
        .key_by_hash(&keys::key_hash(key))
        .await
        .map_err(|error| {
            tracing::warn!(%error, "could not read the key store to check a key");
            ApiError::credential_store_unavailable()
        })?
        .filter(|record| record.kind == kind && record.is_live(now))
        .filter(|record| record.signing_key_id.as_deref() == signed_with)
        .ok_or_else(ApiError::unauthorized)?;
    let caller = match kind {
        KeyKind::Admin => Caller::Admin { key_id: record.id },
        KeyKind::Api => Caller::ApiKey {
            key_id: record.id,
            scopes: record.scopes,
        },
        KeyKind::Ingest => Caller::IngestKey { key_id: record.id },
    };
    authorize(credential, &caller)?;
    Ok(Some(caller))
}

/// Whether a live key of a kind the route takes may call it. A vouched caller may: the sign-in
/// that vouches for it has checked it against the route.
pub fn authorize(credential: Credential, caller: &Caller) -> Result<(), ApiError> {
    let opens_routes = Scope::OPENING_ROUTES
        .iter()
        .any(|scope| caller.has_scope(*scope));
    match (credential, caller) {
        (_, Caller::Vouched(_)) => Ok(()),
        (Credential::Admin | Credential::PersonOrAdmin, Caller::Admin { .. }) => Ok(()),
        (Credential::AnyKey, Caller::Admin { .. } | Caller::ApiKey { .. }) => Ok(()),
        (Credential::Scope(_), Caller::Admin { .. }) => Ok(()),
        (Credential::Scope(scope), Caller::ApiKey { .. }) if caller.has_scope(scope) => Ok(()),
        (Credential::Scope(_), Caller::ApiKey { .. }) if opens_routes => {
            Err(ApiError::api_key_scope_required())
        }
        (Credential::ConfigReader, Caller::IngestKey { .. }) => Ok(()),
        (Credential::ConfigReader, Caller::ApiKey { .. })
            if caller.has_scope(Scope::ObservationsRead) =>
        {
            Ok(())
        }
        (Credential::ConfigReader, Caller::ApiKey { .. }) => {
            Err(ApiError::api_key_scope_required())
        }
        (Credential::ConfigReader, Caller::Admin { .. }) => {
            Err(ApiError::observation_configuration_not_permitted())
        }
        _ => Err(ApiError::unauthorized()),
    }
}

/// Refuse unless this key may read this pair's Observation configuration now. The config routes
/// call it on every request: a revoked key or a removed grant stops reading at once. A store
/// failure is a 503, so a poller keeps what it has and retries, where a 403 means no permission.
pub async fn authorize_observation_read(
    store: &dyn KeyStore,
    caller: &Caller,
    pair: &Pair,
    now: DateTime<Utc>,
) -> Result<(), ApiError> {
    match store.read_permitted(caller.key_id(), pair, now).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(ApiError::observation_configuration_not_permitted()),
        Err(error) => {
            tracing::warn!(%error, "could not read the key store to check an Observation read");
            Err(ApiError::credential_store_unavailable())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_bearer_key_whatever_the_scheme_case() {
        let header = HeaderValue::from_static("bEaReR  sk-abc ");
        assert_eq!(bearer(Some(&header)), Some("sk-abc"));
        assert_eq!(
            bearer(Some(&HeaderValue::from_static("Basic sk-abc"))),
            None
        );
        assert_eq!(bearer(Some(&HeaderValue::from_static("Bearer "))), None);
        assert_eq!(bearer(None), None);
    }

    #[test]
    fn routes_admit_keys_as_the_hosted_api_does() {
        let admin = Caller::Admin { key_id: "a".into() };
        let reader = Caller::ApiKey {
            key_id: "r".into(),
            scopes: vec![Scope::MonitorsRead],
        };
        let deploys = Caller::ApiKey {
            key_id: "d".into(),
            scopes: vec![Scope::DeploymentsWrite],
        };
        let config = Caller::ApiKey {
            key_id: "c".into(),
            scopes: vec![Scope::ObservationsRead],
        };
        let ingest = Caller::IngestKey { key_id: "i".into() };
        let status = |credential, caller: &Caller| {
            authorize(credential, caller)
                .err()
                .map(|e| e.status.as_u16())
        };

        assert_eq!(status(Credential::Admin, &admin), None);
        assert_eq!(status(Credential::Admin, &reader), Some(401));
        assert_eq!(
            status(Credential::Scope(Scope::MonitorsRead), &reader),
            None
        );
        assert_eq!(
            status(Credential::Scope(Scope::MonitorsWrite), &reader),
            Some(403)
        );
        assert_eq!(
            status(Credential::Scope(Scope::MonitorsWrite), &deploys),
            Some(401)
        );
        assert_eq!(
            status(Credential::Scope(Scope::MonitorsWrite), &admin),
            None
        );
        assert_eq!(status(Credential::AnyKey, &deploys), None);
        assert_eq!(status(Credential::ConfigReader, &config), None);
        assert_eq!(status(Credential::ConfigReader, &ingest), None);
        assert_eq!(status(Credential::ConfigReader, &reader), Some(403));
        assert_eq!(status(Credential::ConfigReader, &admin), Some(403));
    }

    #[test]
    fn a_key_is_recorded_by_its_id_and_a_vouched_caller_as_its_sign_in_says() {
        let reader = Caller::ApiKey {
            key_id: "r".into(),
            scopes: vec![Scope::MonitorsRead],
        };
        assert_eq!(reader.key_id(), "r");
        assert_eq!(reader.kind(), Some(KeyKind::Api));
        assert_eq!(reader.actor(), "token:r");
        assert!(reader.key_rules());
        assert_eq!(reader.observation_actor(), ObservationActor::key("r"));
        let admin = Caller::Admin { key_id: "a".into() };
        assert!(!admin.key_rules());
        assert_eq!(admin.kind(), Some(KeyKind::Admin));
        let ingest = Caller::IngestKey { key_id: "i".into() };
        assert!(!ingest.key_rules());
        assert_eq!(ingest.kind(), Some(KeyKind::Ingest));

        let actor = ObservationActor {
            kind: "person".into(),
            channel: "web".into(),
            user_id: Some("p-1".into()),
            ..ObservationActor::default()
        };
        let person = Caller::Vouched(Arc::new(Vouched {
            actor: "person:p-1".into(),
            credential_id: "session-1".into(),
            key_rules: true,
            admin: false,
            observation_actor: actor.clone(),
        }));
        assert_eq!(person.key_id(), "session-1");
        assert_eq!(person.kind(), None);
        assert_eq!(person.actor(), "person:p-1");
        assert!(person.key_rules());
        assert_eq!(person.observation_actor(), actor);
        // Its sign-in has checked it against the route: every route lets it through.
        for credential in [
            Credential::Admin,
            Credential::AnyKey,
            Credential::Scope(Scope::MonitorsWrite),
            Credential::ConfigReader,
        ] {
            assert!(authorize(credential, &person).is_ok(), "{credential:?}");
        }
    }
}
