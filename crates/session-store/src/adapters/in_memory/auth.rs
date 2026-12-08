//! Auth storage for spec 02: orgs, members and `sst_` hashes come from the
//! config file and change only with a restart. Logins live in RAM, so a
//! restart signs every user out.

use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard},
};

use async_trait::async_trait;
use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

use crate::{
    auth::{
        ApiTokenKind, Clock, Role,
        handoff::HANDOFF_TTL,
        ports::{
            ApiTokenRow, AuthSessionRow, HandoffRow, HandoffStatus, IdentityStore, MembershipRow,
            NewApiToken, NewHandoff, ProviderProfile, RotateOutcome, StoreError, TokenStore,
            UserRow,
        },
    },
    config_file::{TenancyConfig, TokenConfig, TokenKind},
};

/// Must be a pure function of its input, hence UUIDv5: the id computed from
/// `[[members]]` at boot has to equal the one computed at sign-in, or the
/// member has no access. It also keeps ids the same across restarts.
pub fn user_id(provider: &str, provider_user_id: &str) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_URL,
        format!("{provider}:{provider_user_id}").as_bytes(),
    )
}

#[derive(Default)]
struct Logins {
    users: HashMap<Uuid, UserRow>,
    handoffs: HashMap<Uuid, HandoffRow>,
    /// Holds no revoked session: a missing one already means revoked.
    sessions: HashMap<Uuid, AuthSessionRow>,
}

impl Logins {
    /// Drops sessions that were never redeemed and no longer can be, and old
    /// handoffs. An expired handoff stays a while, so a late browser can still
    /// be sent back with `error=expired`.
    fn prune(&mut self, now: DateTime<Utc>) {
        self.handoffs
            .retain(|_, h| h.expires_at + HANDOFF_TTL > now);
        self.sessions
            .retain(|_, s| s.refresh_token_id.is_some() || s.created_at + HANDOFF_TTL > now);
    }
}

pub struct MemIdentityStore {
    /// Org id to name.
    orgs: HashMap<Uuid, String>,
    /// (org id, user id) to role.
    members: HashMap<(Uuid, Uuid), Role>,
    logins: Mutex<Logins>,
    clock: Clock,
}

impl MemIdentityStore {
    pub fn new(config: &TenancyConfig, clock: Clock) -> Self {
        Self {
            orgs: config.orgs.iter().map(|o| (o.id, o.name.clone())).collect(),
            members: config
                .members
                .iter()
                .filter_map(|m| {
                    // `TenancyConfig::parse` rejects unknown roles. In a config
                    // built any other way, one gives no access.
                    let role = config.role(&m.role)?;
                    Some(((m.org_id, user_id(&m.provider, &m.provider_user_id)), role))
                })
                .collect(),
            logins: Mutex::default(),
            clock,
        }
    }

    fn logins(&self) -> MutexGuard<'_, Logins> {
        self.logins.lock().expect("no panic while holding the lock")
    }
}

#[async_trait]
impl IdentityStore for MemIdentityStore {
    async fn upsert_oauth_user(&self, profile: &ProviderProfile) -> Result<UserRow, StoreError> {
        let user = UserRow {
            id: user_id(&profile.provider, &profile.provider_user_id),
            email: profile.email.clone(),
            username: profile.username.clone(),
        };
        self.logins().users.insert(user.id, user.clone());
        Ok(user)
    }

    async fn user(&self, user_id: Uuid) -> Result<Option<UserRow>, StoreError> {
        Ok(self.logins().users.get(&user_id).cloned())
    }

    async fn ensure_personal_org(&self, _: Uuid) -> Result<(), StoreError> {
        Ok(())
    }

    async fn membership(&self, org_id: Uuid, user_id: Uuid) -> Result<Option<Role>, StoreError> {
        Ok(self.members.get(&(org_id, user_id)).cloned())
    }

