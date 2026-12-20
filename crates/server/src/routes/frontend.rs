//! Serves the built web app (`packages/local-web/dist`), embedded in the
//! binary, next to the API on the same port. Unknown page routes get
//! `index.html` so the client-side router can handle them; unknown files
//! (anything with an extension, or under `/assets/`) get a 404 so a stale
//! page never receives HTML in place of a script.

use axum::{
    body::Body,
    extract::Path,
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use rust_embed::RustEmbed;

#[derive(RustEmbed)]
#[folder = "../../packages/local-web/dist"]
struct Assets;

/// Vite fingerprints everything it emits under `assets/`, so those files never
/// change under the same name.
const IMMUTABLE_CACHE: &str = "public, max-age=31536000, immutable";
/// `index.html` and unhashed files (favicons, manifest) must be revalidated so
/// a new build is picked up straight away.
const REVALIDATE_CACHE: &str = "no-cache";

pub(super) async fn serve_frontend(Path(path): Path<String>) -> Response {
    serve_file(path.trim_start_matches('/'))
}

pub(super) async fn serve_frontend_root() -> Response {
    serve_file("index.html")
}

fn serve_file(path: &str) -> Response {
    if let Some(content) = Assets::get(path) {
        let mime = mime_guess::from_path(path).first_or_octet_stream();
        return file_response(
            content.data.into_owned(),
            mime.as_ref(),
            cache_control(path),
        );
    }

    if is_file_request(path) {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("404 Not Found"))
            .unwrap();
    }

    match Assets::get("index.html") {
        Some(index) => file_response(
            index.data.into_owned(),
            "text/html; charset=utf-8",
            REVALIDATE_CACHE,
        ),
        None => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::from("404 Not Found"))
            .unwrap(),
    }
}

fn file_response(data: Vec<u8>, mime: &str, cache: &'static str) -> Response {
    let content_type = HeaderValue::from_str(mime)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, HeaderValue::from_static(cache)),
        ],
        data,
    )
        .into_response()
}

fn cache_control(path: &str) -> &'static str {
    if path.starts_with("assets/") {
        IMMUTABLE_CACHE
    } else {
        REVALIDATE_CACHE
    }
}

/// True when the path names a file rather than a client-side route: it sits
/// under `assets/`, or its last segment has an extension (`app.js`,
/// `favicon.svg`). Routes such as `workspaces/123` fall back to `index.html`.
fn is_file_request(path: &str) -> bool {
    if path.starts_with("assets/") {
        return true;
    }
    let last = path.rsplit('/').next().unwrap_or(path);
    last.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty()
            && (1..=8).contains(&ext.len())
            && ext.bytes().all(|b| b.is_ascii_alphanumeric())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routes_fall_back_and_files_do_not() {
        assert!(!is_file_request("workspaces/123"));
        assert!(!is_file_request("settings"));
        assert!(!is_file_request(""));
        assert!(!is_file_request(".well-known"));
        assert!(is_file_request("assets/index-abc.js"));
        assert!(is_file_request("assets/whatever"));
        assert!(is_file_request("favicon.svg"));
        assert!(is_file_request("deep/path/missing.png"));
    }

    #[test]
    fn hashed_assets_are_cached_forever() {
        assert_eq!(cache_control("assets/index-abc.js"), IMMUTABLE_CACHE);
        assert_eq!(cache_control("index.html"), REVALIDATE_CACHE);
        assert_eq!(cache_control("favicon-vk-light.svg"), REVALIDATE_CACHE);
    }

    #[test]
    fn unknown_route_serves_index_and_missing_file_404s() {
        let page = serve_file("workspaces/123");
        assert_eq!(page.status(), StatusCode::OK);
        assert_eq!(
            page.headers()[header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );

        let missing = serve_file("assets/definitely-not-built-xyz.js");
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }
}
