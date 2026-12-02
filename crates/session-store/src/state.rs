//! Shared application state handed to every handler.

use std::sync::Arc;

use uuid::Uuid;

use crate::config_file::TenancyConfig;

#[derive(Debug, Clone)]
pub struct AppState {
    /// Minted once per process (UUIDv4) and stamped on every response as
    /// `X-Store-Instance` (AD-5, spec 02 rule).
    pub store_instance_id: Uuid,
    pub config: Arc<TenancyConfig>,
    pub max_bytes: u64,
}

impl AppState {
    /// Mints a fresh `store_instance_id`. Call exactly once per process.
    pub fn new(config: TenancyConfig, max_bytes: u64) -> Self {
        Self {
            store_instance_id: Uuid::new_v4(),
            config: Arc::new(config),
            max_bytes,
        }
    }
}
