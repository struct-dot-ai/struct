//! Metric scrapes: an installation's stored Prometheus and OpenMetrics endpoints, each fetched
//! once a minute and stored as OTLP metrics with the scrape's own `up` series.
//!
//! - [`presets`]: the managed services whose URL and sign-in are known, and an endpoint's checks.
//! - [`fetch`]: one bounded GET through the outbound guard for scrapes.
//! - [`text`]: the Prometheus text and OpenMetrics text parser.
//! - [`otlp`]: the families as OTLP requests, as the collector's Prometheus receiver sends them.
//! - [`store`]: where endpoints are kept, [`seal`]: their sealed sign-ins, [`writer`]: where
//!   points go.
//! - [`scrape`]: adding, testing and changing endpoints, and the minute's scrape of them all.
//!
//! The library holds no tenancy, schedule or database: an installation (or a hosted workspace)
//! gives it a store, a sealer, a writer and a fetcher, and calls [`scrape::Scrapes::scrape_all`]
//! every [`scrape::INTERVAL`].

pub mod fetch;
pub mod otlp;
pub mod presets;
pub mod scrape;
pub mod seal;
pub mod store;
pub mod text;
pub mod writer;

pub use scrape::Scrapes;
