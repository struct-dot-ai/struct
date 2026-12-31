//! Settings, read from the environment when the server starts and checked before anything runs.
//!
//! Every setting is an environment variable, and a blank value counts as unset. [`SETTINGS`] lists
//! them with their defaults; the crate's README shows the same table, and a test keeps the two
//! equal. A value that is not what its variable takes, or settings that contradict each other,
//! stop the start with one line per problem, each naming its variable. Nothing that holds a
//! password is ever printed: [`Config`]'s `Debug` and every message leave them out.

use std::fmt;
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::Url;
use sqlx::postgres::PgConnectOptions;
use struct_api::auth::signing::is_installation;
use struct_api::store::monitoring::Network;
use struct_api::{ApiKeyIssuance, Limits};
use struct_credentials::Credentials;
use struct_notify::outbound::JobHttp;
use struct_store::Schema;
use struct_telemetry::Authorities;

use crate::machine::Machine;

/// One setting: its variable, its default and what it does.
#[derive(Clone, Copy, Debug)]
pub struct Setting {
    pub name: &'static str,
    /// The default as the README shows it.
    pub default: &'static str,
    pub meaning: &'static str,
}

pub const ROLE: &str = "STRUCT_ROLE";
pub const DATA_DIR: &str = "STRUCT_DATA_DIR";
pub const LISTEN_ADDRESS: &str = "STRUCT_LISTEN_ADDRESS";
pub const PORT: &str = "STRUCT_PORT";
pub const INGEST_PORT: &str = "STRUCT_INGEST_PORT";
pub const POSTGRES_URL: &str = "STRUCT_POSTGRES_URL";
pub const POSTGRES_SCHEMA: &str = "STRUCT_POSTGRES_SCHEMA";
pub const POSTGRES_CONNECTIONS: &str = "STRUCT_POSTGRES_CONNECTIONS";
pub const CLICKHOUSE_URL: &str = "STRUCT_CLICKHOUSE_URL";
pub const CLICKHOUSE_USER: &str = "STRUCT_CLICKHOUSE_USER";
pub const CLICKHOUSE_PASSWORD: &str = "STRUCT_CLICKHOUSE_PASSWORD";
/// Named once, in struct-telemetry, which reads the file.
pub const CLICKHOUSE_CA_FILE: &str = struct_telemetry::CA_FILE_VARIABLE;
pub const CLICKHOUSE_DATABASE: &str = "STRUCT_CLICKHOUSE_DATABASE";
pub const CLICKHOUSE_ROOM_WAIT_SECONDS: &str = "STRUCT_CLICKHOUSE_ROOM_WAIT_SECONDS";
pub const CLICKHOUSE_FLUSH_MAX_MS: &str = "STRUCT_CLICKHOUSE_FLUSH_MAX_MS";
pub const CLICKHOUSE_FLUSH_MAX_BYTES: &str = "STRUCT_CLICKHOUSE_FLUSH_MAX_BYTES";
pub const CLICKHOUSE_INSERTS_IN_FLIGHT: &str = "STRUCT_CLICKHOUSE_INSERTS_IN_FLIGHT";
pub const CLICKHOUSE_INSERT_BYTES_IN_FLIGHT: &str = "STRUCT_CLICKHOUSE_INSERT_BYTES_IN_FLIGHT";
pub const COLLECTOR_URL: &str = "STRUCT_COLLECTOR_URL";
pub const KAFKA_BROKERS: &str = "STRUCT_KAFKA_BROKERS";
pub const KAFKA_TOPIC_PREFIX: &str = "STRUCT_KAFKA_TOPIC_PREFIX";
pub const KAFKA_SECURITY_PROTOCOL: &str = "STRUCT_KAFKA_SECURITY_PROTOCOL";
pub const KAFKA_SASL_MECHANISM: &str = "STRUCT_KAFKA_SASL_MECHANISM";
pub const KAFKA_SASL_USERNAME: &str = "STRUCT_KAFKA_SASL_USERNAME";
pub const KAFKA_SASL_PASSWORD: &str = "STRUCT_KAFKA_SASL_PASSWORD";
pub const KAFKA_CA_FILE: &str = "STRUCT_KAFKA_CA_FILE";
pub const WEBHOOK_ALLOWED_NETWORKS: &str = "STRUCT_WEBHOOK_ALLOWED_NETWORKS";
pub const WEBHOOK_CA_FILE: &str = "STRUCT_WEBHOOK_CA_FILE";
pub const SLACK_API_URL: &str = "STRUCT_SLACK_API_URL";
pub const WEB_URL: &str = "STRUCT_WEB_URL";
pub const WEB_DIR: &str = "STRUCT_WEB_DIR";
pub const ADMIN_KEY_FILE: &str = "STRUCT_ADMIN_KEY_FILE";
pub const CREDENTIAL_ENCRYPTION_KEY_FILE: &str = "STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE";
pub const SYNTHETIC_ALLOWED_NETWORKS: &str = "STRUCT_SYNTHETIC_ALLOWED_NETWORKS";
pub const SYNTHETIC_CA_FILE: &str = "STRUCT_SYNTHETIC_CA_FILE";
pub const SCRAPE_ALLOWED_NETWORKS: &str = "STRUCT_SCRAPE_ALLOWED_NETWORKS";
pub const SCRAPE_CA_FILE: &str = "STRUCT_SCRAPE_CA_FILE";
pub const INSTALLATION_ID: &str = "STRUCT_INSTALLATION_ID";
pub const API_KEY_ISSUANCE: &str = "STRUCT_API_KEY_ISSUANCE";
pub const STORE_WAIT_SECONDS: &str = "STRUCT_STORE_WAIT_SECONDS";
pub const MIGRATION_LOCK_WAIT_SECONDS: &str = "STRUCT_MIGRATION_LOCK_WAIT_SECONDS";
pub const SHUTDOWN_TIMEOUT_SECONDS: &str = "STRUCT_SHUTDOWN_TIMEOUT_SECONDS";
pub const INGEST_MAX_IN_FLIGHT: &str = "STRUCT_INGEST_MAX_IN_FLIGHT";
pub const INGEST_QUEUE_BYTES: &str = "STRUCT_INGEST_QUEUE_BYTES";
pub const INGEST_UNPACKED_BYTES: &str = "STRUCT_INGEST_UNPACKED_BYTES";
pub const INGEST_GZIP_BODIES: &str = "STRUCT_INGEST_GZIP_BODIES";
pub const INGEST_NATIVE_BATCHES: &str = "STRUCT_INGEST_NATIVE_BATCHES";
pub const API_MAX_IN_FLIGHT: &str = "STRUCT_API_MAX_IN_FLIGHT";
pub const API_MAX_BODY_BYTES: &str = "STRUCT_API_MAX_BODY_BYTES";
pub const API_REQUEST_TIMEOUT_SECONDS: &str = "STRUCT_API_REQUEST_TIMEOUT_SECONDS";
pub const MCP_ALLOWED_ORIGINS: &str = "STRUCT_MCP_ALLOWED_ORIGINS";
pub const SESSION_COOKIE_SECURE: &str = "STRUCT_SESSION_COOKIE_SECURE";
pub const LOG_FORMAT: &str = "STRUCT_LOG_FORMAT";
pub const LOG_FILTER: &str = "RUST_LOG";

