#!/usr/bin/env bash
# The Struct image's smoke test and the release's acceptance test.
#
#   image/tests/smoke.sh <image>
#
# It runs the image three ways, as README.md describes them, and checks each:
#
#   1. Everything bundled, on one volume: the release's acceptance. The Struct binary migrates both
#      stores before the collector starts and answers /readyz. Then struct-server's end-to-end proof
#      (crates/struct-server/tests/end_to_end.sh) runs against the container: the administrator
#      key the binary wrote makes an ingest key through the API; wrong keys are refused; OTLP traces,
#      logs and metrics sent through ingest land in ClickHouse; an Observation published through the
#      API is pulled as an SDK pulls it, and a native batch encoded against it lands as typed rows; a
#      monitor fires and a signed webhook reaches a receiver; after a stop and a start on the same
#      volume the keys, the rows, the publication and the open firing are still there. Then a killed
#      process is started again, and a process killed past the restart budget stops the container
#      with exit code 1, the data surviving that too. Then a ClickHouse migration lock left behind
#      is cleared, while the next start waits for it, with the two commands
#      docs/self-hosting/backups-and-upgrades.md gives.
#   2. PostgreSQL bundled, ClickHouse external: the bundled ClickHouse does not run and its directory
#      is not made; the binary migrates the external one, and telemetry lands there.
#   3. Both external: neither bundled store runs or leaves files.
#   4. Both external, with Kafka: two copies on one Redpanda. Telemetry and native Observation
#      batches that the first copy acknowledged while cut off from ClickHouse, until it holds a
#      batch only it may write, are written once by the second copy, its collector and its
#      Observation consumer, after the first copy is killed: each batch's events, dead letters,
#      health record and metric point. A record holding a metric with no data does not stop its
#      partition.
#
# It also checks that settings the supervisor or the binary refuses stop the container at once with
# exit code 2 and a plain message, and records the image's size and each shape's idle memory.
#
# Needs bash, docker, and curl, jq and gzip for the proof, and the network to pull the helper images
# (ClickHouse, PostgreSQL, Redpanda and the OpenTelemetry telemetry generator). The proof's two programs, its
# batch encoder and its webhook receiver, come from the image's Dockerfile (README.md, Testing).
#
# Environment:
#   DOCKER        the docker command, such as "sudo -n docker" (default docker)
#   SMOKE_PREFIX  how the name of every container, volume and network it makes starts (default
#                 struct-smoke); each run adds a random tag of its own
#   SMOKE_MEASURE 0 to skip the size and memory measurements (default 1)
#   SMOKE_TOOLS   a directory holding the proof's programs, observation_batch and receiver, built for
#                 this machine's architecture (required)
#
# Everything it makes carries a label with this run's tag, and at the end, pass or fail, it removes
# what carries that label and nothing else: never another run's containers or volumes, whatever
# their names.
set -euo pipefail

IMAGE=${1:?usage: smoke.sh <image>}
read -r -a DOCKER_COMMAND <<< "${DOCKER:-docker}"
RUN_TAG=$(od -An -N4 -tx1 /dev/urandom | tr -d ' \n')
PREFIX="${SMOKE_PREFIX:-struct-smoke}-$RUN_TAG"
OWNED="struct-smoke.run=$RUN_TAG"
MEASURE=${SMOKE_MEASURE:-1}
TOOLS=${SMOKE_TOOLS:?set SMOKE_TOOLS to a directory holding observation_batch and receiver}
TOOLS=$(cd "$TOOLS" && pwd)
for tool in observation_batch receiver; do
  [ -x "$TOOLS/$tool" ] || { echo "smoke.sh: no $tool in $TOOLS" >&2; exit 2; }
done
PROOF="$(cd "$(dirname "$0")/../../crates/struct-server/tests" && pwd)/end_to_end.sh"
WORK=""
# The proof's files: the receiver's journal and certificate authority, the key, the proof's output.
E2E_DIR=$(mktemp -d)
CLICKHOUSE_IMAGE=clickhouse/clickhouse-server:26.6.8.7
POSTGRES_IMAGE=postgres:16.15-bookworm
TELEMETRYGEN_IMAGE=ghcr.io/open-telemetry/opentelemetry-collector-contrib/telemetrygen:v0.165.0
REDPANDA_IMAGE=redpandadata/redpanda:v26.2.5
NETWORK="$PREFIX-net"
RUN_ID="$(date -u +%Y%m%d%H%M%S)-$$"
FAILURES=0

# `command` so that DOCKER=docker runs the program, not this function.
docker() { command "${DOCKER_COMMAND[@]}" "$@"; }
say() { printf '%s\n' "$*"; }
# Each section names the seconds since the test began, so a run shows where its time goes.
step() { printf '\n== %s (at %ds)\n' "$*" "$SECONDS"; }
pass() { printf 'PASS %s\n' "$*"; }
fail() {
  printf 'FAIL %s\n' "$*"
  FAILURES=$((FAILURES + 1))
}
# Stops the test: the remaining checks depend on this one.
fatal() {
  printf 'FAIL %s\n' "$*"
  for container in $(docker ps -aq --filter "label=$OWNED"); do
    printf '\n-- last lines of %s\n' "$(docker inspect -f '{{.Name}}' "$container")"
    docker logs --tail 60 "$container" 2>&1 || true
  done
  exit 1
}

# Removes what this run made: the containers, volumes and network with its label, and the image
# size measurement's files.
cleanup() {
  local containers volumes networks
  containers=$(docker ps -aq --filter "label=$OWNED")
  [ -z "$containers" ] || docker rm -f -v $containers > /dev/null
  volumes=$(docker volume ls -q --filter "label=$OWNED")
  [ -z "$volumes" ] || docker volume rm $volumes > /dev/null
  networks=$(docker network ls -q --filter "label=$OWNED")
  [ -z "$networks" ] || docker network rm $networks > /dev/null
  [ -z "$WORK" ] || rm -rf "$WORK"
  rm -rf "$E2E_DIR"
}
trap cleanup EXIT

# The supervisor's log since `since` (a docker logs --since value) has a line matching `pattern`.
# The log is read whole first: under pipefail, `docker logs | grep -q` fails when grep stops at its
# match while docker logs still writes.
logged() {
  local container=$1 pattern=$2 since=${3:-0} log
  log=$(docker logs --since "$since" "$container" 2>&1)
  grep -qE -- "$pattern" <<< "$log"
}

# The number of the first line of the container's log that matches `pattern`, or nothing.
line_of() {
  local log
  log=$(docker logs "$1" 2>&1)
  grep -nE -- "$2" <<< "$log" | head -1 | cut -d: -f1
}

