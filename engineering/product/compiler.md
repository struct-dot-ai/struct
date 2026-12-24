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

## SIL-CHECK-6 — Accept Rust rules only at a prepared function's boundaries

A `rust` definition names a Cargo target, a module or a type's path, and a function or method. It may
capture at `enter`, `return` and `unwind`, and a tracked operation starts at `enter` and ends at
`return` and `unwind`. Arguments are read only at `enter`, as `args['name']`, and the returned value only
at `return`, as `result`. Each may follow up to 4 named fields, such as `args['self'].config.limit`.
An `unwind` rule reads start captures and durations. Captures declare `int`, `float`, `bool` or
`string`: declare an enum as `string` to compare its variant name, and an `Option` as the type it
holds, testing `None` with `is_null`. Conditions, several captures, events, metrics, spans and span
updates follow the same rules and limits as Python and Node.

Refuse `locals`, `exception`, `args` after `enter`, a map-key step after the argument name or on
`result` (`args['job']['owner']`, `result['count']`), and the `location`, `before`, `after` and
`except` points as `unsupported_on_runtime` at the read or point. This applies inside both branches
of a conditional read, `present` and `is_null` paths, a definition's `when` and an output's `when`.
The shared read grammar answers first where it already refuses a read: a numeric index such as
`args['job'][0]` keeps `literal_string_key_required`, and a 5-step read keeps `path_limit`. Compilation checks only the rule's
shape. A prepared build must still show that each value exists with its declared type, and an accepted
rule shows neither runtime capture nor delivery. A stored Rust artifact prepares for publication,
which still refuses it as `rust_not_enrolled`.

See `checks_reads_inside_branches_conditions_and_output_conditions`, `keeps_the_shared_phase_guards`,
`a_span_update_needs_the_span_its_definition_creates` and
`accepts_enum_variant_names_as_strings_and_none_as_null`.

Verified by: [rust_profile.rs](../../crates/sil-core/src/rust_profile.rs)
Verified by: [contract_fixtures.rs](../../crates/sil-core/tests/contract_fixtures.rs#rust_capture_limits_round_trip_through_stored_artifacts)
Verified by: [compiler.rs](../../crates/struct-api/src/observations/compiler.rs#compiles_and_prepares_every_rust_capture_limits_definition)
