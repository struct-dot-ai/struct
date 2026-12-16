//! Under `RUST_LOG=warn`, a line written inside a role's span still names that role. It is the only
//! test in this binary, so the subscriber it installs sees every line.

use std::sync::{Arc, Mutex};

use serde_json::Value;
use struct_server::config::LogFormat;
use struct_server::logging::{Lines, LogRole};
use tracing_subscriber::layer::SubscriberExt;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[test]
fn a_warning_inside_a_role_span_names_the_role_under_a_warn_filter() {
    let captured = Captured::default();
    let subscriber = tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new("warn"))
        .with(
            tracing_subscriber::fmt::layer()
                .event_format(Lines {
                    format: LogFormat::Json,
                })
                .with_writer(captured.clone()),
        );
    tracing::subscriber::set_global_default(subscriber).unwrap();
    for role in [
        LogRole::Ingest,
        LogRole::Api,
        LogRole::Observations,
        LogRole::Evaluator,
    ] {
        let _span = role.span().entered();
        // A target of the server's own, which would otherwise read as the server's line.
        tracing::warn!(target: "struct_server::server", "a warning");
        tracing::info!(target: "struct_server::server", "filtered out");
    }
    let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 4, "{text}");
    for line in lines {
        assert_eq!(line["level"], "WARN");
        assert_eq!(line["message"], "a warning");
        assert!(
            ["ingest", "api", "observations", "evaluator"]
                .contains(&line["role"].as_str().unwrap()),
            "{line}"
        );
    }
    let roles: Vec<String> = text
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line).unwrap()["role"]
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
    assert_eq!(roles, vec!["ingest", "api", "observations", "evaluator"]);
}
