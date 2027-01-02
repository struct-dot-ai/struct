//! One batch in, its output out: a pure function of the batch, its prefix and the definitions it
//! names, so the same batch always gives the same bytes (a replay is dropped by ClickHouse's
//! deduplication) and every rule here is tested without a queue.
//!
//! For each record, in batch order:
//! 1. what it names (`record_refs`);
//! 2. its definitions: one that is not known refuses it, `unknown_definition`;
//! 3. each entry against its definition (`check_signature`, `check_metric_signature`,
//!    `check_span_signature`), else `signature_mismatch`;
//! 4. its body by the signature, else `value_type_mismatch`; a metric point's aggregate against
//!    its instrument (`check_point`), and a span's contributions against their roles, a creator
//!    then updates (`check_span`), else `signature_mismatch`;
//! 5. the accepted events and spans written as capped inserts of typed rows (a span one row per
//!    contribution), the first eight fields in the head columns and `StatePack` and later ones in
//!    the tail columns, where one of more fields than `typed::MAX_FIELDS` is `signature_mismatch`
//!    (more than `typed::HEAD_FIELDS` when `typed::set_tail_columns` says the tables have none);
//!    records under the codec's built-in health definitions into capped
//!    logs requests and metric points into capped metrics requests (both stay OTLP); one over its
//!    cap alone is `output_too_large`.
//!
//! A refused record is dead-lettered alone; the batch's other records are emitted. A batch that
//! does not frame is parked whole, after its header's counts and ages are forwarded if it reads.

use std::collections::HashMap;
use std::sync::Arc;

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::{
    any_value, AnyValue, ArrayValue, InstrumentationScope, KeyValue,
};
use opentelemetry_proto::tonic::metrics::v1::{
    metric, number_data_point, AggregationTemporality, Gauge, Metric, NumberDataPoint,
    ResourceMetrics, ScopeMetrics, Sum,
};
use opentelemetry_proto::tonic::resource::v1::Resource;
use prost::Message;
use struct_observation_codec::format2::{
    check_metric_signature, check_point, check_signature, check_span, check_span_signature,
    decode_event, decode_metric_point, decode_span, health, metric_point_values, parse,
    parse_heap_bytes, plan_logs, plan_metrics, read_header, record_refs, span_extent, write_logs,
    write_metrics, AttributeView, Batch, DecodedMetricPoint, DecodedSpan, Entry, Header, LogInput,
    LogsPlan, MetricInput, MetricsPlan, RecordContext, RecordError, RecordFrame, RecordKind,
    TraceInput, Value,
};
use struct_observation_codec::{Definition, EncodingDefinition, MetricDefinition, SpanDefinition};

use crate::deadletter::{DeadLetter, Kept, KeptRecord};
use crate::event_times::EventTimes;
use crate::settings;
use crate::typed::{self, BatchContext, CatalogKey, CatalogRow, InsertPlan, Prefix};

/// Why a record or batch is refused, as the consumer counts it.
pub mod reason {
    pub const UNKNOWN_DEFINITION: &str = "unknown_definition";
    pub const SIGNATURE_MISMATCH: &str = "signature_mismatch";
    pub const VALUE_TYPE_MISMATCH: &str = "value_type_mismatch";
    pub const OUTPUT_TOO_LARGE: &str = "output_too_large";
    /// A batch the decoder cannot frame, parked whole.
    pub const UNREADABLE_BATCH: &str = "unreadable_batch";
}

/// Where a batch came from, kept in its dead letters: its place in its source (a queue's partition
/// and offset, or the order an in-process source took it in) and when ingest accepted it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Origin {
    pub partition: u64,
    pub offset: u64,
    /// When ingest accepted the batch.
    pub arrival_time_unix_ms: u64,
}

/// One refusal, as the consumer counts it: per definition and reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub reason: &'static str,
    pub encoding_id: Option<[u8; 32]>,
}

/// One dead letter to write. What it keeps is gathered only when it is written
/// ([`Processed::dead_letter`]), so the rate bound runs before any memory is spent on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Letter {
    pub reason: &'static str,
    /// A whole batch, parked: never subject to the rate bound, so it is never dropped.
    pub parked: bool,
    /// The refused record's position; `None` for a parked batch.
    position: Option<usize>,
}

/// An event that passed every check. `definition` is an event's.
pub struct Checked<'b> {
    pub position: usize,
    pub slot: usize,
    pub event: struct_observation_codec::format2::DecodedEvent<'b>,
    pub definition: Arc<Definition>,
}

/// A metric point that passed every check. `definition` is a metric's.
pub struct CheckedPoint<'b> {
    pub position: usize,
    pub slot: usize,
    pub point: DecodedMetricPoint<'b>,
    pub definition: Arc<Definition>,
}

/// A span that passed every check: per contribution, in order, the slot its entry is at and
/// that entry's definition, which is a span's.
pub struct CheckedSpan<'b> {
    pub position: usize,
    pub slots: Vec<usize>,
    pub span: DecodedSpan<'b>,
    pub definitions: Vec<Arc<Definition>>,
}

impl CheckedSpan<'_> {
    /// The creator's encoding ID, which a refusal of the span is counted under.
    fn encoding_id(&self) -> Option<[u8; 32]> {
        self.definitions
            .first()
            .map(|definition| definition.encoding_id())
    }
}

