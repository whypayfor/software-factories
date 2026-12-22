//! Stateless, signed session tokens for the inference gateway.

use std::fmt;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use sf_core::ids::{ComputerId, SessionId};
use sha2::Sha256;
use time::OffsetDateTime;

type HmacSha256 = Hmac<Sha256>;

/// Minimum secret length in bytes accepted by [`TokenSigner::new`].
const MIN_SECRET_LEN: usize = 32;

/// Lifetime of a session token, ten years, so it outlives the session itself.
pub const SESSION_TOKEN_TTL: time::Duration = time::Duration::days(3650);

/// Failure to create or verify a session token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    /// The token is not in the expected format.
    #[error("token is malformed")]
    Malformed,
    /// The token signature does not match its payload.
    #[error("token signature is invalid")]
    BadSignature,
    /// The token is past its expiry time.
    #[error("token is expired")]
    Expired,
    /// The signing secret is shorter than 32 bytes.
    #[error("token secret must be at least 32 bytes")]
    SecretTooShort,
}

/// Signs and verifies stateless session tokens with HMAC-SHA256.
pub struct TokenSigner {
    secret: Vec<u8>,
}

impl fmt::Debug for TokenSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TokenSigner")
            .field("secret", &"<redacted>")
            .finish()
    }
}

impl TokenSigner {
    /// Creates a signer from a secret of at least 32 bytes.
    pub fn new(secret: &[u8]) -> Result<Self, TokenError> {
        if secret.len() < MIN_SECRET_LEN {
            return Err(TokenError::SecretTooShort);
        }
        Ok(Self {
            secret: secret.to_vec(),
        })
    }

    /// Mints a token for `session` that expires at `expires_at`.
    #[must_use]
    pub fn mint(&self, session: SessionId, expires_at: OffsetDateTime) -> String {
        let payload = format!("{session}.{}", expires_at.unix_timestamp());
        let signature = self.sign(payload.as_bytes());
        format!(
            "sfs_{}.{}",
            URL_SAFE_NO_PAD.encode(payload.as_bytes()),
            URL_SAFE_NO_PAD.encode(signature)
        )
    }

    /// Verifies `token` at `now` and returns the session it names.
    pub fn verify(&self, token: &str, now: OffsetDateTime) -> Result<SessionId, TokenError> {
        let rest = token.strip_prefix("sfs_").ok_or(TokenError::Malformed)?;
        let (payload_part, signature_part) = rest.split_once('.').ok_or(TokenError::Malformed)?;
        let payload = URL_SAFE_NO_PAD
            .decode(payload_part)
            .map_err(|_| TokenError::Malformed)?;
        let signature = URL_SAFE_NO_PAD
            .decode(signature_part)
            .map_err(|_| TokenError::Malformed)?;

        let mut mac =
            HmacSha256::new_from_slice(&self.secret).expect("hmac accepts keys of any length");
        mac.update(&payload);
        mac.verify_slice(&signature)
            .map_err(|_| TokenError::BadSignature)?;

        let payload = std::str::from_utf8(&payload).map_err(|_| TokenError::Malformed)?;
        let (session_part, expires_part) = payload.rsplit_once('.').ok_or(TokenError::Malformed)?;
        let session: SessionId = session_part.parse().map_err(|_| TokenError::Malformed)?;
        let expires_at: i64 = expires_part.parse().map_err(|_| TokenError::Malformed)?;
        if now.unix_timestamp() >= expires_at {
            return Err(TokenError::Expired);
        }
        Ok(session)
    }

    /// Mints the stable goal file attribution token for `computer` and `session`.
    #[must_use]
    pub fn mint_goal_file_token(&self, computer: ComputerId, session: SessionId) -> String {
        let payload = goal_file_payload(computer, session);
        let signature = self.sign(payload.as_bytes());
        format!("sfgf_{}", URL_SAFE_NO_PAD.encode(signature))
    }

    /// Verifies a goal file attribution token for `computer` and `session`.
    #[must_use]
    pub fn verify_goal_file_token(
        &self,
        token: &str,
        computer: ComputerId,
        session: SessionId,
    ) -> bool {
        let Some(encoded) = token.strip_prefix("sfgf_") else {
            return false;
        };
        let Ok(signature) = URL_SAFE_NO_PAD.decode(encoded) else {
            return false;
        };
        let Ok(mut mac) = HmacSha256::new_from_slice(&self.secret) else {
            return false;
        };
        let payload = goal_file_payload(computer, session);
        mac.update(payload.as_bytes());
        mac.verify_slice(&signature).is_ok()
    }

    fn sign(&self, payload: &[u8]) -> Vec<u8> {
        let mut mac =
            HmacSha256::new_from_slice(&self.secret).expect("hmac accepts keys of any length");
        mac.update(payload);
        mac.finalize().into_bytes().to_vec()
    }
}

fn goal_file_payload(computer: ComputerId, session: SessionId) -> String {
    format!("goal-file.{computer}.{session}")
}

#[cfg(test)]
mod tests {
    use time::Duration;

    use super::*;

    const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";

    fn signer() -> TokenSigner {
        TokenSigner::new(SECRET).expect("secret is long enough")
    }

