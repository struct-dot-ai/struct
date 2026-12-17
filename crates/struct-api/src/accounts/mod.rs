//! Accounts: people who sign in to one installation with an email and a password.
//!
//! - **Roles.** An `admin` may do what the administrator key may. A `member` may do what an API key
//!   with every automation scope may (read telemetry, monitors, SLOs, dashboards and Observations;
//!   change monitors, SLOs and dashboards; draft and publish Observations), under the same rules
//!   as an API key. Neither reads an SDK's Observation configuration or sends telemetry.
//! - **The first account.** The administrator key creates it, once: the setup route refuses when
//!   any account exists. Afterwards the key is an API key only; it can still invite people and
//!   reset their passwords, which is how an installation whose admins are all locked out gets back
//!   in.
//! - **Sessions.** A signed-in person holds a session token in a cookie ([`SESSION_COOKIE`]). A
//!   change made with it needs the session's CSRF token in [`CSRF_HEADER`]. A session ends after
//!   [`AccountsConfig::session_idle`] without use, after [`AccountsConfig::session_max`] in all, at
//!   sign-out, and when its person is removed or their password changes.
//! - **The CLI.** `struct login --device` asks for a device code ([`device`]). A person signed in
//!   to the web app approves it for themselves, and the CLI's next poll gets a token of its own
//!   ([`CLI_TOKEN_PREFIX`]), sent as a bearer key: a session of kind [`SessionKind::Cli`] that acts
//!   with its person's role. It ends like any session, but after
//!   [`AccountsConfig::cli_session_idle`] without use and [`AccountsConfig::cli_session_max`] in
//!   all.
//! - **Links.** An invitation or a password reset is a one-time link, valid for
//!   [`AccountsConfig::link_lifetime`]. Its token sits after `#`, so it never reaches a server log.
//! - **Secrets.** Passwords are stored as Argon2id hashes ([`password`]); session, CSRF and link
//!   tokens only as SHA-256 hashes.
//!
//! The store is [`AccountStore`]: [`MemoryAccounts`] here, PostgreSQL in struct-store. A server
//! signs people in with [`AccountSignIn`], which hands every request that names a key to the
//! installation's keys and every other to the session it carries. [`AccountNames`] shows people
//! by the names they gave, wherever a view names who made something.

pub mod device;
pub mod memory;
mod names;
pub mod password;
pub mod routes;
pub mod sign_in;

pub use memory::MemoryAccounts;
pub use names::AccountNames;
pub use sign_in::AccountSignIn;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::auth::keys::{key_hash, random_text};
use crate::store::StoreError;

/// The cookie a session's token travels in.
pub const SESSION_COOKIE: &str = "struct_session";
/// The header a change made with a session carries its CSRF token in.
pub const CSRF_HEADER: &str = "x-struct-csrf";
/// What a person's changes are recorded as, before their id.
pub const ACTOR_PREFIX: &str = "user:";
/// The prefix of every session id, which stands where a key's id stands for a person's request.
pub const SESSION_PREFIX: &str = "ses_";
/// The prefix of every person's id.
pub const USER_PREFIX: &str = "user_";
/// The prefix of every invitation's and reset link's id.
pub const LINK_PREFIX: &str = "inv_";
/// The prefix of every device code's id.
pub const DEVICE_PREFIX: &str = "dev_";
/// How the token of a CLI session starts, so a bearer token is told from a key by its shape.
pub const CLI_TOKEN_PREFIX: &str = "ut-";

/// A person's role.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    Admin,
    Member,
}

impl Role {
    pub const ALL: [Role; 2] = [Role::Admin, Role::Member];

    pub fn as_str(self) -> &'static str {
        match self {
            Role::Admin => "admin",
            Role::Member => "member",
        }
    }

    pub fn parse(text: &str) -> Option<Role> {
        Role::ALL.into_iter().find(|role| role.as_str() == text)
    }
}

/// A person.
#[derive(Debug, Clone, PartialEq)]
pub struct UserRecord {
    /// [`USER_PREFIX`] and 32 hexadecimal digits.
    pub id: String,
    /// Trimmed and lowercase ([`normalize_email`]).
    pub email: String,
    pub name: Option<String>,
    pub role: Role,
    /// The Argon2id hash, in PHC string form.
    pub password_hash: String,
    /// Wrong passwords since the last right one or the last lock.
    pub failed_attempts: i32,
    /// Until when the account refuses every password, after too many wrong ones.
    pub locked_until: Option<DateTime<Utc>>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// How a session's token travels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    /// In the [`SESSION_COOKIE`] cookie of a browser; its changes carry the CSRF token.
    Browser,
    /// As a bearer token ([`CLI_TOKEN_PREFIX`]) of the CLI, from an approved device code.
    Cli,
}

