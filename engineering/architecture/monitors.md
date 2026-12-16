---
covers:
  - crates/struct-monitors*/**
  - crates/struct-monitor-evaluator/**
  - crates/struct-evaluator/**
  - crates/struct-notify/**
  - crates/struct-server/src/evaluator.rs
  - crates/struct-store/src/monitoring.rs
  - crates/struct-store/src/evaluations.rs
  - crates/struct-store/migrations/000*monitor*.sql
  - crates/struct-store/migrations/0002_notification_groups.sql
  - crates/struct-store/tests/monitoring_postgres.rs
  - crates/struct-api/src/routes/monitor*
  - crates/struct-api/src/routes/monitors_condition/**
  - crates/struct-api/src/routes/notification_group*.rs
  - crates/struct-api/src/store/monitoring/**
  - crates/struct-api/src/store/evaluations.rs
  - crates/struct-api/src/monitor_catalog.rs
  - crates/struct-api/src/receivers.rs
  - crates/struct-api/src/group_tests.rs
  - crates/struct-api/tests/save_refusal.rs
  - crates/struct-api/tests/what_struct_cant_check.rs
  - crates/struct-api/tests/group_test_sends.rs
  - crates/struct-api/tests/receivers*/**
  - crates/struct-api/tests/receivers*.rs
  - crates/struct-api/tests/webhook_networks.rs
  - crates/struct-api/tests/pagerduty.rs
  - crates/struct-ql/tests/installation.rs
  - crates/struct-alerts/**
  - crates/struct-api/tests/monitor_anomaly_preview.rs
  - docs/self-hosting/monitors-and-alerts.md
  - docs/self-hosting/first-alert.md
---
# Monitor evaluation and delivery

## EVAL-1 — Resolve threshold references before reading telemetry

A condition with a threshold on an undefined query must fail parsing before any read. For a valid
grouped threshold, compare each named group's value independently. In a service grouping, omit an
unnamed group so an absent service label cannot create a spurious alert.

See `a_monitor_whose_threshold_names_no_query_is_refused_by_the_parser_before_any_read` and
`a_threshold_monitor_breaches_only_the_service_above_its_limit_and_drops_the_unnamed_group`.

Verified by: [installation.rs](../../crates/struct-ql/tests/installation.rs)

## EVAL-2 — Claim a due monitor once

Two evaluators sharing a PostgreSQL installation may discover the same due point. Only one may claim it.
If another worker takes over its lease during the query, the previous owner must discard the result.
Otherwise a slow read could move the schedule backwards or reopen a resolved firing.

See `two_claims_take_a_due_monitor_once_and_a_lost_lease_writes_nothing`.

Verified by: [one_installation_pg.rs](../../crates/struct-monitor-evaluator/src/installation/one_installation_pg.rs)

## EVAL-3 — Fence the write transaction against takeover

Check lease ownership under the database lock before committing the evaluation. A writer that has
already lost ownership must write nothing. Once it has passed that check under lock, the transaction can
finish even if the lease runs out while the lock is held. Wall-clock expiry alone cannot invalidate a
partially completed write.

See `a_writer_whose_lease_was_taken_over_writes_nothing` and
`a_writer_past_its_fence_lands_its_write_after_the_lease_runs_out`.

Verified by: [concurrency.rs](../../crates/struct-monitors-postgres-driver/tests/concurrency.rs)

## EVAL-4 — Serialize edits with the final lifecycle check

Re-read the monitor's lifecycle after running the query. If it was disabled, release the lease and drop
the result. Hold the write guard through the commit so an API edit cannot slip between that check and
the resulting writes.

See `a_monitor_disabled_while_its_query_ran_is_dropped_with_only_its_lease_cleared` in
[the installed checks](../../crates/struct-monitors/tests/installed/check.rs) and
`the_api_s_edits_wait_out_the_guard_a_check_holds`.

Verified by: [write_guard_pg.rs](../../crates/struct-evaluator/tests/write_guard_pg.rs)

## EVAL-5 — Commit a page and its delivery request atomically

Roll back the page transition if its required delivery row cannot be written. When the same page is
offered again, the uniqueness constraint must leave the original row in place and return no new ID. This
lets the evaluator distinguish a duplicate from newly queued work.

See `a_page_and_its_delivery_row_commit_together_or_not_at_all` and
`a_second_offer_of_the_same_page_is_a_no_op_that_returns_no_id`.

Verified by: [concurrency.rs](../../crates/struct-monitors-postgres-driver/tests/concurrency.rs)

## EVAL-6 — Repair missing all-clears once across replicas

Cleanup can close stale pending firings and restore an owed all-clear. Two replicas doing this
concurrently must converge on one queued all-clear. Pending firings that never paged do not create a new
delivery obligation.

See `the_cleanup_of_two_copies_closes_a_stale_pending_firing_and_queues_one_missing_all_clear`.

Verified by: [one_installation_pg.rs](../../crates/struct-monitor-evaluator/src/installation/one_installation_pg.rs)

## DELIVERY-1 — Preserve successful sends across retries

Record outcomes per receiver. If one receiver repeatedly fails a reminder, retrying delivery must leave
the successful receiver at one send. Bound the wait for a locked ledger row by the attempt's lease. A
worker that cannot obtain an answer in time cannot assume success.

See `a_reminder_one_receiver_keeps_failing_reaches_the_other_once` and
`a_held_ledger_row_ends_the_attempt_by_its_lease_unanswered`.

Verified by: [sender_pg.rs](../../crates/struct-evaluator/tests/sender_pg.rs)

## DELIVERY-2 — Respect receiver backoff and lease boundaries

A receiver's `Retry-After` delays the next attempt. A lease renewal that returns after its attempt has
ended must never change the next worker's lease on the same row. Otherwise a late response could strand
a retry.

See `a_receivers_retry_after_holds_the_next_attempt_back` and
`a_renewal_answered_after_its_attempt_ended_never_touches_the_rows_next_lease`.

Verified by: [tests.rs](../../crates/struct-monitor-evaluator/src/delivery_loop/tests.rs)

## DELIVERY-3 — Preserve escaping when shortening alert text

Escape ampersands before angle brackets in `mrkdwn` so escaping the input cannot double-escape newly
created entities. Truncation must preserve whole entities. For example, a shortened message may omit
`&lt;` but must never end partway through it.

See `escapes_ampersand_first` and `a_cut_never_splits_an_entity`.

Verified by: [mrkdwn.rs](../../crates/struct-alerts/src/mrkdwn.rs)
