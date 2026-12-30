---
title: "Settings"
description: "Look up environment variables, defaults and supported settings."
---

Every setting is an environment variable, given with `-e NAME=value` to `docker run`. A blank value
counts as unset, except `STRUCT_CLICKHOUSE_PASSWORD`, which is taken as it is, spaces and all.

To change a setting, remove the container and run it again with the new value. The data volume
keeps everything else.

## Wrong settings

Struct checks its settings when it starts. A wrong value, or settings that do not fit together,
stop the container with exit code 2 and one line for each problem. Most are found before anything
starts:

```text
[supervisor] struct-supervisor 0.1.0
[supervisor] setting: STRUCT_PORT must be a port number from 1 to 65535, not "eighty".
[supervisor] setting: STRUCT_CLICKHOUSE_USER is set but STRUCT_CLICKHOUSE_URL is not. The bundled ClickHouse makes its own login at every start; set STRUCT_CLICKHOUSE_URL to use an external ClickHouse, or unset STRUCT_CLICKHOUSE_USER.
[supervisor] not starting: correct the settings above; the image's README lists them
```

The others are found a few seconds later, by the step that updates the database tables:

```text
[schema] struct-server: these settings are not usable, so nothing was started:
[schema]   STRUCT_API_MAX_BODY_BYTES is "abc", not a whole number from 1024 to 1073741824
[supervisor] schema: struct-server migrate exited with code 2: a setting is wrong; its message is above
[supervisor] stopped: a setting is wrong; exit code 2
```

The settings of monitor checks, `STRUCT_EVALUATOR_*`, are read last, when Struct starts serving. A
wrong one stops the server with an error in the logs, such as
`STRUCT_EVALUATOR_CHECKS must be between 1 and 256, not 0`. The supervisor starts the server
again, and after the sixth failure the container stops with exit code 1.

## Seeing the settings in use

Struct has no command that prints its settings. Its logs show what matters when it starts:

- The supervisor's second line names the way it runs:

  ```text
  [supervisor] PostgreSQL bundled; ClickHouse external at http://clickhouse:8123, database default; Kafka not set; data directory /var/lib/struct
  ```

  With Kafka, it names the brokers, the protocol and the topics instead of `Kafka not set`:
  `Kafka kafka-1:9092 over PLAINTEXT, topics struct-* (telemetry goes through it)`. With
  `STRUCT_CLICKHOUSE_CA_FILE`, the ClickHouse part adds
  `trusting the certificate authorities in <file>`.

- Struct's own start lines show its address (`struct-server is serving`, with `address`), its
  telemetry limits and where telemetry goes (`ingest is ready to serve`, with `writes_to`), and its
  monitor checks (`struct_evaluator.started`, with `checks`, `deliveries` and
  `assumed_lag_seconds`).

No log line shows a password or a key.

## Where Struct listens

| Variable | Default | What it does |
|---|---|---|
| `STRUCT_PORT` | `8080` | The port for the web app, the API, telemetry, `/readyz` and `/healthz`: 1 to 65535. Publish it with `-p` |
| `STRUCT_INGEST_PORT` | Unset: telemetry uses `STRUCT_PORT` | A port of its own for telemetry, with its own `/readyz` and `/healthz`. Publish it too |
| `STRUCT_LISTEN_ADDRESS` | `0.0.0.0` | The IP address Struct listens on inside the container |

## Data and keys

