//! The evaluator's configuration, from the environment.
//!
//! | Variable | Default | What |
//! |---|---|---|
//! | `STRUCT_POSTGRES_URL` | required | The PostgreSQL that holds the installation's tables |
//! | `STRUCT_POSTGRES_SCHEMA` | `struct` | The schema they are in: lowercase letters, digits and underscores |
//! | `STRUCT_CLICKHOUSE_URL` | `http://127.0.0.1:8123` | ClickHouse's HTTP interface: `http://` or `https://`, a host and a port |
//! | `STRUCT_CLICKHOUSE_USER` | `default` | The login checks read as |
//! | `STRUCT_CLICKHOUSE_PASSWORD` | empty | Its password |
//! | `STRUCT_CLICKHOUSE_DATABASE` | `default` | The database that holds the telemetry tables |
//! | `STRUCT_CLICKHOUSE_CA_FILE` | none | A PEM file of certificate authorities that ClickHouse's certificate is also checked against, with an `https://` URL only; read at the start, which a file that can't be used stops |
//! | `STRUCT_EVALUATOR_ASSUMED_LAG_SECONDS` | `120` | How long telemetry is assumed to take to land: a check of a point waits this long past it |
//! | `STRUCT_EVALUATOR_CHECKS` | `16` | Checks this process runs at once |
//! | `STRUCT_EVALUATOR_DELIVERIES` | `4` | Alerts this process sends at once |
//! | `STRUCT_EVALUATOR_POSTGRES_CONNECTIONS` | `10` | The checks' connections; the loops keep 3 more of their own |
//! | `STRUCT_EVALUATOR_NAME` | the host name and process id | The name a lease records as its holder |
//! | `STRUCT_EVALUATOR_DRAIN_SECONDS` | `240` | How long a stopping process lets running checks and sends finish |
//! | `STRUCT_EVALUATOR_BAND_TRAINING_INTERVAL_SECONDS` | `60` | How often the evaluator sweeps for anomaly monitors due for band training |
//! | `STRUCT_WEB_URL` | none | The web app's address, which links in alerts start with |
//! | `STRUCT_WEBHOOK_CA_FILE` | none | PEM certificates that receivers' TLS (webhooks and Slack) is also trusted with |
//! | `STRUCT_WEBHOOK_ALLOWED_NETWORKS` | none | Networks webhooks may reach although they are not public, comma-separated (`10.0.0.0/8,192.168.1.20/32`) |
//! | `STRUCT_SLACK_API_URL` | `https://slack.com/api/` | Slack's Web API, when the installation's Slack is elsewhere |
//! | `STRUCT_SLACK_CHART_FONT` | `/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf` | The font the alert card's chart is drawn in (the image installs it); read at the start, and without it cards have no chart |
//! | `STRUCT_KAFKA_BROKERS` | none | Accepted; the lag is still assumed (reading Kafka's is not built yet) |
//!
//! Nothing else is read: no cache, no queue to report to, no service token, no Slack token, since
//! each Slack destination holds the bot token it posts with, and no readiness port of its own: the
//! server's `/readyz` reports on the checks.

use std::path::PathBuf;

use struct_telemetry::CA_FILE_VARIABLE;

/// The installation's ClickHouse, as checks read it.
#[derive(Clone, PartialEq, Eq)]
pub struct ClickHouse {
    pub secure: bool,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub database: String,
    /// The PEM file of certificate authorities its certificate is also checked against
    /// (`STRUCT_CLICKHOUSE_CA_FILE`), read when the evaluator is built.
    pub ca_file: Option<PathBuf>,
}

impl std::fmt::Debug for ClickHouse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClickHouse")
            .field("secure", &self.secure)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("database", &self.database)
            .field("ca_file", &self.ca_file)
            .finish_non_exhaustive()
    }
}

