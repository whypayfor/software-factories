//! Per-node certificate authority for terminating TLS to secret hosts.

use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use base64::Engine as _;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
};
use sf_proto::node::SecretRule;
use time::{Duration, OffsetDateTime};
use tokio_rustls::rustls::{
    ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
};

use crate::{
    egress::{host_matches, normalize_host},
    secrets::first_matching_rule,
};

const CA_KEY_FILE: &str = "node-ca-key.pem";
const CA_CERT_FILE: &str = "node-ca-cert.pem";
const LEAF_VALIDITY_HOURS: i64 = 24;
const LEAF_RENEW_BEFORE_MINUTES: i64 = 60;

/// Why the node certificate authority could not load, create or issue a certificate.
#[derive(Debug, thiserror::Error)]
pub enum CaError {
    /// Reading or writing the certificate authority files failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// Generating a certificate failed.
    #[error("failed to generate certificate: {0}")]
    Rcgen(#[from] rcgen::Error),
    /// A certificate authority path is a symbolic link.
    #[error("refusing to follow symlink at certificate authority file {0}")]
    Symlink(PathBuf),
    /// Only one of the key and certificate files exists.
    #[error("certificate authority is incomplete: {found} exists but {missing} is missing")]
    Incomplete {
        /// The file that exists.
        found: PathBuf,
        /// The file that is missing.
        missing: PathBuf,
    },
    /// A stored key could not be parsed.
    #[error("failed to parse certificate authority key {path}: {error}")]
    InvalidKey {
        /// The key file.
        path: PathBuf,
        /// The parse error.
        error: String,
    },
    /// A stored certificate could not be parsed.
    #[error("failed to parse certificate authority certificate {path}: {error}")]
    InvalidCertificate {
        /// The certificate file.
        path: PathBuf,
        /// The parse error.
        error: String,
    },
    /// The host has no matching secret rule, so no certificate may be minted for it.
    #[error("no secret rule matches host {0}")]
    NoRuleForHost(String),
    /// Building the TLS server configuration failed.
    #[error("failed to build tls configuration: {0}")]
    Tls(#[from] tokio_rustls::rustls::Error),
}

struct CachedLeaf {
    config: Arc<ServerConfig>,
    not_after: OffsetDateTime,
}

/// The node's certificate authority, held only in this process and on its state disk.
pub struct CertificateAuthority {
    key: KeyPair,
    issuer_params: CertificateParams,
    cert_pem: String,
    cert_der: CertificateDer<'static>,
    leaves: Mutex<HashMap<String, CachedLeaf>>,
}

impl CertificateAuthority {
    /// Loads the certificate authority from `state_dir`, creating it on first start.
    pub fn load_or_create(state_dir: &Path) -> Result<Self, CaError> {
        fs::create_dir_all(state_dir)?;
        let key_path = state_dir.join(CA_KEY_FILE);
        let cert_path = state_dir.join(CA_CERT_FILE);
        let key_exists = path_exists_without_symlink(&key_path)?;
        let cert_exists = path_exists_without_symlink(&cert_path)?;
        match (key_exists, cert_exists) {
            (true, true) => {
                let key_pem =
                    fs::read_to_string(&key_path).map_err(|error| CaError::InvalidKey {
                        path: key_path.clone(),
                        error: error.to_string(),
                    })?;
                let cert_pem = fs::read_to_string(&cert_path).map_err(|error| {
                    CaError::InvalidCertificate {
                        path: cert_path.clone(),
                        error: error.to_string(),
                    }
                })?;
                let key = KeyPair::from_pem(&key_pem).map_err(|error| CaError::InvalidKey {
                    path: key_path,
                    error: error.to_string(),
                })?;
                let cert_der = certificate_der_from_pem(&cert_pem).map_err(|error| {
                    CaError::InvalidCertificate {
                        path: cert_path,
                        error,
                    }
                })?;
                Ok(Self {
                    key,
                    issuer_params: issuer_params(),
                    cert_pem,
                    cert_der,
                    leaves: Mutex::new(HashMap::new()),
                })
            }
            (false, false) => {
                let now = OffsetDateTime::now_utc();
                let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
                let mut params = issuer_params();
                params.not_before = now - Duration::minutes(5);
                params.not_after = now + Duration::days(3650);
                let cert = params.self_signed(&key)?;
                let cert_pem = cert.pem();
                let key_pem = key.serialize_pem();
                write_file(&key_path, key_pem.as_bytes(), 0o600)?;
                write_file(&cert_path, cert_pem.as_bytes(), 0o600)?;
                let cert_der = cert.der().clone();
                Ok(Self {
                    key,
                    issuer_params: issuer_params(),
                    cert_pem,
                    cert_der,
                    leaves: Mutex::new(HashMap::new()),
                })
            }
            (true, false) => Err(CaError::Incomplete {
                found: key_path,
                missing: cert_path,
            }),
            (false, true) => Err(CaError::Incomplete {
                found: cert_path,
                missing: key_path,
            }),
        }
    }

    /// Returns the certificate authority certificate in PEM form.
    pub fn cert_pem(&self) -> &str {
        &self.cert_pem
    }

    /// Returns the certificate authority certificate in DER form.
    pub fn cert_der(&self) -> &CertificateDer<'static> {
        &self.cert_der
    }

    /// Builds a TLS server configuration with a cached leaf certificate for `host`.
    ///
    /// Only hosts matched by a rule in `rules` can get a leaf certificate.
    pub fn leaf_for(&self, rules: &[SecretRule], host: &str) -> Result<Arc<ServerConfig>, CaError> {
        let rule = first_matching_rule(rules, host)
            .ok_or_else(|| CaError::NoRuleForHost(host.to_owned()))?;
        self.leaf_for_rule(rule, host)
    }

    pub(crate) fn leaf_for_rule(
        &self,
        rule: &SecretRule,
        host: &str,
    ) -> Result<Arc<ServerConfig>, CaError> {
        if !rule.hosts.iter().any(|pattern| host_matches(pattern, host)) {
            return Err(CaError::NoRuleForHost(host.to_owned()));
        }
        let normalized = normalize_host(host);
        let now = OffsetDateTime::now_utc();
        {
            let leaves = self.leaves.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(cached) = leaves.get(&normalized)
                && cached.not_after > now + Duration::minutes(LEAF_RENEW_BEFORE_MINUTES)
            {
                return Ok(Arc::clone(&cached.config));
            }
        }
        let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
        let mut params = CertificateParams::new(vec![normalized.clone()])?;
        let mut name = DistinguishedName::new();
        name.push(DnType::CommonName, normalized.clone());
        params.distinguished_name = name;
        params.not_before = now - Duration::minutes(5);
        params.not_after = now + Duration::hours(LEAF_VALIDITY_HOURS);
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.use_authority_key_identifier_extension = true;
        let issuer = Issuer::new(self.issuer_params.clone(), &self.key);
        let cert = params.signed_by(&leaf_key, &issuer)?;
        let key_der = PrivatePkcs8KeyDer::from(leaf_key.serialize_der());
        #[allow(deprecated)]
        let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], PrivateKeyDer::Pkcs8(key_der))?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let config = Arc::new(config);
        let mut leaves = self.leaves.lock().unwrap_or_else(PoisonError::into_inner);
        leaves.insert(
            normalized,
            CachedLeaf {
                config: Arc::clone(&config),
                not_after: params.not_after,
            },
        );
        Ok(config)
    }
}