    async fn memberships(&self, user_id: Uuid) -> Result<Vec<MembershipRow>, StoreError> {
        let mut rows: Vec<_> = self
            .orgs
            .iter()
            .filter_map(|(org_id, name)| {
                Some(MembershipRow {
                    org_id: *org_id,
                    org_name: name.clone(),
                    role: self.members.get(&(*org_id, user_id))?.clone(),
                })
            })
            .collect();
        rows.sort_by(|a, b| (&a.org_name, a.org_id).cmp(&(&b.org_name, b.org_id)));
        Ok(rows)
    }

    async fn org_exists(&self, org_id: Uuid) -> Result<bool, StoreError> {
        Ok(self.orgs.contains_key(&org_id))
    }

    async fn create_handoff(&self, new: NewHandoff) -> Result<HandoffRow, StoreError> {
        let row = HandoffRow {
            id: Uuid::now_v7(),
            provider: new.provider,
            state: new.state,
            return_to: new.return_to,
            app_challenge: new.app_challenge,
            app_code_sha256: None,
            status: HandoffStatus::Pending,
            error_code: None,
            user_id: None,
            auth_session_id: None,
            expires_at: new.expires_at,
        };
        let mut logins = self.logins();
        logins.prune(self.clock.now());
        logins.handoffs.insert(row.id, row.clone());
        Ok(row)
    }

    async fn handoff(&self, id: Uuid) -> Result<Option<HandoffRow>, StoreError> {
        Ok(self.logins().handoffs.get(&id).cloned())
    }

    async fn handoff_by_state(&self, state: &str) -> Result<Option<HandoffRow>, StoreError> {
        let logins = self.logins();
        Ok(logins.handoffs.values().find(|h| h.state == state).cloned())
    }

    async fn set_handoff_status(
        &self,
        id: Uuid,
        status: HandoffStatus,
        error_code: Option<&str>,
    ) -> Result<(), StoreError> {
        if let Some(row) = self.logins().handoffs.get_mut(&id) {
            row.status = status;
            row.error_code = error_code.map(Into::into);
        }
        Ok(())
    }

    async fn mark_authorized(
        &self,
        id: Uuid,
        user_id: Uuid,
        auth_session_id: Uuid,
        app_code_sha256: &str,
    ) -> Result<(), StoreError> {
        if let Some(row) = self.logins().handoffs.get_mut(&id)
            && row.status == HandoffStatus::Pending
        {
            row.status = HandoffStatus::Authorized;
            row.user_id = Some(user_id);
            row.auth_session_id = Some(auth_session_id);
            row.app_code_sha256 = Some(app_code_sha256.into());
        }
        Ok(())
    }

    async fn take_redeemable(&self, id: Uuid) -> Result<Option<HandoffRow>, StoreError> {
        let now = self.clock.now();
        Ok(self
            .logins()
            .handoffs
            .get_mut(&id)
            .filter(|row| row.status == HandoffStatus::Authorized && row.expires_at > now)
            .map(|row| {
                row.status = HandoffStatus::Redeemed;
                row.clone()
            }))
    }

    async fn create_auth_session(&self, user_id: Uuid) -> Result<AuthSessionRow, StoreError> {
        let row = AuthSessionRow {
            id: Uuid::new_v4(),
            user_id,
            created_at: self.clock.now(),
            last_used_at: None,
            revoked_at: None,
            refresh_token_id: None,
            refresh_token_issued_at: None,
            previous_refresh_token_id: None,
            previous_refresh_token_grace_expires_at: None,
        };
        self.logins().sessions.insert(row.id, row.clone());
        Ok(row)
    }

    async fn auth_session(&self, id: Uuid) -> Result<Option<AuthSessionRow>, StoreError> {
        Ok(self.logins().sessions.get(&id).cloned())
    }