/// Everything the evaluator is configured with.
#[derive(Clone, PartialEq)]
pub struct Settings {
    pub postgres_url: String,
    pub schema: String,
    pub clickhouse: ClickHouse,
    pub assumed_lag_seconds: f64,
    pub checks: usize,
    pub deliveries: usize,
    pub postgres_connections: u32,
    pub name: String,
    pub drain_seconds: f64,
    pub band_training_interval_seconds: f64,
    pub web_url: Option<String>,
    pub webhook_ca_file: Option<PathBuf>,
    pub webhook_allowed_networks: Vec<struct_notify::Network>,
    pub slack_api_url: Option<String>,
    /// The alert card chart's font file (`STRUCT_SLACK_CHART_FONT`).
    pub slack_chart_font: PathBuf,
    pub kafka_brokers: Option<String>,
}

impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("postgres_url", &"<set>")
            .field("schema", &self.schema)
            .field("clickhouse", &self.clickhouse)
            .field("assumed_lag_seconds", &self.assumed_lag_seconds)
            .field("checks", &self.checks)
            .field("deliveries", &self.deliveries)
            .field("postgres_connections", &self.postgres_connections)
            .field("name", &self.name)
            .field("drain_seconds", &self.drain_seconds)
            .field(
                "band_training_interval_seconds",
                &self.band_training_interval_seconds,
            )
            .field("web_url", &self.web_url)
            .field("webhook_ca_file", &self.webhook_ca_file)
            .field("webhook_allowed_networks", &self.webhook_allowed_networks)
            .field("slack_api_url", &self.slack_api_url)
            .field("slack_chart_font", &self.slack_chart_font)
            .field("kafka_brokers", &self.kafka_brokers)
            .finish()
    }
}

impl Settings {
    pub fn from_env() -> Result<Settings, String> {
        Settings::from_vars(|name| std::env::var(name).ok())
    }

