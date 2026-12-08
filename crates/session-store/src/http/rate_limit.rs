//! Fixed-window request limits, in process memory. They bound abuse and are
//! not an access control.

use std::{
    collections::HashMap,
    hash::Hash,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    extract::{ConnectInfo, Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};

use crate::{auth::layer::bearer, error::ApiError};

const WINDOW: Duration = Duration::from_secs(60);
/// Above this, stale keys are dropped, so made-up bearers cannot fill memory.
const MAX_KEYS: usize = 10_000;

pub const DEFAULT_PER_IP: u32 = 300;
pub const DEFAULT_PER_TOKEN: u32 = 1200;

pub struct RateLimiter<K> {
    per_window: u32,
    windows: Mutex<HashMap<K, (Instant, u32)>>,
}

impl<K: Eq + Hash> RateLimiter<K> {
    pub fn per_minute(limit: u32) -> Self {
        Self {
            per_window: limit,
            windows: Mutex::default(),
        }
    }

    fn check(&self, key: K, now: Instant) -> Result<(), ApiError> {
        let mut windows = self
            .windows
            .lock()
            .expect("no panic while holding the lock");
        if windows.len() >= MAX_KEYS && !windows.contains_key(&key) {
            windows.retain(|_, (start, _)| now.duration_since(*start) < WINDOW);
            if windows.len() >= MAX_KEYS {
                windows.clear();
            }
        }
        let (start, count) = windows.entry(key).or_insert((now, 0));
        let age = now.duration_since(*start);
        if age >= WINDOW {
            (*start, *count) = (now, 0);
        } else if *count >= self.per_window {
            return Err(ApiError::RateLimited {
                retry_after_secs: (WINDOW - age).as_secs() + 1,
            });
        }
        *count += 1;
        Ok(())
    }
}

#[derive(Clone)]
pub struct RateLimits {
    /// For endpoints without a bearer. Keyed on the peer address, so clients
    /// behind one reverse proxy share a window.
    pub per_ip: Arc<RateLimiter<Option<IpAddr>>>,
    /// Keyed on the SHA-256 of the bearer.
    pub per_token: Arc<RateLimiter<[u8; 32]>>,
}

impl Default for RateLimits {
    fn default() -> Self {
        Self {
            per_ip: Arc::new(RateLimiter::per_minute(DEFAULT_PER_IP)),
            per_token: Arc::new(RateLimiter::per_minute(DEFAULT_PER_TOKEN)),
        }
    }
}

pub async fn limit_by_ip(State(limits): State<RateLimits>, req: Request, next: Next) -> Response {
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>();
    let ip = peer.map(|ConnectInfo(addr)| addr.ip());
    match limits.per_ip.check(ip, Instant::now()) {
        Ok(()) => next.run(req).await,
        Err(err) => err.into_response(),
    }
}

/// Goes outside the auth middleware. A request without a bearer passes, since
/// auth rejects it without any work.
pub async fn limit_by_token(
    State(limits): State<RateLimits>,
    req: Request,
    next: Next,
) -> Response {
    if let Some(token) = bearer(req.headers()) {
        let key = Sha256::digest(token.as_bytes()).into();
        if let Err(err) = limits.per_token.check(key, Instant::now()) {
            return err.into_response();
        }
    }
    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_key_has_its_own_window() {
        let limiter = RateLimiter::per_minute(2);
        let t0 = Instant::now();
        assert!(limiter.check('a', t0).is_ok());
        assert!(limiter.check('a', t0).is_ok());
        assert!(matches!(
            limiter.check('a', t0 + Duration::from_secs(50)),
            Err(ApiError::RateLimited {
                retry_after_secs: 11
            })
        ));
        assert!(limiter.check('b', t0).is_ok());
        assert!(limiter.check('a', t0 + WINDOW).is_ok());
    }

    #[test]
    fn keys_are_bounded() {
        let limiter = RateLimiter::per_minute(1);
        let now = Instant::now();
        for key in 0..2 * MAX_KEYS + 5 {
            assert!(limiter.check(key, now).is_ok());
        }
        assert!(limiter.windows.lock().unwrap().len() <= MAX_KEYS);
    }
}