/// Every setting the server reads, in the README's order.
pub const SETTINGS: &[Setting] = &[
    Setting {
        name: ROLE,
        default: "`all`",
        meaning: "The role to run when no argument names one: `all`, `ingest`, `api` or `evaluator`",
    },
    Setting {
        name: DATA_DIR,
        default: "`/var/lib/struct`",
        meaning: "An absolute path. The administrator key is written here at first start",
    },
    Setting {
        name: LISTEN_ADDRESS,
        default: "`0.0.0.0`",
        meaning: "The IP address the server listens on",
    },
    Setting {
        name: PORT,
        default: "`8080`",
        meaning: "The HTTP port: the API, ingest (unless `STRUCT_INGEST_PORT` is set), `/readyz` and `/healthz`. `0` takes a free port, which the log names",
    },
    Setting {
        name: INGEST_PORT,
        default: "Unset: ingest shares `STRUCT_PORT`",
        meaning: "A port of ingest's own, with its own `/readyz` and `/healthz`",
    },
    Setting {
        name: POSTGRES_URL,
        default: "Required",
        meaning: "The PostgreSQL that holds the keys, monitors, SLOs and Observations: a `postgres://` or `postgresql://` URL with its user, password and database. `?host=/path` reaches a Unix socket",
    },
    Setting {
        name: POSTGRES_SCHEMA,
        default: "`struct`",
        meaning: "The schema the tables live in, made if it is missing: lowercase letters, digits and underscores",
    },
    Setting {
        name: POSTGRES_CONNECTIONS,
        default: "`10`",
        meaning: "The most connections the server's own pool opens to PostgreSQL; the evaluator opens its own besides (below). A change of an SLO holds one while it writes on another, so with `1` every SLO change is refused as busy (409)",
    },
    Setting {
        name: CLICKHOUSE_URL,
        default: "`http://127.0.0.1:8123`",
        meaning: "ClickHouse's HTTP interface: `http://` or `https://`, a host and an optional port, and nothing else",
    },
    Setting {
        name: CLICKHOUSE_USER,
        default: "`default`",
        meaning: "The login the server uses on ClickHouse",
    },
    Setting {
        name: CLICKHOUSE_PASSWORD,
        default: "Empty",
        meaning: "That login's password",
    },
    Setting {
        name: CLICKHOUSE_CA_FILE,
        default: "Unset: public certificate authorities only",
        meaning: "With an `https://` `STRUCT_CLICKHOUSE_URL` only: a PEM file of certificate authorities that ClickHouse's certificate is also checked against, for a ClickHouse whose certificate a private authority signed. It is read before anything starts, and a file that is missing, can't be read or holds no usable certificate stops the start. The migrations, the API's reads, the Observation consumer's writes and the evaluator's checks all trust it",
    },
    Setting {
        name: CLICKHOUSE_DATABASE,
        default: "`default`",
        meaning: "The one database every role uses, made if it is missing: letters, digits and underscores. The migrations create the tables there, the Observation consumer writes there, and queries and monitors read it. Give the collector the same one",
    },
    Setting {
        name: CLICKHOUSE_ROOM_WAIT_SECONDS,
        default: "`20`",
        meaning: "How long a read someone waits on is sent again when ClickHouse refuses it at its login's query cap (`max_concurrent_queries_for_user`), 0 to 600; then it is answered busy (`503`). 0 answers busy at once. An upper bound: a call's own time cuts it to leave the read room to run (describe 5 s, the services list 20 s, a query or a monitor's check at most 30 s)",
    },
    Setting {
        name: CLICKHOUSE_FLUSH_MAX_MS,
        default: "`1000`",
        meaning: "How long ClickHouse may hold buffered Observation inserts before it writes them as one part (`async_insert_busy_timeout_max_ms`, with ClickHouse's adaptive timer, which writes sooner when inserts are sparse), 1 to 10000, inside the writer's 30 s insert timeout. Longer waits make fewer, larger parts and less merge work, and delay when rows can be read",
    },
    Setting {
        name: CLICKHOUSE_FLUSH_MAX_BYTES,
        default: "`67108864` (64 MiB)",
        meaning: "How many bytes of waiting Observation inserts make ClickHouse write its buffer at once (`async_insert_max_data_size`), from 16 MiB, the largest individual buffered insert, to 1 GiB. A flush threshold, not a limit on ClickHouse's memory",
    },
    Setting {
        name: CLICKHOUSE_INSERTS_IN_FLIGHT,
        default: "`2048`",
        meaning: "Without Kafka: how many Observation inserts the server sends ClickHouse at once, 1 to 65536. Each stays open until ClickHouse writes it. Keep this under ClickHouse's `max_concurrent_queries`. With Kafka the server holds 64",
    },
    Setting {
        name: CLICKHOUSE_INSERT_BYTES_IN_FLIGHT,
        default: "`1073741824` (1 GiB)",
        meaning: "Without Kafka, the budget for Observation insert bodies and reserved Native conversion and sorting workspace, from 16 MiB to 64 GiB. Queued batches, request bodies and other process allocations use additional memory. With Kafka the server holds 64 MiB",
    },
    Setting {
        name: COLLECTOR_URL,
        default: "`http://127.0.0.1:4318`",
        meaning: "The OpenTelemetry collector's OTLP over HTTP endpoint, where ingest hands telemetry on",
    },
    Setting {
        name: KAFKA_BROKERS,
        default: "Unset: ingest hands telemetry straight to the collector, and Observation batches to its in-process queue",
        meaning: "A Kafka or Redpanda, as `host:port` pairs separated by commas. Ingest then writes OTLP telemetry and all-native Observation batches to its topics and answers once the brokers have them; the collector reads the telemetry into ClickHouse, and the Observation consumer the batches (Kafka, below)",
    },
    Setting {
        name: KAFKA_TOPIC_PREFIX,
        default: "`struct-`",
        meaning: "Put before the name of every topic and consumer group Struct uses there, so installations can share one Kafka: letters, digits, `.`, `_` and `-`",
    },
    Setting {
        name: KAFKA_SECURITY_PROTOCOL,
        default: "`PLAINTEXT`",
        meaning: "How the brokers are reached, as Kafka names it: `PLAINTEXT`, `SSL` (TLS), `SASL_PLAINTEXT` (a login) or `SASL_SSL` (a login over TLS)",
    },
    Setting {
        name: KAFKA_SASL_MECHANISM,
        default: "Unset",
        meaning: "With `SASL_PLAINTEXT` or `SASL_SSL`, and then required: `PLAIN`, `SCRAM-SHA-256` or `SCRAM-SHA-512`",
    },
    Setting {
        name: KAFKA_SASL_USERNAME,
        default: "Unset",
        meaning: "With `SASL_PLAINTEXT` or `SASL_SSL`, and then required: the login's user",
    },
    Setting {
        name: KAFKA_SASL_PASSWORD,
        default: "Unset",
        meaning: "With `SASL_PLAINTEXT` or `SASL_SSL`, and then required: the login's password",
    },
    Setting {
        name: KAFKA_CA_FILE,
        default: "Unset: the system's certificate authorities",
        meaning: "With `SSL` or `SASL_SSL`: PEM certificates the brokers' certificates are checked against, for brokers a private authority signed",
    },
    Setting {
        name: WEBHOOK_ALLOWED_NETWORKS,
        default: "Unset: public addresses only",
        meaning: "Networks a webhook may reach although they are not public, such as `10.0.0.0/8,192.168.1.20`, separated by commas. The API accepts a monitor or notification group whose webhook resolves there, and the evaluator delivers to it",
    },
    Setting {
        name: WEBHOOK_CA_FILE,
        default: "Unset: public certificate authorities only",
        meaning: "PEM certificates that receivers' TLS (webhooks and Slack) is also trusted with, for receivers a private authority signed. The evaluator sends alerts with them, and the API sends a notification group's test with them",
    },
    Setting {
        name: SLACK_API_URL,
        default: "`https://slack.com/api/`",
        meaning: "Slack's Web API, an `https://` address ending in `/`, when the installation's Slack is elsewhere. The evaluator and the notification group test post there",
    },
    Setting {
        name: WEB_URL,
        default: "Unset: messages link nowhere",
        meaning: "The web app's address, an `http://` or `https://` URL, that links in alerts and in a notification group's test message start with",
    },
    Setting {
        name: WEB_DIR,
        default: "Unset: no web app",
        meaning: "A build of the web app, a directory with `index.html`, served on `STRUCT_PORT` at every path outside `/api`, `/mcp` and `/.well-known` when the API runs. It is read once at start; one that can't be read, has no `index.html` or holds more than 4096 files or 256 MiB stops the start. The image sets it to `/usr/share/struct/web`",
    },
    Setting {
        name: SYNTHETIC_ALLOWED_NETWORKS,
        default: "Unset: public addresses only",
        meaning: "Networks synthetic monitors' requests may reach although they are not public, such as `10.0.0.0/8,192.168.1.20`, separated by commas. Theirs alone: webhooks and scrapes have settings of their own. Link-local addresses and cloud metadata services stay refused whatever it lists",
    },
    Setting {
        name: SYNTHETIC_CA_FILE,
        default: "Unset: public certificate authorities only",
        meaning: "PEM certificates that synthetic monitors' requests also trust, for sites a private authority signed: a regular file, or a link to one, of at most 1 MiB. It is read before anything starts, and a file that can't be read, is not a regular file, is larger or holds no usable certificate stops the start",
    },
    Setting {
        name: SCRAPE_ALLOWED_NETWORKS,
        default: "Unset: public addresses only",
        meaning: "Networks metric scrapes may reach although they are not public, such as `10.0.0.0/8,192.168.1.20`, separated by commas. Theirs alone: webhooks and synthetic monitors have settings of their own. Link-local addresses and cloud metadata services stay refused whatever it lists",
    },
    Setting {
        name: SCRAPE_CA_FILE,
        default: "Unset: public certificate authorities only",
        meaning: "PEM certificates that metric scrapes also trust, for endpoints a private authority signed: a regular file, or a link to one, of at most 1 MiB. It is read before anything starts, and a file that can't be read, is not a regular file, is larger or holds no usable certificate stops the start",
    },
    Setting {
        name: ADMIN_KEY_FILE,
        default: "Unset: a key is made at first start",
        meaning: "A file that holds the administrator key to use (`ak-` and 43 base64url characters). It replaces a stored one, which is how to rotate it",
    },
    Setting {
        name: CREDENTIAL_ENCRYPTION_KEY_FILE,
        default: "Unset: no secret can be sealed or opened",
        meaning: "A file that holds the key Struct seals stored secrets with (AES-256-GCM): standard base64 of 32 random bytes, as `openssl rand -base64 32` writes it. It is read before anything starts, and a file that can't be read or holds anything else stops the start. Scrape endpoints' sign-ins and synthetic monitors' headers are sealed with it; webhook secrets, Slack tokens and PagerDuty routing keys are stored as given. Back it up apart from the database: what it sealed can't be opened without it",
    },
    Setting {
        name: INSTALLATION_ID,
        default: "`local`",
        meaning: "Written into every signed key: 1 to 64 letters, digits, `_` or `-`. Changing it invalidates signed API keys",
    },
    Setting {
        name: API_KEY_ISSUANCE,
        default: "`legacy`",
        meaning: "New API and ingest keys: `legacy` keeps the original formats, `signed` creates scoped signed API keys, `paused` stops creation without stopping verification",
    },
    Setting {
        name: STORE_WAIT_SECONDS,
        default: "`60`",
        meaning: "How long a start waits for PostgreSQL and ClickHouse to answer before it gives up",
    },
    Setting {
        name: MIGRATION_LOCK_WAIT_SECONDS,
        default: "`300`",
        meaning: "How long a start waits while another process holds a database's migration lock, then gives up; for ClickHouse's lock the error names the holder and how to clear it",
    },
    Setting {
        name: SHUTDOWN_TIMEOUT_SECONDS,
        default: "`7`",
        meaning: "How long a stop may take, from the signal to the exit. The image gives the server 8 seconds",
    },
    Setting {
        name: INGEST_MAX_IN_FLIGHT,
        default: "32 per core, at most what 1/32 of memory holds at 2 MiB each, at least `64`",
        meaning: "OTLP and Observation requests ingest serves at once; one more gets a retryable 503 before its body is read",
    },
    Setting {
        name: INGEST_QUEUE_BYTES,
        default: "32 MiB per core or 1/64 of memory, whichever is more, at most 1/32 of memory, at least `67108864` (64 MiB)",
        meaning: "Without Kafka: what the in-process queue of Observation batches may hold until the Observation consumer has written them, at least 16 MiB; a full queue answers a retryable 503",
    },
    Setting {
        name: INGEST_UNPACKED_BYTES,
        default: "256 MiB per core, at most 1/16 of memory, at least `268435456` (256 MiB)",
        meaning: "Without Kafka: what the Observation consumer's unpacked copies of queued batches may hold while they are written, at least 16 MiB. Each batch counts the largest of 12 times its queued size, what framing its records takes (up to 32 bytes per 2-byte record) and what its records decode to (640 bytes a record or span contribution, 32 a value, and the text each row repeats), plus 4 KiB, until its typed inserts and OTLP requests are acknowledged; it then keeps only what its dead letters need until they are written. The rest wait in the queue. A batch counting more than the whole bound runs alone and may go past it",
    },
    Setting {
        name: INGEST_GZIP_BODIES,
        default: "4 per core, at most what 1/16 of memory holds at 34 MiB each, at least `8`",
        meaning: "Gzip request bodies ingest decodes at once, and compact (`SOC1`) Observation batches it rebuilds, 1 to 4096; one more gets a retryable 503",
    },
    Setting {
        name: INGEST_NATIVE_BATCHES,
        default: "`on`",
        meaning: "`off` answers every all-native Observation batch with a retryable 503 before it is queued for the Observation consumer",
    },
    Setting {
        name: API_MAX_IN_FLIGHT,
        default: "`512`",
        meaning: "API requests served at once; one more gets 503. The MCP server at `/mcp` serves as many again, its tools' calls taking the API's places",
    },
    Setting {
        name: API_MAX_BODY_BYTES,
        default: "`4194304` (4 MiB)",
        meaning: "The largest API request body; a larger one gets 413",
    },
    Setting {
        name: API_REQUEST_TIMEOUT_SECONDS,
        default: "`60`",
        meaning: "How long one API request may run before it is stopped with 503, and one request to `/mcp`, its key's check included",
    },
    Setting {
        name: MCP_ALLOWED_ORIGINS,
        default: "Unset: none",
        meaning: "Browser origins that may call the MCP server at `/mcp`, such as `https://agent.example.com`, separated by commas. A request whose `Origin` header names another is refused with `403`; agents and command-line clients send none",
    },
    Setting {
        name: SESSION_COOKIE_SECURE,
        default: "`on`",
        meaning: "`off` sends the sign-in cookie without `Secure`, so a browser keeps it over plain HTTP to an address other than `localhost` or `127.0.0.1`. Only for testing: anyone on the network can then read the cookie",
    },
    Setting {
        name: LOG_FORMAT,
        default: "`json`",
        meaning: "`json`, one object per line, or `text` for a person at a terminal",
    },
    Setting {
        name: LOG_FILTER,
        default: "`info,rmcp=warn`",
        meaning: "Which log lines are written, as `tracing`'s filter reads it, such as `info,struct_ingest=debug`. The default leaves out the MCP library's (`rmcp`) own lines below `warn`",
    },
];

