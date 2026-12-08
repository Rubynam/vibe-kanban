//! Signs and verifies the store's own JWTs: HS256 with one active key.
//!
//! Every token names the resource it is for in `aud`. The claims are checked
//! here rather than by `jsonwebtoken`, because the contract fixes which
//! failure is reported first.

use chrono::{DateTime, Duration, Utc};
use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation};
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    auth::{
        authenticator::{AuthError, InvalidReason},
        clock::Clock,
        context::Scope,
        sst::hex,
    },
    config::AuthConfig,
};

/// Hard cap on `exp - iat` of an agent token, whatever signed it.
pub const MAX_AGENT_TTL_SECS: i64 = 900;
const LEEWAY_SECS: i64 = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JwtKind {
    User,
    Refresh,
    Agent,
}

impl JwtKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Refresh => "refresh",
            Self::Agent => "agent",
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::User => "/v1",
            Self::Refresh => "/v1/tokens/refresh",
            Self::Agent => "/mcp",
        }
    }
}

#[derive(Debug)]
pub struct AccessClaims {
    pub user_id: Uuid,
    pub auth_session_id: Uuid,
}

#[derive(Debug)]
pub struct RefreshClaims {
    pub user_id: Uuid,
    pub auth_session_id: Uuid,
    pub jti: Uuid,
    pub provider: String,
}

#[derive(Debug)]
pub struct AgentClaims {
    pub jti: Uuid,
    pub org_id: Uuid,
    pub session_id: Uuid,
    pub parent_jti: Uuid,
}

/// What a new agent token is bound to.
#[derive(Debug)]
pub struct AgentGrant {
    pub org_id: Uuid,
    pub project_id: Uuid,
    pub session_id: Uuid,
    pub parent_jti: Uuid,
}

#[derive(Debug)]
pub struct AgentToken {
    pub token: SecretString,
    pub jti: Uuid,
    pub expires_at: DateTime<Utc>,
}

#[derive(Debug)]
pub struct TokenPair {
    pub access_token: SecretString,
    pub refresh_token: SecretString,
}

pub struct JwtService {
    encoding: EncodingKey,
    decoding: DecodingKey,
    kid: String,
    /// The public URL without a trailing slash.
    issuer: String,
    access_ttl: Duration,
    refresh_ttl: Duration,
    agent_ttl: Duration,
    clock: Clock,
}

impl JwtService {
    pub fn new(cfg: &AuthConfig, clock: Clock) -> Self {
        let key = cfg.jwt_secret.expose_secret();
        Self {
            encoding: EncodingKey::from_secret(key),
            decoding: DecodingKey::from_secret(key),
            kid: hex(&Sha256::digest(key)[..8]),
            issuer: cfg.public_base(),
            access_ttl: Duration::seconds(cfg.access_token_ttl_secs),
            refresh_ttl: Duration::days(cfg.refresh_token_ttl_days),
            agent_ttl: Duration::seconds(cfg.agent_token_ttl_secs),
            clock,
        }
    }

    /// An access token issued now, with the refresh token `refresh_jti` that
    /// was issued at `refresh_issued_at`.
    pub fn user_pair(
        &self,
        user_id: Uuid,
        auth_session_id: Uuid,
        provider: &str,
        refresh_jti: Uuid,
        refresh_issued_at: DateTime<Utc>,
    ) -> Result<TokenPair, AuthError> {
        let subject = json!({"sub": user_id, "sid": auth_session_id});
        let mut refresh = subject.clone();
        refresh["provider"] = provider.into();
        let now = self.clock.now();
        Ok(TokenPair {
            access_token: self.sign(
                JwtKind::User,
                Uuid::new_v4(),
                now,
                now + self.access_ttl,
                subject,
            )?,
            refresh_token: self.sign(
                JwtKind::Refresh,
                refresh_jti,
                refresh_issued_at,
                refresh_issued_at + self.refresh_ttl,
                refresh,
            )?,
        })
    }

    pub fn agent(&self, grant: &AgentGrant) -> Result<AgentToken, AuthError> {
        let jti = Uuid::new_v4();
        let now = self.clock.now();
        let expires_at = now + self.agent_ttl;
        let claims = json!({
            "sub": grant.session_id,
            "org_id": grant.org_id,
            "project_id": grant.project_id,
            "session_id": grant.session_id,
            "parent_jti": grant.parent_jti,
            "scope": Scope::SessionsRead.as_str(),
        });
        Ok(AgentToken {
            token: self.sign(JwtKind::Agent, jti, now, expires_at, claims)?,
            jti,
            expires_at,
        })
    }

