---
title: "Backups and upgrades"
description: "Back up your data, restore an installation and apply upgrades."
---

## What to back up

| Way you run Struct | Back up |
|---|---|
| All-in-one | The data volume: it holds PostgreSQL and ClickHouse |
| Standard | The data volume, for PostgreSQL, and your ClickHouse with its own backup tools |
| Scaled | Your PostgreSQL and your ClickHouse, with their own backup tools |

PostgreSQL holds keys, monitors, notification groups, firings and Observations. ClickHouse holds
the telemetry. In every case, also keep the administrator key in a secret store: a backup holds
only its hash.

If you set `STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE`, keep that key in a secret store too, apart from
the backups. A backup does not hold it, and what Struct seals with it can't be opened without it:
give a restored Struct, and every copy that shares its PostgreSQL, the same key. Nothing in this
release seals with it yet, so webhook secrets, Slack tokens and PagerDuty routing keys are in
PostgreSQL and in its backups as they were given: protect the backups as you protect those.

If you give Struct your own Kafka, Struct needs no backup of it: Kafka holds telemetry only until
it is written to ClickHouse.

The examples use a container named `struct` and a volume named `struct-data`, as in the
[quick start](quick-start.md).

## Back up the volume

Copy the volume while the container is stopped. A copy of a running database may not restore.

```bash
docker stop struct
docker run --rm --user 0 --entrypoint tar \
  -v struct-data:/var/lib/struct -v "$PWD":/backup \
  struct -czf /backup/struct-data.tar.gz -C /var/lib/struct .
docker start struct
```

This uses the `tar` inside the Struct image, so you need no other image. `--user 0` lets it write
the archive to your folder.

## Restore the volume

Restore into a new volume, then start Struct on it:

```bash
docker volume create struct-data-restored
docker run --rm --user 0 --entrypoint tar \
  -v struct-data-restored:/var/lib/struct -v "$PWD":/backup \
  struct -xzf /backup/struct-data.tar.gz -C /var/lib/struct
docker run -d --name struct-restored -p 127.0.0.1:8080:8080 --stop-timeout 30 \
  -v struct-data-restored:/var/lib/struct struct
```

Stop and remove the old container first if it uses port 8080. The restored Struct has the same
keys, monitors and telemetry as when you made the backup.

This is the all-in-one command. If your Struct ran with more settings, such as an outside
ClickHouse, give the restored container all of them too (every `-e` and every mounted file).
Without `STRUCT_CLICKHOUSE_URL`, for example, it would start the empty ClickHouse inside the
image instead of using yours.

## Dump PostgreSQL while Struct runs

In the all-in-one and standard ways, you can dump the PostgreSQL inside the image without stopping
Struct:

```bash
docker exec struct pg_dump --host /run/struct/postgres --username struct \
  --format custom struct > struct.dump
```

The dump holds keys, monitors, notification groups, firings and Observations, but no telemetry.

To restore it, start a new Struct on a new, empty volume, load the dump into it, and start it
again. This new Struct uses port 8081, so that it can start while the old one still uses 8080:

```bash
docker run -d --name struct-new -p 127.0.0.1:8081:8080 --stop-timeout 30 \
  -v struct-data-new:/var/lib/struct struct
until curl -sf http://localhost:8081/readyz > /dev/null; do sleep 1; done
docker exec -i struct-new pg_restore --host /run/struct/postgres --username struct \
  --dbname struct --clean --if-exists --single-transaction < struct.dump
docker restart struct-new
docker exec struct-new rm /var/lib/struct/admin-key
until curl -sf http://localhost:8081/readyz > /dev/null; do sleep 1; done
```

