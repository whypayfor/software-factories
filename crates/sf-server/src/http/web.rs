//! Static file serving for the web UI.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use axum::{
    Router,
    body::Body,
    extract::Request,
    http::{Method, StatusCode, header},
    response::{IntoResponse, Response},
};

use super::error::ApiError;

const INDEX_FILE: &str = "index.html";
const INDEX_CACHE_CONTROL: &str = "no-cache";
const ASSETS_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";

/// Adds a static-file fallback serving the web UI from `web_dir`.
pub(crate) fn attach(router: Router, web_dir: PathBuf) -> Router {
    let web_dir = Arc::new(web_dir);
    router.fallback(move |request: Request| {
        let web_dir = Arc::clone(&web_dir);
        async move { serve(&web_dir, request).await }
    })
}

async fn serve(web_dir: &Path, request: Request) -> Response {
    let method = request.method().clone();
    if method != Method::GET && method != Method::HEAD {
        return ApiError::NotFound.into_response();
    }
    let path = request.uri().path();
    if is_reserved_path(path) {
        return ApiError::NotFound.into_response();
    }
    match resolve(web_dir, path, method == Method::HEAD).await {
        Ok(response) => response,
        Err(ServeError::NotFound) => ApiError::NotFound.into_response(),
        Err(ServeError::Internal(error)) => {
            tracing::error!(error = %error, "failed to serve web ui file");
            ApiError::Internal(Box::new(error)).into_response()
        }
    }
}

fn is_reserved_path(path: &str) -> bool {
    path == "/healthz"
        || path == "/v1"
        || path.starts_with("/v1/")
        || path == "/gateway"
        || path.starts_with("/gateway/")
}

enum ServeError {
    NotFound,
    Internal(std::io::Error),
}

async fn resolve(web_dir: &Path, raw_path: &str, head: bool) -> Result<Response, ServeError> {
    let decoded = decode_path(raw_path).ok_or(ServeError::NotFound)?;
    let relative = relative_path(&decoded).ok_or(ServeError::NotFound)?;
    let root = tokio::fs::canonicalize(web_dir).await.map_err(map_io)?;
    if !relative.as_os_str().is_empty() {
        let candidate = root.join(&relative);
        match tokio::fs::canonicalize(&candidate).await {
            Ok(resolved) => {
                if !resolved.starts_with(&root) {
                    return Err(ServeError::NotFound);
                }
                match tokio::fs::metadata(&resolved).await {
                    Ok(metadata) if metadata.is_file() => {
                        let bytes = tokio::fs::read(&resolved).await.map_err(map_io)?;
                        return Ok(file_response(
                            bytes,
                            content_type_for(&resolved),
                            cache_control_for(&relative),
                            head,
                        ));
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(ServeError::Internal(error)),
                }
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) => {}
            Err(error) => return Err(ServeError::Internal(error)),
        }
    }
    serve_index(&root, head).await
}

async fn serve_index(root: &Path, head: bool) -> Result<Response, ServeError> {
    let index = root.join(INDEX_FILE);
    let resolved = tokio::fs::canonicalize(&index).await.map_err(map_io)?;
    if !resolved.starts_with(root) {
        return Err(ServeError::NotFound);
    }
    let metadata = tokio::fs::metadata(&resolved).await.map_err(map_io)?;
    if !metadata.is_file() {
        return Err(ServeError::NotFound);
    }
    let bytes = tokio::fs::read(&resolved).await.map_err(map_io)?;
    Ok(file_response(
        bytes,
        "text/html; charset=utf-8",
        Some(INDEX_CACHE_CONTROL),
        head,
    ))
}

fn map_io(error: std::io::Error) -> ServeError {
    if error.kind() == std::io::ErrorKind::NotFound {
        ServeError::NotFound
    } else {
        ServeError::Internal(error)
    }
}

fn decode_path(raw: &str) -> Option<String> {
    let rest = raw.strip_prefix('/')?;
    let bytes = percent_decode(rest)?;
    let decoded = String::from_utf8(bytes).ok()?;
    if decoded.starts_with('/') || decoded.contains('\0') {
        return None;
    }
    Some(decoded)
}

fn percent_decode(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let high = hex_value(bytes[index + 1])?;
            let low = hex_value(bytes[index + 2])?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    Some(decoded)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn relative_path(decoded: &str) -> Option<PathBuf> {
    let mut relative = PathBuf::new();
    for component in decoded.split('/') {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            return None;
        }
        relative.push(component);
    }
    Some(relative)
}

fn cache_control_for(relative: &Path) -> Option<&'static str> {
    if relative == Path::new(INDEX_FILE) {
        Some(INDEX_CACHE_CONTROL)
    } else if relative.starts_with("assets") && relative.components().count() > 1 {
        Some(ASSETS_CACHE_CONTROL)
    } else {
        None
    }
}

