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

A Python or Node rule may read `result['total']` at `return`. At `enter` no result exists, and at
`unwind` execution escaped without returning one. Go uses `unwind` for a designated error return,
which can still have a result. Reading `exception.type` on a normal return is invalid. Check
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

## SIL-CHECK-6 — Validate prepared Go function boundaries

At entry a Go definition can read up to two named arguments. At `return` (success) or `unwind`
(designated error return, not a panic) it must read one scalar from `result` or a tuple position
such as `result['0']`. Use unsigned decimal indices within 32 bits, without leading zeroes. Only
direct `int`, `float`, `bool` and `string` reads qualify. Conditions can combine comparisons with
`and`, `or` and `not`. Compare a capture with a literal of its exact type, order only numbers and
limit each string literal to 4,096 UTF-8 bytes.

An entry event can carry up to two captured attributes. A completion event carries one result
attribute. Before hashing, the compiler adds `observation.go.completion` with `return` or
`error_return` and refuses a conflicting value. A server-generated event preview counts matches
instead of emitting either attribute. Compilation does not authorize publication or prove that
a running program can supply the requested values.

Instead of an event, a completion can emit one `counter`, `up_down_counter`, `gauge` or
`histogram`. Its value must reference the numeric result. Labels must be literal strings.
Put conditions on the point, not on the metric. The name `observation_preview` and label
prefix `observation_preview.` are reserved regardless of case. A counting copy uses the
exact reserved counter with value `1`, unit `{match}` and three labels identifying the
preview, Observation and original output (`/emit/event` or `/emit/metrics/0`).

A paired definition starts a span at `enter` with one named argument and ends it at
`return` or `unwind`. The parent is `root` or `current`. The span can carry one attribute
from that argument. At most one terminal rule can add one scalar result attribute to the
span this call created (`target: observation`), never to the current span. Neither action
can add links, and an update cannot change the span's name or status. Each condition can
use only the capture at its own point.

A paired preview counts `/emit/span` and, if present, `/on/0/emit/span_update`. The counters
must identify the same preview and Observation. A counting copy cannot also emit a span or update.

Verified by: [go.rs](../../crates/sil-core/tests/go.rs)
