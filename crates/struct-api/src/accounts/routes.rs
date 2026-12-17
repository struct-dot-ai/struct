//! The routes of accounts: setup, sign-in, sessions, invitations and members.
//!
//! The member routes have Struct Cloud's paths, fields and error codes. Self-hosted Struct sends
//! no email: creating an invitation or a password reset answers its one-time link, for an admin to
//! pass on.

use axum::response::Response;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, Utc};
use http::header::SET_COOKIE;
use http::{HeaderMap, HeaderValue, StatusCode};
use serde::Serialize;
use serde_json::Value;

use super::sign_in::{cookie, live_session};
use super::{
    new_id, new_token, normalize_email, password, user_id_of_actor, Accounts, Guarded, LinkKind,
    LinkRecord, Redeemed, Role, SessionKind, SessionRecord, UserRecord, ACTOR_PREFIX, LINK_PREFIX,
    SESSION_COOKIE, SESSION_PREFIX, USER_PREFIX,
};
use crate::auth::keys::key_hash;
use crate::auth::Caller;
use crate::error::{json_response, ApiError};
use crate::server::{Ctx, HandlerFuture};
use crate::time::serialize_datetime;
use crate::validation::{self as v, Issues, Path};

const INVALID_CREDENTIALS: &str = "The email or password is wrong, or the account is locked for a \
    while after too many wrong passwords. An admin can send you a password reset link.";
const LINK_INVALID: &str =
    "This link does not work: it was used, revoked or has expired. Ask an admin for a new one.";

// ── Answers ──

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct MemberView {
    user_id: String,
    email: String,
    name: Option<String>,
    role: &'static str,
    #[serde(serialize_with = "serialize_datetime")]
    joined_at: DateTime<Utc>,
}

impl From<&UserRecord> for MemberView {
    fn from(user: &UserRecord) -> Self {
        Self {
            user_id: user.id.clone(),
            email: user.email.clone(),
            name: user.name.clone(),
            role: user.role.as_str(),
            joined_at: user.created_at,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionView {
    user: MemberView,
    csrf_token: String,
    #[serde(serialize_with = "serialize_datetime")]
    expires_at: DateTime<Utc>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LinkView {
    id: String,
    email: String,
    role: &'static str,
    status: &'static str,
    #[serde(serialize_with = "serialize_datetime")]
    created_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_datetime")]
    expires_at: DateTime<Utc>,
    /// Only when the link is made: the one-time link and its token.
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<String>,
}

impl LinkView {
    fn of(link: &LinkRecord, now: DateTime<Utc>) -> Self {
        Self {
            id: link.id.clone(),
            email: link.email.clone(),
            role: link.role.as_str(),
            status: link.status(now),
            created_at: link.created_at,
            expires_at: link.expires_at,
            url: None,
            token: None,
        }
    }
}

// ── Helpers ──

pub(super) fn accounts(ctx: &Ctx) -> Result<&Accounts, ApiError> {
    ctx.app.accounts().ok_or_else(ApiError::not_found)
}

pub(super) fn store_failed(error: impl std::fmt::Display) -> ApiError {
    tracing::warn!(%error, "the account store failed");
    ApiError::credential_store_unavailable()
}

fn hash_failed(error: impl std::fmt::Display) -> ApiError {
    tracing::error!(%error, "could not hash a password");
    ApiError::internal()
}

pub(super) fn duration(std: std::time::Duration) -> chrono::Duration {
    chrono::Duration::from_std(std).unwrap_or(chrono::Duration::MAX)
}

/// What a session's CSRF token is: derived from its token, so only a page that can read the
/// session (through `GET /api/auth/session`) can learn it, and it needs no storage of its own.
fn csrf_for(token: &str) -> String {
    let digest = ring::digest::digest(
        &ring::digest::SHA256,
        format!("struct-csrf:{token}").as_bytes(),
    );
    URL_SAFE_NO_PAD.encode(digest.as_ref())
}

fn session_cookie(accounts: &Accounts, token: &str, max_age: i64) -> HeaderValue {
    let secure = if accounts.config().cookie_secure {
        "; Secure"
    } else {
        ""
    };
    HeaderValue::from_str(&format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}"
    ))
    .expect("a cookie of URL-safe text is a valid header")
}

/// Start a session for `user`: its answer, with the cookie that carries it.
async fn start_session(
    accounts: &Accounts,
    user: &UserRecord,
    now: DateTime<Utc>,
    status: StatusCode,
) -> Result<Response, ApiError> {
    let (token, token_hash) = new_token();
    let csrf = csrf_for(&token);
    let max = duration(accounts.config().session_max);
    let session = SessionRecord {
        id: new_id(SESSION_PREFIX),
        kind: SessionKind::Browser,
        user_id: user.id.clone(),
        token_hash,
        csrf_hash: key_hash(&csrf),
        created_at: now,
        last_seen_at: now,
        expires_at: now + max,
    };
    let expires_at = session.expires_at;
    accounts
        .store()
        .insert_session(session)
        .await
        .map_err(store_failed)?;
    let mut response = json_response(
        status,
        &SessionView {
            user: user.into(),
            csrf_token: csrf,
            expires_at,
        },
    );
    response.headers_mut().append(
        SET_COOKIE,
        session_cookie(accounts, &token, max.num_seconds()),
    );
    Ok(response)
}

/// The body's object, or a 422 for a body that is missing or not one.
pub(super) fn body_object<'a>(
    issues: &mut Issues,
    body: Option<&'a Value>,
) -> Result<&'a Value, ApiError> {
    let root = Path::body();
    match body {
        Some(body) if v::object(issues, &root, body).is_some() => Ok(body),
        Some(_) => Err(ApiError::validation(std::mem::take(issues).into_vec())),
        None => {
            issues.missing(&root, Value::Null);
            Err(ApiError::validation(std::mem::take(issues).into_vec()))
        }
    }
}

