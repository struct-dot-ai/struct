//! Signing people in: a request that names a key goes to the installation's keys, as before; one
//! that carries a session cookie instead is signed in as that session's person, and so is one
//! whose bearer token is a CLI session's ([`CLI_TOKEN_PREFIX`]).
//!
//! A person is a [`Caller::Vouched`]: this sign-in checks the route against the person's role
//! before the router lets the vouched caller through.
//!
//! | Route takes | An admin | A member |
//! |---|---|---|
//! | `admin` | yes | 403 `admin_required` |
//! | `key:<scope>` | yes | yes for the six automation scopes, else 403 `admin_required` |
//! | `any_key`, `person`, `person_or_admin` | yes | yes |
//! | `config_reader` | 403 `observation_configuration_not_permitted` | the same |
//!
//! A request signed in by its cookie that is not a GET or a HEAD must carry the session's CSRF
//! token in [`CSRF_HEADER`], else 403 `csrf_token_invalid`. A cookie for an unknown or ended
//! session is 401, like an unknown key. When both a key and a cookie are sent, the key decides.
//! A CLI session's token is a bearer token, so its changes need no CSRF token; a cookie never
//! signs in a CLI session, nor a bearer token a browser's.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use http::header::{AUTHORIZATION, COOKIE};
use http::request::Parts;
use http::{HeaderMap, Method};

use super::{
    Accounts, Role, SessionKind, SessionRecord, UserRecord, ACTOR_PREFIX, CLI_TOKEN_PREFIX,
    CSRF_HEADER, SESSION_COOKIE,
};
use crate::app::App;
use crate::auth::keys::key_hash;
use crate::auth::{Caller, Scope, Vouched};
use crate::contract::Credential;
use crate::error::ApiError;
use crate::observations::model::ObservationActor;
use crate::server::RouteRef;
use crate::sign_in::{InstallationKeys, SignIn, SignedIn};

/// How long a session's last use may be old before it is written again.
const TOUCH_AFTER_SECONDS: i64 = 60;

/// One installation's sign-in with its keys and its people's sessions.
#[derive(Clone)]
pub struct AccountSignIn {
    app: App,
    keys: InstallationKeys,
}

impl AccountSignIn {
    pub fn new(app: App) -> Self {
        Self {
            keys: InstallationKeys::new(app.clone()),
            app,
        }
    }
}

/// The value of a cookie among a request's `Cookie` headers.
pub fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.trim_matches('"'))
        .filter(|value| !value.is_empty())
}

/// Whether a person of `role` may call a route that takes `credential`.
pub fn permits(role: Role, credential: Credential) -> Result<(), ApiError> {
    match (credential, role) {
        (Credential::ConfigReader, _) => Err(ApiError::observation_configuration_not_permitted()),
        (_, Role::Admin) => Ok(()),
        (Credential::Admin, Role::Member) => Err(ApiError::admin_required()),
        (Credential::Scope(scope), Role::Member) if !Scope::OPENING_ROUTES.contains(&scope) => {
            Err(ApiError::admin_required())
        }
        _ => Ok(()),
    }
}

/// The caller a person's session signs in as.
pub fn person(user: &UserRecord, session: &SessionRecord) -> Caller {
    Caller::Vouched(Arc::new(Vouched {
        actor: format!("{ACTOR_PREFIX}{}", user.id),
        credential_id: session.id.clone(),
        key_rules: user.role == Role::Member,
        admin: user.role == Role::Admin,
        observation_actor: ObservationActor {
            kind: "person".into(),
            channel: match session.kind {
                SessionKind::Browser => "web",
                SessionKind::Cli => "cli",
            }
            .into(),
            user_id: Some(user.id.clone()),
            ..ObservationActor::default()
        },
    }))
}

/// The bearer token of a request, when it has a CLI session's shape.
fn cli_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = value.split_once(' ')?;
    let token = token.trim();
    (scheme.eq_ignore_ascii_case("bearer") && token.starts_with(CLI_TOKEN_PREFIX)).then_some(token)
}

