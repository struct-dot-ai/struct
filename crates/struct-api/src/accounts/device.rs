//! Device login (RFC 8628) for the CLI, in Struct Cloud's shape.
//!
//! 1. `struct login --device` finds the device authorization endpoint in
//!    `/.well-known/oauth-authorization-server` and posts `client_id=struct-cli` there. It gets a
//!    device code to poll with and a short user code such as `BCDF-GHJK` to show.
//! 2. A person signed in to the web app (a browser session, never a CLI one) enters the code at
//!    `/device`: `POST /api/oauth/device/verify` shows what asked, `POST /api/oauth/device/approve`
//!    approves or denies it for themselves.
//! 3. The CLI polls `POST /api/oauth/token` with the device code at the interval it was given.
//!    Once approved, one poll gets a token of a new CLI session of that person
//!    ([`CLI_TOKEN_PREFIX`]); the code is then spent.
//!
//! The user code has 8 of 20 consonants (no vowels, so no words; no 0/O or 1/I), about 34.6 bits,
//! and waits [`AccountsConfig::device_code_lifetime`]. Only SHA-256 hashes of both codes are
//! kept. Errors of the two OAuth routes are RFC 6749 bodies: `{"error": "authorization_pending"}`.

use axum::response::Response;
use chrono::{DateTime, Utc};
use http::header::{CACHE_CONTROL, RETRY_AFTER};
use http::{HeaderValue, StatusCode};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Serialize;
use serde_json::{json, Value};

use super::routes::{accounts, body_object, duration, person_id, store_failed, web_base};
use super::{
    new_id, AccountsConfig, DeviceCodeRecord, DeviceStatus, Polled, Role, SessionKind,
    SessionRecord, ACTOR_PREFIX, CLI_TOKEN_PREFIX, DEVICE_PREFIX, SESSION_PREFIX,
};
use crate::auth::keys::{key_hash, random_text};
use crate::error::{json_response, ApiError};
use crate::server::{Ctx, HandlerFuture};
use crate::time::serialize_datetime;
use crate::validation::{self as v, Issues, Path};

/// The only client that may start a device login: Struct's CLI.
pub const CLIENT_ID: &str = "struct-cli";
/// The grant type of a device code poll.
pub const DEVICE_CODE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
/// The device authorization endpoint, as the metadata names it.
pub const DEVICE_AUTHORIZATION_PATH: &str = "/api/oauth/device/authorize";
/// The token endpoint, as the metadata names it.
pub const TOKEN_PATH: &str = "/api/oauth/token";
const USER_CODE_ALPHABET: &[u8; 20] = b"BCDFGHJKLMNPQRSTVWXZ";
const USER_CODE_LENGTH: usize = 8;
const POLL_INTERVAL_SECONDS: i32 = 5;
/// The longest device name kept, in characters.
const DEVICE_NAME_LENGTH: usize = 100;

/// A new user code, without its dash.
fn new_user_code() -> String {
    let random = SystemRandom::new();
    let mut code = String::with_capacity(USER_CODE_LENGTH);
    let mut byte = [0u8; 1];
    while code.len() < USER_CODE_LENGTH {
        random
            .fill(&mut byte)
            .expect("the system's random generator works");
        // 240 is the largest multiple of 20 a byte holds: no letter is likelier than another.
        if byte[0] < 240 {
            code.push(USER_CODE_ALPHABET[(byte[0] % 20) as usize] as char);
        }
    }
    code
}

/// `BCDFGHJK` as people read it: `BCDF-GHJK`.
fn shown(code: &str) -> String {
    format!("{}-{}", &code[..4], &code[4..])
}

/// A typed user code without spaces or dashes, in capitals, when it can be one.
pub fn normalize_user_code(text: &str) -> Option<String> {
    let code: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (code.len() == USER_CODE_LENGTH && code.bytes().all(|b| USER_CODE_ALPHABET.contains(&b)))
        .then_some(code)
}

fn user_code_hash(code: &str) -> String {
    key_hash(&format!("struct-device-user-code:{code}"))
}

