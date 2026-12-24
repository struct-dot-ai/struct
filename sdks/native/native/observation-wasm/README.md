# struct-observation-wasm

Node's Observation capture core: the shared Rust crates built for `wasm32-unknown-unknown`. The
Node SDK's guard runtime loads the `.wasm`, passes it configuration and guarded calls, and POSTs
the batches it drains. It reads application values only through the host functions below, over
opaque handles, and never runs application code.

Build and test, from `sdks/native/native`:

```bash
cargo test -p struct-observation-wasm --locked     # the core on the host, with a fake runtime
bash observation-wasm/node/run-node-harness.sh     # the .wasm in Node, read back with the codec
```

The build uses the `wasm-release` profile (size-optimized, `panic = "abort"`). The harness script
runs `wasm-opt -Oz` when it is installed and prints the module's size.

## Calling conventions

- Every export runs on the main thread, one call at a time. A host function must not call back
  into an export. Exports that use the core refuse reentry as `reentrant`; `alloc`, `free` and
  `last_error` don't.
- A host function that throws unwinds the export without its cleanup, as a trap does. The runtime
  stops using that instance (drops its handles and never calls it again); the app's call returns
  or throws as written.
- Handles are `u32`s into the runtime's own table. Handle 0 is always `undefined`. The runtime
  owns the handles it passes in. Keep `this` and argument handles until the matching `on_exit`
  returns for a nonzero token, or until `on_enter` returns 0. Release return and throw handles
  after `on_exit`. The core releases each handle a host function returned to it.
- Bytes go in through `alloc(len) -> ptr`, which the runtime fills, then `free(ptr, len)`. Byte
  results are copied into a buffer the runtime passes with its capacity: the return is the length,
  or minus the capacity needed (nothing is consumed then).
- Status results: 0 success, 1 failure; `last_error` gives the reason.
- Plan references are stable: a site keeps the reference `bind` gave it for the life of the
  module instance. After any configuration or registration, read them again with `bind`: a
  dormant site's reference becomes nonzero once something binds there.
- A panic aborts, which traps. The runtime catches the trap and stops calling the core.

## Exports

| Export | Arguments | Result |
|---|---|---|
| `alloc` | `len` | Pointer to `len` bytes; allocation failure traps |
| `free` | `ptr, len` | Gives back what `alloc` returned |
| `last_error` | `out, cap` | The last failure's reason, UTF-8 |
| `configure` | `ptr, len`: JSON `{"resource": [[key, value], ...], "schema_url": "", "redact": [patterns], "batch_records": 1000}` | Status. Call first: it starts the ring. Options are set once; a later call fails with `already_configured` |
| `init` | `descriptor, descriptor_len, payload, payload_len`: a full `struct-config/1` package, its descriptor JSON (with `scope.incarnation`) and its gzip'd payload | Status. The package is checked against the records the core holds (definitions always; Observations and overlay generations within the same incarnation), and the new state replaces the old only when every record passed |
| `load_artifact` | `observation, observation_len, record, record_len`: one definition record, offered alone by that baseline Observation | Status |
| `register_module` | `module, module_len, sites, sites_len`: the module ID (`target.module`) and JSON `{"file": path, "sites": [{"symbol", "line", "column", "params": [name or null], "async", "kind"}], "unguarded": [{"symbol", "reason"}]}` | Module reference, or 0. A module ID registers once per process; a second registration fails with `duplicate_module`, and a list naming a symbol twice with `duplicate_symbol` |
| `bind` | `module, out, cap`: `out` holds `cap` `u32`s | How many sites, each with its plan reference (0 = dormant), or minus the count |
| `on_enter` | `plan_ref, this, args, args_len`: `args` holds `args_len` handles | Token for `on_exit`, or 0 when nothing waits for the exit. A token is never one an open call holds; when all are held, 0 (`frame_limit`) |
| `on_exit` | `token, kind, value`: `kind` 0 for a return, 1 for a throw | None. Exactly one per nonzero token. Runs the bindings the call entered with; one a rebind has since stopped or replaced (another definition or revision, or a new stop serial or incarnation) reads and captures nothing (`binding_stopped`), so a stop that won before the exit causes no reads |
| `tick` | `force`: nonzero at exit | 1 when a collected metric interval waits for `drain`. Call it from an unref'd timer about once a second: it swaps the metric tables every collection interval (at once with `force`) and ends spans open over an hour |
| `drain` | `out, cap` | The next format 2 batch, uncompressed: its length, 0 when nothing is queued or the random source is unavailable (queued records remain: drain again later), or minus the capacity it needs (the batch stays queued) |
| `health` | `out, cap` | JSON: `admitted`, `batches`, `faults`, `refused` by cause, `metric_counter_encodings`, `bound_sites`, `plans` (compact plans alive), `encoding_bytes`, `open_frames`, `open_spans`, `metric_bindings`, and each Observation's selection outcome with its candidates and, when the selected definition didn't bind, why (`unbound`) |