After the restart, the keys from the dump work. The new administrator key that the new Struct
wrote to `admin-key` does not, so the last command deletes it. As in
[Restore the volume](#restore-the-volume), give `struct-new` your Struct's other settings too, if
it had any.

## Upgrades

Struct updates its database tables itself, each time it starts: the step named `schema` in the logs
runs `struct-server migrate` before Struct serves anything. When there is nothing to change, it
says so:

```text
[schema] {...,"message":"struct-server migrate: PostgreSQL and ClickHouse are at head"}
```

With Kafka, the step also makes Struct's topics if they are missing, and the line ends with
`, and the Kafka topics exist`.

To upgrade:

1. Back up, as above.
2. Get the new image: pull its new version and tag it `struct`, or build it from the new version
   of this repository, as in the [quick start](quick-start.md#1-get-the-image).
3. Remove the old container and start the new image with the same volume and settings. For the
   all-in-one way:

   ```bash
   docker stop struct
   docker rm struct
   docker run -d --name struct -p 127.0.0.1:8080:8080 --stop-timeout 30 \
     -v struct-data:/var/lib/struct struct
   ```

   In the standard and scaled ways, give the new container every setting and mounted file the old
   one had: the same `STRUCT_POSTGRES_URL`, `STRUCT_CLICKHOUSE_URL`, login, database and schema
   names, administrator and credential key files, and `STRUCT_KAFKA_*` settings. A setting left
   out falls back to its default, and for the database addresses that means the empty databases
   inside the image. Without `STRUCT_KAFKA_BROKERS`, what waits in Kafka stays there unwritten.
   Keep your `docker run` command, or your Compose file, so that you can run it again as it is.

4. Wait until `/readyz` answers `200`, and read `docker logs struct` for the `[schema]` lines.

Things to know:

- **You cannot go back by changing the image only.** An older Struct refuses to start on tables
  that a newer one has updated, and its error says so. To go back, restore the backup you made
  before the upgrade.
- **Several copies.** Copies that start together take turns: one updates the tables, the others
  wait for it, up to `STRUCT_MIGRATION_LOCK_WAIT_SECONDS` (300 seconds by default).
- **Do not kill Struct while it updates the tables.** A start killed part-way, by a crash, `SIGKILL`
  or a `docker stop` that runs out of time, leaves a ClickHouse migration lock behind, and the next
  start stops with an error about it. The error names the process that held the lock and the
  `struct-server migrate --unlock` command that clears it.
  [Clear a migration lock left behind](#clear-a-migration-lock-left-behind) says when that is safe,
  and how to clear the lock in the image. The [server's README](https://github.com/struct-dot-ai/struct/blob/main/crates/struct-server/README.md)
  explains the lock.
- **Observation records of 9 to 121 fields, when you upgrade to the version that stores them.**
  Older versions refuse such a record as `signature_mismatch`, keep it as a dead letter and store
  the batch's other records. The new version stores it, so it writes a batch that holds one in
  different bytes, and ClickHouse cannot recognize those bytes as a repeat. This matters only for
  a batch that the old version was writing when it stopped and that the new version then writes
  again: with Kafka, a batch the old version had not acknowledged; without Kafka, a batch that its
  sender sends again because the old version did not answer. For such a batch, the new version can
  store its spans of at most eight fields a second time. Its events are not stored twice, with
  Kafka or without: the new version first checks which of the batch's events are already stored,
  by their position in the batch, and writes only the missing ones. With Kafka, one case is
  different: an events insert the old version sent that something between it and ClickHouse, such
  as a proxy, still holds can arrive after the new version wrote the batch, and store its events
  twice. [Kafka](kafka.md#what-is-delivered) says how to rule that out. In both cases it also stores the
  wider records, which the old version had already kept as dead letters. Batches with no record of 9 to 121
  fields are written in the same bytes as before, and ClickHouse drops their repeats as
  usual. To avoid the repeat, before step 3, stop the services that send Observations, and
  then let the old version write and acknowledge everything already queued. Stopping the senders
  alone is not enough, because batches already queued are still written again by the new version.
  With Kafka, wait until the `struct-observations` consumer group has no lag on any partition, for
  example with `rpk group describe struct-observations`: that shows the old version committed its
  acknowledgements, which writing the rows alone does not. Without Kafka, a sender's `202` answer
  only says the batch was queued, not that it was written. Stop the old version with its usual
  stop timeout, and check that its last log lines include
  `the Observation consumer wrote what was queued and stopped`. If they say instead that it had not
  written everything queued by the stop deadline, the batches still queued were not written. If the
  old version was stopped by force, or a write or an acknowledgement failed before it stopped, the
  repeat above can still happen.
- **Slack alerts of firings open during an upgrade.** A firing whose Slack alert an older Struct
  posted as the plain message keeps the plain message until it ends: its reminders and its
  all-clear reply in that message's thread. Firings after the upgrade get the
  [alert card](monitors-and-alerts.md#slack) where it applies.
- **PostgreSQL's major version.** The image carries PostgreSQL 16, and its data in the volume
  belongs to that major version. An image with another major version will not start on it. To move,
  dump the data with the old image and restore it into the new one, as above. The dump holds no
  telemetry, so in the all-in-one way the telemetry stays in the old volume. Until new telemetry
  reaches the new Struct, its monitors see none, so an open firing can resolve at once and send its
  `resolved` alert. To keep the telemetry, stop the old container after the dump. Then, before the
  new image first starts, make the new volume a copy of the old one without its PostgreSQL data and
  its administrator key:

  ```bash
  docker run --rm --user 0 --entrypoint bash \
    -v struct-data:/from:ro -v struct-data-new:/var/lib/struct struct \
    -o pipefail -c 'tar -C /from --exclude=./postgres --exclude=./admin-key -cf - . | tar -C /var/lib/struct -xpf -'
  ```

  If the command fails, the copy may be incomplete: make a new empty volume and run it again.
  Then start the new image on `struct-data-new` and restore the dump into it, as above.

## Clear a migration lock left behind

The copy of Struct that updates ClickHouse's tables holds a lock while it does: a table named
`struct_migrations_lock`, whose comment names that copy's process. A stop releases the lock, but a
process killed while it holds it leaves the table behind. Each later start then waits for it, up to
`STRUCT_MIGRATION_LOCK_WAIT_SECONDS`, and stops the container with exit code 1 and an error like
this one in `docker logs struct`:

```text
[schema] {...,"error":"another process holds the migration lock of the ClickHouse database default at http://127.0.0.1:8123, since 2026-12-08T01:30:35Z, and this start gave up after waiting 300s (STRUCT_MIGRATION_LOCK_WAIT_SECONDS). The holder: host=… pid=… started_ms=… id=… struct-telemetry=…. If that process is gone, clear the lock with: struct-server migrate --unlock '…'"}
```

**Clear the lock only once its holder has stopped.** Dropping a lock that a running update holds
stops that update part-way, and another start may take the lock while it still runs. The holder's
`host` is the hostname of the container it ran in, which this prints for a container:

```bash
docker inspect -f '{{.Config.Hostname}}' struct
```

- **All-in-one.** The ClickHouse inside the image listens inside the container only, so only the
  container's own start takes the lock. Once the container has stopped with this error, the holder
  has stopped too.
- **Your own ClickHouse**, in the standard and scaled ways. Other copies of Struct may use it, and
  the holder may be one of them, updating the tables now. Stop every running container whose
  hostname is the holder's, and keep it from starting again by itself (`docker update --restart no`,
  if it has a restart policy). A copy stopped while it holds the lock releases it, so a lock that
  still names the same holder after that was left by a process that has stopped.

The error's `struct-server migrate --unlock` command does not work through `docker exec` when a
database runs inside the image, in the all-in-one and standard ways: it needs settings that the
image gives only to its own processes, such as the address of the PostgreSQL inside the image and
the password of the ClickHouse inside it, which changes at each start. In the all-in-one way, use
the ClickHouse client inside the image instead:

1. Start the container again with `docker start struct`. Its start waits for the lock again, up to
   `STRUCT_MIGRATION_LOCK_WAIT_SECONDS`, and `docker logs struct` shows
   `waiting for the ClickHouse migration lock`.
2. While it waits, see who holds the lock:

   ```bash
   docker exec struct clickhouse client --query "SELECT comment FROM system.tables WHERE database = 'default' AND name = 'struct_migrations_lock'"
   ```

3. If it prints the holder the error named, clear the lock:

   ```bash
   docker exec struct clickhouse client --query "DROP TABLE IF EXISTS default.struct_migrations_lock SYNC"
   ```

The waiting start looks for the lock every second. At its next look it takes the lock and finishes
updating the tables: it applies the update that was killed part-way again, from its first
statement. Then `/readyz` answers `200`. If the container stops before you clear the lock, start it
again and repeat steps 2 and 3.

If you set `STRUCT_CLICKHOUSE_DATABASE`, write its value in place of `default` in both commands.

With your own ClickHouse, once the holder has stopped as above, run the same two statements with
your own ClickHouse client, signed in with Struct's ClickHouse login (`STRUCT_CLICKHOUSE_USER`):
clear the lock only if the first still prints the holder the error named. Then start the containers
you stopped.
