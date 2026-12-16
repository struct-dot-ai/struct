#!/usr/bin/env bash
# The end-to-end proof of one Struct installation, from a first start to a restart.
#
# Against a struct-server that is already running, such as the Struct image:
#
#   STRUCT_URL=http://127.0.0.1:8080 STRUCT_ADMIN_KEY_FILE=./admin-key \
#   STRUCT_E2E_RESTART='docker restart struct' \
#   STRUCT_E2E_RECEIVER_URL=https://receiver:8443/hooks/struct \
#   STRUCT_E2E_RECEIVER_LOG=./receiver/requests.jsonl \
#     struct/crates/struct-server/tests/end_to_end.sh
#
# or on private containers it starts itself (PostgreSQL 16, ClickHouse and the stock collector with
# struct-telemetry's configuration), with a struct-server binary built from this tree:
#
#   struct/crates/struct-server/tests/end_to_end.sh --local struct/target/debug/struct-server
#
# What it shows, each step printed PASS or FAIL:
#
#   1. struct-server answers /readyz, and the administrator key signs in to the API.
#   2. An ingest key made through the API; a wrong key and no key are refused.
#   3. OTLP traces, logs and metrics sent through ingest reach ClickHouse.
#   4. An Observation definition published through the API is built; an SDK's pull with the ingest
#      key gets its package, and an all-native batch encoded against it lands as typed rows; the
#      query route returns those records.
#   5. A notification group and two monitors made through the API: one on failed spans, one on the
#      Observation's native events. A preview and the chart of the second read the native events;
#      both monitors fire, and the receiver gets a webhook of each, signed with the group's secret.
#   6. After a restart: both keys still work, the data and the publication are still there, and
#      both monitors' firings are still open.
#
# Settings, from the environment:
#
#   STRUCT_URL               struct-server's address, ingest's and the API's (--local sets it)
#   STRUCT_ADMIN_KEY_FILE    the file holding the administrator key (--local sets it)
#   STRUCT_E2E_RESTART       a command that restarts struct-server, run with sh -c; the proof then
#                            waits for /readyz. It may print `STRUCT_URL=<address>` when the
#                            address changes. Unset: the restart steps are skipped, and say so.
#   STRUCT_E2E_RECEIVER_URL  the https URL struct-server delivers the monitor's webhook to; the
#                            server must trust its certificate (STRUCT_WEBHOOK_CA_FILE) and, for a
#                            private address, allow its network (STRUCT_WEBHOOK_ALLOWED_NETWORKS)
#   STRUCT_E2E_RECEIVER_LOG  the receiver's log, one JSON line a request, with `signature_ok`: the
#                            receiver example of struct-evaluator writes it (requests.jsonl)
#   STRUCT_E2E_CLICKHOUSE    optional: a command, run with sh -c, that runs the query on its
#                            standard input in Struct's ClickHouse database and prints the rows.
#                            Unset: rows are found through the API's telemetry route only.
#   STRUCT_E2E_PSQL          optional: a command, run with sh -c, that runs the SQL on its standard
#                            input in Struct's PostgreSQL database (`psql -At`). When the API refuses
#                            the notification group, the proof fails, and with this set it inserts
#                            the monitor by hand only so the later steps still give a signal.
#   STRUCT_E2E_SCHEMA        the PostgreSQL schema (default `struct`)
#   STRUCT_E2E_BATCH         the observation_batch example's binary (default: built with cargo)
#   STRUCT_E2E_SERVICE       the service the proof's telemetry names (default: a new one each run)
#   STRUCT_E2E_PREFIX        --local: the containers' name prefix (default: struct-e2e-<pid>)
#
# Needs bash, curl, jq and gzip; --local needs docker (through $DOCKER, default `docker`) and cargo.
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
STRUCT_ROOT="$(cd "$HERE/../../.." && pwd)"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/struct-e2e.XXXXXX")"
DOCKER="${DOCKER:-docker}"
SCHEMA="${STRUCT_E2E_SCHEMA:-struct}"
SERVICE="${STRUCT_E2E_SERVICE:-checkout-$(date +%s)}"
ENVIRONMENT=production
SECRET=proof-secret
PASSED=0
FAILED=0
BY_HAND=()

say() { printf '\n== %s\n' "$*"; }
pass() { PASSED=$((PASSED + 1)); printf 'PASS %s\n' "$*"; }
fail() { FAILED=$((FAILED + 1)); printf 'FAIL %s\n' "$*"; }
note() { printf '     %s\n' "$*"; }
need() { command -v "$1" > /dev/null || { echo "end_to_end: needs $1" >&2; exit 2; }; }
need curl
need jq
need gzip

hex() { od -An -N"$1" -tx1 /dev/urandom | tr -d ' \n'; }
# Where cargo builds struct/: its configured target directory, as cargo itself reports it.
target_dir() {
  (cd "$STRUCT_ROOT" && cargo metadata --no-deps --format-version 1 | jq -r '.target_directory')
}
now_ns() { date +%s%N; }
# A free TCP port on 127.0.0.1: one nothing answers on.
free_port() {
  local port
  while :; do
    port=$((20000 + RANDOM % 20000))
    (exec 3<> "/dev/tcp/127.0.0.1/$port") 2> /dev/null || { echo "$port"; return; }
  done
}