    async fn set_current_refresh(&self, id: Uuid, jti: Uuid) -> Result<(), StoreError> {
        let now = self.clock.now();
        if let Some(row) = self.logins().sessions.get_mut(&id) {
            row.refresh_token_id = Some(jti);
            row.refresh_token_issued_at = Some(now);
            row.previous_refresh_token_id = None;
            row.previous_refresh_token_grace_expires_at = None;
        }
        Ok(())
    }

    async fn rotate_refresh(
        &self,
        id: Uuid,
        old: Uuid,
        new: Uuid,
        overlap_secs: i64,
    ) -> Result<RotateOutcome, StoreError> {
        let now = self.clock.now();
        let mut logins = self.logins();
        let Some(row) = logins
            .sessions
            .get_mut(&id)
            .filter(|row| row.refresh_token_id == Some(old))
        else {
            return Ok(RotateOutcome::Lost);
        };
        row.refresh_token_id = Some(new);
        row.refresh_token_issued_at = Some(now);
        row.previous_refresh_token_id = Some(old);
        row.previous_refresh_token_grace_expires_at = Some(now + Duration::seconds(overlap_secs));
        Ok(RotateOutcome::Rotated { issued_at: now })
    }

    async fn revoke_auth_session(&self, id: Uuid) -> Result<(), StoreError> {
        self.logins().sessions.remove(&id);
        Ok(())
    }

    async fn touch_auth_session(&self, id: Uuid) -> Result<(), StoreError> {
        let now = self.clock.now();
        if let Some(row) = self.logins().sessions.get_mut(&id) {
            row.last_used_at = Some(now);
        }
        Ok(())
    }
}

/// The `[[tokens]]` of the config file. A token is active while it is listed.
pub struct StaticTokenStore {
    by_id: HashMap<Uuid, ApiTokenRow>,
    id_by_hash: HashMap<String, Uuid>,
}

impl StaticTokenStore {
    pub fn new(config: &TenancyConfig, clock: &Clock) -> Self {
        let created_at = clock.now();
        let row = |t: &TokenConfig| ApiTokenRow {
            id: t.id,
            org_id: t.org_id,
            kind: match t.kind {
                TokenKind::LocalServer => ApiTokenKind::LocalServer,
                TokenKind::Personal => ApiTokenKind::Personal,
            },
            name: t.name.clone(),
            prefix: String::new(),
            all_projects: t.all_projects,
            project_ids: t.project_ids.iter().copied().collect(),
            created_by: None,
            created_at,
            expires_at: None,
            revoked_at: None,
            last_used_at: None,
        };
        Self {
            by_id: config.tokens.iter().map(|t| (t.id, row(t))).collect(),
            id_by_hash: config
                .tokens
                .iter()
                .map(|t| (t.sha256.clone(), t.id))
                .collect(),
        }
    }
}

#[async_trait]
impl TokenStore for StaticTokenStore {
    async fn api_token_by_hash(&self, sha256_hex: &str) -> Result<Option<ApiTokenRow>, StoreError> {
        let id = self.id_by_hash.get(sha256_hex);
        Ok(id.and_then(|id| self.by_id.get(id)).cloned())
    }

    async fn api_token_by_id(&self, id: Uuid) -> Result<Option<ApiTokenRow>, StoreError> {
        Ok(self.by_id.get(&id).cloned())
    }

    async fn create_api_token(&self, _: NewApiToken) -> Result<ApiTokenRow, StoreError> {
        Err(StoreError::Unsupported)
    }

    async fn list_api_tokens(
        &self,
        _: Uuid,
        _: Option<Uuid>,
    ) -> Result<Vec<ApiTokenRow>, StoreError> {
        Err(StoreError::Unsupported)
    }

    async fn revoke_api_token(&self, _: Uuid, _: Uuid) -> Result<bool, StoreError> {
        Err(StoreError::Unsupported)
    }

    async fn touch_api_token(&self, _: Uuid) -> Result<(), StoreError> {
        Ok(())
    }
}
