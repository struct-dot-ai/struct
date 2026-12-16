//! Environment settings for the evaluator. Variable names, defaults and bounds
//! match the Python evaluator. Invalid settings stop startup and report the
//! variable name without disclosing its value.
//!
//! Not read here, because they don't apply to this process: `APP_MODE` (this image runs one
//! process) and `MANAGED_MONITORS_TRIAGE_TEMPORAL_ENABLED` (on this evaluator the API server
//! sends, so the triage hand-off is the send route's to check).

use std::collections::HashMap;

use crate::config::{CONTROL_POOL_SIZE, PIPELINE_EVALUATOR, PIPELINE_EVALUATOR_RUST};
use crate::watermark::ASSUMED_LAG_SECONDS;

/// Where the telemetry watermark reads the consumer lag (`MONITOR_EVALUATOR_CONSUMER_LAG_SOURCE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LagSourceKind {
    /// Every reading assumes the lag (`UnreadableConsumerLag`): the open-source build's fixed lag.
    None,
    /// Read from the broker with the `MONITOR_EVALUATOR_REDPANDA_*` settings.
    Redpanda,
}

impl LagSourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Redpanda => "redpanda",
        }
    }
}

/// `MONITOR_EVALUATOR_REDPANDA_*`. Unset values don't stop the process: every lag read then fails,
/// saying which, and the watermark assumes the lag.
#[derive(Clone, Default, PartialEq)]
pub struct RedpandaSettings {
    pub brokers: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub ca_pem: Option<String>,
    /// `SASL_SSL` as deployed (the default); `PLAINTEXT` or `SASL_PLAINTEXT` for a local broker.
    pub security_protocol: String,
}

impl std::fmt::Debug for RedpandaSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RedpandaSettings")
            .field("brokers", &self.brokers)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<set>"))
            .field("ca_pem", &self.ca_pem.as_ref().map(|_| "<set>"))
            .field("security_protocol", &self.security_protocol)
            .finish()
    }
}

impl RedpandaSettings {
    /// The settings that aren't set (`RedpandaConnection.missing`). The CA is required only for TLS.
    pub fn missing(&self) -> Vec<&'static str> {
        let tls = self.security_protocol.ends_with("SSL");
        let sasl = self.security_protocol.starts_with("SASL");
        let mut names = Vec::new();
        if blank(&self.brokers) {
            names.push("MONITOR_EVALUATOR_REDPANDA_BROKERS");
        }
        if sasl && blank(&self.username) {
            names.push("MONITOR_EVALUATOR_REDPANDA_USERNAME");
        }
        if sasl && blank(&self.password) {
            names.push("MONITOR_EVALUATOR_REDPANDA_PASSWORD");
        }
        if tls && blank(&self.ca_pem) {
            names.push("MONITOR_EVALUATOR_REDPANDA_CA_PEM");
        }
        names
    }
}

fn blank(value: &Option<String>) -> bool {
    value.as_deref().map(str::trim).unwrap_or("").is_empty()
}

