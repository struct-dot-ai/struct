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

## Native package checks

In CI, the Intel Mac wheel build and each Intel Python qualification job cache
compiled Rust dependencies separately. The cache key includes the runner, pinned
Rust toolchain and native `Cargo.lock`. CI rebuilds local crates and runs the same
checks on a cache hit. Native releases and manual runs, including release rehearsals,
neither read nor write this cache.

The [native workflow](../.github/workflows/native-wheels.yml) accepts two boolean
inputs, `python` and `ruby`. Both default to `true`. Direct manual runs and the release
workflow run both suites. Callers can set `ruby: false` for wheels only or
`python: false` for gems only. Keep both enabled for shared native code.
CI passes the scope outputs `native_python` and `native_ruby` to the corresponding
inputs. A missing output keeps that suite enabled. The workflow and archive unit
tests run in either case.

For each supported Ruby minor and Linux target, CI installs the macOS lockfiles frozen
in separate containers: both the arm64 and x86_64 ones, or only arm64 on a pull request.
Each starts with a fresh gem index and bundle. CI attempts every lockfile it checks even
if another is missing, has an invalid source or fails checksum preparation. All of those
installs and their checks must pass before CI produces the gem receipt.

To reduce macOS jobs, Python install checks run in each wheel build job, and Ruby
install checks run in one separate job per Mac for all supported minors. Each macOS job
starts only after the same work passes on Linux: the wheel builds, native qualification
and the gem checks. The Mac that builds the Python wheels installs them, alongside the
pure-Python fallback wheel, in a fresh environment for each supported Python. Each
Python must pick the compiled wheel. One gem job per Mac checks every supported Ruby
minor in turn, each Ruby with its own gems and Bundler. It keeps going after a failure,
so one run reports every minor that fails. Linux installs keep one job per interpreter
or Ruby minor. Pull requests skip the Intel Mac: its wheel build and install checks,
Intel native qualification, the Intel gem checks and the x86_64 lockfile. The wheel set
check then requires exactly the 16 other wheels. The gem receipt still requires all
seven complete gems, including the Intel one built on Linux, records no installed checks
for it and lists `x86_64-darwin` under `unchecked_platforms`. Every other run of a
native suite includes the Intel Mac and all of that suite's checks: all 19 wheels when
Python is selected, and both lockfiles and the Intel gem checks on every Ruby minor when
Ruby is selected. These are pushes to main and merge groups when the selector chooses a
native suite, manual runs and releases. A native package release reruns the full suite.
A later commit that selects no native suite does not repeat these checks.
