//! The server-owned metric encoding definition: one per instrument and point-attribute schema.
//!
//! Unlike an event's, it names no definition or output: two Observations that emit the same
//! instrument with the same point attributes share one encoding ID, so their points add into
//! the same series, as today's single OpenTelemetry meter adds them.

use sha2::{Digest, Sha256};

use crate::definition::{members, parse_json, text, AttributeSet, InvalidDefinition};
use crate::json::{self, Json};
use crate::{EncodingDefinition, Value, ValueType, MAX_DEFINITION_BYTES};

/// Longest instrument name, as OpenTelemetry allows.
const MAX_NAME_BYTES: usize = 255;
/// Longest unit, as OpenTelemetry allows.
const MAX_UNIT_BYTES: usize = 63;

/// Which instrument a metric definition's points come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Instrument {
    Counter,
    UpDownCounter,
    Gauge,
    Histogram,
}

impl Instrument {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Counter => "counter",
            Self::UpDownCounter => "up_down_counter",
            Self::Gauge => "gauge",
            Self::Histogram => "histogram",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        [
            Self::Counter,
            Self::UpDownCounter,
            Self::Gauge,
            Self::Histogram,
        ]
        .into_iter()
        .find(|candidate| candidate.name() == name)
    }

    /// As today: delta for counters and histograms, cumulative for up-down counters and gauges.
    pub const fn temporality(self) -> Temporality {
        match self {
            Self::Counter | Self::Histogram => Temporality::Delta,
            Self::UpDownCounter | Self::Gauge => Temporality::Cumulative,
        }
    }

    /// Only a counter's sum never decreases.
    pub const fn monotonic(self) -> bool {
        matches!(self, Self::Counter)
    }
}

/// OTLP's aggregation temporality. The discriminant is OTLP's enum value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Temporality {
    Delta = 1,
    Cumulative = 2,
}

impl Temporality {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Delta => "delta",
            Self::Cumulative => "cumulative",
        }
    }
}

/// One metric output's encoding: an instrument and the meaning of its points' typed attribute
/// values. Immutable, and identified by the SHA-256 of its canonical JSON.
#[derive(Clone, Debug, PartialEq)]
pub struct MetricDefinition {
    instrument: Instrument,
    name: String,
    unit: String,
    attributes: AttributeSet,
    canonical: Vec<u8>,
    encoding_id: [u8; 32],
}

/// Point attribute names the rebuild writes itself: the event rules, plus the overflow series'
/// attribute.
fn reserved(name: &str) -> bool {
    crate::definition::reserved(name) || name == crate::format2::OVERFLOW_ATTRIBUTE
}

/// A lowercase OpenTelemetry instrument name: `[a-z][a-z0-9_./-]*`, at most 255 bytes.
/// OpenTelemetry's Python SDK exports `name.lower()`, so a definition carries that.
fn valid_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= MAX_NAME_BYTES
        && bytes.next().is_some_and(|first| first.is_ascii_lowercase())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_./-".contains(&byte)
        })
}

/// Printable ASCII, at most 63 bytes; may be empty.
fn valid_unit(unit: &str) -> bool {
    unit.len() <= MAX_UNIT_BYTES && unit.bytes().all(|byte| (b' '..=b'~').contains(&byte))
}

/// Names the codec's built-in self-metrics use. A definition with one parses only when it is
/// exactly a built-in, so an Observation cannot add into, or be mistaken for, Struct's own
/// metrics.
fn reserved_name(name: &str) -> bool {
    name.starts_with("otel.sdk.") || name.starts_with("struct.capture.")
}

impl MetricDefinition {
    /// Parse and validate a definition. Refuses anything that is not exactly the v1 shape:
    /// unknown, missing or repeated keys; a temporality or monotonic flag other than its
    /// instrument's; a name or unit OpenTelemetry would refuse; a repeated or
    /// reserved attribute name; or a string or count over the limits.
    pub fn from_json(input: &[u8]) -> Result<Self, InvalidDefinition> {
        Self::from_root(&parse_json(input)?)
    }

