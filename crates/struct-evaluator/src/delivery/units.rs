//! The unit each metric of an alert card was sent with, which the card's values are shown in, as the
//! hosted card shows them: read from the installation's metric catalog before the card is worded.

use std::time::Duration;

use futures::future::BoxFuture;
use struct_alerts::cards::Facts;
pub use struct_alerts::seams::MetricDisplay;
use struct_alerts::shared::condition_of;
pub use struct_ql::contract::Monitor;
use struct_ql::parser::TextParser;

use super::NativeSender;

/// How long the catalog may take before the card goes without it (Python's
/// `METRIC_DISPLAY_BUDGET_SECONDS`).
const UNITS_WAIT: Duration = Duration::from_secs(2);

/// Where a card reads the units of its metrics: the installation's metric catalog, as the API's
/// monitor preview reads it for its card.
pub trait MetricUnits: Send + Sync {
    /// What the catalog says of the metrics `condition`'s queries read, or why it wasn't read.
    fn read(&self, condition: &Monitor) -> BoxFuture<'static, Result<MetricDisplay, String>>;
}

impl NativeSender {
    /// `facts`, with what the metric catalog says of the metrics the monitor's condition reads. The
    /// catalog has [`UNITS_WAIT`], and no longer than `within`; one that fails or takes longer never
    /// holds the card back, which then shows its values plain.
    pub(super) async fn with_units(&self, mut facts: Facts, within: Duration) -> Facts {
        let within = within.min(UNITS_WAIT);
        let parser: &TextParser = &self.parser;
        let Some(units) = self.units.as_ref().filter(|_| !within.is_zero()) else {
            return facts;
        };
        let condition = match condition_of(&facts.monitor.source, parser) {
            Some(Some(condition)) if condition.queries.iter().any(|q| q.metric.is_some()) => {
                condition
            }
            _ => return facts,
        };
        let why = match tokio::time::timeout(within, units.read(&condition)).await {
            Ok(Ok(display)) => {
                facts.metric_display = display;
                return facts;
            }
            Ok(Err(why)) => why,
            Err(_) => format!("it took more than {} s", within.as_secs_f64()),
        };
        tracing::warn!(
            firing = %facts.firing.id,
            "the metric catalog wasn't read, so the alert card shows its values without a unit: {why}"
        );
        facts
    }
}
