//! Password hashing and verification with Argon2id.

use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};

/// Minimum number of characters in a password.
pub const MIN_PASSWORD_LEN: usize = 10;

/// A fixed Argon2id PHC string verified against when no user or password
/// hash exists, so every failed sign-in does the same work.
pub(crate) const DUMMY_PASSWORD_HASH: &str = "$argon2id$v=19$m=19456,t=2,p=1$hup7uTffHNnYHgIYacEiTA$z9RAd/82LOCUqwWXuaFb0bdz7cTrixHWbeV4JKpuRrQ";

/// Error from validating or hashing a password.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PasswordError {
    /// The password is shorter than [`MIN_PASSWORD_LEN`].
    #[error("password must be at least 10 characters")]
    TooShort,
    /// Argon2 could not hash the password.
    #[error("password hashing failed")]
    Hash,
}

/// Hashes `password` with Argon2id and returns a PHC string.
pub fn hash_password(password: &str) -> Result<String, PasswordError> {
    if password.chars().count() < MIN_PASSWORD_LEN {
        return Err(PasswordError::TooShort);
    }
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|_| PasswordError::Hash)
}

/// Checks `password` against an Argon2 PHC string.
#[must_use]
pub fn verify_password(password: &str, phc: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(phc) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_with_argon2id_and_verifies() {
        let hash = hash_password("correct-horse-battery").expect("hashes");
        assert!(hash.starts_with("$argon2id$"));
        assert!(verify_password("correct-horse-battery", &hash));
        assert!(!verify_password("wrong-password", &hash));
    }

    #[test]
    fn rejects_passwords_shorter_than_ten_characters() {
        assert_eq!(hash_password("123456789"), Err(PasswordError::TooShort));
        assert!(hash_password("1234567890").is_ok());
    }

    #[test]
    fn invalid_phc_string_does_not_verify() {
        assert!(!verify_password("anything", "not-a-phc-string"));
    }

    #[test]
    fn dummy_hash_is_a_valid_argon2id_hash() {
        assert!(
            PasswordHash::new(DUMMY_PASSWORD_HASH).is_ok(),
            "dummy hash must parse"
        );
        assert!(DUMMY_PASSWORD_HASH.starts_with("$argon2id$"));
    }
}