    /// [`Self::from_json`] for JSON already parsed and size-checked.
    pub(crate) fn from_root(root: &Json) -> Result<Self, InvalidDefinition> {
        let [version, kind, instrument, name, unit, temporality, monotonic, fields, statics] =
            members(
                root,
                [
                    "version",
                    "kind",
                    "instrument",
                    "name",
                    "unit",
                    "temporality",
                    "monotonic",
                    "fields",
                    "static",
                ],
            )
            .ok_or(InvalidDefinition("not exactly the v1 metric keys"))?;
        if *version != Json::Int(1) || *kind != Json::Str("metric".into()) {
            return Err(InvalidDefinition("unsupported version or kind"));
        }
        let instrument = text(instrument)
            .and_then(Instrument::parse)
            .ok_or(InvalidDefinition("unknown instrument"))?;
        if *temporality != Json::Str(instrument.temporality().name().into())
            || *monotonic != Json::Bool(instrument.monotonic())
        {
            return Err(InvalidDefinition(
                "temporality or monotonic is not its instrument's",
            ));
        }
        let name = text(name)
            .filter(|name| valid_name(name))
            .ok_or(InvalidDefinition("an instrument name is not valid"))?;
        let unit = match unit {
            Json::Str(unit) if valid_unit(unit) => unit,
            _ => return Err(InvalidDefinition("a unit is not valid")),
        };
        let mut definition = Self {
            instrument,
            name: name.to_owned(),
            unit: unit.clone(),
            attributes: AttributeSet::parse(fields, statics, reserved)?,
            canonical: Vec::new(),
            encoding_id: [0; 32],
        };
        definition.seal();
        if definition.canonical.len() > MAX_DEFINITION_BYTES {
            return Err(InvalidDefinition("over the size limit"));
        }
        if reserved_name(&definition.name)
            && crate::format2::metrics::builtin(&definition.encoding_id).is_none()
        {
            return Err(InvalidDefinition(
                "the instrument name is reserved for Struct's own metrics",
            ));
        }
        Ok(definition)
    }

    /// A definition the codec ships: a counter with string fields and no statics. Its tests
    /// parse its canonical text back to the same definition.
    pub(crate) fn built_in(name: &str, unit: &str, fields: &[(&str, ValueType)]) -> Self {
        let mut definition = Self {
            instrument: Instrument::Counter,
            name: name.to_owned(),
            unit: unit.to_owned(),
            attributes: AttributeSet::built_in(fields),
            canonical: Vec::new(),
            encoding_id: [0; 32],
        };
        definition.seal();
        definition
    }

    fn seal(&mut self) {
        self.canonical = self.canonical_json().into_bytes();
        self.encoding_id = Sha256::digest(&self.canonical).into();
    }

    /// Sorted keys, no whitespace, non-ASCII as UTF-8, arrays in their own order: what Python's
    /// `json.dumps(sort_keys=True, separators=(",", ":"), ensure_ascii=False)` writes.
    fn canonical_json(&self) -> String {
        let mut out = String::from("{\"fields\":");
        self.attributes.write_fields(&mut out);
        out.push_str(",\"instrument\":");
        json::write_string(self.instrument.name(), &mut out);
        out.push_str(",\"kind\":\"metric\",\"monotonic\":");
        out.push_str(if self.instrument.monotonic() {
            "true"
        } else {
            "false"
        });
        out.push_str(",\"name\":");
        json::write_string(&self.name, &mut out);
        out.push_str(",\"static\":");
        self.attributes.write_statics(&mut out);
        out.push_str(",\"temporality\":");
        json::write_string(self.instrument.temporality().name(), &mut out);
        out.push_str(",\"unit\":");
        json::write_string(&self.unit, &mut out);
        out.push_str(",\"version\":1}");
        out
    }

    /// The canonical JSON the encoding ID is the hash of.
    pub fn canonical_bytes(&self) -> &[u8] {
        &self.canonical
    }

    /// SHA-256 of [`Self::canonical_bytes`]: the 32 bytes a batch's definition table carries.
    pub fn encoding_id(&self) -> [u8; 32] {
        self.encoding_id
    }

