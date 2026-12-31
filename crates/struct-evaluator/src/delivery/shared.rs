use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use sqlx::postgres::{PgArguments, PgPool, PgRow, Postgres};
use sqlx::query::Query;
use sqlx::Row;
use struct_monitor_evaluator::clock::Wall;
use struct_monitor_evaluator::delivery::{
    Annotated, DeliveryNote, DeliverySender, Refusal, SendError, SendOutcome,
};
use struct_monitor_evaluator::model::ClaimedDelivery;
use struct_notify::{
    Action, Comparator, Delivery, Destination, Firing, Monitor, NewRow, NewRows, Notifier, Outcome,
    PagerDuty, PagerDutyRegion, Receiver, Report, Secret, Sent, Severity, Slack, SlackThread,
    Threshold, Webhook,
};
use struct_ql::parser::TextParser;
use tokio::sync::Semaphore;

pub mod cards;
pub mod clicks;

/// The time an alert card's operation starts at, and its lease's: the wall clock's, unless a test
/// sets its own ([`NativeSender::with_clock`]).
pub type Clock = std::sync::Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// Kept before the lease's end to write the ledger once the sends are answered.
pub const RECORDING_SECONDS: f64 = 5.0;
/// The most of an error an answer quotes.
const ERROR_CHARACTERS: usize = 500;
/// Where a firing keeps the Slack threads its page began, by receiver.
const THREADS_KEY: &str = "slack_threads";
/// Where a firing counts each receiver's reminders.
const REMINDERS_KEY: &str = "reminders_sent";
/// Where a Slack destination keeps the bot token it posts with.
const BOT_TOKEN_KEY: &str = "bot_token";
/// Where a Slack destination keeps its Slack app's signing secret, when it has one: its alert card
/// then offers the mute menu.
pub(super) const SIGNING_SECRET_KEY: &str = "signing_secret";
/// The most reminders a receiver gets for one firing.
pub const REMINDER_CAP: i64 = 3;
/// Whatever an offer (a delivery row) already reached stays reached for the offer's life, plus this
/// margin, so its own retries never send a reminder twice.
const OFFER_CLOCK_MARGIN_SECONDS: i64 = 60;

/// The delivery queue's sender for one installation.
#[derive(Clone)]
pub struct NativeSender {
    pool: PgPool,
    /// The installation's schema, quoted.
    schema: String,
    notifier: Notifier,
    /// By delivery, the turns its sends still hold ([`NativeSender::turns`]).
    turns: std::sync::Arc<std::sync::Mutex<BTreeMap<String, std::sync::Weak<Semaphore>>>>,
    /// The web app's address, which links in alerts start with.
    web_url: Option<String>,
    /// The alert card's clock.
    clock: Clock,
    /// How the alert card reads a monitor's conditions.
    parser: std::sync::Arc<TextParser>,
    /// What the alert card's chart is drawn and read with; none draws no chart.
    charts: Option<std::sync::Arc<cards::Charts>>,
    /// Where a roll-up card reads its groups' series, whether or not it can draw them; none reads
    /// nothing, and the card is worded without them.
    series: Option<std::sync::Arc<dyn cards::ChartSeries>>,
    /// The display name of each monitor template the installation offers, by its id: a template
    /// monitor's card is worded with it, and one whose template isn't here keeps the plain message.
    template_names: std::sync::Arc<BTreeMap<String, String>>,
}

/// A statement sent unnamed, so nothing of it outlives its transaction (PgBouncer in transaction
/// mode, as the monitor loops' statements are sent).
fn q(sql: &str) -> Query<'_, Postgres, PgArguments> {
    sqlx::query(sqlx::AssertSqlSafe(sql)).persistent(false)
}

/// What a leased row is about, read while its lease holds it.
struct Found {
    action: Action,
    monitor: Monitor,
    /// The firing, its Slack threads, and what gates its receivers.
    firing: Option<(Firing, BTreeMap<String, SlackThread>, Facts)>,
    /// The monitor and firing as an alert card reads them.
    card: Option<cards::CardRead>,
    configs: serde_json::Value,
    groups: Vec<String>,
}

enum Read {
    Refused(Refusal),
    Found(Box<Found>),
}

impl NativeSender {
    /// Delivery `id`'s turns to send: those of its last try while a card of that try still winds
    /// down, since it keeps its turn, and otherwise new ones.
    fn turns(&self, id: &str) -> std::sync::Arc<Semaphore> {
        let mut held = self.turns.lock().unwrap_or_else(|held| held.into_inner());
        held.retain(|_, turns| turns.strong_count() > 0);
        if let Some(turns) = held.get(id).and_then(std::sync::Weak::upgrade) {
            return turns;
        }
        let turns = self.notifier.permits();
        held.insert(id.to_string(), std::sync::Arc::downgrade(&turns));
        turns
    }

