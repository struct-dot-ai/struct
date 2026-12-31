//! A click on an alert card's mute menu, as Struct's hosted service takes one (its `CardClicks`):
//! Mute (for 1 hour, 4 hours, until tomorrow 9 AM or until the alert recovers) or Unmute, in the
//! card's channel only. The monitor keeps checking, so the card keeps updating and still recovers;
//! what a mute holds back is the card's reminders and "worse" replies in that channel.
//!
//! The menu is offered only by a Slack destination that holds its Slack app's signing secret
//! (`config.signing_secret`), and a click is taken only when that app signed it:
//!
//! - [`CardClicks::answer`] is the interactivity request's answer. With no signing secret on any
//!   Slack destination it answers 404, as if the route weren't there. Otherwise the request must be
//!   signed with one of them ([`struct_notify::slack_signature::verify`]: within five minutes, either
//!   way), else 401 `{"error": "Unauthorized"}`; a body whose `payload` isn't a JSON object is 400
//!   `{"error": "Invalid payload"}`. Anything signed is answered 200 `{"ok": true}` at once, within
//!   Slack's 3 seconds, and a card click is then carried out on its own.
//! - [`CardClicks::click`] acts only on the card the click was made on: the clicked message must be
//!   the card stored on the firing for that channel (`evaluation_details.slack_cards`), and the
//!   channel's destination must hold the secret that signed the click, since whoever holds a Slack
//!   app's credentials could send any button value. The change is the shared card machine's
//!   ([`struct_alerts::cards::CardEvent::Change`]), decided on the card as stored under its lease
//!   and edited in with the destination's bot token.
//! - "Until tomorrow 9 AM" is 9 AM in America/Los_Angeles: the hosted service's zone for a
//!   workspace that has set none, since an installation has no zone setting.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use struct_alerts::cards::{self as machine, CardEvent, Change};
use struct_alerts::render::{CARD_ACTIONS, MUTE_ACTION_ID, UNMUTE_ACTION_ID};
use struct_notify::slack_signature::{self, Refusal};
use struct_ql::json::Json;

use super::cards::{self, Host, Setting, DEFAULT_ZONE};
use super::{list, q, receivers, Destination, NativeSender, Secret};

/// An answer to Slack: its status and its JSON body.
#[derive(Clone, Debug, PartialEq)]
pub struct Answer {
    pub status: u16,
    pub body: serde_json::Value,
}

impl Answer {
    fn new(status: u16, body: serde_json::Value) -> Answer {
        Answer { status, body }
    }
}

/// A click the answer left to be carried out after it: the payload, and the secret it was signed
/// with.
#[derive(Clone, Debug)]
pub struct Click {
    pub payload: serde_json::Value,
    pub secret: Secret,
}

/// The mute menu's clicks, taken with the delivery queue's sender.
#[derive(Clone)]
pub struct CardClicks {
    sender: Arc<NativeSender>,
}

impl CardClicks {
    pub fn new(sender: Arc<NativeSender>) -> CardClicks {
        CardClicks { sender }
    }

    /// The answer to one interactivity request (its two signature headers as sent, its body), at
    /// `now` in seconds since the epoch, and the card click to carry out after it, if it is one.
    pub async fn answer(
        &self,
        signature: Option<&str>,
        timestamp: Option<&str>,
        body: &[u8],
        now: f64,
    ) -> (Answer, Option<Click>) {
        let secrets = match self.signing_secrets().await {
            Ok(secrets) => secrets,
            Err(error) => {
                tracing::warn!(
                    "Slack's click wasn't checked: the signing secrets weren't read: {error}"
                );
                return (
                    Answer::new(503, serde_json::json!({"error": "Unavailable"})),
                    None,
                );
            }
        };
        if secrets.is_empty() {
            return (
                Answer::new(404, serde_json::json!({"error": "Not Found"})),
                None,
            );
        }
        let mut refusal = Refusal::Mismatch;
        let mut signed = None;
        for secret in secrets {
            match slack_signature::verify(signature, timestamp, body, &secret, now) {
                Ok(()) => {
                    signed = Some(secret);
                    break;
                }
                Err(why) => refusal = why,
            }
        }
        let Some(secret) = signed else {
            tracing::warn!("{}", refusal.describe());
            return (
                Answer::new(401, serde_json::json!({"error": "Unauthorized"})),
                None,
            );
        };
        let Some(payload) = interactivity_payload(body) else {
            tracing::error!("Slack interactivity webhook received invalid payload");
            return (
                Answer::new(400, serde_json::json!({"error": "Invalid payload"})),
                None,
            );
        };
        let ok = Answer::new(200, serde_json::json!({"ok": true}));
        let present = |path: [&str; 2]| {
            payload
                .get(path[0])
                .and_then(|part| part.get(path[1]))
                .and_then(serde_json::Value::as_str)
                .is_some_and(|text| !text.is_empty())
        };
        if is_card_click(&payload)
            && present(["team", "id"])
            && present(["channel", "id"])
            && present(["user", "id"])
        {
            return (ok, Some(Click { payload, secret }));
        }
        (ok, None)
    }

