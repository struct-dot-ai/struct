---
covers:
  - crates/sil-core/**
  - contracts/sil/schema/**
  - crates/struct-api/src/observations/compiler.rs
  - crates/struct-api/src/observations/definitions.rs
  - crates/struct-api/src/observations/configuration.rs
---
# SIL compilation and publication identity

## SIL-CORE-1 — Stream the array and bound each item

The document reader accepts at most 1 GiB of decoded input and 256 KiB per Observation. The material
outside the array shares another 256 KiB budget. Parse each item separately. Keep only the indexes
needed for cross-item checks as compilation advances. The memory regression uses 4,000 Observations with
four versions each and requires less than 1 MiB of additional peak allocation for that fixture,
excluding the caller's input. A late `runtime` key must preserve streaming.

See `a_mask_takes_memory_for_one_observation_not_all_of_them`.

Verified by: [memory_bound.rs](../../crates/sil-core/tests/memory_bound.rs)

## SIL-CORE-2 — Treat each callback result as provisional

A callback can receive the first compiled Observation before a later item fails. Stop delivery at the
first problem. Never publish a callback's output before the entire call succeeds. Continue checking for
errors of an earlier stage so a late parse failure can replace accumulated semantic diagnostics.

See `stops_handing_over_at_the_first_problem` and `an_earlier_stage_replaces_later_problems`.

Verified by: [compile.rs](../../crates/sil-core/src/compile.rs)

## SIL-CORE-3 — Normalize executable content before hashing

Map order, explicit defaults and equivalent quoting of read steps leave the digest unchanged. Preserve
numeric types and floating-point signs. A literal integer `1` and a floating-point `1.0` have different
identities, as do `0.0` and `-0.0`. Include runtime in identity so equivalent-looking targets cannot
reuse an artifact across runtimes.

See `key_order_and_written_defaults_dont_change_identity`,
`numeric_types_and_executable_edits_change_identity` and `the_runtime_is_part_of_identity`.

Verified by: [normalize.rs](../../crates/sil-core/src/normalize.rs)

## SIL-CORE-4 — Revalidate stored artifacts before composing them

Recompile stored definitions under their declared runtime and verify their digest. Missing or unknown
runtime metadata is invalid. An artifact relabelled from Node to Python can fail target validation
before digest comparison. Editing an event name while keeping the old digest must also fail. Rechecking
an artifact must preserve the identities already assigned to outputs.

See `stored_artifacts_are_rechecked_for_the_runtime_they_require` and
`editing_an_event_name_invalidates_the_stored_digest`.

Verified by: [publication.rs](../../crates/sil-core/tests/publication.rs)

## SIL-CORE-5 — Compare complete targets even when diagnostics abbreviate them

The publication index must distinguish two span targets whose symbols share the first 200 characters and
differ only in the suffix. A third Observation using the first target again conflicts. Compare full
values and report the path of the conflicting target while keeping the message bounded. Truncating
before comparison would reject the two distinct symbols.

See `prepared_span_targets_compare_full_strings_beyond_the_diagnostic_excerpt`.

Verified by: [publication.rs](../../crates/sil-core/tests/publication.rs)