    /// The settings `get` gives, each refused with the variable's name when it can't be used.
    pub fn from_vars(get: impl Fn(&str) -> Option<String>) -> Result<Settings, String> {
        let text = |name: &str| {
            get(name)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let postgres_url = text("STRUCT_POSTGRES_URL").ok_or(
            "STRUCT_POSTGRES_URL must be set: the PostgreSQL that holds the installation's tables",
        )?;
        if !(postgres_url.starts_with("postgres://") || postgres_url.starts_with("postgresql://")) {
            return Err("STRUCT_POSTGRES_URL must be a postgres:// or postgresql:// URL".into());
        }
        let schema = text("STRUCT_POSTGRES_SCHEMA").unwrap_or_else(|| "struct".into());
        struct_store::Schema::new(&schema)
            .map_err(|error| format!("STRUCT_POSTGRES_SCHEMA: {error}"))?;
        let clickhouse = clickhouse(
            text("STRUCT_CLICKHOUSE_URL").as_deref(),
            text("STRUCT_CLICKHOUSE_USER"),
            get("STRUCT_CLICKHOUSE_PASSWORD").unwrap_or_default(),
            text("STRUCT_CLICKHOUSE_DATABASE"),
            text(CA_FILE_VARIABLE).map(PathBuf::from),
        )?;
        let assumed_lag_seconds = number(
            text("STRUCT_EVALUATOR_ASSUMED_LAG_SECONDS"),
            "STRUCT_EVALUATOR_ASSUMED_LAG_SECONDS",
            120.0,
            0.0,
            86_400.0,
        )?;
        let checks = whole(
            text("STRUCT_EVALUATOR_CHECKS"),
            "STRUCT_EVALUATOR_CHECKS",
            16,
            1,
            256,
        )?;
        let deliveries = whole(
            text("STRUCT_EVALUATOR_DELIVERIES"),
            "STRUCT_EVALUATOR_DELIVERIES",
            4,
            1,
            64,
        )?;
        // The check's store holds a connection for each write phase's guard and takes another for its
        // writers: at least two per write phase (three at once).
        let postgres_connections = whole(
            text("STRUCT_EVALUATOR_POSTGRES_CONNECTIONS"),
            "STRUCT_EVALUATOR_POSTGRES_CONNECTIONS",
            10,
            6,
            200,
        )?;
        let postgres_connections = u32::try_from(postgres_connections).unwrap_or(200);
        let name = text("STRUCT_EVALUATOR_NAME").unwrap_or_else(default_name);
        let drain_seconds = number(
            text("STRUCT_EVALUATOR_DRAIN_SECONDS"),
            "STRUCT_EVALUATOR_DRAIN_SECONDS",
            240.0,
            0.0,
            3_600.0,
        )?;
        let band_training_interval_seconds = number(
            text("STRUCT_EVALUATOR_BAND_TRAINING_INTERVAL_SECONDS"),
            "STRUCT_EVALUATOR_BAND_TRAINING_INTERVAL_SECONDS",
            60.0,
            1.0,
            86_400.0,
        )?;
        let web_url = text("STRUCT_WEB_URL");
        if let Some(web_url) = &web_url {
            let parsed = url::Url::parse(web_url)
                .map_err(|error| format!("STRUCT_WEB_URL must be a URL: {error}"))?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err("STRUCT_WEB_URL must be an http:// or https:// URL".into());
            }
        }
        let webhook_ca_file = text("STRUCT_WEBHOOK_CA_FILE").map(PathBuf::from);
        let webhook_allowed_networks = text("STRUCT_WEBHOOK_ALLOWED_NETWORKS")
            .map(|list| {
                list.split(',')
                    .map(str::trim)
                    .filter(|network| !network.is_empty())
                    .map(|network| {
                        network.parse::<struct_notify::Network>().map_err(|error| {
                            format!("STRUCT_WEBHOOK_ALLOWED_NETWORKS: {network}: {error}")
                        })
                    })
                    .collect::<Result<Vec<_>, String>>()
            })
            .transpose()?
            .unwrap_or_default();
        let slack_api_url = text("STRUCT_SLACK_API_URL");
        if let Some(api) = &slack_api_url {
            if !api.starts_with("https://") || !api.ends_with('/') {
                return Err("STRUCT_SLACK_API_URL must be an https:// address ending in /".into());
            }
        }
        Ok(Settings {
            postgres_url,
            schema,
            clickhouse,
            assumed_lag_seconds,
            checks,
            deliveries,
            postgres_connections,
            name,
            drain_seconds,
            band_training_interval_seconds,
            web_url,
            webhook_ca_file,
            webhook_allowed_networks,
            slack_api_url,
            slack_chart_font: text("STRUCT_SLACK_CHART_FONT").map_or_else(
                || PathBuf::from(struct_alerts_png::DEFAULT_FONT_PATH),
                PathBuf::from,
            ),
            kafka_brokers: text("STRUCT_KAFKA_BROKERS"),
        })
    }
}

/// `STRUCT_CLICKHOUSE_URL` and its login: a scheme, a host and an optional port, nothing else. And
/// the file of certificate authorities, with an `https://` URL only.
fn clickhouse(
    url: Option<&str>,
    user: Option<String>,
    password: String,
    database: Option<String>,
    ca_file: Option<PathBuf>,
) -> Result<ClickHouse, String> {
    let url = url.unwrap_or("http://127.0.0.1:8123");
    let parsed = url::Url::parse(url)
        .map_err(|error| format!("STRUCT_CLICKHOUSE_URL must be a URL: {error}"))?;
    let secure = match parsed.scheme() {
        "http" => false,
        "https" => true,
        _ => return Err("STRUCT_CLICKHOUSE_URL must be an http:// or https:// URL".into()),
    };
    if ca_file.is_some() && !secure {
        return Err(format!(
            "{CA_FILE_VARIABLE} is set, but STRUCT_CLICKHOUSE_URL is not https://: certificate \
             authorities are used only over TLS"
        ));
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !matches!(parsed.path(), "" | "/")
    {
        return Err(
            "STRUCT_CLICKHOUSE_URL takes a scheme, a host and a port only: the login goes in \
             STRUCT_CLICKHOUSE_USER and STRUCT_CLICKHOUSE_PASSWORD"
                .into(),
        );
    }
    // An IPv6 address keeps its brackets: the reader puts the host into its URL as it is.
    let host = parsed
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or("STRUCT_CLICKHOUSE_URL must name a host")?
        .to_string();
    // The URL parser forgets a scheme's own port written out (`https://ch:443`): kept when written,
    // and ClickHouse's own ports (8123, 8443) when none is.
    let port = match parsed.port() {
        Some(port) => port,
        None if written_port(url) => {
            parsed
                .port_or_known_default()
                .unwrap_or(if secure { 443 } else { 80 })
        }
        None => {
            if secure {
                8443
            } else {
                8123
            }
        }
    };
    let database = database.unwrap_or_else(|| "default".into());
    if !database
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(
            "STRUCT_CLICKHOUSE_DATABASE must be a plain name: letters, digits and underscores"
                .into(),
        );
    }
    Ok(ClickHouse {
        secure,
        host,
        port,
        user: user.unwrap_or_else(|| "default".into()),
        password,
        database,
        ca_file,
    })
}

