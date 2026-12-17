//! `GET /api/me`: who the key or person that called is, and what they may change.

use http::StatusCode;
use serde::Serialize;

use crate::auth::Caller;
use crate::error::json_response;
use crate::server::{Ctx, HandlerFuture};

#[derive(Serialize)]
struct MeUser {
    id: String,
    name: Option<String>,
    email: Option<String>,
}

/// The hosted API's answer, without what describes accounts, memberships, billing or staff.
#[derive(Serialize)]
struct MeResponse {
    user: MeUser,
    /// `admin` for the administrator key; a person's role; a key with no person behind it has none.
    role: Option<&'static str>,
    /// The setup level: `admin` for the administrator key and an admin, `member` for a member and
    /// for an API key, which can change only what its scopes allow.
    permission: &'static str,
}

pub(crate) fn get_me(ctx: Ctx) -> HandlerFuture {
    Box::pin(async move {
        let caller = ctx.caller()?;
        if let Some(person) = crate::accounts::routes::me(&ctx, caller).await? {
            let role = person.role.as_str();
            return Ok(json_response(
                StatusCode::OK,
                &MeResponse {
                    user: MeUser {
                        id: person.id,
                        name: person.name,
                        email: Some(person.email),
                    },
                    role: Some(role),
                    permission: role,
                },
            ));
        }
        let (role, permission) = match caller {
            Caller::Admin { .. } => (Some("admin"), "admin"),
            _ => (None, "member"),
        };
        let user = MeUser {
            id: caller.actor(),
            name: None,
            email: None,
        };
        Ok(json_response(
            StatusCode::OK,
            &MeResponse {
                user,
                role,
                permission,
            },
        ))
    })
}
