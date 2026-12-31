use super::*;
use serde_json::json;
use struct_alerts::cards::{CardEvent, ChartImage, EvidenceRead};
use struct_ql::json::Json;

#[test]
fn receivers_are_read_from_the_monitors_entries_each_once() {
    let entries = vec![
        json!({"type": "webhook", "config": {"url": "https://a.example.com/hook", "hmac_secret": "s", "headers": {"X-Team": "ops"}}}),
        json!({"type": "webhook", "config": {"url": " https://a.example.com/hook "}}),
        json!({"type": "slack", "config": {"channel": "C0123", "bot_token": "example-not-a-real-token"}}),
        json!({"type": "email", "config": {"to": ["a@example.com"]}}),
        json!({"type": "webhook", "config": {}}),
    ];
    let found = receivers(&entries);
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(found[0].id, webhook_key("https://a.example.com/hook"));
    assert_eq!(
        found[0].destination,
        Destination::Webhook(Webhook {
            url: "https://a.example.com/hook".into(),
            secret: Some(Secret::new("s")),
            headers: BTreeMap::from([("X-Team".to_string(), "ops".to_string())]),
        })
    );
    assert_eq!(found[1].id, "slack:C0123");
    // A Slack receiver posts with the token its destination holds.
    assert_eq!(
        found[1].destination,
        Destination::Slack(Slack {
            channel: "C0123".into(),
            token: Secret::new("example-not-a-real-token"),
            signing_secret: None,
        })
    );
    // A destination without a token is still a receiver: its sender refuses it, so the alert says
    // it failed rather than nothing.
    let found = receivers(&[json!({"type": "slack", "config": {"channel": "C0123"}})]);
    assert!(matches!(&found[0].destination, Destination::Slack(slack) if slack.token.is_empty()));
}

#[test]
fn one_slack_channel_is_one_receiver_posting_with_its_first_token() {
    let slack = |channel: &str, token: &str| json!({"type": "slack", "config": {"channel": channel, "bot_token": token}});
    let posted = |entries: &[serde_json::Value]| -> Vec<(String, String, String)> {
        receivers(entries)
            .iter()
            .map(|receiver| match &receiver.destination {
                Destination::Slack(slack) => (
                    receiver.id.clone(),
                    slack.channel.clone(),
                    slack.token.expose().to_string(),
                ),
                other => panic!("{other:?}"),
            })
            .collect()
    };
    let owned = |found: &[(&str, &str, &str)]| -> Vec<(String, String, String)> {
        found
            .iter()
            .map(|(id, channel, token)| (id.to_string(), channel.to_string(), token.to_string()))
            .collect()
    };
    // A channel named with two tokens gets one post, with the first entry's token.
    assert_eq!(
        posted(&[
            slack("C0123", "example-first"),
            slack(" C0123 ", "example-second"),
            slack("C0456", "example-second"),
            slack("C0123", "example-second"),
        ]),
        owned(&[
            ("slack:C0123", "C0123", "example-first"),
            ("slack:C0456", "C0456", "example-second"),
        ])
    );
    // The key holds the channel only: a replaced token, or groups read in another order, keep it,
    // so the firing's reminders and all-clear find the thread its page began.
    assert_eq!(
        posted(&[slack("C0123", "example-replaced")]),
        owned(&[("slack:C0123", "C0123", "example-replaced")])
    );
    assert_eq!(
        posted(&[
            slack("C0123", "example-second"),
            slack("C0123", "example-first")
        ]),
        owned(&[("slack:C0123", "C0123", "example-second")])
    );
}

#[test]
fn a_webhooks_key_is_16_hex_digits_of_its_urls_sha256() {
    // SHA-256 of "https://hooks.example.com/x".
    let digest = ring::digest::digest(&ring::digest::SHA256, b"https://hooks.example.com/x");
    let hex: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        webhook_key("https://hooks.example.com/x"),
        format!("webhook:{}", &hex[..16])
    );
    assert_ne!(
        webhook_key("https://hooks.example.com/x"),
        webhook_key("https://hooks.example.com/y")
    );
}

