//! The Struct server's binary: reads the command line and the settings, then runs a role or
//! brings the databases to head.
//!
//! Exit codes: 0 when it stopped as asked or had nothing to run, 1 when it could not start or a
//! role failed, 2 when the command line or a setting is wrong.
//!
//! A stop has one deadline, `STRUCT_SHUTDOWN_TIMEOUT_SECONDS` after the signal: the roles stop by
//! that deadline less [`FINISHING`], and the runtime's last tasks and the log's last lines get
//! what is left, so the process has exited by the deadline.

use std::ffi::OsString;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use struct_server::cli::{self, Command, Role, Source, VERSION};
use struct_server::config::Config;
use struct_server::kafka;
use struct_server::logging::{self, LogRole};
use struct_server::server;
use struct_server::stores::{
    unlock_clickhouse, RealStores, StartError, Stopping, Stores, Unlocked,
};
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::sync::watch;
use tracing::Instrument;

/// mimalloc rather than the system allocator: see the dependency's note in Cargo.toml.
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// What a stop keeps of its budget for the runtime's last tasks and the log's last lines.
const FINISHING: Duration = Duration::from_secs(1);

/// Of that, what the runtime's last tasks get at most.
const RUNTIME_LAST: Duration = Duration::from_millis(250);

fn main() -> ExitCode {
    let arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
    let variable = std::env::var_os(cli::ROLE_VARIABLE);
    let command = match cli::parse(&arguments, variable.as_ref()) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("struct-server: {error}");
            eprint!("{}", cli::usage());
            return ExitCode::from(2);
        }
    };
    match command {
        Command::Version => {
            println!("struct-server {VERSION}");
            ExitCode::SUCCESS
        }
        Command::Help => {
            print!("{}", cli::usage());
            ExitCode::SUCCESS
        }
        Command::Migrate => run(Task::Migrate),
        Command::Unlock(holder) => run(Task::Unlock(holder)),
        Command::Run(role, source) => run(Task::Run(role, source)),
    }
}

/// What a run does once the settings are read.
enum Task {
    Migrate,
    Unlock(String),
    Run(Role, Source),
}

/// Read the settings, then do `task`.
fn run(task: Task) -> ExitCode {
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(errors) => {
            eprintln!("struct-server: these settings are not usable, so nothing was started:");
            for problem in &errors.0 {
                eprintln!("  {problem}");
            }
            return ExitCode::from(2);
        }
    };
    let (guard, dropped_lines) = logging::init(config.log_format);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("struct-server: could not start its runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let (code, finish_by) = runtime.block_on(
        async move {
            match task {
                Task::Migrate => (migrate(&config).await, None),
                Task::Unlock(holder) => (unlock(&config, &holder).await, None),
                Task::Run(role, source) => serve(role, source, &config, dropped_lines).await,
            }
        }
        .instrument(LogRole::Server.span()),
    );
    // What is left of the stop's budget: connections still open past the drain end with the
    // runtime, and the log writer gets the rest.
    let left = finish_by.map_or(Duration::from_secs(2), |at| {
        at.saturating_duration_since(Instant::now())
    });
    let runtime_last = left.min(RUNTIME_LAST);
    runtime.shutdown_timeout(runtime_last);
    guard.flush_within(
        left.saturating_sub(runtime_last)
            .max(Duration::from_millis(100)),
    );
    ExitCode::from(code)
}

/// `struct-server migrate`: both databases to head, and the Kafka topics made when Kafka is set,
/// then exit. A signal stops it at its next safe point, holding no migration lock: a run cut short
/// is carried on by the next.
async fn migrate(config: &Config) -> u8 {
    let (stopping, _) = match listen(config.shutdown_timeout.saturating_sub(FINISHING)) {
        Ok(listening) => listening,
        Err(error) => {
            tracing::error!(error = %error, "could not listen for SIGTERM and SIGINT");
            return 1;
        }
    };
    tracing::info!(
        version = VERSION,
        "struct-server migrate: bringing PostgreSQL and ClickHouse to head"
    );
    let mut stores = RealStores::new(config);
    let result = async {
        let postgres = stores.postgres(&stopping).await?;
        if let Some(pool) = postgres.pool {
            pool.close().await;
        }
        stores.clickhouse(&stopping).await?;
        match &config.kafka {
            Some(settings) => {
                kafka::ensure_topics(settings, &kafka::topics(), config.store_wait, &stopping).await
            }
            None => Ok(()),
        }
    }
    .await;
    match result {
        Ok(()) if config.kafka.is_some() => {
            tracing::info!(
                "struct-server migrate: PostgreSQL and ClickHouse are at head, and the Kafka \
                 topics exist"
            );
            0
        }
        Ok(()) => {
            tracing::info!("struct-server migrate: PostgreSQL and ClickHouse are at head");
            0
        }
        Err(StartError::Stopped) => {
            tracing::warn!(
                "struct-server migrate stopped when asked, before both databases were at head; it \
                 holds no migration lock, and the next run carries on"
            );
            1
        }
        Err(error) => {
            tracing::error!(error = %error, "struct-server migrate failed");
            1
        }
    }
}

