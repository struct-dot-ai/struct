#!/usr/bin/env bash
# Load a real struct-server with large all-native Observation batches while ClickHouse shares its
# cores, and read every accepted event back.
#
#   cargo build --release --locked -p struct-server
#   crates/struct-server/tests/batch_check_load.sh target/release/struct-server
#
# It starts disposable PostgreSQL, ClickHouse and stock collector containers and the given
# struct-server binary with its shipped settings, runs the batch_check_load example against them, and removes them. The server
# finds its cores from the affinity it is started with, so the startup line it prints shows the
# batch checks it sized. ClickHouse and the collector have the same cores; the sender has the others.
#
# Settings, from the environment:
#
#   SERVER_CORES   the cores of struct-server and ClickHouse (default 1-3,5-7)
#   SENDER_CORES   the sender's cores (default 0,4)
#   RATE           events a second (default 736000)
#   SECONDS_SENT   how long to send (default 180)
#   DOCKER         the docker command (default docker)
#
# The defaults are for 8 cores and 32 GiB of memory: the sender builds every batch first, 7 GB at
# the default rate and time. Needs docker, cargo, curl, jq and taskset (Linux).
set -euo pipefail

BIN="${1:?usage: batch_check_load.sh STRUCT_SERVER_BINARY}"
BIN="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
SERVER_CORES="${SERVER_CORES:-1-3,5-7}"
SENDER_CORES="${SENDER_CORES:-0,4}"
RATE="${RATE:-736000}"
SECONDS_SENT="${SECONDS_SENT:-180}"
DOCKER="${DOCKER:-docker}"
NAME="struct-batch-checks-$$"
WORK="$(mktemp -d)"
SERVER_PID=""

cleanup() {
  if [ -n "$SERVER_PID" ]; then
    kill -TERM "$SERVER_PID" 2> /dev/null || true
    wait "$SERVER_PID" 2> /dev/null || true
  fi
  $DOCKER rm -f -v "$NAME-pg" "$NAME-ch" "$NAME-collector" > /dev/null 2>&1 || true
  $DOCKER network rm "$NAME" > /dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT TERM

port_of() { $DOCKER port "$1" "$2" | head -1 | sed 's/.*://'; }
wait_for() {
  for _ in $(seq 1 120); do
    "$@" > /dev/null 2>&1 && return 0
    sleep 0.5
  done
  echo "gave up waiting for: $*" >&2
  return 1
}

(cd "$ROOT" && cargo build --release --locked -p struct-server --example batch_check_load)
LOAD="$(cd "$ROOT" && cargo metadata --no-deps --format-version 1 | jq -r .target_directory)/release/examples/batch_check_load"

$DOCKER network create "$NAME" > /dev/null
$DOCKER run -d --name "$NAME-pg" --cpuset-cpus "$SENDER_CORES" -p 127.0.0.1::5432 \
  -e POSTGRES_USER=struct -e POSTGRES_PASSWORD=load postgres:16.15-bookworm > /dev/null
$DOCKER run -d --name "$NAME-ch" --network "$NAME" --cpuset-cpus "$SERVER_CORES" -p 127.0.0.1::8123 \
  --ulimit nofile=262144:262144 -e CLICKHOUSE_PASSWORD=load \
  clickhouse/clickhouse-server:26.6.8.7 > /dev/null
wait_for $DOCKER exec "$NAME-pg" pg_isready -h 127.0.0.1 -U struct
CLICKHOUSE="http://127.0.0.1:$(port_of "$NAME-ch" 8123/tcp)"
sql() { curl -fsS -u default:load "$CLICKHOUSE/" --data-binary "$1"; }
wait_for sql "SELECT 1"

export STRUCT_POSTGRES_URL="postgresql://struct:load@127.0.0.1:$(port_of "$NAME-pg" 5432/tcp)/struct"
export STRUCT_CLICKHOUSE_URL="$CLICKHOUSE" STRUCT_CLICKHOUSE_USER=default
export STRUCT_CLICKHOUSE_PASSWORD=load STRUCT_CLICKHOUSE_DATABASE=default
# A batch's own health metrics go through the collector, which reads the tables once, at its start.
"$BIN" migrate > "$WORK/migrate.log" 2>&1 || { cat "$WORK/migrate.log" >&2; exit 1; }
$DOCKER run -d --name "$NAME-collector" --network "$NAME" --cpuset-cpus "$SERVER_CORES" \
  -p 127.0.0.1::4318 -p 127.0.0.1::13133 \
  -e CLICKHOUSE_ENDPOINT="http://$NAME-ch:8123" -e CLICKHOUSE_DATABASE=default \
  -e CLICKHOUSE_USERNAME=default -e CLICKHOUSE_PASSWORD=load \
  -e COLLECTOR_CONFIG="$(cat "$ROOT/crates/struct-telemetry/collector/config.yaml")" \
  otel/opentelemetry-collector-contrib:0.165.0 --config env:COLLECTOR_CONFIG > /dev/null
wait_for curl -fsS "http://127.0.0.1:$(port_of "$NAME-collector" 13133/tcp)/"

STRUCT_COLLECTOR_URL="http://127.0.0.1:$(port_of "$NAME-collector" 4318/tcp)" \
  STRUCT_DATA_DIR="$WORK/data" STRUCT_LISTEN_ADDRESS=127.0.0.1 STRUCT_PORT=0 \
  taskset -c "$SERVER_CORES" "$BIN" > "$WORK/server.log" 2>&1 &
SERVER_PID=$!
wait_for grep -q '"struct-server is serving"' "$WORK/server.log" || { cat "$WORK/server.log" >&2; exit 1; }
SERVER="http://$(grep '"struct-server is serving"' "$WORK/server.log" | jq -r .address)"

echo "server: $("$BIN" --version), ClickHouse $(sql 'SELECT version()'), cores $SERVER_CORES"
grep '"ingest is ready to serve"' "$WORK/server.log" | jq -c '{cores, batch_checks, queue_bytes, max_in_flight, gzip_bodies}'

STATUS=0
STRUCT_ADMIN_KEY_FILE="$WORK/data/admin-key" \
  taskset -c "$SENDER_CORES" "$LOAD" "$SERVER" "$RATE" "$SECONDS_SENT" || STATUS=$?

# The server reports refusals once per interval, so let the last one pass.
sleep 11
echo "check_busy, from the server's log: $(jq -Rs '[split("\n")[] | fromjson? | .check_busy // 0] | add // 0' "$WORK/server.log")"
echo "dead letters: $(sql "SELECT count() FROM observation_dead_letters")"
sql "SYSTEM FLUSH LOGS"
echo "ClickHouse merges of observation_events: $(sql "SELECT count(), 'merges,', round(sum(ProfileEvents['OSCPUVirtualTimeMicroseconds']) / 1e6), 'CPU s,', sum(rows), 'rows' FROM system.part_log WHERE event_type = 'MergeParts' AND table = 'observation_events'" | tr '\t' ' ')"
if [ "$STATUS" != 0 ]; then
  echo "the server's warnings and errors:"
  jq -Rc 'fromjson? | select(.level == "WARN" or .level == "ERROR")' "$WORK/server.log" | tail -20
fi
exit "$STATUS"