Seam B names `init(config)` with one buffer. The package's descriptor and payload travel apart
here, as the configuration endpoint returns them.

## Imports (module `struct_host`)

Every import must read through built-ins saved at startup, check for a Proxy before touching a
value, and never call a getter, Proxy trap, `toString`, `valueOf`, `toJSON`, `Symbol.toPrimitive`,
`Symbol.hasInstance` or a species constructor.

| Import | Arguments | Result |
|---|---|---|
| `value_kind` | `handle` | 0 undefined, 1 null, 2 boolean, 3 number, 4 bigint, 5 string, 6 symbol, 7 function, 8 ordinary object, 9 array, 10 `Map`, 11 Error, 12 promise, 13 Proxy (also a value the runtime withholds: read as `blocked_read`, at a root too), 14 other |
| `read_number` | `handle` | `f64` |
| `read_bigint_i64` | `handle, out` | 1 and the value at `out` (`i64`, little-endian) when it fits 64 signed bits, else 0 |
| `read_bool` | `handle` | 0 or 1 |
| `read_string` | `handle, buf, cap, out_len` | 0 whole, 1 cut at `cap` bytes in whole code points, 2 a lone surrogate before `cap` (no UTF-8 form); the UTF-8 written to `buf`, its length at `out_len` |
| `own_data_property` | `handle, key, key_len` | A new handle for an own data property's value, `0xFFFFFFFF` missing (including private fields), `0xFFFFFFFE` blocked (an accessor or a Proxy) |
| `map_get_string_key` | `handle, key, key_len` | A `Map`'s entry under the string key, as `own_data_property` |
| `list_element` | `handle, index` | An own data element of a plain `Array` or built-in typed array (never a subclass), as `own_data_property`: a hole or a position past the end is missing, any other object blocked |
| `error_field` | `handle, field, buf, cap, out_len`: `field` 0 type, 1 message, 2 stack, 3 is_cancellation | 0 text, 1 text cut, 2 false, 3 true, 4 missing, 5 blocked. Type: the constructor's name, or the `typeof` name for a thrown non-Error. Message: an own data string. Stack: an own data string only, never V8's accessor. Is-cancellation: a `DOMException` named `AbortError` or `TimeoutError`, checked by brand |
| `now_wall_ns` | none | `u64` nanoseconds since the Unix epoch, 0 when unavailable |
| `now_mono_ns` | none | `u64` monotonic nanoseconds |
| `trace_context` | `out` | 1 and 25 bytes at `out` (trace ID, span ID, flags) for the active span context, else 0 |
| `fill_random` | `ptr, len` | 1 after filling `len` bytes from `crypto.getRandomValues`, else 0 |
| `release` | `handle` | None |

Seam B does not list `trace_context` or `fill_random`. `trace_context` carries the guard's span context to each event, and
`fill_random` supplies batch seeds and stream IDs through getrandom's custom backend
(`../.cargo/config.toml` selects it for this target).
