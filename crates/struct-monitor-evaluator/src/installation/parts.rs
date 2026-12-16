impl<C> Parts<C>
where
    PgControl<C>:
        crate::repository::EvaluatorRepository + crate::housekeeping::CleanupSteps + 'static,
{
    pub fn into_evaluator(self, config: EvaluatorConfig) -> Arc<Evaluator> {
        Assembly {
            schema: self.schema,
            repository: self.repository,
            runner: self.runner,
            sender: self.sender,
            watermark: self.watermark,
            metrics: self.metrics,
            load: self.load,
            clock: self.clock,
        }
        .into_evaluator(config)
    }
}
