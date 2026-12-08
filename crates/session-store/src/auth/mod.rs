//! Who is calling and what they may see. `http` and `mcp` verify tokens only
//! through the [`Authenticator`] trait; [`AuthService`] implements it over the
//! storage [`ports`].

pub mod authenticator;
pub mod clock;
pub mod context;
pub mod extract;
pub mod handoff;
pub mod jwt;
pub mod layer;
pub mod ports;
pub mod provider;
pub mod service;
pub mod sst;

pub use authenticator::{AuthError, Authenticator, InvalidReason, Resource};
pub use clock::Clock;
pub use context::{ApiTokenKind, AuthContext, Principal, ProjectScope, Role, Scope, UserIdentity};
pub use handoff::OAuthHandoffService;
pub use layer::{require_mcp_auth, require_org_auth, require_user_auth};
pub use service::AuthService;
