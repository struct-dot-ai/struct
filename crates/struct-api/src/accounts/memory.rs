//! Accounts in memory, for tests and for a server without PostgreSQL. One lock guards everything,
//! so each method is atomic.

use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use super::{
    AccountStore, AuditEvent, DeviceCodeRecord, DeviceStatus, Guarded, LinkKind, LinkRecord,
    Polled, Redeemed, Role, SessionRecord, UserRecord,
};
use crate::store::StoreError;

#[derive(Default)]
struct State {
    users: Vec<UserRecord>,
    sessions: Vec<SessionRecord>,
    links: Vec<LinkRecord>,
    audit: Vec<AuditEvent>,
    devices: Vec<DeviceCodeRecord>,
}

impl State {
    fn admins(&self) -> usize {
        self.users.iter().filter(|u| u.role == Role::Admin).count()
    }
}

/// Accounts kept in this process.
#[derive(Default)]
pub struct MemoryAccounts {
    state: Mutex<State>,
}

impl MemoryAccounts {
    pub fn new() -> Self {
        Self::default()
    }

    /// The audit log so far, oldest first.
    pub fn audit_log(&self) -> Vec<AuditEvent> {
        self.state.lock().unwrap().audit.clone()
    }
}

#[async_trait]
impl AccountStore for MemoryAccounts {
    async fn count_users(&self) -> Result<u64, StoreError> {
        Ok(self.state.lock().unwrap().users.len() as u64)
    }

    async fn insert_first_user(&self, user: UserRecord) -> Result<bool, StoreError> {
        let mut state = self.state.lock().unwrap();
        if !state.users.is_empty() {
            return Ok(false);
        }
        state.users.push(user);
        Ok(true)
    }

    async fn user_by_id(&self, id: &str) -> Result<Option<UserRecord>, StoreError> {
        let state = self.state.lock().unwrap();
        Ok(state.users.iter().find(|u| u.id == id).cloned())
    }

    async fn user_by_email(&self, email: &str) -> Result<Option<UserRecord>, StoreError> {
        let state = self.state.lock().unwrap();
        Ok(state.users.iter().find(|u| u.email == email).cloned())
    }

    async fn list_users(&self) -> Result<Vec<UserRecord>, StoreError> {
        let mut users = self.state.lock().unwrap().users.clone();
        users.sort_by(|a, b| {
            (a.role != Role::Admin, a.email.as_bytes())
                .cmp(&(b.role != Role::Admin, b.email.as_bytes()))
        });
        Ok(users)
    }

    async fn record_failed_password(
        &self,
        user_id: &str,
        max: i32,
        lock_until: DateTime<Utc>,
    ) -> Result<(), StoreError> {
        let mut state = self.state.lock().unwrap();
        if let Some(user) = state.users.iter_mut().find(|u| u.id == user_id) {
            user.failed_attempts += 1;
            if user.failed_attempts >= max {
                user.failed_attempts = 0;
                user.locked_until = Some(lock_until);
            }
        }
        Ok(())
    }

    async fn clear_failed_passwords(&self, user_id: &str) -> Result<(), StoreError> {
        let mut state = self.state.lock().unwrap();
        if let Some(user) = state.users.iter_mut().find(|u| u.id == user_id) {
            user.failed_attempts = 0;
        }
        Ok(())
    }

    async fn set_password(
        &self,
        user_id: &str,
        password_hash: &str,
        keep: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let mut state = self.state.lock().unwrap();
        let Some(user) = state.users.iter_mut().find(|u| u.id == user_id) else {
            return Ok(false);
        };
        user.password_hash = password_hash.to_owned();
        user.failed_attempts = 0;
        user.locked_until = None;
        user.updated_at = now;
        state
            .sessions
            .retain(|s| s.user_id != user_id || Some(s.id.as_str()) == keep);
        Ok(true)
    }

    async fn insert_session(&self, session: SessionRecord) -> Result<(), StoreError> {
        self.state.lock().unwrap().sessions.push(session);
        Ok(())
    }

    async fn session_by_token_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<(SessionRecord, UserRecord)>, StoreError> {
        let state = self.state.lock().unwrap();
        Ok(state
            .sessions
            .iter()
            .find(|s| s.token_hash == token_hash)
            .and_then(|s| {
                let user = state.users.iter().find(|u| u.id == s.user_id)?;
                Some((s.clone(), user.clone()))
            }))
    }