# ------------------------------------------------------------------------------------- cleanup
# Whatever ends the proof, in either mode: the failed-span sender stops, and with --local the
# processes and containers it started go too. A signal ends the proof through this EXIT trap.
SENDER=""
LOCAL_PIDS=()
cleanup() {
  if [ -n "$SENDER" ]; then
    kill "$SENDER" 2> /dev/null
    wait "$SENDER" 2> /dev/null
  fi
  local_down
}
trap cleanup EXIT
trap 'exit 130' INT TERM

# ------------------------------------------------------------------------------------- --local
local_down() {
  for pid in "${LOCAL_PIDS[@]}"; do kill -TERM "$pid" 2> /dev/null; done
  [ -n "${PREFIX:-}" ] && $DOCKER rm -f "$PREFIX-pg" "$PREFIX-ch" "$PREFIX-collector" > /dev/null 2>&1
  [ -n "${PREFIX:-}" ] && $DOCKER network rm "$PREFIX-net" > /dev/null 2>&1
  wait 2> /dev/null
}

# Start struct-server with the local settings and set STRUCT_URL to the address it serves at.
serving() { grep -c '"message":"struct-server is serving"' "$WORK/server.log" 2> /dev/null || true; }
local_server() {
  local before
  before=$(serving)
  (exec env "${SERVER_ENV[@]}" "$BIN") >> "$WORK/server.log" 2>&1 &
  SERVER_PID=$!
  LOCAL_PIDS+=("$SERVER_PID")
  for _ in $(seq 1 240); do
    [ "$(serving)" -gt "${before:-0}" ] && break
    kill -0 "$SERVER_PID" 2> /dev/null || { echo "struct-server exited; see $WORK/server.log" >&2; return 1; }
    sleep 0.5
  done
  STRUCT_URL="http://$(grep '"message":"struct-server is serving"' "$WORK/server.log" | tail -1 | jq -r .address)"
}

local_up() {
  BIN="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
  need cargo
  PREFIX="${STRUCT_E2E_PREFIX:-struct-e2e-$$}"
  local pg_pass ch_pass
  pg_pass=$(hex 12)
  ch_pass=$(hex 12)
  $DOCKER network create "$PREFIX-net" > /dev/null
  $DOCKER run -d --name "$PREFIX-pg" --network "$PREFIX-net" -p 127.0.0.1::5432 \
    -e POSTGRES_USER=struct -e POSTGRES_PASSWORD="$pg_pass" -e POSTGRES_DB=struct \
    postgres:16-bookworm > /dev/null
  $DOCKER run -d --name "$PREFIX-ch" --network "$PREFIX-net" -p 127.0.0.1::8123 \
    --ulimit nofile=262144:262144 -e CLICKHOUSE_PASSWORD="$ch_pass" \
    clickhouse/clickhouse-server:26.6.8.7 > /dev/null
  local pg_port ch_port
  pg_port=$($DOCKER port "$PREFIX-pg" 5432/tcp | head -1 | sed 's/.*://')
  ch_port=$($DOCKER port "$PREFIX-ch" 8123/tcp | head -1 | sed 's/.*://')
  for _ in $(seq 1 60); do
    $DOCKER logs "$PREFIX-pg" 2>&1 | grep -q 'PostgreSQL init process complete' \
      && $DOCKER exec "$PREFIX-pg" pg_isready -U struct -d struct > /dev/null 2>&1 && break
    sleep 1
  done
  for _ in $(seq 1 60); do
    curl -fsS "http://127.0.0.1:$ch_port/ping" > /dev/null 2>&1 && break
    sleep 1
  done
  STORE_ENV=(
    "STRUCT_POSTGRES_URL=postgresql://struct:$pg_pass@127.0.0.1:$pg_port/struct"
    "STRUCT_CLICKHOUSE_URL=http://127.0.0.1:$ch_port"
    "STRUCT_CLICKHOUSE_USER=default"
    "STRUCT_CLICKHOUSE_PASSWORD=$ch_pass"
    "STRUCT_CLICKHOUSE_DATABASE=default"
  )
  STRUCT_E2E_CLICKHOUSE="curl -sS -u default:$ch_pass 'http://127.0.0.1:$ch_port/?database=default' --data-binary @-"
  STRUCT_E2E_PSQL="$DOCKER exec -i $PREFIX-pg psql -U struct -d struct -At -v ON_ERROR_STOP=1"
  # The collector reads the log table's columns once, at its start: the tables come first.
  env "${STORE_ENV[@]}" "$BIN" migrate > "$WORK/migrate.log" 2>&1 \
    || { echo "struct-server migrate failed; see $WORK/migrate.log" >&2; return 1; }
  $DOCKER run -d --name "$PREFIX-collector" --network "$PREFIX-net" -p 127.0.0.1::4318 \
    -p 127.0.0.1::13133 \
    -v "$STRUCT_ROOT/crates/struct-telemetry/collector/config.yaml:/etc/otelcol-contrib/config.yaml:ro" \
    -e CLICKHOUSE_ENDPOINT="http://$PREFIX-ch:8123" -e CLICKHOUSE_DATABASE=default \
    -e CLICKHOUSE_USERNAME=default -e CLICKHOUSE_PASSWORD="$ch_pass" \
    otel/opentelemetry-collector-contrib:0.165.0 > /dev/null
  local collector_port health_port
  collector_port=$($DOCKER port "$PREFIX-collector" 4318/tcp | head -1 | sed 's/.*://')
  health_port=$($DOCKER port "$PREFIX-collector" 13133/tcp | head -1 | sed 's/.*://')
  # Its health check, not its port: Docker's published port accepts before the collector listens.
  for _ in $(seq 1 60); do
    curl -fsS "http://127.0.0.1:$health_port/" > /dev/null 2>&1 && break
    sleep 1
  done

  # The webhook receiver: HTTPS on 127.0.0.1 with a certificate authority it makes at start.
  (cd "$STRUCT_ROOT" && cargo build -q -p struct-evaluator --example receiver) \
    || { echo "could not build the receiver" >&2; return 1; }
  local receiver_port
  receiver_port=$(free_port)
  mkdir -p "$WORK/receiver"
  "$(target_dir)/debug/examples/receiver" "$receiver_port" "$WORK/receiver" \
    > "$WORK/receiver.log" 2>&1 &
  LOCAL_PIDS+=("$!")
  for _ in $(seq 1 30); do [ -s "$WORK/receiver/ca.pem" ] && break; sleep 0.5; done
  STRUCT_E2E_RECEIVER_URL="https://127.0.0.1:$receiver_port/hooks/struct"
  STRUCT_E2E_RECEIVER_LOG="$WORK/receiver/requests.jsonl"

  SERVER_ENV=(
    "${STORE_ENV[@]}"
    "PATH=$PATH"
    "STRUCT_DATA_DIR=$WORK/data"
    "STRUCT_LISTEN_ADDRESS=127.0.0.1"
    "STRUCT_PORT=0"
    "STRUCT_COLLECTOR_URL=http://127.0.0.1:$collector_port"
    "STRUCT_WEBHOOK_CA_FILE=$WORK/receiver/ca.pem"
    "STRUCT_WEBHOOK_ALLOWED_NETWORKS=127.0.0.0/8"
    "STRUCT_EVALUATOR_ASSUMED_LAG_SECONDS=5"
  )
  local_server || return 1
  STRUCT_ADMIN_KEY_FILE="$WORK/data/admin-key"
  STRUCT_E2E_RESTART="local_restart"
}

