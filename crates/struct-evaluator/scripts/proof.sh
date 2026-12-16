#!/usr/bin/env bash
# The evaluator on private containers, end to end: PostgreSQL 16 with the installation's tables,
# ClickHouse with its telemetry tables, a threshold monitor on error spans, and a stand-in HTTPS
# webhook receiver and Slack Web API. Each step is a subcommand, so a run can kill and restart
# evaluators between them.
#
#   scripts/proof.sh up                  # containers, tables, the receiver
#   scripts/proof.sh audit               # the run's own record of every claim and checked point
#   scripts/proof.sh seed [minutes] [monitor] [service] [webhook|slack]  # a monitor, and error spans
#                                        # breaching it for that long (3 minutes; m_checkout_errors on
#                                        # checkout, sent to the stand-in webhook)
#   scripts/proof.sh start <name>        # an evaluator process, logging to <name>.log
#   scripts/proof.sh stop <name>         # SIGTERM: it drains and exits
#   scripts/proof.sh kill <name>         # SIGKILL: its leases are left to run out
#   scripts/proof.sh mode <ok|fail|hold N|ratelimit N>  # how the receiver answers (ratelimit: the
#                                        # next request 429 with Retry-After: N, then ok)
#   scripts/proof.sh state               # the monitor, its firings, alerts and ledger, what arrived
#   scripts/proof.sh checks              # every claim and checked point, and by whom (after audit)
#   scripts/proof.sh down                # every process and container of this run
#
# Variables: PROOF_DIR (required: logs, the receiver's journal, its certificate authority),
# CONTAINER_PREFIX (struct-evaluator-proof), DOCKER (docker; "sudo -n docker" where docker needs
# sudo), PG_PORT (27961), CH_PORT (27962), RX_PORT (27963), EXAMPLES (the built examples:
# target/debug/examples under the workspace root), and STRUCT_EVALUATOR_* for the evaluators.
#
# Build the examples first, from the workspace root.
#   cargo build -p struct-evaluator --examples && cargo build -p struct-telemetry --example migrate
set -euo pipefail

DIR=${PROOF_DIR:?set PROOF_DIR to a directory of this run}
PREFIX=${CONTAINER_PREFIX:-struct-evaluator-proof}
read -r -a DOCKER <<<"${DOCKER:-docker}"
PG_PORT=${PG_PORT:-27961}
CH_PORT=${CH_PORT:-27962}
RX_PORT=${RX_PORT:-27963}
HERE=$(cd "$(dirname "$0")/../../.." && pwd)
EXAMPLES=${EXAMPLES:-${CARGO_TARGET_DIR:-$HERE/target}/debug/examples}
PG_URL="postgresql://struct:proof@127.0.0.1:$PG_PORT/struct"
SCHEMA=${STRUCT_POSTGRES_SCHEMA:-struct}
mkdir -p "$DIR"

psql() { "${DOCKER[@]}" exec -i "$PREFIX-pg" psql -U struct -d struct -v ON_ERROR_STOP=1 -At "$@"; }
ch() { "${DOCKER[@]}" exec -i "$PREFIX-ch" clickhouse-client --password proof "$@"; }

up() {
    "${DOCKER[@]}" run -d --name "$PREFIX-pg" -p "127.0.0.1:$PG_PORT:5432" \
        -e POSTGRES_USER=struct -e POSTGRES_PASSWORD=proof -e POSTGRES_DB=struct \
        postgres:16-bookworm >/dev/null
    "${DOCKER[@]}" run -d --name "$PREFIX-ch" -p "127.0.0.1:$CH_PORT:8123" \
        -e CLICKHOUSE_PASSWORD=proof -e CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT=1 \
        --ulimit nofile=262144:262144 clickhouse/clickhouse-server:26.6.8.7 >/dev/null
    for _ in $(seq 1 60); do
        if psql -c 'SELECT 1' >/dev/null 2>&1 && ch -q 'SELECT 1' >/dev/null 2>&1; then break; fi
        sleep 1
    done
    STRUCT_POSTGRES_URL=$PG_URL STRUCT_POSTGRES_SCHEMA=$SCHEMA "$EXAMPLES/store_migrate"
    CLICKHOUSE_URL=http://127.0.0.1:$CH_PORT CLICKHOUSE_USER=default CLICKHOUSE_PASSWORD=proof \
        CLICKHOUSE_DATABASE=default "$EXAMPLES/migrate"
    nohup "$EXAMPLES/receiver" "$RX_PORT" "$DIR/receiver" >"$DIR/receiver.log" 2>&1 &
    remember $! receiver
    for _ in $(seq 1 30); do [ -s "$DIR/receiver/ca.pem" ] && break; sleep 0.5; done
    echo "up: PostgreSQL 127.0.0.1:$PG_PORT ($SCHEMA), ClickHouse 127.0.0.1:$CH_PORT, receiver https://127.0.0.1:$RX_PORT"
}

