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