wait_for_log() {
  local container=$1 pattern=$2 seconds=$3 since=${4:-0} waited=0
  until logged "$container" "$pattern" "$since"; do
    if [ "$(docker inspect -f '{{.State.Running}}' "$container")" != true ]; then
      return 1
    fi
    if [ "$waited" -ge "$seconds" ]; then
      return 1
    fi
    sleep 1
    waited=$((waited + 1))
  done
}

# The pid, inside the container, of its process named `comm`, or nothing.
pid_of() {
  docker exec "$1" sh -c 'for p in /proc/[0-9]*; do
    [ "$(cat "$p/comm" 2>/dev/null)" = "$1" ] && { echo "${p#/proc/}"; break; }
  done; true' sh "$2"
}

# The names of the container's processes, one each, sorted.
process_names() {
  docker exec "$1" sh -c 'for p in /proc/[0-9]*; do cat "$p/comm" 2>/dev/null; done' | sort -u | tr '\n' ' '
}

# Runs ClickHouse SQL in a container's ClickHouse, in a database: the bundled one signs in with the
# client login the supervisor writes, the external one with the login the test gives it.
bundled_sql() { docker exec -i "$1" clickhouse client --database "$2" --query "$3"; }
external_sql() {
  docker exec -i "$1" clickhouse client --user struct --password external-secret \
    --database "$2" --query "$3"
}

# Kills a process inside the container with SIGKILL (the image has no kill program).
kill_in() { docker exec "$1" sh -c 'kill -KILL "$1"' sh "$2"; }

# Calls the Struct binary's port from inside the container, as `curl -X <method> <args>`: prints the
# answer's body, then its status on a line of its own.
call() {
  local container=$1 method=$2 path=$3
  shift 3
  docker exec -i "$container" curl -sS -X "$method" -w '\n%{http_code}' "$@" \
    "http://127.0.0.1:8080$path"
}

# The administrator key the binary wrote to the data directory at its first start.
admin_key() { docker exec "$1" cat /var/lib/struct/admin-key; }

# Makes an ingest key through the API with the administrator key, and prints it.
make_ingest_key() {
  local container=$1 admin=$2 name=$3 answer status
  answer=$(call "$container" POST /api/ingest-keys/ -H "Authorization: Bearer $admin" \
    -H 'Content-Type: application/json' --data "{\"name\": \"$name\"}")
  status=$(tail -n 1 <<< "$answer")
  if [ "$status" != 200 ] && [ "$status" != 201 ]; then
    printf 'making an ingest key: %s\n' "$answer" >&2
    return 1
  fi
  sed -n 's/.*"token" *: *"\([^"]*\)".*/\1/p' <<< "$answer" | head -1
}

# One OTLP log record of `service`, as JSON, sent through ingest with the curl arguments given (the
# key's header, or none): prints `call`'s answer.
send_log() {
  local container=$1 service=$2
  shift 2
  printf '{"resourceLogs":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"%s"}}]},"scopeLogs":[{"logRecords":[{"timeUnixNano":"%s","severityText":"INFO","body":{"stringValue":"smoke %s"}}]}]}]}' \
    "$service" "$(date +%s)000000000" "$service" \
    | call "$container" POST /v1/logs -H 'Content-Type: application/json' "$@" --data-binary @-
}

# Sends traces, logs and metrics through the Struct binary's ingest in `container`, with `key`, as an
# SDK does: OTLP over HTTP to the binary's port. Protobuf from the OpenTelemetry telemetry
# generator, in the container's network (or in that of `owner`, the container whose network it
# joined); and one JSON log record from inside the container.
send_telemetry() {
  local container=$1 service=$2 key=$3 owner=${4:-$1} answer
  local generate=(docker run --rm --network "container:$owner" "$TELEMETRYGEN_IMAGE")
  local otlp=(--otlp-http --otlp-endpoint 127.0.0.1:8080 --otlp-insecure
    --otlp-header "x-struct-ingest-key=\"$key\"" --service "$service" --rate 0)
  "${generate[@]}" traces "${otlp[@]}" --traces 5 --child-spans 1 > /dev/null 2>&1 || return 1
  "${generate[@]}" logs "${otlp[@]}" --logs 5 > /dev/null 2>&1 || return 1
  "${generate[@]}" metrics "${otlp[@]}" --metrics 5 > /dev/null 2>&1 || return 1
  answer=$(send_log "$container" "$service" -H "x-struct-ingest-key: $key")
  [ "$(tail -n 1 <<< "$answer")" = 200 ]
}

# Publishes an Observation of `service` through the API of `container` and pulls its package as an
# SDK does, into $E2E_DIR/kafka-package.gz: prints an ingest key granted the Observation's service
# and the publication's revision.
publish_observation() {
  local container=$1 admin=$2 service=$3 answer key draft receipt scope revision artifact=""
  local document='{"version": "0.1.0", "runtime": "python", "observations": [
    {"id": "checkout.done", "description": "When a checkout finishes", "versions": [{"definition": {
      "target": {"module": "shop.checkout", "symbol": "complete"}, "at": {"event": "return"},
      "capture": {"status": {"read": "result", "type": "int"}},
      "emit": {"event": {"name": "checkout.done", "attributes": {"checkout.status": {"field": "status"}}}}}}]}]}'
  local sdk=(-H 'X-Struct-Client: struct-sdk-python/0.5.23'
    -H 'X-Struct-Native: struct-sdk-native/0.1.13; module=0.1.13'
    -H 'X-Struct-Capabilities: config:struct-config/1 artifact:sil-definition/1 native:cpython312 remote-disable')
  answer=$(call "$container" POST /api/ingest-keys/ -H "Authorization: Bearer $admin" \
    -H 'Content-Type: application/json' --data "$(jq -cn --arg service "$service" \
    '{name: "smoke batches", observationGrants: [{serviceName: $service, environment: "production"}]}')")
  key=$(sed '$d' <<< "$answer" | jq -r '.token // empty')
  [ -n "$key" ] || { printf 'making an ingest key: %s\n' "$answer" >&2; return 1; }
  answer=$(call "$container" POST /api/observations/drafts -H "Authorization: Bearer $admin" \
    -H 'Content-Type: application/json' --data "$(jq -cn --arg service "$service" --arg document "$document" \
    '{serviceName: $service, environment: "production", target: {kind: "baseline"},
      expectedTargetRevision: 0, document: $document,
      operations: [{kind: "addObservation", observationId: "checkout.done"}]}')")
  draft=$(sed '$d' <<< "$answer" | jq -r '.id // empty')
  [ -n "$draft" ] || { printf 'making the draft: %s\n' "$answer" >&2; return 1; }
  receipt=$(call "$container" POST "/api/observations/drafts/$draft/publish" -H "Authorization: Bearer $admin")
  scope=$(sed '$d' <<< "$receipt" | jq -r '.scopeId // empty')
  revision=$(sed '$d' <<< "$receipt" | jq -r '.publicationRevision // empty')
  [ -n "$scope" ] && [ -n "$revision" ] || { printf 'publishing: %s\n' "$receipt" >&2; return 1; }
  for _ in $(seq 1 60); do
    answer=$(call "$container" GET "/api/observations/scopes/$scope/publications/$revision" \
      -H "Authorization: Bearer $admin")
    artifact=$(sed '$d' <<< "$answer" | jq -r 'select(.deliveryStatus == "ready") | .artifactId')
    [ -n "$artifact" ] && break
    sleep 1
  done
  [ -n "$artifact" ] || { printf 'the publication was never built: %s\n' "$answer" >&2; return 1; }
  docker exec "$container" curl -sSf -H "Authorization: Bearer $key" "${sdk[@]}" \
    "http://127.0.0.1:8080/api/observations/runtime/artifacts/$artifact?service=$service&environment=production" \
    > "$E2E_DIR/kafka-package.gz" || { echo "downloading the package failed" >&2; return 1; }
  printf '%s %s\n' "$key" "$revision"
}

