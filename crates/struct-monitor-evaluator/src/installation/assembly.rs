use std::sync::Arc;

use super::{schedulers, Refresh};
use crate::app::{LoopInputs, MonitorEvaluator};
use crate::check::CheckRunner;
use crate::check_loop::CheckLoop;
use crate::clock::Clock;
use crate::config::EvaluatorConfig;
use crate::delivery::DeliverySender;
use crate::housekeeping::CleanupSteps;
use crate::repository::EvaluatorRepository;
use crate::signals::{MetricsSink, PostgresLoad, Signals};
use crate::watermark::Watermark;

pub type Evaluator = MonitorEvaluator<CheckLoop, Arc<Refresh>>;

pub(crate) struct Assembly<R> {
    pub(crate) schema: String,
    pub(crate) repository: Arc<R>,
    pub(crate) runner: Arc<dyn CheckRunner>,
    pub(crate) sender: Arc<dyn DeliverySender>,
    pub(crate) watermark: Arc<dyn Watermark>,
    pub(crate) metrics: Option<Arc<dyn MetricsSink>>,
    pub(crate) load: Arc<PostgresLoad>,
    pub(crate) clock: Arc<dyn Clock>,
}

impl<R: EvaluatorRepository + CleanupSteps + 'static> Assembly<R> {
    pub(crate) fn into_evaluator(self, config: EvaluatorConfig) -> Arc<Evaluator> {
        let config = Arc::new(config);
        let signals = Signals::new(self.metrics, config.replica.clone()).with_words(config.words);
        let (refresh, delivery_loop, check_loop) = schedulers::Inputs {
            schema: self.schema,
            repository: &self.repository,
            sender: self.sender,
            runner: self.runner,
            watermark: &self.watermark,
            clock: &self.clock,
        }
        .build(&config, &signals);
        let inputs = LoopInputs {
            repository: self.repository.clone(),
            cleanup: self.repository,
            watermark: self.watermark,
            heartbeats: None,
            load: self.load,
            clock: self.clock,
            refresh: refresh.clone(),
        };
        Evaluator::assemble(
            inputs,
            config,
            signals,
            refresh.clone(),
            check_loop,
            delivery_loop,
            refresh,
        )
    }
}
