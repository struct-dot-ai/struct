#!/usr/bin/env bash
# Builds Node's capture core for WebAssembly and the fixture helper, shrinks the module with
# wasm-opt when it is installed, prints its size, and runs the Node harness against it.
set -euo pipefail
cd "$(dirname "$0")/../.."
cargo build -p struct-observation-wasm --target wasm32-unknown-unknown --profile wasm-release --locked
cargo build -p struct-observation-wasm --example node_fixtures --locked
out=target/wasm32-unknown-unknown/wasm-release
wasm="$out/struct_observation_wasm.wasm"
if command -v wasm-opt >/dev/null; then
  wasm-opt -Oz --enable-bulk-memory --enable-sign-ext --enable-nontrapping-float-to-int \
    --enable-mutable-globals --enable-reference-types --enable-multivalue \
    -o "$out/struct_observation_wasm.opt.wasm" "$wasm"
  wasm="$out/struct_observation_wasm.opt.wasm"
fi
echo "module: $wasm, $(wc -c < "$wasm") bytes, $(gzip -9 -c "$wasm" | wc -c) gzip'd"
STRUCT_WASM="$PWD/$wasm" STRUCT_NODE_FIXTURES="$PWD/target/debug/examples/node_fixtures" \
  node --test observation-wasm/node/harness.test.mjs
