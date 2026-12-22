//! Filesystem paths used by the desktop shell.

use std::path::{Path, PathBuf};

/// Returns the path of the saved instance list under the app data directory.
pub(crate) fn instances_path(data_dir: &Path) -> PathBuf {
    data_dir.join("instances.json")
}

/// Returns the path of the saved text size under the app data directory.
pub(crate) fn zoom_path(data_dir: &Path) -> PathBuf {
    data_dir.join("zoom.json")
}

/// Returns the path of the desktop log file under the app log directory.
pub(crate) fn log_path(log_dir: &Path) -> PathBuf {
    log_dir.join("desktop.log")
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{instances_path, log_path, zoom_path};

    #[test]
    fn instances_file_lives_in_the_app_data_directory() {
        let data_dir = Path::new("app-data");
        assert_eq!(
            instances_path(data_dir),
            PathBuf::from("app-data").join("instances.json")
        );
    }

    #[test]
    fn zoom_file_lives_next_to_the_instance_list() {
        let data_dir = Path::new("app-data");
        assert_eq!(
            zoom_path(data_dir),
            PathBuf::from("app-data").join("zoom.json")
        );
    }

    #[test]
    fn desktop_log_lives_in_the_app_log_directory() {
        let log_dir = Path::new("app-logs");
        assert_eq!(
            log_path(log_dir),
            PathBuf::from("app-logs").join("desktop.log")
        );
    }
}
