//! What a card's wording can be told from outside the condition.
//!
//! The rules that write a card's sentence read the monitor's structure alone. Two inputs can make
//! it read better, and both are optional (absent, the rules write it):
//!
//! - [`Presentation`], the monitor's `presentation` block, written when it is saved: a headline
//!   with `{slots}` for live values, one per leaf for `all` and `any`, an optional
//!   `resolvedHeadline` on recovery, custom `detail` for the small line, a `note` for an operator's
//!   context or runbook, external `links` beside Open in Struct, the noun for its group key and
//!   its subject in plain words. [`stored_presentation`] reads it from a condition monitor's source.
//! - [`MetricDisplay`], what a metric catalog says of the metrics a card names: each one's display
//!   name and unit, as its source reports them. The host reads its catalog and passes what it says;
//!   nothing here reads one. [`no_metric_display`] knows none, so metrics keep their own names.
//!
//! Slots are the condition language's: `{value}` (the compared value with its unit), each query's
//! or formula's value by name (`{A}`), and a group key's value as `{group.<key>}`.

use std::collections::BTreeMap;

use struct_ql::json::Json;
use struct_ql::presentation::valid_link_url;

use crate::py;
use crate::shared::MonitorSource;

/// The most link buttons a presentation keeps.
const LINK_LIMIT: usize = 3;

/// One external link button of a [`Presentation`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresentationLink {
    pub label: String,
    pub url: String,
}

/// A monitor's `presentation` block, as [`Presentation::from_json`] reads it: each text without
/// its surrounding whitespace, and a blank one left out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Presentation {
    /// The card's sentence, with `{slots}`.
    pub headline: Option<String>,
    /// The sentence for each leaf of `all` or `any`, by the leaf's `on`, in the order stored.
    pub headlines: Vec<(String, String)>,
    /// The sentence once the alert recovered.
    pub resolved_headline: Option<String>,
    /// Text for the small line.
    pub detail: Option<String>,
    /// An operator's context or runbook line.
    pub note: Option<String>,
    /// Link buttons beside Open in Struct: at most three.
    pub links: Vec<PresentationLink>,
    /// The noun for one group (`endpoint`), which wins over its key's.
    pub group_noun: Option<String>,
    /// What the monitor watches, in plain words.
    pub subject: Option<String>,
}

impl Presentation {
    /// The sentence for the leaf that fired (by its `on`), else the monitor's headline. A leaf's
    /// empty sentence counts as none.
    pub fn headline_for(&self, leaf: Option<&str>) -> Option<&str> {
        leaf.and_then(|leaf| {
            self.headlines
                .iter()
                .find(|(on, _)| on == leaf)
                .map(|(_, text)| text.as_str())
        })
        .filter(|text| !text.is_empty())
        .or(self.headline.as_deref())
    }

