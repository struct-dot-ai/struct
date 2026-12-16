//! The image's settings. They are read once, from the environment, before anything starts, and
//! every problem is reported at once, in plain words, so one edit fixes them all.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::time::Duration;

/// The variables the supervisor reads. The README's table lists the same names and defaults.
pub mod var {
    pub const DATA_DIR: &str = "STRUCT_DATA_DIR";
    pub const PORT: &str = "STRUCT_PORT";
    pub const POSTGRES_URL: &str = "STRUCT_POSTGRES_URL";
    pub const CLICKHOUSE_URL: &str = "STRUCT_CLICKHOUSE_URL";
    pub const CLICKHOUSE_USER: &str = "STRUCT_CLICKHOUSE_USER";
    pub const CLICKHOUSE_PASSWORD: &str = "STRUCT_CLICKHOUSE_PASSWORD";
    pub const CLICKHOUSE_DATABASE: &str = "STRUCT_CLICKHOUSE_DATABASE";
    /// The external ClickHouse's certificate authorities. The Struct binary reads and checks the
    /// file, and names the variable in struct-telemetry; this crate, which depends on libc only,
    /// names it again, and a test keeps the two equal.
    pub const CLICKHOUSE_CA_FILE: &str = "STRUCT_CLICKHOUSE_CA_FILE";
    pub const CLICKHOUSE_HTTP_PORT: &str = "STRUCT_CLICKHOUSE_HTTP_PORT";
    pub const CLICKHOUSE_TCP_PORT: &str = "STRUCT_CLICKHOUSE_TCP_PORT";
    pub const COLLECTOR_PORT: &str = "STRUCT_COLLECTOR_PORT";
    pub const COLLECTOR_HEALTH_PORT: &str = "STRUCT_COLLECTOR_HEALTH_PORT";
    pub const COLLECTOR_MEMORY_LIMIT_MIB: &str = "STRUCT_COLLECTOR_MEMORY_LIMIT_MIB";
    pub const KAFKA_BROKERS: &str = "STRUCT_KAFKA_BROKERS";
    pub const KAFKA_TOPIC_PREFIX: &str = "STRUCT_KAFKA_TOPIC_PREFIX";
    pub const KAFKA_SECURITY_PROTOCOL: &str = "STRUCT_KAFKA_SECURITY_PROTOCOL";
    pub const KAFKA_SASL_MECHANISM: &str = "STRUCT_KAFKA_SASL_MECHANISM";
    pub const KAFKA_SASL_USERNAME: &str = "STRUCT_KAFKA_SASL_USERNAME";
    pub const KAFKA_SASL_PASSWORD: &str = "STRUCT_KAFKA_SASL_PASSWORD";
    pub const KAFKA_CA_FILE: &str = "STRUCT_KAFKA_CA_FILE";
    /// Set by the supervisor for the Struct binary: where its ingest hands telemetry on.
    pub const COLLECTOR_URL: &str = "STRUCT_COLLECTOR_URL";
    /// The Struct binary's own settings that the supervisor reads too: a port of ingest's own
    /// (checked against the container's other ports), the address the binary listens on (where
    /// its readiness is read) and its stop budget (how long the supervisor waits for it to stop).
    pub const INGEST_PORT: &str = "STRUCT_INGEST_PORT";
    pub const LISTEN_ADDRESS: &str = "STRUCT_LISTEN_ADDRESS";
    pub const SHUTDOWN_TIMEOUT_SECONDS: &str = "STRUCT_SHUTDOWN_TIMEOUT_SECONDS";
}

pub const DEFAULT_DATA_DIR: &str = "/var/lib/struct";
pub const DEFAULT_PORT: u16 = 8080;
pub const DEFAULT_CLICKHOUSE_DATABASE: &str = "default";
pub const DEFAULT_CLICKHOUSE_HTTP_PORT: u16 = 8123;
pub const DEFAULT_CLICKHOUSE_TCP_PORT: u16 = 9000;
pub const DEFAULT_COLLECTOR_PORT: u16 = 4318;
pub const DEFAULT_COLLECTOR_HEALTH_PORT: u16 = 13133;
pub const DEFAULT_COLLECTOR_MEMORY_LIMIT_MIB: u32 = 512;
const MIN_COLLECTOR_MEMORY_LIMIT_MIB: u32 = 128;
const MAX_COLLECTOR_MEMORY_LIMIT_MIB: u32 = 1024 * 1024;
/// The Struct binary's stop budget, as the binary reads it: its default and its range.
pub const DEFAULT_SHUTDOWN_TIMEOUT_SECONDS: u64 = 7;
/// What the Struct binary puts before its Kafka topics' and consumer groups' names by default.
pub const DEFAULT_KAFKA_TOPIC_PREFIX: &str = "struct-";
const MAX_SHUTDOWN_TIMEOUT_SECONDS: u64 = 3600;
/// What the supervisor adds to that budget before it kills the binary.
const SHUTDOWN_MARGIN: Duration = Duration::from_secs(1);

/// The bundled PostgreSQL's login and database, and the directory of its Unix socket.
pub const BUNDLED_POSTGRES_USER: &str = "struct";
pub const BUNDLED_POSTGRES_DATABASE: &str = "struct";
/// The bundled ClickHouse's one login. Its password is made afresh at every start.
pub const BUNDLED_CLICKHOUSE_USER: &str = "default";

/// Where the Struct binary's PostgreSQL is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Postgres {
    /// The image starts its own, listening on a Unix socket only.
    Bundled,
    /// The operator's, as a connection URL.
    External { url: String },
}

/// An HTTP or HTTPS address of ClickHouse: the scheme, and the host with its port if given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub scheme: &'static str,
    pub authority: String,
}

impl Endpoint {
    pub fn url(&self) -> String {
        format!("{}://{}", self.scheme, self.authority)
    }
}

/// Where the telemetry tables are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClickHouse {
    /// The image starts its own, listening on loopback only.
    Bundled { http_port: u16, tcp_port: u16 },
    /// The operator's, and the login Struct and its collector use there.
    External {
        endpoint: Endpoint,
        user: String,
        password: String,
        /// A PEM file of certificate authorities its certificate is also checked against, over
        /// `https://` only, as given. The binary's `migrate` step reads it, and refuses a file it
        /// cannot use, before the collector starts.
        ca_file: Option<String>,
    },
}

