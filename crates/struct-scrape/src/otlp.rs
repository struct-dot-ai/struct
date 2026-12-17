//! A scrape as OTLP metric requests, the way the collector's Prometheus receiver would send it.
//!
//! - A gauge, an untyped metric, an info, a stateset or a gauge histogram's samples are gauges.
//! - A counter is a cumulative, monotonic sum.
//! - A classic histogram is a cumulative histogram with explicit bucket bounds.
//! - A summary is an OTLP summary. It is stored, and monitors can't read it yet.
//!
//! A point is built only from samples that keep its type's rules, or the scrape fails whole
//! ([`NotStorable`], the same failure as an unreadable body): a counter is not below zero, an
//! info is 1 and a stateset 0 or 1; a histogram's bounds strictly increase, its bucket counts are
//! whole numbers that never go down, its `+Inf` bucket is its count, and it has no sample but its
//! buckets, sum, count and creation time; a summary's count is a whole number, its quantiles lie
//! in [0, 1] and are each given once, and its sum and count carry no `quantile` label. A value
//! that is not a finite number is left out of a gauge or a sum.
//!
//! Every scrape also writes three series of its own: `scrape_duration_seconds`,
//! `scrape_samples_scraped` and `up` (1 when the scrape was read, 0 when it failed), the names
//! Prometheus gives them. `up` is the last point of the scrape's last request however the points
//! are split, so with requests written in order and stopped at the first that fails, a stored
//! `up` of 1 means the whole scrape was stored. An endpoint's own family with one of those names
//! is stored with Prometheus's `exported_` prefix ([`stored_families`]).

use std::collections::{HashMap, HashSet};
use std::fmt;

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{any_value, AnyValue, InstrumentationScope, KeyValue};
use opentelemetry_proto::tonic::metrics::v1::{
    metric, number_data_point, summary_data_point::ValueAtQuantile, AggregationTemporality, Gauge,
    Histogram, HistogramDataPoint, Metric, NumberDataPoint, ResourceMetrics, ScopeMetrics, Sum,
    Summary, SummaryDataPoint,
};
use opentelemetry_proto::tonic::resource::v1::Resource;
use prost::Message;
use url::Url;

use crate::text::{parse_number, Family, Labels, Sample};

/// The instrumentation scope of every scraped point.
pub const SCOPE_NAME: &str = "struct.metric_scrape";
/// What marks a point as written by a scrape: the resource's `struct.bridge`.
pub const BRIDGE: &str = "metric_scrape";
/// The most data points one request holds.
pub const POINTS_PER_REQUEST: usize = 2000;
/// The largest request, as ingest takes one: 4 MiB.
pub const MAX_REQUEST_BYTES: usize = 4 * 1024 * 1024;
/// The series every scrape writes about itself.
pub const SCRAPE_SERIES: [&str; 3] = ["up", "scrape_duration_seconds", "scrape_samples_scraped"];
const EXPORTED: &str = "exported_";
/// 2^64: a count must be below it.
const COUNT_LIMIT: f64 = 18_446_744_073_709_551_616.0;

/// A scrape that reads but breaks the rules of what it would be stored as. The text names the
/// line and what is wrong, never the line itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotStorable(pub String);

impl fmt::Display for NotStorable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NotStorable {}

fn refuse<T>(text: String) -> Result<T, NotStorable> {
    Err(NotStorable(text))
}

/// Whether a count is a whole number a point can hold.
fn whole(value: f64) -> bool {
    value.is_finite() && (0.0..COUNT_LIMIT).contains(&value) && value.fract() == 0.0
}

/// The families as they are stored: a family that is, or holds a sample, named like one of the
/// scrape's own series gets the `exported_` prefix on its name and every sample's, once more for
/// each time the prefixed name is taken too. Every other family is kept as it is.
pub fn stored_families(families: &[Family]) -> Vec<Family> {
    let own: HashSet<&str> = SCRAPE_SERIES.into_iter().collect();
    let mut taken: HashSet<String> = own.iter().map(|name| name.to_string()).collect();
    for family in families {
        taken.insert(family.name.clone());
        taken.extend(family.samples.iter().map(|sample| sample.name.clone()));
    }
    let mut stored = Vec::with_capacity(families.len());
    for family in families {
        let mut names: Vec<&str> = vec![family.name.as_str()];
        names.extend(family.samples.iter().map(|sample| sample.name.as_str()));
        if !names.iter().any(|name| own.contains(name)) {
            stored.push(family.clone());
            continue;
        }
        let mut prefix = EXPORTED.to_owned();
        while names
            .iter()
            .any(|name| taken.contains(&format!("{prefix}{name}")))
        {
            prefix = format!("{EXPORTED}{prefix}");
        }
        taken.extend(names.iter().map(|name| format!("{prefix}{name}")));
        let mut renamed = family.clone();
        renamed.name = format!("{prefix}{}", family.name);
        for sample in &mut renamed.samples {
            sample.name = format!("{prefix}{}", sample.name);
        }
        stored.push(renamed);
    }
    stored
}