local_restart() {
  kill -TERM "$SERVER_PID"
  wait "$SERVER_PID" 2> /dev/null
  local_server
}

if [ "${1:-}" = "--local" ]; then
  [ -n "${2:-}" ] || { echo "usage: end_to_end.sh --local STRUCT_SERVER_BINARY" >&2; exit 2; }
  say "Starting private containers, the receiver and struct-server ($2)"
  local_up "$2" || exit 1
  note "struct-server at $STRUCT_URL; its log: $WORK/server.log"
fi

: "${STRUCT_URL:?set STRUCT_URL to struct-server's address, or run with --local BINARY}"
: "${STRUCT_ADMIN_KEY_FILE:?set STRUCT_ADMIN_KEY_FILE to the administrator key's file}"
STRUCT_URL="${STRUCT_URL%/}"
ADMIN=$(tr -d '[:space:]' < "$STRUCT_ADMIN_KEY_FILE")

# ---------------------------------------------------------------------------------- helpers
# api METHOD PATH [JSON]: the API with the administrator key. Sets STATUS (the code) and BODY, in
# this shell: never call it inside $(...).
api() {
  local method=$1 path=$2 body=${3:-}
  local args=(-sS -o "$WORK/body" -w '%{http_code}' -X "$method" -H "Authorization: Bearer $ADMIN")
  [ -n "$body" ] && args+=(-H 'Content-Type: application/json' --data-binary "$body")
  : > "$WORK/body"
  STATUS=$(curl "${args[@]}" "$STRUCT_URL$path" 2> "$WORK/curl.err" || true)
  BODY=$(cat "$WORK/body")
}
# created: whether the last api call made something (the API answers 200 or 201, as the hosted
# one does for each route).
created() { [ "$STATUS" = 200 ] || [ "$STATUS" = 201 ]; }
# sql_text TEXT: TEXT inside an SQL string literal.
sql_text() { printf '%s' "$1" | sed "s/'/''/g"; }
# send SIGNAL JSON [KEY]: OTLP/JSON to ingest. Prints the status code.
send() {
  local key=${3-$INGEST_KEY} args=(-sS -o /dev/null -w '%{http_code}' -H 'Content-Type: application/json')
  [ -n "$key" ] && args+=(-H "x-struct-ingest-key: $key")
  curl "${args[@]}" --data-binary "$2" "$STRUCT_URL/v1/$1" 2> /dev/null || true
}
# SDK HEADERS: how an SDK names itself to the configuration routes.
SDK=(-H 'X-Struct-Client: struct-sdk-python/0.5.23'
  -H 'X-Struct-Native: struct-sdk-native/0.1.13; module=0.1.13'
  -H 'X-Struct-Capabilities: config:struct-config/1 artifact:sil-definition/1 native:cpython312 remote-disable')