    /// [`Self::encoding_id`] as 64 lowercase hex characters, the form the server stores.
    pub fn encoding_id_hex(&self) -> String {
        crate::decode::hex(&self.encoding_id)
    }

    pub fn instrument(&self) -> Instrument {
        self.instrument
    }

    /// The exported metric name, lowercase.
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn unit(&self) -> &str {
        &self.unit
    }

    pub fn temporality(&self) -> Temporality {
        self.instrument.temporality()
    }

    pub fn monotonic(&self) -> bool {
        self.instrument.monotonic()
    }

    /// The point attributes a record carries, in order: name and type.
    pub fn fields(&self) -> &[(String, ValueType)] {
        &self.attributes.fields
    }

    /// The literal attributes every point of this definition gets, in order.
    pub fn static_attributes(&self) -> impl Iterator<Item = (&str, Value<'_>)> {
        self.attributes.static_attributes()
    }
}

/// Any stored encoding definition: an event's, a metric's or a span's, told apart by its
/// `kind`.
#[derive(Clone, Debug, PartialEq)]
pub enum Definition {
    Event(EncodingDefinition),
    Metric(MetricDefinition),
    Span(crate::SpanDefinition),
}

impl Definition {
    /// Parse a stored definition of any supported kind (event, metric or span), by the rules of
    /// that kind.
    pub fn from_json(input: &[u8]) -> Result<Self, InvalidDefinition> {
        let root = parse_json(input)?;
        let kind = match &root {
            Json::Object(pairs) => pairs.iter().find(|(key, _)| key == "kind").map(|(_, v)| v),
            _ => None,
        };
        if kind == Some(&Json::Str("metric".into())) {
            MetricDefinition::from_root(&root).map(Self::Metric)
        } else if kind == Some(&Json::Str("span".into())) {
            crate::SpanDefinition::from_root(&root).map(Self::Span)
        } else {
            EncodingDefinition::from_root(&root).map(Self::Event)
        }
    }

    pub fn encoding_id(&self) -> [u8; 32] {
        match self {
            Self::Event(definition) => definition.encoding_id(),
            Self::Metric(definition) => definition.encoding_id(),
            Self::Span(definition) => definition.encoding_id(),
        }
    }

