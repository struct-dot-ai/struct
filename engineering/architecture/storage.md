---
covers:
  - crates/struct-store/**
  - crates/struct-telemetry/**
  - crates/struct-server/src/stores.rs
  - crates/struct-server/tests/stores.rs
  - crates/struct-ql/**
  - crates/struct-api/src/store/telemetry/**
  - crates/struct-api/src/routes/telemetry*
  - crates/struct-api/tests/room*
  - crates/struct-api/tests/rollup_cache.rs
  - crates/struct-api/tests/telemetry*
  - scripts/store-tests.sh
  - docs/self-hosting/backups-and-upgrades.md
  - docs/self-hosting/limits.md
  - crates/struct-api/tests/*_clickhouse.rs
  - crates/struct-api/tests/clickhouse_support/**
  - crates/struct-api/tests/reads_support/**
---
# Migration and read consistency

The stores have different recovery mechanisms. PostgreSQL rolls back a failed migration run. ClickHouse
may already have applied individual statements. A restart must work from either state.

## STORE-PG-1 — Keep pending migrations and their ledger in one transaction

Take the configured schema's transaction advisory lock and run pending statements and updates to
`_sqlx_migrations` within that same transaction. If migration two references a nonexistent type, even
the table created by migration one in this run must disappear. A successful upgrade applies only pending
files and preserves existing data.

See `a_failing_migration_keeps_nothing_of_the_run` and
`an_upgrade_applies_only_what_is_pending_and_keeps_the_rows`.

Verified by: [postgres.rs](../../crates/struct-store/tests/postgres.rs)

## STORE-PG-2 — Isolate installations across pooled connections

Set the search path and lock timeout locally to the transaction. Keep the ledger in the installation
schema and use unnamed parameterized statements. A transaction pool may give the next transaction a
different session or reuse a connection with temporary objects. Neither case may redirect a migration.
Independent schemas must be able to migrate concurrently.

See `installations_in_two_schemas_are_independent` and
`a_temporary_table_on_a_reused_connection_captures_nothing`.

Verified by: [postgres.rs](../../crates/struct-store/tests/postgres.rs)

## STORE-PG-3 — Detect incompatible migration history

By default refuse a schema with a migration newer than the binary. The library option
`allow_newer_database` accepts later versions for compatible changes. It must still reject a changed
checksum for a known migration. Append a corrective migration so an existing installation and a fresh
one can converge.

See `a_newer_or_changed_database_is_refused`.

Verified by: [postgres.rs](../../crates/struct-store/tests/postgres.rs)

## STORE-CH-1 — Make every migration statement safe to repeat

Record the migration checksum only after the last statement succeeds. On restart replay the entire
unrecorded file, including any prefix already applied. Use idempotent DDL such as
`CREATE TABLE IF NOT EXISTS`. The partial-run test keeps existing objects, removes selected tables and
views and clears the ledger before running again.

See `a_migration_that_stopped_part_way_runs_again_to_the_end` and
`a_changed_migration_or_a_newer_database_is_refused`.

Verified by: [live.rs](../../crates/struct-telemetry/tests/live.rs)

## STORE-CH-2 — Check lock ownership throughout migration

Creating `struct_migrations_lock` elects a single writer. The table comment identifies the holder.
Recheck ownership before each statement and stop if the lock disappears. A waiter cannot safely replace
an old lock based only on age because the original holder may resume. On an orderly stop release the
lock so the next runner can finish.

See `a_lock_dropped_from_under_its_holder_stops_it` and
`a_run_asked_to_stop_part_way_releases_the_lock_and_the_next_finishes`.

Verified by: [live.rs](../../crates/struct-telemetry/tests/live.rs)

## STORE-CH-3 — Suppress immediate replays of identical inserts

A collector can lose an acknowledgement after a successful insert. The runner configures a 10,000-block
deduplication window on plain writer tables. The collector waits for asynchronous inserts and requests
deduplication. Replaying an identical batch inside the window should leave a single copy. Changing the
batch contents or retrying outside the window has no such guarantee.

See `an_insert_sent_again_is_stored_once`.

Verified by: [live.rs](../../crates/struct-telemetry/tests/live.rs)

## STORE-READ-1 — Spend wait time only on required reads

Retry ClickHouse error 202 for a user's simultaneous query cap. Other failures, including a server-wide
cap, get no such wait. The default wait is 20 seconds, shortened to preserve execution time before the
caller's deadline. Optional catalog reads and estimates get one attempt so they cannot spend the time
needed for the answer.

See `only_the_login_s_query_cap_is_waited_out`,
`a_call_s_deadline_cuts_the_wait_to_what_it_leaves_after_a_whole_query` and
`an_advisory_read_and_a_read_without_a_wait_are_tried_once`.

Verified by: [room.rs](../../crates/struct-api/src/store/telemetry/room.rs)

## STORE-READ-2 — Join rollups and raw data at one boundary

When a catalog refresh encounters capacity pressure and the previous catalog is reused, preserve its
coverage boundary. For a count from 19:59 to 20:01 with rollup coverage to 20:00, the rollup segment
ends exactly where the raw segment starts at 20:00. Advancing that boundary on the strength of the clock
can silently lose recent events.

See `a_busy_recheck_preserves_the_rollup_boundary_and_the_raw_tail`.

Verified by: [room_advisory.rs](../../crates/struct-api/tests/room_advisory.rs)

## STORE-READ-3 — Apply reader scope to discovery and suggestions

When a reader hides an attribute prefix, keep matching keys and values out of catalog responses. Check
resource attributes as well as record attributes. A misspelled hidden field must not reveal the actual
field through a spelling suggestion. Test against an unrestricted reader of the same data to distinguish
effective filtering from an empty fixture.

See `keys_the_scope_holds_back_are_in_no_catalog_answer`.

Verified by: [reader_scope_clickhouse.rs](../../crates/struct-api/tests/reader_scope_clickhouse.rs)

## STORE-READ-4 — Size successive windows from actual reads

Time-ordered raw queries can start with a narrow window and estimate the rest before widening the
search. In the five-log fixture, finding the newest two requires looking past the single record in the
newest minute. Check the ClickHouse query log for two windows and one estimate of the remaining range.
This catches unnecessary scans that a correct result alone cannot reveal.

A window's time is also a fixed cost: ClickHouse parses and plans its statements whatever they
read. A typed read of wide encodings can spend most of a second on that, and counted per row it
would hold every window near a minute, so an hour of 100 large spans took more than the query
route's 60 seconds. The estimate plans the same statements and reads no data, so the time
ClickHouse says it took is taken off each window's time before its rate per row is worked out.
Planning time varies by about its own size between statements, so if a window's elapsed time after
subtracting planning time is no greater than that planning time, its timing sample is ignored and
the next window grows as if no rate were known. When every sample so far is ignored, the next window
is also no wider than the time it may take allows at the pace the timed windows took, planning
included: 6 seconds, or half the time left when that is less. That holds at exactly 6 seconds too.
When no timing sample gives a rate, a remainder chosen by row count is read at once only if the
estimate's planning time plus the first window's time past planning, scaled to the rest's rows, fits
the window's target; otherwise it uses the same fallback target as every other window. The
one-minute minimum and the remainder slack still apply. A fixture on ClickHouse reads an hour of 100,000 logs a
minute, 100 bytes each, through a reader that takes 0.6 seconds to plan a statement and half a
second for a minute's rows. The newest minute holds no match and the next minute holds four. With a
3.2 second budget, the first minute and the estimate leave 1.5 seconds. The next window is a minute
and the run finishes in 2.86 seconds; without the cap it was four minutes, modeled at 2.6 seconds,
and the run failed at its budget. Through the query route, arriving with 3.2 of its 60 seconds
left, it answers in 59.8 seconds. Both return the rows and cursor of a reader with ClickHouse's own
summaries.

An ignored sample also says nothing of what the rest of the range costs, so it never makes the
rest cheap enough to read at once by itself. An estimate of at most four times the first window's
rows reads the rest at once only when planning plus the first window's time past planning, scaled
to the rest's rows, fits the time target. A quiet read whose windows are all planning still reads
its rest at once: the 65,537-encoding span read with ClickHouse held to half a CPU takes 43 reads,
the slowest 1.06 seconds, where holding every remainder to the fallback took one read past the
route's 60 seconds (`span_field_states_read_past_65_536_encodings`). A first minute of 100,000
rows read in 16 seconds, with an estimate of 400,000 rows more that took 9 seconds and 35 seconds left, keeps the next window to the one-minute minimum, about 16
seconds: 9 seconds of planning and 4 times its 7 seconds of work don't fit, and read at once the
59 minutes would take about 37 seconds, past the 30 second statement limit
(`a_remainder_of_few_rows_is_still_bounded_by_the_time_the_first_window_took`). Read from
ClickHouse through a reader paced at 9 seconds of planning and 70 microseconds a row, over an hour
whose newest two minutes hold 100,000 logs each and the 58 before them 300,000, a verification's run
and the query route each read the second minute in 16.8 seconds and finish in 41.9 of their 60 with
the reference's rows and cursor; with the rest read at once, the run failed at its deadline
(`a_remainder_of_few_rows_still_keeps_its_window_under_the_statement_limit`). The same fixture with an estimate that takes 1.2 seconds, longer than the first minute, and
a 20 second budget reads a four-minute second window in 2.64 seconds and finishes in 4.96 seconds,
through the query route too, with the reference's rows and cursor. Taken as cheap, the remaining
59 minutes were one window modeled at 30.1 seconds, and the run failed at its budget.

A sample can be ignored with a whole minute's budget too. The same hour, read through a reader that
plans in 0.1 seconds and takes 7.9 more for a minute's rows, with an estimate that takes 6 seconds,
gives no rate after its first minute of about 8 seconds, while the next window may take exactly 6
seconds. The next window is a minute, and the run and the query route each finish in about 23 of
their 60 seconds with the reference's rows and cursor. The reader stops a statement at its
`max_execution_time`, as ClickHouse does, and no statement reaches it. When only a budget under 6
seconds was held to that pace, the next window was four minutes, modeled at 31.7 seconds, and
ClickHouse's 30 second limit stopped it.

When the estimate does not say how long it took, the planning cannot be taken off. A rate per
microsecond of range measured over wide windows spreads that planning thin, so a narrower window,
sized as the time left runs down, would take longer than its share. When the time cap would make
the next window narrower than the last, the walk also sizes it by a fixed cost and a rate drawn
through the narrowest and widest windows it timed. A fixture on ClickHouse reads three hours of
dense logs and typed events two to a page through a reader whose summaries say each statement
takes 0.3 seconds to plan, and the reader takes that long. Every window but the first, a remainder
that reaches the range's start and one held to a minute stays within 2 GB and 6 seconds or half the
time left, give or take a granule of each source, which ClickHouse reads whole. The pages and
cursors match a reader with ClickHouse's own summaries. Without the fixed cost, one such window
took 2.08 seconds of the 1.84 it was allowed.

See `a_time_ordered_raw_read_walks_in_two_windows_after_one_estimate`,
`a_window_s_planning_time_is_not_counted_per_row`,
`a_window_whose_time_past_the_plan_is_within_its_variation_gives_no_rate`,
`with_planning_time_dense_windows_stay_within_the_time_and_byte_caps`,
`short_of_time_a_window_all_planning_still_bounds_the_next`,
`an_estimate_slower_than_the_first_window_does_not_make_the_rest_cheap`,
`an_estimate_slower_than_the_first_window_leaves_the_rest_in_bounded_windows`,
`a_window_whose_time_gives_no_rate_is_bounded_at_exactly_its_six_seconds`,
`a_first_minute_that_gives_no_rate_holds_the_next_window_under_the_statement_limit`,
`a_window_whose_timing_is_all_planning_still_fits_a_short_budget`,
`dense_windows_stay_within_the_time_and_byte_caps_and_page_as_clickhouse_s_own_summaries_do` and
`field_states_exists_reads_the_most_contributions_of_the_most_long_null_fields`.

Verified by: [raw_walk_clickhouse.rs](../../crates/struct-api/tests/raw_walk_clickhouse.rs)
Verified by: [windows.rs](../../crates/struct-ql/src/windows.rs)
Verified by: [wide_typed_spans_clickhouse.rs](../../crates/struct-api/tests/wide_typed_spans_clickhouse.rs)
Verified by: [window_caps_clickhouse.rs](../../crates/struct-api/tests/window_caps_clickhouse.rs)

## STORE-READ-5 — Read every field of a typed record, up to 121

A typed row holds an encoding's first eight fields in the numbered slots, with their states in
`StatePack`. The fields after them sit in the tail arrays `TailInts`, `TailFloats`, `TailBools` and
`TailStrs`, one element per tail field of the type in field order, with each state in `TailStates`.
In an encoding whose fields alternate string, int, float and bool, field 9 is the first string
after the head, so its value is `TailStrs[1]` and its state `TailStates[1]`. Field 13 is the next
string: `TailStrs[2]`, with its state in `TailStates[5]`. Readers and the span
rollups' source read both parts, so a value or state after the eighth is never lost. Rows written
before the tail columns existed read empty arrays, which is correct because their encodings have at
most eight fields. A read names the tail columns only when an encoding its rows can be read with
has a field after the eighth: its own encodings, and an encoding of the other signal that shares
an encoding number and can supply a row's metadata. Every other read takes empty tail states without
naming a column, and selects no tail column, `TailStates` included, for its metadata, so it also
runs on tables from before the tail columns existed. An encoding of more than 121 fields is left
out of the catalog with a warning, as before. The 121-field limit is the codec's 128 attributes
minus the seven attributes carried by every native record. A reader whose tables have not yet run
migration 0042 calls `set_tail_columns(TailColumns::Absent)` in `struct-ql` once at startup. Its
catalogs then give every field a head slot, as before the tail existed, and leave out what does
not fit with the warning readers gave then: nine fields of one type can't be read as typed rows
(`more than 8 fields of one type`), and nine of mixed types give
`Observation encoding <id> has <n> fields; typed rows hold 8`. No read then names a tail column.
The default is `TailColumns::Available`.
As in the codec's OTLP output, `struct.capture.field_states` has a limit of 16 KiB. An event's
map, or the map of a span of one contribution, over that limit is left out, and
`struct.capture.field_states EXISTS` does not match that record. A span of several contributions
merges them in order, as the span's metadata writes it: it keeps the last merged map that fit
within 16 KiB and 128 entries, and `EXISTS` follows that kept map. Only a span none of whose merged maps
fit has no map. The read checks it in one pass over the contributions, keeping each field's last
capture or truncation. It
groups each contribution's encoding and states only, with field names numbered for the read, so a
count over 100 spans of 256 contributions of 121 fields stays within the query route's time and
memory limits.

A span or event read with an expression for each field grows with its fields and their names,
and enough of them would outgrow ClickHouse's 256 KiB statement limit. A typed read whose statement
would be longer than 64 KiB, a quarter of that limit, is built again from lists of numbers: for
each encoding, where each attribute's value sits, its position for its state and its rank in the
map's order, with the names in a bound parameter. Narrower reads keep their statements. A captured
value wins over a static one. Each row's texts and states are put in the lists' order by sorting
them on a list of keys, never by indexing a row's arrays inside a lambda, which ClickHouse would
copy once per attribute: 100 spans of 256 contributions of 121 long names otherwise needed about
1 GB against the route's 477 MiB. When no encoding sets a name of the map itself, as when a read
scope's stamp supplies an encoding's only field, the lists are typed empty arrays, and the stamp
and the record's own columns still fill the map. A span's contributions merge in order, the last value set winning, and the field-state checks
read the same lists. The statement then grows with the encodings, not their fields: one of 17
encodings and 1,936 names is about 16 KB. Raw event reads and each-new-row checks read the same
way. An event read filtered to some events names only those events' attributes. Nine event
encodings of 121 distinct 256-byte names, 278,784 bytes of names, read in statements of at most
about 21 KB, and 17 of 2,057 names in statements of at most about 23 KB. Floats and bools read
from the lists as from their own columns: zero, false, NaN and both infinities as the reader
writes them, and a null or missing value left out. Catalogs made by a fixed seed at the definition
limits, with names as long as a definition allows, 20-digit encoding numbers, 121 fields of mixed
types, shared and disjoint names, span creators with updates and mixes of events, compile every
read shape in statements of at most about 72 KB.

An encoding ID has 32 bytes, but a row stores only its first 8 as the row's encoding number, so
two encodings whose IDs share those 8 bytes share the number. A row with that number reads each
name from the first of those encodings in catalog order that captures it, else from the first that
holds it static, and also reads the names that only a later one carries. A span's name comes from
the first that names spans by a field, else from the first encoding's literal. Reads with an
expression for each name and reads from lists do the same: the lists hold one merged entry for
each number, and a slot that two names read is taken twice. Event refs and field states use the
first encoding with the number; span refs and field states use the last. `EXISTS` and `NOT EXISTS`
on `struct.capture.field_states` read the same encoding as the metadata, for spans of one
contribution and of several, and only that encoding's attribute states count when another encoding
shares the number. On ClickHouse, a nine-field span named by its first field and a two-field event
sharing its number give events the span's refs and field states, a ninth state read from the tail,
and spans the event's, in raw reads, each-new-row checks from a cursor and `EXISTS` and
`NOT EXISTS` counts, each record once, with an expression for each name and from lists. On ClickHouse, two encodings of eight strings whose IDs share their
first 8 bytes, next to 20 more whose names take the read past 64 KiB, return the same names and
values from lists as a read with an expression for each name, raw and through each-new-row checks
from a cursor, each event once. There the first holds a name static that the second captures, and
both hold another static that none captures, the first with empty text: the captured slot supplies
the first name, truncated text included, and a null or missing slot leaves it out rather than read
the static; the other name is the first's empty static. `EXISTS` and `NOT EXISTS` counts on those
names and on the shared captured name agree in both reads. Two nine-field span encodings sharing a number, the first named by
its ninth field and the second by a literal with an ordinary ninth field, return the second's field
states for a span whose ninth field is null, and `EXISTS` and `NOT EXISTS` count it 1 and 0, in
both kinds of read. The list path numbers an encoding's place in the catalog with 32 bits, as
neither catalog loader limits how many encodings there are: in a catalog of 65,537 span encodings,
spans whose updates sit at the 65,535th, 65,536th and 65,537th place return their field states,
and `EXISTS` and `NOT EXISTS` count each 1 and 0.

Lists that would grow with the number of encodings are bound once. Each encoding's list starts and
lengths, and the numbers the read indexes by encoding, are bound parameters that the statement
names wherever it uses them. A set of more than 64 encoding numbers is a bound parameter too, and so
is each encoding's severity number, as a read of every field (`*`) selects it. Large bound arrays
travel in the request body, as other large parameters do: the ClickHouse reader sends all the
large arrays of one request as one external table, an array to a column in its single row, so a
request sends the same few form fields however many arrays it binds. ClickHouse accepts 1,000
fields in a request's URL by default; with one table for each array and two URL settings for each
table, a read of 32,768 encodings, which binds hundreds of large arrays, passed that limit. The
compiler splits a long array into pieces of at most 96 KiB joined by `arrayConcat`, as
clickhouse-connect sends parameters as form fields of limited size; the reader sends a call that
joins only moved pieces of one type as one column holding the whole array. ClickHouse folds a
concatenation of constants while it analyzes a statement, holding each piece and the whole many
times over: with the pieces, the reads of 16,384 encodings below planned in 260 to 500 MB, and an
unfiltered read of 32,768 needed 641 MiB, past the reader's 500 MB `max_memory_usage`. The monitor
evaluator sends a read's parameters as clickhouse-connect does, as form fields once they pass 4,096
characters, but a read whose statement joins split pieces, or binds an array longer than 96 KiB,
sends its arrays in the same one external table, every other parameter as a form field. Only a
parameter that is one whole array literal moves: one whose opening bracket closes at its end,
outside quoted text. Any other parameter stays where the statement names it and is sent as it is,
for ClickHouse to accept or refuse, and so does every piece joined with it. An empty piece, `[]`
or only whitespace between its brackets, adds no item to the array it joins. As form
fields, its reads of 16,384 encodings were refused or past the memory limit: raw reads planned in
about 1 GB and each-new-row checks in 2.2 GB, and a read filtered by `EXISTS` bound a set of
encoding numbers of 147 KB, past ClickHouse's 128 KiB form field; at 32,768 an each-new-row check
sent 1,037 fields. Through the table, its reads of 16,384 and 32,768 encodings take at most 71 and
138 MB, with the same answers. On ClickHouse, arrays the evaluator moves into the table read back
as they do as form fields: a String array split in two, with empty strings, duplicates, quotes,
backslashes, tabs, newlines and Unicode on both sides of the cut, in order and with each
multiplicity, and String and Float64 arrays moved beside split numbers, with negative zero, NaN and
both infinities, and the scalar beside them. Catalogs of 4,096
encodings of nine fields shared by name, of strings or of mixed types, and of 16,384, 32,768 and
65,537 encodings of strings, compile in statements of under 72 KB;
before, a read of 4,096 such string encodings was a statement of 993,962 bytes. On ClickHouse, 4,096 event
encodings of nine shared fields read raw and through each-new-row checks with exact attributes, in
the same order as a read of two encodings, in statements of at most about 34 KB. On ClickHouse,
32,768 event encodings of nine shared strings, each with one of the six severities, read raw with
every field and return each event's exact severity number and text; a count filtered on each
severity number counts exactly that severity's events; a read filtered by `EXISTS` and
each-new-row checks from a cursor return every event once with its exact attributes. Each read
stays within the reader's memory limit, the largest at about 140 MB. ClickHouse's query log counts bound values
in a statement's length, so it shows some reads longer than the text that was sent.

The compiler keeps statements small by binding lists and parameters, and ClickHouse enforces its
own `max_query_size`: the reader sends each statement without a check of its own. The size tests
hold the bound. They measure every statement each generated catalog sends, up to 65,537
encodings and including unfiltered reads of every field, as ClickHouse counts it: as the ClickHouse reader would send it, after the read's
sources are joined by `UNION ALL` and an each-new-row check's wait is added, with the answer's
`FORMAT` clause, its large array parameters moved into the request body and the 17 bytes of
`EXPLAIN ESTIMATE ` an estimate of it adds. The largest is 71,606 bytes, against ClickHouse's
default of 262,144; a parameter longer than 4 KiB always has a type the reader moves into the
request body. Larger catalogs and other query shapes can produce longer statements; ClickHouse
enforces the login's `max_query_size`. Reads over much larger catalogs can also pass the read's
memory limit while ClickHouse plans the query. When ClickHouse refuses a statement as longer than its login's
`max_query_size` (code 62, `SYNTAX_ERROR`, with `Max query size exceeded`), the read fails with
that reason and what to change: filter to fewer Observation events or spans, select fewer
attributes, or raise `max_query_size` for the reader's login. An each-new-row check then emits
nothing and keeps its cursor. Other syntax errors keep ClickHouse's own text. A test on ClickHouse
reads through a login whose settings profile sets `max_query_size` to 6,000 bytes: a raw read
and an each-new-row check fail with that reason, and the check keeps its cursor.

The span rollups' source reads each contribution's fields once, in one projection that its spans
of one contribution and of several both read, and it reads the same names and dimensions as the
query route for every type, slot and state.

See `events_of_up_to_121_fields_read_back_exactly_and_122_are_left_out`,
`nine_encodings_of_121_long_names_read_and_check_within_the_statement_limit`,
`seventeen_encodings_of_121_names_read_and_check_within_the_statement_limit`,
`tail_ints_floats_and_bools_read_exactly_past_256_attributes`,
`span_floats_and_bools_read_exactly_from_lists_past_256_attributes`,
`a_span_with_tail_fields_reads_its_name_route_and_states_from_the_tail`,
`field_states_exists_matches_records_with_a_tail_attribute_state_and_not_the_span_name`,
`a_span_update_keeps_the_earlier_value_unless_it_captured_or_truncated_its_own`,
`span_rollups_read_names_routes_and_status_codes_from_the_tail`,
`span_rollups_take_the_last_usable_tail_name_and_replace_statics_with_captured_values`,
`span_rollups_read_float_and_bool_tail_dimensions`,
`field_states_past_16_kib_are_left_out_of_reads_new_rows_and_exists`,
`field_states_of_a_merged_span_exist_when_the_merged_map_is_within_16_kib`,
`field_states_exists_reads_the_most_contributions_of_the_most_long_null_fields`,
`field_states_of_spans_of_disjoint_names_and_mixed_states_follow_the_codec_merge`,
`a_creator_and_updates_of_121_long_float_names_read_exactly_under_the_query_size`,
`events_whose_only_field_is_the_stamp_read_and_check_with_the_stamp`,
`thousands_of_event_encodings_read_and_check_within_the_statement_limit`,
`reads_and_checks_of_32_768_event_encodings_return_each_severity_exactly`,
`encodings_sharing_their_first_eight_id_bytes_read_alike_by_name_and_from_lists`,
`encodings_sharing_a_number_merge_their_lists_by_first_carrier`,
`span_field_states_exists_follows_the_last_encoding_sharing_a_number`,
`a_wide_span_and_a_narrow_event_sharing_a_number_read_each_others_metadata`,
`span_field_states_read_past_65_536_encodings`,
`a_statement_past_the_login_s_query_size_fails_with_what_to_change`,
`only_clickhouse_s_query_size_refusal_reads_as_a_statement_too_large`,
`the_statement_bytes_are_those_sent_after_large_arrays_move_into_the_body`,
`every_moved_array_shares_one_external_table_however_many_there_are`,
`a_split_array_moves_as_the_one_array_its_pieces_make`,
`a_parameter_that_is_not_one_whole_array_is_sent_as_it_is`,
`empty_pieces_spelled_with_whitespace_join_as_the_arrays_their_pieces_make`,
`an_array_parameter_without_its_one_closing_bracket_fails_instead_of_reading_empty`,
`a_split_array_goes_whole_in_one_external_table_and_other_form_reads_as_before`,
`a_split_string_array_reads_back_as_the_whole_array_sent_as_a_form_field`,
`arrays_moved_beside_a_split_one_read_back_as_form_fields_do`,
`the_rollup_source_reads_every_dimension_type_and_state_as_the_query_route_does`,
`typed_reads_of_catalogs_at_the_definition_limits_stay_under_clickhouse_s_query_size`,
`typed_reads_of_16_384_event_encodings_stay_under_clickhouse_s_query_size`,
`typed_reads_of_32_768_event_encodings_stay_under_clickhouse_s_query_size`,
`typed_reads_of_65_537_event_encodings_stay_under_clickhouse_s_query_size`,
`typed_rows_written_before_the_tail_columns_read_the_same_after_the_upgrade`,
`reads_of_up_to_eight_fields_name_no_tail_column_and_wider_ones_read_the_tail` and
`reads_of_up_to_eight_fields_run_on_a_schema_without_tail_columns`.

Verified by: [wide_typed_reads_clickhouse.rs](../../crates/struct-api/tests/wide_typed_reads_clickhouse.rs)
Verified by: [wide_typed_spans_clickhouse.rs](../../crates/struct-api/tests/wide_typed_spans_clickhouse.rs)
Verified by: [typed_statement_sizes.rs](../../crates/struct-api/tests/typed_statement_sizes.rs)
Verified by: [statement_limit_clickhouse.rs](../../crates/struct-api/tests/statement_limit_clickhouse.rs)
Verified by: [clickhouse.rs](../../crates/struct-api/src/store/telemetry/clickhouse.rs)
Verified by: [observation.rs](../../crates/struct-ql/src/compile/observation.rs)
Verified by: [arrays.rs](../../crates/struct-telemetry/src/client/arrays.rs)
Verified by: [request.rs](../../crates/struct-monitor-evaluator/src/clickhouse/request.rs)
Verified by: [tests.rs](../../crates/struct-monitor-evaluator/src/clickhouse/tests.rs)
Verified by: [external_arrays_clickhouse.rs](../../crates/struct-monitor-evaluator/tests/external_arrays_clickhouse.rs)
Verified by: [live.rs](../../crates/struct-telemetry/tests/live.rs)
Verified by: [tail_columns.rs](../../crates/struct-ql/tests/tail_columns.rs)
Verified by: [narrow_reads_before_tail_columns_clickhouse.rs](../../crates/struct-api/tests/narrow_reads_before_tail_columns_clickhouse.rs)

# Tiered storage

These rules apply when an installation gives ClickHouse a storage policy with a `hot` volume on local
disk and a `cold` volume on object storage (Azure Blob), and Struct's tables move parts to `cold` by
age. Recent data stays on local disk; older data is read from object storage through a local cache.

## STORE-TIER-1 — Write every insert to the local volume

Set `perform_ttl_move_on_insert` to `false` on the `cold` volume. By default, ClickHouse writes a part
whose rows are already older than the move age straight to object storage during the insert. A
late batch then depends on object storage being reachable: with it unreachable, each such insert
waited about five minutes and then failed with a timeout, which would hold the writer. With the
setting off, inserts land on `hot` and the background move takes them once object storage answers;
in the same outage every insert succeeded and the parts moved within ten seconds of recovery.

Verified by: Gap — Not implemented; the outage was measured against an emulator before implementation.

## STORE-TIER-2 — Move each part once and never merge on object storage

Set `prefer_not_to_merge` on the `cold` volume. A merge on object storage reads its inputs (from the
cache, or from the store) and uploads the whole result again, and the replaced parts are deleted
later. With merges allowed, a 20-minute run uploaded 1.6 GB more for 2 GB of data and made 596
deletes; with merges off, each part was uploaded once. Parts must therefore reach their final size
on `hot` before they move: choose a move age long enough for merges on local disk to build large
parts, because each moved part costs about 120 upload requests for its small files plus about 58
block uploads per GB.

Verified by: Gap — Not implemented; the request counts were measured against an emulator.

## STORE-TIER-3 — Keep the object disk's metadata with the hot data

ClickHouse keeps, for every moved part, local metadata that maps its files to objects. Keep it on
the same persistent disk as `hot` and include it in backups. Losing it does not raise an error: on
restart the moved parts are gone, and any older copies still on local disk can come back in their
place, so a table can silently answer with fewer rows. Restoring the metadata restored every row.
Object storage holds no copy of it.

Verified by: Gap — Not implemented; the loss and restore were measured against an emulator.

## STORE-TIER-4 — Bound a read of moved data when object storage is unreachable

Limit the object disk's retries (`max_tries`) so a read of moved data fails within the query's
deadline. With the defaults, a query over moved data waited about five minutes before failing with
a timeout while object storage was unreachable; with two tries it failed after about one minute.
Queries over data still on `hot`, and inserts, keep working through the outage.

Verified by: Gap — Not implemented; the timings were measured against an emulator.
