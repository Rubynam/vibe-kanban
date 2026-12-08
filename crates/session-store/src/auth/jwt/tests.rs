use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::TimeZone;

use super::*;

const NOW: i64 = 1_796_000_000;

fn service(secret: u8) -> JwtService {
    let cfg = AuthConfig {
        public_url: "https://store.example.com".parse().unwrap(),
        jwt_secret: vec![secret; 32].into(),
        access_token_ttl_secs: 120,
        refresh_token_ttl_days: 365,
        refresh_token_overlap_secs: 60,
        agent_token_ttl_secs: 900,
        github: None,
        google: None,
        web_ui_origin: None,
    };
    let now = Utc.timestamp_opt(NOW, 0).unwrap();
    JwtService::new(&cfg, Clock::from_fn(move || now))
}

fn agent_claims() -> Value {
    let session = Uuid::from_u128(1);
    json!({
        "iss": "https://store.example.com",
        "aud": "https://store.example.com/mcp",
        "kind": "agent",
        "jti": Uuid::from_u128(2),
        "iat": NOW,
        "exp": NOW + 900,
        "sub": session,
        "session_id": session,
        "org_id": Uuid::from_u128(3),
        "project_id": Uuid::from_u128(4),
        "parent_jti": Uuid::from_u128(5),
        "scope": "sessions:read",
    })
}

fn signed(jwt: &JwtService, claims: &Value) -> String {
    let mut header = Header::new(Algorithm::HS256);
    header.kid = Some(jwt.kid.clone());
    jsonwebtoken::encode(&header, claims, &jwt.encoding).unwrap()
}

/// The result for an agent token with `changes`; `null` removes a claim.
fn verify(changes: Value) -> Result<AgentClaims, InvalidReason> {
    let jwt = service(1);
    let mut claims = agent_claims();
    for (name, value) in changes.as_object().unwrap() {
        match value {
            Value::Null => claims.as_object_mut().unwrap().remove(name),
            value => claims
                .as_object_mut()
                .unwrap()
                .insert(name.clone(), value.clone()),
        };
    }
    jwt.verify_agent(&signed(&jwt, &claims))
}

#[test]
fn what_is_signed_verifies() {
    let jwt = service(1);
    assert!(verify(json!({})).is_ok());

    let grant = AgentGrant {
        org_id: Uuid::from_u128(3),
        project_id: Uuid::from_u128(4),
        session_id: Uuid::from_u128(1),
        parent_jti: Uuid::from_u128(5),
    };
    let token = jwt.agent(&grant).unwrap();
    let claims = jwt.verify_agent(token.token.expose_secret()).unwrap();
    assert_eq!(claims.jti, token.jti);
    assert_eq!(claims.parent_jti, grant.parent_jti);
}

/// CT-M-07
#[test]
fn only_the_active_key_and_hs256_are_accepted() {
    let jwt = service(1);
    let claims = agent_claims();
    let bad = Err(InvalidReason::BadSignature);
    let check = |token: &str| jwt.verify_agent(token).map(|_| ());

    for garbage in ["", "x", "a.b.c", "sst_abc"] {
        assert_eq!(check(garbage), bad);
    }
    assert_eq!(check(&signed(&service(2), &claims)), bad);

    let part = |value: &Value| URL_SAFE_NO_PAD.encode(value.to_string());
    let none = json!({"alg": "none", "typ": "JWT", "kid": jwt.kid});
    assert_eq!(check(&format!("{}.{}.", part(&none), part(&claims))), bad);

    let with_header = |alg, kid: Option<&str>| {
        let mut header = Header::new(alg);
        header.kid = kid.map(Into::into);
        jsonwebtoken::encode(&header, &claims, &jwt.encoding).unwrap()
    };
    assert_eq!(check(&with_header(Algorithm::HS512, Some(&jwt.kid))), bad);
    assert_eq!(check(&with_header(Algorithm::HS256, Some("other"))), bad);
    assert_eq!(check(&with_header(Algorithm::HS256, None)), bad);
    assert_eq!(
        check(&with_header(Algorithm::HS256, Some(&jwt.kid))),
        Ok(())
    );

    // Same signature, other payload.
    let token = signed(&jwt, &claims);
    let mut parts: Vec<_> = token.split('.').map(str::to_owned).collect();
    parts[1] = part(&json!({"aud": "https://store.example.com/mcp"}));
    assert_eq!(check(&parts.join(".")), bad);
}

