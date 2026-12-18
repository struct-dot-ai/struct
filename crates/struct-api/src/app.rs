//! What every request handler reads: the stores, the clock and the signing secrets. The limits
//! that protect the process are the router's ([`crate::server::Limits`]).

use std::sync::{Arc, OnceLock};

use struct_scrape::Scrapes;

use crate::accounts::Accounts;
use crate::auth::signing::{SigningSecret, Verifier};
use crate::dashboards::Dashboards;
use crate::group_tests::GroupTests;
use crate::monitor_catalog::MonitorCatalog;
use crate::observations::{MemoryObservations, Observations, ObservationsConfig};
use crate::receivers::{Receivers, ServerReceivers};
use crate::routes::monitor_evaluations::Evaluations;
use crate::saved_queries::SavedQueries;
use crate::store::monitoring::{Monitoring, Network};
use crate::store::slos::Slos;
use crate::store::telemetry::Telemetry;
use crate::store::KeyStore;
use crate::synthetic::Synthetics;
use crate::time::Clock;

/// Controls creation only. Keep all verification secrets when pausing issuance.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ApiKeyIssuance {
    #[default]
    Legacy,
    Signed,
    Paused,
}

impl std::str::FromStr for ApiKeyIssuance {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim() {
            "legacy" => Ok(Self::Legacy),
            "signed" => Ok(Self::Signed),
            "paused" => Ok(Self::Paused),
            _ => Err("expected legacy, signed or paused".into()),
        }
    }
}

/// How this installation runs the API.
#[derive(Debug, Clone)]
pub struct ApiConfig {
    /// Written into signed keys and Observation runtime descriptors. Signed API keys require
    /// this value to stay the same. Legacy ingest keys keep working if it changes.
    pub installation_id: String,
    pub api_key_issuance: ApiKeyIssuance,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            installation_id: "local".into(),
            api_key_issuance: ApiKeyIssuance::default(),
        }
    }
}

/// The parts an [`App`] is made from.
pub struct AppParts {
    pub store: Arc<dyn KeyStore>,
    pub clock: Arc<dyn Clock>,
    /// The secret new signed keys are made with.
    pub signing_secret: SigningSecret,
    /// Secrets kept to verify keys signed before a rotation.
    pub verify_only: Vec<SigningSecret>,
    pub config: ApiConfig,
}

struct Inner {
    store: Arc<dyn KeyStore>,
    clock: Arc<dyn Clock>,
    signing_secret: SigningSecret,
    verifier: Verifier,
    /// Monitors' latest checks, given with [`App::with_evaluations`].
    evaluations: OnceLock<Evaluations>,
    config: ApiConfig,
    /// The Observation services, given with [`App::with_observations`].
    observations: OnceLock<Arc<Observations>>,
    /// The stores of monitors and notification groups, given with [`App::with_monitoring`].
    monitoring: OnceLock<Monitoring>,
    /// What the telemetry routes read, given with [`App::with_telemetry`].
    telemetry: OnceLock<Telemetry>,
    /// What notification group tests are sent with, given with [`App::with_group_tests`].
    group_tests: OnceLock<GroupTests>,
    /// Where alerts may go, given with [`App::with_receivers`]; [`ServerReceivers`] until then.
    receivers: OnceLock<Arc<dyn Receivers>>,
    /// The monitor templates and presets offered, given with [`App::with_monitor_catalog`];
    /// Struct's own until then.
    monitor_catalog: OnceLock<MonitorCatalog>,
    slos: OnceLock<Slos>,
    dashboards: OnceLock<Dashboards>,
    accounts: OnceLock<Accounts>,
    scrapes: OnceLock<Scrapes>,
    /// The synthetic monitors, given with [`App::with_synthetics`].
    synthetics: OnceLock<Synthetics>,
    saved_queries: OnceLock<SavedQueries>,
}

/// The server's state, cheap to clone into every request.
#[derive(Clone)]
pub struct App(Arc<Inner>);