/// What makes an endpoint's series one resource, stable across scrapes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointIdentity {
    pub endpoint_id: String,
    pub name: String,
    pub url: String,
    pub preset: Option<String>,
}

impl EndpointIdentity {
    /// The resource's attributes, sorted by key.
    pub fn resource(&self) -> Vec<(String, String)> {
        let parsed = Url::parse(&self.url).ok();
        let scheme = parsed
            .as_ref()
            .map(|url| url.scheme().to_owned())
            .unwrap_or_default();
        let host = parsed
            .as_ref()
            .and_then(|url| {
                url.host_str()
                    .map(|host| host.trim_matches(['[', ']']).to_owned())
            })
            .unwrap_or_default();
        let port = parsed
            .as_ref()
            .and_then(Url::port_or_known_default)
            .unwrap_or(if scheme == "https" { 443 } else { 80 });
        let mut attributes = vec![
            ("server.address".to_owned(), host.clone()),
            ("server.port".to_owned(), port.to_string()),
            ("service.instance.id".to_owned(), format!("{host}:{port}")),
            ("service.name".to_owned(), self.name.clone()),
            ("struct.bridge".to_owned(), BRIDGE.to_owned()),
            (
                "struct.scrape.endpoint_id".to_owned(),
                self.endpoint_id.clone(),
            ),
            ("url.scheme".to_owned(), scheme),
        ];
        if let Some(preset) = self.preset.as_deref().filter(|preset| !preset.is_empty()) {
            attributes.push(("struct.scrape.preset".to_owned(), preset.to_owned()));
        }
        attributes.sort();
        attributes
    }
}