fn email_field(issues: &mut Issues, body: &Value) -> Option<String> {
    let (here, value) = v::required(issues, &Path::body(), body, "email", "email")?;
    let text = v::string(issues, &here, value, Some(3), Some(254))?;
    let email = normalize_email(&text);
    let valid = email
        .split_once('@')
        .is_some_and(|(local, domain)| !local.is_empty() && !domain.is_empty())
        && !email.chars().any(char::is_whitespace);
    if !valid {
        issues.value_error(&here, "value is not a valid email address", value.clone());
        return None;
    }
    Some(email)
}

fn password_field(issues: &mut Issues, body: &Value, alias: &str, name: &str) -> Option<String> {
    let (here, value) = v::required(issues, &Path::body(), body, alias, name)?;
    let text = v::string(issues, &here, value, None, None)?;
    if let Err(message) = password::check(&text) {
        issues.value_error(&here, &message, Value::String("<hidden>".into()));
        return None;
    }
    Some(text)
}

fn name_field(issues: &mut Issues, body: &Value) -> Option<Option<String>> {
    let object = body.as_object()?;
    match v::field(object, "name", "name") {
        None | Some((_, Value::Null)) => Some(None),
        Some((key, value)) => v::string(issues, &Path::body().key(key), value, Some(1), Some(255))
            .map(|name| Some(name.trim().to_owned()).filter(|name| !name.is_empty())),
    }
}

fn role_field(issues: &mut Issues, body: &Value) -> Option<Role> {
    let (here, value) = v::required(issues, &Path::body(), body, "role", "role")?;
    let names: Vec<&str> = Role::ALL.iter().map(|role| role.as_str()).collect();
    v::one_of(issues, &here, value, &names).and_then(|text| Role::parse(&text))
}

fn new_user(
    email: String,
    name: Option<String>,
    role: Role,
    password_hash: String,
    created_by: String,
    now: DateTime<Utc>,
) -> UserRecord {
    UserRecord {
        id: new_id(USER_PREFIX),
        email,
        name,
        role,
        password_hash,
        failed_attempts: 0,
        locked_until: None,
        created_by,
        created_at: now,
        updated_at: now,
    }
}

/// The person who called, when a person did.
pub(super) fn person_id(caller: &Caller) -> Option<&str> {
    match caller {
        Caller::Vouched(vouched) => user_id_of_actor(&vouched.actor),
        _ => None,
    }
}

/// Where the web app is, for links: the configured address, else this request's own.
pub(super) fn web_base(accounts: &Accounts, headers: &HeaderMap) -> String {
    if let Some(url) = &accounts.config().web_url {
        return url.trim_end_matches('/').to_owned();
    }
    let https = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|proto| proto.split(',').next().map(str::trim) == Some("https"));
    let host = headers
        .get(http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    format!("{}://{host}", if https { "https" } else { "http" })
}

