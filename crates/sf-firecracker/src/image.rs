use std::{
    collections::{BTreeMap, HashMap},
    future::Future,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Instant,
};

use serde::{Deserialize, Serialize};
use tokio::process::Command;

const PLATFORM: &str = "linux/amd64";
const TAR_BLOCK: usize = 512;
const FREE_MARGIN_BYTES: u64 = 64 * 1024 * 1024;
const BLOCK_SIZE: u64 = 4096;

/// Binaries used to pull and convert OCI images.
#[derive(Debug, Clone, Default)]
pub struct ImageTools {
    /// Path to the static guest agent injected at `/.sf/sf-guest`.
    pub guest_bin: Option<PathBuf>,
    /// Path to `crane`, looked up on `PATH` when `None`.
    pub crane_bin: Option<PathBuf>,
    /// Path to `mke2fs`, looked up on `PATH` when `None`.
    pub mke2fs_bin: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedReference {
    pub(crate) repository: String,
    pub(crate) digest: Option<String>,
}

pub(crate) struct PreparedImage {
    pub(crate) digest: String,
    pub(crate) path: PathBuf,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ImageConfig {
    #[serde(default)]
    pub(crate) env: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) working_dir: Option<String>,
    #[serde(default)]
    pub(crate) user: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ImageMetadata {
    digest: String,
    #[serde(flatten)]
    config: ImageConfig,
}

#[derive(Debug, Deserialize)]
struct ImageInspect {
    #[serde(default)]
    config: DockerConfig,
}

#[derive(Debug, Default, Deserialize)]
struct DockerConfig {
    #[serde(default, rename = "Env")]
    env: Vec<String>,
    #[serde(default, rename = "WorkingDir")]
    working_dir: String,
    #[serde(default, rename = "User")]
    user: String,
}

impl ImageConfig {
    pub(crate) fn from_inspect(json: &str) -> Result<Self, String> {
        let inspect: ImageInspect =
            serde_json::from_str(json).map_err(|error| format!("invalid image config: {error}"))?;
        let mut env = BTreeMap::new();
        for entry in inspect.config.env {
            if let Some((key, value)) = entry.split_once('=') {
                env.insert(key.to_owned(), value.to_owned());
            }
        }
        let working_dir = Some(inspect.config.working_dir).filter(|dir| !dir.is_empty());
        let user = Some(inspect.config.user).filter(|user| !user.is_empty());
        Ok(Self {
            env,
            working_dir,
            user,
        })
    }
}

pub(crate) fn is_dev_reference(reference: &str) -> bool {
    matches!(reference.trim(), "sf/dev" | "local")
}

pub(crate) fn parse_reference(reference: &str, digest: &str) -> Result<ParsedReference, String> {
    let reference = reference.trim();
    if reference.is_empty() {
        return Err("image reference must not be empty".to_owned());
    }
    if reference.chars().any(char::is_whitespace) {
        return Err(format!(
            "image reference {reference:?} must not contain whitespace"
        ));
    }
    let (repository, inline_digest) = match reference.split_once('@') {
        Some((repository, digest)) => (repository, Some(digest.to_owned())),
        None => (reference, None),
    };
    if repository.is_empty() {
        return Err(format!("image reference {reference:?} has no repository"));
    }
    let explicit_digest = Some(digest.trim().to_owned()).filter(|digest| !digest.is_empty());
    let digest = match (inline_digest, explicit_digest) {
        (Some(inline), Some(explicit)) if inline != explicit => {
            return Err(format!(
                "image reference digest {inline} does not match digest {explicit}"
            ));
        }
        (Some(inline), _) => Some(inline),
        (None, Some(explicit)) => Some(explicit),
        (None, None) => None,
    };
    if let Some(digest) = &digest {
        validate_digest(digest)?;
    }
    Ok(ParsedReference {
        repository: repository.to_owned(),
        digest,
    })
}

pub(crate) fn validate_digest(digest: &str) -> Result<(), String> {
    let Some(hex) = digest.strip_prefix("sha256:") else {
        return Err(format!("image digest {digest:?} must start with sha256:"));
    };
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    {
        return Err(format!(
            "image digest {digest:?} must be sha256 followed by 64 lowercase hex digits"
        ));
    }
    Ok(())
}

pub(crate) fn cache_path(state_dir: &Path, digest: &str) -> PathBuf {
    state_dir.join("images").join(format!("{digest}.ext4"))
}

pub(crate) struct ImageCache {
    images_dir: PathBuf,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    counter: AtomicU64,
}

impl ImageCache {
    pub(crate) fn new(state_dir: &Path) -> Self {
        Self {
            images_dir: state_dir.join("images"),
            locks: Mutex::new(HashMap::new()),
            counter: AtomicU64::new(0),
        }
    }

