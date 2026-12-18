//! The API role: struct-api's server over this installation's stores, with its settings.
//!
//! PostgreSQL holds the keys, the Observations, the monitors and notification groups, the
//! monitors' latest checks, the saved dashboards and the metric scrape endpoints, in the configured
//! schema. The telemetry routes read ClickHouse's
//! configured database, the one every role uses, with the Observations' encodings, so their reads of
//! traces and logs read the typed Observation records too.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use sqlx::PgPool;
use struct_api::accounts::{AccountNames, AccountStore, Accounts, AccountsConfig, MemoryAccounts};
use struct_api::auth::signing::SigningSecret;
use struct_api::dashboards::{Dashboards, DashboardsConfig};
use struct_api::group_tests::{GroupTests, NotifyGroupTestSender};
use struct_api::observations::artifacts::Builder;
use struct_api::observations::{Observations, ObservationsConfig};
use struct_api::routes::monitor_evaluations::Evaluations;
use struct_api::saved_queries::{SavedQueries, SavedQueriesConfig};
use struct_api::store::dashboards::{DashboardStore, MemoryDashboards};
use struct_api::store::evaluations::MemoryEvaluationStore;
use struct_api::store::monitoring::{Monitoring, SaveChecks, SystemResolver};
use struct_api::store::saved_queries::{MemorySavedQueries, SavedQueryStore};
use struct_api::store::slos::{MemorySloStore, Slos};
use struct_api::store::telemetry::{ClickHouseTelemetry, Telemetry};
use struct_api::store::KeyStore;
use struct_api::synthetic::store::MemorySyntheticStore;
use struct_api::synthetic::Synthetics;
use struct_api::time::SystemClock;
use struct_api::{AccountSignIn, ApiConfig, App, AppParts, InstallationKeys};
use struct_mcp::McpConfig;
use struct_store::dashboards::PgDashboardStore;
use struct_store::saved_queries::PgSavedQueryStore;
use struct_store::PgAccountStore;
use struct_store::{
    PgEvaluationStore, PgMonitorStore, PgObservations, PgSloStore, Schema, SloTurns,
};

use crate::config::Config;
use crate::logging::LogRole;
use crate::server::in_role;

/// The API's state: the key store, the clock and the signing secret. It
/// has none of the other stores yet: see [`with_stores`]. The limits that protect the process are
/// the router's: see [`router`].
pub fn app(config: &Config, keys: Arc<dyn KeyStore>, signing_secret: SigningSecret) -> App {
    App::new(AppParts {
        store: keys,
        clock: Arc::new(SystemClock),
        signing_secret,
        verify_only: Vec::new(),
        config: ApiConfig {
            installation_id: config.installation_id.clone(),
            api_key_issuance: config.api_key_issuance,
        },
    })
}

/// How often the API builds the published Observation configurations still waiting: one a build
/// failed, or one a stopped process left.
pub const BUILD_SWEEP: Duration = Duration::from_secs(5);

/// The Observation services on PostgreSQL. The installation's keys are in the same schema, so a
/// publication locks the calling key's row and checks it again.
pub fn observations(pool: PgPool, schema: &Schema) -> Observations {
    Observations::new(
        Arc::new(PgObservations::new(pool, schema.clone())),
        ObservationsConfig::default(),
    )
}