async fn make_link(
    ctx: &Ctx,
    kind: LinkKind,
    email: String,
    role: Role,
    user_id: Option<String>,
) -> Result<Response, ApiError> {
    let accounts = accounts(ctx)?;
    let caller = ctx.caller()?;
    let now = ctx.app.clock().now();
    let (token, token_hash) = new_token();
    let link = LinkRecord {
        id: new_id(LINK_PREFIX),
        kind,
        email,
        role,
        user_id,
        token_hash,
        created_by: caller.actor(),
        created_at: now,
        expires_at: now + duration(accounts.config().link_lifetime),
        used_at: None,
        revoked_at: None,
    };
    accounts
        .store()
        .insert_link(link.clone())
        .await
        .map_err(store_failed)?;
    let target = link.user_id.as_deref().unwrap_or(&link.id);
    accounts
        .audit(now, &caller.actor(), kind.as_str(), Some(target), "ok")
        .await;
    let page = match kind {
        LinkKind::Invite => "join",
        LinkKind::Reset => "reset-password",
    };
    let mut view = LinkView::of(&link, now);
    view.url = Some(format!(
        "{}/{page}#token={token}",
        web_base(accounts, &ctx.headers)
    ));
    view.token = Some(token);
    Ok(json_response(StatusCode::CREATED, &view))
}

// ── Handlers ──

/// `GET /api/auth/state`: whether the first account is still to be made.
pub(crate) fn get_state(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let accounts = accounts(&ctx)?;
        let count = accounts.store().count_users().await.map_err(store_failed)?;
        Ok(json_response(
            StatusCode::OK,
            &serde_json::json!({ "setupRequired": count == 0 }),
        ))
    })
}

/// `POST /api/auth/setup`: the administrator key makes the first admin, and is signed in as them.
pub(crate) fn setup(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let accounts = accounts(&ctx)?;
        let caller = ctx.caller()?;
        let mut issues = Issues::new();
        let body = body_object(&mut issues, ctx.body.as_ref())?;
        let email = email_field(&mut issues, body);
        let name = name_field(&mut issues, body);
        let password = password_field(&mut issues, body, "password", "password");
        issues.finish()?;
        let (Some(email), Some(name), Some(password)) = (email, name, password) else {
            return Err(ApiError::internal());
        };
        let now = ctx.app.clock().now();
        let setup_done = || {
            ApiError::typed(
                StatusCode::CONFLICT,
                "setup_done",
                "This Struct has an account already. Sign in, or ask an admin to invite you.",
            )
        };
        if accounts.store().count_users().await.map_err(store_failed)? > 0 {
            return Err(setup_done());
        }
        let hash = accounts
            .hasher()
            .hash(&password)
            .await
            .map_err(hash_failed)?;
        let user = new_user(email, name, Role::Admin, hash, caller.actor(), now);
        if !accounts
            .store()
            .insert_first_user(user.clone())
            .await
            .map_err(store_failed)?
        {
            return Err(setup_done());
        }
        accounts
            .audit(now, &caller.actor(), "setup", Some(&user.id), "ok")
            .await;
        start_session(accounts, &user, now, StatusCode::CREATED).await
    })
}

/// `POST /api/auth/sign-in`: an email and a password start a session.
pub(crate) fn sign_in(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let accounts = accounts(&ctx)?;
        let mut issues = Issues::new();
        let body = body_object(&mut issues, ctx.body.as_ref())?;
        let email = v::required(&mut issues, &Path::body(), body, "email", "email")
            .and_then(|(here, value)| v::string(&mut issues, &here, value, Some(1), Some(254)));
        let password = v::required(&mut issues, &Path::body(), body, "password", "password")
            .and_then(|(here, value)| {
                v::string(
                    &mut issues,
                    &here,
                    value,
                    Some(1),
                    Some(password::MAX_LENGTH * 4),
                )
            });
        issues.finish()?;
        let (Some(email), Some(password)) = (email, password) else {
            return Err(ApiError::internal());
        };
        let email = normalize_email(&email);
        let now = ctx.app.clock().now();
        let refused = || {
            ApiError::typed(
                StatusCode::UNAUTHORIZED,
                "invalid_credentials",
                INVALID_CREDENTIALS,
            )
        };
        let Some(user) = accounts
            .store()
            .user_by_email(&email)
            .await
            .map_err(store_failed)?
        else {
            accounts
                .hasher()
                .verify_none(&password)
                .await
                .map_err(hash_failed)?;
            accounts
                .audit(now, "anonymous", "sign_in", None, "unknown_email")
                .await;
            return Err(refused());
        };
        let right = accounts
            .hasher()
            .verify(&password, &user.password_hash)
            .await
            .map_err(hash_failed)?;
        let actor = format!("{ACTOR_PREFIX}{}", user.id);
        if user.locked_until.is_some_and(|until| until > now) {
            accounts
                .audit(now, &actor, "sign_in", Some(&user.id), "locked")
                .await;
            return Err(refused());
        }
        if !right {
            let config = accounts.config();
            accounts
                .store()
                .record_failed_password(
                    &user.id,
                    config.max_failed_passwords,
                    now + duration(config.lockout),
                )
                .await
                .map_err(store_failed)?;
            accounts
                .audit(now, &actor, "sign_in", Some(&user.id), "wrong_password")
                .await;
            return Err(refused());
        }
        if user.failed_attempts > 0 {
            accounts
                .store()
                .clear_failed_passwords(&user.id)
                .await
                .map_err(store_failed)?;
        }
        accounts
            .audit(now, &actor, "sign_in", Some(&user.id), "ok")
            .await;
        start_session(accounts, &user, now, StatusCode::OK).await
    })
}

