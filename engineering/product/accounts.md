---
covers:
  - crates/struct-api/src/accounts/**
  - crates/struct-api/tests/accounts.rs
  - crates/struct-store/src/accounts.rs
  - crates/struct-store/migrations/0046_accounts.sql
  - crates/struct-store/tests/accounts_postgres.rs
  - cli/src/core/members.ts
  - docs/self-hosting/accounts.md
---
# Accounts

The [accounts guide](../../docs/self-hosting/accounts.md) explains how operators make the first
admin, invite people and reset passwords. These rules describe what a person, a page or a program
can rely on.

## ACCOUNT-1 — The administrator key makes the first account, then works as an API key only

The administrator key creates the first account and signs in to the web app only while no account
exists; afterwards it works as an API key only. Once an account exists, setup answers 409
`setup_done`, and the web app offers sign-in with an email and a password only. The key keeps
working as a bearer key with the API and the CLI, so existing automation and recovery keep working.

See `the_administrator_key_makes_the_first_admin_once_and_signs_them_in`.

Verified by: [accounts.rs](../../crates/struct-api/tests/accounts.rs)

## ACCOUNT-2 — A member never reaches an admin route

A session can call only what its role allows; a member never reaches a route marked admin. A
session carries its person's role, read again on every request. An admin may call what the
administrator key may. A member may call the routes of the six automation scopes and the routes for
anyone signed in, under the rules for API keys. Every other route answers a member 403
`admin_required`. No person reads an SDK's Observation configuration.

See `a_member_reaches_everyday_routes_and_never_an_admin_route`.

Verified by: [accounts.rs](../../crates/struct-api/tests/accounts.rs)

## ACCOUNT-3 — A change made with the cookie needs the CSRF token

A request signed in by cookie that changes something needs the CSRF header; a key request does not.
A request signed in by its session cookie, other than GET or HEAD, must carry the session's CSRF
token in `x-struct-csrf`; otherwise it gets 403 `csrf_token_invalid` and changes nothing. A request
with a key in `Authorization` signs in with the key, whatever cookie comes with it.

See `a_change_made_with_the_cookie_needs_the_csrf_token` and
`a_key_signs_in_as_before_and_a_session_route_takes_no_key`.

Verified by: [accounts.rs](../../crates/struct-api/tests/accounts.rs)

## ACCOUNT-4 — Five wrong passwords lock an account, and every refusal reads alike

Five wrong passwords lock the account for 15 minutes; unknown and known emails fail alike. The five
are in a row. A wrong password, a locked account and an unknown email get the same 401
`invalid_credentials`, after the same password hashing work.

See `five_wrong_passwords_lock_an_account_and_every_refusal_reads_alike`.

Verified by: [accounts.rs](../../crates/struct-api/tests/accounts.rs)

## ACCOUNT-5 — Invitation and reset links work once and expire after 7 days

Invitation and reset links work once and expire after 7 days; revoking one stops it at once. An
answer shows a link's token only when the link is made.

See `links_work_once_until_they_expire_or_are_revoked`.

Verified by: [accounts.rs](../../crates/struct-api/tests/accounts.rs)

## ACCOUNT-6 — Nobody changes their own role, and the last admin stays

Never change your own role, and never remove or demote the last admin. A person cannot change or
remove their own membership (409 `self_change`). No caller, the
administrator key included, can demote or remove the last admin (409 `last_admin`). In PostgreSQL
these checks run under one lock per schema, so two concurrent changes cannot both pass.

See `the_last_admin_stays_and_nobody_changes_their_own_membership`.

Verified by: [accounts.rs](../../crates/struct-api/tests/accounts.rs)

## ACCOUNT-7 — Removal and a new password end sessions at once

Removing a person or changing a password ends their sessions at once. Removing a person ends all
their sessions. Changing a password ends the person's other sessions, keeping the one that changed
it; using a reset link ends all of them. A session also ends after 24 hours without use, 7 days
after sign-in, and at sign-out.

See `removal_and_a_new_password_end_sessions_at_once` and
`a_session_ends_when_idle_too_long_or_at_sign_out`.

Verified by: [accounts.rs](../../crates/struct-api/tests/accounts.rs)
