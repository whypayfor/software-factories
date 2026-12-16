//! Per-node certificate authority for terminating TLS to secret hosts.

use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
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

use crate::{egress::normalize_host, secrets::first_matching_rule};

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
    /// A stored certificate could not be decoded.
    #[error("node certificate authority file is not a valid certificate")]
    InvalidCertificate,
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
        if let (Ok(key_pem), Ok(cert_pem)) = (
            fs::read_to_string(&key_path),
            fs::read_to_string(&cert_path),
        ) {
            let key = KeyPair::from_pem(&key_pem)?;
            let cert_der = certificate_der_from_pem(&cert_pem)?;
            return Ok(Self {
                key,
                issuer_params: issuer_params(),
                cert_pem,
                cert_der,
                leaves: Mutex::new(HashMap::new()),
            });
        }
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
        if first_matching_rule(rules, host).is_none() {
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
        params.key_usages = vec![
            KeyUsagePurpose::DigitalSignature,
            KeyUsagePurpose::KeyEncipherment,
        ];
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

pub(crate) fn cert_pem_in_state_dir(state_dir: &Path) -> Option<String> {
    fs::read_to_string(state_dir.join(CA_CERT_FILE)).ok()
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

fn write_file(path: &PathBuf, bytes: &[u8], mode: u32) -> Result<(), CaError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(path)?;
    file.write_all(bytes)?;
    file.flush()?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

fn certificate_der_from_pem(pem: &str) -> Result<CertificateDer<'static>, CaError> {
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
                return Err(CaError::InvalidCertificate);
            }
            inside = false;
            break;
        }
        if inside {
            base64.push_str(line);
        }
    }
    if inside || base64.is_empty() {
        return Err(CaError::InvalidCertificate);
    }
    let der = base64::engine::general_purpose::STANDARD
        .decode(base64.as_bytes())
        .map_err(|_| CaError::InvalidCertificate)?;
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