/// An RFC 6749 answer, never cached.
fn oauth_answer(status: StatusCode, body: &Value) -> Response {
    let mut response = json_response(status, body);
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn oauth_error(error: &str) -> Response {
    oauth_answer(StatusCode::BAD_REQUEST, &json!({ "error": error }))
}

/// The fields of a form body, or of a JSON object's strings. A field sent twice is refused, as
/// RFC 6749 asks.
fn form_fields(body: Option<&Value>) -> Result<Vec<(String, String)>, Response> {
    let fields: Vec<(String, String)> = match body {
        Some(Value::String(text)) => form_urlencoded::parse(text.as_bytes())
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect(),
        Some(Value::Object(object)) => object
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
            .collect(),
        _ => Vec::new(),
    };
    for (index, (name, _)) in fields.iter().enumerate() {
        if fields[..index].iter().any(|(other, _)| other == name) {
            return Err(oauth_error("invalid_request"));
        }
    }
    Ok(fields)
}

fn field<'a>(fields: &'a [(String, String)], name: &str) -> Option<&'a str> {
    fields
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
        .filter(|value| !value.is_empty())
}

/// What a device name keeps: printable characters only, at most [`DEVICE_NAME_LENGTH`].
fn device_name(text: Option<&str>) -> Option<String> {
    let name: String = text?
        .chars()
        .filter(|c| !c.is_control())
        .take(DEVICE_NAME_LENGTH)
        .collect();
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// This server's own address, from the request, for the endpoints in the metadata.
fn server_base(ctx: &Ctx) -> String {
    let https = ctx
        .headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|proto| proto.split(',').next().map(str::trim) == Some("https"));
    let host = ctx
        .headers
        .get(http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    format!("{}://{host}", if https { "https" } else { "http" })
}

/// `GET /.well-known/oauth-authorization-server`: where the CLI asks for a device code and polls.
pub(crate) fn metadata(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        accounts(&ctx)?;
        let server = server_base(&ctx);
        Ok(json_response(
            StatusCode::OK,
            &json!({
                "issuer": server,
                "token_endpoint": format!("{server}{TOKEN_PATH}"),
                "device_authorization_endpoint": format!("{server}{DEVICE_AUTHORIZATION_PATH}"),
                "grant_types_supported": [DEVICE_CODE_GRANT],
                "response_types_supported": [],
                "token_endpoint_auth_methods_supported": ["none"],
            }),
        ))
    })
}

/// `POST /api/oauth/device/authorize`: a new device code for the CLI.
pub(crate) fn authorize(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let accounts = accounts(&ctx)?;
        let fields = match form_fields(ctx.body.as_ref()) {
            Ok(fields) => fields,
            Err(answer) => return Ok(answer),
        };
        let Some(client_id) = field(&fields, "client_id") else {
            return Ok(oauth_error("invalid_request"));
        };
        if client_id != CLIENT_ID {
            return Ok(oauth_error("invalid_client"));
        }
        if let Some(scope) = field(&fields, "scope") {
            if !scope
                .split(' ')
                .all(|word| matches!(word, "read" | "write" | "admin"))
            {
                return Ok(oauth_error("invalid_scope"));
            }
        }
        let config: &AccountsConfig = accounts.config();
        let now = ctx.app.clock().now();
        let device_code = random_text();
        let user_code = new_user_code();
        let code = DeviceCodeRecord {
            id: new_id(DEVICE_PREFIX),
            device_code_hash: key_hash(&device_code),
            user_code_hash: user_code_hash(&user_code),
            client_id: CLIENT_ID.into(),
            device_name: device_name(field(&fields, "device_name")),
            status: DeviceStatus::Pending,
            user_id: None,
            interval_seconds: POLL_INTERVAL_SECONDS,
            last_polled_at: None,
            created_at: now,
            expires_at: now + duration(config.device_code_lifetime),
            decided_at: None,
        };
        let id = code.id.clone();
        if !accounts
            .store()
            .insert_device_code(code, config.max_pending_device_codes, now)
            .await
            .map_err(store_failed)?
        {
            accounts
                .audit(now, "anonymous", "device_start", None, "too_many_pending")
                .await;
            let mut answer = oauth_answer(
                StatusCode::TOO_MANY_REQUESTS,
                &json!({ "error": "slow_down" }),
            );
            answer
                .headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from_static("60"));
            return Ok(answer);
        }
        accounts
            .audit(now, "anonymous", "device_start", Some(&id), "ok")
            .await;
        let verification_uri = format!("{}/device", web_base(accounts, &ctx.headers));
        let user_code = shown(&user_code);
        Ok(oauth_answer(
            StatusCode::OK,
            &json!({
                "device_code": device_code,
                "user_code": user_code,
                "verification_uri": verification_uri,
                "verification_uri_complete": format!("{verification_uri}?user_code={user_code}"),
                "expires_in": config.device_code_lifetime.as_secs(),
                "interval": POLL_INTERVAL_SECONDS,
            }),
        ))
    })
}