    #[test]
    fn token_round_trips_to_the_session_id() {
        let now = OffsetDateTime::UNIX_EPOCH + Duration::seconds(1_700_000_000);
        let session = SessionId::new();
        let expires_at = now + Duration::minutes(5);
        let token = signer().mint(session, expires_at);
        assert!(token.starts_with("sfs_"));
        assert!(!token.contains('='));
        assert_eq!(signer().verify(&token, now).expect("valid token"), session);

        let (payload_part, _) = token
            .strip_prefix("sfs_")
            .expect("prefix present")
            .split_once('.')
            .expect("signature separator");
        let payload = URL_SAFE_NO_PAD
            .decode(payload_part)
            .expect("payload base64");
        assert_eq!(
            String::from_utf8(payload).expect("payload is utf-8"),
            format!("{session}.{}", expires_at.unix_timestamp())
        );
    }

    #[test]
    fn tampered_payload_is_rejected() {
        let now = OffsetDateTime::UNIX_EPOCH + Duration::seconds(1_700_000_000);
        let token = signer().mint(SessionId::new(), now + Duration::minutes(5));
        let (payload_part, signature_part) = token
            .strip_prefix("sfs_")
            .expect("prefix present")
            .split_once('.')
            .expect("signature separator");
        let replacement = if payload_part.starts_with('A') {
            "B"
        } else {
            "A"
        };
        let tampered = format!("sfs_{replacement}{}.{signature_part}", &payload_part[1..]);
        assert_eq!(
            signer()
                .verify(&tampered, now)
                .expect_err("signature mismatch"),
            TokenError::BadSignature
        );
    }

    #[test]
    fn tampered_signature_is_rejected() {
        let now = OffsetDateTime::UNIX_EPOCH + Duration::seconds(1_700_000_000);
        let token = signer().mint(SessionId::new(), now + Duration::minutes(5));
        let (payload_part, signature_part) = token
            .strip_prefix("sfs_")
            .expect("prefix present")
            .split_once('.')
            .expect("signature separator");
        let replacement = if signature_part.starts_with('A') {
            "B"
        } else {
            "A"
        };
        let tampered = format!("sfs_{payload_part}.{replacement}{}", &signature_part[1..]);
        assert_eq!(
            signer()
                .verify(&tampered, now)
                .expect_err("signature mismatch"),
            TokenError::BadSignature
        );
    }

    #[test]
    fn expired_token_is_rejected() {
        let now = OffsetDateTime::UNIX_EPOCH + Duration::seconds(1_700_000_000);
        let session = SessionId::new();
        let token = signer().mint(session, now - Duration::seconds(1));
        assert_eq!(
            signer().verify(&token, now).expect_err("token expired"),
            TokenError::Expired
        );
        let token = signer().mint(session, now);
        assert_eq!(
            signer()
                .verify(&token, now)
                .expect_err("expiry instant is expired"),
            TokenError::Expired
        );
    }

    #[test]
    fn token_from_another_secret_is_rejected() {
        let now = OffsetDateTime::UNIX_EPOCH + Duration::seconds(1_700_000_000);
        let token = signer().mint(SessionId::new(), now + Duration::minutes(5));
        let other =
            TokenSigner::new(b"abcdef0123456789abcdef0123456789").expect("secret is long enough");
        assert_eq!(
            other.verify(&token, now).expect_err("wrong secret"),
            TokenError::BadSignature
        );
    }

    #[test]
    fn short_secret_is_rejected() {
        assert_eq!(
            TokenSigner::new(&[0u8; 31]).expect_err("secret too short"),
            TokenError::SecretTooShort
        );
        assert!(TokenSigner::new(&[0u8; 32]).is_ok());
    }

    #[test]
    fn goal_file_tokens_are_stable_and_bound_to_computer_and_session() {
        let signer = signer();
        let computer = ComputerId::new();
        let other_computer = ComputerId::new();
        let session = SessionId::new();
        let other_session = SessionId::new();
        let token = signer.mint_goal_file_token(computer, session);
        assert_eq!(token, signer.mint_goal_file_token(computer, session));
        assert!(token.starts_with("sfgf_"));
        assert!(signer.verify_goal_file_token(&token, computer, session));
        assert!(!signer.verify_goal_file_token(&token, other_computer, session));
        assert!(!signer.verify_goal_file_token(&token, computer, other_session));
        assert!(!signer.verify_goal_file_token("", computer, session));
        assert!(!signer.verify_goal_file_token("sfgf_!!!", computer, session));
        assert!(!signer.verify_goal_file_token(&token, other_computer, other_session));
        let now = OffsetDateTime::UNIX_EPOCH + Duration::seconds(1_700_000_000);
        let session_token = signer.mint(session, now + Duration::minutes(5));
        assert!(!signer.verify_goal_file_token(&session_token, computer, session));
        assert!(signer.verify(&token, now).is_err());
        let other =
            TokenSigner::new(b"abcdef0123456789abcdef0123456789").expect("secret is long enough");
        assert!(!other.verify_goal_file_token(&token, computer, session));
    }

    #[test]
    fn malformed_tokens_are_rejected() {
        let now = OffsetDateTime::UNIX_EPOCH + Duration::seconds(1_700_000_000);
        for token in [
            "",
            "sfs_",
            "abc_123.456",
            "sfs_onlypayload",
            "sfs_!!!.!!!",
            "sfs_abc",
        ] {
            assert_eq!(
                signer().verify(token, now).expect_err("malformed token"),
                TokenError::Malformed,
                "token {token:?}"
            );
        }
    }
}