    /// Every signing secret a Slack destination holds now (a notification group's or a monitor's
    /// own, deleted ones included), each once, as its receiver reads it.
    pub async fn signing_secrets(&self) -> Result<Vec<Secret>, String> {
        let s = &self.sender.schema;
        let sql = format!(
            "SELECT destinations AS entries FROM {s}.notification_groups \
             UNION ALL SELECT delivery_configs FROM {s}.monitors"
        );
        let until = Utc::now() + TimeDelta::seconds(5);
        let mut tx = self.sender.begin_until(until).await?;
        let rows = q(&sql).fetch_all(&mut *tx).await;
        let _ = tx.rollback().await;
        let mut found = BTreeSet::new();
        for row in rows.map_err(|e| e.to_string())? {
            let entries: serde_json::Value =
                sqlx::Row::try_get(&row, "entries").map_err(|e| e.to_string())?;
            for receiver in receivers(&list(&entries)) {
                if let Destination::Slack(slack) = receiver.destination {
                    if let Some(secret) = slack.signing_secret.filter(|s| !s.is_empty()) {
                        found.insert(secret.expose().to_string());
                    }
                }
            }
        }
        Ok(found.into_iter().map(Secret::new).collect())
    }

    /// Carry out one Mute or Unmute click signed with `secret`, logged with what it came to:
    /// `muted`, `unmuted`, or why nothing changed.
    pub async fn click(&self, click: &Click) -> &'static str {
        let outcome = self.act(&click.payload, &click.secret).await;
        tracing::info!(outcome, "Standard alert card click: {outcome}");
        outcome
    }

    async fn act(&self, payload: &serde_json::Value, secret: &Secret) -> &'static str {
        let action = payload
            .get("actions")
            .and_then(serde_json::Value::as_array)
            .and_then(|actions| actions.first())
            .filter(|action| action.is_object())
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let value = button_value(&action);
        let text = |value: Option<&serde_json::Value>| {
            value
                .and_then(serde_json::Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        };
        let firing_id = value.get("f").and_then(serde_json::Value::as_str);
        let channel_id = text(payload.get("channel").and_then(|c| c.get("id")));
        let message_ts = text(payload.get("container").and_then(|c| c.get("message_ts")))
            .or_else(|| text(payload.get("message").and_then(|m| m.get("ts"))));
        let user_id = text(payload.get("user").and_then(|u| u.get("id")));
        let (Some(firing_id), Some(channel_id), Some(message_ts)) =
            (firing_id, channel_id, message_ts)
        else {
            return "malformed";
        };
        let now = (self.sender.clock)();
        let until = Utc::now() + TimeDelta::milliseconds((machine::LEASE_SECONDS * 1000.0) as i64);
        let read = match self.sender.click_read(firing_id, until).await {
            Ok(Some(read)) => read,
            Ok(None) => return "no_firing",
            Err(error) => {
                tracing::warn!(firing = %firing_id, "the clicked card's firing wasn't read: {error}");
                return "failed";
            }
        };
        let Some(channel) = card_channel(
            &read.card.firing.evaluation_details,
            &channel_id,
            &message_ts,
        ) else {
            tracing::warn!(firing = %firing_id, "standard card click on a message that isn't the firing's card");
            return "not_this_card";
        };
        let receivers = receivers(&read.entries);
        let token = receivers
            .iter()
            .find_map(|receiver| match &receiver.destination {
                Destination::Slack(slack)
                    if slack.channel.trim() == channel
                        && slack.signing_secret.as_ref() == Some(secret) =>
                {
                    Some(slack.token.clone())
                }
                _ => None,
            });
        let Some(token) = token else {
            tracing::warn!(firing = %firing_id, "standard card click from another Slack app's channel ignored");
            return "channel_refused";
        };
        let unmute =
            action.get("action_id").and_then(serde_json::Value::as_str) == Some(UNMUTE_ACTION_ID);
        let change = if unmute {
            Change::Unmute
        } else {
            Change::Mute {
                choice: value
                    .get("m")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                zone: DEFAULT_ZONE.to_string(),
                by: user_id,
            }
        };
        let facts = self.sender.card_facts(&read.card, until).await;
        let facts = self.sender.with_units(facts, Duration::MAX).await;
        let setting = Setting {
            now,
            site: self.sender.web_url.as_deref().unwrap_or(""),
            parser: &self.sender.parser,
        };
        let host = Host {
            sender: &self.sender,
            until,
            token,
            mutes: true,
        };
        let start = CardEvent::Change {
            channel: channel.clone(),
            change,
        };
        let per_send = self.sender.notifier.limits().per_send;
        let ended =
            match tokio::time::timeout(per_send, host.operate(start, &facts, &setting)).await {
                Ok(ended) => ended,
                Err(_) => return "failed",
            };
        match (&ended.outcome, &ended.failure) {
            (Some(machine::Outcome::Changed(_)), _) if unmute => "unmuted",
            (Some(machine::Outcome::Changed(_)), _) => "muted",
            (Some(machine::Outcome::Kept(why)), _) => why,
            (Some(machine::Outcome::Busy), _) => "busy",
            _ => "failed",
        }
    }
}

