# struct-server

The Struct server: one binary that brings PostgreSQL and ClickHouse to the schema it carries, then
runs Struct's roles in one process. The Struct image runs it; it also runs on its own, next to a
PostgreSQL, a ClickHouse and an OpenTelemetry collector.

```sh
struct-server            # every role in one process
struct-server ingest     # one role: all, ingest, api or evaluator (or STRUCT_ROLE)
struct-server migrate    # bring PostgreSQL and ClickHouse to head, then exit
struct-server migrate --unlock HOLDER   # clear a ClickHouse migration lock a dead process left
```

| Role | Runs |
|---|---|
| `all` | Ingest, the Observation consumer on the batches it queues, the API, and the evaluator with the synthetic monitors' schedule |
| `ingest` | Ingest, and the Observation consumer on the batches it queues in this process, or in Kafka |
| `api` | The HTTP API, and the MCP server at `/mcp` |
| `evaluator` | The monitor evaluator, and the synthetic monitors' schedule, which writes each run's points where ingest hands telemetry on (`STRUCT_COLLECTOR_URL`, or Kafka) |

Exit codes: 0 when it stopped as asked or had nothing to run, 1 when it could not start or a role
failed, 2 when the command line or a setting is wrong.

## Settings

Every setting is an environment variable, read when the server starts; a blank value counts as
unset. A value that is not what its variable takes, or settings that contradict each other, stop
the start with exit code 2 and one line per problem, each naming its variable. No message ever
holds a password.

Ingest's queue, requests in flight and gzip bodies, and the bound on the Observation consumer's
unpacked batches, default to sizes taken from the cores and memory the process may use, its CPU
quota and cgroup memory limit included ([machine.rs](src/machine.rs)). The ingest limits never fall
below the earlier fixed values. The start line `ingest is ready to serve` names the values in use
and the machine they were sized for.