#[derive(Clone, PartialEq)]
pub struct Settings {
    /// `APP_ENVIRONMENT`: metrics are recorded only in production, and Application Insights is
    /// configured only in staging and production, as the Python process does.
    pub app_environment: String,
    /// `DATABASE_URL`, and the two pools: the work pool (`DATABASE_POOL_SIZE`,
    /// `DATABASE_MAX_OVERFLOW`) and the control pool (`MONITOR_EVALUATOR_CONTROL_POOL_SIZE`).
    pub database_url: String,
    pub database_pool_size: u32,
    pub database_max_overflow: u32,
    pub control_pool_size: u32,
    /// `MONITOR_EVALUATOR_REPLICA`, else `<hostname>-<pid>`: the name written to `lease_owner`.
    pub replica: String,
    /// `MONITOR_EVALUATOR_PIPELINE`: the `monitor_pipeline` state this evaluator owns.
    pub pipeline: String,
    /// `WORKER_READINESS_PORT` (8081; 0 turns the listener off).
    pub readiness_port: u16,
    /// `WORKER_GRACEFUL_SHUTDOWN_SECONDS` (240, at most 260): the drain budget.
    pub graceful_shutdown_seconds: u32,
    pub consumer_lag_source: LagSourceKind,
    /// `MONITOR_EVALUATOR_ASSUMED_CONSUMER_LAG_SECONDS` (120, 0 to 3600).
    pub assumed_lag_seconds: f64,
    /// `MONITOR_EVALUATOR_OBSERVATION_CONSUMER_LAG`: also read the Observation consumer's group.
    pub observation_consumer_lag: bool,
    /// `MONITOR_EVALUATOR_PARSER_CONTEXTS_LIMIT` (2,000,000, from 1 to 1,000,000,000; Rust only; a
    /// limit far below the default is for exercising the restart):
    /// past this many shared prediction contexts the process restarts itself
    /// ([`crate::parser_memory`]).
    pub parser_contexts_limit: u32,
    pub redpanda: RedpandaSettings,
    /// `REDIS_URL`: the switch heartbeats; without it the staff switch can't see this evaluator.
    pub redis_url: Option<String>,
    /// `APPLICATIONINSIGHTS_CONNECTION_STRING`: metrics and logs to Application Insights.
    pub app_insights_connection_string: Option<String>,
    /// `STRUCT_INGEST_URL` and `STRUCT_INGEST_KEY`: metrics and logs as OTLP to Struct's ingest.
    pub struct_ingest_url: Option<String>,
    pub struct_ingest_key: Option<String>,
    /// `OTEL_METRICS_EXPORTER=none` turns the Struct metric export off, as in the Python process.
    pub otel_metrics_exporter_none: bool,
    /// The Container App's identity, on the telemetry's resource (`CONTAINER_APP_NAME`,
    /// `CONTAINER_APP_REPLICA_NAME`, else `HOSTNAME`).
    pub container_app_name: Option<String>,
    pub container_app_replica_name: Option<String>,
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("app_environment", &self.app_environment)
            .field("database_url", &"<set>")
            .field("database_pool_size", &self.database_pool_size)
            .field("database_max_overflow", &self.database_max_overflow)
            .field("control_pool_size", &self.control_pool_size)
            .field("replica", &self.replica)
            .field("pipeline", &self.pipeline)
            .field("readiness_port", &self.readiness_port)
            .field("graceful_shutdown_seconds", &self.graceful_shutdown_seconds)
            .field("consumer_lag_source", &self.consumer_lag_source)
            .field("assumed_lag_seconds", &self.assumed_lag_seconds)
            .field("observation_consumer_lag", &self.observation_consumer_lag)
            .field("parser_contexts_limit", &self.parser_contexts_limit)
            .field("redpanda", &self.redpanda)
            .field("redis_url", &self.redis_url.as_ref().map(|_| "<set>"))
            .field(
                "app_insights",
                &self.app_insights_connection_string.is_some(),
            )
            .field("struct_ingest_url", &self.struct_ingest_url)
            .field(
                "struct_ingest_key",
                &self.struct_ingest_key.as_ref().map(|_| "<set>"),
            )
            .finish()
    }
}

impl Settings {
    /// From the process environment.
    /// `DATABASE_URL` as a PostgreSQL client reads it: the Python driver's suffix
    /// (`postgresql+psycopg://`, `+asyncpg`, `+psycopg2`) dropped; the query (`application_name`,
    /// `sslmode`) kept.
    pub fn postgres_url(&self) -> String {
        postgres_url(&self.database_url)
    }

    pub fn from_env() -> Result<Self, String> {
        let vars: HashMap<String, String> = std::env::vars().collect();
        Self::from_lookup(|name| vars.get(name).cloned())
    }