/// `POST /api/oauth/token`: one poll of a device code; once approved, the CLI's token.
pub(crate) fn token(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let accounts = accounts(&ctx)?;
        let fields = match form_fields(ctx.body.as_ref()) {
            Ok(fields) => fields,
            Err(answer) => return Ok(answer),
        };
        let Some(grant_type) = field(&fields, "grant_type") else {
            return Ok(oauth_error("invalid_request"));
        };
        if grant_type != DEVICE_CODE_GRANT {
            return Ok(oauth_error("unsupported_grant_type"));
        }
        if field(&fields, "client_id") != Some(CLIENT_ID) {
            return Ok(oauth_error("invalid_client"));
        }
        let Some(device_code) = field(&fields, "device_code") else {
            return Ok(oauth_error("invalid_request"));
        };
        let now = ctx.app.clock().now();
        let max = duration(accounts.config().cli_session_max);
        let token = format!("{CLI_TOKEN_PREFIX}{}", random_text());
        let session = SessionRecord {
            id: new_id(SESSION_PREFIX),
            kind: SessionKind::Cli,
            user_id: String::new(),
            token_hash: key_hash(&token),
            csrf_hash: key_hash(&random_text()),
            created_at: now,
            last_seen_at: now,
            expires_at: now + max,
        };
        let session_id = session.id.clone();
        let polled = accounts
            .store()
            .poll_device_code(&key_hash(device_code), session, now)
            .await
            .map_err(store_failed)?;
        Ok(match polled {
            Polled::Unknown => oauth_error("invalid_grant"),
            Polled::Expired => oauth_error("expired_token"),
            Polled::SlowDown => oauth_error("slow_down"),
            Polled::Pending => oauth_error("authorization_pending"),
            Polled::Denied => oauth_error("access_denied"),
            Polled::Redeemed(user) => {
                let actor = format!("{ACTOR_PREFIX}{}", user.id);
                accounts
                    .audit(now, &actor, "device_login", Some(&session_id), "ok")
                    .await;
                let scope = match user.role {
                    Role::Admin => "read write admin",
                    Role::Member => "read write",
                };
                oauth_answer(
                    StatusCode::OK,
                    &json!({
                        "access_token": token,
                        "token_type": "Bearer",
                        "expires_in": max.num_seconds(),
                        "scope": scope,
                    }),
                )
            }
        })
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DeviceView {
    user_code: String,
    client_id: String,
    device_name: Option<String>,
    #[serde(serialize_with = "serialize_datetime")]
    created_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_datetime")]
    expires_at: DateTime<Utc>,
}

fn invalid_user_code() -> ApiError {
    ApiError::typed(
        StatusCode::BAD_REQUEST,
        "invalid_user_code",
        "This code is wrong, has expired or was already used. Run `struct login --device` again \
         for a new one.",
    )
}

/// The user code of a body, as typed; `None` for a well-formed field that cannot be a code.
fn user_code_field(body: &Value, issues: &mut Issues) -> Option<Option<String>> {
    let text = v::required(issues, &Path::body(), body, "userCode", "user_code")
        .and_then(|(here, value)| v::string(issues, &here, value, Some(1), Some(64)))?;
    Some(normalize_user_code(&text))
}

/// Only a person signed in in a browser approves a device code: their id.
async fn browser_person(ctx: &Ctx) -> Result<String, ApiError> {
    let accounts = accounts(ctx)?;
    let caller = ctx.caller()?;
    let user_id = person_id(caller).ok_or_else(ApiError::unauthorized)?;
    let session = accounts
        .store()
        .session_by_id(caller.key_id())
        .await
        .map_err(store_failed)?;
    match session {
        Some((session, _)) if session.kind == SessionKind::Browser => Ok(user_id.to_owned()),
        _ => Err(ApiError::typed(
            StatusCode::FORBIDDEN,
            "browser_session_required",
            "Approve a device code in the web app, signed in there.",
        )),
    }
}

/// `POST /api/oauth/device/verify`: what asked for this user code, before it is approved.
pub(crate) fn verify(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let accounts = accounts(&ctx)?;
        let mut issues = Issues::new();
        let body = body_object(&mut issues, ctx.body.as_ref())?;
        let code = user_code_field(body, &mut issues);
        issues.finish()?;
        browser_person(&ctx).await?;
        let now = ctx.app.clock().now();
        let Some(Some(code)) = code else {
            return Err(invalid_user_code());
        };
        let device = accounts
            .store()
            .pending_device_code(&user_code_hash(&code), now)
            .await
            .map_err(store_failed)?
            .ok_or_else(invalid_user_code)?;
        Ok(json_response(
            StatusCode::OK,
            &DeviceView {
                user_code: shown(&code),
                client_id: device.client_id,
                device_name: device.device_name,
                created_at: device.created_at,
                expires_at: device.expires_at,
            },
        ))
    })
}