clickhouse() { [ -n "${STRUCT_E2E_CLICKHOUSE:-}" ] && printf '%s' "$1" | sh -c "$STRUCT_E2E_CLICKHOUSE"; }
psql_run() { printf '%s' "$1" | sh -c "$STRUCT_E2E_PSQL"; }
ready() {
  for _ in $(seq 1 "${1:-120}"); do
    [ "$(curl -s -o /dev/null -w '%{http_code}' "$STRUCT_URL/readyz")" = 200 ] && return 0
    sleep 1
  done
  return 1
}
resource() {
  printf '{"attributes":[{"key":"service.name","value":{"stringValue":"%s"}},{"key":"deployment.environment","value":{"stringValue":"%s"}}]}' \
    "$SERVICE" "$ENVIRONMENT"
}
# spans COUNT CODE: COUNT spans of one trace, OTLP/JSON, with status CODE (1 ok, 2 error).
spans() {
  local count=$1 code=$2 trace start out="" i
  trace=$(hex 16)
  start=$(now_ns)
  for i in $(seq 1 "$count"); do
    [ -n "$out" ] && out+=","
    out+=$(printf '{"traceId":"%s","spanId":"%s","name":"POST /checkout","kind":2,"startTimeUnixNano":"%s","endTimeUnixNano":"%s","status":{"code":%s}}' \
      "$trace" "$(hex 8)" "$start" "$((start + 5000000))" "$code")
  done
  printf '{"resourceSpans":[{"resource":%s,"scopeSpans":[{"scope":{"name":"end-to-end"},"spans":[%s]}]}]}' \
    "$(resource)" "$out"
}
logs() {
  printf '{"resourceLogs":[{"resource":%s,"scopeLogs":[{"scope":{"name":"end-to-end"},"logRecords":[%s]}]}]}' \
    "$(resource)" "$(for i in 1 2 3 4 5; do
      [ "$i" -gt 1 ] && printf ','
      printf '{"timeUnixNano":"%s","severityNumber":17,"severityText":"ERROR","body":{"stringValue":"payment %s declined"}}' "$(now_ns)" "$i"
    done)"
}
metrics() {
  printf '{"resourceMetrics":[{"resource":%s,"scopeMetrics":[{"scope":{"name":"end-to-end"},"metrics":[{"name":"checkout.queue_depth","unit":"1","gauge":{"dataPoints":[{"timeUnixNano":"%s","asInt":"7"}]}}]}]}]}' \
    "$(resource)" "$(now_ns)"
}
# rows: the proof's rows in ClickHouse, as "spans logs gauges events".
rows() {
  clickhouse "SELECT
      (SELECT count() FROM otel_traces WHERE ServiceName = '$SERVICE'),
      (SELECT count() FROM otel_logs WHERE ServiceName = '$SERVICE'),
      (SELECT count() FROM otel_metrics_gauge WHERE ServiceName = '$SERVICE'),
      (SELECT count() FROM observation_events WHERE ServiceName = '$SERVICE')
    FORMAT TabSeparated" | tr '\t' ' '
}

# ---------------------------------------------------------------------------------- 1. ready
say "1. Ready, and the administrator key signs in"
ready 120 && pass "/readyz answers 200" || fail "/readyz never answered 200"
api GET /api/ingest-keys/
[ "$STATUS" = 200 ] && pass "the administrator key lists ingest keys" || fail "the administrator key: $STATUS"

# ------------------------------------------------------------------------------ 2. ingest key
say "2. An ingest key through the API"
api POST /api/ingest-keys/ "$(jq -cn --arg service "$SERVICE" --arg environment "$ENVIRONMENT" \
  '{name: "end-to-end", observationGrants: [{serviceName: $service, environment: $environment}]}')"
made=$BODY
INGEST_KEY=$(jq -r '.token // empty' <<< "$made")
KEY_ID=$(jq -r '.id // empty' <<< "$made")
created && [ -n "$INGEST_KEY" ] && pass "ingest key $KEY_ID made" \
  || fail "making an ingest key: $STATUS $(head -c 300 <<< "$made")"
code=$(send traces "$(spans 1 1)" "pk-v2.wrong.k1.$(hex 8).$(hex 16)")
[ "$code" = 401 ] && pass "a wrong key is refused (401)" || fail "a wrong key: $code"
code=$(send traces "$(spans 1 1)" "")
[ "$code" = 401 ] && pass "no key is refused (401)" || fail "no key: $code"

# --------------------------------------------------------------------------------- 3. OTLP
say "3. OTLP through ingest, to ClickHouse"
for signal in traces logs metrics; do
  case $signal in
    traces) body=$(spans 5 1) ;;
    logs) body=$(logs) ;;
    metrics) body=$(metrics) ;;
  esac
  code=$(send "$signal" "$body")
  [ "$code" = 200 ] && pass "$signal accepted (200)" || fail "$signal: $code"
done
listed=""
for _ in $(seq 1 60); do
  api GET /api/telemetry/services
  listed=$(jq -c --arg s "$SERVICE" '.services[]? | select(.serviceName == $s)' <<< "$BODY" 2> /dev/null)
  [ -n "$listed" ] && break
  sleep 2
done
[ -n "$listed" ] && pass "the API's telemetry route lists $SERVICE" || fail "the API's telemetry route never listed $SERVICE"
if [ -n "${STRUCT_E2E_CLICKHOUSE:-}" ]; then
  for _ in $(seq 1 60); do
    read -r s l g _ <<< "$(rows)"
    [ "${s:-0}" -ge 5 ] && [ "${l:-0}" -ge 5 ] && [ "${g:-0}" -ge 1 ] && break
    sleep 2
  done
  [ "${s:-0}" -ge 5 ] && [ "${l:-0}" -ge 5 ] && [ "${g:-0}" -ge 1 ] \
    && pass "rows in ClickHouse: $s spans, $l log records, $g gauge points" \
    || fail "rows in ClickHouse: spans ${s:-?}, logs ${l:-?}, gauges ${g:-?}"
fi

# --------------------------------------------------------------------------- 4. Observations
say "4. An Observation published through the API, and a native batch encoded against it"
DOCUMENT='{"version": "0.1.0", "runtime": "python", "observations": [
  {"id": "checkout.done", "description": "When a checkout finishes", "versions": [{"definition": {
    "target": {"module": "shop.checkout", "symbol": "complete"}, "at": {"event": "return"},
    "capture": {"status": {"read": "result", "type": "int"}},
    "emit": {"event": {"name": "checkout.done", "attributes": {"checkout.status": {"field": "status"}}}}}}]}]}'
