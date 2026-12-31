//! The delivery queue's sender uses the schema opened by the installation's store.

include!("shared.rs");

impl NativeSender {
    /// The sender for the tables in `schema`, reading on `pool`.
    pub fn new(
        pool: PgPool,
        schema: &struct_store::Schema,
        notifier: Notifier,
        web_url: Option<String>,
    ) -> NativeSender {
        NativeSender {
            pool,
            schema: schema.quoted(),
            notifier,
            web_url,
            clock: std::sync::Arc::new(Utc::now),
            parser: TextParser::new(),
            charts: None,
            series: None,
            template_names: std::sync::Arc::new(BTreeMap::new()),
            units: None,
        }
    }

    /// The same sender, wording a template monitor's alert card with its template's display name
    /// from `names` (each template's id and display name).
    pub fn with_template_names(mut self, names: BTreeMap<String, String>) -> NativeSender {
        self.template_names = std::sync::Arc::new(names);
        self
    }

    /// The same sender, showing an alert card's values in the units `units` gives its metrics.
    pub fn with_units_from(
        mut self,
        units: std::sync::Arc<dyn units::MetricUnits>,
    ) -> NativeSender {
        self.units = Some(units);
        self
    }

    /// The same sender, reading a roll-up card's groups from `series`.
    pub fn with_series(mut self, series: std::sync::Arc<dyn cards::ChartSeries>) -> NativeSender {
        self.series = Some(series);
        self
    }

    /// The same sender, drawing the alert card's chart with `charts`.
    pub fn with_charts(mut self, charts: cards::Charts) -> NativeSender {
        self.charts = Some(std::sync::Arc::new(charts));
        self
    }

    /// The same sender, with the alert card's operations started at `clock`'s times, and its
    /// leases taken by them: for a test that replays a card's life at its recorded times.
    pub fn with_clock(mut self, clock: Clock) -> NativeSender {
        self.clock = clock;
        self
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