/// Whether `payload` is a click on the card's Mute or Unmute (Python's `is_card_click`).
pub fn is_card_click(payload: &serde_json::Value) -> bool {
    if payload.get("type").and_then(serde_json::Value::as_str) != Some("block_actions") {
        return false;
    }
    payload
        .get("actions")
        .and_then(serde_json::Value::as_array)
        .and_then(|actions| actions.first())
        .and_then(|action| action.get("action_id"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|id| CARD_ACTIONS.contains(&id))
}

/// What a clicked button carries: the menu's chosen option's value for Mute, the button's for
/// Unmute, read as a JSON object (anything else reads as an empty one).
fn button_value(action: &serde_json::Value) -> serde_json::Map<String, serde_json::Value> {
    let raw = if action.get("action_id").and_then(serde_json::Value::as_str) == Some(MUTE_ACTION_ID)
    {
        action
            .get("selected_option")
            .and_then(|selected| selected.get("value"))
    } else {
        action.get("value")
    };
    raw.and_then(serde_json::Value::as_str)
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

/// The channel key of the firing's card that is the clicked message: the card stored for a channel
/// whose `channel_id` and `ts` are the click's.
fn card_channel(details: &Json, channel_id: &str, message_ts: &str) -> Option<String> {
    let Some(Json::Object(cards)) = details.get("slack_cards") else {
        return None;
    };
    cards.iter().find_map(|(key, state)| {
        (state.get("ts").and_then(Json::as_str) == Some(message_ts)
            && state.get("channel_id").and_then(Json::as_str) == Some(channel_id))
        .then(|| key.clone())
    })
}

/// The JSON object an interactivity request carries in its form's `payload` field, as Slack sends
/// it; `None` when there is none or it isn't one.
pub fn interactivity_payload(body: &[u8]) -> Option<serde_json::Value> {
    let form = String::from_utf8_lossy(body);
    let payload = form
        .split('&')
        .filter_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            (form_decode(name) == "payload" && !value.is_empty()).then(|| form_decode(value))
        })
        .next()?;
    serde_json::from_str::<serde_json::Value>(&payload)
        .ok()
        .filter(serde_json::Value::is_object)
}

/// A form field decoded as Python's `parse_qs` decodes it: `+` is a space and `%XX` a byte, the
/// bytes read as UTF-8.
fn form_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let hex = |byte: u8| (byte as char).to_digit(16).map(|digit| digit as u8);
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'+' => out.push(b' '),
            b'%' if at + 2 < bytes.len() => match (hex(bytes[at + 1]), hex(bytes[at + 2])) {
                (Some(high), Some(low)) => {
                    out.push(high << 4 | low);
                    at += 3;
                    continue;
                }
                _ => out.push(b'%'),
            },
            byte => out.push(byte),
        }
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What a click reads of the clicked card's firing: the monitor and firing as a card reads them,
/// and the destinations its receivers are read from.
pub(super) struct ClickRead {
    pub card: cards::CardRead,
    pub entries: Vec<serde_json::Value>,
}

