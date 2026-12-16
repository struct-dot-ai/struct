#!/usr/bin/env bash
# A private PostgreSQL 16 for this crate's ignored tests, and with --pgbouncer PgBouncer in
# transaction mode in front of it, then the variables the tests read (README.md, "Tests that
# need PostgreSQL"). Never point the tests at a database you care about: they create and drop
# databases of their own.
#
#   eval "$(scripts/test-postgres.sh up [--pgbouncer])"
#   cargo test -p struct-store -- --ignored
#   scripts/test-postgres.sh down
#
# DOCKER is the docker command (DOCKER="sudo -n docker" where docker needs sudo); CONTAINER_PREFIX
# names the containers (`<prefix>-<random>` and `<prefix>-<random>-bouncer`).
set -euo pipefail

DOCKER=${DOCKER:-docker}
CONTAINER_PREFIX=${CONTAINER_PREFIX:-struct-store-test}
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STATE="$HERE/target/test-postgres.env"
POSTGRES_IMAGE=postgres:16-bookworm
# PgBouncer 1.26.1. `max_prepared_statements = 0` keeps it from tracking prepared statements, as
# a bouncer that can't would.
PGBOUNCER_IMAGE=edoburu/pgbouncer@sha256:8638aa563607256d3c7440437534195f1066a92b68015d89ae9d6b935b444a6d

port_of() { $DOCKER port "$1" "$2" | head -1 | sed 's/.*://'; }

up() {
  local bouncer=false
  [[ "${1:-}" == "--pgbouncer" ]] && bouncer=true
  mkdir -p "$HERE/target"
  # Claim the state file before starting anything, atomically: another `up`, at the same time or
  # later, is refused rather than leaving these containers with no record for `down`.
  if ! (set -o noclobber; : >"$STATE") 2>/dev/null; then
    echo "already up: $STATE exists; run '$0 down' first" >&2
    exit 1
  fi
  local name pass
  name="$CONTAINER_PREFIX-$(openssl rand -hex 3)"
  pass="$(openssl rand -hex 16)"
  # Recorded before it starts, so `down` removes it even if a later step fails.
  echo "POSTGRES_CONTAINER=$name" >"$STATE"
  $DOCKER run -d --rm --name "$name" --cpus 1 --memory 1g --tmpfs /var/lib/postgresql/data:rw,size=1g \
    -p 127.0.0.1::5432 -e POSTGRES_USER=m -e POSTGRES_PASSWORD="$pass" "$POSTGRES_IMAGE" >/dev/null
  for _ in $(seq 1 60); do
    $DOCKER exec "$name" pg_isready -U m -h 127.0.0.1 >/dev/null 2>&1 && break
    sleep 1
  done
  local port
  port="$(port_of "$name" 5432/tcp)"
  echo "export STRUCT_STORE_TEST_ADMIN_URL=postgres://m:$pass@127.0.0.1:$port/postgres"
  if ! $bouncer; then
    echo "unset STRUCT_STORE_TEST_URL"
    return
  fi
  local config="$HERE/target/pgbouncer" ip
  mkdir -p "$config"
  ip="$($DOCKER inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$name")"
  cat >"$config/pgbouncer.ini" <<EOF
[databases]
* = host=$ip port=5432 user=m password=$pass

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
  echo "\"m\" \"$pass\"" >"$config/userlist.txt"
  chmod 644 "$config/pgbouncer.ini" "$config/userlist.txt"
  echo "PGBOUNCER_CONTAINER=$name-bouncer" >>"$STATE"
  $DOCKER run -d --rm --name "$name-bouncer" --cpus 0.5 --memory 128m -v "$config:/etc/pgbouncer:ro" \
    -p 127.0.0.1::6432 --entrypoint /usr/bin/pgbouncer "$PGBOUNCER_IMAGE" /etc/pgbouncer/pgbouncer.ini >/dev/null
  sleep 1
  echo "export STRUCT_STORE_TEST_URL=postgres://m:$pass@127.0.0.1:$(port_of "$name-bouncer" 6432/tcp)/postgres"
}

down() {
  [[ -f "$STATE" ]] || { echo "nothing to stop ($STATE is missing)" >&2; return; }
  # shellcheck disable=SC1090
  source "$STATE"
  $DOCKER rm -f "${PGBOUNCER_CONTAINER:-}" "${POSTGRES_CONTAINER:-}" >/dev/null 2>&1 || true
  rm -f "$STATE"
  rm -rf "$HERE/target/pgbouncer"
}

case "${1:-}" in
  up) shift; up "$@" ;;
  down) down ;;
  *) echo "usage: $0 up [--pgbouncer] | down" >&2; exit 2 ;;
esac