api POST /api/observations/drafts "$(jq -cn --arg service "$SERVICE" --arg environment "$ENVIRONMENT" \
  --arg document "$DOCUMENT" '{serviceName: $service, environment: $environment, target: {kind: "baseline"},
  expectedTargetRevision: 0, document: $document,
  operations: [{kind: "addObservation", observationId: "checkout.done"}]}')"
draft=$BODY
DRAFT=$(jq -r '.id // empty' <<< "$draft")
created && [ -n "$DRAFT" ] && pass "draft $DRAFT made" \
  || fail "making the draft: $STATUS $(head -c 300 <<< "$draft")"
api POST "/api/observations/drafts/$DRAFT/publish"
receipt=$BODY
SCOPE=$(jq -r '.scopeId // empty' <<< "$receipt")
REVISION=$(jq -r '.publicationRevision // empty' <<< "$receipt")
[ -n "$SCOPE" ] && [ -n "$REVISION" ] && pass "published: scope $SCOPE, revision $REVISION" \
  || fail "publishing: $STATUS $(head -c 300 <<< "$receipt")"
ARTIFACT=""
for _ in $(seq 1 60); do
  api GET "/api/observations/scopes/$SCOPE/publications/$REVISION"
  publication=$BODY
  [ "$(jq -r '.deliveryStatus // empty' <<< "$publication")" = ready ] \
    && ARTIFACT=$(jq -r '.artifactId' <<< "$publication") && break
  sleep 1
done
[ -n "$ARTIFACT" ] && pass "built in the background: artifact $ARTIFACT" \
  || fail "never built: $(head -c 300 <<< "${publication:-}")"
query="service=$SERVICE&environment=$ENVIRONMENT"
pulled=$(curl -sS -w '\n%{http_code}' -H "Authorization: Bearer $INGEST_KEY" "${SDK[@]}" \
  "$STRUCT_URL/api/observations/runtime/config?$query")
[ "$(tail -1 <<< "$pulled")" = 200 ] && [ "$(sed '$d' <<< "$pulled" | jq -r '.result.artifactId')" = "$ARTIFACT" ] \
  && pass "an SDK's pull with the ingest key names the artifact" \
  || fail "the SDK's pull: $(tail -1 <<< "$pulled") $(sed '$d' <<< "$pulled" | head -c 300)"
code=$(curl -sS -o "$WORK/package.gz" -w '%{http_code}' -H "Authorization: Bearer $INGEST_KEY" "${SDK[@]}" \
  "$STRUCT_URL/api/observations/runtime/artifacts/$ARTIFACT?$query")
[ "$code" = 200 ] && gzip -t "$WORK/package.gz" 2> /dev/null && pass "the package downloaded ($(wc -c < "$WORK/package.gz") bytes, gzip)" \
  || fail "downloading the package: $code"
BATCH_BIN="${STRUCT_E2E_BATCH:-}"
if [ -z "$BATCH_BIN" ]; then
  (cd "$STRUCT_ROOT" && cargo build -q -p struct-server --example observation_batch) \
    && BATCH_BIN="$(target_dir)/debug/examples/observation_batch"
fi
if "$BATCH_BIN" "$WORK/package.gz" "$SERVICE" checkout.done "$REVISION" 3 > "$WORK/batch.bin" 2> "$WORK/batch.err"; then
  code=$(curl -sS -o /dev/null -w '%{http_code}' -H 'Content-Type: application/octet-stream' \
    -H "x-struct-ingest-key: $INGEST_KEY" --data-binary @"$WORK/batch.bin" "$STRUCT_URL/v1/observations/batches")
  [ "$code" = 202 ] && pass "a native batch of 3 events accepted (202)" || fail "the native batch: $code"
else
  fail "encoding the batch: $(cat "$WORK/batch.err")"
fi
if [ -n "${STRUCT_E2E_CLICKHOUSE:-}" ]; then
  for _ in $(seq 1 60); do
    read -r _ _ _ e <<< "$(rows)"
    [ "${e:-0}" -ge 3 ] && break
    sleep 1
  done
  [ "${e:-0}" -ge 3 ] && pass "3 typed rows in observation_events" || fail "observation_events: ${e:-?}"
fi
# The Observation's events only: log records with its event name. The service's OTLP log records
# carry none, so only native records match.
NATIVE_FILTER="service.name = '$SERVICE' AND log.event_name = 'checkout.done'"
document=$(jq -cn --arg filter "$NATIVE_FILTER" '{version: "struct-condition/1", kind: "query",
  queries: [{name: "events", signal: "logs", filter: $filter,
             select: ["timestamp", "service.name", "log.event_name"], limit: 10}],
  range: {last: "15m"}, result: "raw"}')
records=""
for _ in $(seq 1 30); do
  api POST /api/telemetry/query "$(jq -cn --argjson document "$document" '{document: $document}')"
  records=$(jq -r '[.result.rows[]? | select(.fields["log.event_name"] == "checkout.done")] | length' <<< "$BODY" 2> /dev/null)
  [ "$STATUS" = 200 ] && [ "${records:-0}" -ge 3 ] && break
  sleep 1