/// Whether `url` writes a port after its host (`http://ch:80`, `http://[::1]:8123`).
fn written_port(url: &str) -> bool {
    let authority = url
        .split_once("://")
        .map_or(url, |(_, rest)| rest)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let host_and_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, rest)| rest);
    host_and_port.rsplit_once(':').is_some_and(|(host, port)| {
        !port.is_empty()
            && port.bytes().all(|b| b.is_ascii_digit())
            && (!host.starts_with('[') || host.ends_with(']'))
    })
}

fn number(
    text: Option<String>,
    name: &str,
    default: f64,
    low: f64,
    high: f64,
) -> Result<f64, String> {
    let Some(text) = text else {
        return Ok(default);
    };
    let value: f64 = text
        .parse()
        .map_err(|_| format!("{name} must be a number of seconds, not {text:?}"))?;
    if !value.is_finite() || value < low || value > high {
        return Err(format!(
            "{name} must be between {low} and {high}, not {text}"
        ));
    }
    Ok(value)
}

fn whole(
    text: Option<String>,
    name: &str,
    default: usize,
    low: usize,
    high: usize,
) -> Result<usize, String> {
    let Some(text) = text else {
        return Ok(default);
    };
    let value: usize = text
        .parse()
        .map_err(|_| format!("{name} must be a whole number, not {text:?}"))?;
    if value < low || value > high {
        return Err(format!(
            "{name} must be between {low} and {high}, not {value}"
        ));
    }
    Ok(value)
}

