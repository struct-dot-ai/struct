//! Where alerts go: the destination kinds a monitor's own delivery configs and a notification
//! group's destinations may name, and how a destination of each kind is checked, counted, shown,
//! kept and tested, given to the server with [`crate::App::with_receivers`].
//!
//! Every step of [`Receivers`] has this server's answer as its default, and [`ServerReceivers`]
//! takes them all: alerts go to webhooks, to Slack through notification groups with the bot
//! token each Slack destination holds, and to PagerDuty through notification groups with the
//! Events API v2 routing key each PagerDuty destination holds (connected PagerDuty service IDs
//! remain hosted-only). The hosted service's kinds are named, so a request that names
//! one gets the hosted API's answers to its fields, then is refused (`400 receiver_not_available`),
//! and a group test reports their receivers as not configured.
//!
//! A server that sends to other kinds gives receivers of its own. They list the kinds, stop refusing
//! them, and answer the steps their kinds change, handing every other destination to
//! [`ServerReceivers`]. The core names no kind of theirs. What stays the server's whatever the
//! receivers: the requests' other fields, the receiver limits (20 per group, and 20 per monitor
//! through its delivery configs and groups, each counted with [`Receivers::identities`] once hidden
//! values are put back), a webhook's address resolved at save, how a monitor's delivery config is
//! stored (a webhook's secret under `hmac_secret`), the masking of secrets in refusals (the
//! receivers name their own fields, [`Receivers::secret_fields`]), the test page and message, how
//! many tests run at once and how long each may take, and which monitor deliveries an API key may
//! configure.
//!
//! The OpenAPI document the server serves (`GET /api/openapi.json`, [`crate::openapi`]) is this
//! server's own, built once: it lists the default kinds whatever the receivers. A binary whose
//! receivers list other kinds serves a document of its own, or this one extended, so that its
//! clients see them.

use std::collections::BTreeSet;

use async_trait::async_trait;
use http::StatusCode;
use serde_json::{Map, Value};
use struct_notify::slack::Message;
use struct_notify::Delivery;

use crate::error::ApiError;
use crate::group_tests::{GroupTests, TestReceiver, TestResult};
use crate::routes::{monitors_body, monitors_receivers as rules, notification_group_test};
use crate::store::monitoring::Network;
use crate::validation::Issues;

pub use crate::routes::monitors_receivers::{Destination, Fingerprints};

/// Where a request names destinations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Place {
    /// A monitor's own delivery configs (`deliveryConfigs`).
    Monitor,
    /// A notification group's destinations (`destinations`).
    Group,
}

/// The kinds a monitor's delivery configs may name, as the hosted API lists them.
const MONITOR_KINDS: [&str; 5] = ["slack", "webhook", "email", "mcp_only", "managed_monitors"];
/// The kinds a notification group's destinations may name, as the hosted API lists them.
const GROUP_KINDS: [&str; 5] = ["slack", "webhook", "imessage", "sms", "pagerduty"];