    /// A transaction on a connection taken before `until`, its statements and lock waits ended by
    /// PostgreSQL by then too.
    async fn begin_until(
        &self,
        until: DateTime<Utc>,
    ) -> Result<sqlx::Transaction<'static, Postgres>, String> {
        let left = until - Utc::now();
        let millis = left.num_milliseconds();
        if millis <= 0 {
            return Err("the lease's time ran out before the statement".into());
        }
        let wait = Duration::from_millis(millis.unsigned_abs());
        let mut tx = tokio::time::timeout(wait, self.pool.begin())
            .await
            .map_err(|_| "no connection before the lease's time ran out".to_string())?
            .map_err(|e| e.to_string())?;
        let limit = format!("{millis}ms");
        q("SELECT set_config('statement_timeout', $1, true), set_config('lock_timeout', $1, true)")
            .bind(&limit)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        Ok(tx)
    }

    /// The row's monitor and firing, in one read: what the alert says.
    async fn read(&self, row: &ClaimedDelivery, until: DateTime<Utc>) -> Result<Read, String> {
        let s = &self.schema;
        let sql = format!(
            "SELECT d.action, d.status, d.lease_token = $2 AS held, d.lease_until > clock_timestamp() AS live, \
             m.id AS monitor_id, m.name, m.description, m.severity, m.labels, m.threshold, m.delivery_configs, \
             m.notification_group_ids, f.id AS firing_id, f.state, f.fingerprint, f.started_at, f.ended_at, \
             f.query_value, f.group_dimensions, f.evaluation_details, \
             m.source_type, m.source_config::text AS source_config_text, m.evaluation_window_seconds, \
             m.cadence_seconds, m.for_seconds, m.no_data_threshold_seconds, m.threshold::text AS threshold_text, \
             m.group_by_keys::text AS group_by_keys_text, m.last_evaluated_at, \
             f.evaluation_details::text AS details, f.group_dimensions::text AS grouped \
             FROM {s}.monitor_delivery AS d JOIN {s}.monitors AS m ON m.id = d.monitor_id \
             LEFT OUTER JOIN {s}.monitor_firings AS f ON f.id = d.firing_id WHERE d.id = $1"
        );
        let mut tx = self.begin_until(until).await?;
        let found = q(&sql)
            .bind(&row.id)
            .bind(row.lease_token)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| e.to_string());
        let _ = tx.rollback().await;
        match found? {
            None => Ok(Read::Refused(Refusal::NotFound)),
            Some(found) => decode(&found).map_err(|e| e.to_string()),
        }
    }

    /// The destinations of the monitor's notification groups, deleted ones included: an alert queued
    /// before its group was deleted (a deleted monitor's all-clear) still goes to whom it was owed,
    /// as the cloud's dispatcher sends it.
    async fn group_destinations(
        &self,
        groups: &[String],
        until: DateTime<Utc>,
    ) -> Result<Vec<serde_json::Value>, String> {
        if groups.is_empty() {
            return Ok(Vec::new());
        }
        let s = &self.schema;
        let sql = format!(
            "SELECT destinations FROM {s}.notification_groups WHERE id = ANY($1) ORDER BY name, id"
        );
        let mut tx = self.begin_until(until).await?;
        let rows = q(&sql).bind(groups).fetch_all(&mut *tx).await;
        let _ = tx.rollback().await;
        rows.map_err(|e| e.to_string())?
            .iter()
            .map(|row| {
                row.try_get::<serde_json::Value, _>("destinations")
                    .map_err(|e| e.to_string())
            })
            .collect()
    }

    /// The ledger keys (`<receiver>:<bucket>`) written for this firing, with when each was last sent.
    async fn served(
        &self,
        monitor_id: &str,
        firing_id: &str,
        until: DateTime<Utc>,
    ) -> Result<BTreeMap<String, DateTime<Utc>>, String> {
        let s = &self.schema;
        let sql = format!(
            "SELECT receiver_key, sent_at FROM {s}.monitor_notifications WHERE monitor_id = $1 AND firing_id = $2"
        );
        let mut tx = self.begin_until(until).await?;
        let rows = q(&sql)
            .bind(monitor_id)
            .bind(firing_id)
            .fetch_all(&mut *tx)
            .await;
        let _ = tx.rollback().await;
        rows.map_err(|e| e.to_string())?
            .iter()
            .map(|row| {
                Ok((
                    row.try_get::<String, _>("receiver_key")
                        .map_err(|e| e.to_string())?,
                    row.try_get::<DateTime<Utc>, _>("sent_at")
                        .map_err(|e| e.to_string())?,
                ))
            })
            .collect()
    }

    /// Each receiver reached written to the ledger (`sent_at` only moves forward; a reminder that
    /// reached a receiver this firing already reached counted in `reminders_sent`), the Slack threads a
    /// page began kept on its firing, and a delivered each-new-row batch closed, in one transaction
    /// committed before `until`.
    #[allow(clippy::too_many_arguments)]
    async fn record(
        &self,
        monitor_id: &str,
        firing: &Firing,
        reached: &[(&'static str, String)],
        reminders: &BTreeSet<String>,
        threads: &BTreeMap<String, SlackThread>,
        close_batch: bool,
        until: DateTime<Utc>,
    ) -> Result<(), String> {
        if reached.is_empty() && threads.is_empty() && !close_batch {
            return Ok(());
        }
        let s = &self.schema;
        let ledger = format!(
            "INSERT INTO {s}.monitor_notifications (id, monitor_id, firing_id, fingerprint, receiver_type, \
             receiver_key, sent_at, created_at, updated_at) \
             VALUES ($1, $2, $3, $4, $5, $6, clock_timestamp(), clock_timestamp(), clock_timestamp()) \
             ON CONFLICT (monitor_id, firing_id, receiver_type, receiver_key) WHERE firing_id IS NOT NULL \
             DO UPDATE SET sent_at = greatest({s}.monitor_notifications.sent_at, excluded.sent_at), \
             fingerprint = excluded.fingerprint, updated_at = excluded.updated_at \
             RETURNING (xmax = 0) AS inserted"
        );
        let count_reminder = format!(
            "UPDATE {s}.monitor_firings SET evaluation_details = coalesce(evaluation_details, '{{}}'::jsonb) || \
             jsonb_build_object('{REMINDERS_KEY}', coalesce(evaluation_details -> '{REMINDERS_KEY}', '{{}}'::jsonb) || \
             jsonb_build_object($1::text, coalesce((evaluation_details -> '{REMINDERS_KEY}' ->> $1)::bigint, 0) + 1)) \
             WHERE id = $2"
        );
        let close = format!(
            "UPDATE {s}.monitor_firings SET state = 'resolved', ended_at = clock_timestamp(), \
             updated_at = clock_timestamp(), evaluation_details = coalesce(evaluation_details, '{{}}'::jsonb) || \
             jsonb_build_object('resolved_reason', 'each_new_row_delivered') WHERE id = $1 AND ended_at IS NULL"
        );
        let keep_threads = format!(
            "UPDATE {s}.monitor_firings SET evaluation_details = coalesce(evaluation_details, '{{}}'::jsonb) || \
             jsonb_build_object('{THREADS_KEY}', coalesce(evaluation_details -> '{THREADS_KEY}', '{{}}'::jsonb) || $1) \
             WHERE id = $2"
        );
        let mut tx = self.begin_until(until).await?;
        let written: Result<(), sqlx::Error> = async {
            for (kind, key) in reached {
                let inserted: bool = q(&ledger)
                    .bind(uuid::Uuid::new_v4().to_string())
                    .bind(monitor_id)
                    .bind(&firing.id)
                    .bind(&firing.fingerprint)
                    .bind(*kind)
                    .bind(key)
                    .fetch_one(&mut *tx)
                    .await?
                    .try_get("inserted")?;
                let receiver = key.strip_suffix(":firing").unwrap_or(key);
                if !inserted && reminders.contains(receiver) {
                    q(&count_reminder)
                        .bind(receiver)
                        .bind(&firing.id)
                        .execute(&mut *tx)
                        .await?;
                }
            }
            if !threads.is_empty() {
                let threads = serde_json::to_value(threads)
                    .map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
                q(&keep_threads)
                    .bind(threads)
                    .bind(&firing.id)
                    .execute(&mut *tx)
                    .await?;
            }
            if close_batch {
                q(&close).bind(&firing.id).execute(&mut *tx).await?;
            }
            Ok(())
        }
        .await;
        match written {
            Ok(()) => tx.commit().await.map_err(|e| e.to_string()),
            Err(error) => {
                let _ = tx.rollback().await;
                Err(error.to_string())
            }
        }
    }

    async fn deliver(
        &self,
        row: &ClaimedDelivery,
        lease_until: Wall,
    ) -> Result<SendOutcome, SendError> {
        // The reads before the sends leave the lease's last seconds to record what they reached.
        let reads_until =
            lease_until - chrono::TimeDelta::milliseconds((RECORDING_SECONDS * 1000.0) as i64);
        let found = match self
            .read(row, reads_until)
            .await
            .map_err(SendError::NotSent)?
        {
            Read::Refused(refusal) => return Ok(SendOutcome::Refused(refusal)),
            Read::Found(found) => found,
        };
        let Some((firing, threads, facts)) = &found.firing else {
            return Ok(SendOutcome::Dropped {
                reason: "firing_gone".into(),
            });
        };
        // A reminder of a firing that has closed would say the breach goes on, ahead of its all-clear.
        if found.action == Action::Repeat && firing.ended_at.is_some() {
            return Ok(SendOutcome::Dropped {
                reason: "firing_closed".into(),
            });
        }
        // A page whose firing has closed says the breach is over, once.
        let recovered = found.action == Action::Page && firing.ended_at.is_some();
        let delivery = Delivery {
            action: found.action,
            monitor: found.monitor.clone(),
            firing: firing.clone(),
            recovered,
            test: false,
            web_url: self.web_url.clone(),
            deprecation: None,
            threads: threads.clone(),
        };
        if let Some(reason) = delivery.dropped() {
            return Ok(SendOutcome::Dropped {
                reason: reason.to_string(),
            });
        }
        let buckets: &[&str] = match (found.action, recovered) {
            (Action::Page, true) => &["firing", "resolved"],
            (Action::Page | Action::Repeat, _) => &["firing"],
            (Action::AllClear, _) => &["resolved"],
        };
        let mut entries = list(&found.configs);
        for group in self
            .group_destinations(&found.groups, reads_until)
            .await
            .map_err(SendError::NotSent)?
        {
            entries.extend(list(&group));
        }
        let ledger = self
            .served(&found.monitor.id, &firing.id, reads_until)
            .await
            .map_err(SendError::NotSent)?;
        let receivers = receivers_with_intervals(&entries);
        // Which Slack receivers get the alert card, and which hold one already.
        let dispatch = match found.action {
            Action::Page => struct_alerts::cards::Dispatch::Firing,
            Action::Repeat => struct_alerts::cards::Dispatch::Repeat,
            Action::AllClear => struct_alerts::cards::Dispatch::Resolved,
        };
        let setting = cards::Setting {
            now: (self.clock)(),
            site: self.web_url.as_deref().unwrap_or(""),
            parser: &self.parser,
        };
        let slack_receivers: Vec<(&Receiver, &str)> = receivers
            .iter()
            .filter_map(|(receiver, _)| match &receiver.destination {
                Destination::Slack(slack) => Some((receiver, slack.channel.trim())),
                _ => None,
            })
            .collect();
        let card_facts = match (&found.card, slack_receivers.is_empty()) {
            (Some(read), false) => Some(self.card_facts(read, reads_until).await),
            _ => None,
        };
        let mut facts = facts.clone();
        let mut takes = BTreeSet::new();
        if let Some(card_facts) = &card_facts {
            for (receiver, channel) in &slack_receivers {
                if cards::has_card(&card_facts.firing, channel) {
                    facts.cards.insert(receiver.id.clone());
                }
                let plain_thread = threads.contains_key(&receiver.id);
                if cards::takes_card(card_facts, channel, dispatch, plain_thread, &setting) {
                    takes.insert(receiver.id.clone());
                }
            }
        }
        let intervals: BTreeMap<String, Option<i64>> = receivers
            .iter()
            .map(|(receiver, interval)| (receiver.id.clone(), *interval))
            .collect();
        let kinds: BTreeMap<String, &'static str> = receivers
            .iter()
            .map(|(receiver, _)| (receiver.id.clone(), receiver.destination.kind()))
            .collect();
        let (planned, skipped) = plan(
            found.action,
            &facts,
            receivers.clone(),
            &ledger,
            row.created_at,
            Utc::now(),
        );
        let reminders: BTreeSet<String> = planned
            .iter()
            .filter(|p| p.reminder)
            .map(|p| p.receiver.id.clone())
            .collect();
        // A card that replied with this reminder already (its edit failed, or the sender stopped,
        // after the reply) is only refreshed: its own record of the reply is the ledger's here,
        // measured as the ledger is (the receiver's interval, and no less than this offer's age). A
        // card that rolls up spaces its own reminders and records each before its edit, so its
        // reminder is left to it.
        let offer_age = (Utc::now() - row.created_at).num_seconds().max(0);
        let rolls_up = card_facts
            .as_ref()
            .and_then(|facts| cards::rolls_up(&facts.monitor, &self.parser));
        let reminded: BTreeSet<String> = match (&card_facts, found.action) {
            (Some(card_facts), Action::Repeat) if rolls_up != Some(true) => planned
                .iter()
                .filter_map(|p| {
                    let (_, channel) = slack_receivers
                        .iter()
                        .find(|(receiver, _)| receiver.id == p.receiver.id)?;
                    let interval = intervals.get(&p.receiver.id).copied().flatten()?;
                    let window = interval.max(offer_age + OFFER_CLOCK_MARGIN_SECONDS);
                    cards::reminded_within(&card_facts.firing, channel, setting.now, window)
                        .then(|| p.receiver.id.clone())
                })
                .collect(),
            _ => BTreeSet::new(),
        };
        let unreadable = found.card.as_ref().and_then(|read| read.unreadable.clone());
        let slack: Vec<Receiver> = slack_receivers
            .iter()
            .map(|(receiver, _)| (*receiver).clone())
            .collect();
        let routes = cards::route(
            planned,
            &cards::Routing {
                repeat: found.action == Action::Repeat,
                // A card's reminder during a recovery hold only refreshes it.
                hold: found.action == Action::Repeat && facts.recovery,
                takes: &takes,
                cards: &facts.cards,
                reminded: &reminded,
                slack: &slack,
                intervals: &intervals,
                unreadable: unreadable.is_some(),
            },
        );
        let refused: Vec<Sent> = routes
            .refused
            .iter()
            .map(|receiver| {
                cards::refused(&delivery, receiver, unreadable.as_deref().unwrap_or(""))
            })
            .collect();
        let left =
            (lease_until - Utc::now()).num_milliseconds() as f64 / 1000.0 - RECORDING_SECONDS;
        let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(left.max(0.0));
        let permits = self.turns(&row.id);
        let card_jobs = cards::Jobs {
            facts: card_facts.as_ref(),
            sends: routes.sends,
            refreshes: routes.refreshes,
            dispatch,
            setting: &setting,
            deadline,
            until: reads_until,
            delivery: &delivery,
            permits: &permits,
        };
        let (plain, carded) = tokio::join!(
            self.notifier
                .deliver_with_permits(&delivery, &routes.plain, deadline, &permits),
            self.card_sends(card_jobs)
        );
        let mut sends = plain.sends;
        sends.extend(carded);
        sends.extend(refused);
        let report = Report::of(sends);
        let mut reached = Vec::new();
        let mut began = BTreeMap::new();
        for sent in &report.sends {
            let Outcome::Delivered { thread } = &sent.outcome else {
                continue;
            };
            let kind = kinds
                .get(sent.receiver_id.as_str())
                .copied()
                .unwrap_or(sent.kind);
            for bucket in buckets {
                reached.push((kind, format!("{}:{bucket}", sent.receiver_id)));
            }
            if let Some(thread) = thread {
                began.insert(sent.receiver_id.clone(), thread.clone());
            }
        }
        // An each-new-row batch closes once every receiver has it or failed for good, with no
        // all-clear; while one may still take it, it stays open for the next attempt.
        let close_batch = found.action == Action::Page
            && facts.each_new_row
            && firing.ended_at.is_none()
            && !matches!(report.outcome, Outcome::Retriable { .. });
        if let Err(error) = self
            .record(
                &found.monitor.id,
                firing,
                &reached,
                &reminders,
                &began,
                close_batch,
                lease_until,
            )
            .await
        {
            // Sent, but not written: answer nothing, so the lease runs out and the next claim sends
            // again (at least once) and writes it.
            return Err(SendError::Unknown(format!(
                "the sends went out, but their ledger rows weren't written: {error}"
            )));
        }
        Ok(answer(report.outcome, skipped))
    }
}

/// What gates a delivery's receivers, from its firing's row: an each-new-row batch and a monitor that
/// can't run reach each receiver once, and each receiver's reminders are counted. A Slack receiver
/// whose channel holds the firing's alert card (`cards`, by receiver) counts its reminders on the
/// card instead; during a recovery hold (`recovery`) a card's reminder only refreshes it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Facts {
    pub each_new_row: bool,
    pub unhealthy: bool,
    pub reminders_sent: BTreeMap<String, i64>,
    pub recovery: bool,
    pub cards: BTreeSet<String>,
}

