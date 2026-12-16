//! The Struct image's units and how each one starts, in this order:
//!
//! 1. PostgreSQL, when bundled: made on first start, then started and checked with pg_isready.
//! 2. ClickHouse, when bundled: started and checked on /ping.
//! 3. The schema step: `struct-server migrate` brings PostgreSQL and ClickHouse to the binary's
//!    schema (see [`Image::schema`]).
//! 4. The collector: started once ClickHouse's log table can be read, then checked on its
//!    health endpoint. With `STRUCT_KAFKA_BROKERS` set, it also reads the OTLP topics the Struct
//!    binary writes to.
//! 5. The Struct binary.
//!
//! The paths below are where the Dockerfile puts each piece.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::clickhouse::{self, Answer, Login, Query};
use crate::config::{
    var, ClickHouse, Config, Kafka, Postgres, BUNDLED_CLICKHOUSE_USER, BUNDLED_POSTGRES_DATABASE,
    BUNDLED_POSTGRES_USER,
};
use crate::log;
use crate::runtime::{reset_child_signals, Output, Restart, Runtime, Start, Starter, Unit};

/// This run's files: sockets, lock files and the generated client login. Emptied at every start.
pub const RUN_DIR: &str = "/run/struct";
pub const POSTGRES_SOCKET_DIR: &str = "/run/struct/postgres";
const POSTGRES_BIN: &str = "/usr/lib/postgresql/16/bin";
const POSTGRES_MAJOR: &str = "16";
const CLICKHOUSE: &str = "/usr/bin/clickhouse";
const CLICKHOUSE_CONFIG: &str = "/etc/struct/clickhouse/config.xml";
const COLLECTOR: &str = "/usr/local/bin/otelcol-contrib";
/// The telemetry crate's collector configuration, then the image's overlay on it.
const COLLECTOR_CONFIGS: [&str; 2] = [
    "/etc/struct/collector/config.yaml",
    "/etc/struct/collector/image.yaml",
];
/// The telemetry crate's Kafka pipelines, read after those when `STRUCT_KAFKA_BROKERS` is set.
const COLLECTOR_KAFKA_CONFIG: &str = "/etc/struct/collector/kafka.yaml";
/// How the collector reaches the brokers over TLS or with a login, written at each of its starts
/// when `STRUCT_KAFKA_SECURITY_PROTOCOL` is not PLAINTEXT, and read last.
const COLLECTOR_KAFKA_SECURITY: &str = "/run/struct/collector-kafka.yaml";
/// The receivers of the Kafka pipelines, which that file sets each of.
const COLLECTOR_KAFKA_RECEIVERS: [&str; 6] = [
    "kafka/traces_proto",
    "kafka/traces_json",
    "kafka/metrics_proto",
    "kafka/metrics_json",
    "kafka/logs_proto",
    "kafka/logs_json",
];
const STRUCT_SERVER: &str = "/usr/local/bin/struct-server";
const PATH: &str = "/usr/local/bin:/usr/lib/postgresql/16/bin:/usr/bin:/bin";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Postgres,
    ClickHouse,
    Schema,
    Collector,
    Server,
}

impl Role {
    fn unit(self) -> Unit {
        let (name, restart, stop_signal, stop_timeout, stop_rank, ready_check) = match self {
            // SIGINT is PostgreSQL's fast shutdown: it ends sessions and writes a checkpoint.
            Role::Postgres => ("postgres", Restart::Always, libc::SIGINT, 10, 0, true),
            Role::ClickHouse => ("clickhouse", Restart::Always, libc::SIGTERM, 10, 0, true),
            // A step: it runs to its end once per start of the container and has no process
            // to stop.
            Role::Schema => ("schema", Restart::Always, libc::SIGTERM, 0, 0, false),
            // The collector stops before the stores so it can flush what it holds into ClickHouse.
            Role::Collector => ("collector", Restart::Always, libc::SIGTERM, 8, 1, true),
            // The Struct binary stops first. `units` replaces this stop timeout with the binary's
            // own stop budget and a second. It is ready when it answers /readyz.
            Role::Server => (
                "struct-server",
                Restart::OnFailure,
                libc::SIGTERM,
                8,
                2,
                true,
            ),
        };
        Unit {
            name,
            restart,
            stop_signal,
            stop_timeout: Duration::from_secs(stop_timeout),
            stop_rank,
            ready_check,
        }
    }
}

pub struct Image {
    config: Config,
    roles: Vec<Role>,
    /// The ClickHouse login's password: made at this start for the bundled ClickHouse, or the
    /// one configured for an external one.
    clickhouse_password: String,
    /// Its SHA-256, which the bundled ClickHouse's users.xml takes.
    clickhouse_password_sha256: String,
}

impl Image {
    pub fn new(config: Config) -> Result<Image, String> {
        let (clickhouse_password, clickhouse_password_sha256) = match &config.clickhouse {
            ClickHouse::Bundled { .. } => {
                let password = random_hex(24)?;
                let sha256 = sha256_hex(&password)?;
                (password, sha256)
            }
            ClickHouse::External { password, .. } => (password.clone(), String::new()),
        };
        Ok(Image {
            roles: roles(&config),
            config,
            clickhouse_password,
            clickhouse_password_sha256,
        })
    }

    pub fn units(&self) -> Vec<Unit> {
        self.roles
            .iter()
            .map(|role| {
                let mut unit = role.unit();
                if *role == Role::Server {
                    unit.stop_timeout = self.config.server_stop_timeout;
                }
                unit
            })
            .collect()
    }