/// A record that passed every check.
pub enum Accepted<'b> {
    Event(Checked<'b>),
    Point(CheckedPoint<'b>),
    Span(CheckedSpan<'b>),
}

/// The event definition `check` accepted an event under.
fn event_definition(definition: &Definition) -> Option<&EncodingDefinition> {
    match definition {
        Definition::Event(definition) => Some(definition),
        Definition::Metric(_) | Definition::Span(_) => None,
    }
}

/// The metric definition `check` accepted a point under.
fn metric_definition(definition: &Definition) -> Option<&MetricDefinition> {
    match definition {
        Definition::Metric(definition) => Some(definition),
        Definition::Event(_) | Definition::Span(_) => None,
    }
}

/// The span definition `check` accepted a contribution under.
fn span_definition(definition: &Definition) -> Option<&SpanDefinition> {
    match definition {
        Definition::Span(definition) => Some(definition),
        Definition::Event(_) | Definition::Metric(_) => None,
    }
}

/// Each accepted span's contributions as the traces rebuild takes them: entry and definition.
/// `check` accepts a span only under span definitions, one per contribution, so none is short.
fn span_contributions<'r, 'b>(
    batch: &'r Batch<'b>,
    spans: &'r [CheckedSpan<'b>],
) -> Vec<Vec<(&'r Entry<'b>, &'r SpanDefinition)>> {
    spans
        .iter()
        .map(|checked| {
            checked
                .slots
                .iter()
                .zip(&checked.definitions)
                .filter_map(|(slot, definition)| {
                    Some((batch.entries.get(*slot)?, span_definition(definition)?))
                })
                .collect()
        })
        .collect()
}

/// The rebuild inputs of accepted spans, over their contributions.
fn trace_inputs<'r, 'b>(
    spans: &'r [CheckedSpan<'b>],
    contributions: &'r [Vec<(&'r Entry<'b>, &'r SpanDefinition)>],
) -> Vec<TraceInput<'r, 'b>> {
    spans
        .iter()
        .zip(contributions)
        .map(|(checked, contributions)| TraceInput {
            span: &checked.span,
            contributions,
        })
        .collect()
}

/// The rebuild inputs of accepted events. `check` accepts an event only under an event
/// definition, so none is left out.
fn log_inputs<'r, 'b>(batch: &'r Batch<'b>, accepted: &'r [Checked<'b>]) -> Vec<LogInput<'r, 'b>> {
    accepted
        .iter()
        .filter_map(|checked| {
            Some(LogInput {
                position: checked.position,
                event: &checked.event,
                entry: batch.entries.get(checked.slot)?,
                definition: event_definition(&checked.definition)?,
            })
        })
        .collect()
}

/// The rebuild inputs of accepted metric points. `check` accepts a point only under a metric
/// definition, so none is left out.
fn metric_inputs<'r, 'b>(
    batch: &'r Batch<'b>,
    points: &'r [CheckedPoint<'b>],
) -> Vec<MetricInput<'r, 'b>> {
    points
        .iter()
        .filter_map(|checked| {
            Some(MetricInput {
                point: &checked.point,
                entry: batch.entries.get(checked.slot)?,
                definition: metric_definition(&checked.definition)?,
            })
        })
        .collect()
}

/// One batch, checked. Everything it writes is built from it on demand and is the same bytes
/// every time; nothing is built until it is written. Holds the parsed batch's frames and the
/// accepted records (bounded by the batch's 4,096 records), not the output.
pub struct Processed<'b> {
    bytes: &'b [u8],
    origin: Origin,
    batch: Option<Batch<'b>>,
    /// Accepted records under the codec's built-in health definitions, which stay OTLP, and
    /// their logs requests' cuts.
    accepted: Vec<Checked<'b>>,
    plan: Option<LogsPlan>,
    points: Vec<CheckedPoint<'b>>,
    point_plan: Option<MetricsPlan>,
    /// What every typed row shares; the other accepted events and their inserts' cuts; the
    /// accepted spans and their inserts' cuts.
    context: Option<BatchContext>,
    typed_accepted: Vec<Checked<'b>>,
    event_plan: Option<InsertPlan>,
    spans: Vec<CheckedSpan<'b>>,
    span_plan: Option<InsertPlan>,
    /// The header's refusal counts and ages as an `ExportMetricsServiceRequest` for
    /// `otlp-metrics-proto`, when it carries any.
    pub metrics: Option<Vec<u8>>,
    pub(crate) deferred_metrics: bool,
    pub letters: Vec<Letter>,
    pub refused: Vec<Refusal>,
    /// What [`Self::accepted`] counted, kept by [`Self::release_decoded`].
    written: Option<usize>,
}

impl<'b> Processed<'b> {
    fn plan_header(&mut self, header: &Header<'_>, defer: bool) {
        if defer {
            self.deferred_metrics = header.liveness.tick_age_ns.is_some()
                || header.liveness.swap_age_ns.is_some()
                || header.refusal_reasons().next().is_some()
                || header.refusal_counters().next().is_some();
        } else {
            self.metrics = header_metrics(header, self.origin.arrival_time_unix_ms);
        }
    }

    /// Serialize only after the collector has room for another request.
    pub(crate) fn build_header_metrics(&self) -> Option<Vec<u8>> {
        let header = read_header(self.bytes).ok()?;
        header_metrics(&header, self.origin.arrival_time_unix_ms)
    }

    fn new(bytes: &'b [u8], origin: Origin) -> Self {
        Self {
            bytes,
            origin,
            batch: None,
            accepted: Vec::new(),
            plan: None,
            points: Vec::new(),
            point_plan: None,
            context: None,
            typed_accepted: Vec::new(),
            event_plan: None,
            spans: Vec::new(),
            span_plan: None,
            metrics: None,
            deferred_metrics: false,
            letters: Vec::new(),
            refused: Vec::new(),
            written: None,
        }
    }

    fn typed_inputs(&self) -> Vec<LogInput<'_, 'b>> {
        self.batch
            .as_ref()
            .map_or_else(Vec::new, |batch| log_inputs(batch, &self.typed_accepted))
    }

    /// How many `ExportLogsServiceRequest`s the accepted health records make.
    pub fn request_count(&self) -> usize {
        self.plan.as_ref().map_or(0, LogsPlan::request_count)
    }

    /// How many `ExportMetricsServiceRequest`s the accepted metric points make.
    pub fn point_request_count(&self) -> usize {
        self.point_plan
            .as_ref()
            .map_or(0, MetricsPlan::request_count)
    }

