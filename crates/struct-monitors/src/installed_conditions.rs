//! Inputs to a condition check include the decoded source or expanded template, rollup catalog,
//! log `IngestedAt` readiness for each-new-row checks and Observation encodings.

include!("condition_checks.rs");

pub(crate) use readiness::ingested_at_not_ready;

/// The scope was fixed when the installation was bound, independently of the check's labels.
pub fn read_scope<H: Host>(host: &Bound<'_, H>, _owner_str: &str) -> struct_ql::scope::ReadScope {
    host.scope.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    include!("condition_tests.rs");
}
