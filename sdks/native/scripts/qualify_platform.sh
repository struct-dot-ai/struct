#!/bin/sh
# Capture qualification for one platform: compile the module on this machine and run
# the package's whole suite against it, then the SDK's native Observation suites.
#
# CI's `qualify` job runs this on the platforms no other CI job executes on (Alpine
# musl and Intel macOS, on CPython 3.12, 3.13 and 3.14). It needs uv, cargo and the pinned Rust
# toolchain on PATH. Usage: qualify_platform.sh /path/to/python3
set -eu

# Test this interpreter, never one uv would download.
export UV_PYTHON="${1:?usage: qualify_platform.sh /path/to/python3}"
export UV_PYTHON_DOWNLOADS=never
export PYO3_PYTHON="$UV_PYTHON"
maturin="uv run --locked --with maturin==1.16.0 maturin develop --manifest-path native/Cargo.toml --release --locked"

# Hosted runners have lost connections to PyPI and crates.io for minutes at a time. Each request
# waits and retries longer, and the crates, the package's environment and maturin are fetched
# first, each fetch retried whole after a pause.
export UV_HTTP_RETRIES="${UV_HTTP_RETRIES:-10}" UV_HTTP_TIMEOUT="${UV_HTTP_TIMEOUT:-120}"
export UV_HTTP_CONNECT_TIMEOUT="${UV_HTTP_CONNECT_TIMEOUT:-30}"
export CARGO_NET_RETRY="${CARGO_NET_RETRY:-10}" CARGO_HTTP_TIMEOUT="${CARGO_HTTP_TIMEOUT:-120}"
fetch() {
  for attempt in 1 2 3; do
    "$@" && return 0
    echo "Fetch attempt $attempt failed: $*" >&2
    [ "$attempt" = 3 ] || sleep $((attempt * 60))
  done
  return 1
}

cd "$(dirname "$0")/.."
"$UV_PYTHON" -VV
fetch cargo fetch --locked --manifest-path native/Cargo.toml
fetch uv sync --locked --no-install-project
fetch uv run --locked --no-sync --with maturin==1.16.0 maturin --version

(
  cd native
  cargo test -p struct-capture-core --locked
  cargo test -p struct-delivery-core --locked
  cargo test -p struct-sdk-native --locked
)

# Real reads through the real adapter, required, so no test can quietly skip.
$maturin --features adapter-test-surface
STRUCT_SDK_NATIVE_REQUIRE_ADAPTER=1 STRUCT_SDK_NATIVE_REQUIRE_COMPILED=1 uv run --no-sync pytest tests -q --durations=30

# The module as published, without the test surface, under the SDK's public init. Only the
# SDK's base dependencies are installed, so the fastapi and ddtrace cases skip, as do the
# ones that need the test surface; -rs prints each reason.
$maturin
cd ../..
STRUCT_OBSERVATIONS_REQUIRE_NATIVE=1 uv run --no-project \
  --with-editable ./sdks/python \
  --with-editable ./sdks/native --with pytest \
  python -m pytest -q -rs --durations=30 \
  sdks/python/tests/test_observation_init.py \
  sdks/python/tests/test_observation_init_native.py \
  sdks/python/tests/test_observation_outputs_native.py \
  sdks/python/tests/test_observation_native_events.py \
  sdks/python/tests/test_observation_suspension_native.py \
  sdks/python/tests/test_observation_fork_gate_native.py \
  sdks/python/tests/test_observation_rearm_native.py \
  sdks/python/tests/test_observation_config_native.py
