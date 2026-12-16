---
covers:
  - sdks/native/native/capture-core/**
  - sdks/native/native/ruby-ext/src/access.rs
  - sdks/native/native/src/cpython/**
---

# Bounded value capture

A runtime adapter supplies borrowed access to a live value. The capture core can ask for a bounded projection and return an owned value or a precise reason why that projection was unavailable.

## CAPTURE-1 — Read without dispatch

The adapter interface must permit lookup without invoking application equality, hashing, getters or
conversions. An unrecognized dictionary key prevents proof of absence. Return `blocked_read` if
there is no exact match rather than testing that key against the requested name.

See the test `a_custom_key_blocks_absence_but_never_gets_compared`.

Verified by: [reads.rs](../../sdks/native/native/capture-core/tests/capture/reads.rs)

## CAPTURE-2 — Own every saved value

Store the selected scalar or its read state before leaving the callback. A terminal expression
reading a saved start slot must neither revisit the application object nor hold a reference that
prolongs its lifetime.

See the test `start_slots_replay_the_saved_value_or_its_state_without_touching_the_application`.

Verified by: [reads.rs](../../sdks/native/native/capture-core/tests/capture/reads.rs)

## CAPTURE-3 — Keep comparisons exact

Preserve integer precision when evaluating comparisons. Routing two large integers through a
floating-point representation can make distinct values compare equal and admit the wrong action.

See the test `large_ints_compare_exactly_instead_of_through_a_float`.

Verified by: [conditions.rs](../../sdks/native/native/capture-core/tests/capture/conditions.rs)

## CAPTURE-4 — Preserve unavailable conditions

Evaluate operands in order and stop when an operand makes the result unavailable. A later operand
cannot rescue it. Distinguish this from an ordinary false result so missing data does not trigger a
fallback branch.

See the test `a_later_operand_cannot_rescue_an_unavailable_one`.

Verified by: [conditions.rs](../../sdks/native/native/capture-core/tests/capture/conditions.rs)

## CAPTURE-5 — Suppress only dependent outputs

Skip a measurement that needs a missing value. Do not substitute zero or discard an independent
output that still has all its required values.

See the test `a_missing_total_skips_only_the_measurement_that_depends_on_it`.

Verified by: [outputs.rs](../../sdks/native/native/capture-core/tests/capture/outputs.rs)

## CAPTURE-6 — Reserve before reading

Reserve both entry count and bytes for unfinished work as a unit. The default tracking budget is
1,000 entries and 4 MiB. A refusal before admission must leave capacity unchanged and avoid
unnecessary application reads.

See the test `a_refused_start_is_refused_before_reads_and_costs_nothing`.

Verified by: [tracking.rs](../../sdks/native/native/capture-core/tests/capture/tracking.rs)

## CAPTURE-7 — Account for retained data

Charge saved values when the reservation commits. If the values exceed the allowance, release the
slot. A sequence of rejected starts must never exhaust the tracker.

See the test `saved_values_are_charged_at_commit_and_refusal_frees_the_slot`.

Verified by: [tracking.rs](../../sdks/native/native/capture-core/tests/capture/tracking.rs)