impl App {
    pub fn new(parts: AppParts) -> Self {
        let verifier = Verifier::new(
            parts
                .verify_only
                .into_iter()
                .chain([parts.signing_secret.clone()]),
        );
        Self(Arc::new(Inner {
            store: parts.store,
            clock: parts.clock,
            signing_secret: parts.signing_secret,
            verifier,
            evaluations: OnceLock::new(),
            config: parts.config,
            observations: OnceLock::new(),
            monitoring: OnceLock::new(),
            telemetry: OnceLock::new(),
            group_tests: OnceLock::new(),
            receivers: OnceLock::new(),
            monitor_catalog: OnceLock::new(),
            slos: OnceLock::new(),
            dashboards: OnceLock::new(),
            accounts: OnceLock::new(),
            scrapes: OnceLock::new(),
            synthetics: OnceLock::new(),
            saved_queries: OnceLock::new(),
        }))
    }

    /// Offer these monitor templates and presets ([`MonitorCatalog`]). Given once, when the server
    /// is put together; a second call changes nothing.
    pub fn with_monitor_catalog(self, catalog: MonitorCatalog) -> Self {
        let _ = self.0.monitor_catalog.set(catalog);
        self
    }

    /// The monitor templates and presets offered: the ones given, else Struct's own.
    pub fn monitor_catalog(&self) -> &MonitorCatalog {
        self.0
            .monitor_catalog
            .get()
            .unwrap_or_else(|| MonitorCatalog::own())
    }

    /// Serve the synthetic monitor routes from these. Given once, when the server is put together;
    /// a second call changes nothing.
    pub fn with_synthetics(self, synthetics: Synthetics) -> Self {
        let _ = self.0.synthetics.set(synthetics);
        self
    }

    /// The synthetic monitors, once given.
    pub fn synthetics(&self) -> Option<&Synthetics> {
        self.0.synthetics.get()
    }

    /// Serve the Observation routes from these services. Given once, when the server is put
    /// together and before any request; a second call changes nothing.
    pub fn with_observations(self, observations: Observations) -> Self {
        let _ = self.0.observations.set(Arc::new(observations));
        self
    }

    /// Serve the Observation routes from services in memory, on this state's clock: for tests and
    /// a server without a database. Nothing they hold outlives the process.
    pub fn with_observations_in_memory(self) -> Self {
        let observations = Observations::new(
            Arc::new(MemoryObservations::new(self.0.clock.clone())),
            ObservationsConfig::default(),
        );
        self.with_observations(observations)
    }

    /// The Observation services, if the server was given them.
    pub fn observations(&self) -> Option<&Observations> {
        self.0.observations.get().map(Arc::as_ref)
    }

    /// What the routes need that this state was not given, by name: without it they answer 500.
    /// A server checks it once it has put the state together, and refuses to serve while it names
    /// anything.
    pub fn missing(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if self.observations().is_none() {
            missing.push("the Observations");
        }
        if self.monitoring().is_none() {
            missing.push("monitors and notification groups");
        }
        if self.evaluations().is_none() {
            missing.push("the monitors' latest checks");
        }
        match self.telemetry() {
            None => missing.push("telemetry"),
            Some(telemetry) if telemetry.encodings().is_none() => missing
                .push("the Observation encodings the telemetry reads read typed records with"),
            Some(_) => {}
        }
        if self.group_tests().is_none() {
            missing.push("the notification group test's senders");
        }
        if self.slos().is_none() {
            missing.push("the SLOs");
        }
        if self.dashboards().is_none() {
            missing.push("the saved dashboards");
        }
        if self.scrapes().is_none() {
            missing.push("the metric scrape endpoints");
        }
        if self.0.synthetics.get().is_none() {
            missing.push("the synthetic monitors");
        }
        if self.saved_queries().is_none() {
            missing.push("Explore's saved queries");
        }
        missing
    }

    /// Serve the monitor and notification group routes from these stores. Given once, when the
    /// server is put together; a second call changes nothing.
    pub fn with_monitoring(self, monitoring: Monitoring) -> Self {
        let _ = self.0.monitoring.set(monitoring);
        self
    }

    /// The stores of monitors and notification groups, if the server was given them.
    pub fn monitoring(&self) -> Option<&Monitoring> {
        self.0.monitoring.get()
    }

    /// Send notification group tests with these. Given once, when the server is put together; a
    /// second call changes nothing.
    /// The saved dashboards: their store and the reader each save's panels run with.
    pub fn with_dashboards(self, dashboards: Dashboards) -> Self {
        let _ = self.0.dashboards.set(dashboards);
        self
    }

    pub fn dashboards(&self) -> Option<&Dashboards> {
        self.0.dashboards.get()
    }