fn attributes(pairs: &[(String, String)]) -> Vec<KeyValue> {
    pairs
        .iter()
        .map(|(key, value)| KeyValue {
            key: key.clone(),
            value: Some(AnyValue {
                value: Some(any_value::Value::StringValue(value.clone())),
            }),
            ..Default::default()
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Kind {
    Gauge,
    Sum,
    Histogram,
    Summary,
}

#[derive(Debug, Clone)]
enum Point {
    Number(NumberDataPoint),
    Histogram(HistogramDataPoint),
    Summary(SummaryDataPoint),
}

#[derive(Debug, Clone)]
struct Entry {
    name: String,
    kind: Kind,
    unit: String,
    description: String,
    point: Point,
}

fn nanos(sample: &Sample, scraped_at_ns: u64) -> u64 {
    sample
        .timestamp_ns
        .map(|stamp| stamp as u64)
        .unwrap_or(scraped_at_ns)
}

fn without(labels: &Labels, name: &str) -> Labels {
    labels
        .iter()
        .filter(|(key, _)| key != name)
        .cloned()
        .collect()
}

fn label<'a>(labels: &'a Labels, name: &str) -> Option<&'a str> {
    labels
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn entry(family: &Family, name: &str, kind: Kind, point: Point) -> Entry {
    Entry {
        name: name.to_owned(),
        kind,
        unit: family.unit.clone(),
        description: family.help.clone(),
        point,
    }
}

fn numbers(family: &Family, kind: Kind, scraped_at_ns: u64) -> Result<Vec<Entry>, NotStorable> {
    let created = format!("{}_created", family.name);
    let mut points = Vec::new();
    for sample in &family.samples {
        if family.kind == "counter" && sample.name == created {
            continue;
        }
        if family.kind == "counter" && sample.value < 0.0 {
            return refuse(format!("line {}: a counter below zero", sample.line));
        }
        if (family.kind == "info" && sample.value != 1.0)
            || (family.kind == "stateset" && sample.value != 0.0 && sample.value != 1.0)
        {
            return refuse(format!(
                "line {}: a value its metric type does not have",
                sample.line
            ));
        }
        if !sample.value.is_finite() {
            continue;
        }
        points.push(entry(
            family,
            &sample.name,
            kind,
            Point::Number(NumberDataPoint {
                attributes: attributes(&sample.labels),
                time_unix_nano: nanos(sample, scraped_at_ns),
                value: Some(number_data_point::Value::AsDouble(sample.value)),
                ..Default::default()
            }),
        ));
    }
    Ok(points)
}

/// The number in a bucket's `le` or a quantile's `quantile` label.
fn bound(sample: &Sample, name: &str) -> Result<f64, NotStorable> {
    match label(&sample.labels, name).and_then(parse_number) {
        Some(number) if !number.is_nan() => Ok(number),
        _ => refuse(format!(
            "line {}: a {name} label that is missing or not a number",
            sample.line
        )),
    }
}

fn histograms(family: &Family, scraped_at_ns: u64) -> Result<Vec<Entry>, NotStorable> {
    let bucket = format!("{}_bucket", family.name);
    let sum = format!("{}_sum", family.name);
    let count = format!("{}_count", family.name);
    let created = format!("{}_created", family.name);
    let mut order: Vec<Labels> = Vec::new();
    let mut buckets: HashMap<Labels, Vec<(f64, f64, &Sample)>> = HashMap::new();
    let mut sums: HashMap<Labels, f64> = HashMap::new();
    let mut counts: Vec<(Labels, &Sample)> = Vec::new();
    for sample in &family.samples {
        if sample.name == bucket {
            let labels = without(&sample.labels, "le");
            let upper = bound(sample, "le")?;
            if !buckets.contains_key(&labels) {
                order.push(labels.clone());
            }
            buckets
                .entry(labels)
                .or_default()
                .push((upper, sample.value, sample));
        } else if sample.name == sum {
            sums.insert(sample.labels.clone(), sample.value);
        } else if sample.name == count {
            match counts
                .iter_mut()
                .find(|(labels, _)| *labels == sample.labels)
            {
                Some(found) => found.1 = sample,
                None => counts.push((sample.labels.clone(), sample)),
            }
        } else if sample.name != created {
            return refuse(format!(
                "line {}: a sample a histogram does not have",
                sample.line
            ));
        }
    }
    for (labels, sample) in &counts {
        if !buckets.contains_key(labels) {
            return refuse(format!(
                "line {}: a histogram count with no buckets",
                sample.line
            ));
        }
    }
    if sums.keys().any(|labels| !buckets.contains_key(labels)) {
        return refuse("a histogram sum with no buckets".into());
    }
    let mut points = Vec::new();
    for labels in order {
        let mut found = buckets.remove(&labels).unwrap_or_default();
        found.sort_by(|a, b| a.0.total_cmp(&b.0));
        for pair in found.windows(2) {
            let ((earlier, before, _), (later, after, sample)) = (pair[0], pair[1]);
            if later == earlier {
                return refuse(format!(
                    "line {}: a histogram bucket bound given twice",
                    sample.line
                ));
            }
            if after < before {
                return refuse(format!(
                    "line {}: histogram buckets that go down",
                    sample.line
                ));
            }
        }
        for (upper, value, sample) in &found {
            if *upper == f64::NEG_INFINITY {
                return refuse(format!(
                    "line {}: a histogram bucket bound of -Inf",
                    sample.line
                ));
            }
            if !whole(*value) {
                return refuse(format!(
                    "line {}: a histogram bucket that is not a whole count",
                    sample.line
                ));
            }
        }
        let mut cumulative: Vec<f64> = found.iter().map(|(_, value, _)| *value).collect();
        let counted = counts
            .iter()
            .find(|(key, _)| *key == labels)
            .map(|(_, sample)| *sample);
        if let Some(counted) = counted {
            if !whole(counted.value) {
                return refuse(format!(
                    "line {}: a histogram count that is not a whole count",
                    counted.line
                ));
            }
        }
        let (last_bound, last_value, last_sample) = *found.last().expect("a histogram has buckets");
        if last_bound == f64::INFINITY {
            if let Some(counted) = counted {
                if counted.value != last_value {
                    return refuse(format!(
                        "line {}: a histogram count that is not its +Inf bucket",
                        counted.line
                    ));
                }
            }
        } else {
            match counted {
                None => {
                    return refuse(format!(
                        "line {}: a histogram with neither a +Inf bucket nor a count",
                        last_sample.line
                    ))
                }
                Some(counted) if counted.value < last_value => {
                    return refuse(format!(
                        "line {}: a histogram count below its last bucket",
                        counted.line
                    ))
                }
                Some(counted) => cumulative.push(counted.value),
            }
        }
        let bounds: Vec<f64> = found
            .iter()
            .map(|(upper, _, _)| *upper)
            .filter(|upper| upper.is_finite())
            .collect();
        let mut per_bucket = vec![cumulative[0] as u64];
        for pair in cumulative.windows(2) {
            per_bucket.push((pair[1] - pair[0]) as u64);
        }
        let total = *cumulative.last().unwrap_or(&0.0);
        let point = HistogramDataPoint {
            attributes: attributes(&labels),
            time_unix_nano: nanos(last_sample, scraped_at_ns),
            count: total as u64,
            sum: sums.get(&labels).copied().filter(|sum| sum.is_finite()),
            bucket_counts: per_bucket,
            explicit_bounds: bounds,
            ..Default::default()
        };
        points.push(entry(
            family,
            &family.name,
            Kind::Histogram,
            Point::Histogram(point),
        ));
    }
    Ok(points)
}

fn summaries(family: &Family, scraped_at_ns: u64) -> Result<Vec<Entry>, NotStorable> {
    let sum = format!("{}_sum", family.name);
    let count = format!("{}_count", family.name);
    let mut order: Vec<Labels> = Vec::new();
    let mut series: HashMap<Labels, SummaryDataPoint> = HashMap::new();
    let mut quantiles: HashMap<Labels, Vec<(f64, f64, &Sample)>> = HashMap::new();
    let mut point = |labels: &Labels, sample: &Sample| {
        if !series.contains_key(labels) {
            order.push(labels.clone());
            series.insert(
                labels.clone(),
                SummaryDataPoint {
                    attributes: attributes(labels),
                    time_unix_nano: nanos(sample, scraped_at_ns),
                    ..Default::default()
                },
            );
        }
    };
    let mut sums: Vec<(Labels, f64)> = Vec::new();
    let mut counts: Vec<(Labels, u64)> = Vec::new();
    for sample in &family.samples {
        let is_sum = sample.name == sum;
        let is_count = sample.name == count;
        if (is_sum || is_count) && label(&sample.labels, "quantile").is_some() {
            return refuse(format!(
                "line {}: a summary's sum or count with a quantile label",
                sample.line
            ));
        }
        if is_sum {
            if sample.value.is_finite() {
                point(&sample.labels, sample);
                sums.push((sample.labels.clone(), sample.value));
            }
        } else if is_count {
            if !whole(sample.value) {
                return refuse(format!(
                    "line {}: a summary count that is not a whole count",
                    sample.line
                ));
            }
            point(&sample.labels, sample);
            counts.push((sample.labels.clone(), sample.value as u64));
        } else if sample.name == family.name {
            let rank = bound(sample, "quantile")?;
            if !(0.0..=1.0).contains(&rank) {
                return refuse(format!("line {}: a quantile outside 0 to 1", sample.line));
            }
            let labels = without(&sample.labels, "quantile");
            point(&labels, sample);
            quantiles
                .entry(labels)
                .or_default()
                .push((rank, sample.value, sample));
        }
    }
    for (labels, value) in sums {
        if let Some(found) = series.get_mut(&labels) {
            found.sum = value;
        }
    }
    for (labels, value) in counts {
        if let Some(found) = series.get_mut(&labels) {
            found.count = value;
        }
    }
    for (labels, mut found) in quantiles {
        found.sort_by(|a, b| a.0.total_cmp(&b.0));
        for pair in found.windows(2) {
            if pair[0].0 == pair[1].0 {
                return refuse(format!("line {}: a quantile given twice", pair[1].2.line));
            }
        }
        if let Some(point) = series.get_mut(&labels) {
            for (rank, value, _) in found {
                if value.is_finite() {
                    point.quantile_values.push(ValueAtQuantile {
                        quantile: rank,
                        value,
                    });
                }
            }
        }
    }
    Ok(order
        .into_iter()
        .filter_map(|labels| series.remove(&labels))
        .map(|point| entry(family, &family.name, Kind::Summary, Point::Summary(point)))
        .collect())
}

fn entries(families: &[Family], scraped_at_ns: u64) -> Result<Vec<Entry>, NotStorable> {
    let mut points = Vec::new();
    for family in families {
        points.extend(match family.kind.as_str() {
            "counter" => numbers(family, Kind::Sum, scraped_at_ns)?,
            "histogram" => histograms(family, scraped_at_ns)?,
            "summary" => summaries(family, scraped_at_ns)?,
            _ => numbers(family, Kind::Gauge, scraped_at_ns)?,
        });
    }
    Ok(points)
}

fn request(resource: &[(String, String)], points: &[Entry]) -> ExportMetricsServiceRequest {
    let cumulative = AggregationTemporality::Cumulative as i32;
    let mut order: Vec<(String, Kind)> = Vec::new();
    let mut metrics: HashMap<(String, Kind), Metric> = HashMap::new();
    for entry in points {
        let key = (entry.name.clone(), entry.kind);
        let metric = metrics.entry(key.clone()).or_insert_with(|| {
            order.push(key.clone());
            Metric {
                name: entry.name.clone(),
                description: entry.description.clone(),
                unit: entry.unit.clone(),
                data: Some(match entry.kind {
                    Kind::Gauge => metric::Data::Gauge(Gauge::default()),
                    Kind::Sum => metric::Data::Sum(Sum {
                        aggregation_temporality: cumulative,
                        is_monotonic: true,
                        ..Default::default()
                    }),
                    Kind::Histogram => metric::Data::Histogram(Histogram {
                        aggregation_temporality: cumulative,
                        ..Default::default()
                    }),
                    Kind::Summary => metric::Data::Summary(Summary::default()),
                }),
                ..Default::default()
            }
        });
        match (&mut metric.data, &entry.point) {
            (Some(metric::Data::Gauge(gauge)), Point::Number(point)) => {
                gauge.data_points.push(point.clone())
            }
            (Some(metric::Data::Sum(sum)), Point::Number(point)) => {
                sum.data_points.push(point.clone())
            }
            (Some(metric::Data::Histogram(histogram)), Point::Histogram(point)) => {
                histogram.data_points.push(point.clone())
            }
            (Some(metric::Data::Summary(summary)), Point::Summary(point)) => {
                summary.data_points.push(point.clone())
            }
            _ => {}
        }
    }
    ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: Some(Resource {
                attributes: attributes(resource),
                ..Default::default()
            }),
            scope_metrics: vec![ScopeMetrics {
                scope: Some(InstrumentationScope {
                    name: SCOPE_NAME.into(),
                    ..Default::default()
                }),
                metrics: order
                    .into_iter()
                    .filter_map(|key| metrics.remove(&key))
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        }],
    }
}

/// What one scrape of one endpoint stores.
#[derive(Debug, Clone)]
pub struct ScrapeOutcome<'a> {
    /// Whether the scrape was read.
    pub up: bool,
    pub duration_seconds: f64,
    /// Samples the endpoint returned.
    pub samples: usize,
    pub scraped_at_ns: u64,
    pub families: &'a [Family],
}

