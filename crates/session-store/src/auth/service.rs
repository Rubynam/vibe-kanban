//! [`AuthService`]: the one [`Authenticator`], and the operations that issue
//! or end credentials. Every fact that can be revoked is read from a store on
//! every call; nothing is cached.

use std::{collections::BTreeSet, sync::Arc};

use async_trait::async_trait;
use chrono::Duration;
use uuid::Uuid;

use crate::{
    auth::{
        authenticator::{AuthError, Authenticator, InvalidReason, Resource},
        clock::Clock,
        context::{ApiTokenKind, AuthContext, Principal, ProjectScope, Role, Scope, UserIdentity},
        jwt::{AgentGrant, AgentToken, JwtService, TokenPair},
        ports::{
            ApiTokenRow, AuthSessionRow, IdentityStore, MembershipRow, RotateOutcome,
            SessionLocator, TokenStore, UserRow,
        },
        sst::{SST_PREFIX, sha256_hex},
    },
    config::AuthConfig,
};

const MAX_SESSION_INACTIVITY: Duration = Duration::days(365);

pub struct AuthService {
    identity: Arc<dyn IdentityStore>,
    tokens: Arc<dyn TokenStore>,
    /// `None` until a record store exists. Agent tokens are then neither
    /// issued nor accepted.
    sessions: Option<Arc<dyn SessionLocator>>,
    jwt: Arc<JwtService>,
    refresh_overlap_secs: i64,
    clock: Clock,
}

impl AuthService {
    pub fn new(
        identity: Arc<dyn IdentityStore>,
        tokens: Arc<dyn TokenStore>,
        sessions: Option<Arc<dyn SessionLocator>>,
        jwt: Arc<JwtService>,
        cfg: &AuthConfig,
        clock: Clock,
    ) -> Self {
        Self {
            identity,
            tokens,
            sessions,
            jwt,
            refresh_overlap_secs: cfg.refresh_token_overlap_secs,
            clock,
        }
    }

    /// Whether the agent-token endpoint can be mounted.
    pub fn issues_agent_tokens(&self) -> bool {
        self.sessions.is_some()
    }

    /// Rotates a refresh token. Replaying an old one revokes its session.
    pub async fn refresh(&self, refresh_token: &str) -> Result<TokenPair, AuthError> {
        let claims = self.jwt.verify_refresh(refresh_token)?;
        let (user_id, sid) = (claims.user_id, claims.auth_session_id);
        let mut session = self.live_session(sid, user_id).await?;

        if session.refresh_token_id == Some(claims.jti) {
            let new = Uuid::new_v4();
            let outcome = self
                .identity
                .rotate_refresh(sid, claims.jti, new, self.refresh_overlap_secs)
                .await?;
            if let RotateOutcome::Rotated { issued_at } = outcome {
                self.touch_session(sid).await;
                return self
                    .jwt
                    .user_pair(user_id, sid, &claims.provider, new, issued_at);
            }
            // A concurrent refresh won: this token is now the previous one.
            session = self.live_session(sid, user_id).await?;
        }

        let in_grace = session.previous_refresh_token_id == Some(claims.jti)
            && session
                .previous_refresh_token_grace_expires_at
                .is_some_and(|until| until > self.clock.now());
        if let (true, Some(current), Some(issued_at)) = (
            in_grace,
            session.refresh_token_id,
            session.refresh_token_issued_at,
        ) {
            return self
                .jwt
                .user_pair(user_id, sid, &claims.provider, current, issued_at);
        }

        self.identity.revoke_auth_session(sid).await?;
        tracing::warn!(%user_id, auth_session_id = %sid, "refresh token reused, session revoked");
        Err(InvalidReason::Revoked.into())
    }

    pub async fn logout(&self, user: &UserIdentity) -> Result<(), AuthError> {
        Ok(self
            .identity
            .revoke_auth_session(user.auth_session_id)
            .await?)
    }

    pub async fn profile(
        &self,
        user: &UserIdentity,
    ) -> Result<(UserRow, Vec<MembershipRow>), AuthError> {
        let row = self
            .identity
            .user(user.user_id)
            .await?
            .ok_or(InvalidReason::Revoked)?;
        Ok((row, self.identity.memberships(user.user_id).await?))
    }

    /// Mints a token for one coding-agent session of the caller's org. `None`
    /// if the org has no such session.
    pub async fn issue_agent_token(
        &self,
        caller: &AuthContext,
        session_id: Uuid,
    ) -> Result<Option<AgentToken>, AuthError> {
        caller.require(Scope::TokensAgent)?;
        let Principal::ApiToken {
            token_id: parent_jti,
            kind: ApiTokenKind::LocalServer,
        } = caller.principal
        else {
            return Err(AuthError::InsufficientScope {
                required: Scope::TokensAgent,
            });
        };
        let org_id = caller.org_id;
        let Some(project_id) = self.sessions()?.current_project(org_id, session_id).await? else {
            return Ok(None);
        };
        self.jwt
            .agent(&AgentGrant {
                org_id,
                project_id,
                session_id,
                parent_jti,
            })
            .map(Some)
    }

    fn sessions(&self) -> Result<&dyn SessionLocator, AuthError> {
        self.sessions.as_deref().ok_or(AuthError::Unavailable)
    }

    async fn live_session(&self, sid: Uuid, user_id: Uuid) -> Result<AuthSessionRow, AuthError> {
        let session = self
            .identity
            .auth_session(sid)
            .await?
            .filter(|s| s.revoked_at.is_none() && s.user_id == user_id)
            .ok_or(InvalidReason::Revoked)?;
        let last_used = session.last_used_at.unwrap_or(session.created_at);
        if self.clock.now() - last_used > MAX_SESSION_INACTIVITY {
            self.identity.revoke_auth_session(sid).await?;
            return Err(InvalidReason::Revoked.into());
        }
        Ok(session)
    }

