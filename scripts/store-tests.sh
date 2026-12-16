#!/usr/bin/env bash
# The tests `cargo test` leaves out (`#[ignore]`): every crate's tests that need PostgreSQL or
# ClickHouse, run against disposable containers. The stores are PostgreSQL 16.15 and ClickHouse
# 26.6.8.7, with PgBouncer 1.26.1 in transaction mode in front of PostgreSQL. The containers
# share a Docker network of their own and are reached on loopback ports Docker picks; the run removes
# them and the network when it ends, however it ends. Never point the tests at stores you care
# about: they make and drop databases and logins of their own.
#
#   scripts/store-tests.sh                                     # all of them, as CI runs them on main
#   scripts/store-tests.sh --quick                             # fast integration suites, as on a change
#   scripts/store-tests.sh --test room_clickhouse              # cargo test's arguments: one suite
#   scripts/store-tests.sh --test monitoring_postgres -- group # after --, the test binaries' own
#
# `--test` alone reuses what `cargo test --all-features` built for every crate; `-p <crate>` builds
# that crate's features apart. With no arguments, or `--quick`, it runs the ignored tests one at a
# time. The SIL compiler's manual memory measurement needs no store and is excluded.
#
# `--quick` selects integration test files only, excluding the slow suites in SLOW below.
# The full run includes the evaluator's library tests against their own migrated database.
#
# struct-store and the monitor driver use PgBouncer for pooled connections and PostgreSQL
# directly for administration. The server and evaluator integration tests connect directly.
#
# DOCKER is the docker command (DOCKER="sudo -n docker" where docker needs sudo). CONTAINER_PREFIX
# starts the names of this run's containers and network (struct-store-tests-<random>). Each image
# is pulled from Google's mirror of Docker Hub first, then from Docker Hub.
set -euo pipefail

read -r -a DOCKER <<<"${DOCKER:-docker}"
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
NAME="${CONTAINER_PREFIX:-struct-store-tests}-$(openssl rand -hex 3)"
POSTGRES_IMAGE=postgres:16.15-bookworm
CLICKHOUSE_IMAGE=clickhouse/clickhouse-server:26.6.8.7
# PgBouncer 1.26.1. `max_prepared_statements = 0` keeps it from tracking prepared statements, as a
# pooler that can't would.
PGBOUNCER_IMAGE=edoburu/pgbouncer@sha256:8638aa563607256d3c7440437534195f1066a92b68015d89ae9d6b935b444a6d
SLOW=(observation_reads_stores room_clickhouse typed_reads_stores)

