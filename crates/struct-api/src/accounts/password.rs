//! Passwords: what they may be, and their Argon2id hashes.
//!
//! The hash uses OWASP's Argon2id settings: 19 MiB of memory, 2 passes, 1 lane, a 16-byte random
//! salt, written as a PHC string (`$argon2id$v=19$m=19456,t=2,p=1$<salt>$<hash>`). Each hash takes
//! tens of milliseconds of one core, so it runs off the request threads and at most
//! [`CONCURRENT_HASHES`] at a time: a flood of sign-ins waits its turn instead of starving the API.
//!
//! A sign-in for an email no one has checks a fixed dummy hash, so it takes as long as one for a
//! person's email ([`Hasher::verify_none`]).

use std::sync::{Arc, OnceLock};

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use tokio::sync::Semaphore;

use crate::auth::keys::{random_bytes, random_text};

/// The fewest characters a password may have.
pub const MIN_LENGTH: usize = 12;
/// The most characters a password may have.
pub const MAX_LENGTH: usize = 128;
/// How many hashes run at once.
pub const CONCURRENT_HASHES: usize = 2;

fn argon2() -> Argon2<'static> {
    let params = Params::new(19 * 1024, 2, 1, None).expect("valid Argon2 parameters");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

/// Why a password is refused, as a sentence.
pub fn check(password: &str) -> Result<(), String> {
    let length = password.chars().count();
    if length < MIN_LENGTH {
        return Err(format!("A password has at least {MIN_LENGTH} characters"));
    }
    if length > MAX_LENGTH {
        return Err(format!("A password has at most {MAX_LENGTH} characters"));
    }
    Ok(())
}

/// Hashes and checks passwords, a few at a time.
#[derive(Clone)]
pub struct Hasher {
    permits: Arc<Semaphore>,
}

impl Default for Hasher {
    fn default() -> Self {
        Self {
            permits: Arc::new(Semaphore::new(CONCURRENT_HASHES)),
        }
    }
}

/// The hashing failed: the work was cancelled, or the hasher refused its input.
#[derive(Debug)]
pub struct HashError(pub String);

impl std::fmt::Display for HashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "password hashing failed: {}", self.0)
    }
}

impl std::error::Error for HashError {}

fn hash_now(password: &str) -> Result<String, HashError> {
    let bytes = random_bytes();
    let salt = SaltString::encode_b64(&bytes[..16]).map_err(|e| HashError(e.to_string()))?;
    argon2()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|e| HashError(e.to_string()))
}

fn verify_now(password: &str, hash: &str) -> bool {
    match PasswordHash::new(hash) {
        Ok(parsed) => argon2()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok(),
        Err(_) => false,
    }
}

fn dummy_hash() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| hash_now(&random_text()).expect("hashing a random password works"))
}

impl Hasher {
    async fn run<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, HashError> {
        let _permit = self
            .permits
            .acquire()
            .await
            .map_err(|e| HashError(e.to_string()))?;
        tokio::task::spawn_blocking(work)
            .await
            .map_err(|e| HashError(e.to_string()))
    }

    /// The Argon2id hash of `password`, with a new salt.
    pub async fn hash(&self, password: &str) -> Result<String, HashError> {
        let password = password.to_owned();
        self.run(move || hash_now(&password)).await?
    }

    /// Whether `password` is the one `hash` was made from.
    pub async fn verify(&self, password: &str, hash: &str) -> Result<bool, HashError> {
        let password = password.to_owned();
        let hash = hash.to_owned();
        self.run(move || verify_now(&password, &hash)).await
    }

    /// The same work as [`Hasher::verify`], for an email no one has: always `false`.
    pub async fn verify_none(&self, password: &str) -> Result<bool, HashError> {
        let password = password.to_owned();
        self.run(move || {
            verify_now(&password, dummy_hash());
            false
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_hash_is_argon2id_salted_and_checks_only_its_password() {
        let hasher = Hasher::default();
        let first = hasher.hash("correct horse battery").await.unwrap();
        let second = hasher.hash("correct horse battery").await.unwrap();
        assert!(
            first.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"),
            "{first}"
        );
        assert_ne!(first, second, "each hash has its own salt");
        assert!(hasher
            .verify("correct horse battery", &first)
            .await
            .unwrap());
        assert!(!hasher
            .verify("correct horse batterY", &first)
            .await
            .unwrap());
        assert!(!hasher.verify("anything", "not a hash").await.unwrap());
        assert!(!hasher.verify_none("correct horse battery").await.unwrap());
    }

    #[test]
    fn a_password_has_12_to_128_characters() {
        assert!(check("elevenchars").is_err());
        assert!(check("twelve chars").is_ok());
        assert!(check(&"é".repeat(128)).is_ok());
        assert!(check(&"x".repeat(129)).is_err());
    }
}
