---
covers:
  - sdks/native/native/python/struct_sdk_native/monitoring.py
  - sdks/native/native/python/struct_sdk_native/source_proof.py
  - sdks/native/native/python/struct_sdk_native/rewriter.py
  - sdks/native/native/src/monitoring.rs
  - sdks/native/native/src/masks.rs
  - sdks/native/native/src/rewrites.rs
  - sdks/native/native/src/installer*.rs
---

# Function boundaries and interior points

Use CPython monitoring for function boundaries. Interior points require proof that the source location identifies a safe instruction boundary in the running code.

## NATIVE-HOOK-1 — Stage callbacks inertly

Claim a monitoring slot and stage callbacks before enabling reads. Revalidate code identity after
staging. If another thread replaces the selected code, refuse activation and clean up staged hooks.

See the test `test_code_is_revalidated_after_hooks_are_staged`.

Verified by: [test_monitoring.py](../../sdks/native/tests/test_monitoring.py)

## NATIVE-HOOK-2 — Preserve host control flow

Entry, return and unwind must preserve the original return object or escaping exception. A contained
consumer failure must never overwrite the exception the application was handling.

See the test `test_entry_return_and_unwind_preserve_result_and_exception`.

Verified by: [test_monitoring.py](../../sdks/native/tests/test_monitoring.py)

## NATIVE-HOOK-3 — Respect removal in flight

Disable further reads on removal even if a call has already entered. Avoid a final return read after
another thread revokes capture while the application is blocked.

See the test `test_removal_while_application_call_is_running`.

Verified by: [test_monitoring.py](../../sdks/native/tests/test_monitoring.py)

## NATIVE-HOOK-4 — Remove only owned callbacks

A tool can replace callbacks during registration or cleanup. Compare ownership before rolling back
so displaced callbacks installed by a different tool survive.

See the test `test_real_audit_hook_cannot_make_rollback_erase_displaced_callback`.

Verified by: [test_monitoring.py](../../sdks/native/tests/test_monitoring.py)

## NATIVE-HOOK-5 — Require a provable instruction boundary

Refuse an interior point with `source_unverifiable` if a fused store straddles two statements. An
after-assignment point cannot safely run before a store has completed or after unrelated work.

See the test `test_a_store_fused_with_the_next_statement_on_its_line_refuses`.

Verified by: [test_source_proof.py](../../sdks/native/tests/test_source_proof.py)

## NATIVE-HOOK-6 — Cover every compiled path

A finally body can have multiple compiled copies. Locate every entry and fire once along the path
taken, whether the protected operation returned or raised.

See the test `test_a_finally_location_fires_on_the_normal_and_the_exceptional_path`.

Verified by: [test_rewriter.py](../../sdks/native/tests/test_rewriter.py)

## NATIVE-HOOK-7 — Preserve cancellation

Fire the after-await point only on successful assignment. On cancellation, skip the point and pass
through the original exception object.

See the test `test_await_cancellation_preserves_exception_object_and_skips_after`.

Verified by: [test_interior.py](../../sdks/native/tests/test_interior.py)

## NATIVE-HOOK-8 — Restore by identity

Undo a rewrite only while the installed code object is still the one the SDK owns. Equal bytecode
can belong to a later replacement by the application.

See the test `test_undo_preserves_foreign_equal_content_code`.

Verified by: [test_rewriter.py](../../sdks/native/tests/test_rewriter.py)
