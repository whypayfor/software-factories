//! Voice dictation setting, manifest status and model file routes.

use axum::{
    Json,
    body::Body,
    extract::{Path, State, rejection::JsonRejection},
    http::{HeaderMap, StatusCode, header},
    response::Response,
};
use serde::{Deserialize, Serialize};
use sf_db::{AuditActor, InstanceSettingsStore};
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio_util::io::ReaderStream;

use super::{AppState, auth::Auth, error::ApiError};

const CACHE_CONTROL: &str = "private, max-age=31536000, immutable";
const CONTENT_TYPE: &str = "application/octet-stream";

/// One manifest file returned by the voice status API.
#[derive(Debug, Serialize)]
struct VoiceFileResponse {
    name: &'static str,
    bytes: u64,
    sha256: &'static str,
    path: String,
}

/// The pinned model description returned by the voice status API.
#[derive(Debug, Serialize)]
struct VoiceModelResponse {
    id: &'static str,
    name: &'static str,
    revision: &'static str,
    license: &'static str,
    attribution: &'static str,
    total_bytes: u64,
    files: Vec<VoiceFileResponse>,
}

/// The voice dictation status response.
#[derive(Debug, Serialize)]
pub(super) struct VoiceResponse {
    enabled: bool,
    installed: bool,
    model: VoiceModelResponse,
}

/// Request body for changing the instance voice dictation setting.
#[derive(Debug, Deserialize)]
pub(super) struct SetVoiceRequest {
    enabled: bool,
}

fn require_instance_admin(auth: &Auth) -> Result<(), ApiError> {
    if auth.0.instance_admin {
        Ok(())
    } else {
        Err(ApiError::NotFound)
    }
}

async fn voice_response(state: &AppState) -> Result<VoiceResponse, ApiError> {
    let enabled = InstanceSettingsStore::new(state.db.clone())
        .voice_dictation_enabled()
        .await?;
    let manifest = state.voice_manifest;
    let installed = manifest.is_installed(&state.voice_dir, state.voice_dir_override);
    let files = manifest
        .files
        .iter()
        .map(|file| VoiceFileResponse {
            name: file.name,
            bytes: file.bytes,
            sha256: file.sha256,
            path: format!("/v1/voice/model/{}/{}", manifest.revision, file.name),
        })
        .collect();
    Ok(VoiceResponse {
        enabled,
        installed,
        model: VoiceModelResponse {
            id: manifest.id,
            name: manifest.name,
            revision: manifest.revision,
            license: manifest.license,
            attribution: manifest.attribution,
            total_bytes: manifest.total_bytes(),
            files,
        },
    })
}

/// Returns whether voice dictation is enabled and the pinned model manifest.
pub(super) async fn get(
    State(state): State<AppState>,
    _auth: Auth,
) -> Result<Json<VoiceResponse>, ApiError> {
    Ok(Json(voice_response(&state).await?))
}

/// Updates the instance voice dictation setting.
pub(super) async fn set_instance(
    State(state): State<AppState>,
    auth: Auth,
    payload: Result<Json<SetVoiceRequest>, JsonRejection>,
) -> Result<Json<VoiceResponse>, ApiError> {
    require_instance_admin(&auth)?;
    let Json(request) =
        payload.map_err(|_| ApiError::BadRequest("invalid request body".to_owned()))?;
    InstanceSettingsStore::new(state.db.clone())
        .set_voice_dictation_enabled_audited(
            request.enabled,
            AuditActor::from_principal(auth.0.principal),
            &auth.audit_context(None, None),
        )
        .await?;
    Ok(Json(voice_response(&state).await?))
}

enum ByteRange {
    Ignore,
    Unsatisfiable,
    Satisfiable { start: u64, end: u64 },
}

