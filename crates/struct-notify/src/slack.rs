//! Slack: a plain message posted with the installation's own bot token.
//!
//! The installer creates a Slack app, installs it in their Slack with the `chat:write` scope,
//! invites it to the channel, and gives each Slack receiver the channel and the app's bot token
//! (`xoxb-...`). There is no sign-in flow: the token in the receiver is the only one used, and it
//! is never logged.
//!
//! **The message.** Struct's alert message in mrkdwn, worded as Struct has always worded it: a
//! header line (`:rotating_light: *[CRITICAL] checkout latency* — firing`), then the facts (the
//! value against the threshold, the group, new rows, the description), and an "Open in Struct"
//! button when the installation has a web address. Every name, label, value and description is
//! escaped. The same words go in the fallback text that notifications and screen readers show.
//! Charts and the cards that are edited over a firing's life are not part of it.
//!
//! **How a firing's messages relate.** The page is posted at the top of the channel and begins a
//! thread. The all-clear and each reminder reply in that thread, so a firing reads as one
//! conversation and the channel shows one message per firing. The sender returns the thread a
//! top-level post began ([`crate::Outcome::Delivered`]); the caller keeps it per firing and
//! receiver and passes it back in [`crate::Delivery::threads`]. With none (the page didn't reach
//! this receiver, or the receiver's channel changed), the message is posted at the top and begins
//! the thread.
//!
//! **Outcomes.** Slack's answer is classified as Struct always has: a wrong channel, a channel the
//! app isn't in, an archived channel, a missing scope, or a token Slack refuses (invalid, revoked,
//! expired, missing, or its account deactivated) is permanent; a rate limit (`429`) is retriable
//! after the `Retry-After` it gives; anything else (a 5xx, a timeout, another error) is retriable.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};
use struct_alerts::mrkdwn::{escape, fit_section, truncate};

use crate::delivery::{Delivery, Severity, SlackThread, Threshold};
use crate::outcome::Outcome;
use crate::receivers::Secret;
use crate::words;

/// Slack's Web API, where `chat.postMessage` is.
pub const SLACK_API: &str = "https://slack.com/api/";
/// How long a post may take.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Slack's limit on a section's text.
const SECTION_TEXT_LIMIT: usize = 3000;
/// The most of an answer read: `chat.postMessage` answers with the message it posted, a few KiB.
const ANSWER_BYTES: usize = 256 * 1024;
/// How much of a monitor's description a message shows.
const DESCRIPTION_LIMIT: usize = 500;
/// Slack errors that retrying won't fix: the receiver's configuration is wrong.
const PERMANENT_ERRORS: [&str; 9] = [
    "channel_not_found",
    "not_in_channel",
    "is_archived",
    "missing_scope",
    "invalid_auth",
    "account_inactive",
    "not_authed",
    "token_revoked",
    "token_expired",
];

/// Where a Slack message goes: a channel, and the bot token of the installation's Slack app.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Slack {
    /// A channel ID (`C0123456789`) or a name (`#alerts`).
    pub channel: String,
    pub token: Secret,
}

/// The installation's Slack settings.
#[derive(Clone, Debug)]
pub struct SlackSettings {
    /// The Web API's base address, ending in `/`: [`SLACK_API`] unless the installation's Slack is
    /// elsewhere.
    pub api_base: String,
    /// Certificate authorities to trust besides the bundled public ones, PEM-encoded.
    pub extra_roots_pem: Vec<Vec<u8>>,
    /// How long one post may take: [`REQUEST_TIMEOUT`].
    pub request_timeout: Duration,
}

impl Default for SlackSettings {
    fn default() -> SlackSettings {
        SlackSettings {
            api_base: SLACK_API.to_string(),
            extra_roots_pem: Vec::new(),
            request_timeout: REQUEST_TIMEOUT,
        }
    }
}

/// A rendered Slack message: the fallback text and the blocks.
#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub text: String,
    pub blocks: Value,
}

fn emoji(severity: Severity, status: &str) -> &'static str {
    match status {
        "resolved" => ":white_check_mark:",
        "closed" => ":grey_question:",
        _ => match severity {
            Severity::Critical => ":rotating_light:",
            Severity::Warning => ":warning:",
            Severity::Info => ":bell:",
        },
    }
}