#[test]
fn the_queues_answer_follows_the_deliverys_outcome() {
    assert_eq!(
        answer(Outcome::Delivered { thread: None }, 0),
        SendOutcome::Delivered
    );
    let permanent = || Outcome::Permanent {
        kind: "http_404".into(),
        error: "the receiver answered 404".into(),
    };
    assert_eq!(answer(permanent(), 0), SendOutcome::Permanent);
    // A receiver reached before: the alert reached someone.
    assert_eq!(answer(permanent(), 1), SendOutcome::Delivered);
    assert_eq!(
        answer(
            Outcome::Dropped {
                reason: "closed_manually".into()
            },
            0
        ),
        SendOutcome::Dropped {
            reason: "closed_manually".into()
        }
    );
    assert_eq!(
        answer(
            Outcome::Retriable {
                kind: "network".into(),
                error: "refused".into(),
                retry_after: None,
            },
            0
        ),
        SendOutcome::Retry {
            error_kind: "network".into(),
            error: Some("refused".into()),
            flagged_delayed: false,
        }
    );
    // Slack's Retry-After: the queue waits at least that long.
    assert_eq!(
        answer(
            Outcome::Retriable {
                kind: "rate_limited".into(),
                error: "x".repeat(600),
                retry_after: Some(Duration::from_secs(30)),
            },
            0
        ),
        SendOutcome::RetryAfter {
            error_kind: "rate_limited".into(),
            error: Some("x".repeat(500)),
            retry_after_seconds: 30.0,
        }
    );
}

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .unwrap()
        .with_timezone(&Utc)
}

#[test]
fn a_firing_is_described_from_its_row_and_details() {
    let (firing, threads) = super::firing(
        "f1".into(),
        "resolved",
        "fp".into(),
        at("2026-12-01T10:00:00Z"),
        Some(at("2026-12-01T10:05:00Z")),
        Some(20.0),
        &json!({"service.name": "checkout", "http.status": 500}),
        &json!({
            "resolved_reason": "manual",
            "resolved_by_name": "Ada",
            "no_data_alert": true,
            "no_data_range_started_at": "2026-12-01T09:50:00+00:00",
            "slack_threads": {"slack:C0123": {"channel": "C0123", "channel_id": "C0123", "ts": "1.2"}}
        }),
    );
    assert_eq!(firing.resolved_reason.as_deref(), Some("manual"));
    assert_eq!(firing.resolved_by.as_deref(), Some("Ada"));
    assert!(firing.no_data && !firing.expired);
    assert_eq!(firing.no_data_since, Some(at("2026-12-01T09:50:00Z")));
    assert_eq!(
        firing.group,
        BTreeMap::from([
            ("http.status".to_string(), "500".to_string()),
            ("service.name".to_string(), "checkout".to_string()),
        ])
    );
    assert_eq!(threads["slack:C0123"].ts, "1.2");
    // An expired group, a monitor that can't run, an each-new-row batch.
    let (firing, _) = super::firing(
        "f2".into(),
        "expired",
        "fp".into(),
        at("2026-12-01T10:00:00Z"),
        None,
        None,
        &json!({}),
        &json!({
            "missing_since": "2026-12-01T09:00:00Z",
            "unhealthy": {"error": "the query timed out"},
            "each_new_row": {"row_count": 7, "rows": [{"timestamp": "2026-12-01 10:00:01", "service.name": "api", "severity_text": "ERROR", "body": "boom"}]}
        }),
    );
    assert!(firing.expired);
    assert_eq!(firing.missing_since, Some(at("2026-12-01T09:00:00Z")));
    assert_eq!(firing.cannot_run.as_deref(), Some("the query timed out"));
    let rows = firing.new_rows.unwrap();
    assert_eq!((rows.count, rows.rows.len()), (7, 1));
    assert_eq!(rows.rows[0].service.as_deref(), Some("api"));
}

