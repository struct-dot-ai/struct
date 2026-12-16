//! The check, joined, on one installation: [`JoinedChecks`] runs each claimed check on the store
//! over the installation's tables and on its ClickHouse reader, with the
//! check's own host bound to the installation's database ([`struct_monitors::Installed`]): the
//! database the process is configured with, never a schema, scheduling key, request or lease.

#[path = "lease_ending.rs"]
mod lease_ending;

include!("shared.rs");

const CHECK_CONTEXT_KEY: &str = "evaluation_context";

fn emit_check_event(event_name: &str, field: impl Fn(&str) -> Option<String>) {
    tracing::event!(
        target: "struct.app_events",
        tracing::Level::INFO,
        microsoft.custom_event.name = event_name,
        evaluation_context = field(CHECK_CONTEXT_KEY),
        monitor_id = field("monitor_id"),
        evaluation_id = field("evaluation_id"),
        reason = field("reason"),
        "{}",
        event_name
    );
}

impl JoinedChecks {
    /// The checks of one installation, whose conditions, catalog and readiness reads read
    /// `database` alone.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Arc<PgStore>,
        reader: Arc<Reader>,
        parser: Arc<dyn Parser>,
        clock: Arc<dyn Clock>,
        signals: Arc<CheckSignals>,
        config: &EvaluatorConfig,
        timeline: Option<Arc<NamedSetTimeline>>,
        database: String,
    ) -> JoinedChecks {
        JoinedChecks {
            store,
            reader,
            cost: CostSpans::none(),
            joined: Joined::new(clock, parser, signals, config, timeline, database),
        }
    }

    /// The installation's tables: the one schema its store opened on ([`PgStore::open_installed`]).
    fn installation(&self, _context_key: &str) -> InstallationStore {
        self.store.installation()
    }
}

/// What the process's checks share, whatever store and reader they run on: the host, the write
/// slots, the signals, the parser, the caches, the numbers and the delivery loop's fast path.
pub struct Joined {
    host: ProcessHost,
    write_slots: WriteSlots,
    signals: Arc<CheckSignals>,
    parser: Arc<dyn Parser>,
    caches: Caches,
    config: CheckConfig,
    hand_over: OnceLock<HandOver>,
    still_awaited: OnceLock<StillAwaited>,
    delivering: OnceLock<DeliveringFor>,
    /// The part of its lease a check keeps for itself after waiting for a page: one renewal interval
    /// (`renew_after_seconds`).
    renew_after_seconds: f64,
    /// This replica's name, as its delivery leases name it.
    replica: String,
    /// The installation's database: what every check's conditions, catalog and readiness reads read
    /// ([`struct_monitors::Installed`]).
    database: String,
}

impl Joined {
    pub fn new(
        clock: Arc<dyn Clock>,
        parser: Arc<dyn Parser>,
        signals: Arc<CheckSignals>,
        config: &EvaluatorConfig,
        timeline: Option<Arc<NamedSetTimeline>>,
        database: String,
    ) -> Joined {
        Joined {
            host: ProcessHost::new(clock, timeline).with_read_scope(config.read_scope.clone()),
            write_slots: WriteSlots::new(config.write_back_limit),
            signals,
            parser,
            caches: Caches::new(),
            config: check_config(config),
            hand_over: OnceLock::new(),
            still_awaited: OnceLock::new(),
            delivering: OnceLock::new(),
            renew_after_seconds: config.renew_after_seconds,
            replica: config.replica.clone(),
            database,
        }
    }

    /// The check library's run of the claim (`CheckRunner.run`), with the check's own host bound to
    /// the installation's database.
    #[allow(clippy::too_many_arguments)]
    async fn check<S: MonitorStore, R: struct_monitors::Reader>(
        &self,
        store: &S,
        reader: &R,
        host: &CheckHost<'_>,
        request: &CheckRequest,
        claimed: &Claim,
        alive: &(dyn Fn() -> bool + Sync),
        hand_over: &(dyn Fn(&str, &[String]) + Sync),
    ) -> Result<struct_monitors::CheckOutcome, struct_monitors::monitor_activities::CheckFailure>
    {
        let host = struct_monitors::Installed::new(host, ReadScope::single(self.database.as_str()));
        let runner = struct_monitors::CheckRunner {
            store,
            reader,
            host: &host,
            signals: &*self.signals,
            parser: self.parser.clone(),
            caches: &self.caches,
            config: self.config.clone(),
        };
        runner
            .run(
                &request.context_key,
                claimed,
                alive,
                request.hold_seconds,
                request.poll_error.clone(),
                hand_over,
            )
            .await
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