done
[ "$STATUS" = 200 ] && [ "${records:-0}" -ge 3 ] && pass "the query route returns the $records native records" \
  || fail "the query route returns ${records:-no} native records: $STATUS $(jq -c '{ok, errors, error, result}' <<< "$BODY" 2> /dev/null | head -c 300)"

# The same three events form one group. HAVING filters that group after aggregation.
# Query validation errors arrive in the response document even when HTTP succeeds.
query_having() {
  api POST /api/telemetry/query "$(jq -cn --arg filter "$NATIVE_FILTER" --arg having "$1" \
    '{document: {version: "struct-condition/1", kind: "query", result: "table", range: {last: "15m"},
      queries: [{name: "events", signal: "logs", filter: $filter, groupBy: ["service.name"],
                 aggregation: "count()", having: $having}]}}')"
}
query_having "count() >= 3"
[ "$STATUS" = 200 ] && jq -e '.ok == true and (.result.rows | length) == 1' <<< "$BODY" > /dev/null \
  && pass "HAVING keeps the group of native events" || fail "HAVING did not return one group ($STATUS)"
query_having "count() > 10000"
[ "$STATUS" = 200 ] && jq -e '.ok == true and .result.rows == []' <<< "$BODY" > /dev/null \
  && pass "HAVING excludes the group above its count" || fail "HAVING did not return an empty table ($STATUS)"
query_having "count() >"
[ "$STATUS" = 200 ] && jq -e '.ok == false and (.errors | length) > 0' <<< "$BODY" > /dev/null \
  && pass "an incomplete HAVING expression returns a query error" || fail "missing HAVING error ($STATUS)"

# --------------------------------------------------------------------------------- 5. monitor
say "5. Monitors that fire, on spans and on native records, and signed webhooks"
: "${STRUCT_E2E_RECEIVER_URL:?set STRUCT_E2E_RECEIVER_URL, or run with --local}"
: "${STRUCT_E2E_RECEIVER_LOG:?set STRUCT_E2E_RECEIVER_LOG, or run with --local}"
api POST /api/notification-groups/ "$(jq -cn --arg url "$STRUCT_E2E_RECEIVER_URL" --arg secret "$SECRET" \
  '{name: "End to end", destinations: [{type: "webhook", config: {url: $url, hmacSecret: $secret}}]}')"
group=$BODY
GROUP=$(jq -r '.id // empty' <<< "$group")
# A new condition monitor names its presentation: the API refuses one without it.
CONDITION=$(jq -cn --arg service "$SERVICE" '{version: "struct-condition/1", kind: "monitor",
  window: "1m", cadence: "1m",
  queries: [{name: "A", signal: "traces", aggregation: "count()",
             filter: ("service.name = '\''" + $service + "'\'' AND status = '\''error'\''")}],
  detect: {kind: "threshold", on: "A", op: ">", value: 10},
  presentation: {headline: ($service + " had {value} failed spans in a minute"), subject: $service}}')
# More than 10 of the Observation's events a minute: only native records count.
NATIVE_CONDITION=$(jq -cn --arg filter "$NATIVE_FILTER" '{version: "struct-condition/1", kind: "monitor",
  window: "1m", cadence: "1m",
  queries: [{name: "A", signal: "logs", aggregation: "count()", filter: $filter}],
  detect: {kind: "threshold", on: "A", op: ">", value: 10},
  presentation: {headline: "{value} checkouts were logged in a minute"}}')
NATIVE_MONITOR=""
if created && [ -n "$GROUP" ]; then
  pass "notification group $GROUP made through the API"
  api POST /api/monitors/ "$(jq -cn --arg service "$SERVICE" --arg group "$GROUP" --argjson condition "$CONDITION" \
    '{name: ("Errors on " + $service), severity: "critical", sourceType: "condition",
      sourceConfig: {condition: $condition}, notificationGroupIds: [$group]}')"
  monitor=$BODY
  MONITOR=$(jq -r '.id // empty' <<< "$monitor")
  created && [ -n "$MONITOR" ] && pass "monitor $MONITOR made through the API" \
    || fail "making the monitor: $STATUS $(head -c 300 <<< "$monitor")"
  api POST /api/monitors/ "$(jq -cn --arg service "$SERVICE" --arg group "$GROUP" --argjson condition "$NATIVE_CONDITION" \
    '{name: ("Checkouts on " + $service), severity: "warning", sourceType: "condition",
      sourceConfig: {condition: $condition}, notificationGroupIds: [$group]}')"
  monitor=$BODY
  NATIVE_MONITOR=$(jq -r '.id // empty' <<< "$monitor")
  created && [ -n "$NATIVE_MONITOR" ] && pass "monitor $NATIVE_MONITOR on the native records made through the API" \
    || fail "making the monitor on the native records: $STATUS $(head -c 300 <<< "$monitor")"
