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
#[cfg(feature = "embed-web")]
use rust_embed::RustEmbed;

use super::error::ApiError;

const INDEX_FILE: &str = "index.html";
const INDEX_CACHE_CONTROL: &str = "no-cache";
const ASSETS_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";

#[cfg(feature = "embed-web")]
#[derive(RustEmbed)]
#[folder = "../../web/dist/"]
struct EmbeddedAssets;

/// Where the web UI files come from.
pub(crate) enum WebSource {
    /// Files read from a directory on disk.
    Directory(PathBuf),
    /// Files compiled into the binary from `web/dist`.
    #[cfg(feature = "embed-web")]
    Embedded,
    /// Files held in memory, used by tests.
    #[cfg(test)]
    Memory(std::collections::BTreeMap<String, Vec<u8>>),
}

impl WebSource {
    /// Chooses the UI source: an explicit directory, then embedded files, then none.
    pub(crate) fn select(web_dir: Option<PathBuf>) -> Option<Self> {
        if let Some(web_dir) = web_dir {
            return Some(Self::Directory(web_dir));
        }
        #[cfg(feature = "embed-web")]
        {
            Some(Self::Embedded)
        }
        #[cfg(not(feature = "embed-web"))]
        {
            None
        }
    }

    /// Describes the source for startup logs.
    pub(crate) fn description(&self) -> String {
        match self {
            Self::Directory(path) => path.display().to_string(),
            #[cfg(feature = "embed-web")]
            Self::Embedded => "embedded".to_owned(),
            #[cfg(test)]
            Self::Memory(_) => "memory".to_owned(),
        }
    }

    async fn read(&self, relative: &Path) -> Result<Option<Vec<u8>>, ServeError> {
        match self {
            Self::Directory(web_dir) => read_directory(web_dir, relative).await,
            #[cfg(feature = "embed-web")]
            Self::Embedded => {
                Ok(EmbeddedAssets::get(&path_key(relative)).map(|file| file.data.into_owned()))
            }
            #[cfg(test)]
            Self::Memory(files) => Ok(files.get(&path_key(relative)).cloned()),
        }
    }
}

async fn read_directory(web_dir: &Path, relative: &Path) -> Result<Option<Vec<u8>>, ServeError> {
    let root = tokio::fs::canonicalize(web_dir).await.map_err(map_io)?;
    let candidate = root.join(relative);
    let resolved = match tokio::fs::canonicalize(&candidate).await {
        Ok(resolved) => resolved,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(ServeError::Internal(error)),
    };
    if !resolved.starts_with(&root) {
        return Err(ServeError::NotFound);
    }
    match tokio::fs::metadata(&resolved).await {
        Ok(metadata) if metadata.is_file() => {
            tokio::fs::read(&resolved).await.map(Some).map_err(map_io)
        }
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(ServeError::Internal(error)),
    }
}

#[cfg(any(feature = "embed-web", test))]
fn path_key(relative: &Path) -> String {
    relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Adds a static-file fallback serving the web UI from `source`.
pub(crate) fn attach(router: Router, source: WebSource) -> Router {
    let source = Arc::new(source);
    router.fallback(move |request: Request| {
        let source = Arc::clone(&source);
        async move { serve(&source, request).await }
    })
}

async fn serve(source: &WebSource, request: Request) -> Response {
    let method = request.method().clone();
    if method != Method::GET && method != Method::HEAD {
        return ApiError::NotFound.into_response();
    }
    let path = request.uri().path();
    if is_reserved_path(path) {
        return ApiError::NotFound.into_response();
    }
    match resolve(source, path, method == Method::HEAD).await {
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

async fn resolve(source: &WebSource, raw_path: &str, head: bool) -> Result<Response, ServeError> {
    let decoded = decode_path(raw_path).ok_or(ServeError::NotFound)?;
    let relative = relative_path(&decoded).ok_or(ServeError::NotFound)?;
    if !relative.as_os_str().is_empty()
        && let Some(bytes) = source.read(&relative).await?
    {
        return Ok(file_response(
            bytes,
            content_type_for(&relative),
            cache_control_for(&relative),
            head,
        ));
    }
    let index = Path::new(INDEX_FILE);
    let bytes = source.read(index).await?.ok_or(ServeError::NotFound)?;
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
    use std::{
        collections::BTreeMap,
        path::{Path, PathBuf},
    };

    use axum::{
        Router,
        body::Body,
        http::{HeaderMap, Method, Request, StatusCode, header},
        routing::get,
    };
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::{WebSource, attach};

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

    fn app_with_source(source: WebSource) -> Router {
        attach(
            Router::new()
                .route("/healthz", get(|| async { "ok" }))
                .route("/v1/known", get(|| async { "known" })),
            source,
        )
    }

    fn app(web_dir: &Path) -> Router {
        app_with_source(WebSource::Directory(web_dir.to_path_buf()))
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
    async fn in_memory_source_serves_files_fallback_cache_headers_and_head() {
        let files = BTreeMap::from([
            ("index.html".to_owned(), b"<html>app</html>".to_vec()),
            ("assets/app.js".to_owned(), b"console.log(1);".to_vec()),
        ]);
        let app = app_with_source(WebSource::Memory(files));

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

        let (status, headers, body) = send(&app, Method::HEAD, "/assets/app.js").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers
                .get(header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()),
            Some("15")
        );
        assert!(body.is_empty());

        let (status, headers, _) = send(&app, Method::GET, "/v1/unknown").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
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