#[test]
fn a_monitors_severity_and_threshold_are_read_as_stored() {
    assert_eq!(severity("critical"), Severity::Critical);
    assert_eq!(severity("info"), Severity::Info);
    assert_eq!(severity("anything"), Severity::Warning);
    assert_eq!(
        threshold(&json!({"comparator": "gte", "value": 2.5})),
        Some(Threshold {
            comparator: Comparator::Gte,
            value: 2.5
        })
    );
    assert_eq!(threshold(&json!({})), None);
    assert_eq!(
        threshold(&json!({"comparator": "between", "value": 1})),
        None
    );
}

/// A receiver of the plan's tests: a webhook named `name`.
fn hook(name: &str) -> Receiver {
    Receiver {
        id: format!("webhook:{name}"),
        destination: Destination::Webhook(Webhook {
            url: format!("https://{name}.example.com/hook"),
            secret: None,
            headers: BTreeMap::new(),
        }),
    }
}

fn ids(planned: &[Planned]) -> Vec<(String, bool)> {
    planned
        .iter()
        .map(|p| (p.receiver.id.clone(), p.reminder))
        .collect()
}

#[test]
fn an_all_clear_goes_only_to_receivers_the_firing_paged_once() {
    let now = at("2026-12-04T12:00:00Z");
    let ledger = BTreeMap::from([
        ("webhook:a:firing".to_string(), at("2026-12-04T11:00:00Z")),
        ("webhook:c:firing".to_string(), at("2026-12-04T11:00:00Z")),
        ("webhook:c:resolved".to_string(), at("2026-12-04T11:30:00Z")),
    ]);
    // a was paged; b was added after the page; c already has its all-clear.
    let (planned, skipped) = plan(
        Action::AllClear,
        &Facts::default(),
        vec![(hook("a"), None), (hook("b"), None), (hook("c"), None)],
        &ledger,
        now,
        now,
    );
    assert_eq!(ids(&planned), vec![("webhook:a".to_string(), false)]);
    assert_eq!(skipped, 1);
}

#[test]
fn a_page_goes_to_each_receiver_once() {
    let now = at("2026-12-04T12:00:00Z");
    // Queued at 11:58; an attempt reached a at 11:59.
    let ledger = BTreeMap::from([("webhook:a:firing".to_string(), at("2026-12-04T11:59:00Z"))]);
    let (planned, skipped) = plan(
        Action::Page,
        &Facts::default(),
        vec![(hook("a"), Some(60)), (hook("b"), None)],
        &ledger,
        at("2026-12-04T11:58:00Z"),
        now,
    );
    assert_eq!(ids(&planned), vec![("webhook:b".to_string(), false)]);
    assert_eq!(skipped, 1);
}

#[test]
fn a_page_queued_anew_goes_again_to_whom_it_told_before() {
    let now = at("2026-12-04T12:00:00Z");
    // Paged at 11:00 to a and b; queued anew at 11:59 (a re-dispatch); its first attempt reached b.
    let ledger = BTreeMap::from([
        ("webhook:a:firing".to_string(), at("2026-12-04T11:00:00Z")),
        ("webhook:b:firing".to_string(), at("2026-12-04T11:59:30Z")),
    ]);
    let offer = at("2026-12-04T11:59:00Z");
    let receivers = || vec![(hook("a"), Some(60)), (hook("b"), None)];
    let (planned, skipped) = plan(
        Action::Page,
        &Facts::default(),
        receivers(),
        &ledger,
        offer,
        now,
    );
    assert_eq!(ids(&planned), vec![("webhook:a".to_string(), false)]);
    assert_eq!(skipped, 1);
    // An each-new-row batch and a can't-run notice, offered at every check, reach a receiver once.
    for facts in [
        Facts {
            each_new_row: true,
            ..Facts::default()
        },
        Facts {
            unhealthy: true,
            ..Facts::default()
        },
    ] {
        let (planned, skipped) = plan(Action::Page, &facts, receivers(), &ledger, offer, now);
        assert!(planned.is_empty(), "{facts:?}: {planned:?}");
        assert_eq!(skipped, 2);
    }
}