/// The host's name and this process's id: two copies on one host still hold their leases apart.
fn default_name() -> String {
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "struct".into());
    format!("{host}-{}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn settings(pairs: &[(&str, &str)]) -> Result<Settings, String> {
        let vars: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Settings::from_vars(|name| vars.get(name).cloned())
    }

    const URL: (&str, &str) = ("STRUCT_POSTGRES_URL", "postgresql://struct@db/struct");

    #[test]
    fn the_defaults_need_only_the_database() {
        let s = settings(&[URL]).unwrap();
        assert_eq!(s.schema, "struct");
        assert_eq!(
            s.clickhouse,
            ClickHouse {
                secure: false,
                host: "127.0.0.1".into(),
                port: 8123,
                user: "default".into(),
                password: String::new(),
                database: "default".into(),
                ca_file: None,
            }
        );
        assert_eq!(
            (s.checks, s.deliveries, s.postgres_connections),
            (16, 4, 10)
        );
        assert_eq!(
            (
                s.assumed_lag_seconds,
                s.drain_seconds,
                s.band_training_interval_seconds
            ),
            (120.0, 240.0, 60.0)
        );
        assert!(s.name.ends_with(&format!("-{}", std::process::id())));
        assert_eq!(
            (s.web_url, s.webhook_ca_file, s.kafka_brokers),
            (None, None, None)
        );
        assert!(s.webhook_allowed_networks.is_empty() && s.slack_api_url.is_none());
        assert!(settings(&[])
            .unwrap_err()
            .starts_with("STRUCT_POSTGRES_URL must be set"));
    }

    #[test]
    fn each_setting_is_read() {
        let s = settings(&[
            URL,
            ("STRUCT_POSTGRES_SCHEMA", "monitoring_2"),
            ("STRUCT_CLICKHOUSE_URL", "https://ch.example.com"),
            ("STRUCT_CLICKHOUSE_USER", "reader"),
            ("STRUCT_CLICKHOUSE_PASSWORD", " secret "),
            ("STRUCT_CLICKHOUSE_DATABASE", "telemetry"),
            (
                "STRUCT_CLICKHOUSE_CA_FILE",
                " /etc/struct/clickhouse-ca.pem ",
            ),
            ("STRUCT_EVALUATOR_ASSUMED_LAG_SECONDS", "30"),
            ("STRUCT_EVALUATOR_CHECKS", "4"),
            ("STRUCT_EVALUATOR_DELIVERIES", "2"),
            ("STRUCT_EVALUATOR_POSTGRES_CONNECTIONS", "8"),
            ("STRUCT_EVALUATOR_NAME", "evaluator-a"),
            ("STRUCT_EVALUATOR_DRAIN_SECONDS", "5"),
            ("STRUCT_EVALUATOR_BAND_TRAINING_INTERVAL_SECONDS", "15"),
            ("STRUCT_WEB_URL", "https://struct.example.com"),
            ("STRUCT_WEBHOOK_CA_FILE", "/etc/struct/ca.pem"),
            (
                "STRUCT_WEBHOOK_ALLOWED_NETWORKS",
                "10.0.0.0/8, 192.168.1.20/32",
            ),
            ("STRUCT_SLACK_API_URL", "https://slack.example.com/api/"),
            ("STRUCT_KAFKA_BROKERS", "kafka:9092"),
        ])
        .unwrap();
        assert_eq!(s.webhook_allowed_networks.len(), 2);
        assert_eq!(
            s.slack_api_url.as_deref(),
            Some("https://slack.example.com/api/")
        );
        assert_eq!(s.schema, "monitoring_2");
        assert_eq!(
            s.clickhouse,
            ClickHouse {
                secure: true,
                host: "ch.example.com".into(),
                port: 8443,
                user: "reader".into(),
                password: " secret ".into(),
                database: "telemetry".into(),
                ca_file: Some(PathBuf::from("/etc/struct/clickhouse-ca.pem")),
            }
        );
        assert_eq!((s.checks, s.deliveries, s.postgres_connections), (4, 2, 8));
        assert_eq!(
            (
                s.assumed_lag_seconds,
                s.drain_seconds,
                s.band_training_interval_seconds
            ),
            (30.0, 5.0, 15.0)
        );
        assert_eq!(s.name, "evaluator-a");
        assert_eq!(s.web_url.as_deref(), Some("https://struct.example.com"));
        assert_eq!(s.webhook_ca_file, Some(PathBuf::from("/etc/struct/ca.pem")));
        assert_eq!(s.kafka_brokers.as_deref(), Some("kafka:9092"));
        // Debug never prints the database's URL or ClickHouse's password.
        let printed = format!("{s:?}");
        assert!(
            !printed.contains("struct@db") && !printed.contains("secret"),
            "{printed}"
        );
    }

    #[test]
    fn a_clickhouse_address_keeps_a_written_port_and_an_ipv6_hosts_brackets() {
        let address = |url: &str| {
            let settings = settings(&[
                ("STRUCT_POSTGRES_URL", "postgresql://u:p@db:5432/struct"),
                ("STRUCT_CLICKHOUSE_URL", url),
            ])
            .unwrap();
            (
                settings.clickhouse.host,
                settings.clickhouse.port,
                settings.clickhouse.secure,
            )
        };
        assert_eq!(
            address("https://ch.example.com:443"),
            ("ch.example.com".into(), 443, true)
        );
        assert_eq!(
            address("http://proxy.example.com:80/"),
            ("proxy.example.com".into(), 80, false)
        );
        assert_eq!(
            address("https://ch.example.com"),
            ("ch.example.com".into(), 8443, true)
        );
        assert_eq!(
            address("http://ch.example.com"),
            ("ch.example.com".into(), 8123, false)
        );
        assert_eq!(address("http://[::1]:8123"), ("[::1]".into(), 8123, false));
        assert_eq!(address("http://[::1]"), ("[::1]".into(), 8123, false));
        assert_eq!(address("https://[::1]:443"), ("[::1]".into(), 443, true));
    }

    #[test]
    fn what_cant_be_used_is_refused_by_name() {
        for (pair, starts) in [
            (
                ("STRUCT_POSTGRES_SCHEMA", "Struct"),
                "STRUCT_POSTGRES_SCHEMA",
            ),
            (("STRUCT_POSTGRES_SCHEMA", "a-b"), "STRUCT_POSTGRES_SCHEMA"),
            (
                ("STRUCT_CLICKHOUSE_URL", "tcp://ch:9000"),
                "STRUCT_CLICKHOUSE_URL",
            ),
            (
                ("STRUCT_CLICKHOUSE_URL", "http://u:p@ch:8123"),
                "STRUCT_CLICKHOUSE_URL",
            ),
            (
                ("STRUCT_CLICKHOUSE_URL", "http://ch:8123/db"),
                "STRUCT_CLICKHOUSE_URL",
            ),
            (
                ("STRUCT_CLICKHOUSE_DATABASE", "my-db"),
                "STRUCT_CLICKHOUSE_DATABASE",
            ),
            // The default address is http://, which certificate authorities don't apply to.
            (
                ("STRUCT_CLICKHOUSE_CA_FILE", "/etc/struct/clickhouse-ca.pem"),
                "STRUCT_CLICKHOUSE_CA_FILE is set, but STRUCT_CLICKHOUSE_URL is not https://",
            ),
            (
                ("STRUCT_EVALUATOR_ASSUMED_LAG_SECONDS", "-1"),
                "STRUCT_EVALUATOR_ASSUMED_LAG_SECONDS",
            ),
            (("STRUCT_EVALUATOR_CHECKS", "0"), "STRUCT_EVALUATOR_CHECKS"),
            (
                ("STRUCT_EVALUATOR_BAND_TRAINING_INTERVAL_SECONDS", "0"),
                "STRUCT_EVALUATOR_BAND_TRAINING_INTERVAL_SECONDS",
            ),
            (
                ("STRUCT_EVALUATOR_POSTGRES_CONNECTIONS", "5"),
                "STRUCT_EVALUATOR_POSTGRES_CONNECTIONS",
            ),
            (("STRUCT_WEB_URL", "ftp://x"), "STRUCT_WEB_URL"),
            (
                ("STRUCT_WEBHOOK_ALLOWED_NETWORKS", "10.0.0.0/33"),
                "STRUCT_WEBHOOK_ALLOWED_NETWORKS",
            ),
            (
                ("STRUCT_SLACK_API_URL", "http://slack.example.com/api/"),
                "STRUCT_SLACK_API_URL",
            ),
        ] {
            let error = settings(&[URL, pair]).unwrap_err();
            assert!(error.starts_with(starts), "{pair:?}: {error}");
        }
        let error = settings(&[("STRUCT_POSTGRES_URL", "mysql://x")]).unwrap_err();
        assert!(error.starts_with("STRUCT_POSTGRES_URL"), "{error}");
    }

    #[test]
    fn no_readiness_port_is_read() {
        // Nothing would listen on it: the server's `/readyz` reports on the checks. So no value of
        // the old setting stops a start, or changes anything.
        let without = settings(&[URL, ("STRUCT_EVALUATOR_NAME", "a")]).unwrap();
        for port in ["9091", "70000", "none"] {
            let with = settings(&[
                URL,
                ("STRUCT_EVALUATOR_NAME", "a"),
                ("STRUCT_EVALUATOR_READINESS_PORT", port),
            ]);
            assert_eq!(with.as_ref(), Ok(&without), "{port}");
        }
    }
}