    /// Makes the directories this run needs. Nothing is created in the data directory for a
    /// store that is external.
    pub fn prepare(&self) -> Result<(), String> {
        let run = Path::new(RUN_DIR);
        let entries = fs::read_dir(run).map_err(|error| {
            format!("cannot read {RUN_DIR}, which the image makes for this user: {error}")
        })?;
        // Sockets and lock files of an earlier run of this container would only confuse this one.
        for entry in entries.flatten() {
            let path = entry.path();
            let removed = if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
            removed.map_err(|error| format!("cannot clear {}: {error}", path.display()))?;
        }
        if self.roles.contains(&Role::Postgres) {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(POSTGRES_SOCKET_DIR)
                .map_err(|error| format!("cannot make {POSTGRES_SOCKET_DIR}: {error}"))?;
        }
        // The bundled stores keep their data here, and the Struct binary writes the administrator
        // key here at its first start, so it must be writable whichever stores are external.
        check_writable(&self.config.data_dir)?;
        if self.roles.contains(&Role::ClickHouse) {
            self.write_clickhouse_client_login();
        }
        Ok(())
    }

    /// Lets `docker exec <container> clickhouse client` sign in to the bundled ClickHouse
    /// without the password, which changes at every start. A convenience: a failure is only
    /// reported.
    fn write_clickhouse_client_login(&self) {
        let ClickHouse::Bundled { tcp_port, .. } = self.config.clickhouse else {
            return;
        };
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
            return;
        };
        let directory = home.join(".clickhouse-client");
        let file = directory.join("config.xml");
        let text = format!(
            "<config>\n    <host>127.0.0.1</host>\n    <port>{tcp_port}</port>\n    \
             <user>{BUNDLED_CLICKHOUSE_USER}</user>\n    <password>{}</password>\n</config>\n",
            self.clickhouse_password
        );
        let written = fs::create_dir_all(&directory).and_then(|()| {
            fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&file)?
                .write_all(text.as_bytes())
        });
        if let Err(error) = written {
            log::say(format!(
                "note: could not write {} for `clickhouse client` ({error}); ClickHouse runs anyway",
                file.display()
            ));
        }
    }

    fn data(&self, name: &str) -> PathBuf {
        self.config.data_dir.join(name)
    }

    fn clickhouse_login(&self) -> (crate::config::Endpoint, String) {
        let user = match &self.config.clickhouse {
            ClickHouse::Bundled { .. } => BUNDLED_CLICKHOUSE_USER.to_owned(),
            ClickHouse::External { user, .. } => user.clone(),
        };
        (self.config.clickhouse_endpoint(), user)
    }

    /// The external ClickHouse's file of certificate authorities, when one is given.
    fn clickhouse_ca_file(&self) -> Option<&str> {
        match &self.config.clickhouse {
            ClickHouse::Bundled { .. } => None,
            ClickHouse::External { ca_file, .. } => ca_file.as_deref(),
        }
    }

    fn start_postgres(&mut self, index: usize, runtime: &mut Runtime) -> Start {
        let data = self.data("postgres");
        match fs::read_to_string(data.join("PG_VERSION")) {
            Ok(version) if version.trim() == POSTGRES_MAJOR => {}
            Ok(version) => {
                return Start::Fatal(format!(
                    "the data in {} was made by PostgreSQL {}, and this image runs PostgreSQL \
                     {POSTGRES_MAJOR}. Move the data with a dump and a restore; the README says how.",
                    data.display(),
                    version.trim()
                ))
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                if fs::read_dir(&data).is_ok_and(|mut entries| entries.next().is_some()) {
                    return Start::Fatal(format!(
                        "{} holds files but no PostgreSQL data (it has no PG_VERSION). Move them \
                         away, or set {} to another directory.",
                        data.display(),
                        var::DATA_DIR
                    ));
                }
                log::say(format!(
                    "postgres: making a new database in {}",
                    data.display()
                ));
                let mut initdb = command(&format!("{POSTGRES_BIN}/initdb"));
                initdb
                    .arg("--pgdata")
                    .arg(&data)
                    .args([
                        "--username",
                        BUNDLED_POSTGRES_USER,
                        // Only this container's user can reach the socket's directory, so a
                        // local connection needs no password.
                        "--auth-local",
                        "trust",
                        "--auth-host",
                        "scram-sha-256",
                        "--encoding",
                        "UTF8",
                        "--locale",
                        "C.UTF-8",
                        "--data-checksums",
                    ]);
                match runtime.run_helper(
                    "postgres",
                    initdb,
                    None,
                    Output::Log("postgres"),
                    Duration::from_secs(300),
                ) {
                    Ok(helper) if helper.exit.success() => {}
                    Ok(helper) => {
                        return Start::Fatal(format!(
                            "initdb {}; its output is above",
                            helper.exit
                        ))
                    }
                    Err(problem) => return Start::Failed(problem),
                }
            }
            Err(error) => {
                return Start::Fatal(format!(
                    "cannot read {}: {error}",
                    data.join("PG_VERSION").display()
                ))
            }
        }
        remove_stale_lock(&data);

        let mut postgres = command(&format!("{POSTGRES_BIN}/postgres"));
        postgres
            .arg("-D")
            .arg(&data)
            .args([
                "-c",
                // No TCP at all: the Struct binary and `docker exec psql` use the socket.
                "listen_addresses=",
                "-c",
                &format!("unix_socket_directories={POSTGRES_SOCKET_DIR}"),
                "-c",
                "unix_socket_permissions=0700",
                "-c",
                // The image leaves out the JIT compiler and its LLVM libraries.
                "jit=off",
            ])
            .current_dir(&data);
        let pid = match runtime.spawn(index, postgres) {
            Ok(pid) => pid,
            Err(problem) => return Start::Failed(problem),
        };
        let ready = runtime.wait_until_ready(pid, Duration::from_secs(120), postgres_ready);
        if !matches!(ready, Start::Up) {
            return ready;
        }
        match ensure_postgres_database(runtime) {
            Ok(()) => Start::Up,
            Err(problem) => Start::Failed(problem),
        }
    }

    fn start_clickhouse(&mut self, index: usize, runtime: &mut Runtime) -> Start {
        let ClickHouse::Bundled {
            http_port,
            tcp_port,
        } = self.config.clickhouse
        else {
            unreachable!("ClickHouse runs only when bundled");
        };
        let data = self.data("clickhouse");
        for directory in ["", "tmp", "user_files", "format_schemas", "access"] {
            if let Err(error) = fs::create_dir_all(data.join(directory)) {
                return Start::Fatal(format!(
                    "cannot make {}: {error}",
                    data.join(directory).display()
                ));
            }
        }
        // config.xml and users.xml take these through `from_env`; paths end with a slash.
        let path = |name: &str| format!("{}/", data.join(name).display());
        let mut server = command(CLICKHOUSE);
        server
            .args(["server", "--config-file", CLICKHOUSE_CONFIG])
            .env("CH_PATH", path(""))
            .env("CH_TMP_PATH", path("tmp"))
            .env("CH_USER_FILES_PATH", path("user_files"))
            .env("CH_FORMAT_SCHEMA_PATH", path("format_schemas"))
            .env("CH_ACCESS_PATH", path("access"))
            .env("CH_HTTP_PORT", http_port.to_string())
            .env("CH_TCP_PORT", tcp_port.to_string())
            .env("CH_PASSWORD_SHA256", &self.clickhouse_password_sha256)
            // No watchdog process of ClickHouse's own: the supervisor restarts it, and a watchdog
            // would hide its crashes.
            .env("CLICKHOUSE_WATCHDOG_ENABLE", "0")
            .current_dir(&data);
        let pid = match runtime.spawn(index, server) {
            Ok(pid) => pid,
            Err(problem) => return Start::Failed(problem),
        };
        let ready = runtime.wait_until_ready(pid, Duration::from_secs(180), |_| {
            http_ok(loopback(http_port), "/ping")
        });
        if !matches!(ready, Start::Up) {
            return ready;
        }
        Start::Up
    }

    /// THE SCHEMA STEP. It runs once per start of the container, after the stores are ready and
    /// before the collector, which reads the log table's columns once, when it starts. The Struct
    /// binary's `struct-server migrate` brings PostgreSQL and ClickHouse to the schema it carries,
    /// with the settings the server gets, then exits. It waits for the stores and for the
    /// migration lock itself, so when it still fails, or does not finish within 15 minutes,
    /// trying again does not help: a lock left by a start that crashed stays until the operator
    /// removes it with the command its message names. The container then stops with exit code
    /// 1, or 2 when the binary refused a setting.
    fn schema(&mut self, _index: usize, runtime: &mut Runtime) -> Start {
        log::say("schema: running struct-server migrate");
        let mut migrate = self.server_command();
        migrate.arg("migrate");
        match runtime.run_helper(
            "schema",
            migrate,
            None,
            Output::Log("schema"),
            Duration::from_secs(900),
        ) {
            Ok(helper) if helper.exit.success() => Start::Up,
            // The binary read its settings and refused one: its message is above.
            Ok(helper) if helper.exit.code() == Some(2) => Start::Misconfigured(format!(
                "struct-server migrate {}: a setting is wrong; its message is above",
                helper.exit
            )),
            Ok(helper) => Start::Fatal(format!(
                "struct-server migrate {}; its output is above",
                helper.exit
            )),
            // It could not run, or did not finish in time: running it again cannot help, as with
            // a failure. A stop asked for meanwhile is not a failure; the runtime sees to that.
            Err(problem) => Start::Fatal(problem),
        }
    }

    fn start_collector(&mut self, index: usize, runtime: &mut Runtime) -> Start {
        let waited = self.wait_for_log_table(index, runtime);
        if !matches!(waited, Start::Up) {
            return waited;
        }
        if let Some(security) = self
            .config
            .kafka
            .as_ref()
            .and_then(collector_kafka_security)
        {
            let written = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(COLLECTOR_KAFKA_SECURITY)
                .and_then(|mut file| file.write_all(security.as_bytes()));
            if let Err(error) = written {
                return Start::Failed(format!("cannot write {COLLECTOR_KAFKA_SECURITY}: {error}"));
            }
        }
        let health_port = self.config.collector_health_port;
        let pid = match runtime.spawn(index, self.collector_command()) {
            Ok(pid) => pid,
            Err(problem) => return Start::Failed(problem),
        };
        runtime.wait_until_ready(pid, Duration::from_secs(60), |_| {
            http_ok(loopback(health_port), "/")
        })
    }

    /// The collector, with the telemetry crate's configuration, the image's overlay and, with
    /// Kafka, the Kafka pipelines and how they reach the brokers.
    fn collector_command(&self) -> Command {
        let memory = self.config.collector_memory();
        let (endpoint, user) = self.clickhouse_login();
        let health_port = self.config.collector_health_port;
        let mut configs = COLLECTOR_CONFIGS.to_vec();
        let mut collector = command(COLLECTOR);
        if let Some(kafka) = &self.config.kafka {
            configs.push(COLLECTOR_KAFKA_CONFIG);
            if collector_kafka_security(kafka).is_some() {
                configs.push(COLLECTOR_KAFKA_SECURITY);
            }
            let brokers: Vec<String> = kafka.brokers.iter().map(|b| yaml_string(b)).collect();
            collector
                .env("KAFKA_BROKERS", format!("[{}]", brokers.join(",")))
                .env("KAFKA_TOPIC_PREFIX", &kafka.topic_prefix);
            if let Some(sasl) = &kafka.sasl {
                collector
                    .env("KAFKA_SASL_USERNAME", &sasl.username)
                    .env("KAFKA_SASL_PASSWORD", &sasl.password);
            }
        }
        collector.args(configs.iter().map(|file| format!("--config={file}")));
        // An external ClickHouse's certificate authorities, set on its exporters on the command
        // line: no file is written, so a read-only container works too.
        if let Some(file) = self.clickhouse_ca_file() {
            let tls = format!(
                "tls: {{ca_file: {}, include_system_ca_certs_pool: true}}",
                yaml_string(file)
            );
            collector.arg(format!("--config=yaml:exporters::clickhouse::{tls}"));
            if self.config.kafka.is_some() {
                collector.arg(format!("--config=yaml:exporters::clickhouse/kafka::{tls}"));
            }
        }
        collector
            .env(
                "OTLP_ENDPOINT",
                format!("127.0.0.1:{}", self.config.collector_port),
            )
            .env("HEALTH_ENDPOINT", format!("127.0.0.1:{health_port}"))
            .env("MEMORY_LIMIT_MIB", memory.limit_mib.to_string())
            .env("MEMORY_SPIKE_LIMIT_MIB", memory.spike_limit_mib.to_string())
            .env("GOMEMLIMIT", format!("{}MiB", memory.go_limit_mib))
            .env("CLICKHOUSE_ENDPOINT", endpoint.url())
            .env("CLICKHOUSE_DATABASE", &self.config.clickhouse_database)
            .env("CLICKHOUSE_USERNAME", user)
            .env("CLICKHOUSE_PASSWORD", &self.clickhouse_password)
            .current_dir("/");
        collector
    }

    /// The collector's start gate. The collector's log exporter reads otel_logs' columns once,
    /// when it starts: started before the table exists, it would write every log without
    /// EventName until it restarted. So it starts only once this login can read the table and
    /// the table has EventName. ClickHouse being down or the table missing is a reason to wait,
    /// not to fail: attempts are 1 second apart at first, doubling up to 30.
    fn wait_for_log_table(&mut self, index: usize, runtime: &mut Runtime) -> Start {
        let (endpoint, user) = self.clickhouse_login();
        let database = self.config.clickhouse_database.clone();
        let ca_file = self.clickhouse_ca_file().map(str::to_owned);
        let login = Login {
            endpoint: &endpoint,
            user: &user,
            password: &self.clickhouse_password,
            ca_file: ca_file.as_deref(),
        };
        let mut delay = Duration::from_secs(1);
        let mut attempt = 1;
        loop {
            if runtime.stopping() {
                return Start::Stopping;
            }
            // A bundled ClickHouse that went down is started again first.
            if !runtime.all_up_before(index) {
                return Start::Abandoned;
            }
            let query = Query::Read {
                database: &database,
                sql: "DESC TABLE otel_logs FORMAT TabSeparated",
            };
            let reason = match clickhouse::ask(runtime, "collector", &login, query, "/") {
                Ok(Answer::Ok(columns)) if clickhouse::has_event_name(&columns) => {
                    if attempt > 1 {
                        log::say(format!(
                            "collector: {database}.otel_logs is readable and has EventName \
                             (attempt {attempt})"
                        ));
                    }
                    return Start::Up;
                }
                Ok(Answer::Ok(_)) => format!(
                    "{database}.otel_logs has no EventName column yet (the schema step adds it)"
                ),
                Ok(answer) => clickhouse::describe(&answer, &endpoint.authority),
                Err(problem) => problem,
            };
            if attempt == 1 {
                log::say(format!(
                    "collector: waiting until {user} can read {database}.otel_logs at {} and it \
                     has an EventName column; the collector reads its columns once, at start",
                    endpoint.authority
                ));
            }
            log::say(format!(
                "collector: attempt {attempt}: {reason}; next try in {}s",
                delay.as_secs()
            ));
            if !runtime.pause(delay, |runtime| runtime.all_up_before(index)) {
                return if runtime.stopping() {
                    Start::Stopping
                } else {
                    Start::Abandoned
                };
            }
            attempt += 1;
            delay = (delay * 2).min(Duration::from_secs(30));
        }
    }

    fn start_server(&mut self, index: usize, runtime: &mut Runtime) -> Start {
        let pid = match runtime.spawn(index, self.server_command()) {
            Ok(pid) => pid,
            Err(problem) => return Start::Failed(problem),
        };
        let port = self.config.port;
        let addresses = &self.config.server_probe_addresses;
        runtime.wait_until_ready(pid, Duration::from_secs(300), |_| {
            addresses
                .iter()
                .any(|address| http_ok(SocketAddr::new(*address, port), "/readyz"))
        })
    }

    /// The Struct binary with the container's whole environment, so the binary's own settings
    /// reach it, and the stores the supervisor resolved.
    fn server_command(&self) -> Command {
        let mut server = Command::new(STRUCT_SERVER);
        for (name, value) in self.server_environment() {
            match value {
                Some(value) => server.env(name, value),
                None => server.env_remove(name),
            };
        }
        server.current_dir("/");
        server
    }

    /// What the Struct binary is told about the container, on top of the container's own
    /// environment. The README lists these as the binary's contract with the image.
    fn server_environment(&self) -> Vec<(&'static str, Option<String>)> {
        let (endpoint, user) = self.clickhouse_login();
        let brokers = self
            .config
            .kafka
            .as_ref()
            .map(|kafka| kafka.brokers.join(","));
        vec![
            (
                var::POSTGRES_URL,
                Some(self.config.postgres_url(POSTGRES_SOCKET_DIR)),
            ),
            (var::CLICKHOUSE_URL, Some(endpoint.url())),
            (var::CLICKHOUSE_USER, Some(user)),
            (
                var::CLICKHOUSE_PASSWORD,
                Some(self.clickhouse_password.clone()),
            ),
            (
                var::CLICKHOUSE_DATABASE,
                Some(self.config.clickhouse_database.clone()),
            ),
            (var::COLLECTOR_URL, Some(self.config.collector_url())),
            (var::PORT, Some(self.config.port.to_string())),
            (
                var::DATA_DIR,
                Some(self.config.data_dir.display().to_string()),
            ),
            (var::KAFKA_BROKERS, brokers),
        ]
    }
}

