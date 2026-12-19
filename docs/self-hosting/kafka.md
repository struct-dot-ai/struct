---
title: "Kafka and Redpanda"
description: "Use an external queue and understand delivery and recovery behavior."
---

Without Kafka, Struct hands telemetry from ingest straight to the collector inside the container,
and Observation batches to a queue in its own memory. What Struct has answered for but not yet
written to ClickHouse is lost if the container dies.

With your own Kafka or Redpanda, ingest writes telemetry and Observation batches to Kafka instead,
and answers the sender only once the brokers have them. The collector and Struct's Observation
consumer read them from Kafka and write them to ClickHouse. This gives you two things:

- **Nothing Struct answered for is lost** when a container, the collector or ClickHouse fails. It
  waits in Kafka until it is written, as long as Kafka keeps it.
- **Several copies of Struct share one queue.** Any copy writes what any copy received.

The image holds no Kafka or Redpanda: you run it yourself, and give Struct its address with
`STRUCT_KAFKA_BROKERS`. Without that setting, nothing on this page applies.

## Try it on one computer

This runs Redpanda, which speaks Kafka's protocol, in a container next to an all-in-one Struct, on a
Docker network of their own:

```bash
docker network create struct-net
docker run -d --name redpanda --network struct-net redpandadata/redpanda:v26.2.5 \
  redpanda start --overprovisioned --smp 1 --memory 1G --reserve-memory 0M --check=false \
  --kafka-addr PLAINTEXT://0.0.0.0:9092 --advertise-kafka-addr PLAINTEXT://redpanda:9092
until docker exec redpanda rpk cluster info 2> /dev/null | grep -q '^[0-9]*\*'; do sleep 1; done
docker run -d --name struct --network struct-net -p 127.0.0.1:8080:8080 --stop-timeout 30 \
  -v struct-data:/var/lib/struct \
  -e STRUCT_KAFKA_BROKERS=redpanda:9092 \
  struct
```

The `until` line waits until Redpanda has a controller and can make topics. The first lines of
`docker logs struct` say that telemetry goes through Kafka:

```text
[supervisor] struct-supervisor 0.1.0
[supervisor] PostgreSQL bundled; ClickHouse bundled, database default; Kafka redpanda:9092 over PLAINTEXT, topics struct-* (telemetry goes through it); data directory /var/lib/struct
```

Wait until Struct is ready. With Kafka, `/readyz` checks that a broker answers, where it checked the
collector before:

```bash
export STRUCT_URL=http://localhost:8080
until curl -sf $STRUCT_URL/readyz > /dev/null; do sleep 1; done
curl -s $STRUCT_URL/readyz
```

```json
{"checks":{"kafka":"ok","postgres":"ok"},"roles":{"api":"serving","evaluator":"serving","ingest":"serving","observations":"serving"},"status":"ready"}
```

Struct made its topics when it started:

```bash
docker exec redpanda rpk topic list
```

```text
NAME                        PARTITIONS  REPLICAS
struct-observation-batches  12          1
struct-otlp-logs-json       12          1
struct-otlp-logs-proto      12          1
struct-otlp-metrics-json    12          1
struct-otlp-metrics-proto   12          1
struct-otlp-traces-json     12          1
struct-otlp-traces-proto    12          1
```