    pub fn canonical_bytes(&self) -> &[u8] {
        match self {
            Self::Event(definition) => definition.canonical_bytes(),
            Self::Metric(definition) => definition.canonical_bytes(),
            Self::Span(definition) => definition.canonical_bytes(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = r#"{"version":1,"kind":"metric","instrument":"histogram","name":"checkout.duration","unit":"ms","temporality":"delta","monotonic":false,"fields":[{"name":"route","type":"string"}],"static":[{"name":"region","type":"string","value":"us"}]}"#;

    #[test]
    fn key_order_and_whitespace_do_not_change_the_identity() {
        let compact = MetricDefinition::from_json(VALID.as_bytes()).unwrap();
        let spaced = r#" { "static":[{"value":"us","type":"string","name":"region"}], "fields":[{"type":"string","name":"route"}],
            "monotonic":false, "temporality":"delta", "unit":"ms", "name":"checkout.duration",
            "instrument":"histogram", "kind":"metric", "version":1 } "#;
        assert_eq!(
            MetricDefinition::from_json(spaced.as_bytes()).unwrap(),
            compact
        );
        assert_eq!(
            std::str::from_utf8(compact.canonical_bytes()).unwrap(),
            r#"{"fields":[{"name":"route","type":"string"}],"instrument":"histogram","kind":"metric","monotonic":false,"name":"checkout.duration","static":[{"name":"region","type":"string","value":"us"}],"temporality":"delta","unit":"ms","version":1}"#
        );
        let again = MetricDefinition::from_json(compact.canonical_bytes()).unwrap();
        assert_eq!(again.encoding_id(), compact.encoding_id());
        assert_eq!(compact.temporality(), Temporality::Delta);
        assert_eq!(
            Definition::from_json(VALID.as_bytes()).unwrap(),
            Definition::Metric(compact)
        );
    }

    #[test]
    fn every_instrument_has_its_own_temporality_and_monotonicity() {
        for (instrument, temporality, monotonic) in [
            ("counter", "delta", true),
            ("up_down_counter", "cumulative", false),
            ("gauge", "cumulative", false),
            ("histogram", "delta", false),
        ] {
            let text = format!(
                r#"{{"version":1,"kind":"metric","instrument":"{instrument}","name":"m","unit":"","temporality":"{temporality}","monotonic":{monotonic},"fields":[],"static":[]}}"#
            );
            let parsed = MetricDefinition::from_json(text.as_bytes()).unwrap();
            assert_eq!(parsed.instrument().name(), instrument);
            for (from, to) in [
                (format!("\"{temporality}\""), "\"other\"".to_owned()),
                (
                    format!("\"monotonic\":{monotonic}"),
                    format!("\"monotonic\":{}", !monotonic),
                ),
            ] {
                let changed = text.replacen(&from, &to, 1);
                assert!(
                    MetricDefinition::from_json(changed.as_bytes()).is_err(),
                    "{changed}"
                );
            }
        }
    }

    #[test]
    fn anything_but_the_exact_v1_metric_shape_is_refused() {
        let refused = |from: &str, to: &str| {
            assert!(VALID.contains(from), "{from}");
            let changed = VALID.replacen(from, to, 1);
            assert!(
                MetricDefinition::from_json(changed.as_bytes()).is_err(),
                "{changed}"
            );
        };
        refused("\"version\":1", "\"version\":2");
        refused("\"kind\":\"metric\"", "\"kind\":\"event\"");
        refused("\"version\":1,", "\"version\":1,\"description\":\"\",");
        refused("\"instrument\":\"histogram\"", "\"instrument\":\"summary\"");
        refused("checkout.duration", "Checkout.duration");
        refused("checkout.duration", "1checkout");
        refused("checkout.duration", "checkout duration");
        refused("checkout.duration", "");
        refused("checkout.duration", &"a".repeat(256));
        refused(
            "\"unit\":\"ms\"",
            &format!("\"unit\":\"{}\"", "m".repeat(64)),
        );
        refused("\"unit\":\"ms\"", "\"unit\":\"µs\"");
        refused("\"unit\":\"ms\"", "\"unit\":null");
        // A histogram has no bucket bounds: it is exponential.
        refused("\"monotonic\":false,", "\"monotonic\":false,\"bounds\":[],");
        refused("\"route\"", "\"otel.metric.overflow\"");
        refused("\"route\"", "\"struct.capture.refs\"");
        refused("\"route\"", "\"region\"");
        let counter = VALID.replacen("\"histogram\"", "\"counter\"", 1);
        assert!(MetricDefinition::from_json(counter.as_bytes()).is_err());
        let counter = counter.replacen("\"monotonic\":false", "\"monotonic\":true", 1);
        assert!(MetricDefinition::from_json(counter.as_bytes()).is_ok());
    }

    #[test]
    fn struct_own_metric_names_parse_only_as_the_built_ins() {
        let mine = VALID.replacen("checkout.duration", "struct.capture.admitted", 1);
        assert!(MetricDefinition::from_json(mine.as_bytes()).is_err());
        let mine = VALID.replacen("checkout.duration", "otel.sdk.exporter.log.exported", 1);
        assert!(MetricDefinition::from_json(mine.as_bytes()).is_err());
        for builtin in crate::format2::metrics::all() {
            let parsed = MetricDefinition::from_json(builtin.canonical_bytes()).unwrap();
            assert_eq!(&parsed, builtin);
        }
    }

    #[test]
    fn a_stored_definition_of_either_kind_parses() {
        let event = r#"{"version":1,"kind":"event","definition_id":"d","output_id":"o","event_name":"e","severity":"INFO","fields":[],"static":[]}"#;
        assert!(matches!(
            Definition::from_json(event.as_bytes()),
            Ok(Definition::Event(_))
        ));
        assert!(Definition::from_json(b"[]").is_err());
        assert!(EncodingDefinition::from_json(VALID.as_bytes()).is_err());
        assert!(MetricDefinition::from_json(event.as_bytes()).is_err());
    }
}
