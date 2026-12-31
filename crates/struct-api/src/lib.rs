//! Struct's observability HTTP API, as a library.
//!
//! The API serves one installation. See [`contract`] for route paths, credentials and wire
//! formats. The handlers cover keys, monitors, notification groups, telemetry and Observations.
//! A first-release or later route without a handler checks the caller's key before returning
//! `not_built_yet`. An `elsewhere` route returns 404 `not_available` before reading its body or
//! signing in.
//!
//! Sign-in is by key ([`auth`]): one administrator key made at first start ([`auth::bootstrap`]),
//! API keys with scopes, and signed ingest keys. Keys live behind [`store::KeyStore`].
//!
//! The router is built from a sign-in ([`sign_in`]), which gives each request to a served route
//! its caller and the state ([`App`]) that serves it, and from the [`Limits`] that protect the
//! process. One installation signs in with its own keys and has one state: [`InstallationKeys`].
//!
//! ```no_run
//! use std::sync::Arc;
//! use struct_api::{auth::bootstrap, store::MemoryStore, time::SystemClock, App, AppParts, ApiConfig};
//! use struct_api::{InstallationKeys, Limits};
//!
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! let store = Arc::new(MemoryStore::new());
//! let clock = Arc::new(SystemClock);
//! let admin = bootstrap::AdminKeySource::WriteTo("/var/lib/struct/admin-key".into());
//! bootstrap::ensure_admin_key(store.as_ref(), clock.as_ref(), admin).await?;
//! let signing_secret = bootstrap::ensure_signing_secret(store.as_ref(), None).await?;
//! let app = App::new(AppParts { store, clock, signing_secret, verify_only: vec![], config: ApiConfig::default() });
//! let router = struct_api::router(InstallationKeys::new(app), Limits::default());
//! let listener = tokio::net::TcpListener::bind("0.0.0.0:8080").await?;
//! struct_api::serve(listener, router, async { let _ = tokio::signal::ctrl_c().await; }).await?;
//! # Ok(()) }
//! ```

pub mod accounts;
pub mod app;
pub mod auth;
pub mod casefold;
pub mod conformance;
pub mod contract;
pub mod dashboards;
pub mod error;
pub mod group_tests;
pub mod logging;
pub mod monitor_catalog;
pub mod observations;
pub mod openapi;
pub mod python_printable;
pub mod receivers;
pub mod routes;
pub mod saved_queries;
pub mod schema;
pub mod server;
pub mod sign_in;
pub mod store;
pub mod synthetic;
pub mod time;
pub mod validation;

pub use accounts::AccountSignIn;
pub use app::{ApiConfig, ApiKeyIssuance, App, AppParts};
pub use monitor_catalog::MonitorCatalog;
pub use server::{route_for, router, serve, Limits, RouteRef, Via};
pub use sign_in::{InstallationKeys, SignIn, SignedIn};
/// The crates synthetic monitors send through (`struct_notify`) and metric scrapes run with
/// (`struct_scrape`), so a host that runs their schedules reaches them through this crate.
pub use {struct_notify, struct_scrape};
