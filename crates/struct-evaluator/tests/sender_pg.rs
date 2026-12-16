//! The native sender on PostgreSQL, one leased row at a time, against a stand-in HTTPS webhook
//! receiver: an each-new-row batch closes once every receiver has it and stays open while one may
//! still take it; a reminder goes only to the receiver whose own interval has passed, is counted, and
//! isn't sent twice by its offer's retry, nor to a receiver that had it while another keeps failing;
//! a page queued anew reaches each receiver told before once more, keeping their ledger rows until
//! then; a reminder of a closed firing is dropped; an all-clear
//! reaches the receivers of a group deleted since the page; a Slack page posts with its
//! destination's bot token, and one channel named with two tokens is one receiver, whose all-clear
//! replies in the page's thread after a token is replaced and the groups renamed; and a ledger row
//! another transaction holds ends the attempt by its lease's end, unanswered.
//!
//! Ignored by default. It needs a PostgreSQL 16 whose role may create databases (directly, or through
//! PgBouncer in transaction mode); each test makes a database of its own:
//!
//! ```text
//! STRUCT_EVALUATOR_TEST_POSTGRES_URL=postgresql://user:password@127.0.0.1:5432/postgres \
//! cargo test -p struct-evaluator --test sender_pg -- --ignored
//! ```

#[allow(dead_code)]
#[path = "../examples/receiver.rs"]
mod receiver;

use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::Row;
use struct_evaluator::delivery::{webhook_key, NativeSender};
use struct_monitor_evaluator::delivery::{DeliverySender, SendError, SendOutcome};
use struct_monitor_evaluator::model::ClaimedDelivery;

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
    let name = format!("sender_pg_{}_{nanos}", std::process::id());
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

/// The bot token of the Slack destinations these tests store.
const DESTINATION_TOKEN: &str = "xoxb-destination-stand-in";
/// Another Slack app's bot token, for a second destination of the same channel.
const SECOND_TOKEN: &str = "xoxb-second-stand-in";
/// The token a destination is given in place of its own while a firing is open.
const ROTATED_TOKEN: &str = "xoxb-rotated-stand-in";
/// A token in `STRUCT_SLACK_BOT_TOKEN`, which no Slack destination holds and nothing reads.
const SETTING_TOKEN: &str = "xoxb-setting-stand-in";

/// The stand-in receiver's directory and port, and a sender trusting it, built as the evaluator
/// builds it. Its Slack is the stand-in's, and `STRUCT_SLACK_BOT_TOKEN` is set, as an installation
/// that followed earlier advice has it: no Slack post may use that token.
async fn sender(pool: &PgPool, name: &str) -> (std::path::PathBuf, u16, NativeSender) {
    let dir = std::env::temp_dir().join(format!(
        "{name}_{}_{}",
        std::process::id(),
        Utc::now().timestamp_micros()
    ));
    let (port, _server) = receiver::listen(0, dir.clone()).await.unwrap();
    let ca = dir.join("ca.pem").display().to_string();
    let settings = struct_evaluator::Settings::from_vars(|var| {
        Some(match var {
            "STRUCT_POSTGRES_URL" => "postgresql://unused@127.0.0.1/unused".into(),
            "STRUCT_WEBHOOK_CA_FILE" => ca.clone(),
            "STRUCT_WEBHOOK_ALLOWED_NETWORKS" => "127.0.0.0/8".into(),
            "STRUCT_SLACK_API_URL" => format!("https://127.0.0.1:{port}/slack/"),
            "STRUCT_SLACK_BOT_TOKEN" => SETTING_TOKEN.into(),
            _ => return None,
        })
    })
    .unwrap();
    let notifier = struct_evaluator::senders(&settings).unwrap();
    let sender = NativeSender::new(
        pool.clone(),
        &struct_store::Schema::new("struct").unwrap(),
        notifier,
        None,
    );
    (dir, port, sender)
}

