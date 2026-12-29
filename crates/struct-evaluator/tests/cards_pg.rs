//! Struct's alert card through the native sender, on PostgreSQL, against the stand-in Slack
//! (`examples/receiver.rs`), each delivery by a sender of its own, as after a restart:
//!
//! - a threshold monitor's card is posted on its page, with its state and thread kept on the
//!   firing; when it worsens its reminder replies in the card's thread and edits the card; a check
//!   between reminders edits it in place or leaves it; the all-clear closes it in place;
//! - a firing whose page went out as the plain message before this release keeps the plain
//!   message: its reminders and all-clear reply in its thread, and no card is written;
//! - a "went quiet" monitor's card says since when and what came last, from the telemetry its page
//!   reads, and is posted once without them when they can't be read;
//! - a grouped monitor's no-data alert is carded from its own group's telemetry;
//! - an alert this release posts no card for keeps the plain message;
//! - a monitor whose cards roll up posts one card for its groups: the first group's page posts it,
//!   a second group's joins it and makes it the several-groups card, and the last all-clear closes
//!   it;
//! - each Slack call's failure (`ok: false` with each error the card's caller tells apart, a rate
//!   limit with `Retry-After`, a 5xx, a timeout) fails the delivery as a plain message's does, keeps
//!   what the card had, and the next attempt posts or edits once;
//! - a sender that dies between Slack taking the post and the card's state being stored leaves the
//!   lease to lapse; until then another attempt posts nothing, and after it the card is posted
//!   again, as the hosted service does.
//! - a destination holding its Slack app's signing secret posts the card with its mute menu; a
//!   click signed by that app within five minutes mutes the card in its channel (a worse reminder
//!   then edits it and replies nothing) and Unmute lifts it; a click signed otherwise, by another
//!   destination's app or on another message changes nothing, and with no signing secret held the
//!   route is not there.
//!
//! Ignored by default. It needs a PostgreSQL 16 whose role may create databases, as
//! `tests/sender_pg.rs` does:
//!
//! ```text
//! STRUCT_EVALUATOR_TEST_POSTGRES_URL=postgresql://user:password@127.0.0.1:5432/postgres \
//! cargo test -p struct-evaluator --test cards_pg -- --ignored
//! ```

#[allow(dead_code)]
#[path = "../examples/receiver.rs"]
mod receiver;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::Row;
use struct_evaluator::delivery::NativeSender;
use struct_monitor_evaluator::delivery::{DeliverySender, SendError, SendOutcome};
use struct_monitor_evaluator::model::ClaimedDelivery;

const CHANNEL: &str = "C0ALERTS";
const TOKEN: &str = "xoxb-card-stand-in";

/// Everything this test binary logs, as the server's log shows it.
fn logs() -> &'static Arc<Mutex<Vec<u8>>> {
    static LOGS: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
    LOGS.get_or_init(|| {
        let logs = Arc::new(Mutex::new(Vec::new()));
        let sink = logs.clone();
        let _ = tracing_subscriber::fmt()
            .with_env_filter("info")
            .with_ansi(false)
            .with_writer(move || Sink(sink.clone()))
            .try_init();
        logs
    })
}

struct Sink(Arc<Mutex<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// What was logged since `mark` bytes of it.
fn logged_since(mark: usize) -> String {
    String::from_utf8_lossy(&logs().lock().unwrap()[mark..]).to_string()
}

fn unnamed(sql: &str) -> sqlx::query::Query<'_, sqlx::Postgres, sqlx::postgres::PgArguments> {
    sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false)
}

/// A database of this test's own with the installation's tables, and its pool.
async fn database() -> PgPool {
    let admin_url = std::env::var("STRUCT_EVALUATOR_TEST_POSTGRES_URL")
        .expect("STRUCT_EVALUATOR_TEST_POSTGRES_URL: see this file's header");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let name = format!("cards_pg_{}_{nanos}", std::process::id());
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(struct_store::connect_options(&admin_url).unwrap())
        .await
        .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE {name}")))
        .execute(&admin)
        .await
        .unwrap();
    let mut url = url::Url::parse(&admin_url).unwrap();
    url.set_path(&name);
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(struct_store::connect_options(url.as_str()).unwrap())
        .await
        .unwrap();
    let schema = struct_store::Schema::new("struct").unwrap();
    struct_store::migrate(&pool, &schema, &struct_store::MigrateOptions::default())
        .await
        .unwrap();
    pool
}

/// The stand-in Slack: its directory (`requests.jsonl`, `slack-answers`) and port.
struct Slack {
    dir: PathBuf,
    port: u16,
}

impl Slack {
    async fn start(name: &str) -> Slack {
        let dir = std::env::temp_dir().join(format!(
            "{name}_{}_{}",
            std::process::id(),
            Utc::now().timestamp_micros()
        ));
        let (port, _server) = receiver::listen(0, dir.clone()).await.unwrap();
        Slack { dir, port }
    }

    /// A sender as the evaluator builds one, posting to this Slack, its posts given up after
    /// `timeout`, its links starting with `web_url`.
    fn sender(&self, pool: &PgPool, timeout: Duration, web_url: Option<&str>) -> NativeSender {
        let slack = struct_notify::SlackSettings {
            api_base: format!("https://127.0.0.1:{}/slack/", self.port),
            extra_roots_pem: vec![std::fs::read(self.dir.join("ca.pem")).unwrap()],
            request_timeout: timeout,
        };
        let notifier =
            struct_notify::Notifier::new(struct_notify::WebhookSettings::default(), slack).unwrap();
        NativeSender::new(
            pool.clone(),
            &struct_store::Schema::new("struct").unwrap(),
            notifier,
            web_url.map(str::to_string),
        )
    }

    fn limited(&self, pool: &PgPool, limits: struct_notify::Limits) -> NativeSender {
        let slack = struct_notify::SlackSender::new(struct_notify::SlackSettings {
            api_base: format!("https://127.0.0.1:{}/slack/", self.port),
            extra_roots_pem: vec![std::fs::read(self.dir.join("ca.pem")).unwrap()],
            request_timeout: Duration::from_secs(10),
        })
        .unwrap();
        let webhook =
            struct_notify::WebhookSender::new(struct_notify::WebhookSettings::default()).unwrap();
        let notifier = struct_notify::Notifier::from_senders(webhook, slack, limits);
        NativeSender::new(
            pool.clone(),
            &struct_store::Schema::new("struct").unwrap(),
            notifier,
            None,
        )
    }

    /// The next Slack requests are answered so, in order.
    fn answer_next(&self, answers: &[Value]) {
        let lines: Vec<String> = answers.iter().map(Value::to_string).collect();
        std::fs::write(self.dir.join("slack-answers"), lines.join("\n")).unwrap();
    }

    /// Every Slack request so far, in order: its method and body.
    fn requests(&self) -> Vec<(String, Value)> {
        slack_requests(&self.dir)
    }
}

