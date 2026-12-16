//! Observation spans' runtime-neutral parts: the bounded table of open spans (`table`) and each
//! binding's span outputs, prepared from its definition record and encodings (`plan`). The span
//! record and encoding are `span_record` and `span_encoding`. Who starts, updates and ends a
//! span, and what context it becomes, is each runtime's: CPython's span owner, Node's core.

pub mod capture;
pub mod plan;
pub mod table;