Now follow the [quick start](quick-start.md#3-read-the-administrator-key) from step 3: read the
administrator key, make an ingest key, send the trace and read it back. With Kafka, Struct answers
the trace with `{}` where the quick start shows `{"partialSuccess":{}}`: both mean it accepted the
span. The trace goes through the topic `struct-otlp-traces-json`. The collector reads that topic as
the consumer group `struct-collector-traces-json`:

```bash
docker exec redpanda rpk group describe struct-collector-traces-json
```

```text
GROUP                  struct-collector-traces-json
COORDINATOR-NODE       0
COORDINATOR-PARTITION  __consumer_offsets/0
STATE                  Stable
BALANCER               cooperative-sticky
MEMBERS                1
TOTAL-LAG              0
```

`TOTAL-LAG 0` means the collector has written everything in the topic to ClickHouse. The rest of
the answer lists each partition, and the one that held the trace has a `CURRENT-OFFSET` of 1.

To remove what this section made, with the volume Redpanda made for its data (`-v`):

```bash
docker rm -f -v struct redpanda
docker volume rm struct-data
docker network rm struct-net
```

## Settings

Set `STRUCT_KAFKA_BROKERS` to one or more brokers, as `host:port` pairs separated by commas. The
other settings say how Struct reaches them: a prefix for its topics and groups, TLS, and a login.
[Settings](settings.md#kafka) lists each with its default.

A Kafka setting that does not fit stops the container with exit code 2, as other wrong settings do
(see [Wrong settings](settings.md#wrong-settings)). For example: a protocol or login mechanism that
Struct does not know, a login with `PLAINTEXT` or `SSL`, `SASL_SSL` without a login, a certificate
file without TLS, or any of them without `STRUCT_KAFKA_BROKERS`.

## Topics and consumer groups

Struct uses seven topics. Each name starts with `STRUCT_KAFKA_TOPIC_PREFIX`, `struct-` by default:

| Topic | Holds |
|---|---|
| `struct-otlp-traces-proto`, `struct-otlp-traces-json` | Traces, as sent: protobuf or JSON |
| `struct-otlp-metrics-proto`, `struct-otlp-metrics-json` | Metrics. The protobuf topic also takes the metric points of native Observation batches |
| `struct-otlp-logs-proto`, `struct-otlp-logs-json` | Logs. The protobuf topic also takes Observation batches in the compact format, as logs, and the health records of native batches |
| `struct-observation-batches` | Observation batches in the native format |

When it starts, Struct makes the topics that are missing, each with 12 partitions, the brokers'
default replication factor, and `max.message.bytes` of 20971520 (20 MiB). The `schema` step makes
them, before the collector and the server start. A topic that exists already is used as it is.

If Struct's login may not create topics, make them before Struct's first start, with at least that
`max.message.bytes`. With Redpanda's `rpk`, for example:

```bash
for topic in otlp-traces-proto otlp-traces-json otlp-metrics-proto otlp-metrics-json \
    otlp-logs-proto otlp-logs-json observation-batches; do
  rpk topic create "struct-$topic" --partitions 12 --topic-config max.message.bytes=20971520
done
```

Struct reads the topics as seven consumer groups, named with the same prefix:

| Group | Reads |
|---|---|
| `struct-collector-traces-proto`, `struct-collector-traces-json`, and the same for `metrics` and `logs` | The collector, one group for each OTLP topic |
| `struct-observations` | Struct's Observation consumer, the topic `struct-observation-batches` |

A new group starts at the oldest record the topic still keeps.

Struct's login needs, on the topics whose names start with the prefix, the right to describe, read
and write them, and to create them unless you made them yourself. On the consumer groups whose names
start with the prefix, it needs the right to describe and read them.

## What is delivered

Struct delivers telemetry **at least once, with repeats dropped**:

1. Ingest answers a sender, `200` for OTLP and `202` for an Observation batch, only once every
   in-sync replica of the topic has the record.
2. The collector and the Observation consumer mark a record as read (they commit its offset) only
   after what it holds is in ClickHouse. If a copy of Struct, its collector or ClickHouse fails
   before that, the record stays in Kafka, and the next reader of its partition reads it again.
3. OTLP records, and the spans of Observation batches, are written again with the same inserts when
   they are read again. ClickHouse drops them as repeats, as long as they come within the last
   10,000 inserts into their table: Struct sets this on the tables it makes. Replicated tables keep
   such a window by themselves. Observation events use batch seeds and stored positions instead;
   their retention and handover limits are described below.
4. The Observation consumer combines the events of many batches into one insert, so it recognises
   a batch by its seed, 16 random bytes the SDK draws once per batch and sends unchanged on every
   retry. Each copy remembers the seeds it stored for at least 5 minutes, and reads the newest back
   from ClickHouse when it starts, once an insert an earlier run left on its way is stored or
   refused. Initial event writes wait until ClickHouse's clock passes client creation plus the
   insert timeout (30 seconds on the server), and longer while earlier inserts or asynchronous work
   remain unsettled. Ingest keys each batch's record by its seed, so a batch sent
   again lands on the partition that read it first, as long as the topic's partition count stays
   the same. For 5 minutes after partitions move to a copy,
   that copy checks ClickHouse for the seeds it has not seen before it writes them. Before
   partitions move away from a running copy, it starts no new events insert for their batches and
   waits until the ones it sent have ended, so the copy that takes them over finds those batches
   stored. While ClickHouse is down, that wait holds the move, and the group's other partitions
   wait for it too.

What this means for you:

- Data that Struct answered with `200` or `202` is stored, even when the copy that took it dies a
  moment later. It is stored once, except in the Observation event cases below.
- An Observation batch's events are stored once with one copy of Struct, also across restarts
  of this version (the first start after an upgrade has the exception below), and with several
  copies across clean restarts and partitions moving between them, as long as
  any copy that sends it again does so within 5 minutes of its storing or while it is among the
  10,000 most recently stored batches. Even with one copy, a batch sent again after both, more
  than 5 minutes later and behind 10,000 newer batches, can be stored twice. With several copies
  they can also be stored twice in these cases:
  - A copy dies while it is still writing the batch, and the copy that takes its partition over
    reads it again.
  - A running copy is removed from the group while it is still writing the batch: it waited for
    its inserts longer than the group allows (`max.poll.interval.ms`, which Struct sets to 24
    hours), or it lost its connection to the brokers for longer than the session timeout (10
    seconds). Its partitions then move without waiting for those inserts.
  - An SDK sends the batch again more than 5 minutes after its partition moved to a copy that has
    not seen it.
  - While you upgrade from a version whose ingest wrote batches without a key, an older copy took
    the batch and its retry reached a newer one. The older record and the retry can then sit on two
    partitions, read by two copies. To rule this out, stop every older copy, run one copy of the
    new version, and start the others only once that copy has read everything: for
    `struct-observation-batches`, the `struct-observations` group's committed offset equals the end
    offset on every partition (`rpk group describe struct-observations` shows a lag of 0), after
    SDKs have stopped retrying what the older copies accepted. Until you can see that, the
    duplicate is possible. Records the older version wrote stay in Kafka and are read as usual.
  - When you upgrade from an earlier version, an events insert that the earlier version sent and
    that something between Struct and ClickHouse, such as a proxy or load balancer, still holds can
    reach ClickHouse after the new version has read the batch again and stored it: the batch is then
    stored twice, even with one copy. Earlier versions sent these inserts without a deadline, so
    ClickHouse accepts such a request however late it arrives, and no wait at startup can cover it.
    Draining the topic does not help either: the batch is already stored again by then. To rule this
    out, make sure no request from the earlier version can still arrive before the new version
    starts: stop the earlier version, then wait until anything between it and ClickHouse has
    answered or dropped its requests, or restart that proxy, so nothing it held is sent on. With
    Struct connected to ClickHouse directly, nothing outlives the stopped process but inserts
    ClickHouse is already running, which the new version waits for at startup.
  - The topic `struct-observation-batches` gained partitions while batches were still being sent
    again: a batch's key then maps to another partition, and a retry can reach a copy that never
    saw it. Exactness needs a fixed partition count. To add partitions, run one copy of Struct,
    add them, and start the other copies only once that copy has read everything, as above.
- A `503` means Struct does not know whether the data was written: a broker that was only slow may
  still store it. Senders try a `503` again, and a repeat of data that was stored is dropped. The
  one exception is an Observation batch that was stored and is sent again: its dead letters (the
  records Struct refused, in `observation_dead_letters`) and the metric points of its header are
  stored a second time.
- Struct cannot bring back what the brokers lose. A record is as safe as its topic's replication.
  Struct sets no `min.insync.replicas`: set it on the brokers or on the topics, so that a record is
  on more than one broker before Struct answers.
- Records stay in Kafka for the topics' retention, which in the topics Struct makes is the brokers'
  default. What no copy has written by then is deleted. Keep the retention longer than ClickHouse
  may be down.
- Ingest checks that an OTLP body is well formed: protobuf must be a valid OTLP message, and JSON an
  object with the right lists. A body that fails gets `400`. A body that passes but still cannot be
  read is answered `200`, and the collector skips it.

ClickHouse 26.6, the version inside the image and the one it is tested with, refuses an insert that
holds a repeat beside new rows, with `Code: 49` and `Invalid partition key size: 0` in the
collector's log. This can happen when records are read again, as after a copy dies while it writes.
The collector tries again, and nothing is lost or written twice, but that partition's records wait
meanwhile, longer the busier ClickHouse is. ClickHouse 26.11 drops only the repeat.

## When the brokers are down

| When | What happens |
|---|---|
| At start | Struct waits for the brokers as it waits for the databases, up to `STRUCT_STORE_WAIT_SECONDS` (60 seconds). Then the container stops with exit code 1, and a `[schema]` line says what the brokers last answered |
| While Struct runs | A request waits 10 seconds for the brokers, 11 at most, then gets `503` with `Retry-After: 2`. `/readyz` answers `503`, with `"kafka":"unavailable"`, while no broker answers, so a load balancer stops sending |
| When they are back | New requests are answered as before. The collector and the Observation consumer go on from the last record they marked as read |

At start, the `[schema]` line ends with what the brokers last answered. Here
`STRUCT_KAFKA_BROKERS` named a port where nothing listened:

```text
Kafka gave no answer Struct could use: tried redpanda:9999 (STRUCT_KAFKA_BROKERS) 8 times over 62s; the last attempt said: Meta data fetch error: BrokerTransportFailure (Local: Broker transport failure); the client last reported: redpanda:9999/bootstrap: Connect to ipv4#172.18.0.2:9999 failed: Connection refused (after 0ms in state CONNECT, 312 identical error(s) suppressed)
```

A wrong password ends the same way, with `SASL authentication failed: security: Invalid
credentials`, and a broker certificate that does not verify with `certificate verify failed`.

**A replication factor the brokers refuse.** Struct makes its topics with the brokers' default
replication factor. The brokers refuse it when it asks for more brokers than are up, and Redpanda
also when it is below `minimum_topic_replications`. The start then stops with exit code 1, and the
message names each topic, why, and what to do:

```text
the Kafka topics could not all be made (struct-otlp-traces-proto: InvalidReplicationFactor (Broker: Invalid replication factor); ...). The brokers refused the replication factor Struct makes each topic with, which is their own default: either it asks for more brokers than are up, or, on Redpanda, it is below minimum_topic_replications. Set that default (default.replication.factor on Kafka, default_topic_replications on Redpanda) to a factor the brokers accept: no more than the brokers that are up, at least that minimum, and odd on Redpanda. Or make the topics yourself, with such a factor and at least max.message.bytes=20971520: struct-otlp-traces-proto, ...
```

While Struct runs, a topic with too few of its replicas up refuses writes: on Kafka, fewer in sync
than its `min.insync.replicas`; on Redpanda, fewer than a majority. Requests then get `503` after
10 to 11 seconds, as when the brokers are down. But `/readyz` asks the brokers only for a topic's
metadata, so its `200` does not mean that writes succeed. With two of three Redpanda brokers
stopped, it answered both `200` and `503` while writes failed and after the last one: some of its
checks ran out of their one second. So watch your brokers too.

## Several copies on one queue

Give every copy the same brokers and the same prefix, and run them the scaled way: the same
PostgreSQL, the same ClickHouse and the same administrator key file (see
[Running Struct for real](running.md#scaled-both-outside-several-copies)). For example:

```bash
docker run -d --name struct -p 8080:8080 --stop-timeout 30 \
  -v struct-data:/var/lib/struct \
  -v "$PWD/admin-key":/run/secrets/struct-admin-key:ro \
  -e STRUCT_ADMIN_KEY_FILE=/run/secrets/struct-admin-key \
  -e STRUCT_POSTGRES_URL=postgresql://struct:change-me@db.example.com:5432/struct \
  -e STRUCT_CLICKHOUSE_URL=https://clickhouse.example.com:8443 \
  -e STRUCT_CLICKHOUSE_USER=struct \
  -e STRUCT_CLICKHOUSE_PASSWORD=change-me \
  -e STRUCT_KAFKA_BROKERS=kafka-1.example.com:9092,kafka-2.example.com:9092,kafka-3.example.com:9092 \
  struct
```

- Each copy's collector and Observation consumer join the same seven groups, so Kafka shares each
  topic's partitions among the copies.
- A copy that stops leaves the groups at once. A copy that dies keeps its partitions for at most 10
  seconds after its last word to the brokers. Then the other copies take them over, and write what
  it had not.
- A topic that Struct makes has 12 partitions, so at most 12 copies read it at once. More copies
  still take requests, but read nothing from that topic. For more readers, make the topics yourself
  with more partitions, before the first start.
- Copies that share a prefix must share ClickHouse too: a record that one copy took may be written by
  another, into the ClickHouse that copy is given. To run separate installations on one Kafka, give
  each its own `STRUCT_KAFKA_TOPIC_PREFIX`.
- While ClickHouse does not answer, each collector holds the records it is writing in memory: up to
  256 KiB for each partition it reads, or one record when that one is larger, and the next batch of
  records it fetched. With large requests and one copy reading all 72 partitions of the six
  telemetry topics, that can pass a gigabyte. Raise `STRUCT_COLLECTOR_MEMORY_LIMIT_MIB` for the
  partitions each copy reads, or run more copies.

## A login and TLS

For brokers that need a login over TLS, signed by your own certificate authority:

```bash
docker run -d --name struct -p 8080:8080 --stop-timeout 30 \
  -v struct-data:/var/lib/struct \
  -v "$PWD/kafka-ca.pem":/run/secrets/kafka-ca.pem:ro \
  -e STRUCT_KAFKA_BROKERS=kafka-1.example.com:9093,kafka-2.example.com:9093 \
  -e STRUCT_KAFKA_SECURITY_PROTOCOL=SASL_SSL \
  -e STRUCT_KAFKA_SASL_MECHANISM=SCRAM-SHA-512 \
  -e STRUCT_KAFKA_SASL_USERNAME=struct \
  -e STRUCT_KAFKA_SASL_PASSWORD=change-me \
  -e STRUCT_KAFKA_CA_FILE=/run/secrets/kafka-ca.pem \
  struct
```

- `SASL_SSL` is a login over TLS. `SSL` is TLS without a login, and `SASL_PLAINTEXT` a login
  without TLS.
- Leave out `STRUCT_KAFKA_CA_FILE` when a public certificate authority signed the brokers'
  certificates: Struct then checks them against the authorities the image trusts.
- The password reaches the collector only through its environment. No log line shows it.

## What is not supported

- Client certificates, Kerberos (`GSSAPI`) and OAuth logins. A login is `PLAIN`, `SCRAM-SHA-256` or
  `SCRAM-SHA-512`.
- Other names for the topics and groups than the ones above, apart from the prefix.
- Reading how far behind the collectors are. Monitor checks still wait the fixed
  `STRUCT_EVALUATOR_ASSUMED_LAG_SECONDS` (120 seconds) for telemetry to land, and Struct says so in
  its logs when it starts, with `struct_evaluator.kafka_lag_not_read`. See
  [When alerts arrive](monitors-and-alerts.md#when-alerts-arrive).
