---
title: "Self-hosting quickstart"
description: "Get the container image, start Struct and send your first trace."
---

This page starts Struct on your computer, with everything inside one container. Then it sends one
trace and reads it back. You need Docker, `curl` and `jq` (see
[What you need](overview.md#what-you-need)).

## 1. Get the image

Pull the published image by its version, and give it the short name `struct` that the commands on
these pages use:

```bash
docker pull ghcr.io/struct-dot-ai/struct:0.1.0
docker tag ghcr.io/struct-dot-ai/struct:0.1.0 struct
```

The same image is on Docker Hub as `structai/struct:0.1.0`. It runs on `linux/amd64` and
`linux/arm64`. Both registries serve one image index with the digest
`sha256:91faea525d015ba51d231a12ff7ff26de8a11e8548003beafdb3b2c6831ab8a0`. To run exactly those
bytes, pull `ghcr.io/struct-dot-ai/struct@sha256:91faea525d015ba51d231a12ff7ff26de8a11e8548003beafdb3b2c6831ab8a0`
instead and tag that.

### Build it from source instead

To run your own changes, build the image with Docker Buildx from the root folder of this
repository (the folder that holds `image/`):

```bash
docker buildx build --load -f image/Dockerfile -t struct .
```

The first build compiles Struct from source, so it takes some minutes. `--load` puts the image
where `docker run` finds it, whichever Buildx builder you use. The image's
[README](https://github.com/struct-dot-ai/struct/blob/main/image/README.md#building) has more ways to build it.

## 2. Start Struct

```bash
docker run -d --name struct -p 127.0.0.1:8080:8080 --stop-timeout 30 \
  -v struct-data:/var/lib/struct struct
```

- `-p 127.0.0.1:8080:8080` opens port 8080 to this computer only. Struct serves the web app, the
  API and telemetry on this one port.
- `-v struct-data:/var/lib/struct` keeps the data in a Docker volume named `struct-data`, so it
  survives a restart.
- `--stop-timeout 30` gives Struct enough time to stop cleanly.

Wait until Struct is ready. This takes a few seconds:

```bash
export STRUCT_URL=http://localhost:8080
until curl -sf $STRUCT_URL/readyz > /dev/null; do sleep 1; done
curl -s $STRUCT_URL/readyz
```

A ready Struct answers:

```json
{"checks":{"collector":"ok","postgres":"ok"},"roles":{"api":"serving","evaluator":"serving","ingest":"serving","observations":"serving"},"status":"ready"}
```

If it is not ready after a minute, read its logs with `docker logs struct`.

## 3. Read the administrator key

At its first start, Struct makes an administrator key and writes it to a file in the volume. The
logs say where the file is. They never show the key.

```bash
ADMIN_KEY=$(docker exec struct cat /var/lib/struct/admin-key)
echo "$ADMIN_KEY"
```

The key starts with `ak-`. Keep it in a password manager or a secret store, then delete the file:

```bash
docker exec struct rm /var/lib/struct/admin-key
```

Struct stores only a hash of the key, so it cannot show it again. If you lose it, give Struct a new
one: see [Keys](keys.md#the-administrator-key).

To sign in as yourself, use the key once to make the first admin account: see
[Accounts](accounts.md#make-the-first-admin).

## 4. Make an ingest key

Applications send telemetry with an ingest key, never with the administrator key.

```bash
INGEST_KEY=$(curl -s -X POST $STRUCT_URL/api/ingest-keys/ \
  -H "Authorization: Bearer $ADMIN_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"name": "quick start"}' | jq -r .token)
echo "$INGEST_KEY"
```

The key starts with `pk-v2.`. Struct shows it only in this answer.

## 5. Send a trace

Struct takes OpenTelemetry data (OTLP) over HTTP, on the same port. This sends one failed span of a
service named `checkout`, timed now:

```bash
START=$(( $(date +%s) * 1000000000 ))
END=$(( START + 250000000 ))
cat > trace.json <<EOF
{"resourceSpans": [{
  "resource": {"attributes": [
    {"key": "service.name", "value": {"stringValue": "checkout"}}
  ]},
  "scopeSpans": [{"spans": [{
    "traceId": "5b8efff798038103d269b633813fc60c",
    "spanId": "eee19b7ec3c1b174",
    "name": "POST /checkout",
    "kind": 2,
    "startTimeUnixNano": "$START",
    "endTimeUnixNano": "$END",
    "status": {"code": 2, "message": "card declined"}
  }]}]
}]}
EOF
curl -s -X POST $STRUCT_URL/v1/traces \
  -H "x-struct-ingest-key: $INGEST_KEY" \
  -H 'Content-Type: application/json' \
  --data-binary @trace.json
```

Struct answers `{"partialSuccess":{}}`: it accepted the span.

## 6. See it

New data takes a few seconds to show, up to about 10. List the services Struct has seen in the last
day:

```bash
curl -s $STRUCT_URL/api/telemetry/services \
  -H "Authorization: Bearer $ADMIN_KEY" | jq .
```

```json
{
  "since": "2026-12-06T02:40:35.951093Z",
  "services": [
    {
      "serviceName": "checkout",
      "traces": {
        "lastSeenAt": "2026-12-07T02:40:30Z",
        "count": 1
      },
      "logs": null,
      "metrics": null
    }
  ],
  "truncated": false
}
```

Then read the span itself with a query:

```bash
cat > query.json <<'EOF'
{"document": {
  "version": "struct-condition/1",
  "kind": "query",
  "queries": [{
    "name": "spans",
    "signal": "traces",
    "filter": "service.name = 'checkout'",
    "select": ["timestamp", "span.name", "status", "duration"],
    "limit": 10
  }],
  "range": {"last": "15m"},
  "result": "raw"
}}
EOF
curl -s -X POST $STRUCT_URL/api/telemetry/query \
  -H "Authorization: Bearer $ADMIN_KEY" \
  -H 'Content-Type: application/json' \
  --data-binary @query.json | jq '.result.rows'
```

```json
[
  {
    "id": "eee19b7ec3c1b174",
    "fields": {
      "timestamp": "2026-12-07T02:40:30.000000Z",
      "span.name": "POST /checkout",
      "status": "error",
      "duration": 250.0
    }
  }
]
```

The duration is in milliseconds. A query that Struct cannot run answers `"ok": false`, and its
`errors` say why, for example a field name that does not exist.

## Open the web app

Open http://127.0.0.1:8080 in a browser. The first time, Struct asks for the administrator key
from step 3 to make the first admin account: enter it with your name, email address and a
password. After that, sign in with your email address and password, and invite others from
**Members** in the account menu (see [Accounts](accounts.md)). **Services** lists `checkout`;
**Monitors**, **Observations**, **Dashboards** and **Explore** read the same API.

## Optional CLI access

[CLI 7.0.0](../changelog/cli.mdx) adds self-hosted profiles. Check `struct --version` first. With CLI 6.1.0,
use the HTTP requests above. For CLI 7, create a [scoped API key](keys.md#api-keys)
with `monitors:read` for this example. Use HTTPS for remote servers.

```bash
struct login --profile local --mode self-hosted --server http://127.0.0.1:8080
struct --profile local profile show
struct --profile local monitors list --json
struct --profile local docs list
```

Enter the key at the hidden prompt. For automation, pipe it from a secret manager
to the same login command with `--with-token`. Check that the profile shows
`self-hosted` and your server origin. An empty monitor list is normal on a new server.
The CLI saves the verified key under the named profile. Run `struct --profile local logout`
to remove the saved copy. Revoke the key on the server to invalidate it.
Once you have an [account](accounts.md), add `--device` to the login command instead to sign the
CLI in as yourself with a code you approve in the web app.

### Dashboards, HTTP checks and metric scrapes

Check `struct --mode self-hosted --help` for `dashboards`, `synthetic-monitors` and
`scrape-endpoints`. CLI 7.0.0 and 7.0.1 offer these commands only on Cloud. With a build
that lists them, keep `--profile local` on every command. Struct server 0.1.0 supports all three.

```bash
struct --profile local dashboards list
struct --profile local synthetic-monitors list
struct --profile local scrape-endpoints presets
```

Use the [permissions](keys.md#api-keys) needed for each operation:

- Use `dashboards:read` to list or get dashboards and `dashboards:write` to create or update them.
  Delete and restore need administrator access. A dashboard created with the administrator key
  is private by default; one created with a scoped API key is shared.
- Use `monitors:read` to list or get synthetic checks. Clearing notifications on a linked alert
  also needs `monitors:write`. Other synthetic actions need administrator access.
- Every scrape command needs administrator access, even listing presets.

The server makes the HTTP requests, not your terminal. Its [network settings](settings.md#synthetic-monitors-and-metric-scrapes)
control which addresses it can reach. To save check headers or scrape sign-ins, configure
`STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE` on the server first.

`synthetic-monitors enable`, `disable` and `update` save the check before updating its
alert. If the alert fails to save, scheduled requests can already be running or stopped.
Use `synthetic-monitors get <id>` to check the schedule and `monitors get <alert-id>` to
check the linked alert. Fix the alert error, then repeat the command.

## Next

- Make a monitor fire and receive its alert: [Your first alert](first-alert.md).
- Run Struct for real: [Running Struct for real](running.md).
- Put your own Kafka or Redpanda in front of ClickHouse: [Your own Kafka or Redpanda](kafka.md).
- Send telemetry from your applications: [Sending data](sending-data.md).
- Get alerts: [Monitors and alerts](monitors-and-alerts.md).

To remove everything this page made:

```bash
docker rm -f struct
docker volume rm struct-data
rm trace.json query.json
```
