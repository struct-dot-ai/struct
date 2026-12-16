#!/usr/bin/env bash
# Run from the workspace root after cargo fetch --locked.
set -euo pipefail
export LC_ALL=C
check=$(cargo run --quiet --locked --offline -p struct-observation-codec --example live_check)
replay=$(cargo run --quiet --locked --offline -p struct-observation-codec --example format2_replay)
require_line() {
  if ! grep -Eq "$1" <<< "$2"; then
    printf 'Expected codec output matching %s\n' "$1" >&2
    exit 1
  fi
}
if ! awk '/^rebuilt OTLP: [0-9]+ bytes \(encoder predicted [0-9]+\)$/ {
  sub(/\)$/, "", $7)
  matched = ($3 + 0 > 0 && $3 == $7)
} END { exit !matched }' <<< "$check"; then
  echo 'Missing OTLP size or prediction differed from the actual size.' >&2
  exit 1
fi
require_line 'truncated by one byte -> Err\("Malformed' "$check"
require_line '^record 3 \(event\): refused, value_type_mismatch' "$replay"
require_line '^record 4 \(event\): accepted$' "$replay"
printf '%s\n' 'Codec example passed. OTLP size matched, truncated input was refused, and decoding continued after a bad record.'
