use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use futures::FutureExt;

use super::check_driver::CheckDriver;
use super::RefreshDriver;
use crate::backoff::DependencyBackoff;
use crate::clock::Clock;
use crate::config::EvaluatorConfig;
use crate::delivery_loop::DeliveryLoop;
use crate::health::{Health, SweepDriver};
use crate::heartbeats::HeartbeatStore;
use crate::housekeeping::{CleanupSteps, Housekeeping};
use crate::installation::Refresh;
use crate::parser_memory::ParserMemoryGuard;
use crate::repository::EvaluatorRepository;
use crate::signals::{PostgresLoad, Signals};
use crate::watermark::Watermark;

pub(crate) struct LoopInputs {
    pub repository: Arc<dyn EvaluatorRepository>,
    pub refresh: Arc<Refresh>,
    pub cleanup: Arc<dyn CleanupSteps>,
    pub watermark: Arc<dyn Watermark>,
    pub heartbeats: Option<Arc<dyn HeartbeatStore>>,
    pub load: Arc<PostgresLoad>,
    pub clock: Arc<dyn Clock>,
}

/// One replica: its loops, supervised.
pub struct MonitorEvaluator<D, R> {
    pub config: Arc<EvaluatorConfig>,
    pub clock: Arc<dyn Clock>,
    pub(super) refresh: R,
    pub check_loop: Arc<D>,
    pub delivery_loop: Arc<DeliveryLoop>,
    pub housekeeping: Arc<Housekeeping>,
    pub health: Arc<Health>,
    pub signals: Signals,
    /// Compatibility guard for parser memory metrics during upgrades.
    pub parser_memory: Arc<ParserMemoryGuard>,
    /// The readiness port while it is open (it may be bound to port 0 in tests).
    pub(super) readiness_port: Mutex<Option<u16>>,
}

pub(super) type LoopFuture = BoxFuture<'static, ()>;

impl<D: CheckDriver, R: RefreshDriver> MonitorEvaluator<D, R> {
    pub(crate) fn assemble(
        deps: LoopInputs,
        config: Arc<EvaluatorConfig>,
        signals: Signals,
        refresh: R,
        check_loop: Arc<D>,
        delivery_loop: Arc<DeliveryLoop>,
        sweep: Arc<dyn SweepDriver>,
    ) -> Arc<Self> {
        let hand_over = {
            let delivery_loop = delivery_loop.clone();
            Arc::new(move |send_key: &str, ids: &[String]| delivery_loop.hand_over(send_key, ids))
        };
        let housekeeping = Housekeeping::for_owner(
            deps.repository.clone(),
            deps.refresh,
            deps.cleanup.clone(),
            hand_over,
            config.clone(),
            deps.clock.clone(),
        );
        let claims_ok = {
            let check_loop = check_loop.clone();
            Arc::new(move || check_loop.claims_ok())
        };
        let parser_memory = Arc::new(ParserMemoryGuard::new(
            config.parser_contexts_limit,
            config.replica.clone(),
            deps.heartbeats.clone(),
            deps.clock.clone(),
        ));
        let health = Health::for_owner(
            deps.repository.clone(),
            sweep,
            claims_ok,
            deps.watermark.clone(),
            signals.clone(),
            deps.load.clone(),
            config.clone(),
            deps.clock.clone(),
            parser_memory.clone(),
        );
        Arc::new(Self {
            config,
            clock: deps.clock,
            refresh,
            check_loop,
            delivery_loop,
            housekeeping,
            health,
            signals,
            parser_memory,
            readiness_port: Mutex::new(None),
        })
    }

    /// Every supervised loop, by name.
    pub fn loops(self: &Arc<Self>) -> Vec<(&'static str, LoopFuture)> {
        vec![
            ("roster", self.clone().run_refresh().boxed()),
            ("checks", self.check_loop.clone().run().boxed()),
            ("check_leases", self.check_loop.clone().renewals().boxed()),
            ("deliveries", self.delivery_loop.clone().run().boxed()),
            (
                "delivery_leases",
                self.delivery_loop.clone().renewals().boxed(),
            ),
            ("cleanup", self.housekeeping.clone().run().boxed()),
            ("heartbeat", self.health.clone().heartbeats().boxed()),
            ("health", self.health.clone().sweeps().boxed()),
        ]
    }

    pub(super) async fn run_refresh(self: Arc<Self>) {
        let mut backoff = DependencyBackoff::new();
        loop {
            let delay = self
                .refresh
                .refresh_once(&mut backoff, self.config.roster_refresh_seconds)
                .await;
            self.check_loop.wake();
            self.delivery_loop.wake();
            self.clock.sleep(delay).await;
        }
    }
}