/// `POST /api/auth/sign-out`: end this session.
pub(crate) fn sign_out(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let accounts = accounts(&ctx)?;
        let caller = ctx.caller()?;
        let now = ctx.app.clock().now();
        accounts
            .store()
            .delete_session(caller.key_id())
            .await
            .map_err(store_failed)?;
        accounts
            .audit(now, &caller.actor(), "sign_out", person_id(caller), "ok")
            .await;
        let mut response = json_response(StatusCode::OK, &serde_json::json!({ "signedOut": true }));
        response
            .headers_mut()
            .append(SET_COOKIE, session_cookie(accounts, "", 0));
        Ok(response)
    })
}

/// `GET /api/auth/session`: who is signed in, and the CSRF token their changes carry.
pub(crate) fn get_session(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let accounts = accounts(&ctx)?;
        let now = ctx.app.clock().now();
        let token = cookie(&ctx.headers, SESSION_COOKIE).ok_or_else(ApiError::unauthorized)?;
        let (session, user) = live_session(accounts, token, SessionKind::Browser, now)
            .await?
            .ok_or_else(ApiError::unauthorized)?;
        Ok(json_response(
            StatusCode::OK,
            &SessionView {
                user: (&user).into(),
                csrf_token: csrf_for(token),
                expires_at: session.expires_at,
            },
        ))
    })
}

/// `POST /api/auth/password`: change your own password; your other sessions end.
pub(crate) fn change_password(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let accounts = accounts(&ctx)?;
        let caller = ctx.caller()?;
        let mut issues = Issues::new();
        let body = body_object(&mut issues, ctx.body.as_ref())?;
        let current = v::required(
            &mut issues,
            &Path::body(),
            body,
            "currentPassword",
            "current_password",
        )
        .and_then(|(here, value)| v::string(&mut issues, &here, value, Some(1), None));
        let new = password_field(&mut issues, body, "newPassword", "new_password");
        issues.finish()?;
        let (Some(current), Some(new)) = (current, new) else {
            return Err(ApiError::internal());
        };
        let now = ctx.app.clock().now();
        let (session, user) = accounts
            .store()
            .session_by_id(caller.key_id())
            .await
            .map_err(store_failed)?
            .ok_or_else(ApiError::unauthorized)?;
        if !accounts
            .hasher()
            .verify(&current, &user.password_hash)
            .await
            .map_err(hash_failed)?
        {
            accounts
                .audit(
                    now,
                    &caller.actor(),
                    "change_password",
                    Some(&user.id),
                    "wrong_password",
                )
                .await;
            return Err(ApiError::typed(
                StatusCode::FORBIDDEN,
                "invalid_credentials",
                "The current password is wrong.",
            ));
        }
        let hash = accounts.hasher().hash(&new).await.map_err(hash_failed)?;
        accounts
            .store()
            .set_password(&user.id, &hash, Some(&session.id), now)
            .await
            .map_err(store_failed)?;
        accounts
            .audit(
                now,
                &caller.actor(),
                "change_password",
                Some(&user.id),
                "ok",
            )
            .await;
        Ok(json_response(
            StatusCode::OK,
            &serde_json::json!({ "changed": true }),
        ))
    })
}

