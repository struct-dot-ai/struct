//! The installation's texts and lines these tests pin: the check's own, in the default words, which
//! name no share of the tables.

/// Default warning for a failed catalog read.
pub const CATALOG_WARNING: &str = "Could not read rollup overflow records, coverage or dimension changes; its conditions read raw rows for 60 s";

/// The line for a catalog read refused for capacity.
pub const CATALOG_PRESSURE: &str =
    "ClickHouse refused the rollup catalog read for capacity; this condition reads raw rows, and the \
     next one reads the catalog again";

/// The line for a failed lifecycle read.
pub const LIFECYCLE_FAILED: &str = "Monitor lifecycle lookup failed; lifecycle unavailable";

/// The line the bound's fallback logs for `firing`'s page `page`, `held_by` where it was.
pub fn unsent_line(firing: &str, page: &str, held_by: &str, waited: &str) -> String {
    format!(
        "monitor_evaluator.handed_sends_unsent monitor_id=m1 firing={firing} page={page} \
         held_by={held_by} waited={waited}s: at the check's bound the firing's page was still unattempted \
         or being sent, or could not be read; the check commits its recovery anyway, so the page and its \
         all-clear may reach a receiver as one recovered breach"
    )
}

/// The line for `firing_id`'s transition committed at 12:05 owing `action`'s message, whose
/// transaction wrote no delivery row.
pub fn owed_missing(firing_id: &str, action: &str) -> String {
    format!(
        "monitor_evaluator.delivery_owed_missing monitor_id=m1 firing={firing_id} action={action} \
         point=2026-10-02T12:05:00+00:00: a committed transition owes this message but its transaction \
         wrote no delivery row"
    )
}