| Variable | Default | What it does |
|---|---|---|
| `STRUCT_DATA_DIR` | `/var/lib/struct` | Where Struct keeps what must survive a restart: an absolute path. Mount a volume here |
| `STRUCT_ADMIN_KEY_FILE` | Unset: Struct makes a key at first start | A file that holds the administrator key to use: `ak-` and 43 base64url characters. At each start it replaces the stored key. See [Keys](keys.md#give-your-own-administrator-key) |
| `STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE` | Unset: no secret can be sealed or opened | A file that holds the key Struct seals stored secrets with (AES-256-GCM): standard base64 of 32 random bytes, as `openssl rand -base64 32` writes it. Mount the file into the container, and give every copy that shares a PostgreSQL the same one. Scrape endpoints' sign-ins and synthetic monitors' headers are sealed with it; webhook secrets, Slack tokens and PagerDuty routing keys are stored as given. A file that is missing, can't be read or holds anything else stops the start with exit code 2, and the message names neither the file nor what it holds. Keep it apart from your backups: see [What to back up](backups-and-upgrades.md#what-to-back-up) |
| `STRUCT_INSTALLATION_ID` | `local` | Written into signed keys and emitted as `scope.scopeId` in Observation runtime descriptors: 1 to 64 letters, digits, `_` or `-`. Changing it invalidates signed API keys |
| `STRUCT_API_KEY_ISSUANCE` | `legacy` | `legacy` issues the original API and ingest key formats, `signed` issues scoped `sk-v1.` keys on both routes, and `paused` stops creation without stopping verification. See [Choosing an issuance mode](keys.md#choosing-an-issuance-mode) |

## PostgreSQL

| Variable | Default | What it does |
|---|---|---|
| `STRUCT_POSTGRES_URL` | Unset: the PostgreSQL inside the image runs | An outside PostgreSQL, as a `postgres://` or `postgresql://` URL with its user, password, host, port and database. The database must exist. When set, the PostgreSQL inside does not run |
| `STRUCT_POSTGRES_SCHEMA` | `struct` | The schema that holds Struct's tables, made if it is missing: 1 to 63 lowercase letters, digits and underscores, not starting with a digit or with `pg_` |
| `STRUCT_POSTGRES_CONNECTIONS` | `10` | The most connections the server opens to PostgreSQL, 1 to 1000. Monitor checks open their own besides (see `STRUCT_EVALUATOR_POSTGRES_CONNECTIONS`). A change of an SLO holds one connection while it writes on another, so with `1` every SLO change is refused as busy (`409`) |

## ClickHouse

| Variable | Default | What it does |
|---|---|---|
| `STRUCT_CLICKHOUSE_URL` | Unset: the ClickHouse inside the image runs | An outside ClickHouse's HTTP interface: `http://` or `https://`, a host and an optional port, and nothing else. With `https://`, ClickHouse's certificate must come from a public certificate authority, or from one in `STRUCT_CLICKHOUSE_CA_FILE`: see [ClickHouse over TLS](running.md#clickhouse-over-tls). When set, the ClickHouse inside does not run |
| `STRUCT_CLICKHOUSE_USER` | None | The login on the outside ClickHouse. Required with `STRUCT_CLICKHOUSE_URL`, and refused without it |
| `STRUCT_CLICKHOUSE_PASSWORD` | Empty | That login's password. Refused without `STRUCT_CLICKHOUSE_URL` |
| `STRUCT_CLICKHOUSE_CA_FILE` | Unset: public certificate authorities only | A file of PEM certificates to trust as well, for an outside ClickHouse whose certificate your own authority signed. Mount the file into the container. Only with an `https://` `STRUCT_CLICKHOUSE_URL`: refused without one, and with `http://`. A file that is missing, can't be read or holds no certificate stops the start with exit code 2, naming the file. Struct, its monitor checks and the collector inside the image all trust it |
| `STRUCT_CLICKHOUSE_DATABASE` | `default` | The database that holds Struct's tables, made if it is missing: letters, digits and underscores, not starting with a digit |
| `STRUCT_CLICKHOUSE_ROOM_WAIT_SECONDS` | `20` | How long an API read is sent again while ClickHouse refuses it at the login's query cap (`max_concurrent_queries_for_user` in the login's settings profile), 0 to 600. A read still refused then is answered busy (`503`, `telemetry_query_busy`). 0 answers it busy at once. A login without a query cap is never refused this way, so it changes nothing there. The wait is an upper bound: each call cuts it so its own time still leaves the read room to run, and a read still refused then is answered busy. Describe's reads wait at most 5 seconds, the services list's 20, and a query document's or a monitor check's or preview's at most 30, less as the call's time runs out |
| `STRUCT_CLICKHOUSE_FLUSH_MAX_MS` | `1000` | The longest ClickHouse's buffer timer may hold Struct's Observation inserts before it writes them to disk as one part, 1 to 10000 milliseconds. ClickHouse writes sooner when inserts are sparse (its adaptive timer). A longer wait makes fewer, larger parts, so ClickHouse spends less CPU merging them at high rates, and rows become readable later. Writing the part and any retry add to when rows can be read. Sent as `async_insert_busy_timeout_max_ms` with each buffered insert, so it also applies to an outside ClickHouse |
| `STRUCT_CLICKHOUSE_FLUSH_MAX_BYTES` | `67108864` (64 MiB) | How many bytes of waiting Observation inserts make ClickHouse write its buffer at once, from 16777216 (16 MiB, maximum individual insert) to 1073741824 (1 GiB). It is when a buffer is written, not a limit on ClickHouse's memory: ClickHouse keeps one buffer per kind of insert and still holds a buffer it is writing while the next one fills. Sent as `async_insert_max_data_size` with each buffered insert |
| `STRUCT_CLICKHOUSE_INSERTS_IN_FLIGHT` | `2048` | Without Kafka: how many Observation inserts Struct sends ClickHouse at once, 1 to 65536. Each insert stays open until ClickHouse writes it, and ClickHouse holds memory for each one, so this bounds what a backlog of small batches can ask of ClickHouse after an outage. Keep it below ClickHouse's `max_concurrent_queries` (4000 in the image). With Kafka, Struct holds 64 |
| `STRUCT_CLICKHOUSE_INSERT_BYTES_IN_FLIGHT` | `1073741824` (1 GiB) | Without Kafka, this bounds Observation insert bodies and reserved workspace for Native conversion and sorting. Choose a value from 16 MiB to 64 GiB. Queued batches, request bodies and other process allocations use additional memory. Allow for these when sizing the server. ClickHouse holds several times the bytes it is sent, so on a machine with less than about 16 GB that also runs ClickHouse, set `268435456` (256 MiB). With Kafka, Struct holds 64 MiB |
| `STRUCT_CLICKHOUSE_HTTP_PORT` | `8123` | The HTTP port of the ClickHouse inside the image. Refused with `STRUCT_CLICKHOUSE_URL` |
| `STRUCT_CLICKHOUSE_TCP_PORT` | `9000` | The native port of the ClickHouse inside the image, which `clickhouse client` uses. Refused with `STRUCT_CLICKHOUSE_URL` |

Without Kafka, Struct groups whole event batches for up to one second, stopping before the next batch would exceed 64 MiB or one quarter of `STRUCT_CLICKHOUSE_INSERT_BYTES_IN_FLIGHT`, whichever is smaller. Groups have no row-count limit. A batch larger than that threshold goes alone. Struct sends each group directly to ClickHouse, so the two flush settings above apply only to buffered inserts.

The threshold bounds what a group collects, not each part ClickHouse writes, and parts can be smaller: a group that spans several days is written as one part per day, a smaller `STRUCT_CLICKHOUSE_INSERT_BYTES_IN_FLIGHT` makes smaller groups, and when the writer has no room to join batches, each goes as its own insert.

With no backlog and healthy dependencies, grouping adds up to one second; queueing, lookups, writes and retries add further delay. So new events are usually searchable within about a second while the writer keeps up, and later during a backlog or while ClickHouse is unavailable.

### Memory

Give the Struct container at least 4 GiB of memory, and more for high rates: ClickHouse, PostgreSQL and the collector share the container with the server. Without Kafka, the sizes above and below estimate how much the server holds in flight, most of them sized from the machine: the queue, the request bodies in flight, the gzip bodies being unpacked, `STRUCT_INGEST_UNPACKED_BYTES` and `STRUCT_CLICKHOUSE_INSERT_BYTES_IN_FLIGHT`. Their sum is an estimate for sizing, not a ceiling on the process. Add a few hundred MiB for the rest of the process, and allow for what these settings do not cover:

- The writer remembers the seed of each batch it stored for 300 seconds, so that a resent batch is stored once. This grows with the number of batches arriving each second and has no setting.
- A batch that counts more than all of `STRUCT_INGEST_UNPACKED_BYTES` runs alone and may go past it.

On 2 cores and 4 GiB the settings add up to about 1.7 GiB, or about 1 GiB with `STRUCT_CLICKHOUSE_INSERT_BYTES_IN_FLIGHT` at `268435456`, as this page advises below 16 GB. On 6 cores and 32 GiB they add up to about 4.2 GiB.

## The collector inside the image

| Variable | Default | What it does |
|---|---|---|
| `STRUCT_COLLECTOR_PORT` | `4318` | The collector's OTLP over HTTP port, where Struct hands it telemetry |
| `STRUCT_COLLECTOR_HEALTH_PORT` | `13133` | The collector's health check, which the supervisor reads |
| `STRUCT_COLLECTOR_MEMORY_LIMIT_MIB` | `512` | The most memory the collector should use, in MiB, from 128 to 1048576. Above 60% of it, the collector refuses new data until it has room again |
| `STRUCT_COLLECTOR_URL` | Set by the image | Where Struct sends telemetry to the collector. The image sets it; setting it yourself is refused |

The ports of the collector and of the ClickHouse inside listen on 127.0.0.1 inside the container
only. Change them only if they clash with something, as they can with `--network host`. Every port
must be different.

## Kafka

These settings put your own Kafka or Redpanda between ingest and the writers. See
[Your own Kafka or Redpanda](kafka.md).

| Variable | Default | What it does |
|---|---|---|
| `STRUCT_KAFKA_BROKERS` | Unset: no Kafka. Ingest hands telemetry straight to the collector, and Observation batches to a queue in Struct's memory | Your Kafka or Redpanda, as `host:port` pairs separated by commas, such as `kafka-1:9092,kafka-2:9092`. Ingest then writes OTLP telemetry and Observation batches to Kafka, and answers once the brokers have them. The collector reads the telemetry from there into ClickHouse, and Struct's Observation consumer the batches. The other Kafka settings are refused without this one |
| `STRUCT_KAFKA_TOPIC_PREFIX` | `struct-` | Put before the name of every topic and consumer group Struct uses, so that several installations can share one Kafka: at most 200 letters, digits, `.`, `_` and `-` |
| `STRUCT_KAFKA_SECURITY_PROTOCOL` | `PLAINTEXT` | How Struct reaches the brokers: `PLAINTEXT`, `SSL` (TLS), `SASL_PLAINTEXT` (a login) or `SASL_SSL` (a login over TLS) |
| `STRUCT_KAFKA_SASL_MECHANISM` | Unset | Required with `SASL_PLAINTEXT` and `SASL_SSL`, refused with the others: `PLAIN`, `SCRAM-SHA-256` or `SCRAM-SHA-512` |
| `STRUCT_KAFKA_SASL_USERNAME` | Unset | Required with `SASL_PLAINTEXT` and `SASL_SSL`, refused with the others: the login's user |
| `STRUCT_KAFKA_SASL_PASSWORD` | Unset | Required with `SASL_PLAINTEXT` and `SASL_SSL`, refused with the others: the login's password, taken as it is, with any spaces at its ends. No log line shows it |
| `STRUCT_KAFKA_CA_FILE` | Unset: the certificate authorities the image trusts | With `SSL` or `SASL_SSL`, refused with the others: a file of PEM certificates to check the brokers' certificates against, for brokers your own authority signed. Mount the file into the container |

## Alerts

| Variable | Default | What it does |
|---|---|---|
| `STRUCT_WEBHOOK_ALLOWED_NETWORKS` | Unset: public addresses only | Networks that webhooks may reach although they are not public, separated by commas, such as `10.0.0.0/8,192.168.1.20` |
| `STRUCT_WEBHOOK_CA_FILE` | Unset: public certificate authorities only | A file of PEM certificates to trust as well, for webhook and Slack receivers whose certificate your own authority signed. Mount the file into the container |
| `STRUCT_SLACK_API_URL` | `https://slack.com/api/` | Slack's Web API: an `https://` address that ends in `/`. Change it only if your Slack's API has another address |
| `STRUCT_SLACK_CHART_FONT` | `/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf`, which the image installs | The TrueType font the Slack alert card's chart is drawn in. Read at the start; if it can't be read, cards have no chart and Struct logs that once |
| `STRUCT_WEB_URL` | Unset: messages link nowhere | An `http://` or `https://` address that links in alerts and the Slack alert card's **Open in Struct** button start with: the address people open the web app at, such as `https://struct.example.com`. It is also the start of every [invitation and password reset link](accounts.md#invite-people). Unset, the card has no **Open in Struct** button, and an invitation or reset link starts with the address its request was sent to |

There is no setting for a Slack bot token, and Struct does not read `STRUCT_SLACK_BOT_TOKEN`: each
Slack destination holds the token that its alerts and its test are posted with. The command-line
client reads `STRUCT_CLI_SLACK_BOT_TOKEN` for the channels its flags add, and sends it in their
destinations; the server never reads that variable either. See
[Slack destinations](monitors-and-alerts.md#slack-destinations).

## Synthetic monitors and metric scrapes

Synthetic monitors and metric scrape endpoints send their requests with these settings, which
Struct reads and checks at every start. Each kind of request has settings of its own. Neither
takes the other's or the webhooks' (`STRUCT_WEBHOOK_*`), and webhooks take neither's.

| Variable | Default | What it does |
|---|---|---|
| `STRUCT_SYNTHETIC_ALLOWED_NETWORKS` | Unset: public addresses only | Networks that synthetic monitors' requests may reach although they are not public, separated by commas, such as `10.0.0.0/8,192.168.1.20` |
| `STRUCT_SYNTHETIC_CA_FILE` | Unset: public certificate authorities only | A file of PEM certificates to trust as well, for sites whose certificate your own authority signed. Mount the file into the container |
| `STRUCT_SCRAPE_ALLOWED_NETWORKS` | Unset: public addresses only | Networks that metric scrapes may reach although they are not public, separated by commas, such as `10.0.0.0/8,192.168.1.20` |
| `STRUCT_SCRAPE_CA_FILE` | Unset: public certificate authorities only | A file of PEM certificates to trust as well, for endpoints whose certificate your own authority signed. Mount the file into the container |

Whatever the networks list, these requests never reach link-local addresses (`169.254.0.0/16` and
`fe80::/10`, where cloud metadata services answer), the cloud metadata addresses and names outside
them, the names `localhost` and `*.localhost`, or unspecified, broadcast and multicast addresses.
Each certificate file must be a regular file, or a link to one, of at most 1 MiB. A list entry that
is not an IP address or network, or a file that is missing, can't be read, is not a regular file,
is larger or holds no usable certificate, stops the start with exit code 2. The message names the
setting, and for a list the entry's place in it, never the value or the file.

## Monitor checks

| Variable | Default | What it does |
|---|---|---|
| `STRUCT_EVALUATOR_ASSUMED_LAG_SECONDS` | `120` | How long telemetry may take to arrive: a check of a moment waits this long after it, and 30 seconds more. 0 to 86400. See [When alerts arrive](monitors-and-alerts.md#when-alerts-arrive) |
| `STRUCT_EVALUATOR_CHECKS` | `16` | Monitor checks this copy runs at once, 1 to 256 |
| `STRUCT_EVALUATOR_DELIVERIES` | `4` | Alerts this copy sends at once, 1 to 64 |
| `STRUCT_EVALUATOR_POSTGRES_CONNECTIONS` | `10` | The connections that checks open to PostgreSQL, 6 to 200. Struct opens 3 more for the work around the checks |
| `STRUCT_EVALUATOR_NAME` | The host name and the process ID | The name this copy uses when it takes a monitor to check. The logs show it |
| `STRUCT_EVALUATOR_DRAIN_SECONDS` | `240` | How long checks and sends in progress may take to finish when Struct stops, 0 to 3600. Struct cuts it to `STRUCT_SHUTDOWN_TIMEOUT_SECONDS` less one second |

Monitor checks have no port of their own, and Struct does not read
`STRUCT_EVALUATOR_READINESS_PORT`: `/readyz` reports on them, on `STRUCT_PORT`. A server that runs
only the `evaluator` role (`STRUCT_ROLE=evaluator`) serves `/readyz` and `/healthz` there too:
`/readyz` answers `503` until its first round of checks has run, then `200`. See
[Health checks](running.md#health-checks).

## Limits and waits

| Variable | Default | What it does |
|---|---|---|
| `STRUCT_INGEST_MAX_IN_FLIGHT` | 32 per CPU core, at least `64` (see below) | Telemetry requests served at once, 1 to 1000000. One more gets `503` with `Retry-After: 2` |
| `STRUCT_INGEST_QUEUE_BYTES` | 32 MiB per CPU core or 1/64 of memory, whichever is more, at least `67108864` (64 MiB) (see below) | Without Kafka: how much of the Observation batches waiting to be written to ClickHouse Struct holds in memory, from 16 MiB to 4294967295 bytes. When full, ingest answers `503`. With Kafka, the batches wait in Kafka, and this setting does nothing |
| `STRUCT_INGEST_UNPACKED_BYTES` | 256 MiB per CPU core, at least `268435456` (256 MiB) (see below) | Without Kafka: how much memory the Observation batches being written to ClickHouse may take once unpacked, from 16 MiB to 1099511627776 bytes (1 TiB). Batches waiting for room keep their place in the queue, which answers `503` once it is full. A batch that counts more than the whole setting runs alone and may go past it. How a batch is counted is below. With Kafka, this setting does nothing |
| `STRUCT_INGEST_GZIP_BODIES` | 4 per CPU core, at least `8` (see below) | Compressed (gzip) request bodies Struct unpacks at once, 1 to 4096. Rebuilding an Observation batch in the older compact format (`SOC1`) takes one of the same places. One more gets `503` with `Retry-After: 1`. Each can take up to 34 MiB of memory while it is unpacked |
| `STRUCT_INGEST_NATIVE_BATCHES` | `on` | `off` refuses Observation batches in the native format (`SOC2`) with `503`. Those in the older compact format (`SOC1`) are still taken |
| `STRUCT_API_MAX_IN_FLIGHT` | `512` | API requests served at once, 1 to 1000000. One more gets `503`. The [MCP server](mcp.md) at `/mcp` serves as many requests again, and its tools' calls take the API's places |
| `STRUCT_API_MAX_BODY_BYTES` | `4194304` (4 MiB) | The largest API request body, from 1024 to 1073741824 bytes. A larger one gets `413` |
| `STRUCT_API_REQUEST_TIMEOUT_SECONDS` | `60` | How long one API request may run, 1 to 3600. Then it is stopped with `503`. The same holds for one request to `/mcp`, its key's check included |
| `STRUCT_STORE_WAIT_SECONDS` | `60` | How long a start waits for PostgreSQL and ClickHouse to answer, and for Kafka when it is set, 0 to 3600 |
| `STRUCT_MIGRATION_LOCK_WAIT_SECONDS` | `300` | How long a start waits while another copy updates the database tables, 0 to 86400 |
| `STRUCT_SHUTDOWN_TIMEOUT_SECONDS` | `7` | How long the server may take to stop, 1 to 3600. The supervisor gives it one second more. A longer value makes the whole container's stop longer by as much, so raise `--stop-timeout` too |

Without a setting, the ingest queue, requests in flight and gzip bodies grow with the machine. Struct
counts the CPU cores and memory it may use, including a container's CPU and memory limits, and
takes the smaller of two sizes. The queue first takes the larger of its share per core and 1/64 of
memory:

| Setting | Per core | Or, if more | Memory cap | Never below |
|---|---|---|---|---|
| `STRUCT_INGEST_QUEUE_BYTES` | 32 MiB | 1/64 of memory | 1/32 of memory | 64 MiB |
| `STRUCT_INGEST_MAX_IN_FLIGHT` | 32 | | 1/32 of memory at 2 MiB a request | 64 |
| `STRUCT_INGEST_GZIP_BODIES` | 4 | | 1/16 of memory at 34 MiB a body | 8 |

For example, on 8 cores and 32 GiB of memory the queue holds 512 MiB, and Struct serves 256
requests and unpacks 32 gzip bodies at once. On 2 cores and 8 GiB the values are 128 MiB, 64 and 8.

Struct also checks the structure of each all-native (`SOC2`) Observation batch larger than 16 KiB
and within the 1 MiB batch limit on a separate thread: two batches a CPU core at once, and never
fewer than 4, so 16 on 8 cores. One more gets `503` with `Retry-After: 2`. Compact (`SOC1`) batches
take the gzip-body places above instead. Each check takes microseconds, but on a machine where
ClickHouse is busy merging it can wait much longer for a core, so the extra places keep those pauses
from refusing batches. Each place holds one batch of at most 1 MiB while it is checked, so the
batches held come to at most max(4, 2 × cores) MiB, not counting the check's own small
allocations. There is no setting for this count.
The queue is what lets Struct ride out a few seconds when ClickHouse writes slowly without refusing
data. The consumer keeps a batch charged to the queue until all its required writes finish,
including OTLP requests and dead letters. For event batches at about 73 bytes an event, 512 MiB
covers about 7 seconds of 1 million events a second. The memory share is there because a machine
that also runs ClickHouse gives Struct fewer cores than the rate it writes at would need.

When the queue is 90% full, Struct refuses new Observation batch requests with `503` before reading
them, so senders retry instead of waiting. Every 10 seconds in which it refused any, it logs one
warning, `Observation batches refused: the queue is full`, with how many it refused in those 10 seconds (`refused`) and since it started (`refused_total`). These are counted apart
from requests refused for `STRUCT_INGEST_MAX_IN_FLIGHT`. An interval with no refusals produces no
warning.

The log line `ingest is ready to serve` shows the values in use. Set a variable to fix its value.

Without a setting, `STRUCT_INGEST_UNPACKED_BYTES` grows with the machine. Struct counts the CPU
cores and memory it may use, including a container's CPU and memory limits, and takes 256 MiB a
core, at most 1/16 of memory, and never less than 256 MiB: 2 GiB on 8 cores and 32 GiB, 512 MiB on
2 cores and 8 GiB. A queued batch is packed: written, it takes about twelve times as much memory, or more for many small records,
so this bound keeps a slow ClickHouse from having every queued batch unpacked at once. A batch's dead letters are stored only after its metrics and logs are accepted, so while the collector is unreachable they wait too, with Kafka as well. The log line
`the Observation consumer reads ingest's queue` shows the value in use. Set the variable to fix it.

Each batch counts, before it is unpacked, the largest of 12 times its size in the queue, what
framing its records takes (up to 32 bytes for each 2-byte record) and what its records decode to
(640 bytes a record or span contribution, 32 bytes a value, and text such as the service name that
each stored row repeats), plus 4 KiB. It keeps that until its events and spans are stored and its
metrics and logs are accepted, then keeps only what its refused records' dead letters need until
they are stored too. So the setting limits how much is unpacked at once, not the most one batch
can take.

## The MCP server

| Variable | Default | What it does |
|---|---|---|
| `STRUCT_MCP_ALLOWED_ORIGINS` | Unset: none | Browser origins that may call the [MCP server](mcp.md) at `/mcp`, such as `https://agent.example.com,http://localhost:3000`, separated by commas. A port left out is the scheme's own (443 or 80). A request whose `Origin` header names another origin is refused with `403`. Agents and command-line clients send no `Origin` |

## The web app

| Variable | Default | What it does |
|---|---|---|
| `STRUCT_WEB_DIR` | `/usr/share/struct/web`, the build in the image | The web app's build, served on `STRUCT_PORT` at every path outside `/api`, `/mcp` and `/.well-known`. Set it to an empty value to serve no web app. A directory that can't be read, has no `index.html` or holds more than 4096 files or 256 MiB stops the start |

## Accounts

| Variable | Default | What it does |
|---|---|---|
| `STRUCT_SESSION_COOKIE_SECURE` | `on` | `off` sends the [sign-in](accounts.md) cookie without `Secure`, so a browser keeps it over plain HTTP to an address other than `localhost` or `127.0.0.1`. Only for testing: anyone on the network can then read the cookie |

## Logs

| Variable | Default | What it does |
|---|---|---|
| `STRUCT_LOG_FORMAT` | `json` | Struct's own log lines: `json`, one object per line, or `text`, for a person at a terminal |
| `RUST_LOG` | `info,rmcp=warn` | Which of Struct's log lines are written, such as `warn`, `debug`, or `info,struct_ingest=debug`. The default leaves out the MCP library's (`rmcp`) own lines below `warn`: it writes three for every request to `/mcp`, whose tool calls the API's own lines show |

A telemetry read that fails is logged with ClickHouse's error code and name, or with what failed
in reaching ClickHouse or reading its answer: a log line never holds the statement, the values it
was sent with, or the rows ClickHouse answered.

## Others

| Variable | Default | What it does |
|---|---|---|
| `STRUCT_ROLE` | `all` | Which parts of Struct the server runs: `all`, `ingest`, `api` or `evaluator`. Every example in these pages runs `all` |
