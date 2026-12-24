//! Sign-in: who sent a request, and the state that serves it.
//!
//! The router is built from a [`SignIn`]. For every request to a route it serves it finds the
//! route and reads and checks the body, then asks the sign-in. An `elsewhere` route returns 404
//! `not_available` before its body is read or the sign-in is asked. The sign-in answers with a
//! refusal, or with the [`App`] that serves the request and the caller, together ([`SignedIn`]).
//! The router holds no `App` of its own: the handler runs on the one the sign-in returned for that
//! request, and on nothing else. Before the handler runs, the router holds a key caller to what
//! the route takes ([`auth::authorize`]), whatever signed it in, and refuses a route that takes a
//! key when the sign-in found no caller.
//!
//! One installation signs in with its own keys and serves every request from its one state:
//! [`InstallationKeys`]. A server that signs callers in another way implements [`SignIn`] itself.
//! It can find a request's route before the router does, with no key and no store
//! ([`crate::server::route_for`]), and hand the sign-in what it decided there in the request's
//! extensions.

use async_trait::async_trait;
use http::header::AUTHORIZATION;
use http::request::Parts;

use crate::app::App;
use crate::auth::{self, Caller};
use crate::error::ApiError;
use crate::server::RouteRef;

/// Signs a request in, and picks the state that serves it.
#[async_trait]
pub trait SignIn: Send + Sync + 'static {
    /// Called once per request, after the body is read and checked and before the handler runs;
    /// for every route the router serves, the server's own included (they take no key), and never
    /// for an `elsewhere` route. `request` holds the method, the URI, the headers and the
    /// extensions; the body is not given.
    ///
    /// A route that takes no key ([`RouteRef::credential`] is `Credential::None`) still runs on
    /// the state returned: `/readyz` reports whether that state's key store answers.
    ///
    /// No time is given: each state has its own clock, so a sign-in reads the clock of the state
    /// it picks, as [`InstallationKeys`] does. The router's time limit covers the sign-in too.
    async fn sign_in(&self, route: RouteRef, request: &Parts) -> Result<SignedIn, ApiError>;
}

/// What a sign-in found: the state that serves the request, and who called.
pub struct SignedIn {
    pub app: App,
    /// `None` only on a route that takes no key; on any other the router answers 401.
    pub caller: Option<Caller>,
}

/// One installation's sign-in: its keys, checked with its key store and verifier at its clock's
/// time ([`auth::check`]), and its one state for every request.
#[derive(Clone)]
pub struct InstallationKeys {
    app: App,
}

impl InstallationKeys {
    pub fn new(app: App) -> Self {
        Self { app }
    }
}

#[async_trait]
impl SignIn for InstallationKeys {
    async fn sign_in(&self, route: RouteRef, request: &Parts) -> Result<SignedIn, ApiError> {
        let app = &self.app;
        let caller = auth::check(
            route.credential(),
            request.headers.get(AUTHORIZATION),
            app.store(),
            app.verifier(),
            &app.config().installation_id,
            app.clock().now(),
        )
        .await?;
        Ok(SignedIn {
            app: app.clone(),
            caller,
        })
    }
}