    /// A stored `presentation` block, or `None` when `raw` is not an object or holds nothing this
    /// keeps. Each text is kept without its surrounding whitespace when any is left; `headlines`
    /// keeps the leaves whose sentence is such text; `links` reads its first three entries and
    /// keeps each that has a label and an address [`valid_link_url`] accepts (`http://` or
    /// `https://` with a valid host and an optional port), both without their surrounding
    /// whitespace. Anything else is left out.
    ///
    /// One input gets an answer where Python raises: a link whose port has more than 4,300 digits.
    /// Python's check reads the port with `int()`, which refuses text that long (`ValueError`, at
    /// Python's default limit). [`valid_link_url`] reads the port's value instead, so such a link
    /// is kept when that value is a port from 1 to 65535 (a 1 after 4,300 zeros) and dropped
    /// otherwise. A document decoded by the condition contract never holds one, as its link
    /// addresses are at most 500 characters (`LINK_URL_MAX`); a raw block can.
    pub fn from_json(raw: &Json) -> Option<Presentation> {
        raw.as_object()?;
        let text = |key: &str| match raw.get(key) {
            Some(Json::Str(value)) => Some(py::strip(value))
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            _ => None,
        };
        let mut headlines: Vec<(String, String)> = Vec::new();
        if let Some(leaves) = raw.get("headlines").and_then(Json::as_object) {
            for (on, value) in leaves {
                let Json::Str(value) = value else {
                    continue;
                };
                let value = py::strip(value);
                if !value.is_empty() && !headlines.iter().any(|(kept, _)| kept == on) {
                    headlines.push((on.clone(), value.to_string()));
                }
            }
        }
        let mut links = Vec::new();
        if let Some(items) = raw.get("links").and_then(Json::as_array) {
            for item in items.iter().take(LINK_LIMIT) {
                let (Some(Json::Str(label)), Some(Json::Str(url))) =
                    (item.get("label"), item.get("url"))
                else {
                    continue;
                };
                let (label, url) = (py::strip(label), py::strip(url));
                if !label.is_empty() && valid_link_url(url) {
                    links.push(PresentationLink {
                        label: label.to_string(),
                        url: url.to_string(),
                    });
                }
            }
        }
        let presentation = Presentation {
            headline: text("headline"),
            headlines,
            resolved_headline: text("resolvedHeadline"),
            detail: text("detail"),
            note: text("note"),
            links,
            group_noun: text("groupNoun"),
            subject: text("subject"),
        };
        (presentation != Presentation::default()).then_some(presentation)
    }
}

/// A condition monitor's `presentation` block from its stored document; `Some(None)` for another
/// monitor, a source without a document, and a document without one. `None` for a source that is
/// neither an object nor empty, where Python raises. Python also raises for a link whose port has
/// more than 4,300 digits, which this reads as [`Presentation::from_json`] does.
pub fn stored_presentation(monitor: &MonitorSource) -> Option<Option<Presentation>> {
    if monitor.source_type != "condition" {
        return Some(None);
    }
    let config = &monitor.source_config;
    if !config.truthy() {
        return Some(None);
    }
    config.as_object()?;
    Some(match config.get("condition") {
        Some(document) if document.as_object().is_some() => {
            Presentation::from_json(document.get("presentation").unwrap_or(&Json::Null))
        }
        _ => None,
    })
}

/// What a metric catalog says of one metric.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MetricLabel {
    /// Words for a sentence; `None` when the source names none, so the metric keeps its own name.
    pub display_name: Option<String>,
    /// Its unit in the condition language's spelling, or `None` when unknown.
    pub unit: Option<String>,
    /// Anything else the source says of it, such as its `description`.
    pub extra: BTreeMap<String, String>,
}

impl MetricLabel {
    /// The label a catalog's entry makes: `None` when the entry names neither words nor a unit
    /// (and for no entry: pass `None` for each), else both as they are, with the entry's
    /// description, when it has one, as `extra["description"]`.
    pub fn from_catalog(
        display_name: Option<&str>,
        unit: Option<&str>,
        description: Option<&str>,
    ) -> Option<MetricLabel> {
        if display_name.is_none() && unit.is_none() {
            return None;
        }
        let mut extra = BTreeMap::new();
        if let Some(description) = description.filter(|text| !text.is_empty()) {
            extra.insert("description".to_string(), description.to_string());
        }
        Some(MetricLabel {
            display_name: display_name.map(str::to_string),
            unit: unit.map(str::to_string),
            extra,
        })
    }
}

/// What a metric catalog says of the metrics a card names, by metric name. The host fills it from
/// its catalog before a card is worded; a metric it doesn't hold keeps its own name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MetricDisplay {
    pub labels: BTreeMap<String, MetricLabel>,
}

impl MetricDisplay {
    /// What the catalog says of `metric_name`, if anything.
    pub fn label(&self, metric_name: &str) -> Option<&MetricLabel> {
        self.labels.get(metric_name)
    }
}

/// No catalog: every metric keeps its own name.
pub fn no_metric_display() -> MetricDisplay {
    MetricDisplay::default()
}