    async fn session_by_id(
        &self,
        id: &str,
    ) -> Result<Option<(SessionRecord, UserRecord)>, StoreError> {
        let state = self.state.lock().unwrap();
        Ok(state.sessions.iter().find(|s| s.id == id).and_then(|s| {
            let user = state.users.iter().find(|u| u.id == s.user_id)?;
            Some((s.clone(), user.clone()))
        }))
    }

    async fn touch_session(&self, id: &str, now: DateTime<Utc>) -> Result<(), StoreError> {
        let mut state = self.state.lock().unwrap();
        if let Some(session) = state.sessions.iter_mut().find(|s| s.id == id) {
            session.last_seen_at = session.last_seen_at.max(now);
        }
        Ok(())
    }

    async fn delete_session(&self, id: &str) -> Result<(), StoreError> {
        self.state.lock().unwrap().sessions.retain(|s| s.id != id);
        Ok(())
    }

    async fn insert_link(&self, link: LinkRecord) -> Result<(), StoreError> {
        self.state.lock().unwrap().links.push(link);
        Ok(())
    }

    async fn pending_links(
        &self,
        kind: LinkKind,
        now: DateTime<Utc>,
    ) -> Result<Vec<LinkRecord>, StoreError> {
        let state = self.state.lock().unwrap();
        let mut links: Vec<LinkRecord> = state
            .links
            .iter()
            .filter(|l| l.kind == kind && l.status(now) == "pending")
            .cloned()
            .collect();
        links.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
        Ok(links)
    }

    async fn revoke_link(
        &self,
        id: &str,
        kind: LinkKind,
        now: DateTime<Utc>,
    ) -> Result<Option<LinkRecord>, StoreError> {
        let mut state = self.state.lock().unwrap();
        let Some(link) = state
            .links
            .iter_mut()
            .find(|l| l.id == id && l.kind == kind && l.status(now) == "pending")
        else {
            return Ok(None);
        };
        link.revoked_at = Some(now);
        Ok(Some(link.clone()))
    }

    async fn redeem_link(
        &self,
        token_hash: &str,
        new_user: UserRecord,
        now: DateTime<Utc>,
    ) -> Result<Redeemed, StoreError> {
        let mut state = self.state.lock().unwrap();
        let Some(index) = state
            .links
            .iter()
            .position(|l| l.token_hash == token_hash && l.status(now) == "pending")
        else {
            return Ok(Redeemed::Invalid);
        };
        let link = state.links[index].clone();
        let redeemed = match link.kind {
            LinkKind::Invite => {
                if state.users.iter().any(|u| u.email == link.email) {
                    return Ok(Redeemed::EmailTaken);
                }
                let user = UserRecord {
                    email: link.email.clone(),
                    role: link.role,
                    ..new_user
                };
                state.users.push(user.clone());
                user
            }
            LinkKind::Reset => {
                let target = link.user_id.clone().unwrap_or_default();
                let Some(user) = state.users.iter_mut().find(|u| u.id == target) else {
                    return Ok(Redeemed::Invalid);
                };
                user.password_hash = new_user.password_hash;
                user.failed_attempts = 0;
                user.locked_until = None;
                user.updated_at = now;
                let user = user.clone();
                state.sessions.retain(|s| s.user_id != target);
                user
            }
        };
        state.links[index].used_at = Some(now);
        Ok(Redeemed::Done(redeemed))
    }

    async fn set_role(
        &self,
        user_id: &str,
        role: Role,
        now: DateTime<Utc>,
    ) -> Result<Guarded<UserRecord>, StoreError> {
        let mut state = self.state.lock().unwrap();
        let admins = state.admins();
        let Some(user) = state.users.iter_mut().find(|u| u.id == user_id) else {
            return Ok(Guarded::NotFound);
        };
        if user.role == Role::Admin && role != Role::Admin && admins <= 1 {
            return Ok(Guarded::LastAdmin);
        }
        user.role = role;
        user.updated_at = now;
        Ok(Guarded::Done(user.clone()))
    }

