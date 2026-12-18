//! Per-session standing instructions for an agent.
//!
//! The instructions are written to `/.sf/sessions/<session id>/instructions.md`
//! with mode 0600. OpenCode loads an instruction file named in the
//! `instructions` configuration array (https://opencode.ai/docs/rules#configuration),
//! passed to that agent process through the `OPENCODE_CONFIG_CONTENT`
//! environment variable (https://opencode.ai/docs/en/config#precedence-order).
//! The file is removed when the session ends.

use std::{
    fs::{OpenOptions, Permissions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt, chown},
    path::{Path, PathBuf},
};

use sf_core::ids::SessionId;

use crate::config::RunUser;

/// Directory under which each session's standing instructions live.
#[cfg_attr(test, allow(dead_code))]
pub(crate) const SESSIONS_ROOT: &str = "/.sf/sessions";

const SESSION_DIR_MODE: u32 = 0o700;
const INSTRUCTIONS_FILE_MODE: u32 = 0o600;
const INSTRUCTIONS_FILE_NAME: &str = "instructions.md";

/// A session's instructions file, removed from disk when dropped.
pub(crate) struct SessionInstructions {
    file: PathBuf,
    dir: PathBuf,
}

impl SessionInstructions {
    /// Returns the absolute path of the instructions file.
    pub(crate) fn file(&self) -> &Path {
        &self.file
    }
}

impl Drop for SessionInstructions {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.file)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(error = %error, "failed to remove session instructions file");
        }
        if let Err(error) = std::fs::remove_dir(&self.dir)
            && error.kind() != std::io::ErrorKind::NotFound
            && error.kind() != std::io::ErrorKind::DirectoryNotEmpty
        {
            tracing::warn!(error = %error, "failed to remove session instructions directory");
        }
    }
}

/// Writes `instructions` for `session_id` under `root` and returns its guard.
pub(crate) fn write(
    root: &Path,
    session_id: SessionId,
    instructions: &str,
    user: Option<RunUser>,
) -> Result<SessionInstructions, String> {
    let dir = root.join(session_id.to_string());
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("failed to create session instructions directory: {error}"))?;
    std::fs::set_permissions(&dir, Permissions::from_mode(SESSION_DIR_MODE))
        .map_err(|error| format!("failed to set session instructions directory mode: {error}"))?;
    if let Some(user) = user {
        chown(&dir, Some(user.uid), Some(user.gid)).map_err(|error| {
            format!("failed to set session instructions directory owner: {error}")
        })?;
    }
    let file = dir.join(INSTRUCTIONS_FILE_NAME);
    let guard = SessionInstructions {
        file: file.clone(),
        dir,
    };
    match std::fs::remove_file(&file) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "failed to replace session instructions file: {error}"
            ));
        }
    }
    let mut handle = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(INSTRUCTIONS_FILE_MODE)
        .open(&file)
        .map_err(|error| format!("failed to create session instructions file: {error}"))?;
    handle
        .write_all(instructions.as_bytes())
        .map_err(|error| format!("failed to write session instructions file: {error}"))?;
    handle
        .flush()
        .map_err(|error| format!("failed to flush session instructions file: {error}"))?;
    drop(handle);
    if let Some(user) = user {
        chown(&file, Some(user.uid), Some(user.gid))
            .map_err(|error| format!("failed to set session instructions file owner: {error}"))?;
    }
    std::fs::set_permissions(&file, Permissions::from_mode(INSTRUCTIONS_FILE_MODE))
        .map_err(|error| format!("failed to set session instructions file mode: {error}"))?;
    tracing::debug!(session_id = %session_id, "session instructions written");
    Ok(guard)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn temp_root(name: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "sf-guest-instructions-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos())
        ));
        std::fs::create_dir_all(&base).expect("create temp root");
        base
    }

    #[test]
    fn writes_instructions_file_with_private_mode_and_removes_it_on_drop() {
        let root = temp_root("write");
        let session_id = SessionId::new();
        let marker = "instructions marker 188";
        let guard = write(&root, session_id, marker, None).expect("writes instructions");
        let expected = root
            .join(session_id.to_string())
            .join(INSTRUCTIONS_FILE_NAME);
        assert_eq!(guard.file(), expected);
        assert_eq!(
            std::fs::read_to_string(&expected).expect("reads file"),
            marker
        );
        let mode = std::fs::metadata(&expected)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = std::fs::metadata(expected.parent().expect("parent"))
            .expect("dir metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        drop(guard);
        assert!(!expected.exists());
        assert!(!root.join(session_id.to_string()).exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
