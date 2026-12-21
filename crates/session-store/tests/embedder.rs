//! `OpenAiCompatEmbedder` against a fake embedder that answers as llama-server
//! does.

use std::{
    io::Write,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    extract::State,
    http::{
        HeaderMap, StatusCode,
        header::{AUTHORIZATION, LOCATION},
    },
    response::{IntoResponse, Response},
    routing::post,
};
use secrecy::SecretString;
use serde_json::{Value, json};
use session_store::{
    adapters::openai_compat::OpenAiCompatEmbedder,
    domain::{CloudModel, EmbedderType, ModelSpec},
    ports::{EmbedMode, Embedder, EmbedderError},
};
use url::Url;

const MARKER: &str = "walrusmarker";
/// Not a real key: tests never call a vendor.
const KEY: &str = "sk-test-not-a-real-key-7f3a";
const DIM: usize = 1024;

type Answer = Arc<dyn Fn(&Value) -> Response + Send + Sync>;

type Recorded<T> = Arc<Mutex<Vec<T>>>;

#[derive(Clone)]
struct Fake {
    answer: Answer,
    requests: Recorded<Value>,
    /// The `Authorization` header of each request, if any.
    authorizations: Recorded<Option<String>>,
}

/// Serves `answer` at `/v1/embeddings` and keeps the requests.
async fn serve(
    answer: impl Fn(&Value) -> Response + Send + Sync + 'static,
) -> (OpenAiCompatEmbedder, Arc<Mutex<Vec<Value>>>) {
    serve_model(EmbedderType::default().spec(), answer).await
}

/// [`serve`], for an embedder of `spec`.
async fn serve_model(
    spec: ModelSpec,
    answer: impl Fn(&Value) -> Response + Send + Sync + 'static,
) -> (OpenAiCompatEmbedder, Arc<Mutex<Vec<Value>>>) {
    let (embedder, requests, _) = serve_keyed(spec, None, answer).await;
    (embedder, requests)
}

/// [`serve_model`], for an embedder with `key`, and the `Authorization`
/// headers it sent. Over plain http to loopback: only config insists on https.
async fn serve_keyed(
    spec: ModelSpec,
    key: Option<&str>,
    answer: impl Fn(&Value) -> Response + Send + Sync + 'static,
) -> (
    OpenAiCompatEmbedder,
    Recorded<Value>,
    Recorded<Option<String>>,
) {
    let fake = Fake {
        answer: Arc::new(answer),
        requests: Arc::default(),
        authorizations: Arc::default(),
    };
    let requests = fake.requests.clone();
    let authorizations = fake.authorizations.clone();
    let handler = async |State(fake): State<Fake>, headers: HeaderMap, Json(body): Json<Value>| {
        let response = (fake.answer)(&body);
        let authorization = headers.get(AUTHORIZATION);
        let authorization = authorization.map(|v| v.to_str().unwrap().to_owned());
        fake.authorizations.lock().unwrap().push(authorization);
        fake.requests.lock().unwrap().push(body);
        response
    };
    let app = Router::new()
        .route("/v1/embeddings", post(handler))
        .with_state(fake);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    let base = Url::parse(&base).unwrap();
    let key = key.map(SecretString::from);
    let embedder = OpenAiCompatEmbedder::new(&base, spec, key.as_ref()).unwrap();
    (embedder, requests, authorizations)
}

fn embedder(base: &str) -> OpenAiCompatEmbedder {
    let base = Url::parse(base).unwrap();
    OpenAiCompatEmbedder::new(&base, EmbedderType::default().spec(), None).unwrap()
}

/// The first number is the length of the text.
fn vector(text: &str) -> Vec<f32> {
    let mut vector = vec![0.5; DIM];
    vector[0] = text.len() as f32;
    vector
}

/// Out of order, since only `index` counts.
fn good(body: &Value) -> Value {
    let texts = body["input"].as_array().unwrap().iter().enumerate();
    let data = texts.map(|(i, t)| json!({"index": i, "embedding": vector(t.as_str().unwrap())}));
    let data: Vec<Value> = data.rev().collect();
    json!({"object": "list", "model": "qwen3-0.6b", "data": data})
}

fn texts(texts: &[&str]) -> Vec<String> {
    texts.iter().map(ToString::to_string).collect()
}

