//! The authenticated caller and its scope.

use std::{collections::BTreeSet, str::FromStr};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    auth::authenticator::AuthError,
    services::query::{QueryError, QueryScope},
};

/// The wire form (`sessions:read`) is `as_str` / `FromStr`, not serde.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    SessionsRead,
    SessionsWrite,
    TokensAgent,
    TokensManage,
    AdminReindex,
}

impl Scope {
    /// Whether a user's role may hold it. The others belong to machine tokens.
    pub fn allowed_for_users(self) -> bool {
        match self {
            Self::SessionsRead | Self::TokensManage | Self::AdminReindex => true,
            Self::SessionsWrite | Self::TokensAgent => false,
        }
    }

    pub const ALL: [Scope; 5] = [
        Self::SessionsRead,
        Self::SessionsWrite,
        Self::TokensAgent,
        Self::TokensManage,
        Self::AdminReindex,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::SessionsRead => "sessions:read",
            Self::SessionsWrite => "sessions:write",
            Self::TokensAgent => "tokens:agent",
            Self::TokensManage => "tokens:manage",
            Self::AdminReindex => "admin:reindex",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("unknown scope")]
pub struct UnknownScope;

impl FromStr for Scope {
    type Err = UnknownScope;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|scope| scope.as_str() == s)
            .ok_or(UnknownScope)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectScope {
    All,
    Only(BTreeSet<Uuid>),
}

impl ProjectScope {
    pub fn contains(&self, project_id: Uuid) -> bool {
        match self {
            Self::All => true,
            Self::Only(ids) => ids.contains(&project_id),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiTokenKind {
    LocalServer,
    Personal,
}

/// A named set of scopes. Code checks scopes, never the name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Role {
    pub name: String,
    pub scopes: BTreeSet<Scope>,
}

impl Role {
    /// `admin` and `member`, which exist without any configuration.
    pub fn builtin(name: &str) -> Option<Self> {
        let scopes: &[Scope] = match name {
            "admin" => &[
                Scope::SessionsRead,
                Scope::TokensManage,
                Scope::AdminReindex,
            ],
            "member" => &[Scope::SessionsRead, Scope::TokensManage],
            _ => return None,
        };
        Some(Self {
            name: name.to_owned(),
            scopes: scopes.iter().copied().collect(),
        })
    }
}

#[derive(Debug, Clone)]
pub enum Principal {
    Agent {
        jti: Uuid,
        parent_jti: Uuid,
    },
    ApiToken {
        token_id: Uuid,
        kind: ApiTokenKind,
    },
    /// Never produced for `/mcp`.
    User {
        user_id: Uuid,
        auth_session_id: Uuid,
        /// The role's name, for display only.
        role: String,
    },
}

impl Principal {
    /// Kind and id for log spans.
    pub fn log_fields(&self) -> (&'static str, Uuid) {
        match self {
            Self::Agent { jti, .. } => ("agent", *jti),
            Self::ApiToken { token_id, .. } => ("api_token", *token_id),
            Self::User { user_id, .. } => ("user", *user_id),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AuthContext {
    pub org_id: Uuid,
    pub principal: Principal,
    pub scopes: BTreeSet<Scope>,
    pub projects: ProjectScope,
    /// The session an agent token was issued for.
    pub token_session_id: Option<Uuid>,
}

impl AuthContext {
    pub fn require(&self, scope: Scope) -> Result<(), AuthError> {
        if self.scopes.contains(&scope) {
            Ok(())
        } else {
            Err(AuthError::InsufficientScope { required: scope })
        }
    }

    /// The token's projects ∩ `requested`. An argument can only narrow scope.
    ///
    /// With `ProjectScope::All` any id narrows to itself here; `SessionQuery`
    /// rejects it with the same `ForbiddenScope` if it is not in the org.
    pub fn narrow(&self, requested: Option<Uuid>) -> Result<QueryScope, QueryError> {
        let projects = match (&self.projects, requested) {
            (projects, None) => projects.clone(),
            (ProjectScope::Only(allowed), Some(p)) if !allowed.contains(&p) => {
                return Err(QueryError::ForbiddenScope);
            }
            (_, Some(p)) => ProjectScope::Only(BTreeSet::from([p])),
        };
        Ok(QueryScope {
            org_id: self.org_id,
            projects,
            token_projects: self.projects.clone(),
        })
    }
}

/// An org-less user, for routes such as `/v1/me`.
#[derive(Debug, Clone)]
pub struct UserIdentity {
    pub user_id: Uuid,
    pub auth_session_id: Uuid,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(projects: ProjectScope) -> AuthContext {
        AuthContext {
            org_id: Uuid::from_u128(1),
            principal: Principal::ApiToken {
                token_id: Uuid::from_u128(2),
                kind: ApiTokenKind::Personal,
            },
            scopes: BTreeSet::from([Scope::SessionsRead]),
            projects,
            token_session_id: None,
        }
    }

    fn only(ids: &[Uuid]) -> ProjectScope {
        ProjectScope::Only(ids.iter().copied().collect())
    }

    /// CT-U-02
    #[test]
    fn narrow_is_an_intersection() {
        let [p1, p2, out, other_org] = [10, 11, 12, 13].map(Uuid::from_u128);

        // (token projects, requested, effective projects; None = forbidden)
        let cases = [
            (ProjectScope::All, None, Some(ProjectScope::All)),
            (ProjectScope::All, Some(p1), Some(only(&[p1]))),
            // Org membership is checked by SessionQuery (see `narrow`).
            (ProjectScope::All, Some(other_org), Some(only(&[other_org]))),
            (only(&[p1, p2]), None, Some(only(&[p1, p2]))),
            (only(&[p1, p2]), Some(p2), Some(only(&[p2]))),
            (only(&[p1, p2]), Some(out), None),
            (only(&[p1, p2]), Some(other_org), None),
            (only(&[]), None, Some(only(&[]))),
            (only(&[]), Some(p1), None),
        ];
        for (projects, requested, expected) in cases {
            let ctx = ctx(projects);
            match (ctx.narrow(requested), expected) {
                (Ok(scope), Some(projects)) => {
                    assert_eq!(scope.org_id, ctx.org_id);
                    assert_eq!(scope.projects, projects);
                    assert_eq!(scope.token_projects, ctx.projects);
                }
                (Err(QueryError::ForbiddenScope), None) => {}
                (got, want) => panic!("{requested:?}: got {got:?}, want {want:?}"),
            }
        }
    }

    #[test]
    fn require_names_the_missing_scope() {
        let ctx = ctx(ProjectScope::All);
        assert!(ctx.require(Scope::SessionsRead).is_ok());
        assert!(matches!(
            ctx.require(Scope::AdminReindex),
            Err(AuthError::InsufficientScope {
                required: Scope::AdminReindex
            })
        ));
    }

    #[test]
    fn scope_wire_form_round_trips() {
        for scope in Scope::ALL {
            assert_eq!(scope.as_str().parse(), Ok(scope));
        }
        assert_eq!("sessions_read".parse::<Scope>(), Err(UnknownScope));
    }
}