# Encodes a native batch against the package into `file` and sends it through ingest of
# `container`: 3 events of the Observation, 3 under an encoding the installation lacks, which become
# dead letters, and a health record. Prints ingest's answer's status.
send_native_batch() {
  local container=$1 service=$2 key=$3 revision=$4 file=$5
  "$TOOLS/observation_batch" "$E2E_DIR/kafka-package.gz" "$service" checkout.done "$revision" 3 \
    --unknown --health > "$file" || return 1
  call "$container" POST /v1/observations/batches -H 'Content-Type: application/octet-stream' \
    -H "x-struct-ingest-key: $key" --data-binary @- < "$file" | tail -n 1
}

# Counts of the service's rows: spans, log records and gauge points, as "spans logs gauges".
counts() {
  local run=$1 container=$2 database=$3 service=$4
  "$run" "$container" "$database" "SELECT
      (SELECT count() FROM otel_traces WHERE ServiceName = '$service'),
      (SELECT count() FROM otel_logs WHERE ServiceName = '$service'),
      (SELECT count() FROM otel_metrics_gauge WHERE ServiceName = '$service')
    FORMAT TabSeparated" | tr '\t' ' '
}

# Waits until the service has 10 spans, 6 log records (5 generated, 1 JSON) and at least 5 gauge
# points, and prints the counts.
wait_for_rows() {
  local run=$1 container=$2 database=$3 service=$4 seen=""
  for _ in $(seq 1 60); do
    seen=$(counts "$run" "$container" "$database" "$service" 2> /dev/null || true)
    read -r spans logs gauges <<< "${seen:-0 0 0}"
    if [ "$spans" -ge 10 ] && [ "$logs" -ge 6 ] && [ "$gauges" -ge 5 ]; then
      printf '%s' "$seen"
      return 0
    fi
    sleep 1
  done
  printf '%s' "$seen"
  return 1
}

