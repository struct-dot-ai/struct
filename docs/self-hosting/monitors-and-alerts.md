---
title: "Monitors and alerts"
description: "Set up monitors, notification groups, webhooks, Slack and PagerDuty."
---

A monitor checks a condition on your telemetry, again and again. When the condition becomes true,
the monitor **fires**: Struct sends an alert. When the condition is false again, the firing ends
and Struct sends an **all-clear**.

Struct sends alerts to three kinds of receivers:

- **Webhooks**: an HTTPS `POST` of JSON, signed, to an address you choose.
- **Slack**: a message in a channel, posted by your own Slack app: an alert card that follows the
  firing until it ends, or a plain message (see [Slack](#slack)).
- **PagerDuty**: an Events API v2 `trigger` on firing and `resolve` on all-clear, using your PagerDuty Events API v2 routing key.

You list receivers in a **notification group**, and attach groups to monitors. The examples on this
page use the administrator key. An API key with `monitors:write` can make and change monitors, one
with `monitors:read` can read monitors and their firings and preview conditions, and one with
`telemetry:read` can read the condition guide. Everything else here needs the administrator key:
notification groups, silences and deleting monitors (see [Keys](keys.md#api-keys)).

## 1. Make a notification group

```bash
cat > group.json <<'EOF'
{"name": "On call",
 "destinations": [
   {"type": "webhook",
    "config": {"url": "https://hooks.example.com/struct",
               "hmacSecret": "a-long-random-secret"}},
   {"type": "slack",
    "config": {"channel": "C0123ABCDE", "botToken": "xoxb-your-bot-token"}},
   {"type": "pagerduty",
    "config": {"routingKey": "0123456789abcdef0123456789abcdef",
               "region": "us",
               "label": "Payments On-Call"}}
 ]}
EOF
GROUP_ID=$(curl -s -X POST $STRUCT_URL/api/notification-groups/ \
  -H "Authorization: Bearer $ADMIN_KEY" \
  -H 'Content-Type: application/json' \
  --data-binary @group.json | jq -r .id)
echo "$GROUP_ID"
```

A group holds 1 to 20 destinations. Struct never shows a secret again: reads show the webhook's
secret, its headers' values and its path, the Slack token, and the PagerDuty routing key as
`********` (with a fingerprint tag on webhook URLs and PagerDuty routing keys so edits can keep
them unchanged).

An AI agent can make groups and monitors through the [MCP server](mcp.md). A token, signing secret,
`Authorization` header or routing key it gives in a tool call reaches its model provider: see
[Secrets in tool calls](mcp.md#secrets-in-tool-calls).

### Webhook destinations

| Field | Meaning |
|---|---|
| `url` | Required. An `https://` address. Plain `http://` is refused, with the answer below |
| `hmacSecret` | Optional. With it, Struct signs every alert (see [Check the signature](#check-the-signature)) |
| `headers` | Optional. Headers of your own to send, such as `{"X-Team": "payments"}` or `{"Authorization": "Bearer <token>"}`, for a receiver that wants a key. A header named `X-Struct-Signature`, `Content-Type`, `Content-Length` or `Host` is refused with `422` and a message that names it |

By default, Struct sends only to public internet addresses, checked when you save the group and
again at each send. For a receiver inside your own network, list its network in
`STRUCT_WEBHOOK_ALLOWED_NETWORKS`, such as `10.0.0.0/8`. If its certificate comes from your own
certificate authority, give Struct that authority's certificate in a file named by
`STRUCT_WEBHOOK_CA_FILE` (mount the file into the container). See [Settings](settings.md#alerts).

A group with a webhook destination whose address or headers Struct will not send to is refused
with `422` and this body. It names neither the destination nor the reason, so that it never
repeats an address or a secret:

```json
{"detail": [{"loc": ["body", "destinations"], "msg": "Invalid value.", "type": "value_error"}]}
```

Check each webhook destination for what Struct refuses this way:

- An `http://` address.
- An IP address that is not on the public internet, such as `10.1.2.3` or `[::ffff:10.0.0.7]`,
  unless its network is in `STRUCT_WEBHOOK_ALLOWED_NETWORKS`.
- `localhost`, whatever `STRUCT_WEBHOOK_ALLOWED_NETWORKS` lists.
- A host name in square brackets, such as `https://[hooks.example.com]/hook`.
- A header whose value is not text, such as `{"X-Token": 5}`.

A host name is looked up when you save the group. One that resolves to an address not on the
public internet, outside `STRUCT_WEBHOOK_ALLOWED_NETWORKS`, or one that does not resolve, is
refused with `400` and a message that names the host:

```json
{"detail": "destinations webhook URL rejected: webhook URL host 'hooks.internal.example' resolves to non-public IP 192.168.1.10 (private)"}
```

### Slack destinations

Struct posts to Slack with your own Slack app:

1. Make a Slack app, give its bot the `chat:write` scope, and install it. Copy its bot token, which
   starts with `xoxb-`. `chat:write` is the only scope Struct needs: with it, the app posts alerts
   and edits the alert cards it posted (`chat.postMessage` and `chat.update`). Slack refuses a token
   without it with `missing_scope`, and Struct does not try that alert again. Add the `files:write`
   and `files:read` scopes too for the alert card's chart: with them, the app uploads the chart as a
   file it shares in no channel and shows it in the card. Without them, the card has no chart and
   is otherwise the same; Struct logs that once.
2. Invite the app to the channel: in the channel, type `/invite @<your app's name>`.
3. Find the channel's ID: it starts with `C` (or `G`), and the channel's details show it at the
   bottom. A link to the channel works too, such as `https://x.slack.com/archives/C0123ABCDE`.
   A channel name such as `#alerts` is refused, because this release does not look names up.
4. Put the token in the destination's `botToken`. The group's test (below) and every alert are
   posted with it, so a test that reaches the channel shows that alerts will reach it too. Each
   destination holds its own token, so destinations can post as different Slack apps; but an alert
   card is edited with the token too, and only the Slack app that posted a message can edit it
   (see below).

With the `struct` command-line client, signed in to your server with a
[self-hosted profile](quick-start.md#optional-cli-access) named `local`, flags add the channels and
give them the token from a file, so it never appears on the command line:

```bash
struct --profile local notification-groups create --name "On call" --channel C0123ABCDE \
  --slack-bot-token-file ~/slack-bot-token
struct --profile local notification-groups update "$GROUP_ID" --add-channel C0456FGHIJ \
  --slack-bot-token-file ~/slack-bot-token
struct --profile local notification-groups test "$GROUP_ID"
```

`--slack-bot-token-file -` reads the token from standard input. Without the option, the client
reads it from `STRUCT_CLI_SLACK_BOT_TOKEN` in its own environment; the server never reads that
variable. One command gives every channel it adds the same token: for channels with different
tokens, give the group's JSON with `--file`, each token in its destination's `botToken`. An update
that adds or removes channels keeps the stored tokens of the channels it keeps, and the test shows
Slack's reason for a channel or token it refuses.

A channel gets one post for each alert, however many destinations name it. When the destinations
that name one channel hold different tokens, the alert is posted with the first of them: the
monitor's groups are read by name, then each group's destinations in order. The alert's reminders
reply in the thread its first post began, and so does a plain message's all-clear, even when a
token is replaced or a group renamed in between. An alert card is edited and closed with the token
the channel takes now, and Slack lets only the app that posted a message edit it: if that token
belongs to another Slack app (a replaced token, or a renamed group that puts another destination
first), Slack refuses each edit with `cant_update_message`, Struct tries it again for 24 hours and
then gives up, and the card stays as it last read, also after the firing ends.

Slack works only through notification groups. A monitor's own `deliveryConfigs` take webhooks only.

#### Muting an alert card from Slack

A Slack destination that holds its Slack app's signing secret offers the alert card's `⋯` menu, as
Struct's hosted service does: mute the card for 1 hour, for 4 hours, until tomorrow 9 AM or until
it recovers, and unmute it. Tomorrow 9 AM is Pacific time (`America/Los_Angeles`), as in Struct's
hosted service for a workspace that has set no time zone; this release has no time zone setting.
A mute is for the card's channel only. The monitor keeps checking, so the card is still edited and
still closes on its all-clear; the mute holds back its reminder and "worse" replies in that
channel. The muted card shows `🔕 until …` and an **Unmute** button. When a timed mute ends while
the alert still fires, the card's next change replies in its thread:
`🔔 Mute ended, still firing: …`.

To offer the menu:

1. In the Slack app's settings, under **Basic Information**, copy the app's **Signing Secret** and
   put it in the destination's `signingSecret`, beside its `botToken`, in the group's JSON. Reads
   show it as `********`, as they show the token, and an update that sends `********` back keeps
   the stored value.
2. Under **Interactivity & Shortcuts**, turn interactivity on and set the Request URL to
   `https://<your server>/webhook/slack/interactivity`. Slack must be able to reach it. The
   route is on `STRUCT_PORT` of the server that runs the evaluator (the `all` role, the default, or
   `evaluator`).

Struct takes a click only when it is signed with the signing secret of a Slack destination, within
five minutes, and only on the card stored for that destination's channel. Until a Slack destination
holds a signing secret, the route answers `404`. A destination without one gets the card without
the menu, and a card posted before its destination had one shows the menu from its next change.

### PagerDuty destinations

Struct sends PagerDuty alerts using Events API v2 (`https://events.pagerduty.com/v2/enqueue` for
`us`, or `https://events.eu.pagerduty.com/v2/enqueue` for `eu`):

| Field | Meaning |
|---|---|
| `routingKey` | Required. Your 32-character hexadecimal PagerDuty Events API v2 integration or routing key |
| `region` | Optional. `us` (default) or `eu` |
| `label` | Optional. Display label shown in test results and group search (at most 128 characters) |

Every firing carries `dedup_key = struct:firing:<firing_id>`: firings and reminders send
`event_action: "trigger"`, and all-clears send `event_action: "resolve"` with the same `dedup_key`
so PagerDuty resolves the matching incident automatically. Group tests and breaches that recovered
before delivery send an `info`-severity `trigger` immediately followed by `resolve`.

PagerDuty works only through notification groups.

## 2. Test the group

```bash
curl -s -X POST $STRUCT_URL/api/notification-groups/$GROUP_ID/test \
  -H "Authorization: Bearer $ADMIN_KEY" | jq .
```

Each receiver gets one test message, and the answer says how each went. Two destinations with the
same webhook URL, the same Slack channel or the same PagerDuty routing key count as one receiver,
tested with the first of them, as alerts are posted:

```json
{
  "groupId": "e045a7ff-ccc5-4cdb-9700-24035846b19e",
  "groupName": "On call",
  "ok": true,
  "results": [
    {"type": "webhook", "target": "hooks.example.com", "ok": true, "error": null, "errorCode": null},
    {"type": "slack", "target": "C0123ABCDE", "ok": true, "error": null, "errorCode": null},
    {"type": "pagerduty", "target": "Payments On-Call", "ok": true, "error": null, "errorCode": null}
  ]
}
```

## 3. Make a monitor

This monitor fires when the service `checkout` has more than 5 failed spans in one minute:

```bash
cat > monitor.json <<EOF
{"name": "Checkout errors",
 "severity": "critical",
 "sourceType": "condition",
 "sourceConfig": {"condition": {
   "version": "struct-condition/1",
   "kind": "monitor",
   "window": "1m",
   "cadence": "1m",
   "queries": [{"name": "errors", "signal": "traces", "aggregation": "count()",
                "filter": "service.name = 'checkout' AND status = 'error'"}],
   "detect": {"kind": "threshold", "on": "errors", "op": ">", "value": 5},
   "presentation": {"headline": "checkout had {value} failed spans in a minute",
                    "subject": "checkout"}
 }},
 "notificationGroupIds": ["$GROUP_ID"]}
EOF
MONITOR_ID=$(curl -s -X POST $STRUCT_URL/api/monitors/ \
  -H "Authorization: Bearer $ADMIN_KEY" \
  -H 'Content-Type: application/json' \
  --data-binary @monitor.json | jq -r .id)
echo "$MONITOR_ID"
```

- `window` is how far back each check looks. `cadence` is how often it checks: `1m`, `5m`, `15m`,
  `1h`, `2h` or `6h`.
- `queries` say what to count, and `detect` when to fire. `op` is one of `>`, `>=`, `<`, `<=`, `==`
  and `!=`.
- `severity` is `info`, `warning` (the default) or `critical`.
- `presentation` says in words what an alert of this monitor means. A new condition monitor needs
  one: Struct refuses a monitor without it with `400`, the code `presentation_required` and a
  `suggestedPresentation` you can use as it is. Changing a monitor saved without one doesn't need
  one.
  - `headline` is a sentence with the live value. `{value}` is the value `detect` compares, with
    its unit; `{errors}` is the value of the query or formula of that name; `{group.<key>}` is a
    group's value of a `groupBy` key. Write `{{` and `}}` for literal braces.
  - Optional: `resolvedHeadline` (the sentence once it has cleared), `detail` (a supporting fact,
    such as `"{A} of {B} requests"`), `note` (a line for whoever answers it, such as a runbook
    step), `links` (up to three `{"label": ..., "url": ...}`), `groupNoun` (what one group is,
    such as `route`) and `subject` (what the monitor watches, in plain words).
  - For a `detect` of `all` or `any`, `headlines` gives a sentence for each leaf instead, by its
    `on`.
  - Slack alerts use the presentation, as Struct's hosted service's do: the alert card's sentence
    is the `headline`, and its `detail`, `note` and `links` are shown on it (see [Slack](#slack)).
    Webhook alerts, and the Slack alerts that are still the plain message, are written from the
    monitor's name, description and threshold.

Before it saves a monitor that is enabled, Struct runs its query once. A condition it cannot run is
refused with the reason. A monitor made with `"enabled": false` is checked this way when you
enable it. The full condition language, with more examples, is served by Struct itself:

```bash
curl -s $STRUCT_URL/api/telemetry/guide -H "Authorization: Bearer $ADMIN_KEY" | jq -r .guide
```

The guide is the one Struct's hosted service serves, in this release's words: it names this
release's routes, such as `POST /api/telemetry/query` and `GET /api/telemetry/describe`, and says
where this release lacks something, such as deployments and an anomaly condition's preview. See also
[Queries](limits.md#queries).

To see how often a condition would have fired over recent data, before you save it, send the same
`sourceType` and `sourceConfig` to `POST /api/monitors/preview`.

### Named sets

The condition language can test a field against a named set, a list of values that the service
supplies: `gen_ai.request.model IN catalog('deprecated_models')`, or `NOT IN catalog(...)`. The
language knows one, `deprecated_models`, the AI models whose providers have announced a date to
retire them. Struct's hosted service supplies its members. This release holds the members of no
named set, and does not offer the hosted service's `deprecated_model_usage` monitor template or
preset. A condition that reads a named set is read, but not run:

- A query or chart that reads it, and `POST /api/telemetry/metric-labels` with such a filter, answer
  `501` with the code `not_built_yet`:
  `reading the named set deprecated_models: this build holds no members for it`.
- A monitor whose first query reads it is not saved, updated or previewed. The answer is `400` with
  the code `invalid_condition`: `Struct can't check this monitor yet: its check stopped on something
  Struct doesn't handle yet (the members of named set 'deprecated_models' weren't supplied); write
  the condition without it`. When a later query reads it, the answer is `501` with the code
  `not_built_yet`.
- A monitor saved before with such a condition, or with the `deprecated_model_usage` template, keeps
  its row, and each of its checks fails, saying that the members of the named set weren't supplied.
- A name that is not a named set is refused: `unknown named set 'nope'; this build holds no named
  sets`.

## When alerts arrive

Telemetry can arrive late, so Struct waits before it checks a moment in time: 120 seconds by
default (`STRUCT_EVALUATOR_ASSUMED_LAG_SECONDS`), and 30 seconds more. With the monitor above:

| Time | What happened |
|---|---|
| 02:43:11 | The service starts to fail: 6 failed spans every 5 seconds |
| 02:43:35 | The minute that ends here holds 30 failed spans |
| 02:46:05 | Struct checks that minute and sends the alert |
| 02:46:17 | The failures stop |
| 02:47:35 | The first minute with no failures ends |
| 02:50:05 | Struct checks it and sends the all-clear |

A lower `STRUCT_EVALUATOR_ASSUMED_LAG_SECONDS` gives faster alerts, but a check may then miss
telemetry that arrives late, and fire or clear on numbers that are too low.

With your own Kafka, telemetry can wait there longer than this, for example while ClickHouse is
down. Struct does not read how far behind the collectors are: it waits the same fixed time, so the
same can happen.

If Struct was down, it checks the moments it missed when it starts again, for up to 24 hours back.

## What a firing looks like

### Webhook

Struct `POST`s JSON to the URL, with these headers:

```text
Content-Type: application/json; charset=utf-8
User-Agent: Struct-Monitors/1.0
X-Struct-Signature: sha256=9fb39e60427fdf931b013fef36a4fd0534826b6a2d88018cc92a369638981cb0
```

and your own `headers`. The body follows the format of Prometheus Alertmanager's webhook (version
4), with one alert and the fields below:

```json
{
  "alerts": [
    {
      "annotations": {
        "description": "Checkout errors [firing]",
        "summary": "Checkout errors [firing]",
        "threshold": "> 5",
        "value": "30"
      },
      "endsAt": "0001-01-01T00:00:00Z",
      "fingerprint": "8e6a5c600401213c039e5029ad0ae061",
      "generatorURL": "",
      "labels": {
        "alertname": "Checkout errors",
        "monitor_id": "65e32efa-23b8-451f-bcf4-b41b744f38e4",
        "monitor_name": "Checkout errors",
        "severity": "critical",
        "state": "firing"
      },
      "startsAt": "2026-12-07T02:43:35Z",
      "status": "firing"
    }
  ],
  "groupKey": "8e6a5c600401213c039e5029ad0ae061",
  "status": "firing",
  "version": "4"
}
```

### Slack

A firing of a condition monitor whose `detect` is one threshold, like the monitor above, gets an
**alert card**, and so does a firing of a monitor made from a template, whose card names its
template (`*LLM latency is 5.8*`). The card is one message at the top of the channel, which Struct
edits when the firing's reminders come round and closes in place on its all-clear. It is the card
Struct's hosted service posts, without its `⋯` menu unless the channel's destination holds its
Slack app's signing secret (see [Muting an alert card from Slack](#muting-an-alert-card-from-slack)):

- A first line with the severity and the monitor's name: `Critical · *Checkout errors*`.
- A bar in the severity's colour (red for `critical`, yellow for `warning`, blue for `info`). In
  it, the `headline` in bold, with the value at its worst so far:
  `*checkout had 30 failed spans in a minute*`. Under it, a small line with when the firing started
  (each reader sees their own time), the limit, and the `detail` or else the window it counts over:
  `since 2:43 AM · limit 5 · last 1 min`; once the value is back from its worst, the line starts
  with the value now, such as `now 12 · since 2:43 AM · …`. Then the `note`, on a line of its own.
- A chart of the monitor's value with its limit and when it fired, when the Slack app has the
  `files:write` and `files:read` scopes (see [Slack destinations](#slack-destinations)). It covers
  at least the last hour and reaches back to when the firing started, at most 24 hours, in at
  most 30 points. Struct draws it in the font `STRUCT_SLACK_CHART_FONT` names, which the image
  installs, uploads it as a file shared in no channel, and edits it into the card once Slack can
  show it, within 10 seconds of the post. A chart that misses that is tried again at the next
  checks, three times in all, and then every 30 minutes; while the firing lasts, the chart is
  redrawn every 30 minutes.
- A button for each of the `links`, and **Open in Struct** when `STRUCT_WEB_URL` is set.

Notifications show its text: `Critical · Checkout errors: checkout had 30 failed spans in a minute`.

While the firing lasts, the card changes only when a reminder of the firing comes round or its
chart is added or redrawn, as in Struct's hosted service:

- Struct offers a reminder once the shortest reminder interval among the monitor's receivers has
  passed, and a notification group counts as 4 hours there. So for a monitor whose receivers are
  all notification groups, the card stays as it was posted for the first 4 hours: no edit and no
  reply. A webhook in the monitor's own `deliveryConfigs` with a shorter `repeatIntervalSeconds`
  brings the reminders, and the card's edits, sooner.
- At each reminder, the card is edited when what it shows has changed. Its thread gets a reply
  only when the channel's destination has a `repeatIntervalSeconds` and that much time has passed
  since its last message, at most three times: `⏰ Still firing after 4 h · now 30`.
- A destination without `repeatIntervalSeconds` (the default, from the API and from the `struct`
  client) gets no reminder replies. Its card is still edited at each reminder offered, and since
  no reply moves the reminder's clock, once the first 4 hours have passed that is every check.
- When the value is twice as far past the limit as when the card opened (or at its last such
  reply), the edit comes with a reply in the card's thread that shows in the channel too, at most
  once an hour: `⬆️ *Worse:* 60 now, up from 30 when it opened`.
- The all-clear edits the card in place: the small line says when it recovered and after how
  long, and the sentence becomes the `resolvedHeadline` when there is one. A firing that ends
  because its monitor was deleted or disabled is the exception: its card stays as it last read,
  still firing.

A monitor with a `groupBy` gets one card in each channel for all its groups, as in Struct's hosted
service. The first group to fire posts it, and it reads as above. A group that fires while the card
is open joins it instead of posting a card of its own: the card then counts the groups over the
limit and names the worst one with its value (`*2 of 3 shop services are over the limit*`,
`worst checkout 10`). The card closes in place when the last of its groups recovers, and a group
that fires after that posts a new card. Its reminders are the card's own, not each group's: a reply
about every `repeatIntervalSeconds` (at least a minute apart), at most three times.

A firing of a condition monitor whose `detect` is one anomaly gets a card too, as in Struct's hosted
service, one for each firing (with a `groupBy`, each group's own). Its sentence says the value and
how far it is from normal (`*checkout-api had 1,840 server spans in the last minute, about 2.5×
normal*`), and its small line says the normal range now and how many of the minutes counted were
outside it (`normal now 640–940 · outside 13 of 15 min`). It replies with reminders and closes on
its all-clear as above, but never with a "worse" reply: its normal range moves every hour.

An alert that something **went quiet** gets a card of its own too, as in Struct's hosted service, one
for each firing. Its sentence is the `headline`, or for a monitor saved without one, how long
nothing came (`*billing-worker hasn't logged anything for 14 min*`). Its small line says since when,
and the rule: `silent since 3:14 PM · alerts once it's quiet for 10 min`. For a log query, the last
line that came is under it. Its chart is the last hour in 2-minute columns, with the quiet stretch
striped. These alerts get it:

- A threshold on a count that only an empty window meets, such as `count()` below 1.
- A threshold on how old the newest row is: a formula `now() - A` over `max(timestamp)`.
- A no-data alert, of any monitor. It says `*No data for 10 min: this monitor can't tell whether
  things are OK*` whatever the `headline`, and its bar is grey. On a threshold or template monitor
  with a `groupBy`, it gets this card only when the groups' card isn't open in the channel. While
  that one is, it keeps the plain message described below, with its all-clear in that message's
  thread, so the groups' card counts only groups over the limit.
  When no rows at all would meet a grouped monitor's threshold, such as `count()` below 1, its
  no-data alert says `*Every group stopped reporting 14 min ago*` instead, and comes once all are
  quiet for the condition's `for`.

Struct reads the rows and the last line when it posts the card, for at most 3 seconds. If it can't,
it posts the card without them. Of these cards, only one for the age of the newest row can get a
"worse" reply.

Every other firing gets a plain message at the top of the channel: one of a monitor with a
`detect` other than one threshold or one anomaly, and a firing
whose message an older Struct posted (see [Upgrades](backups-and-upgrades.md#upgrades)). Struct
sends it in Slack's own format, where `:rotating_light:` is an emoji and `*...*` is bold:

```text
:rotating_light: *[CRITICAL] Checkout errors* — firing
*Value:* `30.0` (threshold > 5)
```

Notifications show its plain text: `[CRITICAL] Checkout errors — firing (value=30.0, threshold > 5)`.

## What an all-clear looks like

The webhook gets the same body with `"status": "resolved"`, the label `"state": "resolved"`, the
summary `Checkout errors [resolved]`, and `endsAt` set to when the firing ended:

```json
{
  "alerts": [
    {
      "annotations": {
        "description": "Checkout errors [resolved]",
        "summary": "Checkout errors [resolved]",
        "threshold": "> 5",
        "value": "30"
      },
      "endsAt": "2026-12-07T02:47:35Z",
      "fingerprint": "8e6a5c600401213c039e5029ad0ae061",
      "generatorURL": "",
      "labels": {
        "alertname": "Checkout errors",
        "monitor_id": "65e32efa-23b8-451f-bcf4-b41b744f38e4",
        "monitor_name": "Checkout errors",
        "severity": "critical",
        "state": "resolved"
      },
      "startsAt": "2026-12-07T02:43:35Z",
      "status": "resolved"
    }
  ],
  "groupKey": "8e6a5c600401213c039e5029ad0ae061",
  "status": "resolved",
  "version": "4"
}
```

In Slack, an alert card is edited in place (see [Slack](#slack)), except when its monitor was
deleted or disabled: the card then stays as it last read, as in Struct's hosted service. A plain
message gets a reply in its thread, in those cases too:

```text
:white_check_mark: *[CRITICAL] Checkout errors* — resolved
*Value:* `30.0` (threshold > 5)
```

The webhook and the plain message show the value the firing started with.

## Check the signature

With an `hmacSecret`, the `X-Struct-Signature` header is `sha256=` and the HMAC-SHA256 of the exact
body bytes, keyed with the secret, in lowercase hex. Check it on the raw body, before you parse
it. In Python:

```python
import hashlib
import hmac


def signature_ok(secret: str, body: bytes, header: str) -> bool:
    expected = "sha256=" + hmac.new(secret.encode(), body, hashlib.sha256).hexdigest()
    return hmac.compare_digest(expected, header)
```

## When a receiver fails

- A `2xx` answer counts as delivered.
- A `3xx` or `4xx` answer means the receiver is set up wrong. Struct does not try again. It does not
  follow redirects.
- A `5xx` answer, no answer within 10 seconds, or no connection: Struct tries again after 5 and 10
  seconds, 30 seconds, then 1, 2, 5 and 15 minutes, then every 15 minutes, for up to 24 hours.

Slack's answers work the same way: a wrong channel, a channel the app is not in, or a token Slack
refuses is not tried again. When Slack asks Struct to slow down, Struct waits as long as Slack says
and tries again. An edit or a reply an alert card can't make, such as the edit of a card someone
deleted (`message_not_found`), is tried again too, and the card stays the firing's. When Slack
refuses the card itself, its post or an edit (`invalid_blocks`, `invalid_attachments`,
`cant_update_message`), Struct tries again for 24 hours and then drops that alert: it never sends
the plain message instead. Every failed send is in the logs as `alert not delivered`, and so is a
failed edit of an alert card between its reminders (with `card="refresh"`).

A send that gets no answer may still have reached Slack, so trying again can post an alert twice;
so can a Struct that stops after Slack took a new alert card but before Struct wrote it down. Of
two such cards, the first is never edited or closed: it keeps saying the alert fires. Struct's
hosted service does the same: an alert is sent at least once.

## Firings, silences and changes

```bash
# This monitor's firings
curl -s $STRUCT_URL/api/monitors/$MONITOR_ID/firings -H "Authorization: Bearer $ADMIN_KEY" | jq '.firings'

# Silence it until a time: it is still checked, but new firings send no alerts
curl -s -X POST $STRUCT_URL/api/monitors/$MONITOR_ID/silence \
  -H "Authorization: Bearer $ADMIN_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"silencedUntil": "2026-12-31T00:00:00Z", "reason": "maintenance"}'

# End the silence
curl -s -X DELETE $STRUCT_URL/api/monitors/$MONITOR_ID/silence -H "Authorization: Bearer $ADMIN_KEY"

# Delete the monitor
curl -s -X DELETE $STRUCT_URL/api/monitors/$MONITOR_ID -H "Authorization: Bearer $ADMIN_KEY"
```

A silence stops the alerts of firings that open while it lasts. It does not stop sends already
waiting to be tried again, and a firing announced before the silence still sends its all-clear.

`GET /api/monitors/` lists every monitor in `monitors`, each with its `currentState`, such as
`inactive` or `firing`. To change a monitor, send only the fields to change with
`PUT /api/monitors/<id>`, for example `{"enabled": false}` to stop checking it.

A change, a silence or the end of a silence never lands while a check of that monitor is writing
its result. Before writing, a check reads the monitor again. It drops its result if the monitor is
deleted or disabled, or its source type, source configuration or group-by keys changed after its
query; other changes, such as a new name, severity or silence, are taken as they are then. While the
check writes, those requests are answered `409` with
`{"detail": "Monitor grouping/state write is busy; retry."}` and nothing is changed: send the same
request again. This answer comes before the request's other refusals, such as a silence whose time
has passed, except for a change that could alter what the monitor queries, which is checked first.
A delete is not refused this way.

Anomaly monitors (`"detect": {"kind": "anomaly", ...}`) fire once the evaluator has learned their
bands from a day of history or more; until then they show `"anomalyBandState": "learning"`. See
[What this release does not do](limits.md#anomaly-monitors).

## SLOs

An SLO (service level objective) is a target share of good requests to one service over a rolling
window of 7, 30 or 90 days. Struct counts the service's server spans: with the `availability`
indicator a request is good when it did not fail, and with `latency` when it took at most
`latencyThresholdMs`. Each SLO makes two burn alerts, ordinary monitors that fire when the error
budget is spent too fast: a fast one (`critical` unless you choose) and a slow one (`warning`).

```bash
SLO_ID=$(curl -s -X POST $STRUCT_URL/api/slos \
  -H "Authorization: Bearer $ADMIN_KEY" \
  -H 'Content-Type: application/json' \
  -d "{\"name\": \"Checkout availability\", \"service\": \"checkout\", \"targetPercent\": 99.9,
       \"notificationGroupIds\": [\"$GROUP_ID\"]}" | jq -r '.id')

# The SLO with its two burn alerts
curl -s $STRUCT_URL/api/slos/$SLO_ID -H "Authorization: Bearer $ADMIN_KEY" | jq '.alerts'

# Its error budget over time, as a dashboard panel reads it
curl -s "$STRUCT_URL/api/slos/panel?sloId=$SLO_ID" -H "Authorization: Bearer $ADMIN_KEY" | jq
```

`POST /api/slos/preview` shows what an SLO would count before you save it. Change one with
`PATCH /api/slos/<id>`, sending only the fields to change, and delete it, with its burn alerts, with
`DELETE /api/slos/<id>`. The burn alerts are changed only through their SLO: the monitor routes
refuse (`409`) to change or delete them, or to make a monitor with the `struct_slo_id` label they
carry. You can still change which notification groups a burn alert sends to, silence it, and
resolve or re-send its firings as for any monitor. See [Alerts](limits.md#alerts) for the limits.

## Synthetic monitors

A synthetic monitor is a `GET` or `HEAD` request Struct sends to one of your endpoints on a
schedule: every 60, 300, 900 or 3600 seconds (`intervalSeconds`). A run passes when the endpoint
answers within `timeoutSeconds` (at most 20, 10 unless you choose) with an accepted status (`2xx`
unless you list others, such as `200` or `3xx`), and, when you set them, within `maxDurationMs` and
with `bodyContains` in the first MiB of its body. A run whose first attempt fails is tried once
more, two seconds later; the second attempt is the run's result.

Struct runs the schedule beside the evaluator, so the server must run the `all` or `evaluator` role
with PostgreSQL. Each run is stored as metrics whose service (`service.name`) is the synthetic
monitor's name, except the count of failed runs, whose service is `struct-synthetic-monitors` so
that renaming one keeps its series:

| Metric | What it holds |
|---|---|
| `synthetic.monitor.success` | 1 for a pass, 0 for a fail |
| `synthetic.monitor.duration` | How long the run's attempt took, in seconds |
| `synthetic.monitor.attempts` | 1, or 2 when the first attempt failed |
| `synthetic.monitor.consecutive_failures` | Failed runs in a row, 0 after a pass |
| `synthetic.monitor.tls.days_remaining` | Days until an HTTPS endpoint's certificate expires |

Each point carries the synthetic monitor's id (`struct.synthetic.monitor_id`). The success and
duration points also carry the endpoint's answer (`http.response.status_code`) when there was one,
and for a failed run the reason (`error.type`: `dns`, `connect`, `tls`, `timeout`, `status`, `assertion`, `redirect` or
`unsafe_url`). Read them with `POST /api/telemetry/query` or in a dashboard panel.

```bash
# Try a definition: one run, nothing stored
curl -s -X POST $STRUCT_URL/api/synthetic-monitors/test \
  -H "Authorization: Bearer $ADMIN_KEY" -H 'Content-Type: application/json' \
  -d '{"name": "Checkout API", "url": "https://api.example.com/health"}' | jq

CHECK_ID=$(curl -s -X POST $STRUCT_URL/api/synthetic-monitors \
  -H "Authorization: Bearer $ADMIN_KEY" -H 'Content-Type: application/json' \
  -d "{\"name\": \"Checkout API\", \"url\": \"https://api.example.com/health\",
       \"intervalSeconds\": 300, \"headers\": {\"X-Api-Key\": \"$CHECKOUT_API_KEY\"},
       \"notificationGroupIds\": [\"$GROUP_ID\"]}" | jq -r '.id')

# Its last run, and when it runs next
curl -s $STRUCT_URL/api/synthetic-monitors/$CHECK_ID -H "Authorization: Bearer $ADMIN_KEY" | jq

# Run it now: the result is answered and not stored
curl -s -X POST $STRUCT_URL/api/synthetic-monitors/$CHECK_ID/run -H "Authorization: Bearer $ADMIN_KEY" | jq
```

**Its alert.** Unless you send `"alert": false`, a synthetic monitor makes an ordinary monitor
(`alertMonitorId`) that fires when two runs in a row fail and resolves when one passes. It sends to
`notificationGroupIds`, at `severity` (`critical` unless you choose), and carries the label
`struct_synthetic_monitor_id`. Missing data never fires it: a synthetic monitor that is off does not
page. Changing the synthetic monitor's name, interval or on/off changes its alert too; you can
silence the alert and resolve or re-send its firings as for any monitor.

**Headers** can hold secrets, so their values are stored sealed with
`STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE`'s key: without one, a synthetic monitor with headers is
refused with `400`. Values are never answered (each reads `********`), and an update that sends
`********` back keeps the stored value. Headers go only to the URL's own scheme, host and port,
never to a redirect elsewhere. Struct sets `User-Agent` itself.

**Where requests may go.** Like webhooks, synthetic monitors reach only public addresses, checked
when one is saved and again at every request and redirect, unless you allow a network with
`STRUCT_SYNTHETIC_ALLOWED_NETWORKS` (see [settings](settings.md#synthetic-monitors-and-metric-scrapes)).
A URL that can't be reached this way is refused with `400` and `unsafe_synthetic_monitor_url`;
other refused definitions with `400` and `invalid_synthetic_monitor`. An installation can have 50
synthetic monitors, and names are unique (`409`, `synthetic_monitor_name_taken`). Reading them
takes an API key with `monitors:read`; every change, a test or a run takes the administrator key.
