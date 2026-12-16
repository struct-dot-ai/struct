//! Send deliveries described in a JSON plan, as an installation would, and print each outcome.
//!
//! ```text
//! cargo run --example deliver -- plan.json
//! ```
//!
//! The plan names the installation's settings and the deliveries, in order:
//!
//! ```json
//! {
//!   "webhook": {"allowed_networks": ["10.0.0.0/8"], "extra_roots_pem": "ca.pem"},
//!   "slack": {"api_base": "https://slack.com/api/", "extra_roots_pem": "ca.pem"},
//!   "deliveries": [
//!     {"label": "the page", "case": "page.json", "receivers": [{"id": "...", "destination": {...}}]}
//!   ]
//! }
//! ```
//!
//! Each `case` is a file holding `{"now": ..., "delivery": {...}}`, as the golden cases do. A Slack
//! thread a delivery begins is kept, as a caller keeps it, and passed to the later deliveries of the
//! same firing, so their all-clear and reminders reply in it. Paths are relative to the plan.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use serde::Deserialize;
use struct_notify::{
    Delivery, Network, Notifier, Outcome, Receiver, SlackSettings, SlackThread, WebhookSettings,
};

#[derive(Deserialize)]
struct Plan {
    #[serde(default)]
    webhook: WebhookPlan,
    #[serde(default)]
    slack: SlackPlan,
    deliveries: Vec<Step>,
}

#[derive(Default, Deserialize)]
struct WebhookPlan {
    #[serde(default)]
    allowed_networks: Vec<String>,
    #[serde(default)]
    extra_roots_pem: Option<PathBuf>,
    #[serde(default)]
    request_timeout_seconds: Option<f64>,
}

#[derive(Default, Deserialize)]
struct SlackPlan {
    #[serde(default)]
    api_base: Option<String>,
    #[serde(default)]
    extra_roots_pem: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Step {
    label: String,
    case: PathBuf,
    receivers: Vec<Receiver>,
}

#[derive(Deserialize)]
struct Case {
    delivery: Delivery,
}

#[tokio::main]
async fn main() -> ExitCode {
    // The notifier's log lines go to stderr, so what each delivery came to stays on stdout.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    match run(std::env::args().nth(1)).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("deliver: {error}");
            ExitCode::FAILURE
        }
    }
}

fn read(base: &Path, path: &Path) -> Result<Vec<u8>, String> {
    let path = base.join(path);
    std::fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))
}

async fn run(plan_path: Option<String>) -> Result<(), String> {
    let plan_path = PathBuf::from(plan_path.ok_or("usage: deliver <plan.json>")?);
    let base = plan_path.parent().unwrap_or(Path::new(".")).to_path_buf();
    let plan: Plan = serde_json::from_slice(&read(Path::new("."), &plan_path)?)
        .map_err(|error| format!("{}: {error}", plan_path.display()))?;
    let mut webhook = WebhookSettings {
        allowed_networks: plan
            .webhook
            .allowed_networks
            .iter()
            .map(|text| text.parse::<Network>())
            .collect::<Result<_, _>>()?,
        ..WebhookSettings::default()
    };
    if let Some(pem) = &plan.webhook.extra_roots_pem {
        webhook.extra_roots_pem.push(read(&base, pem)?);
    }
    if let Some(seconds) = plan.webhook.request_timeout_seconds {
        webhook.request_timeout = Duration::try_from_secs_f64(seconds)
            .map_err(|_| "request_timeout_seconds must be finite and non-negative".to_string())?;
    }
    let mut slack = SlackSettings::default();
    if let Some(api_base) = &plan.slack.api_base {
        slack.api_base = api_base.clone();
    }
    if let Some(pem) = &plan.slack.extra_roots_pem {
        slack.extra_roots_pem.push(read(&base, pem)?);
    }
    let notifier = Notifier::new(webhook, slack)?;
    // The Slack threads deliveries began, by firing and receiver, as a caller keeps them.
    let mut threads: BTreeMap<(String, String), SlackThread> = BTreeMap::new();
    for step in plan.deliveries {
        let case: Case = serde_json::from_slice(&read(&base, &step.case)?)
            .map_err(|error| format!("{}: {error}", step.case.display()))?;
        let mut delivery = case.delivery;
        for receiver in &step.receivers {
            if let Some(thread) = threads.get(&(delivery.firing.id.clone(), receiver.id.clone())) {
                delivery.threads.insert(receiver.id.clone(), thread.clone());
            }
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let started = std::time::Instant::now();
        let report = notifier.deliver(&delivery, &step.receivers, deadline).await;
        println!(
            "== {} ({:?} for firing {}): {} in {} ms",
            step.label,
            delivery.action,
            delivery.firing.id,
            report.outcome,
            started.elapsed().as_millis()
        );
        for sent in &report.sends {
            println!(
                "   {} {}: {} ({} ms)",
                sent.kind,
                sent.receiver_id,
                sent.outcome,
                sent.took.as_millis()
            );
            if let Outcome::Delivered {
                thread: Some(thread),
            } = &sent.outcome
            {
                println!(
                    "     began Slack thread {} in {} ({})",
                    thread.ts, thread.channel_id, thread.channel
                );
                threads.insert(
                    (delivery.firing.id.clone(), sent.receiver_id.clone()),
                    thread.clone(),
                );
            }
        }
    }
    Ok(())
}