/// `app` with every store its routes read and write: the Observations, the monitors and
/// notification groups, the monitors' latest checks, the SLOs and the saved dashboards in `pool`'s
/// PostgreSQL, and telemetry in ClickHouse's database. Stores without PostgreSQL (the tests' fakes)
/// keep those in memory.
///
/// With the Observations in PostgreSQL, returns their builder too, for the server to sweep. Fails,
/// naming them, when a store the routes need is still missing, rather than serve routes that would
/// answer 500.
pub fn with_stores(
    app: App,
    config: &Config,
    pool: Option<&PgPool>,
) -> Result<(App, Option<Builder>), String> {
    let schema = &config.postgres.schema;
    let networks = config.webhook_networks.clone();
    let (app, builder) = match pool {
        Some(pool) => {
            let observations = observations(pool.clone(), schema);
            let builder = observations.builder().clone();
            let app = app
                .with_observations(observations)
                .with_monitoring(Monitoring {
                    store: Arc::new(PgMonitorStore::new(pool.clone(), schema.clone())),
                    resolver: Arc::new(SystemResolver),
                    webhook_networks: networks,
                    save_checks: SaveChecks::Run,
                })
                .with_evaluations(Evaluations::new(Arc::new(PgEvaluationStore::new(
                    pool.clone(),
                    schema.clone(),
                ))))
                .with_slos(Slos::new(Arc::new(PgSloStore::new(
                    pool.clone(),
                    schema.clone(),
                    SloTurns::for_pool(pool),
                ))))
                .with_synthetics(crate::synthetic::synthetics(config, pool));
            (app, Some(builder))
        }
        None => {
            let app = app
                .with_observations_in_memory()
                .with_monitoring(Monitoring {
                    webhook_networks: networks,
                    ..Monitoring::in_memory()
                })
                .with_evaluations(Evaluations::new(Arc::new(MemoryEvaluationStore::new())))
                .with_slos(Slos::new(Arc::new(MemorySloStore::new())))
                .with_synthetics(Synthetics::new(
                    Arc::new(MemorySyntheticStore::new()),
                    config.synthetic_http.clone(),
                    config.credentials.clone(),
                ));
            (app, None)
        }
    };
    // A query may take as long as the request that asks for it. The client trusts
    // STRUCT_CLICKHOUSE_CA_FILE's certificate authorities as well as the public ones.
    let client = struct_telemetry::ClickHouse::new(struct_telemetry::Connection {
        endpoint: config.clickhouse.url.clone(),
        user: config.clickhouse.user.clone(),
        password: config.clickhouse.password.expose().to_string(),
        timeout: config.api.request_timeout,
    })
    .and_then(|client| client.trusting(&config.clickhouse.authorities))
    .map_err(|error| format!("the API's ClickHouse client: {error}"))?;
    // The telemetry reads keep the Observation routes' encodings: one copy, read again at each
    // publication's new version.
    let encodings = app
        .observations()
        .map(Observations::shared_encodings)
        .ok_or("the API was not given its Observations")?;
    let app = app.with_telemetry(
        Telemetry::new(Arc::new(
            ClickHouseTelemetry::new(client, config.clickhouse.database.clone())
                .with_room_wait(config.clickhouse.room_wait),
        ))
        .with_encodings(encodings),
    );
    // A dashboard save runs its panels' reads over the same telemetry, in the installation's
    // scope, and links to the web app when the installation has one.
    let dashboards: Arc<dyn DashboardStore> = match pool {
        Some(pool) => Arc::new(PgDashboardStore::new(pool.clone(), schema.clone())),
        None => Arc::new(MemoryDashboards::new()),
    };
    let reader = app
        .telemetry()
        .ok_or("the API was not given its telemetry")?
        .dashboard_reader(&config.installation_id);
    let app = app.with_dashboards(Dashboards::new(
        dashboards,
        DashboardsConfig {
            web_url: config.notify.web_url.clone(),
            ..DashboardsConfig::default()
        },
        reader,
    ));
    // The people who sign in, beside the keys.
    let people: Arc<dyn AccountStore> = match pool {
        Some(pool) => Arc::new(PgAccountStore::new(pool.clone(), schema.clone())),
        None => Arc::new(MemoryAccounts::new()),
    };
    // Explore's saved queries, each shown with its saver's name.
    let saved_queries: Arc<dyn SavedQueryStore> = match pool {
        Some(pool) => Arc::new(PgSavedQueryStore::new(pool.clone(), schema.clone())),
        None => Arc::new(MemorySavedQueries::new()),
    };
    let app = app.with_saved_queries(
        SavedQueries::new(saved_queries, SavedQueriesConfig::default())
            .with_names(Arc::new(AccountNames::new(people.clone()))),
    );
    let app = app.with_accounts(Accounts::new(
        people,
        AccountsConfig {
            web_url: config.notify.web_url.clone(),
            cookie_secure: config.session_cookie_secure,
            ..AccountsConfig::default()
        },
    ));
    let app = app.with_scrapes(crate::scrape::scrapes(config, pool));
    let app = match app.monitoring() {
        Some(monitoring) => {
            let tests = group_tests(config, monitoring)?;
            app.with_group_tests(tests)
        }
        None => app,
    };
    let missing = app.missing();
    if !missing.is_empty() {
        return Err(format!(
            "the API was not given every store its routes need: {}",
            missing.join(", ")
        ));
    }
    Ok((app, builder))
}