# A trigger of this run's own (not the installation's tables): each claim of a monitor and each point
# a check completes, with the process that held the lease, so a run can show every point was checked
# once.
audit() {
    psql <<SQL
CREATE TABLE IF NOT EXISTS public.proof_checks (monitor_id text, point timestamptz, what text, by_process text,
    at timestamptz DEFAULT clock_timestamp());
CREATE OR REPLACE FUNCTION public.proof_note() RETURNS trigger LANGUAGE plpgsql AS \$fn\$
BEGIN
    IF NEW.lease_token IS DISTINCT FROM OLD.lease_token AND NEW.lease_token IS NOT NULL THEN
        INSERT INTO public.proof_checks (monitor_id, point, what, by_process)
        VALUES (NEW.id, NEW.next_eval_at, 'claimed', NEW.lease_owner);
    END IF;
    IF NEW.next_eval_at IS DISTINCT FROM OLD.next_eval_at THEN
        INSERT INTO public.proof_checks (monitor_id, point, what, by_process)
        VALUES (NEW.id, OLD.next_eval_at, 'checked', OLD.lease_owner);
    END IF;
    RETURN NEW;
END \$fn\$;
DROP TRIGGER IF EXISTS proof_note ON $SCHEMA.monitors;
CREATE TRIGGER proof_note AFTER UPDATE ON $SCHEMA.monitors FOR EACH ROW EXECUTE FUNCTION public.proof_note();
SQL
    echo "audit: every claim and checked point is recorded in public.proof_checks"
}

checks() {
    psql -c "SELECT monitor_id, point, what, by_process, at FROM public.proof_checks ORDER BY monitor_id, point, at"
    echo "== points checked more than once"
    psql -c "SELECT monitor_id, point, count(*) FROM public.proof_checks WHERE what = 'checked' GROUP BY 1, 2 HAVING count(*) > 1"
}

seed() {
    local minutes=${1:-3} id=${2:-m_checkout_errors} service=${3:-checkout} receiver=${4:-webhook}
    local configs='[{"type": "webhook", "config": {"url": "https://127.0.0.1:'$RX_PORT'/hooks/struct", "hmac_secret": "proof-secret"}}]'
    if [ "$receiver" = slack ]; then
        configs='[{"type": "slack", "config": {"channel": "C0PROOF0001", "bot_token": "xoxb-proof-stand-in"}}]'
    fi
    psql <<SQL
INSERT INTO $SCHEMA.monitors (id, name, description, severity, source_type, source_config,
    evaluation_window_seconds, cadence_seconds, threshold, for_seconds, recovery_for_seconds,
    next_eval_at, labels, delivery_configs, evaluation_revision)
VALUES ('$id', 'Errors on $service', 'More than 10 failed $service spans a minute',
    'critical', 'condition',
    '{"condition": {"version": "struct-condition/1", "kind": "monitor", "window": "1m", "cadence": "1m",
      "queries": [{"name": "A", "signal": "traces", "aggregation": "count()",
                   "filter": "service.name = ''$service'' AND status = ''error''"}],
      "detect": {"kind": "threshold", "on": "A", "op": ">", "value": 10}}, "preset": null}',
    60, 60, '{"comparator": "gt", "value": 10}', 0, 0, date_trunc('minute', now()),
    '{"team": "payments"}',
    '$configs', gen_random_uuid());
SQL
    # 20 failed checkout spans a minute, from two minutes ago until $minutes minutes from now.
    local spans=$(((minutes + 2) * 20))
    ch -q "INSERT INTO default.otel_traces (Timestamp, TraceId, SpanId, SpanName, SpanKind, ServiceName, StatusCode, Duration)
           SELECT now64(9) - toIntervalSecond(120) + toIntervalSecond(number * 3), hex(rand64()), hex(rand64()),
                  'POST /$service', 'Server', '$service', 'Error', 120000000 FROM numbers($spans)"
    echo "seed: monitor $id to $receiver; $spans error spans on $service until $(date -u -d "+$minutes min" +%H:%M:%S)Z"
}

