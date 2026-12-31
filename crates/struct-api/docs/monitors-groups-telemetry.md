# Monitors, notification groups and telemetry: what each route does here

The route tables summarize credentials, behavior and storage for the monitor, notification
group and telemetry endpoints in `contract/endpoints.json`.
## Rules every route here keeps

- Each request operates on one installation. Observability is enabled without per-account
  quotas. The evaluator finds changes through `next_eval_at` and `evaluation_revision`.
- A monitor Struct [cannot check](#what-struct-cant-check) cannot be saved or previewed.
  A standalone server without a telemetry reader skips this check.
- **Receivers.** A monitor sends to webhooks, and to Slack and PagerDuty (by routing key) through
  notification groups. SMS, iMessage, email, connected PagerDuty services (`service_id`) and Managed
  Monitors triage (`managed_monitors`) are unavailable, and `mcp_only`
  is no delivery here (a monitor without receivers still records its firings, which the MCP server's
  `list_monitor_firings` reads): a request that names one is refused with
  `400 receiver_not_available` when the kind is listed for where the request names it, a monitor's
  delivery configs or a group's destinations (`Receivers::kinds`), and with `422` when it is not,
  such as email in a group's destinations. That is the default of the
  server's receivers (`receivers::Receivers`,
  `ServerReceivers` unless the server is given others with `App::with_receivers`): which kinds a
  monitor's delivery configs and a group's destinations may name, and how a destination of each is
  checked, counted against the receiver
  limits, hidden on reads, kept on saves, read by a group search and sent a group's test. Receivers
  given to the server send to the kinds they list, which the core does not name, and hand the rest to
  `ServerReceivers` (`tests/receivers_of_another_kind.rs`). The limits of 20 receivers (counted once
  hidden values are put back, and for a monitor without groups over its own delivery configs), a
  webhook's address resolved at save, the masking of secrets in refusals, each test send's time
  limit, the stored form of a monitor's delivery config and which deliveries an API key may
  configure stay the server's. The OpenAPI document (`GET /api/openapi.json`) is this server's and
  lists its own kinds; a binary whose receivers add kinds serves its own document, or extends this
  one.
- **Webhook addresses.** A webhook may reach a non-public network only when the installation lists it
  (the list is given to the API as `Monitoring::webhook_networks`).
  A listed network accepts both a URL that names an address in it and a host name that resolves
  there. With none listed, both are refused: 422 when the address is
  written in the URL, 400 when the save resolves a host name to it.
- **Secrets.** A webhook's secret and header values, and a Slack destination's bot token, are stored
  so the evaluator can send with them, and are never returned or logged: every answer shows
  `********` in their place and masks the webhook URL as `https://host/********#<fingerprint>`.
  An edit that sends a placeholder back keeps the stored value. A 422 never
  repeats one either: wherever a problem's `input`, message or context would hold a secret (the whole
  body of a body-level problem included), it reads `********`, header names kept. The same holds for
  the config fields the server's receivers name as secrets (`Receivers::secret_fields`), on monitors
  and groups for both create and update requests.
