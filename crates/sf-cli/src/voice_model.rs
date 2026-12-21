//! Fetching and verifying the pinned voice dictation model files.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context, bail};
use futures::StreamExt;
use sf_server::voice::{VoiceFile, VoiceManifest};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Builds the default Hugging Face source URL for a manifest.
pub(crate) fn default_source(manifest: &VoiceManifest) -> String {
    format!(
        "https://huggingface.co/{}/resolve/{}",
        manifest.repository, manifest.revision
    )
}

/// Downloads every manifest file that is not already present and verified.
pub(crate) async fn fetch(
    manifest: &VoiceManifest,
    voice_dir: &Path,
    direct: bool,
    base_url: &str,
) -> anyhow::Result<()> {
    let base_url = validate_source(base_url)?;
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .build()
        .context("failed to build http client")?;
    let directory = manifest_directory(manifest, voice_dir, direct);
    tokio::fs::create_dir_all(&directory)
        .await
        .with_context(|| format!("failed to create {}", directory.display()))?;
    for file in manifest.files {
        let destination = manifest.file_path(voice_dir, direct, file);
        let existing = match tokio::fs::metadata(&destination).await {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("{}: failed to inspect {}", file.name, destination.display())
                });
            }
        };
        if let Some(metadata) = existing {
            if metadata.is_file() && metadata.len() == file.bytes {
                let digest = sha256_file(&destination).await?;
                if digest == file.sha256 {
                    println!("{}: already present", file.name);
                    continue;
                }
            }
            remove_if_exists(&destination).await?;
        }
        let mut part_os = destination.as_os_str().to_os_string();
        part_os.push(".part");
        let part_path = PathBuf::from(part_os);
        remove_if_exists(&part_path).await?;
        match download_file(&client, file, &destination, &part_path, &base_url).await {
            Ok(bytes) => println!("{}: downloaded {} bytes", file.name, bytes),
            Err(error) => {
                let _ = tokio::fs::remove_file(&part_path).await;
                return Err(error);
            }
        }
    }
    println!("speech model installed in {}", directory.display());
    Ok(())
}

/// Checks every manifest file in place and returns whether all are valid.
pub(crate) async fn verify(
    manifest: &VoiceManifest,
    voice_dir: &Path,
    direct: bool,
) -> anyhow::Result<bool> {
    let mut all_ok = true;
    for file in manifest.files {
        let path = manifest.file_path(voice_dir, direct, file);
        let status = file_status(file, &path).await?;
        println!("{}: {}", file.name, status.label());
        if status != VerifyStatus::Ok {
            all_ok = false;
        }
    }
    Ok(all_ok)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VerifyStatus {
    Ok,
    Missing,
    WrongSize,
    WrongHash,
}

impl VerifyStatus {
    const fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Missing => "missing",
            Self::WrongSize => "wrong size",
            Self::WrongHash => "wrong hash",
        }
    }
}

async fn file_status(file: &VoiceFile, path: &Path) -> anyhow::Result<VerifyStatus> {
    match tokio::fs::metadata(path).await {
        Ok(metadata) if !metadata.is_file() => Ok(VerifyStatus::Missing),
        Ok(metadata) if metadata.len() != file.bytes => Ok(VerifyStatus::WrongSize),
        Ok(_) => {
            let digest = sha256_file(path).await?;
            if digest == file.sha256 {
                Ok(VerifyStatus::Ok)
            } else {
                Ok(VerifyStatus::WrongHash)
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(VerifyStatus::Missing),
        Err(error) => Err(error)
            .with_context(|| format!("{}: failed to inspect {}", file.name, path.display())),
    }
}

fn validate_source(base_url: &str) -> anyhow::Result<String> {
    let parsed =
        reqwest::Url::parse(base_url).with_context(|| format!("invalid source url {base_url}"))?;
    match parsed.scheme() {
        "http" | "https" => Ok(base_url.trim_end_matches('/').to_owned()),
        scheme => {
            bail!("unsupported source url scheme {scheme:?}: only http and https are accepted")
        }
    }
}

fn manifest_directory(manifest: &VoiceManifest, voice_dir: &Path, direct: bool) -> PathBuf {
    if direct {
        voice_dir.to_path_buf()
    } else {
        voice_dir.join(manifest.id).join(manifest.revision)
    }
}

async fn remove_if_exists(path: &Path) -> anyhow::Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("failed to remove {}", path.display())),
    }
}