#[test]
fn a_reminder_follows_each_receivers_own_interval_and_this_offers_retries() {
    let now = at("2026-12-04T12:00:00Z");
    // Both reached ten minutes ago: the 60 s receiver is due, the hourly one isn't.
    let ledger = BTreeMap::from([
        (
            "webhook:fast:firing".to_string(),
            at("2026-12-04T11:50:00Z"),
        ),
        (
            "webhook:slow:firing".to_string(),
            at("2026-12-04T11:50:00Z"),
        ),
    ]);
    let receivers = || vec![(hook("fast"), Some(60)), (hook("slow"), Some(3600))];
    let (planned, _) = plan(
        Action::Repeat,
        &Facts::default(),
        receivers(),
        &ledger,
        now,
        now,
    );
    assert_eq!(ids(&planned), vec![("webhook:fast".to_string(), true)]);
    // A retry of an offer that began two minutes ago: fast got it a minute ago, in this offer, so the
    // window stretches over the offer's life and it isn't sent again.
    let mut retried = ledger.clone();
    retried.insert("webhook:fast:firing".into(), at("2026-12-04T11:59:00Z"));
    let (planned, skipped) = plan(
        Action::Repeat,
        &Facts::default(),
        receivers(),
        &retried,
        at("2026-12-04T11:58:00Z"),
        now,
    );
    assert!(planned.is_empty(), "{planned:?}");
    assert_eq!(skipped, 2);
}

#[test]
fn a_reminder_stops_at_the_cap_and_never_reaches_a_receiver_without_an_interval_twice() {
    let now = at("2026-12-04T12:00:00Z");
    let ledger = BTreeMap::from([
        (
            "webhook:capped:firing".to_string(),
            at("2026-12-04T11:00:00Z"),
        ),
        (
            "webhook:plain:firing".to_string(),
            at("2026-12-04T11:00:00Z"),
        ),
    ]);
    let facts = Facts {
        reminders_sent: BTreeMap::from([("webhook:capped".to_string(), REMINDER_CAP)]),
        ..Facts::default()
    };
    let (planned, skipped) = plan(
        Action::Repeat,
        &facts,
        vec![
            (hook("capped"), Some(60)),
            (hook("plain"), None),
            (hook("new"), None),
        ],
        &ledger,
        now,
        now,
    );
    // A receiver never reached gets its first message from a reminder, not counted as one.
    assert_eq!(ids(&planned), vec![("webhook:new".to_string(), false)]);
    assert_eq!(skipped, 2);
}

#[test]
fn an_alert_cards_reminder_follows_its_interval_and_is_counted_on_the_card() {
    let now = at("2026-12-04T12:00:00Z");
    let slack = |channel: &str| Receiver {
        id: format!("slack:{channel}"),
        destination: Destination::Slack(Slack {
            channel: channel.into(),
            token: Secret::new("xoxb-not-a-real-token"),
            signing_secret: None,
        }),
    };
    let ledger = BTreeMap::from([
        (
            "slack:C0CARD:firing".to_string(),
            at("2026-12-04T11:00:00Z"),
        ),
        (
            "slack:C0SOON:firing".to_string(),
            at("2026-12-04T11:59:00Z"),
        ),
        (
            "slack:C0PLAIN:firing".to_string(),
            at("2026-12-04T11:00:00Z"),
        ),
    ]);
    let facts = Facts {
        reminders_sent: BTreeMap::from([
            ("slack:C0CARD".to_string(), REMINDER_CAP),
            ("slack:C0PLAIN".to_string(), REMINDER_CAP),
        ]),
        cards: BTreeSet::from(["slack:C0CARD".to_string(), "slack:C0SOON".to_string()]),
        ..Facts::default()
    };
    let (planned, skipped) = plan(
        Action::Repeat,
        &facts,
        vec![
            (slack("C0CARD"), Some(600)),
            (slack("C0SOON"), Some(600)),
            (slack("C0PLAIN"), Some(600)),
        ],
        &ledger,
        now,
        now,
    );
    // The card is due by its interval: no count kept here caps it, and it isn't counted here. A
    // card reminded a minute ago waits; a plain message at the cap stops.
    assert_eq!(ids(&planned), vec![("slack:C0CARD".to_string(), false)]);
    assert_eq!(skipped, 2);
}