/// The operator's Kafka, which the Struct binary writes telemetry to and the collector reads it
/// from: the settings as given. The binary's `migrate` step, which runs before the collector
/// starts, checks them and refuses what it cannot use, so the collector never runs with them then.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kafka {
    pub brokers: Vec<String>,
    pub topic_prefix: String,
    /// TLS (`SSL`, `SASL_SSL`): `Some`, with the certificate authorities' file when one is given.
    pub tls: Option<Option<String>>,
    /// A login (`SASL_PLAINTEXT`, `SASL_SSL`).
    pub sasl: Option<KafkaSasl>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KafkaSasl {
    pub mechanism: String,
    pub username: String,
    pub password: String,
}

impl Kafka {
    /// `security.protocol`, as Kafka names it.
    pub fn protocol(&self) -> &'static str {
        match (self.tls.is_some(), self.sasl.is_some()) {
            (false, false) => "PLAINTEXT",
            (true, false) => "SSL",
            (false, true) => "SASL_PLAINTEXT",
            (true, true) => "SASL_SSL",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub data_dir: PathBuf,
    pub port: u16,
    /// Ingest's own port, when the binary is given one.
    pub ingest_port: Option<u16>,
    /// Where the supervisor reads the binary's readiness, in turn until one answers: the address
    /// it listens on, or loopback when it listens on every address.
    pub server_probe_addresses: Vec<IpAddr>,
    /// How long the supervisor waits for the binary to stop before it kills it: the binary's own
    /// stop budget and a second.
    pub server_stop_timeout: Duration,
    pub postgres: Postgres,
    pub clickhouse: ClickHouse,
    pub clickhouse_database: String,
    pub collector_port: u16,
    pub collector_health_port: u16,
    pub collector_memory_limit_mib: u32,
    /// Set when `STRUCT_KAFKA_BROKERS` is.
    pub kafka: Option<Kafka>,
}

/// The collector's memory settings, derived from its one absolute limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CollectorMemory {
    /// The memory limiter's hard limit: 75% of the limit.
    pub limit_mib: u32,
    /// The spike allowance: 15% of the limit, so new data is refused above 60%.
    pub spike_limit_mib: u32,
    /// The Go runtime's soft limit (GOMEMLIMIT): 80% of the limit.
    pub go_limit_mib: u32,
}

impl Config {
    /// Reads the settings from this process's environment.
    pub fn from_env() -> Result<Config, Vec<String>> {
        let (vars, mut problems) = struct_variables(std::env::vars_os());
        match Config::from_vars(&vars) {
            Ok(config) if problems.is_empty() => Ok(config),
            Ok(_) => Err(problems),
            Err(more) => {
                problems.extend(more);
                Err(problems)
            }
        }
    }

    /// Reads the settings from the `STRUCT_*` variables given.
    pub fn from_vars(vars: &BTreeMap<String, String>) -> Result<Config, Vec<String>> {
        let mut problems = Vec::new();
        let given = |name: &str| setting(vars, name);

        let data_dir = match given(var::DATA_DIR) {
            None => PathBuf::from(DEFAULT_DATA_DIR),
            Some(path) if path.starts_with('/') => PathBuf::from(path),
            Some(path) => {
                problems.push(format!(
                    "{} must be an absolute path, such as {DEFAULT_DATA_DIR}, not {path:?}.",
                    var::DATA_DIR
                ));
                PathBuf::from(DEFAULT_DATA_DIR)
            }
        };

        let port = port_or(vars, var::PORT, DEFAULT_PORT, &mut problems);
        let ingest_port = given(var::INGEST_PORT)
            .is_some()
            .then(|| port_or(vars, var::INGEST_PORT, DEFAULT_PORT, &mut problems));
        // The binary listens on this address; readiness is read there, or on loopback when it is
        // every address. For `::`, ::1 reaches the listener whether it takes IPv6 only
        // (net.ipv6.bindv6only=1) or IPv4 too, and 127.0.0.1 reaches it too when loopback has no
        // IPv6 address. The binary itself refuses a value that is not an IP address too.
        let ipv4_loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let server_probe_addresses = match given(var::LISTEN_ADDRESS) {
            None => vec![ipv4_loopback],
            Some(text) => match text.parse::<IpAddr>() {
                Ok(IpAddr::V6(address)) if address.is_unspecified() => {
                    vec![IpAddr::V6(Ipv6Addr::LOCALHOST), ipv4_loopback]
                }
                Ok(address) if address.is_unspecified() => vec![ipv4_loopback],
                Ok(address) => vec![address],
                Err(_) => {
                    problems.push(format!(
                        "{} must be an IP address, such as 0.0.0.0 or ::, not {text:?}.",
                        var::LISTEN_ADDRESS
                    ));
                    vec![ipv4_loopback]
                }
            },
        };
        let shutdown_seconds = match given(var::SHUTDOWN_TIMEOUT_SECONDS) {
            None => DEFAULT_SHUTDOWN_TIMEOUT_SECONDS,
            Some(value) => match value.parse::<u64>() {
                Ok(seconds) if (1..=MAX_SHUTDOWN_TIMEOUT_SECONDS).contains(&seconds) => seconds,
                _ => {
                    problems.push(format!(
                        "{} must be a whole number of seconds from 1 to \
                         {MAX_SHUTDOWN_TIMEOUT_SECONDS}, not {value:?}.",
                        var::SHUTDOWN_TIMEOUT_SECONDS
                    ));
                    DEFAULT_SHUTDOWN_TIMEOUT_SECONDS
                }
            },
        };
        let server_stop_timeout = Duration::from_secs(shutdown_seconds) + SHUTDOWN_MARGIN;
        let collector_port = port_or(
            vars,
            var::COLLECTOR_PORT,
            DEFAULT_COLLECTOR_PORT,
            &mut problems,
        );
        let collector_health_port = port_or(
            vars,
            var::COLLECTOR_HEALTH_PORT,
            DEFAULT_COLLECTOR_HEALTH_PORT,
            &mut problems,
        );

        let postgres = match given(var::POSTGRES_URL) {
            None => Postgres::Bundled,
            Some(url) => {
                let rest = url
                    .strip_prefix("postgres://")
                    .or_else(|| url.strip_prefix("postgresql://"));
                if rest.is_some_and(|rest| !rest.is_empty()) {
                    Postgres::External {
                        url: url.to_owned(),
                    }
                } else {
                    problems.push(format!(
                        "{} must be a postgres:// or postgresql:// URL, such as \
                         postgresql://struct:secret@db.example.com:5432/struct.",
                        var::POSTGRES_URL
                    ));
                    Postgres::Bundled
                }
            }
        };

        let clickhouse = clickhouse(vars, &mut problems);

        // The one database the binary's migrations, its roles and the collector use, made by the
        // migrations if it is missing. Named as the binary takes it.
        let clickhouse_database = match given(var::CLICKHOUSE_DATABASE) {
            None => DEFAULT_CLICKHOUSE_DATABASE.to_owned(),
            Some(name) if is_plain_name(name) => name.to_owned(),
            Some(name) => {
                problems.push(format!(
                    "{} must be a name of letters, digits and underscores that does not start \
                     with a digit, such as {DEFAULT_CLICKHOUSE_DATABASE}, not {name:?}.",
                    var::CLICKHOUSE_DATABASE
                ));
                DEFAULT_CLICKHOUSE_DATABASE.to_owned()
            }
        };

        let collector_memory_limit_mib = match given(var::COLLECTOR_MEMORY_LIMIT_MIB) {
            None => DEFAULT_COLLECTOR_MEMORY_LIMIT_MIB,
            Some(value) => match value.parse::<u32>() {
                Ok(mib)
                    if (MIN_COLLECTOR_MEMORY_LIMIT_MIB..=MAX_COLLECTOR_MEMORY_LIMIT_MIB)
                        .contains(&mib) =>
                {
                    mib
                }
                _ => {
                    problems.push(format!(
                        "{} must be a whole number of MiB from {MIN_COLLECTOR_MEMORY_LIMIT_MIB} \
                         to {MAX_COLLECTOR_MEMORY_LIMIT_MIB}, not {value:?}.",
                        var::COLLECTOR_MEMORY_LIMIT_MIB
                    ));
                    DEFAULT_COLLECTOR_MEMORY_LIMIT_MIB
                }
            },
        };

        let kafka = kafka(vars, &mut problems);

        if given(var::COLLECTOR_URL).is_some() {
            problems.push(format!(
                "{} is set, but the image sets it itself: the Struct binary hands telemetry to \
                 the collector inside the container, and an outside collector is not supported. \
                 Unset {}.",
                var::COLLECTOR_URL,
                var::COLLECTOR_URL
            ));
        }

        // Every port in use shares the container's network, so no two may be the same.
        let mut in_use = vec![
            (var::PORT, port),
            (var::COLLECTOR_PORT, collector_port),
            (var::COLLECTOR_HEALTH_PORT, collector_health_port),
        ];
        if let Some(ingest_port) = ingest_port {
            in_use.push((var::INGEST_PORT, ingest_port));
        }
        if let ClickHouse::Bundled {
            http_port,
            tcp_port,
        } = clickhouse
        {
            in_use.push((var::CLICKHOUSE_HTTP_PORT, http_port));
            in_use.push((var::CLICKHOUSE_TCP_PORT, tcp_port));
        }
        for (i, (first, a)) in in_use.iter().enumerate() {
            for (second, b) in &in_use[i + 1..] {
                if a == b {
                    problems.push(format!(
                        "{first} and {second} are both {a}; every port in the container must \
                         differ (a variable left unset has its default)."
                    ));
                }
            }
        }

        if problems.is_empty() {
            Ok(Config {
                data_dir,
                port,
                ingest_port,
                server_probe_addresses,
                server_stop_timeout,
                postgres,
                clickhouse,
                clickhouse_database,
                collector_port,
                collector_health_port,
                collector_memory_limit_mib,
                kafka,
            })
        } else {
            Err(problems)
        }
    }

