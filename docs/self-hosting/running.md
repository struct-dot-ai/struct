---
title: "Run Struct in production"
description: "Choose a storage layout, check readiness and run multiple copies."
---

The [quick start](quick-start.md) runs everything in one container. This page covers what to change
when Struct runs for real: where the databases live, the volume, ports, health checks, stopping and
starting.

The examples use an image named `struct`, pulled or built as the
[quick start](quick-start.md#1-get-the-image) shows.

## Three ways to run the image

The same image runs three ways. You pick one with settings: when you give Struct the address of an
outside PostgreSQL or ClickHouse, the copy inside the image does not start.

| Way | PostgreSQL | ClickHouse | Use it for |
|---|---|---|---|
| All-in-one | Inside the image | Inside the image | Trying Struct |
| Standard | Inside the image | Outside | Running one copy for real |
| Scaled | Outside | Outside | Several copies behind a load balancer |

The ClickHouse inside the image is for trying Struct. For real use, run ClickHouse outside the
container and point Struct at it.

Each way can also send telemetry through your own Kafka or Redpanda on its way to ClickHouse, so
that nothing Struct answered for is lost when a container dies, and so that several copies share
one queue. See [Your own Kafka or Redpanda](kafka.md).

### All-in-one

This is the quick start's command:

```bash
docker run -d --name struct -p 127.0.0.1:8080:8080 --stop-timeout 30 \
  -v struct-data:/var/lib/struct struct
```

### Standard: ClickHouse outside

Give Struct the ClickHouse address and login:

```bash
docker run -d --name struct -p 8080:8080 --stop-timeout 30 \
  -v struct-data:/var/lib/struct \
  -e STRUCT_CLICKHOUSE_URL=https://clickhouse.example.com:8443 \
  -e STRUCT_CLICKHOUSE_USER=struct \
  -e STRUCT_CLICKHOUSE_PASSWORD=change-me \
  struct
```

- `STRUCT_CLICKHOUSE_URL` is ClickHouse's HTTP interface: `http://` or `https://`, a host and, if
  needed, a port. Nothing else: no path, no login. With `https://`, the certificate must come from
  a public certificate authority, or from one in `STRUCT_CLICKHOUSE_CA_FILE`. See
  [ClickHouse over TLS](#clickhouse-over-tls).
- For a certificate your own authority signed, mount a PEM file of that authority into the
  container and name it in `STRUCT_CLICKHOUSE_CA_FILE`, such as
  `-v "$PWD/clickhouse-ca.pem":/run/secrets/clickhouse-ca.pem:ro -e STRUCT_CLICKHOUSE_CA_FILE=/run/secrets/clickhouse-ca.pem`.
- Struct creates its tables when it starts, in the database `default` unless you set
  `STRUCT_CLICKHOUSE_DATABASE`. It creates that database too if it is missing. The login must be
  allowed to do this, and to read and write the tables.
- The image is tested with ClickHouse 26.6.8.7, the version it carries inside.
- Keep the clocks of the Struct host and the ClickHouse host synchronized, for example with NTP.
  Each Observation events insert, with or without Kafka, carries a deadline set by Struct's clock,
  the send time plus the 30 s insert timeout, and ClickHouse refuses an insert it starts after that
  deadline by its own clock. With ClickHouse ahead by more than the insert timeout, every such
  insert is refused (code 395 in Struct's logs). With Struct ahead, a batch whose insert got no
  answer waits that much longer before it is checked and written again.
- The ClickHouse inside the image allows 4000 queries at once (`max_concurrent_queries`), not
  ClickHouse's default of 1000. Buffered inserts stay open through their flush, up to
  `STRUCT_CLICKHOUSE_FLUSH_MAX_MS`, and the part write. Struct groups Observation events, for up to
  one second or 64 MiB by default without Kafka and up to three seconds with it, and inserts each
  group directly. After each start, with or without Kafka, initial event writes wait until
  ClickHouse's clock passes client creation plus the insert timeout (30 seconds on the server),
  and longer while earlier inserts or asynchronous work remain unsettled, so an insert the
  previous run left on its way is stored or refused first. The ClickHouse flush setting applies only to buffered inserts. Several copies of
  Struct and other clients sharing ClickHouse can together have more than 1000 queries open.
  ClickHouse refuses the rest, and Struct sends its refused inserts again. For an outside
  ClickHouse that takes high rates, set the same in its server configuration, such as a file in
  `/etc/clickhouse-server/config.d/` holding
  `<clickhouse><max_concurrent_queries>4000</max_concurrent_queries></clickhouse>`.

To try this shape on one computer, you can run ClickHouse in a container next to Struct, on a
Docker network of their own:

```bash
docker network create struct-net
docker run -d --name clickhouse --network struct-net \
  -e CLICKHOUSE_USER=struct -e CLICKHOUSE_PASSWORD=change-me \
  -e CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT=1 \
  -v clickhouse-data:/var/lib/clickhouse \
  clickhouse/clickhouse-server:26.6.8.7
docker run -d --name struct --network struct-net -p 127.0.0.1:8080:8080 --stop-timeout 30 \
  -v struct-data:/var/lib/struct \
  -e STRUCT_CLICKHOUSE_URL=http://clickhouse:8123 \
  -e STRUCT_CLICKHOUSE_USER=struct \
  -e STRUCT_CLICKHOUSE_PASSWORD=change-me \
  struct
```

The first lines of `docker logs struct` show which way it runs:

```text
[supervisor] struct-supervisor 0.1.0
[supervisor] PostgreSQL bundled; ClickHouse external at http://clickhouse:8123, database default; Kafka not set; data directory /var/lib/struct
```

### Scaled: both outside, several copies

Give Struct the PostgreSQL address too. Then you can run as many copies as you like, against the
same PostgreSQL and ClickHouse, behind a load balancer:

```bash
docker run -d --name struct -p 8080:8080 --stop-timeout 30 \
  -v "$PWD/admin-key":/run/secrets/struct-admin-key:ro \
  -e STRUCT_ADMIN_KEY_FILE=/run/secrets/struct-admin-key \
  -e STRUCT_POSTGRES_URL=postgresql://struct:change-me@db.example.com:5432/struct \
  -e STRUCT_CLICKHOUSE_URL=https://clickhouse.example.com:8443 \
  -e STRUCT_CLICKHOUSE_USER=struct \
  -e STRUCT_CLICKHOUSE_PASSWORD=change-me \
  struct
```

- `STRUCT_POSTGRES_URL` is a `postgresql://` URL with the user, password, host, port and database.
  The database must exist. Struct creates its tables in the schema `struct` (set
  `STRUCT_POSTGRES_SCHEMA` to change it). The image is tested with PostgreSQL 16.
- Give every copy the same administrator key in a file, as above. Otherwise the first copy makes
  a key and writes it into its own data directory, where the other copies cannot see it.
  [Keys](keys.md#give-your-own-administrator-key) shows how to make the file.
- Copies can start at the same time. One copy changes the database tables; the others wait for it.
- Keys, monitors and alerts are shared through PostgreSQL. Each monitor is checked by one copy at a
  time.
- With Kafka, the copies share one queue too: telemetry that one copy took can be written by
  another. See [Several copies on one queue](kafka.md#several-copies-on-one-queue).

## Supported shapes

Each shape in this table was run on one amd64 computer with Docker. PostgreSQL, ClickHouse,
PgBouncer and Redpanda ran in containers of their own beside Struct, and alerts went to a webhook
receiver on the same computer. [Shapes nobody has run](#shapes-nobody-has-run) are listed after
it.

| Shape | Result |
|---|---|
| ClickHouse outside, over HTTP | Works |
| ClickHouse outside, over HTTPS, with a certificate from your own certificate authority | Works with `STRUCT_CLICKHOUSE_CA_FILE` naming a PEM file of that authority: telemetry, queries, Observations, monitors that fired and their webhooks, and a restart. Run without Kafka. See [ClickHouse over TLS](#clickhouse-over-tls) |
| PostgreSQL outside, with TLS required | Works. Add `sslmode=verify-full` to `STRUCT_POSTGRES_URL` so that Struct checks the certificate. See [PostgreSQL over TLS](#postgresql-over-tls) |
| PostgreSQL through PgBouncer 1.26 in transaction mode, with TLS on both sides | Works |
| PostgreSQL 17 outside, loaded from a dump of the PostgreSQL 16 inside the image | Works |
| Two copies, then three, without Kafka, on the same PostgreSQL and ClickHouse | Works, with one limit. See [Several copies without Kafka](#several-copies-without-kafka) |
| A read-only root filesystem (`docker run --read-only`) | Works with two temporary filesystems. See [A read-only root filesystem](#a-read-only-root-filesystem) |
| `docker restart`, `docker stop` and `docker start`, and a new container on the same volume, with the PostgreSQL inside the image | Works: keys, monitors, open firings and telemetry are kept |
| A volume whose PostgreSQL data another major version of PostgreSQL made | Refused at once, with exit code 1 and a line that says to dump and restore |
| The PostgreSQL inside the image moved to a new volume with a dump and a restore | Works. In the all-in-one way, the telemetry stays in the old volume unless you copy it. See [Upgrades](backups-and-upgrades.md#upgrades) |
| Your own Kafka or Redpanda (Redpanda 26.2.5) | Works. A broker restart and a 40-second outage lost nothing Struct answered for, as [When the brokers are down](kafka.md#when-the-brokers-are-down) says |

### ClickHouse over TLS

With an `https://` address, Struct checks ClickHouse's certificate against the public certificate
authorities built into Struct, and those in the PEM file that `STRUCT_CLICKHOUSE_CA_FILE` names.
Mount the file into the container. Struct, its monitor checks and the collector inside the image
all trust it. Without the setting, a file mounted over the image's list of authorities, or
`SSL_CERT_FILE`, changes nothing.

Struct does not fall back to plain HTTP. A certificate it refuses stops the start at once, with
exit code 1, and the `[schema]` line says why:

```text
ClickHouse's TLS certificate was refused, which waiting does not change: tried https://clickhouse:8443 (STRUCT_CLICKHOUSE_URL), and the connection said: error sending request: client error (Connect): invalid peer certificate: UnknownIssuer. Struct checks it against the public certificate authorities only; for a certificate a private authority signed, name a PEM file of that authority in STRUCT_CLICKHOUSE_CA_FILE
```

With the setting, the line's last sentence names the file instead:
`Struct checks it against the public certificate authorities and those in /run/secrets/clickhouse-ca.pem (STRUCT_CLICKHOUSE_CA_FILE)`.
ClickHouse's own log shows the refusal as `tlsv1 alert unknown ca`. A certificate from a public
certificate authority should work, but has not been run.

### PostgreSQL over TLS

Ask for TLS in `STRUCT_POSTGRES_URL`, and give Struct your certificate authority in a file:

```bash
docker run -d --name struct -p 8080:8080 --stop-timeout 30 \
  -v "$PWD/admin-key":/run/secrets/struct-admin-key:ro \
  -v "$PWD/postgres-ca.pem":/run/secrets/postgres-ca.pem:ro \
  -e STRUCT_ADMIN_KEY_FILE=/run/secrets/struct-admin-key \
  -e STRUCT_POSTGRES_URL='postgresql://struct:change-me@db.example.com:5432/struct?sslmode=verify-full&sslrootcert=/run/secrets/postgres-ca.pem' \
  -e STRUCT_CLICKHOUSE_URL=http://clickhouse.example.com:8123 \
  -e STRUCT_CLICKHOUSE_USER=struct \
  -e STRUCT_CLICKHOUSE_PASSWORD=change-me \
  struct
```

- `sslmode=verify-full` uses TLS, and checks the certificate and the host name. Leave out
  `sslrootcert` when a public certificate authority signed the certificate.
- `sslmode=require` uses TLS but does not check the certificate.
- Without `sslmode`, Struct uses TLS when the server offers it, and plain text when it does not.
- When the certificate does not verify, Struct tries for `STRUCT_STORE_WAIT_SECONDS`, then the
  container stops with exit code 1. When the certificate authority is not trusted, the `[schema]`
  line ends with `invalid peer certificate: UnknownIssuer`.

To go through PgBouncer in transaction mode, point the same URL at PgBouncer.

### Several copies without Kafka

Two copies, then three, were started in the same second on empty databases. Each had its own port.
There were six monitors, and failed spans went to each copy in turn for seven minutes:

- One copy updated the tables. The others waited for it, then found them up to date.
- A key made through one copy worked on the others.
- Every span a copy answered with `200` was stored once, with the one exception below.
- An Observation batch's events are stored at least once. Each copy keeps its own list of batch
  seeds: the batches it stored, and the newest seeds it read from ClickHouse when it started. A
  batch an SDK sends again to a different copy, for example after a timeout, can have its events
  stored twice. A batch sent again to the same copy has its events stored once if it comes within
  300 seconds of being stored, or while it is among that copy's 10,000 most recently stored
  batches. Outside both, they can be stored again.
- An Observation batch's spans are written as inserts of their own, whichever copy writes them.
  ClickHouse drops a span insert sent again while it is among the span table's last 10,000
  inserts. Once 10,000 other span inserts have come since, it can be stored again.
- Each monitor was checked once a minute by one copy, never by two. Each alert was sent once: one
  `firing` alert for each monitor, and one `resolved` alert for each monitor whose failed spans
  stopped.
- One of three copies was killed with `SIGKILL`. The other two checked its monitors on time from
  then on, and sent no alert twice.

The exception is the limit that [What survives a restart](#what-survives-a-restart) names: a copy
keeps telemetry in memory for a few seconds before it writes it to ClickHouse. The 5 spans that the
killed copy answered in its last second were lost. With [Kafka](kafka.md), nothing Struct answered
for is lost.

### A read-only root filesystem

With `--read-only`, give Struct its data volume, as always, and two temporary filesystems owned by
the container's user:

```bash
docker run -d --name struct -p 127.0.0.1:8080:8080 --stop-timeout 30 --read-only \
  -v struct-data:/var/lib/struct \
  --tmpfs /run/struct:uid=10001,gid=10001,mode=0755 \
  --tmpfs /home/struct:uid=10001,gid=10001,mode=0700 \
  struct
```

| Path | What Struct writes there | Without it |
|---|---|---|
| `/run/struct` | The socket and lock files of the PostgreSQL inside the image. With Kafka over TLS or with a login, the collector's settings for it | With the PostgreSQL inside the image, the container stops at once with exit code 2: `cannot make /run/struct/postgres: Read-only file system` |
| `/home/struct` | The login that `docker exec struct clickhouse client` uses for the ClickHouse inside the image, written at each start | Struct runs, but `clickhouse client` cannot sign in, so the commands that [clear a migration lock](backups-and-upgrades.md#clear-a-migration-lock-left-behind) fail |

Nothing else needs to be writable. The all-in-one way ran like this for seven minutes, with
telemetry, queries and a monitor that fired and resolved, and logged no write error. The all-in-one
way with Kafka, and the scaled way with its data volume alone, also started, took telemetry and
answered queries without a write error.

### Shapes nobody has run

- ClickHouse Cloud and other hosted ClickHouse services, and any ClickHouse over TLS with a
  certificate from a public certificate authority.
- Kafka together with a ClickHouse whose certificate your own certificate authority signed.
- Hosted PostgreSQL services.
- A replicated ClickHouse cluster.
- arm64: the shapes above were run on amd64 only.

## The data volume

Struct keeps everything that must survive a restart under `/var/lib/struct`:

| Path | Holds | When |
|---|---|---|
| `admin-key` | The administrator key, written at first start, until you delete it | Unless you give your own key |
| `postgres/` | The PostgreSQL inside the image | All-in-one and standard |
| `clickhouse/` | The ClickHouse inside the image | All-in-one |

Mount a volume there in every shape, because Struct writes the administrator key there when you do
not give your own.

The container runs as user 10001, group 10001. A named Docker volume gets the right owner by
itself. If you mount a folder of the host instead, give it to that user first:

```bash
sudo chown -R 10001:10001 /srv/struct-data
```

## Ports

Struct listens on one port, 8080, for everything: the API, telemetry, and the health checks.
Publish it with `-p`. Use `STRUCT_PORT` to change the port inside the container, and
`STRUCT_INGEST_PORT` to receive telemetry on a port of its own (publish that one too). The other
programs in the image listen only inside the container.

Struct speaks plain HTTP. It has no setting for TLS. Anywhere beyond your own computer, put a proxy
or load balancer that handles TLS in front of it, and redact `x-struct-ingest-key` from the
proxy's logs (see [Reverse proxy logs](keys.md#reverse-proxy-logs)).

## Health checks

| Path | Answers |
|---|---|
| `GET /readyz` | 200 when every part of Struct is serving and PostgreSQL and the collector answer (with Kafka: PostgreSQL and a broker); 503 while it starts or when one of them is not ready. The JSON body says which |
| `GET /healthz` | 200 `{"status":"ok"}` while the server process runs |

Point a load balancer or a readiness probe at `/readyz`, and a liveness probe at `/healthz`.

The image has no health check of its own. To give Docker one:

```bash
docker run -d --name struct -p 127.0.0.1:8080:8080 --stop-timeout 30 \
  --health-cmd 'curl -fsS -o /dev/null http://127.0.0.1:8080/readyz' \
  --health-interval 10s --health-timeout 5s --health-start-period 120s \
  --restart unless-stopped \
  -v struct-data:/var/lib/struct struct
```

`docker ps` then shows `(healthy)` once Struct is ready. If you set `STRUCT_PORT`, use that port
in the health command instead of 8080.

## Logs

```bash
docker logs struct
```

Every line starts with the program that wrote it: `[supervisor]`, `[postgres]`, `[clickhouse]`,
`[schema]`, `[collector]` or `[struct-server]`. The supervisor is the container's first program: it
starts the others in order, starts them again when they stop, and stops them in order.

Struct's own lines are JSON, one object per line. Set `STRUCT_LOG_FORMAT=text` for lines a person
reads more easily, and `RUST_LOG` to change how much is written (see [Settings](settings.md#logs)).

## Stopping and starting

```bash
docker stop struct      # stops every program in order
docker start struct     # starts again with the same data
docker restart struct
```

Stopping takes a few seconds and at most 29 with the default settings, so always give the
container 30 seconds: `--stop-timeout 30` with `docker run`, or `stop_grace_period: 30s` in
Docker Compose.

When a program inside stops by itself, the supervisor starts it again after 1, 2, 4, 8 and 16
seconds. After the sixth failure within 5 minutes, the container stops with exit code 1, so that
Docker (`--restart unless-stopped`) or your orchestrator can take over.

| Exit code | Meaning |
|---|---|
| 0 | Stopped when asked |
| 1 | A program could not be kept running, the database update at start failed, the PostgreSQL data in the volume cannot be used, or, with Kafka, the brokers did not answer at start or Struct's topics could not be made. The logs say which |
| 2 | A setting is wrong, or the data directory cannot be written. The logs name each wrong setting |

## What survives a restart

| What | After `docker stop` and `docker start` |
|---|---|
| Keys, monitors, notification groups, firings, Observations | Kept: they are in PostgreSQL |
| Telemetry | Kept: it is in ClickHouse, for as long as the next section says |
| Telemetry sent in the last seconds before a crash | Without Kafka, can be lost: the collector keeps telemetry in memory until it has written it to ClickHouse, usually within 5 seconds. A clean `docker stop` gives it time to write. With Kafka, kept: it waits in Kafka until a collector writes it (see [What is delivered](kafka.md#what-is-delivered)) |
| The `admin-key` file | Kept until you delete it. Struct does not write it again |
| Data in a container you removed with `docker rm` | Kept only if it was in a named volume or a host folder |

Removing the container (`docker rm`) and running a new one with the same volume and settings is the
same as a restart. That is also how you change a setting: remove the container and run it again
with the new setting.

## How long telemetry is kept

ClickHouse deletes old telemetry by itself:

| Data | Kept for |
|---|---|
| Spans, logs, metric points and Observations | 30 days |
| Per-minute summaries of spans and logs | 30 days |
| Per-hour summaries of spans, logs and metrics | 365 days |
| Observation batches that could not be written | 14 days |

ClickHouse removes old rows when it next merges its data, so some stay a little longer. This
release has no setting for these times.
