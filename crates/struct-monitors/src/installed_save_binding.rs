//! How the save-time check ([`not_ported_before_reading`]) reads in a standalone build: bound to the
//! scope its host reports, or not at all.
//!
//! A save asks this check after it admits a condition and before the policy limits, to refuse what
//! Struct can't check in that condition. Here every check is bound to the one scope it reads in
//! ([`Installed`]). This binding reads that scope from the host it is given ([`Host::read_scope`])
//! once, before it binds, and is the only reader of that hook here: nothing bound to an installation
//! asks its host for a scope, not this check once bound, a scheduled check, a reader or a catalog.
//! The host is one of two:
//!
//! - a binding ([`Installed`]), which reports the scope it was bound to without asking the host it
//!   binds: the check runs in that scope;
//! - the API server's own host, which carries the scope of the server's telemetry reader as the
//!   reader reports it, settings and shares included, and none when the server has no reader. A
//!   server with no telemetry reader has no scope to bind, so the check is skipped: it refuses
//!   nothing, and the save goes on to its other checks as it does for a condition Struct can check.
//!
//! [`not_ported_before_reading`]: crate::monitor_evaluation_service::not_ported_before_reading

use crate::{Host, Installed};

/// Runs `check` with `host` bound to the scope `host` reports: a binding's own, or the server's
/// telemetry reader's; none, without running `check`, when the server has no reader.
pub(crate) fn bound<H: Host, R>(
    host: &H,
    owner_str: &str,
    check: impl FnOnce(&crate::Bound<'_, H>) -> Option<R>,
) -> Option<R> {
    let scope = host.read_scope(owner_str)?;
    check(&Installed::new(host, scope))
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use struct_ql::json::Json;
    use struct_ql::scope::ReadScope;
    use struct_ql::{Parser, TextParser, Timestamp};

    use super::bound;
    use crate::model::Monitor;
    use crate::monitor_conditions::unsupported_error;
    use crate::monitor_evaluation_service::not_ported_before_reading;
    use crate::{Host, Installed};

    /// What a check of [`forecasts_a_formula_of_numbers`] fails with before its first read.
    const FORECAST_ON_NUMBERS: &str = "Struct can't check this monitor yet: its check stopped on \
         something Struct doesn't handle yet (a forecast whose `on` reads no query)";

    /// A host as a save asks with it: the scope of the server's telemetry reader, if it has one, and
    /// how many times it was asked for a scope.
    struct ServerHost {
        scope: Option<ReadScope>,
        asked: AtomicUsize,
    }

    impl ServerHost {
        fn new(scope: Option<ReadScope>) -> ServerHost {
            ServerHost {
                scope,
                asked: AtomicUsize::new(0),
            }
        }

        fn asked(&self) -> usize {
            self.asked.load(Ordering::SeqCst)
        }
    }

    impl Host for ServerHost {
        fn now(&self) -> Timestamp {
            Timestamp::from_unix_micros(1_764_770_400_000_000).unwrap()
        }
        fn monotonic(&self) -> f64 {
            0.0
        }
        fn sleep(&self, _seconds: f64) -> impl Future<Output = ()> + Send {
            std::future::ready(())
        }
        fn random(&self) -> f64 {
            0.5
        }
        fn new_uuid(&self) -> String {
            String::new()
        }
        fn read_scope(&self, _owner_str: &str) -> Option<ReadScope> {
            self.asked.fetch_add(1, Ordering::SeqCst);
            self.scope.clone()
        }
    }

    /// A monitor whose condition forecasts a formula of numbers, which reads no query: a check of it
    /// stops before its first read.
    fn forecasts_a_formula_of_numbers(host: &ServerHost) -> Monitor {
        let source = r#"{"condition": {"version": "struct-condition/1", "kind": "monitor",
            "window": "1h", "cadence": "5m",
            "queries": [{"name": "A", "signal": "traces", "aggregation": "count()"}],
            "formulas": [{"name": "F", "expression": "1 + 1", "unit": "1"}],
            "detect": {"kind": "forecast", "on": "F", "method": "linear", "horizon": "1h",
                       "op": ">", "value": 10}}}"#;
        Monitor {
            source_type: "condition".into(),
            source_config: Json::parse(source).unwrap(),
            evaluation_window_seconds: 3600,
            cadence_seconds: 300,
            ..Monitor::unsaved(host.now())
        }
    }

    fn parser() -> Arc<dyn Parser> {
        TextParser::shared()
    }

    /// A reader's scope with a setting of its own: keys it holds back.
    fn a_readers_scope() -> ReadScope {
        let mut scope = ReadScope::single("analytics");
        scope.hidden.push("fixture.".to_string());
        scope
    }

    #[test]
    fn without_a_telemetry_reader_a_save_is_refused_nothing() {
        let host = ServerHost::new(None);
        let monitor = forecasts_a_formula_of_numbers(&host);
        assert_eq!(not_ported_before_reading(&monitor, &parser(), &host), None);
        assert_eq!(host.asked(), 1);
    }

    #[test]
    fn with_a_telemetry_reader_a_save_is_refused_what_its_check_fails_on() {
        let host = ServerHost::new(Some(ReadScope::single("struct")));
        let monitor = forecasts_a_formula_of_numbers(&host);
        let refusal = not_ported_before_reading(&monitor, &parser(), &host).expect("a refusal");
        assert_eq!(unsupported_error(&refusal), FORECAST_ON_NUMBERS);
        assert_eq!(host.asked(), 1);
    }

    #[test]
    fn an_already_bound_reader_is_refused_what_its_check_fails_on() {
        let host = ServerHost::new(None);
        let binding = Installed::new(&host, ReadScope::single("struct"));
        let monitor = forecasts_a_formula_of_numbers(&host);
        let refusal = not_ported_before_reading(&monitor, &parser(), &binding).expect("a refusal");
        assert_eq!(unsupported_error(&refusal), FORECAST_ON_NUMBERS);
        assert_eq!(host.asked(), 0);
    }

    #[test]
    fn an_already_bound_reader_is_bound_again_in_its_own_scope() {
        let host = ServerHost::new(Some(ReadScope::single("another")));
        let binding = Installed::new(&host, a_readers_scope());
        assert_eq!(
            bound(&binding, "", |bound| Some(bound.scope.clone())),
            Some(a_readers_scope())
        );
        assert_eq!(host.asked(), 0);
    }

    #[test]
    fn the_binding_keeps_the_readers_scope_as_it_is_given() {
        let host = ServerHost::new(Some(a_readers_scope()));
        assert_eq!(
            bound(&host, "", |bound| Some(bound.scope.clone())),
            Some(a_readers_scope())
        );
        assert_eq!(host.asked(), 1);
    }
}
