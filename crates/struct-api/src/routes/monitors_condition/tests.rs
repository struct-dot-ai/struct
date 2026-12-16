use serde_json::json;

use super::*;

#[test]
fn the_catalogs_hold_every_template_and_preset() {
    let catalog = MonitorCatalog::default();
    let templates = catalog.templates()["templates"]
        .as_array()
        .expect("templates");
    let presets = catalog.presets()["presets"].as_array().expect("presets");
    assert_eq!(templates.len(), 5);
    assert_eq!(presets.len(), 6);
    for template in templates {
        assert!(template["displayName"].is_string());
        assert!(template["recommendedNoDataBehavior"].is_string());
    }
}

#[test]
fn json_keeps_integers_apart_from_floats_through_the_language() {
    let value = json!({"a": 5, "b": 5.0, "c": 1e16, "d": [1, 2.5]});
    assert_eq!(from_ql(&to_ql(&value)), value);
    assert_ne!(json!(5), json!(5.0));
}
