//! HTTP client of `POST /v1/orgs/{org_id}/events`.

use std::time::Duration;

use reqwest::{StatusCode, header};

use super::{
    config::SessionStoreConfig,
    events::{ErrorEnvelope, IngestResponse},
};

pub const STORE_INSTANCE_HEADER: &str = "x-store-instance";

/// What a request came to. Holds codes only, never a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// One outcome per event: `applied`, `ignored` or `evicted`.
    Accepted { outcomes: Vec<String> },
    /// A 4xx about the event at `index`. No event of the request was
    /// applied.
    Rejected {
        status: u16,
        code: String,
        index: usize,
    },
    /// `507 storage_full`.
    StorageFull,
    /// 5xx, network errors, a reply without `X-Store-Instance`, and 4xx
    /// without an event `index` (401, 403, 429, a wrong path…): retry later.
    Transient { code: String },
}

pub struct Exchange {
    /// `X-Store-Instance`, on every answer of session-store.
    pub instance: Option<String>,
    pub reply: Reply,
}

#[derive(Clone)]
pub struct StoreClient {
    http: reqwest::Client,
    events_url: String,
    token: String,
}

impl StoreClient {
    pub fn new(config: &SessionStoreConfig) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            http,
            events_url: config.events_url(),
            token: config.token.clone(),
        })
    }

    /// Posts one request body, as built by `events::request_body`.
    pub async fn post_events(&self, body: Vec<u8>) -> Exchange {
        let sent = self
            .http
            .post(&self.events_url)
            .bearer_auth(&self.token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await;
        let res = match sent {
            Ok(res) => res,
            Err(err) => {
                let code = if err.is_timeout() {
                    "timeout"
                } else {
                    "network"
                };
                return Exchange {
                    instance: None,
                    reply: Reply::Transient { code: code.into() },
                };
            }
        };
        let instance = res
            .headers()
            .get(STORE_INSTANCE_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let status = res.status();
        let bytes = res.bytes().await.unwrap_or_default();
        let reply = if instance.is_none() {
            // Not session-store, or a proxy in front of it.
            Reply::Transient {
                code: format!("no_instance_{}", status.as_u16()),
            }
        } else if status.is_success() {
            match serde_json::from_slice::<IngestResponse>(&bytes) {
                Ok(body) => Reply::Accepted {
                    outcomes: body.results.into_iter().map(|r| r.outcome).collect(),
                },
                Err(_) => Reply::Transient {
                    code: "bad_response".into(),
                },
            }
        } else {
            let envelope = serde_json::from_slice::<ErrorEnvelope>(&bytes).ok();
            let code = envelope
                .as_ref()
                .map(|e| e.error.code.clone())
                .unwrap_or_else(|| status.as_u16().to_string());
            classify(status, code, envelope.and_then(|e| e.error.index))
        };
        Exchange { instance, reply }
    }
}

fn classify(status: StatusCode, code: String, index: Option<usize>) -> Reply {
    match (status, index) {
        (StatusCode::INSUFFICIENT_STORAGE, _) => Reply::StorageFull,
        // Only an error that names an event is about that event.
        (s, Some(index)) if s.is_client_error() => Reply::Rejected {
            status: s.as_u16(),
            code,
            index,
        },
        _ => Reply::Transient { code },
    }
}