/// A value that must never be printed.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Secret {
        Secret(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

/// Where the tables of PostgreSQL live.
#[derive(Clone, Debug)]
pub struct Postgres {
    /// The URL, with its password.
    pub url: Secret,
    /// Where the URL points, without its password, for messages.
    pub target: String,
    pub schema: Schema,
    pub connections: u32,
}

/// Where the telemetry tables of ClickHouse live.
#[derive(Clone, Debug)]
pub struct ClickHouse {
    /// The HTTP endpoint, without a trailing slash.
    pub url: String,
    pub user: String,
    pub password: Secret,
    pub database: String,
    /// How long a read someone waits on is sent again while ClickHouse refuses it at the login's
    /// query cap; zero answers it busy at once.
    pub room_wait: Duration,
    /// When ClickHouse writes the Observation consumer's buffered inserts as a part.
    pub flush: struct_observations::clickhouse::Flush,
    /// Without Kafka: the Observation inserts in flight at once.
    pub inserts_in_flight: usize,
    /// Without Kafka, the byte budget for Observation inserts and Native conversion workspace.
    pub insert_bytes_in_flight: usize,
    /// The PEM file of certificate authorities ClickHouse's certificate is also checked against,
    /// when one is named.
    pub ca_file: Option<PathBuf>,
    /// Its certificates, read with the settings: none without a file. Every ClickHouse client the
    /// server makes trusts them, beside the public certificate authorities.
    pub authorities: Authorities,
}

/// The operator's Kafka: where ingest writes telemetry, and how it is reached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kafka {
    pub brokers: Vec<String>,
    /// Put before the name of every topic and consumer group.
    pub topic_prefix: String,
    /// TLS, for `SSL` and `SASL_SSL`.
    pub tls: Option<KafkaTls>,
    /// A login, for `SASL_PLAINTEXT` and `SASL_SSL`.
    pub sasl: Option<KafkaSasl>,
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
pub struct KafkaTls {
    /// The certificate authorities to check the brokers against; the system's when unset.
    pub ca_file: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KafkaSasl {
    /// `PLAIN`, `SCRAM-SHA-256` or `SCRAM-SHA-512`.
    pub mechanism: &'static str,
    pub username: String,
    pub password: Secret,
}

/// The SASL mechanisms both the Struct binary and the collector speak.
pub const SASL_MECHANISMS: [&str; 3] = ["PLAIN", "SCRAM-SHA-256", "SCRAM-SHA-512"];

/// Ingest's limits and switches.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ingest {
    pub max_in_flight: usize,
    pub queue_bytes: usize,
    pub unpacked_bytes: usize,
    pub gzip_bodies: usize,
    pub native_batches: bool,
    /// The machine the defaults were sized for ([`crate::machine`]).
    pub machine: Machine,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogFormat {
    Json,
    Text,
}

/// Every setting, checked.
#[derive(Clone, Debug)]
pub struct Config {
    pub data_dir: PathBuf,
    pub listen_address: IpAddr,
    pub port: u16,
    pub ingest_port: Option<u16>,
    pub postgres: Postgres,
    pub clickhouse: ClickHouse,
    /// The collector's endpoint, without a trailing slash.
    pub collector_url: String,
    /// The operator's Kafka, when `STRUCT_KAFKA_BROKERS` is set.
    pub kafka: Option<Kafka>,
    pub webhook_networks: Vec<Network>,
    /// How the API's notification group test reaches receivers, as the evaluator does.
    pub notify: Notify,
    /// The key stored secrets are sealed with: unconfigured without
    /// `STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE`.
    pub credentials: Credentials,
    /// How synthetic monitors' requests go out: their own networks and certificate authorities.
    pub synthetic_http: JobHttp,
    /// How metric scrapes go out: their own networks and certificate authorities.
    pub scrape_http: JobHttp,
    pub admin_key_file: Option<PathBuf>,
    /// The web app's build, served beside the API.
    pub web_dir: Option<PathBuf>,
    pub installation_id: String,
    pub api_key_issuance: ApiKeyIssuance,
    pub store_wait: Duration,
    pub migration_lock_wait: Duration,
    pub shutdown_timeout: Duration,
    pub ingest: Ingest,
    pub api: Limits,
    /// The origins that may call `/mcp`, each as [`struct_mcp::origin`] writes it.
    pub mcp_allowed_origins: Vec<String>,
    /// Whether the sign-in cookie is marked `Secure`.
    pub session_cookie_secure: bool,
    pub log_format: LogFormat,
}

/// The settings the senders of a notification group's test take, the evaluator's own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Notify {
    pub webhook_ca_file: Option<PathBuf>,
    pub slack_api_url: Option<String>,
    pub web_url: Option<String>,
}

/// Every problem with the settings, one line each.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigErrors(pub Vec<String>);

impl fmt::Display for ConfigErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.join("\n"))
    }
}

impl std::error::Error for ConfigErrors {}

/// The smallest in-process queue: it must hold the largest record ingest queues, a decoded
/// request.
pub const MIN_QUEUE_BYTES: u64 = 16 * 1024 * 1024;

/// Observation inserts in flight at once without Kafka. Event inserts may combine several
/// requests; ClickHouse's own limit in the image is 4000 queries.
pub const DEFAULT_INSERTS_IN_FLIGHT: u64 = 2_048;

/// Bytes of Observation insert bodies in flight at once without Kafka. Event rows measured 256
/// bytes an event, and an event insert took at most 2.5 s (p99 1.9 s) at 72,000 events a second:
/// 640,000 events a second keep about 640,000 x 256 x 1.9 = 297 MiB in flight, about a third of
/// this.
pub const DEFAULT_INSERT_BYTES_IN_FLIGHT: u64 = 1 << 30;

/// The longest flush wait: well inside the typed writer's insert timeout, which an insert waiting
/// for its flush must not reach.
pub const MAX_FLUSH_MS: u64 = 10_000;

/// The smallest flush threshold: the largest insert body, so no single insert exceeds it and is
/// written synchronously instead of through the buffer.
pub const MIN_FLUSH_BYTES: u64 = struct_observations::typed::MAX_INSERT_BYTES as u64;

/// The largest file of certificate authorities that `STRUCT_SYNTHETIC_CA_FILE` and
/// `STRUCT_SCRAPE_CA_FILE` take: 1 MiB, several times the size of a public bundle.
pub const MAX_JOB_AUTHORITY_FILE_BYTES: u64 = 1024 * 1024;

/// Settings whose value must be UTF-8 text: one that is not stops the start rather than count as
/// unset, so a key or a certificate file that was named is never left out.
const TEXT_ONLY: [&str; 6] = [
    API_KEY_ISSUANCE,
    CREDENTIAL_ENCRYPTION_KEY_FILE,
    SYNTHETIC_ALLOWED_NETWORKS,
    SYNTHETIC_CA_FILE,
    SCRAPE_ALLOWED_NETWORKS,
    SCRAPE_CA_FILE,
];

impl Config {
    /// The settings in this process's environment.
    pub fn from_env() -> Result<Config, ConfigErrors> {
        let not_text: Vec<&str> = TEXT_ONLY
            .into_iter()
            .filter(|name| std::env::var_os(name).is_some_and(|value| value.to_str().is_none()))
            .collect();
        Config::read(
            |name| std::env::var(name).ok(),
            &not_text,
            Machine::detect(),
        )
    }

    /// The settings that `get` gives, by variable name.
    pub fn from_vars(get: impl Fn(&str) -> Option<String>) -> Result<Config, ConfigErrors> {
        Config::read(get, &[], Machine::detect())
    }

    /// The settings that `get` gives, with the defaults sized for `machine`.
    pub fn from_vars_on(
        get: impl Fn(&str) -> Option<String>,
        machine: Machine,
    ) -> Result<Config, ConfigErrors> {
        Config::read(get, &[], machine)
    }