# The container's memory as docker counts it (its cgroup's working set), and each process's
# proportional share (PSS) in MiB, split into anonymous memory (heaps and stacks) and file-backed
# pages (mostly the programs' own code, which the page cache may already hold, charged to whichever
# cgroup read it first; ClickHouse's binary alone is 828 MB).
memory() {
  local container=$1
  say "docker stats: $(docker stats --no-stream --format '{{.MemUsage}}' "$container")"
  docker exec "$container" sh -c 'for p in /proc/[0-9]*; do
      n=$(cat "$p/comm" 2>/dev/null) || continue
      awk -v n="$n" "/^Pss:/ {t=\$2} /^Pss_Anon:/ {a=\$2} /^Pss_File:/ {f=\$2}
        END {if (t != \"\") print n, t, a, f}" "$p/smaps_rollup" 2>/dev/null
    done' | awk '{ t[$1] += $2; a[$1] += $3; f[$1] += $4; T += $2; A += $3; F += $4 }
      END { printf "  %-18s %9s %9s %9s\n", "process", "PSS", "anon", "file";
            for (n in t) printf "  %-18s %9.1f %9.1f %9.1f\n", n, t[n] / 1024, a[n] / 1024, f[n] / 1024;
            printf "  %-18s %9.1f %9.1f %9.1f\n", "all (MiB)", T / 1024, A / 1024, F / 1024 }'
}

start_struct() {
  local name=$1
  shift
  docker run -d --name "$name" --label "$OWNED" --network "$NETWORK" --stop-timeout 30 "$@" \
    "$IMAGE" > /dev/null
}

make_volume() { docker volume create --label "$OWNED" "$1" > /dev/null; }

# Waits until every process of the container is up, then checks the Struct binary migrated both
# stores before the collector started and answered /readyz last.
wait_until_up() {
  local container=$1 seconds=$2
  wait_for_log "$container" '\[supervisor\] all processes are up' "$seconds" \
    || fatal "not every process came up in $container"
  local migrate collector server
  migrate=$(line_of "$container" '\[supervisor\] schema: running struct-server migrate')
  collector=$(line_of "$container" '\[supervisor\] collector is ready')
  server=$(line_of "$container" '\[supervisor\] struct-server is ready')
  if [ -n "$migrate" ] && [ -n "$collector" ] && [ -n "$server" ] \
    && [ "$migrate" -lt "$collector" ] && [ "$collector" -lt "$server" ]; then
    pass "struct-server migrate ran before the collector started; struct-server answered /readyz"
  else
    fail "start order in $container: migrate line $migrate, collector $collector, server $server"
  fi
}

# Makes an ingest key with the administrator key the binary wrote, sends telemetry with it and finds
# the rows, in `database` of the ClickHouse `run` reaches in `store`.
telemetry_lands() {
  local container=$1 run=$2 store=$3 service=$4 admin key seen
  admin=$(admin_key "$container") || fatal "no administrator key in $container"
  key=$(make_ingest_key "$container" "$admin" "smoke $service") || fatal "no ingest key in $container"
  send_telemetry "$container" "$service" "$key" || fatal "sending telemetry through ingest failed"
  seen=$(wait_for_rows "$run" "$store" default "$service") \
    && pass "telemetry sent through ingest with a new ingest key landed ($seen)" \
    || fail "telemetry sent through ingest did not land: $seen"
}

# ---------------------------------------------------------------------------------------------

step "Settings that contradict each other, are incomplete or that the binary refuses stop the container at once"
check_refused() {
  local expected=$1
  shift
  local output code=0
  output=$(docker run --rm "$@" "$IMAGE" 2>&1) || code=$?
  if [ "$code" = 2 ] && grep -qF -- "$expected" <<< "$output"; then
    pass "exit 2: $expected"
  else
    fail "expected exit 2 and \"$expected\", got exit $code:"
    printf '%s\n' "$output"
  fi
}
check_refused "STRUCT_CLICKHOUSE_PASSWORD is set but STRUCT_CLICKHOUSE_URL is not" \
  -e STRUCT_CLICKHOUSE_PASSWORD=secret
check_refused "STRUCT_CLICKHOUSE_URL is set, so STRUCT_CLICKHOUSE_USER must be set too" \
  -e STRUCT_CLICKHOUSE_URL=http://clickhouse:8123
check_refused "STRUCT_PORT and STRUCT_COLLECTOR_PORT are both 4318" -e STRUCT_PORT=4318
check_refused "STRUCT_COLLECTOR_PORT and STRUCT_INGEST_PORT are both 4318" -e STRUCT_INGEST_PORT=4318
check_refused "STRUCT_POSTGRES_URL must be a postgres:// or postgresql:// URL" \
  -e STRUCT_POSTGRES_URL=db:5432
# One only the binary reads: its migrate step refuses it after the stores have started.
check_refused 'STRUCT_LOG_FORMAT is "xml"; use json or text' -e STRUCT_LOG_FORMAT=xml

docker network create --label "$OWNED" "$NETWORK" > /dev/null

# ---------------------------------------------------------------------------------------------
step "1. Everything bundled, on one volume: the release's acceptance"
AIO="$PREFIX-all-in-one"
RECEIVER="$PREFIX-receiver"
make_volume "$PREFIX-data"
# The proof's webhook receiver, struct-evaluator's example: HTTPS on 127.0.0.1, with a certificate
# authority it makes as it starts. Its container owns the network the Struct container joins, so
# the receiver is on the Struct binary's loopback, and it publishes the binary's port to this
# machine, where the proof runs. It runs from the image, which has the libraries it needs.
# The container's user (uid 10001) reads the program and writes the journal: both directories are
# the test's own, open to it.
install -d -m 0755 "$E2E_DIR/tools"
install -m 0755 "$TOOLS/receiver" "$E2E_DIR/tools/receiver"
mkdir -p "$E2E_DIR/receiver"
chmod 0777 "$E2E_DIR/receiver"
docker run -d --name "$RECEIVER" --label "$OWNED" --network "$NETWORK" -p 127.0.0.1::8080 \
  -v "$E2E_DIR/tools:/tools:ro" -v "$E2E_DIR/receiver:/receiver" --entrypoint /tools/receiver \
  "$IMAGE" 8443 /receiver > /dev/null
for _ in $(seq 1 60); do
  [ -s "$E2E_DIR/receiver/ca.pem" ] && break
  sleep 0.5
done
[ -s "$E2E_DIR/receiver/ca.pem" ] || fatal "the webhook receiver did not start"
docker run -d --name "$AIO" --label "$OWNED" --network "container:$RECEIVER" --stop-timeout 30 \
  -v "$PREFIX-data:/var/lib/struct" -v "$E2E_DIR/receiver:/receiver:ro" \
  -e STRUCT_WEBHOOK_CA_FILE=/receiver/ca.pem -e STRUCT_WEBHOOK_ALLOWED_NETWORKS=127.0.0.0/8 \
  -e STRUCT_EVALUATOR_ASSUMED_LAG_SECONDS=5 "$IMAGE" > /dev/null
wait_until_up "$AIO" 300
names=$(process_names "$AIO")
say "processes: $names"
for name in struct-supervis postgres clickhouse otelcol-contrib struct-server; do
  grep -qw -- "$name" <<< "$names" || fail "no $name process"
done
ADMIN=$(admin_key "$AIO") || fatal "no administrator key in /var/lib/struct/admin-key"
mode=$(docker exec "$AIO" stat -c '%a %U' /var/lib/struct/admin-key)
if [[ "$ADMIN" =~ ^ak-[A-Za-z0-9_-]{43}$ ]] && [ "$mode" = "600 struct" ]; then
  pass "the binary wrote the administrator key to /var/lib/struct/admin-key, readable by its user only"
else
  fail "the administrator key file: mode $mode, a key of ${#ADMIN} characters"
fi
# The web app, on the same port: its page at the root and at a deep link, its script, and the API's
# own answers beside it.
page=$(call "$AIO" GET /)
deep=$(call "$AIO" GET /monitors/smoke-deep-link)
script=$(sed -n 's/.*src="\(\/assets\/[^"]*\.js\)".*/\1/p' <<< "$page" | head -1)
if [ "$(tail -n 1 <<< "$page")" = 200 ] && grep -q '<div id="root">' <<< "$page" \
  && [ "$(head -n -1 <<< "$deep")" = "$(head -n -1 <<< "$page")" ] && [ -n "$script" ] \
  && [ "$(call "$AIO" GET "$script" -o /dev/null | tail -n 1)" = 200 ] \
  && [ "$(call "$AIO" GET /assets/missing.js -o /dev/null | tail -n 1)" = 404 ] \
  && [ "$(call "$AIO" GET /api/me -o /dev/null | tail -n 1)" = 401 ]; then
  pass "the web app answers / and a deep link with its page and $script; /api stays the API's"
else
  fail "the web app: / answered $(tail -n 1 <<< "$page"), script ${script:-none}"
fi

step "1a. struct-server's end-to-end proof, against this container"
PORT=$(docker port "$RECEIVER" 8080/tcp | head -1 | sed 's/.*://')
printf '%s\n' "$ADMIN" > "$E2E_DIR/admin-key"
D="${DOCKER_COMMAND[*]}"
# The proof's restart: docker stop, then docker start on the same volume, noting how the stop went.
RESTART="started=\$(date +%s); $D stop $AIO > /dev/null; echo \"\$((\$(date +%s) - started)) \$($D inspect -f '{{.State.ExitCode}}' $AIO)\" > $E2E_DIR/stop.txt; $D start $AIO > /dev/null"
# The webhook goes to the receiver on loopback, which STRUCT_WEBHOOK_ALLOWED_NETWORKS above lets the
# API accept: the proof makes the notification group and monitor through the API, and fails if the
# API refuses them. STRUCT_E2E_PSQL lets its later steps still run then.
if STRUCT_URL="http://127.0.0.1:$PORT" STRUCT_ADMIN_KEY_FILE="$E2E_DIR/admin-key" \
  STRUCT_E2E_RESTART="$RESTART" \
  STRUCT_E2E_RECEIVER_URL=https://127.0.0.1:8443/hooks/struct \
  STRUCT_E2E_RECEIVER_LOG="$E2E_DIR/receiver/requests.jsonl" \
  STRUCT_E2E_CLICKHOUSE="$D exec -i $AIO clickhouse client --database default" \
  STRUCT_E2E_PSQL="$D exec -i $AIO psql --no-psqlrc --host /run/struct/postgres --username struct --dbname struct -At -v ON_ERROR_STOP=1" \
  STRUCT_E2E_BATCH="$TOOLS/observation_batch" TMPDIR="$E2E_DIR" \
  bash "$PROOF" > "$E2E_DIR/proof.txt" 2>&1; then
  pass "struct-server's end-to-end proof passed all $(grep -c '^PASS' "$E2E_DIR/proof.txt") of its checks"
else
  fail "struct-server's end-to-end proof: $(grep -c '^FAIL' "$E2E_DIR/proof.txt") of its checks failed"
fi
sed 's/^/    /' "$E2E_DIR/proof.txt"
by_hand=$(grep -c 'made by hand, not through the API' "$E2E_DIR/proof.txt" || true)
[ "$by_hand" = 0 ] || say "NOTE: the proof made $by_hand thing(s) by hand, not through the API: see its last lines above"
# The proof signs in with this test's copy of the key; the container's own file must have survived
# its restart too.
if [ "$(admin_key "$AIO")" = "$ADMIN" ] \
  && [ "$(docker exec "$AIO" stat -c '%a %U' /var/lib/struct/admin-key)" = "$mode" ]; then
  pass "the container's administrator key file is unchanged after the restart ($mode)"
else
  fail "the container's administrator key file changed in the restart"
fi

# The proof's restart was a docker stop and a docker start: how the stop went.
if read -r took code < "$E2E_DIR/stop.txt" 2> /dev/null; then
  [ "$code" = 0 ] && pass "docker stop: exit code 0 after ${took}s (as docker saw it)" \
    || fail "docker stop: exit code $code after ${took}s"
else
  fail "the proof's restart did not run"
fi
if logged "$AIO" 'did not stop within'; then
  fail "a process ignored its stop signal and was killed:"
  docker logs "$AIO" 2>&1 | grep -E '^\[supervisor\] .*(stopping|stopped|did not stop)' | sed 's/^/    /'
else
  pass "every process stopped on its own signal, none killed"
fi
say "the supervisor's stop, with docker's timestamps:"
docker logs -t "$AIO" 2>&1 | grep -E '\[supervisor\] (SIGTERM|SIGINT|stopping |.* stopped \(|stopped$)' \
  | head -12 | sed 's/^/    /'
order=$(docker logs "$AIO" 2>&1 | grep -oE '\[supervisor\] stopping [a-z-]+' | awk '{print $3}' | tr '\n' ' ')
case "$order" in
  "struct-server collector "*) pass "struct-server stopped first, then the collector, then the stores" ;;
  *) fail "unexpected stop order: $order" ;;