    pub fn collector_memory(&self) -> CollectorMemory {
        let mib = self.collector_memory_limit_mib;
        CollectorMemory {
            limit_mib: mib * 3 / 4,
            spike_limit_mib: mib * 3 / 20,
            go_limit_mib: mib * 4 / 5,
        }
    }

    /// The URL the Struct binary connects to PostgreSQL with.
    pub fn postgres_url(&self, socket_dir: &str) -> String {
        match &self.postgres {
            Postgres::Bundled => format!(
                "postgresql://{BUNDLED_POSTGRES_USER}@localhost/{BUNDLED_POSTGRES_DATABASE}?host={socket_dir}"
            ),
            Postgres::External { url } => url.clone(),
        }
    }

    /// ClickHouse's HTTP address, for the collector and the Struct binary.
    pub fn clickhouse_endpoint(&self) -> Endpoint {
        match &self.clickhouse {
            ClickHouse::Bundled { http_port, .. } => Endpoint {
                scheme: "http",
                authority: format!("127.0.0.1:{http_port}"),
            },
            ClickHouse::External { endpoint, .. } => endpoint.clone(),
        }
    }

    pub fn collector_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.collector_port)
    }

    /// One line for the log: which stores are bundled, and whether Kafka is set.
    pub fn summary(&self) -> String {
        let postgres = match self.postgres {
            Postgres::Bundled => "bundled".to_owned(),
            Postgres::External { .. } => "external".to_owned(),
        };
        let clickhouse = match &self.clickhouse {
            ClickHouse::Bundled { .. } => "bundled".to_owned(),
            ClickHouse::External {
                endpoint, ca_file, ..
            } => match ca_file {
                None => format!("external at {}", endpoint.url()),
                Some(file) => format!(
                    "external at {}, trusting the certificate authorities in {file}",
                    endpoint.url()
                ),
            },
        };
        let kafka = match &self.kafka {
            None => "not set".to_owned(),
            Some(kafka) => format!(
                "{} over {}, topics {}* (telemetry goes through it)",
                kafka.brokers.join(","),
                kafka.protocol(),
                kafka.topic_prefix
            ),
        };
        format!(
            "PostgreSQL {postgres}; ClickHouse {clickhouse}, database {}; Kafka {kafka}; \
             data directory {}",
            self.clickhouse_database,
            self.data_dir.display()
        )
    }
}

/// The `STRUCT_*` variables of an environment, and a problem for each that is not UTF-8.
pub fn struct_variables(
    vars: impl Iterator<Item = (OsString, OsString)>,
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut found = BTreeMap::new();
    let mut problems = Vec::new();
    for (name, value) in vars {
        let Some(name) = name.to_str().filter(|name| name.starts_with("STRUCT_")) else {
            continue;
        };
        match value.into_string() {
            Ok(value) => {
                found.insert(name.to_owned(), value);
            }
            Err(_) => problems.push(format!("{name} is not valid UTF-8.")),
        }
    }
    (found, problems)
}