cd "$HERE"
cargo_args=(--locked --all-features)
test_args=(--ignored)
prepare_evaluator=true
if (($# == 0)) || [[ $# == 1 && "$1" == --quick ]]; then
  if (($#)); then
    prepare_evaluator=false
    # Each store suite under crates/*/tests with an ignored test, except the slow ones.
    while read -r file; do
      suite="$(basename "$file" .rs)"
      [[ "$suite" == memory_bound ]] && continue
      [[ " ${SLOW[*]} " == *" $suite "* ]] || cargo_args+=(--test "$suite")
    done < <(grep -l -E '^[[:space:]]*#\[ignore' crates/*/tests/*.rs)
  else
    cargo_args+=(--tests)
    test_args+=(--skip publication_signature_capacity_measurement)
  fi
  cargo_args+=(--no-fail-fast)
  test_args+=(--test-threads 1)
else
  while (($#)); do
    if [[ "$1" == -- ]]; then
      shift
      test_args+=("$@")
      break
    fi
    if [[ "$1" == --test ]]; then prepare_evaluator=false; fi
    cargo_args+=("$1")
    shift
  done
fi

# Compiled before anything starts, so no container waits on the build.
cargo test "${cargo_args[@]}" --no-run

work="$(mktemp -d)"
started=()
cleanup() {
  if ((${#started[@]})); then
    "${DOCKER[@]}" rm -f -v "${started[@]}" >/dev/null 2>&1 || true
  fi
  "${DOCKER[@]}" network rm "$NAME" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

# The first of these images that is here or that pulls.
first_image() {
  local image
  for image in "$@"; do
    if "${DOCKER[@]}" image inspect "$image" >/dev/null 2>&1 || "${DOCKER[@]}" pull -q "$image" >/dev/null; then
      echo "$image"
      return 0
    fi
  done
  echo "none of these images could be pulled: $*" >&2
  return 1
}
postgres_image="$(first_image "mirror.gcr.io/library/$POSTGRES_IMAGE" "$POSTGRES_IMAGE")"
clickhouse_image="$(first_image "mirror.gcr.io/$CLICKHOUSE_IMAGE" "$CLICKHOUSE_IMAGE")"
pgbouncer_image="$(first_image "mirror.gcr.io/$PGBOUNCER_IMAGE" "$PGBOUNCER_IMAGE")"

port_of() { "${DOCKER[@]}" port "$1" "$2" | head -1 | sed 's/.*://'; }

# Whether PostgreSQL or PgBouncer answers on 127.0.0.1:<port>: the protocol's SSLRequest, which
# both answer with one byte, N or S, before any login. Docker's port proxy accepts a connection
# before the server listens, so a bare connect proves nothing. A command, so `timeout` can run it.
# shellcheck disable=SC2016 # its $1 and $reply are the inner bash's
postgres_answers=(bash -c '
  exec 2>/dev/null 3<>"/dev/tcp/127.0.0.1/$1" || exit 1
  printf "\x00\x00\x00\x08\x04\xd2\x16\x2f" >&3
  IFS= read -r -n 1 -t 2 reply <&3 && [[ $reply == N || $reply == S ]]' postgres_answers)

# Waits up to $2 seconds for the command after it to succeed. Each try is cut off after 10 seconds,
# so a store that takes the connection and then stalls holds the run at most that long past the
# wait; the try stays in the script's process group (`--foreground`), so Ctrl-C still stops it.
wait_for() {
  local what="$1" seconds="$2" deadline
  shift 2
  deadline=$((SECONDS + seconds))
  until timeout --foreground 10 "$@"; do
    if ((SECONDS >= deadline)); then
      echo "$what did not answer within $seconds seconds" >&2
      return 1
    fi
    sleep 0.5
  done
}

"${DOCKER[@]}" network create "$NAME" >/dev/null

pg_pass="$(openssl rand -hex 16)"
started+=("$NAME-postgres")
"${DOCKER[@]}" run -d --name "$NAME-postgres" --network "$NAME" --cpus 2 --memory 2g \
  --tmpfs /var/lib/postgresql/data:rw,size=1g -p 127.0.0.1::5432 \
  -e POSTGRES_USER=struct -e POSTGRES_PASSWORD="$pg_pass" "$postgres_image" >/dev/null

ch_pass="$(openssl rand -hex 16)"
# Some suites seed records of a fixed day, as their recorded answers carry that day's times, and
# the tables keep 30 days: a ClickHouse with its defaults drops rows already past that as they
# arrive. Without TTL merges it keeps them, whatever the date. No suite tests the TTL itself.
mkdir -p "$work/clickhouse"
cat >"$work/clickhouse/no-ttl-merges.xml" <<'EOF'
<clickhouse>
    <merge_tree>
        <max_number_of_merges_with_ttl_in_pool>0</max_number_of_merges_with_ttl_in_pool>
    </merge_tree>
</clickhouse>
EOF
chmod 644 "$work/clickhouse/no-ttl-merges.xml"
started+=("$NAME-clickhouse")
# The default login may make logins and settings profiles, which some suites do.
"${DOCKER[@]}" run -d --name "$NAME-clickhouse" --network "$NAME" --cpus 2 --memory 4g \
  --ulimit nofile=262144:262144 -p 127.0.0.1::8123 \
  -v "$work/clickhouse/no-ttl-merges.xml:/etc/clickhouse-server/config.d/no-ttl-merges.xml:ro" \
  -e CLICKHOUSE_PASSWORD="$ch_pass" -e CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT=1 "$clickhouse_image" >/dev/null

mkdir -p "$work/pgbouncer"
cat >"$work/pgbouncer/pgbouncer.ini" <<EOF
[databases]
* = host=$NAME-postgres port=5432 user=struct password=$pg_pass

[pgbouncer]
listen_addr = 0.0.0.0
listen_port = 6432
auth_type = plain
auth_file = /etc/pgbouncer/userlist.txt
pool_mode = transaction
max_prepared_statements = 0
default_pool_size = 8
max_client_conn = 200
EOF
echo "\"struct\" \"$pg_pass\"" >"$work/pgbouncer/userlist.txt"
chmod 755 "$work/pgbouncer"
chmod 644 "$work/pgbouncer/pgbouncer.ini" "$work/pgbouncer/userlist.txt"

pg_port="$(port_of "$NAME-postgres" 5432/tcp)"
wait_for "PostgreSQL" 60 "${DOCKER[@]}" exec "$NAME-postgres" pg_isready -U struct -h 127.0.0.1 -q
wait_for "PostgreSQL on 127.0.0.1:$pg_port" 30 "${postgres_answers[@]}" "$pg_port"

started+=("$NAME-pgbouncer")
"${DOCKER[@]}" run -d --name "$NAME-pgbouncer" --network "$NAME" --cpus 0.5 --memory 128m \
  -v "$work/pgbouncer:/etc/pgbouncer:ro" -p 127.0.0.1::6432 \
  --entrypoint /usr/bin/pgbouncer "$pgbouncer_image" /etc/pgbouncer/pgbouncer.ini >/dev/null
bouncer_port="$(port_of "$NAME-pgbouncer" 6432/tcp)"
if ! wait_for "PgBouncer on 127.0.0.1:$bouncer_port" 30 "${postgres_answers[@]}" "$bouncer_port"; then
  "${DOCKER[@]}" logs "$NAME-pgbouncer" >&2 || true
  exit 1
fi

ch_port="$(port_of "$NAME-clickhouse" 8123/tcp)"
wait_for "ClickHouse on 127.0.0.1:$ch_port" 120 \
  curl --max-time 2 -fsS -o /dev/null "http://127.0.0.1:$ch_port/ping"

postgres="postgres://struct:$pg_pass@127.0.0.1:$pg_port/postgres"
clickhouse="http://127.0.0.1:$ch_port"
echo "PostgreSQL on 127.0.0.1:$pg_port, PgBouncer on 127.0.0.1:$bouncer_port, ClickHouse on $clickhouse ($NAME)"

export STRUCT_STORE_TEST_ADMIN_URL="$postgres"
export STRUCT_STORE_TEST_URL="postgres://struct:$pg_pass@127.0.0.1:$bouncer_port/postgres"
export MONITOR_STORE_TEST_ADMIN_URL="$STRUCT_STORE_TEST_ADMIN_URL"
export MONITOR_STORE_TEST_URL="$STRUCT_STORE_TEST_URL"
export STRUCT_SERVER_TEST_POSTGRES_URL="$postgres"
export STRUCT_EVALUATOR_TEST_POSTGRES_URL="$postgres"
export STRUCT_API_TEST_CLICKHOUSE="$clickhouse"
export STRUCT_API_TEST_CLICKHOUSE_USER=default
export STRUCT_API_TEST_CLICKHOUSE_PASSWORD="$ch_pass"
export STRUCT_SERVER_TEST_CLICKHOUSE_URL="$clickhouse"
export STRUCT_SERVER_TEST_CLICKHOUSE_USER=default
export STRUCT_SERVER_TEST_CLICKHOUSE_PASSWORD="$ch_pass"
export STRUCT_EVALUATOR_TEST_CLICKHOUSE_URL="$clickhouse"
export STRUCT_EVALUATOR_TEST_CLICKHOUSE_USER=default
export STRUCT_EVALUATOR_TEST_CLICKHOUSE_PASSWORD="$ch_pass"
export STRUCT_TELEMETRY_TEST_CLICKHOUSE="$clickhouse"
export STRUCT_TELEMETRY_TEST_USER=default
export STRUCT_TELEMETRY_TEST_PASSWORD="$ch_pass"

# The evaluator's ignored library tests truncate their tables between cases. Keep their
# installation separate from the administrative database and the suites that create their own.
if [[ "$prepare_evaluator" == true ]]; then
  "${DOCKER[@]}" exec "$NAME-postgres" createdb -U struct evaluator_test
  {
    echo 'CREATE SCHEMA struct; SET search_path TO struct;'
    cat crates/struct-store/migrations/*.sql
  } | "${DOCKER[@]}" exec -i "$NAME-postgres" psql -U struct -d evaluator_test -Xq -v ON_ERROR_STOP=1 -1 -f -
  export ONE_INSTALLATION_TEST_URL="${postgres%/*}/evaluator_test"
fi

cargo test "${cargo_args[@]}" -- "${test_args[@]}"
