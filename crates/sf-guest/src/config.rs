use std::{collections::BTreeMap, path::Path};

use serde::{Deserialize, Serialize};

pub(crate) const COMPUTER_ENV_PATH: &str = "/run/sf/computer-env.json";

/// Block device where the node attaches the agent image.
pub const AGENT_DEVICE_PATH: &str = "/dev/vdb";

/// Mount point where the guest exposes the agent image.
pub const AGENT_MOUNT_PATH: &str = "/nix";

/// Manifest file at the root of the agent image naming the agent binary.
pub const AGENT_MANIFEST_FILE: &str = "agent.json";

/// State of the agent image inside the guest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AgentImage {
    /// No agent image block device was attached.
    #[default]
    NotMounted,
    /// The agent image is mounted and provides this absolute binary path.
    Available {
        /// Absolute path to the agent binary inside the mounted image.
        binary: String,
    },
    /// The agent image could not be mounted or read.
    Unavailable {
        /// Why the agent image cannot be used, for the session error.
        message: String,
    },
}

#[derive(Deserialize)]
struct AgentManifest {
    path: String,
}

/// Parses an agent manifest and returns the absolute binary path it names.
pub fn parse_agent_manifest(raw: &str) -> Result<String, String> {
    let manifest: AgentManifest =
        serde_json::from_str(raw).map_err(|error| format!("invalid agent manifest: {error}"))?;
    if !manifest.path.starts_with('/') {
        return Err(format!(
            "agent manifest path {:?} must be absolute",
            manifest.path
        ));
    }
    Ok(manifest.path)
}

/// Loads the computer's environment variables from `path`.
pub(crate) fn load_computer_env(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(format!("failed to read {}: {error}", path.display())),
    };
    serde_json::from_str(&raw).map_err(|error| format!("invalid computer environment: {error}"))
}

/// Merges environment layers from lowest to highest precedence: image, computer,
/// proxy and request.
pub(crate) fn merge_env(
    image: &BTreeMap<String, String>,
    computer: &BTreeMap<String, String>,
    proxy: &BTreeMap<String, String>,
    request: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut env = image.clone();
    env.extend(
        computer
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    env.extend(
        proxy
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    env.extend(
        request
            .iter()
            .map(|(key, value)| (key.clone(), value.clone())),
    );
    env
}

/// Resolved user and group ids for guest processes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunUser {
    /// Numeric user id.
    pub uid: u32,
    /// Numeric group id.
    pub gid: u32,
}

/// Defaults from the booted image's configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageDefaults {
    /// Default environment variables.
    pub env: BTreeMap<String, String>,
    /// Default working directory.
    pub working_dir: Option<String>,
    /// Default user.
    pub user: Option<RunUser>,
}

impl ImageDefaults {
    /// Adds image defaults for names not already present in `env`.
    pub fn fill_env(&self, env: &mut BTreeMap<String, String>) {
        for (key, value) in &self.env {
            env.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct ImageConfigFile {
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    working_dir: Option<String>,
    #[serde(default)]
    user: Option<String>,
}

/// Loads image defaults from `path`, returning empty defaults when it does not exist.
pub fn load_defaults(path: &Path) -> Result<ImageDefaults, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ImageDefaults::default());
        }
        Err(error) => {
            return Err(format!("failed to read {}: {error}", path.display()));
        }
    };
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let group = std::fs::read_to_string("/etc/group").unwrap_or_default();
    parse_image_config(&raw, &passwd, &group)
}

fn parse_image_config(raw: &str, passwd: &str, group: &str) -> Result<ImageDefaults, String> {
    let file: ImageConfigFile =
        serde_json::from_str(raw).map_err(|error| format!("invalid image config: {error}"))?;
    let user = resolve_user(file.user.as_deref(), passwd, group)?;
    Ok(ImageDefaults {
        env: file.env,
        working_dir: file.working_dir.filter(|dir| !dir.is_empty()),
        user,
    })
}

struct PasswdEntry {
    name: String,
    uid: u32,
    gid: u32,
}