/// Serialized requests for one scrape of one endpoint, and how many data points they hold, with
/// at most [`POINTS_PER_REQUEST`] points and `max_bytes` each.
pub fn scrape_requests(
    identity: &EndpointIdentity,
    outcome: &ScrapeOutcome<'_>,
    points_per_request: usize,
    max_bytes: usize,
) -> Result<(Vec<Vec<u8>>, usize), NotStorable> {
    let families = stored_families(outcome.families);
    let mut points = entries(&families, outcome.scraped_at_ns)?;
    let own = [
        (
            "scrape_duration_seconds",
            "s",
            "How long the scrape took.",
            outcome.duration_seconds,
        ),
        (
            "scrape_samples_scraped",
            "{sample}",
            "Samples the endpoint returned.",
            outcome.samples as f64,
        ),
        (
            "up",
            "1",
            "1 when the last scrape of this endpoint was read, 0 when it failed.",
            if outcome.up { 1.0 } else { 0.0 },
        ),
    ];
    for (name, unit, description, value) in own {
        points.push(Entry {
            name: name.into(),
            kind: Kind::Gauge,
            unit: unit.into(),
            description: description.into(),
            point: Point::Number(NumberDataPoint {
                time_unix_nano: outcome.scraped_at_ns,
                value: Some(number_data_point::Value::AsDouble(value)),
                ..Default::default()
            }),
        });
    }
    let resource = identity.resource();
    let total = points.len();
    let step = points_per_request.max(1);
    let mut pending: Vec<&[Entry]> = points.chunks(step).collect();
    pending.reverse();
    let mut bodies = Vec::new();
    while let Some(chunk) = pending.pop() {
        let body = request(&resource, chunk).encode_to_vec();
        if body.len() > max_bytes && chunk.len() > 1 {
            let (first, second) = chunk.split_at(chunk.len() / 2);
            pending.push(second);
            pending.push(first);
            continue;
        }
        if body.len() > max_bytes {
            return refuse(format!(
                "one data point is larger than the {} MiB a request may hold",
                max_bytes / (1024 * 1024)
            ));
        }
        bodies.push(body);
    }
    Ok((bodies, total))
}
