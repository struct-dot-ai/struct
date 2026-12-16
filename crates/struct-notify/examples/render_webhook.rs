//! Write the request the webhook sender makes for a golden case: its headers, a blank line, and
//! its body, exactly.
//!
//! ```text
//! cargo run --example render_webhook -- tests/golden/cases/page-breach.json out.webhook \
//!     [--external-label key=value]...
//! ```

use std::collections::BTreeMap;
use std::process::ExitCode;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use struct_notify::webhook::{self, Webhook};
use struct_notify::{Delivery, Secret};

#[derive(Deserialize)]
struct Case {
    now: DateTime<Utc>,
    delivery: Delivery,
    #[serde(default)]
    webhook: WebhookCase,
}

#[derive(Default, Deserialize)]
struct WebhookCase {
    #[serde(default)]
    secret: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("render_webhook: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Vec<String>) -> Result<(), String> {
    let usage = "usage: render_webhook <case.json> <out> [--external-label key=value]...";
    let mut args = args.into_iter();
    let case_path = args.next().ok_or(usage)?;
    let out_path = args.next().ok_or(usage)?;
    let mut external_labels = BTreeMap::new();
    while let Some(flag) = args.next() {
        let pair = match flag.as_str() {
            "--external-label" => args.next().ok_or(usage)?,
            _ => return Err(usage.into()),
        };
        let (key, value) = pair.split_once('=').ok_or(usage)?;
        external_labels.insert(key.to_string(), value.to_string());
    }
    let text =
        std::fs::read_to_string(&case_path).map_err(|error| format!("{case_path}: {error}"))?;
    let case: Case =
        serde_json::from_str(&text).map_err(|error| format!("{case_path}: {error}"))?;
    let receiver = Webhook {
        url: "https://hooks.example/golden".into(),
        secret: case.webhook.secret.map(Secret::new),
        headers: case.webhook.headers,
    };
    let rendered = webhook::render(&case.delivery, &receiver, &external_labels, case.now);
    let mut out = Vec::new();
    for (name, value) in &rendered.headers {
        out.extend_from_slice(format!("{name}: {value}\n").as_bytes());
    }
    out.push(b'\n');
    out.extend_from_slice(&rendered.body);
    std::fs::write(&out_path, out).map_err(|error| format!("{out_path}: {error}"))
}
