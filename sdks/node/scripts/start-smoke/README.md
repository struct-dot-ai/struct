# Verify the combined Node preload

Run from `sdks/node` on Linux with Node 24.19.0, npm and the repository's pinned Rust
toolchain. These checks use the local compiler and codec, a disposable service and a
loopback receiver. No account or hosted receiver is needed.

```sh
npm ci --ignore-scripts
npm run build
node --experimental-transform-types scripts/start-smoke/run.mjs
node --experimental-transform-types scripts/start-smoke/faults.mjs
```

The parent uses Node's transform flag to read the test suite's TypeScript OTLP
decoder. The child receives only the preload flags for its format. Each command
packs and installs the SDK in a fresh temporary package. The service runs in
separate ESM, strict CommonJS and mixed processes. The mixed process requests
CommonJS registration and ESM startup.

## Configuration and delivery

The receiver first publishes a readiness event. It adds an argument capture
on return and a call counter in the second configuration. The test waits for
the client to acknowledge each artifact in a subsequent poll, then sends a
request with a new marker and W3C trace ID. It checks a single initial poll,
one download per revision and the decoded value and trace for each phase.

The last request queues a manual SDK span and log, a conventional OpenTelemetry
span, log and counter, and the Observation. The service closes its HTTP listener
and IPC channel without calling flush or shutdown. The receiver must see each
marker once, including the final compact metric point. An explicit Observation
opt-out must preserve conventional signals and send no polls or compact batches.

## Shutdown under failures

The fault check primes the final configuration and applies each response mode to
either OTLP or compact exports. It measures from the child's first `beforeExit`.
Silent responses never send a byte. Trickling responses write repeatedly without
finishing. A 503 asks the client to retry after eight seconds. The receiver checks
that connections close within the shared two seconds plus 150 ms for timer and
loopback scheduling. The child must then exit without a retry or a late poll.