    /// From any lookup (tests pass a map).
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let text = |name: &str| {
            lookup(name)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let required = |name: &str| text(name).ok_or_else(|| format!("{name} must be set"));
        let app_environment = required("APP_ENVIRONMENT")?;
        let database_url = required("DATABASE_URL")?;
        let database_pool_size = int(&text, "DATABASE_POOL_SIZE", 8, 1, 100)?;
        let database_max_overflow = int(&text, "DATABASE_MAX_OVERFLOW", 12, 0, 100)?;
        if database_pool_size + database_max_overflow < 2 {
            return Err("DATABASE_POOL_SIZE + DATABASE_MAX_OVERFLOW must be at least 2 so background work cannot \
                        consume every database connection"
                .to_string());
        }
        let control_pool_size = int(
            &text,
            "MONITOR_EVALUATOR_CONTROL_POOL_SIZE",
            CONTROL_POOL_SIZE,
            1,
            20,
        )?;
        let replica = text("MONITOR_EVALUATOR_REPLICA").unwrap_or_else(default_replica_name);
        let pipeline = text("MONITOR_EVALUATOR_PIPELINE")
            .unwrap_or_else(|| PIPELINE_EVALUATOR_RUST.to_string());
        if pipeline != PIPELINE_EVALUATOR_RUST && pipeline != PIPELINE_EVALUATOR {
            return Err(format!(
                "MONITOR_EVALUATOR_PIPELINE must be {PIPELINE_EVALUATOR_RUST} or {PIPELINE_EVALUATOR}"
            ));
        }
        let readiness_port = int(&text, "WORKER_READINESS_PORT", 8081u32, 0, 65_535)?;
        let graceful_shutdown_seconds =
            int(&text, "WORKER_GRACEFUL_SHUTDOWN_SECONDS", 240, 0, 260)?;
        let consumer_lag_source = match text("MONITOR_EVALUATOR_CONSUMER_LAG_SOURCE").as_deref() {
            None | Some("none") => LagSourceKind::None,
            Some("redpanda") => LagSourceKind::Redpanda,
            Some(_) => {
                return Err(
                    "MONITOR_EVALUATOR_CONSUMER_LAG_SOURCE must be none or redpanda".to_string(),
                )
            }
        };
        let assumed_lag_seconds = match text("MONITOR_EVALUATOR_ASSUMED_CONSUMER_LAG_SECONDS") {
            None => ASSUMED_LAG_SECONDS,
            Some(value) => value
                .parse::<f64>()
                .ok()
                .filter(|seconds| seconds.is_finite() && (0.0..=3600.0).contains(seconds))
                .ok_or_else(|| {
                    "MONITOR_EVALUATOR_ASSUMED_CONSUMER_LAG_SECONDS must be a number of seconds from 0 to 3600"
                        .to_string()
                })?,
        };
        let observation_consumer_lag =
            boolean(&text, "MONITOR_EVALUATOR_OBSERVATION_CONSUMER_LAG", false)?;
        let parser_contexts_limit = int(
            &text,
            "MONITOR_EVALUATOR_PARSER_CONTEXTS_LIMIT",
            crate::parser_memory::DEFAULT_PARSER_CONTEXTS_LIMIT,
            1,
            1_000_000_000,
        )?;
        let security_protocol = text("MONITOR_EVALUATOR_REDPANDA_SECURITY_PROTOCOL")
            .unwrap_or_else(|| "SASL_SSL".to_string());
        if !["SASL_SSL", "SASL_PLAINTEXT", "PLAINTEXT", "SSL"].contains(&security_protocol.as_str())
        {
            return Err(
                "MONITOR_EVALUATOR_REDPANDA_SECURITY_PROTOCOL must be SASL_SSL, SASL_PLAINTEXT, SSL or PLAINTEXT"
                    .to_string(),
            );
        }
        // The CA keeps its line breaks: only an all-blank value counts as unset.
        let ca_pem =
            lookup("MONITOR_EVALUATOR_REDPANDA_CA_PEM").filter(|pem| !pem.trim().is_empty());
        let redpanda = RedpandaSettings {
            brokers: text("MONITOR_EVALUATOR_REDPANDA_BROKERS"),
            username: text("MONITOR_EVALUATOR_REDPANDA_USERNAME"),
            password: lookup("MONITOR_EVALUATOR_REDPANDA_PASSWORD")
                .filter(|value| !value.trim().is_empty()),
            ca_pem,
            security_protocol,
        };
        Ok(Self {
            app_environment,
            database_url,
            database_pool_size,
            database_max_overflow,
            control_pool_size,
            replica,
            pipeline,
            readiness_port: u16::try_from(readiness_port).unwrap_or(8081),
            graceful_shutdown_seconds,
            consumer_lag_source,
            assumed_lag_seconds,
            observation_consumer_lag,
            parser_contexts_limit,
            redpanda,
            redis_url: text("REDIS_URL"),
            app_insights_connection_string: text("APPLICATIONINSIGHTS_CONNECTION_STRING"),
            struct_ingest_url: text("STRUCT_INGEST_URL"),
            struct_ingest_key: text("STRUCT_INGEST_KEY"),
            otel_metrics_exporter_none: text("OTEL_METRICS_EXPORTER")
                .map(|value| value.eq_ignore_ascii_case("none"))
                .unwrap_or(false),
            container_app_name: text("CONTAINER_APP_NAME"),
            container_app_replica_name: text("CONTAINER_APP_REPLICA_NAME")
                .or_else(|| text("HOSTNAME")),
        })
    }

