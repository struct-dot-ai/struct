# SDK development

The Python SDK is in `python/`. Its native extension builds in a separate Cargo workspace under
`native/native/`. That workspace uses the compiler and codec from the repository's `crates/`
directory. Shared test vectors are in `contracts/sil/`.

From the repository root, with the pinned Rust toolchain, Python 3.12 and uv installed, run

```sh
python3 contracts/sil/check_contracts.py
cd sdks/native/native
cargo test --locked -p struct-capture-core -p struct-delivery-core -p struct-observation-core
cargo build --locked -p struct-observation-wasm --example node_fixtures
cd ../../python
uv build --wheel
```

The example compiles test definitions on the host. It is used to check that the Node SDK
and the native codec agree on the same bytes. It is not part of a Node installation.

The Python SDK wheel requires an exact native version. Test it in a fresh environment
with that version installed. The native Python project at `sdks/native/` builds the
pure Python fallback. The nested project at `sdks/native/native/` builds the compiled extension.
Run `sdks/native/scripts/qualify_platform.sh` with the environment described in the script
for the platform qualification suite.
