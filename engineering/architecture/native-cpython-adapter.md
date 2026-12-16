---
covers:
  - sdks/native/pyproject.toml
  - sdks/native/native/pyproject.toml
  - sdks/native/native/Cargo.toml
  - sdks/native/native/build.rs
  - sdks/native/native/python/struct_sdk_native/__init__.py
  - sdks/native/native/python/struct_sdk_native/_native.pyi
  - sdks/native/native/src/cpython/**
  - sdks/native/native/src/lib.rs
  - sdks/native/native/src/adapter_test_surface.rs
  - sdks/native/native/src/host_interrupt.rs
  - sdks/native/native/src/context_native.rs
  - sdks/native/native/src/policy_native.rs
  - sdks/native/native/src/span_context.rs
  - sdks/native/native/python/struct_sdk_native/_*proof*.py
---

# CPython adapter and fallback

The adapter reads interpreter data directly. Its safety depends on the exact interpreter build, the operations executed during a read and the lifetime of borrowed objects.

## CPYTHON-1 — Fail closed on unsupported builds

The compiled adapter targets GIL-enabled CPython 3.12, 3.13 and 3.14 from 3.14.5 on supported Linux
and macOS architectures. Report unsupported capability on a free-threaded build. A pure Python
install remains usable for ordinary telemetry.

See the test `test_a_free_threaded_build_is_an_unsupported_platform`.

Verified by: [test_capability_report.py](../../sdks/native/tests/test_capability_report.py)

## CPYTHON-2 — Probe layouts before admitting reads

Resolve the version-specific layout and require verification before dereferencing private
structures. The probe itself must avoid Python execution and audit events. An unverified offset
could turn a simple field read into arbitrary memory access.

See the test `test_the_layout_check_runs_no_python_and_fires_no_audit_event`.

Verified by: [test_adapter_locals_and_identity.py](../../sdks/native/tests/test_adapter_locals_and_identity.py)

## CPYTHON-3 — Audit the complete capture path

Keep layout reads in the layout and version modules. Audit CPython calls in policy, context and
interrupt handling as well as in the value reader. A helper that checks signals or dispatches a
property getter can reenter the application in the middle of capture.

See the test `test_nothing_that_can_check_signals_or_run_getters_is_called`.

Verified by: [test_adapter_audit.py](../../sdks/native/tests/test_adapter_audit.py)

## CPYTHON-4 — Avoid observable mutations

Read inline instance storage without materializing a dictionary. Treat custom attribute lookup and
descriptors as potential application execution. A capture should leave the observed object in its
original representation.

See the test `test_a_default_instance_reads_inline_values_without_building_a_dict`.

Verified by: [test_adapter_stored_fields.py](../../sdks/native/tests/test_adapter_stored_fields.py)

## CPYTHON-5 — Refuse coercion

Require exact supported scalar representations. An integer subclass or an enum can implement its own
conversions. Reading it as a primitive would bypass the safety of the adapter interface.

See the test `test_a_subclass_or_enum_is_never_read_as_a_scalar`.

Verified by: [test_adapter_values.py](../../sdks/native/tests/test_adapter_values.py)

## CPYTHON-6 — Defer pending signals

Leave pending signals for the evaluation loop. A read must neither dispatch a handler while holding
borrowed objects nor consume an interrupt meant for the host.

See the test `test_a_tripped_signal_waits_for_the_eval_loop_and_is_not_lost`.

Verified by: [test_adapter_interruptions.py](../../sdks/native/tests/test_adapter_interruptions.py)

## CPYTHON-7 — Leave pending collection alone

Avoid operations that could run a pending garbage collection during the read. Finalizers can execute
arbitrary Python while the adapter is inspecting objects.

See the test `test_a_pending_collection_does_not_run_inside_a_read`.

Verified by: [test_adapter_interruptions.py](../../sdks/native/tests/test_adapter_interruptions.py)

## CPYTHON-8 — Contain native faults locally

Catch panics at the native boundary and convert them to silent faults. Preserve the host’s existing
panic hook for unrelated failures so the SDK does not suppress diagnostics elsewhere.

See the test `a_contained_panic_is_a_silent_value_and_any_other_reaches_the_hosts_hook`.

Verified by: [guard.rs](../../sdks/native/native/observation-core/src/guard.rs)