/// What a notification group's test is sent with: the evaluator's senders and settings, so a test
/// reaches a receiver as an alert does (the installation's certificate authorities trusted, its
/// networks allowed, Slack's API where the installation's is, links from its web address).
pub fn group_tests(config: &Config, monitoring: &Monitoring) -> Result<GroupTests, String> {
    let notify = &config.notify;
    let roots = match &notify.webhook_ca_file {
        Some(path) => vec![std::fs::read(path).map_err(|error| {
            format!(
                "{} {}: {error}",
                crate::config::WEBHOOK_CA_FILE,
                path.display()
            )
        })?],
        None => Vec::new(),
    };
    let webhook = struct_notify::WebhookSettings {
        extra_roots_pem: roots.clone(),
        ..struct_notify::WebhookSettings::default()
    };
    let mut slack = struct_notify::SlackSettings {
        extra_roots_pem: roots,
        ..struct_notify::SlackSettings::default()
    };
    if let Some(api) = &notify.slack_api_url {
        slack.api_base = api.clone();
    }
    let sender = NotifyGroupTestSender::new(monitoring, webhook, slack)
        .map_err(|error| format!("the notification group test's senders: {error}"))?;
    Ok(GroupTests {
        web_url: notify.web_url.clone(),
        ..GroupTests::new(Arc::new(sender))
    })
}

/// The API's routes, signed in with the installation's keys or a person's session and served from
/// `app`, within the configured limits, and the MCP server at `/mcp`, whose tools call those routes
/// in process with the caller's key (never a session); each request in the API's log span.
pub fn router(config: &Config, app: App) -> Router {
    let api = struct_api::router(AccountSignIn::new(app.clone()), config.api.clone());
    let mcp = struct_mcp::router(
        api.clone(),
        InstallationKeys::new(app),
        McpConfig {
            allowed_origins: config.mcp_allowed_origins.clone(),
            max_body_bytes: config.api.max_body_bytes,
            max_in_flight: config.api.max_in_flight,
            request_timeout: config.api.request_timeout,
        },
    );
    in_role(api.merge(mcp), LogRole::Api)
}

#[cfg(test)]
mod tests {
    use struct_api::store::MemoryStore;

    use super::*;

    fn config() -> Config {
        Config::from_vars(|name| {
            (name == crate::config::POSTGRES_URL).then(|| "postgresql://struct@db/struct".into())
        })
        .unwrap()
    }

    #[tokio::test]
    async fn an_api_without_its_stores_is_refused_by_name_and_one_with_them_is_not() {
        let config = config();
        let bare = app(
            &config,
            Arc::new(MemoryStore::new()),
            SigningSecret::generate("k1").unwrap(),
        );
        assert_eq!(
            bare.missing(),
            [
                "the Observations",
                "monitors and notification groups",
                "the monitors' latest checks",
                "telemetry",
                "the notification group test's senders",
                "the SLOs",
                "the saved dashboards",
                "the metric scrape endpoints",
                "the synthetic monitors",
                "Explore's saved queries"
            ]
        );
        let (given, builder) = with_stores(bare, &config, None).unwrap();
        assert!(given.missing().is_empty());
        assert!(builder.is_none(), "no PostgreSQL, no builder to sweep");
    }

