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

See `runtime_descriptors_emit_the_configured_installation_scope_id`.

Verified by: [observations.rs](../../crates/struct-api/tests/observations.rs)

## OBS-9 — Say whether each process counted a preview

A preview's status lists each process with a `coverage` state, read from the coverage receipts SDKs
send for the preview (`struct.observations.preview.receipt` records in `logs`). Coverage becomes
available when both the SDK and the consumer support receipts. Until then, processes with counter
points show `unknown`. Each receipt stream's latest receipt is classified first:

- A zero-match `unavailable` receipt makes the stream unavailable; `reason` and `code` say why.
- A nonfinal stream becomes not reported when its cut is more than 150 seconds old or the preview
  ends. Its cut at exactly 150 seconds still counts as current. Final receipts never become stale.
- Otherwise the stream counted if it reports matches, and reported zero if it doesn't.

A process (a service and `service.instance.id`) then takes its state from its streams:

- `not_reported` when any stream is not reported. This takes precedence, so a process with matches
  can be `not_reported`; `coveredTo` is then the lagging stream's last cut.
- Otherwise `counted` when counter points or receipts report matches.
- Otherwise `reported_zero` when a stream reported zero, even beside unavailable streams.
- Otherwise `unavailable`, when all its streams are unavailable.
- `unknown` when counts arrived with no receipt, as from an SDK that sends none. Such processes keep
  today's answer. Without receipts, a process that saw no match sends nothing and is not listed.

`matchesReported`, `hookCalls` and `missingReceipts` add up the streams' values without overflow, even
for totals near the 64-bit limit.

Each receipt carries the stream's running totals and a sequence, so the status reads one latest receipt
per stream: a receipt stored twice changes nothing, and `missingReceipts` counts the sequences that never
arrived. Only positive whole-number sequences count as arrived, each once by value, so `01` is `1` and
a sequence of `0` or text counts for nothing. A stream whose latest receipt is invalid is left out: a needed field is missing or not a
number, its state is unknown, its sequence is below 1, or a total (`matches`, hook calls or unavailable
Observations) is negative. An earlier receipt of that stream is not used in its place, and a process
with no valid receipt is listed only if counter points arrived, as `unknown`. Once the status is final,
`countsIncomplete` marks a process whose receipts report more matches than the counter points that
arrived. The status's `coverage` summary counts processes in each state.
A process that sent nothing at all cannot be listed.

Receipts change which processes the status lists, not what it counts. `processesReporting` counts
processes with counter points or a valid receipt. `status` is `no_data_yet` only when neither exists;
otherwise it is `counting` before the end and `ended` after it. A process's `matches`, its rate and
the per-output totals stay based on counter points: a receipt-only process shows `matches` 0, and its
receipt totals appear only in `matchesReported` and `hookCalls`. The receipt read has the same
10,000-row limit as the counts and health reads; past it the status is not `complete` and never
`final`.

See `each_process_is_listed_with_its_coverage_and_the_summary_counts_them`,
`receipts_alone_make_a_status_counting_and_none_leave_it_no_data_yet`,
`a_final_status_flags_a_process_whose_receipts_report_more_than_arrived`,
`a_stale_stream_outranks_a_final_one_and_staleness_starts_after_150_seconds`,
`totals_near_the_64_bit_limit_add_up_without_wrapping`,
`a_receipt_with_a_negative_total_is_left_out_and_hides_no_missing_count` and
`ten_thousand_receipt_streams_are_complete_and_one_more_is_not`.

Verified by: [observation_preview_coverage.rs](../../crates/struct-api/tests/observation_preview_coverage.rs)