/// CT-U-01: each token fails two neighbouring checks and reports the first.
#[test]
fn the_first_failing_check_is_reported() {
    use InvalidReason::*;

    let wrong_aud = json!({"aud": "https://store.example.com/v1"});
    assert_eq!(
        service(1)
            .verify_agent(&signed(&service(2), &wrong_aud))
            .unwrap_err(),
        BadSignature
    );
    let cases = [
        (
            json!({"aud": "https://store.example.com/v1", "kind": "user"}),
            WrongAudience,
        ),
        (json!({"kind": "user", "exp": NOW - 31}), WrongKind),
        (json!({"iat": NOW - 1000, "exp": NOW - 31}), Expired),
        (json!({"exp": NOW + 901, "org_id": null}), TtlTooLong),
        (json!({"org_id": null}), BadClaims),
    ];
    for (changes, want) in cases {
        assert_eq!(verify(changes.clone()).unwrap_err(), want, "{changes}");
    }
}

#[test]
fn lifetime_limits() {
    use InvalidReason::*;

    let at = |iat: i64, exp: i64| verify(json!({"iat": iat, "exp": exp})).map(|_| ());
    assert_eq!(at(NOW - 900, NOW - 30), Ok(()));
    assert_eq!(at(NOW - 900, NOW - 31), Err(Expired));
    assert_eq!(at(NOW, NOW + 901), Err(TtlTooLong));
    assert_eq!(at(NOW, NOW + 3600), Err(TtlTooLong));
    assert_eq!(at(i64::MIN, i64::MAX), Err(TtlTooLong));
    assert_eq!(at(NOW + 30, NOW + 900), Ok(()));
    assert_eq!(at(NOW + 31, NOW + 900), Err(BadClaims));
}

#[test]
fn every_claim_is_required() {
    let claims = agent_claims();
    for name in claims.as_object().unwrap().keys() {
        let want = match name.as_str() {
            "aud" => InvalidReason::WrongAudience,
            "kind" => InvalidReason::WrongKind,
            _ => InvalidReason::BadClaims,
        };
        for value in [Value::Null, json!("x")] {
            let changes = json!({name: value});
            assert_eq!(verify(changes.clone()).unwrap_err(), want, "{changes}");
        }
    }
}

/// Each kind is accepted for its own resource only.
#[test]
fn kinds_do_not_mix() {
    let jwt = service(1);
    let pair = jwt
        .user_pair(
            Uuid::from_u128(1),
            Uuid::from_u128(2),
            "github",
            Uuid::from_u128(3),
            jwt.clock.now(),
        )
        .unwrap();
    let access = pair.access_token.expose_secret();
    let refresh = pair.refresh_token.expose_secret();
    let agent = signed(&jwt, &agent_claims());

    assert!(jwt.verify_access(access).is_ok());
    assert_eq!(jwt.verify_refresh(refresh).unwrap().provider, "github");
    for wrong in [
        jwt.verify_access(refresh).map(|_| ()),
        jwt.verify_access(&agent).map(|_| ()),
        jwt.verify_refresh(access).map(|_| ()),
        jwt.verify_refresh(&agent).map(|_| ()),
        jwt.verify_agent(access).map(|_| ()),
        jwt.verify_agent(refresh).map(|_| ()),
    ] {
        assert_eq!(wrong, Err(InvalidReason::WrongAudience));
    }
}
