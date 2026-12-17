---
covers:
  - docs/observability/monitors/**
  - crates/struct-api/src/routes/condition_guide.json
  - crates/struct-api/docs/monitors-groups-telemetry.md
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
  - crates/struct-api/tests/monitor_anomaly_preview.rs
  - docs/self-hosting/monitors-and-alerts.md
  - docs/self-hosting/first-alert.md
  - crates/struct-api/src/casefold.rs
---
# Monitor checks and notifications

See [monitors and alerts](../../docs/self-hosting/monitors-and-alerts.md) for receiver setup and
[the first alert walkthrough](../../docs/self-hosting/first-alert.md) for a complete example.

## MONITOR-CHECK-1 — Explain why a condition cannot run

Refuse a new condition that requests unsupported trace operators, even when the threshold names an
ordinary query. For an already stored condition, identify the unsupported operator in the check error.
Reporting a clear result would hide that the condition was never evaluated.

See `a_trace_operator_is_refused_by_the_admission_and_named_as_its_check_fails`.

Verified by: [save_refusal.rs](../../crates/struct-api/tests/save_refusal.rs)

## MONITOR-CHECK-2 — Show the limits of anomaly replay

For grouped anomaly previews, replay the busiest 20 groups and report when the result leaves groups out.
With 25 groups, a quiet group missing from the replay tells the reader nothing about whether it
breached. If replay hits a capacity limit, keep the successful preview and report the problem in
`replay.error`. Limit the diagnostic after the error prefix to 300 characters.

See `grouped_anomaly_preview_counts_busiest_groups_caps_to_20_and_reports_note` and
`replay_capacity_refusal_and_long_read_error_report_in_replay_error_without_failing_preview`.

Verified by: [monitor_anomaly_preview.rs](../../crates/struct-api/tests/monitor_anomaly_preview.rs)

## MONITOR-CHECK-3 — Use the same Unicode comparison on both sides of search

Apply full Unicode case folding to the search term and to monitor names, descriptions and service names.
A search for `strasse` can therefore match `Straße`. Lowercasing alone would leave the two spellings
different.

See `folds_as_python_does`.

Verified by: [casefold.rs](../../crates/struct-api/src/casefold.rs)

## AGENT-MONITOR-10 — Start the hold at the first breach

With `for_seconds` set to zero a breach can page immediately. With a ten-minute hold and five-minute
checks, a breach at 12:00 starts pending at zero elapsed seconds. If it continues through 12:05 and
12:10, queue the first page at 12:10 only.

See `a_breach_pages_with_its_row_its_facts_and_its_commit_line` and
`for_seconds_holds_a_breach_pending_then_pages_once`.

Verified by: [check.rs](../../crates/struct-monitors/tests/installed/check.rs)

## AGENT-MONITOR-34 — Require a continuous recovery

With `recovery_for_seconds` set to 600, a firing first clear at 12:05 enters recovery with zero clear
seconds. Clear checks at 12:10 and 12:15 complete the hold and trigger the all-clear for a paged firing.
A breach during recovery resets the hold. The next clear check starts a fresh interval.

See `a_recovery_hold_reads_recovering_then_resolves_with_its_all_clear` and
`a_breach_during_the_hold_resets_it`.

Verified by: [check.rs](../../crates/struct-monitors/tests/installed/check.rs)

## AGENT-MONITOR-20 — Handle an empty result according to the no-data policy

Use `no_data_behavior` when observations stop arriving.

- `ignore` keeps an existing firing open and records a continuous gap as one range.
- `resolve` closes the firing once at the timeout with `no_data_timeout` and sends the owed all-clear.
- `alert` opens one synthetic firing at the timeout. Continued absence does not open more. Data resuming
  below threshold closes it.

See `ignore_keeps_the_firing_open_through_a_gap_with_one_range_row`,
`resolve_closes_the_firing_as_no_data_timeout_once_with_its_all_clear` and
`alert_opens_one_synthetic_firing_that_closes_when_data_resumes`.

Verified by: [check.rs](../../crates/struct-monitors/tests/installed/check.rs)

## AGENT-MONITOR-35 — Expire a missing group independently

Groups can breach at different times. If one disappears while others continue reporting, measure
`group_expiry_seconds` from the first check that misses it. With a 600-second expiry, a group first
missing at 12:10 expires at 12:20 and gets its own all-clear if paged.

See `grouped_groups_open_on_their_own_and_a_silent_one_expires_with_its_all_clear`.

Verified by: [check.rs](../../crates/struct-monitors/tests/installed/check.rs)

## AGENT-MONITOR-70 — Count a failed check once after retry

Retry a transient ClickHouse network failure once at the original evaluation point. If the retry fails,
count one failed check. Three consecutive failed checks open an unhealthy episode. A successful check
closes it and resets the count. A capacity refusal leaves the same point due for a later attempt.

See `a_transient_failure_retries_once_then_counts_and_the_third_opens_the_episode` and
`a_capacity_refusal_is_held_then_released_with_the_due_point_unchanged`.

Verified by: [check.rs](../../crates/struct-monitors/tests/installed/check.rs)

## AGENT-MONITOR-14 — Suppress delivery during silence

If a check processes a breach under silence, it can still open a firing. The evaluator records the page
decision with `delivery=none` and queues no notification. A firing in history alone therefore cannot
establish that a receiver was contacted.

See `a_silenced_breach_opens_its_firing_with_no_row_and_logs_the_page`.

Verified by: [check.rs](../../crates/struct-monitors/tests/installed/check.rs)

## AGENT-MONITOR-16 — Close firings when a monitor is disabled or deleted

Disabling a monitor closes its open firings and queues all-clears for announced alerts. Deleting a
monitor also closes its firings and frees the name for reuse. A replacement monitor should start without
inheriting an open firing.

See `turning_a_monitor_off_closes_its_firings_and_queues_announced_all_clears` and
`deleting_a_monitor_closes_its_firings_and_frees_its_name`.

Verified by: [monitoring_postgres.rs](../../crates/struct-store/tests/monitoring_postgres.rs)

## AGENT-MONITOR-61 — Preserve receiver limits when moving a group

Move every live monitor that uses a notification group to a replacement before deleting the group.
Recheck the 20-receiver limit for affected monitors when changing group membership. A concurrent move
and edit that together would exceed the limit cannot both succeed.

See `a_move_changes_each_live_monitor_that_attaches_the_group_then_deletes_it` and
`a_move_and_a_group_edit_that_would_pass_twenty_receivers_are_taken_in_turn`.

Verified by: [monitoring_postgres.rs](../../crates/struct-store/tests/monitoring_postgres.rs)

## AGENT-NOTIFY-2 — Count reminders per receiver and firing

A receiver's own repeat interval determines when it can get another reminder. Limit reminders to three
per receiver for the firing. A receiver without an interval can still get its first message when added
to an open alert, then gets no reminders.

See `a_reminder_stops_at_the_cap_and_never_reaches_a_receiver_without_an_interval_twice` and
`a_reminder_follows_each_receivers_own_interval_and_this_offers_retries`.

Verified by: [tests.rs](../../crates/struct-evaluator/src/delivery/tests.rs)

## AGENT-NOTIFY-3 — Send all-clears to the receivers that were paged

Use the firing's delivery history to decide who needs an all-clear. A group can be deleted between page
and resolution and its paged receivers still need the closure. Drop a queued reminder if the firing has
already closed.

See `an_all_clear_reaches_a_deleted_groups_receivers_it_paged` and
`a_reminder_of_a_closed_firing_is_dropped`.

Verified by: [sender_pg.rs](../../crates/struct-evaluator/tests/sender_pg.rs)

## AGENT-NOTIFY-9 — Keep one Slack alert card per firing and close it in place

Post one alert card per firing and channel for a condition monitor whose `detect` is one threshold,
with no `groupBy`: the severity and the monitor's name, the presentation's `headline` with the value
at its worst, the limit, the `note`, the presentation's `links`, and **Open in Struct** when
`STRUCT_WEB_URL` is set. At a reminder, edit the card when what it shows has changed, and reply in
its thread as the receiver's repeat interval allows. On the all-clear, edit the card in place. A
firing an older release announced as the plain message keeps that message and its thread, and so
does every firing this release has no card for.

See `a_threshold_cards_life_is_posted_reminded_and_closed_in_place`,
`open_in_struct_links_to_the_web_address_when_there_is_one` and
`a_firing_paged_as_the_plain_message_before_this_release_keeps_it`.

Verified by: [cards_pg.rs](../../crates/struct-evaluator/tests/cards_pg.rs)

## AGENT-NOTIFY-18 — Sign both webhook transitions

When `hmac_secret` is configured, send `X-Struct-Signature` as `sha256=` followed by the hexadecimal
HMAC-SHA256 of the request body. Verify against the received bytes before reserializing JSON. The rule
covers `firing` and `resolved`, including an all-clear queued by the API.

See `a_monitor_pages_and_clears_through_a_signed_webhook` and
`an_all_clear_the_api_queued_is_sent_once_and_signed`.

Verified by: [end_to_end.rs](../../crates/struct-evaluator/tests/end_to_end.rs)
