# Engineering rules

Use `product/` for behavior a user can observe and `architecture/` for constraints the implementation must preserve. Link to the relevant guide for setup and examples. Keep the reason for a constraint beside it, especially when the obvious alternative would break a guarantee.

## Find the affected pages

Run these commands from the repository root with Python 3.11 or newer. They use only the standard library.

```sh
python3 -I .github/reviewer/mapper.py map --root . -- crates/struct-server/src/ingest.rs README.md
python3 -I .github/reviewer/mapper.py check --root .
python3 -B -m unittest discover -s .github/reviewer -p test_mapper.py
```

The first command prints JSON. One file can affect several pages. An empty list means no page maps that path. Investigate whether the change exposes a documentation gap. A matching path alone cannot establish which rules apply or whether the tests exercise them.

For automated review, load [the mapper](../.github/reviewer/mapper.py) from the **trusted base commit** and call `map_changes(base_root, paths)` on a separate snapshot of that same commit. Supply repository-relative filenames from the three-dot diff, including both names of a rename. The mapper reads only the base pages. It matches `covers:` patterns and exact paths from relative links outside `engineering/`, including `Verified by:` and supplemental links. It never opens a changed file to map its name. Removing a citation or pattern in the proposal cannot hide an existing match. Always read changed documentation separately, including new pages.

Call `check(root)` on a clean candidate tree to validate its pages. It raises `ValueError` on invalid documentation and the CLI exits nonzero. Run this check separately from trusted review. Neither operation imports the code cited by a page.

## Mapping inventory

This table identifies where to look. A change to a cited test selects every page that links it. Use `covers:` for other related files, including new files in a mapped directory. Add mappings alongside the corresponding files and leave out components absent from that revision.

| Area | Source paths to examine | What to document |
| --- | --- | --- |
| SDK | `sdks/python/`, `sdks/node/`, `sdks/native/` | Reuse the instrumentation guides. Separate language-specific behavior from shared capture, delivery and shutdown guarantees. |
| CLI | `cli/`, `contracts/cli/`, `crates/struct-api/contract/` | Reuse the CLI reference for command syntax. Map client behavior when the client is present. The server's role parser in `crates/struct-server/src/cli.rs` belongs to the server. |
| Compiler | `crates/sil-core/`, `contracts/sil/`, `crates/struct-api/src/observations/compiler.rs` | Link the SIL guide. Describe validation order, diagnostics, bounded compilation and publication identity. |
| Ingestion | `crates/struct-ingest/`, `crates/struct-server/src/ingest.rs` | Connect protocol responses to admission, size checks, queue limits and delivery failures. |
| Storage | `crates/struct-store/`, `crates/struct-telemetry/`, `crates/struct-ql/` | Consolidate migration, isolation and query constraints. Link operational backup instructions. |
| Observations | `crates/struct-api/src/observations/`, `crates/struct-observation-codec/`, `crates/struct-observations/` | Trace publication through runtime configuration, encoding and consumption. Cross-link compiler and SDK rules where they share a format. |
| Monitors | `crates/struct-monitors*/`, `crates/struct-monitor-evaluator/`, `crates/struct-evaluator/`, `crates/struct-alerts/`, `crates/struct-notify/` | Connect monitor configuration to evaluation, state transitions and notification delivery. |
| Server | `crates/struct-server/`, `crates/struct-api/`, `crates/struct-supervisor/`, `crates/struct-credentials/`, `crates/struct-mcp/` | Reuse the [operator quick start](../docs/self-hosting/quick-start.md). Explain role boundaries, authorization, readiness and shutdown. |

## Write a page

Put one Markdown file directly in `engineering/product/` or `engineering/architecture/`. For example, a rule about validating an artifact could read as follows.

```md
---
covers:
  - crates/sil-core/src/**
  - crates/sil-core/tests/publication.rs
---
# Compiled definitions

## ARTIFACT-1 — Reject a modified definition

Changing an event name without updating the stored digest must cause both compilation and preparation to reject the artifact.

Verified by: [digest test](../../crates/sil-core/tests/publication.rs#editing_an_event_name_invalidates_the_stored_digest)
```

- Use the exact front matter above with one or more unquoted paths, two spaces before each dash and no extra keys. Every pattern must match a file. Use `/` from the repository root, without a leading slash. Matching is case-sensitive. Within one segment `*` matches any number of characters and `?` matches one. A whole `**` segment spans zero or more directories. End a directory pattern with `/**` to include files at every depth.
- Guide patterns and changed paths match either `docs/` or `external-docs/` with the same suffix. Relative Markdown links must resolve exactly as written in the candidate tree. The checker skips symlinks, Git metadata, build targets, virtual environments and dependency directories.
- Give every level-two heading a unique, stable uppercase ID ending in a hyphen and an integer, an em dash and a title. Describe the behavior before citing evidence. Reuse the ID when moving a rule.
- Use one `Verified by:` line per citation. Link a test or implementation file. A fragment names a declaration, for example `#submit`, or a quoted JavaScript test name with spaces encoded as `%20`. For a whole file, omit the fragment. Use `Verified by: Gap — No test simulates a receiver closing during flush.` when evidence is missing. State the actual gap.
- To name tests beside a whole-file link, start a paragraph with “See `test_name`” or “See the test `test_name`”. The checker looks for every backticked name in that paragraph in the source and test files linked by the same rule. Use the declared title for a parameterized JavaScript test, including placeholders such as `%s`. Start a new paragraph for other code examples.
- Use single-line inline Markdown links relative to the page. For another rule, link the complete heading slug, for example `[ARTIFACT-1](../architecture/artifacts.md#artifact-1--reject-a-modified-definition)` if that page exists. The checker also recognizes the ID as a short rule reference. It skips fenced examples and does not fetch external URLs.

The checker recognizes common declaration forms in Rust, Python, Ruby, JavaScript, TypeScript and shell. A reviewer still needs to read the assertions and evaluate their relevance. Follow the [verification guide](../.github/VERIFYING.md) to show what the changed code does.
