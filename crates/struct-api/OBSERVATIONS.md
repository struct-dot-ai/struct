# Observations in `struct-api`

The tables describe implemented routes, their credentials and the data they read and write.

Tables are those of `struct-store`'s `0003_observations.sql`, plus `keys` and
`observation_read_grants` (`0005_keys.sql`). The PostgreSQL store reads the key a publication
checks again under its lock through its surroundings (`struct_store::Surroundings`): this
`keys` table unless the server gives another (`PgObservations::with_surroundings`).
A store may also withhold Observations for a reason of its own (`ObservationTx::withheld`, which
the PostgreSQL store asks its surroundings): an SDK's descriptor, a preview's start and a
publication then refuse while Observations are withheld. One installation's tables withhold nothing.

## Tests

`tests/observations.rs` exercises the routes. The PostgreSQL store has separate tests in
`struct-store` under `tests/observations.rs` and `tests/observation_previews.rs`.
`tests/observation_restrictions.rs` covers [the restrictions on a publisher](#restrictions-on-a-publisher)
in memory, and `struct-store`'s `tests/observation_restrictions.rs` (ignored) covers them against
PostgreSQL.
See [Reading telemetry](#reading-telemetry-verify-and-the-installation-wide-list) for the
delivery checks and the installation-wide list.

## The routes

Credentials are the contract's: `key:observations:publish` is the administrator key or an API key
with that scope; `admin` is the administrator key or a signed-in person who is an admin;
`config_reader` is a signed ingest key or an API key with `observations:read`,
each also checked against the service and environment asked for.

| Route | Credential | What it does | Reads | Writes |
|---|---|---|---|---|
| `POST /observations/validate` | key:observations:publish | Checks a SIL document with the compiler, stores nothing. An invalid document is a 200 with diagnostics | nothing | nothing |
| `POST /observations/drafts` | key:observations:publish | Compiles the draft's document, refuses structural problems, registers new definitions (reusing identical content), stores an immutable draft with advisory findings against the published state, and with the scope's archive version it was validated against (not in the answer). Creates the scope on its first draft. An API key may only add Observations or end an overlay | definitions, scopes, observations, memberships, overlays, reservations | scopes (first draft), definitions (new content), drafts |
| `GET /observations/drafts/{draft_id}` | key:observations:publish | One draft, with its publication receipt once published | drafts, scopes, publications | nothing |
| `GET /observations/drafts/{draft_id}/diff` | key:observations:publish | The draft against the current published state, a page of Observations at a time, the cursor pinned to the scope's head. A draft pinned to a review (`agentReview`, as at its publication) is refused 409 `agent_review_stale`, whoever asks, once the review no longer holds at the configuration's read: after a cursor or a limit it refuses, before a cursor the head has outrun | drafts, scopes, observations, memberships, overlays, reservations | nothing |
| `GET /observations/drafts/{draft_id}/diff/observations` | key:observations:publish | Field-level changes of chosen Observations' versions. A draft whose review no longer holds is refused as by the diff, after too many IDs | as the diff, and definitions | nothing |
| `GET /observations/history` | key:observations:publish | Publications and, on request, unpublished drafts, newest first | publications, drafts, scopes | nothing |
| `GET /observations/scopes` | key:observations:publish | Every scope, by service then environment | scopes | nothing |
| `GET /observations/scopes/{scope_id}` | key:observations:publish | One scope | scopes | nothing |
| `PUT /observations/scopes/{scope_id}/archive` | admin | Hides an empty scope from the default list, at the `expectedHeadRevision` and `expectedArchiveVersion` the caller read. It waits for a publication slot and the scope's lock as a publication does (503 `scope_archive_busy`), then checks the caller again (403 `scope_archive_forbidden`). 409 `scope_archive_conflict` when the scope has moved on, `scope_not_empty` while the baseline has an Observation, a paused one included, `scope_has_live_overlays` while an overlay or preview is live, and `scope_empty_config_not_ready` until the head's package is built; a scope never published has none to wait for. It sets `archived_at` and raises `archive_version` by one, and changes nothing else: history, packages and what SDKs are offered stay. A retry of the same archive answers with the scope and writes nothing. The archive has an audit record once it commits, even if its caller has left by then. Only the next successful publication reopens the scope; there is no separate unarchive action | scopes, observations, memberships, overlays, artifacts, outbox, keys, account sessions | scopes |
| `GET /observations/scopes/{scope_id}/observations` | key:observations:publish | A page of the scope's visible Observations, optionally with each version's definition | scopes, observations, memberships, overlays, reservations, definitions | nothing |
| `GET /observations/scopes/{scope_id}/observations/{observation_id}` | key:observations:publish | One visible Observation with each version's definition and authoring SIL | as the list | nothing |
| `GET /observations/definitions` | key:observations:publish | Stored definitions by ID | definitions | nothing |
| `POST /observations/drafts/{draft_id}/publish` | key:observations:publish | Commits a draft once: rechecks the caller, prepares every offered definition with the compiler, checks the combined configuration and the encodings' 64-bit IDs under the scope lock, writes the new state, history and build work. Refuses a draft whose scope was archived or reopened since the draft was made (409 `scope_archive_state_stale`), before preparing and again under the lock. A publication into an archived scope reopens it: in the publication's transaction, under the lock, it clears `archived_at` before recording the publication and raises `archive_version` by one after, so other drafts made while the scope was archived go stale. The answer is the same receipt, and the reopen has an audit record of its own once the publication commits. A retry returns the original receipt. An API key publishes only its own drafts, and changes or ends only overlays it published. A draft whose validation holds a review pin (`agentReview`, which a draft created for a review keeps and another writer of the store may add, [below](#restrictions-on-a-publisher)) publishes only by a person, or by the publisher restricted to its reviews that created it: after an API key's own-draft check, any other caller is refused 403 `publication_forbidden` before its receipt is looked up. It publishes only while the review holds: the scope is the incarnation the pin names (`scopeIncarnation`), its head is still the revision the draft was validated against, and the pin's deadline (`validUntil`), if it has one, is later than the store's time, checked under the lock after the configuration is read and again just before the revision is taken; otherwise 409 `agent_review_stale`. A draft whose baseline moved is refused `target_revision_stale` before the lock, first | drafts, scopes, observations, memberships, overlays, reservations, definitions, encodings, publications, keys | scopes, observations, memberships, overlays, reservations, publications, history, outbox |
| `GET /observations/scopes/{scope_id}/publications/{revision}` | key:observations:publish | A publication's receipt and whether its configuration is built | publications, artifacts, outbox | nothing |
| `POST /observations/drafts/{draft_id}/preview` | key:observations:publish | Publishes a counting copy of the draft as a temporary overlay `preview-<draftId>-<attempt>`: each changed, enabled Observation's versions keep their targets, points, captures and conditions, and every output becomes an `observation_preview` counter with literal attributes only. Beside each copy, a call counter Observation `observation_preview.<draft>.<attempt>.observation_preview.calls.<source>` (label `observation_preview.calls.<source>`) keeps the same target, point and captures without conditions and counts every call; it is left out for an Observation with `on` rules or a condition reading an argument or local no capture reads, a call counter ID past 255 characters or a call counter the compiler refuses (OBS-9). Refuses a draft whose scope was archived or reopened since it was made (409 `scope_archive_state_stale`), a second active attempt, a draft whose review no longer holds (409 `agent_review_stale`, from the draft's diff it reads), a draft with nothing to count, a copy that would leave SDKs too few metric slots, and rechecks the attempts and the slots under the scope lock | drafts, scopes, observations, memberships, overlays, reservations, definitions, then as publish | definitions (the copy's), drafts (the copy's), then as publish |
| `GET /observations/previews` | key:observations:publish | Live previews, and on request those that ended or expired in the last 5 minutes, latest deadline first, with who started each; `truncated` past the limit | overlays, scopes, drafts, publications | nothing |
| `POST /observations/previews/{preview_id}/stop` | key:observations:publish | Ends a preview early with an `endOverlay` publication; one that already ended or expired is returned with no publication | overlays, drafts, publications, then as publish | as publish |
| `GET /observations/previews/{preview_id}` | key:observations:publish | A preview's counts per output and per process, each process's calls and coverage (`counted`, `reported_zero` or `unknown`, see OBS-9), and the SDK health that says a process could not install it, final 5 minutes after it expires or ends | drafts, scopes, overlays, publications, definitions; ClickHouse `metrics_sum` and `logs` | nothing |
| `GET /observations/guide` | key:observations:publish | The SIL authoring guide, or one worked example | nothing | nothing |
| `GET /observations/scopes/{scope_id}/verify` | key:observations:publish | Live delivery check: artifact readiness, SDK health, captured telemetry, and which code each author expects | scopes, observations, memberships, definitions; ClickHouse | nothing |
| `GET /observations` | key:observations:publish | Every Observation of the installation, with delivery evidence | scopes, observations, memberships, overlays, reservations, drafts, publications; ClickHouse | nothing |
| `GET /observations/runtime/config` | config_reader | The newest built configuration for a service and environment as a `struct-config/1` descriptor, `304` when the caller holds it, or a `disabled` descriptor for a client the policy refuses or while Observations are withheld | keys, read grants, scopes, artifacts, outbox | client runtimes |
| `GET /observations/runtime/artifacts/{artifact_id}` | config_reader | The exact stored gzip bytes of a built configuration of that scope | keys, read grants, scopes, artifacts, outbox | nothing |

An indexed read such as `result[0].id` needs SDK support for `read:index-step`. For each indexed
version in the submitted document, up to 1,000 in document order, a successful validation
(`valid: true`) includes an `index_step_requires_sdk` diagnostic. Drafts append the same warnings
to `validation.findings` after any configuration problems. These warnings do not block publication
and do not indicate which SDKs are running. Publication checks the configuration again, not the
draft's saved findings.

### Work behind the routes

| Work | What it does | Reads | Writes |
|---|---|---|---|
| The artifact build | Turns each committed publication into a verified `struct-config/1` package, stores every encoding its definitions have, and moves the scope's ready pointer forward. The server runs it after each publication, and sweeps for unfinished work | outbox, publications, scopes, history, definitions | artifacts, encodings, the encoding version, scopes, outbox, history checkpoints |

## Restrictions on a publisher

A program that embeds this crate can put a limit on a publisher it vouches for
(`Publisher::restriction`, defined in `observations::restriction`). No route sets one, so the server
behaves as before. Which publishers are restricted, and where, is the embedding program's decision.

| Limit | What it does |
|---|---|
| A draft created for a review (`Observations::create_reviewed_draft`, `DraftReview`) | The draft's stored validation keeps the review's pin, `agentReview`: `{"scopeIncarnation", "validUntil", "requesterUserId"}`. These are the scope's incarnation and the earliest deadline of a live overlay (or `null`), both read in the draft's own transaction, and who asked (or `null`). A publication honours it as it honours any pin (the publish route, above) |
| Its own additions (`Restriction::OwnAdditions`) | Publishes only drafts the publisher created whose every operation adds a new Observation to the baseline. Before any lock or receipt lookup, 403 `agent_additions_only` names the first reason that applies: another creator, an overlay, dependencies or an expiry, anything but additions. A pinned draft is refused under the lock as it is for any publisher but a person (403 `publication_forbidden`). Under the scope's lock, after the receipt lookup, an ID a publication ever removed from the scope is refused 409 `observation_removed`, naming the first such ID in the draft's operations |
| Its reviews (`Restriction::Reviewed`) | Publishes only its own drafts created for a review, and a draft on a preview's overlay only through the preview: under every lock, after the caller is checked and before the receipt lookup, 403 `observation_agent_forbidden` or 422 `reserved_id`. Under the scope's lock, after the review's pin, every lifetime, membership and overlay the draft changes must have been published first by an actor of the publisher's kind, or the draft is refused 403 `observation_approval_required` (a person publishes that same draft). It also adds back no Observation a publication removed (409 `observation_removed`, naming the least such ID). The key is checked again just before the revision is taken. Its preview's start and stop create drafts for its review, and its stop publishes only while the overlay is still that preview (404 `preview_not_found`) |

`observation_approval_required` asks for "a current key that may publish Observations". The reads of
where capture began run in a savepoint with a one-second statement timeout.

## Reading telemetry: verify and the installation-wide list

Verify and preview status attach `detailCode` and `detail` from `struct.observations.health.detail`
only when the stream ID, condition key and process sequence match the active report. Details count
toward the health read limits but never establish or resolve a condition.

Verify also gives each Observation its `activationExpectation`, from the revision it checks:
`awaiting_code` when the first line of its baseline's description is `[awaiting-code]`, otherwise
`current_code`. It reads no telemetry for this, and the answer changes no status or count.

Both read ClickHouse through Struct QL in the telemetry reader's read scope (`Telemetry::scope`,
`observations::telemetry`). This server's is one installation's (`ReadScope::single` of the
configured database): no read names a share of the tables, and typed Observation records carry no
share attribute.

- **Verify** (`observations::verify`) runs query documents with Struct QL's
  engine: the health records a page at a time (raw, at most five pages of 200), then per enabled
  Observation its spans and log records (scalar: counts and the newest of each) and each declared
  metric (at most six; a metric with no samples is absent, not a failure), four Observations at a
  time. The rollup catalog is read once per check. Its store reads are due at the check's deadline
  (`store::reads_due_by`): PostgreSQL ends one still waiting or running then (`statement_timeout`),
  so a check that answers 504 leaves no statement holding a connection. A read someone cancels
  (`pg_cancel_backend`) is a failure, not a late read: the check answers at once, 500 for its own
  reads and 502 for an encodings read of its telemetry. The store knows
  the cancel by PostgreSQL's English message; under another `lc_messages` it counts as a late read.
- **The list** (`observations::listing`, `observations::delivery`) sends one
  statement per page, built from Struct QL's compiler pieces (`observation_side`, the filter
  compiler, the span predicates), and with `previews=only`
  the previews' match totals: each preview's counter
  points from its publication to five minutes after it ends, every output of every process, which
  is what a preview's status counts, with the same grace and the same reading of times in
  milliseconds (`observations::preview`).
- **Typed Observation records** use the stored encodings. The reader compares the encoding
  version before and after each read and retries if it changes. The encodings of the latest version, and the catalog read from them, are kept
  across requests (`Observations::encodings`) and read again only when the version changes. The
  telemetry routes read the same copy (`Observations::shared_encodings`, given to
  `Telemetry::with_encodings`): monitor checks, previews and charts, the query route, describe and
  the services listing read typed records too (`docs/monitors-groups-telemetry.md`, Typed
  Observation records).

How they are checked:

| Test | What it proves |
|---|---|
| `struct-store`'s `tests/observation_catalog.rs` | PostgreSQL ordering, overlays, lifetimes, filters, keyset paging and previews |
| `tests/observation_reads_scenarios.rs` | The limits, over memory with reads held, delayed or failed (`tests/reads_support`): four checks at a time, the first failure (502, or 503 busy with `Retry-After: 5`) stopping the rest; a read running at the budget's end failing its document (502) and a store read past it answering 504 before the server's limit; 501 Observations, a publication between the scope's pages (read again, no false 404) or between those of every attempt (503 `scope_changing`), 25 checked and `truncated`; baselines awaiting code told from their live status (being built, refused by the SDK, stopped, under an overlay) and from descriptions that only resemble the marker; seven declared metrics, six read; a delivering-only list over 200-entry catalog batches with the second batch's read failed or late (the page ends, its cursor resumes, every match once); the encodings kept across requests until their version changes |
| `struct-store`'s `tests/observation_reads_stores.rs` (ignored) | The same scenarios with the Observations in PostgreSQL (through PgBouncer) and every read sent to ClickHouse, a held read one ClickHouse runs until the check drops it (ClickHouse's log shows each ended, cancelled); a scope read waiting on a PostgreSQL lock (504, and PostgreSQL ends the read at the check's deadline: nothing waits once the check answered, even while the lock is held); more checks at once than the pool has connections under one held lock (every one 504, every connection back in the pool, another store read answering, all before the lock goes); 1,001 health conditions (five pages, `healthTruncated`); and typed records written for a built publication's event and span encodings, with their binding and resource rows, beside today's: the list and the verification count each once (a span of two contributions is one, an incomplete one none; other environments, services and times none), and a publication during either route's read reads again at the new version to the same answer |

## Installation behavior

- Publication rechecks the calling key under the lock, including expiry and the
  `observations:publish` scope for API keys. The server honors stored review pins
  during diff and publication. No route creates one; a program embedding the crate can
  ([Restrictions on a publisher](#restrictions-on-a-publisher)).
- The server builds packages in process and periodically retries unfinished work.
  PostgreSQL stores the payload inline with a null `blob_key` by default.
  `Observations::with_artifact_blobs` supports externally stored payloads. Downloads
  verify length and SHA-256 and return `503 configuration_unavailable` for missing or corrupt bytes.
  The consumer reads encodings directly from the store.
- Changes emit audit logs. On eligible final reads, `observation preview stop readback`
  counts processes whose counting interval started more than two minutes after the preview ended.
- Verification returns `503 telemetry_query_busy` when ClickHouse capacity is exhausted.
  Listing can return results without evidence if the evidence query fails.

| Topic | Behavior |
|---|---|
| Actor | Administrator and API keys use `{"kind":"api_key","channel":"api","credentialId":<key id>}`. API keys publish only their own drafts and control only their own overlays. |
| Errors | Messages refer to this installation. Error codes are unchanged. |
| Who rechecks the key at publication | The store's surroundings, in the publication's transaction (`Surroundings::key_permits`): by default the `keys` row of the store's schema, locked until the transaction ends; surroundings the server gives (`PgObservations::with_surroundings`) may read another table. With `PgObservations::with_keys_here(false)`, only the key checked when the request started |
| Encodings | Packages include encodings by default so SDKs can send native Observation batches. |
| An event or span of more than 121 fields | Publication refuses a definition the draft offers with 422 `too_many_fields` when an event, span or span update output has more than 121 captured fields the encoding format could otherwise express, naming the output and its field count; a span name taken from a capture counts, literal attributes don't. 121 is what the typed tables store (`encoding::MAX_FIELDS`, equal to `struct_observations::typed::MAX_FIELDS`). An output the format can't express, such as one of more than 128 attributes or with a reserved attribute name, is still published without an encoding, and a restore is not checked again. A definition published earlier with such an output loses only that output's encoding in later packages; its stored encodings stay |
| How a package is checked before it is stored | Its sizes and digests, that it decompresses to what was written, that every line is a record SDKs read, that memberships name only definitions it carries, and the record limits |
| An overlay's deadline in history and packages | Written in UTC (`Z`) |
| The approved-client policy | The standard policy (`ClientPolicy::standard`) |
| Lone surrogate escape in JSON | The JSON reader returns 422 `json_invalid` before field validation. |
| Ordering of lists by ID | Scope lists: the database's collation in PostgreSQL, code points in memory. A scope's Observation lists: code points in both |
| Authoring guide | The text in `src/observations/guide.md` determines its version. References to agent tools do not imply those tools are installed. |
| A cursor of a draft's diff or a scope's Observations | The last ID written as UTF-8, so every cursor fits |
| The largest SIL document | The request body limit, 4 MiB by default (`ApiConfig::max_body_bytes`), refuses a larger body with 413 first |
| Verify deadline | The smaller of 90 seconds and the request timeout minus one second (59 seconds by default). A running read can fail its document with 502 first. The route allows another quarter second for store reads before returning 504. |
| The list's cursor | Bound to the filters; refused with "Use the cursor returned for these filters." |
| The list's text filter `q`, with the in-memory store | Rust's lowercasing of every Unicode letter. The PostgreSQL store uses `lower()` |
| Verification errors | An unsupported query logs an error and returns 500. A metric document that fails to decode returns 502 with the Struct QL decoding error. |
| A server built without a telemetry reader | Verify answers 500; the list answers without evidence, and 503 `telemetry_unavailable` for a status that needs it |
| Preview status | Reads use the configured database in `ReadScope::single` without an account setting. |
| A preview's status on a server built without a telemetry reader | 503 `telemetry_unavailable`, as for a read that fails |
| A preview's `unavailable` entries that differ only in their code | Ordered by code too |
| The preview list's order among previews with the same deadline | The database's collation in PostgreSQL, code points in memory |
| The counting copy's SIL | Written with each object's keys sorted (the order the SIL parser gives them) |

## The configuration's identity

Every `struct-config/1` descriptor — both full (`ObservationRuntimeScope`) and disabled
(`ObservationRuntimeClientScope`) — emits `scope.scopeId` set to the installation's opaque
`installation_id` (`ApiConfig::installation_id`, defaulting to `"local"`), alongside `service`,
`environment`, and (on full descriptors) `incarnation`. The descriptor's `scope` is produced in one
function, `observations::runtime::descriptor_scope`, and `scopeId` is included in the descriptor's
weak ETag validator alongside the other scope fields.

The Python and Node SDKs in this repository read `scopeId` and accept `tenantId` as a fallback.
When both fields are present, their values must agree.