fn parse_range(value: &str, size: u64) -> ByteRange {
    let Some(spec) = value.strip_prefix("bytes=") else {
        return ByteRange::Ignore;
    };
    let spec = spec.trim();
    if spec.contains(',') {
        return ByteRange::Ignore;
    }
    let Some((start_raw, end_raw)) = spec.split_once('-') else {
        return ByteRange::Ignore;
    };
    if start_raw.is_empty() && end_raw.is_empty() {
        return ByteRange::Ignore;
    }
    if start_raw.is_empty() {
        let Ok(suffix) = end_raw.parse::<u64>() else {
            return ByteRange::Ignore;
        };
        if suffix == 0 || size == 0 {
            return ByteRange::Unsatisfiable;
        }
        let start = size.saturating_sub(suffix);
        return ByteRange::Satisfiable {
            start,
            end: size - 1,
        };
    }
    let Ok(start) = start_raw.parse::<u64>() else {
        return ByteRange::Ignore;
    };
    if end_raw.is_empty() {
        if start >= size {
            return ByteRange::Unsatisfiable;
        }
        return ByteRange::Satisfiable {
            start,
            end: size - 1,
        };
    }
    let Ok(end) = end_raw.parse::<u64>() else {
        return ByteRange::Ignore;
    };
    if start > end {
        return ByteRange::Ignore;
    }
    if start >= size {
        return ByteRange::Unsatisfiable;
    }
    ByteRange::Satisfiable {
        start,
        end: end.min(size - 1),
    }
}

fn map_io_error(error: std::io::Error) -> ApiError {
    if error.kind() == std::io::ErrorKind::NotFound {
        ApiError::NotFound
    } else {
        ApiError::Internal(Box::new(error))
    }
}

fn response_error(error: axum::http::Error) -> ApiError {
    ApiError::Internal(Box::new(error))
}

fn not_modified(etag: &str) -> Result<Response, ApiError> {
    Response::builder()
        .status(StatusCode::NOT_MODIFIED)
        .header(header::ETAG, etag)
        .header(header::CACHE_CONTROL, CACHE_CONTROL)
        .header(header::ACCEPT_RANGES, "bytes")
        .body(Body::empty())
        .map_err(response_error)
}

fn range_not_satisfiable(size: u64) -> Result<Response, ApiError> {
    Response::builder()
        .status(StatusCode::RANGE_NOT_SATISFIABLE)
        .header(header::CONTENT_RANGE, format!("bytes */{size}"))
        .body(Body::empty())
        .map_err(response_error)
}

async fn serve_model(
    state: &AppState,
    revision: &str,
    name: &str,
    head: bool,
    headers: &HeaderMap,
) -> Result<Response, ApiError> {
    let enabled = InstanceSettingsStore::new(state.db.clone())
        .voice_dictation_enabled()
        .await?;
    if !enabled {
        return Err(ApiError::NotFound);
    }
    let manifest = state.voice_manifest;
    if revision != manifest.revision {
        return Err(ApiError::NotFound);
    }
    let Some(file) = manifest.file(name) else {
        return Err(ApiError::NotFound);
    };
    if !manifest.is_installed(&state.voice_dir, state.voice_dir_override) {
        return Err(ApiError::NotFound);
    }
    let etag = format!("\"{}\"", file.sha256);
    if headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        == Some(etag.as_str())
    {
        return not_modified(&etag);
    }
    let size = file.bytes;
    let range = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok())
        .map_or(ByteRange::Ignore, |value| parse_range(value, size));
    let (status, start, length, content_range) = match range {
        ByteRange::Ignore => (StatusCode::OK, 0, size, None),
        ByteRange::Unsatisfiable => return range_not_satisfiable(size),
        ByteRange::Satisfiable { start, end } => (
            StatusCode::PARTIAL_CONTENT,
            start,
            end - start + 1,
            Some(format!("bytes {start}-{end}/{size}")),
        ),
    };
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, CONTENT_TYPE)
        .header(header::CONTENT_LENGTH, length.to_string())
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, &etag)
        .header(header::CACHE_CONTROL, CACHE_CONTROL);
    if let Some(content_range) = content_range {
        builder = builder.header(header::CONTENT_RANGE, content_range);
    }
    let body = if head {
        Body::empty()
    } else {
        let path = manifest.file_path(&state.voice_dir, state.voice_dir_override, file);
        let mut file = tokio::fs::File::open(path).await.map_err(map_io_error)?;
        if start > 0 {
            file.seek(SeekFrom::Start(start))
                .await
                .map_err(map_io_error)?;
        }
        Body::from_stream(ReaderStream::new(file.take(length)))
    };
    builder.body(body).map_err(response_error)
}

/// Streams one pinned model file.
pub(super) async fn model(
    State(state): State<AppState>,
    _auth: Auth,
    params: Result<Path<(String, String)>, axum::extract::rejection::PathRejection>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let Path((revision, name)) = params.map_err(|_| ApiError::NotFound)?;
    serve_model(&state, &revision, &name, false, &headers).await
}