/// How the collector reaches the brokers, set on each Kafka receiver: TLS, with the certificate
/// authorities given or else the system's, and the login, whose user and password the collector
/// reads from its environment. None for PLAINTEXT, which needs nothing more.
fn collector_kafka_security(kafka: &Kafka) -> Option<String> {
    if kafka.tls.is_none() && kafka.sasl.is_none() {
        return None;
    }
    let mut yaml = format!(
        "# Written by struct-supervisor at each start of the collector, from {} ({}).\n\
         receivers:\n",
        var::KAFKA_SECURITY_PROTOCOL,
        kafka.protocol()
    );
    for receiver in COLLECTOR_KAFKA_RECEIVERS {
        yaml.push_str(&format!("  {receiver}:\n"));
        match &kafka.tls {
            Some(Some(file)) => {
                yaml.push_str(&format!("    tls:\n      ca_file: {}\n", yaml_string(file)))
            }
            // TLS, checked against the system's certificate authorities.
            Some(None) => yaml.push_str("    tls:\n      insecure: false\n"),
            None => {}
        }
        if let Some(sasl) = &kafka.sasl {
            yaml.push_str(&format!(
                "    auth:\n      sasl:\n        mechanism: {}\n        \
                 username: ${{env:KAFKA_SASL_USERNAME}}\n        \
                 password: ${{env:KAFKA_SASL_PASSWORD}}\n",
                yaml_string(&sasl.mechanism)
            ));
        }
    }
    Some(yaml)
}