fn issuer_params() -> CertificateParams {
    let mut params = CertificateParams::default();
    let mut name = DistinguishedName::new();
    name.push(DnType::OrganizationName, "Software Factories");
    name.push(DnType::CommonName, "Software Factories Node CA");
    params.distinguished_name = name;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    params
}

fn path_exists_without_symlink(path: &Path) -> Result<bool, CaError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                Err(CaError::Symlink(path.to_path_buf()))
            } else {
                Ok(true)
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(CaError::Io(error)),
    }
}

fn write_file(path: &Path, bytes: &[u8], mode: u32) -> Result<(), CaError> {
    let _ = path_exists_without_symlink(path)?;
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no parent")
    })?;
    let file_name = path.file_name().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no file name")
    })?;
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let (temp_path, mut file) = loop {
        let counter = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{}.tmp-{}-{counter}",
            file_name.to_string_lossy(),
            std::process::id()
        ));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&candidate)
        {
            Ok(file) => break (candidate, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(CaError::Io(error)),
        }
    };
    let outcome = (|| -> Result<(), CaError> {
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        fs::set_permissions(&temp_path, fs::Permissions::from_mode(mode))?;
        let _ = path_exists_without_symlink(path)?;
        fs::rename(&temp_path, path)?;
        Ok(())
    })();
    if outcome.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    outcome
}