elif [ -n "${STRUCT_E2E_PSQL:-}" ]; then
  # The API must make the group: a refusal fails the proof. The monitor then goes in by hand, as
  # the API stores one, only so the later steps still give a signal.
  fail "the API refused the notification group ($STATUS: $(head -c 200 <<< "$group")); the monitors go in by hand so the later steps still run"
  BY_HAND+=("the notification group and monitors (the API refused the group: the proof fails)")
  delivery=$(sql_text "$(jq -cn --arg url "$STRUCT_E2E_RECEIVER_URL" --arg secret "$SECRET" \
    '[{type: "webhook", config: {url: $url, hmac_secret: $secret}}]')")
  # by_hand ID NAME DESCRIPTION SEVERITY CONDITION: one monitor, as the API stores it.
  by_hand() {
    local source_config
    source_config=$(sql_text "$(jq -cn --argjson condition "$5" '{condition: $condition, preset: null}')")
    if psql_run "INSERT INTO $SCHEMA.monitors (id, name, description, severity, source_type, source_config,
        evaluation_window_seconds, cadence_seconds, threshold, for_seconds, recovery_for_seconds,
        next_eval_at, labels, delivery_configs, evaluation_revision)
      VALUES ('$1', '$2', '$3', '$4', 'condition',
        '$source_config', 60, 60, '{\"comparator\": \"gt\", \"value\": 10}', 0, 0,
        date_trunc('minute', now()), '{}', '$delivery', gen_random_uuid())" > "$WORK/psql.out" 2>&1; then
      note "monitor $1 inserted by hand"
    else
      fail "inserting the monitor $1 by hand: $(head -c 300 "$WORK/psql.out")"
    fi
  }
  MONITOR="m_end_to_end_$(hex 4)"
  by_hand "$MONITOR" "Errors on $SERVICE" 'More than 10 failed spans a minute' critical "$CONDITION"
  NATIVE_MONITOR="m_end_to_end_native_$(hex 4)"
  by_hand "$NATIVE_MONITOR" "Checkouts on $SERVICE" 'More than 10 checkout.done events a minute' warning "$NATIVE_CONDITION"
else
  fail "making the notification group: $STATUS $(head -c 300 <<< "$group") (set STRUCT_E2E_PSQL to insert the monitor by hand)"
fi

# native COUNT: an all-native batch of COUNT events of the Observation, encoded against its package
# and sent with the ingest key; a new stream each time. Prints the status code.
native() {
  local batch="$WORK/batch-$BASHPID.bin"
  "$BATCH_BIN" "$WORK/package.gz" "$SERVICE" checkout.done "$REVISION" "$1" > "$batch" 2> /dev/null \
    || { echo encoding-failed; return; }
  curl -sS -o /dev/null -w '%{http_code}' -H 'Content-Type: application/octet-stream' \
    -H "x-struct-ingest-key: $INGEST_KEY" --data-binary @"$batch" "$STRUCT_URL/v1/observations/batches" 2> /dev/null || true
}
# Every 5 seconds, failed spans and a native batch of 3 events, so both counts over the last minute
# stay above 10 until the end.
start_sender() {
  (
    while :; do
      send traces "$(spans 6 2)" > /dev/null
      native 3 > /dev/null
      sleep 5
    done
  ) &
  SENDER=$!
}
start_sender
# A preview of the native monitor's condition, and its chart, read the native events: a point after
# the sender's first minute counts them.
if [ -n "$NATIVE_MONITOR" ]; then
  busiest() { jq -r '[.buckets[]?.value | numbers] | max // 0' <<< "$BODY" 2> /dev/null; }
  previewed=""
  for _ in $(seq 1 18); do
    api POST /api/monitors/preview "$(jq -cn --argjson condition "$NATIVE_CONDITION" \
      '{sourceType: "condition", sourceConfig: {condition: $condition}}')"
    previewed=$(busiest)
    [ "$STATUS" = 200 ] && jq -e '. > 0' <<< "${previewed:-0}" > /dev/null 2>&1 && break
    sleep 10
  done
  [ "$STATUS" = 200 ] && jq -e '. > 0' <<< "${previewed:-0}" > /dev/null 2>&1 \
    && pass "a preview of the native monitor's condition counts $previewed events at its busiest point" \
    || fail "the preview of the native monitor's condition: $STATUS, at most ${previewed:-?} events; $(jq -c '{error, last: .buckets[-1]}' <<< "$BODY" 2> /dev/null | head -c 300)"
  api GET "/api/monitors/$NATIVE_MONITOR/timeseries"
  charted=$(busiest)
  [ "$STATUS" = 200 ] && jq -e '. > 0' <<< "${charted:-0}" > /dev/null 2>&1 \
    && pass "the native monitor's chart counts $charted events at its busiest point" \
    || fail "the native monitor's chart: $STATUS, at most ${charted:-?} events; $(jq -c '{error, last: .buckets[-1]}' <<< "$BODY" 2> /dev/null | head -c 300)"
fi
# delivered_for MONITOR: the first signed firing webhook the receiver got for MONITOR.
delivered_for() {
  jq -c --arg id "$1" 'select(.signature_ok == true and (.body.status // "") == "firing"
    and any(.body.alerts[]?; .labels.monitor_id == $id))' "$STRUCT_E2E_RECEIVER_LOG" 2> /dev/null | head -1
}
delivered=""
native_delivered=""
for _ in $(seq 1 72); do
  # This run's monitors only: a journal kept across runs may hold other monitors' firings.
  delivered=$(delivered_for "$MONITOR")
  [ -n "$NATIVE_MONITOR" ] && native_delivered=$(delivered_for "$NATIVE_MONITOR")
  [ -n "$delivered" ] && { [ -z "$NATIVE_MONITOR" ] || [ -n "$native_delivered" ]; } && break
  sleep 5
done
[ -n "$delivered" ] && pass "a signed webhook arrived: $(jq -c '{status: .body.status, summary: .body.alerts[0].annotations.summary}' <<< "$delivered")" \
  || fail "no signed firing webhook within 6 minutes; the receiver got: $(jq -c '{outcome, signature_ok, status: .body.status}' "$STRUCT_E2E_RECEIVER_LOG" 2> /dev/null | head -3)"