esac

docker exec "$AIO" psql --no-psqlrc --quiet --host /run/struct/postgres --username struct \
  --dbname struct --command "CREATE TABLE smoke (marker text); INSERT INTO smoke VALUES ('$RUN_ID')" \
  || fatal "could not write to the bundled PostgreSQL"
# The URL the Struct binary is given reaches the same database.
marker=$(docker exec "$AIO" psql --no-psqlrc --tuples-only --no-align \
  "postgresql://struct@localhost/struct?host=/run/struct/postgres" --command "SELECT marker FROM smoke")
[ "$marker" = "$RUN_ID" ] && pass "a row written to the bundled PostgreSQL reads back through the binary's URL" \
  || fail "the binary's PostgreSQL URL read \"$marker\""

if [ "$MEASURE" = 1 ]; then
  step "1b. Idle memory, everything bundled (after 60 seconds idle)"
  sleep 60
  memory "$AIO"
fi

step "1c. A killed process is started again"
for target in otelcol-contrib clickhouse postgres struct-server; do
  if [ "$target" = postgres ]; then
    # Its postmaster, from its lock file: another process named postgres is one of its own
    # workers, which PostgreSQL replaces by itself without the supervisor.
    pid=$(docker exec "$AIO" head -1 /var/lib/struct/postgres/postmaster.pid)
  else
    pid=$(pid_of "$AIO" "$target")
  fi
  [ -n "$pid" ] || fatal "no $target process to kill"
  since=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  kill_in "$AIO" "$pid"
  case $target in
    otelcol-contrib) unit=collector ;;
    *) unit=$target ;;
  esac
  if wait_for_log "$AIO" "\[supervisor\] $unit stopped unexpectedly: it was killed by SIGKILL" 30 "$since" \
    && wait_for_log "$AIO" "\[supervisor\] $unit is ready" 120 "$since"; then
    pass "$unit (pid $pid) killed with SIGKILL: started again and ready"
    docker logs --since "$since" "$AIO" 2>&1 | grep -E "^\[supervisor\]" | sed 's/^/    /'
  else
    fatal "$unit was not started again after SIGKILL"
  fi
done
INGEST_KEY=$(make_ingest_key "$AIO" "$ADMIN" "smoke") || fatal "making an ingest key failed"
SERVICE="smoke-after-kills-$RUN_ID"
send_telemetry "$AIO" "$SERVICE" "$INGEST_KEY" "$RECEIVER" || fatal "sending telemetry after the kills failed"
before=$(wait_for_rows bundled_sql "$AIO" default "$SERVICE") \
  && pass "telemetry sent through ingest after the kills landed ($before)" \
  || fail "telemetry sent after the kills did not land ($before)"
marker=$(docker exec "$AIO" psql --no-psqlrc --tuples-only --no-align --host /run/struct/postgres \
  --username struct --dbname struct --command "SELECT marker FROM smoke")
[ "$marker" = "$RUN_ID" ] && pass "PostgreSQL's row survived its kill" || fail "PostgreSQL row: \"$marker\""

step "1d. Past the restart budget the container stops with exit code 1"
since=$(date -u +%Y-%m-%dT%H:%M:%SZ)
kills=0
last=""
while [ "$(docker inspect -f '{{.State.Running}}' "$AIO")" = true ] && [ "$kills" -lt 8 ]; do
  # A new collector each time: a killed one keeps its pid until the supervisor reaps it.
  pid=""
  for _ in $(seq 1 90); do
    pid=$(pid_of "$AIO" otelcol-contrib 2> /dev/null || true)
    [ -n "$pid" ] && [ "$pid" != "$last" ] && break
    pid=""
    [ "$(docker inspect -f '{{.State.Running}}' "$AIO")" = true ] || break
    sleep 1
  done
  [ -n "$pid" ] || break
  kill_in "$AIO" "$pid" 2> /dev/null || true
  last=$pid
  kills=$((kills + 1))
  sleep 1
done
for _ in $(seq 1 60); do
  [ "$(docker inspect -f '{{.State.Running}}' "$AIO")" = true ] || break
  sleep 1
