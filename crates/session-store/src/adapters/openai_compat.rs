//! [`OpenAiCompatEmbedder`]: an embedder behind `POST <base>/embeddings`, as
//! llama-server has it.
//!
//! The request body is session text. So it goes straight to the base URL, not
//! to a proxy or a redirect target, and no error quotes the reply.

use std::time::Duration;

use async_trait::async_trait;
use reqwest::{Client, StatusCode, redirect};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
    domain::ModelSpec,
    ports::{EmbedMode, Embedder, EmbedderError},
};

/// llama-server has two slots, and a request with more texts takes both until
/// it is done: with 8, a search had to wait 1.6 s for its vector, with 1 it
/// waits 0.1 s. The indexer is about 6% slower for it.
const TEXTS_PER_REQUEST: usize = 1;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TIMEOUT: Duration = Duration::from_secs(60);

type Result<T> = std::result::Result<T, EmbedderError>;

pub struct OpenAiCompatEmbedder {
    client: Client,
    url: Url,
    spec: ModelSpec,
}

/// No `model`: llama-server repeats whatever name it is given, and gives its
/// own only if there is none. No `dimensions` either: every model is used at
/// its native dim (AD-13).
#[derive(Serialize)]
struct Request<'a> {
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
    pub fn new(base_url: &Url, spec: ModelSpec) -> Result<Self> {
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
        Ok(Self { client, url, spec })
    }

    async fn request(&self, input: &[String]) -> Result<Vec<Vec<f32>>> {
        let request = self.client.post(self.url.clone()).json(&Request { input });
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
        for texts in texts.chunks(TEXTS_PER_REQUEST) {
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
        StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS => {
            EmbedderError::Unavailable("it is busy")
        }
        // 503 while it loads the model.
        status if status.is_server_error() => EmbedderError::Unavailable("a server error"),
        _ => EmbedderError::BadResponse("an unexpected status"),
    }
}