    fn lock_for(&self, digest: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().expect("image lock map poisoned");
        Arc::clone(
            locks
                .entry(digest.to_owned())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }

    fn temp_path(&self, suffix: &str, digest: &str) -> PathBuf {
        let counter = self.counter.fetch_add(1, Ordering::Relaxed);
        let safe = digest.replace(':', "-");
        self.images_dir.join(format!(
            ".tmp-{safe}-{}-{counter}.{suffix}",
            std::process::id()
        ))
    }

    pub(crate) async fn prepare(
        &self,
        reference: &str,
        digest: &str,
        tools: &ImageTools,
    ) -> Result<PreparedImage, String> {
        let parsed = parse_reference(reference, digest)?;
        let digest = match parsed.digest {
            Some(digest) => digest,
            None => resolve_digest(&parsed.repository, reference, tools).await?,
        };
        let repository = parsed.repository;
        let build_digest = digest.clone();
        let (path, built) = self
            .get_or_build(&digest, |temp| {
                let repository = repository.clone();
                let digest = build_digest.clone();
                async move { self.build_image(&repository, &digest, tools, &temp).await }
            })
            .await?;
        if built {
            tracing::info!(image = reference, digest = %digest, "prepared oci image");
        } else {
            tracing::info!(image = reference, digest = %digest, "using cached oci image");
        }
        Ok(PreparedImage { digest, path })
    }

    pub(crate) async fn get_or_build<F, Fut>(
        &self,
        digest: &str,
        build: F,
    ) -> Result<(PathBuf, bool), String>
    where
        F: FnOnce(PathBuf) -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        let lock = self.lock_for(digest);
        let _guard = lock.lock().await;
        let final_path = cache_path(
            self.images_dir.parent().unwrap_or_else(|| Path::new(".")),
            digest,
        );
        if final_path.is_file() {
            return Ok((final_path, false));
        }
        tokio::fs::create_dir_all(&self.images_dir)
            .await
            .map_err(|error| {
                format!(
                    "failed to create image cache directory {}: {error}",
                    self.images_dir.display()
                )
            })?;
        let temp = self.temp_path("ext4", digest);
        let _ = tokio::fs::remove_file(&temp).await;
        match build(temp.clone()).await {
            Ok(()) => {
                tokio::fs::rename(&temp, &final_path)
                    .await
                    .map_err(|error| {
                        format!(
                            "failed to move converted image into {}: {error}",
                            final_path.display()
                        )
                    })?;
                Ok((final_path, true))
            }
            Err(error) => {
                let _ = tokio::fs::remove_file(&temp).await;
                Err(error)
            }
        }
    }

