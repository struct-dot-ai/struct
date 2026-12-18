//! The monitor templates and condition presets an installation offers: the bodies of
//! `GET /monitors/templates` and `GET /monitors/presets`.
//!
//! A server is given its catalog with [`crate::App::with_monitor_catalog`]; until then it offers
//! Struct's own ([`MonitorCatalog::default`]: `src/routes/monitors_catalog.json`).
//! A new template monitor, an update that checks one again, a template's
//! preview and a preset's expansion are made only of a template or preset the catalog lists, and a
//! monitor made of a template takes its default no-data behavior from it. A monitor already stored
//! with a template the catalog doesn't list keeps its row, and its checks run the language's
//! condition for it as before, failing, saying so, when the server can't check it.

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use serde_json::Value;

/// Struct's own catalog.
const OWN: &str = include_str!("routes/monitors_catalog.json");

/// `{"templates": <the templates' body>, "presets": <the presets' body>}`: each body as the route
/// answers it, `{"templates": [{"id", ...}]}` and `{"presets": [{"id", "version", "form"}]}`.
#[derive(Clone, Debug)]
pub struct MonitorCatalog(Arc<Value>);

impl MonitorCatalog {
    /// The catalog `text` holds.
    pub fn from_json(text: &str) -> Result<MonitorCatalog, serde_json::Error> {
        serde_json::from_str(text).map(|catalog| MonitorCatalog(Arc::new(catalog)))
    }

    /// The catalog that offers no template or preset: each body `null`.
    pub fn offering_nothing() -> MonitorCatalog {
        MonitorCatalog(Arc::new(Value::Null))
    }

    /// Struct's own catalog, read once; [`MonitorCatalog::offering_nothing`] when it doesn't read.
    pub(crate) fn own() -> &'static MonitorCatalog {
        static CATALOG: OnceLock<MonitorCatalog> = OnceLock::new();
        CATALOG.get_or_init(|| {
            MonitorCatalog::from_json(OWN).unwrap_or_else(|_| MonitorCatalog::offering_nothing())
        })
    }

    /// The body of `GET /monitors/templates`: every template and its create-form defaults.
    pub fn templates(&self) -> &Value {
        self.0.get("templates").unwrap_or(&Value::Null)
    }

    /// The body of `GET /monitors/presets`: every condition preset, its version and its form.
    pub fn presets(&self) -> &Value {
        self.0.get("presets").unwrap_or(&Value::Null)
    }

    /// The template of this id.
    pub(crate) fn template(&self, id: &str) -> Option<&Value> {
        listed(self.templates(), "templates")
            .find(|template| template.get("id").and_then(Value::as_str) == Some(id))
    }

    /// Each template's id and display name (`displayName`), for the words of a template monitor's
    /// alert card.
    pub fn template_names(&self) -> BTreeMap<String, String> {
        listed(self.templates(), "templates")
            .filter_map(|template| {
                let id = template.get("id")?.as_str()?;
                let name = template.get("displayName")?.as_str()?;
                Some((id.to_string(), name.to_string()))
            })
            .collect()
    }

    /// Whether the catalog offers a template of this id.
    pub fn is_template(&self, id: &str) -> bool {
        self.template(id).is_some()
    }

    /// Whether the catalog offers a preset of this id.
    pub fn is_preset(&self, id: &str) -> bool {
        self.preset_ids().contains(&id)
    }

    /// The ids of the presets the catalog offers, sorted.
    pub(crate) fn preset_ids(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = listed(self.presets(), "presets")
            .filter_map(|preset| preset.get("id").and_then(Value::as_str))
            .collect();
        ids.sort_unstable();
        ids
    }

    /// `monitor_service._resolve_no_data_behavior`: a requested no-data behavior, else the
    /// recommendation of the template, or of the preset's template, a monitor of `source_type` and
    /// `source_config` is made of, when this catalog offers it; else `ignore`.
    pub fn resolve_no_data_behavior(
        &self,
        source_type: &str,
        source_config: &Value,
        requested: Option<&str>,
    ) -> String {
        crate::routes::resolve_no_data_behavior(self, source_type, source_config, requested)
    }

    /// `monitor_service._card_summary`: the plain-language line a monitor of `source_type` reads
    /// with, a template monitor's from its template's display name in this catalog; `None` for a
    /// source that doesn't decode or a template the catalog doesn't offer.
    pub fn card_summary(
        &self,
        source_type: &str,
        source_config: &Value,
        threshold: &Value,
        window_seconds: i64,
        group_by_keys: &[String],
    ) -> Option<String> {
        crate::routes::card_summary(
            self,
            source_type,
            source_config,
            threshold,
            window_seconds,
            group_by_keys,
        )
    }
}

impl Default for MonitorCatalog {
    fn default() -> MonitorCatalog {
        MonitorCatalog::own().clone()
    }
}

/// The items of a body's list (`body[key]`), none when it holds none.
fn listed<'a>(body: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    body.get(key)
        .and_then(Value::as_array)
        .map(|items| items.iter())
        .into_iter()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::MonitorCatalog;

    #[test]
    fn each_template_is_named_by_its_display_name() {
        let names = MonitorCatalog::default().template_names();
        assert_eq!(
            names.get("llm_latency").map(String::as_str),
            Some("LLM latency")
        );
        let listed = MonitorCatalog::default().templates()["templates"]
            .as_array()
            .map_or(0, Vec::len);
        assert_eq!(names.len(), listed);
        let partial = MonitorCatalog::from_json(
            r#"{"templates": {"templates": [{"id": "a", "displayName": "A"}, {"id": "b"}, {"displayName": "C"}]}}"#,
        )
        .unwrap();
        assert_eq!(
            partial.template_names().into_iter().collect::<Vec<_>>(),
            vec![("a".to_string(), "A".to_string())]
        );
        assert!(MonitorCatalog::offering_nothing()
            .template_names()
            .is_empty());
    }
}