    /// The settings that `get` gives, where the variables `not_text` name are set to values that
    /// are not UTF-8.
    fn read(
        get: impl Fn(&str) -> Option<String>,
        not_text: &[&str],
        machine: Machine,
    ) -> Result<Config, ConfigErrors> {
        let mut read = Reader {
            get: &get,
            not_text,
            problems: Vec::new(),
        };
        let data_dir = read.absolute_path(DATA_DIR, "/var/lib/struct");
        let listen_address = read.parsed(
            LISTEN_ADDRESS,
            IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            "an IP address, such as 0.0.0.0 or ::",
        );
        let port = read.port(PORT, 8080);
        let ingest_port = read.text(INGEST_PORT).map(|_| read.port(INGEST_PORT, 0));
        if let Some(ingest_port) = ingest_port {
            if ingest_port == port && port != 0 {
                read.problem(
                    INGEST_PORT,
                    format!(
                        "is {ingest_port}, the same as {PORT}; leave it unset to share that port"
                    ),
                );
            }
        }
        let postgres = read.postgres();
        let clickhouse_url = read.endpoint(CLICKHOUSE_URL, "http://127.0.0.1:8123");
        let (ca_file, authorities) = read.clickhouse_authorities(&clickhouse_url);
        let clickhouse = ClickHouse {
            url: clickhouse_url,
            user: read
                .text(CLICKHOUSE_USER)
                .unwrap_or_else(|| "default".to_string()),
            password: Secret::new(read.text(CLICKHOUSE_PASSWORD).unwrap_or_default()),
            database: read.database(CLICKHOUSE_DATABASE),
            room_wait: Duration::from_secs(read.whole(CLICKHOUSE_ROOM_WAIT_SECONDS, 20, 0, 600)),
            flush: struct_observations::clickhouse::Flush::Adaptive {
                max_ms: read.whole(
                    CLICKHOUSE_FLUSH_MAX_MS,
                    struct_observations::clickhouse::OPEN_SOURCE_FLUSH_MAX_MS,
                    1,
                    MAX_FLUSH_MS,
                ),
                max_bytes: read.whole(
                    CLICKHOUSE_FLUSH_MAX_BYTES,
                    struct_observations::clickhouse::OPEN_SOURCE_FLUSH_MAX_BYTES,
                    MIN_FLUSH_BYTES,
                    1 << 30,
                ),
            },
            inserts_in_flight: read.whole(
                CLICKHOUSE_INSERTS_IN_FLIGHT,
                DEFAULT_INSERTS_IN_FLIGHT,
                1,
                65_536,
            ) as usize,
            insert_bytes_in_flight: read.whole(
                CLICKHOUSE_INSERT_BYTES_IN_FLIGHT,
                DEFAULT_INSERT_BYTES_IN_FLIGHT,
                struct_observations::typed::MAX_INSERT_BYTES as u64,
                64 << 30,
            ) as usize,
            ca_file,
            authorities,
        };
        let collector_url = read.endpoint(COLLECTOR_URL, "http://127.0.0.1:4318");
        let kafka = read.kafka();
        let webhook_networks = read.networks(WEBHOOK_ALLOWED_NETWORKS);
        let notify = read.notify();
        let credentials = read.credentials();
        let synthetic_http = read.job_http(SYNTHETIC_ALLOWED_NETWORKS, SYNTHETIC_CA_FILE);
        let scrape_http = read.job_http(SCRAPE_ALLOWED_NETWORKS, SCRAPE_CA_FILE);
        let admin_key_file = read.text(ADMIN_KEY_FILE).map(PathBuf::from);
        let web_dir = read.text(WEB_DIR).map(|t| PathBuf::from(t.trim()));
        let installation_id = read
            .text(INSTALLATION_ID)
            .map(|id| id.trim().to_string())
            .unwrap_or_else(|| "local".to_string());
        if !is_installation(&installation_id) {
            read.problem(
                INSTALLATION_ID,
                format!("{installation_id:?} is not 1 to 64 letters, digits, '_' or '-'"),
            );
        }
        let api_key_issuance = read.parsed(
            API_KEY_ISSUANCE,
            ApiKeyIssuance::default(),
            "legacy, signed or paused",
        );
        let store_wait = Duration::from_secs(read.whole(STORE_WAIT_SECONDS, 60, 0, 3600));
        let migration_lock_wait =
            Duration::from_secs(read.whole(MIGRATION_LOCK_WAIT_SECONDS, 300, 0, 86_400));
        let shutdown_timeout =
            Duration::from_secs(read.whole(SHUTDOWN_TIMEOUT_SECONDS, 7, 1, 3600));
        let ingest = Ingest {
            max_in_flight: read.whole(
                INGEST_MAX_IN_FLIGHT,
                machine.ingest_max_in_flight(),
                1,
                1_000_000,
            ) as usize,
            queue_bytes: read.whole(
                INGEST_QUEUE_BYTES,
                machine.ingest_queue_bytes(),
                MIN_QUEUE_BYTES,
                u64::from(u32::MAX),
            ) as usize,
            unpacked_bytes: read.whole(
                INGEST_UNPACKED_BYTES,
                machine.observation_unpacked_bytes(),
                MIN_QUEUE_BYTES,
                1 << 40,
            ) as usize,
            gzip_bodies: read.whole(INGEST_GZIP_BODIES, machine.ingest_gzip_bodies(), 1, 4096)
                as usize,
            native_batches: read.switch(INGEST_NATIVE_BATCHES, true),
            machine,
        };
        let api = Limits {
            max_in_flight: read.whole(API_MAX_IN_FLIGHT, 512, 1, 1_000_000) as usize,
            max_body_bytes: read.whole(API_MAX_BODY_BYTES, 4 * 1024 * 1024, 1024, 1 << 30) as usize,
            request_timeout: Duration::from_secs(read.whole(
                API_REQUEST_TIMEOUT_SECONDS,
                60,
                1,
                3600,
            )),
        };
        let mcp_allowed_origins = read.origins(MCP_ALLOWED_ORIGINS);
        let session_cookie_secure = read.switch(SESSION_COOKIE_SECURE, true);
        let log_format = match read.text(LOG_FORMAT).map(|f| f.trim().to_ascii_lowercase()) {
            None => LogFormat::Json,
            Some(format) if format == "json" => LogFormat::Json,
            Some(format) if format == "text" => LogFormat::Text,
            Some(other) => {
                read.problem(LOG_FORMAT, format!("is {other:?}; use json or text"));
                LogFormat::Json
            }
        };
        if !read.problems.is_empty() {
            return Err(ConfigErrors(read.problems));
        }
        Ok(Config {
            data_dir,
            listen_address,
            port,
            ingest_port,
            postgres: postgres.expect("no problem was found, so the URL was read"),
            clickhouse,
            collector_url,
            kafka,
            webhook_networks,
            notify,
            credentials,
            synthetic_http,
            scrape_http,
            admin_key_file,
            web_dir,
            installation_id,
            api_key_issuance,
            store_wait,
            migration_lock_wait,
            shutdown_timeout,
            ingest,
            api,
            mcp_allowed_origins,
            session_cookie_secure,
            log_format,
        })
    }

    /// Where the API and, unless it has its own, ingest listen.
    pub fn main_address(&self) -> SocketAddr {
        SocketAddr::new(self.listen_address, self.port)
    }

    /// Where ingest listens when it has a port of its own.
    pub fn ingest_address(&self) -> Option<SocketAddr> {
        self.ingest_port
            .map(|port| SocketAddr::new(self.listen_address, port))
    }

    /// The administrator key's file at first start, in the data directory.
    pub fn admin_key_path(&self) -> PathBuf {
        self.data_dir.join("admin-key")
    }
}

/// Where a PostgreSQL URL points, for messages: host and port or socket, database and user, and
/// never the password.
pub fn postgres_target(options: &PgConnectOptions) -> String {
    let place = match options.get_socket() {
        Some(socket) => format!("the socket in {}", socket.display()),
        None => format!("{}:{}", options.get_host(), options.get_port()),
    };
    let database = options.get_database().unwrap_or("(the user's)");
    format!(
        "{place}, database {database}, user {}",
        options.get_username()
    )
}

/// The PEM text of a job's file of certificate authorities, or why it can't be used, in words that
/// name nothing in it. Only a regular file is opened, or a link to one: opening a pipe would wait
/// for a writer. The read stops past the limit, whatever the file holds by then.
fn job_authorities(path: &Path) -> Result<Vec<u8>, &'static str> {
    const UNREADABLE: &str = "names no file that can be read";
    const TOO_LARGE: &str = "names a file larger than 1 MiB";
    let metadata = std::fs::metadata(path).map_err(|_| UNREADABLE)?;
    if !metadata.is_file() {
        return Err("names something other than a regular file");
    }
    if metadata.len() > MAX_JOB_AUTHORITY_FILE_BYTES {
        return Err(TOO_LARGE);
    }
    let file = std::fs::File::open(path).map_err(|_| UNREADABLE)?;
    let mut pem = Vec::new();
    file.take(MAX_JOB_AUTHORITY_FILE_BYTES + 1)
        .read_to_end(&mut pem)
        .map_err(|_| UNREADABLE)?;
    if pem.len() as u64 > MAX_JOB_AUTHORITY_FILE_BYTES {
        return Err(TOO_LARGE);
    }
    Ok(pem)
}

struct Reader<'a> {
    get: &'a dyn Fn(&str) -> Option<String>,
    /// Variables set to values that are not UTF-8.
    not_text: &'a [&'a str],
    problems: Vec<String>,
}