if [ -n "$NATIVE_MONITOR" ]; then
  [ -n "$native_delivered" ] && pass "a signed webhook of the native monitor arrived: $(jq -c '{status: .body.status, summary: .body.alerts[0].annotations.summary}' <<< "$native_delivered")" \
    || fail "no signed firing webhook of the native monitor within 6 minutes"
fi
api GET "/api/monitors/$MONITOR/firings"
firings=$BODY
FIRING=$(jq -r '[.firings[]? | select(.endedAt == null)][0].id // empty' <<< "$firings" 2> /dev/null)
[ -n "$FIRING" ] && pass "the monitor's firing $FIRING is open ($(jq -r --arg id "$FIRING" '.firings[] | select(.id == $id) | .state' <<< "$firings"))" \
  || fail "no open firing: $STATUS $(head -c 300 <<< "$firings")"
NATIVE_FIRING=""
if [ -n "$NATIVE_MONITOR" ]; then
  api GET "/api/monitors/$NATIVE_MONITOR/firings"
  firings=$BODY
  NATIVE_FIRING=$(jq -r '[.firings[]? | select(.endedAt == null)][0].id // empty' <<< "$firings" 2> /dev/null)
  [ -n "$NATIVE_FIRING" ] && pass "the native monitor's firing $NATIVE_FIRING is open ($(jq -r --arg id "$NATIVE_FIRING" '.firings[] | select(.id == $id) | .state' <<< "$firings"))" \
    || fail "no open firing of the native monitor: $STATUS $(head -c 300 <<< "$firings")"
fi

# --------------------------------------------------------------------------------- 6. restart
say "6. A restart keeps the keys, the data, the publication and the open firing"
if [ -z "${STRUCT_E2E_RESTART:-}" ]; then
  note "STRUCT_E2E_RESTART is unset: the restart steps were skipped"
else
  kill "$SENDER" 2> /dev/null
  before=$(rows || true)
  if [ "$STRUCT_E2E_RESTART" = local_restart ]; then
    local_restart || fail "struct-server did not start again"
  else
    restarted=$(sh -c "$STRUCT_E2E_RESTART")
    moved=$(grep -o 'STRUCT_URL=.*' <<< "$restarted" | tail -1)
    [ -n "$moved" ] && STRUCT_URL="${moved#STRUCT_URL=}"
  fi
  ready 180 && pass "ready again at $STRUCT_URL" || fail "not ready after the restart"
  start_sender
  [ "$(tr -d '[:space:]' < "$STRUCT_ADMIN_KEY_FILE")" = "$ADMIN" ] \
    && pass "the administrator key file is unchanged" || fail "the administrator key file changed"
  api GET /api/ingest-keys/
  keys=$BODY
  [ "$STATUS" = 200 ] && jq -e --arg id "$KEY_ID" '[.. | objects | select(.id? == $id)] | length > 0' <<< "$keys" > /dev/null \
    && pass "the administrator key signs in and lists ingest key $KEY_ID" || fail "the keys after the restart: $STATUS"
  code=$(send traces "$(spans 1 1)")
  [ "$code" = 200 ] && pass "the ingest key still sends (200)" || fail "the ingest key after the restart: $code"
  if [ -n "${STRUCT_E2E_CLICKHOUSE:-}" ]; then
    read -r s0 l0 g0 e0 <<< "$before"
    read -r s1 l1 g1 e1 <<< "$(rows)"
    [ "${s1:-0}" -ge "${s0:-1}" ] && [ "${l1:-0}" -ge "${l0:-1}" ] && [ "${g1:-0}" -ge "${g0:-1}" ] && [ "${e1:-0}" -ge "${e0:-1}" ] \
      && pass "the rows are still there: $s1 spans, $l1 logs, $g1 gauges, $e1 events" \
      || fail "rows before $before, after $s1 $l1 $g1 $e1"
  fi
  api GET "/api/observations/scopes/$SCOPE/publications/$REVISION"
  publication=$BODY
  [ "$(jq -r '.artifactId // empty' <<< "$publication")" = "$ARTIFACT" ] \
    && pass "the publication is still built (artifact $ARTIFACT)" || fail "the publication: $STATUS $(head -c 200 <<< "$publication")"
  api GET "/api/monitors/$MONITOR/firings"
  firings=$BODY
  [ -n "${FIRING:-}" ] && jq -e --arg id "$FIRING" '[.firings[]? | select(.id == $id and .endedAt == null)] | length == 1' <<< "$firings" > /dev/null \
    && pass "firing $FIRING is still open" || fail "the firing after the restart: $STATUS $(head -c 300 <<< "$firings")"
  if [ -n "$NATIVE_MONITOR" ]; then
    api GET "/api/monitors/$NATIVE_MONITOR/firings"
    firings=$BODY
    [ -n "$NATIVE_FIRING" ] && jq -e --arg id "$NATIVE_FIRING" '[.firings[]? | select(.id == $id and .endedAt == null)] | length == 1' <<< "$firings" > /dev/null \
      && pass "the native monitor's firing $NATIVE_FIRING is still open" \
      || fail "the native monitor's firing after the restart: $STATUS $(head -c 300 <<< "$firings")"
  fi
fi
kill "$SENDER" 2> /dev/null
SENDER=""

say "Done: $PASSED passed, $FAILED failed"
for step in "${BY_HAND[@]}"; do note "made by hand, not through the API, which fails the proof: $step"; done
note "working files: $WORK"
[ "$FAILED" = 0 ]
