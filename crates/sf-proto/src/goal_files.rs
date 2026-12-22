//! Goal file mount protocol and node route bodies.
//!
//! The guest filesystem talks to the node over [`crate::GOAL_FILES_VSOCK_PORT`]
//! using length-prefixed JSON frames from this module. A `write` request is
//! followed by its raw bytes, and a `data` response is followed by its raw
//! bytes. The node forwards the operations to the control plane's node routes
//! whose request and response bodies are also defined here.

use serde::{Deserialize, Serialize};
use sf_core::ids::{GoalFileObjectId, GoalUploadId, SessionId};

/// Size of each ranged read fetched from the control plane and cached by the node.
pub const GOAL_FILE_CHUNK_BYTES: u64 = 8 * 1024 * 1024;

/// Largest single goal file accepted.
pub const MAX_GOAL_FILE_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// Largest JSON header accepted in a goal file protocol frame.
pub const GOAL_FILE_FRAME_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Whether a goal file entry is a file or a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalFileKind {
    /// A regular file.
    File,
    /// A directory.
    Dir,
}

impl GoalFileKind {
    /// Returns the stored and wire name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Dir => "dir",
        }
    }

    /// Parses the wire name.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "file" => Some(Self::File),
            "dir" => Some(Self::Dir),
            _ => None,
        }
    }
}

/// One entry in a goal's file store as seen through the mount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalFileEntry {
    /// Absolute path within the goal.
    pub path: String,
    /// File or directory.
    pub kind: GoalFileKind,
    /// Object holding the file's contents, when it has one.
    #[serde(default)]
    pub object_id: Option<GoalFileObjectId>,
    /// Size in bytes.
    pub size: u64,
    /// Per-goal version counter value for the last change.
    pub version: u64,
    /// Unix permission bits.
    pub mode: u32,
    /// Last modification time as Unix seconds.
    pub modified: i64,
}

/// Errors a goal file operation can return.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalFileError {
    /// The path or object does not exist.
    NotFound,
    /// A path already exists.
    Exists,
    /// A directory is not empty.
    NotEmpty,
    /// The operation would exceed a goal storage quota.
    QuotaExceeded,
    /// The file exceeds the maximum size.
    TooLarge,
    /// The store refused the path or operation.
    InvalidPath,
    /// The control plane or node could not be reached or failed.
    Unavailable,
}