fn certificate_der_from_pem(pem: &str) -> Result<CertificateDer<'static>, String> {
    let mut base64 = String::new();
    let mut inside = false;
    for line in pem.lines() {
        let line = line.trim();
        if line == "-----BEGIN CERTIFICATE-----" {
            inside = true;
            continue;
        }
        if line == "-----END CERTIFICATE-----" {
            if !inside {
                return Err("unexpected end marker".to_owned());
            }
            inside = false;
            break;
        }
        if inside {
            base64.push_str(line);
        }
    }
    if inside || base64.is_empty() {
        return Err("missing certificate pem block".to_owned());
    }
    let der = base64::engine::general_purpose::STANDARD
        .decode(base64.as_bytes())
        .map_err(|_| "invalid base64 in certificate".to_owned())?;
    Ok(CertificateDer::from(der))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sf_proto::node::SecretInjection;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "sf-node-ca-{}-{name}-{}",
            std::process::id(),
            OffsetDateTime::now_utc().unix_timestamp_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn rule(host: &str) -> SecretRule {
        SecretRule {
            name: "token".to_owned(),
            hosts: vec![host.to_owned()],
            inject: SecretInjection::Header {
                header: "authorization".to_owned(),
                prefix: "Bearer ".to_owned(),
            },
            value: "marker-value".to_owned(),
        }
    }

    #[test]
    fn load_or_create_reuses_the_same_ca_and_stores_files_with_owner_only_mode() {
        let dir = temp_dir("reuse");
        let first = CertificateAuthority::load_or_create(&dir).expect("create ca");
        let second = CertificateAuthority::load_or_create(&dir).expect("load ca");
        assert_eq!(first.cert_pem(), second.cert_pem());
        for file in [CA_KEY_FILE, CA_CERT_FILE] {
            let mode = fs::metadata(dir.join(file))
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "{file} mode");
        }
        let mut names: Vec<String> = fs::read_dir(&dir)
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        assert_eq!(names, vec![CA_CERT_FILE.to_owned(), CA_KEY_FILE.to_owned()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn incomplete_ca_pair_returns_error_naming_missing_file() {
        let dir = temp_dir("incomplete-cert");
        let _ = CertificateAuthority::load_or_create(&dir).expect("create ca");
        fs::remove_file(dir.join(CA_CERT_FILE)).expect("remove cert");
        let error = CertificateAuthority::load_or_create(&dir)
            .err()
            .expect("incomplete pair");
        let message = error.to_string();
        assert!(message.contains(CA_CERT_FILE), "message was {message}");
        assert!(!dir.join(CA_CERT_FILE).exists());
        assert!(dir.join(CA_KEY_FILE).exists());
        let _ = fs::remove_dir_all(&dir);

        let dir = temp_dir("incomplete-key");
        let _ = CertificateAuthority::load_or_create(&dir).expect("create ca");
        fs::remove_file(dir.join(CA_KEY_FILE)).expect("remove key");
        let error = CertificateAuthority::load_or_create(&dir)
            .err()
            .expect("incomplete pair");
        let message = error.to_string();
        assert!(message.contains(CA_KEY_FILE), "message was {message}");
        assert!(!dir.join(CA_KEY_FILE).exists());
        assert!(dir.join(CA_CERT_FILE).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unparseable_ca_files_return_error_naming_the_file() {
        let dir = temp_dir("bad-key");
        let _ = CertificateAuthority::load_or_create(&dir).expect("create ca");
        fs::write(dir.join(CA_KEY_FILE), b"not a key").expect("overwrite key");
        let error = CertificateAuthority::load_or_create(&dir)
            .err()
            .expect("bad key");
        let message = error.to_string();
        assert!(message.contains(CA_KEY_FILE), "message was {message}");
        let _ = fs::remove_dir_all(&dir);

        let dir = temp_dir("bad-cert");
        let _ = CertificateAuthority::load_or_create(&dir).expect("create ca");
        fs::write(dir.join(CA_CERT_FILE), b"not a certificate").expect("overwrite cert");
        let error = CertificateAuthority::load_or_create(&dir)
            .err()
            .expect("bad cert");
        let message = error.to_string();
        assert!(message.contains(CA_CERT_FILE), "message was {message}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ca_files_that_are_symlinks_are_refused() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("symlink-key");
        let target = dir.join("target.pem");
        fs::write(&target, b"outside").expect("write target");
        symlink(&target, dir.join(CA_KEY_FILE)).expect("symlink key");
        let error = CertificateAuthority::load_or_create(&dir)
            .err()
            .expect("symlink key");
        let message = error.to_string();
        assert!(message.contains(CA_KEY_FILE), "message was {message}");
        assert!(
            fs::symlink_metadata(dir.join(CA_KEY_FILE))
                .expect("metadata")
                .file_type()
                .is_symlink()
        );
        let _ = fs::remove_dir_all(&dir);

        let dir = temp_dir("symlink-cert");
        let target = dir.join("target.pem");
        fs::write(&target, b"outside").expect("write target");
        symlink(&target, dir.join(CA_CERT_FILE)).expect("symlink cert");
        let error = CertificateAuthority::load_or_create(&dir)
            .err()
            .expect("symlink cert");
        let message = error.to_string();
        assert!(message.contains(CA_CERT_FILE), "message was {message}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn leaf_certificate_is_refused_for_host_without_a_matching_rule() {
        let dir = temp_dir("no-rule");
        let ca = CertificateAuthority::load_or_create(&dir).expect("create ca");
        let rules = vec![rule("secret.example.com")];
        assert!(ca.leaf_for(&rules, "secret.example.com").is_ok());
        let error = ca
            .leaf_for(&rules, "public.example.com")
            .expect_err("non-rule host must fail");
        assert!(matches!(error, CaError::NoRuleForHost(host) if host == "public.example.com"));
        let _ = fs::remove_dir_all(&dir);
    }
}