/// The threshold phrase: Struct's own `> 5` as it is.
fn threshold(threshold: Option<&Threshold>) -> String {
    match threshold {
        Some(threshold) => words::threshold(Some(threshold)),
        None => escape(&words::threshold(None)),
    }
}

/// The first fact: what the value was, or why there is none.
fn status_fact(delivery: &Delivery, now: DateTime<Utc>) -> String {
    let firing = &delivery.firing;
    let status = words::action_status(delivery.action);
    if let Some(text) = words::cannot_run_text(delivery) {
        return format!("*Monitor health:* {}", escape(&text));
    }
    if firing.expired {
        return format!(
            "*Stopped reporting:* {}",
            escape(&words::stopped_reporting(firing, now))
        );
    }
    let resolver = words::resolved_by(firing);
    let manual = firing.resolved_reason.as_deref() == Some("manual");
    let by = resolver
        .map(|who| format!(" by {}", escape(who)))
        .unwrap_or_default();
    if firing.no_data && status != "resolved" {
        return format!(
            "*Reason:* No data received for {}. The metric query returned zero rows over the \
             monitor's evaluation window — telemetry has stopped flowing or the rule's filter no \
             longer matches anything.",
            words::silent_for(firing, now)
        );
    }
    let until = firing.ended_at.unwrap_or(now);
    if firing.no_data {
        let silence = words::silent_for(firing, until);
        if manual {
            return format!("*Resolved manually*{by} after {silence} of silence.");
        }
        return format!("*Auto-resolved* after {silence} of silence.");
    }
    if words::no_data_timeout(firing) {
        return format!(
            "*Auto-resolved* after {} of silence (no-data timeout). No further action needed \
             unless the data gap surprises you.",
            words::silent_for(firing, until)
        );
    }
    if let Some(value) = firing.value {
        return format!(
            "*Value:* `{}` (threshold {})",
            escape(&words::float(value)),
            threshold(delivery.monitor.threshold.as_ref())
        );
    }
    if manual {
        return format!("*Resolved manually*{by}.");
    }
    format!("*Status:* {status}")
}