- **Times.** A time in a body or a query parameter is a written date and time, or Unix time as a
  number or number text: seconds, or milliseconds past 2e10 in either direction. Unix time must be
  in the years 1 to 9999 in UTC. A written time is judged by the year as written: `0000` is refused,
  and `0001-01-01T00:30:00+01:00` and `9999-12-31T23:30:00-01:00` are taken, though in UTC they are in
  the years 0 and 10000. A refused time is a `422` at its field, with the reason in `msg` and
  `ctx.error`:

  | Reason | Refused | `type` |
  |---|---|---|
  | `year 0 is out of range` | Unix time in the year 0, and text written in the year `0000` | `datetime_parsing` |
  | `dates before 0000 are not supported as unix timestamps` | Unix time before the year 0 | `datetime_parsing` for a number, `datetime_from_date_parsing` for text |
  | `dates after 9999 are not supported as unix timestamps` | Unix time after the year 9999 | As for the year before 0 |

  Where a time must name its offset, such as `since` and `until` of the firings lists, text without
  one is refused for that (`timezone_aware`) whatever its year. The Observation and dashboard routes
  answer the same `type` and `msg`, without `input` and `ctx`. The times in a query document's `range` are read by
  [the query's own checks](#telemetry) instead.

## Monitors

The evaluator reads the document, defaults and derived fields stored in `monitors`.

Every answer that holds a monitor works out, on read, what it watches and which services
(`monitors_kind::kind_and_services`): `kind` is `slo` for a burn-rate condition (an `all` of
thresholds on formulas whose name or expression says `burn`, with one shared limit), else its first
query's signal; `services` is the sorted `service.name` values every query requires, `[]` when none
names one, and null when some queries name one and others read every service. Both are null when no
condition can be read from the monitor. `kind` is never `synthetic` here: that is a synthetic check's
alert rule, which one installation does not have.

An SLO's two burn alerts carry its id under the `struct_slo_id` label. The monitor routes refuse
(409) to create a monitor with that label, or to change or delete one that has it: change, turn off
or delete the SLO instead (`/api/slos`). Changing only which notification groups a burn alert sends
to, silencing it, and resolving or re-sending its firings stay open.

| Route | Key | What it does | Reads, writes | Limits and exceptions |
|---|---|---|---|---|
| `POST /monitors/` | `monitors:write` | Creates a monitor: validates the body, admits a condition (decodes it, refuses what the evaluator cannot run, derives its window, cadence, group keys and threshold copy, and stores its canonical document), refuses one Struct can't check (this server's own refusal, below), holds it to the policy limits on what one check may read and, when it is enabled, runs one real check of it (below), checks the webhook addresses and the notification groups it attaches, and saves it with its first check jittered within a minute | reads `monitors`, `notification_groups`, ClickHouse; writes `monitors` | Returns 422 if `noDataThresholdSeconds` exceeds 2147483647. |
| `GET /monitors/` | `monitors:read` | Lists live monitors, newest first; `q` keeps those whose name, description or targeted service contains it. With `include_review_reasons=true` each monitor's `reviewReasons` says why it may need a look, from stored facts only: 20 or more firings started in the last 7 days (`fired_often`), unhealthy for 3 days or more (`cannot_run`), a message failed for good or given up on in the last 7 days (`delivery_failed`), on, 90 days old and silent for 90 days (`quiet`), off and unchanged for 14 days (`off`); without it they are null | `monitors`, `monitor_anomaly_band_trainings`, `monitor_firings` | |
| `GET /monitors/{monitor_id}` | `monitors:read` | One live monitor | `monitors` | |
| `PUT /monitors/{monitor_id}` | `monitors:write` | Changes a monitor, turns it on or off. A changed condition is admitted again, refused when Struct can't check it, and held to the policy limits; an update that changes what an enabled monitor reads, or turns it back on, runs one real check before anything is written, and is refused with `409 monitor_changed_during_check` when another write changed the monitor meanwhile. With `expectedUpdatedAt`, a monitor changed since it was read is refused with 409 and nothing is saved; the store compares it again when it saves, under the same lock as the save. Turning it off closes its open firings and queues each announced firing's all-clear | `monitors`, `notification_groups`, `monitor_firings`, `monitor_notifications`, `monitor_anomaly_bands`, `monitor_row_cursors`, ClickHouse; writes `monitors`, `monitor_firings`, `monitor_delivery` | Returns 422 if `noDataThresholdSeconds` exceeds 2147483647. |
| `DELETE /monitors/{monitor_id}` | admin | Soft-deletes a monitor after closing its open firings and queueing their all-clears | as `PUT`, and sets `deleted_at` | |
| `POST /monitors/{monitor_id}/silence` | admin | Mutes a monitor until a time | writes `monitor_silences`, `monitors.silenced_until` | |
| `DELETE /monitors/{monitor_id}/silence` | admin | Ends every active silence; `ended` says whether this call ended one | `monitor_silences`, `monitors` | |
| `GET /monitors/templates` | `monitors:read` | The template catalog and its create-form defaults: Struct's own (`src/routes/monitors_catalog.json`, excluding `deprecated_model_usage`), or the one the server is given (`App::with_monitor_catalog`) | none | |
| `GET /monitors/presets` | admin | The condition presets, their versions and forms, from the same catalog (Struct's has no `deprecated_model_usage` preset) | none | |
| `POST /monitors/presets/expand` | admin | Expands a preset's form into the condition a monitor stores; a threshold of NaN or an infinity is refused (`400 invalid_preset`), and so is a preset the catalog doesn't list, naming the ones it does | none | Returns 422 for a JSON number outside the supported range, such as `1e309`. |
| `GET /monitors/{monitor_id}/firings` | `monitors:read` | A monitor's firings, newest first | `monitor_firings` | |
| `GET /monitors/firings` | `monitors:read` | Firings across monitors, open ones by default. `since` and `until` bound when a firing started, both included, and `since` after `until` is refused (422); a list across monitors that includes ended firings and has no `since` starts a day before `until`, or a day ago. Filters, each only when given: `state` (repeated), `alerts_only=true` (fired rows and open pending ones; no gaps, failed checks, `stale_pending` or unhealthy episodes, a row whose details hold an `unhealthy` key whatever its value), `no_data_alert` (its details' `no_data_alert` or `floor_silence` reads as the text `true`), `severity` (repeated; the monitor's severity now), `q` (part of the monitor's name or of the group values' JSON text as PostgreSQL writes it, ignoring case as `ILIKE` does, `%`, `_` and `\` as themselves) and `include_deleted=true`. Each firing says its monitor's name, whether it was deleted (`monitorDeleted`) and its severity now | `monitor_firings`, `monitors` | an `until` whose UTC time is past the year 9999 (`9999-12-31T23:59:59-05:00`): here the list starts the day before it in UTC. `syntheticMonitorId` is always null. `q` lowers text as the database's locale does (the recordings and tests use `en_US.utf8`; the in-memory store lowers as it does) |
| `GET /monitors/firings/summary` | `monitors:read` | Counts what `GET /monitors/firings` lists with the same filters (`monitor_id`, `open_only`, `state`, `alerts_only`, `no_data_alert`, `severity`, `q`, `include_deleted`) between `since` (required) and `until` (now by default): `total` and `open`, and the same for each slice of `bucket_seconds` (60 to 86,400, an hour by default) from `since`, the last slice ending at `until` and holding what started there. `since`, `until` and each slice's `start` are answered in the offset they were given in. Refused (422): a `since` at or after the window's end (`since must be before until`), and more than 1,000 slices | `monitor_firings`, `monitors` | |
| `POST /monitors/evaluations/latest/query` | `monitors:read` | The latest stored check of each monitor, without running one: an inventory by id (ten to a page, eight groups of each), only the monitors that watch the services asked for, or one monitor's groups (fifty to a page). Each check is fresh until its cadence and the evaluator's allowances have passed; cursors are signed, bound to the key, and live a minute | `monitors`, `monitor_evaluation_outcomes` (its service projection) | Keys only. The server request timeout applies. |
| `POST /monitors/preview` | `monitors:read` | Backtests a candidate monitor: admits it as a save would (a template's form as its preset's condition), refuses it as a save would when Struct can't check it, and holds it to the policy limits, then checks it live at 12 to 60 past points of its cadence (about 120 queries in all, four points at a time, under one 60-second budget), walks its `for` duration across them, shows how each query ran at the latest point (its plan, with ClickHouse's row estimate) and the evaluator's notes, and for an anomaly condition runs its 30-day walk-forward replay (`replay`, under its own budget of up to 60 seconds, capped at the 20 busiest groups, at most one replay a CPU at once; a replay whose budget runs out, or whose request is gone, stops). It answers the alert card the monitor would post (`cardPreview`), drawn by struct-alerts with the request's `name` and `severity` for the group the history picks, or with illustrative values when the history failed or measured nothing, and worded with the units the metrics it reads declared: the listing of the last 24 hours' metrics that `GET /telemetry/describe` reads and keeps, read for a metric query only, tried once at the login's query cap, in at most 2 seconds, and none when it fails or runs out; `null` for a template that can't expand. A failed point answers 200 with the error; a failed, timed-out or compound replay reports `replay.error` without failing the preview | ClickHouse | The replay budget reserves two seconds for the response. A slow replay reports its time budget in `replay.error`. The card's metric catalog is the installation's instruments alone: a metric keeps its own name, and a metric the listing doesn't hold has no unit. The card's catalog read has its 2 seconds only while the request's time still leaves the answer's 2 after them. |
| `GET /monitors/{monitor_id}/timeseries` | `monitors:read` | The chart of a monitor's value and firings: live checks at each point of the window (by default twice its evaluation window, at least an hour, at its cadence; a bucket coarsens so a chart stays within 12 to 60 points), an anomaly monitor's with its stored bands, the busiest 100 groups first, and the firings that overlap the window. A window asked for with `start` (to `end`, or now) or with `end` ends at the check before its end and keeps its start, never shorter than a minute, or as asked when no check falls inside it; its firings are the newest 200 that overlap it. `start` with `window_seconds`, or a `start` to `end` outside 5 minutes to 30 days, is refused (422) before the monitor is looked for. A failed point answers 200 with the error | ClickHouse, `monitors`, `monitor_firings`, `monitor_anomaly_bands` | |
| `POST /monitors/{monitor_id}/firings/{firing_id}/resolve` | admin | Closes one open firing by hand, works the monitor's state out again, acknowledges a no-data alert's open range, and queues the all-clear of a firing a receiver was paged about | `monitors`, `monitor_firings`, `monitor_notifications`; writes `monitor_firings`, `monitors`, `monitor_delivery` | The all-clear is queued for delivery. |
| `POST /monitors/{monitor_id}/firings/{firing_id}/redispatch` | admin | Sends a firing's message again: an open firing's page to every receiver, past its repeat interval; a closed firing's all-clear only to the receivers still missing it, refused (409) when no receiver was paged about the firing. A deleted monitor's firings too. Answers the firing | `monitors`, `monitor_firings`, `monitor_notifications`, `monitor_delivery`; writes `monitor_delivery` | The message is [queued for delivery](#a-re-dispatch-is-queued). |
| `GET /monitors/{monitor_id}/firings/{firing_id}` | `monitors:read` | One firing of a monitor, deleted or not (404 for a firing of another monitor): the firing as the list across monitors shows it; `sends`, one row per receiver the monitor sends to now (its live groups in its order, then its own delivery configs) and per other receiver the firing's ledger names, each keyed as the dispatcher keys it (`Receivers::test_receivers`, `Receivers::identities`) and shown as the group test shows it (a webhook by its host and port), with the group that holds it, its latest page and all-clear in the ledger, its reminders, and `sent`, `failed` (nothing in the ledger, and a delivery of its kind, or of kind `any`, failed for good or was given up on) or `not_sent`; `deliveryFailures` from the firing's details; `deliveries`, the messages queued for it, oldest first; up to 5 earlier alert rows of its group; and up to 6 alert rows of other live monitors open from an hour before it started until it ended (or now) | `monitors`, `monitor_firings`, `notification_groups`, `monitor_notifications`, `monitor_delivery` | `issue` is always `null`. |

### A re-dispatch is queued

This server queues the message in `monitor_delivery` for
the evaluator, in one transaction, the way its other closes queue their all-clears
(`MonitorStore::redispatch_firing`):

- **An open firing**: its `DISPATCH_FIRING` row is pending again from a first attempt, due now, its
  24 hours of retries counted from now, with a new `created_at` (inserted when housekeeping deleted
  it). The evaluator sends a page once per receiver for each time it is queued: a receiver whose
  `<receiver>:firing` ledger row is older than the row's `created_at` (both the database's clock) is
  paged again. Existing ledger entries preserve the obligation to send an all-clear.
  Open firings in `pending`, `unhealthy` or a `no_data` range also queue a page, bypassing
  the repeat interval. The webhook and Slack text match a reminder, including a reply in
  the existing Slack thread when available.
- **A closed firing a receiver was paged about**: its `DISPATCH_RESOLVED` row is pending again (or
  inserted), and the ledger is left as it is, so the evaluator sends the all-clear only to receivers
  without their `<receiver>:resolved` row. A page row would be wrong here: the evaluator drops a page
  of a firing a person closed (resolved by hand, turned off or deleted) and words any other as a
  breach that recovered before it was announced.
- **A reminder of the firing still queued** (`DISPATCH_REPEAT`) is dropped (`dropped`,
  `superseded_by_redispatch`): the evaluator sends a firing's oldest row first, so it would reach
  every receiver ahead of the page, and for a closed firing it reminds of an alert that is over.

### Delivery and retries

- The response returns the firing before delivery. The evaluator polls within 30 seconds
  and retries for up to 24 hours. Check `status`, `last_error_kind` and the delivery ledger.
- **A send in flight.** While an evaluator's send of the firing holds a delivery lease, the route
  changes nothing and answers `409 {"detail": "A notification of firing <id> is being sent right
  now; re-dispatch it once that send has finished."}`. Clearing the
  lease would let a second attempt send beside the first, whose ledger rows would also make the
  re-sent page skip the receivers it reached. A lease ends at most a minute after its holder stops.
- **Calls before the evaluator takes the row** are one queued send. A call while its lease is live
  answers 409; once that attempt has finished, another call can queue the message again.
- **Each-new-row batches and can't-run notices.** The evaluator sends a page of an each-new-row
  monitor's batch, or of a monitor that can't run (`unhealthy`), once per receiver per firing, so
  re-dispatching one reaches only receivers that never had it.
- An all-clear goes to receivers with a `:firing` entry and no `:resolved` entry.
  An unhealthy episode's notice goes to the monitor's receivers.
- **Locks.** A re-dispatch takes the monitor's row first, then the firing's, then the firing's
  delivery rows, the order a close, a delete and the evaluator's check take them, so none waits on
  another in a cycle, and a reminder the evaluator queues under the monitor's lock is seen and
  dropped. It waits at most two seconds for the firing and never for a delivery row: either held by
  another writer answers the 409 of a send in flight.

### The save-time check

Saving a monitor runs four checks in order.

1. **The condition admission** (no I/O): the document decodes, every text in it parses, the evaluator
   can run it, it has at most one anomaly, an each-new-row monitor alerts
   on every batch, and its derived fields are within a monitor's bounds. Validation uses the evaluator's
   language (`struct-ql`) and includes repair hints.
2. **What Struct can't check** (no I/O, this server's own): a monitor whose check would fail before
   its first read, because this build can't run what it uses, is refused with
   `400 invalid_condition` and the error that check fails with ([below](#what-struct-cant-check)).
   A standalone server without a telemetry reader skips this step.
3. **The policy limits on what one check may read**, on every create and
   on an update that admits its condition again: each query reads at most 12 cadences of raw rows,
   unless a rollup serves the time it holds, and one check reads at most 5,000,000 raw rows by
   ClickHouse's `EXPLAIN ESTIMATE` of each query's window (a query whose estimate fails doesn't
   count). The planner's routes are `struct-ql`'s, over the rollup catalog a check reads, and the
   estimates come from `store::telemetry::estimate::estimate_monitor`. A refusal returns
   `400 invalid_condition` with repair instructions. Previews use the same limits.
4. **One real check** of an enabled monitor about to be
   created, and of an update that changes what an enabled monitor reads (its source, document, group
   keys or window: a threshold tune, a rename or a delivery change is not) or turns it back on. It
   runs as a scheduled check runs, with the same reads, settings and 60-second budget, an update's
   with the saved monitor's anomaly bands and each-new-row cursor, and writes nothing. A check that
   finishes, whatever it reads, lets the save go on. One that doesn't refuses it, and nothing is
   saved (`monitor_save_check.check_refusal`): `400 monitor_check_too_heavy` (a query timed out, ran
   out of memory or would read too much, or the check used its whole budget), `400
   monitor_check_failed` (the error every scheduled check would record, such as an unknown metric),
   or `503 monitor_check_unavailable` with `Retry-After: 60` (ClickHouse unreachable or refusing
   queries for capacity, or the installation's Observation encodings unreadable or changing during
   every attempt). An update's check runs before the write; when another write changed what the
   monitor reads meanwhile, the update is refused with `409 monitor_changed_during_check`.

Updates and changes to silences take the advisory lock `monitor-grouping:<schema>:<monitor>`, which the evaluator
holds while it reads the monitor again and writes its result. While a check holds it they are
refused with `409 {"detail": "Monitor grouping/state write is busy; retry."}`, and nothing is
written; the guard is tried once, never waited for. The
busy answer comes before a silence's other refusals (a monitor that is gone, a time that has
passed) and before those of an update that runs no check (a name another monitor has): the route
asks the store whether the guard is held (`MonitorStore::write_guard_busy`) before it reads
anything, and the write takes the guard again for itself. An update that could change what the
monitor queries is validated and checked first. A delete takes no guard.

A check of traces or logs reads the installation's typed Observation records too, as the evaluator's
checks do: the save's check, every point of a preview and of a chart, and the row estimates of the
policy limits and of a preview's plan ([Typed Observation records](#typed-observation-records)).

A condition that reads a named set (`IN catalog('<name>')`) reads the members the server is given,
as the evaluator's host reads them: each set as a timeline, its members on every date of a range
(`Telemetry::with_named_sets`) for the current UTC date. Preview and chart points, save checks
and estimates all use that date, regardless of the point's timestamp. This installation
provides no members for `deprecated_models` and omits the `deprecated_model_usage`
template. Without members, including dates outside the supplied timeline, the
evaluator doesn't check such a condition rather than guess: a save, an update or a preview of it is
refused as one Struct can't check (step 2), and a chart of it is not run (below).

The server rejects that template before a
record is read: a save, and an update that admits it again (turning it on, or a changed window), are
refused with `400` (`Template 'deprecated_model_usage' can't run as a condition:
sourceConfig.template_id: the deprecated_model_usage template has no condition form, …`), and a
preview answers `200` with that error as its `query.error`. A monitor stored with it is listed and read as it is stored, without a card line; its chart is not run, and the
evaluator's checks of it fail, saying the set's members weren't supplied (`tests/save_refusal.rs`).

Each check logs its outcome and duration and reads metric types and log ingestion metadata
as needed. A chart missing named-set members returns `501 not_built_yet` before running
the condition. It may still read the rollup catalog.
### What Struct can't check

A monitor whose check would fail before its first read, because this build of Struct can't run what
it uses, is not saved. This server asks it after the condition's
admission and before the policy limits, of the condition the monitor runs (a template's form as the
condition it expands to), in `routes::monitors_checks::unrunnable`:

- **The question is the evaluator's**, asked as the evaluator asks it:
  `struct_monitors::monitor_evaluation_service::not_ported_before_reading`, the check's own steps up
  to its first read, with the evaluator's host (`struct_monitor_evaluator::join::ProcessHost`: the
  named sets' members the server is given, none here, on this server's clock, in the scope its
  telemetry reader reads in) and its parser.
- **Up to the first read only.** It never makes up what a read would answer, so what a check meets
  only after it has read something is the check's to find. The save then goes on to its other
  checks, which answer as they did before this step:
  - a named set without members (one this server isn't given, or a date past the timeline it is
    given), read by a query that comes after one that reads: the policy limits refuse the save,
    enabled or not, and the preview with `501 not_built_yet`, saying what this build holds of it;
  - a forecast whose `on` reads no query, in a condition whose check reads first (a metric's type,
    for a metrics query): the real check of an enabled monitor, and the preview, stop on it with
    `501 not_built_yet`; a monitor turned off is saved, and turning it on is refused by its real
    check.

  The evaluator's checks of such a monitor fail with the error this step would have quoted.
- **Where.** `POST /monitors/`, enabled or not; `PUT /monitors/{monitor_id}` when it admits the
  condition again (a changed source, document, window, cadence or group keys, or turning the monitor
  back on); and `POST /monitors/preview`, so a person learns it before they save, in the same words.
  The step doesn't run on an update that admits nothing again (a rename, a delivery change, turning
  a monitor off), a delete, a silence, a chart or a preset's expansion: a monitor saved before stays
  editable, and each of its checks fails with the error this refusal quotes.
- **Without a telemetry reader.** The question is asked in the scope the server's telemetry reader
  reads in. A server built on `struct_monitors`' standalone root (`src/installed.rs`) and put
  together without a reader has no scope to ask in, so it skips this step: it refuses nothing, and
  the request goes on to the policy limits as for a condition Struct can check. A create of a
  monitor Struct can't check then answers `201` and saves it with `SaveChecks::Pass`; with
  `SaveChecks::Run`, the default, it answers `500` with `{"detail":"Internal Server Error"}`, as for
  any condition on such a server: the policy limits have no reader to read. With a reader it is
  refused with `400 invalid_condition`, as below. `struct-server` always has a reader. A server
  built on `struct_monitors`' library root (`src/lib.rs`) asks without a reader too, using shared tables.
- **The answer** is the admission's shape, `400 invalid_condition`, with one line: the error the
  evaluator's check of the monitor fails with, word for word
  (`struct_monitors::monitor_conditions::unsupported_error`), which is what a monitor saved before
  shows as its last error, then the fix. Nothing is saved. For a condition whose first query reads
  `catalog('deprecated_models')`, whose members this server isn't given:

  ```json
  {"detail": {
    "code": "invalid_condition",
    "message": "The condition can't be saved:\n- condition: Struct can't check this monitor yet: its check stopped on something Struct doesn't handle yet (the members of named set 'deprecated_models' weren't supplied); write the condition without it",
    "errors": ["condition: Struct can't check this monitor yet: its check stopped on something Struct doesn't handle yet (the members of named set 'deprecated_models' weren't supplied); write the condition without it"]
  }}
  ```

- **What reaches it today,** before a first read: a named set without members, read by the first
  query a check runs, and a forecast whose `on` reads no query (a formula of
  numbers) when nothing is read before it. The admission refuses the evaluator's other refusals
  first, in its own words: a trace operator, and a text the parser has no
  answer for (`this server can't check this formula text`).

### Refusals by query order

| The monitor | This server |
|---|---|
| Its first query reads a named set without members | `400 invalid_condition` during save validation |
| A later query reads such a set | `501 not_built_yet` during policy validation |
| A forecast whose `on` reads no query, nothing read before it | `400 invalid_condition` during save validation, enabled or not |
| The same forecast after a metrics query | Enabled: `501 not_built_yet` from its real check. Turned off: saves it |

`tests/save_refusal.rs` checks creates and updates for each kind of refusal the evaluator names. For
named sets and forecasts whose `on` reads no query it also checks previews, the check's exact error,
and that what a check meets only after a read is left to the save's other checks. A trace operator
and unreadable formula text keep the admission's earlier answer. Refusals save nothing.

## Notification groups

Monitors reference notification groups by ID. Each `notification_groups` row holds destinations
for webhooks, Slack or PagerDuty routing keys.

| Route | Key | What it does | Reads, writes | Limits and exceptions |
|---|---|---|---|---|
| `GET /notification-groups/` | admin | Live groups by name, with how many live monitors attach each; `query` searches names, descriptions, Slack channels, webhook hosts and what the server's receivers let it read of a destination as readers see it (`Receivers::searchable`, never a hidden value) | `notification_groups`, `monitors` | |
| `POST /notification-groups/` | admin | Creates a group: one to 20 destinations, at most 20 receivers, a free name, public `https://` webhooks | writes `notification_groups` | SMS, iMessage and Slack channel lookup by name are unavailable. |
| `GET /notification-groups/{group_id}` | admin | One live group | `notification_groups`, `monitors` | |
| `GET /notification-groups/{group_id}/monitors` | admin | Lists each live monitor that attaches the group once, by name, as its `id` and `name`: disabled monitors are listed, deleted ones are not; 404 when the group is missing or deleted | `notification_groups`, `monitors` | |
| `PATCH /notification-groups/{group_id}` | admin | Changes a group's name, description or destinations; counts the group's receivers again once the hidden values sent back are put back (422 past 20); refuses a change that would push an attached monitor past 20 receivers, and with `expectedUpdatedAt` a group changed since it was read | `notification_groups`, `monitors` | |
| `DELETE /notification-groups/{group_id}` | admin | Soft-deletes a group no live monitor attaches | `notification_groups`, `monitors` | |
| `POST /notification-groups/{group_id}/move-and-delete` | admin | Moves every live monitor that attaches a group to the live groups in `toGroupIds` (one to 20, each counted once), then soft-deletes the group, in one transaction under the groups' guard: each monitor keeps its other groups, in order, and gains each one named that it lacks. Answers `{deleted, movedMonitors}`, the monitors moved by name. Refused, with nothing changed: a group named that is the group itself (400, before the group is looked for), the group missing or deleted (404), a group named that is not live (400, naming each), a monitor that would then attach more than 10 groups (409, checked first) or reach more than 20 receivers (409). The store's move gives its check (`MoveCheck`) each moving monitor with its labels as stored, read in the move's transaction | `notification_groups`, `monitors`; writes both | |
| `POST /notification-groups/{group_id}/test` | admin | Sends a marked test to every receiver of the group (each once, ten at a time, a minute each) and reports each outcome: the test page to a webhook, a message of its own to a Slack channel; nothing is stored | `notification_groups`; sends through the server's receivers (`Receivers::test`), this server's with its `GroupTestSender` | SMS and iMessage sends report that the destination is unconfigured. |

**A Slack destination here** is `{"type": "slack", "config": {"channel": "C0123ABCDE", "botToken":
"xoxb-..."}}`. Each Slack destination carries the bot token of the
installation's own Slack app, stored and masked like a webhook's secret. A channel is given by its id
(`C...` or `G...`) or a Slack link that holds one; a `#name` is refused, because looking a name up
needs a call to Slack this release does not make.

**The test** expands each destination into receivers and sends to each through the server's
receivers (`Receivers::test_receivers`, `Receivers::test`), each receiver once (its first
destination's), ten at a time, the answer in the group's order. Each send, the receivers' own
included, has `GroupTests::attempt_timeout` (a minute unless set) from when it starts: one still
running then is stopped and reported as timed out (`timeout`). This server's send with what the server
gives `App::with_group_tests`: `NotifyGroupTestSender` sends
with struct-notify's webhook, Slack and PagerDuty senders, the evaluator's, and its webhooks may reach
the installation's `webhook_networks` besides public addresses. A webhook gets the alert of a monitor
made for the test (`[Test] <group>`, info, `> 0`, value 1, linking to
`<web_url>/settings?tab=notification-groups`). Webhooks use the usual signing rules.
Slack uses the destination's bot token. PagerDuty receives an `info` trigger followed
immediately by a resolve with the same `dedup_key`. See `tests/group_test_sends.rs`.

- External labels come from the installation's struct-notify configuration.
- **A Slack failure without Slack's answer** (unreachable, timed out) reads "slack send unexpected
  error: " followed by the error detail. The default Slack timeout is 10 seconds.
- A non-JSON Slack response yields `slack send failed: unknown_error` (`slack_error`).
- **Without a web address** (`GroupTests::web_url`), the page links nowhere: its `generatorURL` is
  empty.
- **The request time limit** (60 seconds unless set) covers the whole test: one that runs longer is
  answered `503 Request timed out`.
- **The bytes around the same content**: the Slack post's JSON is written compactly with its keys
  sorted and text that is not ASCII as UTF-8, and each HTTP client sends its own transport headers
  (its user agent, `Accept-Encoding`, the order of `Host`).

## Telemetry

| Route | Key | What it does | Reads | Limits and exceptions |
|---|---|---|---|---|
| `GET /telemetry/describe` | `telemetry:read` | One signal's services, standard fields, attribute and resource keys, or metrics, with their types, units, shares and top values, searched, ranked and paged; or one field's values and spread, or one metric's labels, series and buckets; a traces or logs field a rollup keeps marked `rollup: true`, with a `rollup_note` | ClickHouse: `traces`, `logs`, `metrics_*`, `metric_series_1h`, `rollup_refreshes`, the rollup catalog (`rollup_overflow`, `rollup_refreshes`, `rollup_dimension_changes`), the typed Observation views (`obs_*`); the Observation encodings | Calls the catalog directly. |
| `GET /telemetry/services` | `telemetry:read` | Services that sent telemetry since a time | ClickHouse: `traces`, `logs`, `metrics_*`, `metric_series_1h`, `rollup_refreshes`, `obs_events`, `obs_spans`; the Observation encodings | |
| `POST /telemetry/metric-labels` | `telemetry:read` | One metric's labels over a window and a filter, each with its distinct values in the rolled-up hours; with `valuesOf`, that label's most common values | ClickHouse: `metric_series_1h`, `rollup_refreshes`, `metrics_*` | |
| `GET /telemetry/guide` | `telemetry:read` | The Struct QL guide, or one worked example | none | |
| `GET /telemetry/sessions/filter-options` | admin | Distinct session filter values (`agent_name`, `model`, `tool`, `provider`, span and resource `struct.metadata.*` keys and values) ordered by frequency | ClickHouse: `traces` | |
| `POST /telemetry/query` | `telemetry:read` | Checks a Struct QL query document, runs it, and says how it read | ClickHouse: the views, the typed Observation views, the rollups and the rollup catalog; the Observation encodings | The route ignores the optional `dashboard` field; the dashboard-read operation honours it (below). |

**The reader** decides where every read goes (`store::telemetry::TelemetryReader`). Its read scope
(`TelemetryReader::scope`: the database the views are read in and that the reads naming a database
name, the share of the tables the reads keep to, the attribute keys answers hold back, and the words
texts name the data's place with) is the one every route compiles its statements and writes its
texts in; none chooses a scope of its own. This server's reader is one installation's
(`ClickHouseTelemetry::new`: `ReadScope::single` of the configured database), so no read carries a
setting that names a share of the tables, and none carries a setting besides its own. A reader built
with `ClickHouseTelemetry::scoped` reads in the scope it is given and sends the settings it is given
with every read, after its own, each once, then the share's setting. The settings the answers are
read by are the reader's own (the client's `wait_end_of_query` and
`output_format_json_quote_64bit_integers`, and the typed reads' output settings), as are `database`
and the reads' `param_` names: a reader built to send one of them is refused, and none is built. A
read compiled for another share is refused before anything is sent. Each request sends
each setting once, with the reader's settings last. See `tests/reader_scope_clickhouse.rs`.

**Waiting for room at the login's query cap** (`store::telemetry::room`). A ClickHouse login can be
given a cap on the queries it runs at once (`max_concurrent_queries_for_user`). When ClickHouse
refuses a read at that cap (`TOO_MANY_SIMULTANEOUS_QUERIES`, 202, "for user"), the reader sends it
again after pauses of 0.05 s doubling to 0.5 s, each drawn from its upper half, while the read's wait
for room lasts: `STRUCT_CLICKHOUSE_ROOM_WAIT_SECONDS` (20 unless set,
`ClickHouseTelemetry::with_room_wait`), counted from the read's start, and cut so the call's own
deadline still leaves a whole 30-second query (`room::answer_by`): 5 seconds for a describe call's
reads, of its 35. The setting is an upper bound: each call cuts a wait so its own time still leaves
the read room to run (`room::answer_by_leaving` for a call shorter than a whole query). The services
list's reads wait at most 20 of their 30 seconds; a query document's and a monitor check's or
preview's (`store::telemetry::check`) at most what their 60 seconds leave after a whole query; then a
read still refused is answered busy, never ended by the call's own time. The first
try always goes, no retry starts at or after the wait's end, and a read still refused then gets
ClickHouse's last refusal, which the routes answer `503 telemetry_query_busy` with `Retry-After: 5`. Most reads finish within a second, so a call at a full login usually answers
a little later instead of busy. Only that refusal is waited out: the server's own cap (202 without
"for user"), a full queue (745) and the login's memory total answer busy at once. So do the reads a
call answers without (`room::advisory`): a name check's lookup, the sample of known keys, the rollup
catalog read, a row estimate, the first hour a rollup holds and a preview card's metrics listing are
tried once, and their callers keep their fallbacks. A login with no query cap is never refused this way, so on it nothing changes; `0`
answers busy at once. Dashboard requests follow the same rule.

**The rollup catalog** is read once for concurrent callers using the same reader. The first
request after 50 seconds rechecks a catalog that has coverage. If ClickHouse refuses a read for
capacity, the previous catalog can still serve requests up to its original 60 seconds, counted
from the start of its first read. Another request can recheck after 2 seconds or at expiry,
whichever comes first. This never advances a coverage end or changes which dimensions or source
semantics are allowed. A different overflow or coverage answer before a refusal disqualifies the
old catalog. With no verified coverage, a refusal gives no rollups and the next request tries
again. Other failures and invalid catalogs still give no rollups for 60 seconds. A read under a
dashboard read budget shares no read of the catalog (the dashboard-read operation, below).

**The guide** (`src/routes/condition_guide.json`) derives its version from the served text.
The installation supplies no named sets, so the `named_set` example (`topic=named_set`) says to
list literal values with `IN` instead.

**Services** use the reader's scope. A single installation sends no share setting. Traces and logs are
read through the condition compiler's sources and metrics over every metric table, whole hours from
the hourly rollup once it has run. A read ClickHouse
refuses for capacity (its query cap, a full queue, or the login's memory total) answers
`503 telemetry_query_busy` with `Retry-After: 5`, at the login's query cap
once its wait for room is over (above); any other failure is a
500 without error details.

With the installation's Observation encodings of a signal, the traces and logs statements read its
**typed Observation records** too, under `UNION ALL` (`arrivals::typed_event_arrivals_read`).
This includes services with only Observation records. Results require a stable encoding version
([Typed Observation records](#typed-observation-records)).

**Session filter options** (`store::telemetry::filter_options`) read distinct values from the
`traces` view in the reader's read scope with `max_execution_time = 30`, using
`filter_options::session_filter_options` (`agent_name`,
`model`, `tool`, `provider`, span and resource `struct.metadata.*` keys and values). Keys a read
scope holds back (`ReadScope::hides`) are left out by the statement itself, before the keys are
ranked and cut to `limit`, so a key that is held back never takes a place; one installation's scope
holds none back. Standard attribute kinds keep ClickHouse's Map-column optimizer
workaround (using only `ILIKE` when `search` is non-empty and `!= ''` otherwise, grouping by the
Map element expression), and `metadata_value` and `resource_metadata_value` require a non-empty
`key` (`422`). A read ClickHouse refuses for capacity answers `503 telemetry_query_busy` with
`Retry-After: 5`; any other failure answers 500.

**The catalog** (`store::telemetry::catalog`) answers describe and metric-labels in the reader's scope. A listing part that stops at a ClickHouse limit
(time, memory, bytes read) is named in `discovery_notice` instead of reading as no data; a read
refused for capacity answers `503 telemetry_query_busy`, at the login's query cap once its 5 seconds
of waiting for room are over; any other failed read is the describe
answer's `error` (without the client's URL and the server's version) and a 500 for
the labels. A describe call stops after 35 seconds with 504. The catalog keeps
answers for five minutes, including populated and partial snapshots and the 7-day keys
(`store::telemetry::known`). A complete metric snapshot with no names expires after five seconds
so the next call can see the first export. This applies both to an empty listing and to a miss
when looking up an exact name with `field`. An empty search page from a populated listing keeps
the listing's five-minute lifetime. A traces or logs listing without a service merges the 7-day
keys as `sampled: false` fields. Attribute keys that start with `fixture.` are not listed. Neither is a key the reader's scope holds back (`ReadScope::hides`), attribute or
resource, which Struct QL holds back from results: listings, the 7-day keys (and so a query's
did-you-mean), a metric's detail and the metric labels leave it out, a field's detail answers it as
no field and `valuesOf` refuses it as no label. One installation's scope holds back no key.
`tests/reader_scope_clickhouse.rs` reads records that carry such keys through a reader that holds
them back, on a real ClickHouse.

**Rollup marks.** A traces or logs answer without an `error` gets rollup marks (`catalog::marks`): `rollup: true` on each listed field a rollup keeps (and at the top level
for a field's detail), matched as the planner matches a filter field or group key, by the
expression the name resolves to (`struct-ql`'s `rollups::rollup_fields`), and a `rollup_note` that
names the aggregations a rollup answers, what still reads raw rows and that the plan says what each
query read (`rollups::rollup_aggregations`, `ROLLUP_EXCEPTIONS`, `ROLLUP_TIME_GAPS`). The fields are
matched against the installation's rollup catalog (three reads, kept up to 60 seconds, as the query route
reads it), read in what is left of the 35 seconds less 2 kept for the answer. With under a second
left, a read that doesn't finish in that time, or a catalog that holds no rollup of the signal (a
failed read, or no refresh has run), they are matched against the static catalog, and the note ends
by saying that the installation's own rollup catalog wasn't available. Metrics are never marked: no
query reads a metric rollup yet.

- **Typed Observation rows.** With the installation's Observation encodings of a signal, the
  traces and logs reads add its typed records under `UNION ALL`, check the encodings' version
  after each read (reading again, up to three times, when one was published meanwhile), and refuse
  a capture metadata field's detail (`catalog::Encodings`, the module `typed`, and `struct-ql`'s
  `catalog_typed_branch`); the 7-day keys add the names the encodings give typed records
  (`ConditionCatalog::typed_names`). The route gives the server's source
  ([Typed Observation records](#typed-observation-records)). Trace and log descriptions can load
  the encoding version. Metric descriptions bypass typed encodings.
- **A filter that reads a named set** reads its members as a monitor's check does: the timeline the
  server is given, on the date of the server's clock in UTC. This server is given none, so a filter
  that reads `catalog('deprecated_models')` answers `501 not_built_yet`, as a date past a given
  timeline would. The language's whole hints that name a set this server doesn't hold name what it
  holds instead (`store::telemetry::named_sets::presented_text`): a set the language doesn't know is
  refused with `this build holds no named sets`. Ambiguous filters return `501 not_built_yet`.
- A failed describe read reports ClickHouse errors or a connection failure in `error`.

**The query route** checks its request (a body, a `document`
that is an object of at most 65,536 characters, no `sql`), binds the dashboard variables a request
carries (below), then checks the document: the attribute, resource
and metric names it uses are looked up in the telemetry, one read each, within 2 seconds
(`store::telemetry::names`, `NameChecker`: answers kept 5 minutes, at most 64 lookups at once, a
did-you-mean from the names in a sample of the telemetry, `store::telemetry::known`), and
`validate_condition` checks it against what they found (`struct_ql::validate`), returning validation messages. An attribute name that only the installation's typed Observation records carry exists:
the encodings are read beside the lookups, within the same 2 seconds, and a name missing from
today's maps goes unchecked when they aren't read in time or can't be; a missing name's
did-you-mean includes the names the encodings give. A name not checked in time, or whose lookup
failed, is listed in `namesUnchecked` and the document runs anyway. A valid document runs with
`struct-ql`'s query engine, with the members of the named sets its filters read (those of the
timelines the server is given, none here, on the date of its clock in UTC, as a monitor's check
reads them), with the
installation's Observation encodings (the engine asks for the
version and the encodings, reads typed records beside today's, and runs again when the version
changed meanwhile), with the rollup catalog (three reads, kept up to 60 seconds), the 60-second budget and
call timeout (504), and
`503 telemetry_query_busy` for a read refused for capacity (at the login's query cap, once its wait for
room is over); then `plan` says how each query was read
(one entry per query and way, its segments), ClickHouse's row estimate of each read
(`store::telemetry::estimate`), and what of the range is older than raw rows are kept
(`store::telemetry::plan`). It reads in the reader's read scope, for this server one installation's
(`ReadScope::single` of the configured database): no read carries a setting that names a share of
the tables, typed records carry no share attribute, no attribute is held back from results, and the
reads that name a database name the configured one. Row estimates and the history reads run under
budgets measured with the server's clock.

The query route ignores `dashboard` regardless of its shape. Name checks, row estimates and
request budgets still apply. The route does not widen the step or add dashboard-specific
plan fields. `budgetStop` and `stepWidened` remain null.

**The dashboard-read operation.** `routes::answer_dashboard_read` answers the same request with the
mark honoured, for a caller that has a reader for dashboard reads. It checks the request as the
route does, and the mark too: null, or an object of an `id` and an optional `panel`, each a text of
1 to 200 characters without NUL, and no other key. Its problems come in the model's order, then each
other key in the order it was sent; beside variables they are listed without the values sent. A
request without a mark is answered as the route answers it. A marked read differs in these ways:

- its name lookups start, but none is waited for: a name whose lookup hasn't answered yet is
  `pending` in `namesUnchecked`, and the read runs anyway;
- its run's own reads go through the reader the caller gives, which must read the telemetry's own
  scope (another is refused with a 500 before any read), under the read budget the caller gives
  (`struct_ql::limits::ReadBudget`). Each statement stops at the budget's seconds, a traces or logs
  statement also at its rows read, and the whole read stops its call seconds after the caller says it
  started, the rollup catalog read and the waits for room included. It waits for room at its login's
  query cap only while those seconds still leave a whole statement. The standard budget,
  `DASHBOARD_READ_BUDGET`, is 10 seconds and 10,000,000 rows a statement and 15 seconds in all, so at
  most 5 seconds of waiting. A budget whose seconds or rows aren't positive is refused with a 500
  before any read, since ClickHouse takes a limit of 0 for none;
- a time series with more than 1,500 buckets per series is read at the finest wider step of the
  heatmap's ladder that fits, and `stepWidened` says which;
- a read the budget stopped answers 200 with `error` and `budgetStop` (`telemetry_query_over_budget`,
  the limit, `rows` or `time`, and the same message, naming the budget's numbers), and a plan of every
  read it planned before the stop, also when the stop came at the Observation encodings' version read
  after its reads. A run that raised straight after a statement the budget stopped is answered as
  that stop; a raise after anything else is the document's to fix (`ok: false`), as for a read
  without a mark;
- no row estimate runs, so every `estimatedRows` is null. The plan adds `readRows`, the rows
  ClickHouse reported the run's reads read (null when none reported any), and on each entry that read
  a rollup `rollupsFrom`, from when the rollups it read hold its query's data
  (`struct_ql::rollups::rollups_from`).

The rollup catalog, the name lookups and the first hour each rollup holds are read by the
telemetry's own reader, with its caches. Their statements carry the budget's limits: a cold
catalog's three statements and the first-hour reads stop at the budget's seconds, cut to what is
left of the call, and at its rows, whatever the read's signal, and none is sent with less than a
second left. A kept catalog, before its recheck, answers a marked read with no statement. Otherwise
the marked read reads the catalog itself: no other request joins its reads, and it joins none. A
catalog read the budget stops, at ClickHouse's time or rows or at the call's end, is the read's
stop, with a plan of no read, and keeps nothing, so the next request reads the catalog again. A
whole read is kept for every request after it. `tests/telemetry_dashboard_read.rs` covers the mark's
checks, the budget's stops and words under two budgets, a cold catalog's limits, stops and what it
keeps, the wait for room each budget leaves, the wider step, `readRows` and `rollupsFrom`, and that
a read without a mark is answered as the route answers it.

**Dashboard variables.** A request that carries `variables` beside `document`, even an empty list,
binds selections into the filters before validation (`struct_ql::dashboards::variables`).
A selection is `{name, field, multi, value}`: a text, a number or a boolean, or for a multi-select
variable a nonempty list of them; a request holds at most 20. A value goes only where the parser
places a variable (`field = $v`, `field IN $v`, `hasAny(field, $v)` and `hasAll(field, $v)`), written
as a literal, within the filter's 10,000 characters. A single value `"all"` leaves its predicate out,
and a group left empty goes with it. Without `variables`, `$v` in a filter is ordinary text. The
answer's `boundDocument` is the document that ran. A request with variables that is refused is
answered `422` before any read, without the values sent:

- its own checks (the selections' shape, the request's 65,536 characters, `sql`) list at most 8
  problems, each a type, a place and a reason; a key the caller chose shows as `<key>`, and a
  validator's message that repeats the input reads `Invalid value.`;
- the document's models are checked before any selection, their problems listed the same way under
  `body.document`; a derived field whose `kind` is none of its tags reads `The tag doesn't match any
  of the expected tags: 'extract', 'map', 'template'`, without the kind sent (a `kind` that is a
  list or an object is answered `501`, below);
- a binding the binder refuses (a variable without a selection or where no value can go,
  two selections of one name, a selection of the wrong kind for its place, a filter with a syntax
  error, a picker field the query's signal can't read, a filter over 10,000 characters before or
  after binding) is one problem at `body.variables` with its text;
- a document over 65,536 characters once bound is one problem at `body.document`.

`tests/telemetry_query_variables.rs` covers bindings, refusals and invalid derived field tags.

Validation starts with the query fields in order, using Pydantic-compatible messages and fixes
(`struct_ql::model_errors`), then the model's own checks (`time_series needs step`, unique names, the
outputs, the formulas' groups). The document is read in the order it was sent, so its unknown keys
are listed in that order.

A range's times can be Unix timestamps (seconds, or milliseconds past 2e10, with fractions), read
as Pydantic reads them. A derived field's `extract` pattern is checked for its
scan, the errors Python's `re` raises, one capture group, the size limit. A trace operator is checked
for syntax, queries and `groupBy`; a document whose
trace operators pass is answered `ok: false` with the message, `trace operators isn't supported
yet; …`.

Answered `501 not_built_yet`, with a `message` that names what is not built (`../../../docs/self-hosting/limits.md`
lists the same forms for the people who run the server):

- **The request** (`routes::telemetry_query`): an integer past 128 bits anywhere in the body,
  which Python reads and this server can't read exactly. The message also names `NaN`, an infinity
  and a lone surrogate, but none of those reaches it: the body's first read
  (`validation::decode_body`) answers them `422 json_invalid`, as it does a number past about
  1.8e308 (`1e400`, or an integer of 310 digits) and nesting 128 levels deep, the body itself
  included. For malformed JSON, a 422 `json_invalid` can point inside a literal or number
  because serde_json reports where parsing failed.
- **A filter whose variables the shared parser can't place with certainty**
  (`struct_ql::dashboards::variables`). A syntax error can prevent reliable placement
  of a dashboard variable. In that case the server refuses the query.
- **The document's fields**, where this server can't word the models' refusal as they do
  (`struct_ql::model_errors`, `struct_ql::validate`):
  - a `kind` that is a list or an object, and a monitor the models refuse;
  - a range time written as text the date parser reads in ways this server doesn't, such as a Unix
    timestamp in quotes, or given as a list or an object;
  - a whole number written as text with `_` or a zero fraction (`"1_000"`, `"5.0"`) or of more than
    30 digits, or written with an exponent or a decimal point at a size of 9e18 or more (`1e19`,
    `9e18`, `-9e18`);
  - a whole number other than 0 and 1 written with a decimal point or an exponent where `true` or
    `false` belongs (`2.0`, `-1.0`, `1e3`). There an integer such as `2`, or a fraction such as
    `0.5`, gets the models' error, and `1`, `1.0` and `"yes"` read as `true`;
  - a derived field whose `kind` is a list or an object, a `map` derived field with a key over 128
    characters or over 200 entries, and an `extract` pattern whose repetitions expand past 2^128
    items;
  - a trace operator with a syntax error and, after it, a character the language doesn't have
    (which of the two the parser reports turns on how far it read ahead), or whose count of
    operators turns on how a `NOT` beside a non-ASCII letter is read.
- **A text the shared parser can't read with certainty** (`query::unbuilt`): a filter with a syntax
  error it has no tree for (`(a`, `service.nam)e = 'transcoder'`), and a `having` or formula so long
  that Python's parser could read it differently from one call to the next (more than 700 frames by
  `struct_ql::parse::python_frames`), such as a `having` with 250 `+` signs or a formula of 700
  minus signs.
- **The run** (`store::telemetry::query`): a range anchored to a deployment (this server records no
  deployments), a filter that reads a named set without members (this server is given none), and
  what the query engine refuses as unsupported.

A `raw` result ordered by time reads its range in windows sized by
(`struct_ql::windows`): the reader passes on what ClickHouse's read summary
(`X-ClickHouse-Summary`) says each window read, with the time left of the call's 60 seconds, and
after the first window the run asks once for ClickHouse's `EXPLAIN ESTIMATE` of the rest of the range
(`store::telemetry::estimate::walk_estimates`). When the rest's estimated rows are at most four times
what the first window read, or would take at most a quarter second at its pace past planning, the
rest is read in one more statement; a first window whose timing sample is ignored, below, gives no
pace for that. Otherwise each window is sized for 2 GB and 6 seconds, a fifth of one statement's
caps, and half the time left. These are targets, not bounds: no window is narrower than the first
minute, and the last takes the rest when that is at most half as wide again, so it can read up to
3 GB. The time ClickHouse says the estimate took, planning the same statements without reading
data, is that planning time. Subtract the estimate's planning time before calculating time per row.
If the window's elapsed time after subtracting planning time is no greater than that planning time, ignore its timing sample.
When every timing sample is ignored, ordinary windows still use elapsed time, including planning, to
target 6 seconds or half the remaining budget, whichever is less. A rest-of-range read chosen
because its estimated row count is small is read at once only if the estimate's planning time plus
the first window's time past planning, scaled to the rest's rows, fits that target; otherwise it
uses the same fallback. The minute floor and remainder slack still apply.
An estimate ClickHouse doesn't give leaves the walk sizing from the summaries alone. Without the
estimate's time, a window narrower than the last, as when the time left runs down, is sized by a
fixed cost and a rate drawn through the narrowest and widest windows the walk timed, so the
planning that a narrower window still pays isn't spread over the wider windows' range. The
estimate waits for room at the login's query cap as the run's reads do, under the same deadline
(`store::telemetry::room::answer_by`). That estimate is no read of the plan, which
estimates the windows the run read. A reader without summaries (the in-memory one) walks by its rows
alone. A query that groups or filters by a derived field reads raw rows, and its plan says
so first: `derived field #code is computed from each raw row, which rollups
don't keep`, whatever rollups the installation holds.

## Typed Observation records

Every read of traces or logs these routes make reads the installation's typed Observation records
alongside other rows: a monitor's save-time check, the points of a preview and of a chart, the row estimates of
the policy limits and of a preview's plan, the query route's run, its name checks and their
did-you-mean, describe's listings and field details, and the services listing. The evaluator's
checks read them the same way, from the same tables.

- **The encodings.** The server gives its telemetry the Observations' own encodings
  (`Telemetry::with_encodings`, `store::telemetry::encodings`), so a publication through the API
  raises the version every read sees. The version is read at every use; the encodings, and the
  catalog typed reads compile with, only when it has changed. A server built without them refuses
  to start, naming them. Metrics have no typed records: a read of metrics alone reads no encodings.
- **One version per answer** (`with_current_encodings`). A read is kept only when the version read
  after it is the one it compiled with; a new version runs it again with the new encodings while its
  budget lasts. Encodings that can't be read, or a version that changes during every attempt, fail
  the read as a failed ClickHouse read does: a monitor's check records `Observation encodings
  unavailable: ...` (a save's check answers `503 monitor_check_unavailable`), the query route and
  describe give it as the answer's `error`, and the services listing answers 500. An each-new-row
  check that fails so emits no row and keeps its cursor; one run again starts from it.
- **Deadlines in the store.** Every read of the encodings is due by its caller's deadline, and
  PostgreSQL ends it there itself (`statement_timeout`, set in each of its transactions): a read
  waiting on a lock, say a migration's, gives its connection back at its caller's deadline, not when
  the lock goes. The read runs in a task of its own (`encodings::due_by`), so no statement is
  dropped while PostgreSQL still runs it, not even when the server answers the request at its own
  limit first: the connection comes back through the statement's error, its transaction rolled
  back. A read past its deadline is the caller's own time-budget error.
- **Names.** An attribute name that only typed records carry exists for the query route's checks: the
  encodings are read beside the name lookups, within the same 2 seconds, and a name missing from
  today's maps is unchecked rather than unknown when they aren't read in time or can't be. The names
  the encodings give typed records join the 7-day keys (`ConditionCatalog::typed_names`), so they are
  suggested for a misspelled name and listed by describe as unsampled keys. One read of those names
  runs at a time, which concurrent name checks and the catalog share
  (`ConditionCatalog::shared_typed_names`); it runs to its end
  within 10 seconds whoever waits, and the next caller after it reads the version again.
- **Row estimates.** A monitor's statements are estimated with their typed side (`struct-ql`'s
  `MonitorStatements::with_observations`), so `observation_events` and `observation_spans` count as
  raw rows in the policy limit of 5,000,000; when the encodings can't be loaded no query is estimated. The query route estimates the statements its run sent, the typed ones included.

| Test | What it checks |
|---|---|
| `tests/typed_reads.rs` | Each path's rules over an encoding source and a reader that answers from no database: one version per answer, a rerun for a new version, the errors of encodings that can't be read or keep changing (on a clock the source moves, so the number of attempts is known), the plan's estimates of the statements a run sent, an each-new-row check that runs again from its stored cursor and keeps it when the encodings fail or their version read after it fails or runs past the budget, and one read of the names shared by concurrent checks and the catalog |
| `struct-store`'s `tests/typed_reads_stores.rs` (ignored) | Over PostgreSQL 16 behind PgBouncer and ClickHouse 26.6, with the encodings of a built publication: the encoding version's table locked while more requests than the pool has connections read the encodings, each answering by its deadline or the server's limit, no session left waiting on the lock or holding a transaction, every connection back in the pool and other routes answering before the lock goes (without the store's deadline the saves answer 500 once the pool is spent); and each-new-row checks of log lines and Observation events after a stored cursor, each row once, a publication during a check, failures that keep the cursor, and a saved monitor's update refused 503 with nothing stored changed |
| `struct-server`'s `tests/end_to_end.sh` | In the shipped server, after a native batch lands, the query route returns its records, a preview of a monitor on them and its chart count them, and the monitor fires with a signed webhook |

Trace and log descriptions reuse encodings cached by version. The installation runs one
name read at a time. Metric descriptions do not use this cache.