    /// The events, metric points and spans written, across every request and insert.
    pub fn accepted(&self) -> usize {
        if let Some(written) = self.written {
            return written;
        }
        let health = self.plan.as_ref().map_or(0, |plan| {
            (0..plan.request_count())
                .map(|request| plan.request_inputs(request).count())
                .sum::<usize>()
        });
        let points = self.point_plan.as_ref().map_or(0, |plan| {
            (0..plan.request_count())
                .map(|request| plan.request_inputs(request).count())
                .sum::<usize>()
        });
        let events = self.event_plan.as_ref().map_or(0, InsertPlan::written);
        let spans = self.span_plan.as_ref().map_or(0, InsertPlan::written);
        health + points + events + spans
    }

    /// Request `index` for `otlp-logs-proto`, built now at its exact size. `None` only if the
    /// codec refuses to write a plan it just made, which it never does for unchanged inputs.
    pub fn request(&self, index: usize) -> Option<Vec<u8>> {
        let (batch, plan) = (self.batch.as_ref()?, self.plan.as_ref()?);
        write_logs(
            &batch.header,
            &log_inputs(batch, &self.accepted),
            plan,
            index,
        )
        .ok()
    }

    /// Metric point request `index` for `otlp-metrics-proto`, built now at its exact size.
    pub fn point_request(&self, index: usize) -> Option<Vec<u8>> {
        let (batch, plan) = (self.batch.as_ref()?, self.point_plan.as_ref()?);
        write_metrics(
            &batch.header,
            &metric_inputs(batch, &self.points),
            plan,
            index,
        )
        .ok()
    }

    /// How many `observation_events` inserts the accepted events make.
    pub fn event_insert_count(&self) -> usize {
        self.event_plan.as_ref().map_or(0, InsertPlan::insert_count)
    }

    /// Event insert `index`'s body length, as planned, before it is built.
    pub fn event_insert_bytes(&self, index: usize) -> usize {
        self.event_plan
            .as_ref()
            .map_or(0, |plan| plan.insert_bytes(index))
    }

    /// Event insert `index`'s body, built now at its exact size: the same bytes every time.
    pub fn event_insert(&self, index: usize) -> Vec<u8> {
        match (&self.context, &self.event_plan) {
            (Some(context), Some(plan)) => {
                typed::write_events(context, &self.typed_inputs(), plan, index)
            }
            _ => Vec::new(),
        }
    }

    /// Identity of the entire event plan, independent of where its inserts are cut.
    pub(crate) fn event_identity(&self) -> ([u8; 16], Vec<u16>, EventTimes) {
        let context = self.context.as_ref().expect("event plan has a context");
        let plan = self.event_plan.as_ref().expect("event plan");
        let inputs = self.typed_inputs();
        let times: Vec<EventTimes> = (0..plan.insert_count())
            .map(|index| plan.event_times(&inputs, index))
            .collect();
        (
            context.seed,
            plan.positions(&inputs),
            EventTimes::union(&times),
        )
    }

    /// Number of positions in this insert's part of the full plan signature.
    pub(crate) fn event_insert_rows(&self, index: usize) -> usize {
        self.event_plan
            .as_ref()
            .map_or(0, |plan| plan.insert_inputs(index).count())
    }

    /// The batch's seed and its accepted events' rows by column, for the combined writer: only
    /// when they are one insert, within the insert cap. Rows with the tail columns stay whole
    /// RowBinary rows, sent as written. `None` when the batch has no typed events or its events are
    /// more than one insert, which keep their own inserts.
    pub fn event_rows(&self) -> Option<crate::combine::Rows> {
        let context = self.context.as_ref()?;
        let plan = self.event_plan.as_ref()?;
        if plan.insert_count() != 1 {
            return None;
        }
        let columns = typed::event_columns(plan.layout());
        let header = typed::names_and_types(context.prefix.columns, columns);
        let inputs = self.typed_inputs();
        let positions = plan.positions(&inputs);
        let events = match plan.layout() {
            typed::Layout::Head => typed::write_event_columns(context, &inputs, plan, 0),
            typed::Layout::Tail => {
                let mut rows = typed::write_events(context, &inputs, plan, 0);
                debug_assert!(rows.starts_with(&header));
                rows.drain(..header.len());
                crate::native::EventColumns::whole_rows(positions.len(), rows)
            }
        };
        Some(crate::combine::Rows {
            seed: context.seed,
            count: positions.len(),
            positions,
            days: plan.event_days(&inputs, 0),
            times: plan.event_times(&inputs, 0),
            bytes: plan.insert_bytes(0) - header.len(),
            events,
            held: None,
            partition: self.origin.partition,
            batch_bytes: self.bytes.len(),
            lease: None,
        })
    }

    /// A one-insert batch's events insert without the rows at positions ClickHouse already
    /// stores; `None` when none is missing.
    pub fn missing_event_rows(&self, stored: &std::collections::HashSet<u16>) -> Option<Vec<u8>> {
        self.missing_event_insert(0, stored)
    }

    /// Keep the original insert boundaries even when some rows are already stored.
    pub(crate) fn missing_event_insert(
        &self,
        index: usize,
        stored: &std::collections::HashSet<u16>,
    ) -> Option<Vec<u8>> {
        let (context, plan) = (self.context.as_ref()?, self.event_plan.as_ref()?);
        let (body, rows) =
            typed::write_events_except(context, &self.typed_inputs(), plan, index, |position| {
                stored.contains(&position)
            });
        (rows > 0).then_some(body)
    }

