---
covers:
  - crates/struct-api/src/saved_queries/**
  - crates/struct-api/src/store/saved_queries.rs
  - crates/struct-api/src/accounts/names.rs
  - crates/struct-api/tests/saved_queries.rs
  - crates/struct-store/src/saved_queries.rs
  - crates/struct-store/migrations/0048_explore_saved_queries.sql
  - crates/struct-store/tests/saved_queries_postgres.rs
---
# Saved queries

The [accounts guide](../../docs/self-hosting/accounts.md#saved-queries) lists the saved-query
routes. These rules describe what a person, a page or a program can rely on. Struct Cloud serves
the same routes from this code.

## SAVED-QUERY-1 — A saved query is its owner's, or the team's

A saved query belongs to the person who saved it and to one Explore tab. Its list shows a person,
for one tab, their own saved queries and every team query, by name, each with who saved it. Another
person's private query answers 404, as a query that doesn't exist does, also to an admin. Only the
owner changes a saved query; anyone else gets 403 `saved_query_forbidden` for a team query. The
owner deletes it, and an admin also deletes a team query. The routes take a signed-in person only:
a key gets 401.

See `people_save_list_change_and_delete_by_the_rules`,
`keys_never_reach_them_and_a_cookie_write_needs_its_csrf_token` and
`an_admin_deletes_nothing_its_owner_made_private_meanwhile`.

Verified by: [saved_queries.rs](../../crates/struct-api/tests/saved_queries.rs)
Verified by: [the rules in the service](../../crates/struct-api/src/saved_queries/tests.rs#the_owner_deletes_and_an_admin_deletes_only_a_team_query)

## SAVED-QUERY-2 — A saved query keeps a query that runs, without its range

A save keeps the query document without its `range`, as its writer sent it, and lists it on the
tab its document opens in: its first query's signal. A document that `POST /api/telemetry/query`
would refuse is refused with 422 `invalid_saved_query`, checked as a run checks it, without
reading telemetry; so is one longer than 65,536 characters as compact JSON, or a `signal` other
than its document's tab. A query's tab changes only with a document of that tab, in the same
request. A refused save or change keeps and changes nothing.

Verified by: [refused documents](../../crates/struct-api/src/saved_queries/tests.rs#refuses_a_document_a_run_would_refuse_and_stores_nothing)
Verified by: [the tab moves with its document](../../crates/struct-api/src/saved_queries/tests.rs#its_tab_is_the_one_its_document_opens_in_and_moves_only_with_its_document)
Verified by: [kept as written](../../crates/struct-store/tests/saved_queries_postgres.rs#the_document_is_kept_as_written_and_the_table_refuses_unknown_tabs)

## SAVED-QUERY-3 — An installation keeps at most 1,000 saved queries

An installation keeps at most 1,000 saved queries, of every person and tab together, also when
saves arrive at once. A save past that answers 409 `saved_queries_full` and keeps nothing.

Verified by: [saves at once](../../crates/struct-store/tests/saved_queries_postgres.rs#of_eight_saves_at_once_into_the_last_place_one_is_stored)
Verified by: [the limit](../../crates/struct-api/src/saved_queries/tests.rs#refuses_a_save_past_the_limit)
