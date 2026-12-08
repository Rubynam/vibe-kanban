//! axum extractors for what the `auth::layer` middleware verified. A handler
//! states the scope it needs in its signature:
//! `async fn ingest(Authed(ctx, _): Authed<SessionsWrite>)`.

use std::marker::PhantomData;

use axum::{extract::FromRequestParts, http::request::Parts};

use crate::auth::{
    authenticator::AuthError,
    context::{AuthContext, Scope, UserIdentity},
};

pub trait RequiredScope {
    const SCOPE: Scope;
}

macro_rules! required_scopes {
    ($($name:ident),*) => {$(
        pub struct $name;
        impl RequiredScope for $name {
            const SCOPE: Scope = Scope::$name;
        }
    )*};
}
required_scopes!(
    SessionsRead,
    SessionsWrite,
    TokensAgent,
    TokensManage,
    AdminReindex
);

/// The caller, holding the scope `S`.
pub struct Authed<S: RequiredScope>(pub AuthContext, pub PhantomData<S>);

impl<S: RequiredScope, St: Send + Sync> FromRequestParts<St> for Authed<S> {
    type Rejection = AuthError;

    async fn from_request_parts(parts: &mut Parts, _: &St) -> Result<Self, AuthError> {
        let ctx: AuthContext = verified(parts)?;
        ctx.require(S::SCOPE)?;
        Ok(Self(ctx, PhantomData))
    }
}

/// The signed-in user of a route without an org.
pub struct AuthedUser(pub UserIdentity);

impl<St: Send + Sync> FromRequestParts<St> for AuthedUser {
    type Rejection = AuthError;

    async fn from_request_parts(parts: &mut Parts, _: &St) -> Result<Self, AuthError> {
        verified(parts).map(Self)
    }
}

fn verified<T: Clone + Send + Sync + 'static>(parts: &Parts) -> Result<T, AuthError> {
    parts
        .extensions
        .get()
        .cloned()
        .ok_or_else(|| AuthError::Internal("the route has no auth middleware".into()))
}