    /// The columns of the batch's event inserts: the tail columns too when an event has fields
    /// after the eighth.
    pub fn event_columns(&self) -> &'static [(&'static str, &'static str)] {
        typed::event_columns(
            self.event_plan
                .as_ref()
                .map_or_else(Default::default, InsertPlan::layout),
        )
    }

    /// The columns of the batch's span inserts, as [`Self::event_columns`] gives the events'.
    pub fn span_columns(&self) -> &'static [(&'static str, &'static str)] {
        typed::span_columns(
            self.span_plan
                .as_ref()
                .map_or_else(Default::default, InsertPlan::layout),
        )
    }

    /// How many `observation_spans` inserts the accepted spans make.
    pub fn span_insert_count(&self) -> usize {
        self.span_plan.as_ref().map_or(0, InsertPlan::insert_count)
    }

    /// Span insert `index`'s body length, as planned, before it is built.
    pub fn span_insert_bytes(&self, index: usize) -> usize {
        self.span_plan
            .as_ref()
            .map_or(0, |plan| plan.insert_bytes(index))
    }

    /// Span insert `index`'s body, built now at its exact size: the same bytes every time.
    pub fn span_insert(&self, index: usize) -> Vec<u8> {
        match (&self.context, &self.span_plan, &self.batch) {
            (Some(context), Some(plan), Some(batch)) => {
                let contributions = span_contributions(batch, &self.spans);
                typed::write_spans(
                    context,
                    &trace_inputs(&self.spans, &contributions),
                    plan,
                    index,
                )
            }
            _ => Vec::new(),
        }
    }

    /// The batch's typed-row prefix; `None` when processing stopped before building typed plans
    /// (an unreadable batch, or one refused whole). A batch of only health records or metric
    /// points has one too, so this does not tell whether there are typed rows.
    pub fn prefix(&self) -> Option<&Prefix> {
        self.context.as_ref().map(|context| &context.prefix)
    }

    /// The catalog rows the written events and spans name, to be written before them.
    pub fn catalog_rows(&self) -> Vec<CatalogRow> {
        let (Some(context), Some(batch)) = (&self.context, &self.batch) else {
            return Vec::new();
        };
        self.with_catalog_sources(|sources| {
            sources
                .iter()
                .map(|&(key, source)| CatalogRow {
                    table: key.table,
                    id: key.id,
                    last_seen: key.last_seen,
                    row: typed::catalog_row(context, &batch.header, key, source),
                })
                .collect()
        })
    }

    /// The keys of [`Self::catalog_rows`], in the same order, with no row built.
    pub fn catalog_keys(&self) -> Vec<CatalogKey> {
        self.with_catalog_sources(|sources| sources.iter().map(|(key, _)| *key).collect())
    }

    /// The length of [`Self::catalog_insert`]'s body for `keys` of `table`, measured one row at a
    /// time, so only one row is held while it is measured.
    pub fn catalog_insert_bytes(&self, table: &str, keys: &[CatalogKey]) -> usize {
        let (Some(context), Some(batch)) = (&self.context, &self.batch) else {
            return 0;
        };
        let header = typed::names_and_types(context.prefix.columns, typed::catalog_columns(table));
        self.with_catalog_sources(|sources| {
            header.len()
                + sources
                    .iter()
                    .filter(|(key, _)| key.table == table && keys.contains(key))
                    .map(|&(key, source)| {
                        typed::catalog_row(context, &batch.header, key, source).len()
                    })
                    .sum::<usize>()
        })
    }

    /// One insert body of `table` holding the rows of `keys`, in [`Self::catalog_rows`]' order:
    /// the bytes [`typed::catalog_inserts`] builds from those rows.
    pub fn catalog_insert(&self, table: &str, keys: &[CatalogKey]) -> Vec<u8> {
        let (Some(context), Some(batch)) = (&self.context, &self.batch) else {
            return Vec::new();
        };
        let mut body =
            typed::names_and_types(context.prefix.columns, typed::catalog_columns(table));
        self.with_catalog_sources(|sources| {
            for &(key, source) in sources {
                if key.table == table && keys.contains(&key) {
                    body.extend_from_slice(&typed::catalog_row(
                        context,
                        &batch.header,
                        key,
                        source,
                    ));
                }
            }
        });
        body
    }

    fn with_catalog_sources<T>(
        &self,
        f: impl FnOnce(&[(CatalogKey, typed::CatalogSource<'_>)]) -> T,
    ) -> T {
        let (Some(context), Some(batch)) = (&self.context, &self.batch) else {
            return f(&[]);
        };
        let events = self.typed_inputs();
        let written_events = self.event_plan.as_ref().map_or_else(Vec::new, |plan| {
            (0..plan.insert_count())
                .flat_map(|index| plan.insert_inputs(index))
                .collect()
        });
        let contributions = span_contributions(batch, &self.spans);
        let spans = trace_inputs(&self.spans, &contributions);
        let written_spans = self.span_plan.as_ref().map_or_else(Vec::new, |plan| {
            (0..plan.insert_count())
                .flat_map(|index| plan.insert_inputs(index))
                .collect()
        });
        f(&typed::catalog_sources(
            context,
            &events,
            written_events.into_iter(),
            &spans,
            written_spans.into_iter(),
        ))
    }

    /// Drop what was decoded for writing, once its typed inserts and OTLP requests are
    /// acknowledged. What dead letters are built from stays: the frames, the letters and the
    /// refusals, with the count of what was written.
    pub fn release_decoded(&mut self) {
        self.written = Some(self.accepted());
        self.accepted = Vec::new();
        self.plan = None;
        self.points = Vec::new();
        self.point_plan = None;
        self.context = None;
        self.typed_accepted = Vec::new();
        self.event_plan = None;
        self.spans = Vec::new();
        self.span_plan = None;
        self.metrics = None;
    }

    /// What this batch holds of the unpacked bound after [`Self::release_decoded`], while its dead
    /// letters are written: its frames, letters and refusals, and the letter it builds and the one
    /// it holds while the dead-letter queue is full, each at most the batch's header and tables
    /// with its largest record, plus [`settings::UNPACKED_PER_BATCH`]. Delivery keeps its own
    /// account of each letter too: a delivery waiting for its answer, and a letter answered
    /// `false` kept in a growing list until it is written again ([`DELIVERY_BYTES_PER_LETTER`]
    /// and two of a [`Letter`]). A letter handed to the queue is the queue's, which holds a fixed
    /// number of them, as the collector's queue holds requests.
    pub fn letters_charge(&self) -> usize {
        let letter = match &self.batch {
            Some(batch) => {
                let frames: usize = batch
                    .records
                    .iter()
                    .map(|frame| 1 + varint_len(frame.body.len()) + frame.body.len())
                    .sum();
                let largest = batch
                    .records
                    .iter()
                    .map(|frame| frame.body.len())
                    .max()
                    .unwrap_or(0);
                (self.bytes.len() - frames + largest)
                    .saturating_add(batch.entries.len().saturating_mul(LETTER_BYTES_PER_ENTRY))
            }
            None => self.bytes.len(),
        }
        .saturating_add(LETTER_BYTES);
        // Built into a growing buffer, then copied into the insert body: twice over, two letters.
        let queued = 4;
        parse_heap_bytes(self.bytes.len())
            .saturating_add(self.letters.capacity() * std::mem::size_of::<Letter>())
            .saturating_add(self.refused.capacity() * std::mem::size_of::<Refusal>())
            .saturating_add(letter.saturating_mul(queued))
            .saturating_add(
                self.letters
                    .len()
                    .saturating_mul(DELIVERY_BYTES_PER_LETTER + 2 * std::mem::size_of::<Letter>()),
            )
            .saturating_add(settings::UNPACKED_PER_BATCH)
    }

    pub fn dead_letter(&self, letter: &Letter) -> DeadLetter<'_> {
        let kept = match (letter.position, &self.batch) {
            (Some(position), Some(batch)) => match batch.records.get(position) {
                Some(frame) => Kept::Record(kept_record(batch, frame)),
                None => Kept::Batch(self.bytes),
            },
            _ => Kept::Batch(self.bytes),
        };
        DeadLetter {
            reason: letter.reason,
            origin: self.origin,
            kept,
        }
    }

    fn refuse(&mut self, position: usize, why: &'static str, encoding_id: Option<[u8; 32]>) {
        self.letters.push(Letter {
            reason: why,
            parked: false,
            position: Some(position),
        });
        self.refused.push(Refusal {
            reason: why,
            encoding_id,
        });
    }

    fn park(&mut self, why: &'static str) {
        self.letters.push(Letter {
            reason: why,
            parked: true,
            position: None,
        });
        self.refused.push(Refusal {
            reason: why,
            encoding_id: None,
        });
    }
}

/// The encoding IDs of a framed batch's event, metric and span entries: what to resolve before
/// [`process`].
pub fn encoding_ids(bytes: &[u8]) -> Vec<[u8; 32]> {
    let Ok(batch) = parse(bytes) else {
        return Vec::new();
    };
    let mut ids: Vec<[u8; 32]> = Vec::new();
    for entry in batch.entries.iter().filter(|entry| {
        matches!(
            entry.kind,
            RecordKind::Event | RecordKind::MetricPoint | RecordKind::Span
        )
    }) {
        if !ids.contains(&entry.encoding_id) {
            ids.push(entry.encoding_id);
        }
    }
    ids
}

/// What a dead letter keeps beyond its batch's header, tables and record: its envelope's own
/// fields, the insert's header and the row's columns.
const LETTER_BYTES: usize = 1024;
/// What a dead letter adds for each definition it keeps: its slot number and length.
const LETTER_BYTES_PER_ENTRY: usize = 16;
/// What delivering one dead letter keeps while its answer is awaited: the boxed wait for the
/// sink's answer and its place among the batch's pending deliveries.
const DELIVERY_BYTES_PER_LETTER: usize = 160;

fn varint_len(value: usize) -> usize {
    (usize::BITS - value.max(1).leading_zeros()).div_ceil(7) as usize
}

/// What `bytes` reserves of the consumer's unpacked bound while it is framed to count its records
/// ([`unpacked_charge`]): [`settings::UNPACKED_PER_PACKED`] times its size, or the most framing it
/// allocates when that is more. A batch of thousands of empty records frames each two bytes into a
/// 32-byte frame, more than twelve times its size.
pub fn framing_charge(bytes: &[u8]) -> usize {
    bytes
        .len()
        .saturating_mul(settings::UNPACKED_PER_PACKED)
        .max(parse_heap_bytes(bytes.len()))
}

/// What `bytes` reserves of the consumer's unpacked bound while it is processed and written: the
/// larger of [`framing_charge`] and what its records decode to, plus
/// [`settings::UNPACKED_PER_BATCH`]. A batch that does not frame charges [`framing_charge`], which
/// covers what framing allocates before it fails. A record (and each contribution of a span) counts
/// [`settings::UNPACKED_PER_RECORD`], and each value it carries [`settings::UNPACKED_PER_FIELD`]:
/// a record framed in six bytes still builds a whole row, and a missing value takes no packed
/// byte but is still decoded. Text every row repeats counts once per row: the service name in each
/// event and span row, and a span's trace state and status message in each of its rows. Events name their entry first, whose signature gives their values;
/// a metric point and a span are walked without allocating, a metric point counting its signature
/// and each histogram bucket, a span each contribution's whole signature as soon as its slot is
/// read, so a record that fails partway still counts what decoding it holds.
pub fn unpacked_charge(bytes: &[u8]) -> usize {
    let framing = framing_charge(bytes);
    let Ok(batch) = parse(bytes) else {
        return framing.saturating_add(settings::UNPACKED_PER_BATCH);
    };
    let (mut records, mut fields, mut rows, mut repeated) = (0usize, 0usize, 0usize, 0usize);
    for frame in &batch.records {
        records += 1;
        match frame.kind {
            RecordKind::Event => {
                rows += 1;
                fields += leading_varint(frame.body)
                    .and_then(|slot| batch.entry(slot))
                    .map_or(0, |entry| entry.signature().count());
            }
            RecordKind::MetricPoint => fields += metric_point_values(&batch, frame.body),
            RecordKind::Span => {
                let extent = span_extent(&batch, frame.body);
                records += extent.contributions;
                fields += extent.values;
                rows += extent.contributions;
                repeated =
                    repeated.saturating_add(extent.contributions.saturating_mul(extent.span_text));
            }
        }
    }
    // Every event and span row repeats the service name, and each of a span's rows its trace state
    // and status message: text the packed batch holds once.
    let service = typed::service_name(&batch.header).len();
    let repeated = repeated.saturating_add(rows.saturating_mul(service + varint_len(service)));
    let decoded = records
        .saturating_mul(settings::UNPACKED_PER_RECORD)
        .saturating_add(fields.saturating_mul(settings::UNPACKED_PER_FIELD))
        .saturating_add(repeated);
    framing
        .max(decoded)
        .saturating_add(settings::UNPACKED_PER_BATCH)
}

/// The unsigned LEB128 number `body` starts with.
fn leading_varint(body: &[u8]) -> Option<u64> {
    let mut value = 0u64;
    for (index, byte) in body.iter().take(10).enumerate() {
        value |= u64::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            return Some(value);
        }
    }
    None
}

