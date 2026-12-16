---
covers:
  - sdks/native/native/python/struct_sdk_native/lifecycle.py
  - sdks/native/native/src/lifecycle.rs
  - sdks/native/native/src/fork.rs
  - sdks/native/native/src/suspension.rs
  - sdks/native/native/src/suppression.rs
  - sdks/native/native/src/spans/**
  - sdks/native/native/src/span_context.rs
  - sdks/native/native/observation-core/src/spans/**
  - sdks/python/src/struct_sdk/_observations/**
  - sdks/python/src/struct_sdk/core.py
---

# Dispatch lifetime and retirement

An activation authorizes individual reads and owns their cleanup. Starting an invocation does not grant permission to keep reading it after a stop, shutdown or fork.

## NATIVE-LIFE-1 — Pair each start with its own completion

Preserve start values per invocation through recursion, return and unwind. Looking up a pending
frame by function name alone can associate an inner return with the outer start.

See the test `test_real_paired_return_unwind_and_recursion`.

Verified by: [test_lifecycle.py](../../sdks/native/tests/test_lifecycle.py)

## NATIVE-LIFE-2 — Distinguish edits from stops

An edit can let old work drain with the original definition. A newer stop serial invalidates that
permission before preparing replacements, even if the replacement fails to bind.

See the test `test_skipped_stop_fence_applies_before_failed_preparation`.

Verified by: [test_lifecycle.py](../../sdks/native/tests/test_lifecycle.py)

## NATIVE-LIFE-3 — Commit terminal work once

A terminal consumer that commits before a concurrent stop keeps its valid outcome. Never repeat the
read or retract the committed result when stop later wins cleanup.

See the test `test_terminal_commit_survives_concurrent_stop`.

Verified by: [test_lifecycle.py](../../sdks/native/tests/test_lifecycle.py)

## NATIVE-LIFE-4 — Retain cleanup charges

Stopping a pair with active span context can require cleanup on its original thread. Keep the slot
charged until the terminal cleanup releases it without taking another captured value.

See the test `test_span_stop_retains_charged_terminal_cleanup`.

Verified by: [test_lifecycle.py](../../sdks/native/tests/test_lifecycle.py)

## NATIVE-LIFE-5 — Track actual execution

Creating a coroutine does not execute its body. Keep the invocation across suspension and resume and
complete it only at a terminal outcome. Yielding control must not end the span.

See the test `test_creating_a_coroutine_is_not_execution_and_suspension_is_not_completion`.

Verified by: [test_suspension.py](../../sdks/native/tests/test_suspension.py)

## NATIVE-LIFE-6 — Suppress recursive instrumentation

Use nested thread-local suppression during SDK work. A consumer or control notification entering
another observed function cannot start another capture cycle.

See the test `test_reentrant_consumer_and_control_notifications_do_not_capture_sdk_work`.

Verified by: [test_process_lifecycle.py](../../sdks/native/tests/test_process_lifecycle.py)

## NATIVE-LIFE-7 — Fence shutdown before new installs

Refuse new activation as soon as shutdown owns the lifecycle. An installer waiting to reserve work
must never make the runtime active again.

See the test `test_shutdown_fences_activation_before_installation_reservation`.

Verified by: [test_process_lifecycle.py](../../sdks/native/tests/test_process_lifecycle.py)

## NATIVE-LIFE-8 — Recreate worker state

A child cannot reuse the parent’s polling thread or live configuration. Start a worker-owned client
and reacquire authority before serving new observations.

See the test `test_a_forked_child_inherits_no_polling_and_no_configuration`.

Verified by: [test_observation_config.py](../../sdks/python/tests/test_observation_config.py)

## NATIVE-LIFE-9 — Keep the last verified configuration on rejection

Reject a bad update, preserve the previous verified state subject to its lifetime, and request a
full replacement. A rejected package cannot become the base of a later incremental change.

See the test `test_a_rejected_package_keeps_the_verified_state_and_asks_for_a_full_one`.

Verified by: [test_observation_config.py](../../sdks/python/tests/test_observation_config.py)

## NATIVE-LIFE-10 — Commit withdrawal before diagnostics

Apply an authenticated disabled descriptor before logging. A host handler can raise, and that
failure must never leave the withdrawn configuration in service.

See the test `test_a_withdrawal_commits_before_any_diagnostic_so_a_raising_host_handler_cannot_block_it`.

Verified by: [test_observation_config.py](../../sdks/python/tests/test_observation_config.py)
