---
covers:
  - docs/observability/observations/overview.mdx
  - crates/struct-api/OBSERVATIONS.md
  - crates/struct-api/src/observations/**
  - crates/struct-api/src/routes/observations*.rs
  - crates/struct-api/tests/observation*.rs
  - crates/struct-api/tests/typed_reads.rs
  - crates/struct-store/src/observation*.rs
  - crates/struct-store/tests/observation*.rs
  - crates/struct-store/migrations/*observation*.sql
  - crates/struct-server/src/observations.rs
---
# Publishing Observations

A draft of [compiled definitions](compiler.md) proposes changes to the configuration for a service and
environment. Publication records the change. An SDK can pick up the revision once the server has built
its runtime package.

## OBS-1 — Limit what a publishing key can change

A key with `observations:publish` can publish a draft of its own additions. Copying the same additions
into a draft owned by an administrator changes who can publish it. Using the key to publish that draft
returns 403 with `api_key_observation_draft_not_permitted`.

See `an_api_key_publishes_only_its_own_additions`.

Verified by: [observations.rs](../../crates/struct-api/tests/observations.rs)

## OBS-2 — Reject a stale target before applying changes

When two drafts start from the same revision, publishing one can invalidate the other. A stale target
gets 409 with `target_revision_stale`. Review the new state before preparing another change. Revoking
the publisher's key after drafting also prevents publication (`publication_forbidden`).

See `a_stale_draft_is_refused_and_a_revoked_key_cannot_publish`.

Verified by: [observations.rs](../../crates/struct-store/tests/observations.rs)

## OBS-3 — Restart a diff when its comparison changes

The draft diff compares proposed changes with published state. Even a publication that only changes a
description can invalidate the next page. On 409 `cursor_stale`, discard the old pages and read again
from the beginning to avoid combining two comparisons.

See `a_draft_diff_pages_against_the_published_state_and_its_cursor_goes_stale`.

Verified by: [observations.rs](../../crates/struct-store/tests/observations.rs)

## OBS-4 — Retry a publication without advancing twice

After creating a draft at `POST /api/observations/drafts`, publish it at
`POST /api/observations/drafts/{id}/publish`. If the response is lost, repeating the publish returns the
same receipt, including `publicationRevision`. Delivery can still be `preparing` after the receipt
arrives. Look for `ready` before expecting the new package.

See `a_published_observation_reaches_an_sdk_and_the_consumer`.

Verified by: [observations.rs](../../crates/struct-api/tests/observations.rs)

## OBS-12 — Archive only a scope that offers nothing

The administrator key or a person with the admin role can archive a scope with
`PUT /api/observations/scopes/{scope_id}/archive`, at the head revision and archive version they read.
A baseline Observation, even a paused one, a live overlay or a configuration still being built refuses
it with 409. The scope leaves the default list. Its ID, its history and what SDKs download do not
change. There is no separate undo: the next successful publication reopens the scope, and drafts made
before it was archived or reopened are refused with `scope_archive_state_stale`.

See `an_archived_scope_leaves_the_list_and_its_sdk_reads_on_until_a_publication_reopens_it`,
`a_live_overlay_keeps_an_empty_scope_from_being_archived_until_it_ends_or_expires` and
`an_archive_takes_the_administrator_key_and_the_scope_as_it_was_read`.

Verified by: [observations.rs](../../crates/struct-api/tests/observations.rs)

## OBS-5 — Reserve preview capacity against the combined configuration

A preview shares the SDK's encoding slots with published definitions and other previews. For example,
with 987 of 989 metric slots in use, two simultaneous previews that each need two more cannot both
start. One succeeds and the other gets `preview_capacity`. Racing requests for the same draft can start
only one preview.

See `previews_are_admitted_up_to_the_sdk_s_slots_even_when_they_race` and
`starts_racing_for_one_draft_start_one_preview`.

Verified by: [observation_previews.rs](../../crates/struct-store/tests/observation_previews.rs)

## OBS-6 — End an overlay with a new revision

A temporary overlay can add a second version alongside a baseline. Ending the overlay releases its
reservation and publishes the single baseline version again. In a fresh scope the three states have
revisions 1, 2 and 3. Clients that saw revision 2 can therefore discover the removal by advancing.

See `an_overlay_is_published_built_and_ended`.

Verified by: [observations.rs](../../crates/struct-store/tests/observations.rs)

## OBS-7 — Preserve entries with identical timestamps

History can include several changes at the same instant. Page through ties by descending entry ID so a
boundary in the middle of that instant neither skips nor repeats an entry.

See `history_pages_entries_of_one_instant_by_their_ids`.

Verified by: [observations.rs](../../crates/struct-api/tests/observations.rs)

## OBS-8 — Distinguish an empty configuration from a disabled client

Polling for a pair with no publication can return a `full` descriptor for an empty configuration. An
unapproved client gets `disabled` with reason `client_not_approved`. Both responses use HTTP 200 and
carry the same installation `scopeId` that a later published configuration will use. Inspect the
descriptor kind before trying to fetch a package.

`struct-sdk-rust` identifies the `rust` runtime but is not approved by the standard policy.
If a program embedding the API supplies a rule for that client, versions follow SemVer, as for
Node. For example, `1.0.0` is a release and `0.0.0-dev.12` requires private-build approval.
Python's `0.dev12` and the abbreviated `1.0` are not valid Rust client versions.

Before upgrading, check any explicit Rust rule. Its minimum, maximum, blocked versions and
native module minimum previously used Python version syntax. Write each as a complete SemVer
version, for example `2.0.0` instead of `2.0`. If any restriction is invalid, the whole Rust
rule denies delivery, including private builds, until corrected. Configuration returns
`disabled` and artifact downloads return HTTP 403, both with `client_not_approved`.

See `runtime_descriptors_emit_the_configured_installation_scope_id`,
`recognizing_the_rust_runtime_does_not_approve_the_client`, `an_explicit_rust_rule_uses_semver`,
`an_invalid_rust_rule_withholds_configuration_and_downloads` and
`only_approved_rust_polls_record_a_runtime_and_a_failed_write_is_retried`.

Verified by: [observations.rs](../../crates/struct-api/tests/observations.rs)
Verified by: [runtime.rs](../../crates/struct-api/src/observations/runtime.rs)
Verified by: [observation_surroundings.rs](../../crates/struct-store/tests/observation_surroundings.rs)

## OBS-9 — Say whether each process ran a preview's hooks

A preview publishes two Observations for each previewed Observation. The counting copy counts
matches. Beside it, a call counter counts every call of the same hook. The call counter keeps the
version's target, point and captures, so it binds as the copy does. It drops the version's
conditions; an Observation whose versions have rules gets no call counter (below). In a paired definition, it counts each operation the definition starts. The
call counter uses the counting copy's own counter format, which a Go preview also accepts. Its
`observation_preview.observation_id` is the label `observation_preview.calls.<source>`, and its ID is
the usual preview ID for that label, `observation_preview.<draft>.<attempt>.observation_preview.calls.<source>`,
as a Go preview requires. No source Observation ID starts with `observation_preview.`, so neither
collides with a source's or a copy's. A health record naming a call counter is listed under its
source Observation.
Each call counter takes one more metric slot, and its captures count toward the copy's 8 MiB
document limit. A preview of single-output Observations therefore fits about half as many as
before; a multi-output one loses less.

The preview leaves the call counter out, and the copy counts as before, when:

- the copy has no outputs;
- its ID would pass 255 characters. For draft `d` and attempt `1` it is 50 characters longer than
  the source's ID: a 205-character source gets a call counter, a 206-character one does not;
- a version has `on` rules. A rule can read an argument that decides which version an SDK
  selects, and a call counter without the rule could select another version's hook than the copy;
- a version's condition (`when`, `start.when` or an output's `when`) reads an argument or local
  (`args['name']`, `locals['name']`) that none of its captures reads. An SDK installs a version
  only on a function that has every argument and local the version reads, and otherwise selects
  the next version, so a call counter without the condition could bind a function the copy skips;
- a version uses list positions only in conditions. Dropping those conditions removes the
  `read:index-step` requirement, so an older SDK could select a different hook for the call counter;
- the compiler refuses it, for example when its generated definition passes 32 KiB of compact
  JSON: its label is 26 characters longer than the copy's, which can push an otherwise
  identical definition over the limit.

Without a call counter, a process's positive match counts still give `counted`, match points that
total zero give `unknown`, and a process that sends no points is not listed.

The status reads both counters in its one counts read and lists each process with `calls` and a
`coverage` state:

- `counted` when its match total is positive.
- `reported_zero` when its match total is zero and its call total positive. The process ran a
  previewed hook and matched nothing.
- `unknown` otherwise, such as match points that total zero with no calls.

The status's `coverage` summary counts listed processes in each state. Its `unavailable` field counts the
SDK streams whose health records say a preview Observation could not install. Call points are never
matches: per-output totals and the previews list's match totals leave them out. A process's last
collection is its latest point of either kind, so call points collected after its last match points
extend the window its match rates are averaged over: a delta counter sends no point for an interval
with no match. A health record that names a call counter, directly or as a whole-slice condition's
representative, is listed under the source Observation, once per stream, reason and code.

A `reported_zero` can be false. A counts read past 10,000 grouped rows is cut there, and the cut
can keep a process's call row while dropping its match row; such a read is never `complete` or
`final` and says it is partial. Match points can be lost while call points arrive, and a counting
copy can fail to install while its call counter installs. The health records list such a copy as
unavailable. A process that never ran a previewed hook sends nothing and is not listed. A process
whose call counter was left out and that saw no match is not listed either.

The copy's builder and its tests are in
[preview.rs](../../crates/struct-api/src/observations/preview.rs).

See `each_process_takes_its_coverage_from_its_call_and_match_points`,
`call_points_alone_make_a_status_counting_and_none_leave_it_no_data_yet`,
`later_call_points_extend_the_match_rate_window`,
`a_whole_slice_condition_whose_representative_is_a_call_counter_names_its_source`,
`stored_call_and_match_points_give_each_process_its_coverage`,
`each_observation_gets_a_call_counter_of_its_own_in_its_runtime_s_document`,
`an_observation_with_rules_gets_no_call_counter_so_no_counter_can_select_another_hook`,
`a_call_counter_past_the_id_limit_is_left_out_and_the_copy_still_counts`,
`call_counters_count_toward_the_document_limit` and
`every_valid_example_gets_a_call_counter_and_its_copy_compiles`.

Verified by: [observation_preview_calls.rs](../../crates/struct-api/tests/observation_preview_calls.rs)

## OBS-10 — Refuse an event or span wider than Struct stores

Publication checks the definitions a draft offers. It refuses one with an event, span or span update
output of more than 121 captured fields that the encoding format could otherwise express, counting a
span name taken from a capture as one field, as the typed writer does, and leaving literal
attributes out. It answers 422 `too_many_fields` and names the definition, the output and its field
count, so the author learns at publication rather than from dead letters. The refused draft changes
no scope, publication, membership or outbox row. The limit is the typed writer's
(`struct_observations::typed::MAX_FIELDS`). An output of at most 121 fields keeps the same encoding,
ID and package bytes as before.

Two cases keep their earlier behavior. An output the encoding format can't express, such as one of
more than 128 attributes or one with an attribute under a reserved name like `code.function.name`,
is published without an encoding. The current Python and Node SDKs capture
nothing for an output without an encoding, so such an output sends no records. Restoring an
Observation offers no new definition, so it is not checked again.

A definition published before this check with a wider output keeps its definition record and its
other encodings, and loses only that output's encoding in later packages. Its stored encodings stay,
so batches already sent still read. What the SDKs then do differs:

- The Node SDK's core leaves the whole definition unbound, with its site dormant, and reports
  `encoding_missing`, for an event, span or span update output alike. None of the definition's
  records are sent, including those of its narrow outputs.
- The Python SDK registers the definition's events apart from its spans, and all its events
  together: they need an encoding each. When one event output has none, none of the definition's
  events are captured, narrow ones included, and its binding reports `encoding_unavailable`. When
  only a span or span update output has none, that output is not captured and the Observation
  reports `spans_unavailable`; the events are still captured and sent.

The Python SDK already refused a wide event before this check: an event's captured and literal
attributes, its three code location attributes and the four the decoder adds must total at most 128.
So it also captures none of a definition's events when one has more than 121 captured and literal
attributes together, which publication accepts when at most 121 of them are captured.

See `events_and_spans_of_up_to_121_fields_are_encoded_and_122_are_refused`.

Verified by: [encoding.rs](../../crates/struct-api/src/observations/encoding.rs)

See `an_event_of_more_fields_than_struct_stores_is_refused_at_publication` and
`publication_counts_the_captured_fields_of_every_event_and_span_output`.

Verified by: [observations.rs](../../crates/struct-api/tests/observations.rs)

See `publication_and_the_typed_writer_allow_the_same_fields`.

Verified by: [observations.rs](../../crates/struct-server/src/observations.rs)

## OBS-11 — Report author intent beside live delivery

A verification gives each Observation an `activationExpectation`, read from the revision it
checks. It is `awaiting_code` when the Observation is in the baseline and its description starts
with the exact line `[awaiting-code]`, ended by LF or CRLF. Any other description gives
`current_code`, and so does an Observation that only an overlay offers.

Intent never changes the evidence. A marked baseline the SDK refuses is `awaiting_code` and
`unhealthy` with its original reason, and counts as unhealthy in the summary. An overlay or a stop
keeps the baseline's intent. Struct neither detects deployments nor clears the line; clearing it
with `setDescription` changes only the expectation.

See `a_baseline_awaiting_code_is_told_from_its_live_status` and
`the_last_of_501_observations_is_found_across_pages_and_publications`.

Verified by: [observation_reads_scenarios.rs](../../crates/struct-api/tests/observation_reads_scenarios.rs)
Verified by: [observation_reads_stores.rs](../../crates/struct-store/tests/observation_reads_stores.rs)