    /// Production records metrics.
    pub fn is_production(&self) -> bool {
        matches!(
            self.app_environment.to_ascii_lowercase().as_str(),
            "production" | "prod"
        )
    }

    /// Staging and production configure Application Insights (`is_staging_or_production`).
    pub fn is_staging_or_production(&self) -> bool {
        self.is_production() || self.app_environment.eq_ignore_ascii_case("staging")
    }
}

fn int(
    text: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: u32,
    low: u32,
    high: u32,
) -> Result<u32, String> {
    match text(name) {
        None => Ok(default),
        Some(value) => value
            .parse::<u32>()
            .ok()
            .filter(|number| (low..=high).contains(number))
            .ok_or_else(|| format!("{name} must be a whole number from {low} to {high}")),
    }
}

/// pydantic's spellings of a boolean.
fn boolean(
    text: &impl Fn(&str) -> Option<String>,
    name: &str,
    default: bool,
) -> Result<bool, String> {
    match text(name).map(|value| value.to_ascii_lowercase()) {
        None => Ok(default),
        Some(value) => match value.as_str() {
            "1" | "true" | "t" | "yes" | "y" | "on" => Ok(true),
            "0" | "false" | "f" | "no" | "n" | "off" => Ok(false),
            _ => Err(format!("{name} must be true or false")),
        },
    }
}

/// `<hostname>-<pid>`: unique per process, readable in `lease_owner`.
pub fn default_replica_name() -> String {
    format!("{}-{}", hostname(), std::process::id())
}

/// The kernel's host name, as Python's `socket.gethostname()`.
pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .or_else(|| {
            std::env::var("HOSTNAME")
                .ok()
                .filter(|name| !name.is_empty())
        })
        .unwrap_or_else(|| "localhost".to_string())
}