/// A request from the guest filesystem to the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum GoalFileRequest {
    /// Return one entry's attributes.
    Stat {
        /// Request correlation id.
        id: u64,
        /// Absolute path within the goal.
        path: String,
    },
    /// List a directory.
    List {
        /// Request correlation id.
        id: u64,
        /// Absolute directory path within the goal.
        path: String,
    },
    /// Open a file, returning the version current now.
    Open {
        /// Request correlation id.
        id: u64,
        /// Absolute path within the goal.
        path: String,
    },
    /// Read part of an immutable object.
    Read {
        /// Request correlation id.
        id: u64,
        /// Object to read.
        object_id: GoalFileObjectId,
        /// First byte offset.
        offset: u64,
        /// Number of bytes requested.
        len: u32,
    },
    /// Create an empty file, committing it at once.
    Create {
        /// Request correlation id.
        id: u64,
        /// Absolute path within the goal.
        path: String,
        /// Unix permission bits.
        mode: u32,
        /// Refuse if the path already exists.
        exclusive: bool,
        /// Calling agent session, when one was found.
        #[serde(default)]
        session_id: Option<SessionId>,
        /// Credential proving the session's attribution.
        #[serde(default)]
        goal_file_token: Option<String>,
    },
    /// Upload a staged file and commit it to its path. Its bytes follow the frame.
    Write {
        /// Request correlation id.
        id: u64,
        /// Absolute path within the goal.
        path: String,
        /// Version the writer read before changing the file.
        #[serde(default)]
        base_version: Option<u64>,
        /// Number of bytes that follow.
        size: u64,
        /// SHA-256 of the bytes that follow.
        sha256: [u8; 32],
        /// Permission bits to set on commit.
        #[serde(default)]
        mode: Option<u32>,
        /// Upload identity used to make a retry idempotent.
        upload_id: GoalUploadId,
        /// Calling agent session, when one was found.
        #[serde(default)]
        session_id: Option<SessionId>,
        /// Credential proving the session's attribution.
        #[serde(default)]
        goal_file_token: Option<String>,
    },
    /// Create an empty directory.
    Mkdir {
        /// Request correlation id.
        id: u64,
        /// Absolute path within the goal.
        path: String,
        /// Unix permission bits.
        #[serde(default)]
        mode: Option<u32>,
        /// Calling agent session, when one was found.
        #[serde(default)]
        session_id: Option<SessionId>,
        /// Credential proving the session's attribution.
        #[serde(default)]
        goal_file_token: Option<String>,
    },
    /// Delete a file or an empty directory.
    Remove {
        /// Request correlation id.
        id: u64,
        /// Absolute path within the goal.
        path: String,
        /// Calling agent session, when one was found.
        #[serde(default)]
        session_id: Option<SessionId>,
        /// Credential proving the session's attribution.
        #[serde(default)]
        goal_file_token: Option<String>,
    },
    /// Move a file or directory tree.
    Rename {
        /// Request correlation id.
        id: u64,
        /// Source absolute path.
        from: String,
        /// Destination absolute path.
        to: String,
        /// Replace an existing destination entry.
        replace: bool,
        /// Calling agent session, when one was found.
        #[serde(default)]
        session_id: Option<SessionId>,
        /// Credential proving the session's attribution.
        #[serde(default)]
        goal_file_token: Option<String>,
    },
}

/// A response from the node to the guest filesystem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum GoalFileResponse {
    /// One entry.
    Entry {
        /// Request correlation id.
        id: u64,
        /// The entry.
        entry: GoalFileEntry,
    },
    /// A directory listing.
    List {
        /// Request correlation id.
        id: u64,
        /// Entries ordered by name.
        entries: Vec<GoalFileEntry>,
    },
    /// Raw bytes follow the frame.
    Data {
        /// Request correlation id.
        id: u64,
        /// Number of raw bytes that follow.
        len: u32,
    },
    /// The operation succeeded with no value.
    Ok {
        /// Request correlation id.
        id: u64,
    },
    /// The operation failed.
    Error {
        /// Request correlation id.
        id: u64,
        /// The failure.
        error: GoalFileError,
    },
}

/// Fields needed to begin an upload over a node route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeginUploadRequest {
    /// Destination path.
    pub path: String,
    /// Declared size in bytes.
    pub size: u64,
    /// Declared SHA-256 as 64 hexadecimal characters.
    #[serde(default)]
    pub sha256: Option<String>,
    /// Mode to set on commit.
    #[serde(default)]
    pub mode: Option<u32>,
    /// Version the writer based the upload on.
    #[serde(default)]
    pub base_version: Option<u64>,
    /// Session that started the upload.
    #[serde(default)]
    pub session_id: Option<SessionId>,
}

/// A started upload returned by a node route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BeginUploadResponse {
    /// Upload identity for commit.
    pub upload_id: GoalUploadId,
    /// Object identity the bytes are stored under.
    pub object_id: GoalFileObjectId,
    /// Declared size.
    pub size: u64,
    /// Presigned PUT URL when the store can make one.
    #[serde(default)]
    pub put_url: Option<String>,
    /// Whether the bytes must be sent through the control plane.
    pub direct: bool,
}

/// A stored upload returned by a node route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutUploadResponse {
    /// Upload identity.
    pub upload_id: GoalUploadId,
    /// Object identity holding the bytes.
    pub object_id: GoalFileObjectId,
    /// Destination path.
    pub path: String,
    /// Actual size received.
    pub size: u64,
    /// SHA-256 of the received bytes as hexadecimal.
    pub sha256: String,
}