async fn sha256_file(path: &Path) -> anyhow::Result<String> {
    let mut file = tokio::fs::File::open(path)
        .await
        .with_context(|| format!("failed to open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .with_context(|| format!("failed to read {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

async fn download_file(
    client: &reqwest::Client,
    file: &VoiceFile,
    destination: &Path,
    part_path: &Path,
    base_url: &str,
) -> anyhow::Result<u64> {
    let url = format!("{base_url}/{}", file.name);
    let response = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("{}: request failed", file.name))?;
    let status = response.status();
    if status != reqwest::StatusCode::OK {
        bail!("{}: source returned status {}", file.name, status.as_u16());
    }
    let mut output = tokio::fs::File::create(part_path)
        .await
        .with_context(|| format!("{}: failed to create {}", file.name, part_path.display()))?;
    let mut hasher = Sha256::new();
    let mut received = 0u64;
    let mut last_progress = Instant::now();
    let total_mb = file.bytes / 1_000_000;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("{}: failed to read response", file.name))?;
        let next = received + chunk.len() as u64;
        if next > file.bytes {
            bail!(
                "{}: response exceeds expected size {} bytes",
                file.name,
                file.bytes
            );
        }
        output
            .write_all(&chunk)
            .await
            .with_context(|| format!("{}: failed to write {}", file.name, part_path.display()))?;
        hasher.update(&chunk);
        received = next;
        if last_progress.elapsed() >= Duration::from_secs(1) {
            eprintln!("{}: {}/{} MB", file.name, received / 1_000_000, total_mb);
            last_progress = Instant::now();
        }
    }
    output
        .flush()
        .await
        .with_context(|| format!("{}: failed to flush {}", file.name, part_path.display()))?;
    drop(output);
    if received != file.bytes {
        bail!(
            "{}: expected {} bytes, got {}",
            file.name,
            file.bytes,
            received
        );
    }
    let digest = hex::encode(hasher.finalize());
    if digest != file.sha256 {
        bail!(
            "{}: sha-256 mismatch: expected {}, got {}",
            file.name,
            file.sha256,
            digest
        );
    }
    tokio::fs::rename(part_path, destination)
        .await
        .with_context(|| {
            format!(
                "{}: failed to rename to {}",
                file.name,
                destination.display()
            )
        })?;
    Ok(received)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicU64, AtomicUsize, Ordering},
        },
    };

    use axum::{
        Router,
        extract::{Path as AxumPath, State},
        http::{HeaderValue, StatusCode, header},
        response::{IntoResponse, Response},
        routing::get,
    };
    use tokio::net::TcpListener;

    use super::*;

    const ENCODER_BYTES: &[u8] = b"encoder-bytes-01";
    const VOCAB_BYTES: &[u8] = b"hello";

    static FETCH_FILES: &[VoiceFile] = &[
        VoiceFile {
            name: "encoder.bin",
            bytes: 16,
            sha256: "f110ad5c55c44c4afa05b8dd2e97eb5d11f11419307de77ebe806d3323c2fac5",
        },
        VoiceFile {
            name: "vocab.txt",
            bytes: 5,
            sha256: "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824",
        },
    ];

    static FETCH_MANIFEST: VoiceManifest = VoiceManifest {
        id: "test-model",
        name: "Test Model",
        repository: "test/repo",
        revision: "rev1",
        license: "MIT",
        attribution: "test",
        files: FETCH_FILES,
    };

    static VERIFY_FILES: &[VoiceFile] = &[
        VoiceFile {
            name: "ok.bin",
            bytes: 2,
            sha256: "2689367b205c16ce32ed4200942b8b8b1e262dfc70d9bc9fbc77c49699a4f1df",
        },
        VoiceFile {
            name: "missing.bin",
            bytes: 4,
            sha256: "283bb9deef02e6843abfb538efa1eca70801bd8a701c3f98191e123496339247",
        },
        VoiceFile {
            name: "size.bin",
            bytes: 5,
            sha256: "5994471abb01112afcc18159f6cc74b4f511b99806da59b3caf5a9c173cacfc5",
        },
        VoiceFile {
            name: "hash.bin",
            bytes: 3,
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        },
    ];

    static VERIFY_MANIFEST: VoiceManifest = VoiceManifest {
        id: "verify-model",
        name: "Verify Model",
        repository: "test/repo",
        revision: "rev2",
        license: "MIT",
        attribution: "test",
        files: VERIFY_FILES,
    };

    #[derive(Clone)]
    enum Route {
        Body(Vec<u8>),
        Status(u16),
        Redirect(String),
    }

    #[derive(Clone)]
    struct ServerState {
        routes: Arc<HashMap<String, Route>>,
        requests: Arc<AtomicUsize>,
    }

    struct TestServer {
        base: String,
        requests: Arc<AtomicUsize>,
    }

    async fn start_server(routes: HashMap<String, Route>) -> TestServer {
        let state = ServerState {
            routes: Arc::new(routes),
            requests: Arc::new(AtomicUsize::new(0)),
        };
        let app = Router::new()
            .route("/{name}", get(handle_file))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds listener");
        let address = listener.local_addr().expect("listener address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        TestServer {
            base: format!("http://{address}"),
            requests: state.requests,
        }
    }

    async fn handle_file(
        State(state): State<ServerState>,
        AxumPath(name): AxumPath<String>,
    ) -> Response {
        state.requests.fetch_add(1, Ordering::SeqCst);
        match state.routes.get(&name) {
            Some(Route::Body(bytes)) => (StatusCode::OK, bytes.clone()).into_response(),
            Some(Route::Status(code)) => StatusCode::from_u16(*code)
                .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
                .into_response(),
            Some(Route::Redirect(location)) => {
                let mut response = StatusCode::FOUND.into_response();
                if let Ok(value) = HeaderValue::from_str(location) {
                    response.headers_mut().insert(header::LOCATION, value);
                }
                response
            }
            None => StatusCode::NOT_FOUND.into_response(),
        }
    }

    fn good_routes() -> HashMap<String, Route> {
        HashMap::from([
            (
                "encoder.bin".to_owned(),
                Route::Body(ENCODER_BYTES.to_vec()),
            ),
            ("vocab.txt".to_owned(), Route::Body(VOCAB_BYTES.to_vec())),
        ])
    }

    fn routes_with_vocab(vocab: Route) -> HashMap<String, Route> {
        HashMap::from([
            (
                "encoder.bin".to_owned(),
                Route::Body(ENCODER_BYTES.to_vec()),
            ),
            ("vocab.txt".to_owned(), vocab),
        ])
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("sf-voice-model-test-{}-{id}", std::process::id()));
            std::fs::create_dir_all(&path).expect("creates temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn part_files_in(dir: &Path) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(current) = pending.pop() {
            let Ok(entries) = std::fs::read_dir(&current) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    pending.push(path);
                } else if path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with(".part"))
                {
                    found.push(path);
                }
            }
        }
        found
    }

    fn assert_failed_fetch_cleans_up(dir: &Path, manifest: &VoiceManifest, direct: bool) {
        let encoder = manifest.file_path(dir, direct, &manifest.files[0]);
        let vocab = manifest.file_path(dir, direct, &manifest.files[1]);
        assert_eq!(
            std::fs::read(&encoder).expect("reads earlier file"),
            ENCODER_BYTES
        );
        assert!(!vocab.exists());
        assert!(part_files_in(dir).is_empty());
    }

    #[tokio::test]
    async fn fetch_writes_nested_and_direct_layouts_without_part_files() {
        let server = start_server(good_routes()).await;
        let nested = TempDir::new();
        fetch(&FETCH_MANIFEST, &nested.path, false, &server.base)
            .await
            .expect("nested fetch succeeds");
        let nested_dir = nested.path.join("test-model").join("rev1");
        assert_eq!(
            std::fs::read(nested_dir.join("encoder.bin")).expect("reads encoder"),
            ENCODER_BYTES
        );
        assert_eq!(
            std::fs::read(nested_dir.join("vocab.txt")).expect("reads vocab"),
            VOCAB_BYTES
        );
        assert!(part_files_in(&nested.path).is_empty());

        let direct = TempDir::new();
        fetch(&FETCH_MANIFEST, &direct.path, true, &server.base)
            .await
            .expect("direct fetch succeeds");
        assert_eq!(
            std::fs::read(direct.path.join("encoder.bin")).expect("reads encoder"),
            ENCODER_BYTES
        );
        assert_eq!(
            std::fs::read(direct.path.join("vocab.txt")).expect("reads vocab"),
            VOCAB_BYTES
        );
        assert!(part_files_in(&direct.path).is_empty());
    }

    #[tokio::test]
    async fn second_fetch_downloads_nothing() {
        let server = start_server(good_routes()).await;
        let dir = TempDir::new();
        fetch(&FETCH_MANIFEST, &dir.path, false, &server.base)
            .await
            .expect("first fetch succeeds");
        assert_eq!(server.requests.load(Ordering::SeqCst), 2);
        fetch(&FETCH_MANIFEST, &dir.path, false, &server.base)
            .await
            .expect("second fetch succeeds");
        assert_eq!(server.requests.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn file_with_right_size_and_wrong_contents_is_downloaded_again() {
        let server = start_server(good_routes()).await;
        let dir = TempDir::new();
        std::fs::write(dir.path.join("encoder.bin"), b"encoder-bytes-XX").expect("writes bad file");
        std::fs::write(dir.path.join("vocab.txt"), VOCAB_BYTES).expect("writes good file");
        fetch(&FETCH_MANIFEST, &dir.path, true, &server.base)
            .await
            .expect("fetch repairs file");
        assert_eq!(server.requests.load(Ordering::SeqCst), 1);
        assert_eq!(
            std::fs::read(dir.path.join("encoder.bin")).expect("reads encoder"),
            ENCODER_BYTES
        );
        assert!(part_files_in(&dir.path).is_empty());
    }

    #[tokio::test]
    async fn wrong_hash_from_source_fails_and_keeps_earlier_files() {
        let server = start_server(routes_with_vocab(Route::Body(b"world".to_vec()))).await;
        let dir = TempDir::new();
        let error = fetch(&FETCH_MANIFEST, &dir.path, false, &server.base)
            .await
            .expect_err("wrong hash fails");
        let message = format!("{error:#}");
        assert!(message.contains("vocab.txt"), "message was {message:?}");
        assert!(
            message.contains(FETCH_FILES[1].sha256),
            "message was {message:?}"
        );
        assert!(
            message.contains("486ea46224d1bb4fb680f34f7c9ad96a8f24ec88be73ea8e5a6c65260e9cb8a7"),
            "message was {message:?}"
        );
        assert_failed_fetch_cleans_up(&dir.path, &FETCH_MANIFEST, false);
    }

    #[tokio::test]
    async fn body_longer_than_manifest_size_fails_and_cleans_part() {
        let server = start_server(routes_with_vocab(Route::Body(b"hello!".to_vec()))).await;
        let dir = TempDir::new();
        let error = fetch(&FETCH_MANIFEST, &dir.path, false, &server.base)
            .await
            .expect_err("long body fails");
        let message = format!("{error:#}");
        assert!(message.contains("vocab.txt"), "message was {message:?}");
        assert_failed_fetch_cleans_up(&dir.path, &FETCH_MANIFEST, false);
    }

    #[tokio::test]
    async fn shorter_body_fails_and_cleans_part() {
        let server = start_server(routes_with_vocab(Route::Body(b"hell".to_vec()))).await;
        let dir = TempDir::new();
        let error = fetch(&FETCH_MANIFEST, &dir.path, false, &server.base)
            .await
            .expect_err("short body fails");
        let message = format!("{error:#}");
        assert!(message.contains("vocab.txt"), "message was {message:?}");
        assert_failed_fetch_cleans_up(&dir.path, &FETCH_MANIFEST, false);
    }

    #[tokio::test]
    async fn not_found_status_fails_and_cleans_part() {
        let server = start_server(routes_with_vocab(Route::Status(404))).await;
        let dir = TempDir::new();
        let error = fetch(&FETCH_MANIFEST, &dir.path, false, &server.base)
            .await
            .expect_err("404 fails");
        let message = format!("{error:#}");
        assert!(message.contains("vocab.txt"), "message was {message:?}");
        assert_failed_fetch_cleans_up(&dir.path, &FETCH_MANIFEST, false);
    }

    #[tokio::test]
    async fn redirect_from_source_is_followed() {
        let mut routes = good_routes();
        routes.insert(
            "encoder.bin".to_owned(),
            Route::Redirect("/mirror-encoder.bin".to_owned()),
        );
        routes.insert(
            "mirror-encoder.bin".to_owned(),
            Route::Body(ENCODER_BYTES.to_vec()),
        );
        let server = start_server(routes).await;
        let dir = TempDir::new();
        fetch(&FETCH_MANIFEST, &dir.path, true, &server.base)
            .await
            .expect("redirected fetch succeeds");
        assert_eq!(
            std::fs::read(dir.path.join("encoder.bin")).expect("reads encoder"),
            ENCODER_BYTES
        );
        assert_eq!(
            std::fs::read(dir.path.join("vocab.txt")).expect("reads vocab"),
            VOCAB_BYTES
        );
    }

    #[tokio::test]
    async fn non_http_source_is_refused_before_any_request() {
        let server = start_server(good_routes()).await;
        let dir = TempDir::new();
        let ftp = server.base.replacen("http://", "ftp://", 1);
        let error = fetch(&FETCH_MANIFEST, &dir.path, true, &ftp)
            .await
            .expect_err("ftp source is refused");
        let message = format!("{error:#}");
        assert!(message.contains("scheme"), "message was {message:?}");
        assert_eq!(server.requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn verify_reports_ok_missing_wrong_size_and_wrong_hash() {
        let dir = TempDir::new();
        std::fs::write(dir.path.join("ok.bin"), b"ok").expect("writes ok file");
        std::fs::write(dir.path.join("size.bin"), b"1234").expect("writes short file");
        std::fs::write(dir.path.join("hash.bin"), b"abd").expect("writes wrong hash file");
        let statuses = [
            file_status(&VERIFY_FILES[0], &dir.path.join("ok.bin"))
                .await
                .expect("checks ok"),
            file_status(&VERIFY_FILES[1], &dir.path.join("missing.bin"))
                .await
                .expect("checks missing"),
            file_status(&VERIFY_FILES[2], &dir.path.join("size.bin"))
                .await
                .expect("checks size"),
            file_status(&VERIFY_FILES[3], &dir.path.join("hash.bin"))
                .await
                .expect("checks hash"),
        ];
        assert_eq!(
            statuses,
            [
                VerifyStatus::Ok,
                VerifyStatus::Missing,
                VerifyStatus::WrongSize,
                VerifyStatus::WrongHash,
            ]
        );
        let all_ok = verify(&VERIFY_MANIFEST, &dir.path, true)
            .await
            .expect("verify runs");
        assert!(!all_ok);
    }

    #[tokio::test]
    async fn verify_succeeds_when_every_file_matches() {
        let dir = TempDir::new();
        std::fs::write(dir.path.join("ok.bin"), b"ok").expect("writes ok file");
        std::fs::write(dir.path.join("missing.bin"), b"gone").expect("writes gone file");
        std::fs::write(dir.path.join("size.bin"), b"12345").expect("writes full file");
        std::fs::write(dir.path.join("hash.bin"), b"abc").expect("writes hashed file");
        let all_ok = verify(&VERIFY_MANIFEST, &dir.path, true)
            .await
            .expect("verify runs");
        assert!(all_ok);
    }
}