impl Reader<'_> {
    /// The value, unless it is unset or blank. Kept as given: a password may start with a space.
    fn text(&self, name: &str) -> Option<String> {
        (self.get)(name).filter(|value| !value.trim().is_empty())
    }

    fn problem(&mut self, name: &str, message: impl fmt::Display) {
        self.problems.push(format!("{name} {message}"));
    }

    fn parsed<T: std::str::FromStr>(&mut self, name: &str, default: T, takes: &str) -> T {
        match self.text_only(name) {
            None => default,
            Some(text) => match text.trim().parse() {
                Ok(value) => value,
                Err(_) => {
                    self.problem(name, format!("is {text:?}, not {takes}"));
                    default
                }
            },
        }
    }

    fn port(&mut self, name: &str, default: u16) -> u16 {
        self.parsed(name, default, "a port from 0 to 65535")
    }

    /// A whole number from `min` to `max`.
    fn whole(&mut self, name: &str, default: u64, min: u64, max: u64) -> u64 {
        let Some(text) = self.text(name) else {
            return default;
        };
        match text.trim().parse::<u64>() {
            Ok(value) if (min..=max).contains(&value) => value,
            _ => {
                self.problem(
                    name,
                    format!("is {text:?}, not a whole number from {min} to {max}"),
                );
                default
            }
        }
    }

    fn switch(&mut self, name: &str, default: bool) -> bool {
        match self.text(name).map(|v| v.trim().to_ascii_lowercase()) {
            None => default,
            Some(value) if value == "on" => true,
            Some(value) if value == "off" => false,
            Some(other) => {
                self.problem(name, format!("is {other:?}; use on or off"));
                default
            }
        }
    }

    fn absolute_path(&mut self, name: &str, default: &str) -> PathBuf {
        let path = PathBuf::from(self.text(name).unwrap_or_else(|| default.to_string()));
        if !path.is_absolute() {
            self.problem(
                name,
                format!("is {:?}, not an absolute path", path.display()),
            );
        }
        path
    }

    fn postgres(&mut self) -> Option<Postgres> {
        let schema = self
            .text(POSTGRES_SCHEMA)
            .unwrap_or_else(|| "struct".to_string());
        let schema = match Schema::new(schema.trim()) {
            Ok(schema) => Some(schema),
            Err(error) => {
                self.problem(POSTGRES_SCHEMA, format!("is not usable: {error}"));
                None
            }
        };
        let connections = self.whole(POSTGRES_CONNECTIONS, 10, 1, 1000) as u32;
        let Some(url) = self.text(POSTGRES_URL) else {
            self.problem(
                POSTGRES_URL,
                "is not set: name the PostgreSQL that holds Struct's tables, such as \
                 postgresql://struct:password@localhost:5432/struct",
            );
            return None;
        };
        let url = url.trim().to_string();
        if !(url.starts_with("postgres://") || url.starts_with("postgresql://")) {
            // The value may hold a password, so it is not repeated.
            self.problem(POSTGRES_URL, "must start with postgres:// or postgresql://");
            return None;
        }
        let options = match struct_store::connect_options(&url) {
            Ok(options) => options,
            Err(error) => {
                self.problem(POSTGRES_URL, format!("cannot be read: {error}"));
                return None;
            }
        };
        Some(Postgres {
            target: postgres_target(&options),
            url: Secret::new(url),
            schema: schema?,
            connections,
        })
    }

    /// An HTTP endpoint: `http://` or `https://`, a host and an optional port, and nothing else.
    /// The senders' settings, checked as the evaluator checks them.
    fn notify(&mut self) -> Notify {
        let slack_api_url = self.text(SLACK_API_URL).map(|t| t.trim().to_string());
        if let Some(api) = &slack_api_url {
            if !api.starts_with("https://") || !api.ends_with('/') {
                self.problem(SLACK_API_URL, "must be an https:// address ending in /");
            }
        }
        let web_url = self.text(WEB_URL).map(|t| t.trim().to_string());
        if let Some(web_url) = &web_url {
            match Url::parse(web_url) {
                Err(error) => self.problem(WEB_URL, format!("is not a URL: {error}")),
                Ok(url) if !matches!(url.scheme(), "http" | "https") => {
                    self.problem(WEB_URL, "must start with http:// or https://")
                }
                Ok(_) => {}
            }
        }
        Notify {
            webhook_ca_file: self.text(WEBHOOK_CA_FILE).map(PathBuf::from),
            slack_api_url,
            web_url,
        }
    }

    fn endpoint(&mut self, name: &str, default: &str) -> String {
        let text = self
            .text(name)
            .map(|t| t.trim().to_string())
            .unwrap_or_else(|| default.to_string());
        let problem = match Url::parse(&text) {
            Err(error) => Some(format!("is not a URL: {error}")),
            Ok(url) if !matches!(url.scheme(), "http" | "https") => {
                Some("must start with http:// or https://".to_string())
            }
            Ok(url) if url.host_str().is_none_or(str::is_empty) => {
                Some("must name a host".to_string())
            }
            Ok(url) if !url.username().is_empty() || url.password().is_some() => Some(
                "must not hold a user or password; they have settings of their own".to_string(),
            ),
            Ok(url) if url.path() != "/" || url.query().is_some() || url.fragment().is_some() => {
                Some("must be a scheme, a host and an optional port, with no path or query".into())
            }
            Ok(_) => None,
        };
        if let Some(problem) = problem {
            self.problem(name, problem);
        }
        text.trim_end_matches('/').to_string()
    }

    /// The file of certificate authorities for ClickHouse at `url`, read now, so a file that can't
    /// be used stops the start before anything runs: refused, naming the file, when it is missing,
    /// can't be read or holds no usable certificate, and refused with an `http://` address.
    fn clickhouse_authorities(&mut self, url: &str) -> (Option<PathBuf>, Authorities) {
        let Some(file) = self.text(CLICKHOUSE_CA_FILE) else {
            return (None, Authorities::default());
        };
        let path = PathBuf::from(file.trim());
        if !Url::parse(url).is_ok_and(|url| url.scheme() == "https") {
            self.problem(
                CLICKHOUSE_CA_FILE,
                format!(
                    "is set, but {CLICKHOUSE_URL} is not https://: certificate authorities are \
                     used only over TLS"
                ),
            );
            return (Some(path), Authorities::default());
        }
        match Authorities::read(&path) {
            Ok(authorities) => (Some(path), authorities),
            Err(problem) => {
                self.problem(CLICKHOUSE_CA_FILE, format!("{}: {problem}", path.display()));
                (Some(path), Authorities::default())
            }
        }
    }

    /// Letters, digits and underscores, not starting with a digit.
    fn database(&mut self, name: &str) -> String {
        let text = self
            .text(name)
            .map(|t| t.trim().to_string())
            .unwrap_or_else(|| "default".to_string());
        let mut chars = text.chars();
        let plain = matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !plain {
            self.problem(
                name,
                format!("is {text:?}, not a name of letters, digits and underscores"),
            );
        }
        text
    }

    /// A setting of [`TEXT_ONLY`], or none: a value that is not UTF-8 is refused, never repeated.
    fn text_only(&mut self, name: &str) -> Option<String> {
        if self.not_text.contains(&name) {
            self.problem(name, "is not valid UTF-8");
            return None;
        }
        self.text(name)
    }

    /// The key stored secrets are sealed with, read now, so a file that can't be used stops the
    /// start. The message names neither the file nor anything in it.
    fn credentials(&mut self) -> Credentials {
        let Some(file) = self.text_only(CREDENTIAL_ENCRYPTION_KEY_FILE) else {
            return Credentials::default();
        };
        match Credentials::from_key_file(Path::new(file.trim())) {
            Ok(credentials) => credentials,
            Err(problem) => {
                self.problem(CREDENTIAL_ENCRYPTION_KEY_FILE, problem);
                Credentials::default()
            }
        }
    }

    /// How one kind of job's requests go out: its own networks and its own certificate
    /// authorities, read now. Neither the networks' text nor the file is repeated in a message.
    fn job_http(&mut self, networks_name: &str, ca_name: &str) -> JobHttp {
        let mut networks = Vec::new();
        if let Some(text) = self.text_only(networks_name) {
            let entries: Vec<&str> = text.split(',').map(str::trim).collect();
            for (index, entry) in entries.iter().enumerate() {
                match entry.parse::<struct_notify::Network>() {
                    Ok(network) => networks.push(network),
                    Err(_) => self.problem(
                        networks_name,
                        format!(
                            "holds entry {} of {}, which is not an IP address or network. Give \
                             networks such as 10.0.0.0/8 or single addresses, separated by commas",
                            index + 1,
                            entries.len()
                        ),
                    ),
                }
            }
        }
        let authorities = match self.text_only(ca_name) {
            None => None,
            Some(file) => match job_authorities(Path::new(file.trim())) {
                Ok(pem) => Some(pem),
                Err(problem) => {
                    self.problem(ca_name, problem);
                    return JobHttp::default();
                }
            },
        };
        match JobHttp::new(networks, authorities.as_deref()) {
            Ok(http) => http,
            Err(problem) => {
                self.problem(ca_name, format!("names a file that {problem}"));
                JobHttp::default()
            }
        }
    }

    fn networks(&mut self, name: &str) -> Vec<Network> {
        let Some(text) = self.text(name) else {
            return Vec::new();
        };
        let mut networks = Vec::new();
        for network in text.split(',').map(str::trim) {
            match Network::parse(network) {
                Ok(parsed) => networks.push(parsed),
                Err(error) => self.problem(
                    name,
                    format!(
                        "holds {network:?}: {error}. Give networks such as 10.0.0.0/8 or single \
                         addresses, separated by commas"
                    ),
                ),
            }
        }
        networks
    }

    fn origins(&mut self, name: &str) -> Vec<String> {
        let Some(text) = self.text(name) else {
            return Vec::new();
        };
        let mut origins = Vec::new();
        for entry in text
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
        {
            match struct_mcp::origin(entry) {
                Some(origin) => origins.push(origin),
                None => self.problem(
                    name,
                    format!(
                        "holds {entry:?}, which is not an origin. Give origins as browsers send \
                         them, such as https://agent.example.com or http://localhost:3000, \
                         separated by commas"
                    ),
                ),
            }
        }
        origins
    }

    fn brokers(&mut self, name: &str) -> Vec<String> {
        let Some(text) = self.text(name) else {
            return Vec::new();
        };
        let mut brokers = Vec::new();
        for broker in text.split(',').map(str::trim) {
            let valid = broker.rsplit_once(':').is_some_and(|(host, port)| {
                !host.is_empty() && port.parse::<u16>().is_ok_and(|p| p > 0)
            });
            if valid {
                brokers.push(broker.to_string());
            } else {
                self.problem(
                    name,
                    format!("holds {broker:?}; each broker is host:port, separated by commas"),
                );
            }
        }
        brokers
    }

    /// The Kafka settings, when `STRUCT_KAFKA_BROKERS` is set. The others are refused without
    /// it, and the login and the certificate authorities without a protocol that uses them.
    fn kafka(&mut self) -> Option<Kafka> {
        let others = [
            KAFKA_TOPIC_PREFIX,
            KAFKA_SECURITY_PROTOCOL,
            KAFKA_SASL_MECHANISM,
            KAFKA_SASL_USERNAME,
            KAFKA_SASL_PASSWORD,
            KAFKA_CA_FILE,
        ];
        if self.text(KAFKA_BROKERS).is_none() {
            for name in others {
                if self.text(name).is_some() {
                    self.problem(name, format!("is set, but {KAFKA_BROKERS} is not"));
                }
            }
            return None;
        }
        let brokers = self.brokers(KAFKA_BROKERS);
        let topic_prefix = self
            .text(KAFKA_TOPIC_PREFIX)
            .map(|prefix| prefix.trim().to_string())
            .unwrap_or_else(|| "struct-".to_string());
        let plain = topic_prefix.len() <= 200
            && topic_prefix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
        if !plain {
            self.problem(
                KAFKA_TOPIC_PREFIX,
                format!("is {topic_prefix:?}; use at most 200 letters, digits, '.', '_' and '-'"),
            );
        }
        let protocol = self
            .text(KAFKA_SECURITY_PROTOCOL)
            .map(|protocol| protocol.trim().to_ascii_uppercase())
            .unwrap_or_else(|| "PLAINTEXT".to_string());
        let (tls, sasl) = match protocol.as_str() {
            "PLAINTEXT" => (false, false),
            "SSL" => (true, false),
            "SASL_PLAINTEXT" => (false, true),
            "SASL_SSL" => (true, true),
            other => {
                self.problem(
                    KAFKA_SECURITY_PROTOCOL,
                    format!("is {other:?}; use PLAINTEXT, SSL, SASL_PLAINTEXT or SASL_SSL"),
                );
                return None;
            }
        };
        let sasl = if sasl {
            let mechanism = match self.text(KAFKA_SASL_MECHANISM) {
                None => {
                    self.problem(
                        KAFKA_SASL_MECHANISM,
                        format!(
                            "is not set, and {protocol} needs it: PLAIN, SCRAM-SHA-256 or \
                             SCRAM-SHA-512"
                        ),
                    );
                    None
                }
                Some(given) => {
                    let given = given.trim().to_ascii_uppercase();
                    let known = SASL_MECHANISMS.into_iter().find(|known| *known == given);
                    if known.is_none() {
                        self.problem(
                            KAFKA_SASL_MECHANISM,
                            format!("is {given:?}; use PLAIN, SCRAM-SHA-256 or SCRAM-SHA-512"),
                        );
                    }
                    known
                }
            };
            let username = self.text(KAFKA_SASL_USERNAME).map(|u| u.trim().to_string());
            let password = self.text(KAFKA_SASL_PASSWORD);
            for (name, given) in [
                (KAFKA_SASL_USERNAME, username.is_some()),
                (KAFKA_SASL_PASSWORD, password.is_some()),
            ] {
                if !given {
                    self.problem(name, format!("is not set, and {protocol} needs it"));
                }
            }
            match (mechanism, username, password) {
                (Some(mechanism), Some(username), Some(password)) => Some(KafkaSasl {
                    mechanism,
                    username,
                    password: Secret::new(password),
                }),
                _ => None,
            }
        } else {
            for name in [
                KAFKA_SASL_MECHANISM,
                KAFKA_SASL_USERNAME,
                KAFKA_SASL_PASSWORD,
            ] {
                if self.text(name).is_some() {
                    self.problem(
                        name,
                        format!(
                            "is set, but {KAFKA_SECURITY_PROTOCOL} is {protocol}: a login is used \
                             only with SASL_PLAINTEXT or SASL_SSL"
                        ),
                    );
                }
            }
            None
        };
        let ca_file = self
            .text(KAFKA_CA_FILE)
            .map(|file| PathBuf::from(file.trim()));
        if !tls && ca_file.is_some() {
            self.problem(
                KAFKA_CA_FILE,
                format!(
                    "is set, but {KAFKA_SECURITY_PROTOCOL} is {protocol}: certificate authorities \
                     are used only with SSL or SASL_SSL"
                ),
            );
        }
        Some(Kafka {
            brokers,
            topic_prefix,
            tls: tls.then_some(KafkaTls { ca_file }),
            sasl,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    const URL: &str = "postgresql://struct:s3cret-pw@db.internal:6543/struct";

    fn with(vars: &[(&str, &str)]) -> Result<Config, ConfigErrors> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        Config::from_vars_on(|name| vars.get(name).cloned(), SMALL)
    }

    /// The machine the tests size defaults for: the earlier fixed limits.
    const SMALL: Machine = Machine {
        cores: 2,
        memory_bytes: 8 << 30,
    };

    fn problems(vars: &[(&str, &str)]) -> Vec<String> {
        with(vars).unwrap_err().0
    }

    #[test]
    fn the_defaults_need_only_postgresql() {
        let config = with(&[(POSTGRES_URL, URL)]).unwrap();
        assert_eq!(config.data_dir, PathBuf::from("/var/lib/struct"));
        assert_eq!(config.main_address(), "0.0.0.0:8080".parse().unwrap());
        assert_eq!(config.ingest_address(), None);
        assert_eq!(config.postgres.schema.name(), "struct");
        assert_eq!(config.postgres.connections, 10);
        assert_eq!(
            config.postgres.target,
            "db.internal:6543, database struct, user struct"
        );
        assert_eq!(config.clickhouse.url, "http://127.0.0.1:8123");
        assert_eq!(config.clickhouse.user, "default");
        assert_eq!(config.clickhouse.password.expose(), "");
        assert_eq!(config.clickhouse.database, "default");
        assert_eq!(config.clickhouse.room_wait, Duration::from_secs(20));
        assert_eq!(
            config.clickhouse.flush,
            struct_observations::clickhouse::Flush::Adaptive {
                max_ms: 1_000,
                max_bytes: 64 * 1024 * 1024,
            }
        );
        assert_eq!(config.clickhouse.inserts_in_flight, 2_048);
        assert_eq!(config.clickhouse.insert_bytes_in_flight, 1 << 30);
        assert_eq!(config.clickhouse.ca_file, None);
        assert!(config.clickhouse.authorities.is_empty());
        assert_eq!(config.collector_url, "http://127.0.0.1:4318");
        assert_eq!(config.kafka, None);
        assert_eq!(config.admin_key_file, None);
        assert_eq!(
            config.admin_key_path(),
            PathBuf::from("/var/lib/struct/admin-key")
        );
        assert_eq!(config.installation_id, "local");
        assert_eq!(config.api_key_issuance, ApiKeyIssuance::Legacy);
        assert_eq!(config.store_wait, Duration::from_secs(60));
        assert_eq!(config.migration_lock_wait, Duration::from_secs(300));
        assert_eq!(config.shutdown_timeout, Duration::from_secs(7));
        assert_eq!(
            config.ingest,
            Ingest {
                max_in_flight: 64,
                queue_bytes: 128 * 1024 * 1024,
                unpacked_bytes: 512 * 1024 * 1024,
                gzip_bodies: 8,
                native_batches: true,
                machine: SMALL,
            }
        );
        assert_eq!(config.api.max_in_flight, 512);
        assert_eq!(config.api.max_body_bytes, 4 * 1024 * 1024);
        assert_eq!(config.api.request_timeout, Duration::from_secs(60));
        assert_eq!(config.log_format, LogFormat::Json);
    }

    /// The PEM of one certificate authority made for the test.
    fn authority_pem() -> String {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        params.self_signed(&key).unwrap().pem()
    }

    /// A PEM file of one certificate authority made for the test, in a directory of its own.
    fn authority_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("struct-server-config-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, authority_pem()).unwrap();
        path
    }

    #[test]
    fn every_setting_is_read() {
        let ca_file = authority_file("every-setting.pem");
        let config = with(&[
            (DATA_DIR, "/data"),
            (LISTEN_ADDRESS, "127.0.0.1"),
            (PORT, "9000"),
            (INGEST_PORT, "9001"),
            (
                POSTGRES_URL,
                "postgresql://struct@localhost/struct?host=/run/struct/postgres",
            ),
            (POSTGRES_SCHEMA, "obs_1"),
            (POSTGRES_CONNECTIONS, "3"),
            (CLICKHOUSE_URL, "https://clickhouse.example.com:8443/"),
            (CLICKHOUSE_USER, "writer"),
            (CLICKHOUSE_PASSWORD, " spaced pw"),
            (CLICKHOUSE_CA_FILE, ca_file.to_str().unwrap()),
            (CLICKHOUSE_DATABASE, "telemetry"),
            (CLICKHOUSE_ROOM_WAIT_SECONDS, "0"),
            (CLICKHOUSE_FLUSH_MAX_MS, "250"),
            (CLICKHOUSE_FLUSH_MAX_BYTES, "16777216"),
            (CLICKHOUSE_INSERTS_IN_FLIGHT, "512"),
            (CLICKHOUSE_INSERT_BYTES_IN_FLIGHT, "268435456"),
            (COLLECTOR_URL, "http://127.0.0.1:14318"),
            (KAFKA_BROKERS, "kafka-1:9092, kafka-2:9092"),
            (KAFKA_TOPIC_PREFIX, "obs."),
            (KAFKA_SECURITY_PROTOCOL, "sasl_ssl"),
            (KAFKA_SASL_MECHANISM, "scram-sha-512"),
            (KAFKA_SASL_USERNAME, "struct"),
            (KAFKA_SASL_PASSWORD, " kafka pw"),
            (KAFKA_CA_FILE, "/run/secrets/kafka-ca.pem"),
            (WEBHOOK_ALLOWED_NETWORKS, "10.0.0.0/8, 192.168.1.20"),
            (ADMIN_KEY_FILE, "/run/secrets/admin-key"),
            (INSTALLATION_ID, "prod-eu"),
            (API_KEY_ISSUANCE, "signed"),
            (STORE_WAIT_SECONDS, "0"),
            (MIGRATION_LOCK_WAIT_SECONDS, "30"),
            (SHUTDOWN_TIMEOUT_SECONDS, "25"),
            (INGEST_MAX_IN_FLIGHT, "128"),
            (INGEST_QUEUE_BYTES, "33554432"),
            (INGEST_UNPACKED_BYTES, "536870912"),
            (INGEST_GZIP_BODIES, "12"),
            (INGEST_NATIVE_BATCHES, "Off"),
            (API_MAX_IN_FLIGHT, "16"),
            (API_MAX_BODY_BYTES, "2048"),
            (API_REQUEST_TIMEOUT_SECONDS, "5"),
            (LOG_FORMAT, "text"),
        ])
        .unwrap();
        assert_eq!(config.data_dir, PathBuf::from("/data"));
        assert_eq!(config.main_address(), "127.0.0.1:9000".parse().unwrap());
        assert_eq!(
            config.ingest_address(),
            Some("127.0.0.1:9001".parse().unwrap())
        );
        assert_eq!(
            config.postgres.target,
            "the socket in /run/struct/postgres, database struct, user struct"
        );
        assert_eq!(config.postgres.schema.name(), "obs_1");
        assert_eq!(config.postgres.connections, 3);
        assert_eq!(config.clickhouse.url, "https://clickhouse.example.com:8443");
        assert_eq!(config.clickhouse.user, "writer");
        assert_eq!(config.clickhouse.password.expose(), " spaced pw");
        assert_eq!(config.clickhouse.database, "telemetry");
        assert_eq!(config.clickhouse.room_wait, Duration::ZERO);
        assert_eq!(
            config.clickhouse.flush,
            struct_observations::clickhouse::Flush::Adaptive {
                max_ms: 250,
                max_bytes: 16 * 1024 * 1024,
            }
        );
        assert_eq!(config.clickhouse.inserts_in_flight, 512);
        assert_eq!(config.clickhouse.insert_bytes_in_flight, 256 << 20);
        assert_eq!(config.clickhouse.ca_file, Some(ca_file));
        assert_eq!(config.clickhouse.authorities.len(), 1);
        assert_eq!(config.collector_url, "http://127.0.0.1:14318");
        let kafka = config.kafka.as_ref().unwrap();
        assert_eq!(kafka.brokers, vec!["kafka-1:9092", "kafka-2:9092"]);
        assert_eq!(kafka.topic_prefix, "obs.");
        assert_eq!(kafka.protocol(), "SASL_SSL");
        assert_eq!(
            kafka.tls,
            Some(KafkaTls {
                ca_file: Some(PathBuf::from("/run/secrets/kafka-ca.pem"))
            })
        );
        assert_eq!(
            kafka.sasl,
            Some(KafkaSasl {
                mechanism: "SCRAM-SHA-512",
                username: "struct".into(),
                password: Secret::new(" kafka pw"),
            })
        );
        assert_eq!(
            config.webhook_networks,
            vec![
                Network::parse("10.0.0.0/8").unwrap(),
                Network::parse("192.168.1.20").unwrap()
            ]
        );
        assert_eq!(
            config.admin_key_file,
            Some(PathBuf::from("/run/secrets/admin-key"))
        );
        assert_eq!(config.installation_id, "prod-eu");
        assert_eq!(config.api_key_issuance, ApiKeyIssuance::Signed);
        assert_eq!(config.store_wait, Duration::ZERO);
        assert_eq!(config.migration_lock_wait, Duration::from_secs(30));
        assert_eq!(config.shutdown_timeout, Duration::from_secs(25));
        assert_eq!(
            config.ingest,
            Ingest {
                max_in_flight: 128,
                queue_bytes: 32 * 1024 * 1024,
                unpacked_bytes: 512 * 1024 * 1024,
                gzip_bodies: 12,
                native_batches: false,
                machine: SMALL,
            }
        );
        assert_eq!(config.api.max_in_flight, 16);
        assert_eq!(config.api.max_body_bytes, 2048);
        assert_eq!(config.api.request_timeout, Duration::from_secs(5));
        assert_eq!(config.log_format, LogFormat::Text);
    }

    #[test]
    fn a_blank_value_counts_as_unset() {
        let config = with(&[(POSTGRES_URL, URL), (PORT, "  "), (CLICKHOUSE_URL, "")]).unwrap();
        assert_eq!(config.port, 8080);
        assert_eq!(config.clickhouse.url, "http://127.0.0.1:8123");
    }

    #[test]
    fn every_problem_is_reported_at_once_and_names_its_variable() {
        let found = problems(&[
            (DATA_DIR, "relative/dir"),
            (LISTEN_ADDRESS, "everywhere"),
            (PORT, "80800"),
            (POSTGRES_SCHEMA, "Struct"),
            (CLICKHOUSE_URL, "tcp://clickhouse:9000"),
            (CLICKHOUSE_DATABASE, "my-db"),
            (CLICKHOUSE_FLUSH_MAX_MS, "10001"),
            (CLICKHOUSE_FLUSH_MAX_BYTES, "16777215"),
            (CLICKHOUSE_INSERTS_IN_FLIGHT, "0"),
            (CLICKHOUSE_INSERT_BYTES_IN_FLIGHT, "1048576"),
            (COLLECTOR_URL, "http://127.0.0.1:4318/v1/traces"),
            (KAFKA_BROKERS, "kafka:9092,,kafka"),
            (WEBHOOK_ALLOWED_NETWORKS, "10.0.0.0/8,10.0.0.0/33"),
            (INSTALLATION_ID, "a.b"),
            (API_KEY_ISSUANCE, "invalid"),
            (SHUTDOWN_TIMEOUT_SECONDS, "0"),
            (INGEST_QUEUE_BYTES, "1024"),
            (INGEST_NATIVE_BATCHES, "yes"),
            (LOG_FORMAT, "xml"),
        ]);
        let expected = [
            DATA_DIR,
            LISTEN_ADDRESS,
            PORT,
            POSTGRES_SCHEMA,
            POSTGRES_URL,
            CLICKHOUSE_URL,
            CLICKHOUSE_DATABASE,
            CLICKHOUSE_FLUSH_MAX_MS,
            CLICKHOUSE_FLUSH_MAX_BYTES,
            CLICKHOUSE_INSERTS_IN_FLIGHT,
            CLICKHOUSE_INSERT_BYTES_IN_FLIGHT,
            COLLECTOR_URL,
            KAFKA_BROKERS,
            KAFKA_BROKERS,
            WEBHOOK_ALLOWED_NETWORKS,
            INSTALLATION_ID,
            API_KEY_ISSUANCE,
            SHUTDOWN_TIMEOUT_SECONDS,
            INGEST_QUEUE_BYTES,
            INGEST_NATIVE_BATCHES,
            LOG_FORMAT,
        ];
        assert_eq!(found.len(), expected.len(), "{found:#?}");
        for (problem, name) in found.iter().zip(expected) {
            assert!(problem.starts_with(&format!("{name} ")), "{problem}");
        }
        assert!(found[2].contains("a port from 0 to 65535"), "{}", found[2]);
        assert!(found[4].contains("is not set"), "{}", found[4]);
    }

    #[test]
    fn the_postgresql_url_is_never_repeated_in_a_problem() {
        for url in [
            "mysql://struct:s3cret-pw@db:3306/struct",
            "postgresql://struct:s3cret-pw@db:not-a-port/struct",
        ] {
            let found = problems(&[(POSTGRES_URL, url)]);
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(found[0].starts_with(POSTGRES_URL));
            assert!(!found[0].contains("s3cret-pw"), "{}", found[0]);
        }
    }

    #[test]
    fn passwords_are_never_printed() {
        let config = with(&[
            (POSTGRES_URL, URL),
            (CLICKHOUSE_PASSWORD, "ch-s3cret"),
            (KAFKA_BROKERS, "kafka:9092"),
            (KAFKA_SECURITY_PROTOCOL, "SASL_PLAINTEXT"),
            (KAFKA_SASL_MECHANISM, "PLAIN"),
            (KAFKA_SASL_USERNAME, "struct"),
            (KAFKA_SASL_PASSWORD, "kafka-s3cret"),
        ])
        .unwrap();
        let shown = format!("{config:?}");
        assert!(!shown.contains("s3cret-pw"), "{shown}");
        assert!(!shown.contains("ch-s3cret"), "{shown}");
        assert!(!shown.contains("kafka-s3cret"), "{shown}");
        assert!(shown.contains("db.internal:6543"));
    }

    #[test]
    fn kafka_defaults_to_plaintext_with_the_struct_prefix() {
        let config = with(&[(POSTGRES_URL, URL), (KAFKA_BROKERS, "kafka:9092")]).unwrap();
        let kafka = config.kafka.unwrap();
        assert_eq!(kafka.brokers, vec!["kafka:9092"]);
        assert_eq!(kafka.topic_prefix, "struct-");
        assert_eq!(kafka.protocol(), "PLAINTEXT");
        assert_eq!((kafka.tls, kafka.sasl), (None, None));
        let config = with(&[
            (POSTGRES_URL, URL),
            (KAFKA_BROKERS, "kafka:9093"),
            (KAFKA_SECURITY_PROTOCOL, "SSL"),
        ])
        .unwrap();
        let kafka = config.kafka.unwrap();
        assert_eq!(kafka.protocol(), "SSL");
        assert_eq!(kafka.tls, Some(KafkaTls { ca_file: None }));
    }

    #[test]
    fn kafka_settings_are_refused_where_they_do_not_apply() {
        let found = problems(&[(POSTGRES_URL, URL), (KAFKA_TOPIC_PREFIX, "x-")]);
        assert_eq!(
            found,
            vec!["STRUCT_KAFKA_TOPIC_PREFIX is set, but STRUCT_KAFKA_BROKERS is not"]
        );
        let found = problems(&[
            (POSTGRES_URL, URL),
            (KAFKA_BROKERS, "kafka:9092"),
            (KAFKA_SASL_USERNAME, "struct"),
            (KAFKA_CA_FILE, "/ca.pem"),
        ]);
        assert_eq!(found.len(), 2, "{found:#?}");
        assert!(found[0].starts_with(
            "STRUCT_KAFKA_SASL_USERNAME is set, but STRUCT_KAFKA_SECURITY_PROTOCOL is PLAINTEXT"
        ));
        assert!(found[1].starts_with(
            "STRUCT_KAFKA_CA_FILE is set, but STRUCT_KAFKA_SECURITY_PROTOCOL is PLAINTEXT"
        ));
        let found = problems(&[
            (POSTGRES_URL, URL),
            (KAFKA_BROKERS, "kafka:9092"),
            (KAFKA_SECURITY_PROTOCOL, "SASL_SSL"),
            (KAFKA_SASL_MECHANISM, "GSSAPI"),
        ]);
        assert_eq!(
            found,
            vec![
                "STRUCT_KAFKA_SASL_MECHANISM is \"GSSAPI\"; use PLAIN, SCRAM-SHA-256 or SCRAM-SHA-512",
                "STRUCT_KAFKA_SASL_USERNAME is not set, and SASL_SSL needs it",
                "STRUCT_KAFKA_SASL_PASSWORD is not set, and SASL_SSL needs it",
            ]
        );
        for (name, value) in [
            (KAFKA_SECURITY_PROTOCOL, "TLS"),
            (KAFKA_TOPIC_PREFIX, "struct/"),
        ] {
            let found = problems(&[
                (POSTGRES_URL, URL),
                (KAFKA_BROKERS, "kafka:9092"),
                (name, value),
            ]);
            assert_eq!(found.len(), 1, "{found:#?}");
            assert!(
                found[0].starts_with(&format!("{name} is {value:?}; use")),
                "{found:?}"
            );
        }
    }

    #[test]
    fn a_clickhouse_authority_file_that_cant_be_used_stops_the_start_naming_it() {
        let https = (CLICKHOUSE_URL, "https://clickhouse.example.com");
        let refused =
            |file: &str| problems(&[(POSTGRES_URL, URL), https, (CLICKHOUSE_CA_FILE, file)]);
        let found = refused("/nonexistent/clickhouse-ca.pem");
        assert_eq!(found.len(), 1, "{found:#?}");
        assert!(
            found[0].starts_with(
                "STRUCT_CLICKHOUSE_CA_FILE /nonexistent/clickhouse-ca.pem: No such file or directory"
            ),
            "{found:?}"
        );
        let dir = authority_file("unused.pem");
        let dir = dir.parent().unwrap();
        for (name, contents) in [
            ("empty.pem", ""),
            ("text.pem", "this is not a certificate\n"),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, contents).unwrap();
            assert_eq!(
                refused(path.to_str().unwrap()),
                vec![format!(
                    "STRUCT_CLICKHOUSE_CA_FILE {}: holds no PEM certificate (no -----BEGIN \
                     CERTIFICATE----- line)",
                    path.display()
                )]
            );
        }
        // A directory is not a file of certificates.
        let found = refused(dir.to_str().unwrap());
        assert!(
            found.len() == 1
                && found[0].starts_with(&format!("STRUCT_CLICKHOUSE_CA_FILE {}: ", dir.display())),
            "{found:?}"
        );
        // Over http:// there is no certificate to check, so a file is a mistake, wherever it is.
        let found = problems(&[
            (POSTGRES_URL, URL),
            (CLICKHOUSE_CA_FILE, "/nonexistent/clickhouse-ca.pem"),
        ]);
        assert_eq!(
            found,
            vec![
                "STRUCT_CLICKHOUSE_CA_FILE is set, but STRUCT_CLICKHOUSE_URL is not https://: \
                  certificate authorities are used only over TLS"
            ]
        );
        // A blank value counts as unset.
        let config = with(&[(POSTGRES_URL, URL), (CLICKHOUSE_CA_FILE, "  ")]).unwrap();
        assert_eq!(config.clickhouse.ca_file, None);
    }

    #[test]
    fn endpoints_take_no_credentials_path_or_query() {
        for bad in [
            "http://user:pw@clickhouse:8123",
            "http://clickhouse:8123/db",
            "http://clickhouse:8123?database=x",
            "clickhouse:8123",
        ] {
            let found = problems(&[(POSTGRES_URL, URL), (CLICKHOUSE_URL, bad)]);
            assert_eq!(found.len(), 1, "{bad}: {found:?}");
            assert!(!found[0].contains("pw@"), "{}", found[0]);
        }
    }

    #[test]
    fn ingest_cannot_take_the_main_port() {
        let found = problems(&[(POSTGRES_URL, URL), (INGEST_PORT, "8080")]);
        assert_eq!(
            found,
            vec!["STRUCT_INGEST_PORT is 8080, the same as STRUCT_PORT; leave it unset to share that port"]
        );
        let config = with(&[(POSTGRES_URL, URL), (PORT, "0"), (INGEST_PORT, "0")]).unwrap();
        assert_eq!(config.ingest_port, Some(0));
    }

    /// A directory of one test's own, made fresh for it and removed when the test ends, even when
    /// it fails: never one that was there before.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let pid = std::process::id();
            (0u32..)
                .find_map(|attempt| {
                    let dir = std::env::temp_dir()
                        .join(format!("struct-server-config-{name}-{pid}-{attempt}"));
                    match std::fs::create_dir(&dir) {
                        Ok(()) => Some(Scratch(dir)),
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
                        Err(error) => panic!("no scratch directory: {error}"),
                    }
                })
                .unwrap()
        }

        /// A file in it holding `contents`.
        fn file(&self, name: &str, contents: impl AsRef<[u8]>) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, contents).unwrap();
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Standard base64 of bytes 0 to 31.
    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

    #[test]
    fn the_credential_key_and_each_jobs_outbound_settings_are_read_apart() {
        let scratch = Scratch::new("job-settings");
        let key = scratch.file("credential-key", format!("{KEY}\n"));
        let ca_file = scratch.file("synthetic-ca.pem", authority_pem());
        let config = with(&[
            (POSTGRES_URL, URL),
            (CREDENTIAL_ENCRYPTION_KEY_FILE, key.to_str().unwrap()),
            (SYNTHETIC_ALLOWED_NETWORKS, "10.0.0.0/8"),
            (SYNTHETIC_CA_FILE, ca_file.to_str().unwrap()),
            (SCRAPE_ALLOWED_NETWORKS, "192.168.0.0/16, 172.16.0.7"),
        ])
        .unwrap();
        assert!(config.credentials.is_configured());
        let sealed = config
            .credentials
            .seal("synthetic.headers", "mon-1", "{}")
            .unwrap();
        assert_eq!(
            config
                .credentials
                .open("synthetic.headers", "mon-1", &sealed)
                .unwrap()
                .expose(),
            "{}"
        );
        let network = |text: &str| text.parse::<struct_notify::Network>().unwrap();
        assert_eq!(
            config.synthetic_http.allowed_networks(),
            [network("10.0.0.0/8")]
        );
        assert_eq!(config.synthetic_http.extra_authorities(), 1);
        assert_eq!(
            config.scrape_http.allowed_networks(),
            [network("192.168.0.0/16"), network("172.16.0.7")]
        );
        assert_eq!(config.scrape_http.extra_authorities(), 0);
        // Nothing of the jobs' reaches the webhooks, and nothing of the webhooks' reaches the jobs.
        assert!(config.webhook_networks.is_empty());
        assert_eq!(config.notify.webhook_ca_file, None);
        let config = with(&[
            (POSTGRES_URL, URL),
            (WEBHOOK_ALLOWED_NETWORKS, "10.0.0.0/8"),
            (WEBHOOK_CA_FILE, ca_file.to_str().unwrap()),
        ])
        .unwrap();
        for http in [&config.synthetic_http, &config.scrape_http] {
            assert!(http.allowed_networks().is_empty());
            assert_eq!(http.extra_authorities(), 0);
        }
        // Unset: nothing to seal with, public addresses and public authorities only.
        let config = with(&[(POSTGRES_URL, URL), (SYNTHETIC_CA_FILE, "  ")]).unwrap();
        assert!(!config.credentials.is_configured());
        assert!(config.synthetic_http.allowed_networks().is_empty());
        assert_eq!(config.synthetic_http.extra_authorities(), 0);
    }

    #[test]
    fn a_credential_key_file_that_cant_be_used_stops_the_start_without_repeating_it() {
        let scratch = Scratch::new("key-files");
        let dir = scratch.0.as_path();
        let cases: Vec<(PathBuf, &str)> = vec![
            (
                dir.join("no-such-key-file"),
                "STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE names no file that can be read",
            ),
            (
                dir.to_path_buf(),
                "STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE names no file that can be read",
            ),
            (
                scratch.file("short-key", b"c2hvcnQtYnV0LXNlY3JldC12YWx1ZQ==\n"),
                "STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE names a file that does not hold a key: \
                 standard base64 of 32 random bytes",
            ),
            (
                scratch.file("words-key", b"hunter2-but-longer-and-not-a-key\n"),
                "STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE names a file that does not hold a key: \
                 standard base64 of 32 random bytes",
            ),
        ];
        for (path, expected) in cases {
            let found = problems(&[
                (POSTGRES_URL, URL),
                (CREDENTIAL_ENCRYPTION_KEY_FILE, path.to_str().unwrap()),
            ]);
            assert_eq!(found, vec![expected.to_string()], "{}", path.display());
            let shown = found.join("\n");
            assert!(!shown.contains(&*path.to_string_lossy()), "{shown}");
            assert!(
                !shown.contains("hunter2") && !shown.contains("c2hvcnQ"),
                "{shown}"
            );
        }
    }

    #[test]
    fn job_settings_that_cant_be_used_stop_the_start_without_repeating_them() {
        let found = problems(&[
            (POSTGRES_URL, URL),
            (SYNTHETIC_ALLOWED_NETWORKS, "10.0.0.0/8,token-abc123"),
            (SCRAPE_ALLOWED_NETWORKS, "10.0.0.0/33"),
        ]);
        assert_eq!(
            found,
            vec![
                "STRUCT_SYNTHETIC_ALLOWED_NETWORKS holds entry 2 of 2, which is not an IP address \
                 or network. Give networks such as 10.0.0.0/8 or single addresses, separated by \
                 commas",
                "STRUCT_SCRAPE_ALLOWED_NETWORKS holds entry 1 of 1, which is not an IP address or \
                 network. Give networks such as 10.0.0.0/8 or single addresses, separated by commas",
            ]
        );
        let missing = "/nonexistent/scrape-ca-token-abc123.pem";
        let scratch = Scratch::new("job-files");
        let empty = scratch.file("empty-ca.pem", b"");
        let words = scratch.file("words-ca.pem", b"token-abc123\n");
        let found = problems(&[
            (POSTGRES_URL, URL),
            (SYNTHETIC_CA_FILE, empty.to_str().unwrap()),
            (SCRAPE_CA_FILE, missing),
        ]);
        assert_eq!(
            found,
            vec![
                "STRUCT_SYNTHETIC_CA_FILE names a file that holds no PEM certificate",
                "STRUCT_SCRAPE_CA_FILE names no file that can be read",
            ]
        );
        let found = problems(&[
            (POSTGRES_URL, URL),
            (SCRAPE_CA_FILE, words.to_str().unwrap()),
        ]);
        assert_eq!(
            found,
            vec!["STRUCT_SCRAPE_CA_FILE names a file that holds no PEM certificate"]
        );
    }

    #[test]
    fn a_job_or_key_setting_that_is_not_utf8_stops_the_start() {
        let found = Config::read(
            |name| (name == POSTGRES_URL).then(|| URL.to_string()),
            &[CREDENTIAL_ENCRYPTION_KEY_FILE, SCRAPE_CA_FILE],
            SMALL,
        )
        .unwrap_err()
        .0;
        assert_eq!(
            found,
            vec![
                "STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE is not valid UTF-8",
                "STRUCT_SCRAPE_CA_FILE is not valid UTF-8",
            ]
        );
    }

    #[test]
    fn the_credential_key_is_never_printed() {
        let scratch = Scratch::new("printed-key");
        let key = scratch.file("printed-key", KEY);
        let config = with(&[
            (POSTGRES_URL, URL),
            (CREDENTIAL_ENCRYPTION_KEY_FILE, key.to_str().unwrap()),
        ])
        .unwrap();
        let shown = format!("{config:?}");
        assert!(
            !shown.contains(KEY) && !shown.contains("AAECAwQF"),
            "{shown}"
        );
        assert!(
            shown.contains("Credentials { configured: true }"),
            "{shown}"
        );
    }

    #[test]
    fn a_jobs_authority_file_must_be_a_regular_file_of_at_most_1_mib() {
        let refused = |file: &Path| {
            problems(&[
                (POSTGRES_URL, URL),
                (SCRAPE_CA_FILE, file.to_str().unwrap()),
            ])
        };
        let limit = MAX_JOB_AUTHORITY_FILE_BYTES as usize;
        let scratch = Scratch::new("authority-sizes");
        let over = scratch.file("over-limit-ca.pem", vec![b'a'; limit + 1]);
        assert_eq!(
            refused(&over),
            vec!["STRUCT_SCRAPE_CA_FILE names a file larger than 1 MiB"]
        );
        // A file of the limit's own size is read, and judged by what it holds.
        let at_limit = scratch.file("at-limit-ca.pem", vec![b'a'; limit]);
        assert_eq!(
            refused(&at_limit),
            vec!["STRUCT_SCRAPE_CA_FILE names a file that holds no PEM certificate"]
        );
        let dir = over.parent().unwrap();
        assert_eq!(
            refused(dir),
            vec!["STRUCT_SCRAPE_CA_FILE names something other than a regular file"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_pipe_as_a_jobs_authority_file_is_refused_without_waiting_for_a_writer() {
        let scratch = Scratch::new("authority-pipe");
        let ca_file = scratch.file("linked-ca.pem", authority_pem());
        let pipe = scratch.0.join("authorities-pipe");
        let pipe_link = scratch.0.join("authorities-pipe-link.pem");
        let ca_link = scratch.0.join("linked-ca-link.pem");
        let made = std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap();
        assert!(made.success());
        std::os::unix::fs::symlink(&pipe, &pipe_link).unwrap();
        std::os::unix::fs::symlink(&ca_file, &ca_link).unwrap();
        // Read on a thread of its own, so a read that waits on the pipe fails the test.
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let found = |name: &str, file: &Path| {
                problems(&[(POSTGRES_URL, URL), (name, file.to_str().unwrap())])
            };
            let linked = with(&[
                (POSTGRES_URL, URL),
                (SYNTHETIC_CA_FILE, ca_link.to_str().unwrap()),
            ])
            .map(|config| config.synthetic_http.extra_authorities());
            sender
                .send((
                    found(SYNTHETIC_CA_FILE, &pipe),
                    found(SCRAPE_CA_FILE, &pipe_link),
                    linked.ok(),
                ))
                .unwrap();
        });
        let (pipe_found, pipe_link_found, linked) = receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("reading the settings waited on the pipe");
        assert_eq!(
            pipe_found,
            vec!["STRUCT_SYNTHETIC_CA_FILE names something other than a regular file"]
        );
        assert_eq!(
            pipe_link_found,
            vec!["STRUCT_SCRAPE_CA_FILE names something other than a regular file"]
        );
        // A link to a regular file is read through.
        assert_eq!(linked, Some(1));
    }

    #[test]
    fn ingest_limits_default_to_the_machine_and_each_setting_overrides_its_own() {
        let big = Machine {
            cores: 8,
            memory_bytes: 32 << 30,
        };
        let on_big = |vars: &[(&str, &str)]| {
            let vars: HashMap<String, String> = vars
                .iter()
                .map(|(name, value)| (name.to_string(), value.to_string()))
                .collect();
            Config::from_vars_on(|name| vars.get(name).cloned(), big)
                .unwrap()
                .ingest
        };
        let sized = on_big(&[(POSTGRES_URL, URL)]);
        assert_eq!(
            (sized.queue_bytes, sized.max_in_flight, sized.gzip_bodies),
            (512 << 20, 256, 32)
        );
        let set = on_big(&[(POSTGRES_URL, URL), (INGEST_MAX_IN_FLIGHT, "64")]);
        assert_eq!(
            (set.queue_bytes, set.max_in_flight, set.gzip_bodies),
            (512 << 20, 64, 32)
        );
        let set = on_big(&[(POSTGRES_URL, URL), (INGEST_GZIP_BODIES, "8")]);
        assert_eq!((set.max_in_flight, set.gzip_bodies), (256, 8));
        assert_eq!(
            problems(&[(POSTGRES_URL, URL), (INGEST_GZIP_BODIES, "0")]),
            vec!["STRUCT_INGEST_GZIP_BODIES is \"0\", not a whole number from 1 to 4096"]
        );
        let set = on_big(&[(POSTGRES_URL, URL), (INGEST_GZIP_BODIES, "4096")]);
        assert_eq!((set.max_in_flight, set.gzip_bodies), (256, 4096));
        for value in ["4097", "eight"] {
            assert_eq!(
                problems(&[(POSTGRES_URL, URL), (INGEST_GZIP_BODIES, value)]),
                vec![format!(
                    "STRUCT_INGEST_GZIP_BODIES is \"{value}\", not a whole number from 1 to 4096"
                )]
            );
        }
        assert_eq!(sized.unpacked_bytes, 2 << 30);
        let set = on_big(&[(POSTGRES_URL, URL), (INGEST_UNPACKED_BYTES, "268435456")]);
        assert_eq!(set.unpacked_bytes, 256 << 20);
        assert_eq!(
            problems(&[(POSTGRES_URL, URL), (INGEST_UNPACKED_BYTES, "1024")]),
            vec!["STRUCT_INGEST_UNPACKED_BYTES is \"1024\", not a whole number from 16777216 to 1099511627776"]
        );
    }

    #[test]
    fn the_readme_lists_every_setting_with_its_default() {
        let readme = include_str!("../README.md");
        let section = readme
            .split("\n## Settings\n")
            .nth(1)
            .and_then(|rest| rest.split("\n## ").next())
            .expect("the README has a Settings section");
        for setting in SETTINGS {
            let row = format!(
                "| `{}` | {} | {} |",
                setting.name, setting.default, setting.meaning
            );
            assert!(section.contains(&row), "the README lacks the row\n{row}");
        }
        let rows = section
            .lines()
            .filter(|line| line.starts_with("| `"))
            .count();
        assert_eq!(
            rows,
            SETTINGS.len(),
            "the README lists a setting the code does not read"
        );
    }
}
