//! File operations carried over a guest file session.
//!
//! A [`crate::node::TunnelTarget::Files`] tunnel connects to a guest file
//! session. The client writes one length-prefixed JSON [`FileSessionRequest`]
//! frame, followed for writes by raw file bytes until the input side closes.
//! The guest answers with one length-prefixed JSON [`FileSessionResponse`]
//! frame, followed for reads by the requested raw bytes.

use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// Largest JSON payload accepted in a file session frame.
pub const FILE_FRAME_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Prefix length of a length-prefixed file session frame.
pub const FILE_FRAME_LENGTH_BYTES: usize = 4;

/// Kind of a directory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    /// A regular file.
    File,
    /// A directory.
    Dir,
    /// A symbolic link.
    Symlink,
    /// Anything else.
    Other,
}

/// One entry returned by a directory listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    /// Entry name inside the directory.
    pub name: String,
    /// Entry kind.
    pub kind: FileKind,
    /// Size in bytes.
    pub size: u64,
    /// Unix permission bits.
    pub mode: u32,
    /// Last modification time as Unix seconds.
    pub modified: i64,
    /// Symlink target, when the entry is a symlink.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// A byte range requested from a file read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRange {
    /// First byte offset, or `None` for a suffix range counted from the end.
    #[serde(default)]
    pub start: Option<u64>,
    /// Inclusive last byte offset, or `None` through the end of the file.
    #[serde(default)]
    pub end: Option<u64>,
}

/// A request to a guest file session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FileSessionRequest {
    /// List one directory.
    List {
        /// Absolute path of the directory.
        path: String,
    },
    /// Read a file or part of it.
    Read {
        /// Absolute path of the file.
        path: String,
        /// Optional byte range.
        #[serde(default)]
        range: Option<FileRange>,
    },
    /// Create or replace a file from the bytes that follow the request.
    Write {
        /// Absolute path of the file.
        path: String,
        /// Unix permission bits.
        mode: u32,
    },
    /// Delete a file or directory.
    Delete {
        /// Absolute path to remove.
        path: String,
        /// Whether to remove a directory tree.
        #[serde(default)]
        recursive: bool,
    },
}

/// Stable error categories for file session failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileErrorCode {
    /// The path is not absolute or contains `..`.
    InvalidPath,
    /// The requested range is not valid for the file.
    InvalidRange,
    /// The path does not exist.
    NotFound,
    /// The path is not a directory.
    NotDirectory,
    /// The path is not a regular file.
    NotFile,
    /// The path is a directory.
    IsDirectory,
    /// The directory is not empty.
    NotEmpty,
    /// The path is protected from deletion.
    Refused,
    /// The operation was not permitted.
    PermissionDenied,
    /// Any other filesystem failure.
    Io,
}

/// A file session error with a human-readable message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileError {
    /// Stable error category.
    pub code: FileErrorCode,
    /// Human-readable cause.
    pub message: String,
}

impl FileError {
    /// Creates an error with `code` and `message`.
    #[must_use]
    pub fn new(code: FileErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// A response from a guest file session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum FileSessionResponse {
    /// A directory listing.
    List {
        /// Normalised directory path.
        path: String,
        /// Entries sorted directories first, then by name.
        entries: Vec<FileEntry>,
        /// Whether more entries existed than were returned.
        truncated: bool,
    },
    /// A file read header. Raw bytes follow when the status is not an error.
    Read {
        /// Total file size in bytes.
        size: u64,
        /// Unix permission bits.
        mode: u32,
        /// Offset of the first byte that follows.
        offset: u64,
        /// Number of bytes that follow.
        length: u64,
    },
    /// A completed file write.
    Write {
        /// Number of bytes written.
        size: u64,
    },
    /// A completed deletion.
    Delete,
    /// A failed operation.
    Error {
        /// The failure.
        error: FileError,
    },
}

/// Why a file session frame could not be encoded or decoded.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FileFrameError {
    /// A frame body exceeded [`FILE_FRAME_MAX_BYTES`].
    #[error("file frame of {0} bytes exceeds the limit")]
    TooLarge(usize),
    /// The JSON payload was invalid.
    #[error("invalid file frame json: {0}")]
    Json(String),
}

/// Encodes `message` as a length-prefixed JSON frame.
pub fn encode_file_frame<T: Serialize>(message: &T) -> Result<Vec<u8>, FileFrameError> {
    let json =
        serde_json::to_vec(message).map_err(|error| FileFrameError::Json(error.to_string()))?;
    if json.len() > FILE_FRAME_MAX_BYTES {
        return Err(FileFrameError::TooLarge(json.len()));
    }
    let mut frame = Vec::with_capacity(FILE_FRAME_LENGTH_BYTES + json.len());
    let length = u32::try_from(json.len()).map_err(|_| FileFrameError::TooLarge(json.len()))?;
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(&json);
    Ok(frame)
}

