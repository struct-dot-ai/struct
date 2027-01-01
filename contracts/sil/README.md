# sil-contracts

The shared contract for SIL observations: one set of files that the compiler,
control plane, SDK, storage and test suite all build against. It holds no product code.

SIL is the JSON language agents use to say what a running Python or Node service should observe.

## What's here

| Path | Contract | Who consumes it |
|---|---|---|
| `schema/sil-0.1.0.schema.json` | Structure of a SIL document | Agents, MCP tools, `sil-core` |
| `schema/standard-namespaces.txt` | OpenTelemetry's namespaces, which earn a `standard_name` warning | `sil-core` |
| `examples/valid/` | Documents that the current server build must accept | Server, `sil-core`, native compiler binding, measurement suite |
| `examples/compiler-only/` | Documents for the new compiler that the server's locked build cannot yet accept | `sil-core`, native compiler binding, measurement suite |
| `examples/ruby/ruby-collection-counts.json` | Ruby-only entry and produced-value count reads; their normalized form is checked separately from the frozen identity vectors | `sil-core`, native compiler binding, measurement suite |
| `examples/invalid/` | Documents that must be refused, with `cases.json` naming the stage and code | `sil-core` |
| `examples/warnings.json` | Every warning the valid examples give, and no more | `sil-core` |
| `identity/identity-vectors.json` | Runtime and definition → normalized form → content digest | `sil-core` |
| `identity/definition-artifact*.example.json` | The `sil-definition/1` artifact | `sil-core`, control plane, SDK |
| `identity/ruby-unwind.artifact.json` | A formerly accepted Ruby escaping-error artifact that the new compiler must refuse with its original identity intact | `sil-core`, native compiler binding |
| `selection/cases.json` | Which offered version each process selects, from synthetic code facts | Native runtime |
| `config/full/`, `config/changes/` | The `struct-config/1` descriptor and records an SDK receives | Control plane, SDK |
| `record/` | Telemetry that dynamic capture exports, as OTLP/JSON | SDK, storage, query, measurement suite |
| `health/` | The health records as the consumer rebuilds them (a condition's six fields, a representative ID's three, and the stream ID), as the SDK's OTel logs path also sends them, and the mapping from detailed codes to health reasons | SDK, consumer, monitors |
| `encoding/v1/`, at [`contracts/sil/encoding/v1/`](../../contracts/sil/encoding/v1/) | Compact Observation format v1: a `sil-definition/1` artifact, the encoding definition the server derives from one of its outputs, its canonical JSON and its encoding ID. `event-*`: an event output (the first three are artifacts whose only output is the event; the others name theirs in `output_id`: a paired definition's start and rule events, and an event beside a span update); `span-*`: the `span` output that creates a span, or a `span_update`, as `output_id` names; `metric-*`: the metric output `output_id` names, an instrument and its point attributes with no definition or output ID | Control plane, `crates/struct-observation-codec` |
| `field-states/states.json` | Every Observation field state: its code (in a format 2 record's state byte and a typed row's 4-bit `StatePack`), its name and whether the field still holds a value (captured and `truncated`). States are only added, and a new one reaches the consumer and the readers before any SDK sends it | `crates/struct-observation-codec`, the consumer's typed writer, the typed-read views, Struct QL; each tests its own codes against this file |
| `wire/format2/` | Compact Observation format 2 batches: their bytes, what they read back as, the OTLP logs their events rebuild to, and batches and records a receiver must refuse. Event entries name the `encoding/v1/` definitions or the built-ins in `health.json` and `health-detail.json`. Match optional detail to a condition by stream ID, condition key and process sequence. Readers that know only the original definitions refuse just the detail as `unknown_definition`. | SDK, ingest, consumer, `crates/struct-observation-codec` |

## Rules the fixtures encode

- **Three rejection stages.** `parse` covers duplicate keys and NaN, `schema` covers structure,
  and `semantic` covers everything the schema can't express. The schema is necessary but not
  sufficient: `sil-core` is the authority on `semantic` cases.
- **Descriptions are authoring metadata.** `description` sits on the observation (required) and
  on the version entry (optional), outside `definition`, so editing one creates no new definition
  ID. The limit is 1 KiB of UTF-8; the schema can only bound characters, so `sil-core` enforces bytes.
  Descriptions stay out of the SDK snapshot and telemetry.
- **Events are log records.** There is no `span_update.events`. Use `emit.event`, which carries
  the current trace and span IDs. Span status and attributes stay on the span.
- **Names.** Struct defines only `struct.capture.*` and `struct.observations.*`, and authors
  can't use `struct.*` or `otel.*`. Telemetry attributes are lowercase with dots and underscores.
  The control-plane envelope is camelCase; `sil-definition/1`, SIL itself and the refs inside
  `struct.capture.refs` are snake_case.
- **Standard names first.** `log.record.uid`, `code.function.name`, `code.file.path`,
  `code.line.number`, `exception.*`, `service.instance.id` and `deployment.environment.name` come
  from OpenTelemetry. Metric data points carry neither `struct.*` nor `code.*` attributes. An
  authored name in an OpenTelemetry namespace gets a `standard_name` warning, which never refuses a
  document: it may be used only with its standard meaning (R36).
- **Per-definition limits.** Eight reads of the running code, 32 condition operations at one
  execution point, nesting 16 deep, 32 rules, eight outputs per trigger and four links per span or
  span update. `at-the-limits` reaches each one exactly. `sil-core`'s README says how each is counted.
- **Metric conflicts.** Every metric with one name has the same instrument and unit, across enabled
  observations, across versions of one observation and within one definition. Integer and float
  values can share an instrument, as `shared-metric` does.
- **Span completion.** A span is `incomplete` if any contributor ended it incomplete, and each
  contributor's own state is in `struct.capture.refs`. Status isn't used, because an observation
  being stopped says nothing about whether the operation failed.
- **One story across files.** `record/` refs resolve to `config/`: revision 104 is the full package
  and 105 applies the changes package. `event` and `span-complete` are the same call, where
  `result['total']` was missing, so both omit `query.total` and say why in `field_states`.
- **Literal reads.** `{"literal": <value>}` takes a string, number or boolean matching the capture's
  declared type exactly, and never `null`: `1.0` doesn't fit `int`, and `1` doesn't fit `float`.
- **Numbers keep their type.** Anywhere in a definition, `1`, `1.0` and `-0.0` have different
  identities. `-0` with no fraction is the integer `0`. Integers must fit in signed 64 bits, and
  a number too large for a double is refused.
- **Encoding identity.** An encoding definition's ID is the SHA-256 of its canonical JSON: keys
  sorted, no whitespace, non-ASCII written as UTF-8, and numbers as Python's `json.dumps` writes
  them, so a float keeps a fraction or exponent (`2.0`, `1e-07`). Every event, `span`,
  `span_update` and metric output version 1 can express has an encoding.
  Event encodings extend beyond point definitions whose sole
  output is an event. `fields` and `static` follow
  the artifact's attribute order.
  The vectors' `def_` and `out_` IDs are from one real compilation and are then fixed.
- **Span encodings.** Exactly the keys `version`, `kind` (`span`), `definition_id`, `output_id`,
  `span_kind`, `span_name`, `fields` and `static`. The creator has its kind and
  `{"literal": <span.name>}`; an update has `span_kind: null` and a `span_name` of `null`,
  `{"literal": ...}` or `{"field": "struct.span.name"}`. In the field form, `fields` starts with
  `{"name": "struct.span.name", "type": "string"}`, which carries the name and is never an
  attribute. Parents, links, link attributes, status and an update's `target` are not encoded.
- **Paths.** A read has at most four steps after its root. Under `args`, `locals` and `start`, the
  first step names the binding and doesn't count. Python and Node allow zero-based positions such
  as `result[0].id` or `args['rows'][1]`. Each position counts as one step. Write decimal digits
  from `0` to `2147483647` without leading zeros, signs, spaces, slices or expressions. `[0]` saves
  as `["index", 0]`, distinct from the key `['0']` (`["key", "0"]`). Python reads only exact
  built-in lists and tuples. The compiler accepts Node reads, but Node runtime support for arrays
  and typed arrays is pending. Use only SDKs advertising `read:index-step`. An absent slot is missing. A
  position never calls application code or searches inherited properties.
  Definitions using a position declare `requirements.capabilities: ["read:index-step"]`.
  Other definitions omit this field. Older clients can receive the same package but cannot
  install the indexed definition.
- **Publication revision.** In a ref, this is the config revision the process had installed when it
  recorded the output, so one process cites one revision at any moment.
- **Span conflicts.** Two observations can't both create a span on one target. An overlay that needs
  a different span on that target overrides the existing observation instead of adding a second.
- **The runtime is part of identity.** A document's `runtime` is `python`, `node`, `ruby`, `go` or `rust`, and it sits in
  the normalized form beside the language version, so the same definition for two runtimes has two
  digests. Each vector names its runtime. `node-functions` is the Node example: a static and an
  instance method of one name (`Planner.plan`, `Planner.prototype.plan`), a nested function, an
  object-literal function and `args['this']`. The `node_*` and `python_node_module` cases are what
  each runtime refuses (`unsupported_on_runtime`), and `unknown_runtime` is a schema refusal.
  [`ruby-boundary-events`](examples/compiler-only/ruby-boundary-events.json) gives one proved Ruby
  target with separate method-entry and produced-value definitions. Its fingerprints stay in
  the normalized definition and its digest. The former Ruby escaping-error definition is now a
  [refusal example](examples/invalid/ruby_unwind.json). Its frozen digest still identifies the
  [legacy stored artifact](identity/ruby-unwind.artifact.json), which must be refused, not rewritten.
  [`ruby-collection-counts`](examples/ruby/ruby-collection-counts.json) shows `int` reads of
  `args['items'].count` and `result.count`. The final step uses the existing `["stored", "count"]`
  path encoding but asks Ruby for an exact Array or Hash item count, not a method call. The
  existing Python and Node vectors and path meanings remain unchanged.
  [`go-prepared-entry`](examples/compiler-only/go-prepared-entry.json) pins two offered
  entry definitions and the server's counting-copy shape.
  These examples do not prove that a loaded Go program binds or delivers.
  [`rust-preview-entry`](examples/compiler-only/rust-preview-entry.json) pins one named Rust
  entry argument and its event. The target includes the Cargo target, module and function, not
  a build fingerprint.
- **Identity of equivalent spellings.** `query-result` omits `severity` and
  `event-severities/query.count.result.info` writes `"info"`, so they share one digest.

## Check the fixtures

```bash
uv run --no-project --python 3.12 --with 'jsonschema==4.21.1' python contracts/sil/check_contracts.py
```

This checks that the fixtures are valid and agree with each other, and recomputes every digest
from its normalized form. It doesn't run an implementation.
A separate correctness suite checks that they
still say what was approved. Future `sil-core` and native-runtime tests must verify `semantic`
rejection, normalization and version selection against these files. `selection/cases.json` covers
only what synthetic facts can show. `source_required`, `source_code_mismatch`, `span_conflict` and
`install_failed` need real loaded code, so the native runtime's own tests must cover them.

## Provenance and limits

The examples, negative cases and normalization started from design Session B's reference
fixtures. Identity digests come from that Python reference normalizer, extended here to literal
and nested reads, so `sil-core` must reproduce them byte for byte; a difference needs a deliberate
change to the vectors and a new `normalization_version`. Config and record files are illustrative
scenarios, not measurements. The generator isn't kept: edit fixtures directly and run the checker.
`definition_id` and `output_id` values are opaque: Struct assigns them, and they aren't derived
from the digest.