async fn fails(answer: impl Fn(&Value) -> Response + Send + Sync + 'static) -> EmbedderError {
    let (embedder, _) = serve(answer).await;
    let two = texts(&[MARKER, "b"]);
    let err = embedder.embed(&two, &EmbedMode::Passage).await.unwrap_err();
    assert!(!format!("{err} {err:?}").contains(MARKER), "{err:?}");
    err
}

#[tokio::test]
async fn each_text_gets_its_vector() {
    let (embedder, requests) = serve(|body| Json(good(body)).into_response()).await;
    let many: Vec<String> = (0..3).map(|n| "x".repeat(n + 1)).collect();
    let vectors = embedder.embed(&many, &EmbedMode::Passage).await.unwrap();
    let want: Vec<Vec<f32>> = many.iter().map(|t| vector(t)).collect();
    assert_eq!(vectors, want);
    {
        let requests = requests.lock().unwrap();
        let sizes = requests
            .iter()
            .map(|r| r["input"].as_array().unwrap().len());
        // So that a search does not wait for a batch of the indexer.
        assert_eq!(sizes.collect::<Vec<_>>(), [1, 1, 1]);
        // Always sent (AD-13), though llama-server repeats any name.
        assert!(requests.iter().all(|r| r["model"] == "qwen3-0.6b"));
    }
    let none = embedder.embed(&[], &EmbedMode::Passage).await.unwrap();
    assert!(none.is_empty());
    assert_eq!(requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn only_queries_get_the_instruction() {
    let (embedder, requests) = serve(|body| Json(good(body)).into_response()).await;
    let text = texts(&["lỗi đăng nhập"]);
    embedder.embed(&text, &EmbedMode::Passage).await.unwrap();
    let query = EmbedMode::Query {
        instruction: Some("Find sessions".into()),
    };
    embedder.embed(&text, &query).await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests[0]["input"][0], "lỗi đăng nhập");
    assert_eq!(
        requests[1]["input"][0],
        "Instruct: Find sessions\nQuery: lỗi đăng nhập"
    );
}

/// As OpenAI answers for `text-embedding-3-small`, with `dim` numbers.
fn openai(body: &Value, dim: usize) -> Value {
    let texts = body["input"].as_array().unwrap().iter().enumerate();
    let data = texts
        .map(|(i, _)| json!({"object": "embedding", "index": i, "embedding": vec![0.01; dim]}));
    let data: Vec<Value> = data.collect();
    json!({"object": "list", "model": "text-embedding-3-small", "data": data})
}

/// FR2: the cloud model is used at its native 1536 dims, never truncated.
#[tokio::test]
async fn the_cloud_model_takes_only_its_native_dim() {
    let spec = EmbedderType::Cloud(CloudModel::OpenAiSmall).spec();
    let (embedder, requests) =
        serve_model(spec, |body| Json(openai(body, 1536)).into_response()).await;
    let text = texts(&["lỗi đăng nhập"]);
    let vectors = embedder.embed(&text, &EmbedMode::Passage).await.unwrap();
    assert_eq!(vectors[0].len(), 1536);
    // It takes no instruction, so a query goes as it is.
    let query = EmbedMode::Query { instruction: None };
    embedder.embed(&text, &query).await.unwrap();
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            assert!(request.get("dimensions").is_none(), "{request}");
            assert_eq!(request["input"][0], "lỗi đăng nhập");
        }
    }

    for dim in [1024, 1535, 3072] {
        let (embedder, _) =
            serve_model(spec, move |body| Json(openai(body, dim)).into_response()).await;
        let err = embedder
            .embed(&text, &EmbedMode::Passage)
            .await
            .unwrap_err();
        let want = EmbedderError::DimMismatch {
            expected: 1536,
            actual: dim,
        };
        assert_eq!(err, want);
    }
}