/// `text` as a double-quoted YAML string that the collector reads back as it is: `$` doubled, so
/// the collector does not take it for a variable.
fn yaml_string(text: &str) -> String {
    let mut quoted = String::from('"');
    for c in text.chars() {
        match c {
            '"' => quoted.push_str("\\\""),
            '\\' => quoted.push_str("\\\\"),
            '$' => quoted.push_str("$$"),
            c if c.is_control() => quoted.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => quoted.push(c),
        }
    }
    quoted.push('"');
    quoted
}

/// The units to run, in start order. An external store has none.
fn roles(config: &Config) -> Vec<Role> {
    let mut roles = Vec::new();
    if config.postgres == Postgres::Bundled {
        roles.push(Role::Postgres);
    }
    if matches!(config.clickhouse, ClickHouse::Bundled { .. }) {
        roles.push(Role::ClickHouse);
    }
    roles.extend([Role::Schema, Role::Collector, Role::Server]);
    roles
}

impl Starter for Image {
    fn start(&mut self, index: usize, runtime: &mut Runtime) -> Start {
        match self.roles[index] {
            Role::Postgres => self.start_postgres(index, runtime),
            Role::ClickHouse => self.start_clickhouse(index, runtime),
            Role::Schema => self.schema(index, runtime),
            Role::Collector => self.start_collector(index, runtime),
            Role::Server => self.start_server(index, runtime),
        }
    }
}