| Variable | Default | What it does |
|---|---|---|
| `STRUCT_ROLE` | `all` | The role to run when no argument names one: `all`, `ingest`, `api` or `evaluator` |
| `STRUCT_DATA_DIR` | `/var/lib/struct` | An absolute path. The administrator key is written here at first start |
| `STRUCT_LISTEN_ADDRESS` | `0.0.0.0` | The IP address the server listens on |
| `STRUCT_PORT` | `8080` | The HTTP port: the API, ingest (unless `STRUCT_INGEST_PORT` is set), `/readyz` and `/healthz`. `0` takes a free port, which the log names |
| `STRUCT_INGEST_PORT` | Unset: ingest shares `STRUCT_PORT` | A port of ingest's own, with its own `/readyz` and `/healthz` |
| `STRUCT_POSTGRES_URL` | Required | The PostgreSQL that holds the keys, monitors, SLOs and Observations: a `postgres://` or `postgresql://` URL with its user, password and database. `?host=/path` reaches a Unix socket |
| `STRUCT_POSTGRES_SCHEMA` | `struct` | The schema the tables live in, made if it is missing: lowercase letters, digits and underscores |
| `STRUCT_POSTGRES_CONNECTIONS` | `10` | The most connections the server's own pool opens to PostgreSQL; the evaluator opens its own besides (below). A change of an SLO holds one while it writes on another, so with `1` every SLO change is refused as busy (409) |
| `STRUCT_CLICKHOUSE_URL` | `http://127.0.0.1:8123` | ClickHouse's HTTP interface: `http://` or `https://`, a host and an optional port, and nothing else |
| `STRUCT_CLICKHOUSE_USER` | `default` | The login the server uses on ClickHouse |
| `STRUCT_CLICKHOUSE_PASSWORD` | Empty | That login's password |
| `STRUCT_CLICKHOUSE_CA_FILE` | Unset: public certificate authorities only | With an `https://` `STRUCT_CLICKHOUSE_URL` only: a PEM file of certificate authorities that ClickHouse's certificate is also checked against, for a ClickHouse whose certificate a private authority signed. It is read before anything starts, and a file that is missing, can't be read or holds no usable certificate stops the start. The migrations, the API's reads, the Observation consumer's writes and the evaluator's checks all trust it |
| `STRUCT_CLICKHOUSE_DATABASE` | `default` | The one database every role uses, made if it is missing: letters, digits and underscores. The migrations create the tables there, the Observation consumer writes there, and queries and monitors read it. Give the collector the same one |
| `STRUCT_CLICKHOUSE_ROOM_WAIT_SECONDS` | `20` | How long a read someone waits on is sent again when ClickHouse refuses it at its login's query cap (`max_concurrent_queries_for_user`), 0 to 600; then it is answered busy (`503`). 0 answers busy at once. An upper bound: a call's own time cuts it to leave the read room to run (describe 5 s, the services list 20 s, a query or a monitor's check at most 30 s) |
| `STRUCT_CLICKHOUSE_FLUSH_MAX_MS` | `1000` | How long ClickHouse may hold buffered Observation inserts before it writes them as one part (`async_insert_busy_timeout_max_ms`, with ClickHouse's adaptive timer, which writes sooner when inserts are sparse), 1 to 10000, inside the writer's 30 s insert timeout. Longer waits make fewer, larger parts and less merge work, and delay when rows can be read |
| `STRUCT_CLICKHOUSE_FLUSH_MAX_BYTES` | `67108864` (64 MiB) | How many bytes of waiting Observation inserts make ClickHouse write its buffer at once (`async_insert_max_data_size`), from 16 MiB, the largest individual buffered insert, to 1 GiB. A flush threshold, not a limit on ClickHouse's memory |
| `STRUCT_CLICKHOUSE_INSERTS_IN_FLIGHT` | `2048` | Without Kafka: how many Observation inserts the server sends ClickHouse at once, 1 to 65536. Each stays open until ClickHouse writes it. Keep this under ClickHouse's `max_concurrent_queries`. With Kafka the server holds 64 |
| `STRUCT_CLICKHOUSE_INSERT_BYTES_IN_FLIGHT` | `1073741824` (1 GiB) | Without Kafka, the budget for Observation insert bodies and reserved Native conversion and sorting workspace, from 16 MiB to 64 GiB. Queued batches, request bodies and other process allocations use additional memory. With Kafka the server holds 64 MiB |
| `STRUCT_COLLECTOR_URL` | `http://127.0.0.1:4318` | The OpenTelemetry collector's OTLP over HTTP endpoint, where ingest hands telemetry on |
| `STRUCT_KAFKA_BROKERS` | Unset: ingest hands telemetry straight to the collector, and Observation batches to its in-process queue | A Kafka or Redpanda, as `host:port` pairs separated by commas. Ingest then writes OTLP telemetry and all-native Observation batches to its topics and answers once the brokers have them; the collector reads the telemetry into ClickHouse, and the Observation consumer the batches (Kafka, below) |
| `STRUCT_KAFKA_TOPIC_PREFIX` | `struct-` | Put before the name of every topic and consumer group Struct uses there, so installations can share one Kafka: letters, digits, `.`, `_` and `-` |
| `STRUCT_KAFKA_SECURITY_PROTOCOL` | `PLAINTEXT` | How the brokers are reached, as Kafka names it: `PLAINTEXT`, `SSL` (TLS), `SASL_PLAINTEXT` (a login) or `SASL_SSL` (a login over TLS) |
| `STRUCT_KAFKA_SASL_MECHANISM` | Unset | With `SASL_PLAINTEXT` or `SASL_SSL`, and then required: `PLAIN`, `SCRAM-SHA-256` or `SCRAM-SHA-512` |
| `STRUCT_KAFKA_SASL_USERNAME` | Unset | With `SASL_PLAINTEXT` or `SASL_SSL`, and then required: the login's user |
| `STRUCT_KAFKA_SASL_PASSWORD` | Unset | With `SASL_PLAINTEXT` or `SASL_SSL`, and then required: the login's password |
| `STRUCT_KAFKA_CA_FILE` | Unset: the system's certificate authorities | With `SSL` or `SASL_SSL`: PEM certificates the brokers' certificates are checked against, for brokers a private authority signed |
| `STRUCT_WEBHOOK_ALLOWED_NETWORKS` | Unset: public addresses only | Networks a webhook may reach although they are not public, such as `10.0.0.0/8,192.168.1.20`, separated by commas. The API accepts a monitor or notification group whose webhook resolves there, and the evaluator delivers to it |
| `STRUCT_WEBHOOK_CA_FILE` | Unset: public certificate authorities only | PEM certificates that receivers' TLS (webhooks and Slack) is also trusted with, for receivers a private authority signed. The evaluator sends alerts with them, and the API sends a notification group's test with them |
| `STRUCT_SLACK_API_URL` | `https://slack.com/api/` | Slack's Web API, an `https://` address ending in `/`, when the installation's Slack is elsewhere. The evaluator and the notification group test post there |
| `STRUCT_WEB_URL` | Unset: messages link nowhere | The web app's address, an `http://` or `https://` URL, that links in alerts and in a notification group's test message start with |
| `STRUCT_WEB_DIR` | Unset: no web app | A build of the web app, a directory with `index.html`, served on `STRUCT_PORT` at every path outside `/api`, `/mcp` and `/.well-known` when the API runs. It is read once at start; one that can't be read, has no `index.html` or holds more than 4096 files or 256 MiB stops the start. The image sets it to `/usr/share/struct/web` |
| `STRUCT_SYNTHETIC_ALLOWED_NETWORKS` | Unset: public addresses only | Networks synthetic monitors' requests may reach although they are not public, such as `10.0.0.0/8,192.168.1.20`, separated by commas. Theirs alone: webhooks and scrapes have settings of their own. Link-local addresses and cloud metadata services stay refused whatever it lists |
| `STRUCT_SYNTHETIC_CA_FILE` | Unset: public certificate authorities only | PEM certificates that synthetic monitors' requests also trust, for sites a private authority signed: a regular file, or a link to one, of at most 1 MiB. It is read before anything starts, and a file that can't be read, is not a regular file, is larger or holds no usable certificate stops the start |
| `STRUCT_SCRAPE_ALLOWED_NETWORKS` | Unset: public addresses only | Networks metric scrapes may reach although they are not public, such as `10.0.0.0/8,192.168.1.20`, separated by commas. Theirs alone: webhooks and synthetic monitors have settings of their own. Link-local addresses and cloud metadata services stay refused whatever it lists |
| `STRUCT_SCRAPE_CA_FILE` | Unset: public certificate authorities only | PEM certificates that metric scrapes also trust, for endpoints a private authority signed: a regular file, or a link to one, of at most 1 MiB. It is read before anything starts, and a file that can't be read, is not a regular file, is larger or holds no usable certificate stops the start |
| `STRUCT_ADMIN_KEY_FILE` | Unset: a key is made at first start | A file that holds the administrator key to use (`ak-` and 43 base64url characters). It replaces a stored one, which is how to rotate it |
| `STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE` | Unset: no secret can be sealed or opened | A file that holds the key Struct seals stored secrets with (AES-256-GCM): standard base64 of 32 random bytes, as `openssl rand -base64 32` writes it. It is read before anything starts, and a file that can't be read or holds anything else stops the start. Scrape endpoints' sign-ins and synthetic monitors' headers are sealed with it; webhook secrets, Slack tokens and PagerDuty routing keys are stored as given. Back it up apart from the database: what it sealed can't be opened without it |
| `STRUCT_INSTALLATION_ID` | `local` | Written into every signed key: 1 to 64 letters, digits, `_` or `-`. Changing it invalidates signed API keys |
| `STRUCT_API_KEY_ISSUANCE` | `legacy` | New API and ingest keys: `legacy` keeps the original formats, `signed` creates scoped signed API keys, `paused` stops creation without stopping verification |
| `STRUCT_STORE_WAIT_SECONDS` | `60` | How long a start waits for PostgreSQL and ClickHouse to answer before it gives up |
| `STRUCT_MIGRATION_LOCK_WAIT_SECONDS` | `300` | How long a start waits while another process holds a database's migration lock, then gives up; for ClickHouse's lock the error names the holder and how to clear it |
| `STRUCT_SHUTDOWN_TIMEOUT_SECONDS` | `7` | How long a stop may take, from the signal to the exit. The image gives the server 8 seconds |
| `STRUCT_INGEST_MAX_IN_FLIGHT` | 32 per core, at most what 1/32 of memory holds at 2 MiB each, at least `64` | OTLP and Observation requests ingest serves at once; one more gets a retryable 503 before its body is read |
| `STRUCT_INGEST_QUEUE_BYTES` | 32 MiB per core or 1/64 of memory, whichever is more, at most 1/32 of memory, at least `67108864` (64 MiB) | Without Kafka: what the in-process queue of Observation batches may hold until the Observation consumer has written them, at least 16 MiB; a full queue answers a retryable 503 |
| `STRUCT_INGEST_UNPACKED_BYTES` | 256 MiB per core, at most 1/16 of memory, at least `268435456` (256 MiB) | Without Kafka: what the Observation consumer's unpacked copies of queued batches may hold while they are written, at least 16 MiB. Each batch counts the largest of 12 times its queued size, what framing its records takes (up to 32 bytes per 2-byte record) and what its records decode to (640 bytes a record or span contribution, 32 a value, and the text each row repeats), plus 4 KiB, until its typed inserts and OTLP requests are acknowledged; it then keeps only what its dead letters need until they are written. The rest wait in the queue. A batch counting more than the whole bound runs alone and may go past it |
| `STRUCT_INGEST_GZIP_BODIES` | 4 per core, at most what 1/16 of memory holds at 34 MiB each, at least `8` | Gzip request bodies ingest decodes at once, and compact (`SOC1`) Observation batches it rebuilds, 1 to 4096; one more gets a retryable 503 |
| `STRUCT_INGEST_NATIVE_BATCHES` | `on` | `off` answers every all-native Observation batch with a retryable 503 before it is queued for the Observation consumer |
| `STRUCT_API_MAX_IN_FLIGHT` | `512` | API requests served at once; one more gets 503. The MCP server at `/mcp` serves as many again, its tools' calls taking the API's places |
| `STRUCT_API_MAX_BODY_BYTES` | `4194304` (4 MiB) | The largest API request body; a larger one gets 413 |
| `STRUCT_API_REQUEST_TIMEOUT_SECONDS` | `60` | How long one API request may run before it is stopped with 503, and one request to `/mcp`, its key's check included |
| `STRUCT_MCP_ALLOWED_ORIGINS` | Unset: none | Browser origins that may call the MCP server at `/mcp`, such as `https://agent.example.com`, separated by commas. A request whose `Origin` header names another is refused with `403`; agents and command-line clients send none |
| `STRUCT_SESSION_COOKIE_SECURE` | `on` | `off` sends the sign-in cookie without `Secure`, so a browser keeps it over plain HTTP to an address other than `localhost` or `127.0.0.1`. Only for testing: anyone on the network can then read the cookie |
| `STRUCT_LOG_FORMAT` | `json` | `json`, one object per line, or `text` for a person at a terminal |
| `RUST_LOG` | `info,rmcp=warn` | Which log lines are written, as `tracing`'s filter reads it, such as `info,struct_ingest=debug`. The default leaves out the MCP library's (`rmcp`) own lines below `warn` |

The evaluator takes the PostgreSQL and ClickHouse settings and `STRUCT_KAFKA_BROKERS` above, and
reads settings of its own: `STRUCT_EVALUATOR_*` (how many checks and sends run at once, the lag it assumes, its drain),
besides `STRUCT_WEB_URL` (where links in alerts point), `STRUCT_WEBHOOK_CA_FILE`,
`STRUCT_WEBHOOK_ALLOWED_NETWORKS` and `STRUCT_SLACK_API_URL`, which the API's notification group
test reads too, and `STRUCT_SLACK_CHART_FONT` (the font of the Slack alert card's chart). A Slack
alert is posted with the bot token of its destination, as the group's test is.
`struct-evaluator`'s settings module lists them with their defaults. Values its settings parser
refuses stop the start before any store is touched, with exit code 1. Receiver certificates
(`STRUCT_WEBHOOK_CA_FILE`) are read when the evaluator starts, after the stores; one it cannot use
also ends the process with 1. The evaluator opens PostgreSQL connections of its own, besides the
server's `STRUCT_POSTGRES_CONNECTIONS`: `STRUCT_EVALUATOR_POSTGRES_CONNECTIONS` (10) for its checks
and 3 for its loops, so 23 in all with the defaults. Its drain is cut to fit
`STRUCT_SHUTDOWN_TIMEOUT_SECONDS`. It is ready, on `/readyz`, once its first round of checks has
run.

Ingest and the API share one port by default: ingest's paths are `/v1/traces`, `/v1/logs`,
`/v1/metrics` and `/v1/observations/batches`, and the API's are under `/api/`. An SDK and the
command-line client can both be pointed at the same address.

The API keeps the installation's keys, Observations, monitors, notification groups, the monitors'
latest checks and the SLOs in PostgreSQL, and its telemetry routes read ClickHouse's database. A start that
cannot give the API every one of these stores fails, naming the missing ones, rather than serve
routes that would answer 500. Publishing Observations (`/api/observations/drafts/{id}/publish`)
builds the configuration SDKs download in the background, retried every 5 seconds until it is
built, and stores each definition's encodings beside it.

Ingest forwards OTLP to the collector, which writes it to ClickHouse; with `STRUCT_KAFKA_BROKERS`
set, ingest writes it to Kafka instead, and the collector reads it from there ([Kafka](#kafka)). A
compact Observation batch is rebuilt into OTLP logs against the encoding definitions that publishing
an Observation stored in PostgreSQL, then takes the same path. An all-native batch is checked by its framing, queued in the
process and answered 202; the Observation consumer then checks each record against its definition,
read from PostgreSQL, and writes events and spans as typed rows to ClickHouse, health records and
metric points as OTLP to the collector, and each refused record as a dead letter in
`observation_dead_letters`. Ingest's queue counts a batch until the consumer has written it, so a
consumer that cannot write fills the queue, and ingest then answers new batches with a retryable
503. A batch that was answered 202 and not yet written when the process dies is lost, as OTLP the
collector accepted and had not yet written is when there is no Kafka. With Kafka, batches go
through it too, and survive the process ([Kafka](#kafka)).

Without Kafka, the server groups whole event batches for up to one second or until the next
batch would exceed 64 MiB or a quarter of `STRUCT_CLICKHOUSE_INSERT_BYTES_IN_FLIGHT`, whichever
comes first. A group has no row limit. It inserts these groups directly. With no backlog and
healthy dependencies, grouping adds up to one second; queueing, lookups, writes and retries add
further delay. After each start, with or without Kafka, initial event writes wait until
ClickHouse's clock passes client creation plus the insert timeout (30 seconds on the server), and
longer while earlier inserts or asynchronous work remain unsettled, so an insert the previous run
left on its way is stored or refused first. The ClickHouse flush settings apply only to buffered
inserts.
A batch above the grouping threshold that fits one insert goes alone as RowBinary.

The dead letters' table, `observation_dead_letters`, is one of the telemetry migrations
(`0040_observation_dead_letters.sql` in struct-telemetry).

## Kafka

With `STRUCT_KAFKA_BROKERS` set, ingest writes OTLP telemetry and all-native Observation batches to
the operator's Kafka or Redpanda instead of handing them on in the process. The collector reads the
telemetry from there into ClickHouse, and the Observation consumer the batches. Copies of the server
then share one queue: any copy's collector and consumer write what any copy's ingest took, and what
ingest answered for stays in Kafka when the copy that took it dies.

**Topics.** Seven, each named with `STRUCT_KAFKA_TOPIC_PREFIX` as the prefix: one per OTLP signal
and encoding, `<prefix>otlp-<signal>-<encoding>`, and `<prefix>observation-batches`. With the
default prefix they are `struct-otlp-traces-proto`, `struct-otlp-traces-json`, the same for
`metrics` and `logs`, and `struct-observation-batches`. Every start where ingest runs, and
`migrate`, makes the ones that are missing, with 12 partitions, the brokers' default replication and
`max.message.bytes` of 20 MiB, and leaves the ones that exist as they are. A login that may not
create topics needs them made beforehand, with at least that `max.message.bytes`. Records are kept
for the brokers' default retention: what no collector or consumer has read by then is deleted with
the rest. Struct sets no `min.insync.replicas`: with `acks=all`, a record is on as many brokers as
the topic's in-sync replicas, so set it on the brokers or the topics to have each record on more
than one.

**Writing.** Ingest checks each request as it does without Kafka, then writes its decoded body as
one record, with no headers, and answers once every in-sync replica has the record (`acks=all`,
idempotent): 200 for OTLP, 202 for an Observation batch. A record the brokers have not taken within
10 seconds gets a retryable 503, at most 11 seconds after ingest began to write it, and one larger
than the topic takes gets 413. A 503 does not mean the record was not written: a broker that was
only slow may still store it, and the sender's retry is then a repeat that ClickHouse drops (below).
The retry of a batch is a new record, though, so two of its outputs are stored again: its dead
letters, which carry the record's partition, offset and time, and the metric points of its header,
which carry that time. Ingest checks every 30 seconds that it may see the batch topic, and answers
batches with a retryable 503 while it may not.

**Reading.** The collector reads the OTLP topics with six consumer groups, named
`<prefix>collector-<signal>-<encoding>`: with the default prefix, `struct-collector-traces-proto`
and so on. It inserts each record into ClickHouse and commits its offset only once the insert has
returned. The Observation consumer reads the batch topic as the group `<prefix>observations`, one
batch at a time, and commits a batch only once its typed rows and dead letters are in ClickHouse and
its health records and metric points are in the `otlp-logs-proto` and `otlp-metrics-proto` topics,
which the collector reads with the rest. A batch waiting out an outage keeps its partition for up to
24 hours rather than hand it to a copy that would wait the same way. A new group starts at the
oldest record kept. Each copy's collector and consumer join the same groups, so the copies share the
partitions. A copy that stops leaves the groups at once; one that dies keeps its partitions until
10 seconds pass without its heartbeat, and the other copies then take them. While ClickHouse does
not answer, a collector keeps the records it is writing in memory: up to 256 KiB for each partition
it reads, or one record when that one is larger, and the next batch it fetched. With records near
the 16 MiB a body may decode to and one copy reading all 72 OTLP partitions, that is over a
gigabyte, so give the collector memory for the partitions each copy reads
(`STRUCT_COLLECTOR_MEMORY_LIMIT_MIB` in the image), or run more copies.

**What is delivered.** At least once. A request ingest answered is in a record the brokers have,
and that record is committed only after what it holds is stored: when a collector, a consumer or
their copy dies, or ClickHouse does not answer, the record stays in the topic and a reader of the
group reads it again. An OTLP record, or an Observation batch's spans, read again is inserted
again as the same INSERTs, which ClickHouse drops as a repeat while they are within the tables'
deduplication window (Retried inserts, under [Start](#start)). An Observation batch's events go
into combined inserts whose bodies differ from one reading to the next: the consumer recognises
the batch by its seed and the positions ClickHouse stores, within the retention and handover
limits the [Kafka guide](../../docs/self-hosting/kafka.md#what-is-delivered) describes. A batch
read again writes the same health records and metric points to Kafka again, and the collector's
INSERTs of them are dropped the same way. What the brokers lose, ingest cannot bring back: a record is as safe as the topic's replication. A record the collector cannot
decode as OTLP is skipped and counted: ingest checks JSON's top level and protobuf's message
structure, so only a deeper decoding error gets that far. A metric with no data, which ingest lets
through, is dropped from its record and the rest written.

When a partition moves to another copy, the collector logs `Exporting failed. Dropping data.` with
`partition reassigned or lost` for the records it was writing: it drops its own copy, does not
commit them, and the partition's new reader writes them. ClickHouse 26.6, the version the image
bundles, fails a whole asynchronous insert that holds a repeat beside new rows (`Code: 49`,
`Invalid partition key size: 0`) rather than drop only the repeat. The collector retries, and the
repeat is dropped once it is inserted on its own, so nothing is lost or written twice, but the
records of that partition wait meanwhile, longer the busier ClickHouse is. ClickHouse 26.11 drops
only the repeat.

**Security.** `STRUCT_KAFKA_SECURITY_PROTOCOL` takes Kafka's four: plain text, TLS, a SASL login
(`PLAIN`, `SCRAM-SHA-256` or `SCRAM-SHA-512`) and a login over TLS. TLS checks the brokers'
certificates against `STRUCT_KAFKA_CA_FILE`, or without it against the system's authorities, which
the server and the collector find where the system keeps them, such as
`/etc/ssl/certs/ca-certificates.crt`. Client certificates, Kerberos and OAuth logins are not
supported.

The evaluator still assumes how long telemetry takes to land (`STRUCT_EVALUATOR_ASSUMED_LAG_SECONDS`,
120 seconds) rather than read the collector's lag from Kafka, and says so when it starts.

## Start

Every start, `migrate` included, does these in order. A failure at any step ends the start with exit
code 1 before anything serves.

1. **PostgreSQL**: connect, then apply the migrations of `struct-store` to the schema. A
   PostgreSQL that does not answer is tried again, pausing from half a second up to 5 seconds,
   until `STRUCT_STORE_WAIT_SECONDS` have passed; one that answers and refuses (a wrong password, a
   database that does not exist) stops the start at once. The message says what was tried: host and
   port or socket, database and user.
2. **ClickHouse**: apply the table definitions of `struct-telemetry` to the database, waiting the
   same way while ClickHouse cannot be reached.
3. **Kafka**, with `STRUCT_KAFKA_BROKERS` set, where ingest runs: make the topics that are missing
   ([Kafka](#kafka)), waiting the same way while no broker answers.
4. **First start**: where the API runs, the administrator key; where the API or ingest runs, the
   secret for signing API and ingest keys. Both are made once and kept in PostgreSQL.
5. **The roles**, then the **listeners**.

Several copies may start at once against the same stores: the PostgreSQL migrations hold a
transaction-level lock, the ClickHouse runner holds its lock table, and the first-start writes hold
a lock of their own, so one copy applies or makes what is missing and the others find it done. A
schema that a newer build migrated is refused; the error says so.

**A lock that is held.** A start waits up to `STRUCT_MIGRATION_LOCK_WAIT_SECONDS` while another
process holds a database's migration lock, then stops with exit code 1. PostgreSQL frees its lock
when the holder's session ends, so it never outlives a process. ClickHouse's lock is a table, and a
process that dies while it migrates leaves it behind. The error then names the holder (its host,
process id and start), says since when it holds the lock, and gives the command that clears it:

```sh
struct-server migrate --unlock 'host=… pid=… started_ms=… id=… struct-telemetry=…'
```

Run it, with the same settings, only once that process is gone. It clears the lock only if the
holder named still holds it, and the next start applies the interrupted migration again from its
first statement. Nothing clears a lock by itself: another copy starting at the same moment may hold
it. In the image with a bundled store, `docker exec` cannot run this command: the image gives the
bundled stores' settings to its own processes only.
[Backups and upgrades](../../docs/self-hosting/backups-and-upgrades.md#clear-a-migration-lock-left-behind) gives
the two ClickHouse statements that clear the lock there instead, and says when that is safe.

**Retried inserts.** On a ClickHouse whose tables use plain engines, the runner sets each telemetry
table's deduplication window, so a batch the collector sends again after a lost answer is stored
once. Replicated and shared engines, such as ClickHouse Cloud's, deduplicate by themselves and are
left as they are.

A SIGTERM or SIGINT during the start ends it at its next safe point, and leaves nothing locked: at
once while a store does not answer or another process holds a migration lock; a PostgreSQL migration
in progress rolls back; ClickHouse's runner stops before its next statement and releases its lock,
and the next start applies that migration again from its first statement. A start ends so with exit
code 0; `struct-server migrate` with 1, since the databases are not at head yet.

`struct-server migrate` does steps 1 to 3, the third whenever `STRUCT_KAFKA_BROKERS` is set, and
exits: the image runs it before it starts the collector, which reads the log table's columns once
when it starts.

## First sign-in

At first start the server makes the administrator key, writes it to `admin-key` in
`STRUCT_DATA_DIR`, readable by the server's user only, and stores only its hash. The log names the
file and never shows the key. Read it once, keep it in a secret store, and delete the file. Make
API keys and ingest keys with it:

```sh
curl -s -X POST http://localhost:8080/api/ingest-keys/ \
  -H "Authorization: Bearer $(cat /var/lib/struct/admin-key)" \
  -H 'Content-Type: application/json' -d '{"name": "my service"}'
```

The answer's `token` is the ingest key, shown once. Senders put it in `x-struct-ingest-key`, or in
`Authorization: Bearer`. With several copies, the copy that stored the key wrote the file in its
own data directory; the others log that another copy made it. To use a key of your own, or to
rotate it, put it in a file and name the file in `STRUCT_ADMIN_KEY_FILE`.

Set `STRUCT_API_KEY_ISSUANCE=signed` only after upgrading every API and ingest server. Both
creation routes then return `sk-v1.` keys. An API key with `telemetry:write` in this format
can send with either header. Legacy opaque API keys still cannot send. For Observation
configuration, use `observations:read` with `observationReads: "every_pair"` or explicit
`observationGrants`. Removing the last grant leaves no access. The ingest route still requests
both runtime scopes and defaults to every pair when created without grants.

To stop issuance after switching, use `paused`, not `legacy`. Keep the same installation id and
signing secret so existing keys keep working.

Ingest checks a key's signature before it reads the store, so a made-up key costs PostgreSQL
nothing, and keeps each answer for 10 seconds: a revoked ingest key may send for up to 10 seconds
more, and a key stops at its expiry whether or not its answer is kept.

## Readiness

| Path | Answers |
|---|---|
| `GET /readyz` | 200 while every role in the process serves, PostgreSQL answers a ping and, where ingest runs, the collector accepts a connection or, with Kafka, a broker answers for ingest's topics; 503 otherwise, and from the moment a stop begins. One request to the brokers runs at a time: a check that comes while one runs takes the last one's answer. The body names each role's state and each check |
| `GET /healthz` | 200 while the process runs |

Both are on `STRUCT_PORT`, and on `STRUCT_INGEST_PORT` when ingest has a port of its own.

The evaluator counts as serving once its first round of checks has run. If one of its loops dies
later, the evaluator drains before it returns, and the server then stops with exit code 1; during
that drain, cut to the stop budget, `/readyz` can still answer 200 for up to about 6 seconds with
the defaults. An evaluator that refuses to start never counts as serving, so `/readyz` never
answers 200, and its refusal stops the server with exit code 1.

## Slack's clicks

Where the evaluator runs (`all` or `evaluator`), `POST /webhook/slack/interactivity` on
`STRUCT_PORT` takes the clicks on an alert card's mute menu, which a Slack destination offers when
it holds its Slack app's signing secret (`signingSecret`). It answers `404` while no Slack
destination holds one and `503` until the evaluator has started. A request must carry Slack's
signature, made with one of those secrets and a timestamp within five minutes either way, or it is
refused with `401`; a signed request is answered `200` at once, and a click is carried out after
the answer. See [Muting an alert card from Slack](../../docs/self-hosting/monitors-and-alerts.md#muting-an-alert-card-from-slack).

## Stop

On SIGTERM or SIGINT the process has exited within `STRUCT_SHUTDOWN_TIMEOUT_SECONDS`: the roles
stop by that deadline less one second, which the runtime's last tasks and the log's last lines
get.

1. `/readyz` answers 503, so a load balancer stops sending, and the evaluator is told to stop.
2. The listeners take no new connections and finish the requests in flight, until the drain
   deadline: the budget less two seconds, and at least half of it. A request still open then ends
   unanswered, and its sender retries.
3. Ingest stops its own tasks and lets go of the in-process queue; the Observation consumer writes
   what is queued. Past the deadline it gets another 500 ms to finish its batch in flight, then is
   aborted if unfinished. Unwritten records in that batch and batches still queued are lost. With
   Kafka, ingest gives the records it still has up to a second to reach the brokers, and the
   consumer finishes its batch in flight, commits it and leaves its group, or is aborted at the
   deadline; Kafka keeps every batch it has not committed, for the next copy that reads it. The
   commit and the leaving wait for the group's coordinator on threads the rest of the process does
   not need, so a coordinator that does not answer delays neither the API nor the exit.
4. The evaluator, told to stop at step 1, has finished its checks and sends in flight, or the
   deadline has come. Past the deadline it is not cut short: it finishes its drain, which is cut to
   the stop budget, or ends with the process; its leases then run out, and the next start, or
   another copy, takes its
   monitors up again.
5. PostgreSQL's connections close, and the process exits with 0.

A second signal while stopping ends the process at once, with exit code 1. A role that stops by
itself stops the others in the same order and exits with 1, so a supervisor starts it again.

## Logs

One JSON object per line on stdout (`STRUCT_LOG_FORMAT=text` for a terminal), each with
`timestamp`, `level`, `role` (`server`, `ingest`, `api`, `observations` or `evaluator`), `target`,
`message` and the event's fields. No line holds a key: the libraries log a key's id or first 8
characters at most, and every line is scrubbed before it is written, so text shaped like a key keeps
its first 8 characters and loses the rest. Lines go through a background writer that drops them,
and counts them in ingest's totals, rather than make a request wait on a slow reader of stdout.

## Tests

From `struct/`:

```sh
cargo fmt --check
cargo clippy -p struct-server --all-targets -- -D warnings
cargo test -p struct-server
```

They need no database: the settings, the command line and the built binary's exit codes and
messages, the key check, readiness and the log format, and the server in one process with fake
stores and stand-ins for the collector and ClickHouse (start-up order, a store that fails,
telemetry with a key made through the API, an all-native batch reaching the Observation consumer and
ClickHouse, a port of ingest's own, each role alone, the stop finishing requests in flight and
never outlasting its budget, and every log line naming its role without a key).

### Tests that need PostgreSQL and ClickHouse

`tests/stores.rs` is ignored by default. It needs a PostgreSQL whose role can create databases and a
ClickHouse login that can create databases; each test makes a database of its own in both and drops
them when it passes. Never point it at servers you care about.

```sh
docker run -d --rm --name struct-server-test-pg -p 127.0.0.1:15432:5432 \
  -e POSTGRES_PASSWORD=test postgres:16-bookworm
docker run -d --rm --name struct-server-test-ch -p 127.0.0.1:18123:8123 \
  -e CLICKHOUSE_PASSWORD=test clickhouse/clickhouse-server:26.6.8.7
STRUCT_SERVER_TEST_POSTGRES_URL=postgresql://postgres:test@127.0.0.1:15432/postgres \
STRUCT_SERVER_TEST_CLICKHOUSE_URL=http://127.0.0.1:18123 \
STRUCT_SERVER_TEST_CLICKHOUSE_USER=default STRUCT_SERVER_TEST_CLICKHOUSE_PASSWORD=test \
  cargo test -p struct-server --test stores -- --ignored
docker rm -f struct-server-test-pg struct-server-test-ch
```

[`scripts/store-tests.sh`](../../scripts/store-tests.sh), run from `struct/`, starts both stores
itself and runs this suite with the other crates' tests that need a store, then removes them.

They check that `migrate` brings both databases to head and a second run changes nothing; that
three copies starting together store one administrator key and one signing secret and accept each
other's ingest keys; that keys survive a restart; that compact batches' definitions are read from
PostgreSQL, bounded and only with the time to finish; that an all-native batch, its definition
published in PostgreSQL, lands in `observation_events` as typed rows with no dead letter; and that
a ClickHouse lock left by a dead process stops a start with its holder, since when and the command
that clears it, which clears it only for that holder; that an Observation published through the API
is built into PostgreSQL, pulled with an ingest key and kept across a restart; and that monitors,
notification groups and telemetry are served from the stores and kept across a restart; and that
combined event groups of more than 65,536 varied rows go as one Native insert, sorted by the
table's key as they arrive and equal column by column to the same rows sent as RowBinary; that
every row is stored once through a lost acknowledgement, an insert cut after its first record day,
batches sent again, and a writer stopped while its insert is held at ClickHouse's door, with the
full budget and with too little room for Native workspace; and that every insert permit and byte
of the writer's budget is free again afterwards.

### Loading the batch checks

`tests/batch_check_load.sh` loads a real struct-server, on disposable stores, with all-native
Observation batches large enough for the blocking checks, while ClickHouse writes and merges on the
same cores. It needs Linux and, with its defaults (736,000 events a second for three minutes), 8
cores and 32 GiB of memory:

```sh
cargo build --release --locked -p struct-server
crates/struct-server/tests/batch_check_load.sh target/release/struct-server
```

It prints the cores and batch checks the server found, the answers other than `202` by reason, and a
readback of every accepted event from ClickHouse. It exits 0 only if every batch was accepted, after
at most two retries, and every event is stored exactly once with its own values. `RATE`,
`SECONDS_SENT`, `SERVER_CORES` and `SENDER_CORES` change the load; on a smaller machine lower the
rate, as above what ClickHouse can write the queue fills and the run fails with its reason.

### The end-to-end proof

`tests/end_to_end.sh` runs one installation from a first start to a restart: an ingest key made
through the API, OTLP and an all-native Observation batch through ingest into ClickHouse, an
Observation published through the API and pulled as an SDK pulls it, a monitor that fires and a
webhook that arrives signed, and keys, rows, the publication and the open firing kept across a
restart. It runs against a running server, such as the Struct image, given its address and the
administrator key's file, or with `--local` on private containers it starts itself:

```sh
crates/struct-server/tests/end_to_end.sh --local target/debug/struct-server
STRUCT_URL=http://127.0.0.1:8080 STRUCT_ADMIN_KEY_FILE=./admin-key crates/struct-server/tests/end_to_end.sh
```

Its header lists the rest of its settings: a restart command, the webhook receiver, and commands
that query ClickHouse and PostgreSQL. `examples/observation_batch.rs` encodes its native batch
against the package the API serves, as an SDK does.
