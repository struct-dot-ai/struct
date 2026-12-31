---
title: "API keys"
description: "Create scoped keys for applications and manage administrator access."
---

People sign in to Struct with an account (see [Accounts](accounts.md)). Applications, collectors
and agents use keys. Use the administrator key or an admin account to create a separate key for
each application, collector or automation. Give each key only the scopes it needs.

| Key | Starts with | What it can do |
|---|---|---|
| Administrator | `ak-` | Manage Struct, including keys, notification groups and monitors |
| Signed API | `sk-v1.` | Whatever its scopes and Observation read mode allow, including sending telemetry with `telemetry:write` |
| Legacy API | `sk-` without dots | Keep its existing scopes and grants. It cannot send telemetry, even with `telemetry:write` |
| Legacy signed ingest | `pk-v2.` | Send telemetry and read Observation configuration for every pair or selected pairs |

Send an administrator key or an API key in the `Authorization` header:

```bash
curl -s $STRUCT_URL/api/me -H "Authorization: Bearer $ADMIN_KEY"
```

`GET /api/me` works with the administrator key and with any API key. It is a quick way to test a
key: a wrong key gets `401`.

The [MCP server](mcp.md) at `/mcp` takes the same keys in the same header, and refuses a legacy
ingest key with `403`. An agent is shown only the tools whose routes its key may call.

To [send telemetry](sending-data.md), put a signed API key with `telemetry:write` or a legacy
signed ingest key in `x-struct-ingest-key` or `Authorization: Bearer <key>`. If both are present,
the dedicated header wins. The administrator key cannot send. The only API routes a legacy
signed ingest key can call are the SDK's Observation configuration routes.

Struct stores only a hash of each key. It shows a key once, when it makes it. Keep keys in a secret
store.

## Choosing an issuance mode

Set `STRUCT_API_KEY_ISSUANCE` on each API server. It affects new keys only.

| Mode | `POST /api/api-keys/` | `POST /api/ingest-keys/` |
|---|---|---|
| `legacy` (default) | Opaque `sk-` API key | Signed `pk-v2.` ingest key |
| `signed` | Scoped `sk-v1.` API key | `sk-v1.` API key with `telemetry:write` and `observations:read` |
| `paused` | `503 api_key_issuance_unavailable` | Same |

Before switching to `signed`, upgrade every copy serving API and ingest requests. Keep the
same `STRUCT_INSTALLATION_ID` on all copies: a signed API key is bound to that id. Struct
keeps the signing secret in PostgreSQL. After switching, use `paused` to stop new issuance,
not `legacy`. Keep the upgraded readers and signing secret in place: previously issued keys
still work, and you can list and revoke them.

Existing keys are not rewritten. To rotate one, create its replacement, switch the application
and verify it works, then revoke the original.

## The administrator key

At its first start, Struct makes the administrator key and writes it to `/var/lib/struct/admin-key`,
a file only the container's user can read. Read it, keep it, then delete the file:

```bash
docker exec struct cat /var/lib/struct/admin-key
docker exec struct rm /var/lib/struct/admin-key
```

Struct does not write the file again: at later starts it finds the key's hash in PostgreSQL.

### Give your own administrator key

You can make the key yourself and give it to Struct in a file. Do this to run several copies with
one key, to replace a lost key, or to change the key (rotate it).

A key is `ak-` and 43 characters of URL-safe base64 (`A-Z`, `a-z`, `0-9`, `-` and `_`). To make
one, write it to a file that only the container's user (10001) can read, and show it once so you
can keep it in your secret store:

```bash
ADMIN_KEY="ak-$(head -c 32 /dev/urandom | base64 | tr '+/' '-_' | tr -d '=')"
printf '%s' "$ADMIN_KEY" > admin-key
sudo chown 10001:10001 admin-key
sudo chmod 400 admin-key
echo "$ADMIN_KEY"
```

Then mount the file and name it in `STRUCT_ADMIN_KEY_FILE`:

```bash
docker run -d --name struct -p 127.0.0.1:8080:8080 --stop-timeout 30 \
  -v struct-data:/var/lib/struct \
  -v "$PWD/admin-key":/run/secrets/struct-admin-key:ro \
  -e STRUCT_ADMIN_KEY_FILE=/run/secrets/struct-admin-key \
  struct
```

At start, the key in the file replaces the stored one. The old administrator key stops working at
once. API keys and ingest keys keep working. To change a running Struct's key, remove the
container and run it again with the new file (the volume keeps everything else).

With several copies, give every copy the same file. A copy that starts with an older file puts the
older key back.

## API keys

An API key does only what its scopes allow. Make one with the administrator key:

```bash
curl -s -X POST $STRUCT_URL/api/api-keys/ \
  -H "Authorization: Bearer $ADMIN_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"name": "reporting", "scopes": ["telemetry:read", "monitors:read"]}' | jq .
```