/// Which destination kinds the server sends alerts to, and how a destination of each is checked,
/// counted, shown, kept and tested: each step is asked where the server's rules turn on a
/// destination's kind. Every step's default is this server's answer.
#[async_trait]
pub trait Receivers: Send + Sync + 'static {
    /// The kinds a request may name at `place` (its `type`), in the order a refusal of any other
    /// lists them (`422 literal_error`). Default: the hosted API's, `slack`, `webhook`, `email`,
    /// `mcp_only` and `managed_monitors` for a monitor, `slack`, `webhook`, `imessage`, `sms` and
    /// `pagerduty` for a group. The served OpenAPI document lists only these defaults: a binary
    /// that adds kinds serves or extends its own document (see the module's documentation).
    fn kinds(&self, place: Place) -> Vec<String> {
        let kinds: &[&str] = match place {
            Place::Monitor => &MONITOR_KINDS,
            Place::Group => &GROUP_KINDS,
        };
        kinds.iter().map(|kind| (*kind).to_owned()).collect()
    }

    /// Why a destination of `kind` at `place` is refused once the request's fields are checked;
    /// `None` when the server sends to it. Default: webhooks anywhere, and Slack (with bot token)
    /// and PagerDuty (with Events API v2 routing key) through notification groups; connected
    /// PagerDuty service IDs remain hosted-only, a monitor's own Slack delivery is refused, and
    /// every other kind belongs to the hosted service.
    fn refusal(&self, place: Place, kind: &str) -> Option<ApiError> {
        match (place, kind) {
            (_, "webhook") | (Place::Group, "slack" | "pagerduty") => None,
            (Place::Monitor, "slack") => Some(ApiError::typed(
                StatusCode::BAD_REQUEST,
                "receiver_not_available",
                "A monitor's own Slack delivery has no bot token on this server. Send to Slack \
                 through a notification group, whose Slack destination holds the bot token.",
            )),
            (_, other) => Some(rules::receiver_not_available(other)),
        }
    }

    /// A monitor's delivery config of `kind` checked as the hosted API's `MonitorCreate` checks it:
    /// false when a problem was found, put in `issues`. `body` is the request's, which a problem of
    /// the whole body names; `allowed`: the non-public networks the installation lets webhooks
    /// reach. Default: a Slack channel is named; a webhook's address, secret and headers are text
    /// and the address is one this server may send to; other kinds are not looked into.
    fn check_delivery_config(
        &self,
        issues: &mut Issues,
        body: &Value,
        kind: &str,
        config: &Map<String, Value>,
        allowed: &[Network],
    ) -> bool {
        monitors_body::delivery_config_checked(issues, body, kind, config, allowed)
    }

    /// A group destination's config checked for its kind and put in the form it is stored in, or
    /// the problem the request is refused with (after `destinations[<i>]: `). Default: a Slack
    /// channel and its bot token; a webhook's address, secret and headers, the address one this
    /// server may send to; a PagerDuty destination's manual 32-character hexadecimal routing key,
    /// region (`us`/`eu`), and optional label (or connected `service_id`, refused during
    /// [`Receivers::resolve`]); other kinds as they came.
    fn normalized(
        &self,
        destination: &Destination,
        allowed: &[Network],
    ) -> Result<Destination, String> {
        rules::normalized(destination, allowed)
    }

    /// Whether a checked group destination names its receiver in another form than the one it is
    /// stored in, so the group's receivers are counted after [`Receivers::resolve`] rather than with
    /// the request's fields. Default: a Slack channel given by name or link, not by ID.
    fn unresolved(&self, destination: &Destination) -> bool {
        destination.kind == "slack"
            && !rules::is_slack_channel_id(
                destination
                    .config
                    .get("channel")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            )
    }

    /// A group's checked destinations with each receiver put in the form it is stored in, before
    /// they are counted and saved; `field` names where they came from (`destinations`). Default: a
    /// Slack channel's ID taken from its link, a channel given by name refused, and a hosted-only
    /// connected PagerDuty `service_id` refused (`400 receiver_not_available`).
    async fn resolve(&self, destinations: &mut [Destination], field: &str) -> Result<(), ApiError> {
        rules::resolve_slack_channels(destinations, field)?;
        rules::resolve_pagerduty_destinations(destinations)
    }

    /// A group's destinations once the save's own checks have passed (the kinds, each receiver in
    /// the form it is stored in, the receiver limit, every webhook's address), before they are
    /// stored: a receiver that costs something to set up outside this server is set up here, so
    /// that a save refused for any of those reasons leaves nothing behind. `field` names where
    /// they came from (`destinations`). Default: nothing to set up.
    async fn finish(&self, destinations: &mut [Destination], field: &str) -> Result<(), ApiError> {
        let _ = (destinations, field);
        Ok(())
    }

    /// The receivers one stored destination or delivery config reaches, keyed as the dispatcher
    /// keys them; the receiver limits count the distinct ones once hidden values are put back (a
    /// group is counted again under its guard after [`Receivers::kept`]), a monitor's own delivery
    /// configs with its groups' destinations, or alone when it attaches none. Default: a Slack
    /// channel, a webhook address, a PagerDuty routing key, a phone number, an iMessage recipient,
    /// an email address.
    fn identities(&self, entry: &Value) -> Vec<String> {
        rules::receiver_identities(entry)
    }

    /// Stored destinations or delivery configs as every reader sees them, their secrets hidden;
    /// `fingerprints` tags hidden webhook addresses and PagerDuty routing keys so a save can name
    /// them again. Default: a webhook's secret, header values and address path hidden, a Slack bot
    /// token, and a PagerDuty routing key (`********#<16-hex-tag>`).
    fn shown(&self, fingerprints: &Fingerprints, entries: &[Value]) -> Vec<Value> {
        fingerprints.mask(entries)
    }

    /// A save's destinations or delivery configs with each hidden value put back from `stored`,
    /// what the monitor or group holds now; refused when one matches nothing stored. Default: what
    /// [`Receivers::shown`] hides by default.
    fn kept(
        &self,
        fingerprints: &Fingerprints,
        sent: Vec<Value>,
        stored: &[Value],
    ) -> Result<Vec<Value>, ApiError> {
        fingerprints.restore(sent, stored)
    }

    /// Refuse a hidden value in a new monitor's delivery configs or a new group's destinations:
    /// nothing is stored to put it back from. Default: a hidden webhook value, Slack bot token, or
    /// PagerDuty routing key.
    fn refuse_hidden(&self, entries: &[Value]) -> Result<(), ApiError> {
        rules::refuse_masked(entries)
    }

    /// The receivers a group's stored destination expands into for a test, in order, each with
    /// who it is. Default: a Slack channel, a webhook, a PagerDuty routing-key destination, an
    /// iMessage recipient, and one receiver per number of an SMS destination; other kinds none.
    fn test_receivers(&self, destination: &Value) -> Vec<TestReceiver> {
        notification_group_test::expanded(destination)
    }

    /// Send a group's test to one receiver and say what it came to. `page` is the test page a
    /// webhook or PagerDuty receiver gets, `message` the Slack message. The route runs at most ten
    /// at once, answers in the group's order, and bounds each call by `tests`' `attempt_timeout`
    /// from when it starts: a call still running then is dropped, and its receiver reported as
    /// timed out (`errorCode` `timeout`), named for a kind you add by the first of its config's
    /// `label`, `email`, `user_id` and `chat_id` that is set ([`Receivers::test_receivers`] puts it
    /// there; never a secret). Default: a webhook, a Slack channel, and a manual PagerDuty
    /// destination (paired `info` trigger + resolve with bounded retries) sent to with
    /// `tests.sender`; an SMS, iMessage, or hosted-only PagerDuty service receiver reported as not
    /// configured on this server.
    async fn test(
        &self,
        receiver: &TestReceiver,
        tests: &GroupTests,
        page: &Delivery,
        message: &Message,
    ) -> TestResult {
        notification_group_test::sent(receiver, tests, page, message).await
    }

    /// The config fields whose values are secrets in a destination or delivery config of the kinds
    /// you add. A save's 422 never repeats them, whichever problem refused the body (one of
    /// [`Receivers::check_delivery_config`] or [`Receivers::normalized`] included): where its
    /// problems would repeat what was sent (a monitor's body, as the hosted API's 422s do), each
    /// such value reads as [`crate::validation::MASK`], and its text anywhere else in them too, as
    /// a webhook's signing secret and header values, a Slack bot token, and a PagerDuty routing key
    /// do ([`crate::validation::SECRET_FIELDS`]). A field is hidden wherever a request holds it. An
    /// error you build yourself (from [`Receivers::resolve`] or [`Receivers::kept`], say) is yours
    /// to keep free of them. Default: none besides those.
    fn secret_fields(&self) -> Vec<String> {
        Vec::new()
    }

    /// What a search of the groups (`GET /notification-groups/?query=`) reads of a destination,
    /// given as every reader sees it (`{type, repeatIntervalSeconds, config}`, [`Receivers::shown`]),
    /// so that nothing hidden is searched. Default: a Slack channel, a webhook's host, a PagerDuty
    /// destination's label or service name/ID (never its routing key), an SMS destination's
    /// numbers, an iMessage recipient's label and email, and another kind's `channel`.
    fn searchable(&self, destination: &Value) -> String {
        rules::searchable(destination)
    }
}

