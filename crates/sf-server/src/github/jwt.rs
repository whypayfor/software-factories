//! GitHub App JWT signing with ring.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
    rand::SystemRandom,
    signature::{RSA_PKCS1_SHA256, RsaKeyPair},
};
use rustls_pki_types::{PrivatePkcs1KeyDer, pem::PemObject};
use time::OffsetDateTime;

use super::client::GithubError;

/// Signs an RS256 GitHub App JWT with the documented `iat`, `exp` and `iss` claims.
pub fn sign_app_jwt(
    private_key_pem: &str,
    client_id: &str,
    now: OffsetDateTime,
) -> Result<String, GithubError> {
    let key_der = PrivatePkcs1KeyDer::from_pem_slice(private_key_pem.as_bytes())
        .map_err(|_| GithubError::Jwt("invalid private key pem"))?;
    let key_pair = RsaKeyPair::from_der(key_der.secret_pkcs1_der())
        .map_err(|_| GithubError::Jwt("invalid private key"))?;
    let now_unix = now.unix_timestamp();
    let header = serde_json::json!({"alg": "RS256", "typ": "JWT"});
    let claims = serde_json::json!({
        "iat": now_unix - 60,
        "exp": now_unix + 9 * 60,
        "iss": client_id,
    });
    let header_b64 = URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&header).map_err(|_| GithubError::Jwt("invalid jwt header"))?);
    let claims_b64 = URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&claims).map_err(|_| GithubError::Jwt("invalid jwt claims"))?);
    let signing_input = format!("{header_b64}.{claims_b64}");
    let rng = SystemRandom::new();
    let mut signature = vec![0_u8; key_pair.public().modulus_len()];
    key_pair
        .sign(
            &RSA_PKCS1_SHA256,
            &rng,
            signing_input.as_bytes(),
            &mut signature,
        )
        .map_err(|_| GithubError::Jwt("jwt signing failed"))?;
    Ok(format!(
        "{signing_input}.{}",
        URL_SAFE_NO_PAD.encode(signature)
    ))
}

#[cfg(test)]
mod tests {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use ring::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};
    use serde_json::Value;
    use time::OffsetDateTime;

    use super::sign_app_jwt;
    use crate::github::{TEST_PRIVATE_KEY_PEM, TEST_PUBLIC_KEY_DER_HEX};

    #[test]
    fn app_jwt_has_documented_claims_and_verifies_against_test_key() {
        let now = OffsetDateTime::from_unix_timestamp(1_900_000_000).expect("timestamp");
        let token = sign_app_jwt(TEST_PRIVATE_KEY_PEM, "Iv1.test-client", now).expect("jwt signs");
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).expect("header base64"))
                .expect("header json");
        assert_eq!(header, serde_json::json!({"alg": "RS256", "typ": "JWT"}));
        let claims: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).expect("claims base64"))
                .expect("claims json");
        assert_eq!(
            claims,
            serde_json::json!({
                "iat": now.unix_timestamp() - 60,
                "exp": now.unix_timestamp() + 540,
                "iss": "Iv1.test-client",
            })
        );
        let public_key = hex::decode(TEST_PUBLIC_KEY_DER_HEX).expect("public key hex");
        let verifier = UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, public_key);
        let signature = URL_SAFE_NO_PAD.decode(parts[2]).expect("signature base64");
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        verifier
            .verify(signing_input.as_bytes(), &signature)
            .expect("signature verifies");
    }

    #[test]
    fn malformed_private_key_is_rejected() {
        let now = OffsetDateTime::from_unix_timestamp(1_900_000_000).expect("timestamp");
        assert!(sign_app_jwt("not a key", "client", now).is_err());
    }
}