fn parse_passwd(passwd: &str) -> Vec<PasswdEntry> {
    let mut entries = Vec::new();
    for line in passwd.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split(':');
        let Some(name) = fields.next() else { continue };
        let _password = fields.next();
        let Some(uid) = fields.next().and_then(|value| value.parse().ok()) else {
            continue;
        };
        let Some(gid) = fields.next().and_then(|value| value.parse().ok()) else {
            continue;
        };
        entries.push(PasswdEntry {
            name: name.to_owned(),
            uid,
            gid,
        });
    }
    entries
}

fn parse_groups(group: &str) -> Vec<(String, u32)> {
    let mut entries = Vec::new();
    for line in group.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split(':');
        let Some(name) = fields.next() else { continue };
        let _password = fields.next();
        let Some(gid) = fields.next().and_then(|value| value.parse().ok()) else {
            continue;
        };
        entries.push((name.to_owned(), gid));
    }
    entries
}

fn resolve_user(spec: Option<&str>, passwd: &str, group: &str) -> Result<Option<RunUser>, String> {
    let Some(spec) = spec.map(str::trim).filter(|spec| !spec.is_empty()) else {
        return Ok(None);
    };
    let (user_part, group_part) = match spec.split_once(':') {
        Some((user, group)) => (user, Some(group)),
        None => (spec, None),
    };
    let entries = parse_passwd(passwd);
    let (uid, primary_gid) = if let Ok(uid) = user_part.parse::<u32>() {
        let gid = entries
            .iter()
            .find(|entry| entry.uid == uid)
            .map_or(0, |entry| entry.gid);
        (uid, gid)
    } else {
        let entry = entries
            .iter()
            .find(|entry| entry.name == user_part)
            .ok_or_else(|| format!("image user {user_part:?} was not found in /etc/passwd"))?;
        (entry.uid, entry.gid)
    };
    let gid = match group_part.map(str::trim).filter(|part| !part.is_empty()) {
        Some(part) => {
            if let Ok(gid) = part.parse::<u32>() {
                gid
            } else {
                parse_groups(group)
                    .into_iter()
                    .find(|(name, _)| name == part)
                    .map(|(_, gid)| gid)
                    .ok_or_else(|| format!("image group {part:?} was not found in /etc/group"))?
            }
        }
        None => primary_gid,
    };
    Ok(Some(RunUser { uid, gid }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &str = "root:x:0:0:root:/root:/bin/sh\napp:x:1000:1000:app:/home/app:/bin/sh\n";
    const GROUP: &str = "root:x:0:\napp:x:1000:\nstaff:x:2000:\n";

    #[test]
    fn resolves_named_and_numeric_users_from_passwd() {
        assert_eq!(
            resolve_user(Some("app"), PASSWD, GROUP),
            Ok(Some(RunUser {
                uid: 1000,
                gid: 1000
            }))
        );
        assert_eq!(
            resolve_user(Some("0"), PASSWD, GROUP),
            Ok(Some(RunUser { uid: 0, gid: 0 }))
        );
        assert_eq!(
            resolve_user(Some("1000:2000"), PASSWD, GROUP),
            Ok(Some(RunUser {
                uid: 1000,
                gid: 2000
            }))
        );
        assert_eq!(
            resolve_user(Some("app:staff"), PASSWD, GROUP),
            Ok(Some(RunUser {
                uid: 1000,
                gid: 2000
            }))
        );
        assert_eq!(resolve_user(None, PASSWD, GROUP), Ok(None));
        assert_eq!(resolve_user(Some(""), PASSWD, GROUP), Ok(None));
    }

    #[test]
    fn rejects_unknown_user_and_group() {
        let user_error = resolve_user(Some("missing"), PASSWD, GROUP).expect_err("unknown user");
        assert!(user_error.contains("missing"), "{user_error}");
        let group_error =
            resolve_user(Some("app:missing"), PASSWD, GROUP).expect_err("unknown group");
        assert!(group_error.contains("missing"), "{group_error}");
    }

    #[test]
    fn parses_image_config_and_merges_request_env_over_defaults() {
        let raw = r#"{
            "env": {"PATH": "/usr/local/bin:/usr/bin", "LANG": "C.UTF-8"},
            "working_dir": "/app",
            "user": "app"
        }"#;
        let defaults = parse_image_config(raw, PASSWD, GROUP).expect("valid image config");
        assert_eq!(defaults.working_dir.as_deref(), Some("/app"));
        assert_eq!(
            defaults.user,
            Some(RunUser {
                uid: 1000,
                gid: 1000
            })
        );
        let mut env = BTreeMap::from([
            ("PATH".to_owned(), "/request/bin".to_owned()),
            ("EXTRA".to_owned(), "1".to_owned()),
        ]);
        defaults.fill_env(&mut env);
        assert_eq!(env.get("PATH").map(String::as_str), Some("/request/bin"));
        assert_eq!(env.get("EXTRA").map(String::as_str), Some("1"));
        assert_eq!(env.get("LANG").map(String::as_str), Some("C.UTF-8"));
    }

    #[test]
    fn missing_image_config_yields_empty_defaults() {
        let defaults = load_defaults(Path::new("/nonexistent/sf-image.json")).expect("load");
        assert_eq!(defaults, ImageDefaults::default());
    }

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn merge_env_orders_image_computer_proxy_and_request() {
        let image = map(&[
            ("PATH", "/image/bin"),
            ("LANG", "C.UTF-8"),
            ("IMAGE_ONLY", "image"),
        ]);
        let computer = map(&[
            ("PATH", "/computer/bin"),
            ("GREETING", "hola"),
            ("COMPUTER_ONLY", "computer"),
            ("HTTP_PROXY", "http://computer-proxy:1"),
            ("NO_PROXY", "computer.invalid"),
        ]);
        let proxy = map(&[
            ("HTTP_PROXY", "http://127.0.0.1:3128"),
            ("NO_PROXY", "127.0.0.1,localhost"),
        ]);
        let request = map(&[
            ("GREETING", "adios"),
            ("REQUEST_ONLY", "request"),
            ("HTTPS_PROXY", "http://request-proxy:9000"),
        ]);

        assert_eq!(
            merge_env(&image, &computer, &proxy, &request),
            map(&[
                ("PATH", "/computer/bin"),
                ("LANG", "C.UTF-8"),
                ("IMAGE_ONLY", "image"),
                ("GREETING", "adios"),
                ("COMPUTER_ONLY", "computer"),
                ("HTTP_PROXY", "http://127.0.0.1:3128"),
                ("NO_PROXY", "127.0.0.1,localhost"),
                ("REQUEST_ONLY", "request"),
                ("HTTPS_PROXY", "http://request-proxy:9000"),
            ])
        );
    }

    #[test]
    fn merge_env_keeps_proxy_over_computer_without_request_override() {
        let image = map(&[("HTTP_PROXY", "http://image-proxy:1")]);
        let computer = map(&[
            ("HTTP_PROXY", "http://computer-proxy:1"),
            ("GREETING", "hola"),
        ]);
        let proxy = map(&[("HTTP_PROXY", "http://127.0.0.1:3128")]);
        let request = BTreeMap::new();

        assert_eq!(
            merge_env(&image, &computer, &proxy, &request),
            map(&[
                ("HTTP_PROXY", "http://127.0.0.1:3128"),
                ("GREETING", "hola"),
            ])
        );
    }

    #[test]
    fn parses_agent_manifest_binary_path() {
        assert_eq!(
            parse_agent_manifest(r#"{"path":"/nix/store/abc-opencode/bin/opencode"}"#),
            Ok("/nix/store/abc-opencode/bin/opencode".to_owned())
        );
        assert!(parse_agent_manifest(r#"{"path":"relative/bin"}"#).is_err());
        assert!(parse_agent_manifest("not json").is_err());
    }

    #[test]
    fn load_computer_env_reads_json_map_and_defaults_when_missing() {
        assert_eq!(
            load_computer_env(Path::new("/nonexistent/computer-env.json")).expect("missing"),
            BTreeMap::new()
        );
        let path =
            std::env::temp_dir().join(format!("sf-guest-computer-env-{}.json", std::process::id()));
        std::fs::write(&path, r#"{"GREETING":"hola","PATH_EXTRA":"x"}"#).expect("write env");
        assert_eq!(
            load_computer_env(&path).expect("load env"),
            map(&[("GREETING", "hola"), ("PATH_EXTRA", "x")])
        );
        let _ = std::fs::remove_file(path);
    }
}