/// A command for a third-party process: an empty environment but for PATH, the locale and the
/// time zone, so nothing of the container's (such as an external store's password) reaches it.
fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", PATH)
        .env("LANG", "C.UTF-8")
        .env("TZ", "UTC");
    command
}

fn postgres_ready(runtime: &mut Runtime) -> bool {
    let mut check = command(&format!("{POSTGRES_BIN}/pg_isready"));
    check.args([
        "--quiet",
        "--host",
        POSTGRES_SOCKET_DIR,
        "--username",
        BUNDLED_POSTGRES_USER,
        "--dbname",
        "postgres",
        "--timeout",
        "2",
    ]);
    matches!(
        runtime.run_helper("postgres", check, None, Output::Capture, Duration::from_secs(5)),
        Ok(helper) if helper.exit.success()
    )
}

/// Makes the Struct binary's database on the bundled PostgreSQL, when it is not there yet.
fn ensure_postgres_database(runtime: &mut Runtime) -> Result<(), String> {
    let mut query = command(&format!("{POSTGRES_BIN}/psql"));
    query.args([
        "--no-psqlrc",
        "--quiet",
        "--tuples-only",
        "--no-align",
        "--host",
        POSTGRES_SOCKET_DIR,
        "--username",
        BUNDLED_POSTGRES_USER,
        "--dbname",
        "postgres",
        "--command",
        &format!("SELECT 1 FROM pg_database WHERE datname = '{BUNDLED_POSTGRES_DATABASE}'"),
    ]);
    let found = runtime.run_helper(
        "postgres",
        query,
        None,
        Output::Capture,
        Duration::from_secs(30),
    )?;
    if !found.exit.success() {
        return Err(format!(
            "psql {} while looking for the database",
            found.exit
        ));
    }
    if String::from_utf8_lossy(&found.stdout).trim() == "1" {
        return Ok(());
    }
    let mut create = command(&format!("{POSTGRES_BIN}/createdb"));
    create.args([
        "--host",
        POSTGRES_SOCKET_DIR,
        "--username",
        BUNDLED_POSTGRES_USER,
        BUNDLED_POSTGRES_DATABASE,
    ]);
    let created = runtime.run_helper(
        "postgres",
        create,
        None,
        Output::Log("postgres"),
        Duration::from_secs(30),
    )?;
    if !created.exit.success() {
        return Err(format!("createdb {}", created.exit));
    }
    log::say(format!(
        "postgres: made the database {BUNDLED_POSTGRES_DATABASE}"
    ));
    Ok(())
}