/// Python's truth of a JSON value.
fn truthy(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(flag) => *flag,
        serde_json::Value::Number(number) => number.as_f64() != Some(0.0),
        serde_json::Value::String(text) => !text.is_empty(),
        serde_json::Value::Array(items) => !items.is_empty(),
        serde_json::Value::Object(fields) => !fields.is_empty(),
    }
}

/// The facts of a firing whose evaluation details are `details`.
pub fn facts(details: &serde_json::Value) -> Facts {
    let set = |key: &str| {
        details
            .get(key)
            .is_some_and(|value| !value.is_null() && value != &serde_json::Value::Bool(false))
    };
    Facts {
        each_new_row: set("each_new_row"),
        unhealthy: set("unhealthy"),
        recovery: details.get("recovery").is_some_and(truthy),
        cards: BTreeSet::new(),
        reminders_sent: details
            .get(REMINDERS_KEY)
            .and_then(serde_json::Value::as_object)
            .map(|counts| {
                counts
                    .iter()
                    .filter_map(|(receiver, count)| count.as_i64().map(|n| (receiver.clone(), n)))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// A receiver a delivery goes to; `reminder` when it is a timed reminder (counted in the firing's
/// `reminders_sent` if the receiver was reached before).
#[derive(Clone, Debug, PartialEq)]
pub struct Planned {
    pub receiver: Receiver,
    pub reminder: bool,
}

/// Who a delivery of `action` goes to, as the cloud's dispatcher gates each receiver on the ledger
/// (`<receiver>:<bucket>` with when it was last sent): a page once per receiver per offer of it (since
/// `offer_started_at`), which is once per firing as the check queues pages, and once per firing for
/// an each-new-row batch or a monitor that can't run; a reminder for those or for a receiver without
/// `repeat_interval_seconds`, once per receiver per firing; an all-clear once, and only to a receiver
/// the firing paged; a timed reminder once the receiver's interval has passed since its last message
/// (and this offer's own earlier attempts), at most [`REMINDER_CAP`] times. Also how many receivers it
/// leaves out because they already have the message.
pub fn plan(
    action: Action,
    facts: &Facts,
    receivers: Vec<(Receiver, Option<i64>)>,
    ledger: &BTreeMap<String, DateTime<Utc>>,
    offer_started_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> (Vec<Planned>, usize) {
    let once_per_receiver = facts.each_new_row || facts.unhealthy;
    let offer_age = (now - offer_started_at).num_seconds().max(0);
    let mut planned = Vec::new();
    let mut skipped = 0;
    for (receiver, interval) in receivers {
        let paged = ledger.get(&format!("{}:firing", receiver.id));
        let send = match action {
            Action::AllClear => {
                if ledger.contains_key(&format!("{}:resolved", receiver.id)) {
                    skipped += 1;
                    None
                } else {
                    // Never paged for this firing: an all-clear would be an orphan.
                    paged.map(|_| false)
                }
            }
            Action::Page => {
                // The check queues a firing's page before anyone is told of it, so a receiver told
                // before the row's `created_at` means the page was queued anew (a re-dispatch): it
                // goes again, and the receiver's ledger row stays meanwhile. Not so for a batch or a
                // monitor that can't run, whose page the check offers at every check. Both times are
                // the database's clock.
                let told = paged.is_some_and(|sent| once_per_receiver || *sent >= offer_started_at);
                if told {
                    skipped += 1;
                    None
                } else {
                    Some(false)
                }
            }
            Action::Repeat => match (paged, interval) {
                (None, _) => Some(false),
                (Some(_), None) => {
                    skipped += 1;
                    None
                }
                (Some(_), Some(_)) if once_per_receiver => {
                    skipped += 1;
                    None
                }
                (Some(sent), Some(interval)) => {
                    // An alert card counts its own reminders, and caps them itself.
                    let card = facts.cards.contains(&receiver.id);
                    let count = facts.reminders_sent.get(&receiver.id).copied().unwrap_or(0);
                    let window = interval.max(offer_age + OFFER_CLOCK_MARGIN_SECONDS);
                    if (!card && count >= REMINDER_CAP)
                        || *sent > now - chrono::TimeDelta::seconds(window)
                    {
                        skipped += 1;
                        None
                    } else {
                        Some(!card)
                    }
                }
            },
        };
        if let Some(reminder) = send {
            planned.push(Planned { receiver, reminder });
        }
    }
    (planned, skipped)
}

/// The queue's answer from the delivery's outcome: permanent only when no receiver had it before.
fn answer(outcome: Outcome, skipped: usize) -> SendOutcome {
    match outcome {
        Outcome::Delivered { .. } => SendOutcome::Delivered,
        Outcome::Permanent { .. } if skipped > 0 => SendOutcome::Delivered,
        Outcome::Permanent { .. } => SendOutcome::Permanent,
        Outcome::Dropped { reason } => SendOutcome::Dropped { reason },
        Outcome::Retriable {
            kind,
            error,
            retry_after,
        } => {
            let error: String = error.chars().take(ERROR_CHARACTERS).collect();
            match retry_after {
                Some(wait) => SendOutcome::RetryAfter {
                    error_kind: kind,
                    error: Some(error),
                    retry_after_seconds: wait.as_secs_f64(),
                },
                None => SendOutcome::Retry {
                    error_kind: kind,
                    error: Some(error),
                    flagged_delayed: false,
                },
            }
        }
    }
}

fn decode(row: &PgRow) -> Result<Read, sqlx::Error> {
    let status: String = row.try_get("status")?;
    let held: Option<bool> = row.try_get("held")?;
    let live: Option<bool> = row.try_get("live")?;
    if status != "pending" {
        return Ok(Read::Refused(Refusal::NotPending));
    }
    if held != Some(true) {
        return Ok(Read::Refused(Refusal::LeaseNotHeld));
    }
    if live != Some(true) {
        return Ok(Read::Refused(Refusal::LeaseExpired));
    }
    let action = match row.try_get::<String, _>("action")?.as_str() {
        "DISPATCH_FIRING" => Action::Page,
        "DISPATCH_RESOLVED" => Action::AllClear,
        _ => Action::Repeat,
    };
    let monitor = Monitor {
        id: row.try_get("monitor_id")?,
        name: row.try_get("name")?,
        description: row.try_get("description")?,
        severity: severity(&row.try_get::<String, _>("severity")?),
        labels: strings(&row.try_get::<serde_json::Value, _>("labels")?),
        threshold: threshold(&row.try_get::<serde_json::Value, _>("threshold")?),
    };
    let card = match row.try_get::<Option<String>, _>("firing_id")? {
        None => None,
        Some(_) => {
            let (firing, unreadable) = cards::card_firing(row, "firing_id")?;
            Some(cards::CardRead {
                monitor: cards::card_monitor(row)?,
                firing,
                unreadable,
            })
        }
    };
    let firing = match row.try_get::<Option<String>, _>("firing_id")? {
        None => None,
        Some(id) => {
            let state: String = row.try_get("state")?;
            let details: serde_json::Value = row.try_get("evaluation_details")?;
            let (firing, threads) = firing(
                id,
                &state,
                row.try_get("fingerprint")?,
                row.try_get::<DateTime<Utc>, _>("started_at")?,
                row.try_get::<Option<DateTime<Utc>>, _>("ended_at")?,
                row.try_get("query_value")?,
                &row.try_get::<serde_json::Value, _>("group_dimensions")?,
                &details,
            );
            Some((firing, threads, facts(&details)))
        }
    };
    let groups = row
        .try_get::<serde_json::Value, _>("notification_group_ids")?
        .as_array()
        .map(|ids| {
            ids.iter()
                .filter_map(|id| id.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Ok(Read::Found(Box::new(Found {
        action,
        monitor,
        firing,
        card,
        configs: row.try_get("delivery_configs")?,
        groups,
    })))
}

/// The firing as an alert describes it, from its row and its evaluation details, as the cloud's
/// senders read them: who resolved it and why, a no-data alert and when the silence began, an
/// expired group and when it last had data, a monitor that can't run, an each-new-row batch.
#[allow(clippy::too_many_arguments)]
fn firing(
    id: String,
    state: &str,
    fingerprint: String,
    started_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    value: Option<f64>,
    group: &serde_json::Value,
    details: &serde_json::Value,
) -> (Firing, BTreeMap<String, SlackThread>) {
    let text = |key: &str| {
        details
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    };
    let time = |key: &str| {
        text(key)
            .and_then(|at| DateTime::parse_from_rfc3339(&at).ok())
            .map(|at| at.with_timezone(&Utc))
    };
    let unhealthy = details
        .get("unhealthy")
        .filter(|v| !v.is_null() && v != &&serde_json::Value::Bool(false));
    let cannot_run = unhealthy.map(|episode| {
        episode
            .get("error")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("its checks fail")
            .to_string()
    });
    let new_rows = details
        .get("each_new_row")
        .and_then(serde_json::Value::as_object)
        .map(|batch| NewRows {
            count: batch
                .get("row_count")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
            rows: batch
                .get("rows")
                .and_then(serde_json::Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .map(|row| NewRow {
                            timestamp: row
                                .get("timestamp")
                                .map(|t| {
                                    t.as_str()
                                        .map(str::to_string)
                                        .unwrap_or_else(|| t.to_string())
                                })
                                .unwrap_or_default(),
                            service: row
                                .get("service.name")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_string),
                            severity: row
                                .get("severity_text")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_string),
                            body: row
                                .get("body")
                                .map(|b| {
                                    b.as_str()
                                        .map(str::to_string)
                                        .unwrap_or_else(|| b.to_string())
                                })
                                .unwrap_or_default(),
                        })
                        .collect()
                })
                .unwrap_or_default(),
        });
    let threads = details
        .get(THREADS_KEY)
        .and_then(|threads| {
            serde_json::from_value::<BTreeMap<String, SlackThread>>(threads.clone()).ok()
        })
        .unwrap_or_default();
    let firing = Firing {
        id,
        fingerprint,
        started_at,
        ended_at,
        value,
        group: strings(group),
        resolved_reason: text("resolved_reason"),
        resolved_by: text("resolved_by_email").or_else(|| text("resolved_by_name")),
        no_data: details
            .get("no_data_alert")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        no_data_since: time("no_data_range_started_at"),
        expired: state == "expired",
        missing_since: time("missing_since"),
        cannot_run,
        new_rows,
    };
    (firing, threads)
}

/// A monitor's severity: `info`, `warning` or `critical`, and `warning` for anything else.
fn severity(text: &str) -> Severity {
    match text {
        "info" => Severity::Info,
        "critical" => Severity::Critical,
        _ => Severity::Warning,
    }
}

/// A monitor's stored threshold (`{"comparator": "gt", "value": 500}`), when it has one.
fn threshold(value: &serde_json::Value) -> Option<Threshold> {
    let comparator = match value.get("comparator")?.as_str()? {
        "gt" => Comparator::Gt,
        "lt" => Comparator::Lt,
        "gte" => Comparator::Gte,
        "lte" => Comparator::Lte,
        "eq" => Comparator::Eq,
        "neq" => Comparator::Neq,
        _ => return None,
    };
    Some(Threshold {
        comparator,
        value: value.get("value")?.as_f64()?,
    })
}

/// A JSON object's members as text: a string as it is, anything else as JSON.
fn strings(value: &serde_json::Value) -> BTreeMap<String, String> {
    value
        .as_object()
        .map(|object| {
            object
                .iter()
                .map(|(key, value)| {
                    let text = value
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| value.to_string());
                    (key.clone(), text)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The entries of a list of destinations (`[{"type": ..., "config": {...}}]`).
fn list(value: &serde_json::Value) -> Vec<serde_json::Value> {
    value.as_array().cloned().unwrap_or_default()
}

/// The receivers the entries name, each once (two entries naming one webhook URL or one Slack channel
/// are one receiver: the first entry's), keyed as the ledger keys them.
///
/// - A webhook is `webhook:<16 hex of the URL's SHA-256>`: the URL, which may carry a token, is
///   never stored.
/// - A Slack channel is `slack:<channel>`, as the hosted service keys it, and posts with the bot
///   token of the first entry naming it: the monitor's own entries come first, then its groups'
///   destinations, the groups by name, then id. A channel named with two tokens gets one post, with
///   the first. The key holds the channel only, so it stays when a token is replaced or the groups
///   are renamed: a firing's reminders and all-clear reply in the thread its page began, with the
///   token the channel has then.
///
/// A Slack destination without a token is a receiver all the same: its sender refuses it, so the
/// alert says it failed rather than nothing. Entries of another type are sent by none of this
/// installation's senders.
pub fn receivers(entries: &[serde_json::Value]) -> Vec<Receiver> {
    receivers_with_intervals(entries)
        .into_iter()
        .map(|(receiver, _)| receiver)
        .collect()
}

/// [`receivers`], each with its entry's `repeat_interval_seconds` (the first entry naming it).
pub fn receivers_with_intervals(entries: &[serde_json::Value]) -> Vec<(Receiver, Option<i64>)> {
    let mut seen = BTreeSet::new();
    let mut found = Vec::new();
    for entry in entries {
        let config = entry.get("config").unwrap_or(&serde_json::Value::Null);
        let text = |names: &[&str]| {
            names.iter().find_map(|name| {
                config
                    .get(*name)
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            })
        };
        let receiver = match entry.get("type").and_then(serde_json::Value::as_str) {
            Some("webhook") => {
                let Some(url) = text(&["url"]) else { continue };
                let headers: BTreeMap<String, String> = config
                    .get("headers")
                    .and_then(serde_json::Value::as_object)
                    .map(|headers| {
                        headers
                            .iter()
                            .filter_map(|(name, value)| {
                                value
                                    .as_str()
                                    .map(|value| (name.clone(), value.to_string()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                Receiver {
                    id: webhook_key(&url),
                    destination: Destination::Webhook(Webhook {
                        url,
                        secret: text(&["hmac_secret", "hmacSecret"]).map(Secret::new),
                        headers,
                    }),
                }
            }
            Some("slack") => {
                let Some(channel) = text(&["channel"]) else {
                    continue;
                };
                Receiver {
                    id: format!("slack:{channel}"),
                    destination: Destination::Slack(Slack {
                        channel,
                        token: Secret::new(text(&[BOT_TOKEN_KEY]).unwrap_or_default()),
                        signing_secret: text(&[SIGNING_SECRET_KEY]).map(Secret::new),
                    }),
                }
            }
            Some("pagerduty") => {
                let Some(routing_key) = text(&["routing_key", "routingKey"]) else {
                    continue;
                };
                let region = text(&["region"])
                    .as_deref()
                    .and_then(PagerDutyRegion::parse)
                    .unwrap_or_default();
                Receiver {
                    id: pagerduty_key(&routing_key),
                    destination: Destination::PagerDuty(PagerDuty {
                        routing_key: Secret::new(routing_key),
                        region,
                    }),
                }
            }
            _ => continue,
        };
        if seen.insert(receiver.id.clone()) {
            let interval = entry
                .get("repeat_interval_seconds")
                .and_then(serde_json::Value::as_i64)
                .filter(|seconds| *seconds > 0);
            found.push((receiver, interval));
        }
    }
    found
}

/// A webhook's ledger key: the first 16 hex digits of its URL's SHA-256.
pub fn webhook_key(url: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, url.as_bytes());
    let hex: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    format!("webhook:{}", hex.get(..16).unwrap_or_default())
}

/// A PagerDuty routing key's ledger key: `pagerduty:key:` + the first 16 hex digits of its SHA-256.
pub fn pagerduty_key(routing_key: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, routing_key.as_bytes());
    let hex: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    format!("pagerduty:key:{}", hex.get(..16).unwrap_or_default())
}

impl DeliverySender for NativeSender {
    fn send(
        &self,
        _scope: String,
        row: ClaimedDelivery,
        lease_until: Wall,
    ) -> BoxFuture<'_, Result<SendOutcome, SendError>> {
        Box::pin(async move { self.deliver(&row, lease_until).await })
    }

    /// The 15-minute and 24-hour marks on a firing whose alert is late are not written by this build:
    /// the queue records its outcome all the same.
    fn annotate(&self, _note: DeliveryNote) -> BoxFuture<'_, Result<Annotated, String>> {
        Box::pin(async { Ok(Annotated::NotWritten) })
    }
}