/// A variable's value with surrounding space removed, or `None` when it is unset or blank. A
/// blank value counts as unset, as a Compose file's `${NAME}` gives when NAME is unset.
fn setting<'a>(vars: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    vars.get(name)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
}

/// Letters, digits and underscores, not starting with a digit: a ClickHouse database name as the
/// Struct binary takes it.
fn is_plain_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn port_or(
    vars: &BTreeMap<String, String>,
    name: &str,
    default: u16,
    problems: &mut Vec<String>,
) -> u16 {
    match setting(vars, name) {
        None => default,
        Some(value) => match value.parse::<u16>() {
            Ok(port) if port > 0 => port,
            _ => {
                problems.push(format!(
                    "{name} must be a port number from 1 to 65535, not {value:?}."
                ));
                default
            }
        },
    }
}

fn clickhouse(vars: &BTreeMap<String, String>, problems: &mut Vec<String>) -> ClickHouse {
    let url = setting(vars, var::CLICKHOUSE_URL);
    let user = setting(vars, var::CLICKHOUSE_USER);
    // A password is taken as given, spaces and all; only an empty one counts as unset.
    let password = vars
        .get(var::CLICKHOUSE_PASSWORD)
        .filter(|value| !value.is_empty());
    let http_port = setting(vars, var::CLICKHOUSE_HTTP_PORT);
    let tcp_port = setting(vars, var::CLICKHOUSE_TCP_PORT);
    let ca_file = setting(vars, var::CLICKHOUSE_CA_FILE);

    let Some(url) = url else {
        for (name, given) in [
            (var::CLICKHOUSE_USER, user.is_some()),
            (var::CLICKHOUSE_PASSWORD, password.is_some()),
        ] {
            if given {
                problems.push(format!(
                    "{name} is set but {url} is not. The bundled ClickHouse makes its own login \
                     at every start; set {url} to use an external ClickHouse, or unset {name}.",
                    url = var::CLICKHOUSE_URL
                ));
            }
        }
        if ca_file.is_some() {
            problems.push(format!(
                "{name} is set but {url} is not. The bundled ClickHouse is reached over plain \
                 HTTP inside the container, with no certificate to check; set {url} to the \
                 https:// address of an external ClickHouse, or unset {name}.",
                name = var::CLICKHOUSE_CA_FILE,
                url = var::CLICKHOUSE_URL
            ));
        }
        return ClickHouse::Bundled {
            http_port: port_or(
                vars,
                var::CLICKHOUSE_HTTP_PORT,
                DEFAULT_CLICKHOUSE_HTTP_PORT,
                problems,
            ),
            tcp_port: port_or(
                vars,
                var::CLICKHOUSE_TCP_PORT,
                DEFAULT_CLICKHOUSE_TCP_PORT,
                problems,
            ),
        };
    };

    for (name, given) in [
        (var::CLICKHOUSE_HTTP_PORT, http_port.is_some()),
        (var::CLICKHOUSE_TCP_PORT, tcp_port.is_some()),
    ] {
        if given {
            problems.push(format!(
                "{name} sets the bundled ClickHouse's port, but {url} points at an external \
                 ClickHouse, so the bundled one does not run. Unset one of them.",
                url = var::CLICKHOUSE_URL
            ));
        }
    }
    let endpoint = match endpoint(url) {
        Ok(endpoint) => Some(endpoint),
        Err(problem) => {
            problems.push(problem);
            None
        }
    };
    if ca_file.is_some()
        && endpoint
            .as_ref()
            .is_some_and(|endpoint| endpoint.scheme == "http")
    {
        problems.push(format!(
            "{name} is set, but {url} is http://: certificate authorities are used only over \
             TLS. Give the https:// address of ClickHouse's HTTPS port, or unset {name}.",
            name = var::CLICKHOUSE_CA_FILE,
            url = var::CLICKHOUSE_URL
        ));
    }
    if user.is_none() {
        problems.push(format!(
            "{url} is set, so {user} must be set too: the login Struct and its collector use \
             on that ClickHouse.",
            url = var::CLICKHOUSE_URL,
            user = var::CLICKHOUSE_USER
        ));
    } else if user.is_some_and(|user| user.contains(':')) {
        problems.push(format!(
            "{} contains a colon, which HTTP basic authentication cannot carry.",
            var::CLICKHOUSE_USER
        ));
    }
    match (endpoint, user) {
        (Some(endpoint), Some(user)) => ClickHouse::External {
            endpoint,
            user: user.to_owned(),
            password: password.cloned().unwrap_or_default(),
            ca_file: ca_file.map(str::to_owned),
        },
        // Already reported; this value is never used.
        _ => ClickHouse::Bundled {
            http_port: DEFAULT_CLICKHOUSE_HTTP_PORT,
            tcp_port: DEFAULT_CLICKHOUSE_TCP_PORT,
        },
    }
}

/// Reads an external ClickHouse's address: http:// or https://, a host, and an optional port.
fn endpoint(url: &str) -> Result<Endpoint, String> {
    let name = var::CLICKHOUSE_URL;
    let (scheme, rest) = if let Some(rest) = url.strip_prefix("https://") {
        ("https", rest)
    } else if let Some(rest) = url.strip_prefix("http://") {
        ("http", rest)
    } else {
        return Err(format!(
            "{name} must start with http:// or https://: Struct and its collector use \
             ClickHouse's HTTP interface, such as https://clickhouse.example.com:8443."
        ));
    };
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.contains('@') {
        return Err(format!(
            "{name} must not carry a user or password; put them in {} and {}.",
            var::CLICKHOUSE_USER,
            var::CLICKHOUSE_PASSWORD
        ));
    }
    if authority.contains(['/', '?', '#']) {
        return Err(format!(
            "{name} must be only a scheme, a host and a port, with no path or query."
        ));
    }
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        // An IPv6 address: [::1] or [::1]:8443.
        let (host, port) = match bracketed.split_once(']') {
            Some((host, "")) => (host, None),
            Some((host, after)) => match after.strip_prefix(':') {
                Some(port) => (host, Some(port)),
                None => return Err(format!("{name} has something after the IPv6 address's ].")),
            },
            None => {
                return Err(format!(
                    "{name} opens an IPv6 address with [ but never closes it."
                ))
            }
        };
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return Err(format!(
                "{name} has [{host}], which is not an IPv6 address."
            ));
        }
        (host, port)
    } else {
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        };
        if host.contains(':') {
            return Err(format!(
                "{name} has an IPv6 address without [ and ]: write it as \
                 http://[address]:port."
            ));
        }
        (host, port)
    };
    if host.is_empty() || host.contains(char::is_whitespace) {
        return Err(format!("{name} has no host, or a host with spaces in it."));
    }
    if let Some(port) = port {
        if !matches!(port.parse::<u16>(), Ok(port) if port > 0) {
            return Err(format!(
                "{name} has the port {port:?}; a port is a number from 1 to 65535."
            ));
        }
    }
    Ok(Endpoint {
        scheme,
        authority: authority.to_owned(),
    })
}