    /// Explore's saved queries: their store, the names they show and their words.
    pub fn with_saved_queries(self, saved_queries: SavedQueries) -> Self {
        let _ = self.0.saved_queries.set(saved_queries);
        self
    }

    pub fn saved_queries(&self) -> Option<&SavedQueries> {
        self.0.saved_queries.get()
    }

    /// Give the state its people: the routes under `/api/auth` and `/api/members`, and sign-in
    /// with a session ([`crate::AccountSignIn`]). Without them those routes answer 404.
    pub fn with_accounts(self, accounts: Accounts) -> Self {
        let _ = self.0.accounts.set(accounts);
        self
    }

    pub fn accounts(&self) -> Option<&Accounts> {
        self.0.accounts.get()
    }

    pub fn with_group_tests(self, group_tests: GroupTests) -> Self {
        let _ = self.0.group_tests.set(group_tests);
        self
    }

    /// What notification group tests are sent with, if the server was given it.
    pub fn group_tests(&self) -> Option<&GroupTests> {
        self.0.group_tests.get()
    }

    /// The non-public networks the installation lets webhooks reach; none when the server was put
    /// together without its monitoring stores (a route that saves webhooks then answers 500 after
    /// the body's checks).
    pub(crate) fn webhook_networks(&self) -> &[Network] {
        self.monitoring()
            .map(|monitoring| monitoring.webhook_networks.as_slice())
            .unwrap_or_default()
    }

    /// Serve the telemetry routes from this reader. Given once, when the server is put together;
    /// a second call changes nothing.
    pub fn with_telemetry(self, telemetry: Telemetry) -> Self {
        let _ = self.0.telemetry.set(telemetry);
        self
    }

    /// What the telemetry routes read, if the server was given it.
    pub fn telemetry(&self) -> Option<&Telemetry> {
        self.0.telemetry.get()
    }

    pub fn store(&self) -> &dyn KeyStore {
        self.0.store.as_ref()
    }

    pub fn clock(&self) -> &dyn Clock {
        self.0.clock.as_ref()
    }

    /// The clock, for work that keeps it (a read's time budget is measured with it).
    pub fn shared_clock(&self) -> Arc<dyn Clock> {
        self.0.clock.clone()
    }

    pub fn signing_secret(&self) -> &SigningSecret {
        &self.0.signing_secret
    }

    pub fn verifier(&self) -> &Verifier {
        &self.0.verifier
    }

    pub fn config(&self) -> &ApiConfig {
        &self.0.config
    }

    /// Serve the latest-evaluation read from this store. Given once, when the server is put
    /// together; a second call changes nothing.
    pub fn with_evaluations(self, evaluations: Evaluations) -> Self {
        let _ = self.0.evaluations.set(evaluations);
        self
    }

    /// Monitors' latest checks, if the server was given them.
    pub fn evaluations(&self) -> Option<&Evaluations> {
        self.0.evaluations.get()
    }

    /// Check, count, show, keep and test the destinations of monitors and notification groups with
    /// these receivers. Given once, when the server is put together and before any request; a second
    /// call changes nothing.
    pub fn with_receivers(self, receivers: Arc<dyn Receivers>) -> Self {
        let _ = self.0.receivers.set(receivers);
        self
    }

    /// Where alerts may go: the receivers given, or [`ServerReceivers`].
    pub fn receivers(&self) -> &Arc<dyn Receivers> {
        self.0.receivers.get_or_init(|| Arc::new(ServerReceivers))
    }

    /// Serve the SLO routes from this store. Given once, when the server is put together; a second
    /// call changes nothing. Only the owning SLO can then create, change or delete a burn alert,
    /// except for changes to its notification groups.
    pub fn with_slos(self, slos: Slos) -> Self {
        let _ = self.0.slos.set(slos);
        self
    }

    /// The SLOs, if the server was given them.
    pub fn slos(&self) -> Option<&Slos> {
        self.0.slos.get()
    }

    /// Serve the metric scrape endpoints' routes from these. Given once, when the server is put
    /// together; a second call changes nothing.
    pub fn with_scrapes(self, scrapes: Scrapes) -> Self {
        let _ = self.0.scrapes.set(scrapes);
        self
    }

    /// The metric scrape endpoints, if the server was given them.
    pub fn scrapes(&self) -> Option<&Scrapes> {
        self.0.scrapes.get()
    }
}