done
code=$(docker inspect -f '{{.State.ExitCode}}' "$AIO")
if [ "$code" = 1 ] && logged "$AIO" 'collector failed 6 times within 5 minutes; stopping the container' "$since"; then
  pass "after $kills more kills of the collector the container stopped with exit code 1"
  docker logs --since "$since" "$AIO" 2>&1 | grep -E "^\[supervisor\]" | tail -12 | sed 's/^/    /'
else
  fail "after $kills kills: exit code $code, running $(docker inspect -f '{{.State.Running}}' "$AIO")"
fi
since=$(date -u +%Y-%m-%dT%H:%M:%SZ)
docker start "$AIO" > /dev/null
wait_for_log "$AIO" '\[supervisor\] all processes are up' 300 "$since" || fatal "not up again after the failure"
after=$(counts bundled_sql "$AIO" default "$SERVICE")
[ "$after" = "$before" ] && pass "started again on the same volume, the rows are there ($after)" \
  || fail "rows after the failure: $after, before: $before"

step "1e. A migration lock left behind is cleared with the commands the docs give"
# A start killed part-way while it updates ClickHouse's tables leaves the migration lock behind:
# the table struct-telemetry's lock.rs creates, its comment naming the process. Each later start
# waits for it. docs/self-hosting/backups-and-upgrades.md gives the two commands that see and clear it in this
# container while a start waits; the test checks they are there as written and runs them.
DOCS="$(cd "$(dirname "$0")/../../docs/self-hosting" && pwd)/backups-and-upgrades.md"
WHO="SELECT comment FROM system.tables WHERE database = 'default' AND name = 'struct_migrations_lock'"
CLEAR="DROP TABLE IF EXISTS default.struct_migrations_lock SYNC"
for statement in "$WHO" "$CLEAR"; do
  documented="docker exec struct clickhouse client --query \"$statement\""
  grep -qF -- "$documented" "$DOCS" && pass "docs/self-hosting/backups-and-upgrades.md gives: $documented" \
    || fail "docs/self-hosting/backups-and-upgrades.md does not give: $documented"
done
HOLDER="host=gone pid=4242 started_ms=1765000000000 id=00000000deadbeef struct-telemetry=0.0.0"
bundled_sql "$AIO" default "CREATE TABLE struct_migrations_lock (created DateTime64(3, 'UTC')
  DEFAULT now64(3)) ENGINE = MergeTree ORDER BY tuple() COMMENT '$HOLDER'" \
  || fatal "could not leave a migration lock behind"
since=$(date -u +%Y-%m-%dT%H:%M:%SZ)
docker restart "$AIO" > /dev/null || fatal "docker restart failed"
if wait_for_log "$AIO" 'waiting for the ClickHouse migration lock' 120 "$since"; then
  held=$(docker exec "$AIO" clickhouse client --query "$WHO") || held="(the command failed)"
  [ "$held" = "$HOLDER" ] && pass "while the start waits, the first command prints the holder" \
    || fail "while the start waits, the first command printed \"$held\", not \"$HOLDER\""
  cleared=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  if docker exec "$AIO" clickhouse client --query "$CLEAR" \
    && wait_for_log "$AIO" '\[supervisor\] all processes are up' 120 "$cleared"; then
    left=$(bundled_sql "$AIO" default \
      "SELECT count() FROM system.tables WHERE name = 'struct_migrations_lock'") || left="(failed)"
    [ "$left" = 0 ] && pass "the second command cleared the lock, and the waiting start went on: all processes are up" \
      || fail "all processes are up, but $left lock table(s) are left"
  else
    fail "after the second command the waiting start did not go on"
  fi
else
  fail "the start did not wait for the lock left behind"
fi
docker stop "$AIO" > /dev/null

# ---------------------------------------------------------------------------------------------
step "2. PostgreSQL bundled, ClickHouse external"
docker run -d --name "$PREFIX-ch" --label "$OWNED" --network "$NETWORK" -e CLICKHOUSE_USER=struct \
  -e CLICKHOUSE_PASSWORD=external-secret -e CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT=1 \
  "$CLICKHOUSE_IMAGE" > /dev/null
for _ in $(seq 1 90); do
  external_sql "$PREFIX-ch" default "SELECT 1" > /dev/null 2>&1 && break
  sleep 1
done
external_sql "$PREFIX-ch" default "SELECT 1" > /dev/null || fatal "the external ClickHouse is not up"
EXTERNAL_CLICKHOUSE=(-e "STRUCT_CLICKHOUSE_URL=http://$PREFIX-ch:8123" -e STRUCT_CLICKHOUSE_USER=struct
  -e STRUCT_CLICKHOUSE_PASSWORD=external-secret)
STANDARD="$PREFIX-standard"
make_volume "$PREFIX-data-standard"
start_struct "$STANDARD" -v "$PREFIX-data-standard:/var/lib/struct" "${EXTERNAL_CLICKHOUSE[@]}"
wait_until_up "$STANDARD" 300
names=$(process_names "$STANDARD")
say "processes: $names"
if grep -qw postgres <<< "$names" && grep -qw struct-server <<< "$names" && ! grep -q clickhouse <<< "$names"; then
  pass "PostgreSQL and struct-server run; no ClickHouse process"
else
  fail "processes: $names"
fi
files=$(docker exec "$STANDARD" ls -A /var/lib/struct | tr '\n' ' ')
[ "$files" = "admin-key postgres " ] && pass "the data directory holds only the administrator key and postgres/" \
  || fail "the data directory holds: $files"
telemetry_lands "$STANDARD" external_sql "$PREFIX-ch" "smoke-standard-$RUN_ID"
if [ "$MEASURE" = 1 ]; then
  step "2a. Idle memory, PostgreSQL bundled and ClickHouse external (after 60 seconds idle)"
  sleep 60
  memory "$STANDARD"
fi
docker stop "$STANDARD" > /dev/null

# ---------------------------------------------------------------------------------------------
step "3. Both external"
docker run -d --name "$PREFIX-pg" --label "$OWNED" --network "$NETWORK" -e POSTGRES_USER=struct \
  -e POSTGRES_PASSWORD=external-secret -e POSTGRES_DB=struct "$POSTGRES_IMAGE" > /dev/null
for _ in $(seq 1 60); do
  docker exec "$PREFIX-pg" pg_isready --quiet --username struct --dbname struct && break
  sleep 1
done
SCALED="$PREFIX-scaled"
make_volume "$PREFIX-data-scaled"
start_struct "$SCALED" -v "$PREFIX-data-scaled:/var/lib/struct" "${EXTERNAL_CLICKHOUSE[@]}" \
  -e "STRUCT_POSTGRES_URL=postgresql://struct:external-secret@$PREFIX-pg:5432/struct"