/// The Kafka settings the collector needs, read as given when `STRUCT_KAFKA_BROKERS` is set. Only
/// the broker list is checked here; the binary checks the rest.
fn kafka(vars: &BTreeMap<String, String>, problems: &mut Vec<String>) -> Option<Kafka> {
    let given = |name: &str| setting(vars, name);
    let brokers = match brokers(given(var::KAFKA_BROKERS)?) {
        Ok(brokers) => brokers,
        Err(problem) => {
            problems.push(problem);
            Vec::new()
        }
    };
    let protocol = given(var::KAFKA_SECURITY_PROTOCOL)
        .unwrap_or("PLAINTEXT")
        .to_ascii_uppercase();
    let tls = matches!(protocol.as_str(), "SSL" | "SASL_SSL");
    let sasl = protocol.starts_with("SASL_").then(|| KafkaSasl {
        mechanism: given(var::KAFKA_SASL_MECHANISM)
            .unwrap_or_default()
            .to_ascii_uppercase(),
        username: given(var::KAFKA_SASL_USERNAME)
            .unwrap_or_default()
            .to_owned(),
        // A password is taken as given, spaces and all, as the binary takes it.
        password: vars
            .get(var::KAFKA_SASL_PASSWORD)
            .cloned()
            .unwrap_or_default(),
    });
    Some(Kafka {
        brokers,
        topic_prefix: given(var::KAFKA_TOPIC_PREFIX)
            .unwrap_or(DEFAULT_KAFKA_TOPIC_PREFIX)
            .to_owned(),
        tls: tls.then(|| given(var::KAFKA_CA_FILE).map(str::to_owned)),
        sasl,
    })
}