/// Returns the headers for one pinned model file without a body.
pub(super) async fn model_head(
    State(state): State<AppState>,
    _auth: Auth,
    params: Result<Path<(String, String)>, axum::extract::rejection::PathRejection>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let Path((revision, name)) = params.map_err(|_| ApiError::NotFound)?;
    serve_model(&state, &revision, &name, true, &headers).await
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use axum::{
        http::{HeaderName, StatusCode, header},
        response::Response,
    };
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use sf_core::{
        authz::{BuiltinRole, Principal},
        ids::UserId,
    };
    use sf_db::{ApiKeys, AuditActor, AuditContext, InstanceSettingsStore, Tenancy};

    use crate::{
        http::test_support::{RouteEnv, request, send_json, test_env},
        voice::{VoiceFile, VoiceManifest},
    };

    const SHA_ENCODER: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_DECODER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const SHA_VOCAB: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    static TEST_FILES: &[VoiceFile] = &[
        VoiceFile {
            name: "encoder.onnx",
            bytes: 6,
            sha256: SHA_ENCODER,
        },
        VoiceFile {
            name: "decoder.onnx",
            bytes: 4,
            sha256: SHA_DECODER,
        },
        VoiceFile {
            name: "vocab.txt",
            bytes: 3,
            sha256: SHA_VOCAB,
        },
    ];

    static TEST_MANIFEST: VoiceManifest = VoiceManifest {
        id: "test-model",
        name: "Test Model",
        repository: "test/repository",
        revision: "rev-test",
        license: "CC0-1.0",
        attribution: "Test attribution",
        files: TEST_FILES,
    };

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "sf-server-voice-{label}-{}",
                uuid::Uuid::now_v7().simple()
            ));
            std::fs::create_dir_all(&path).expect("creates temp dir");
            Self { path }
        }

        fn write(&self, relative: &str, contents: &[u8]) {
            let path = self.path.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("creates fixture parent");
            }
            std::fs::write(path, contents).expect("writes fixture file");
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn contents_for(name: &str) -> &'static [u8] {
        match name {
            "encoder.onnx" => b"abcdef",
            "decoder.onnx" => b"1234",
            _ => b"xyz",
        }
    }

    fn write_model(dir: &TempDir, manifest: &VoiceManifest, direct: bool) {
        for file in manifest.files {
            let relative = if direct {
                file.name.to_owned()
            } else {
                format!("{}/{}/{}", manifest.id, manifest.revision, file.name)
            };
            dir.write(&relative, contents_for(file.name));
        }
    }

    async fn voice_env() -> Option<(RouteEnv, TempDir)> {
        let mut env = test_env().await?;
        let dir = TempDir::new("model");
        env.state.voice_dir = dir.path.clone();
        env.state.voice_dir_override = false;
        env.state.voice_manifest = &TEST_MANIFEST;
        Some((env, dir))
    }

    async fn make_instance_admin(env: &RouteEnv) -> (UserId, String) {
        let tenancy = Tenancy::new(env.db.clone());
        let user = tenancy
            .create_user("instance-admin@example.com", "Instance Admin", true)
            .await
            .expect("creates instance admin");
        tenancy
            .bind_role(env.org, None, Principal::User(user.id), BuiltinRole::Owner)
            .await
            .expect("binds role");
        let (_, key) = ApiKeys::new(env.db.clone())
            .create(
                env.org,
                Principal::User(user.id),
                "instance-admin",
                None,
                None,
            )
            .await
            .expect("creates instance admin key");
        (user.id, key)
    }

    fn header_value(response: &Response, name: HeaderName) -> String {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .expect("header present")
            .to_owned()
    }

    async fn response_body(response: Response) -> Vec<u8> {
        response
            .into_body()
            .collect()
            .await
            .expect("collects body")
            .to_bytes()
            .to_vec()
    }

    async fn audit_rows(env: &RouteEnv) -> Vec<Value> {
        let rows: Vec<(String, Value)> = sqlx::query_as(
            "SELECT action, detail FROM audit_events
             WHERE action = 'instance.voice_updated'
             ORDER BY id ASC",
        )
        .fetch_all(env.db.pool())
        .await
        .expect("reads audit rows");
        rows.into_iter().map(|(_, detail)| detail).collect()
    }

    #[tokio::test]
    async fn voice_status_reports_enabled_and_installation_from_file_sizes() {
        let Some((env, dir)) = voice_env().await else {
            return;
        };
        let (status, _) = send_json(&env.state, "GET", "/v1/voice", None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, body) =
            send_json(&env.state, "GET", "/v1/voice", Some(&env.member_key), None).await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body["enabled"], true);
        assert_eq!(body["installed"], false);
        assert_eq!(body["model"]["id"], "test-model");
        assert_eq!(body["model"]["name"], "Test Model");
        assert_eq!(body["model"]["revision"], "rev-test");
        assert_eq!(body["model"]["license"], "CC0-1.0");
        assert_eq!(body["model"]["attribution"], "Test attribution");
        assert_eq!(body["model"]["total_bytes"], 13);
        assert_eq!(
            body["model"]["files"],
            json!([
                {
                    "name": "encoder.onnx",
                    "bytes": 6,
                    "sha256": SHA_ENCODER,
                    "path": "/v1/voice/model/rev-test/encoder.onnx",
                },
                {
                    "name": "decoder.onnx",
                    "bytes": 4,
                    "sha256": SHA_DECODER,
                    "path": "/v1/voice/model/rev-test/decoder.onnx",
                },
                {
                    "name": "vocab.txt",
                    "bytes": 3,
                    "sha256": SHA_VOCAB,
                    "path": "/v1/voice/model/rev-test/vocab.txt",
                },
            ])
        );

        write_model(&dir, &TEST_MANIFEST, false);
        let (status, body) =
            send_json(&env.state, "GET", "/v1/voice", Some(&env.member_key), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["installed"], true);

        dir.write("test-model/rev-test/decoder.onnx", b"12345");
        let (status, body) =
            send_json(&env.state, "GET", "/v1/voice", Some(&env.member_key), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["installed"], false);
    }

    #[tokio::test]
    async fn instance_admin_toggles_voice_setting_with_audit_only_on_change() {
        let Some((env, _dir)) = voice_env().await else {
            return;
        };
        let (_admin_id, admin_key) = make_instance_admin(&env).await;
        let (status, _) = send_json(
            &env.state,
            "PUT",
            "/v1/instance/voice",
            Some(&env.owner_key),
            Some(&json!({"enabled": false})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, body) =
            send_json(&env.state, "GET", "/v1/voice", Some(&env.owner_key), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["enabled"], true);
        assert!(audit_rows(&env).await.is_empty());

        let (status, body) = send_json(
            &env.state,
            "PUT",
            "/v1/instance/voice",
            Some(&admin_key),
            Some(&json!({"enabled": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body["enabled"], false);
        assert_eq!(body["model"]["id"], "test-model");
        let rows = audit_rows(&env).await;
        assert_eq!(rows, vec![json!({"enabled": false})]);

        let (status, body) = send_json(
            &env.state,
            "PUT",
            "/v1/instance/voice",
            Some(&admin_key),
            Some(&json!({"enabled": false})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body["enabled"], false);
        assert_eq!(audit_rows(&env).await.len(), 1);

        let (status, body) = send_json(
            &env.state,
            "PUT",
            "/v1/instance/voice",
            Some(&admin_key),
            Some(&json!({"enabled": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "response was {body}");
        assert_eq!(body["enabled"], true);
        assert_eq!(
            audit_rows(&env).await,
            vec![json!({"enabled": false}), json!({"enabled": true})]
        );
    }

    #[tokio::test]
    async fn model_route_serves_whole_head_ranges_etag_and_refusals() {
        let Some((env, dir)) = voice_env().await else {
            return;
        };
        write_model(&dir, &TEST_MANIFEST, false);
        let path = "/v1/voice/model/rev-test/encoder.onnx";
        let etag = format!("\"{SHA_ENCODER}\"");

        let response = request(&env.state, "GET", path, Some(&env.member_key), None, &[]).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header_value(&response, header::CONTENT_TYPE),
            "application/octet-stream"
        );
        assert_eq!(header_value(&response, header::CONTENT_LENGTH), "6");
        assert_eq!(header_value(&response, header::ACCEPT_RANGES), "bytes");
        assert_eq!(header_value(&response, header::ETAG), etag);
        assert_eq!(
            header_value(&response, header::CACHE_CONTROL),
            "private, max-age=31536000, immutable"
        );
        assert_eq!(response_body(response).await, b"abcdef");

        let response = request(&env.state, "HEAD", path, Some(&env.member_key), None, &[]).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header_value(&response, header::CONTENT_TYPE),
            "application/octet-stream"
        );
        assert_eq!(header_value(&response, header::CONTENT_LENGTH), "6");
        assert_eq!(header_value(&response, header::ACCEPT_RANGES), "bytes");
        assert_eq!(header_value(&response, header::ETAG), etag);
        assert_eq!(
            header_value(&response, header::CACHE_CONTROL),
            "private, max-age=31536000, immutable"
        );
        assert!(response_body(response).await.is_empty());

        for (range, expected, content_range) in [
            ("bytes=2-5", &b"cdef"[..], "bytes 2-5/6"),
            ("bytes=4-", &b"ef"[..], "bytes 4-5/6"),
            ("bytes=-3", &b"def"[..], "bytes 3-5/6"),
        ] {
            let response = request(
                &env.state,
                "GET",
                path,
                Some(&env.member_key),
                None,
                &[("Range", range)],
            )
            .await;
            assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT, "{range}");
            assert_eq!(
                header_value(&response, header::CONTENT_RANGE),
                content_range
            );
            assert_eq!(
                header_value(&response, header::CONTENT_LENGTH),
                expected.len().to_string()
            );
            assert_eq!(response_body(response).await, expected);
        }

        for range in ["bytes=0-1,3-4", "nonsense", "bytes=5-2"] {
            let response = request(
                &env.state,
                "GET",
                path,
                Some(&env.member_key),
                None,
                &[("Range", range)],
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK, "{range}");
            assert_eq!(response_body(response).await, b"abcdef");
        }

        let response = request(
            &env.state,
            "GET",
            path,
            Some(&env.member_key),
            None,
            &[("Range", "bytes=6-")],
        )
        .await;
        assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(header_value(&response, header::CONTENT_RANGE), "bytes */6");
        assert!(response_body(response).await.is_empty());

        let response = request(
            &env.state,
            "GET",
            path,
            Some(&env.member_key),
            None,
            &[("If-None-Match", etag.as_str())],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert!(response_body(response).await.is_empty());

        for uri in [
            "/v1/voice/model/rev-test/unknown.onnx",
            "/v1/voice/model/rev-test/..%2Fsecret",
            "/v1/voice/model/wrong-rev/encoder.onnx",
        ] {
            let response = request(&env.state, "GET", uri, Some(&env.member_key), None, &[]).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
        }

        let response = request(&env.state, "GET", path, None, None, &[]).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        InstanceSettingsStore::new(env.db.clone())
            .set_voice_dictation_enabled_audited(
                false,
                AuditActor::System,
                &AuditContext::default(),
            )
            .await
            .expect("disables voice dictation");
        for method in ["GET", "HEAD"] {
            let response =
                request(&env.state, method, path, Some(&env.member_key), None, &[]).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method}");
        }
    }

    #[tokio::test]
    async fn model_route_returns_not_found_when_model_is_not_installed() {
        let Some((env, _dir)) = voice_env().await else {
            return;
        };
        let response = request(
            &env.state,
            "GET",
            "/v1/voice/model/rev-test/encoder.onnx",
            Some(&env.member_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn model_layout_uses_nested_default_directory_or_direct_override() {
        let Some((env, dir)) = voice_env().await else {
            return;
        };
        write_model(&dir, &TEST_MANIFEST, false);
        let response = request(
            &env.state,
            "GET",
            "/v1/voice/model/rev-test/encoder.onnx",
            Some(&env.member_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response_body(response).await, b"abcdef");

        let Some((mut env, dir)) = voice_env().await else {
            return;
        };
        write_model(&dir, &TEST_MANIFEST, true);
        let (status, body) =
            send_json(&env.state, "GET", "/v1/voice", Some(&env.member_key), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["installed"], false);
        env.state.voice_dir_override = true;
        let (status, body) =
            send_json(&env.state, "GET", "/v1/voice", Some(&env.member_key), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["installed"], true);
        let response = request(
            &env.state,
            "GET",
            "/v1/voice/model/rev-test/encoder.onnx",
            Some(&env.member_key),
            None,
            &[],
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response_body(response).await, b"abcdef");
    }
}
