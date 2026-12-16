#![forbid(unsafe_code)]

pub mod catalog;
mod installation_statements;
#[path = "../../struct-ql/src/sha256.rs"]
mod sha256;
pub mod store;

const CATALOG_PIN: &str = "a2ef2285db91cec72bc2671a865327728013c48dd8698a13fc3ce83afa5a783d";