/// A batch its deployment refuses whole: nothing is written and nothing is kept, and each of its
/// records (or the batch, when it does not frame) is counted as refused for `why`.
pub fn refuse_whole<'b>(bytes: &'b [u8], origin: Origin, why: &'static str) -> Processed<'b> {
    let mut processed = Processed::new(bytes, origin);
    let refusal = Refusal {
        reason: why,
        encoding_id: None,
    };
    match parse(bytes) {
        Ok(batch) => processed
            .refused
            .extend(batch.records.iter().map(|_| refusal.clone())),
        Err(_) => processed.refused.push(refusal),
    }
    processed
}

/// Check one batch. `definitions` holds the known definitions for the batch's event, metric and
/// span entries (an ID missing from it is unknown); `prefix` leads every typed row.
pub fn process<'b>(
    bytes: &'b [u8],
    origin: Origin,
    prefix: Prefix,
    definitions: &HashMap<[u8; 32], Arc<Definition>>,
    max_request_bytes: usize,
) -> Processed<'b> {
    process_for_delivery(bytes, origin, prefix, definitions, max_request_bytes, false)
}

pub(crate) fn process_for_delivery<'b>(
    bytes: &'b [u8],
    origin: Origin,
    prefix: Prefix,
    definitions: &HashMap<[u8; 32], Arc<Definition>>,
    max_request_bytes: usize,
    defer_metrics: bool,
) -> Processed<'b> {
    let mut processed = Processed::new(bytes, origin);
    let batch = match parse(bytes) {
        Ok(batch) => batch,
        Err(_) => {
            if let Ok(header) = read_header(bytes) {
                processed.plan_header(&header, defer_metrics);
            }
            processed.park(reason::UNREADABLE_BATCH);
            return processed;
        }
    };
    processed.plan_header(&batch.header, defer_metrics);

    for frame in &batch.records {
        match check(&batch, frame.kind, frame.body, frame.position, definitions) {
            Ok(Accepted::Event(checked)) => processed.accepted.push(checked),
            Ok(Accepted::Point(checked)) => processed.points.push(checked),
            Ok(Accepted::Span(checked)) => processed.spans.push(checked),
            Err((why, encoding_id)) => processed.refuse(frame.position, why, encoding_id),
        }
    }
    let context = BatchContext::new(prefix, &batch.header);
    let mut refused: Vec<(usize, &'static str, [u8; 32])> = Vec::new();
    // Records under built-in health definitions stay OTLP; every other event becomes a row.
    let (health, rows): (Vec<_>, Vec<_>) = std::mem::take(&mut processed.accepted)
        .into_iter()
        .partition(|checked| health::builtin(&checked.definition.encoding_id()).is_some());
    processed.accepted = health;
    processed.typed_accepted = rows;
    let event_plan = typed::plan_events(
        &context,
        &log_inputs(&batch, &processed.typed_accepted),
        typed::MAX_INSERT_BYTES,
        typed::MAX_INSERT_ROWS,
    );
    refused.extend(refusals(&event_plan).map(|(input, why)| {
        let checked = &processed.typed_accepted[input];
        (checked.position, why, checked.definition.encoding_id())
    }));
    // Every span becomes rows, one per contribution: no built-in definition is a span's.
    let contributions = span_contributions(&batch, &processed.spans);
    let span_plan = typed::plan_spans(
        &context,
        &trace_inputs(&processed.spans, &contributions),
        typed::MAX_INSERT_BYTES,
        typed::MAX_INSERT_ROWS,
    );
    refused.extend(refusals(&span_plan).filter_map(|(input, why)| {
        let checked = &processed.spans[input];
        Some((checked.position, why, checked.encoding_id()?))
    }));
    drop(contributions);
    refused.sort_by_key(|(position, _, _)| *position);
    for (position, why, encoding_id) in refused {
        processed.refuse(position, why, Some(encoding_id));
    }
    processed.event_plan = Some(event_plan);
    processed.span_plan = Some(span_plan);
    processed.context = Some(context);
    if processed.accepted.is_empty() && processed.points.is_empty() {
        // Nothing goes to OTLP (no health record or metric point), so OTLP's limits don't apply.
        processed.batch = Some(batch);
        return processed;
    }
    let plans = {
        let logs = plan_logs(
            &batch.header,
            &log_inputs(&batch, &processed.accepted),
            max_request_bytes,
        );
        let points = plan_metrics(
            &batch.header,
            &metric_inputs(&batch, &processed.points),
            max_request_bytes,
        );
        logs.and_then(|logs| points.map(|points| (logs, points)))
    };
    processed.batch = Some(batch);
    match plans {
        Ok((logs, points)) => {
            let too_large: Vec<(usize, [u8; 32])> = logs
                .too_large()
                .filter_map(|input| processed.accepted.get(input))
                .map(|checked| (checked.position, checked.definition.encoding_id()))
                .chain(
                    points
                        .too_large()
                        .filter_map(|input| processed.points.get(input))
                        .map(|checked| (checked.position, checked.definition.encoding_id())),
                )
                .collect();
            for (position, encoding_id) in too_large {
                processed.refuse(position, reason::OUTPUT_TOO_LARGE, Some(encoding_id));
            }
            processed.plan = Some(logs);
            processed.point_plan = Some(points);
        }
        Err(_) => {
            // The resource and scope alone are over the cap: the batch's fault, not a record's.
            processed.letters.clear();
            processed.refused.clear();
            processed.accepted.clear();
            processed.points.clear();
            processed.typed_accepted.clear();
            processed.event_plan = None;
            processed.spans.clear();
            processed.span_plan = None;
            processed.park(reason::OUTPUT_TOO_LARGE);
        }
    }
    processed
}