fn content_type_for(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json" | "map") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        Some("xml") => "application/xml",
        Some("pdf") => "application/pdf",
        _ => "application/octet-stream",
    }
}

fn file_response(
    body: Vec<u8>,
    content_type: &'static str,
    cache_control: Option<&'static str>,
    head: bool,
) -> Response {
    let length = body.len();
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, length.to_string());
    if let Some(cache_control) = cache_control {
        builder = builder.header(header::CACHE_CONTROL, cache_control);
    }
    let body = if head {
        Body::empty()
    } else {
        Body::from(body)
    };
    match builder.body(body) {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(error = %error, "failed to build web ui response");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use axum::{
        Router,
        body::Body,
        http::{HeaderMap, Method, Request, StatusCode, header},
        routing::get,
    };
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::attach;

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "sf-server-web-{label}-{}",
                uuid::Uuid::now_v7().simple()
            ));
            std::fs::create_dir_all(&path).expect("creates temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn app(web_dir: &Path) -> Router {
        attach(
            Router::new()
                .route("/healthz", get(|| async { "ok" }))
                .route("/v1/known", get(|| async { "known" })),
            web_dir.to_path_buf(),
        )
    }

    async fn send(app: &Router, method: Method, uri: &str) -> (StatusCode, HeaderMap, Vec<u8>) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .expect("request builds");
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("request succeeds");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body collects")
            .to_bytes()
            .to_vec();
        (status, headers, bytes)
    }

    fn fixture() -> TempDir {
        let dir = TempDir::new("fixture");
        std::fs::create_dir_all(dir.path.join("assets")).expect("creates assets dir");
        std::fs::write(dir.path.join("index.html"), "<html>app</html>").expect("writes index");
        std::fs::write(dir.path.join("assets/app.js"), "console.log(1);").expect("writes js");
        std::fs::write(dir.path.join("assets/site.css"), "body{}").expect("writes css");
        dir
    }

    #[tokio::test]
    async fn serves_files_with_content_type_and_cache_headers() {
        let dir = fixture();
        let app = app(&dir.path);

        let (status, headers, body) = send(&app, Method::GET, "/").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
        assert_eq!(body, b"<html>app</html>");

        let (status, headers, body) = send(&app, Method::GET, "/assets/app.js").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/javascript; charset=utf-8")
        );
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("public, max-age=31536000, immutable")
        );
        assert_eq!(body, b"console.log(1);");

        let (status, headers, _) = send(&app, Method::GET, "/assets/site.css").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/css; charset=utf-8")
        );
    }

    #[tokio::test]
    async fn head_returns_headers_without_body() {
        let dir = fixture();
        let app = app(&dir.path);

        let (status, headers, body) = send(&app, Method::HEAD, "/assets/app.js").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/javascript; charset=utf-8")
        );
        assert_eq!(
            headers
                .get(header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()),
            Some("15")
        );
        assert!(body.is_empty());
    }

    #[tokio::test]
    async fn unknown_ui_path_returns_index_html() {
        let dir = fixture();
        let app = app(&dir.path);

        let (status, headers, body) = send(&app, Method::GET, "/sessions/abc").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );
        assert_eq!(body, b"<html>app</html>");
    }

    #[tokio::test]
    async fn unknown_api_path_still_returns_json_not_found() {
        let dir = fixture();
        let app = app(&dir.path);

        let (status, headers, body) = send(&app, Method::GET, "/v1/unknown").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        let value: Value = serde_json::from_slice(&body).expect("body is json");
        assert_eq!(
            value,
            json!({"error": {"code": "not_found", "message": "not found"}})
        );

        let (status, _, _) = send(&app, Method::GET, "/healthz").await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, body) = send(&app, Method::GET, "/v1/known").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, b"known");
    }

    #[tokio::test]
    async fn traversal_and_absolute_paths_are_refused() {
        let dir = fixture();
        let app = app(&dir.path);

        for uri in [
            "/../secret",
            "/%2e%2e/secret",
            "/%2E%2E%2Fsecret",
            "/assets/../../secret",
            "//etc/passwd",
            "/%2fetc/passwd",
            "/%zz",
        ] {
            let (status, _, _) = send(&app, Method::GET, uri).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "uri {uri} was not refused");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_outside_the_directory_is_refused() {
        let dir = fixture();
        let outside = TempDir::new("outside");
        std::fs::write(outside.path.join("secret.txt"), "secret").expect("writes secret");
        std::os::unix::fs::symlink(
            outside.path.join("secret.txt"),
            dir.path.join("assets/leak.txt"),
        )
        .expect("creates symlink");
        let app = app(&dir.path);

        let (status, _, _) = send(&app, Method::GET, "/assets/leak.txt").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
