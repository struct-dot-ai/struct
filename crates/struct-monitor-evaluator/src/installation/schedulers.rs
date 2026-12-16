use std::sync::Arc;

use super::Refresh;
use crate::check::CheckRunner;
use crate::check_loop::CheckLoop;
use crate::clock::Clock;
use crate::config::EvaluatorConfig;
use crate::delivery::DeliverySender;
use crate::delivery_loop::DeliveryLoop;
use crate::repository::EvaluatorRepository;
use crate::signals::Signals;
use crate::watermark::Watermark;

pub(super) struct Inputs<'a, R> {
    pub(super) schema: String,
    pub(super) repository: &'a Arc<R>,
    pub(super) sender: Arc<dyn DeliverySender>,
    pub(super) runner: Arc<dyn CheckRunner>,
    pub(super) watermark: &'a Arc<dyn Watermark>,
    pub(super) clock: &'a Arc<dyn Clock>,
}

impl<R: EvaluatorRepository + 'static> Inputs<'_, R> {
    pub(super) fn build(
        self,
        config: &Arc<EvaluatorConfig>,
        signals: &Signals,
    ) -> (Arc<Refresh>, Arc<DeliveryLoop>, Arc<CheckLoop>) {
        let refresh = Refresh::new(self.schema, self.clock.clone(), config.words);
        let delivery_loop = DeliveryLoop::for_owner(
            self.repository.clone(),
            self.sender,
            refresh.clone(),
            config.clone(),
            self.clock.clone(),
            signals.clone(),
        );
        let check_loop = CheckLoop::for_owner(
            self.repository.clone(),
            self.runner,
            refresh.clone(),
            self.watermark.clone(),
            config.clone(),
            self.clock.clone(),
            signals.clone(),
            refresh.clone(),
            None,
        );
        (refresh, delivery_loop, check_loop)
    }
}