pub type Refused = (&'static str, Option<[u8; 32]>);

/// A typed plan's refused inputs and why: over the cap alone, or not storable in the typed tables.
fn refusals(plan: &InsertPlan) -> impl Iterator<Item = (usize, &'static str)> + '_ {
    plan.too_large()
        .iter()
        .map(|input| (*input, reason::OUTPUT_TOO_LARGE))
        .chain(
            plan.unstorable()
                .iter()
                .map(|input| (*input, reason::SIGNATURE_MISMATCH)),
        )
}

/// Check one record in its batch, or alone from its dead letter (replay): it is either accepted,
/// or refused with its reason. Both paths use this, so a record is refused for the same reason.
pub fn check<'a, 'b>(
    context: &impl RecordContext<'a>,
    kind: RecordKind,
    body: &'b [u8],
    position: usize,
    definitions: &HashMap<[u8; 32], Arc<Definition>>,
) -> Result<Accepted<'b>, Refused> {
    let refs = record_refs(context, kind, body);
    let entry = refs.slots.first().and_then(|slot| {
        usize::try_from(*slot)
            .ok()
            .map(|index| (index, context.entry(*slot)))
    });
    let encoding_id = entry.and_then(|(_, entry)| entry.map(|entry| entry.encoding_id));
    let refused = |error: RecordError| match error {
        RecordError::SignatureMismatch => (reason::SIGNATURE_MISMATCH, encoding_id),
        RecordError::ValueTypeMismatch(_) => (reason::VALUE_TYPE_MISMATCH, encoding_id),
    };
    if kind == RecordKind::Span {
        return check_span_record(context, body, position, &refs.slots, definitions)
            .map_err(|why| (why, encoding_id));
    }
    let Some((slot, Some(entry))) = entry else {
        return Err((reason::VALUE_TYPE_MISMATCH, None));
    };
    // A record naming an entry of another kind is malformed, as the codec's decoder says; its
    // entry is never looked up.
    if entry.kind != kind {
        return Err((reason::VALUE_TYPE_MISMATCH, encoding_id));
    }
    let Some(definition) = definitions.get(&entry.encoding_id) else {
        return Err((reason::UNKNOWN_DEFINITION, encoding_id));
    };
    match (kind, definition.as_ref()) {
        (RecordKind::Event, Definition::Event(stored)) => {
            check_signature(entry, stored).map_err(refused)?;
            let event = decode_event(context, body).map_err(refused)?;
            Ok(Accepted::Event(Checked {
                position,
                slot,
                event,
                definition: definition.clone(),
            }))
        }
        (RecordKind::MetricPoint, Definition::Metric(stored)) => {
            check_metric_signature(entry, stored).map_err(refused)?;
            let point = decode_metric_point(context, body).map_err(refused)?;
            check_point(&point, stored).map_err(refused)?;
            Ok(Accepted::Point(CheckedPoint {
                position,
                slot,
                point,
                definition: definition.clone(),
            }))
        }
        // The stored definition is another kind's: the entry is not it.
        _ => Err((reason::SIGNATURE_MISMATCH, encoding_id)),
    }
}

/// A span record, checked as any record is: every entry it names must be a span entry with a
/// known definition (else `unknown_definition`), of its stored span definition (else
/// `signature_mismatch`); then its body (else `value_type_mismatch`), and its contributions'
/// roles, a creator and then updates (else `signature_mismatch`). A refusal is counted under the
/// creator's encoding ID.
fn check_span_record<'a, 'b>(
    context: &impl RecordContext<'a>,
    body: &'b [u8],
    position: usize,
    slots: &[u64],
    definitions: &HashMap<[u8; 32], Arc<Definition>>,
) -> Result<Accepted<'b>, &'static str> {
    let reason_of = |error: RecordError| match error {
        RecordError::SignatureMismatch => reason::SIGNATURE_MISMATCH,
        RecordError::ValueTypeMismatch(_) => reason::VALUE_TYPE_MISMATCH,
    };
    // Every definition it names first, as for any record, so an unknown one is reported as
    // `unknown_definition` whatever the others' signatures; then each entry's signature.
    let mut found = Vec::with_capacity(slots.len());
    for slot in slots {
        let Some(entry) = context.entry(*slot) else {
            return Err(reason::VALUE_TYPE_MISMATCH);
        };
        if entry.kind != RecordKind::Span {
            return Err(reason::VALUE_TYPE_MISMATCH);
        }
        let Some(definition) = definitions.get(&entry.encoding_id) else {
            return Err(reason::UNKNOWN_DEFINITION);
        };
        found.push((*slot, entry, definition));
    }
    let mut named: HashMap<u64, Arc<Definition>> = HashMap::new();
    for (slot, entry, definition) in found {
        let Some(stored) = span_definition(definition) else {
            return Err(reason::SIGNATURE_MISMATCH);
        };
        check_span_signature(entry, stored).map_err(reason_of)?;
        named.insert(slot, definition.clone());
    }
    let span = decode_span(context, body).map_err(reason_of)?;
    let mut checked_slots = Vec::with_capacity(span.contributions.len());
    let mut checked = Vec::with_capacity(span.contributions.len());
    for contribution in &span.contributions {
        let (Ok(slot), Some(definition)) = (
            usize::try_from(contribution.slot),
            named.get(&contribution.slot),
        ) else {
            return Err(reason::VALUE_TYPE_MISMATCH);
        };
        checked_slots.push(slot);
        checked.push(definition.clone());
    }
    let stored: Vec<&SpanDefinition> = checked
        .iter()
        .filter_map(|definition| span_definition(definition))
        .collect();
    check_span(&span, &stored).map_err(reason_of)?;
    Ok(Accepted::Span(CheckedSpan {
        position,
        slots: checked_slots,
        span,
        definitions: checked,
    }))
}

/// A refused record with what it names, under their original numbers.
fn kept_record<'b>(batch: &Batch<'b>, frame: &RecordFrame<'b>) -> KeptRecord<'b> {
    let refs = record_refs(batch, frame.kind, frame.body);
    let entries: Vec<(u64, &[u8])> = if refs.complete {
        refs.slots
            .iter()
            .filter_map(|slot| {
                let entry = batch.entries.get(usize::try_from(*slot).ok()?)?;
                Some((*slot, entry.as_bytes()))
            })
            .collect()
    } else {
        // What it named past the cut is unknown: keep every entry.
        batch
            .entries
            .iter()
            .enumerate()
            .map(|(slot, entry)| (slot as u64, entry.as_bytes()))
            .collect()
    };
    let traces = refs
        .trace_indexes
        .iter()
        .filter_map(|index| Some((*index, *batch.traces.get(usize::try_from(*index).ok()?)?)))
        .collect();
    KeptRecord {
        position: frame.position as u64,
        record_header: batch.header.record_header_bytes(),
        entries,
        traces,
        kind: frame.kind,
        body: frame.body,
    }
}

fn any(value: Value<'_>) -> AnyValue {
    AnyValue {
        value: Some(match value {
            Value::Int(number) => any_value::Value::IntValue(number),
            Value::Float(number) => any_value::Value::DoubleValue(number),
            Value::Bool(flag) => any_value::Value::BoolValue(flag),
            Value::Str(text) => any_value::Value::StringValue(text.to_string()),
        }),
    }
}

fn key_value(key: &str, value: AnyValue) -> KeyValue {
    KeyValue {
        key: key.to_string(),
        value: Some(value),
        ..Default::default()
    }
}

fn text(key: &str, value: impl Into<String>) -> KeyValue {
    key_value(
        key,
        AnyValue {
            value: Some(any_value::Value::StringValue(value.into())),
        },
    )
}

fn number(key: &str, value: i64) -> KeyValue {
    key_value(
        key,
        AnyValue {
            value: Some(any_value::Value::IntValue(value)),
        },
    )
}

/// The batch's resource, so the series name the process they describe.
fn resource(header: &Header<'_>) -> Resource {
    Resource {
        attributes: header
            .resource
            .iter()
            .map(|(name, view)| match view {
                AttributeView::Scalar(value) => key_value(name, any(value)),
                AttributeView::Array(array) => key_value(
                    name,
                    AnyValue {
                        value: Some(any_value::Value::ArrayValue(ArrayValue {
                            values: array.iter().map(any).collect(),
                        })),
                    },
                ),
            })
            .collect(),
        ..Default::default()
    }
}

/// The header's refusal counts and controller ages as metric points, dated from the batch's
/// arrival, so a replay writes the same bytes. None when it carries none.
pub fn header_metrics(header: &Header<'_>, arrival_time_unix_ms: u64) -> Option<Vec<u8>> {
    let time = arrival_time_unix_ms.saturating_mul(1_000_000);
    let stream = hex::encode(header.stream_id);
    let int =
        |value: u64| number_data_point::Value::AsInt(i64::try_from(value).unwrap_or(i64::MAX));
    let point = |attributes: Vec<KeyValue>, value| NumberDataPoint {
        attributes,
        time_unix_nano: time,
        value: Some(value),
        ..Default::default()
    };
    let cumulative = |name: &str, points: Vec<NumberDataPoint>| Metric {
        name: name.to_string(),
        data: Some(metric::Data::Sum(Sum {
            data_points: points,
            aggregation_temporality: AggregationTemporality::Cumulative as i32,
            is_monotonic: true,
        })),
        ..Default::default()
    };
    let gauge = |name: &str, age_ns: u64| Metric {
        name: name.to_string(),
        unit: "s".to_string(),
        data: Some(metric::Data::Gauge(Gauge {
            data_points: vec![point(
                vec![text("struct.observation.stream_id", stream.clone())],
                number_data_point::Value::AsDouble(age_ns as f64 / 1e9),
            )],
        })),
        ..Default::default()
    };

    let mut metrics = Vec::new();
    let reasons: Vec<NumberDataPoint> = header
        .refusal_reasons()
        .map(|(name, total)| {
            point(
                vec![
                    text("struct.observation.stream_id", stream.clone()),
                    text("struct.observation.refusal_reason", name),
                ],
                int(total),
            )
        })
        .collect();
    if !reasons.is_empty() {
        metrics.push(cumulative("struct.observation.sdk.refused", reasons));
    }
    let counters: Vec<NumberDataPoint> = header
        .refusal_counters()
        .map(|counter| {
            point(
                vec![
                    text("struct.observation.stream_id", stream.clone()),
                    text("struct.observation.refusal_reason", counter.reason),
                    text(
                        "struct.observation.encoding_id",
                        hex::encode(counter.encoding_id),
                    ),
                    number(
                        "struct.observation.counter_epoch",
                        i64::try_from(counter.epoch).unwrap_or(i64::MAX),
                    ),
                ],
                int(counter.count),
            )
        })
        .collect();
    if !counters.is_empty() {
        metrics.push(cumulative(
            "struct.observation.sdk.refused_by_definition",
            counters,
        ));
    }
    if let Some(age) = header.liveness.tick_age_ns {
        metrics.push(gauge("struct.observation.controller.tick_age", age));
    }
    if let Some(age) = header.liveness.swap_age_ns {
        metrics.push(gauge("struct.observation.controller.swap_age", age));
    }
    if metrics.is_empty() {
        return None;
    }
    let request = ExportMetricsServiceRequest {
        resource_metrics: vec![ResourceMetrics {
            resource: Some(resource(header)),
            scope_metrics: vec![ScopeMetrics {
                scope: Some(InstrumentationScope {
                    name: "struct.observation.consumer".to_string(),
                    ..Default::default()
                }),
                metrics,
                ..Default::default()
            }],
            schema_url: header.resource_schema_url.to_string(),
        }],
    };
    Some(request.encode_to_vec())
}