/// FR4: a vendor gets the key as a bearer token and the model by name, and
/// many texts per request.
#[tokio::test]
async fn a_keyed_cloud_embedder_sends_its_key_and_model() {
    let spec = EmbedderType::Cloud(CloudModel::OpenAiSmall).spec();
    let (embedder, requests, authorizations) = serve_keyed(spec, Some(KEY), |body| {
        Json(openai(body, 1536)).into_response()
    })
    .await;
    let many: Vec<String> = (0..70).map(|n| format!("text {n}")).collect();
    // As the startup probe embeds, and the reply names the model as OpenAI does.
    let vectors = embedder.embed(&many, &EmbedMode::Passage).await.unwrap();
    assert_eq!(vectors.len(), 70);
    assert!(vectors.iter().all(|v| v.len() == 1536));
    let requests = requests.lock().unwrap();
    let sizes: Vec<usize> = requests
        .iter()
        .map(|r| r["input"].as_array().unwrap().len())
        .collect();
    assert_eq!(sizes, [64, 6]);
    assert!(
        requests
            .iter()
            .all(|r| r["model"] == "text-embedding-3-small")
    );
    let bearer = format!("Bearer {KEY}");
    let authorizations = authorizations.lock().unwrap();
    assert_eq!(authorizations.len(), 2);
    assert!(
        authorizations
            .iter()
            .all(|a| a.as_deref() == Some(&*bearer))
    );
}

/// The self-hosted model needs no key, and gets no `Authorization` header.
#[tokio::test]
async fn llama_server_works_without_a_key() {
    let spec = EmbedderType::default().spec();
    let (embedder, requests, authorizations) =
        serve_keyed(spec, None, |body| Json(good(body)).into_response()).await;
    let two = texts(&["a", "b"]);
    let vectors = embedder.embed(&two, &EmbedMode::Passage).await.unwrap();
    assert_eq!(vectors, [vector("a"), vector("b")]);
    assert_eq!(*authorizations.lock().unwrap(), [None, None]);
    assert!(
        requests
            .lock()
            .unwrap()
            .iter()
            .all(|r| r["model"] == "qwen3-0.6b")
    );
}

/// As OpenAI does, the fake quotes the key it refuses: no error may.
async fn refused(status: u16) -> EmbedderError {
    let spec = EmbedderType::Cloud(CloudModel::OpenAiSmall).spec();
    let (embedder, _, _) = serve_keyed(spec, Some(KEY), move |_| {
        let body = json!({"error": {"message": format!("Incorrect API key provided: {KEY}")}});
        (StatusCode::from_u16(status).unwrap(), Json(body)).into_response()
    })
    .await;
    let err = embedder
        .embed(&texts(&[MARKER]), &EmbedMode::Passage)
        .await
        .unwrap_err();
    let shown = format!("{err} {err:?}");
    assert!(!shown.contains(KEY) && !shown.contains(MARKER), "{shown}");
    err
}

#[tokio::test]
async fn a_refused_key_says_so_without_quoting_it() {
    for status in [401, 403] {
        let err = refused(status).await;
        assert_eq!(err, EmbedderError::Unauthorized { status });
        assert!(err.to_string().contains("API key"), "{err}");
    }
}

#[tokio::test]
async fn a_wrong_answer_gives_no_vector() {
    type Change = fn(&mut Value);
    let wrong_model = EmbedderError::WrongModel {
        expected: "qwen3-embedding-0.6b",
    };
    let cases: [(Change, EmbedderError); 7] = [
        (|r| r["model"] = json!("bge-m3"), wrong_model.clone()),
        (
            |r| drop(r.as_object_mut().unwrap().remove("model")),
            wrong_model,
        ),
        (
            |r| r["data"][0]["embedding"] = json!([1.0, 2.0]),
            EmbedderError::DimMismatch {
                expected: 1024,
                actual: 2,
            },
        ),
        (
            |r| r["data"][0]["embedding"][5] = json!(1e300),
            EmbedderError::BadResponse("a vector is not finite"),
        ),
        (
            |r| drop(r["data"].as_array_mut().unwrap().pop()),
            EmbedderError::BadResponse("a vector is missing"),
        ),
        (
            |r| r["data"][0]["index"] = json!(1),
            EmbedderError::BadResponse("an unexpected vector"),
        ),
        (
            |r| r["data"] = json!(MARKER),
            EmbedderError::BadResponse("not an embeddings response"),
        ),
    ];
    for (change, want) in cases {
        let err = fails(move |body| {
            let mut reply = good(body);
            change(&mut reply);
            Json(reply).into_response()
        });
        assert_eq!(err.await, want);
    }
}