The answer holds the key in `token`, once, and its `id`, which you need to revoke it.

| Scope | Allows |
|---|---|
| `telemetry:read` | Reading telemetry: `GET /api/telemetry/services`, `POST /api/telemetry/query`, `GET /api/telemetry/describe`, `GET /api/telemetry/guide` and `POST /api/telemetry/metric-labels` |
| `monitors:read` | Reading monitors, their firings and time series, monitor templates, and previews: `GET /api/monitors/...`, `POST /api/monitors/preview` and `POST /api/monitors/evaluations/latest/query`. Reading SLOs and previewing one: `GET /api/slos`, `GET /api/slos/{id}`, `GET /api/slos/panel` and `POST /api/slos/preview` |
| `monitors:write` | Making and changing monitors: `POST /api/monitors/` and `PUT /api/monitors/{id}`. Making and changing SLOs: `POST /api/slos` and `PATCH /api/slos/{id}`; deleting one needs the administrator key |
| `observations:publish` | Reading, drafting, previewing, publishing and verifying Observations under `/api/observations` |
| `telemetry:write` | Sending telemetry to `/v1/...` with a signed API key only |
| `observations:read` | Reading the SDK's Observation configuration for selected service and environment pairs or, when explicitly requested, every pair |
| `dashboards:read` | Reading saved dashboards: `GET /api/dashboards`, `GET /api/dashboards/{dashboard_id}`, and its `versions`, `versions/{version}` and `diff` |
| `dashboards:write` | Making and saving dashboards: `POST /api/dashboards`, `PUT /api/dashboards/{dashboard_id}`, `PUT /api/dashboards/{dashboard_id}/panels/{panel_id}` and `POST /api/dashboards/{dashboard_id}/versions/{version}/restore` |
| `deployments:write` | Accepted, but it allows nothing in this release |

Always give `scopes`. A key made without them gets `deployments:write`, which allows nothing in
this release. Runtime SDK scopes (`telemetry:write`, `observations:read`) cannot be combined with
automation scopes (`telemetry:read`, `monitors:read`, `monitors:write`, `observations:publish`,
`dashboards:read`, `dashboards:write`) on a newly created key; create separate keys instead.

Everything else needs the administrator key or an admin account: managing keys and notification
groups, deleting monitors, silencing them, resolving or re-sending a firing, changing a dashboard's
visibility, deleting a dashboard or bringing it back, the home dashboard and the dashboard folders.

A key that may not call a route gets an error:

- `401` for a missing, wrong, revoked or expired key, and for a route that needs the
  administrator key.
- `403` with the code `api_key_scope_required` for an API key without the scope the route needs,
  if the key has at least one of `telemetry:read`, `monitors:read`, `monitors:write`,
  `observations:publish`, `dashboards:read` and `dashboards:write`. A key with none of these, such
  as one with only `observations:read`, gets `401` there instead.
- `403` with the code `observation_configuration_not_permitted` on the route of an SDK's
  Observation configuration, for the administrator key or a key limited to pairs that do not
  include the requested service and environment. An API key without `observations:read` gets
  `403 api_key_scope_required` on that route.

### Other fields

| Field | Meaning |
|---|---|
| `name` | Required, 1 to 255 characters |
| `description` | Optional, up to 1000 characters |
| `expiresAt` | Optional time when the key stops working, such as `"2027-06-30T00:00:00Z"`. It must be in the future and in the years 1 to 9999, as described below |
| `observationReads` | `none`, `granted_pairs` or `every_pair`, as described below |
| `observationGrants` | For `observations:read`: the pairs of service and environment the key may read, such as `[{"serviceName": "checkout", "environment": "production"}]`. Up to 100 |

### Write the expiry time

`expiresAt` takes a written date and time, or a Unix time. The years 1 to 9999 are checked
differently for each:

- **A written time** is judged by the year you write. `"0000-01-01"` is refused, and
  `"9999-12-31T23:30:00-01:00"` is taken, although it is already the year 10000 in UTC. A time
  without an offset is UTC.
- **A Unix time** is judged by its year in UTC. It is in seconds, or in milliseconds if it is past
  20,000,000,000 in either direction. Don't send microseconds: `1766200000000000` is read as
  milliseconds, in the year 57938, and refused.

Struct answers `422` for a time outside those years, with one of these reasons in `msg`:

- `year 0 is out of range`
- `dates before 0000 are not supported as unix timestamps`
- `dates after 9999 are not supported as unix timestamps`

### Choose what the SDK can read

Without `observations:read`, omit both fields or set `observationReads` to `none`. With that scope:

- For selected pairs, supply at least one `observationGrants` entry. Set `observationReads`
  to `granted_pairs` or omit it. Removing the last grant leaves the key with **no reads**.
- For every pair, explicitly set `observationReads` to `every_pair` and omit grants. This
  requires `signed` issuance; `legacy` returns `503` instead of making a different key.
  Adding or removing grants on an all-pairs key returns `409`. Create a replacement to
  change the mode.

