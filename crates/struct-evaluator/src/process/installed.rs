//! The evaluator's process on one installation, on its own: [`build`] opens the installation's
//! store once, on the configured schema, and builds the control statements, the checks and the
//! sender on what that store opened.

use std::collections::BTreeMap;

use struct_monitor_evaluator::postgres::InstalledControl;

use crate::delivery::cards::{ChartSeries, Charts};
use crate::delivery::units::MetricUnits;

include!("shared.rs");

/// The evaluator, built on what `settings` name and connected to ClickHouse, sending through
/// `notifier`; refused when it can't run. Its alert cards read nothing from the rest of the
/// installation ([`CardSources::default`]): [`build_with`] gives them what they read.
pub async fn build(
    settings: &Settings,
    notifier: struct_notify::Notifier,
) -> Result<BuiltEvaluator, String> {
    build_with(settings, notifier, CardSources::default()).await
}

/// What the alert card reads from the rest of the installation. [`Default`] reads nothing: cards
/// have no chart, and a template monitor's alert is the plain message.
#[derive(Default)]
pub struct CardSources {
    /// Where an A card's chart reads its series, and a roll-up card its groups'; with none, cards
    /// have no chart, and a roll-up card is worded without its groups' series.
    pub series: Option<Arc<dyn ChartSeries>>,
    /// The display name of each template the installation offers, by its id: a template
    /// monitor's card is worded with it.
    pub template_names: BTreeMap<String, String>,
    /// Where a card reads the units of its metrics; with none, it shows its values without one.
    pub units: Option<Arc<dyn MetricUnits>>,
}

/// [`build`], with the alert card reading `sources`: its chart read from `sources.series` and drawn
/// in the font `STRUCT_SLACK_CHART_FONT` names, and a template monitor's card worded with its
/// template's name. Without a series source, or when the font can't be loaded (said once, here),
/// cards have no chart.
pub async fn build_with(
    settings: &Settings,
    notifier: struct_notify::Notifier,
    sources: CardSources,
) -> Result<BuiltEvaluator, String> {
    let CardSources {
        series,
        template_names,
        units,
    } = sources;
    let (config, scope) = configured_scope(settings);
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
    let signals = Signals::new(None, config.replica.clone());
    if settings.kafka_brokers.is_some() {
        tracing::warn!(
            "struct_evaluator.kafka_lag_not_read: STRUCT_KAFKA_BROKERS is set, but this build doesn't read \
             Kafka's consumer lag yet; checks assume {} s of lag",
            settings.assumed_lag_seconds
        );
    }
    let watermark = Arc::new(TelemetryWatermarkService::new(
        Arc::new(UnreadableConsumerLag),
        clock.clone(),
        settings.assumed_lag_seconds,
    )?);
    let options = struct_monitors_postgres::connect_options(&settings.postgres_url)
        .map_err(|error| format!("STRUCT_POSTGRES_URL: {error}"))?
        .application_name(&config.replica);
    let pool = |size: u32| {
        PgPoolOptions::new()
            .max_connections(size)
            .min_connections(0)
            .acquire_timeout(Duration::from_secs(POOL_TIMEOUT_SECONDS))
            .connect_lazy_with(options.clone())
    };
    let work = pool(settings.postgres_connections);
    let control = pool(CONTROL_CONNECTIONS);
    let load = Arc::new(PostgresLoad::new());
    for (name, watched) in [("work", work.clone()), ("control", control.clone())] {
        load.watch(name, Box::new(move || Some(exec::checked_out(&watched))));
    }
    let check_signals = Arc::new(CheckSignals {
        signals: signals.clone(),
    });
    let store = Arc::new(
        PgStore::open_installed(work.clone(), &settings.schema)?
            .with_signals(check_signals.clone())
            .with_meter(Arc::new(exec::Meter {
                load: Some(load.clone()),
                pool: "work",
            })),
    );
    let repository = Arc::new(InstalledControl::open(
        control,
        store.clone(),
        &config.pipeline,
        load.clone(),
    )?);
    let clickhouse = struct_monitor_evaluator::clickhouse::Settings {
        host: settings.clickhouse.host.clone(),
        port: settings.clickhouse.port,
        database: settings.clickhouse.database.clone(),
        username: settings.clickhouse.user.clone(),
        password: settings.clickhouse.password.clone(),
        login: Login::Shared,
        secure: settings.clickhouse.secure,
    };
    let authorities = clickhouse_authorities(settings)?;
    let reader = Arc::new(
        Reader::connect_trusting(
            clickhouse,
            Admission::monitor(),
            authorities.certificates(),
            scope,
        )
        .await
        .map_err(|error| format!("ClickHouse: {error}"))?,
    );
    let parser = struct_ql::TextParser::shared();
    // Struct holds no named set's members (`IN catalog('<name>')`): a check of a condition that
    // reads one fails, saying so, and band training leaves such a filter out.
    let checks = Arc::new(JoinedChecks::new(
        store.clone(),
        reader.clone(),
        parser.clone(),
        clock.clone(),
        check_signals,
        &config,
        None,
        settings.clickhouse.database.clone(),
    ));
    let schema = struct_store::Schema::new(store.catalog().schema())
        .map_err(|error| format!("STRUCT_POSTGRES_SCHEMA: {error}"))?;
    let band_store = Arc::new(struct_store::PgBandTrainingStore::new(
        work.clone(),
        schema.clone(),
    ));
    let band_trainer = Arc::new(BandTrainer::new(
        band_store,
        reader,
        parser,
        clock.clone(),
        BandTrainingConfig::new(
            settings.clickhouse.database.clone(),
            Duration::from_secs_f64(settings.band_training_interval_seconds),
        ),
    ));
    let mut sender = NativeSender::new(work, &schema, notifier, settings.web_url.clone())
        .with_template_names(template_names);
    if let Some(series) = &series {
        sender = sender.with_series(series.clone());
    }
    if let Some(units) = units {
        sender = sender.with_units_from(units);
    }
    match series {
        Some(series) => match struct_alerts_png::Font::load(&settings.slack_chart_font) {
            Ok(font) => sender = sender.with_charts(Charts::new(font, series)),
            Err(error) => tracing::warn!(
                "struct_evaluator.no_card_charts: alert cards have no chart, since the chart font \
                 couldn't be loaded ({error}); STRUCT_SLACK_CHART_FONT names it"
            ),
        },
        None => tracing::info!(
            "struct_evaluator.no_card_charts: alert cards have no chart, since this evaluator has \
             no series to draw them from"
        ),
    }
    let sender = Arc::new(sender);
    let clicks = crate::delivery::clicks::CardClicks::new(sender.clone());
    let parts = Parts {
        schema: schema.name().to_owned(),
        repository,
        runner: checks.clone(),
        sender,
        watermark,
        metrics: None,
        load,
        clock,
    };
    let evaluator = parts.into_evaluator(config);
    checks.connect_delivery_loop(&evaluator.delivery_loop);
    Ok(BuiltEvaluator {
        evaluator,
        band_trainer,
        clicks,
    })
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
