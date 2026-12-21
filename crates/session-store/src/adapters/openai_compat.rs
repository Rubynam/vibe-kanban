//! [`OpenAiCompatEmbedder`]: an embedder behind `POST <base>/embeddings`, as
//! llama-server has it.
//!
//! The request body is session text. So it goes straight to the base URL, not
//! to a proxy or a redirect target, and no error quotes the reply. The same
//! code serves a self-hosted model and a vendor API (AD-13); they differ only
//! in the [`ModelSpec`], the base URL and the API key.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::{
    Client, StatusCode,
    header::{AUTHORIZATION, HeaderValue},
    redirect,
};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
    domain::ModelSpec,
    ports::{EmbedMode, Embedder, EmbedderError},
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TIMEOUT: Duration = Duration::from_secs(60);

type Result<T> = std::result::Result<T, EmbedderError>;

pub struct OpenAiCompatEmbedder {
    client: Client,
    url: Url,
    spec: ModelSpec,
    /// `Bearer <key>`, marked sensitive so that no log of the HTTP client
    /// prints it. `HeaderValue`'s `Debug` would, so this type has no `Debug`.
    authorization: Option<HeaderValue>,
}

/// `model` always (AD-13): a vendor needs it. llama-server repeats whatever
/// name it is given, so against it [`ModelSpec::served_names`] cannot catch a
/// wrong model of the same dim. No `dimensions`: every model is used at its
/// native dim.
#[derive(Serialize)]
struct Request<'a> {
    model: &'static str,
    input: &'a [String],
}

#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    model: String,
    data: Vec<Item>,
}

#[derive(Deserialize)]
struct Item {
    index: usize,
    embedding: Vec<f32>,
}

impl OpenAiCompatEmbedder {
    /// `api_key`, when set, goes in every request as a bearer token. Config
    /// lets one through only with an https base URL (AD-14).
    pub fn new(base_url: &Url, spec: ModelSpec, api_key: Option<&SecretString>) -> Result<Self> {
        let authorization = api_key
            .map(|key| {
                let mut value = HeaderValue::try_from(format!("Bearer {}", key.expose_secret()))
                    .map_err(|_| EmbedderError::Unavailable("the API key is not a header value"))?;
                value.set_sensitive(true);
                Ok(value)
            })
            .transpose()?;
        let client = Client::builder()
            .no_proxy()
            .redirect(redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(TIMEOUT)
            .build()
            .map_err(|_| EmbedderError::Unavailable("cannot set up the HTTP client"))?;
        let mut url = base_url.clone();
        url.set_path(&format!(
            "{}/embeddings",
            base_url.path().trim_end_matches('/')
        ));
        Ok(Self {
            client,
            url,
            spec,
            authorization,
        })
    }

    async fn request(&self, input: &[String]) -> Result<Vec<Vec<f32>>> {
        let model = self.spec.served_names[0];
        let mut request = self.client.post(self.url.clone());
        if let Some(authorization) = &self.authorization {
            request = request.header(AUTHORIZATION, authorization.clone());
        }
        let request = request.json(&Request { model, input });
        let response = request.send().await.map_err(transport_error)?;
        match response.status() {
            StatusCode::OK => {}
            status => return Err(status_error(status)),
        }
        let body = response.bytes().await.map_err(transport_error)?;
        let response = serde_json::from_slice(&body)
            .map_err(|_| EmbedderError::BadResponse("not an embeddings response"))?;
        self.vectors(response, input.len())
    }

    /// Checks the reply and puts its vectors in the order of the texts.
    fn vectors(&self, response: Response, count: usize) -> Result<Vec<Vec<f32>>> {
        if !self.spec.served_names.contains(&response.model.as_str()) {
            return Err(EmbedderError::WrongModel {
                expected: self.spec.model_id,
            });
        }
        let mut vectors = vec![Vec::new(); count];
        for Item { index, embedding } in response.data {
            if embedding.len() != usize::from(self.spec.dim) {
                return Err(EmbedderError::DimMismatch {
                    expected: self.spec.dim,
                    actual: embedding.len(),
                });
            }
            if !embedding.iter().all(|x| x.is_finite()) {
                return Err(EmbedderError::BadResponse("a vector is not finite"));
            }
            match vectors.get_mut(index) {
                Some(slot) if slot.is_empty() => *slot = embedding,
                _ => return Err(EmbedderError::BadResponse("an unexpected vector")),
            }
        }
        if vectors.iter().any(Vec::is_empty) {
            return Err(EmbedderError::BadResponse("a vector is missing"));
        }
        Ok(vectors)
    }
}

#[async_trait]
impl Embedder for OpenAiCompatEmbedder {
    fn spec(&self) -> ModelSpec {
        self.spec
    }

    async fn embed(&self, texts: &[String], mode: &EmbedMode) -> Result<Vec<Vec<f32>>> {
        let queries: Vec<String>;
        let texts = match mode {
            EmbedMode::Passage | EmbedMode::Query { instruction: None } => texts,
            EmbedMode::Query {
                instruction: Some(instruction),
            } => {
                let query = |text| format!("Instruct: {instruction}\nQuery: {text}");
                queries = texts.iter().map(query).collect();
                &queries
            }
        };
        let mut vectors = Vec::with_capacity(texts.len());
        for texts in texts.chunks(self.spec.texts_per_request.max(1)) {
            vectors.extend(self.request(texts).await?);
        }
        Ok(vectors)
    }
}

fn transport_error(err: reqwest::Error) -> EmbedderError {
    EmbedderError::Unavailable(if err.is_timeout() {
        "no answer in time"
    } else if err.is_connect() {
        "cannot connect"
    } else {
        "the connection failed"
    })
}

fn status_error(status: StatusCode) -> EmbedderError {
    match status {
        StatusCode::BAD_REQUEST
        | StatusCode::PAYLOAD_TOO_LARGE
        | StatusCode::UNPROCESSABLE_ENTITY => EmbedderError::Rejected {
            status: status.as_u16(),
        },
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => EmbedderError::Unauthorized {
            status: status.as_u16(),
        },
        StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS => {
            EmbedderError::Unavailable("it is busy")
        }
        // 503 while it loads the model.
        status if status.is_server_error() => EmbedderError::Unavailable("a server error"),
        _ => EmbedderError::BadResponse("an unexpected status"),
    }
}
