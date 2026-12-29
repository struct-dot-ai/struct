---
title: "Accounts"
description: "Make the first admin with the administrator key, then invite people as admins or members."
---

People sign in to Struct with an email address and a password. Applications, collectors and
agents use [keys](keys.md) instead.

Check `struct --version` first. The CLI examples require CLI 7 and use a
[self-hosted profile](quick-start.md#optional-cli-access) named `local`. After signing in,
check the server with `struct --profile local profile show`. CLI 6.1.0 has no profiles;
use the web app or HTTP API instead.

| Who | Signs in with | Can do |
|---|---|---|
| Admin | Email and password | Everything the administrator key can, including keys, people and notification groups |
| Member | Email and password | Read telemetry, monitors, SLOs, dashboards and Observations. Make and change monitors, SLOs and dashboards, and draft and publish Observations. A member's limits are the same as an API key's with every automation scope |
| Application, collector or agent | An [API key or ingest key](keys.md) | What the key's scopes allow |

A member who calls a route that needs an admin gets `403` with the code `admin_required`.

## Make the first admin

The administrator key makes the first account, once. The easiest way is the web app: open Struct
in a browser while it has no account, and it asks for the administrator key, your name, your email
address and a password. The key is used for that step only; the page does not keep it.

Or use the CLI, logged in with the administrator key:

```bash
struct --profile local setup admin --email ada@example.com --name Ada
```

It asks for the password twice without showing it. A password has 12 to 128 characters. To give
it on stdin instead, for example from an agent, add `--password-stdin`.

Or call the API:

```bash
curl -s -X POST $STRUCT_URL/api/auth/setup \
  -H "Authorization: Bearer $ADMIN_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"email": "ada@example.com", "name": "Ada", "password": "'"$PASSWORD"'"}' | jq .user
```

Once an account exists, setup answers `409` with the code `setup_done`.
`GET /api/auth/state` answers `{"setupRequired": true}` until then.

### The administrator key after setup

The administrator key is like the first-time password of other self-hosted tools: use it to make
the first admin, then sign in as that person. It keeps working with the API and the CLI, so
automation that uses it keeps running. It is also how you get back in if every admin is locked
out: it can make a [password reset link](#reset-a-password) for anyone.

Keep it in a secret store. To replace it, see [Keys](keys.md#give-your-own-administrator-key).

## Invite people

A self-hosted Struct sends no email. An invitation answers a one-time link. Send it to the person
privately: anyone with the link can use it once.

```bash
struct --profile local members invite grace@example.com --role member
```

In the web app, an admin opens **Members** from the account menu, chooses **Invite**, and copies the
link. The page shows it once. Admins also change roles, revoke invitations and remove people there.

The person opens the link and chooses a password. The link works for 7 days.
`struct --profile local members invites list` shows pending invitations and
`struct --profile local members invites revoke <id>` stops one at once.

The API routes are the same as Struct Cloud's:

| Route | What it does | Who may call it |
|---|---|---|
| `GET /api/members` | Everyone and their role, admins first | Anyone signed in, and the administrator key |
| `POST /api/members/invitations` | Invite `{"email", "role"}`. The answer holds `url` and `token`, once | Admins and the administrator key |
| `GET /api/members/invitations` | Pending invitations, newest first | The same |
| `DELETE /api/members/invitations/{invitation_id}` | Revoke a pending invitation | The same |
| `PATCH /api/members/{user_id}` | Change a role: `{"role": "admin"}` | The same |
| `DELETE /api/members/{user_id}` | Remove a person | The same |
| `POST /api/members/{user_id}/password-reset` | Make a password reset link | The same |

Nobody can change or remove their own membership (`409 self_change`). Struct always keeps one
admin (`409 last_admin`).

## Reset a password

```bash
struct --profile local members reset-password grace@example.com
```

In the web app, an admin chooses **Reset password** next to the person on **Members**.

This prints a one-time link that works for 7 days. Using it sets a new password and ends all of
that person's sessions.

### Change your own password

Open **Settings** from the gear at the foot of the sidebar, and choose **Update password** on
**Account**. It asks for your current password and the new one twice. You stay signed in there, and
are signed out everywhere else, in other browsers and the CLI. The API route is
`POST /api/auth/password` with `{"currentPassword", "newPassword"}`, for a signed-in person only.

## Sign in

These routes sign a person in, for a web page or any other program:

| Route | What it does |
|---|---|
| `POST /api/auth/sign-in` | `{"email", "password"}`. Starts a session |
| `GET /api/auth/session` | Who is signed in, and the session's CSRF token |
| `POST /api/auth/sign-out` | Ends the session |
| `POST /api/auth/links/accept` | `{"token", "password", "name"}` from an invitation or reset link. Starts a session |

A session is a cookie named `struct_session`. Pages can't read it (`HttpOnly`), browsers send it
only over HTTPS, or to `localhost` and `127.0.0.1` (`Secure`), and other sites can't send it with
their own forms (`SameSite=Lax`). Every change made with the cookie, anything other than `GET` or
`HEAD`, needs the session's CSRF token in the `x-struct-csrf` header. Without it, the answer is
`403` with the code `csrf_token_invalid`. A request with a key in `Authorization` uses the key,
whatever cookie comes with it.

A session ends:

- after 24 hours without use, or 7 days after sign-in, whichever comes first;
- at sign-out;
- when its person is removed, or their password changes or is reset.

After 5 wrong passwords in a row, an account refuses every password for 15 minutes. A wrong
password, a locked account and an unknown email get the same answer: `401` with the code
`invalid_credentials`.

## Sign in to the CLI

People with an account can sign the CLI in as themselves, without a key:

```bash
struct login --profile local --mode self-hosted --server https://struct.example.com --device
```

The CLI prints a link and a code such as `BCDF-GHJK`. Open the link on any device, sign in to
Struct, check that the code matches and approve it. The CLI then works with your role: an admin's
CLI can do what an admin can, and a member's what a member can. The code works for 10 minutes.

The CLI keeps a token of its own, which ends:

- after 30 days without use, or 90 days after sign-in;
- at `struct --profile local logout`, which signs it out on the server;
- when you are removed, or your password changes or is reset.

Only a person signed in to the web app can approve a code, and only for themselves. Agents and
other programs use [keys](keys.md); the [MCP server](mcp.md) takes keys only.

The device login follows RFC 8628, with the same paths as Struct Cloud:

| Route | What it does |
|---|---|
| `GET /.well-known/oauth-authorization-server` | Where the CLI asks for a code and polls |
| `POST /api/oauth/device/authorize` | A form with `client_id=struct-cli`. Answers the device code, the code to show and the link |
| `POST /api/oauth/token` | The CLI polls with its device code. Until approval: `400` with `authorization_pending`, `slow_down`, `access_denied` or `expired_token` |
| `POST /api/oauth/device/verify` | `{"userCode"}`: what asked for this code. Signed-in people only |
| `POST /api/oauth/device/approve` | `{"userCode", "approved"}`: approve or deny it for yourself. Signed-in people only |

At most 100 codes wait for approval at once; another request gets `429` with `Retry-After`.

## Saved queries

A person signed in can save an Explore query under a name, for one tab: Logs, Traces or Metrics.
A saved query is private unless its owner shares it with the team, which lets everyone list and
open it. Struct keeps the query without its time range, so it runs over the range in view when it
is opened. Keys can't reach these routes; they answer `401` to a key.

| Route | What it does |
|---|---|
| `GET /api/explore/saved-queries?signal=logs` | One tab's saved queries you can see, by name: your own and the team's |
| `POST /api/explore/saved-queries` | Save `{"name", "signal", "visibility", "document"}`. `visibility` is `private` (the default) or `team` |
| `PATCH /api/explore/saved-queries/{query_id}` | Change your own query's name, visibility, or document and tab |
| `DELETE /api/explore/saved-queries/{query_id}` | Delete your own query, or, as an admin, a team query |

Only the person who saved a query can change it. Someone else's private query answers `404`, as if
it didn't exist, also to an admin. A query that wouldn't run, or whose `signal` isn't the tab its
document opens in, answers `422` with the code `invalid_saved_query`. An installation keeps at
most 1,000 saved queries; a save past that answers `409` with the code `saved_queries_full`.

## What Struct keeps

Struct stores an Argon2id hash of each password, and a hash of each session's, each link's and
each device code's token, never the secrets themselves. It keeps a record of every sign-in,
sign-out, setup, invitation, role change, removal, password change and device login, with who did
it and the outcome, in the `account_audit` table and in its log. That record never holds a
password or a token.

The [MCP server](mcp.md) takes keys only. Agents get a key from an admin, made in the web app, with
the CLI or with the API ([Keys](keys.md)).