/// `POST /api/auth/links/accept`: use an invitation (join with a name and a password) or a
/// password reset link (a new password); either signs you in.
pub(crate) fn accept_link(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let accounts = accounts(&ctx)?;
        let mut issues = Issues::new();
        let body = body_object(&mut issues, ctx.body.as_ref())?;
        let token = v::required(&mut issues, &Path::body(), body, "token", "token")
            .and_then(|(here, value)| v::string(&mut issues, &here, value, Some(1), Some(256)));
        let name = name_field(&mut issues, body);
        let password = password_field(&mut issues, body, "password", "password");
        issues.finish()?;
        let (Some(token), Some(name), Some(password)) = (token, name, password) else {
            return Err(ApiError::internal());
        };
        let now = ctx.app.clock().now();
        let hash = accounts
            .hasher()
            .hash(&password)
            .await
            .map_err(hash_failed)?;
        let candidate = new_user(
            String::new(),
            name,
            Role::Member,
            hash,
            "invitation".into(),
            now,
        );
        match accounts
            .store()
            .redeem_link(&key_hash(token.trim()), candidate, now)
            .await
            .map_err(store_failed)?
        {
            Redeemed::Done(user) => {
                let actor = format!("{ACTOR_PREFIX}{}", user.id);
                accounts
                    .audit(now, &actor, "accept_link", Some(&user.id), "ok")
                    .await;
                start_session(accounts, &user, now, StatusCode::OK).await
            }
            Redeemed::Invalid => {
                accounts
                    .audit(now, "anonymous", "accept_link", None, "invalid_link")
                    .await;
                Err(ApiError::typed(
                    StatusCode::NOT_FOUND,
                    "link_invalid",
                    LINK_INVALID,
                ))
            }
            Redeemed::EmailTaken => Err(ApiError::typed(
                StatusCode::CONFLICT,
                "already_member",
                "That person is already a member of this Struct.",
            )),
        }
    })
}

/// `GET /api/members`: every person and their role, admins first.
pub(crate) fn list_members(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let accounts = accounts(&ctx)?;
        let users = accounts.store().list_users().await.map_err(store_failed)?;
        let members: Vec<MemberView> = users.iter().map(MemberView::from).collect();
        Ok(json_response(
            StatusCode::OK,
            &serde_json::json!({ "members": members }),
        ))
    })
}

/// `POST /api/members/invitations`: invite someone by email with a role; answers the link.
pub(crate) fn invite(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let accounts = accounts(&ctx)?;
        let mut issues = Issues::new();
        let body = body_object(&mut issues, ctx.body.as_ref())?;
        let email = email_field(&mut issues, body);
        let role = role_field(&mut issues, body);
        issues.finish()?;
        let (Some(email), Some(role)) = (email, role) else {
            return Err(ApiError::internal());
        };
        if accounts
            .store()
            .user_by_email(&email)
            .await
            .map_err(store_failed)?
            .is_some()
        {
            return Err(ApiError::typed(
                StatusCode::CONFLICT,
                "already_member",
                "That person is already a member of this Struct.",
            ));
        }
        make_link(&ctx, LinkKind::Invite, email, role, None).await
    })
}

/// `GET /api/members/invitations`: pending invitations, newest first.
pub(crate) fn list_invitations(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let accounts = accounts(&ctx)?;
        let now = ctx.app.clock().now();
        let links = accounts
            .store()
            .pending_links(LinkKind::Invite, now)
            .await
            .map_err(store_failed)?;
        let invitations: Vec<LinkView> = links.iter().map(|l| LinkView::of(l, now)).collect();
        Ok(json_response(
            StatusCode::OK,
            &serde_json::json!({ "invitations": invitations }),
        ))
    })
}

/// `DELETE /api/members/invitations/{invitation_id}`: revoke a pending invitation.
pub(crate) fn revoke_invitation(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let accounts = accounts(&ctx)?;
        let caller = ctx.caller()?;
        let now = ctx.app.clock().now();
        let id = ctx.param("invitation_id").to_owned();
        let Some(link) = accounts
            .store()
            .revoke_link(&id, LinkKind::Invite, now)
            .await
            .map_err(store_failed)?
        else {
            return Err(ApiError::typed(
                StatusCode::NOT_FOUND,
                "invitation_not_found",
                "That invitation was not found, or it is no longer pending.",
            ));
        };
        accounts
            .audit(now, &caller.actor(), "revoke_invitation", Some(&id), "ok")
            .await;
        Ok(json_response(StatusCode::OK, &LinkView::of(&link, now)))
    })
}