For example, in `signed` mode, make one key to send telemetry and read only checkout's
production configuration:

```bash
curl -s -X POST "$STRUCT_URL/api/api-keys/" \
  -H "Authorization: Bearer $ADMIN_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"name":"checkout SDK","scopes":["telemetry:write","observations:read"],
       "observationGrants":[{"serviceName":"checkout","environment":"production"}]}' | jq .
```

Grants limit reads, not the services a key can send telemetry for.

### List and revoke

```bash
curl -s "$STRUCT_URL/api/api-keys/?include_ingest=true" -H "Authorization: Bearer $ADMIN_KEY" | jq '.data'
```

The list shows each key's `id`, `name`, `prefix`, effective `scopes`, `observationReads` and
`observationGrants`, never the secret. By default it excludes keys created through the ingest
route. `include_ingest=true` includes them and legacy ingest keys. Filter by `scope` and
page with `page` (starting at 0) and `limit` (default 20). Set `active_only=false` to include
expired keys.

Use `tokenType` from this list to choose the revoke and grant routes: `api_key` uses
`/api/api-keys/{id}` and `ingest_key` uses `/api/ingest-keys/{id}`. This revokes the API key
named `reporting`:

```bash
API_KEY_ID=$(curl -s $STRUCT_URL/api/api-keys/ -H "Authorization: Bearer $ADMIN_KEY" \
  | jq -r '.data[] | select(.name == "reporting") | .id')
curl -s -X DELETE "$STRUCT_URL/api/api-keys/$API_KEY_ID" -H "Authorization: Bearer $ADMIN_KEY"
```

Names need not be unique. If two keys have the same name, the command finds both `id`s and the
revoke fails, so take the one `id` you want from the list. A revoked key is gone from the list.

## Ingest keys

Make one ingest key for each application or collector, so that you can revoke one without touching
the others:

```bash
curl -s -X POST $STRUCT_URL/api/ingest-keys/ \
  -H "Authorization: Bearer $ADMIN_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"name": "checkout service"}' | jq -r .token
```

This compatibility route makes a `pk-v2.` key in `legacy` mode and a scoped `sk-v1.` API key
in `signed` mode. It still returns `tokenType: "ingest_key"` and lists only keys created as
ingest keys. You can keep using its grant and revoke routes for both formats.

An ingest key can always send telemetry, for any service. Its Observation grants only limit which
Observation configuration an SDK may read with it:

| Made with | `observationReads` | The SDK may read the configuration of |
|---|---|---|
| No `observationGrants` | `every_pair` | Every service and environment |
| `observationGrants`, such as `[{"serviceName": "checkout", "environment": "production"}]` | `granted_pairs` | Only those pairs |

`name`, `description` and `expiresAt` work as for API keys.

### List and revoke

```bash
curl -s $STRUCT_URL/api/ingest-keys/ -H "Authorization: Bearer $ADMIN_KEY" | jq '.data'
INGEST_KEY_ID=$(curl -s $STRUCT_URL/api/ingest-keys/ -H "Authorization: Bearer $ADMIN_KEY" \
  | jq -r '.data[] | select(.name == "checkout service") | .id')
curl -s -X DELETE "$STRUCT_URL/api/ingest-keys/$INGEST_KEY_ID" -H "Authorization: Bearer $ADMIN_KEY"
```

Ingest remembers a key's answer for 10 seconds, so a revoked ingest key can still send for up to
10 seconds. After that it gets `401`.

## Reverse proxy logs

An ingest key is a credential. If you run Struct behind a reverse proxy, redact
`x-struct-ingest-key` from the proxy's access and error logs (and `Authorization`, if your proxy
does not already redact it). Most proxies hide `Authorization` by default, but write custom headers
in plain text.

When the `Authorization` header is not needed for anything else, you can send a signed `sk-v1.` API
key with `telemetry:write` or a legacy `pk-` ingest key as `Authorization: Bearer <key>` instead.
Many proxies redact `Authorization` by default without extra configuration. Do not send both
headers: if both are present, `x-struct-ingest-key` takes precedence.

### Caddy

Caddy redacts `Authorization` by default unless `log_credentials` is set, but logs custom headers
in both access and error logs. Caddy's error log goes through the `default` logger rather than a
site's `log` block, so add a `filter` encoder to the global `log default` option:

```caddyfile
{
  log default {
    format filter {
      fields {
        request>headers>X-Struct-Ingest-Key delete
      }
    }
  }
}
```

If a site block also configures its own `log { ... }` block (for example, to write access logs to a
file), add the same `format filter` block there too: a site-specific logger does not inherit
`default`'s format.

### nginx

The default `combined` access log format does not include request headers (apart from `Referer` and
`User-Agent`), so it needs no change. If you use a custom `log_format`, remove
`$http_x_struct_ingest_key` (and `$http_authorization`) from it.
