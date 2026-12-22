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

/// `X-Store-Revision`, on the responses of org routes.
pub const STORE_REVISION_HEADER: &str = "x-store-revision";

/// A session-store answer to a [`ReadClient`] request.
#[derive(Debug, Clone)]
pub struct RawReply {
    pub status: StatusCode,
    pub instance: Option<String>,
    pub revision: Option<String>,
    pub body: Vec<u8>,
}

impl RawReply {
    /// The `error.code` of an error envelope, if the body is one.
    pub fn error_code(&self) -> Option<String> {
        serde_json::from_slice::<ErrorEnvelope>(&self.body)
            .ok()
            .map(|e| e.error.code)
    }
}

/// Why no whole answer came. Holds no detail: a `reqwest` error names the
/// URL, query included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unreachable {
    /// No whole answer within [`ReadClient::TIMEOUT`].
    Timeout,
    /// No connection, or it broke.
    Network,
}

impl From<reqwest::Error> for Unreachable {
    fn from(err: reqwest::Error) -> Self {
        if err.is_timeout() {
            Self::Timeout
        } else {
            Self::Network
        }
    }
}

/// Client of the user routes of session-store (story 8b-1): sign-in, token
/// refresh, `/v1/me` and the proxied reads; and of `/readyz`. It never
/// carries the local server's `sst_` token; a request sends the user's access
/// token, if any.
#[derive(Clone)]
pub struct ReadClient {
    http: reqwest::Client,
    base: url::Url,
}

impl ReadClient {
    pub const TIMEOUT: Duration = Duration::from_secs(10);

    pub fn new(config: &SessionStoreConfig) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .timeout(Self::TIMEOUT)
            .connect_timeout(Self::TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            http,
            base: config.url.clone(),
        })
    }

    /// `base` + `segments`, each segment percent-encoded.
    fn url(&self, segments: &[&str], query: Option<&str>) -> url::Url {
        let mut url = self.base.clone();
        url.set_query(None);
        url.set_fragment(None);
        {
            let mut path = url.path_segments_mut().expect("an http(s) URL has a path");
            path.pop_if_empty().extend(segments);
        }
        url.set_query(query.filter(|q| !q.is_empty()));
        url
    }

    /// `GET /readyz`, which is outside `/v1` and needs no token.
    pub async fn readyz(&self) -> Result<RawReply, Unreachable> {
        let url = self.url(&["readyz"], None);
        self.exchange(self.http.get(url)).await
    }

    /// Sends one request to `/v1/{segments}`. `body` goes out as JSON when
    /// set.
    pub async fn send(
        &self,
        method: reqwest::Method,
        segments: &[&str],
        query: Option<&str>,
        bearer: Option<&str>,
        body: Option<Vec<u8>>,
    ) -> Result<RawReply, Unreachable> {
        let url = self.url(&[&["v1"], segments].concat(), query);
        let mut req = self.http.request(method, url);
        if let Some(token) = bearer {
            req = req.bearer_auth(token);
        }
        if let Some(body) = body {
            req = req
                .header(header::CONTENT_TYPE, "application/json")
                .body(body);
        }
        self.exchange(req).await
    }

    async fn exchange(&self, req: reqwest::RequestBuilder) -> Result<RawReply, Unreachable> {
        let res = req
            .header(header::ACCEPT, "application/json")
            .send()
            .await?;
        let header = |name: &str| {
            res.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        let (instance, revision) = (header(STORE_INSTANCE_HEADER), header(STORE_REVISION_HEADER));
        let status = res.status();
        let body = res.bytes().await?.to_vec();
        Ok(RawReply {
            status,
            instance,
            revision,
            body,
        })
    }

    /// `POST /v1/{segments}` with a JSON body.
    pub async fn post_json<T: serde::Serialize>(
        &self,
        segments: &[&str],
        bearer: Option<&str>,
        body: &T,
    ) -> Result<RawReply, Unreachable> {
        let body = serde_json::to_vec(body).expect("request bodies serialize");
        self.send(reqwest::Method::POST, segments, None, bearer, Some(body))
            .await
    }
}
