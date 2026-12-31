# struct-evaluator

Struct's monitor evaluator for one installation: it checks every enabled monitor at its cadence
against the telemetry in ClickHouse, keeps each monitor's firings in PostgreSQL, and sends the
alerts a firing owes (its page, its reminders and its all-clear) through Struct's senders, a signed
webhook, Slack and PagerDuty (`struct-notify`). The server runs it as its `evaluator` role.

It runs on one installation's tables: the monitor tables of `struct-store`'s migrations in one
PostgreSQL schema, and the telemetry tables of `struct-telemetry`'s in one ClickHouse database.
Nothing moves an installation between evaluators, so every copy of the evaluator works on all of
it, and copies are kept apart by leases:

| What | How |
|---|---|
| A due monitor | Leased for 60 s by the copy that claims it, renewed while its check runs. At most 10 checks hold a lease at once, across every copy. A copy that dies leaves its leases to run out, and another takes the monitors up again |
| A check's writes | Each is fenced by the check's lease: a check whose lease was lost writes nothing. A firing's change and the alert it owes commit together |
| An alert | A row of the delivery queue, sent oldest first per firing under a lease of its own, at least once per receiver, retried on a schedule (no sooner than a receiver's own `Retry-After`) for up to 24 hours |
| Housekeeping | One leased job every six hours: stale pending firings closed, old firings, ledger rows and finished alerts deleted, missing all-clears queued again |

A check of a point waits until the point's telemetry is assumed to have landed:
`STRUCT_EVALUATOR_ASSUMED_LAG_SECONDS` (120 s), plus 30 s.

## Configuration

From the environment (`src/settings.rs` lists each variable with its default):

| Variable | Default |
|---|---|
| `STRUCT_POSTGRES_URL` | required |
| `STRUCT_POSTGRES_SCHEMA` | `struct` |
| `STRUCT_CLICKHOUSE_URL`, `_USER`, `_PASSWORD`, `_DATABASE` | `http://127.0.0.1:8123`, `default`, empty, `default` |
| `STRUCT_CLICKHOUSE_CA_FILE` | none: ClickHouse's certificate is checked against public certificate authorities only. With an `https://` URL only; a file that can't be used stops the start |
| `STRUCT_EVALUATOR_ASSUMED_LAG_SECONDS` | `120` |
| `STRUCT_EVALUATOR_CHECKS`, `STRUCT_EVALUATOR_DELIVERIES` | `16` checks and `4` alerts at once |
| `STRUCT_EVALUATOR_POSTGRES_CONNECTIONS` | `10`, plus 3 the loops keep |
| `STRUCT_EVALUATOR_NAME`, `_DRAIN_SECONDS` | the host and process id, `240` |
| `STRUCT_WEB_URL` | none: alerts carry no links |
| `STRUCT_WEBHOOK_CA_FILE`, `STRUCT_WEBHOOK_ALLOWED_NETWORKS` | none: public receivers with public certificates only |
| `STRUCT_SLACK_API_URL` | `https://slack.com/api/` |
| `STRUCT_SLACK_CHART_FONT` | `/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf`: the alert card chart's font; without it, cards have no chart |

No cache, queue or service token is needed. `STRUCT_KAFKA_BROKERS` is accepted, but the consumer
lag is not read yet: the lag is assumed.

A monitor's receivers are its `delivery_configs` and the destinations of its notification groups:
`{"type": "webhook", "config": {"url": "https://...", "hmac_secret": "...", "headers": {...}}}`,
`{"type": "slack", "config": {"channel": "C0123456789", "bot_token": "xoxb-..."}}` and
`{"type": "pagerduty", "config": {"routing_key": "<32 hex digits>", "region": "us"}}`. A Slack
receiver posts with its destination's bot token. One channel is one receiver, keyed
`slack:<channel>` as the hosted service keys it, whatever tokens name it: it posts with the first
destination's token, and its key stays when a token is replaced. A PagerDuty receiver posts Events
API v2 events with its routing key, one receiver per key. Each receiver reached is written to
`monitor_notifications`, which the checks read to know whether a firing's all-clear is owed and
when a reminder is due.

A Slack receiver gets Struct's alert card where the hosted service would post one and this release
has it: a firing of the threshold family on a condition monitor, or on a monitor made from one of
the installation's templates, whose card is worded with the template's display name from the API's
template catalog. A monitor with a `groupBy` gets one card in each channel for its groups, the
hosted service's roll-up: the first group's page posts it, a later group's joins it (the card then
reads as several groups, with their series read from the API's monitor chart), and the last
group's all-clear closes it; the card spaces and counts its own reminders. A firing of an anomaly
monitor gets the hosted service's unusual-value card: worded from the firing's facts, against the
band the monitor learned. A monitor that alerts when something stops arriving, and any monitor's
no-data alert, gets the "went quiet" card: how long nothing came and the last log line, read with
query documents made from the monitor's condition. A no-data alert never joins its groups' card,
as it does in the hosted service: while that card is open, it keeps the plain message. The
delivery's sender
runs the card's life with `struct-alerts` (`src/delivery/cards.rs`): it
posts the card on the page; at each reminder the checks offer, it edits the card with the current
value and replies in its thread when the reminder is this receiver's (its interval passed) or the
value got worse; and it closes the card in place on the all-clear, except for a monitor deleted or
disabled, whose card stays as it last read (the hosted service's rule). A reminder the card already
replied with, as when its edit failed, only edits the card when it is tried again. The card's state is kept on the firing, in
`evaluation_details.slack_cards.<channel>`, under a 60-second lease, by the hosted service's own
statements, so a restart in the middle of a life goes on with the same card. A firing whose row the
card can't read sends its Slack receivers nothing: their sends fail and are tried again. Each card
send, and each failed edit between reminders, is logged as a plain send is (`alert delivered`,
`alert not delivered`, with `card="send"` or `card="refresh"`). The card has no mute menu unless
its destination holds its Slack app's signing secret (`config.signing_secret`). Then
`src/delivery/clicks.rs` (`CardClicks`, which `struct-server` serves at
`POST /webhook/slack/interactivity`) takes the menu's clicks: each signed with that secret within
five minutes, as Slack signs them, and acting only on the card stored on the firing for that
destination's channel, through the card's change under its lease. Without `STRUCT_WEB_URL` the card
has no **Open in Struct** button. It has the hosted service's trend chart when
the chart font loads and the destination's bot token has the `files:write` and `files:read` scopes
(asked of Slack's `auth.test`, remembered for ten minutes): the chart is drawn by `struct-alerts-png`,
uploaded as a file shared nowhere, and edited into the card once Slack can show it, within the
hosted service's 10-second chart budget. Otherwise the card reads as it did without charts, and
that is logged once. Every other Slack
alert is the plain message, and so are the reminders and the all-clear of a firing whose plain
message began a thread before (`evaluation_details.slack_threads`).

## Running it

```rust
let settings = struct_evaluator::Settings::from_env()?;
let exit_code = struct_evaluator::run(settings).await; // until SIGTERM or SIGINT, then it drains
```

`examples/evaluator.rs` is that, with logs to stdout. The tables must be at their head first:
`examples/store_migrate.rs` applies `struct-store`'s, and `struct-telemetry`'s `examples/migrate.rs`
ClickHouse's.

Run this way, the evaluator reports no readiness: it opens no port and serves no `/readyz`. To run
the evaluator on its own with a readiness check, run the server's `evaluator` role
(`struct-server evaluator`): its `/readyz` answers 200 once the first round of checks has run.

## Tests

Run these commands from the workspace root.

```bash
cargo test -p struct-evaluator          # unit tests: settings, receivers, the queue's answers; no database
cargo clippy -p struct-evaluator --all-targets --all-features -- -D warnings
```

### On real databases

`scripts/proof.sh` runs the evaluator on private containers: PostgreSQL 16 with only
`struct-store`'s tables, ClickHouse with only `struct-telemetry`'s, a threshold monitor on error
spans, and a stand-in HTTPS webhook receiver and Slack Web API (`examples/receiver.rs`) that keeps
every request. Its header lists its steps; a run looks like this:

```bash
cargo build -p struct-evaluator --examples && cargo build -p struct-telemetry --example migrate
cd crates/struct-evaluator
export PROOF_DIR=/tmp/proof DOCKER="sudo -n docker"
scripts/proof.sh up && scripts/proof.sh audit
scripts/proof.sh seed 3                  # a monitor breached for three minutes
scripts/proof.sh start evaluator-a       # pages within a minute, all-clear about four minutes later
scripts/proof.sh state                   # the firing, the alerts, the ledger, what the receiver got
scripts/proof.sh kill evaluator-a        # or stop; start another; mode hold 40 holds a send
scripts/proof.sh seed 2 m_slack checkout slack  # a monitor whose alerts go to the stand-in Slack
scripts/proof.sh mode ratelimit 42       # the next post is answered 429, Retry-After: 42
scripts/proof.sh checks                  # every claim and checked point, and by which process
scripts/proof.sh down
```

`tests/sender_pg.rs` runs the native sender on PostgreSQL against the stand-in receiver: an
each-new-row batch closing, a reminder per receiver interval, a closed firing's reminder dropped, a
deleted group's all-clear, and a held ledger row ending the attempt by its lease.

`tests/cards_pg.rs` runs the alert card through the native sender on PostgreSQL against the
stand-in Slack, each delivery by a sender of its own as after a restart: a threshold card posted,
worse, reminded, edited and closed; a firing paged as the plain message before keeping it; an
anomaly card posted and closed; a "went quiet" card posted from the telemetry it reads, or without
it when the reads fail, and closed; a grouped monitor's no-data alert carded from its own group's
telemetry, and as the plain message while its groups' card is open; alerts that keep the plain
message (a forecast among them); each
Slack failure the card tells apart (`ok: false` for a channel the app left, a channel gone, a
refused token, a deleted message; a 429 with `Retry-After`; a 5xx; a timeout) failing the delivery
with the card kept; a reminder whose edit fails, replied once, its next attempt only editing the
card; the log lines of a failed send and a failed refresh; and a sender that dies between Slack
taking the post and the card's state being stored. `tests/cards_replay_pg.rs` replays the hosted
service's recorded threshold lives (`struct-alerts`' `tests/golden/cards.jsonl`) through the native
sender and compares the Slack calls of each step Python made as a card with Python's (a step Python
sent as the plain message only for something sent that isn't a card); a life that differs is named
in the test with what it differs in, and the stored card state and each delivery's outcome aren't
compared. `STRUCT_CARDS_REPLAY_REPORT=<file>` writes what it compared. Both take
`STRUCT_EVALUATOR_TEST_POSTGRES_URL`, as `tests/sender_pg.rs` does, and run with `-- --ignored`.

`tests/end_to_end.rs` runs the evaluator in-process on real databases (its header says how): a
monitor that pages and clears through a signed webhook, and an all-clear the API's monitor store
queued when a person resolved a paged firing, sent once by the queue's poll. Both check that no log
line names a share of the tables (the monitor loops' `fakes::logs::naming_a_share`).
[`scripts/store-tests.sh`](../../scripts/store-tests.sh), run from the workspace root, runs these suites and
`tests/write_guard_pg.rs` with the other crates' tests that need a store.

The [single-installation PostgreSQL tests](../struct-monitor-evaluator/src/installation/one_installation_pg.rs)
exercise the store and its control statements. The full store test script prepares an isolated
database for them. For a manual run, set `ONE_INSTALLATION_TEST_URL` to a disposable database
with migrations applied in schema `struct`. Run the tests serially because each clears the monitor tables.
