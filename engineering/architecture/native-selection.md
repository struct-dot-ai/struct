---
covers:
  - contracts/sil/examples/**
  - contracts/sil/check_contracts.py
  - sdks/native/native/src/discovery*.rs
  - sdks/native/native/src/installer*.rs
  - sdks/native/native/src/cpython/targets.rs
  - sdks/native/native/src/cpython/watch.rs
  - sdks/native/native/src/sil.rs
  - sdks/native/native/src/plan_lowering.rs
  - sdks/native/native/src/boundary_plan.rs
  - sdks/native/native/observation-core/src/selection.rs
  - sdks/native/native/observation-core/src/plan_lowering.rs
  - sdks/native/native/observation-core/src/boundary_plan.rs
  - sdks/native/native/python/struct_sdk_native/plans.py
  - sdks/native/native/python/struct_sdk_native/sil.py
  - contracts/sil/selection/**
  - contracts/sil/identity/**
  - crates/sil-core/src/**
---

# Structural selection and boundary plans

The SDK consumes verified SIL definitions. Discovery determines which offered version fits this process. Lowering turns that version into a plan whose callbacks need no source parsing or target discovery.

## NATIVE-PLAN-1 — Preserve compiler identity

Use the shared compiler and include the intended runtime when validating identity. The same text
targeting two runtimes need not bind to the same operation. Compare results with the published
identity vectors. Check the [shared examples](../../contracts/sil/README.md) against the native
binding too. Valid examples must compile, and invalid examples must fail at the specified stage
with the expected diagnostic code.

See `test_every_identity_vector_is_reproduced`, `test_every_valid_example_is_accepted` and
`test_every_invalid_case_is_refused_with_its_stage_and_code`.

Verified by: [test_sil_compiled.py](../../sdks/native/tests/test_sil_compiled.py)

## NATIVE-PLAN-2 — Inspect only loaded targets

Walk already loaded modules and inspect stored functions and classes without importing modules,
executing attribute hooks or firing audit events. Leave a missing module pending so later imports
can make it available.

See the test `test_no_python_runs_and_no_audit_event_fires_during_a_pass`.

Verified by: [test_adapter_targets.py](../../sdks/native/tests/test_adapter_targets.py)

## NATIVE-PLAN-3 — Respect version order

Choose the first offered version whose required names and target structure bind. Avoid evaluating
lower-priority alternatives once a version succeeds. Different workers may legitimately run
different revisions of a function.

See the test `test_the_first_version_that_binds_wins_and_lower_ones_are_not_considered`.

Verified by: [test_selection.py](../../sdks/native/tests/test_selection.py)

## NATIVE-PLAN-4 — Invalidate changed code

Replacing the code object can change the usable parameters even when the target name and function
object are unchanged. Watch those dependencies and reconsider the affected target after replacement.

See the test `test_code_object_replaced`.

Verified by: [test_target_watch.py](../../sdks/native/tests/test_target_watch.py)

## NATIVE-PLAN-5 — Recover from lost invalidations

Bound pending watcher state. When the orphan limit prevents tracking an individual change, count the
loss and schedule every target for inspection. Missing an invalidation silently would let stale work
continue.

See the test `test_past_the_orphan_cap_a_pending_change_is_dropped_counted_and_every_target_owed_a_look`.

Verified by: [test_target_watch.py](../../sdks/native/tests/test_target_watch.py)

## NATIVE-PLAN-6 — Keep host exceptions distinct

An unsupported target can refuse one candidate. Preserve an interrupt raised by the host during a
proof and propagate it after selection instead of recording an ordinary mismatch.

See the test `test_what_the_host_raises_in_a_proof_reaches_the_host`.

Verified by: [test_selection.py](../../sdks/native/tests/test_selection.py)

## NATIVE-PLAN-7 — Limit expression and dependency depth separately

Validate syntax depth and chains of referenced fields independently. Shallow expressions can still
create deep evaluation through references. Reject chains beyond the supported depth of 16 before
installing callbacks.

See the test `test_field_dependency_limit_is_separate_from_syntax_depth`.

Verified by: [test_plan_lowering.py](../../sdks/native/tests/test_plan_lowering.py)

## NATIVE-PLAN-8 — Evaluate only the selected branch

Lower a conditional into a lazy read. A false guard selects the alternative. An unavailable guard
selects neither, avoiding both unnecessary reads and invented results.

See the test `test_conditional_read_uses_only_selected_branch_and_unavailable_is_not_false`.

Verified by: [test_plan_lowering.py](../../sdks/native/tests/test_plan_lowering.py)

## NATIVE-PLAN-9 — Decide each action separately

Keep required inputs and measurement constraints per output. A negative measurement can be valid for
a gauge while invalid for a counter. Keep available optional attributes on the accepted output.

See the test `test_independent_actions_keep_optional_attributes_and_refuse_bad_measurements`.

Verified by: [test_plan_lowering.py](../../sdks/native/tests/test_plan_lowering.py)
