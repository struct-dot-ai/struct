# The Struct image

One container that runs Struct: the Struct binary (`struct-server`), the stock OpenTelemetry
collector, PostgreSQL and ClickHouse. Its first process, `struct-supervisor`, starts them in order,
keeps them running and stops them in order.

## Three ways to run it

The same image runs three ways. Pointing it at an external PostgreSQL or ClickHouse switches the
bundled one off: it is not started, and nothing is made for it in the data directory.

| Shape | PostgreSQL | ClickHouse | For |
|---|---|---|---|
| All-in-one | Bundled | Bundled | Trying Struct |
| Standard | Bundled | External | Running one copy for real |
| Scaled | External | External | Several copies behind a load balancer |

The bundled ClickHouse is for trying Struct. For real use, run ClickHouse outside the container
and point the image at it.

```bash
# All-in-one
docker run -d --name struct -p 8080:8080 --stop-timeout 30 \
  -v struct-data:/var/lib/struct struct

# Standard: PostgreSQL bundled, ClickHouse external
docker run -d --name struct -p 8080:8080 --stop-timeout 30 \
  -v struct-data:/var/lib/struct \
  -e STRUCT_CLICKHOUSE_URL=https://clickhouse.example.com:8443 \
  -e STRUCT_CLICKHOUSE_USER=struct -e STRUCT_CLICKHOUSE_PASSWORD=change-me \
  struct

# Scaled: both external, as many copies as you like
docker run -d --name struct -p 8080:8080 --stop-timeout 30 \
  -e STRUCT_POSTGRES_URL=postgresql://struct:change-me@db.example.com:5432/struct \
  -e STRUCT_CLICKHOUSE_URL=https://clickhouse.example.com:8443 \
  -e STRUCT_CLICKHOUSE_USER=struct -e STRUCT_CLICKHOUSE_PASSWORD=change-me \
  struct
```

## First sign-in

At its first start the Struct binary makes the administrator key and writes it to
`/var/lib/struct/admin-key`, readable by the container's user only. Read it once, keep it in a
secret store, and delete the file. Make an ingest key with it, and send telemetry to the same port
with the ingest key:

```bash
docker exec struct cat /var/lib/struct/admin-key
curl -s -X POST http://localhost:8080/api/ingest-keys/ \
  -H "Authorization: Bearer <administrator key>" \
  -H 'Content-Type: application/json' -d '{"name": "my service"}'
# OTLP over HTTP: http://localhost:8080/v1/traces, /v1/logs and /v1/metrics, with the answer's
# token in the x-struct-ingest-key header
```

In the scaled shape each copy has its own data directory, and only the copy that made the key
writes it there. Give every copy the same key instead: put it in a file, mount the file into each
container as a secret, and name it in `STRUCT_ADMIN_KEY_FILE`. The same setting rotates the key.

The binary's README (`crates/struct-server/README.md`) has the API, ingest and the rest of
its settings.

## Settings

Every setting is an environment variable. A blank value counts as unset, except
`STRUCT_CLICKHOUSE_PASSWORD`, which is taken as given, spaces and all: only an empty one is unset.

