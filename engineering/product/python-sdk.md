---
covers:
  - docs/observability/instrumentation/python.mdx
  - sdks/python/src/struct_sdk/*.py
  - sdks/python/pyproject.toml
  - sdks/python/scripts/struct-python-check.py
  - sdks/native/native/src/otlp_encode.rs
---

# Python SDK initialization and telemetry

The application owns its OpenTelemetry installation. Decide who owns each signal before attaching exporters. Keep telemetry faults separate from the application’s own failures.

## SDK-PY-1 — Contain initialization failures

If setup fails while constructing telemetry components, warn once, disable the SDK and run decorated
functions normally. A host interrupt during a native proof belongs to the caller. Finish or abandon
setup before propagating the original exception.

See the test `test_init_otlp_span_exporter_raises`.

Verified by: [test_fault_isolation.py](../../sdks/python/tests/test_fault_isolation.py)

## SDK-PY-2 — Keep the first successful configuration

Keep the first successful configuration, even when two threads call `init()` together. Log repeats
at DEBUG. With `defer_start=True`, save a snapshot of the options without starting workers until
`start()`. Shutdown before activation cancels the pending start. If activation fails, release
partially constructed providers so a later `init()` can try again.

See `test_double_init_is_noop` and `test_concurrent_init_calls_only_init_once`.

See `test_deferred_init_has_no_telemetry_side_effects`,
`test_deferred_start_uses_snapshot_and_is_idempotent`,
`test_shutdown_before_activation_cancels_start` and
`test_activation_base_exception_releases_partial_providers`.

Verified by: [sequential calls](../../sdks/python/tests/test_core.py)

Verified by: [concurrent calls](../../sdks/python/tests/test_fault_isolation.py)

Verified by: [activation and cleanup](../../sdks/python/tests/test_worker_lifecycle.py)

## SDK-PY-3 — Message content is off by default

Resolve `content_capture` before the legacy flag. Only `capture_content=True` implies `event_only`.
Otherwise default to `none` so installing instrumentation cannot expose prompts. When enabled,
attempt one UserWarning per process, even if warnings raise. Reset the warning state after fork.

See the test `test_default_captures_no_content`.

Verified by: [test_core.py](../../sdks/python/tests/test_core.py)

## SDK-PY-4 — Full-app and AI-only provider ownership

Full-app collection is the default. Leave configured providers in place. With
`auto_instrument=False`, use SDK-owned trace and log providers without registering globals. Native
Observation metrics need no meter provider.

See the test `test_full_app_mode_is_the_default`.

Verified by: [test_full_app_mode.py](../../sdks/python/tests/test_full_app_mode.py)

## SDK-PY-19 — Telemetry faults never reach the host and log only at DEBUG

Contain telemetry failures at the instrumentation boundary. Log diagnostics at DEBUG, with the
traceback on first failure at a site, so a repeated export fault cannot flood application logs.

Contain ordinary exceptions from the application's log handlers and filters on every message Struct
logs, and on what OpenTelemetry or urllib3 logs while Struct is imported, starts, sends telemetry,
collects metrics, polls its settings or shuts down. They must not keep Struct from starting, lose
telemetry, end a Struct thread or fail the application's call. The handlers still get each of these
messages. Everywhere else, such as on another thread at that moment or in a child forked then, the
exceptions reach the application as usual. Let control exceptions such as `KeyboardInterrupt` and
`SystemExit` through: a handler that raises `SystemExit` on a Struct thread still ends that thread.

One of those other threads is OpenTelemetry's: it reads `OTEL_SERVICE_NAME` and
`OTEL_RESOURCE_ATTRIBUTES` there while Struct starts. If a handler raises on its warning about a
wrong value, Struct starts without what the two variables say.

Log Struct's own messages only through `own_logger`, which contains an error in any part of the
application's logging. On OpenTelemetry's and urllib3's loggers, contain errors with a logging
filter that runs the application's filters and handlers itself. Each export, collection and poll
puts that filter back in first place if the application has put one before it. Don't replace a
logger's class or its functions. If the application replaces one, such as a logger's `handle`, or
the record factory, with code that raises on its own on one of these loggers, Struct doesn't contain
that. If a `filter` or `handle` of its own there can still change or reject a record that the filters
accepted, only that code decides what a handler gets. Leave out what such a logger says about
Struct's own requests, and let its other records through without containing errors.

Logging that works must give the application what it would without this containment: each record
once, through the logger that made it, and with the code that logged it still in its place on the
call stack, where handlers such as loguru's look for it. An application compiled so that a function's
code can't be replaced, as Nuitka does it, lacks the last: there these messages can seem to come from
Struct's own `_logging` module.

See the tests `test_safe_logs_debug_first_with_traceback_then_terse`,
`test_an_error_in_any_part_of_the_apps_logging_ends_in_structs_message`,
`test_a_log_handler_that_raises_does_not_cut_init_short` and
`test_a_log_handler_that_raises_neither_fails_the_request_nor_stops_the_retry`.

Verified by: [test_fault_isolation.py](../../sdks/python/tests/test_fault_isolation.py)

Verified by: [each message](../../sdks/python/tests/test_logging.py)

Verified by: [startup](../../sdks/python/tests/test_core.py)

Verified by: [sending](../../sdks/python/tests/test_export_retry.py)

## SDK-PY-20 — Exit flushing is bounded by shutdown_timeout_seconds

Bound exit work by `shutdown_timeout_seconds` (five seconds by default), even with a hung exporter
or a processor attached to an application provider. Repeated shutdown must finish quietly.

`atexit` covers most processes. Cover two kinds that end without running it: a server on Uvicorn
0.29 or later that a signal other than Ctrl-C stops, and a `multiprocessing` worker forked before
Python 3.13. Once either has finished its work, send what Struct holds, within the same timeout,
and leave Struct on, because the process may go on and record more. If shutdown starts while that
send still waits for ingest, it gets only the time the send has left, so stopping never waits
twice. An independent exit hook would defeat the deadline.

Uvicorn offers no public hook for this. Struct wraps `Server.shutdown` and reads
`Server._captured_signals`. A Uvicorn release without either must start, serve and stop as it does
without Struct. Releases up to 0.40 never call `shutdown` when the signal comes before the app has
started, so that stop still loses data.

See the tests `test_shutdown_with_hanging_exporter_returns_within_timeout`,
`test_a_signal_that_stops_uvicorn_loses_none_of_the_last_requests`,
`test_an_ingest_that_never_answers_costs_one_timeout_and_never_blocks_the_loop` and
`test_another_release_of_uvicorn_stops_as_it_does_without_struct`.

Verified by: [test_fault_isolation.py](../../sdks/python/tests/test_fault_isolation.py)

Verified by: [stopping](../../sdks/python/tests/test_stop.py)

## SDK-PY-21 — A scope closed on another asyncio task skips the context detach

If another asyncio task closes a scope, skip the detach that would reset a token in the wrong
context. Close the span without reporting a detach error.

See `test_agent_teardown_on_foreign_task_does_not_log_detach_error` and
`test_agent_stream_disconnect_during_pending_read` for a disconnect while waiting for another chunk.

Verified by: [test_context_lifecycle.py](../../sdks/python/tests/test_context_lifecycle.py)

## SDK-PY-26 — Full-app mode decides each signal on its own

Decide ownership independently for traces, logs and metrics. Install a global provider only for a
missing signal. For example, an existing tracer provider can receive a processor while Struct
supplies missing log and metric providers.

See the test `test_owns_global_providers_when_host_has_none`.

Verified by: [test_full_app_mode.py](../../sdks/python/tests/test_full_app_mode.py)

## SDK-PY-27 — Library instrumentation opt-outs

Enable supported instrumentors for installed libraries on owned signals. Respect per-library options
and `OTEL_PYTHON_DISABLED_INSTRUMENTATIONS` so a host can exclude individual libraries.

Leave `django` off while `DJANGO_SETTINGS_MODULE` is unset and Django's settings are not configured.
OpenTelemetry's instrumentor would then configure Django with empty settings, and every request
would fail. Log one WARNING that says to set the variable in the process environment before the
app starts. A failing check skips only `django` and logs at DEBUG.

See the tests `test_instrumentation_options_disable_a_library`,
`test_settings_the_app_names_after_struct_starts_are_kept` and
`test_settings_configured_in_code_before_init_get_django_spans`.

Verified by: [test_full_app_mode.py](../../sdks/python/tests/test_full_app_mode.py)

Verified by: [test_django_settings.py](../../sdks/python/tests/test_django_settings.py)

## SDK-PY-28 — Full-app metrics are process-level, with delta counters and histograms

Export process metrics at `/v1/metrics`. Use delta temporality for counters and histograms so
successive exports report work in the interval without counting earlier requests again.

See the test `test_request_duration_histogram_uses_delta_temporality`.

Verified by: [test_full_app_mode.py](../../sdks/python/tests/test_full_app_mode.py)

## SDK-PY-29 — Each app log record reaches Struct once, with exportable attributes

Export each application log once with serializable attributes and the current trace context when
available. Avoid duplicating delivery through a second bridge.

When no OpenTelemetry span is current, a record Struct's logging handler (the root bridge or
`get_logging_handler()`) translates carries the trace and span IDs of ddtrace's current span, or of
the context ddtrace continued from another service before starting a local span, with flags 1.
Struct detects ddtrace with its tracer enabled when the handler is created: at `init()` for the
root bridge, at each call for `get_logging_handler()`. So a log line in a request Struct left to
ddtrace (SDK-PY-36) links to Datadog's span, whether the app starts with `opentelemetry-instrument
ddtrace-run` or calls `init()` under `ddtrace-run`. A current OpenTelemetry span wins. A failed
read of ddtrace leaves the record without IDs and is logged at DEBUG only; the record is still
exported if that diagnostic fails too. A translation that fails leaves the caller's OpenTelemetry
context as it was. Records that reach Struct through a host `LoggerProvider` keep their own IDs.

See the tests `test_app_logs_exported_with_trace_context`,
`test_app_logs_in_a_request_ddtrace_owns_carry_ddtraces_ids`,
`test_app_logs_without_a_ddtrace_request_carry_no_ids`,
`test_app_logs_in_a_context_ddtrace_continued_carry_its_ids`,
`test_a_translation_failing_inside_ddtraces_context_restores_the_callers_context`,
`test_a_failing_ddtrace_read_with_a_failing_debug_handler_still_exports_the_record` and, with real
ddtrace 3.19.9, 4.15.0 and 4.17.2 and a Flask app in both start modes,
`test_struct_leaves_datadogs_flask_and_requests_traces_as_without_it_and_links_logs_to_them`.

Verified by: [test_full_app_mode.py](../../sdks/python/tests/test_full_app_mode.py)

Verified by: [test_ddtrace_zero_code_start.py](../../sdks/python/tests/test_ddtrace_zero_code_start.py)

## SDK-PY-30 — The log bridge never changes the app's own logging

Preserve application handlers, levels and record delivery when the log bridge fails. A broken
exporter must leave the application’s normal logging path usable.

See the test `test_app_logging_survives_a_failing_log_bridge`.

Verified by: [test_full_app_mode.py](../../sdks/python/tests/test_full_app_mode.py)

## SDK-PY-31 — A failing span processor never breaks a traced call

Contain exceptions from span processors, including on completion. A processor failure during a
Temporal operation must preserve the operation’s result.

See the test `test_temporal_calls_survive_a_failing_span_processor`.

Verified by: [test_full_app_mode.py](../../sdks/python/tests/test_full_app_mode.py)

## SDK-PY-32 — Exporter settings stay isolated

Build exporters with explicit endpoints, headers, timeout and transport settings. Ignore unrelated
OTLP exporter environment overrides so another backend’s destinations, credentials and compression
cannot affect these requests. Compress log exports with gzip and send span and metric exports
uncompressed, whatever the host’s `OTEL_EXPORTER_OTLP_*COMPRESSION` settings say.

See the tests `test_host_metric_export_env_cannot_break_full_app_setup` and
`test_struct_sends_logs_gzipped_and_other_signals_plain_whatever_the_hosts_otlp_compression`.

Verified by: [test_full_app_mode.py](../../sdks/python/tests/test_full_app_mode.py)

## SDK-PY-33 — The Temporal helpers send Core metrics and workflow spans to Struct

After initialization, route Temporal Core metrics through `temporal.telemetry_config()` and use the
workflow tracing helpers for spans. Keep export work outside deterministic workflow execution.

See the test `test_temporal_telemetry_config_routes_core_metrics_to_struct`.

Verified by: [test_full_app_mode.py](../../sdks/python/tests/test_full_app_mode.py)

## SDK-PY-34 — Every process reports a service.instance.id, and the host's value wins

Set a process instance identifier when absent and preserve a host-supplied `service.instance.id`.
Distinct workers must be distinguishable even when they share a service name.

See the test `test_init_sets_a_service_instance_id`.

Verified by: [test_core.py](../../sdks/python/tests/test_core.py)

## SDK-PY-35 — Service identity comes from init(), then the standard OpenTelemetry variables, then defaults

Prefer explicit arguments, then `OTEL_SERVICE_NAME` and `OTEL_RESOURCE_ATTRIBUTES`, then
`default-agent`, `0.0.0` and `development`. An explicit environment fills both deployment keys. Fill
a missing counterpart from the other key and preserve distinct supplied values.

See the test `test_service_identity_comes_from_otel_env_when_not_passed`.

Verified by: [test_core.py](../../sdks/python/tests/test_core.py)

## SDK-PY-36 — Libraries Datadog ddtrace patches are left to it, except AWS clients

In owned mode leave libraries already patched by ddtrace to it, with the AWS client exception.
Duplicating instrumentation can report the same operation twice. An application that starts both
tracers in code must start ddtrace first
([PY-RUNTIME-9](../architecture/python-runtime.md#py-runtime-9--start-after-ddtrace-patches)).

`ddtrace-run` imports the next `sitecustomize` before it patches anything, so a zero-code start in
front of it (`opentelemetry-instrument ddtrace-run …` with `OTEL_PYTHON_DISTRO=struct`) would see
nothing patched. Inside that import, decide what to leave to ddtrace only after ddtrace's
post-preload step, which patches libraries and still runs before any app code. This covers contrib
instrumentors and AI patches; the log bridge, Azure SDK tracing and process metrics start at
`init()`, and AI-only mode patches at `init()`. If the app shuts Struct down before that step,
the deferred step patches nothing. A failure in it reaches neither ddtrace nor the logs above DEBUG,
and ddtrace's later steps still run. Datadog then receives the same spans as without Struct, each
outgoing `traceparent` names ddtrace's span, and an OpenAI call gets a Struct model span only when
ddtrace does not patch openai.

See the tests `test_libraries_ddtrace_instruments_are_left_to_it`,
`test_a_start_inside_ddtrace_run_bootstrap_leaves_what_ddtrace_patches_after_it`,
`test_ai_only_mode_inside_ddtrace_run_bootstrap_patches_at_init`,
`test_a_failure_after_ddtrace_run_bootstrap_stays_out_of_ddtrace`,
`test_an_unowned_ai_library_imported_before_init_inside_ddtrace_run_bootstrap_is_patched_after_it`,
`test_shutting_down_inside_ddtrace_run_bootstrap_leaves_nothing_patched_after_it`,
`test_shutting_down_inside_ddtrace_run_bootstrap_leaves_litellm_unwrapped` and, with real ddtrace
3.19.9, 4.15.0 and 4.17.2,
`test_struct_leaves_datadogs_flask_and_requests_traces_as_without_it_and_links_logs_to_them`,
`test_a_failure_in_structs_deferred_step_leaves_ddtrace_and_the_app_running` and
`test_an_openai_call_is_structs_only_when_ddtrace_does_not_patch_openai`.

Verified by: [test_full_app_mode.py](../../sdks/python/tests/test_full_app_mode.py)

Verified by: [test_ddtrace_zero_code_start.py](../../sdks/python/tests/test_ddtrace_zero_code_start.py)

With `DD_TRACE_OTEL_ENABLED`, `DD_LOGS_OTEL_ENABLED` or `DD_METRICS_OTEL_ENABLED` on, the SDK
requires ddtrace 4.1.0 or later. Earlier releases can give OpenTelemetry span contexts whose
trace flags are a plain integer, with an effect that depends on the setting. With
`DD_TRACE_OTEL_ENABLED`, the sampler raises under ddtrace's current span, so the SDK skips the
`struct.tool()` spans inside `struct.agent()` (seen with 3.9.4, 3.10.0, 3.19.9 and 4.0.4). With
the logs or metrics setting, the OpenTelemetry HTTP client instrumentations that the SDK turns on
raise while recording their duration metric, so the application's own request fails (seen with
3.19.9 and 4.0.4, not with 3.9.4 or 3.10.0). The SDK cannot repair the context ddtrace returns.

Verified by: Gap — No automated test runs ddtrace releases before 4.1; the requirement was checked live with several ddtrace releases.

## SDK-PY-37 — Redact exported copies only

Replace matched attributes with `[REDACTED]` before export. Apply redaction to Struct’s copy so the
host retains its original span data.

See the test `test_redacted_attributes_never_leave_the_process`.

Verified by: [test_full_app_mode.py](../../sdks/python/tests/test_full_app_mode.py)

## SDK-PY-38 — Explicit distribution activation

Opt in through `OTEL_PYTHON_DISTRO=struct` for environment-driven full-app startup. Installation by
itself must leave other OpenTelemetry deployments untouched.

See the test `test_opentelemetry_instrument_with_the_struct_distro_runs_full_app_mode`.

Verified by: [test_full_app_mode.py](../../sdks/python/tests/test_full_app_mode.py)

## SDK-PY-39 — Exporting from a process forked after init() logs one hint

If a process exports after inheriting initialization across fork, emit one diagnostic hint.
Repeating it for every batch would obscure actual failures.

See the test `test_exporting_from_a_process_forked_after_init_logs_one_hint`.

Verified by: [test_full_app_mode.py](../../sdks/python/tests/test_full_app_mode.py)

## SDK-PY-40 — Thread pool work stays in the caller's trace, and uncaught thread exceptions are exported

Carry trace context into thread pool work and report uncaught thread exceptions without changing the
application’s exception handling.

See the test `test_thread_pool_work_stays_in_the_callers_trace`.

Verified by: [test_full_app_mode.py](../../sdks/python/tests/test_full_app_mode.py)

## SDK-PY-89 — gcp.instrument() traces each unary Google Cloud gRPC call attempt once, under the caller's span

After `gcp.instrument()`, trace each unary Google Cloud gRPC attempt under the caller’s active span
on supported channels. Retries are siblings and preserve the original result. Pass streaming RPCs
through.

See the test `test_retried_attempts_are_sibling_spans_and_the_result_is_unchanged`.

Verified by: [test_gcp.py](../../sdks/python/tests/test_gcp.py)

## SDK-PY-90 — gcp.instrument() turns itself off quietly and never raises

Skip excluded or unavailable instrumentation. A failing propagator or span start must never prevent
the RPC or replace its exception. Repeating instrumentation must leave one wrapper.

See the test `test_a_failing_propagator_never_reaches_the_call`.

Verified by: [test_gcp.py](../../sdks/python/tests/test_gcp.py)

## SDK-PY-91 — Attach mode copies host metrics and exports Struct's metrics through a separate provider

Attach a single reader for host metrics when supported, avoiding duplicate destinations. On older
providers without reader registration, warn about `struct_sdk.metric_reader()`. Use a separate
provider for Struct’s own process metrics.

See the test `test_attach_mode_sends_the_hosts_metrics_through_one_struct_reader`.

Verified by: [test_struct_metrics.py](../../sdks/python/tests/test_struct_metrics.py)

## SDK-PY-92 — Inside a container, every full-app process reports CPU and memory against the container's limits

Use one cgroup sample per collection. Compare CPU time against wall time and quota. Subtract
inactive file memory for the working set and subtract that working set from the memory limit for
available bytes.

See the test `test_a_container_reports_cpu_and_memory_against_its_limits`.

Verified by: [test_struct_metrics.py](../../sdks/python/tests/test_struct_metrics.py)

## SDK-PY-93 — Every full-app process reports its event loop's largest delay

Track the initialization loop and asyncio or uvloop loops seen on sampled spans. Post at most one
outstanding probe per running loop and report the largest delay per collection. An idle stopped loop
must not look stalled.

See the test `test_owned_mode_reports_the_largest_event_loop_delay`.

Verified by: [test_struct_metrics.py](../../sdks/python/tests/test_struct_metrics.py)

## SDK-PY-94 — Every full-app process reports its SQLAlchemy connection pools

Observe SQLAlchemy pool activity starting with the engine’s first connection after setup, even for a
pre-existing pool. Count used and idle connections separately. Treat execution-option wrappers as
the underlying engine to avoid double counting.

See the test `test_a_pool_created_before_init_reports_its_connections`.

Verified by: [test_pool_metrics.py](../../sdks/python/tests/test_pool_metrics.py)

## SDK-PY-95 — Struct's GenAI spans use the host's SDK tracer provider

In full-app mode use the host SDK tracer provider for GenAI spans when available. The active request
remains the parent and each attached exporter should receive the span once.

See the test `test_ai_spans_use_the_hosts_provider_and_reach_both_backends_once`.

Verified by: [test_full_app_mode.py](../../sdks/python/tests/test_full_app_mode.py)

## SDK-PY-96 — A process forked while Struct is sending exits normally and keeps sending

Use fork-aware HTTP sessions. A child must never wait on a lock inherited from a vanished sending
thread or reuse the parent’s in-flight connection.

See the test `test_a_child_forked_while_a_thread_holds_the_pool_locks_exits_normally`.

Verified by: [test_fork_safe_http.py](../../sdks/python/tests/test_fork_safe_http.py)

## SDK-PY-110 — Retry silent export attempts within the export budget

Give ordinary telemetry exports a 10-second retry budget. Limit the socket connect wait and each
read wait to the smaller of three seconds and the remaining budget supplied by the exporter.
Retry an unanswered attempt while budget remains. A receiver that keeps sending data can keep
one attempt open longer than three seconds.

See `test_an_attempt_that_gets_no_answer_is_retried_and_the_batch_delivered` and
`test_an_export_that_never_gets_an_answer_tries_three_times_and_ends_within_10_s`.

Verified by: [test_export_retry.py](../../sdks/python/tests/test_export_retry.py)

See `_AttemptTimeoutAdapter` for the socket limits.

Verified by: [socket timeouts](../../sdks/python/src/struct_sdk/core.py)

## SDK-PY-112 — ddtrace records none of Struct's own requests and adds no headers to them

Keep Struct’s outgoing requests outside ddtrace instrumentation. Exporting spans about export
traffic would feed the exporter back into itself and could attach application trace headers.

See the test `test_real_ddtrace_traces_the_app_as_without_struct_and_none_of_structs_requests`.

Verified by: [test_ddtrace_own_requests.py](../../sdks/python/tests/test_ddtrace_own_requests.py)

## SDK-PY-113 — ddtrace's OpenTelemetry logs and metrics reach Struct only when the app asks

By default leave ddtrace-installed log and metric providers alone. Only copy their telemetry when
`copy_ddtrace_otel` opts in or the option is absent and `STRUCT_COPY_DDTRACE_OTEL` enables copying.
Detect ownership without loading an unused integration.

See the test `test_ddtrace_otel_logs_and_metrics_are_not_copied_by_default`.

Verified by: [test_full_app_mode.py](../../sdks/python/tests/test_full_app_mode.py)

## SDK-PY-114 — Native and OpenTelemetry encoder compatibility

Use native encoding for span and log exports when both the compiled module and a compatible byte
client are available. Preserve OTLP bytes and redaction semantics. Fall back to the OpenTelemetry
encoder on missing support or an encoder failure.

See the test `test_both_paths_send_the_same_request`.

Verified by: [test_native_otlp_export.py](../../sdks/python/tests/test_native_otlp_export.py)

## SDK-PY-116 — A standalone checker diagnoses version mismatches even when the SDK can't import

An old install can't contain a new diagnostic, so the checker isn't part of the wheel. It is one
standard-library file for Python 3.8 and later, published unchanged at
`python/v<CHECKER_VERSION>/struct-python-check.py` in `struct-dot-ai/agent-skills`. The Python guide
links that copy with its SHA-256. A published copy never changes, so a changed checker gets a new
`CHECKER_VERSION` and directory. It reads the installed `struct-sdk`, `struct-sdk-native` and
OpenTelemetry versions and their requirements from package metadata. Unless `--metadata-only` is
given, it imports `struct_sdk` and calls the native capability report in an isolated child
interpreter (`-I -S`) with a 60-second limit, on the checker's own import path. That path starts with
the checker's folder, so the guide has users save the checker in the application's first import
folder and start it from the application's own folder with its `PYTHONPATH` and interpreter options,
and `ready` says so; the checker never adds the working directory itself, which would
break `-I` and `-P`. It keeps only the last 64 KiB of that child's output.
On Windows it starts no child. It makes no network call and never calls `init()`.

Return exactly one verdict (`ready`, `sdk_missing`, `import_incompatible`, `native_unavailable`,
`plan_incompatible`, `permission_denied`, `no_matching_process`, `absent_traffic` or `undetermined`),
a certainty, a reason and one next step. Exit 0 only for `ready`, 1 for any other verdict and 2 for a
usage error. `ready` needs a successful import of the installed `struct_sdk` and available capture. Check
each requirement whose environment marker holds for the running interpreter, with no extra requested. A
version, requirement, marker, direct reference or metadata read that can't be evaluated gives
`undetermined`, never `ready`.
An upgrade goes through the project's dependency manager, and a permission denial never recommends
a key that reads every service.

By default, report the key only by its kind and each error only by its type, a fixed category and
the fields the checker parses itself. Show a version only when it reads as PEP 440, else as
`unreadable`. A usage error names the argument, never the value. `--include-error-text` adds each
error's text, at most 4,000 characters, which may contain file paths, names or keys. Installed
package names and versions appear as their metadata records them, so the guide asks users to
review the output before sharing it.

See `test_the_recorded_legacy_import_failure_is_confirmed_and_upgraded`,
`test_the_working_pair_is_ready`, `test_readiness_needs_the_import_and_capture_confirmed`,
`test_an_import_error_is_reported_by_category_and_its_text_only_on_request`,
`test_a_checker_saved_in_the_applications_first_import_folder_sees_its_shadows`,
`test_usage_errors_never_echo_paths_or_keys` and `test_the_docs_publish_this_files_checksum`.

Verified by: [test_python_check.py](../../sdks/python/tests/test_python_check.py)

See `VERIFIED_SDK` and `diagnose` for the verified pair and the verdicts.

Verified by: [struct-python-check.py](../../sdks/python/scripts/struct-python-check.py)