#[test]
fn a_recovery_hold_is_read_from_the_firings_details() {
    assert!(facts(&json!({"recovery": {"since": "2026-12-04T11:59:00Z"}})).recovery);
    for details in [
        json!({}),
        json!({"recovery": null}),
        json!({"recovery": {}}),
    ] {
        assert!(!facts(&details).recovery, "{details}");
    }
}

#[test]
fn an_each_new_row_batch_and_a_cant_run_notice_reach_each_receiver_once() {
    let now = at("2026-12-04T12:00:00Z");
    let ledger = BTreeMap::from([("webhook:a:firing".to_string(), at("2026-12-04T11:00:00Z"))]);
    for facts in [
        Facts {
            each_new_row: true,
            ..Facts::default()
        },
        Facts {
            unhealthy: true,
            ..Facts::default()
        },
    ] {
        let (planned, _) = plan(
            Action::Repeat,
            &facts,
            vec![(hook("a"), Some(60)), (hook("b"), Some(60))],
            &ledger,
            now,
            now,
        );
        assert_eq!(ids(&planned), vec![("webhook:b".to_string(), false)]);
    }
}

#[test]
fn a_firings_facts_are_read_from_its_details() {
    let details = json!({
        "each_new_row": {"row_count": 2, "rows": []},
        "unhealthy": null,
        "reminders_sent": {"slack:C0123": 2, "webhook:x": "not a count"},
    });
    assert_eq!(
        facts(&details),
        Facts {
            each_new_row: true,
            unhealthy: false,
            reminders_sent: BTreeMap::from([("slack:C0123".to_string(), 2)]),
            ..Facts::default()
        }
    );
    assert_eq!(facts(&json!({})), Facts::default());
}

#[test]
fn a_receivers_repeat_interval_is_its_entrys() {
    let entries = vec![
        json!({"type": "webhook", "repeat_interval_seconds": 600, "config": {"url": "https://a.example.com/hook"}}),
        json!({"type": "webhook", "repeat_interval_seconds": 60, "config": {"url": "https://a.example.com/hook"}}),
        json!({"type": "slack", "repeat_interval_seconds": 0, "config": {"channel": "C0123"}}),
    ];
    let found = receivers_with_intervals(&entries);
    let intervals: Vec<Option<i64>> = found.iter().map(|(_, interval)| *interval).collect();
    assert_eq!(intervals, vec![Some(600), None]);
}

#[test]
fn pagerduty_receivers_deduplicate_across_groups_and_plan_with_ledger() {
    let key = "0123456789abcdef0123456789abcdef";
    let entries = vec![
        json!({"type": "pagerduty", "repeat_interval_seconds": 3600, "config": {"routing_key": key, "region": "eu"}}),
        json!({"type": "pagerduty", "repeat_interval_seconds": 600, "config": {"routing_key": key, "region": "us"}}),
        json!({"type": "webhook", "repeat_interval_seconds": null, "config": {"url": "https://a.example.com/hook"}}),
    ];
    let found = receivers_with_intervals(&entries);
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].0.id, pagerduty_key(key));
    assert_eq!(found[0].1, Some(3600));
    let Destination::PagerDuty(pd) = &found[0].0.destination else {
        panic!("expected pagerduty destination");
    };
    assert_eq!(pd.region, PagerDutyRegion::Eu);

    let now = at("2026-12-09T12:00:00Z");
    let facts = Facts::default();
    let empty_ledger = BTreeMap::new();
    let (planned_page, _) = plan(Action::Page, &facts, found.clone(), &empty_ledger, now, now);
    assert_eq!(planned_page.len(), 2);

    // Once paged, all-clear plans only paged receivers.
    let mut paged_ledger = BTreeMap::new();
    paged_ledger.insert(format!("{}:firing", pagerduty_key(key)), now);
    let (planned_clear, _) = plan(Action::AllClear, &facts, found, &paged_ledger, now, now);
    assert_eq!(ids(&planned_clear), vec![(pagerduty_key(key), false)]);
}

