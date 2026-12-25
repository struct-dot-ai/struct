---
covers:
  - sdks/python/src/struct_sdk/core.py
  - sdks/python/src/struct_sdk/__init__.py
  - sdks/python/src/struct_sdk/_auto.py
  - sdks/python/src/struct_sdk/_distro.py
  - sdks/python/src/struct_sdk/_fork_safe_http.py
  - sdks/python/src/struct_sdk/_observations/**
---

# Python startup and process ownership

A process can import decorated functions before it knows which worker will execute them. Separate saved configuration, active providers and the worker responsible for cleanup.

## PY-RUNTIME-1 — Separate configuration from activation

Deferred initialization stores a snapshot without installing hooks or starting workers. A preloaded
decorator must resolve the active SDK in the worker rather than retaining an inactive provider from
import time.

See the test `test_preloaded_decorators_activate_with_the_worker`.

Verified by: [test_worker_lifecycle.py](../../sdks/python/tests/test_worker_lifecycle.py)

## PY-RUNTIME-2 — Roll back partial activation

When activation is interrupted, release the providers already created by that attempt. Preserve the
host exception. A later retry must never acquire partially initialized services.

See the test `test_activation_base_exception_releases_partial_providers`.

Verified by: [test_worker_lifecycle.py](../../sdks/python/tests/test_worker_lifecycle.py)

## PY-RUNTIME-3 — Cancel deferred work on shutdown

Shutdown before activation makes a later start inert. Without this transition a delayed worker
callback could create new exporters after their owner had already closed.

See the test `test_shutdown_before_activation_cancels_start`.

Verified by: [test_worker_lifecycle.py](../../sdks/python/tests/test_worker_lifecycle.py)

## PY-RUNTIME-4 — Separate inherited export locks

Recreate process-local synchronization after a fork. A child must be able to export metrics even
when the parent’s reader held its lock at fork time.

See the test `test_a_metric_reader_forked_mid_export_can_export_again_in_the_child`.

Verified by: [test_fork_safe_http.py](../../sdks/python/tests/test_fork_safe_http.py)

## PY-RUNTIME-5 — Preserve accepted withdrawal

When rearming a forked child, keep the effect of an accepted withdrawal. Never seed the new runtime
from a snapshot whose authority has already ended.

See the test `test_an_accepted_withdrawal_survives_a_fork_so_a_rearmed_child_never_seeds_what_it_revoked`.

Verified by: [test_observation_config.py](../../sdks/python/tests/test_observation_config.py)

## PY-RUNTIME-6 — Give cleanup one owner

Create shutdown work on demand. If worker startup reports failure after the worker has actually
launched, preserve the existing owner so a retry cannot race it and close the same resources twice.

See the test `test_shutdown_worker_start_failure_after_launch_preserves_single_owner`.

Verified by: [test_worker_lifecycle.py](../../sdks/python/tests/test_worker_lifecycle.py)

## PY-RUNTIME-7 — Retain pending cleanup across retries

An initialization retry racing with shutdown cannot discard pending cleanup jobs. Resources acquired
during a partial start need a path to completion even when no configuration is active.

See the test `test_concurrent_retry_and_shutdown_never_drops_pending_cleanup_jobs`.

Verified by: [test_worker_lifecycle.py](../../sdks/python/tests/test_worker_lifecycle.py)

## PY-RUNTIME-8 — Start in the process that sends

A process that activated the SDK, through `init()` without `defer_start` or through `start()`,
must not fork workers that are expected to send. Save the configuration with a deferred `init()`
in the parent if needed (PY-RUNTIME-1), start the SDK inside each worker and shut it down before
that worker exits. The after-fork hook drops the inherited shutdown job, so in a child forked
after activation the exit hook and `struct.shutdown()` flush none of the inherited spans, logs or
metrics; a child that re-armed Observations drains only those. Flushing there would run exporters
whose locks and threads the fork left behind. Whatever the child still holds when it exits is
lost: up to one batch delay (one second) of spans and logs, and the metrics since the last
export. A worker that recycles after a few requests, or a job process that exits right after its
job, can lose everything it recorded. Zero-code launches of a forking server
(`opentelemetry-instrument gunicorn`, `celery worker` or `rq worker`) activate the SDK in the
process that forks, so every worker inherits it.

Each supported setup saves the configuration with a deferred `init()` in the parent, before it
imports decorated code, and activates the SDK in the process that does the work:

- gunicorn `--preload`: `post_fork` calls `start()` and instruments the preloaded web app
  (for example `FlaskInstrumentor.instrument_app`), because framework instrumentors replace the
  framework class and miss an app created before activation; `worker_exit` calls `shutdown()`.
  Uvicorn workers end on their stop signal before gunicorn runs that hook. The SDK sends what they
  hold on its own (SDK-PY-20).
- Celery prefork: `worker_process_init` calls `start()`; `worker_process_shutdown` calls
  `shutdown()` before the pool process leaves through `os._exit`. Celery's
  `worker_hijack_root_logger` clears the root logger's handlers when the worker starts, which
  removes the log bridge of an SDK activated earlier.
- RQ's forking worker: a `Worker` subclass whose `perform_job` calls `start()` before the job and
  `shutdown()` after it, because each job runs in a new process that leaves through `os._exit`.
  Each job pays for one activation.
- `multiprocessing` workers: the function each one runs calls `init()`. The SDK sends what they
  hold when they return (SDK-PY-20).

See the test `test_deferred_workers_capture_with_fresh_process_owned_services`.

Verified by: [test_observation_init_native.py](../../sdks/python/tests/test_observation_init_native.py)

Verified by: [after-fork hook](../../sdks/python/src/struct_sdk/core.py#_sdk_after_fork)

Verified by: Gap — No automated test runs gunicorn, Celery or RQ workers; the setups were checked live against a local receiver.

## PY-RUNTIME-9 — Start after ddtrace patches

Full-app mode reads ddtrace's patched-module list once, when it activates. An application that
starts both tracers in code must import `ddtrace.auto` or call `ddtrace.patch_all()` before the
SDK activates: before a non-deferred `init()`, or before `start()` after a deferred `init()`,
which only saves configuration. Otherwise ddtrace has patched nothing yet, the SDK instruments the same libraries, and
both tracers record the same calls: ddtrace records the OpenTelemetry framework hooks as extra
spans, and an outgoing request carries a `traceparent` and `x-datadog-*` headers that name two
different traces. Under `ddtrace-run`, ddtrace patches before application code runs.

See the test `test_ddtrace_imported_without_patching_changes_nothing`.

Verified by: [test_full_app_mode.py](../../sdks/python/tests/test_full_app_mode.py)

Verified by: [ddtrace ownership check](../../sdks/python/src/struct_sdk/_auto.py#_ddtrace_instrumented)