/// `POST /api/oauth/device/approve`: approve or deny a user code for yourself.
pub(crate) fn approve(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let accounts = accounts(&ctx)?;
        let mut issues = Issues::new();
        let body = body_object(&mut issues, ctx.body.as_ref())?;
        let code = user_code_field(body, &mut issues);
        let approved = v::required(&mut issues, &Path::body(), body, "approved", "approved")
            .and_then(|(here, value)| match value {
                Value::Bool(approved) => Some(*approved),
                other => {
                    issues.push(
                        "bool_type",
                        &here,
                        "Input should be a valid boolean",
                        other.clone(),
                        None,
                    );
                    None
                }
            });
        issues.finish()?;
        let user_id = browser_person(&ctx).await?;
        let (Some(Some(code)), Some(approved)) = (code, approved) else {
            return Err(invalid_user_code());
        };
        let now = ctx.app.clock().now();
        let actor = format!("{ACTOR_PREFIX}{user_id}");
        let Some(device) = accounts
            .store()
            .decide_device_code(&user_code_hash(&code), &user_id, approved, now)
            .await
            .map_err(store_failed)?
        else {
            accounts
                .audit(now, &actor, "device_decide", None, "invalid_user_code")
                .await;
            return Err(invalid_user_code());
        };
        let action = if approved {
            "device_approve"
        } else {
            "device_deny"
        };
        accounts
            .audit(now, &actor, action, Some(&device.id), "ok")
            .await;
        Ok(json_response(
            StatusCode::OK,
            &json!({
                "userCode": shown(&code),
                "approved": approved,
                "deviceName": device.device_name,
            }),
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_user_code_has_eight_consonants_and_reads_in_two_halves() {
        for _ in 0..200 {
            let code = new_user_code();
            assert_eq!(code.len(), 8);
            assert!(code.bytes().all(|b| USER_CODE_ALPHABET.contains(&b)));
            assert_eq!(normalize_user_code(&shown(&code)), Some(code.clone()));
            assert_eq!(
                normalize_user_code(&format!(" {} ", shown(&code).to_lowercase())),
                Some(code)
            );
        }
        assert_eq!(normalize_user_code("BCDF-GHJ"), None);
        assert_eq!(normalize_user_code("BCDF-GHJA"), None);
        assert_eq!(normalize_user_code("BCDF-GHJ0"), None);
    }

    #[test]
    fn a_field_sent_twice_is_refused_and_a_device_name_keeps_printable_text() {
        let body = Value::String("client_id=a&client_id=b".into());
        assert!(form_fields(Some(&body)).is_err());
        let body = Value::String("client_id=struct-cli&device_name=Struct+CLI%0Aon+x".into());
        let fields = form_fields(Some(&body)).unwrap();
        assert_eq!(field(&fields, "client_id"), Some("struct-cli"));
        assert_eq!(
            device_name(field(&fields, "device_name")).as_deref(),
            Some("Struct CLIon x")
        );
        assert_eq!(device_name(Some(&"x".repeat(300))).unwrap().len(), 100);
        assert_eq!(device_name(Some(" \u{7} ")), None);
    }
}
