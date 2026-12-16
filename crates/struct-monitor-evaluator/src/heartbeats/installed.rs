//! Heartbeats on one installation: the store's trait and the values a store keeps
//! ([`HeartbeatStore`]). The installation's evaluator passes no store ([`crate::installation`]),
//! so it records no heartbeat, and past its limit the parser-memory guard keeps the process
//! running ([`crate::parser_memory`]).

include!("shared.rs");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_heartbeat_value_reads_back_as_written() {
        let value = heartbeat_value(1_764_612_000.5, true);
        assert_eq!(value, "{\"at\": 1764612000.5, \"claims_ok\": true}");
        assert_eq!(heartbeat_at(&value), Some(1_764_612_000.5));
        assert_eq!(heartbeat_at("not json"), None);
        let parsed: serde_json::Value = serde_json::from_str(&heartbeat_value(1.0, false)).unwrap();
        assert_eq!(parsed["claims_ok"], serde_json::Value::Bool(false));
    }
}