start() {
    local name=$1
    STRUCT_POSTGRES_URL=$PG_URL STRUCT_POSTGRES_SCHEMA=$SCHEMA \
        STRUCT_CLICKHOUSE_URL=http://127.0.0.1:$CH_PORT STRUCT_CLICKHOUSE_PASSWORD=proof \
        STRUCT_EVALUATOR_NAME=$name STRUCT_WEBHOOK_CA_FILE=$DIR/receiver/ca.pem \
        STRUCT_WEBHOOK_ALLOWED_NETWORKS=127.0.0.0/8 \
        STRUCT_SLACK_API_URL=https://127.0.0.1:$RX_PORT/slack/ \
        STRUCT_EVALUATOR_ASSUMED_LAG_SECONDS=${STRUCT_EVALUATOR_ASSUMED_LAG_SECONDS:-5} \
        STRUCT_EVALUATOR_DRAIN_SECONDS=${STRUCT_EVALUATOR_DRAIN_SECONDS:-10} \
        RUST_LOG=${RUST_LOG:-info} nohup "$EXAMPLES/evaluator" >>"$DIR/$name.log" 2>&1 &
    remember $! "$name"
    echo "start: $name, pid $(cut -d' ' -f1 "$DIR/$name.pid")"
}

# A process's start, in clock ticks since boot (/proc/<pid>/stat's 22nd field): with its pid, it names
# one process for as long as the machine runs.
started() { sed 's/^.*) //' "/proc/$1/stat" 2>/dev/null | cut -d' ' -f20; }
# Remember process $1 as this run's $2: its pid and when it started.
remember() { echo "$1 $(started "$1")" >"$DIR/$2.pid"; }
# The pid in $1's pid file while it is still that process, one of the examples: a pid left by an
# exited one may name another process now, another proof run's included.
ours() {
    local pid start
    read -r pid start <"$1" || return 1
    [ -n "$start" ] && [ "$(started "$pid")" = "$start" ] || return 1
    tr '\0' ' ' <"/proc/$pid/cmdline" 2>/dev/null | grep -q "^$EXAMPLES/" || return 1
    echo "$pid"
}

signal() {
    local name=$1 sig=$2
    local pid
    if ! pid=$(ours "$DIR/$name.pid"); then
        echo "$sig: $name ($pid) is not running"
        return
    fi
    kill "-$sig" "$pid" 2>/dev/null || true
    for _ in $(seq 1 60); do kill -0 "$pid" 2>/dev/null || break; sleep 0.5; done
    echo "$sig: $name ($pid) at $(date -u +%H:%M:%S.%N | cut -c1-12)Z"
}

state() {
    echo "== monitor"
    psql -c "SELECT id, current_state, next_eval_at, last_evaluated_at, lease_owner, lease_until > clock_timestamp() AS leased, attempts FROM $SCHEMA.monitors"
    echo "== firings"
    psql -c "SELECT id, state, started_at, ended_at, query_value, evaluation_details->>'resolved_reason' FROM $SCHEMA.monitor_firings ORDER BY started_at, created_at"
    echo "== alerts (monitor_delivery)"
    psql -c "SELECT id, firing_id, action, status, attempts, next_attempt_at, lease_owner, last_error_kind, created_at, finished_at FROM $SCHEMA.monitor_delivery ORDER BY created_at"
    echo "== ledger (monitor_notifications)"
    psql -c "SELECT firing_id, receiver_type, receiver_key, sent_at FROM $SCHEMA.monitor_notifications ORDER BY sent_at"
    echo "== latest check (monitor_evaluation_outcomes)"
    psql -c "SELECT check_at, status, completed_at FROM $SCHEMA.monitor_evaluation_outcomes"
    echo "== cleanup job"
    psql -c "SELECT name, next_run_at, lease_owner FROM $SCHEMA.monitor_evaluator_jobs"
    echo "== received"
    if [ -f "$DIR/receiver/requests.jsonl" ]; then
        jq -c '{at, outcome, slack, signature_ok, bearer, token_known, status: .body.status,
                summary: (.body.alerts[0].annotations.summary // .body.text), thread: .body.thread_ts,
                value: .body.alerts[0].annotations.value, firing: .body.alerts[0].fingerprint}' \
            "$DIR/receiver/requests.jsonl"
    fi
}

down() {
    for pidfile in "$DIR"/*.pid; do
        [ -f "$pidfile" ] || continue
        if pid=$(ours "$pidfile"); then kill -9 "$pid" 2>/dev/null || true; fi
    done
    "${DOCKER[@]}" rm -f "$PREFIX-pg" "$PREFIX-ch" >/dev/null 2>&1 || true
    echo "down: $PREFIX containers removed; evidence kept in $DIR"
}

case "${1:-}" in
up) up ;;
audit) audit ;;
checks) checks ;;
seed) seed "${2:-3}" "${3:-m_checkout_errors}" "${4:-checkout}" "${5:-webhook}" ;;
start) start "$2" ;;
stop) signal "$2" TERM ;;
kill) signal "$2" KILL ;;
mode) shift; echo "$*" >"$DIR/receiver/mode"; echo "mode: $*" ;;
state) state ;;
psql) shift; psql "$@" ;;
ch) shift; ch "$@" ;;
down) down ;;
*) sed -n '2,27p' "$0"; exit 2 ;;
esac