/// See [`Settings::postgres_url`].
pub fn postgres_url(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let base = scheme.split('+').next().unwrap_or(scheme);
            let base = if base == "postgres" {
                "postgresql"
            } else {
                base
            };
            format!("{base}://{rest}")
        }
        None => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(pairs: &[(&str, &str)]) -> Result<Settings, String> {
        let mut vars: HashMap<String, String> = HashMap::from([
            ("APP_ENVIRONMENT".to_string(), "production".to_string()),
            (
                "DATABASE_URL".to_string(),
                "postgres://localhost/postgres".to_string(),
            ),
        ]);
        for (name, value) in pairs {
            vars.insert(name.to_string(), value.to_string());
        }
        Settings::from_lookup(|name| vars.get(name).cloned())
    }

    #[test]
    fn the_python_drivers_database_url_reads_as_a_postgres_url() {
        assert_eq!(
            postgres_url(
                "postgresql+psycopg://u:p@127.0.0.1:27832/metrics?application_name=probe-a"
            ),
            "postgresql://u:p@127.0.0.1:27832/metrics?application_name=probe-a"
        );
        assert_eq!(
            postgres_url("postgresql+asyncpg://u@db/x"),
            "postgresql://u@db/x"
        );
        assert_eq!(
            postgres_url("postgres://u@db/x?sslmode=require"),
            "postgresql://u@db/x?sslmode=require"
        );
        assert_eq!(postgres_url("unused"), "unused");
    }

    #[test]
    fn the_defaults_are_the_python_processs() {
        let settings = settings(&[]).unwrap();
        assert_eq!(settings.readiness_port, 8081);
        assert_eq!(settings.graceful_shutdown_seconds, 240);
        assert_eq!(
            (
                settings.database_pool_size,
                settings.database_max_overflow,
                settings.control_pool_size
            ),
            (8, 12, 3)
        );
        assert_eq!(settings.pipeline, "evaluator_rust");
        assert_eq!(settings.consumer_lag_source, LagSourceKind::None);
        assert_eq!(settings.assumed_lag_seconds, 120.0);
        assert!(!settings.observation_consumer_lag);
        assert!(settings
            .replica
            .ends_with(&format!("-{}", std::process::id())));
        assert_eq!(settings.redpanda.security_protocol, "SASL_SSL");
        assert!(settings.is_production() && settings.is_staging_or_production());
    }

    #[test]
    fn every_setting_is_read_by_its_python_name() {
        let settings = settings(&[
            ("WORKER_READINESS_PORT", "0"),
            ("WORKER_GRACEFUL_SHUTDOWN_SECONDS", "200"),
            ("DATABASE_POOL_SIZE", "10"),
            ("DATABASE_MAX_OVERFLOW", "0"),
            ("MONITOR_EVALUATOR_CONTROL_POOL_SIZE", "4"),
            ("MONITOR_EVALUATOR_REPLICA", "eval-a"),
            ("MONITOR_EVALUATOR_PIPELINE", "evaluator"),
            ("MONITOR_EVALUATOR_CONSUMER_LAG_SOURCE", "redpanda"),
            ("MONITOR_EVALUATOR_ASSUMED_CONSUMER_LAG_SECONDS", "0"),
            ("MONITOR_EVALUATOR_OBSERVATION_CONSUMER_LAG", "True"),
            (
                "MONITOR_EVALUATOR_REDPANDA_BROKERS",
                "10.3.5.36:9093,10.3.5.37:9093",
            ),
            ("MONITOR_EVALUATOR_REDPANDA_USERNAME", "struct-lag-reader"),
            ("REDIS_URL", "rediss://cache:10000"),
            ("APP_ENVIRONMENT", "staging"),
        ])
        .unwrap();
        assert_eq!(settings.readiness_port, 0);
        assert_eq!(settings.graceful_shutdown_seconds, 200);
        assert_eq!(
            (
                settings.database_pool_size,
                settings.database_max_overflow,
                settings.control_pool_size
            ),
            (10, 0, 4)
        );
        assert_eq!(
            (settings.replica.as_str(), settings.pipeline.as_str()),
            ("eval-a", "evaluator")
        );
        assert_eq!(settings.consumer_lag_source, LagSourceKind::Redpanda);
        assert_eq!(settings.assumed_lag_seconds, 0.0);
        assert!(settings.observation_consumer_lag);
        assert_eq!(
            settings.redpanda.missing(),
            vec![
                "MONITOR_EVALUATOR_REDPANDA_PASSWORD",
                "MONITOR_EVALUATOR_REDPANDA_CA_PEM"
            ]
        );
        assert!(!settings.is_production() && settings.is_staging_or_production());
        let debug = format!("{settings:?}");
        assert!(!debug.contains("cache:10000") && !debug.contains("postgres://"));
    }

    #[test]
    fn an_invalid_value_stops_the_start_naming_the_variable_but_not_the_value() {
        for (name, value) in [
            ("WORKER_GRACEFUL_SHUTDOWN_SECONDS", "261"),
            ("WORKER_READINESS_PORT", "70000"),
            ("MONITOR_EVALUATOR_CONTROL_POOL_SIZE", "21"),
            ("MONITOR_EVALUATOR_ASSUMED_CONSUMER_LAG_SECONDS", "3601"),
            ("MONITOR_EVALUATOR_CONSUMER_LAG_SOURCE", "kafka"),
            ("MONITOR_EVALUATOR_OBSERVATION_CONSUMER_LAG", "maybe"),
            ("MONITOR_EVALUATOR_PIPELINE", "old"),
        ] {
            let error = settings(&[(name, value)]).unwrap_err();
            assert!(error.contains(name) && !error.contains(value), "{error}");
        }
        assert!(settings(&[("DATABASE_POOL_SIZE", "1"), ("DATABASE_MAX_OVERFLOW", "0")]).is_err());
        let missing = Settings::from_lookup(|_| None).unwrap_err();
        assert_eq!(missing, "APP_ENVIRONMENT must be set");
    }
}
