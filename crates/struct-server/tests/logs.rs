//! The server's log lines, read as they are written: each names its role, and none holds a key.
//! It is the only test in this binary, so the subscriber it installs for the whole process sees
//! every line, whichever thread writes it.

mod support;

use std::sync::{Arc, Mutex};

use serde_json::Value;
use struct_api::store::KeyStore;
use struct_server::cli::Role;
use struct_server::config::LogFormat;
use struct_server::logging::Lines;
use struct_server::server::start;
use struct_server::stores::Stopping;
use support::{collector, dropped_lines, ingest_key, send, settings, FakeStores, Scratch};
use tracing_subscriber::layer::SubscriberExt;

/// Captures what the server's log format writes.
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

#[tokio::test]
async fn every_log_line_names_its_role_and_none_holds_a_key() {
    let captured = Captured::default();
    let subscriber = tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::new("info"))
        .with(
            tracing_subscriber::fmt::layer()
                .event_format(Lines {
                    format: LogFormat::Json,
                })
                .with_writer(captured.clone()),
        );
    tracing::subscriber::set_global_default(subscriber).unwrap();

    let collector = collector().await;
    let dir = Scratch::new("logs");
    let config = settings(&dir.0, &collector.url, &[]);
    let mut stores = FakeStores::new(&dir.0, None);
    let running = start(
        Role::All,
        &config,
        &mut stores,
        dropped_lines(),
        &Stopping::never(),
    )
    .await
    .unwrap();
    let address = running.addresses().main;
    let key = ingest_key(&running, &dir.0).await;
    assert_eq!(send(address, "traces", &key).await, 200);
    // A key sent where it does not belong, and a wrong one, are not written either.
    let admin = std::fs::read_to_string(dir.0.join("admin-key")).unwrap();
    assert_eq!(send(address, "traces", admin.trim()).await, 401);
    let wrong = stores
        .keys
        .signing_secret()
        .await
        .unwrap()
        .unwrap()
        .mint("local", None)
        .unwrap();
    assert_eq!(send(address, "traces", &wrong).await, 401);
    running.stop().await;

    let text = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(lines.len() > 5, "{text}");
    for line in &lines {
        let role = line["role"].as_str().unwrap_or_default();
        assert!(
            ["server", "api", "ingest", "observations", "evaluator"].contains(&role),
            "{line}"
        );
    }
    let roles_of = |message: &str| -> Vec<String> {
        lines
            .iter()
            .filter(|line| line["message"] == message)
            .map(|line| line["role"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(roles_of("request"), vec!["api"]);
    assert_eq!(roles_of("Auth failed"), vec!["ingest", "ingest"]);
    assert_eq!(roles_of("struct-server is serving"), vec!["server"]);
    assert_eq!(roles_of("ingest is ready to serve"), vec!["ingest"]);
    assert_eq!(
        roles_of("the Observation consumer reads ingest's queue"),
        vec!["observations"]
    );
    for secret in [key.as_str(), admin.trim(), wrong.as_str()] {
        assert!(!text.contains(secret), "a key reached the log");
        assert!(
            !text.contains(&secret[..20]),
            "most of a key reached the log"
        );
    }
}
