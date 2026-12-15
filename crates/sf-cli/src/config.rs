//! Configuration resolution and persistence.

use std::{
    ffi::OsStr,
    fs::{self, OpenOptions},
    io::Write as _,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

/// Settings supplied by one source: flags, environment variables or the file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigValues {
    /// API base URL.
    pub url: Option<String>,
    /// API key or login token.
    pub api_key: Option<String>,
    /// Default project slug.
    pub project: Option<String>,
}

/// Settings loaded from the config file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileConfig {
    /// API base URL.
    #[serde(default)]
    pub url: Option<String>,
    /// API key or login token.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Default project slug.
    #[serde(default)]
    pub project: Option<String>,
}

impl From<FileConfig> for ConfigValues {
    fn from(file: FileConfig) -> Self {
        Self {
            url: file.url,
            api_key: file.api_key,
            project: file.project,
        }
    }
}

/// Resolved client configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// API base URL, without a trailing slash.
    pub url: String,
    /// API key or login token.
    pub api_key: String,
    /// Default project slug, when configured.
    pub project: Option<String>,
}

/// Errors from loading, resolving or writing configuration.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    /// No URL was given by any source.
    #[error("missing url: pass --url, set SF_URL, or set \"url\" in {path}")]
    MissingUrl {
        /// Config file path named in the message.
        path: String,
    },
    /// No API key was given by any source.
    #[error("missing api key: pass --api-key, set SF_API_KEY, or set \"api_key\" in {path}")]
    MissingApiKey {
        /// Config file path named in the message.
        path: String,
    },
    /// A command needed a project but none was configured.
    #[error("missing project: pass --project, set SF_PROJECT, or set \"project\" in {path}")]
    MissingProject {
        /// Config file path named in the message.
        path: String,
    },
    /// Neither `XDG_CONFIG_HOME` nor `HOME` is set.
    #[error("could not determine config path: set XDG_CONFIG_HOME or HOME")]
    NoConfigDir,
    /// The config file could not be read.
    #[error("failed to read config file {path}: {source}")]
    Read {
        /// Path that could not be read.
        path: String,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The config file was not valid JSON.
    #[error("invalid config file {path}: {source}")]
    Parse {
        /// Path that could not be parsed.
        path: String,
        /// Underlying JSON error.
        #[source]
        source: serde_json::Error,
    },
    /// The config file could not be written.
    #[error("failed to write config file {path}: {source}")]
    Write {
        /// Path that could not be written.
        path: String,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The config could not be serialized.
    #[error("failed to serialize config: {0}")]
    Serialize(#[from] serde_json::Error),
}

/// Resolves settings with flags over environment over file precedence.
pub fn resolve_config(
    flags: ConfigValues,
    environment: ConfigValues,
    file: ConfigValues,
    config_path: &Path,
) -> Result<Config, ConfigError> {
    let path = config_path.display().to_string();
    let url = flags
        .url
        .or(environment.url)
        .or(file.url)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ConfigError::MissingUrl { path: path.clone() })?;
    let api_key = flags
        .api_key
        .or(environment.api_key)
        .or(file.api_key)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ConfigError::MissingApiKey { path: path.clone() })?;
    let project = flags
        .project
        .or(environment.project)
        .or(file.project)
        .filter(|value| !value.is_empty());
    Ok(Config {
        url: url.trim_end_matches('/').to_owned(),
        api_key,
        project,
    })
}

/// Returns the project slug or a clear missing-project error.
pub fn require_project<'a>(config: &'a Config, config_path: &Path) -> Result<&'a str, ConfigError> {
    config
        .project
        .as_deref()
        .ok_or_else(|| ConfigError::MissingProject {
            path: config_path.display().to_string(),
        })
}

/// Computes the config file path from `XDG_CONFIG_HOME` and `HOME`.
pub fn config_path(
    xdg_config_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, ConfigError> {
    if let Some(xdg) = xdg_config_home.filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(xdg).join("sf").join("config.json"));
    }
    if let Some(home) = home.filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(home)
            .join(".config")
            .join("sf")
            .join("config.json"));
    }
    Err(ConfigError::NoConfigDir)
}

/// Loads the config file, returning empty settings when it does not exist.
pub fn load_file_config(path: &Path) -> Result<FileConfig, ConfigError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(FileConfig::default());
        }
        Err(source) => {
            return Err(ConfigError::Read {
                path: path.display().to_string(),
                source,
            });
        }
    };
    serde_json::from_slice(&bytes).map_err(|source| ConfigError::Parse {
        path: path.display().to_string(),
        source,
    })
}

/// Writes the config file atomically with mode `0600`.
pub fn write_config(path: &Path, config: &Config) -> Result<(), ConfigError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| ConfigError::Write {
        path: path.display().to_string(),
        source,
    })?;
    let file = FileConfig {
        url: Some(config.url.clone()),
        api_key: Some(config.api_key.clone()),
        project: config.project.clone(),
    };
    let data = serde_json::to_vec_pretty(&file)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let temp_path = parent.join(format!(".config.json.tmp.{}.{}", std::process::id(), nanos));
    let result = write_temp_file(&temp_path, &data).and_then(|()| {
        fs::rename(&temp_path, path).map_err(|source| ConfigError::Write {
            path: path.display().to_string(),
            source,
        })
    });
    if result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    result
}