/// A live notification group `id` named `name` with `destinations`, attached to monitor `m_1`
/// after the groups it has.
async fn group(pool: &PgPool, id: &str, name: &str, destinations: serde_json::Value) {
    unnamed("INSERT INTO struct.notification_groups (id, name, destinations) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(name)
        .bind(destinations)
        .execute(pool)
        .await
        .unwrap();
    unnamed(
        "UPDATE struct.monitors SET notification_group_ids = notification_group_ids || \
         jsonb_build_array($1::text) WHERE id = 'm_1'",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

/// Each Slack post the stand-in got: its channel, its answer, and whether it knew the post's token.
fn slack_posts(dir: &std::path::Path) -> Vec<(String, String, Option<bool>)> {
    let mut posts: Vec<(String, String, Option<bool>)> =
        std::fs::read_to_string(dir.join("requests.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|entry| entry["slack"] == true)
            .map(|entry| {
                (
                    entry["body"]["channel"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    entry["outcome"].as_str().unwrap_or_default().to_string(),
                    entry["token_known"].as_bool(),
                )
            })
            .collect();
    posts.sort();
    posts
}

/// Nothing written for firing `f_1` holds a bot token: the ledger's keys and the firing's details.
async fn no_token_stored(pool: &PgPool) {
    let written: Vec<String> = unnamed(
        "SELECT receiver_key FROM struct.monitor_notifications UNION ALL \
         SELECT evaluation_details::text FROM struct.monitor_firings",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|row| row.get(0))
    .collect();
    assert!(
        written.iter().all(|text| !text.contains("xoxb")),
        "{written:?}"
    );
}

fn hook(port: u16, path: &str) -> String {
    format!("https://127.0.0.1:{port}/{path}")
}

/// A monitor sending to `configs`, its firing `f_1` (with `details`, closed when `ended`).
async fn seed(pool: &PgPool, configs: serde_json::Value, details: serde_json::Value, ended: bool) {
    unnamed(
        "INSERT INTO struct.monitors (id, name, severity, source_type, source_config, \
         evaluation_window_seconds, cadence_seconds, threshold, next_eval_at, delivery_configs, \
         evaluation_revision, current_state) VALUES ('m_1', 'Checkout errors', 'critical', 'condition', \
         '{}', 60, 60, '{\"comparator\": \"gt\", \"value\": 10}', now() + interval '1 day', $1, \
         gen_random_uuid(), 'firing')",
    )
    .bind(configs)
    .execute(pool)
    .await
    .unwrap();
    unnamed(
        "INSERT INTO struct.monitor_firings (id, monitor_id, state, started_at, ended_at, query_value, \
         fingerprint, evaluation_details) VALUES ('f_1', 'm_1', $1, now() - interval '30 minutes', \
         CASE WHEN $2 THEN now() ELSE NULL END, 25, 'fp_1', $3)",
    )
    .bind(if ended { "resolved" } else { "firing" })
    .bind(ended)
    .bind(details)
    .execute(pool)
    .await
    .unwrap();
}

/// The ledger row `key` of firing `f_1`, sent `minutes_ago`.
async fn sent(pool: &PgPool, key: &str, minutes_ago: i32) {
    unnamed(
        "INSERT INTO struct.monitor_notifications (id, monitor_id, firing_id, fingerprint, receiver_type, \
         receiver_key, sent_at, created_at, updated_at) VALUES (gen_random_uuid()::text, 'm_1', 'f_1', 'fp_1', \
         'webhook', $1, now() - make_interval(mins => $2), now() - make_interval(mins => $2), \
         now() - make_interval(mins => $2))",
    )
    .bind(key)
    .bind(minutes_ago)
    .execute(pool)
    .await
    .unwrap();
}

/// Queue and lease a row of `action` for firing `f_1`, created at `created`, its lease `seconds` long.
async fn leased(
    pool: &PgPool,
    action: &str,
    created: DateTime<Utc>,
    seconds: i64,
) -> ClaimedDelivery {
    let token = uuid::Uuid::new_v4();
    let id = uuid::Uuid::new_v4().to_string();
    let lease_until = Utc::now() + chrono::TimeDelta::seconds(seconds);
    unnamed(
        "INSERT INTO struct.monitor_delivery (id, monitor_id, firing_id, action, status, attempts, \
         next_attempt_at, lease_owner, lease_token, lease_until, created_at, updated_at) \
         VALUES ($1, 'm_1', 'f_1', $2, 'pending', 1, now(), 'test', $3, $4, $5, now())",
    )
    .bind(&id)
    .bind(action)
    .bind(token)
    .bind(lease_until)
    .bind(created)
    .execute(pool)
    .await
    .unwrap();
    ClaimedDelivery {
        id,
        monitor_id: "m_1".into(),
        firing_id: "f_1".into(),
        action: action.into(),
        attempts: 1,
        lease_token: token,
        lease_until,
        created_at: created,
        uncertain: false,
    }
}

/// The same row leased anew, for `seconds`: the next attempt of its offer.
async fn relet(pool: &PgPool, row: ClaimedDelivery, seconds: i64) -> ClaimedDelivery {
    let token = uuid::Uuid::new_v4();
    let lease_until = Utc::now() + chrono::TimeDelta::seconds(seconds);
    unnamed("UPDATE struct.monitor_delivery SET lease_token = $1, lease_until = $2 WHERE id = $3")
        .bind(token)
        .bind(lease_until)
        .bind(&row.id)
        .execute(pool)
        .await
        .unwrap();
    ClaimedDelivery {
        lease_token: token,
        lease_until,
        attempts: row.attempts + 1,
        ..row
    }
}

/// What the stand-in receiver was sent: each request's path and answer, sorted (sends to several
/// receivers go out at once), every request kept.
fn received(dir: &std::path::Path) -> Vec<(String, String)> {
    let mut requests: Vec<(String, String)> = std::fs::read_to_string(dir.join("requests.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .map(|entry| {
            let request = entry["request"].as_str().unwrap_or_default().to_string();
            let path = request.split(' ').nth(1).unwrap_or_default().to_string();
            (
                path,
                entry["outcome"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect();
    requests.sort();
    requests
}

/// Firing `f_1`'s ledger: each key with when it was last sent.
async fn ledger(pool: &PgPool) -> std::collections::BTreeMap<String, DateTime<Utc>> {
    unnamed(
        "SELECT receiver_key, sent_at FROM struct.monitor_notifications WHERE firing_id = 'f_1'",
    )
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|row| (row.get("receiver_key"), row.get("sent_at")))
    .collect()
}

async fn firing(pool: &PgPool) -> (String, Option<DateTime<Utc>>, serde_json::Value) {
    let row = unnamed(
        "SELECT state, ended_at, evaluation_details FROM struct.monitor_firings WHERE id = 'f_1'",
    )
    .fetch_one(pool)
    .await
    .unwrap();
    (
        row.get("state"),
        row.get("ended_at"),
        row.get("evaluation_details"),
    )
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn an_each_new_row_batch_closes_once_every_receiver_has_it() {
    let pool = database().await;
    let (dir, port, sender) = sender(&pool, "batch").await;
    let configs = serde_json::json!([
        {"type": "webhook", "config": {"url": hook(port, "a")}},
        {"type": "webhook", "config": {"url": hook(port, "b")}},
    ]);
    seed(
        &pool,
        configs,
        serde_json::json!({"each_new_row": {"row_count": 1, "rows": []}}),
        false,
    )
    .await;
    // The receiver fails: the batch stays open for the next attempt.
    std::fs::write(dir.join("mode"), "fail").unwrap();
    let row = leased(&pool, "DISPATCH_FIRING", Utc::now(), 60).await;
    let answer = sender
        .send(String::new(), row.clone(), row.lease_until)
        .await;
    assert!(
        matches!(answer, Ok(SendOutcome::Retry { .. })),
        "{answer:?}"
    );
    let (state, ended, _) = firing(&pool).await;
    assert_eq!((state.as_str(), ended), ("firing", None));
    // It answers: both receivers get the batch, and it closes with no all-clear.
    std::fs::write(dir.join("mode"), "ok").unwrap();
    let row = relet(&pool, row, 60).await;
    let answer = sender
        .send(String::new(), row.clone(), row.lease_until)
        .await;
    assert!(matches!(answer, Ok(SendOutcome::Delivered)), "{answer:?}");
    let (state, ended, details) = firing(&pool).await;
    assert_eq!(state, "resolved");
    assert!(ended.is_some());
    assert_eq!(details["resolved_reason"], "each_new_row_delivered");
    let ok: Vec<String> = received(&dir)
        .into_iter()
        .filter(|(_, outcome)| outcome == "200")
        .map(|(path, _)| path)
        .collect();
    assert_eq!(ok, vec!["/a".to_string(), "/b".to_string()]);
    let ledger: i64 = unnamed("SELECT count(*) FROM struct.monitor_notifications")
        .fetch_one(&pool)
        .await
        .unwrap()
        .get(0);
    assert_eq!(ledger, 2);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn a_reminder_reaches_only_the_receiver_whose_interval_passed_once_per_offer() {
    let pool = database().await;
    let (dir, port, sender) = sender(&pool, "reminder").await;
    let (fast, slow) = (hook(port, "fast"), hook(port, "slow"));
    let configs = serde_json::json!([
        {"type": "webhook", "repeat_interval_seconds": 60, "config": {"url": fast}},
        {"type": "webhook", "repeat_interval_seconds": 3600, "config": {"url": slow}},
    ]);
    seed(&pool, configs, serde_json::json!({}), false).await;
    sent(&pool, &format!("{}:firing", webhook_key(&fast)), 10).await;
    sent(&pool, &format!("{}:firing", webhook_key(&slow)), 10).await;
    let offer = Utc::now();
    let row = leased(&pool, "DISPATCH_REPEAT", offer, 60).await;
    let answer = sender
        .send(String::new(), row.clone(), row.lease_until)
        .await;
    assert!(matches!(answer, Ok(SendOutcome::Delivered)), "{answer:?}");
    assert_eq!(
        received(&dir),
        vec![("/fast".to_string(), "200".to_string())]
    );
    let (_, _, details) = firing(&pool).await;
    assert_eq!(details["reminders_sent"][webhook_key(&fast)], 1);
    // The same offer tried again (its lease taken anew): what it reached stays reached.
    let retry = relet(&pool, row, 60).await;
    let answer = sender
        .send(String::new(), retry.clone(), retry.lease_until)
        .await;
    assert!(matches!(answer, Ok(SendOutcome::Delivered)), "{answer:?}");
    assert_eq!(received(&dir).len(), 1);
    let (_, _, details) = firing(&pool).await;
    assert_eq!(details["reminders_sent"][webhook_key(&fast)], 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn a_reminder_one_receiver_keeps_failing_reaches_the_other_once() {
    let pool = database().await;
    let (dir, port, sender) = sender(&pool, "failing").await;
    let (a, b) = (hook(port, "a"), hook(port, "b"));
    let configs = serde_json::json!([
        {"type": "webhook", "repeat_interval_seconds": 60, "config": {"url": a}},
        {"type": "webhook", "repeat_interval_seconds": 60, "config": {"url": b}},
    ]);
    seed(&pool, configs, serde_json::json!({}), false).await;
    sent(&pool, &format!("{}:firing", webhook_key(&a)), 10).await;
    sent(&pool, &format!("{}:firing", webhook_key(&b)), 10).await;
    // a fails the reminder on two attempts of the offer; b answers the first.
    std::fs::write(dir.join("mode"), "fail /a").unwrap();
    let mut row = leased(&pool, "DISPATCH_REPEAT", Utc::now(), 60).await;
    for _ in 0..2 {
        let answer = sender
            .send(String::new(), row.clone(), row.lease_until)
            .await;
        assert!(
            matches!(answer, Ok(SendOutcome::Retry { .. })),
            "{answer:?}"
        );
        row = relet(&pool, row, 60).await;
    }
    // a answers the third: the offer is done, and b had it once.
    std::fs::write(dir.join("mode"), "ok").unwrap();
    let answer = sender
        .send(String::new(), row.clone(), row.lease_until)
        .await;
    assert!(matches!(answer, Ok(SendOutcome::Delivered)), "{answer:?}");
    assert_eq!(
        received(&dir),
        vec![
            ("/a".to_string(), "200".to_string()),
            ("/a".to_string(), "503".to_string()),
            ("/a".to_string(), "503".to_string()),
            ("/b".to_string(), "200".to_string()),
        ]
    );
    let (_, _, details) = firing(&pool).await;
    assert_eq!(details["reminders_sent"][webhook_key(&a)], 1);
    assert_eq!(details["reminders_sent"][webhook_key(&b)], 1);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn a_page_queued_anew_reaches_each_receiver_told_before_once_and_keeps_their_record() {
    let pool = database().await;
    let (dir, port, sender) = sender(&pool, "anew").await;
    let (a, b) = (hook(port, "a"), hook(port, "b"));
    let configs = serde_json::json!([
        {"type": "webhook", "config": {"url": a}},
        {"type": "webhook", "config": {"url": b}},
    ]);
    seed(&pool, configs, serde_json::json!({}), false).await;
    let (key_a, key_b) = (
        format!("{}:firing", webhook_key(&a)),
        format!("{}:firing", webhook_key(&b)),
    );
    // Both were paged ten minutes ago; the page is queued anew now (a re-dispatch), and b fails its
    // first attempt.
    sent(&pool, &key_a, 10).await;
    sent(&pool, &key_b, 10).await;
    std::fs::write(dir.join("mode"), "fail /b").unwrap();
    let row = leased(&pool, "DISPATCH_FIRING", Utc::now(), 60).await;
    let answer = sender
        .send(String::new(), row.clone(), row.lease_until)
        .await;
    assert!(
        matches!(answer, Ok(SendOutcome::Retry { .. })),
        "{answer:?}"
    );
    // b keeps its record of the first page while it fails, so its all-clear stays owed.
    let written = ledger(&pool).await;
    assert!(written[&key_a] >= row.created_at, "{written:?}");
    assert!(written[&key_b] < row.created_at, "{written:?}");
    // The next attempt reaches b alone.
    std::fs::write(dir.join("mode"), "ok").unwrap();
    let row = relet(&pool, row, 60).await;
    let answer = sender
        .send(String::new(), row.clone(), row.lease_until)
        .await;
    assert!(matches!(answer, Ok(SendOutcome::Delivered)), "{answer:?}");
    assert_eq!(
        received(&dir),
        vec![
            ("/a".to_string(), "200".to_string()),
            ("/b".to_string(), "200".to_string()),
            ("/b".to_string(), "503".to_string()),
        ]
    );
    let written = ledger(&pool).await;
    assert_eq!(written.len(), 2, "{written:?}");
    assert!(written[&key_b] >= row.created_at, "{written:?}");
    let (_, _, details) = firing(&pool).await;
    assert!(details.get("reminders_sent").is_none(), "{details}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn a_reminder_of_a_closed_firing_is_dropped() {
    let pool = database().await;
    let (dir, port, sender) = sender(&pool, "closed").await;
    let url = hook(port, "a");
    seed(
        &pool,
        serde_json::json!([{"type": "webhook", "repeat_interval_seconds": 60, "config": {"url": url}}]),
        serde_json::json!({}),
        true,
    )
    .await;
    sent(&pool, &format!("{}:firing", webhook_key(&url)), 10).await;
    let row = leased(&pool, "DISPATCH_REPEAT", Utc::now(), 60).await;
    let answer = sender
        .send(String::new(), row.clone(), row.lease_until)
        .await;
    assert_eq!(
        answer.unwrap(),
        SendOutcome::Dropped {
            reason: "firing_closed".into()
        }
    );
    assert!(received(&dir).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn an_all_clear_reaches_a_deleted_groups_receivers_it_paged() {
    let pool = database().await;
    let (dir, port, sender) = sender(&pool, "group").await;
    let url = hook(port, "group");
    seed(&pool, serde_json::json!([]), serde_json::json!({}), true).await;
    unnamed(
        "INSERT INTO struct.notification_groups (id, name, destinations, deleted_at) \
         VALUES ('g_1', 'payments', $1, now())",
    )
    .bind(serde_json::json!([{"type": "webhook", "config": {"url": url}}]))
    .execute(&pool)
    .await
    .unwrap();
    unnamed("UPDATE struct.monitors SET notification_group_ids = '[\"g_1\"]'")
        .execute(&pool)
        .await
        .unwrap();
    sent(&pool, &format!("{}:firing", webhook_key(&url)), 10).await;
    let row = leased(&pool, "DISPATCH_RESOLVED", Utc::now(), 60).await;
    let answer = sender
        .send(String::new(), row.clone(), row.lease_until)
        .await;
    assert!(matches!(answer, Ok(SendOutcome::Delivered)), "{answer:?}");
    assert_eq!(
        received(&dir),
        vec![("/group".to_string(), "200".to_string())]
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn a_slack_page_posts_with_its_destinations_bot_token() {
    let pool = database().await;
    let (dir, _port, sender) = sender(&pool, "slack").await;
    // The stand-in Slack knows the destination's token only.
    std::fs::write(dir.join("slack-tokens"), format!("{DESTINATION_TOKEN}\n")).unwrap();
    seed(&pool, serde_json::json!([]), serde_json::json!({}), false).await;
    group(
        &pool,
        "g_1",
        "on call",
        serde_json::json!([{"type": "slack", "config": {"channel": "C0DEST0001", "bot_token": DESTINATION_TOKEN}}]),
    )
    .await;
    let row = leased(&pool, "DISPATCH_FIRING", Utc::now(), 60).await;
    let answer = sender
        .send(String::new(), row.clone(), row.lease_until)
        .await;
    assert!(matches!(answer, Ok(SendOutcome::Delivered)), "{answer:?}");
    assert_eq!(
        slack_posts(&dir),
        vec![("C0DEST0001".to_string(), "200".to_string(), Some(true))]
    );
    let written: Vec<String> = ledger(&pool).await.into_keys().collect();
    assert_eq!(written, vec!["slack:C0DEST0001:firing".to_string()]);
    // The page began a thread, kept on the firing by receiver.
    let (_, _, details) = firing(&pool).await;
    assert!(
        details["slack_threads"]["slack:C0DEST0001"]["ts"].is_string(),
        "{details}"
    );
    no_token_stored(&pool).await;
}

/// Each Slack post the stand-in got, in the order it got them: its thread (`thread_ts`), its
/// answer, and whether it knew the post's token.
fn slack_replies(dir: &std::path::Path) -> Vec<(Option<String>, String, Option<bool>)> {
    std::fs::read_to_string(dir.join("requests.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|entry| entry["slack"] == true)
        .map(|entry| {
            (
                entry["body"]["thread_ts"].as_str().map(str::to_string),
                entry["outcome"].as_str().unwrap_or_default().to_string(),
                entry["token_known"].as_bool(),
            )
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn one_channel_is_one_receiver_whose_all_clear_keeps_the_pages_thread() {
    let pool = database().await;
    let (dir, _port, sender) = sender(&pool, "slack_one").await;
    let knows =
        |token: &str| std::fs::write(dir.join("slack-tokens"), format!("{token}\n")).unwrap();
    seed(&pool, serde_json::json!([]), serde_json::json!({}), false).await;
    group(
        &pool,
        "g_1",
        "a first",
        serde_json::json!([{"type": "slack", "config": {"channel": "C0DEST0001", "bot_token": DESTINATION_TOKEN}}]),
    )
    .await;
    group(
        &pool,
        "g_2",
        "b second",
        serde_json::json!([
            {"type": "slack", "config": {"channel": "C0DEST0001", "bot_token": SECOND_TOKEN}},
            {"type": "slack", "config": {"channel": " C0DEST0001 ", "bot_token": DESTINATION_TOKEN}},
        ]),
    )
    .await;
    // The page: the stand-in Slack knows the first group's token only, so a post with another
    // would be refused; one post is made, with the first group's token.
    knows(DESTINATION_TOKEN);
    let row = leased(&pool, "DISPATCH_FIRING", Utc::now(), 60).await;
    let answer = sender
        .send(String::new(), row.clone(), row.lease_until)
        .await;
    assert!(matches!(answer, Ok(SendOutcome::Delivered)), "{answer:?}");
    assert_eq!(
        slack_replies(&dir),
        vec![(None, "200".to_string(), Some(true))]
    );
    let (_, _, details) = firing(&pool).await;
    let thread = details["slack_threads"]["slack:C0DEST0001"]["ts"]
        .as_str()
        .unwrap_or_else(|| panic!("{details}"))
        .to_string();
    // While the firing is open, the second group is renamed so it is read first, and its
    // destination's token replaced: the channel's first token is now that one.
    unnamed(
        "UPDATE struct.notification_groups SET name = '0 before', destinations = $1 WHERE id = 'g_2'",
    )
    .bind(serde_json::json!([
        {"type": "slack", "config": {"channel": "C0DEST0001", "bot_token": ROTATED_TOKEN}},
    ]))
    .execute(&pool)
    .await
    .unwrap();
    unnamed(
        "UPDATE struct.monitor_firings SET state = 'resolved', ended_at = now() WHERE id = 'f_1'",
    )
    .execute(&pool)
    .await
    .unwrap();
    // The all-clear: one post, with the token the channel has now, in the thread the page began.
    knows(ROTATED_TOKEN);
    let row = leased(&pool, "DISPATCH_RESOLVED", Utc::now(), 60).await;
    let answer = sender
        .send(String::new(), row.clone(), row.lease_until)
        .await;
    assert!(matches!(answer, Ok(SendOutcome::Delivered)), "{answer:?}");
    assert_eq!(
        slack_replies(&dir),
        vec![
            (None, "200".to_string(), Some(true)),
            (Some(thread), "200".to_string(), Some(true)),
        ]
    );
    let written: Vec<String> = ledger(&pool).await.into_keys().collect();
    assert_eq!(
        written,
        vec![
            "slack:C0DEST0001:firing".to_string(),
            "slack:C0DEST0001:resolved".to_string()
        ]
    );
    no_token_stored(&pool).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn a_held_ledger_row_ends_the_attempt_by_its_lease_unanswered() {
    let pool = database().await;
    let (dir, port, sender) = sender(&pool, "locked").await;
    let url = hook(port, "a");
    seed(
        &pool,
        serde_json::json!([{"type": "webhook", "repeat_interval_seconds": 60, "config": {"url": url}}]),
        serde_json::json!({}),
        false,
    )
    .await;
    let key = format!("{}:firing", webhook_key(&url));
    sent(&pool, &key, 10).await;
    // Another transaction holds the receiver's ledger row until the attempt is over.
    let mut holder = pool.begin().await.unwrap();
    unnamed("SELECT 1 FROM struct.monitor_notifications WHERE receiver_key = $1 FOR UPDATE")
        .bind(&key)
        .fetch_one(&mut *holder)
        .await
        .unwrap();
    // A lease long enough for the notifier to start a send (it wants its 15 s per send before the
    // send deadline, the lease less 5 s), short enough to wait out.
    let row = leased(&pool, "DISPATCH_REPEAT", Utc::now(), 25).await;
    let began = Instant::now();
    let answer = sender
        .send(String::new(), row.clone(), row.lease_until)
        .await;
    let took = began.elapsed();
    assert!(matches!(answer, Err(SendError::Unknown(_))), "{answer:?}");
    assert!(took < Duration::from_secs(27), "{took:?}");
    // The send went out; its ledger row couldn't be written, so the next claim sends it again.
    assert_eq!(received(&dir), vec![("/a".to_string(), "200".to_string())]);
    holder.rollback().await.unwrap();
    // The pool's connections are free again: a statement runs at once.
    let free =
        tokio::time::timeout(Duration::from_secs(2), unnamed("SELECT 1").fetch_one(&pool)).await;
    assert!(matches!(free, Ok(Ok(_))), "{free:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn a_pagerduty_delivery_triggers_resolves_and_recovers_with_ledger() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use struct_evaluator::delivery::pagerduty_key;
    use struct_notify::pagerduty::{PagerDutySender, PagerDutySettings};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const PD_KEY: &str = "0123456789abcdef0123456789abcdef";

    // Stateful loopback HTTP Events API v2 stand-in tracking path, JSON body, and controllable delay.
    let events: Arc<Mutex<Vec<(String, serde_json::Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let slow_resolves = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let pd_port = listener.local_addr().unwrap().port();
    let events_srv = Arc::clone(&events);
    let slow_srv = Arc::clone(&slow_resolves);
    let _pd_task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let events_req = Arc::clone(&events_srv);
            let slow_req = Arc::clone(&slow_srv);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end = loop {
                    let n = stream.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let path = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();
                let content_len: usize = head
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                while buf.len() < header_end + content_len {
                    let n = stream.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
                let body: serde_json::Value =
                    serde_json::from_slice(&buf[header_end..header_end + content_len])
                        .unwrap_or_default();
                let is_resolve = body["event_action"] == "resolve";
                events_req.lock().unwrap().push((path, body));
                if is_resolve && slow_req.swap(0, Ordering::SeqCst) > 0 {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                let resp = b"HTTP/1.1 202 Accepted\r\nContent-Type: application/json\r\nContent-Length: 20\r\nConnection: close\r\n\r\n{\"status\":\"success\"}";
                let _ = stream.write_all(resp).await;
            });
        }
    });

    let pool = database().await;
    let (dir, port, _) = sender(&pool, "pd_pg").await;
    let ca = dir.join("ca.pem").display().to_string();
    let settings = struct_evaluator::Settings::from_vars(|var| {
        Some(match var {
            "STRUCT_POSTGRES_URL" => "postgresql://unused@127.0.0.1/unused".into(),
            "STRUCT_WEBHOOK_CA_FILE" => ca.clone(),
            "STRUCT_WEBHOOK_ALLOWED_NETWORKS" => "127.0.0.0/8".into(),
            "STRUCT_SLACK_API_URL" => format!("https://127.0.0.1:{port}/slack/"),
            _ => return None,
        })
    })
    .unwrap();
    let pd_sender = PagerDutySender::new(PagerDutySettings {
        us_url: format!("http://127.0.0.1:{pd_port}/us/v2/enqueue"),
        eu_url: format!("http://127.0.0.1:{pd_port}/eu/v2/enqueue"),
        extra_roots_pem: Vec::new(),
        request_timeout: Duration::from_millis(700),
    })
    .unwrap();
    let notifier = struct_evaluator::senders(&settings)
        .unwrap()
        .with_pagerduty(pd_sender);
    let native = NativeSender::new(
        pool.clone(),
        &struct_store::Schema::new("struct").unwrap(),
        notifier,
        None,
    );

    // Seed monitor + two groups sharing one EU PagerDuty key + one webhook.
    let wh_url = hook(port, "pd-sibling");
    seed(&pool, serde_json::json!([]), serde_json::json!({}), false).await;
    group(
        &pool,
        "g_pd_1",
        "pd first",
        serde_json::json!([
            {"type": "pagerduty", "repeat_interval_seconds": 60, "config": {"routing_key": PD_KEY, "region": "eu"}},
            {"type": "webhook", "config": {"url": wh_url}},
        ]),
    )
    .await;
    group(
        &pool,
        "g_pd_2",
        "pd second",
        serde_json::json!([
            {"type": "pagerduty", "repeat_interval_seconds": 300, "config": {"routing_key": PD_KEY, "region": "eu"}},
        ]),
    )
    .await;

    // 1. Page: cross-group dedup -> exactly 1 EU trigger + 1 webhook.
    let row = leased(&pool, "DISPATCH_FIRING", Utc::now(), 60).await;
    let answer = native
        .send(String::new(), row.clone(), row.lease_until)
        .await;
    assert!(matches!(answer, Ok(SendOutcome::Delivered)), "{answer:?}");
    assert_eq!(received(&dir).len(), 1);

    // 2. All-clear: 1 EU resolve with identical dedup_key.
    unnamed(
        "UPDATE struct.monitor_firings SET state = 'resolved', ended_at = now() WHERE id = 'f_1'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let row_clear = leased(&pool, "DISPATCH_RESOLVED", Utc::now(), 60).await;
    let answer = native
        .send(String::new(), row_clear.clone(), row_clear.lease_until)
        .await;
    assert!(matches!(answer, Ok(SendOutcome::Delivered)), "{answer:?}");

    {
        let seen = events.lock().unwrap();
        assert_eq!(seen.len(), 2, "expected 1 trigger + 1 resolve: {seen:?}");
        assert_eq!(seen[0].0, "/eu/v2/enqueue");
        assert_eq!(seen[0].1["event_action"], "trigger");
        assert_eq!(seen[0].1["dedup_key"], "struct:firing:f_1");
        assert_eq!(seen[1].0, "/eu/v2/enqueue");
        assert_eq!(seen[1].1["event_action"], "resolve");
        assert_eq!(seen[1].1["dedup_key"], "struct:firing:f_1");
    }

    let pd_rk = pagerduty_key(PD_KEY);
    let written = ledger(&pool).await;
    assert!(written.contains_key(&format!("{pd_rk}:firing")));
    assert!(written.contains_key(&format!("{pd_rk}:resolved")));

    // 3. Recovered firing closed before page landed, with resolve timeout on first attempt ->
    //    retries and succeeds on second attempt with stable dedup_key and clean ledger.
    events.lock().unwrap().clear();
    slow_resolves.store(1, Ordering::SeqCst);
    unnamed(
        "INSERT INTO struct.monitor_firings (id, monitor_id, state, started_at, ended_at, fingerprint, evaluation_details, group_dimensions) \
         VALUES ('f_rec', 'm_1', 'resolved', now() - interval '3 minutes', now() - interval '1 minute', 'fp_rec', '{}'::jsonb, '{}'::jsonb)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let rec_token = uuid::Uuid::new_v4();
    let rec_lease = Utc::now() + chrono::Duration::seconds(60);
    let rec_created = Utc::now();
    unnamed(
        "INSERT INTO struct.monitor_delivery (id, monitor_id, firing_id, action, status, attempts, \
         next_attempt_at, lease_owner, lease_token, lease_until, created_at, updated_at) \
         VALUES ('del_rec', 'm_1', 'f_rec', 'DISPATCH_FIRING', 'pending', 1, now(), 'test', $1, $2, $3, now())",
    )
    .bind(rec_token)
    .bind(rec_lease)
    .bind(rec_created)
    .execute(&pool)
    .await
    .unwrap();
    let rec_row = ClaimedDelivery {
        id: "del_rec".to_string(),
        monitor_id: "m_1".to_string(),
        firing_id: "f_rec".to_string(),
        action: "DISPATCH_FIRING".to_string(),
        created_at: rec_created,
        attempts: 1,
        lease_token: rec_token,
        lease_until: rec_lease,
        uncertain: false,
    };
    let first_attempt = native
        .send(String::new(), rec_row.clone(), rec_row.lease_until)
        .await;
    assert!(
        matches!(first_attempt, Ok(SendOutcome::Retry { .. })),
        "resolve timeout should schedule retry: {first_attempt:?}"
    );
    let second_attempt = native
        .send(String::new(), rec_row.clone(), rec_row.lease_until)
        .await;
    assert!(
        matches!(second_attempt, Ok(SendOutcome::Delivered)),
        "second attempt should deliver trigger+resolve cleanly: {second_attempt:?}"
    );
    let rec_seen = events.lock().unwrap();
    assert_eq!(
        rec_seen.len(),
        4,
        "attempt 1 trigger+timed-out resolve, attempt 2 trigger+resolve: {rec_seen:?}"
    );
    assert_eq!(rec_seen[2].1["event_action"], "trigger");
    assert_eq!(rec_seen[2].1["payload"]["severity"], "info");
    assert_eq!(rec_seen[3].1["event_action"], "resolve");
    assert!(rec_seen
        .iter()
        .all(|(_, b)| b["dedup_key"] == "struct:firing:f_rec"));
}