    async fn remove_user(&self, user_id: &str) -> Result<Guarded<UserRecord>, StoreError> {
        let mut state = self.state.lock().unwrap();
        let admins = state.admins();
        let Some(index) = state.users.iter().position(|u| u.id == user_id) else {
            return Ok(Guarded::NotFound);
        };
        if state.users[index].role == Role::Admin && admins <= 1 {
            return Ok(Guarded::LastAdmin);
        }
        let user = state.users.remove(index);
        state.sessions.retain(|s| s.user_id != user_id);
        state
            .links
            .retain(|l| l.user_id.as_deref() != Some(user_id));
        state
            .devices
            .retain(|d| d.user_id.as_deref() != Some(user_id));
        Ok(Guarded::Done(user))
    }

    async fn record_audit(&self, event: AuditEvent) -> Result<(), StoreError> {
        self.state.lock().unwrap().audit.push(event);
        Ok(())
    }

    async fn insert_device_code(
        &self,
        code: DeviceCodeRecord,
        max_pending: u64,
        now: DateTime<Utc>,
    ) -> Result<bool, StoreError> {
        let mut state = self.state.lock().unwrap();
        state
            .devices
            .retain(|d| d.expires_at > now - chrono::Duration::days(1));
        let pending = state
            .devices
            .iter()
            .filter(|d| d.status == DeviceStatus::Pending && d.expires_at > now)
            .count() as u64;
        if pending >= max_pending {
            return Ok(false);
        }
        state.devices.push(code);
        Ok(true)
    }

    async fn pending_device_code(
        &self,
        user_code_hash: &str,
        now: DateTime<Utc>,
    ) -> Result<Option<DeviceCodeRecord>, StoreError> {
        let state = self.state.lock().unwrap();
        Ok(state
            .devices
            .iter()
            .find(|d| {
                d.user_code_hash == user_code_hash
                    && d.status == DeviceStatus::Pending
                    && d.expires_at > now
            })
            .cloned())
    }

    async fn decide_device_code(
        &self,
        user_code_hash: &str,
        user_id: &str,
        approved: bool,
        now: DateTime<Utc>,
    ) -> Result<Option<DeviceCodeRecord>, StoreError> {
        let mut state = self.state.lock().unwrap();
        let Some(device) = state.devices.iter_mut().find(|d| {
            d.user_code_hash == user_code_hash
                && d.status == DeviceStatus::Pending
                && d.expires_at > now
        }) else {
            return Ok(None);
        };
        device.status = if approved {
            DeviceStatus::Approved
        } else {
            DeviceStatus::Denied
        };
        device.user_id = Some(user_id.to_owned());
        device.decided_at = Some(now);
        Ok(Some(device.clone()))
    }

    async fn poll_device_code(
        &self,
        device_code_hash: &str,
        session: SessionRecord,
        now: DateTime<Utc>,
    ) -> Result<Polled, StoreError> {
        let mut state = self.state.lock().unwrap();
        let Some(index) = state
            .devices
            .iter()
            .position(|d| d.device_code_hash == device_code_hash)
        else {
            return Ok(Polled::Unknown);
        };
        let device = &mut state.devices[index];
        if device.status == DeviceStatus::Redeemed {
            return Ok(Polled::Unknown);
        }
        if device.expires_at <= now {
            return Ok(Polled::Expired);
        }
        let early = device.last_polled_at.is_some_and(|at| {
            now < at + chrono::Duration::seconds(i64::from(device.interval_seconds))
        });
        device.last_polled_at = Some(now);
        if early {
            device.interval_seconds += 5;
            return Ok(Polled::SlowDown);
        }
        match device.status {
            DeviceStatus::Pending => Ok(Polled::Pending),
            DeviceStatus::Denied => Ok(Polled::Denied),
            DeviceStatus::Redeemed => Ok(Polled::Unknown),
            DeviceStatus::Approved => {
                let user_id = device.user_id.clone().unwrap_or_default();
                let Some(user) = state.users.iter().find(|u| u.id == user_id).cloned() else {
                    return Ok(Polled::Unknown);
                };
                state.devices[index].status = DeviceStatus::Redeemed;
                state.sessions.push(SessionRecord {
                    user_id: user.id.clone(),
                    ..session
                });
                Ok(Polled::Redeemed(user))
            }
        }
    }
}
