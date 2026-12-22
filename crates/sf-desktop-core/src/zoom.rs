//! Saved text size for the desktop webview.

use std::path::{Path, PathBuf};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};

/// Errors from a zoom level or its saved file.
#[derive(Debug, thiserror::Error)]
pub enum ZoomError {
    /// The percent is not one of the supported text sizes.
    #[error("unsupported zoom percent: {0}")]
    Unsupported(u16),
    /// Reading or writing the zoom file failed.
    #[error("zoom file io error: {0}")]
    Io(#[from] std::io::Error),
    /// The zoom file contents are not valid json.
    #[error("zoom file is not valid json: {0}")]
    Json(#[from] serde_json::Error),
}

/// A supported text size for the desktop webview.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ZoomLevel {
    /// 80 percent.
    Percent80,
    /// 90 percent.
    Percent90,
    /// 100 percent.
    #[default]
    Percent100,
    /// 110 percent.
    Percent110,
    /// 125 percent.
    Percent125,
    /// 150 percent.
    Percent150,
    /// 175 percent.
    Percent175,
    /// 200 percent.
    Percent200,
}

#[derive(Serialize, Deserialize)]
struct ZoomFile {
    percent: u16,
}

impl ZoomLevel {
    /// Returns the text size as a whole percentage.
    pub fn percent(self) -> u16 {
        match self {
            Self::Percent80 => 80,
            Self::Percent90 => 90,
            Self::Percent100 => 100,
            Self::Percent110 => 110,
            Self::Percent125 => 125,
            Self::Percent150 => 150,
            Self::Percent175 => 175,
            Self::Percent200 => 200,
        }
    }

    /// Returns the webview scale factor for this text size.
    pub fn factor(self) -> f64 {
        match self {
            Self::Percent80 => 0.8,
            Self::Percent90 => 0.9,
            Self::Percent100 => 1.0,
            Self::Percent110 => 1.1,
            Self::Percent125 => 1.25,
            Self::Percent150 => 1.5,
            Self::Percent175 => 1.75,
            Self::Percent200 => 2.0,
        }
    }

    /// Loads the saved text size, falling back to 100 for missing or invalid files.
    pub fn load(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref();
        match std::fs::read(path) {
            Ok(bytes) => {
                let parsed = serde_json::from_slice::<ZoomFile>(&bytes)
                    .map_err(ZoomError::from)
                    .and_then(|file| Self::try_from(file.percent));
                match parsed {
                    Ok(level) => level,
                    Err(error) => {
                        tracing::warn!(
                            path = %path.display(),
                            error = %error,
                            "invalid saved zoom file; using 100"
                        );
                        Self::Percent100
                    }
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::Percent100,
            Err(error) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %error,
                    "failed to read saved zoom file; using 100"
                );
                Self::Percent100
            }
        }
    }

    /// Writes the text size atomically through a temporary file in the same directory.
    pub fn save(self, path: impl AsRef<Path>) -> Result<(), ZoomError> {
        let path = path.as_ref();
        let file = ZoomFile {
            percent: self.percent(),
        };
        let data = serde_json::to_vec_pretty(&file)?;
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty());
        if let Some(parent) = parent {
            std::fs::create_dir_all(parent)?;
        }
        let name = path.file_name().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "zoom file path has no file name",
            )
        })?;
        let mut random = [0u8; 8];
        rand::fill(&mut random);
        let temporary_name = format!(
            ".{}.{}.tmp",
            name.to_string_lossy(),
            URL_SAFE_NO_PAD.encode(random)
        );
        let temporary_path = match parent {
            Some(parent) => parent.join(temporary_name),
            None => PathBuf::from(temporary_name),
        };
        std::fs::write(&temporary_path, &data)?;
        if let Err(error) = std::fs::rename(&temporary_path, path) {
            let _ = std::fs::remove_file(&temporary_path);
            return Err(ZoomError::Io(error));
        }
        Ok(())
    }
}

impl TryFrom<u16> for ZoomLevel {
    type Error = ZoomError;

    fn try_from(percent: u16) -> Result<Self, Self::Error> {
        match percent {
            80 => Ok(Self::Percent80),
            90 => Ok(Self::Percent90),
            100 => Ok(Self::Percent100),
            110 => Ok(Self::Percent110),
            125 => Ok(Self::Percent125),
            150 => Ok(Self::Percent150),
            175 => Ok(Self::Percent175),
            200 => Ok(Self::Percent200),
            other => Err(ZoomError::Unsupported(other)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::ZoomLevel;

    static NEXT_DIR: AtomicU64 = AtomicU64::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "sf-desktop-zoom-{label}-{}-{id}",
                std::process::id()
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

    #[test]
    fn every_supported_percent_maps_to_its_factor() {
        let cases = [
            (80, 0.8),
            (90, 0.9),
            (100, 1.0),
            (110, 1.1),
            (125, 1.25),
            (150, 1.5),
            (175, 1.75),
            (200, 2.0),
        ];
        for (percent, factor) in cases {
            let level = ZoomLevel::try_from(percent).expect("percent is supported");
            assert_eq!(level.percent(), percent);
            assert_eq!(level.factor(), factor);
        }
        for percent in [0, 79, 99, 111, 124, 176, 250, 400] {
            assert!(ZoomLevel::try_from(percent).is_err(), "percent {percent}");
        }
        assert_eq!(ZoomLevel::default().percent(), 100);
        assert_eq!(ZoomLevel::default().factor(), 1.0);
    }

    #[test]
    fn load_saves_round_trip_and_falls_back_for_bad_files() {
        let dir = TempDir::new("load");
        let path = dir.path.join("zoom.json");
        assert_eq!(ZoomLevel::load(&path).percent(), 100);

        ZoomLevel::Percent125.save(&path).expect("saves zoom");
        let saved = std::fs::read_to_string(&path).expect("reads zoom file");
        let value: serde_json::Value = serde_json::from_str(&saved).expect("json parses");
        assert_eq!(value["percent"], 125);
        assert_eq!(ZoomLevel::load(&path), ZoomLevel::Percent125);

        std::fs::write(&path, "{ not json").expect("writes corrupt file");
        assert_eq!(ZoomLevel::load(&path).percent(), 100);

        std::fs::write(&path, "{\"percent\":99}").expect("writes unsupported percent");
        assert_eq!(ZoomLevel::load(&path).percent(), 100);
    }

    #[test]
    fn save_creates_the_parent_directory_and_leaves_no_temporary_file() {
        let dir = TempDir::new("atomic");
        let path = dir.path.join("nested").join("zoom.json");
        ZoomLevel::Percent150.save(&path).expect("saves zoom");
        assert_eq!(ZoomLevel::load(&path), ZoomLevel::Percent150);
        let entries: Vec<_> = std::fs::read_dir(path.parent().expect("has parent"))
            .expect("lists directory")
            .map(|entry| entry.expect("entry reads").file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("zoom.json")]);
    }
}