/// The message for `delivery`, as of `now`.
pub fn render(delivery: &Delivery, now: DateTime<Utc>) -> Message {
    let monitor = &delivery.monitor;
    let firing = &delivery.firing;
    let status = words::action_status(delivery.action);
    let health = words::cannot_run_status(delivery);
    let recovered = words::recovered_breach(delivery);
    let mark = if let Some(recovered) = &recovered {
        emoji(
            monitor.severity,
            if recovered.recovered {
                "resolved"
            } else {
                "closed"
            },
        )
    } else if firing.expired || health == Some("notice closed") {
        ":grey_question:"
    } else if health == Some("can't run") {
        ":warning:"
    } else {
        emoji(monitor.severity, status)
    };
    let severity = monitor.severity.as_str().to_uppercase();
    let no_data_timeout = words::no_data_timeout(firing);
    let status_label = if let Some(recovered) = &recovered {
        escape(&recovered.label)
    } else if let Some(health) = health {
        health.to_string()
    } else if firing.expired {
        "stopped reporting".to_string()
    } else if status == "resolved" {
        match (firing.no_data, no_data_timeout) {
            (true, true) => "no-data alert auto-resolved",
            (true, false) => "no-data alert resolved",
            (false, true) => "auto-resolved (data silent)",
            (false, false) => "resolved",
        }
        .to_string()
    } else if firing.no_data {
        "no data".to_string()
    } else {
        "firing".to_string()
    };
    let header = truncate(
        &format!(
            "{mark} *[{severity}] {}* — {status_label}",
            escape(&monitor.name)
        ),
        SECTION_TEXT_LIMIT,
    );

    let mut facts = Vec::new();
    if let Some(recovered) = &recovered {
        if let Some(value) = firing.value.filter(|_| !firing.no_data) {
            facts.push(format!(
                "*Value:* `{}` (threshold {})",
                escape(&words::float(value)),
                threshold(monitor.threshold.as_ref())
            ));
        }
        facts.push(format!(
            "*Before this could be delivered:* {}",
            escape(&recovered.sentence)
        ));
    } else {
        facts.push(status_fact(delivery, now));
    }
    if !firing.group.is_empty() {
        let parts: Vec<String> = firing
            .group
            .iter()
            .map(|(key, value)| format!("`{}={}`", escape(key), escape(value)))
            .collect();
        facts.push(format!("*Group:* {}", parts.join(", ")));
    }
    if let Some(new_rows) = &firing.new_rows {
        let lines = words::new_row_lines(firing, 3);
        let more = new_rows.count as i128 - lines.len() as i128;
        let mut fact = format!("*New rows:* {}", new_rows.count);
        for line in &lines {
            fact.push_str(&format!("\n`{}`", escape(line)));
        }
        if more > 0 {
            fact.push_str(&format!("\n…and {more} more"));
        }
        facts.push(fact);
    }
    if let Some(deprecation) = &delivery.deprecation {
        let mut fact = format!(
            "*Deprecated model:* `{}` — {}",
            escape(&deprecation.model),
            escape(&words::retirement(deprecation))
        );
        if let Some(replacement) = words::replacement(deprecation) {
            fact.push_str(&format!(
                ", recommended replacement: `{}`",
                escape(replacement)
            ));
        }
        facts.push(fact);
    }
    if let Some(description) = monitor
        .description
        .as_deref()
        .filter(|text| !text.is_empty())
    {
        let description = truncate(&escape(words::strip(description)), DESCRIPTION_LIMIT);
        facts.push(format!("*Description:* {description}"));
    }

    let mut blocks = vec![json!({"type": "section", "text": {"type": "mrkdwn", "text": header}})];
    if !facts.is_empty() {
        blocks.push(json!({
            "type": "section",
            "text": {"type": "mrkdwn", "text": fit_section(&facts, SECTION_TEXT_LIMIT)},
        }));
    }
    if let Some(link) = words::link(delivery) {
        blocks.push(json!({
            "type": "actions",
            "elements": [{
                "type": "button",
                "text": {"type": "plain_text", "text": "Open in Struct"},
                "url": link,
            }],
        }));
    }
    Message {
        text: fallback_text(delivery, now),
        blocks: Value::Array(blocks),
    }
}

/// The plain text that notifications, previews and screen readers show: the alert on its own.
fn fallback_text(delivery: &Delivery, now: DateTime<Utc>) -> String {
    let monitor = &delivery.monitor;
    let firing = &delivery.firing;
    let status = words::action_status(delivery.action);
    let severity = monitor.severity.as_str().to_uppercase();
    let name = escape(&monitor.name);
    let no_data_timeout = words::no_data_timeout(firing);
    if let Some(text) = words::cannot_run_text(delivery) {
        return format!("[{severity}] {name} — {}", escape(&text));
    }
    if let Some(recovered) = words::recovered_breach(delivery) {
        return format!("[{severity}] {name} — {}", escape(&recovered.label));
    }
    let label = if firing.expired {
        "stopped reporting".to_string()
    } else if status == "resolved" {
        if firing.no_data {
            "no-data alert resolved"
        } else if no_data_timeout {
            "auto-resolved (data silent)"
        } else {
            "resolved"
        }
        .to_string()
    } else if firing.no_data {
        format!("no data ({})", words::silent_for(firing, now))
    } else {
        "firing".to_string()
    };
    let mut text = format!("[{severity}] {name} — {label}");
    if let Some(value) = firing.value {
        if !firing.no_data && !no_data_timeout && !firing.expired {
            text.push_str(&format!(
                " (value={}, threshold {})",
                escape(&words::float(value)),
                threshold(monitor.threshold.as_ref())
            ));
        }
    }
    if !firing.group.is_empty() {
        let parts: Vec<String> = firing
            .group
            .iter()
            .map(|(key, value)| format!("{}={}", escape(key), escape(value)))
            .collect();
        text.push_str(&format!(" [{}]", parts.join(", ")));
    }
    if let Some(deprecation) = &delivery.deprecation {
        text.push_str(&format!(
            " — deprecated model {} {}",
            escape(&deprecation.model),
            escape(&words::retirement(deprecation))
        ));
        if let Some(replacement) = words::replacement(deprecation) {
            text.push_str(&format!(
                ", recommended replacement: {}",
                escape(replacement)
            ));
        }
    }
    text
}

