---
title: "Current limitations"
description: "Check which features and routes are available when you self-host."
---

This page lists what is missing or different in this release, so that you do not have to find out
by trying. Where something is planned to change, the page says what happens today.

## Running it

- **No web app.** You use Struct through its API, with `curl` or your own tools. `STRUCT_WEB_URL`
  sets where links in alerts point, but this release has no web app for them to open.
- **The command-line client works with your server** through a self-hosted profile: see
  [Optional CLI access](quick-start.md#optional-cli-access). Commands such as `struct observations`
  and `struct notification-groups` then work against it. Its source is in
  [`cli/`](https://github.com/struct-dot-ai/struct/tree/main/cli).
- **No user accounts.** Everything is done with keys: one administrator key, and API keys and
  ingest keys that it makes. See [Keys](keys.md).
- **No TLS.** Struct speaks plain HTTP. Put a proxy or load balancer that handles TLS in front of
  it.
- **ClickHouse over TLS: a login, not a client certificate.** With an `https://`
  `STRUCT_CLICKHOUSE_URL`, Struct checks ClickHouse's certificate against public certificate
  authorities and those in `STRUCT_CLICKHOUSE_CA_FILE`, and logs in with a user and password. It
  has no setting for a client certificate. The file is read when the container starts, so a
  changed file is used after a restart. See [ClickHouse over TLS](running.md#clickhouse-over-tls).
- **No health check in the image.** Add one yourself: see
  [Health checks](running.md#health-checks).

## Kafka

Struct can put your own Kafka or Redpanda between ingest and ClickHouse: see
[Your own Kafka or Redpanda](kafka.md). With it:

- **No broker in the image.** You run Kafka or Redpanda yourself.
- **No client certificates, Kerberos (`GSSAPI`) or OAuth.** Struct logs in with `PLAIN`,
  `SCRAM-SHA-256` or `SCRAM-SHA-512`, or not at all.
- **Fixed names.** The seven topics and seven consumer groups have fixed names. Only their prefix,
  `STRUCT_KAFKA_TOPIC_PREFIX`, can change.
- **12 partitions in the topics Struct makes**, so at most 12 copies of Struct read a topic at once.
  For more, make the topics yourself before the first start.
- **No replication settings.** Struct makes its topics with the brokers' default replication factor
  and retention, and sets no `min.insync.replicas`.
- **Monitor checks do not read how far behind the collectors are.** They wait the fixed
  `STRUCT_EVALUATOR_ASSUMED_LAG_SECONDS`, as without Kafka.
- **Some Observation output can be stored twice.** When an Observation batch that was stored is
  sent again, as after a `503` from a broker that was only slow, its dead letters and the metric
  points of its header are stored a second time. Everything else sent again is dropped as a repeat.
- **Slow recovery on ClickHouse 26.6**, the version inside the image and the one it is tested with.
  It fails an insert that holds a repeat beside new rows, so when records are read again, as after
  a copy of Struct dies while it writes, they can wait a while before they are written. Nothing is
  lost or written twice.

## Sending data

- **No OTLP over gRPC.** Struct takes OTLP over HTTP only. Use an OpenTelemetry Collector in front
  of it for gRPC: see [Sending data](sending-data.md#otlp-over-grpc).
- **Observation events and spans of at most 121 fields.** Struct stores the first eight fields
  of a record in fixed columns and the rest in array columns. Publishing an Observation whose
  event, span or span update has more than 121 captured attributes that the compact encoding could
  otherwise express fails with `422` and the code `too_many_fields`, which names the output and
  its field count; a span name taken from a capture counts as one, and literal attributes don't
  count. An output the encoding can't express, such as one of more than 128 attributes or one with
  an attribute under a reserved name like `code.function.name`, is still published, without the
  encoding, as before, and the SDKs capture nothing for it.
  Restoring a stopped Observation is not checked again. Packages built after an upgrade leave out
  the encoding of an output of more than 121 fields published before, so SDKs don't send that
  output's records. The Node SDK also sends none of the other records of that Observation
  definition and reports `encoding_missing`. The Python SDK treats a definition's events as one
  group: when one of them has no encoding it sends none of them, and reports
  `encoding_unavailable`. When only a span or span update has none, it still sends the events, and
  reports `spans_unavailable`. The Python SDK also counts an event's literal attributes: it sends
  none of a definition's events when one has more than 121 captured and literal attributes
  together. A record that still
  arrives with more than 121 fields, such as from an SDK holding an older package, is not stored: it
  is refused as `signature_mismatch` and kept as a dead letter. 121 is the 128 attributes a record can carry, less the 7 that every record also
  carries for its code location and capture details.
- **Only recent SDK releases load this server's Observations:** `struct-sdk` 0.5.32 or later and
  `@struct-ai/sdk` 0.5.3 or later, once you give them its API address. `struct-sdk` 0.5.31 and
  `@struct-ai/sdk` 0.5.1 report `invalid_descriptor` and load none, because they do not read the
  `scope.scopeId` that names this installation (`STRUCT_INSTALLATION_ID`). Their traces, logs and
  metrics work. See [Observations](sending-data.md#observations).

## Alerts

- **Webhooks, Slack and PagerDuty only.** A destination of another kind is refused: SMS and
  iMessage with `400` and the code `receiver_not_available`; email with the same `400` in a
  monitor's `deliveryConfigs`, and with `422` in a notification group, which does not know the
  kind.
- **Slack and PagerDuty only through notification groups.** In a monitor's own `deliveryConfigs`,
  Slack is refused with `400` and `receiver_not_available`, and PagerDuty with `422`, because
  `deliveryConfigs` do not know the kind. Webhooks work in both places.
- **PagerDuty by routing key only.** A PagerDuty destination takes an Events API v2 routing key. One
  that names a connected PagerDuty service (`serviceId`) instead is refused with `400` and
  `receiver_not_available`.
- **Slack channels by ID only.** A name such as `#alerts` is refused with
  `slack_channel_id_required`.
- **Slack alert cards for plain threshold, template and anomaly monitors only.** A firing of a
  condition monitor whose `detect` is one threshold or one anomaly, or of a monitor made from a
  template, gets the alert card; with a `groupBy`, a threshold or template monitor's groups share
  one card in each channel. Struct's hosted service has more cards (forecast, several signals at
  once, went quiet, new rows); in this release those firings get the plain message. The card has
  its `⋯` menu to mute it only where the channel's destination holds its Slack app's signing
  secret, and it has a chart only when the Slack app has the `files:write` and `files:read` scopes.
  See [Slack](monitors-and-alerts.md#slack).
- **No plain message when Slack refuses an alert card.** If Slack refuses a card's post or an edit
  of it (`invalid_blocks`, `invalid_attachments`, `cant_update_message`), Struct tries again for
  24 hours and then drops that alert, without sending the plain message instead.
- **An alert card is edited only by the Slack app that posted it.** If a channel's token changes to
  another Slack app's while a firing's card is open (the token is replaced, or a renamed group puts
  another destination first), the card can't be edited or closed: it stays as it last read.
- **An alert card changes only at a reminder.** For a monitor whose receivers are all notification
  groups, that is 4 hours after the page at the soonest; a destination without
  `repeatIntervalSeconds` gets no reminder replies. See [Slack](monitors-and-alerts.md#slack).
- **Webhooks need HTTPS**, and reach only public addresses unless you allow a network with
  `STRUCT_WEBHOOK_ALLOWED_NETWORKS`.
- **SLOs.** An installation can have 100 SLOs; the next is refused with `400` and `invalid_slo`.
  One change of an SLO is saved at a time: another change of the same SLO meanwhile is refused
  with `409` and `slo_busy`. Send it again.
- **SLOs on a new installation.** An SLO's burn alerts read hours of spans, which only the hourly
  span rollup holds. Until it has run once, at the first quarter past the hour after the telemetry
  database is made (up to an hour later), making an SLO is refused with `400` and `invalid_condition` ("raw because no rollup holds
  traces"). Try again after that.

## The MCP server

The [MCP server](mcp.md) at `/mcp` has tools for notification groups, monitors, firings, telemetry
and Observations. It does not have:

- **Tools for keys.** Use the API for them.
- **`stop_observation`.** Stop a baseline Observation with a `stopObservation` draft and its
  publication.
- **Tools for some routes:** re-sending a firing's alerts, moving a group's monitors before deleting
  it, monitor presets, the firing summary, metric labels, the services list and session filter
  options.
- **Resources or prompts.**
- **Sign-in with OAuth.** An agent sends an administrator key or an API key.
- **Progress or streamed answers.** A request that expects a result gets one JSON answer.

## Anomaly monitors

Struct learns the expected range (the bands) of a monitor whose condition detects an anomaly
(`"detect": {"kind": "anomaly", ...}`) for each hour of the week, from the last 30 days of its
telemetry. The evaluator trains a monitor on its next sweep after a save or an edit (every 60
seconds unless `STRUCT_EVALUATOR_BAND_TRAINING_INTERVAL_SECONDS` says otherwise), and again daily.
In this release:

- until a monitor has bands (it needs a day of history), it shows `"anomalyBandState": "learning"`
  and doesn't fire;
- training leaves no minutes out around deployments or incidents, as the hosted service does,
  because this release records neither;
- `POST /api/monitors/preview` of an anomaly condition runs the 30-day walk-forward replay (`replay`)
  over recent telemetry to show how often it would have fired.

A condition that detects outliers (`"kind": "outlier"`) is refused.

## Queries

The condition language that the guide (`GET /api/telemetry/guide`) describes is the same as in
Struct's hosted service, and `POST /api/telemetry/query` answers as the hosted service does. That
holds for trace operators (`traceOperators`) too: Struct checks them, and answers a query whose
trace operators pass with `"ok": false` and `trace operators isn't supported yet`. A monitor that
uses them is refused with `400` and the same text. This release holds the members of no named set,
such as `IN catalog('deprecated_models')`: see [Named sets](monitors-and-alerts.md#named-sets).

`POST /api/telemetry/query` answers these forms with `501` and the code `not_built_yet`. The
answer's `message` names what is not built:

- a request that holds an integer past 128 bits, beyond about 1.7 × 10^38, anywhere in its body.
  Past about 1.8 × 10^308 it is answered `422` as JSON that does not decode, as `NaN`, `Infinity`
  and a lone surrogate (`"\ud800"`) are;
- a range tied to a deployment (`"range": {"deployment": ...}`), because this release records no
  deployments;
- a time in a range written as text that the hosted service reads in a way this release does not,
  such as a Unix timestamp in quotes (`"1765141200"`), or given as a list or an object. A Unix
  timestamp as a number is answered;
- a filter that reads a named set, because this release holds the members of none;
- a filter with one of the few syntax errors that this release cannot place where the hosted
  service does, such as `(a` or `service.nam)e = 'transcoder'`. Other syntax errors get
  `"ok": false` with the hosted service's text. In a request with dashboard variables
  (`variables` beside `document`), a few more such filters are answered `501`, such as
  `d)uration = $v`; other variables are bound as the hosted service binds them;
- a `having` text or a formula so long that the hosted service's own parser may read it differently
  from one call to the next, such as a `having` with 250 `+` signs or a formula of 700 minus signs;
- a few rare ways of writing a value: a whole number as text with `_` or with a zero fraction
  (`"1_000"`, `"5.0"`), a whole number of size 9e18 or more written with an exponent or a decimal
  point (`1e19`) or of more than 30 digits written as text, and a whole number other than 0 and 1
  written with a decimal point or an exponent where `true` or `false` belongs (`2.0`, `1e3`). Other
  ways, such as `"5"`, `5.0` or `true` for a number, or `1`, `"yes"`, `2` or `0.5` where `true` or
  `false` belongs, are answered as the hosted service answers them;
- a derived field whose `kind` is a list or an object, or a `map` derived field with a key longer
  than 128 characters or more than 200 entries;
- a document whose `kind` is a list or an object, or of kind `monitor` with fields that the hosted
  service would refuse;
- a derived field's `extract` pattern whose repetitions expand past 2^128 items;
- a trace operator with a syntax error followed by a character that the language does not have, or
  one where it matters whether `NOT` next to a letter outside ASCII counts as an operator;
- anything else this release's query engine does not support yet.

Charting a monitor whose condition reads a named set is refused the same way, and so are saving and
previewing one when a query after its first reads the set; when its first query reads it, saving
and previewing are refused with `400` (see [Named sets](monitors-and-alerts.md#named-sets)).
A monitor whose condition holds one of the syntax errors, `having` texts or formulas above is
refused when it is saved, with `400` and `this server can't check this filter text` (or `having`,
`formula`).
`POST /api/telemetry/metric-labels` answers `501` when its filter holds one of those syntax errors
or reads a named set.

### Long statements

Each query reads with one or more ClickHouse statements. Struct keeps them short: in the tested
catalogs of up to 65,537 Observation event or span definitions, including reads of every field,
statements stayed below 72 KB (the largest was 71,606 bytes). Reads of up to 32,768 definitions
were checked against a real ClickHouse. Larger catalogs and other query shapes can produce longer
statements; ClickHouse enforces the login's `max_query_size`. Reads over much larger catalogs can
also pass the read's memory limit while ClickHouse plans the query.
ClickHouse refuses a statement longer than the `max_query_size` setting of the user that sends it,
262,144 bytes by default. If Struct's ClickHouse login (`STRUCT_CLICKHOUSE_USER`) has a smaller
`max_query_size`, in its user settings or its settings profile, ClickHouse can refuse a
statement. The query then fails with this `error`:

```text
a query failed: ClickHouse refused this read's statement as longer than the max_query_size it
applies to the telemetry reader's login; filter the query to fewer Observation events or spans,
select fewer attributes, or raise max_query_size for that login
```

A monitor check fails in the same way. An each-new-row check returns no rows, and its cursor does
not move, so it reads the same rows once the statement is accepted. To fix it, do one of these:

- Raise `max_query_size` for Struct's ClickHouse login, in its settings or its settings profile.
  For a login named `struct`: `ALTER USER struct SETTINGS max_query_size = 262144`. ClickHouse
  applies the new value to the next query.
- Filter the query to fewer Observation events or spans, for example by event name.
- Select fewer attributes.

### Distributions of trace durations

A `distribution` with `"count": "traces"` groups every trace in the range, or every trace its filter
matches. Past 200 MB of memory, ClickHouse writes part of that work to temporary files, so leave room
on its disk: 300 to 600 MB for 3 million traces in the tests. ClickHouse removes the files when the
query ends.

A filter that matches more than 500,000 traces takes a second statement, which reads every trace in
the range. That can take several times as long as a filter that matches fewer. A narrower filter or a
shorter range avoids it.

The counts are of every matching trace. A query that can't finish within its limits fails, unless its
ClickHouse login sets both `max_rows_to_group_by` and a `group_by_overflow_mode` other than `throw`.
ClickHouse then leaves traces out without an error, as it does for other queries.

## Routes not built yet

These routes are in Struct's [API description](overview.md#the-api-description), but this release
answers them with `501` and the code `not_built_yet`, after it has checked the key:

| Area | Routes |
|---|---|
| Deployments | `GET` and `POST /api/deployments/` |
| Archiving Observation scopes | `PUT /api/observations/scopes/{scope_id}/archive` |

## Unknown routes

Struct matches requests against this installation's routes. An unknown path returns
`404` unless adding or removing a trailing slash finds a route, in which case Struct
redirects the request. A known path with an unsupported method returns `405`.