/// The live session of `kind` a token names, and its person.
pub async fn live_session(
    accounts: &Accounts,
    token: &str,
    kind: SessionKind,
    now: DateTime<Utc>,
) -> Result<Option<(SessionRecord, UserRecord)>, ApiError> {
    let found = accounts
        .store()
        .session_by_token_hash(&key_hash(token))
        .await
        .map_err(|error| {
            tracing::warn!(%error, "could not read the account store to check a session");
            ApiError::credential_store_unavailable()
        })?;
    Ok(found.filter(|(session, _)| session.kind == kind && accounts.session_live(session, now)))
}

#[async_trait]
impl SignIn for AccountSignIn {
    async fn sign_in(&self, route: RouteRef, request: &Parts) -> Result<SignedIn, ApiError> {
        let credential = route.credential();
        let (Some(accounts), false) = (self.app.accounts(), credential == Credential::None) else {
            return self.keys.sign_in(route, request).await;
        };
        let (token, kind) = match (
            cli_token(&request.headers),
            request.headers.get(AUTHORIZATION),
            cookie(&request.headers, SESSION_COOKIE),
        ) {
            (Some(token), _, _) => (token, SessionKind::Cli),
            (None, None, Some(token)) => (token, SessionKind::Browser),
            _ => return self.keys.sign_in(route, request).await,
        };
        let now = self.app.clock().now();
        let (session, user) = live_session(accounts, token, kind, now)
            .await?
            .ok_or_else(ApiError::unauthorized)?;
        if kind == SessionKind::Browser
            && request.method != Method::GET
            && request.method != Method::HEAD
        {
            let sent = request
                .headers
                .get(CSRF_HEADER)
                .and_then(|value| value.to_str().ok())
                .map(key_hash);
            if sent.as_deref() != Some(session.csrf_hash.as_str()) {
                return Err(ApiError::csrf_token_invalid());
            }
        }
        permits(user.role, credential)?;
        if (now - session.last_seen_at).num_seconds() >= TOUCH_AFTER_SECONDS {
            if let Err(error) = accounts.store().touch_session(&session.id, now).await {
                tracing::warn!(%error, "could not record a session's use");
            }
        }
        Ok(SignedIn {
            app: self.app.clone(),
            caller: Some(person(&user, &session)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    #[test]
    fn a_cookie_is_found_among_others_and_across_headers() {
        let mut headers = HeaderMap::new();
        headers.append(COOKIE, HeaderValue::from_static("a=1; struct_sessionx=2"));
        headers.append(
            COOKIE,
            HeaderValue::from_static("b=3;  struct_session=abc ; c=4"),
        );
        assert_eq!(cookie(&headers, SESSION_COOKIE), Some("abc"));
        assert_eq!(cookie(&headers, "missing"), None);
        headers.clear();
        headers.append(COOKIE, HeaderValue::from_static("struct_session="));
        assert_eq!(cookie(&headers, SESSION_COOKIE), None);
    }

    #[test]
    fn a_member_reaches_the_automation_routes_and_never_an_admin_route() {
        let status = |role, credential| permits(role, credential).err().map(|e| e.status.as_u16());
        for scope in Scope::OPENING_ROUTES {
            assert_eq!(status(Role::Member, Credential::Scope(scope)), None);
        }
        for scope in [
            Scope::TelemetryWrite,
            Scope::ObservationsRead,
            Scope::DeploymentsWrite,
        ] {
            assert_eq!(status(Role::Member, Credential::Scope(scope)), Some(403));
            assert_eq!(status(Role::Admin, Credential::Scope(scope)), None);
        }
        assert_eq!(status(Role::Member, Credential::Admin), Some(403));
        assert_eq!(status(Role::Admin, Credential::Admin), None);
        for credential in [
            Credential::AnyKey,
            Credential::Person,
            Credential::PersonOrAdmin,
        ] {
            assert_eq!(status(Role::Member, credential), None);
            assert_eq!(status(Role::Admin, credential), None);
        }
        assert_eq!(status(Role::Admin, Credential::ConfigReader), Some(403));
        assert_eq!(status(Role::Member, Credential::ConfigReader), Some(403));
    }
}