    pub fn verify_access(&self, token: &str) -> Result<AccessClaims, InvalidReason> {
        let claims = self.verify(token, JwtKind::User)?;
        Ok(AccessClaims {
            user_id: uuid(&claims, "sub")?,
            auth_session_id: uuid(&claims, "sid")?,
        })
    }

    pub fn verify_refresh(&self, token: &str) -> Result<RefreshClaims, InvalidReason> {
        let claims = self.verify(token, JwtKind::Refresh)?;
        Ok(RefreshClaims {
            user_id: uuid(&claims, "sub")?,
            auth_session_id: uuid(&claims, "sid")?,
            jti: uuid(&claims, "jti")?,
            provider: string(&claims, "provider")?.to_owned(),
        })
    }

    pub fn verify_agent(&self, token: &str) -> Result<AgentClaims, InvalidReason> {
        let claims = self.verify(token, JwtKind::Agent)?;
        // Audit only, but a token without it was not minted here.
        uuid(&claims, "project_id")?;
        let session_id = uuid(&claims, "session_id")?;
        if uuid(&claims, "sub")? != session_id
            || string(&claims, "scope")? != Scope::SessionsRead.as_str()
        {
            return Err(InvalidReason::BadClaims);
        }
        Ok(AgentClaims {
            jti: uuid(&claims, "jti")?,
            org_id: uuid(&claims, "org_id")?,
            session_id,
            parent_jti: uuid(&claims, "parent_jti")?,
        })
    }

    fn audience(&self, kind: JwtKind) -> String {
        format!("{}{}", self.issuer, kind.path())
    }

    fn sign(
        &self,
        kind: JwtKind,
        jti: Uuid,
        issued_at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
        mut claims: Value,
    ) -> Result<SecretString, AuthError> {
        claims["iss"] = self.issuer.as_str().into();
        claims["aud"] = self.audience(kind).into();
        claims["kind"] = kind.as_str().into();
        claims["jti"] = json!(jti);
        claims["iat"] = issued_at.timestamp().into();
        claims["exp"] = expires_at.timestamp().into();
        let mut header = Header::new(Algorithm::HS256);
        header.kid = Some(self.kid.clone());
        jsonwebtoken::encode(&header, &claims, &self.encoding)
            .map(Into::into)
            .map_err(|err| AuthError::Internal(format!("cannot sign a JWT: {err}")))
    }

    /// Checks in the order signature, audience, kind, lifetime, claims.
    fn verify(&self, token: &str, kind: JwtKind) -> Result<Map<String, Value>, InvalidReason> {
        use InvalidReason::*;

        let header = jsonwebtoken::decode_header(token).map_err(|_| BadSignature)?;
        if header.alg != Algorithm::HS256 || header.kid.as_deref() != Some(&self.kid) {
            return Err(BadSignature);
        }
        let mut validation = Validation::new(Algorithm::HS256);
        validation.required_spec_claims.clear();
        validation.validate_exp = false;
        validation.validate_aud = false;
        let claims = jsonwebtoken::decode::<Map<String, Value>>(token, &self.decoding, &validation)
            .map_err(|_| BadSignature)?
            .claims;

        let is = |name: &str, want: &str| claims.get(name).and_then(Value::as_str) == Some(want);
        let seconds = |name: &str| claims.get(name).and_then(Value::as_i64);

        if !is("aud", &self.audience(kind)) {
            return Err(WrongAudience);
        }
        if !is("kind", kind.as_str()) {
            return Err(WrongKind);
        }
        let now = self.clock.now().timestamp();
        let (exp, iat) = (seconds("exp"), seconds("iat"));
        if exp.is_some_and(|exp| exp < now - LEEWAY_SECS) {
            return Err(Expired);
        }
        if let (JwtKind::Agent, Some(exp), Some(iat)) = (kind, exp, iat)
            && exp.saturating_sub(iat) > MAX_AGENT_TTL_SECS
        {
            return Err(TtlTooLong);
        }
        if exp.is_none()
            || iat.is_none_or(|iat| iat > now + LEEWAY_SECS)
            || !is("iss", &self.issuer)
        {
            return Err(BadClaims);
        }
        uuid(&claims, "jti")?;
        Ok(claims)
    }
}

fn string<'a>(claims: &'a Map<String, Value>, name: &str) -> Result<&'a str, InvalidReason> {
    claims
        .get(name)
        .and_then(Value::as_str)
        .ok_or(InvalidReason::BadClaims)
}

fn uuid(claims: &Map<String, Value>, name: &str) -> Result<Uuid, InvalidReason> {
    string(claims, name)?
        .parse()
        .map_err(|_| InvalidReason::BadClaims)
}

#[cfg(test)]
mod tests;
