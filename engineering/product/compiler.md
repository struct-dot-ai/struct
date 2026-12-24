---
covers:
  - docs/observability/observations/sil-reference.mdx
  - crates/sil-core/**
  - contracts/sil/schema/**
  - crates/struct-api/src/observations/compiler.rs
  - crates/struct-api/src/observations/guide*
---
# Authoring SIL definitions

A SIL document specifies which code to observe and what to emit. The
[authoring guide](../../crates/struct-api/src/observations/guide.md) gives complete examples. These
rules distinguish a document the compiler accepts from one that merely has the right shape.

## SIL-CHECK-1 — Report the earliest failing stage

Parsing catches malformed JSON, duplicate keys and non-JSON numbers. Schema validation checks structure.
Compilation adds semantic checks. Return diagnostics from the earliest stage with errors, even when a
problem appears near the end of the input. For example, `observations: 5` is a schema failure, while a
well-formed event named `struct.reserved` reaches the semantic stage and fails at the event name.

See `checking_and_compiling_agree_on_parse_and_schema_failures` and
`schema_validation_stops_before_the_compilers_name_checks`.

Verified by: [contract_fixtures.rs](../../crates/sil-core/tests/contract_fixtures.rs)

## SIL-056 — Offer at most four versions per Observation

An Observation has a stable ID and an ordered list of candidates. A fifth version fails compilation even
when it repeats an earlier definition. The description of the Observation and each optional version
description have separate limits of 1,024 UTF-8 bytes. A string of 512 two-byte characters fits exactly.
One more ASCII character exceeds the limit.

See `enforces_the_version_limit` and `enforces_the_description_limit_in_bytes_on_both_levels`.

Verified by: [semantic.rs](../../crates/sil-core/src/semantic.rs)

## SIL-CHECK-2 — Read values only where they exist

A rule may read `result['total']` at `return`. At `enter` no result exists, and at `unwind` execution
escaped without returning one. Reading `exception.type` on a normal return is equally invalid. Check
every branch of a conditional read, even a branch the author expects never to run.

In Python and Node, a position such as `[0]` counts as one path step and is distinct from
the key `['0']`. Preserve it as an integer in the saved read and require `read:index-step`
even when only a condition uses the position. Older SDKs can skip the affected Observation
without losing other Observations in the same package.

See `each_root_is_available_only_where_it_exists` and `checks_every_branch_of_a_conditional_read`.

Verified by: [semantic.rs](../../crates/sil-core/src/semantic.rs)

## SIL-CHECK-3 — Validate each target against the declared runtime

Python uses a dotted module path. Node uses a package and source file within that package. A Node rule
may capture arguments on entry or the result on return. An interior line or local variable that a Python
rule could read must produce `unsupported_on_runtime` under Node. Moving the runtime declaration after
the list of Observations must preserve those checks.

See `each_runtime_refuses_the_others_module_names` and `node_refuses_interior_points_and_locals`.

Verified by: [semantic.rs](../../crates/sil-core/src/semantic.rs)

## SIL-CHECK-4 — Bound the work a trigger can request

A definition can read at most eight distinct pairs of execution point and input. Reusing an input at the
same point counts once. Reading it at another point costs another slot. A previously captured start
value needs no new read of the running code. Count condition operations along the costliest path at a
point, with a ceiling of 32, so a cheap common case cannot hide an expensive branch.

See `counts_distinct_reads_of_the_running_code_per_point` and
`counts_condition_operations_on_the_costliest_path_at_each_point`.

Verified by: [semantic.rs](../../crates/sil-core/src/semantic.rs)

## SIL-CHECK-5 — Detect incompatible outputs across definitions

Two metrics using one name must agree on instrument and unit, even when one comes from a single point
and another from a rule inside a tracked operation. Keep the diagnostic on the conflicting field.
Reporting the name alone leaves the author guessing which candidate to repair.

See `prepared_metrics_compare_full_names_and_units_with_the_original_diagnostic_paths`.

Verified by: [publication.rs](../../crates/sil-core/tests/publication.rs)