    #[tokio::test]
    async fn telemetry_without_the_observation_encodings_is_refused_by_name() {
        let config = config();
        let without = app(
            &config,
            Arc::new(MemoryStore::new()),
            SigningSecret::generate("k1").unwrap(),
        )
        .with_telemetry(Telemetry::new(Arc::new(
            struct_api::store::telemetry::MemoryTelemetry::default(),
        )));
        assert!(without
            .missing()
            .contains(&"the Observation encodings the telemetry reads read typed records with"));
        // The server's own wiring gives the telemetry reads the Observations' encodings.
        let bare = app(
            &config,
            Arc::new(MemoryStore::new()),
            SigningSecret::generate("k1").unwrap(),
        );
        let (given, _) = with_stores(bare, &config, None).unwrap();
        let encodings = given.telemetry().unwrap().encodings().unwrap().clone();
        let shared: Arc<dyn struct_api::store::telemetry::encodings::Encodings> =
            given.observations().unwrap().shared_encodings();
        assert!(
            Arc::ptr_eq(&encodings, &shared),
            "one copy of the encodings"
        );
    }

    #[test]
    fn a_group_test_is_sent_with_the_evaluator_settings() {
        let with = |ca: Option<&str>| {
            let ca = ca.map(str::to_owned);
            Config::from_vars(move |name| match name {
                crate::config::POSTGRES_URL => Some("postgresql://struct@db/struct".into()),
                crate::config::WEB_URL => Some("https://struct.example.com".into()),
                crate::config::SLACK_API_URL => Some("https://slack.example.com/api/".into()),
                crate::config::WEBHOOK_CA_FILE => ca.clone(),
                _ => None,
            })
            .unwrap()
        };
        let bare = |config: &Config| {
            app(
                config,
                Arc::new(MemoryStore::new()),
                SigningSecret::generate("k1").unwrap(),
            )
        };
        let config = with(None);
        let (given, _) = with_stores(bare(&config), &config, None).unwrap();
        let tests = given
            .group_tests()
            .expect("the group test's senders are given");
        assert_eq!(tests.web_url.as_deref(), Some("https://struct.example.com"));
        // A certificate file the API cannot read stops the start, naming it.
        let config = with(Some("/nonexistent/struct-ca.pem"));
        let refused = with_stores(bare(&config), &config, None).err().unwrap();
        assert!(
            refused.contains("STRUCT_WEBHOOK_CA_FILE /nonexistent/struct-ca.pem"),
            "{refused}"
        );
        // A Slack API address the evaluator would refuse is refused here too.
        let refused = Config::from_vars(|name| match name {
            crate::config::POSTGRES_URL => Some("postgresql://struct@db/struct".into()),
            crate::config::SLACK_API_URL => Some("http://slack.example.com/api".into()),
            _ => None,
        })
        .unwrap_err();
        assert!(
            refused.to_string().contains("STRUCT_SLACK_API_URL"),
            "{refused}"
        );
    }

    #[test]
    fn the_networks_webhooks_may_reach_are_the_ones_configured() {
        let config = Config::from_vars(|name| match name {
            crate::config::POSTGRES_URL => Some("postgresql://struct@db/struct".into()),
            crate::config::WEBHOOK_ALLOWED_NETWORKS => Some("10.0.0.0/8".into()),
            _ => None,
        })
        .unwrap();
        let bare = app(
            &config,
            Arc::new(MemoryStore::new()),
            SigningSecret::generate("k1").unwrap(),
        );
        let (given, _) = with_stores(bare, &config, None).unwrap();
        assert_eq!(
            given.monitoring().unwrap().webhook_networks,
            config.webhook_networks
        );
        assert_eq!(config.webhook_networks.len(), 1);
    }
}
