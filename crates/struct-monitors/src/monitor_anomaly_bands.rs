//! Determine whether a condition needs anomaly bands and when they become stale. Use struct-ql's
//! `band_training` for the band key and `MonitorStore::anomaly_bands` to load them.

use struct_ql::json::Json;

pub use struct_ql::band_training::band_version;

/// `STALE_AFTER`: bands trained longer ago than this are stale (48 hours).
pub const STALE_AFTER_SECONDS: i64 = 48 * 3600;

/// `has_anomaly(document)`: whether bands are trained for this stored document. A document that
/// isn't an object, or whose detect isn't one, has none; otherwise `anomaly_target` decides (one
/// anomaly leaf, alone or in `all` or `any`, with a string `on`). Non-iterable `conditions`
/// propagate an error to the check.
pub fn has_anomaly(document: &Json) -> Result<bool, struct_ql::band_training::Raised> {
    if !matches!(document, Json::Object(_))
        || !matches!(document.get("detect"), Some(Json::Object(_)))
    {
        return Ok(false);
    }
    Ok(struct_ql::band_training::anomaly_target(document)?.is_some())
}