/// `struct-server migrate --unlock HOLDER`: clear ClickHouse's migration lock if `holder` holds
/// it. 0 when it was cleared or was already free, 1 when another process holds it.
async fn unlock(config: &Config, holder: &str) -> u8 {
    match unlock_clickhouse(&config.clickhouse, holder).await {
        Ok(Unlocked::Cleared) => {
            tracing::info!(
                database = %config.clickhouse.database,
                holder,
                "cleared the ClickHouse migration lock"
            );
            0
        }
        Ok(Unlocked::Free) => {
            tracing::info!(
                database = %config.clickhouse.database,
                "the ClickHouse migration lock is free: nothing to clear"
            );
            0
        }
        Ok(Unlocked::HeldBy(other)) => {
            tracing::error!(
                database = %config.clickhouse.database,
                holder = %other,
                "another process holds the ClickHouse migration lock now, not the one named; \
                 nothing was cleared"
            );
            1
        }
        Err(error) => {
            tracing::error!(error = %error, "struct-server migrate --unlock failed");
            1
        }
    }
}

/// Run `role` until a signal or a failure, then stop in order. Returns the exit code and when the
/// process must have exited by.
async fn serve(
    role: Role,
    source: Source,
    config: &Config,
    dropped_lines: tracing_appender::non_blocking::ErrorCounter,
) -> (u8, Option<Instant>) {
    // Listening from the first moment, so start-up's waits see a stop too.
    let (stopping, asked_at) = match listen(config.shutdown_timeout.saturating_sub(FINISHING)) {
        Ok(listening) => listening,
        Err(error) => {
            tracing::error!(error = %error, "could not listen for SIGTERM and SIGINT");
            return (1, None);
        }
    };
    let deadline = |config: &Config| {
        let from = asked_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .unwrap_or_else(Instant::now);
        from + config.shutdown_timeout
    };
    tracing::info!(
        version = VERSION,
        role = role.name(),
        from = source.describe(),
        "struct-server starting"
    );
    let mut stores = RealStores::new(config);
    let started = server::start(role, config, &mut stores, dropped_lines, &stopping).await;
    let mut running = match started {
        Ok(running) => running,
        Err(StartError::Stopped) => {
            tracing::info!("stopped before the start finished; nothing was left running");
            return (0, Some(deadline(config)));
        }
        Err(StartError::NothingToRun(message)) => {
            tracing::warn!("{message}");
            return (0, None);
        }
        Err(error) => {
            tracing::error!(error = %error, "struct-server could not start");
            return (1, None);
        }
    };
    let code = tokio::select! {
        () = stopping.wait() => 0,
        failure = running.failed() => {
            tracing::error!(failure = %failure, "a role stopped by itself; stopping the rest");
            1
        }
    };
    let finish_by = deadline(config);
    let roles_by = finish_by.checked_sub(FINISHING).unwrap_or(finish_by);
    running.stop_by(roles_by.into()).await;
    (code, Some(finish_by))
}

/// SIGTERM and SIGINT, listened for from creation.
/// Listen for SIGTERM and SIGINT. The first asks for a stop, which every wait sees, and records
/// when it came; start-up returns within `budget` of it. A second ends the process at once.
fn listen(budget: Duration) -> std::io::Result<(Stopping, Arc<Mutex<Option<Instant>>>)> {
    let mut signals = Signals::new()?;
    let (ask, asked) = watch::channel(false);
    let asked_at: Arc<Mutex<Option<Instant>>> = Arc::default();
    let at = asked_at.clone();
    tokio::spawn(async move {
        let signal = signals.next().await;
        *at.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
        tracing::info!(signal, "stop asked for");
        let _ = ask.send(true);
        let signal = signals.next().await;
        tracing::error!(signal, "a second signal while stopping: exiting now");
        std::process::exit(1);
    });
    Ok((Stopping::within(asked, asked_at.clone(), budget), asked_at))
}

struct Signals {
    terminate: Signal,
    interrupt: Signal,
}

impl Signals {
    fn new() -> std::io::Result<Signals> {
        Ok(Signals {
            terminate: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
        })
    }

    async fn next(&mut self) -> &'static str {
        tokio::select! {
            _ = self.terminate.recv() => "SIGTERM",
            _ = self.interrupt.recv() => "SIGINT",
        }
    }
}