impl SessionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionKind::Browser => "browser",
            SessionKind::Cli => "cli",
        }
    }

    pub fn parse(text: &str) -> Option<SessionKind> {
        match text {
            "browser" => Some(SessionKind::Browser),
            "cli" => Some(SessionKind::Cli),
            _ => None,
        }
    }
}

/// A signed-in session. Only hashes of its tokens are kept.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionRecord {
    /// [`SESSION_PREFIX`] and 32 hexadecimal digits.
    pub id: String,
    pub kind: SessionKind,
    pub user_id: String,
    pub token_hash: String,
    pub csrf_hash: String,
    pub created_at: DateTime<Utc>,
    pub last_seen_at: DateTime<Utc>,
    /// The absolute end; the idle end is `last_seen_at` plus the idle limit.
    pub expires_at: DateTime<Utc>,
}

/// What a link does when it is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    /// Join as a new person with the link's role.
    Invite,
    /// Set a new password for the link's person.
    Reset,
}

impl LinkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            LinkKind::Invite => "invite",
            LinkKind::Reset => "reset",
        }
    }

    pub fn parse(text: &str) -> Option<LinkKind> {
        match text {
            "invite" => Some(LinkKind::Invite),
            "reset" => Some(LinkKind::Reset),
            _ => None,
        }
    }
}

/// An invitation or a password reset link.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkRecord {
    /// [`LINK_PREFIX`] and 32 hexadecimal digits.
    pub id: String,
    pub kind: LinkKind,
    pub email: String,
    pub role: Role,
    /// The person a reset is for.
    pub user_id: Option<String>,
    pub token_hash: String,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub used_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
}

impl LinkRecord {
    /// `pending`, `accepted`, `revoked` or `expired`.
    pub fn status(&self, now: DateTime<Utc>) -> &'static str {
        if self.used_at.is_some() {
            "accepted"
        } else if self.revoked_at.is_some() {
            "revoked"
        } else if self.expires_at <= now {
            "expired"
        } else {
            "pending"
        }
    }
}

/// One line of the audit log. It never holds a password or a token.
#[derive(Debug, Clone, PartialEq)]
pub struct AuditEvent {
    pub at: DateTime<Utc>,
    /// `user:<id>`, `token:<key id>`, or `anonymous` for a sign-in that named no account.
    pub actor: String,
    /// Such as `sign_in`, `invite`, `set_role`.
    pub action: String,
    /// A user id or an invitation id.
    pub target: Option<String>,
    /// `ok`, or why it was refused, such as `wrong_password`.
    pub outcome: String,
}

/// Where a device code stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceStatus {
    /// Waiting for a person to approve or deny it.
    Pending,
    Approved,
    Denied,
    /// Approved, and its token was given out.
    Redeemed,
}

impl DeviceStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            DeviceStatus::Pending => "pending",
            DeviceStatus::Approved => "approved",
            DeviceStatus::Denied => "denied",
            DeviceStatus::Redeemed => "redeemed",
        }
    }

    pub fn parse(text: &str) -> Option<DeviceStatus> {
        match text {
            "pending" => Some(DeviceStatus::Pending),
            "approved" => Some(DeviceStatus::Approved),
            "denied" => Some(DeviceStatus::Denied),
            "redeemed" => Some(DeviceStatus::Redeemed),
            _ => None,
        }
    }
}

/// A device code (RFC 8628): what the CLI polls with, and the short code a person approves.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceCodeRecord {
    /// [`DEVICE_PREFIX`] and 32 hexadecimal digits.
    pub id: String,
    /// SHA-256 of the device code, which only the CLI holds.
    pub device_code_hash: String,
    /// SHA-256 of the user code without its dash.
    pub user_code_hash: String,
    pub client_id: String,
    /// What the CLI called itself, such as `Struct CLI on build-7`; shown when approving.
    pub device_name: Option<String>,
    pub status: DeviceStatus,
    /// Who approved or denied it.
    pub user_id: Option<String>,
    /// The least time between two polls, in seconds; it grows after `slow_down`.
    pub interval_seconds: i32,
    pub last_polled_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub decided_at: Option<DateTime<Utc>>,
}

/// What one poll of a device code found.
#[derive(Debug, Clone, PartialEq)]
pub enum Polled {
    /// No device code has this hash, it was redeemed already, or its person was removed.
    Unknown,
    Expired,
    /// Polled sooner than its interval allows; the interval grew by 5 seconds.
    SlowDown,
    Pending,
    Denied,
    /// Approved: the session was inserted for this person and the code is spent.
    Redeemed(UserRecord),
}