/// The fake quotes the text in every error, as a server may.
#[tokio::test]
async fn statuses_tell_what_may_work_later() {
    let rejected = |status| EmbedderError::Rejected { status };
    for (status, want) in [
        (400, rejected(400)),
        (413, rejected(413)),
        (401, EmbedderError::Unauthorized { status: 401 }),
        (403, EmbedderError::Unauthorized { status: 403 }),
        (429, EmbedderError::Unavailable("it is busy")),
        (500, EmbedderError::Unavailable("a server error")),
        (503, EmbedderError::Unavailable("a server error")),
        (404, EmbedderError::BadResponse("an unexpected status")),
    ] {
        let err = fails(move |body| {
            (StatusCode::from_u16(status).unwrap(), body.to_string()).into_response()
        });
        assert_eq!(err.await, want);
    }
    let off = embedder("http://127.0.0.1:1/v1");
    let err = off.embed(&texts(&[MARKER]), &EmbedMode::Passage).await;
    assert_eq!(err, Err(EmbedderError::Unavailable("cannot connect")));
}

#[tokio::test]
async fn text_goes_only_to_the_configured_address() {
    let (_, elsewhere) = serve(|body| Json(good(body)).into_response()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = format!("http://{}/v1/embeddings", listener.local_addr().unwrap());
    let err = fails(move |_| {
        (
            StatusCode::TEMPORARY_REDIRECT,
            [(LOCATION, target.as_str())],
        )
            .into_response()
    });
    assert_eq!(
        err.await,
        EmbedderError::BadResponse("an unexpected status")
    );
    assert!(elsewhere.lock().unwrap().is_empty());
    // Nothing connected to the redirect target.
    let accept = tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept());
    assert!(accept.await.is_err());
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn no_text_is_logged_even_at_trace() {
    let logs = Logs::default();
    let writer = logs.clone();
    let filter = tracing_subscriber::EnvFilter::new("trace");
    // Global: the HTTP client logs from other tasks.
    tracing::subscriber::set_global_default(session_store::log_subscriber(
        move || writer.clone(),
        filter,
    ))
    .unwrap();
    tracing::trace!("the log works");
    let (embedder, _) = serve(|body| Json(good(body)).into_response()).await;
    let text = texts(&[MARKER]);
    embedder.embed(&text, &EmbedMode::Passage).await.unwrap();
    fails(|body| (StatusCode::BAD_REQUEST, body.to_string()).into_response()).await;
    fails(|body| body.to_string().into_response()).await;
    // NFR2: neither a key that works nor one that is refused is logged.
    let spec = EmbedderType::Cloud(CloudModel::OpenAiSmall).spec();
    let (keyed, _, _) = serve_keyed(spec, Some(KEY), |body| {
        Json(openai(body, 1536)).into_response()
    })
    .await;
    keyed.embed(&text, &EmbedMode::Passage).await.unwrap();
    refused(401).await;
    let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    assert!(logs.contains("the log works"), "{logs}");
    assert!(!logs.contains(MARKER), "{logs}");
    assert!(!logs.contains(KEY), "{logs}");
}

/// The real one: `./embededmodel/embed.sh on`, then
/// `cargo test --test embedder -- --ignored`.
#[tokio::test]
#[ignore = "needs the real embedder"]
async fn the_real_embedder_finds_by_meaning() {
    let base = std::env::var("SESSION_STORE_EMBEDDER_BASE_URL");
    let embedder = embedder(base.as_deref().unwrap_or("http://127.0.0.1:8088/v1"));
    let stored = texts(&[
        "Added a dark mode toggle to the settings page",
        "Fixed the OAuth callback redirect so users can log in again",
    ]);
    let stored = embedder.embed(&stored, &EmbedMode::Passage).await.unwrap();
    let mode = EmbedMode::Query {
        instruction: Some("Given a question, retrieve coding sessions that answer it".into()),
    };
    let query = texts(&["lỗi không đăng nhập được"]);
    let query = &embedder.embed(&query, &mode).await.unwrap()[0];
    let score = |v: &Vec<f32>| v.iter().zip(query).map(|(a, b)| a * b).sum::<f32>();
    assert!(score(&stored[1]) > score(&stored[0]) + 0.1);
}