/// A commit request body for a node route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitRequest {
    /// Upload to commit.
    pub upload_id: GoalUploadId,
    /// Version the writer based the change on.
    #[serde(default)]
    pub base_version: Option<u64>,
    /// Calling session.
    #[serde(default)]
    pub session_id: Option<SessionId>,
}

/// A non-upload mutation sent to the node operations route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum OpsRequest {
    /// Create an empty file.
    Create {
        /// Absolute path within the goal.
        path: String,
        /// Unix permission bits.
        #[serde(default)]
        mode: Option<u32>,
        /// Refuse if the path already exists.
        #[serde(default)]
        exclusive: bool,
        /// Calling agent session.
        #[serde(default)]
        session_id: Option<SessionId>,
    },
    /// Create an empty directory.
    Mkdir {
        /// Absolute path within the goal.
        path: String,
        /// Unix permission bits.
        #[serde(default)]
        mode: Option<u32>,
        /// Calling agent session.
        #[serde(default)]
        session_id: Option<SessionId>,
    },
    /// Delete a file or empty directory.
    Remove {
        /// Absolute path within the goal.
        path: String,
        /// Calling agent session.
        #[serde(default)]
        session_id: Option<SessionId>,
    },
    /// Move a file or directory tree.
    Rename {
        /// Source absolute path.
        from: String,
        /// Destination absolute path.
        to: String,
        /// Replace an existing destination entry.
        #[serde(default)]
        replace: bool,
        /// Calling agent session.
        #[serde(default)]
        session_id: Option<SessionId>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_and_responses_round_trip_as_tagged_json() {
        let request = GoalFileRequest::Write {
            id: 7,
            path: "/report.txt".to_owned(),
            base_version: Some(3),
            size: 5,
            sha256: [2; 32],
            mode: Some(0o644),
            upload_id: GoalUploadId::new(),
            session_id: Some(SessionId::new()),
            goal_file_token: Some("token".to_owned()),
        };
        let json = serde_json::to_value(&request).expect("serializes");
        assert_eq!(json["op"], "write");
        assert_eq!(json["path"], "/report.txt");
        let back: GoalFileRequest = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back, request);

        let response = GoalFileResponse::Entry {
            id: 7,
            entry: GoalFileEntry {
                path: "/report.txt".to_owned(),
                kind: GoalFileKind::File,
                object_id: Some(GoalFileObjectId::new()),
                size: 5,
                version: 4,
                mode: 0o644,
                modified: 1700000000,
            },
        };
        let json = serde_json::to_value(&response).expect("serializes");
        assert_eq!(json["op"], "entry");
        assert_eq!(json["entry"]["kind"], "file");
        let back: GoalFileResponse = serde_json::from_value(json).expect("deserializes");
        assert_eq!(back, response);
    }

    #[test]
    fn node_route_bodies_default_optional_fields() {
        let begin: BeginUploadRequest =
            serde_json::from_value(serde_json::json!({"path": "/a", "size": 1}))
                .expect("deserializes minimal begin");
        assert_eq!(begin.sha256, None);
        let ops: OpsRequest = serde_json::from_value(serde_json::json!({
            "op": "create",
            "path": "/a",
        }))
        .expect("deserializes minimal create");
        assert_eq!(
            ops,
            OpsRequest::Create {
                path: "/a".to_owned(),
                mode: None,
                exclusive: false,
                session_id: None,
            }
        );
    }

    #[test]
    fn legacy_requests_without_goal_file_token_default_it_to_none() {
        let request: GoalFileRequest = serde_json::from_value(serde_json::json!({
            "op": "remove",
            "id": 3,
            "path": "/a",
            "session_id": SessionId::new().to_string(),
        }))
        .expect("deserializes legacy remove");
        let GoalFileRequest::Remove {
            session_id,
            goal_file_token,
            ..
        } = request
        else {
            panic!("expected remove");
        };
        assert!(session_id.is_some());
        assert_eq!(goal_file_token, None);
    }
}