wait_until_up "$SCALED" 300
names=$(process_names "$SCALED")
say "processes: $names"
if ! grep -qw postgres <<< "$names" && ! grep -q clickhouse <<< "$names" && grep -qw struct-server <<< "$names"; then
  pass "struct-server runs; no PostgreSQL or ClickHouse process"
else
  fail "processes: $names"
fi
files=$(docker exec "$SCALED" ls -A /var/lib/struct | tr '\n' ' ')
[ "$files" = "admin-key " ] && pass "the data directory holds only the administrator key" \
  || fail "the data directory holds: $files"
telemetry_lands "$SCALED" external_sql "$PREFIX-ch" "smoke-scaled-$RUN_ID"
if [ "$MEASURE" = 1 ]; then
  step "3a. Idle memory, both external (after 60 seconds idle)"
  sleep 60
  memory "$SCALED"
fi
docker stop "$SCALED" > /dev/null

# ---------------------------------------------------------------------------------------------
step "4. Both external, with Kafka: two copies on one Redpanda"
KAFKA="$PREFIX-kafka"
docker run -d --name "$KAFKA" --label "$OWNED" --network "$NETWORK" "$REDPANDA_IMAGE" redpanda start \
  --overprovisioned --smp 1 --memory 1G --reserve-memory 0M --check=false \
  --kafka-addr PLAINTEXT://0.0.0.0:9092 --advertise-kafka-addr "PLAINTEXT://$KAFKA:9092" > /dev/null
# Up once the Kafka API answers and names its controller, the broker marked *: topics can be made
# then. Not `rpk cluster health`, whose verdict is false too while the host's disk is nearly full.
# The answer is read whole before grep: under pipefail, a pipe into grep -q fails when grep stops at
# its match while rpk still writes.
kafka_up() {
  local info
  info=$(docker exec "$KAFKA" rpk cluster info 2> /dev/null) || return 1
  grep -q '^[0-9][0-9]*\*' <<< "$info"
}
for _ in $(seq 1 60); do
  kafka_up && break
  sleep 1
done
kafka_up || fatal "Redpanda is not up: its Kafka API names no controller"
# The copies reach ClickHouse on a network of its own, by a name only that network knows, so one
# copy can be cut off from ClickHouse alone.
CLICKHOUSE_NETWORK="$PREFIX-clickhouse-net"
docker network create --label "$OWNED" "$CLICKHOUSE_NETWORK" > /dev/null
docker network connect --alias "$PREFIX-ch-kafka" "$CLICKHOUSE_NETWORK" "$PREFIX-ch"
WITH_KAFKA=(-e "STRUCT_CLICKHOUSE_URL=http://$PREFIX-ch-kafka:8123" -e STRUCT_CLICKHOUSE_USER=struct
  -e STRUCT_CLICKHOUSE_PASSWORD=external-secret -e "STRUCT_KAFKA_BROKERS=$KAFKA:9092"
  -e "STRUCT_POSTGRES_URL=postgresql://struct:external-secret@$PREFIX-pg:5432/struct")
# A copy on the test's network and on ClickHouse's, from its first moment.
start_copy() {
  local name=$1
  shift
  docker create --name "$name" --label "$OWNED" --network "$NETWORK" --stop-timeout 30 "$@" \
    "$IMAGE" > /dev/null
  docker network connect "$CLICKHOUSE_NETWORK" "$name"
  docker start "$name" > /dev/null
}
FIRST="$PREFIX-kafka-first"
SECOND="$PREFIX-kafka-second"
# The first copy takes the volume of the shape before, on the same PostgreSQL: the administrator key
# the binary wrote there at that installation's first start is the one to sign in with.
make_volume "$PREFIX-data-kafka-second"
start_copy "$FIRST" -v "$PREFIX-data-scaled:/var/lib/struct" "${WITH_KAFKA[@]}"
wait_until_up "$FIRST" 300
start_copy "$SECOND" -v "$PREFIX-data-kafka-second:/var/lib/struct" "${WITH_KAFKA[@]}"
second_started=$(date +%s)
wait_until_up "$SECOND" 300
topics=$(docker exec "$KAFKA" rpk topic list 2> /dev/null \
  | awk '($1 ~ /^struct-otlp-/ || $1 == "struct-observation-batches") && $2 == 12' | wc -l)
[ "$topics" = 7 ] && pass "the six OTLP topics and the batch topic were made, with 12 partitions each" \
  || fail "topics with 12 partitions: $topics of 7"
# The first copy is cut off from ClickHouse, so neither its collector nor its Observation consumer
# writes anything: what lands is the second copy's work.
docker network disconnect "$CLICKHOUSE_NETWORK" "$FIRST"
SERVICE_KAFKA="smoke-kafka-$RUN_ID"
admin=$(admin_key "$FIRST") || fatal "no administrator key in $FIRST"
key=$(make_ingest_key "$FIRST" "$admin" "smoke kafka") || fatal "no ingest key in $FIRST"
send_telemetry "$FIRST" "$SERVICE_KAFKA" "$key" || fatal "sending telemetry through the first copy failed"
pass "the first copy acknowledged telemetry, cut off from ClickHouse"
# A gauge point beside a metric with no data: ingest takes the record, and the collector must write
# the point and move past the record rather than retry it for ever.
SERVICE_UNTYPED="smoke-kafka-untyped-$RUN_ID"
answer=$(printf '{"resourceMetrics":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"%s"}}]},"scopeMetrics":[{"metrics":[{"name":"smoke.gauge","gauge":{"dataPoints":[{"timeUnixNano":"%s","asDouble":1}]}},{"name":"smoke.untyped"}]}]}]}' \
  "$SERVICE_UNTYPED" "$(date +%s)000000000" \
  | call "$FIRST" POST /v1/metrics -H 'Content-Type: application/json' -H "x-struct-ingest-key: $key" \
    --data-binary @-)
[ "$(tail -n 1 <<< "$answer")" = 200 ] \
  && pass "the first copy acknowledged a gauge point beside a metric with no data" \
  || fail "the gauge point beside a metric with no data: $answer"
# A service of its own: a batch's metric point (the SDK controller's age) is a gauge point too.
SERVICE_BATCH="smoke-kafka-batch-$RUN_ID"
read -r batch_key revision <<< "$(publish_observation "$FIRST" "$admin" "$SERVICE_BATCH")"
[ -n "${revision:-}" ] || fatal "publishing an Observation through the first copy failed"
# Both copies' Observation consumers in the group, its partitions shared between them.
group=""
for _ in $(seq 1 60); do
  group=$(docker exec "$KAFKA" rpk group describe struct-observations 2> /dev/null \
    | awk '$1 == "STATE" || $1 == "MEMBERS" {printf "%s %s ", $1, $2}')
  [ "$group" = "STATE Stable MEMBERS 2 " ] && break
  sleep 1