/// Why an answer's body wasn't read.
enum Unread {
    Timeout,
    TooLarge,
    Failed,
}

/// The answer's body as text, read up to [`ANSWER_BYTES`] and no further.
async fn bounded_text(mut response: reqwest::Response) -> Result<String, Unread> {
    if response
        .content_length()
        .is_some_and(|length| length > ANSWER_BYTES as u64)
    {
        return Err(Unread::TooLarge);
    }
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if body.len() + chunk.len() > ANSWER_BYTES {
                    return Err(Unread::TooLarge);
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(String::from_utf8_lossy(&body).into_owned()),
            Err(error) if error.is_timeout() => return Err(Unread::Timeout),
            Err(_) => return Err(Unread::Failed),
        }
    }
}

#[derive(Deserialize)]
struct Answer {
    ok: bool,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    ts: Option<String>,
}

/// The channel a receiver names, trimmed; refused without a channel or a bot token, before
/// anything is sent.
fn receiver_channel(slack: &Slack) -> Result<&str, Outcome> {
    let channel = slack.channel.trim();
    if channel.is_empty() {
        return Err(Outcome::permanent(
            "missing_channel",
            "the Slack receiver has no channel",
        ));
    }
    if slack.token.expose().trim().is_empty() {
        return Err(Outcome::permanent(
            "slack_not_authed",
            "the Slack receiver has no bot token",
        ));
    }
    Ok(channel)
}

/// Posts Slack messages.
#[derive(Clone)]
pub struct SlackSender {
    client: reqwest::Client,
    post_url: Arc<str>,
    timeout: Duration,
}

impl std::fmt::Debug for SlackSender {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlackSender")
            .field("post_url", &self.post_url)
            .finish_non_exhaustive()
    }
}

impl SlackSender {
    pub fn new(settings: SlackSettings) -> Result<SlackSender, String> {
        let mut base = settings.api_base.trim().to_string();
        if !base.ends_with('/') {
            base.push('/');
        }
        let post_url = format!("{base}chat.postMessage");
        reqwest::Url::parse(&post_url)
            .map_err(|error| format!("the Slack API address can't be read: {error}"))?;
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(settings.request_timeout)
            // One attempt per send: the queue retries, after the wait a rate limit asks for.
            .retry(reqwest::retry::never())
            .user_agent(concat!("struct-notify/", env!("CARGO_PKG_VERSION")));
        for pem in &settings.extra_roots_pem {
            for root in reqwest::Certificate::from_pem_bundle(pem)
                .map_err(|error| format!("a Slack certificate authority can't be read: {error}"))?
            {
                builder = builder.add_root_certificate(root);
            }
        }
        let client = builder
            .build()
            .map_err(|error| format!("the Slack client could not be built: {error}"))?;
        Ok(SlackSender {
            client,
            post_url: post_url.into(),
            timeout: settings.request_timeout,
        })
    }

    /// Post `delivery` to `slack`, the receiver `receiver_id`, rendered as of `now`. An all-clear
    /// or a reminder replies in the thread `delivery.threads` names for the receiver.
    pub async fn send(
        &self,
        delivery: &Delivery,
        receiver_id: &str,
        slack: &Slack,
        now: DateTime<Utc>,
    ) -> Outcome {
        let channel = match receiver_channel(slack) {
            Ok(channel) => channel,
            Err(refused) => return refused,
        };
        let thread = delivery
            .threads
            .get(receiver_id)
            .filter(|thread| thread.channel == channel);
        let message = render(delivery, now);
        let mut body = json!({
            "channel": thread.map_or(channel, |thread| thread.channel_id.as_str()),
            "text": message.text,
            "blocks": message.blocks,
            "unfurl_links": false,
            "unfurl_media": false,
        });
        if let Some(thread) = thread {
            body["thread_ts"] = Value::String(thread.ts.clone());
        }
        self.post_body(slack, &body, thread.is_none().then_some(channel))
            .await
    }