    async fn build_image(
        &self,
        repository: &str,
        digest: &str,
        tools: &ImageTools,
        temp_ext4: &Path,
    ) -> Result<(), String> {
        let started = Instant::now();
        let pinned = format!("{repository}@{digest}");
        let crane = tools
            .crane_bin
            .as_deref()
            .unwrap_or_else(|| Path::new("crane"));
        let config_json = run_crane(
            crane,
            &["config", "--platform", PLATFORM, &pinned],
            &format!("read config for {pinned}"),
        )
        .await?;
        let config = ImageConfig::from_inspect(&config_json)?;
        let metadata = ImageMetadata {
            digest: digest.to_owned(),
            config: config.clone(),
        };
        let metadata_json = serde_json::to_vec(&metadata)
            .map_err(|error| format!("failed to encode image config: {error}"))?;
        let metadata_path = self.images_dir.join(format!("{digest}.json"));
        let metadata_temp = self.temp_path("json", digest);
        tokio::fs::write(&metadata_temp, &metadata_json)
            .await
            .map_err(|error| {
                format!(
                    "failed to write image metadata {}: {error}",
                    metadata_temp.display()
                )
            })?;
        tokio::fs::rename(&metadata_temp, &metadata_path)
            .await
            .map_err(|error| {
                format!(
                    "failed to move image metadata into {}: {error}",
                    metadata_path.display()
                )
            })?;

        let guest_bin = tools.guest_bin.as_deref().ok_or_else(|| {
            "booting an oci image requires a static guest binary (--guest-bin)".to_owned()
        })?;
        let guest_bytes = tokio::fs::read(guest_bin).await.map_err(|error| {
            format!(
                "failed to read guest binary {}: {error}",
                guest_bin.display()
            )
        })?;

        let tar_path = self.temp_path("tar", digest);
        let build_result: Result<(), String> = async {
            let tar_arg = tar_path.to_string_lossy().into_owned();
            run_crane(
                crane,
                &["export", "--platform", PLATFORM, &pinned, &tar_arg],
                &format!("pull {pinned}"),
            )
            .await?;
            let stats = append_tar_entries(
                &tar_path,
                &[
                    TarEntry::directory(".sf", 0o755),
                    TarEntry::file(".sf/sf-guest", 0o755, &guest_bytes),
                    TarEntry::file(".sf/image.json", 0o644, &metadata_json),
                ],
            )?;
            let content_bytes = stats
                .content_bytes
                .saturating_add(guest_bytes.len() as u64)
                .saturating_add(metadata_json.len() as u64);
            let mke2fs = tools
                .mke2fs_bin
                .as_deref()
                .unwrap_or_else(|| Path::new("mke2fs"));
            let mut size_bytes = content_bytes
                .saturating_add(content_bytes / 8)
                .saturating_add(FREE_MARGIN_BYTES);
            let mut last_error = String::new();
            for attempt in 0..3 {
                let blocks = size_bytes.div_ceil(BLOCK_SIZE).max(1024);
                let blocks_arg = blocks.to_string();
                let _ = tokio::fs::remove_file(temp_ext4).await;
                let output = Command::new(mke2fs)
                    .args([
                        "-q", "-t", "ext4", "-b", "4096", "-i", "4096", "-L", "sfroot", "-d",
                        &tar_arg,
                    ])
                    .arg(temp_ext4)
                    .arg(&blocks_arg)
                    .output()
                    .await
                    .map_err(|error| {
                        format!("failed to run mke2fs {}: {error}", mke2fs.display())
                    })?;
                if output.status.success() {
                    let image_bytes = tokio::fs::metadata(temp_ext4)
                        .await
                        .map_err(|error| {
                            format!(
                                "failed to read converted image size {}: {error}",
                                temp_ext4.display()
                            )
                        })?
                        .len();
                    tracing::info!(
                        image = %pinned,
                        digest = %digest,
                        size_bytes = image_bytes,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        "pulled and converted oci image"
                    );
                    return Ok(());
                }
                last_error = describe_output(mke2fs, &output);
                let retryable = last_error.contains("No space left")
                    || last_error.contains("Could not allocate")
                    || last_error.contains("inode");
                if !retryable || attempt == 2 {
                    break;
                }
                size_bytes = size_bytes.saturating_add(size_bytes / 4);
            }
            Err(format!(
                "failed to build ext4 image for {pinned}: {last_error}"
            ))
        }
        .await;
        let _ = tokio::fs::remove_file(&tar_path).await;
        build_result
    }
}

async fn resolve_digest(
    repository: &str,
    reference: &str,
    tools: &ImageTools,
) -> Result<String, String> {
    let crane = tools
        .crane_bin
        .as_deref()
        .unwrap_or_else(|| Path::new("crane"));
    let digest = run_crane(
        crane,
        &["digest", "--platform", PLATFORM, repository],
        &format!("resolve digest for {reference}"),
    )
    .await?;
    let digest = digest.trim().to_owned();
    validate_digest(&digest)?;
    tracing::info!(image = reference, resolved_digest = %digest, "resolved oci image digest");
    Ok(digest)
}

async fn run_crane(crane: &Path, args: &[&str], action: &str) -> Result<String, String> {
    let output = Command::new(crane)
        .args(args)
        .output()
        .await
        .map_err(|error| {
            format!(
                "failed to run {} while trying to {action}: {error}",
                crane.display()
            )
        })?;
    if !output.status.success() {
        return Err(format!(
            "failed to {action}: {}",
            describe_output(crane, &output)
        ));
    }
    String::from_utf8(output.stdout).map_err(|error| {
        format!("crane produced non-utf8 output while trying to {action}: {error}")
    })
}

fn describe_output(program: &Path, output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if detail.is_empty() {
        format!("{} exited with {}", program.display(), output.status)
    } else {
        format!(
            "{} exited with {}: {detail}",
            program.display(),
            output.status
        )
    }
}

struct TarEntry<'a> {
    name: &'a str,
    mode: u32,
    data: &'a [u8],
    directory: bool,
}

impl<'a> TarEntry<'a> {
    fn directory(name: &'a str, mode: u32) -> Self {
        Self {
            name,
            mode,
            data: &[],
            directory: true,
        }
    }