/// PostgreSQL refuses to start while postmaster.pid names a running process. After the
/// container restarts, that number can belong to another of this container's processes: then
/// the file is stale and is removed. A number no process has is left for PostgreSQL, which
/// treats it as stale itself.
fn remove_stale_lock(data: &Path) {
    let lock = data.join("postmaster.pid");
    let Ok(text) = fs::read_to_string(&lock) else {
        return;
    };
    let Some(pid) = text
        .lines()
        .next()
        .and_then(|line| line.trim().parse::<u32>().ok())
    else {
        return;
    };
    let Ok(name) = fs::read_to_string(format!("/proc/{pid}/comm")) else {
        return;
    };
    if name.trim() != "postgres" && fs::remove_file(&lock).is_ok() {
        log::say(format!(
            "postgres: removed a stale postmaster.pid: process {pid} is {}, not PostgreSQL",
            name.trim()
        ));
    }
}

/// 127.0.0.1:`port`.
fn loopback(port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
}

/// True when an HTTP GET of `path` at `address` answers 200. The whole answer is read, up to
/// 64 KiB: a client that hangs up while the server still writes makes ClickHouse log an error.
fn http_ok(address: SocketAddr, path: &str) -> bool {
    use std::net::TcpStream;
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_secs(1)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let request = format!("GET {path} HTTP/1.0\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    if stream.write_all(request.as_bytes()).is_err() {
        return false;
    }
    let mut answer = Vec::new();
    let _ = stream.take(64 * 1024).read_to_end(&mut answer);
    is_http_200(&answer)
}

/// True when an answer starts with an HTTP/1.x status line of 200.
fn is_http_200(answer: &[u8]) -> bool {
    answer.len() >= 12 && answer.starts_with(b"HTTP/1.") && &answer[8..12] == b" 200"
}

/// Checks that this user can write in `directory`, making it if needed.
fn check_writable(directory: &Path) -> Result<(), String> {
    let probe = directory.join(".struct-write-check");
    let result = fs::create_dir_all(directory)
        .and_then(|()| fs::write(&probe, b""))
        .and_then(|()| fs::remove_file(&probe));
    result.map_err(|error| {
        // SAFETY: getuid and getgid cannot fail.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        format!(
            "{} ({}) is not writable by this container's user, uid {uid} and gid {gid}: {error}. \
             For a bind mount, give the directory to that user, for example with \
             `chown -R {uid}:{gid} <directory>` on the host.",
            var::DATA_DIR,
            directory.display()
        )
    })
}