    /// Post `message`, a message of the caller's own, at the top of `slack`'s channel: checked,
    /// posted and classified as [`SlackSender::send`] posts an alert. Delivered, it names the
    /// thread it began.
    pub async fn post(&self, slack: &Slack, message: &Message) -> Outcome {
        let channel = match receiver_channel(slack) {
            Ok(channel) => channel,
            Err(refused) => return refused,
        };
        let body = json!({
            "channel": channel,
            "text": message.text,
            "blocks": message.blocks,
            "unfurl_links": false,
            "unfurl_media": false,
        });
        self.post_body(slack, &body, Some(channel)).await
    }

    /// Post `body` to `chat.postMessage` with `slack`'s token, and classify Slack's answer. A post
    /// at the top of the channel the receiver names (`began_in`) begins a thread, which a delivered
    /// outcome names.
    async fn post_body(&self, slack: &Slack, body: &Value, began_in: Option<&str>) -> Outcome {
        let answer = self
            .client
            .post(&*self.post_url)
            .bearer_auth(slack.token.expose())
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/json; charset=utf-8",
            )
            .body(body.to_string())
            .send()
            .await;
        let response = match answer {
            Ok(response) => response,
            Err(error) if error.is_timeout() => {
                return Outcome::retriable(
                    "slack_timeout",
                    format!("Slack didn't answer within {}s", self.timeout.as_secs_f64()),
                )
            }
            Err(error) => {
                return Outcome::retriable(
                    "slack_transport",
                    format!(
                        "Slack could not be reached: {}",
                        crate::webhook::describe(&error)
                    ),
                )
            }
        };
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        // A rate limit is known from the headers: its body is never waited for.
        if status == 429 {
            return Outcome::Retriable {
                kind: "slack_ratelimited".into(),
                error: "Slack is rate limiting this app".into(),
                retry_after,
            };
        }
        let text = match bounded_text(response).await {
            Ok(text) => text,
            Err(Unread::Timeout) => {
                return Outcome::retriable(
                    "slack_timeout",
                    format!(
                        "Slack's answer didn't arrive within {}s",
                        self.timeout.as_secs_f64()
                    ),
                )
            }
            // Too long to be Slack's: whether it posted is unknown, so it is sent again.
            Err(Unread::TooLarge) => {
                return Outcome::retriable(
                    "slack_answer_too_large",
                    format!("Slack's answer was longer than {} KiB", ANSWER_BYTES / 1024),
                )
            }
            Err(Unread::Failed) => String::new(),
        };
        let answer: Option<Answer> = serde_json::from_str(&text).ok();
        match answer {
            Some(Answer {
                ok: true,
                channel: posted_in,
                ts,
                ..
            }) if (200..300).contains(&status) => {
                let began = match (began_in, posted_in, ts) {
                    (Some(channel), Some(channel_id), Some(ts)) => Some(SlackThread {
                        channel: channel.to_string(),
                        channel_id,
                        ts,
                    }),
                    _ => None,
                };
                Outcome::Delivered { thread: began }
            }
            Some(Answer {
                ok: false,
                error: Some(code),
                ..
            }) => {
                // The code is Slack's word; kept to what a word can hold, as it is recorded.
                let code: String = code
                    .chars()
                    .filter(|character| character.is_ascii_alphanumeric() || *character == '_')
                    .take(48)
                    .collect();
                let kind = format!("slack_{code}");
                let error = format!("Slack refused the message: {code}");
                if code == "ratelimited" {
                    Outcome::Retriable {
                        kind,
                        error,
                        retry_after,
                    }
                } else if PERMANENT_ERRORS.contains(&code.as_str()) {
                    Outcome::permanent(kind, error)
                } else {
                    Outcome::retriable(kind, error)
                }
            }
            _ => Outcome::retriable(
                format!("slack_http_{status}"),
                format!("Slack answered HTTP {status} without a usable result"),
            ),
        }
    }
}
