//! Node certificate authority trust bundle for guest processes.

use std::{
    collections::BTreeMap,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

pub(crate) const NODE_CA_PATH: &str = "/.sf/ca.pem";
pub(crate) const CA_BUNDLE_PATH: &str = "/.sf/ca-bundle.pem";

const BUNDLE_ENV_VARS: [&str; 5] = [
    "SSL_CERT_FILE",
    "CURL_CA_BUNDLE",
    "REQUESTS_CA_BUNDLE",
    "GIT_SSL_CAINFO",
    "NIX_SSL_CERT_FILE",
];

const IMAGE_BUNDLE_CANDIDATES: [&str; 5] = [
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/cert.pem",
    "/etc/ssl/certs/ca-bundle.crt",
    "/etc/ca-certificates/extracted/tls-ca-bundle.pem",
];

pub(crate) fn read_node_ca() -> Option<Vec<u8>> {
    std::fs::read(NODE_CA_PATH).ok()
}

pub(crate) fn build_bundle(image_bundle: Option<&[u8]>, ca_pem: &[u8]) -> Vec<u8> {
    let mut bundle = Vec::new();
    if let Some(image_bundle) = image_bundle {
        bundle.extend_from_slice(image_bundle);
        if !bundle.is_empty() && !bundle.ends_with(b"\n") {
            bundle.push(b'\n');
        }
    }
    bundle.extend_from_slice(ca_pem);
    if !bundle.ends_with(b"\n") {
        bundle.push(b'\n');
    }
    bundle
}

pub(crate) fn find_image_bundle(defaults: &BTreeMap<String, String>) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = defaults.get("SSL_CERT_FILE") {
        candidates.push(PathBuf::from(path));
    }
    if let Ok(path) = std::env::var("SSL_CERT_FILE") {
        candidates.push(PathBuf::from(path));
    }
    for path in IMAGE_BUNDLE_CANDIDATES {
        candidates.push(PathBuf::from(path));
    }
    candidates.into_iter().find(|path| {
        path.is_file() && path != Path::new(CA_BUNDLE_PATH) && path != Path::new(NODE_CA_PATH)
    })
}

pub(crate) fn write_bundle(
    defaults: &BTreeMap<String, String>,
    ca_pem: &[u8],
) -> Result<(), String> {
    let image_bundle = find_image_bundle(defaults).and_then(|path| std::fs::read(path).ok());
    let bundle = build_bundle(image_bundle.as_deref(), ca_pem);
    let path = Path::new(CA_BUNDLE_PATH);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
    }
    std::fs::write(path, &bundle)
        .map_err(|error| format!("failed to write {}: {error}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))
        .map_err(|error| format!("failed to set permissions on {}: {error}", path.display()))?;
    Ok(())
}

pub(crate) fn ca_env_values() -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    for name in BUNDLE_ENV_VARS {
        env.insert(name.to_owned(), CA_BUNDLE_PATH.to_owned());
    }
    env.insert("NODE_EXTRA_CA_CERTS".to_owned(), NODE_CA_PATH.to_owned());
    env
}

pub(crate) fn apply_env(
    env: &mut BTreeMap<String, String>,
    explicit: &[&BTreeMap<String, String>],
    ca_env: &BTreeMap<String, String>,
) {
    for (key, value) in ca_env {
        if explicit.iter().any(|map| map.contains_key(key)) {
            continue;
        }
        env.insert(key.clone(), value.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_keeps_image_roots_then_appends_node_ca() {
        let bundle = build_bundle(Some(b"image-root\n"), b"node-ca\n");
        assert_eq!(bundle, b"image-root\nnode-ca\n");
        assert_eq!(build_bundle(None, b"node-ca"), b"node-ca\n");
        assert_eq!(
            build_bundle(Some(b"image-root"), b"node-ca\n"),
            b"image-root\nnode-ca\n"
        );
    }

    #[test]
    fn image_bundle_uses_ssl_cert_file_from_image_defaults() {
        let path =
            std::env::temp_dir().join(format!("sf-guest-ca-{}-image.pem", std::process::id()));
        std::fs::write(&path, b"image roots\n").expect("write image bundle");
        let defaults = BTreeMap::from([(
            "SSL_CERT_FILE".to_owned(),
            path.to_string_lossy().into_owned(),
        )]);
        assert_eq!(find_image_bundle(&defaults), Some(path.clone()));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn ca_env_overrides_image_values_but_not_request_values() {
        let mut env = BTreeMap::from([
            ("SSL_CERT_FILE".to_owned(), "/image/ca.pem".to_owned()),
            ("CURL_CA_BUNDLE".to_owned(), "/custom/bundle.pem".to_owned()),
            ("PATH".to_owned(), "/bin".to_owned()),
        ]);
        let request =
            BTreeMap::from([("CURL_CA_BUNDLE".to_owned(), "/custom/bundle.pem".to_owned())]);
        apply_env(&mut env, &[&request], &ca_env_values());
        assert_eq!(
            env.get("SSL_CERT_FILE").map(String::as_str),
            Some(CA_BUNDLE_PATH)
        );
        assert_eq!(
            env.get("CURL_CA_BUNDLE").map(String::as_str),
            Some("/custom/bundle.pem")
        );
        assert_eq!(
            env.get("NODE_EXTRA_CA_CERTS").map(String::as_str),
            Some(NODE_CA_PATH)
        );
        assert_eq!(env.get("PATH").map(String::as_str), Some("/bin"));
    }

    #[test]
    fn ca_env_sets_bundle_vars_and_ca_alone_for_node() {
        let env = ca_env_values();
        assert_eq!(
            env.get("SSL_CERT_FILE").map(String::as_str),
            Some(CA_BUNDLE_PATH)
        );
        assert_eq!(
            env.get("CURL_CA_BUNDLE").map(String::as_str),
            Some(CA_BUNDLE_PATH)
        );
        assert_eq!(
            env.get("REQUESTS_CA_BUNDLE").map(String::as_str),
            Some(CA_BUNDLE_PATH)
        );
        assert_eq!(
            env.get("GIT_SSL_CAINFO").map(String::as_str),
            Some(CA_BUNDLE_PATH)
        );
        assert_eq!(
            env.get("NIX_SSL_CERT_FILE").map(String::as_str),
            Some(CA_BUNDLE_PATH)
        );
        assert_eq!(
            env.get("NODE_EXTRA_CA_CERTS").map(String::as_str),
            Some(NODE_CA_PATH)
        );
    }
}