    async fn touch_session(&self, sid: Uuid) {
        if let Err(error) = self.identity.touch_auth_session(sid).await {
            tracing::warn!(%error, auth_session_id = %sid, "cannot record auth session use");
        }
    }

    fn check_active(&self, token: &ApiTokenRow) -> Result<(), InvalidReason> {
        if token.revoked_at.is_some() {
            Err(InvalidReason::Revoked)
        } else if token.expires_at.is_some_and(|at| at <= self.clock.now()) {
            Err(InvalidReason::Expired)
        } else {
            Ok(())
        }
    }

    async fn check_org(&self, org_id: Uuid) -> Result<(), AuthError> {
        match self.identity.org_exists(org_id).await? {
            true => Ok(()),
            false => Err(InvalidReason::OrgGone.into()),
        }
    }

    /// An unknown token is reported as revoked: with static tokens, removing
    /// one from the config is how it is revoked.
    async fn api_token(&self, bearer: &str) -> Result<ApiTokenRow, AuthError> {
        let token = self
            .tokens
            .api_token_by_hash(&sha256_hex(bearer))
            .await?
            .ok_or(InvalidReason::Revoked)?;
        self.check_active(&token)?;
        self.check_org(token.org_id).await?;
        if let Err(error) = self.tokens.touch_api_token(token.id).await {
            tracing::warn!(%error, token_id = %token.id, "cannot record API token use");
        }
        Ok(token)
    }

    async fn agent(&self, bearer: &str) -> Result<AuthContext, AuthError> {
        let claims = self.jwt.verify_agent(bearer)?;
        let org_id = claims.org_id;
        self.tokens
            .api_token_by_id(claims.parent_jti)
            .await?
            .filter(|parent| {
                parent.org_id == org_id
                    && parent.kind == ApiTokenKind::LocalServer
                    && self.check_active(parent).is_ok()
            })
            .ok_or(InvalidReason::Revoked)?;
        self.check_org(org_id).await?;
        // The project claim is ignored: a moved session takes its agent along.
        let project = self
            .sessions()?
            .current_project(org_id, claims.session_id)
            .await?
            .ok_or(InvalidReason::SessionGone)?;
        Ok(AuthContext {
            org_id,
            principal: Principal::Agent {
                jti: claims.jti,
                parent_jti: claims.parent_jti,
            },
            scopes: BTreeSet::from([Scope::SessionsRead]),
            projects: ProjectScope::Only(BTreeSet::from([project])),
            token_session_id: Some(claims.session_id),
        })
    }

    async fn user(&self, bearer: &str) -> Result<UserIdentity, AuthError> {
        let claims = self.jwt.verify_access(bearer)?;
        let user = UserIdentity {
            user_id: claims.user_id,
            auth_session_id: claims.auth_session_id,
        };
        self.live_session(user.auth_session_id, user.user_id)
            .await?;
        self.touch_session(user.auth_session_id).await;
        Ok(user)
    }
}

#[async_trait]
impl Authenticator for AuthService {
    async fn authenticate(
        &self,
        bearer: &str,
        resource: Resource,
    ) -> Result<AuthContext, AuthError> {
        if bearer.starts_with(SST_PREFIX) {
            let token = self.api_token(bearer).await?;
            return match resource {
                Resource::RestOrg { org_id } if org_id != token.org_id => {
                    Err(AuthError::ForbiddenOrg)
                }
                _ => Ok(api_token_context(token)),
            };
        }
        match resource {
            Resource::Mcp => self.agent(bearer).await,
            Resource::RestOrg { org_id } => {
                let user = self.user(bearer).await?;
                // An unknown org has no members, so it looks the same.
                let role = self
                    .identity
                    .membership(org_id, user.user_id)
                    .await?
                    .ok_or(AuthError::ForbiddenOrg)?;
                Ok(user_context(org_id, user, role))
            }
        }
    }

    async fn authenticate_user(&self, bearer: &str) -> Result<UserIdentity, AuthError> {
        if bearer.starts_with(SST_PREFIX) {
            self.api_token(bearer).await?;
            return Err(AuthError::UserRequired);
        }
        self.user(bearer).await
    }
}

fn api_token_context(token: ApiTokenRow) -> AuthContext {
    let (scopes, projects) = match token.kind {
        ApiTokenKind::LocalServer => (
            BTreeSet::from([Scope::SessionsWrite, Scope::TokensAgent]),
            ProjectScope::All,
        ),
        ApiTokenKind::Personal => (
            BTreeSet::from([Scope::SessionsRead]),
            match token.all_projects {
                true => ProjectScope::All,
                false => ProjectScope::Only(token.project_ids),
            },
        ),
    };
    AuthContext {
        org_id: token.org_id,
        principal: Principal::ApiToken {
            token_id: token.id,
            kind: token.kind,
        },
        scopes,
        projects,
        token_session_id: None,
    }
}

fn user_context(org_id: Uuid, user: UserIdentity, role: Role) -> AuthContext {
    let mut scopes = BTreeSet::from([Scope::SessionsRead, Scope::TokensManage]);
    if role == Role::Admin {
        scopes.insert(Scope::AdminReindex);
    }
    AuthContext {
        org_id,
        principal: Principal::User {
            user_id: user.user_id,
            auth_session_id: user.auth_session_id,
            role,
        },
        scopes,
        projects: ProjectScope::All,
        token_session_id: None,
    }
}