/// What a change guarded by the last-admin rule found.
#[derive(Debug, Clone, PartialEq)]
pub enum Guarded<T> {
    Done(T),
    NotFound,
    /// It would leave no admin.
    LastAdmin,
}

/// What using a link found.
#[derive(Debug, Clone, PartialEq)]
pub enum Redeemed {
    /// The new person, or the person whose password was reset.
    Done(UserRecord),
    /// No pending link has this token: unknown, used, revoked or expired.
    Invalid,
    /// An invitation for an email a person already has.
    EmailTaken,
}

/// Where the people, their sessions, their links and the audit log are kept. Every method is one
/// atomic change or one consistent read.
#[async_trait]
pub trait AccountStore: Send + Sync + 'static {
    /// How many people there are.
    async fn count_users(&self) -> Result<u64, StoreError>;
    /// Insert the first person; `false`, inserting nothing, when anyone exists.
    async fn insert_first_user(&self, user: UserRecord) -> Result<bool, StoreError>;
    async fn user_by_id(&self, id: &str) -> Result<Option<UserRecord>, StoreError>;
    /// By the email as [`normalize_email`] writes it.
    async fn user_by_email(&self, email: &str) -> Result<Option<UserRecord>, StoreError>;
    /// Every person, admins first, then by email.
    async fn list_users(&self) -> Result<Vec<UserRecord>, StoreError>;
    /// Count a wrong password; at `max` of them, lock the account until `lock_until` and start
    /// counting again.
    async fn record_failed_password(
        &self,
        user_id: &str,
        max: i32,
        lock_until: DateTime<Utc>,
    ) -> Result<(), StoreError>;
    /// Forget the wrong passwords after a right one.
    async fn clear_failed_passwords(&self, user_id: &str) -> Result<(), StoreError>;
    /// Set a password, unlock the account and end every session of the person except `keep`;
    /// `false` when there is no such person.
    async fn set_password(
        &self,
        user_id: &str,
        password_hash: &str,
        keep: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError>;
    async fn insert_session(&self, session: SessionRecord) -> Result<(), StoreError>;
    /// The session with this token hash, and its person.
    async fn session_by_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<(SessionRecord, UserRecord)>, StoreError>;
    /// The session with this id, and its person.
    async fn session_by_id(
        &self,
        id: &str,
    ) -> Result<Option<(SessionRecord, UserRecord)>, StoreError>;
    /// Record that the session was used at `now`.
    async fn touch_session(&self, id: &str, now: DateTime<Utc>) -> Result<(), StoreError>;
    async fn delete_session(&self, id: &str) -> Result<(), StoreError>;
    async fn insert_link(&self, link: LinkRecord) -> Result<(), StoreError>;
    /// Pending links of `kind`, newest first.
    async fn pending_links(
        &self,
        kind: LinkKind,
        now: DateTime<Utc>,
    ) -> Result<Vec<LinkRecord>, StoreError>;
    /// Revoke a pending link of `kind`: the link as it is now, or `None` when no pending one has
    /// this id.
    async fn revoke_link(
        &self,
        id: &str,
        kind: LinkKind,
        now: DateTime<Utc>,
    ) -> Result<Option<LinkRecord>, StoreError>;
    /// Use a pending link, once. An invitation inserts `new_user` with the link's email and role;
    /// a reset sets its person's password to `new_user.password_hash`, unlocks the account and
    /// ends the person's sessions.
    async fn redeem_link(
        &self,
        token_hash: &str,
        new_user: UserRecord,
        now: DateTime<Utc>,
    ) -> Result<Redeemed, StoreError>;
    /// Change a person's role, refusing to demote the last admin.
    async fn set_role(
        &self,
        user_id: &str,
        role: Role,
        now: DateTime<Utc>,
    ) -> Result<Guarded<UserRecord>, StoreError>;
    /// Remove a person and their sessions, refusing to remove the last admin.
    async fn remove_user(&self, user_id: &str) -> Result<Guarded<UserRecord>, StoreError>;
    async fn record_audit(&self, event: AuditEvent) -> Result<(), StoreError>;
    /// Insert a device code, first deleting codes that expired a day ago or more; `false`,
    /// inserting nothing, when `max_pending` unexpired codes already wait.
    async fn insert_device_code(
        &self,
        code: DeviceCodeRecord,
        max_pending: u64,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError>;
    /// The pending, unexpired device code with this user code hash.
    async fn pending_device_code(
        &self,
        user_code_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<DeviceCodeRecord>, StoreError>;
    /// Approve or deny the pending, unexpired device code with this user code hash, as
    /// `user_id`; the code as it is now, or `None` when no such code waits.
    async fn decide_device_code(
        &self,
        user_code_hash: &str,
        user_id: &str,
        approved: bool,
        now: DateTime<Utc>,
    ) -> Result<Option<DeviceCodeRecord>, StoreError>;
    /// Poll a device code once. When it is approved, insert `session` for its person (whose id
    /// the store fills in) and spend the code, in one change.
    async fn poll_device_code(
        &self,
        device_code_hash: &str,
        session: SessionRecord,
        now: DateTime<Utc>,
    ) -> Result<Polled, StoreError>;
}

/// How accounts behave.
#[derive(Debug, Clone)]
pub struct AccountsConfig {
    /// The web app's address, for invitation and reset links. Without one, a link uses the
    /// address its request was sent to.
    pub web_url: Option<String>,
    /// Whether the session cookie is marked `Secure`. Browsers keep such a cookie only over HTTPS,
    /// and over plain HTTP to localhost.
    pub cookie_secure: bool,
    pub session_idle: Duration,
    pub session_max: Duration,
    pub link_lifetime: Duration,
    /// Wrong passwords in a row before an account locks.
    pub max_failed_passwords: i32,
    pub lockout: Duration,
    /// How long a CLI session may go unused, and how long it lasts in all.
    pub cli_session_idle: Duration,
    pub cli_session_max: Duration,
    /// How long a device code waits for approval.
    pub device_code_lifetime: Duration,
    /// The most device codes that may wait at once; another start gets 429.
    pub max_pending_device_codes: u64,
}

impl Default for AccountsConfig {
    fn default() -> Self {
        Self {
            web_url: None,
            cookie_secure: true,
            session_idle: Duration::from_secs(24 * 3600),
            session_max: Duration::from_secs(7 * 24 * 3600),
            link_lifetime: Duration::from_secs(7 * 24 * 3600),
            max_failed_passwords: 5,
            lockout: Duration::from_secs(15 * 60),
            cli_session_idle: Duration::from_secs(30 * 24 * 3600),
            cli_session_max: Duration::from_secs(90 * 24 * 3600),
            device_code_lifetime: Duration::from_secs(10 * 60),
            max_pending_device_codes: 100,
        }
    }
}

/// The accounts of one installation: their store, their settings, and the password hasher.
#[derive(Clone)]
pub struct Accounts {
    store: Arc<dyn AccountStore>,
    config: AccountsConfig,
    hasher: password::Hasher,
}

impl Accounts {
    pub fn new(store: Arc<dyn AccountStore>, config: AccountsConfig) -> Self {
        Self {
            store,
            config,
            hasher: password::Hasher::default(),
        }
    }

    pub fn store(&self) -> &dyn AccountStore {
        self.store.as_ref()
    }

    pub fn config(&self) -> &AccountsConfig {
        &self.config
    }

    pub fn hasher(&self) -> &password::Hasher {
        &self.hasher
    }

    /// Log an audit line and keep it; a store failure is logged, never answered.
    pub async fn audit(
        &self,
        at: DateTime<Utc>,
        actor: &str,
        action: &str,
        target: Option<&str>,
        outcome: &str,
    ) {
        tracing::info!(
            target: "struct_api::audit",
            actor, action, target = target.unwrap_or("-"), outcome,
            "account change"
        );
        let event = AuditEvent {
            at,
            actor: actor.to_owned(),
            action: action.to_owned(),
            target: target.map(str::to_owned),
            outcome: outcome.to_owned(),
        };
        if let Err(error) = self.store.record_audit(event).await {
            tracing::warn!(%error, "could not keep an audit line");
        }
    }

    /// Whether a session is still live at `now`.
    pub fn session_live(&self, session: &SessionRecord, now: DateTime<Utc>) -> bool {
        let idle = match session.kind {
            SessionKind::Browser => self.config.session_idle,
            SessionKind::Cli => self.config.cli_session_idle,
        };
        let idle = chrono::Duration::from_std(idle).unwrap_or(chrono::Duration::MAX);
        now < session.expires_at && now < session.last_seen_at + idle
    }
}

/// A new secret token and what is stored of it.
pub fn new_token() -> (String, String) {
    let token = random_text();
    let hash = key_hash(&token);
    (token, hash)
}

/// A new id: `prefix` and 32 hexadecimal digits.
pub fn new_id(prefix: &str) -> String {
    format!("{prefix}{}", uuid::Uuid::new_v4().simple())
}

/// An email address as accounts compare it: trimmed and lowercase.
pub fn normalize_email(email: &str) -> String {
    email.trim().to_lowercase()
}

/// The person a request's caller is, by the actor [`AccountSignIn`] recorded.
pub fn user_id_of_actor(actor: &str) -> Option<&str> {
    actor.strip_prefix(ACTOR_PREFIX)
}