fn write_temp_file(path: &Path, data: &[u8]) -> Result<(), ConfigError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|source| ConfigError::Write {
            path: path.display().to_string(),
            source,
        })?;
    file.write_all(data).map_err(|source| ConfigError::Write {
        path: path.display().to_string(),
        source,
    })?;
    file.sync_all().map_err(|source| ConfigError::Write {
        path: path.display().to_string(),
        source,
    })?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|source| {
        ConfigError::Write {
            path: path.display().to_string(),
            source,
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(url: Option<&str>, api_key: Option<&str>, project: Option<&str>) -> ConfigValues {
        ConfigValues {
            url: url.map(str::to_owned),
            api_key: api_key.map(str::to_owned),
            project: project.map(str::to_owned),
        }
    }

    #[test]
    fn flags_override_environment_and_file() {
        let path = Path::new("/tmp/sf/config.json");
        let config = resolve_config(
            values(
                Some("https://flag.example/"),
                Some("flag-key"),
                Some("flag-proj"),
            ),
            values(
                Some("https://env.example"),
                Some("env-key"),
                Some("env-proj"),
            ),
            values(
                Some("https://file.example"),
                Some("file-key"),
                Some("file-proj"),
            ),
            path,
        )
        .expect("resolves");
        assert_eq!(
            config,
            Config {
                url: "https://flag.example".to_owned(),
                api_key: "flag-key".to_owned(),
                project: Some("flag-proj".to_owned()),
            }
        );
    }

    #[test]
    fn environment_overrides_file_when_flags_are_missing() {
        let path = Path::new("/tmp/sf/config.json");
        let config = resolve_config(
            ConfigValues::default(),
            values(
                Some("https://env.example"),
                Some("env-key"),
                Some("env-proj"),
            ),
            values(
                Some("https://file.example"),
                Some("file-key"),
                Some("file-proj"),
            ),
            path,
        )
        .expect("resolves");
        assert_eq!(config.url, "https://env.example");
        assert_eq!(config.api_key, "env-key");
        assert_eq!(config.project.as_deref(), Some("env-proj"));
    }

    #[test]
    fn file_is_used_when_flags_and_environment_are_missing() {
        let path = Path::new("/tmp/sf/config.json");
        let config = resolve_config(
            ConfigValues::default(),
            ConfigValues::default(),
            values(
                Some("https://file.example"),
                Some("file-key"),
                Some("file-proj"),
            ),
            path,
        )
        .expect("resolves");
        assert_eq!(config.url, "https://file.example");
        assert_eq!(config.api_key, "file-key");
        assert_eq!(config.project.as_deref(), Some("file-proj"));
    }

    #[test]
    fn missing_url_names_flag_environment_and_file() {
        let path = Path::new("/tmp/sf/config.json");
        let error = resolve_config(
            ConfigValues::default(),
            values(None, Some("key"), None),
            ConfigValues::default(),
            path,
        )
        .expect_err("missing url");
        let message = error.to_string();
        assert!(message.contains("--url"), "message was {message:?}");
        assert!(message.contains("SF_URL"), "message was {message:?}");
        assert!(
            message.contains("/tmp/sf/config.json"),
            "message was {message:?}"
        );
        assert!(message.contains("url"), "message was {message:?}");
    }

    #[test]
    fn missing_api_key_names_flag_environment_and_file() {
        let path = Path::new("/tmp/sf/config.json");
        let error = resolve_config(
            values(Some("https://example.test"), None, None),
            ConfigValues::default(),
            ConfigValues::default(),
            path,
        )
        .expect_err("missing key");
        let message = error.to_string();
        assert!(message.contains("--api-key"), "message was {message:?}");
        assert!(message.contains("SF_API_KEY"), "message was {message:?}");
        assert!(
            message.contains("/tmp/sf/config.json"),
            "message was {message:?}"
        );
        assert!(message.contains("api_key"), "message was {message:?}");
    }

    #[test]
    fn config_path_prefers_xdg_config_home_then_home() {
        assert_eq!(
            config_path(Some(OsStr::new("/tmp/xdg")), Some(OsStr::new("/home/me"))).expect("path"),
            PathBuf::from("/tmp/xdg/sf/config.json")
        );
        assert_eq!(
            config_path(None, Some(OsStr::new("/home/me"))).expect("path"),
            PathBuf::from("/home/me/.config/sf/config.json")
        );
        assert!(matches!(
            config_path(None, None),
            Err(ConfigError::NoConfigDir)
        ));
    }

    #[test]
    fn missing_file_loads_default_values() {
        let path = std::env::temp_dir().join(format!(
            "sf-cli-missing-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_nanos())
        ));
        assert_eq!(
            load_file_config(&path).expect("default"),
            FileConfig::default()
        );
    }
}