| Variable | Default | What it does |
|---|---|---|
| `STRUCT_DATA_DIR` | `/var/lib/struct` | Where everything that must survive a restart lives. Mount a volume here. |
| `STRUCT_PORT` | `8080` | The Struct binary's HTTP port: the web app, the API and telemetry. Publish it with `-p`. |
| `STRUCT_POSTGRES_URL` | Unset: PostgreSQL is bundled | An external PostgreSQL, as a `postgres://` or `postgresql://` URL with its user, password and database. When set, the bundled PostgreSQL does not run. |
| `STRUCT_CLICKHOUSE_URL` | Unset: ClickHouse is bundled | An external ClickHouse's HTTP interface: `http://` or `https://`, a host and an optional port, and nothing else. With `https://`, its certificate must come from a public certificate authority or from one in `STRUCT_CLICKHOUSE_CA_FILE` ([ClickHouse over TLS](../docs/self-hosting/running.md#clickhouse-over-tls)). When set, the bundled ClickHouse does not run. |
| `STRUCT_CLICKHOUSE_USER` | None | The login Struct and its collector use on the external ClickHouse. Required with `STRUCT_CLICKHOUSE_URL`, refused without it. |
| `STRUCT_CLICKHOUSE_PASSWORD` | Empty | That login's password. Refused without `STRUCT_CLICKHOUSE_URL`: the bundled ClickHouse makes its own login at every start. |
| `STRUCT_CLICKHOUSE_CA_FILE` | None: public certificate authorities only | PEM certificates the external ClickHouse's certificate is also checked against, for one your own authority signed. Mount the file into the container. With an `https://` `STRUCT_CLICKHOUSE_URL` only. The binary (its migrations, its reads, its Observation consumer and its evaluator), the collector's ClickHouse exporters and the supervisor's own look at the log table all trust it. |
| `STRUCT_CLICKHOUSE_DATABASE` | `default` | The ClickHouse database that holds Struct's tables, made by the binary's migrations if it is missing: letters, digits and underscores, not starting with a digit. The binary and the collector both use it. |
| `STRUCT_KAFKA_BROKERS` | Unset: telemetry goes from the Struct binary to the collector inside the container, and Observation batches through the binary's own queue | A Kafka or Redpanda, as `host:port` pairs separated by commas. The binary then writes OTLP telemetry and Observation batches to its topics; the collector reads the telemetry from there into ClickHouse, and the binary's Observation consumer the batches ([Kafka](#kafka)). |
| `STRUCT_KAFKA_TOPIC_PREFIX` | `struct-` | Put before the name of every topic and consumer group Struct uses, so installations can share one Kafka: letters, digits, `.`, `_` and `-`. |
| `STRUCT_KAFKA_SECURITY_PROTOCOL` | `PLAINTEXT` | How the brokers are reached: `PLAINTEXT`, `SSL` (TLS), `SASL_PLAINTEXT` (a login) or `SASL_SSL` (a login over TLS). |
| `STRUCT_KAFKA_SASL_MECHANISM`, `STRUCT_KAFKA_SASL_USERNAME`, `STRUCT_KAFKA_SASL_PASSWORD` | None | The login, required with `SASL_PLAINTEXT` or `SASL_SSL` and refused with the others: `PLAIN`, `SCRAM-SHA-256` or `SCRAM-SHA-512`, a user and its password. |
| `STRUCT_KAFKA_CA_FILE` | None: the system's certificate authorities | PEM certificates the brokers' certificates are checked against, with `SSL` or `SASL_SSL`. Mount the file into the container. |
| `STRUCT_COLLECTOR_MEMORY_LIMIT_MIB` | `512` | The most memory the collector should use, in MiB, at least 128. Its memory limiter refuses new data above 60% of it and forces a garbage collection at 75%, and Go's runtime aims to stay under 80% (`GOMEMLIMIT`). An absolute limit, because the collector shares the container's memory with everything else. |
| `STRUCT_CLICKHOUSE_HTTP_PORT` | `8123` | The bundled ClickHouse's HTTP port. Refused with `STRUCT_CLICKHOUSE_URL`. |
| `STRUCT_CLICKHOUSE_TCP_PORT` | `9000` | The bundled ClickHouse's native port, which `clickhouse client` uses. Refused with `STRUCT_CLICKHOUSE_URL`. |
| `STRUCT_COLLECTOR_PORT` | `4318` | The collector's OTLP over HTTP port, where the Struct binary hands telemetry on. |
| `STRUCT_COLLECTOR_HEALTH_PORT` | `13133` | The collector's health check, which the supervisor reads. |

The four ports above listen inside the container only, on 127.0.0.1; the bundled PostgreSQL has no
port at all, only a Unix socket. Change them only if they clash with something, as they can under
`--network host`.

Every other setting of the Struct binary (its README lists them) reaches it unchanged. The
supervisor reads three of them too:

| Variable | Default | What the supervisor does with it |
|---|---|---|
| `STRUCT_INGEST_PORT` | Unset: ingest shares `STRUCT_PORT` | Checks it against the container's other ports. Publish it too when set |
| `STRUCT_LISTEN_ADDRESS` | `0.0.0.0` | Reads the binary's readiness there, or on loopback when it is every address: 127.0.0.1 for `0.0.0.0`, and `::1`, then 127.0.0.1, for `::` |
| `STRUCT_SHUTDOWN_TIMEOUT_SECONDS` | `7` | Gives the binary that long and a second to stop, from 1 to 3600 |

Of the binary's own settings, these matter most in the container:

| Variable | Default | What it does |
|---|---|---|
| `STRUCT_ADMIN_KEY_FILE` | Unset: the key is made at first start | A file holding the administrator key to use. It replaces a stored one, which rotates the key, and gives scaled copies one key |
| `STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE` | None | A file holding the key stored secrets are sealed with: standard base64 of 32 random bytes. Mount it into the container as a secret, and give scaled copies the same one. Scrape endpoints' sign-ins and synthetic monitors' headers are sealed with it |
| `STRUCT_INSTALLATION_ID` | `local` | Written into every new ingest key |
| `STRUCT_WEBHOOK_CA_FILE` | None | PEM certificates that webhook and Slack receivers' TLS is also trusted with. Mount the file into the container |
| `STRUCT_WEBHOOK_ALLOWED_NETWORKS` | None | Networks webhooks may reach although they are not public, such as `10.0.0.0/8`, for a receiver on a private network |
| `STRUCT_WEB_URL` | None | The web app's address, which links in alerts start with |
| `STRUCT_WEB_DIR` | `/usr/share/struct/web` | The web app's build, which the image holds and the binary serves at every path outside `/api`, `/mcp` and `/.well-known`. Empty serves no web app |
| `STRUCT_LOG_FORMAT` | `json` | The binary's log lines: `json`, or `text` for a person at a terminal |

The container does not start, and exits with code 2 and a message naming each variable at fault,
when a value is not what its variable takes (a port, a whole number, an absolute path, a URL, a
broker list) or when settings contradict each other or are incomplete:

- a ClickHouse user or password without `STRUCT_CLICKHOUSE_URL`, or a bundled ClickHouse port with it;
- `STRUCT_CLICKHOUSE_CA_FILE` without `STRUCT_CLICKHOUSE_URL`, or with an `http://` one;
- `STRUCT_CLICKHOUSE_URL` without a user, or with a user, a password, a path or a query in it;
- two ports with the same number, defaults and `STRUCT_INGEST_PORT` included;
- `STRUCT_COLLECTOR_URL`, which the image sets itself.

A setting only the Struct binary reads is checked by the binary, and so are the Kafka settings
beyond the broker list: a login or a certificate file that the protocol does not use, a missing
login, a mechanism or protocol it does not know. So are the files that `STRUCT_CLICKHOUSE_CA_FILE`,
`STRUCT_SYNTHETIC_CA_FILE` and `STRUCT_SCRAPE_CA_FILE` name, when one is missing, can't be read or
holds no usable certificate (the last two also take only a regular file of at most 1 MiB), and the
file `STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE` names, when it is missing, can't be read or holds no
key. Its `migrate` step, which runs
once the bundled stores are up and before the collector starts, refuses one of these with its own
message, and the container stops with exit code 2. The evaluator's settings (`STRUCT_EVALUATOR_*`,
`STRUCT_WEB_URL`, `STRUCT_WEBHOOK_CA_FILE` and `STRUCT_SLACK_API_URL`)
are read later, when the binary starts serving: one it cannot use ends the binary with exit code 1,
a failure like any other (below), so the container stops with exit code 1 once its restarts are
spent.

## What the Struct binary is given

`struct-supervisor` runs `struct-server` with the container's environment, and with these
variables set to what it resolved. They are the binary's contract with the image.

| Variable | Value |
|---|---|
| `STRUCT_POSTGRES_URL` | The external URL, or `postgresql://struct@localhost/struct?host=/run/struct/postgres` for the bundled PostgreSQL, over its Unix socket |
| `STRUCT_CLICKHOUSE_URL` | The external URL, or `http://127.0.0.1:8123` for the bundled ClickHouse |
| `STRUCT_CLICKHOUSE_USER`, `STRUCT_CLICKHOUSE_PASSWORD` | The external login, or the bundled ClickHouse's `default` login and the password made at this start |
| `STRUCT_CLICKHOUSE_DATABASE` | As set, or `default` |
| `STRUCT_COLLECTOR_URL` | `http://127.0.0.1:4318`, where the binary's ingest posts OTLP |
| `STRUCT_PORT`, `STRUCT_DATA_DIR` | As set, or their defaults |
| `STRUCT_KAFKA_*` | As set; absent when unset |

## What runs, and in what order

| Order | Process | Started when | Ready when |
|---|---|---|---|
| 1 | `postgres`, when bundled | First. On first start `initdb` makes the data directory: UTF-8, the `C.UTF-8` locale, data checksums | `pg_isready` answers; then the database `struct` is made if it is missing |
| 2 | `clickhouse`, when bundled | PostgreSQL is ready | `/ping` answers |
| 3 | `schema` | The stores are ready | `struct-server migrate` has brought PostgreSQL and ClickHouse to the binary's schema, made the Kafka topics that are missing when Kafka is set, and exited |
| 4 | `collector` | Its login can read `otel_logs` in `STRUCT_CLICKHOUSE_DATABASE` and the table has an `EventName` column | Its health check answers |
| 5 | `struct-server` | The collector is ready | `/readyz` on `STRUCT_PORT` answers 200: every role serves, PostgreSQL answers, and the collector takes connections or, with Kafka, a broker answers |

The schema step waits for the stores and for the migration lock itself, so when
`struct-server migrate` fails, or has not finished within 15 minutes, the container stops with exit
code 1 and its message above. A start
that crashed part-way leaves the lock taken; the runner never removes it by itself, and the
message names the command that does. With a bundled store that command does not run through
`docker exec`, since the supervisor gives the bundled stores' settings to its own processes only.
[Backups and upgrades](../docs/self-hosting/backups-and-upgrades.md#clear-a-migration-lock-left-behind) says
when clearing the lock is safe, and gives the two statements that clear it: all-in-one, through
`docker exec struct clickhouse client`.

Each starts only once everything before it is up. The collector reads the log table's columns
once, when it starts, so it waits for the table, for as long as it takes: 1 second between tries at
first, doubling up to 30. The collector's configuration is the telemetry crate's
(`crates/struct-telemetry/collector/config.yaml`), which writes into Struct's tables, with
`collector-overlay.yaml` over it: OTLP and its health check on 127.0.0.1 only, and the absolute
memory limit. With `STRUCT_KAFKA_BROKERS` set, the supervisor adds the telemetry crate's Kafka
pipelines (`collector/kafka.yaml`) and, for TLS or a login, a file it writes at each start of the
collector, `/run/struct/collector-kafka.yaml`, that sets them on each Kafka receiver; the password
stays in the collector's environment. With `STRUCT_CLICKHOUSE_CA_FILE` set, it sets that file on
each ClickHouse exporter on the collector's command line
(`--config=yaml:exporters::clickhouse::tls: {ca_file: ..., include_system_ca_certs_pool: true}`),
so the collector trusts it as well as the system's authorities, and no file is written for it. The
supervisor's own look at the log table, with curl, trusts it the same way. The bundled PostgreSQL
listens on no TCP port at all, only on a Unix socket that only the container's user can reach. The bundled ClickHouse listens on 127.0.0.1, and
its one login gets a new random password at every start.

### When a process stops by itself

- **PostgreSQL, ClickHouse and the collector** are started again after 1, 2, 4, 8 and 16 seconds.
  The sixth failure within 5 minutes stops the container with exit code 1, so a runtime's restart
  policy (`--restart unless-stopped`) or an orchestrator can take over. A failure is an exit the
  supervisor did not ask for, or a start that is not ready in time (PostgreSQL 120 seconds,
  ClickHouse 180, the collector 60).
- **The Struct binary** is treated the same way after a failure: a non-zero exit, or death by a
  signal. An exit with code 0 means it stopped when asked or had nothing to run: it stays down and
  the rest keeps running.
- Whatever a process left behind in its process group is killed before it starts again.
- Restarting one process leaves the others running. The collector retries its inserts for up to
  300 seconds while ClickHouse comes back. A collector due to start while the bundled ClickHouse is
  down waits until ClickHouse has been started again.
- Telemetry the collector has accepted but not yet inserted is lost if the collector dies: its
  queue is in memory. With Kafka, telemetry waits in Kafka instead, and a collector reads again
  what was not inserted ([Kafka](#kafka)).

### Stopping

On SIGTERM or SIGINT, as `docker stop` sends, the supervisor stops `struct-server` (its own stop
budget, `STRUCT_SHUTDOWN_TIMEOUT_SECONDS`, 7 seconds by default, and a second more), then the
collector (8 seconds, to flush what it holds into ClickHouse), then ClickHouse and PostgreSQL
together (10 seconds each; PostgreSQL gets SIGINT, its fast shutdown). A process still running after
its time is killed with SIGKILL, and a second signal kills whatever is left at once. A killed process
ends at once unless it is stuck in the kernel; the supervisor waits 1 second for it, then goes on
without it. At most 29 seconds in all with the default budget, so give the container 30:
`docker run --stop-timeout 30`, or `stop_grace_period: 30s` in Compose. Kubernetes waits 30 seconds
by default. A longer `STRUCT_SHUTDOWN_TIMEOUT_SECONDS` adds as much to both.

### Exit codes

| Code | Meaning |
|---|---|
| 0 | Stopped when asked |
| 1 | A process could not be kept up (the binary refusing one of the evaluator's settings among the causes), `struct-server migrate` failed, or the bundled PostgreSQL's data could not be made or used |
| 2 | A setting is wrong, or the data directory cannot be written: nothing was started, or, for one of the server's own settings, its `migrate` step refused it and the stores were stopped |

### Logs

Every line from every process goes to standard output with the process's name in front:
`[supervisor]`, `[postgres]`, `[clickhouse]`, `[schema]` (what `struct-server migrate` prints),
`[collector]` and `[struct-server]`. The bundled ClickHouse logs warnings and worse.

## Kafka

Several copies of the image can share one Kafka or Redpanda of your own, with `STRUCT_KAFKA_BROKERS`
pointing at it. Each copy's Struct binary then writes the OTLP telemetry and Observation batches it
takes to Kafka and answers its sender once the brokers have them. Each copy's collector reads the
telemetry into ClickHouse, and each copy's Observation consumer the batches, sharing them with the
other copies. A copy that dies loses nothing it had answered for: the records are in Kafka, and
another copy writes them.

```bash
docker run -d --name struct -p 8080:8080 --stop-timeout 30 \
  -e STRUCT_POSTGRES_URL=postgresql://struct:change-me@db.example.com:5432/struct \
  -e STRUCT_CLICKHOUSE_URL=https://clickhouse.example.com:8443 \
  -e STRUCT_CLICKHOUSE_USER=struct -e STRUCT_CLICKHOUSE_PASSWORD=change-me \
  -e STRUCT_KAFKA_BROKERS=kafka-1.example.com:9093,kafka-2.example.com:9093 \
  -e STRUCT_KAFKA_SECURITY_PROTOCOL=SASL_SSL -e STRUCT_KAFKA_SASL_MECHANISM=SCRAM-SHA-512 \
  -e STRUCT_KAFKA_SASL_USERNAME=struct -e STRUCT_KAFKA_SASL_PASSWORD=change-me \
  struct
```

The `schema` step makes the seven topics (`struct-otlp-traces-proto`, `struct-otlp-traces-json`,
the same for `metrics` and `logs`, and `struct-observation-batches`) when they are missing, with 12
partitions and the brokers' default replication; a login that may not create topics needs them made
beforehand, with `max.message.bytes` of at least 20971520. The consumer groups are
`struct-collector-<signal>-<encoding>` for the collector and `struct-observations` for the
Observation consumer. Delivery is at least once: a record is committed only once what it holds is
stored, and an insert repeated after a crash is dropped by ClickHouse's deduplication. The binary's
README says more (its Kafka section), including what the collector and ClickHouse 26.6 log when a
copy stops while it writes.

## Data

Everything that must survive a restart is under `STRUCT_DATA_DIR`, `/var/lib/struct` by default,
which the image declares as a volume:

| Directory | Holds |
|---|---|
| `admin-key` | The administrator key, written by the Struct binary at its first start (see [First sign-in](#first-sign-in)) |
| `postgres/` | The bundled PostgreSQL's data directory (PostgreSQL 16) |
| `clickhouse/` | The bundled ClickHouse's data |

Nothing is made there for a store that is external. The binary writes the administrator key
whichever stores are external, so the directory must be writable in every shape. `/run/struct` holds this run's sockets and
lock files and is emptied at every start.

The container runs as user 10001, group 10001. A named volume gets that owner; a bind-mounted
directory must be given to it first, for example with `chown -R 10001:10001 <directory>`.

### Backups

Back up the volume while the container is stopped, or with a snapshot the storage takes
atomically: a file copy of a running PostgreSQL's data directory may not restore. While it runs,
dump PostgreSQL instead:

```bash
docker exec struct pg_dump --host /run/struct/postgres --username struct --format custom struct > struct.dump
```

### PostgreSQL's major version

A PostgreSQL data directory belongs to one major version. The image will not start one made by
another major version (exit code 1, with a message saying so). To move to a new major version,
dump the data with the old image and restore it into the new one. The dump holds no telemetry:
[Upgrades](../docs/self-hosting/backups-and-upgrades.md#upgrades) says how to keep it.

### Looking inside

```bash
docker exec -it struct psql --host /run/struct/postgres --username struct struct
docker exec -it struct clickhouse client   # the supervisor writes the client's login at each start
```

## Not done yet

- **No `HEALTHCHECK`**: point an orchestrator's readiness probe at `/readyz` on `STRUCT_PORT`.
- **Several copies at once** (the scaled shape) run in the acceptance only with Kafka (Testing,
  below). The migrations take a lock, so two copies starting together do not both apply them.
  Without Kafka, they were run by hand: see
  [Supported shapes](../docs/self-hosting/running.md#supported-shapes).

## Building

Build with the repository root as the context:

```bash
docker buildx build -f image/Dockerfile -t struct:dev .
docker buildx build -f image/Dockerfile --platform linux/amd64,linux/arm64 .
```

It compiles `struct-server` and the supervisor from source, Kafka's client library and OpenSSL
included. For one platform, pass an existing build with
`--build-arg STRUCT_BINARIES=prebuilt --build-context struct-prebuilt=<directory>`.
The directory must contain both binaries and `rust-crates-licences.txt` from the
pinned builder.

The release workflow runs the `export-binaries` target on each native platform.
It verifies the checksums, then passes both directories to a single build using
`--build-arg STRUCT_BINARIES=native --build-context struct-prebuilt=<directory>`.
Each of the `amd64/` and `arm64/` subdirectories contains the same three filenames.
Both runners boot their own platform from the resulting index.

Each image rehearsal attaches the component hashes, notice files and package lists
for both architectures. Retain these with the release receipt. Before distribution,
prepare the collector sources from the same checkout and verify the hashes.

```bash
set -euo pipefail
mkdir -p collector-sources
tail -n +2 image/licenses/collector-sources.tsv |
while IFS=$'\t' read -r module version digest url; do
  file="collector-sources/${module//\//_}-$version-${url##*/}"
  curl --fail --location --silent --show-error --retry 3 "$url" -o "$file"
  echo "$digest  $file" | sha256sum --check -
done
```

Keep this source set with the matching Debian and PostgreSQL source packages and
the ClickHouse sources, submodules and build instructions. Check that recipients
can obtain the applicable sources and any required relinking materials from the
release location. CI artifacts expire.

The image is Debian 12 (bookworm) with PostgreSQL 16.15, ClickHouse 26.6.8.7 and
OpenTelemetry Collector Contrib 0.165.0, each taken from its project's official image and pinned
by digest in the `Dockerfile`. No Python is in it.

## Testing

```bash
docker buildx build -f image/Dockerfile --target acceptance-tools --output type=local,dest=tools .
SMOKE_TOOLS=tools image/tests/smoke.sh struct:dev
```

It is the release's acceptance. It runs the image all-in-one on one volume and runs
`struct-server`'s end-to-end proof (`crates/struct-server/tests/end_to_end.sh`) against it:
the administrator key, an ingest key made through the API, wrong keys refused, OTLP traces, logs
and metrics through ingest, an Observation published and a native batch encoded against it, a
monitor that fires and a signed webhook at a receiver, and a stop and a start on the same volume
that keep the keys, the rows, the publication and the open firing. Then it kills processes and
sees them started again, kills one past its budget and sees the container stop with exit code 1,
leaves a ClickHouse migration lock behind and clears it with the two commands
`docs/self-hosting/backups-and-upgrades.md` gives, runs the image with ClickHouse external and with both stores external, and then as two copies on
one Redpanda: telemetry, and native Observation batches the first copy acknowledged while cut
off from ClickHouse until it holds one only it may write, are written once by the second copy, its
collector and its Observation consumer, after the first copy is killed (each batch's events, dead
letters, health record and metric point), and a record holding a metric with no data does not stop
its partition. It checks that refused settings stop
the container, and measures the image's size and idle memory. The first command builds the
proof's two programs, its batch encoder and its webhook receiver, which run beside the image. What
the test makes carries a label with the run's own tag, and it removes only that, pass or fail.
`crates/struct-supervisor` has unit tests for the settings, the logs, the restart budget and
how helper processes end (`cargo test` from the repository root).

## Third-party software

The image bundles ClickHouse, the OpenTelemetry collector, PostgreSQL and Debian's packages, and
`struct-server` and the supervisor are built from Rust crates, some of which build C libraries (for
Kafka, and the server's memory allocator, mimalloc), each under its own licence: see
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md). `licenses/rust-crates.tsv` lists the crates;
`rust-crates.sh` makes it, and the image's workflow fails when it is out of date.