/// What a card is told for `action` when nobody waits for it any more, from just after the action was
/// begun (`while_it_runs`) or from before, and whether the action was begun. Its own answer is `Done`,
/// which comes only for an action that `ends` by itself.
async fn told(
    action: &struct_alerts::cards::Action,
    while_it_runs: bool,
    shared: bool,
    ends: bool,
) -> (Option<CardEvent>, bool) {
    let begun = std::cell::Cell::new(false);
    let (waiting, mut waited) = tokio::sync::watch::channel(());
    let mut waiting = while_it_runs.then_some(waiting);
    let own = async {
        begun.set(true);
        waiting.take();
        tokio::task::yield_now().await;
        if !ends {
            std::future::pending::<()>().await;
        }
        Some(CardEvent::Done)
    };
    let answer = cards::while_waited(action, own, &mut waited, shared).await;
    (answer, begun.get())
}

#[tokio::test]
async fn a_card_nobody_waits_for_only_finishes_what_it_must() {
    use struct_alerts::cards::Action as Do;
    let (channel, ts, file) = ("C0123".to_string(), "1.2".to_string(), "F1".to_string());
    let (text, key, firing_id) = (String::new(), "C0123".to_string(), "f_1".to_string());
    let (blocks, attachments) = (Vec::new(), Vec::new());
    let (metadata, fields, patch) = (Json::Null, Json::Null, Json::Null);
    let family = struct_alerts::family::Family::new("C", "anomaly", true);
    let edit = Do::Edit {
        channel: channel.clone(),
        ts: ts.clone(),
        text: text.clone(),
        blocks: blocks.clone(),
        attachments: attachments.clone(),
        metadata: metadata.clone(),
    };
    let post = Do::Post {
        channel: channel.clone(),
        text: text.clone(),
        blocks: blocks.clone(),
        attachments,
        metadata,
    };
    let reply = Do::Reply {
        channel: channel.clone(),
        ts,
        text,
        blocks,
        broadcast: false,
        metadata: None,
    };
    let claim = Do::Claim {
        firing_id: firing_id.clone(),
        key: key.clone(),
        wait_seconds: 0.0,
    };
    let done = Some(CardEvent::Done);

    // What may already have reached Slack or the store is answered; none of it is begun late.
    for action in [&post, &edit, &reply, &claim] {
        assert_eq!(told(action, true, false, true).await, (done.clone(), true));
        let late = (Some(CardEvent::Failed), false);
        assert_eq!(told(action, false, false, true).await, late, "{action:?}");
    }
    // The edit after a shared chart puts the card's words back, also late.
    assert_eq!(told(&edit, false, true, true).await, (done.clone(), true));
    assert!(!told(&post, false, true, true).await.1);

    // A read, an upload and a wait end at once, begun or not.
    let upload = Do::Upload {
        channel: channel.clone(),
        filename: "alert.png".to_string(),
        chart: ChartImage::Stacked(Vec::new()),
    };
    let ready = Do::WaitForImage {
        channel: channel.clone(),
        file: file.clone(),
        timeout_seconds: None,
    };
    let ends = [
        (upload, CardEvent::TimedOut),
        (ready, CardEvent::NotReady),
        (Do::OpenFirings, CardEvent::Failed),
        (
            Do::Read(EvidenceRead::GroupSeries { end: None }),
            CardEvent::TimedOut,
        ),
        (
            Do::Read(EvidenceRead::Gather { family }),
            CardEvent::Evidence(None),
        ),
    ];
    for (action, answer) in ends {
        let answer = Some(answer);
        assert_eq!(
            told(&action, true, false, false).await,
            (answer.clone(), true)
        );
        assert_eq!(
            told(&action, false, false, false).await,
            (answer, false),
            "{action:?}"
        );
    }

    // What the card must keep is stored, and an upload it can't show deleted, however late.
    let save = Do::Save {
        firing_id,
        key,
        patch,
        thread_ts: None,
        critical: true,
        attempt: 1,
    };
    let name = "alert_card".to_string();
    for action in [
        save,
        Do::Delete { channel, file },
        Do::AppEvent { name, fields },
    ] {
        assert_eq!(
            told(&action, false, false, true).await,
            (done.clone(), true)
        );
    }
}
