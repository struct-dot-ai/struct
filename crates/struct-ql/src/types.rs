//! Locations and binding modes for dashboard variables in a filter.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VariablePosition {
    Eq,
    In,
    Array,
    Unsupported,
    Unparsed,
}

impl VariablePosition {
    /// The position as Python writes it: `eq`, `in`, `array`, `unsupported` or `unparsed`.
    pub fn as_str(self) -> &'static str {
        match self {
            VariablePosition::Eq => "eq",
            VariablePosition::In => "in",
            VariablePosition::Array => "array",
            VariablePosition::Unsupported => "unsupported",
            VariablePosition::Unparsed => "unparsed",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterVariable {
    pub name: String,
    /// Character index of the dollar sign, counting from zero.
    pub start: usize,
    /// First character after the variable name.
    pub end: usize,
    pub position: VariablePosition,
}