/// Decodes one length-prefixed JSON frame from the start of `buffer`.
///
/// Returns `None` when the buffer does not yet hold a complete frame. The
/// returned length is the number of bytes consumed from `buffer`.
pub fn decode_file_frame<T: DeserializeOwned>(
    buffer: &[u8],
) -> Result<Option<(T, usize)>, FileFrameError> {
    if buffer.len() < FILE_FRAME_LENGTH_BYTES {
        return Ok(None);
    }
    let length = u32::from_be_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]) as usize;
    if length > FILE_FRAME_MAX_BYTES {
        return Err(FileFrameError::TooLarge(length));
    }
    let end = FILE_FRAME_LENGTH_BYTES + length;
    if buffer.len() < end {
        return Ok(None);
    }
    let value = serde_json::from_slice(&buffer[FILE_FRAME_LENGTH_BYTES..end])
        .map_err(|error| FileFrameError::Json(error.to_string()))?;
    Ok(Some((value, end)))
}

/// Normalises an absolute path, rejecting relative paths and `..` segments.
pub fn normalize_file_path(path: &str) -> Result<String, FileErrorCode> {
    if path.is_empty() || !path.starts_with('/') || path.contains('\0') {
        return Err(FileErrorCode::InvalidPath);
    }
    let mut parts = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => return Err(FileErrorCode::InvalidPath),
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        Ok("/".to_owned())
    } else {
        Ok(format!("/{}", parts.join("/")))
    }
}

/// Whether a normalised path may not be deleted.
pub fn is_protected_delete_path(path: &str) -> bool {
    if path == "/" {
        return true;
    }
    ["/.sf", "/proc", "/sys", "/dev"].iter().any(|protected| {
        path == *protected
            || path
                .strip_prefix(protected)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_session_frames_round_trip_and_leave_body_bytes() {
        let request = FileSessionRequest::Read {
            path: "/workspace/a.bin".to_owned(),
            range: Some(FileRange {
                start: Some(10),
                end: Some(20),
            }),
        };
        let mut bytes = encode_file_frame(&request).expect("encodes");
        bytes.extend_from_slice(b"body");
        let (decoded, consumed) = decode_file_frame::<FileSessionRequest>(&bytes)
            .expect("decodes")
            .expect("complete frame");
        assert_eq!(decoded, request);
        assert_eq!(&bytes[consumed..], b"body");
        assert_eq!(
            decode_file_frame::<FileSessionRequest>(&bytes[..3]).expect("short"),
            None
        );
    }

    #[test]
    fn oversized_file_frame_is_rejected() {
        let mut buffer = Vec::new();
        buffer.extend_from_slice(&((FILE_FRAME_MAX_BYTES + 1) as u32).to_be_bytes());
        let error = decode_file_frame::<FileSessionRequest>(&buffer).expect_err("too large");
        assert_eq!(error, FileFrameError::TooLarge(FILE_FRAME_MAX_BYTES + 1));
    }

    #[test]
    fn normalizes_absolute_paths_and_rejects_parent_segments() {
        assert_eq!(normalize_file_path("/"), Ok("/".to_owned()));
        assert_eq!(
            normalize_file_path("//workspace/./a//b/"),
            Ok("/workspace/a/b".to_owned())
        );
        assert_eq!(
            normalize_file_path("workspace/a"),
            Err(FileErrorCode::InvalidPath)
        );
        assert_eq!(
            normalize_file_path("/workspace/../etc/passwd"),
            Err(FileErrorCode::InvalidPath)
        );
        assert_eq!(
            normalize_file_path("/workspace/a\0b"),
            Err(FileErrorCode::InvalidPath)
        );
    }

    #[test]
    fn protected_delete_paths_cover_root_and_system_trees() {
        for path in [
            "/",
            "/.sf",
            "/.sf/image.json",
            "/proc",
            "/proc/1",
            "/sys",
            "/sys/a",
            "/dev",
            "/dev/null",
        ] {
            assert!(is_protected_delete_path(path), "{path}");
        }
        for path in ["/workspace", "/procfile", "/device", "/home/.sf"] {
            assert!(!is_protected_delete_path(path), "{path}");
        }
    }

    #[test]
    fn response_json_matches_api_kind_names() {
        let response = FileSessionResponse::List {
            path: "/etc".to_owned(),
            entries: vec![FileEntry {
                name: "passwd".to_owned(),
                kind: FileKind::File,
                size: 12,
                mode: 0o644,
                modified: 1,
                target: None,
            }],
            truncated: false,
        };
        let value = serde_json::to_value(&response).expect("serializes");
        assert_eq!(value["status"], "list");
        assert_eq!(value["entries"][0]["kind"], "file");
    }
}