    fn file(name: &'a str, mode: u32, data: &'a [u8]) -> Self {
        Self {
            name,
            mode,
            data,
            directory: false,
        }
    }
}

struct TarStats {
    content_bytes: u64,
}

fn append_tar_entries(tar_path: &Path, entries: &[TarEntry<'_>]) -> Result<TarStats, String> {
    let stats = scan_tar(tar_path)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(tar_path)
        .map_err(|error| format!("failed to open {} for writing: {error}", tar_path.display()))?;
    use std::io::{Seek, SeekFrom, Write};
    file.set_len(stats.end_offset)
        .map_err(|error| format!("failed to truncate tar {}: {error}", tar_path.display()))?;
    file.seek(SeekFrom::Start(stats.end_offset))
        .map_err(|error| format!("failed to seek tar {}: {error}", tar_path.display()))?;
    for entry in entries {
        let mut header = [0u8; TAR_BLOCK];
        write_tar_name(&mut header, entry.name)?;
        write_octal(&mut header[100..108], u64::from(entry.mode), 7);
        write_octal(&mut header[108..116], 0, 7);
        write_octal(&mut header[116..124], 0, 7);
        write_octal(&mut header[124..136], entry.data.len() as u64, 11);
        write_octal(&mut header[136..148], 0, 11);
        header[148..156].fill(b' ');
        header[156] = if entry.directory { b'5' } else { b'0' };
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        write_name_field(&mut header[265..297], "root");
        write_name_field(&mut header[297..329], "root");
        let checksum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
        let checksum_text = format!("{checksum:06o}\0 ");
        header[148..156].copy_from_slice(checksum_text.as_bytes());
        file.write_all(&header)
            .map_err(|error| format!("failed to write tar header: {error}"))?;
        if !entry.data.is_empty() {
            file.write_all(entry.data)
                .map_err(|error| format!("failed to write tar entry data: {error}"))?;
            let remainder = entry.data.len() % TAR_BLOCK;
            if remainder != 0 {
                let padding = vec![0u8; TAR_BLOCK - remainder];
                file.write_all(&padding)
                    .map_err(|error| format!("failed to write tar padding: {error}"))?;
            }
        }
    }
    file.write_all(&[0u8; TAR_BLOCK * 2])
        .map_err(|error| format!("failed to write tar terminator: {error}"))?;
    Ok(TarStats {
        content_bytes: stats.content_bytes,
    })
}

struct TarScan {
    end_offset: u64,
    content_bytes: u64,
}

fn scan_tar(tar_path: &Path) -> Result<TarScan, String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(tar_path)
        .map_err(|error| format!("failed to open tar {}: {error}", tar_path.display()))?;
    let len = file
        .metadata()
        .map_err(|error| format!("failed to stat tar {}: {error}", tar_path.display()))?
        .len();
    let mut offset = 0u64;
    let mut content_bytes = 0u64;
    let mut header = [0u8; TAR_BLOCK];
    while offset + TAR_BLOCK as u64 <= len {
        file.seek(SeekFrom::Start(offset))
            .map_err(|error| format!("failed to seek tar: {error}"))?;
        file.read_exact(&mut header)
            .map_err(|error| format!("failed to read tar header: {error}"))?;
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        let size = parse_tar_size(&header[124..136])?;
        content_bytes = content_bytes.saturating_add(size);
        let blocks = size.div_ceil(TAR_BLOCK as u64);
        offset = offset
            .checked_add(TAR_BLOCK as u64 + blocks * TAR_BLOCK as u64)
            .ok_or_else(|| "tar archive offset overflow".to_owned())?;
    }
    if offset > len {
        return Err(format!("tar archive {} is truncated", tar_path.display()));
    }
    Ok(TarScan {
        end_offset: offset,
        content_bytes,
    })
}

fn parse_tar_size(field: &[u8]) -> Result<u64, String> {
    if field.first().is_some_and(|byte| byte & 0x80 != 0) {
        let mut value = 0u64;
        for byte in &field[1..] {
            value = (value << 8) | u64::from(*byte);
        }
        return Ok(value);
    }
    let text = field
        .iter()
        .copied()
        .take_while(|byte| *byte != 0)
        .collect::<Vec<_>>();
    let text = String::from_utf8_lossy(&text);
    let text = text.trim();
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).map_err(|error| format!("invalid tar size {text:?}: {error}"))
}