/// `bytes` random bytes from the kernel, as hexadecimal.
fn random_hex(bytes: usize) -> Result<String, String> {
    let mut buffer = vec![0u8; bytes];
    fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut buffer))
        .map_err(|error| format!("cannot read /dev/urandom: {error}"))?;
    Ok(buffer.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The SHA-256 of `text`, in hexadecimal, from coreutils' sha256sum. It runs before any other
/// child, so waiting for it directly cannot race the runtime's reaping.
fn sha256_hex(text: &str) -> Result<String, String> {
    let mut command = Command::new("/usr/bin/sha256sum");
    command
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    reset_child_signals(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| format!("cannot run sha256sum: {error}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(text.as_bytes())
            .map_err(|error| format!("cannot write to sha256sum: {error}"))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|error| format!("sha256sum failed: {error}"))?;
    let hex: String = String::from_utf8_lossy(&output.stdout)
        .chars()
        .take(64)
        .collect();
    if output.status.success() && hex.len() == 64 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(hex)
    } else {
        Err("sha256sum gave no digest".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn image(pairs: &[(&str, &str)]) -> Image {
        let vars: BTreeMap<String, String> = pairs
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        let config = Config::from_vars(&vars).expect("valid settings");
        // Image::new would make a real password; a fixed one keeps the expectations plain.
        let password = match &config.clickhouse {
            ClickHouse::Bundled { .. } => "generated".to_owned(),
            ClickHouse::External { password, .. } => password.clone(),
        };
        Image {
            roles: roles(&config),
            config,
            clickhouse_password: password,
            clickhouse_password_sha256: String::new(),
        }
    }

    fn names(image: &Image) -> Vec<&'static str> {
        image.units().iter().map(|unit| unit.name).collect()
    }

    #[test]
    fn external_stores_leave_their_units_out() {
        assert_eq!(
            names(&image(&[])),
            [
                "postgres",
                "clickhouse",
                "schema",
                "collector",
                "struct-server"
            ]
        );
        let external_clickhouse = [
            ("STRUCT_CLICKHOUSE_URL", "http://ch:8123"),
            ("STRUCT_CLICKHOUSE_USER", "struct"),
        ];
        assert_eq!(
            names(&image(&external_clickhouse)),
            ["postgres", "schema", "collector", "struct-server"]
        );
        let mut both = external_clickhouse.to_vec();
        both.push(("STRUCT_POSTGRES_URL", "postgres://db/struct"));
        assert_eq!(
            names(&image(&both)),
            ["schema", "collector", "struct-server"]
        );
    }

    #[test]
    fn units_stop_in_reverse_and_the_stores_last() {
        let units = image(&[]).units();
        let rank = |name: &str| {
            units
                .iter()
                .find(|unit| unit.name == name)
                .unwrap()
                .stop_rank
        };
        assert!(rank("struct-server") > rank("collector"));
        assert!(rank("collector") > rank("clickhouse"));
        assert_eq!(rank("clickhouse"), rank("postgres"));
        let postgres = units.iter().find(|unit| unit.name == "postgres").unwrap();
        assert_eq!(postgres.stop_signal, libc::SIGINT);
        let server = units
            .iter()
            .find(|unit| unit.name == "struct-server")
            .unwrap();
        assert_eq!(server.restart, Restart::OnFailure);
        assert!(units
            .iter()
            .filter(|unit| unit.name != "struct-server")
            .all(|unit| unit.restart == Restart::Always));
    }

    #[test]
    fn the_server_is_given_its_own_stop_budget_and_a_second() {
        let stop_timeout = |pairs: &[(&str, &str)]| {
            let units = image(pairs).units();
            let server = units.iter().find(|unit| unit.name == "struct-server");
            server.unwrap().stop_timeout
        };
        assert_eq!(stop_timeout(&[]), Duration::from_secs(8));
        for (budget, seconds) in [("2", 3), ("25", 26)] {
            let pairs = [("STRUCT_SHUTDOWN_TIMEOUT_SECONDS", budget)];
            assert_eq!(stop_timeout(&pairs), Duration::from_secs(seconds));
        }
    }

    #[test]
    fn the_server_is_told_where_everything_is() {
        let environment: BTreeMap<_, _> = image(&[("STRUCT_KAFKA_BROKERS", "kafka:9092")])
            .server_environment()
            .into_iter()
            .collect();
        let value = |name: &str| environment[name].clone().unwrap();
        assert_eq!(
            value("STRUCT_POSTGRES_URL"),
            "postgresql://struct@localhost/struct?host=/run/struct/postgres"
        );
        assert_eq!(value("STRUCT_CLICKHOUSE_URL"), "http://127.0.0.1:8123");
        assert_eq!(value("STRUCT_CLICKHOUSE_USER"), "default");
        assert_eq!(value("STRUCT_CLICKHOUSE_PASSWORD"), "generated");
        assert_eq!(value("STRUCT_CLICKHOUSE_DATABASE"), "default");
        assert_eq!(value("STRUCT_COLLECTOR_URL"), "http://127.0.0.1:4318");
        assert_eq!(value("STRUCT_PORT"), "8080");
        assert_eq!(value("STRUCT_DATA_DIR"), "/var/lib/struct");
        assert_eq!(value("STRUCT_KAFKA_BROKERS"), "kafka:9092");

        let environment: BTreeMap<_, _> = image(&[
            ("STRUCT_CLICKHOUSE_URL", "https://ch.example.com:8443"),
            ("STRUCT_CLICKHOUSE_USER", "writer"),
            ("STRUCT_CLICKHOUSE_PASSWORD", "pw"),
            ("STRUCT_POSTGRES_URL", "postgres://db/struct"),
        ])
        .server_environment()
        .into_iter()
        .collect();
        assert_eq!(
            environment["STRUCT_POSTGRES_URL"].as_deref(),
            Some("postgres://db/struct")
        );
        assert_eq!(
            environment["STRUCT_CLICKHOUSE_URL"].as_deref(),
            Some("https://ch.example.com:8443")
        );
        assert_eq!(
            environment["STRUCT_CLICKHOUSE_USER"].as_deref(),
            Some("writer")
        );
        assert_eq!(
            environment["STRUCT_CLICKHOUSE_PASSWORD"].as_deref(),
            Some("pw")
        );
        assert_eq!(environment["STRUCT_KAFKA_BROKERS"], None);
    }

    /// The collector's `--config` files and its environment.
    fn collector(pairs: &[(&str, &str)]) -> (Vec<String>, BTreeMap<String, String>) {
        let command = image(pairs).collector_command();
        let configs = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        let environment = command
            .get_envs()
            .filter_map(|(name, value)| {
                Some((
                    name.to_string_lossy().into_owned(),
                    value?.to_string_lossy().into_owned(),
                ))
            })
            .collect();
        (configs, environment)
    }

    #[test]
    fn the_collector_reads_kafka_only_when_it_is_set() {
        let (configs, environment) = collector(&[]);
        assert_eq!(
            configs,
            [
                "--config=/etc/struct/collector/config.yaml",
                "--config=/etc/struct/collector/image.yaml"
            ]
        );
        assert!(!environment.keys().any(|name| name.starts_with("KAFKA_")));

        let (configs, environment) =
            collector(&[("STRUCT_KAFKA_BROKERS", "kafka-1:9092, kafka-2:9092")]);
        assert_eq!(configs[2], "--config=/etc/struct/collector/kafka.yaml");
        assert_eq!(configs.len(), 3, "PLAINTEXT needs no file of its own");
        assert_eq!(
            environment["KAFKA_BROKERS"],
            r#"["kafka-1:9092","kafka-2:9092"]"#
        );
        assert_eq!(environment["KAFKA_TOPIC_PREFIX"], "struct-");
        assert!(!environment.contains_key("KAFKA_SASL_PASSWORD"));
        assert_eq!(
            collector_kafka_security(
                &image(&[("STRUCT_KAFKA_BROKERS", "k:9092")])
                    .config
                    .kafka
                    .unwrap()
            ),
            None
        );
    }

    #[test]
    fn tls_and_a_login_reach_every_kafka_receiver() {
        let pairs = [
            ("STRUCT_KAFKA_BROKERS", "kafka:9093"),
            ("STRUCT_KAFKA_SECURITY_PROTOCOL", "SASL_SSL"),
            ("STRUCT_KAFKA_SASL_MECHANISM", "SCRAM-SHA-512"),
            ("STRUCT_KAFKA_SASL_USERNAME", "struct"),
            ("STRUCT_KAFKA_SASL_PASSWORD", "pa$s \"word\""),
            ("STRUCT_KAFKA_CA_FILE", "/run/secrets/kafka ca.pem"),
        ];
        let (configs, environment) = collector(&pairs);
        assert_eq!(
            configs[2..],
            [
                "--config=/etc/struct/collector/kafka.yaml",
                "--config=/run/struct/collector-kafka.yaml"
            ]
        );
        assert_eq!(environment["KAFKA_SASL_USERNAME"], "struct");
        assert_eq!(environment["KAFKA_SASL_PASSWORD"], "pa$s \"word\"");
        let yaml = collector_kafka_security(&image(&pairs).config.kafka.unwrap()).unwrap();
        assert!(
            !yaml.contains("pa$s"),
            "the password stays in the environment"
        );
        assert!(yaml.contains(
            "  kafka/logs_json:\n    tls:\n      ca_file: \"/run/secrets/kafka ca.pem\"\n    \
             auth:\n      sasl:\n        mechanism: \"SCRAM-SHA-512\"\n        \
             username: ${env:KAFKA_SASL_USERNAME}\n        password: ${env:KAFKA_SASL_PASSWORD}\n"
        ));
        assert_eq!(yaml.matches("    tls:\n").count(), 6);
        assert_eq!(yaml.matches("      sasl:\n").count(), 6);

        let ssl = [
            ("STRUCT_KAFKA_BROKERS", "kafka:9093"),
            ("STRUCT_KAFKA_SECURITY_PROTOCOL", "SSL"),
        ];
        let yaml = collector_kafka_security(&image(&ssl).config.kafka.unwrap()).unwrap();
        assert_eq!(yaml.matches("    tls:\n      insecure: false\n").count(), 6);
        assert!(!yaml.contains("sasl"));
    }

    #[test]
    fn an_external_clickhouse_s_authorities_reach_every_exporter_of_it() {
        let pairs = [
            ("STRUCT_CLICKHOUSE_URL", "https://ch.example.com:8443"),
            ("STRUCT_CLICKHOUSE_USER", "struct"),
            (
                "STRUCT_CLICKHOUSE_CA_FILE",
                "/run/secrets/clickhouse $ca.pem",
            ),
        ];
        let (configs, _) = collector(&pairs);
        assert_eq!(
            configs[2..],
            [
                r#"--config=yaml:exporters::clickhouse::tls: {ca_file: "/run/secrets/clickhouse $$ca.pem", include_system_ca_certs_pool: true}"#
            ]
        );
        let mut with_kafka = pairs.to_vec();
        with_kafka.push(("STRUCT_KAFKA_BROKERS", "kafka:9092"));
        let (configs, _) = collector(&with_kafka);
        assert_eq!(configs[2], "--config=/etc/struct/collector/kafka.yaml");
        assert_eq!(
            configs[3..],
            [
                r#"--config=yaml:exporters::clickhouse::tls: {ca_file: "/run/secrets/clickhouse $$ca.pem", include_system_ca_certs_pool: true}"#,
                r#"--config=yaml:exporters::clickhouse/kafka::tls: {ca_file: "/run/secrets/clickhouse $$ca.pem", include_system_ca_certs_pool: true}"#
            ]
        );
        // The Struct binary reads the file from the container's environment, as it is.
        let image = image(&pairs);
        assert_eq!(
            image.clickhouse_ca_file(),
            Some("/run/secrets/clickhouse $ca.pem")
        );
        // Without the setting, nothing is added.
        let (configs, _) = collector(&pairs[..2]);
        assert_eq!(configs.len(), 2, "{configs:?}");
    }

    #[test]
    fn the_security_file_names_every_receiver_of_the_kafka_pipelines() {
        let pipelines = include_str!("../../struct-telemetry/collector/kafka.yaml");
        let receivers: Vec<&str> = pipelines
            .lines()
            .filter_map(|line| line.strip_prefix("  kafka/"))
            .map(|rest| rest.trim_end_matches(':'))
            .collect();
        assert_eq!(
            receivers
                .iter()
                .map(|name| format!("kafka/{name}"))
                .collect::<Vec<_>>(),
            COLLECTOR_KAFKA_RECEIVERS
        );
    }

    #[test]
    fn yaml_strings_keep_quotes_backslashes_and_dollars() {
        assert_eq!(yaml_string(r#"a"b\c$d"#), r#""a\"b\\c$$d""#);
        assert_eq!(yaml_string("kafka-1:9092"), r#""kafka-1:9092""#);
    }

    #[test]
    fn only_a_200_status_line_is_ready() {
        assert!(is_http_200(b"HTTP/1.1 200"));
        assert!(is_http_200(
            b"HTTP/1.0 200 OK\r\nContent-Length: 4\r\n\r\nOk.\n"
        ));
        assert!(!is_http_200(b"HTTP/1.1 503"));
        assert!(!is_http_200(b"HTTP/1.1 20"));
        assert!(!is_http_200(b"SSH-2.0-Open"));
    }

    #[test]
    fn random_passwords_are_hex_and_differ() {
        let first = random_hex(24).unwrap();
        assert_eq!(first.len(), 48);
        assert!(first.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(first, random_hex(24).unwrap());
    }

    #[test]
    fn sha256_matches_a_known_digest() {
        // It waits for its child itself, which a runtime in another test could reap first.
        let _children = crate::runtime::children();
        assert_eq!(
            sha256_hex("abc").unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
