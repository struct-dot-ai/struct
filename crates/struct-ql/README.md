# Struct QL

`struct-ql` parses query and monitor documents, plans ClickHouse reads and evaluates the
answers. It does no I/O. The caller supplies the evaluation time, data scope and parser,
and executes each requested read.

Use `ReadScope::single` with the installation's ClickHouse database. There is no default
scope. Pass the same cursor owner on every page of a query.

- For queries, parse a `QueryDoc`, construct a `QueryRun` and call `start`. Answer each
  request with `resume` until the run returns a result or refusal.
- For monitors, start an `Evaluation` and answer each read with `resume`. A refusal is
  not a decision about whether a threshold was breached.

[`tests/installation.rs`](tests/installation.rs) drives both protocols with in-memory
answers, including rollups, paging and failed reads. Run it and the unit tests from
the project root with `cargo test --locked -p struct-ql`.

The handwritten parsers for [filters](src/filter.rs), [HAVING expressions](src/having.rs)
and [trace operators](src/trace.rs) return the public types in [parse](src/parse.rs).
Change the Rust sources directly and include examples of valid input, rejected input
and the position of each error. Positions count Unicode characters.

To measure parsing locally, run
`cargo run --locked --release -p struct-ql --example parser_measure`.
The example reports median and 95th percentile times in nanoseconds and calls per
second. It includes uncached calls, a warmed result cache, a 120-term filter and
four workers sharing one parser. Compare builds on the same machine with the same
inputs. These numbers measure parsing and result disposal, excluding database work.
