//! Configurable starting limits. The numbers come from the agreed runtime design
//! (A9-R1, A9-R2) and are calibrated against the real runtime before customer release.

#![forbid(unsafe_code)]

/// Limits on what one observation may read and evaluate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReadLimits {
    /// Distinct `(execution point, path)` reads per observation, across its start and end.
    pub max_inputs: usize,
    /// Steps after a read's root. The binding name under `args`, `locals` and `start` is
    /// part of the root.
    pub max_path_steps: usize,
    /// UTF-8 bytes in one captured string.
    pub max_string_bytes: usize,
    /// Comparison, Boolean, presence and branch operations per observation.
    pub max_condition_ops: usize,
    /// Entries in one traversed dictionary. A larger one is refused before it is scanned.
    pub max_dict_entries: usize,
    /// Captured fields at one execution point. A field costs no read when it shares a path,
    /// so it needs its own limit. It also bounds saved start values.
    pub max_fields: usize,
    /// Rules at one execution point and across a whole definition's execution points.
    pub max_rules: usize,
    /// Output actions at one execution point, across its rules.
    pub max_actions: usize,
    /// Syntax nesting of conditions and conditional reads; field references are leaves.
    pub max_expression_depth: usize,
    /// Longest chain of captured fields, including its leaf. Separate from syntax nesting.
    pub max_field_dependency_depth: usize,
}

impl Default for ReadLimits {
    fn default() -> Self {
        Self {
            max_inputs: 8,
            max_path_steps: 4,
            max_string_bytes: 4 * 1024,
            max_condition_ops: 32,
            max_dict_entries: 1024,
            // Every contract fixture fits well inside these limits.
            max_fields: 64,
            max_rules: 32,
            max_actions: 8,
            max_expression_depth: 16,
            max_field_dependency_depth: 16,
        }
    }
}

/// Limits shared by every observation in one SDK process. An invocation that has been
/// stopped but still needs context cleanup keeps counting against these.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TrackingLimits {
    pub max_entries: usize,
    pub max_bytes: usize,
}

impl Default for TrackingLimits {
    fn default() -> Self {
        Self {
            max_entries: 1000,
            max_bytes: 4 * 1024 * 1024,
        }
    }
}