/// This server's receivers: every step's default. Receivers of another server hand it the
/// destinations whose kinds they send as this server does.
#[derive(Clone, Copy, Debug, Default)]
pub struct ServerReceivers;

impl Receivers for ServerReceivers {}

/// Distinct receivers a set of stored destinations or delivery configs reaches.
pub(crate) fn receiver_count<'a>(
    receivers: &dyn Receivers,
    entries: impl IntoIterator<Item = &'a Value>,
) -> usize {
    entries
        .into_iter()
        .flat_map(|entry| receivers.identities(entry))
        .collect::<BTreeSet<_>>()
        .len()
}

/// The installation's receivers with the key its hidden webhook addresses are tagged with: what
/// hides destinations' secrets on reads and puts them back on saves.
pub(crate) struct Secrets<'a> {
    pub receivers: &'a dyn Receivers,
    pub fingerprints: Fingerprints,
}

impl Secrets<'_> {
    /// Stored destinations or delivery configs as readers see them ([`Receivers::shown`]).
    pub fn mask(&self, entries: &[Value]) -> Vec<Value> {
        self.receivers.shown(&self.fingerprints, entries)
    }

    /// A save's destinations with their hidden values put back ([`Receivers::kept`]).
    pub fn restore(&self, sent: Vec<Value>, stored: &[Value]) -> Result<Vec<Value>, ApiError> {
        self.receivers.kept(&self.fingerprints, sent, stored)
    }
}