done
[ "$group" = "STATE Stable MEMBERS 2 " ] || fatal "the Observation consumers' group: ${group:-not described}"
# The second copy's event writer starts writing once its 30 s insert timeout has passed since its
# start, so an insert an earlier run left on its way is stored or refused first.
left=$((second_started + 35 - $(date +%s)))
[ "$left" -gt 0 ] && sleep "$left"
# A batch goes to a partition at random, and the second copy writes those of its partitions at once.
# Batches are sent until one stays unwritten: the first copy took it and cannot write it, and only
# its partition's next reader can. A dead letter's time is its record's, from here on.
letters_since=$(($(date +%s) * 1000))
sent=0
held=0
while [ "$sent" -lt 16 ] && [ "$held" = 0 ]; do
  sent=$((sent + 1))
  code=$(send_native_batch "$FIRST" "$SERVICE_BATCH" "$batch_key" "$revision" \
    "$E2E_DIR/kafka-batch-$sent.bin") || fatal "encoding a native batch failed"
  [ "$code" = 202 ] || fail "native batch $sent sent through the first copy: $code"
  events=""
  for _ in $(seq 1 10); do
    events=$(external_sql "$PREFIX-ch" default \
      "SELECT count() FROM observation_events WHERE ServiceName = '$SERVICE_BATCH'" 2> /dev/null || true)
    [ "$events" = $((3 * sent)) ] && break
    sleep 1
  done
  [ "$events" = $((3 * sent)) ] || held=$sent
done
[ "$held" != 0 ] \
  && pass "native batches the first copy acknowledged (202): $sent; the second wrote $((sent - 1)) at once, and the first holds the last unwritten" \
  || fail "the second copy wrote every batch the first acknowledged ($sent): the first held none"
docker kill "$FIRST" > /dev/null
seen=$(wait_for_rows external_sql "$PREFIX-ch" default "$SERVICE_KAFKA") \
  && pass "the first copy killed, the second copy's collector wrote what it acknowledged ($seen)" \
  || fail "after the first copy was killed, the second copy wrote: $seen"
[ "$seen" = "10 6 5" ] && pass "each record written once" || fail "rows written: $seen, not 10 6 5"
points=""
for _ in $(seq 1 60); do
  points=$(external_sql "$PREFIX-ch" default \
    "SELECT count() FROM otel_metrics_gauge WHERE ServiceName = '$SERVICE_UNTYPED'" 2> /dev/null || true)
  [ "${points:-0}" -ge 1 ] && break
  sleep 1
done
# Every JSON metrics record is then committed: the group has nothing left to read.
lag=""
for _ in $(seq 1 30); do
  lag=$(docker exec "$KAFKA" rpk group describe struct-collector-metrics-json 2> /dev/null \
    | awk '$1 == "TOTAL-LAG" {print $2}')
  [ "$lag" = 0 ] && break
  sleep 1
done
[ "$points" = 1 ] && [ "$lag" = 0 ] \
  && pass "the gauge point beside the metric with no data was written, and its record committed" \
  || fail "beside the metric with no data: ${points:-no} gauge points, the JSON metrics group's lag ${lag:-unknown}"
# Each batch's 3 events and 3 dead letters, which the consumer inserts, and its health record and
# metric point, which it writes to Kafka for the collector. The held batch is read again from its
# partition's last commit, by the second copy.
expected="$((3 * sent)) $((3 * sent)) $sent $sent"
batches=""
for _ in $(seq 1 60); do
  batches=$(external_sql "$PREFIX-ch" default "SELECT
      (SELECT count() FROM observation_events WHERE ServiceName = '$SERVICE_BATCH'),
      (SELECT count() FROM observation_dead_letters WHERE Reason = 'unknown_definition'
        AND Timestamp >= fromUnixTimestamp64Milli(toInt64($letters_since))),
      (SELECT count() FROM otel_logs WHERE ServiceName = '$SERVICE_BATCH'),
      (SELECT count() FROM otel_metrics_gauge WHERE ServiceName = '$SERVICE_BATCH')
    FORMAT TabSeparated" 2> /dev/null | tr '\t' ' ' || true)
  [ "$batches" = "$expected" ] && break
  sleep 1
done
[ "$batches" = "$expected" ] \
  && pass "the second copy's Observation consumer wrote every batch once, the held one too: events, dead letters, health records and metric points $expected" \
  || fail "the batches' events, dead letters, health records and metric points: ${batches:-none}, not $expected"
lag=""
for _ in $(seq 1 30); do
  lag=$(docker exec "$KAFKA" rpk group describe struct-observations 2> /dev/null \
    | awk '$1 == "TOTAL-LAG" {print $2}')
  [ "$lag" = 0 ] && break
  sleep 1
done
[ "$lag" = 0 ] && pass "every batch committed: the Observation consumers' group has nothing left to read" \
  || fail "the Observation consumers' group's lag: ${lag:-unknown}"
docker stop "$SECOND" > /dev/null

# ---------------------------------------------------------------------------------------------
if [ "$MEASURE" = 1 ]; then
  step "Image size"
  # From the saved layers themselves: `docker image inspect`'s size means the unpacked size with
  # Docker's classic store and the compressed content with the containerd store, and a saved layer
  # is a plain tar from the first and may be gzipped already from the second.
  WORK=$(mktemp -d)
  docker save "$IMAGE" | tar -x -C "$WORK"
  compressed=0
  unpacked=0
  while read -r layer; do
    file="$WORK/$layer"
    if [ "$(head -c 2 "$file" | od -An -tx1 | tr -d ' \n')" = 1f8b ]; then
      compressed=$((compressed + $(stat -c %s "$file")))
      unpacked=$((unpacked + $(gzip -dc "$file" | wc -c)))
    else
      unpacked=$((unpacked + $(stat -c %s "$file")))
      compressed=$((compressed + $(gzip -6 -c "$file" | wc -c)))
    fi
  done < <(sed -e 's/.*"Layers":\[//' -e 's/\].*//' "$WORK/manifest.json" | tr ',' '\n' | tr -d '"')
  rm -rf "$WORK"
  WORK=""
  say "unpacked (the layers' tar streams): $((unpacked / 1024 / 1024)) MiB ($unpacked bytes)"
  say "compressed (each layer gzipped, as a registry stores it): $((compressed / 1024 / 1024)) MiB ($compressed bytes)"
fi

step "Result"
if [ "$FAILURES" = 0 ]; then
  say "all checks passed"
else
  say "$FAILURES checks failed"
  exit 1
fi