fn write_tar_name(header: &mut [u8; TAR_BLOCK], name: &str) -> Result<(), String> {
    let bytes = name.as_bytes();
    if bytes.len() > 100 {
        return Err(format!("tar entry name is too long: {name}"));
    }
    header[..bytes.len()].copy_from_slice(bytes);
    Ok(())
}

fn write_name_field(field: &mut [u8], name: &str) {
    let bytes = name.as_bytes();
    let len = bytes.len().min(field.len().saturating_sub(1));
    field[..len].copy_from_slice(&bytes[..len]);
}

fn write_octal(field: &mut [u8], value: u64, digits: usize) {
    let text = format!("{value:0digits$o}");
    let start = field.len().saturating_sub(digits + 1);
    field[start..start + digits].copy_from_slice(text.as_bytes());
    field[field.len() - 1] = 0;
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    #[test]
    fn parses_reference_with_inline_or_separate_digest() {
        let digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let parsed = parse_reference("docker.io/library/ubuntu:24.04", digest).expect("parse");
        assert_eq!(parsed.repository, "docker.io/library/ubuntu:24.04");
        assert_eq!(parsed.digest.as_deref(), Some(digest));

        let inline = parse_reference(&format!("ubuntu:24.04@{digest}"), "").expect("parse");
        assert_eq!(inline.repository, "ubuntu:24.04");
        assert_eq!(inline.digest.as_deref(), Some(digest));

        let unpinned = parse_reference("python:3.12-slim", "").expect("parse");
        assert_eq!(unpinned.repository, "python:3.12-slim");
        assert_eq!(unpinned.digest, None);
    }

    #[test]
    fn rejects_invalid_references_and_digests() {
        assert!(parse_reference("", "").is_err());
        assert!(parse_reference("bad reference", "").is_err());
        assert!(parse_reference("ubuntu", "sha256:short").is_err());
        assert!(parse_reference("ubuntu", "md5:abc").is_err());
        assert!(
            parse_reference(
                "ubuntu@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "sha256:ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
            )
            .is_err()
        );
    }

    #[test]
    fn cache_path_is_under_state_images_by_digest() {
        let digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let path = cache_path(Path::new("/var/lib/sf"), digest);
        assert_eq!(
            path,
            PathBuf::from(format!("/var/lib/sf/images/{digest}.ext4"))
        );
    }

    #[test]
    fn parses_image_inspect_env_workdir_and_user() {
        let config = ImageConfig::from_inspect(
            r#"{"config":{"Env":["PATH=/usr/local/bin:/usr/bin","LANG=C.UTF-8"],"WorkingDir":"/app","User":"app"}}"#,
        )
        .expect("parse config");
        assert_eq!(
            config.env.get("PATH").map(String::as_str),
            Some("/usr/local/bin:/usr/bin")
        );
        assert_eq!(config.env.get("LANG").map(String::as_str), Some("C.UTF-8"));
        assert_eq!(config.working_dir.as_deref(), Some("/app"));
        assert_eq!(config.user.as_deref(), Some("app"));
    }

    #[tokio::test]
    async fn concurrent_cache_requests_build_once() {
        let state = temp_dir("concurrent");
        let cache = ImageCache::new(&state);
        let builds = Arc::new(AtomicUsize::new(0));
        let digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let first = {
            let cache = &cache;
            let builds = Arc::clone(&builds);
            async move {
                cache
                    .get_or_build(digest, |temp| async move {
                        builds.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                        tokio::fs::write(&temp, b"image")
                            .await
                            .map_err(|e| e.to_string())
                    })
                    .await
            }
        };
        let second = {
            let cache = &cache;
            let builds = Arc::clone(&builds);
            async move {
                cache
                    .get_or_build(digest, |temp| async move {
                        builds.fetch_add(1, Ordering::SeqCst);
                        tokio::fs::write(&temp, b"image")
                            .await
                            .map_err(|e| e.to_string())
                    })
                    .await
            }
        };
        let (first, second) = tokio::join!(first, second);
        let (first_path, first_built) = first.expect("first build");
        let (second_path, second_built) = second.expect("second build");
        assert_eq!(first_path, second_path);
        assert!(first_built ^ second_built);
        assert_eq!(builds.load(Ordering::SeqCst), 1);
        assert_eq!(tokio::fs::read(&first_path).await.expect("read"), b"image");
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn appends_entries_preserving_tar_contents() {
        let state = temp_dir("tar");
        std::fs::create_dir_all(&state).expect("create state");
        let tar = state.join("image.tar");
        let mut original = [0u8; TAR_BLOCK];
        write_tar_name(&mut original, "etc/hello").expect("name");
        write_octal(&mut original[100..108], 0o644, 7);
        write_octal(&mut original[108..116], 0, 7);
        write_octal(&mut original[116..124], 0, 7);
        write_octal(&mut original[124..136], 5, 11);
        write_octal(&mut original[136..148], 0, 11);
        original[148..156].fill(b' ');
        original[156] = b'0';
        original[257..263].copy_from_slice(b"ustar\0");
        original[263..265].copy_from_slice(b"00");
        let checksum: u32 = original.iter().map(|byte| u32::from(*byte)).sum();
        original[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
        let mut bytes = original.to_vec();
        bytes.extend_from_slice(b"hello");
        bytes.resize(TAR_BLOCK * 2, 0);
        bytes.extend_from_slice(&[0u8; TAR_BLOCK * 2]);
        std::fs::write(&tar, &bytes).expect("write tar");
        let stats = append_tar_entries(&tar, &[TarEntry::file(".sf/test", 0o755, b"guest")])
            .expect("append");
        assert_eq!(stats.content_bytes, 5);
        let written = std::fs::read(&tar).expect("read tar");
        assert!(written.windows(6).any(|window| window == b"guest\0"));
        let _ = std::fs::remove_dir_all(&state);
    }

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_nanos());
        let path = PathBuf::from(format!(
            "/tmp/sf-image-{label}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        path
    }
}