fn brokers(list: &str) -> Result<Vec<String>, String> {
    let mut brokers = Vec::new();
    for broker in list.split(',').map(str::trim) {
        let valid = broker.rsplit_once(':').is_some_and(|(host, port)| {
            !host.is_empty()
                && !host.contains(char::is_whitespace)
                && matches!(port.parse::<u16>(), Ok(port) if port > 0)
        });
        if !valid {
            return Err(format!(
                "{} must list brokers as host:port, separated by commas, such as \
                 kafka-1:9092,kafka-2:9092; {broker:?} is not one.",
                var::KAFKA_BROKERS
            ));
        }
        brokers.push(broker.to_owned());
    }
    Ok(brokers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(pairs: &[(&str, &str)]) -> Result<Config, Vec<String>> {
        let vars = pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        Config::from_vars(&vars)
    }

    fn problems(pairs: &[(&str, &str)]) -> Vec<String> {
        read(pairs).expect_err("the settings are refused")
    }

    fn one_problem(pairs: &[(&str, &str)]) -> String {
        let mut problems = problems(pairs);
        assert_eq!(problems.len(), 1, "{problems:#?}");
        problems.remove(0)
    }

    const EXTERNAL_CLICKHOUSE: [(&str, &str); 3] = [
        (
            "STRUCT_CLICKHOUSE_URL",
            "https://clickhouse.example.com:8443",
        ),
        ("STRUCT_CLICKHOUSE_USER", "struct"),
        ("STRUCT_CLICKHOUSE_PASSWORD", "secret"),
    ];

    #[test]
    fn with_nothing_set_everything_is_bundled_and_defaulted() {
        let config = read(&[]).unwrap();
        assert_eq!(
            config,
            Config {
                data_dir: PathBuf::from("/var/lib/struct"),
                port: 8080,
                ingest_port: None,
                server_probe_addresses: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
                server_stop_timeout: Duration::from_secs(8),
                postgres: Postgres::Bundled,
                clickhouse: ClickHouse::Bundled {
                    http_port: 8123,
                    tcp_port: 9000
                },
                clickhouse_database: "default".into(),
                collector_port: 4318,
                collector_health_port: 13133,
                collector_memory_limit_mib: 512,
                kafka: None,
            }
        );
        assert_eq!(
            config.postgres_url("/run/struct/postgres"),
            "postgresql://struct@localhost/struct?host=/run/struct/postgres"
        );
        assert_eq!(config.clickhouse_endpoint().url(), "http://127.0.0.1:8123");
        assert_eq!(config.collector_url(), "http://127.0.0.1:4318");
    }

    #[test]
    fn blank_values_count_as_unset() {
        let config = read(&[
            ("STRUCT_POSTGRES_URL", ""),
            ("STRUCT_CLICKHOUSE_URL", "  "),
            ("STRUCT_CLICKHOUSE_PASSWORD", ""),
            ("STRUCT_PORT", " "),
        ])
        .unwrap();
        assert_eq!(config.postgres, Postgres::Bundled);
        assert!(matches!(config.clickhouse, ClickHouse::Bundled { .. }));
        assert_eq!(config.port, 8080);
    }

    #[test]
    fn external_stores_switch_the_bundled_ones_off() {
        let mut pairs = EXTERNAL_CLICKHOUSE.to_vec();
        pairs.push(("STRUCT_POSTGRES_URL", "postgres://struct:pw@db:5432/struct"));
        pairs.push(("STRUCT_CLICKHOUSE_DATABASE", "default"));
        let config = read(&pairs).unwrap();
        assert_eq!(
            config.postgres,
            Postgres::External {
                url: "postgres://struct:pw@db:5432/struct".into()
            }
        );
        assert_eq!(
            config.clickhouse,
            ClickHouse::External {
                endpoint: Endpoint {
                    scheme: "https",
                    authority: "clickhouse.example.com:8443".into()
                },
                user: "struct".into(),
                password: "secret".into(),
                ca_file: None,
            }
        );
        assert_eq!(
            config.postgres_url("/unused"),
            "postgres://struct:pw@db:5432/struct"
        );
        assert_eq!(
            config.clickhouse_endpoint().url(),
            "https://clickhouse.example.com:8443"
        );
        assert_eq!(config.clickhouse_database, "default");
    }

    #[test]
    fn an_external_clickhouse_may_have_an_empty_password_but_needs_a_user() {
        let config = read(&[
            ("STRUCT_CLICKHOUSE_URL", "http://ch:8123/"),
            ("STRUCT_CLICKHOUSE_USER", "default"),
        ])
        .unwrap();
        assert!(matches!(
            config.clickhouse,
            ClickHouse::External { ref password, ref endpoint, .. }
                if password.is_empty() && endpoint.url() == "http://ch:8123"
        ));
        let problem = one_problem(&[("STRUCT_CLICKHOUSE_URL", "http://ch:8123")]);
        assert!(
            problem.starts_with(
                "STRUCT_CLICKHOUSE_URL is set, so STRUCT_CLICKHOUSE_USER must be set too"
            ),
            "{problem}"
        );
    }

    #[test]
    fn a_login_without_an_external_clickhouse_is_refused() {
        let problems = problems(&[
            ("STRUCT_CLICKHOUSE_USER", "struct"),
            ("STRUCT_CLICKHOUSE_PASSWORD", "secret"),
        ]);
        assert_eq!(problems.len(), 2, "{problems:#?}");
        assert!(problems[0].starts_with(
            "STRUCT_CLICKHOUSE_USER is set but STRUCT_CLICKHOUSE_URL is not. The bundled \
             ClickHouse makes its own login"
        ));
        assert!(problems[1]
            .starts_with("STRUCT_CLICKHOUSE_PASSWORD is set but STRUCT_CLICKHOUSE_URL is not."));
    }

    #[test]
    fn certificate_authorities_are_for_an_external_clickhouse_over_https() {
        let mut pairs = EXTERNAL_CLICKHOUSE.to_vec();
        pairs.push((
            "STRUCT_CLICKHOUSE_CA_FILE",
            " /run/secrets/clickhouse-ca.pem ",
        ));
        let config = read(&pairs).unwrap();
        assert!(matches!(
            config.clickhouse,
            ClickHouse::External { ref ca_file, .. }
                if ca_file.as_deref() == Some("/run/secrets/clickhouse-ca.pem")
        ));
        assert!(
            config.summary().contains(
                "ClickHouse external at https://clickhouse.example.com:8443, trusting the \
                 certificate authorities in /run/secrets/clickhouse-ca.pem, database default"
            ),
            "{}",
            config.summary()
        );
        assert_eq!(
            one_problem(&[("STRUCT_CLICKHOUSE_CA_FILE", "/ca.pem")]),
            "STRUCT_CLICKHOUSE_CA_FILE is set but STRUCT_CLICKHOUSE_URL is not. The bundled \
             ClickHouse is reached over plain HTTP inside the container, with no certificate to \
             check; set STRUCT_CLICKHOUSE_URL to the https:// address of an external ClickHouse, \
             or unset STRUCT_CLICKHOUSE_CA_FILE."
        );
        assert_eq!(
            one_problem(&[
                ("STRUCT_CLICKHOUSE_URL", "http://ch:8123"),
                ("STRUCT_CLICKHOUSE_USER", "struct"),
                ("STRUCT_CLICKHOUSE_CA_FILE", "/ca.pem"),
            ]),
            "STRUCT_CLICKHOUSE_CA_FILE is set, but STRUCT_CLICKHOUSE_URL is http://: certificate \
             authorities are used only over TLS. Give the https:// address of ClickHouse's HTTPS \
             port, or unset STRUCT_CLICKHOUSE_CA_FILE."
        );
        // A blank value counts as unset.
        let mut pairs = EXTERNAL_CLICKHOUSE.to_vec();
        pairs.push(("STRUCT_CLICKHOUSE_CA_FILE", " "));
        assert!(matches!(
            read(&pairs).unwrap().clickhouse,
            ClickHouse::External { ca_file: None, .. }
        ));
    }

    #[test]
    fn the_certificate_authorities_variable_is_the_binary_s() {
        let named = include_str!("../../struct-telemetry/src/authorities.rs");
        assert!(named.contains(&format!(
            "pub const CA_FILE_VARIABLE: &str = \"{}\";",
            var::CLICKHOUSE_CA_FILE
        )));
    }

    #[test]
    fn bundled_ports_with_an_external_clickhouse_are_refused() {
        let mut pairs = EXTERNAL_CLICKHOUSE.to_vec();
        pairs.push(("STRUCT_CLICKHOUSE_HTTP_PORT", "18123"));
        let problem = one_problem(&pairs);
        assert!(
            problem.starts_with("STRUCT_CLICKHOUSE_HTTP_PORT sets the bundled ClickHouse's port"),
            "{problem}"
        );
    }

    #[test]
    fn clickhouse_urls_are_checked() {
        for (url, start) in [
            (
                "clickhouse:8123",
                "STRUCT_CLICKHOUSE_URL must start with http:// or https://",
            ),
            (
                "tcp://clickhouse:9000",
                "STRUCT_CLICKHOUSE_URL must start with http:// or https://",
            ),
            (
                "https://user:pw@ch:8443",
                "STRUCT_CLICKHOUSE_URL must not carry a user or password",
            ),
            (
                "https://ch:8443/telemetry",
                "STRUCT_CLICKHOUSE_URL must be only a scheme, a host and a port",
            ),
            (
                "https://ch:8443?secure=1",
                "STRUCT_CLICKHOUSE_URL must be only a scheme, a host and a port",
            ),
            (
                "https://ch:99999",
                "STRUCT_CLICKHOUSE_URL has the port \"99999\"",
            ),
            ("https://ch:", "STRUCT_CLICKHOUSE_URL has the port \"\""),
            ("https://", "STRUCT_CLICKHOUSE_URL has no host"),
            (
                "https://[::1",
                "STRUCT_CLICKHOUSE_URL opens an IPv6 address",
            ),
            (
                "http://[not-an-ip]:8123",
                "STRUCT_CLICKHOUSE_URL has [not-an-ip], which is not an IPv6 address",
            ),
            (
                "http://[]",
                "STRUCT_CLICKHOUSE_URL has [], which is not an IPv6 address",
            ),
            (
                "http://::1",
                "STRUCT_CLICKHOUSE_URL has an IPv6 address without [ and ]",
            ),
            (
                "http://fd00::5:8123",
                "STRUCT_CLICKHOUSE_URL has an IPv6 address without [ and ]",
            ),
        ] {
            let problem = one_problem(&[
                ("STRUCT_CLICKHOUSE_URL", url),
                ("STRUCT_CLICKHOUSE_USER", "struct"),
            ]);
            assert!(problem.starts_with(start), "{url}: {problem}");
        }
        for (url, authority) in [
            ("https://[::1]:8443", "[::1]:8443"),
            ("http://[fd00::5]", "[fd00::5]"),
            ("http://ch", "ch"),
        ] {
            let config = read(&[
                ("STRUCT_CLICKHOUSE_URL", url),
                ("STRUCT_CLICKHOUSE_USER", "struct"),
            ])
            .unwrap();
            assert_eq!(config.clickhouse_endpoint().authority, authority);
        }
    }

    #[test]
    fn postgres_urls_are_checked() {
        for url in ["db:5432", "mysql://db/struct", "postgres://"] {
            let problem = one_problem(&[("STRUCT_POSTGRES_URL", url)]);
            assert!(
                problem
                    .starts_with("STRUCT_POSTGRES_URL must be a postgres:// or postgresql:// URL"),
                "{url}: {problem}"
            );
        }
        let config =
            read(&[("STRUCT_POSTGRES_URL", "postgresql:///struct?host=/sockets")]).unwrap();
        assert!(matches!(config.postgres, Postgres::External { .. }));
    }

    #[test]
    fn ports_are_numbers_and_all_differ() {
        assert_eq!(
            one_problem(&[("STRUCT_PORT", "http")]),
            "STRUCT_PORT must be a port number from 1 to 65535, not \"http\"."
        );
        assert_eq!(
            one_problem(&[("STRUCT_COLLECTOR_PORT", "0")]),
            "STRUCT_COLLECTOR_PORT must be a port number from 1 to 65535, not \"0\"."
        );
        assert_eq!(
            one_problem(&[("STRUCT_PORT", "4318")]),
            "STRUCT_PORT and STRUCT_COLLECTOR_PORT are both 4318; every port in the container \
             must differ (a variable left unset has its default)."
        );
        assert_eq!(
            one_problem(&[("STRUCT_COLLECTOR_HEALTH_PORT", "9000")]),
            "STRUCT_COLLECTOR_HEALTH_PORT and STRUCT_CLICKHOUSE_TCP_PORT are both 9000; every \
             port in the container must differ (a variable left unset has its default)."
        );
        // With ClickHouse external its ports are free for other use.
        let mut pairs = EXTERNAL_CLICKHOUSE.to_vec();
        pairs.push(("STRUCT_PORT", "8123"));
        assert_eq!(read(&pairs).unwrap().port, 8123);
        // A port of ingest's own is one more port in the container, as the binary takes it.
        assert_eq!(
            read(&[("STRUCT_INGEST_PORT", "4317")]).unwrap().ingest_port,
            Some(4317)
        );
        assert_eq!(
            one_problem(&[("STRUCT_INGEST_PORT", "4318")]),
            "STRUCT_COLLECTOR_PORT and STRUCT_INGEST_PORT are both 4318; every port in the \
             container must differ (a variable left unset has its default)."
        );
        assert_eq!(
            one_problem(&[("STRUCT_INGEST_PORT", "8080")]),
            "STRUCT_PORT and STRUCT_INGEST_PORT are both 8080; every port in the container must \
             differ (a variable left unset has its default)."
        );
    }

    #[test]
    fn the_binarys_address_and_stop_budget_set_where_and_how_long_the_supervisor_waits() {
        let probed = |config: &Config| {
            let addresses = config.server_probe_addresses.iter();
            addresses
                .map(IpAddr::to_string)
                .collect::<Vec<_>>()
                .join(" ")
        };
        let config = read(&[]).unwrap();
        assert_eq!(probed(&config), "127.0.0.1");
        assert_eq!(config.server_stop_timeout, Duration::from_secs(8));
        // An IPv6 listener on every address may take IPv6 only, so ::1 is read first.
        for (address, expected) in [
            ("0.0.0.0", "127.0.0.1"),
            ("::", "::1 127.0.0.1"),
            ("127.0.0.1", "127.0.0.1"),
            ("::1", "::1"),
            ("10.1.2.3", "10.1.2.3"),
            ("fd00::5", "fd00::5"),
        ] {
            let config = read(&[("STRUCT_LISTEN_ADDRESS", address)]).unwrap();
            assert_eq!(probed(&config), expected, "{address}");
        }
        assert_eq!(
            one_problem(&[("STRUCT_LISTEN_ADDRESS", "everywhere")]),
            "STRUCT_LISTEN_ADDRESS must be an IP address, such as 0.0.0.0 or ::, not \
             \"everywhere\"."
        );
        assert_eq!(
            read(&[("STRUCT_SHUTDOWN_TIMEOUT_SECONDS", "25")])
                .unwrap()
                .server_stop_timeout,
            Duration::from_secs(26)
        );
        for value in ["0", "3601", "soon"] {
            assert_eq!(
                one_problem(&[("STRUCT_SHUTDOWN_TIMEOUT_SECONDS", value)]),
                format!(
                    "STRUCT_SHUTDOWN_TIMEOUT_SECONDS must be a whole number of seconds from 1 to \
                     3600, not {value:?}."
                )
            );
        }
    }

    #[test]
    fn the_collector_memory_limit_is_absolute_and_derives_the_rest() {
        let config = read(&[("STRUCT_COLLECTOR_MEMORY_LIMIT_MIB", "1024")]).unwrap();
        assert_eq!(
            config.collector_memory(),
            CollectorMemory {
                limit_mib: 768,
                spike_limit_mib: 153,
                go_limit_mib: 819
            }
        );
        let defaults = read(&[]).unwrap().collector_memory();
        assert_eq!(
            defaults,
            CollectorMemory {
                limit_mib: 384,
                spike_limit_mib: 76,
                go_limit_mib: 409
            }
        );
        for value in ["64", "half", "-1", "2000000"] {
            let problem = one_problem(&[("STRUCT_COLLECTOR_MEMORY_LIMIT_MIB", value)]);
            assert!(
                problem.starts_with(
                    "STRUCT_COLLECTOR_MEMORY_LIMIT_MIB must be a whole number of MiB from 128"
                ),
                "{value}: {problem}"
            );
        }
    }

    #[test]
    fn kafka_brokers_are_accepted_as_a_list() {
        let config = read(&[("STRUCT_KAFKA_BROKERS", "kafka-1:9092, kafka-2:9092")]).unwrap();
        assert_eq!(
            config.kafka,
            Some(Kafka {
                brokers: vec!["kafka-1:9092".into(), "kafka-2:9092".into()],
                topic_prefix: "struct-".into(),
                tls: None,
                sasl: None,
            })
        );
        for list in ["kafka-1", "kafka-1:9092,", "kafka-1:port", ":9092"] {
            let problem = one_problem(&[("STRUCT_KAFKA_BROKERS", list)]);
            assert!(
                problem.starts_with("STRUCT_KAFKA_BROKERS must list brokers as host:port"),
                "{list}: {problem}"
            );
        }
    }

    #[test]
    fn kafka_takes_the_login_and_certificate_authorities_as_given() {
        let config = read(&[
            ("STRUCT_KAFKA_BROKERS", "kafka:9093"),
            ("STRUCT_KAFKA_TOPIC_PREFIX", "obs."),
            ("STRUCT_KAFKA_SECURITY_PROTOCOL", "sasl_ssl"),
            ("STRUCT_KAFKA_SASL_MECHANISM", "scram-sha-256"),
            ("STRUCT_KAFKA_SASL_USERNAME", "struct"),
            ("STRUCT_KAFKA_SASL_PASSWORD", " pw "),
            ("STRUCT_KAFKA_CA_FILE", "/run/secrets/ca.pem"),
        ])
        .unwrap();
        let kafka = config.kafka.unwrap();
        assert_eq!(kafka.protocol(), "SASL_SSL");
        assert_eq!(kafka.topic_prefix, "obs.");
        assert_eq!(kafka.tls, Some(Some("/run/secrets/ca.pem".into())));
        assert_eq!(
            kafka.sasl,
            Some(KafkaSasl {
                mechanism: "SCRAM-SHA-256".into(),
                username: "struct".into(),
                password: " pw ".into(),
            })
        );
        let ssl = read(&[
            ("STRUCT_KAFKA_BROKERS", "kafka:9093"),
            ("STRUCT_KAFKA_SECURITY_PROTOCOL", "SSL"),
        ])
        .unwrap();
        assert_eq!(ssl.kafka.unwrap().tls, Some(None));
        // The binary refuses a login or a file the protocol does not use; nothing reads them here.
        let plain = read(&[
            ("STRUCT_KAFKA_BROKERS", "kafka:9092"),
            ("STRUCT_KAFKA_SASL_USERNAME", "struct"),
            ("STRUCT_KAFKA_CA_FILE", "/ca.pem"),
        ])
        .unwrap();
        assert_eq!(plain.kafka.unwrap().protocol(), "PLAINTEXT");
        assert_eq!(
            read(&[("STRUCT_KAFKA_SASL_USERNAME", "struct")])
                .unwrap()
                .kafka,
            None
        );
    }

    #[test]
    fn the_database_is_named_as_the_binary_takes_it_and_the_data_directory_is_checked() {
        for name in ["default", "telemetry", "_struct2"] {
            assert_eq!(
                read(&[("STRUCT_CLICKHOUSE_DATABASE", name)])
                    .unwrap()
                    .clickhouse_database,
                name
            );
        }
        for name in ["my-db", "2telemetry", "default.x"] {
            assert_eq!(
                one_problem(&[("STRUCT_CLICKHOUSE_DATABASE", name)]),
                format!(
                    "STRUCT_CLICKHOUSE_DATABASE must be a name of letters, digits and underscores \
                     that does not start with a digit, such as default, not {name:?}."
                )
            );
        }
        assert_eq!(
            one_problem(&[("STRUCT_DATA_DIR", "data")]),
            "STRUCT_DATA_DIR must be an absolute path, such as /var/lib/struct, not \"data\"."
        );
        assert_eq!(
            read(&[("STRUCT_DATA_DIR", "/data")]).unwrap().data_dir,
            PathBuf::from("/data")
        );
    }

    #[test]
    fn the_collector_url_is_the_images_own() {
        let problem = one_problem(&[("STRUCT_COLLECTOR_URL", "http://elsewhere:4318")]);
        assert!(problem.starts_with("STRUCT_COLLECTOR_URL is set, but the image sets it itself"));
    }

    #[test]
    fn every_problem_is_reported_at_once() {
        let problems = problems(&[
            ("STRUCT_PORT", "x"),
            ("STRUCT_POSTGRES_URL", "db"),
            ("STRUCT_CLICKHOUSE_PASSWORD", "secret"),
            ("STRUCT_KAFKA_BROKERS", "kafka"),
        ]);
        assert_eq!(problems.len(), 4, "{problems:#?}");
    }

    #[test]
    fn only_struct_variables_are_read_and_bad_text_is_reported() {
        use std::os::unix::ffi::OsStringExt;
        let vars = vec![
            (OsString::from("PATH"), OsString::from("/bin")),
            (OsString::from("STRUCT_PORT"), OsString::from("9090")),
            (
                OsString::from("STRUCT_DATA_DIR"),
                OsString::from_vec(vec![0x2f, 0xff]),
            ),
        ];
        let (found, problems) = struct_variables(vars.into_iter());
        assert_eq!(found.len(), 1);
        assert_eq!(found["STRUCT_PORT"], "9090");
        assert_eq!(problems, vec!["STRUCT_DATA_DIR is not valid UTF-8."]);
    }

    #[test]
    fn the_summary_names_each_store() {
        let mut pairs = EXTERNAL_CLICKHOUSE.to_vec();
        pairs.push(("STRUCT_KAFKA_BROKERS", "kafka:9092"));
        let summary = read(&pairs).unwrap().summary();
        assert_eq!(
            summary,
            "PostgreSQL bundled; ClickHouse external at https://clickhouse.example.com:8443, \
             database default; Kafka kafka:9092 over PLAINTEXT, topics struct-* (telemetry goes \
             through it); data directory /var/lib/struct"
        );
    }
}