fn member_not_found() -> ApiError {
    ApiError::typed(
        StatusCode::NOT_FOUND,
        "member_not_found",
        "That person is not a member of this Struct.",
    )
}

fn self_change() -> ApiError {
    ApiError::typed(
        StatusCode::CONFLICT,
        "self_change",
        "You cannot change or remove your own membership here.",
    )
}

fn last_admin() -> ApiError {
    ApiError::typed(
        StatusCode::CONFLICT,
        "last_admin",
        "Struct needs at least one admin. Make someone else admin first.",
    )
}

/// `PATCH /api/members/{user_id}`: change a person's role; not your own, never the last admin's.
pub(crate) fn set_role(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let accounts = accounts(&ctx)?;
        let caller = ctx.caller()?;
        let mut issues = Issues::new();
        let body = body_object(&mut issues, ctx.body.as_ref())?;
        let role = role_field(&mut issues, body);
        issues.finish()?;
        let Some(role) = role else {
            return Err(ApiError::internal());
        };
        let user_id = ctx.param("user_id").to_owned();
        if person_id(caller) == Some(user_id.as_str()) {
            return Err(self_change());
        }
        let now = ctx.app.clock().now();
        let outcome = accounts
            .store()
            .set_role(&user_id, role, now)
            .await
            .map_err(store_failed)?;
        let result = match outcome {
            Guarded::Done(user) => Ok(json_response(StatusCode::OK, &MemberView::from(&user))),
            Guarded::NotFound => Err(member_not_found()),
            Guarded::LastAdmin => Err(last_admin()),
        };
        let outcome = if result.is_ok() {
            role.as_str()
        } else {
            "refused"
        };
        accounts
            .audit(now, &caller.actor(), "set_role", Some(&user_id), outcome)
            .await;
        result
    })
}

/// `DELETE /api/members/{user_id}`: remove a person; their sessions end at once.
pub(crate) fn remove_member(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let accounts = accounts(&ctx)?;
        let caller = ctx.caller()?;
        let user_id = ctx.param("user_id").to_owned();
        if person_id(caller) == Some(user_id.as_str()) {
            return Err(self_change());
        }
        let now = ctx.app.clock().now();
        let result = match accounts
            .store()
            .remove_user(&user_id)
            .await
            .map_err(store_failed)?
        {
            Guarded::Done(_) => Ok(json_response(
                StatusCode::OK,
                &serde_json::json!({ "userId": user_id, "removed": true }),
            )),
            Guarded::NotFound => Err(member_not_found()),
            Guarded::LastAdmin => Err(last_admin()),
        };
        let outcome = if result.is_ok() { "ok" } else { "refused" };
        accounts
            .audit(now, &caller.actor(), "remove", Some(&user_id), outcome)
            .await;
        result
    })
}

/// `POST /api/members/{user_id}/password-reset`: a one-time link to set a new password.
pub(crate) fn password_reset(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let accounts = accounts(&ctx)?;
        let user_id = ctx.param("user_id").to_owned();
        let user = accounts
            .store()
            .user_by_id(&user_id)
            .await
            .map_err(store_failed)?
            .ok_or_else(member_not_found)?;
        make_link(&ctx, LinkKind::Reset, user.email, user.role, Some(user.id)).await
    })
}

/// What `GET /api/me` says of a person: their id, name, email and role.
pub(crate) async fn me(ctx: &Ctx, caller: &Caller) -> Result<Option<UserRecord>, ApiError> {
    let (Some(accounts), Some(user_id)) = (ctx.app.accounts(), person_id(caller)) else {
        return Ok(None);
    };
    accounts
        .store()
        .user_by_id(user_id)
        .await
        .map_err(store_failed)
}

/// Whether a route's body may hold a password or a token: its validation errors never repeat
/// the input.
pub(crate) fn takes_secrets(path: &str) -> bool {
    path.starts_with("/auth/") || path.starts_with("/oauth/")
}

/// A handler whose validation errors leave out every input, as [`takes_secrets`] needs.
pub(crate) fn input_free(handler: HandlerFuture) -> HandlerFuture {
    Box::pin(async move {
        match handler.await {
            Err(error) if matches!(error.detail, crate::error::Detail::Validation(_)) => {
                Ok(crate::observations::request::input_free_error(error))
            }
            other => other,
        }
    })
}