/// The Slack requests the stand-in in `dir` took, in order: each one's method and body.
fn slack_requests(dir: &Path) -> Vec<(String, Value)> {
    std::fs::read_to_string(dir.join("requests.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["slack"] == true && entry["outcome"] != "closed_by_client")
        .map(|entry| {
            let path = entry["request"]
                .as_str()
                .unwrap_or_default()
                .split(' ')
                .nth(1)
                .unwrap_or_default()
                .to_string();
            let method = path.rsplit('/').next().unwrap_or_default().to_string();
            (method, entry["body"].clone())
        })
        .collect()
}

/// The threshold family's condition the card words: the share of checkout-api's server spans
/// that failed, over 5%.
fn condition() -> Value {
    json!({
        "condition": {
            "cadence": "1m",
            "detect": {"kind": "threshold", "on": "F", "op": ">", "value": 5},
            "formulas": [{"expression": "A / B * 100", "name": "F", "unit": "%"}],
            "kind": "monitor",
            "queries": [
                {"aggregation": "count()", "filter": "service.name = 'checkout-api' AND kind = 'server' AND http.status_code >= 500", "name": "A", "signal": "traces"},
                {"aggregation": "count()", "filter": "service.name = 'checkout-api' AND kind = 'server'", "name": "B", "signal": "traces"}
            ],
            "window": "15m"
        },
        "preset": null
    })
}

/// What the evaluator wrote about a check at `current` percent.
fn facts(current: f64) -> Value {
    json!({
        "current": current,
        "leaves": [],
        "operands": {"A": 72.0, "B": 1240.0},
        "peak": current,
        "peak_at": "2026-12-04T11:58:00Z",
        "version": 1,
        "worse": "higher"
    })
}

/// Monitor `m_1` (`source_config`, grouping by `group_by_keys`) posting to the Slack channel with
/// reminders every ten minutes, and its open firing `f_1`, which began three minutes ago, with
/// `details`.
async fn seed(pool: &PgPool, source_config: Value, group_by_keys: Value, details: Value) {
    let configs = json!([{
        "type": "slack",
        "repeat_interval_seconds": 600,
        "config": {"channel": CHANNEL, "bot_token": TOKEN}
    }]);
    unnamed(
        "INSERT INTO struct.monitors (id, name, severity, source_type, source_config, \
         evaluation_window_seconds, cadence_seconds, threshold, next_eval_at, delivery_configs, \
         evaluation_revision, current_state, group_by_keys) VALUES ('m_1', 'checkout-api 5xx rate', \
         'critical', 'condition', $1, 900, 60, '{\"comparator\": \"gt\", \"value\": 5.0}', \
         now() + interval '1 day', $2, gen_random_uuid(), 'firing', $3)",
    )
    .bind(source_config)
    .bind(configs)
    .bind(group_by_keys)
    .execute(pool)
    .await
    .unwrap();
    unnamed(
        "INSERT INTO struct.monitor_firings (id, monitor_id, state, started_at, query_value, \
         fingerprint, evaluation_details) VALUES ('f_1', 'm_1', 'firing', now() - interval '3 minutes', \
         5.8, 'fp_1', $1)",
    )
    .bind(details)
    .execute(pool)
    .await
    .unwrap();
}

/// The firing's evaluation details as stored now.
async fn details(pool: &PgPool) -> Value {
    unnamed("SELECT evaluation_details FROM struct.monitor_firings WHERE id = 'f_1'")
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0)
}

/// The receiver's ledger row of `bucket`, written `minutes_ago`.
async fn sent(pool: &PgPool, bucket: &str, minutes_ago: i32) {
    unnamed(
        "INSERT INTO struct.monitor_notifications (id, monitor_id, firing_id, fingerprint, receiver_type, \
         receiver_key, sent_at, created_at, updated_at) VALUES (gen_random_uuid()::text, 'm_1', 'f_1', \
         'fp_1', 'slack', $1, now() - make_interval(mins => $2), now(), now()) \
         ON CONFLICT (monitor_id, firing_id, receiver_type, receiver_key) WHERE firing_id IS NOT NULL \
         DO UPDATE SET sent_at = excluded.sent_at",
    )
    .bind(format!("slack:{CHANNEL}:{bucket}"))
    .bind(minutes_ago)
    .execute(pool)
    .await
    .unwrap();
}

/// Queue a row of `action` for firing `f_1` and lease it for a minute. A firing has one page row
/// and one all-clear row, so a page or an all-clear queued before is leased anew: its next attempt.
async fn leased(pool: &PgPool, action: &str) -> ClaimedDelivery {
    leased_for(pool, "f_1", action).await
}

/// [`leased`], for firing `firing` of monitor `m_1`.
async fn leased_for(pool: &PgPool, firing: &str, action: &str) -> ClaimedDelivery {
    let token = uuid::Uuid::new_v4();
    let lease_until = Utc::now() + chrono::TimeDelta::seconds(60);
    let row = unnamed(
        "INSERT INTO struct.monitor_delivery (id, monitor_id, firing_id, action, status, attempts, \
         next_attempt_at, lease_owner, lease_token, lease_until, created_at, updated_at) \
         VALUES (gen_random_uuid()::text, 'm_1', $4, $1, 'pending', 1, now(), 'test', $2, $3, now(), now()) \
         ON CONFLICT (firing_id, action) WHERE action IN ('DISPATCH_FIRING', 'DISPATCH_RESOLVED') \
         DO UPDATE SET attempts = struct.monitor_delivery.attempts + 1, lease_token = excluded.lease_token, \
         lease_until = excluded.lease_until, updated_at = now() \
         RETURNING id, attempts, created_at",
    )
    .bind(action)
    .bind(token)
    .bind(lease_until)
    .bind(firing)
    .fetch_one(pool)
    .await
    .unwrap();
    ClaimedDelivery {
        id: row.get("id"),
        monitor_id: "m_1".into(),
        firing_id: firing.into(),
        action: action.into(),
        attempts: row.get("attempts"),
        lease_token: token,
        lease_until,
        created_at: row.get("created_at"),
        uncertain: false,
    }
}

/// One delivery of `action` by `sender`.
async fn deliver(
    pool: &PgPool,
    sender: &NativeSender,
    action: &str,
) -> Result<SendOutcome, SendError> {
    let row = leased(pool, action).await;
    sender
        .send(String::new(), row.clone(), row.lease_until)
        .await
}

/// The card's state in the channel.
fn card(details: &Value) -> &Value {
    &details["slack_cards"][CHANNEL]
}

/// Whether `body` shows an element whose `action_id` is `id`, anywhere.
fn shows_action(body: &Value, id: &str) -> bool {
    match body {
        Value::Object(fields) => {
            fields.get("action_id").and_then(Value::as_str) == Some(id)
                || fields.values().any(|value| shows_action(value, id))
        }
        Value::Array(items) => items.iter().any(|item| shows_action(item, id)),
        _ => false,
    }
}

/// Whether a Slack post is the hosted service's card (or a reply of its life): it says what it is
/// in its metadata, which the plain message never carries.
fn is_card(body: &Value) -> bool {
    body.get("metadata")
        .is_some_and(|metadata| !metadata.is_null())
        || body.get("attachments").is_some()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: see the file's header"]
async fn a_threshold_cards_life_is_posted_reminded_and_closed_in_place() {
    let pool = database().await;
    seed(&pool, condition(), json!([]), json!({"facts": facts(5.8)})).await;
    let slack = Slack::start("cards_life").await;
    let timeout = Duration::from_secs(10);

    // The page posts the card: a top-level message with the card's attachment, and its state on
    // the firing, its message also kept as the receiver's thread.
    let page = deliver(
        &pool,
        &slack.sender(&pool, timeout, None),
        "DISPATCH_FIRING",
    )
    .await;
    assert!(matches!(page, Ok(SendOutcome::Delivered)), "{page:?}");
    let requests = slack.requests();
    assert_eq!(requests.len(), 1, "{requests:#?}");
    let (method, post) = &requests[0];
    assert_eq!(method, "chat.postMessage");
    assert_eq!(post["channel"], CHANNEL);
    assert!(post.get("thread_ts").is_none(), "{post}");
    assert!(
        post["attachments"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "{post}"
    );
    assert!(
        post["text"]
            .as_str()
            .unwrap()
            .starts_with("Critical · checkout-api 5xx rate: 5.8%"),
        "{post}"
    );
    let stored = details(&pool).await;
    let ts = card(&stored)["ts"]
        .as_str()
        .expect("the card's message")
        .to_string();
    assert_eq!(stored["dispatch_threads"]["slack"][CHANNEL], ts.as_str());
    assert_eq!(card(&stored)["lease"], Value::Null);
    assert!(stored.get("slack_threads").is_none(), "{stored}");

    // It worsens, and a reminder is due: the card says so in its thread (broadcast), reminds
    // there, and is edited to the new value; the reminder is counted on the card. A check writes
    // the value it read into the firing's facts; `query_value` stays the value it opened at, so
    // 7.2% is twice as far past the 5% limit as 5.8% was.
    unnamed(
        "UPDATE struct.monitor_firings SET evaluation_details = \
         evaluation_details || jsonb_build_object('facts', $1::jsonb) WHERE id = 'f_1'",
    )
    .bind(facts(7.2))
    .execute(&pool)
    .await
    .unwrap();
    sent(&pool, "firing", 30).await;
    let repeat = deliver(
        &pool,
        &slack.sender(&pool, timeout, None),
        "DISPATCH_REPEAT",
    )
    .await;
    assert!(matches!(repeat, Ok(SendOutcome::Delivered)), "{repeat:?}");
    let requests = slack.requests();
    let reminded: Vec<&(String, Value)> = requests[1..].iter().collect();
    assert_eq!(reminded.len(), 3, "{reminded:#?}");
    let (method, worse) = reminded[0];
    assert_eq!(method, "chat.postMessage");
    assert_eq!(worse["thread_ts"], ts.as_str());
    assert_eq!(worse["reply_broadcast"], true);
    assert!(worse["text"].as_str().unwrap().contains("Worse"), "{worse}");
    let (method, reminder) = reminded[1];
    assert_eq!(method, "chat.postMessage");
    assert_eq!(reminder["thread_ts"], ts.as_str());
    assert!(reminder.get("reply_broadcast").is_none(), "{reminder}");
    assert!(
        reminder["text"].as_str().unwrap().contains("Still firing"),
        "{reminder}"
    );
    let (method, edit) = reminded[2];
    assert_eq!(method, "chat.update");
    assert_eq!(edit["ts"], ts.as_str());
    assert!(edit["text"].as_str().unwrap().contains("7.2%"), "{edit}");
    let stored = details(&pool).await;
    assert_eq!(card(&stored)["reminders"], 1);
    assert_eq!(card(&stored)["ts"], ts.as_str());
    assert!(stored.get("reminders_sent").is_none(), "{stored}");

    // A reminder offer its receiver's interval holds back, after the value moved, edits the card
    // in place, once: it posts nothing.
    unnamed(
        "UPDATE struct.monitor_firings SET evaluation_details = \
         evaluation_details || jsonb_build_object('facts', $1::jsonb) WHERE id = 'f_1'",
    )
    .bind(facts(6.4))
    .execute(&pool)
    .await
    .unwrap();
    sent(&pool, "firing", 0).await;
    let check = deliver(
        &pool,
        &slack.sender(&pool, timeout, None),
        "DISPATCH_REPEAT",
    )
    .await;
    assert!(matches!(check, Ok(SendOutcome::Delivered)), "{check:?}");
    let checked = slack.requests()[4..].to_vec();
    assert_eq!(checked.len(), 1, "{checked:#?}");
    assert_eq!(checked[0].0, "chat.update", "{checked:#?}");
    assert_eq!(checked[0].1["ts"], ts.as_str(), "{checked:#?}");
    assert!(checked[0].1.to_string().contains("6.4%"), "{checked:#?}");
    // Held back again with nothing new to show, it leaves the card as it is.
    let still = deliver(
        &pool,
        &slack.sender(&pool, timeout, None),
        "DISPATCH_REPEAT",
    )
    .await;
    assert!(matches!(still, Ok(SendOutcome::Delivered)), "{still:?}");
    assert_eq!(slack.requests().len(), 5, "{:#?}", slack.requests());

    // The all-clear closes the card in place.
    unnamed(
        "UPDATE struct.monitor_firings SET state = 'resolved', ended_at = now() WHERE id = 'f_1'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let before = slack.requests().len();
    let clear = deliver(
        &pool,
        &slack.sender(&pool, timeout, None),
        "DISPATCH_RESOLVED",
    )
    .await;
    assert!(matches!(clear, Ok(SendOutcome::Delivered)), "{clear:?}");
    let closed = slack.requests()[before..].to_vec();
    assert_eq!(closed.len(), 1, "{closed:#?}");
    assert_eq!(closed[0].0, "chat.update");
    assert_eq!(closed[0].1["ts"], ts.as_str());
    let stored = details(&pool).await;
    assert_eq!(card(&stored)["ts"], ts.as_str());
    assert_eq!(card(&stored)["lease"], Value::Null);

    // Never the mute menu; without a web address, never Open in Struct; always the destination's
    // token; and nothing but the card and replies in its thread.
    let every = slack.requests();
    for (_, body) in &every {
        assert!(!shows_action(body, "struct_alert_mute"), "{body}");
        assert!(!shows_action(body, "struct_alert_unmute"), "{body}");
        assert!(!shows_action(body, "view_in_struct"), "{body}");
        match body.get("thread_ts") {
            Some(thread) => assert_eq!(thread, ts.as_str(), "{body}"),
            None => assert!(is_card(body), "{body}"),
        }
    }
    let bearers: Vec<Value> = std::fs::read_to_string(slack.dir.join("requests.jsonl"))
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .map(|entry| entry["bearer"].clone())
        .collect();
    assert!(bearers.iter().all(|bearer| bearer == true), "{bearers:?}");
}

/// A form body carrying `payload` as Slack sends an interactivity request.
fn form(payload: &Value) -> Vec<u8> {
    let mut body = b"payload=".to_vec();
    for byte in payload.to_string().bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            body.push(byte);
        } else {
            body.extend(format!("%{byte:02X}").bytes());
        }
    }
    body
}

/// A click on the card's mute menu (`value` its choice's value) or on Unmute (`value` the button's).
fn click_payload(channel_id: &str, ts: &str, action_id: &str, value: &str) -> Value {
    let mut action = json!({"action_id": action_id, "action_ts": "1.2"});
    if action_id == "struct_alert_mute" {
        action["selected_option"] = json!({"value": value});
    } else {
        action["value"] = json!(value);
    }
    json!({
        "type": "block_actions",
        "team": {"id": "T0TEAM"},
        "user": {"id": "U0ONCALL"},
        "channel": {"id": channel_id},
        "container": {"type": "message", "message_ts": ts, "channel_id": channel_id},
        "message": {"ts": ts},
        "actions": [action],
    })
}

/// The answer to `payload` signed with `secret` at `at` seconds since the epoch, taken at `now`.
async fn signed(
    clicks: &struct_evaluator::delivery::clicks::CardClicks,
    payload: &Value,
    secret: &str,
    at: i64,
    now: f64,
) -> (
    struct_evaluator::delivery::clicks::Answer,
    Option<struct_evaluator::delivery::clicks::Click>,
) {
    let body = form(payload);
    let timestamp = at.to_string();
    let signature = struct_notify::slack_signature::signature(
        &struct_notify::Secret::new(secret),
        &timestamp,
        &body,
    );
    clicks
        .answer(Some(&signature), Some(&timestamp), &body, now)
        .await
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: see the file's header"]
async fn a_signed_click_mutes_the_card_in_its_channel_only_and_unmute_lifts_it() {
    let pool = database().await;
    seed(&pool, condition(), json!([]), json!({"facts": facts(5.8)})).await;
    // The channel's destination holds its Slack app's signing secret; another channel's holds
    // another app's.
    unnamed("UPDATE struct.monitors SET delivery_configs = $1 WHERE id = 'm_1'")
        .bind(json!([
            {"type": "slack", "repeat_interval_seconds": 600,
             "config": {"channel": CHANNEL, "bot_token": TOKEN, "signing_secret": "secret-one"}},
            {"type": "slack", "repeat_interval_seconds": 600,
             "config": {"channel": "C0OTHER", "bot_token": TOKEN, "signing_secret": "secret-two"}},
        ]))
        .execute(&pool)
        .await
        .unwrap();
    let slack = Slack::start("cards_mute").await;
    let timeout = Duration::from_secs(10);
    let clicks = struct_evaluator::delivery::clicks::CardClicks::new(Arc::new(
        slack.sender(&pool, timeout, None),
    ));

    // The page posts the card with its menu: Unmute is not on it until it is muted.
    let page = deliver(
        &pool,
        &slack.sender(&pool, timeout, None),
        "DISPATCH_FIRING",
    )
    .await;
    assert!(matches!(page, Ok(SendOutcome::Delivered)), "{page:?}");
    let posted = slack.requests();
    let post = &posted
        .iter()
        .find(|(_, body)| body["channel"] == CHANNEL)
        .unwrap()
        .1;
    assert!(shows_action(post, "struct_alert_mute"), "{post}");
    assert!(!shows_action(post, "struct_alert_unmute"), "{post}");
    let stored = details(&pool).await;
    let ts = card(&stored)["ts"].as_str().unwrap().to_string();
    let channel_id = card(&stored)["channel_id"].as_str().unwrap().to_string();
    let now = Utc::now().timestamp();
    let mute = click_payload(
        &channel_id,
        &ts,
        "struct_alert_mute",
        r#"{"f":"f_1","m":"4h"}"#,
    );

    // Signed with no destination's secret, or more than five minutes away: refused, nothing done.
    for (secret, at) in [
        ("not-a-secret", now),
        ("secret-one", now - 301),
        ("secret-one", now + 301),
    ] {
        let (answer, click) = signed(&clicks, &mute, secret, at, now as f64).await;
        assert_eq!(answer.status, 401, "{secret} {at}");
        assert_eq!(answer.body, json!({"error": "Unauthorized"}));
        assert!(click.is_none());
    }
    // A signed body that isn't a payload is refused as such.
    let timestamp = now.to_string();
    let body = b"payload=not-json".to_vec();
    let signature = struct_notify::slack_signature::signature(
        &struct_notify::Secret::new("secret-one"),
        &timestamp,
        &body,
    );
    let (answer, click) = clicks
        .answer(Some(&signature), Some(&timestamp), &body, now as f64)
        .await;
    assert_eq!((answer.status, click.is_none()), (400, true));

    // Signed by the other channel's app, the click acts on nothing here.
    let (answer, click) = signed(&clicks, &mute, "secret-two", now, now as f64).await;
    assert_eq!((answer.status, &answer.body), (200, &json!({"ok": true})));
    assert_eq!(clicks.click(&click.unwrap()).await, "channel_refused");
    // A message that isn't the firing's card in that channel is not this card.
    let elsewhere = click_payload(
        &channel_id,
        "1.000001",
        "struct_alert_mute",
        r#"{"f":"f_1","m":"4h"}"#,
    );
    let (_, click) = signed(&clicks, &elsewhere, "secret-one", now, now as f64).await;
    assert_eq!(clicks.click(&click.unwrap()).await, "not_this_card");
    assert_eq!(card(&details(&pool).await).get("mute"), None);
    let before = slack.requests().len();

    // Signed by the channel's app within five minutes: muted for 4 hours by the clicker, and the
    // card is edited to say so, with Unmute.
    let (answer, click) = signed(&clicks, &mute, "secret-one", now - 300, now as f64).await;
    assert_eq!(answer.status, 200);
    let clicked_at = Utc::now();
    assert_eq!(clicks.click(&click.unwrap()).await, "muted");
    let stored = details(&pool).await;
    let muted = &card(&stored)["mute"];
    assert_eq!(muted["by"], "U0ONCALL");
    assert_eq!(muted["recovers"], false);
    let until = DateTime::parse_from_rfc3339(muted["until"].as_str().unwrap()).unwrap();
    let minutes = (until.with_timezone(&Utc) - clicked_at).num_minutes();
    assert!((239..=240).contains(&minutes), "{muted}");
    assert_eq!(card(&stored)["lease"], Value::Null);
    let edited = slack.requests();
    assert_eq!(edited.len(), before + 1, "{edited:#?}");
    let (method, edit) = &edited[before];
    assert_eq!(method, "chat.update");
    assert_eq!(edit["ts"], ts.as_str());
    assert!(edit.to_string().contains("🔕"), "{edit}");
    assert!(shows_action(edit, "struct_alert_unmute"), "{edit}");

    // While muted, a worse reminder edits the card and replies nothing in its thread.
    unnamed(
        "UPDATE struct.monitor_firings SET evaluation_details = \
         evaluation_details || jsonb_build_object('facts', $1::jsonb) WHERE id = 'f_1'",
    )
    .bind(facts(7.2))
    .execute(&pool)
    .await
    .unwrap();
    sent(&pool, "firing", 30).await;
    let repeat = deliver(
        &pool,
        &slack.sender(&pool, timeout, None),
        "DISPATCH_REPEAT",
    )
    .await;
    assert!(matches!(repeat, Ok(SendOutcome::Delivered)), "{repeat:?}");
    let after = slack.requests();
    let replies: Vec<&(String, Value)> = after[before + 1..]
        .iter()
        .filter(|(method, body)| {
            method == "chat.postMessage"
                && body["channel"] == CHANNEL
                && body.get("thread_ts").is_some()
        })
        .collect();
    assert!(replies.is_empty(), "{replies:#?}");

    // Unmute lifts it, and the card is edited back to the menu.
    let unmute = click_payload(&channel_id, &ts, "struct_alert_unmute", r#"{"f":"f_1"}"#);
    let (_, click) = signed(&clicks, &unmute, "secret-one", now, now as f64).await;
    let before = slack.requests().len();
    assert_eq!(clicks.click(&click.unwrap()).await, "unmuted");
    assert_eq!(card(&details(&pool).await)["mute"], Value::Null);
    let (method, edit) = slack.requests()[before].clone();
    assert_eq!(method, "chat.update");
    assert!(!shows_action(&edit, "struct_alert_unmute"), "{edit}");
    assert!(shows_action(&edit, "struct_alert_mute"), "{edit}");

    // With no Slack destination holding a signing secret, the route isn't there.
    unnamed("UPDATE struct.monitors SET delivery_configs = '[]'")
        .execute(&pool)
        .await
        .unwrap();
    let (answer, click) = signed(&clicks, &mute, "secret-one", now, now as f64).await;
    assert_eq!((answer.status, click.is_none()), (404, true));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: see the file's header"]
async fn open_in_struct_links_to_the_web_address_when_there_is_one() {
    let pool = database().await;
    seed(&pool, condition(), json!([]), json!({"facts": facts(5.8)})).await;
    let slack = Slack::start("cards_web").await;
    let sender = slack.sender(
        &pool,
        Duration::from_secs(10),
        Some("https://struct.example.com"),
    );
    let page = deliver(&pool, &sender, "DISPATCH_FIRING").await;
    assert!(matches!(page, Ok(SendOutcome::Delivered)), "{page:?}");
    let requests = slack.requests();
    assert!(
        shows_action(&requests[0].1, "view_in_struct"),
        "{requests:#?}"
    );
    assert!(
        !shows_action(&requests[0].1, "struct_alert_mute"),
        "{requests:#?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: see the file's header"]
async fn a_firing_paged_as_the_plain_message_before_this_release_keeps_it() {
    let pool = database().await;
    // As the release before this one left it: the page posted as the plain message, its thread kept
    // by receiver, and its ledger row.
    let old = json!({
        "facts": facts(5.8),
        "slack_threads": {
            format!("slack:{CHANNEL}"): {"channel": CHANNEL, "channel_id": CHANNEL, "ts": "1700000000.000100"}
        }
    });
    seed(&pool, condition(), json!([]), old).await;
    sent(&pool, "firing", 30).await;
    let slack = Slack::start("cards_old").await;
    let timeout = Duration::from_secs(10);

    let repeat = deliver(
        &pool,
        &slack.sender(&pool, timeout, None),
        "DISPATCH_REPEAT",
    )
    .await;
    assert!(matches!(repeat, Ok(SendOutcome::Delivered)), "{repeat:?}");
    unnamed(
        "UPDATE struct.monitor_firings SET state = 'resolved', ended_at = now() WHERE id = 'f_1'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let clear = deliver(
        &pool,
        &slack.sender(&pool, timeout, None),
        "DISPATCH_RESOLVED",
    )
    .await;
    assert!(matches!(clear, Ok(SendOutcome::Delivered)), "{clear:?}");

    let requests = slack.requests();
    assert_eq!(requests.len(), 2, "{requests:#?}");
    for (method, body) in &requests {
        assert_eq!(method, "chat.postMessage");
        assert_eq!(body["thread_ts"], "1700000000.000100", "{body}");
        assert!(!is_card(body), "{body}");
    }
    let stored = details(&pool).await;
    assert!(stored.get("slack_cards").is_none(), "{stored}");
    assert!(stored.get("dispatch_threads").is_none(), "{stored}");
    assert_eq!(stored["reminders_sent"][format!("slack:{CHANNEL}")], 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: see the file's header"]
async fn an_alert_this_release_posts_no_card_for_keeps_the_plain_message() {
    // A condition the card can't word, and a forecast, whose card the
    // hosted service posts (its rule accepts it: the card host's unit tests show it) and this
    // release doesn't. A monitor whose cards roll up gets its card: see
    // `a_roll_up_monitors_groups_share_one_card_until_the_last_closes`; so does an anomaly: see
    // `an_anomaly_card_says_how_far_from_normal_and_closes_in_place`.
    let forecast = json!({"condition": {
        "version": "struct-condition/1", "kind": "monitor", "window": "15m", "cadence": "1m",
        "queries": [{"name": "A", "signal": "metrics",
                     "metric": {"metric": "disk.used", "space": "max", "time": "latest"}}],
        "formulas": [{"name": "used", "expression": "A", "unit": "%"}],
        "detect": {"kind": "forecast", "on": "used", "op": ">=", "value": 90.0,
                   "horizon": "4h", "method": "linear"}
    }, "preset": null});
    let cases = [
        (json!({}), json!([]), json!({})),
        (forecast, json!([]), json!({"facts": facts(42.0)})),
    ];
    for (source_config, group_by_keys, firing_details) in cases {
        let pool = database().await;
        seed(&pool, source_config.clone(), group_by_keys, firing_details).await;
        let slack = Slack::start("cards_plain").await;
        let page = deliver(
            &pool,
            &slack.sender(&pool, Duration::from_secs(10), None),
            "DISPATCH_FIRING",
        )
        .await;
        assert!(matches!(page, Ok(SendOutcome::Delivered)), "{page:?}");
        let requests = slack.requests();
        assert_eq!(requests.len(), 1, "{source_config}: {requests:#?}");
        assert!(!is_card(&requests[0].1), "{source_config}: {requests:#?}");
        let stored = details(&pool).await;
        assert!(stored.get("slack_cards").is_none(), "{stored}");
        assert!(
            stored["slack_threads"][format!("slack:{CHANNEL}")]["ts"].is_string(),
            "{stored}"
        );
    }
}

/// An anomaly condition: checkout-api's server spans per minute, against their learned band.
fn anomaly() -> Value {
    json!({"condition": {
        "version": "struct-condition/1", "kind": "monitor", "window": "15m", "cadence": "1m",
        "queries": [{"name": "A", "signal": "traces", "aggregation": "count()",
                     "filter": "service.name = 'checkout-api' AND kind = 'server'"}],
        "detect": {"kind": "anomaly", "on": "A", "direction": "both"}
    }, "preset": null})
}

/// What the evaluator wrote about an anomaly check: 61.5 spans in the last minute against a band
/// of 38 to 54 around 46, outside it 13 of the 15 minutes counted.
fn anomaly_facts() -> Value {
    json!({
        "as_of": "2026-12-04T11:58:00Z",
        "current": 61.5,
        "leaves": [{"kind": "anomaly", "on": "A", "fires": true, "state": "ready", "value": 61.5,
                    "center": 46.0, "low": 38.0, "high": 54.0, "left": "above",
                    "counted": 15, "outside": 13}],
        "operands": {},
        "peak": 61.5,
        "version": 1
    })
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: see the file's header"]
async fn an_anomaly_card_says_how_far_from_normal_and_closes_in_place() {
    let pool = database().await;
    seed(
        &pool,
        anomaly(),
        json!([]),
        json!({"facts": anomaly_facts()}),
    )
    .await;
    let slack = Slack::start("cards_anomaly").await;
    let timeout = Duration::from_secs(10);

    // The page posts the unusual-value card: the value, how far it is from normal, and the band
    // and the minutes outside it on the small line.
    let page = deliver(
        &pool,
        &slack.sender(&pool, timeout, None),
        "DISPATCH_FIRING",
    )
    .await;
    assert!(matches!(page, Ok(SendOutcome::Delivered)), "{page:?}");
    let requests = slack.requests();
    assert_eq!(requests.len(), 1, "{requests:#?}");
    let (method, post) = &requests[0];
    assert_eq!(method, "chat.postMessage");
    assert!(post.get("thread_ts").is_none(), "{post}");
    assert!(is_card(post), "{post}");
    let text = post["text"].as_str().unwrap();
    assert!(
        text.starts_with("Critical · checkout-api 5xx rate: checkout-api had 61.5 server spans"),
        "{post}"
    );
    assert!(text.contains("above normal"), "{post}");
    assert!(post.to_string().contains("outside 13 of 15"), "{post}");
    let stored = details(&pool).await;
    let ts = card(&stored)["ts"]
        .as_str()
        .expect("the card's message")
        .to_string();
    assert_eq!(card(&stored)["family"]["letter"], "C");
    assert_eq!(card(&stored)["lease"], Value::Null);

    // The firing ends: the card closes in place.
    unnamed(
        "UPDATE struct.monitor_firings SET state = 'resolved', ended_at = now() WHERE id = 'f_1'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let clear = deliver(
        &pool,
        &slack.sender(&pool, timeout, None),
        "DISPATCH_RESOLVED",
    )
    .await;
    assert!(matches!(clear, Ok(SendOutcome::Delivered)), "{clear:?}");
    let closed = slack.requests()[1..].to_vec();
    assert_eq!(closed.len(), 1, "{closed:#?}");
    assert_eq!(closed[0].0, "chat.update");
    assert_eq!(closed[0].1["ts"], ts.as_str());
    assert_eq!(card(&details(&pool).await)["lease"], Value::Null);

    // One card, never the mute menu, and nothing uploaded without a chart font.
    for (method, body) in slack.requests() {
        assert!(!method.starts_with("files."), "{method}");
        assert!(!shows_action(&body, "struct_alert_mute"), "{body}");
    }
}

/// billing-worker's log lines, which alert once none came for ten minutes.
fn heartbeat() -> Value {
    json!({"condition": {
        "version": "struct-condition/1", "kind": "monitor", "window": "10m", "cadence": "1m",
        "queries": [{"name": "A", "signal": "logs", "aggregation": "count()",
                     "filter": "service.name = 'billing-worker'"}],
        "detect": {"kind": "threshold", "on": "A", "op": "<", "value": 1}
    }, "preset": null})
}

/// One attempt at `row` by a sender of its own, reading `series`.
async fn attempt(
    pool: &PgPool,
    slack: &Slack,
    series: &Arc<Telemetry>,
    row: ClaimedDelivery,
) -> Result<SendOutcome, SendError> {
    let sender = slack.sender(pool, Duration::from_secs(10), None);
    let (sender, until) = (sender.with_series(series.clone()), row.lease_until);
    sender.send(String::new(), row, until).await
}

/// One delivery of `action` for firing `firing` by a sender reading `series`: its requests to Slack.
async fn deliver_reading(
    pool: &PgPool,
    slack: &Slack,
    series: &Arc<Telemetry>,
    firing: &str,
    action: &str,
) -> Vec<(String, Value)> {
    let before = slack.requests().len();
    let row = leased_for(pool, firing, action).await;
    let sent = attempt(pool, slack, series, row).await;
    assert!(matches!(sent, Ok(SendOutcome::Delivered)), "{sent:?}");
    slack.requests()[before..].to_vec()
}

/// Firing `id` recovers.
async fn recovered(pool: &PgPool, id: &str) {
    unnamed("UPDATE struct.monitor_firings SET state = 'resolved', ended_at = now() WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
}

/// Firing `f_2` is the no-data alert of the monitor per route, which waits 5 minutes; `every_group`,
/// the one of a count that no rows at all meet.
async fn no_data_firing(pool: &PgPool, every_group: bool) {
    route_firing(pool, "f_2", "/pay", 0, 0.0).await;
    unnamed(
        "WITH waits AS (UPDATE struct.monitors SET for_seconds = 300) \
         UPDATE struct.monitor_firings SET evaluation_details = $1 WHERE id = 'f_2'",
    )
    .bind(json!({"no_data_alert": true, "floor_silence": every_group}))
    .execute(pool)
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: see the file's header"]
async fn a_went_quiet_card_says_since_when_and_what_came_last_and_closes_in_place() {
    // What the reads give in time is on the card; without it, the page is still one card, once.
    let cases: [(bool, &'static [&'static str]); 4] = [
        (false, &[]),
        (true, &[]),
        (false, &["raw"]),
        (false, &["time_series", "raw"]),
    ];
    for (fails, slow) in cases {
        let answers = |result| !fails && !slow.contains(&result);
        let pool = database().await;
        let details_now = json!({"facts": {"current": 0.0, "version": 1}});
        seed(&pool, heartbeat(), json!([]), details_now).await;
        let slack = Slack::start("cards_quiet").await;
        let asked = Arc::default();
        let series = Arc::new(Telemetry { fails, slow, asked });

        // The reads have 3 seconds between them, and the rest of the page 2 on a busy machine.
        let started = Instant::now();
        let page = deliver_reading(&pool, &slack, &series, "f_1", "DISPATCH_FIRING").await;
        let took = started.elapsed();
        assert!(took < Duration::from_secs(5), "{slow:?}: {took:?}");
        assert_eq!(page.len(), 1, "{page:#?}");
        let (method, post) = &page[0];
        assert_eq!(method, "chat.postMessage");
        assert!(is_card(post), "{post}");
        let text = post["text"].as_str().unwrap();
        let subject = "billing-worker hasn't logged anything for";
        assert!(text.contains(subject), "{text}");
        assert_eq!(text.contains("for 14 min"), answers("raw"), "{text}");
        let last_line = post.to_string().contains("invoice batch 8812 committed");
        assert_eq!(last_line, answers("raw"), "{post}");
        // The columns and the last line, of the lines the monitor counts, asked for together.
        let asked = series.asked.lock().unwrap().clone();
        let results = [&asked[0].0["result"], &asked[1].0["result"]];
        assert_eq!(results, ["time_series", "raw"]);
        assert!(asked[1].1 - asked[0].1 < Duration::from_secs(1));
        for (document, _) in &asked {
            let filter = &document["queries"][0]["filter"];
            assert_eq!(filter, "service.name = 'billing-worker'", "{document}");
        }
        let stored = details(&pool).await;
        let ts = card(&stored)["ts"].as_str().expect("the card").to_string();
        assert_eq!(card(&stored)["family"]["letter"], "E");
        let counts = &card(&stored)["evidence"]["counts"];
        assert_eq!(counts.is_array(), answers("time_series"), "{stored}");
        assert_eq!(card(&stored)["lease"], Value::Null);

        // Lines came back: another sender, as after a restart, closes the same card in place, and
        // without a chart font reads nothing again.
        recovered(&pool, "f_1").await;
        let closed = deliver_reading(&pool, &slack, &series, "f_1", "DISPATCH_RESOLVED").await;
        assert_eq!(closed.len(), 1, "{closed:#?}");
        assert!(on_the_card(&closed, &ts), "{closed:#?}");
        assert_eq!(series.asked.lock().unwrap().len(), 2);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: see the file's header"]
async fn a_grouped_monitors_no_data_alert_is_carded_from_its_own_firing() {
    // Whichever recovers first, each card is reminded, edited and closed on its own.
    let no_data = ["No data for 1", "once it's quiet for 10 min"];
    let every = ["Every group stopped reporting", "all are quiet for 5 min"];
    for (order, says) in [(["f_2", "f_3"], no_data), (["f_3", "f_2"], every)] {
        let pool = database().await;
        let details_now = json!({"facts": facts(5.8)});
        seed(&pool, per_route(), json!(["http.route"]), details_now).await;
        // A route that has fired for longer, so its firing holds the lease that elects who opens; its
        // page went out as the plain message.
        route_firing(&pool, "f_1", "/cart", 30, 5.8).await;
        no_data_firing(&pool, says == every).await;
        let slack = Slack::start("cards_no_data").await;
        let series = Arc::default();
        let page = deliver_reading(&pool, &slack, &series, "f_2", "DISPATCH_FIRING").await;
        assert_eq!(page.len(), 1, "{page:#?}");
        assert!(is_card(&page[0].1), "{page:#?}");
        let stored = details_of(&pool, "f_2").await;
        assert_eq!(card(&stored)["family"]["letter"], "E");
        let words = page[0].1.to_string();
        assert!(says.iter().all(|said| words.contains(said)), "{words}");
        // Its evidence is its own route's, not that of the route whose lease was held; or of every
        // row with a route.
        let own = if says == every { "!= ''" } else { "= '/pay'" };
        let asked = series.asked.lock().unwrap().clone();
        assert!(!asked.is_empty());
        for (document, _) in &asked {
            let filter = document["queries"][0]["filter"].as_str().unwrap();
            assert!(filter.contains(&format!("http.route {own}")), "{filter}");
        }
        assert!(card(&details_of(&pool, "f_1").await)["ts"].is_null());
        // A group whose page comes while the no-data card is open posts the groups' card, not joins it.
        route_firing(&pool, "f_3", "/items", 1, 7.1).await;
        let page = deliver_reading(&pool, &slack, &series, "f_3", "DISPATCH_FIRING").await;
        assert_eq!(page.len(), 1, "{page:#?}");
        assert_eq!(page[0].0, "chat.postMessage");
        assert!(is_card(&page[0].1), "{page:#?}");
        let mut cards = Vec::new();
        for own in order {
            // Each has been open for half an hour, with new words to show, and is due a reminder.
            reminder_due_for(&pool, &[CHANNEL]).await;
            let stored = unnamed(
                "UPDATE struct.monitor_firings SET evaluation_details = jsonb_set(jsonb_set(\
                 evaluation_details || jsonb_build_object('facts', $3::jsonb), \
                 ARRAY['slack_cards', $2, 'posted_at'], to_jsonb(now() - interval '30 minutes')), \
                 ARRAY['slack_cards', $2, 'evidence', 'since'], to_jsonb(now() - interval '44 minutes')) \
                 WHERE id = $1 RETURNING evaluation_details",
            );
            let stored = stored.bind(own).bind(CHANNEL).bind(facts(6.4));
            let stored: Value = stored.fetch_one(&pool).await.unwrap().get(0);
            assert_eq!(card(&stored)["anchor"], own);
            assert_eq!(card(&stored)["members"], json!([own]));
            let ts = card(&stored)["ts"].as_str().unwrap().to_string();
            // Slack fails the edit after the reply: the next attempt, another sender's, only edits.
            let took = json!({"status": 200, "body": {"ok": true, "channel": CHANNEL, "ts": "1797000000.000200"}});
            slack.answer_next(&[took, json!({"status": 503})]);
            let before = slack.requests().len();
            let row = leased_for(&pool, own, "DISPATCH_REPEAT").await;
            let tried = attempt(&pool, &slack, &series, row.clone()).await;
            assert_ends(&tried, &Ends::Retry("Slack answered HTTP 503"), own);
            let row = leased_again(&pool, &row).await;
            let retried = attempt(&pool, &slack, &series, row).await;
            assert!(matches!(retried, Ok(SendOutcome::Delivered)), "{retried:?}");
            let sent = slack.requests()[before..].to_vec();
            let methods: Vec<&str> = sent.iter().map(|(method, _)| method.as_str()).collect();
            assert_eq!(methods, ["chat.postMessage", "chat.update", "chat.update"]);
            assert!(on_the_card(&sent, &ts), "{own}: {sent:#?}");
            assert_eq!(card(&details_of(&pool, own).await)["reminders"], 1);
            cards.push(ts);
        }
        assert_ne!(cards[0], cards[1]);
        for (at, own) in order.into_iter().enumerate() {
            recovered(&pool, own).await;
            let sent = deliver_reading(&pool, &slack, &series, own, "DISPATCH_RESOLVED").await;
            assert!(on_the_card(&sent, &cards[at]), "{own}: {sent:#?}");
            for (other, id) in order.into_iter().enumerate() {
                let stored = details_of(&pool, id).await;
                let closed = card(&stored)["closed_at"].is_string();
                assert_eq!(closed, other <= at, "{stored}");
                assert_eq!(card(&stored)["lease"], Value::Null);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: see the file's header"]
async fn a_no_data_alert_keeps_the_plain_message_while_the_groups_card_is_open() {
    let pool = database().await;
    let details_now = json!({"facts": facts(5.8)});
    seed(&pool, per_route(), json!(["http.route"]), details_now).await;
    route_firing(&pool, "f_1", "/cart", 3, 5.8).await;
    let slack = Slack::start("cards_no_data_plain").await;
    let series = Arc::default();
    deliver_reading(&pool, &slack, &series, "f_1", "DISPATCH_FIRING").await;
    let ts = card(&details_of(&pool, "f_1").await)["ts"].clone();
    let ts = ts.as_str().expect("the groups' card").to_string();

    // Struct restarts, then the monitor's data stops: every delivery here is a new sender's, which
    // knows of the card only what the firings hold. The alert is a message of its own and the
    // groups' card isn't touched.
    no_data_firing(&pool, false).await;
    let alert = deliver_reading(&pool, &slack, &series, "f_2", "DISPATCH_FIRING").await;
    assert_eq!(alert.len(), 1, "{alert:#?}");
    let (method, plain) = &alert[0];
    assert_eq!(method, "chat.postMessage");
    assert!(!is_card(plain), "{plain}");
    assert!(plain["thread_ts"].is_null(), "{plain}");
    let text = plain["text"].as_str().unwrap();
    assert!(text.contains("no data"), "{text}");
    let anchor = details_of(&pool, "f_1").await;
    assert_eq!(card(&anchor)["members"], json!(["f_1"]));
    let alert = details_of(&pool, "f_2").await;
    assert!(alert.get("slack_cards").is_none(), "{alert}");
    let thread = &alert["slack_threads"][format!("slack:{CHANNEL}")]["ts"];

    // Data comes back and the group recovers: the card closes on its one group, and only then the
    // no-data alert's all-clear, which still replies to its own message.
    recovered(&pool, "f_1").await;
    recovered(&pool, "f_2").await;
    let closed = deliver_reading(&pool, &slack, &series, "f_1", "DISPATCH_RESOLVED").await;
    assert!(on_the_card(&closed, &ts), "{closed:#?}");
    assert!(!json!(closed).to_string().contains("2 of"), "{closed:#?}");
    let reply = deliver_reading(&pool, &slack, &series, "f_2", "DISPATCH_RESOLVED").await;
    assert_eq!(reply.len(), 1, "{reply:#?}");
    assert!(!is_card(&reply[0].1), "{reply:#?}");
    assert_eq!(&reply[0].1["thread_ts"], thread, "{reply:#?}");
    // It never read as several groups.
    let anchor = details_of(&pool, "f_1").await;
    assert!(card(&anchor)["family"].is_null(), "{anchor}");
    assert!(card(&anchor)["closed_at"].is_string(), "{anchor}");
}

/// The API's telemetry as a fake: three routes' series per group, in percent; and for a card's query
/// documents, billing-worker's last line, 14 minutes ago, in the hour's columns and on its own, or
/// nothing when it `fails`. A document whose result is `slow` is never answered. It keeps each
/// document it is asked, and when its read started.
#[derive(Default)]
struct Telemetry {
    fails: bool,
    slow: &'static [&'static str],
    asked: Arc<Mutex<Vec<(Value, Instant)>>>,
}

impl struct_evaluator::delivery::cards::ChartSeries for Telemetry {
    fn read(
        &self,
        _monitor_id: &str,
        _window_seconds: i64,
        _bucket_seconds: i64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send>> {
        Box::pin(async { Err("not asked here".to_string()) })
    }

    fn read_groups(
        &self,
        _monitor_id: &str,
        _end: Option<DateTime<Utc>>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send>> {
        let group = |route: &str, value: f64| {
            json!({"groupDimensions": {"http.route": route}, "buckets": [
                {"at": "2026-12-04T11:55:00Z", "value": value},
                {"at": "2026-12-04T12:00:00Z", "value": value}
            ]})
        };
        let answer = json!({
            "buckets": [],
            "groups": [group("/cart", 5.8), group("/pay", 7.1), group("/items", 1.2)],
            "groupsTruncated": 0,
            "unitLabel": "%"
        });
        Box::pin(async move { Ok(answer) })
    }

    fn read_band(
        &self,
        _monitor_id: &str,
        _group: &[(String, Value)],
        _started_at: DateTime<Utc>,
        _end: DateTime<Utc>,
        _budget_seconds: f64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send>> {
        Box::pin(async { Err("not asked here".to_string()) })
    }

    fn read_document(
        &self,
        document: Value,
        at: DateTime<Utc>,
        _budget_seconds: f64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send>> {
        let last = (at - chrono::TimeDelta::minutes(14)).to_rfc3339();
        let answer = match document["result"].as_str() {
            _ if self.fails => Err("the telemetry store couldn't answer it".to_string()),
            Some("time_series") => {
                Ok(json!({"points": [{"bucket": last, "group": "", "value": 4}]}))
            }
            _ => Ok(json!({"rows": [{"fields": {
                "timestamp": last, "body": "invoice batch 8812 committed",
                "service.name": "billing-worker", "severity_text": "INFO"
            }}]})),
        };
        let slow = self.slow.iter().any(|result| document["result"] == *result);
        let asked = self.asked.clone();
        Box::pin(async move {
            asked.lock().unwrap().push((document, Instant::now()));
            if slow {
                std::future::pending::<()>().await;
            }
            answer
        })
    }
}

/// The threshold family's condition per route, whose cards roll up into one per channel.
fn per_route() -> Value {
    let mut source = condition();
    for query in source["condition"]["queries"].as_array_mut().unwrap() {
        query["groupBy"] = json!(["http.route"]);
    }
    source
}

/// Firing `id` of monitor `m_1` for route `route`, open since `minutes_ago`, at `current` percent.
async fn route_firing(pool: &PgPool, id: &str, route: &str, minutes_ago: i32, current: f64) {
    unnamed(
        "INSERT INTO struct.monitor_firings (id, monitor_id, state, started_at, query_value, \
         fingerprint, evaluation_details, group_dimensions) VALUES ($1, 'm_1', 'firing', \
         now() - make_interval(mins => $2), $3, $1, $4, $5) \
         ON CONFLICT (id) DO UPDATE SET group_dimensions = excluded.group_dimensions",
    )
    .bind(id)
    .bind(minutes_ago)
    .bind(current)
    .bind(json!({"facts": facts(current)}))
    .bind(json!({"http.route": route}))
    .execute(pool)
    .await
    .unwrap();
}

/// Firing `id`'s evaluation details as stored now.
async fn details_of(pool: &PgPool, id: &str) -> Value {
    unnamed("SELECT evaluation_details FROM struct.monitor_firings WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
        .get(0)
}

/// One delivery of `action` for firing `firing` by a sender reading the routes' series.
async fn deliver_route(
    pool: &PgPool,
    slack: &Slack,
    firing: &str,
    action: &str,
) -> Result<SendOutcome, SendError> {
    let sender = slack
        .sender(pool, Duration::from_secs(10), None)
        .with_series(Arc::<Telemetry>::default());
    let row = leased_for(pool, firing, action).await;
    sender
        .send(String::new(), row.clone(), row.lease_until)
        .await
}

/// Whether `requests` edit the card `ts` at least once and otherwise only reply in its thread.
fn on_the_card(requests: &[(String, Value)], ts: &str) -> bool {
    let edits = requests
        .iter()
        .filter(|(method, body)| method == "chat.update" && body["ts"] == ts)
        .count();
    let replies = requests
        .iter()
        .filter(|(method, body)| method == "chat.postMessage" && body["thread_ts"] == ts)
        .count();
    edits > 0 && edits + replies == requests.len()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: see the file's header"]
async fn a_roll_up_monitors_groups_share_one_card_until_the_last_closes() {
    let pool = database().await;
    seed(
        &pool,
        per_route(),
        json!(["http.route"]),
        json!({"facts": facts(5.8)}),
    )
    .await;
    route_firing(&pool, "f_1", "/cart", 3, 5.8).await;
    let slack = Slack::start("cards_rollup").await;

    // The first route's page posts the card, which opens the episode on its firing.
    let page = deliver_route(&pool, &slack, "f_1", "DISPATCH_FIRING").await;
    assert!(matches!(page, Ok(SendOutcome::Delivered)), "{page:?}");
    let requests = slack.requests();
    assert_eq!(requests.len(), 1, "{requests:#?}");
    assert_eq!(requests[0].0, "chat.postMessage");
    assert!(is_card(&requests[0].1), "{requests:#?}");
    let anchor = details_of(&pool, "f_1").await;
    let ts = card(&anchor)["ts"].as_str().expect("the card").to_string();
    assert_eq!(card(&anchor)["anchor"], "f_1");
    assert_eq!(card(&anchor)["members"], json!(["f_1"]));

    // A second route fires: its page joins the card, which now reads as several routes, edited
    // in place (the higher route's value is said in its thread); nothing new is posted at the top.
    // Its own state points at the card.
    route_firing(&pool, "f_2", "/pay", 1, 7.1).await;
    let join = deliver_route(&pool, &slack, "f_2", "DISPATCH_FIRING").await;
    assert!(matches!(join, Ok(SendOutcome::Delivered)), "{join:?}");
    let joined = slack.requests()[1..].to_vec();
    assert!(on_the_card(&joined, &ts), "{joined:#?}");
    let last = &joined.last().unwrap().1;
    assert!(last.to_string().contains("2 of 3"), "{last}");
    let anchor = details_of(&pool, "f_1").await;
    assert_eq!(card(&anchor)["members"], json!(["f_1", "f_2"]));
    assert_eq!(card(&anchor)["family"]["letter"], "B");
    assert_eq!(card(&anchor)["evidence"]["total"], 3);
    assert_eq!(card(&anchor)["lease"], Value::Null);
    let member = details_of(&pool, "f_2").await;
    assert_eq!(card(&member)["anchor"], "f_1");
    assert_eq!(card(&member)["ts"], ts.as_str());
    assert_eq!(member["dispatch_threads"]["slack"][CHANNEL], ts.as_str());

    // The first route recovers: the card is edited and stays open for the second.
    unnamed(
        "UPDATE struct.monitor_firings SET state = 'resolved', ended_at = now() WHERE id = 'f_1'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let before = slack.requests().len();
    let first = deliver_route(&pool, &slack, "f_1", "DISPATCH_RESOLVED").await;
    assert!(matches!(first, Ok(SendOutcome::Delivered)), "{first:?}");
    let edited = slack.requests()[before..].to_vec();
    assert!(on_the_card(&edited, &ts), "{edited:#?}");
    assert!(card(&details_of(&pool, "f_1").await)
        .get("closed_at")
        .is_none());

    // The last route recovers: the card closes in place.
    unnamed(
        "UPDATE struct.monitor_firings SET state = 'resolved', ended_at = now() WHERE id = 'f_2'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let before = slack.requests().len();
    let last = deliver_route(&pool, &slack, "f_2", "DISPATCH_RESOLVED").await;
    assert!(matches!(last, Ok(SendOutcome::Delivered)), "{last:?}");
    let closed = slack.requests()[before..].to_vec();
    assert!(on_the_card(&closed, &ts), "{closed:#?}");
    let anchor = details_of(&pool, "f_1").await;
    assert!(card(&anchor)["closed_at"].is_string(), "{anchor}");
    assert_eq!(card(&anchor)["lease"], Value::Null);

    // One card: one post, never the mute menu, and nothing uploaded without a chart font.
    let every = slack.requests();
    let posts = every
        .iter()
        .filter(|(method, body)| method == "chat.postMessage" && body.get("thread_ts").is_none())
        .count();
    assert_eq!(posts, 1, "{every:#?}");
    for (method, body) in &every {
        assert!(!method.starts_with("files."), "{every:#?}");
        assert!(!shows_action(body, "struct_alert_mute"), "{body}");
    }
}

/// How a Slack call's failure ends the delivery.
#[derive(Clone, Debug, PartialEq)]
enum Ends {
    Permanent,
    /// Tried again, with an error that says this. The queue's kind is `retriable` whichever
    /// receiver failed: the error names the receiver and what it answered.
    Retry(&'static str),
    RetryAfter(f64),
}

/// `outcome` ends the delivery as `expected` says.
fn assert_ends(outcome: &Result<SendOutcome, SendError>, expected: &Ends, what: &str) {
    match (outcome, expected) {
        (Ok(SendOutcome::Permanent), Ends::Permanent) => {}
        (
            Ok(SendOutcome::Retry {
                error_kind, error, ..
            }),
            Ends::Retry(says),
        ) => {
            assert_eq!(error_kind, "retriable", "{what}");
            let error = error.as_deref().unwrap_or_default();
            assert!(
                error.starts_with(&format!("slack slack:{CHANNEL}: ")) && error.contains(says),
                "{what}: {error}"
            );
        }
        (
            Ok(SendOutcome::RetryAfter {
                retry_after_seconds,
                ..
            }),
            Ends::RetryAfter(seconds),
        ) => assert_eq!(retry_after_seconds, seconds, "{what}"),
        (other, expected) => panic!("{what}: {other:?}, where {expected:?} was expected"),
    }
}

/// Each failure a Slack call can answer, and how it ends the delivery: as a plain message's would.
fn failures() -> Vec<(&'static str, Value, Ends)> {
    let refused = |error: &str| json!({"status": 200, "body": {"ok": false, "error": error}});
    vec![
        (
            "the bot left the channel",
            refused("not_in_channel"),
            Ends::Permanent,
        ),
        (
            "the channel is gone",
            refused("channel_not_found"),
            Ends::Permanent,
        ),
        (
            "the token is refused",
            refused("invalid_auth"),
            Ends::Permanent,
        ),
        (
            "the message was deleted",
            refused("message_not_found"),
            Ends::Retry("Slack refused the message: message_not_found"),
        ),
        (
            "rate limited",
            json!({"status": 429, "retry_after": 7}),
            Ends::RetryAfter(7.0),
        ),
        (
            "Slack failed",
            json!({"status": 503}),
            Ends::Retry("Slack answered HTTP 503"),
        ),
        (
            "no answer in time",
            json!({"hold": 4}),
            Ends::Retry("Slack didn't answer within 1s"),
        ),
    ]
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: see the file's header"]
async fn a_post_that_fails_fails_the_page_stores_no_card_and_the_next_attempt_posts_once() {
    for (what, answer, expected) in failures() {
        let pool = database().await;
        seed(&pool, condition(), json!([]), json!({"facts": facts(5.8)})).await;
        let slack = Slack::start("cards_post_fails").await;
        let sender = slack.sender(&pool, Duration::from_secs(1), None);
        slack.answer_next(&[answer]);
        let failed = deliver(&pool, &sender, "DISPATCH_FIRING").await;
        assert_ends(&failed, &expected, what);
        let stored = details(&pool).await;
        assert!(card(&stored).get("ts").is_none(), "{what}: {stored}");
        assert_eq!(card(&stored)["lease"], Value::Null, "{what}: {stored}");

        let retried = deliver(&pool, &sender, "DISPATCH_FIRING").await;
        assert!(
            matches!(retried, Ok(SendOutcome::Delivered)),
            "{what}: {retried:?}"
        );
        let posts = slack.requests();
        assert_eq!(posts.len(), 2, "{what}: {posts:#?}");
        let stored = details(&pool).await;
        assert!(card(&stored)["ts"].is_string(), "{what}: {stored}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: see the file's header"]
async fn an_edit_or_a_reply_that_fails_fails_the_delivery_and_keeps_the_card() {
    for (what, answer, expected) in failures() {
        let pool = database().await;
        seed(&pool, condition(), json!([]), json!({"facts": facts(5.8)})).await;
        let slack = Slack::start("cards_edit_fails").await;
        let sender = slack.sender(&pool, Duration::from_secs(1), None);
        let page = deliver(&pool, &sender, "DISPATCH_FIRING").await;
        assert!(
            matches!(page, Ok(SendOutcome::Delivered)),
            "{what}: {page:?}"
        );
        let ts = card(&details(&pool).await)["ts"]
            .as_str()
            .unwrap()
            .to_string();

        // A reminder's reply fails: the delivery fails, uncounted, the card kept.
        sent(&pool, "firing", 30).await;
        slack.answer_next(std::slice::from_ref(&answer));
        let reminder = deliver(&pool, &sender, "DISPATCH_REPEAT").await;
        assert_ends(&reminder, &expected, &format!("{what}: the reply"));
        let stored = details(&pool).await;
        assert_eq!(card(&stored)["ts"], ts.as_str(), "{what}");
        assert!(
            card(&stored).get("reminders").is_none_or(|n| n == 0),
            "{what}: {stored}"
        );
        assert_eq!(card(&stored)["lease"], Value::Null, "{what}: {stored}");

        // The all-clear's edit fails: the delivery fails, the card kept; the next attempt closes
        // it with one edit.
        unnamed(
            "UPDATE struct.monitor_firings SET state = 'resolved', ended_at = now() WHERE id = 'f_1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        slack.answer_next(std::slice::from_ref(&answer));
        let before = slack.requests().len();
        let clear = deliver(&pool, &sender, "DISPATCH_RESOLVED").await;
        assert_ends(&clear, &expected, &format!("{what}: the edit"));
        let tried = slack.requests()[before..].to_vec();
        assert!(
            tried
                .iter()
                .all(|(method, body)| method == "chat.update" && body["ts"] == ts.as_str()),
            "{what}: {tried:#?}"
        );
        let stored = details(&pool).await;
        assert_eq!(card(&stored)["ts"], ts.as_str(), "{what}");
        assert_eq!(card(&stored)["lease"], Value::Null, "{what}: {stored}");
        let before = slack.requests().len();
        let retried = deliver(&pool, &sender, "DISPATCH_RESOLVED").await;
        assert!(
            matches!(retried, Ok(SendOutcome::Delivered)),
            "{what}: {retried:?}"
        );
        let closed = slack.requests()[before..].to_vec();
        assert_eq!(closed.len(), 1, "{what}: {closed:#?}");
        assert_eq!(closed[0].0, "chat.update", "{what}");
    }
}

/// The queue's next attempt at `row`: the same row, with its offer's time, leased again.
async fn leased_again(pool: &PgPool, row: &ClaimedDelivery) -> ClaimedDelivery {
    let token = uuid::Uuid::new_v4();
    let lease_until = Utc::now() + chrono::TimeDelta::seconds(60);
    let again = unnamed(
        "UPDATE struct.monitor_delivery SET status = 'pending', attempts = attempts + 1, \
         lease_token = $2, lease_until = $3, updated_at = now() WHERE id = $1 RETURNING attempts",
    )
    .bind(&row.id)
    .bind(token)
    .bind(lease_until)
    .fetch_one(pool)
    .await
    .unwrap();
    ClaimedDelivery {
        attempts: again.get("attempts"),
        lease_token: token,
        lease_until,
        ..row.clone()
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: see the file's header"]
async fn a_reminder_whose_edit_fails_is_replied_once_and_its_next_attempt_only_edits_the_card() {
    let edits_that_fail = [
        "rate limited",
        "Slack failed",
        "no answer in time",
        "the message was deleted",
    ];
    for (what, answer, expected) in failures()
        .into_iter()
        .filter(|(what, ..)| edits_that_fail.contains(what))
    {
        let pool = database().await;
        seed(&pool, condition(), json!([]), json!({"facts": facts(5.8)})).await;
        let slack = Slack::start("cards_reminder_retry").await;
        let sender = slack.sender(&pool, Duration::from_secs(1), None);
        let page = deliver(&pool, &sender, "DISPATCH_FIRING").await;
        assert!(
            matches!(page, Ok(SendOutcome::Delivered)),
            "{what}: {page:?}"
        );
        let ts = card(&details(&pool).await)["ts"]
            .as_str()
            .unwrap()
            .to_string();

        // A reminder is due and the value moved: the card replies in its thread, then edits the
        // card. Slack takes the reply and fails the edit, so the delivery fails.
        unnamed(
            "UPDATE struct.monitor_firings SET evaluation_details = \
             evaluation_details || jsonb_build_object('facts', $1::jsonb) WHERE id = 'f_1'",
        )
        .bind(facts(6.1))
        .execute(&pool)
        .await
        .unwrap();
        sent(&pool, "firing", 30).await;
        let took = json!({"status": 200, "body": {"ok": true, "channel": CHANNEL, "ts": "1797000000.000200"}});
        slack.answer_next(&[took, answer]);
        let before = slack.requests().len();
        let row = leased(&pool, "DISPATCH_REPEAT").await;
        let first = sender
            .send(String::new(), row.clone(), row.lease_until)
            .await;
        assert_ends(&first, &expected, &format!("{what}: the edit"));
        let tried = slack.requests()[before..].to_vec();
        assert_eq!(tried.len(), 2, "{what}: {tried:#?}");
        assert_eq!(tried[0].0, "chat.postMessage", "{what}");
        assert_eq!(tried[0].1["thread_ts"], ts.as_str(), "{what}");
        assert!(
            tried[0].1["text"]
                .as_str()
                .unwrap()
                .contains("Still firing"),
            "{what}: {tried:#?}"
        );
        assert_eq!(tried[1].0, "chat.update", "{what}");
        assert_eq!(card(&details(&pool).await)["reminders"], 1, "{what}");

        // The queue tries the same row again: the card is edited to the new value, and its
        // reminder isn't replied again.
        let before = slack.requests().len();
        let again = leased_again(&pool, &row).await;
        let retried = sender
            .send(String::new(), again.clone(), again.lease_until)
            .await;
        assert!(
            matches!(retried, Ok(SendOutcome::Delivered)),
            "{what}: {retried:?}"
        );
        let retry = slack.requests()[before..].to_vec();
        assert_eq!(retry.len(), 1, "{what}: {retry:#?}");
        assert_eq!(retry[0].0, "chat.update", "{what}");
        assert_eq!(retry[0].1["ts"], ts.as_str(), "{what}");
        assert!(
            retry[0].1["text"].as_str().unwrap().contains("6.1%"),
            "{what}: {retry:#?}"
        );
        let replies = slack
            .requests()
            .iter()
            .filter(|(method, body)| {
                method == "chat.postMessage" && body["thread_ts"] == ts.as_str()
            })
            .count();
        assert_eq!(replies, 1, "{what}");
        let stored = details(&pool).await;
        assert_eq!(card(&stored)["reminders"], 1, "{what}: {stored}");
        assert_eq!(card(&stored)["lease"], Value::Null, "{what}: {stored}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: see the file's header"]
async fn a_failed_card_send_and_a_failed_refresh_are_logged_as_alerts_not_delivered() {
    let mark = logs().lock().unwrap().len();
    let pool = database().await;
    seed(&pool, condition(), json!([]), json!({"facts": facts(5.8)})).await;
    let slack = Slack::start("cards_logged").await;
    let sender = slack.sender(&pool, Duration::from_secs(1), None);

    // A page Slack refuses (the app isn't in the channel); the next attempt posts the card.
    slack.answer_next(&[json!({"status": 200, "body": {"ok": false, "error": "not_in_channel"}})]);
    let refused = deliver(&pool, &sender, "DISPATCH_FIRING").await;
    assert!(matches!(refused, Ok(SendOutcome::Permanent)), "{refused:?}");
    let page = deliver(&pool, &sender, "DISPATCH_FIRING").await;
    assert!(matches!(page, Ok(SendOutcome::Delivered)), "{page:?}");

    // A reminder its receiver's interval holds back, after the value moved: the card's refresh
    // edits it, and Slack can't find the message. The delivery isn't failed by it.
    unnamed(
        "UPDATE struct.monitor_firings SET evaluation_details = \
         evaluation_details || jsonb_build_object('facts', $1::jsonb) WHERE id = 'f_1'",
    )
    .bind(facts(6.1))
    .execute(&pool)
    .await
    .unwrap();
    sent(&pool, "firing", 0).await;
    slack.answer_next(&[
        json!({"status": 200, "body": {"ok": false, "error": "message_not_found"}}),
    ]);
    let check = deliver(&pool, &sender, "DISPATCH_REPEAT").await;
    assert!(matches!(check, Ok(SendOutcome::Delivered)), "{check:?}");
    assert_eq!(slack.requests().len(), 3, "{:#?}", slack.requests());

    // Each failure is a line `alert not delivered`, with the fields a plain send's failure has
    // and which card operation it was; the card's sends are `alert delivered`.
    let logged = logged_since(mark);
    let failed: Vec<&str> = logged
        .lines()
        .filter(|line| line.contains("alert not delivered"))
        .collect();
    assert_eq!(failed.len(), 2, "{logged}");
    for (line, operation, class, reason) in [
        (failed[0], "send", "permanent", "slack_not_in_channel"),
        (failed[1], "refresh", "retriable", "slack_message_not_found"),
    ] {
        assert!(line.contains(" WARN "), "{line}");
        for field in [
            "monitor=m_1".to_string(),
            "firing=f_1".to_string(),
            format!("receiver=slack:{CHANNEL}"),
            "kind=\"slack\"".to_string(),
            format!("class={class}"),
            format!("reason=\"{reason}\""),
            format!("card=\"{operation}\""),
            "took_ms=".to_string(),
        ] {
            assert!(line.contains(&field), "{field} in {line}");
        }
    }
    let delivered = logged
        .lines()
        .filter(|line| line.contains("alert delivered") && line.contains("card=\"send\""))
        .count();
    assert_eq!(delivered, 1, "{logged}");
    // Never the token, and never the card's words.
    assert!(!logged.contains(TOKEN), "{logged}");
    assert!(!logged.contains("checkout-api 5xx rate:"), "{logged}");
    assert!(!logged.contains("server spans match"), "{logged}");
}

/// From now on the store refuses every write of a card's state, as a store that went away would.
async fn refuse_card_writes(pool: &PgPool) {
    sqlx::raw_sql(
        "CREATE FUNCTION struct.refuse_card_writes() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN \
           IF NEW.evaluation_details -> 'slack_cards' IS DISTINCT FROM OLD.evaluation_details -> 'slack_cards' \
              AND NEW.updated_at > now() - interval '1 hour' \
              AND NOT (NEW.evaluation_details -> 'slack_cards' -> 'C0ALERTS' -> 'lease' ->> 'owner' \
                       IS DISTINCT FROM OLD.evaluation_details -> 'slack_cards' -> 'C0ALERTS' -> 'lease' ->> 'owner' \
                       AND jsonb_typeof(NEW.evaluation_details -> 'slack_cards' -> 'C0ALERTS' -> 'lease') = 'object') THEN \
             RAISE EXCEPTION 'the store is gone'; \
           END IF; \
           RETURN NEW; \
         END $$; \
         CREATE TRIGGER refuse_card_writes BEFORE UPDATE ON struct.monitor_firings \
         FOR EACH ROW EXECUTE FUNCTION struct.refuse_card_writes();",
    )
    .execute(pool)
    .await
    .unwrap();
}

async fn accept_card_writes(pool: &PgPool) {
    sqlx::raw_sql("DROP TRIGGER refuse_card_writes ON struct.monitor_firings")
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: see the file's header"]
async fn a_sender_that_dies_after_slack_took_the_post_leaves_the_lease_to_lapse() {
    let pool = database().await;
    seed(&pool, condition(), json!([]), json!({"facts": facts(5.8)})).await;
    let slack = Slack::start("cards_crash").await;
    let sender = slack.sender(&pool, Duration::from_secs(10), None);

    // Slack takes the post; the card's state can't be stored (the anchor is tried three times),
    // nor its lease given back.
    refuse_card_writes(&pool).await;
    let crashed = deliver(&pool, &sender, "DISPATCH_FIRING").await;
    assert_ends(
        &crashed,
        &Ends::Retry("the alert card's state wasn't stored"),
        "the state lost",
    );
    accept_card_writes(&pool).await;
    assert_eq!(slack.requests().len(), 1);
    let stored = details(&pool).await;
    assert!(card(&stored).get("ts").is_none(), "{stored}");
    let until: DateTime<Utc> = card(&stored)["lease"]["until"]
        .as_str()
        .expect("the lease is still held")
        .parse()
        .unwrap();
    assert!(until > Utc::now(), "{stored}");

    // While the lease holds, another attempt posts nothing: the card is busy.
    let busy = deliver(&pool, &sender, "DISPATCH_FIRING").await;
    assert_ends(
        &busy,
        &Ends::Retry("another change to the alert card holds it"),
        "the lease held",
    );
    assert_eq!(slack.requests().len(), 1);

    // Once it lapses, the next attempt posts the card again, as the hosted service does: the first
    // post stays in the channel, unknown to the card.
    unnamed(
        "UPDATE struct.monitor_firings SET evaluation_details = jsonb_set(evaluation_details, \
         '{slack_cards,C0ALERTS,lease,until}', to_jsonb((now() - interval '1 second')::text)) \
         WHERE id = 'f_1'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let retried = deliver(&pool, &sender, "DISPATCH_FIRING").await;
    assert!(matches!(retried, Ok(SendOutcome::Delivered)), "{retried:?}");
    let posts = slack.requests();
    assert_eq!(posts.len(), 2, "{posts:#?}");
    let stored = details(&pool).await;
    assert!(card(&stored)["ts"].is_string(), "{stored}");
    assert_eq!(card(&stored)["lease"], Value::Null);
}

async fn seed_receivers_then_page(pool: &PgPool, slack: &Slack, plain: &[&str], channels: &[&str]) {
    let threads: serde_json::Map<String, Value> = plain
        .iter()
        .map(|channel| {
            (
                format!("slack:{channel}"),
                json!({"channel": channel, "channel_id": channel, "ts": "1700000000.000100"}),
            )
        })
        .collect();
    seed(
        pool,
        condition(),
        json!([]),
        json!({"facts": facts(5.8), "slack_threads": threads}),
    )
    .await;
    slack_receivers(pool, channels).await;
    let page = deliver(
        pool,
        &slack.sender(pool, Duration::from_secs(10), None),
        "DISPATCH_FIRING",
    )
    .await;
    assert!(matches!(page, Ok(SendOutcome::Delivered)), "{page:?}");
}

async fn slack_receivers(pool: &PgPool, channels: &[&str]) {
    let configs: Vec<Value> = channels
        .iter()
        .map(|channel| {
            json!({
                "type": "slack",
                "repeat_interval_seconds": 600,
                "config": {"channel": channel, "bot_token": TOKEN}
            })
        })
        .collect();
    unnamed("UPDATE struct.monitors SET delivery_configs = $1 WHERE id = 'm_1'")
        .bind(Value::Array(configs))
        .execute(pool)
        .await
        .unwrap();
}

async fn reminder_due_for(pool: &PgPool, channels: &[&str]) {
    let keys: Vec<String> = channels
        .iter()
        .map(|channel| format!("slack:{channel}:firing"))
        .collect();
    unnamed(
        "UPDATE struct.monitor_notifications SET sent_at = now() - interval '30 minutes' \
         WHERE receiver_key = ANY($1)",
    )
    .bind(keys)
    .execute(pool)
    .await
    .unwrap();
    unnamed(
        "UPDATE struct.monitor_firings SET evaluation_details = \
         evaluation_details || jsonb_build_object('facts', $1::jsonb) WHERE id = 'f_1'",
    )
    .bind(facts(6.4))
    .execute(pool)
    .await
    .unwrap();
}

fn journal(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("requests.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

fn most_held_at_once(entries: &[Value]) -> i64 {
    let mut changes: Vec<(&str, i64)> = entries
        .iter()
        .filter_map(|entry| {
            let change = match entry["outcome"].as_str()? {
                "held" => 1,
                "200" | "closed_by_client" => -1,
                _ => return None,
            };
            Some((entry["at"].as_str()?, change))
        })
        .collect();
    changes.sort();
    let mut held = 0;
    let mut most = 0;
    for (_, change) in changes {
        held += change;
        most = most.max(held);
    }
    most
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: see the file's header"]
async fn a_deliverys_plain_sends_card_sends_and_refreshes_share_one_limit() {
    let pool = database().await;
    let plain = ["C0PLAIN1", "C0PLAIN2"];
    let reminded = ["C0CARD1", "C0CARD2"];
    let refreshed = ["C0CARD3", "C0CARD4"];
    let channels: Vec<&str> = plain
        .iter()
        .chain(&reminded)
        .chain(&refreshed)
        .copied()
        .collect();
    let slack = Slack::start("cards_one_limit").await;
    seed_receivers_then_page(&pool, &slack, &plain, &channels).await;
    let stored = details(&pool).await;
    for channel in reminded.iter().chain(&refreshed) {
        assert!(stored["slack_cards"][channel]["ts"].is_string(), "{stored}");
    }
    let due: Vec<&str> = plain.iter().chain(&reminded).copied().collect();
    reminder_due_for(&pool, &due).await;

    std::fs::write(slack.dir.join("mode"), "hold 1\n").unwrap();
    let mark = journal(&slack.dir).len();
    let limits = struct_notify::Limits {
        per_send: Duration::from_secs(15),
        concurrency: 2,
    };
    let repeat = deliver(&pool, &slack.limited(&pool, limits), "DISPATCH_REPEAT").await;
    assert!(matches!(repeat, Ok(SendOutcome::Delivered)), "{repeat:?}");
    let held = journal(&slack.dir)[mark..].to_vec();
    for channel in &channels {
        assert!(
            held.iter()
                .any(|entry| entry["outcome"] == "200" && entry["body"]["channel"] == *channel),
            "{channel}: {held:#?}"
        );
    }
    for channel in &refreshed {
        assert!(
            held.iter().all(|entry| entry["body"]["channel"] != *channel
                || entry["request"].as_str().unwrap().contains("/chat.update")),
            "{channel}: {held:#?}"
        );
    }
    assert_eq!(most_held_at_once(&held), 2, "{held:#?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: see the file's header"]
async fn a_send_or_refresh_waiting_for_its_turn_does_not_start_once_too_little_time_is_left() {
    let pool = database().await;
    let channels = ["C0PLAIN", "C0CARD1", "C0CARD2"];
    let slack = Slack::start("cards_turn_deadline").await;
    seed_receivers_then_page(&pool, &slack, &channels[..1], &channels).await;
    reminder_due_for(&pool, &channels[..2]).await;

    std::fs::write(slack.dir.join("mode"), "hold 3\n").unwrap();
    let mark = journal(&slack.dir).len();
    let limits = struct_notify::Limits {
        per_send: Duration::from_secs(4),
        concurrency: 0,
    };
    let row = leased(&pool, "DISPATCH_REPEAT").await;
    let lease_until = Utc::now() + chrono::TimeDelta::seconds(11);
    let repeat = slack
        .limited(&pool, limits)
        .send(String::new(), row, lease_until)
        .await;
    let Ok(SendOutcome::Retry { error, .. }) = &repeat else {
        panic!("{repeat:?}");
    };
    assert!(
        error.as_deref().unwrap_or_default().contains("deferred"),
        "{repeat:?}"
    );
    let reached: std::collections::BTreeSet<String> = journal(&slack.dir)[mark..]
        .iter()
        .filter(|entry| entry["outcome"] == "held")
        .map(|entry| entry["body"]["channel"].to_string())
        .collect();
    assert_eq!(reached.len(), 1, "{reached:?}");
}

async fn checked_at(pool: &PgPool, value: f64) {
    unnamed(
        "UPDATE struct.monitor_firings SET evaluation_details = \
         evaluation_details || jsonb_build_object('facts', $1::jsonb) WHERE id = 'f_1'",
    )
    .bind(facts(value))
    .execute(pool)
    .await
    .unwrap();
}

fn assert_waits(outcome: &Result<SendOutcome, SendError>, at_most: f64, what: &str) {
    let Ok(SendOutcome::RetryAfter {
        error_kind,
        error,
        retry_after_seconds,
    }) = outcome
    else {
        panic!("{what}: {outcome:?}");
    };
    assert_eq!(error_kind, "retriable", "{what}");
    assert_eq!(
        error.as_deref(),
        Some(
            format!(
                "slack slack:{CHANNEL}: Slack asked this alert card to wait before its next call"
            )
            .as_str()
        ),
        "{what}"
    );
    assert!(
        *retry_after_seconds > at_most - 60.0 && *retry_after_seconds <= at_most,
        "{what}: {retry_after_seconds}"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs PostgreSQL: see the file's header"]
async fn a_refreshs_slack_rate_limit_holds_only_its_card_until_retry_after() {
    let mark = logs().lock().unwrap().len();
    let pool = database().await;
    let other = "C0OTHER";
    let slack = Slack::start("cards_retry_after").await;
    seed_receivers_then_page(&pool, &slack, &[], &[CHANNEL, other]).await;
    let ts = card(&details(&pool).await)["ts"]
        .as_str()
        .unwrap()
        .to_string();
    let sender = slack.sender(&pool, Duration::from_secs(10), None);

    unnamed(
        "UPDATE struct.monitor_firings SET evaluation_details = jsonb_set(evaluation_details, \
         '{slack_cards,C0ALERTS,retry_after_until}', '\"not a time\"') WHERE id = 'f_1'",
    )
    .execute(&pool)
    .await
    .unwrap();
    slack_receivers(&pool, &[CHANNEL]).await;
    checked_at(&pool, 6.1).await;
    slack.answer_next(&[json!({"status": 429, "retry_after": 90000})]);
    let before = slack.requests().len();
    let limited_at = Utc::now();
    let check = deliver(&pool, &sender, "DISPATCH_REPEAT").await;
    assert!(matches!(check, Ok(SendOutcome::Delivered)), "{check:?}");
    let tried = slack.requests()[before..].to_vec();
    assert_eq!(tried.len(), 1, "{tried:#?}");
    assert_eq!(tried[0].0, "chat.update", "{tried:#?}");
    let until: DateTime<Utc> = card(&details(&pool).await)["retry_after_until"]
        .as_str()
        .expect("the card's wait")
        .parse()
        .unwrap();
    assert!(
        until >= limited_at + chrono::TimeDelta::seconds(90_000)
            && until <= Utc::now() + chrono::TimeDelta::seconds(90_000),
        "{until}"
    );

    slack_receivers(&pool, &[CHANNEL, other]).await;
    checked_at(&pool, 6.4).await;
    let before = slack.requests().len();
    let check = deliver(&pool, &sender, "DISPATCH_REPEAT").await;
    assert!(matches!(check, Ok(SendOutcome::Delivered)), "{check:?}");
    let during = slack.requests()[before..].to_vec();
    assert_eq!(during.len(), 1, "{during:#?}");
    assert_eq!(during[0].1["channel"], other, "{during:#?}");

    sent(&pool, "firing", 30).await;
    let before = slack.requests().len();
    let reminder = deliver(&pool, &sender, "DISPATCH_REPEAT").await;
    assert_waits(&reminder, 90_000.0, "a reminder during the wait");
    assert_eq!(slack.requests().len(), before, "{:#?}", slack.requests());

    unnamed(
        "UPDATE struct.monitor_firings SET state = 'resolved', ended_at = now() WHERE id = 'f_1'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let before = slack.requests().len();
    let clear = deliver(&pool, &sender, "DISPATCH_RESOLVED").await;
    assert_waits(&clear, 90_000.0, "the all-clear during the wait");
    let closed = slack.requests()[before..].to_vec();
    assert_eq!(closed.len(), 1, "{closed:#?}");
    assert_eq!(closed[0].1["channel"], other, "{closed:#?}");

    let later = slack
        .sender(&pool, Duration::from_secs(10), None)
        .with_clock(Arc::new(|| Utc::now() + chrono::TimeDelta::seconds(90_001)));
    let before = slack.requests().len();
    let clear = deliver(&pool, &later, "DISPATCH_RESOLVED").await;
    assert!(matches!(clear, Ok(SendOutcome::Delivered)), "{clear:?}");
    let closed = slack.requests()[before..].to_vec();
    assert_eq!(closed.len(), 1, "{closed:#?}");
    assert_eq!(closed[0].0, "chat.update", "{closed:#?}");
    assert_eq!(closed[0].1["channel"], CHANNEL, "{closed:#?}");
    assert_eq!(closed[0].1["ts"], ts.as_str(), "{closed:#?}");

    let logged = logged_since(mark);
    for (operation, says) in [
        (
            "refresh",
            "Slack is rate limiting this app; retry after 90000s",
        ),
        (
            "refresh",
            "Slack asked this alert card to wait before its next call",
        ),
        (
            "send",
            "Slack asked this alert card to wait before its next call",
        ),
    ] {
        assert!(
            logged
                .lines()
                .any(|line| line.contains("alert not delivered")
                    && line.contains(&format!("receiver=slack:{CHANNEL}"))
                    && line.contains("reason=\"slack_ratelimited\"")
                    && line.contains(&format!("card=\"{operation}\""))
                    && line.contains(says)),
            "{operation}: {says}: {logged}"
        );
    }
}
