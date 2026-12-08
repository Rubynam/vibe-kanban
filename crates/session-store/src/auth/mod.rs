//! Who is calling and what they may see. Token verification itself sits behind
//! the [`Authenticator`] trait.

pub mod authenticator;
pub mod context;
pub mod layer;

pub use authenticator::{AuthError, Authenticator, InvalidReason, Resource};
pub use context::{ApiTokenKind, AuthContext, Principal, ProjectScope, Role, Scope, UserIdentity};
pub use layer::require_mcp_auth;