impl NativeSender {
    /// The firing `firing_id` and its monitor, deleted or not, as a click reads them; `None` when
    /// there is no such firing.
    pub(super) async fn click_read(
        &self,
        firing_id: &str,
        until: DateTime<Utc>,
    ) -> Result<Option<ClickRead>, String> {
        let s = &self.schema;
        let sql = format!(
            "SELECT m.id AS monitor_id, m.name, m.severity, m.delivery_configs, m.notification_group_ids, \
             f.id AS firing_id, f.state, f.started_at, f.ended_at, f.query_value, \
             m.source_type, m.source_config::text AS source_config_text, m.evaluation_window_seconds, \
             m.cadence_seconds, m.for_seconds, m.no_data_threshold_seconds, m.threshold::text AS threshold_text, \
             m.group_by_keys::text AS group_by_keys_text, m.last_evaluated_at, \
             f.evaluation_details::text AS details, f.group_dimensions::text AS grouped \
             FROM {s}.monitor_firings AS f JOIN {s}.monitors AS m ON m.id = f.monitor_id WHERE f.id = $1"
        );
        let mut tx = self.begin_until(until).await?;
        let found = q(&sql).bind(firing_id).fetch_optional(&mut *tx).await;
        let _ = tx.rollback().await;
        let Some(row) = found.map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let (firing, unreadable) =
            cards::card_firing(&row, "firing_id").map_err(|e| e.to_string())?;
        if let Some(why) = unreadable {
            return Err(why);
        }
        let monitor = cards::card_monitor(&row).map_err(|e| e.to_string())?;
        let configs: serde_json::Value =
            sqlx::Row::try_get(&row, "delivery_configs").map_err(|e| e.to_string())?;
        let groups: Vec<String> =
            sqlx::Row::try_get::<serde_json::Value, _>(&row, "notification_group_ids")
                .map_err(|e| e.to_string())?
                .as_array()
                .map(|ids| {
                    ids.iter()
                        .filter_map(|id| id.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
        let mut entries = list(&configs);
        for group in self.group_destinations(&groups, until).await? {
            entries.extend(list(&group));
        }
        Ok(Some(ClickRead {
            card: cards::CardRead {
                monitor,
                firing,
                unreadable: None,
            },
            entries,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_card_click_is_a_block_action_on_mute_or_unmute() {
        let click = |kind: &str, id: &str| serde_json::json!({"type": kind, "actions": [{"action_id": id}]});
        assert!(is_card_click(&click("block_actions", MUTE_ACTION_ID)));
        assert!(is_card_click(&click("block_actions", UNMUTE_ACTION_ID)));
        assert!(!is_card_click(&click("block_actions", "struct_alert_open")));
        assert!(!is_card_click(&click("view_submission", MUTE_ACTION_ID)));
        assert!(!is_card_click(
            &serde_json::json!({"type": "block_actions", "actions": []})
        ));
    }

    #[test]
    fn mute_reads_the_chosen_option_and_unmute_the_button() {
        let mute = serde_json::json!({
            "action_id": MUTE_ACTION_ID,
            "value": "{\"f\":\"wrong\"}",
            "selected_option": {"value": "{\"f\":\"firing-1\",\"m\":\"4h\"}"},
        });
        assert_eq!(button_value(&mute).get("m"), Some(&serde_json::json!("4h")));
        let unmute =
            serde_json::json!({"action_id": UNMUTE_ACTION_ID, "value": "{\"f\":\"firing-1\"}"});
        assert_eq!(
            button_value(&unmute).get("f"),
            Some(&serde_json::json!("firing-1"))
        );
        for bad in ["[1]", "not json", ""] {
            let action = serde_json::json!({"action_id": UNMUTE_ACTION_ID, "value": bad});
            assert!(button_value(&action).is_empty(), "{bad}");
        }
    }

    #[test]
    fn the_payload_field_is_read_from_the_form_as_slack_sends_it() {
        let body = b"payload=%7B%22type%22%3A%22block_actions%22%2C%22text%22%3A%22a+b%25%22%7D";
        assert_eq!(
            interactivity_payload(body),
            Some(serde_json::json!({"type": "block_actions", "text": "a b%"}))
        );
        assert_eq!(interactivity_payload(b"payload=%5B1%5D"), None);
        assert_eq!(interactivity_payload(b"other=%7B%7D"), None);
        assert_eq!(interactivity_payload(b"payload="), None);
        assert_eq!(interactivity_payload(b""), None);
    }

    #[test]
    fn the_clicked_card_is_the_one_stored_with_its_channel_and_ts() {
        let details = Json::parse(
            r##"{"slack_cards": {"C1": {"ts": "1.1", "channel_id": "C1"}, "#ops": {"ts": "2.2", "channel_id": "C2"}}}"##,
        )
        .unwrap();
        assert_eq!(card_channel(&details, "C2", "2.2").as_deref(), Some("#ops"));
        assert_eq!(card_channel(&details, "C1", "2.2"), None);
        assert_eq!(card_channel(&details, "C3", "1.1"), None);
        assert_eq!(card_channel(&Json::Null, "C1", "1.1"), None);
    }
}
