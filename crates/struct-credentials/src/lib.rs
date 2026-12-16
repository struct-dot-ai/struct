//! Secrets Struct stores for a feature, such as a check's request headers or a scrape's sign-in,
//! sealed with a key the operator gives Struct and keeps.
//!
//! - **The key.** 32 random bytes, as standard base64 in a file the operator mounts. Without one,
//!   [`Credentials`] is unconfigured: nothing can be sealed or opened, and nothing is stored in a
//!   secret's place. Struct has no key of its own to fall back on.
//! - **Sealing.** AES-256-GCM, with a fresh random nonce for every value. A value is bound to its
//!   purpose (what it is, such as `synthetic.headers`) and the ID of the record it belongs to, each
//!   framed with its length: a sealed value copied to another record, or read as another purpose,
//!   does not open.
//! - **What is stored.** One line of text: [`PREFIX`], then the nonce, the ciphertext and its tag
//!   in URL-safe base64 without padding. The prefix carries the form's version.
//! - **Opening.** A [`Secret`], which prints as `[redacted]` and is wiped from memory when dropped.
//!   Every failure is a [`SecretError`], whose text is fixed: it never holds the value, the stored
//!   text, the purpose or the record ID.

use std::fmt;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN};
use ring::rand::{SecureRandom, SystemRandom};
use zeroize::Zeroizing;

/// What a sealed value's text starts with: `sv` and its form's version.
pub const PREFIX: &str = "sv1.";
/// The form's version, as the authenticated context carries it.
const VERSION: u8 = 1;
/// The longest secret that can be sealed: 4 MiB, the API's default request body limit, so any
/// value one request can carry fits.
pub const MAX_SECRET_BYTES: usize = 4 * 1024 * 1024;
/// The longest purpose and record ID, in bytes.
pub const MAX_LABEL_BYTES: usize = 255;
/// The key's length: AES-256.
pub const KEY_BYTES: usize = 32;
/// The AES-GCM tag's length.
const TAG_LEN: usize = 16;
/// What the context starts with, before the version and the two labels.
const CONTEXT: &[u8] = b"struct-credentials\0";
/// A key file holds 44 characters and a line end; a file this long is not a key.
const MAX_KEY_FILE_BYTES: u64 = 1024;

/// The key secrets are sealed with, or none. Cloning shares the key.
#[derive(Clone, Default)]
pub struct Credentials {
    key: Option<Arc<LessSafeKey>>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("configured", &self.is_configured())
            .finish()
    }
}

/// Why a key file can't be used. The text names neither the file nor anything in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyError {
    /// The file is missing, can't be read, or is not a regular file.
    Unreadable,
    /// It does not hold standard base64 of exactly 32 bytes.
    NotAKey,
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            KeyError::Unreadable => "names no file that can be read",
            KeyError::NotAKey => {
                "names a file that does not hold a key: standard base64 of 32 random bytes"
            }
        })
    }
}

impl std::error::Error for KeyError {}

/// Why a secret could not be sealed or opened. The text is fixed for each kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretError {
    /// No key is configured.
    Unconfigured,
    /// An empty value: there is no secret to seal.
    Empty,
    /// Longer than [`MAX_SECRET_BYTES`].
    TooLong,
    /// A purpose or record ID that is empty, longer than [`MAX_LABEL_BYTES`], or not printable
    /// ASCII without spaces.
    Context,
    /// Stored text that is not a sealed value of this form.
    Malformed,
    /// A sealed value that does not open: another key sealed it, for another purpose or record,
    /// or it was changed.
    DoesNotOpen,
    /// The system's random number generator failed.
    Random,
}

impl SecretError {
    /// A stable word for the kind.
    pub fn kind(&self) -> &'static str {
        match self {
            SecretError::Unconfigured => "unconfigured",
            SecretError::Empty => "empty",
            SecretError::TooLong => "too_long",
            SecretError::Context => "context",
            SecretError::Malformed => "malformed",
            SecretError::DoesNotOpen => "does_not_open",
            SecretError::Random => "random",
        }
    }
}

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SecretError::Unconfigured => "no key to seal or open secrets with is configured",
            SecretError::Empty => "there is no secret to seal",
            SecretError::TooLong => "the secret is longer than Struct seals",
            SecretError::Context => "the secret's purpose or record ID can't be used",
            SecretError::Malformed => "the stored value is not a sealed secret",
            SecretError::DoesNotOpen => {
                "the sealed secret does not open: another key sealed it, for another record, or it \
                 was changed"
            }
            SecretError::Random => "the system's random number generator failed",
        })
    }
}

impl std::error::Error for SecretError {}

/// An opened secret: it prints as `[redacted]`, is never serialized, and is wiped from memory when
/// dropped.
#[derive(Clone)]
pub struct Secret(Zeroizing<String>);

impl Secret {
    /// The value, for the one place that uses it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl Credentials {
    /// The key in the file at `path`: standard base64 of 32 bytes, with any white space around it.
    pub fn from_key_file(path: &Path) -> Result<Credentials, KeyError> {
        // Looked at before it is opened: opening a pipe would wait for a writer.
        let metadata = std::fs::metadata(path).map_err(|_| KeyError::Unreadable)?;
        if !metadata.is_file() {
            return Err(KeyError::Unreadable);
        }
        if metadata.len() > MAX_KEY_FILE_BYTES {
            return Err(KeyError::NotAKey);
        }
        let file = std::fs::File::open(path).map_err(|_| KeyError::Unreadable)?;
        let mut text = Zeroizing::new(Vec::with_capacity(MAX_KEY_FILE_BYTES as usize + 1));
        file.take(MAX_KEY_FILE_BYTES + 1)
            .read_to_end(&mut text)
            .map_err(|_| KeyError::Unreadable)?;
        if text.len() as u64 > MAX_KEY_FILE_BYTES {
            return Err(KeyError::NotAKey);
        }
        let text = std::str::from_utf8(&text).map_err(|_| KeyError::NotAKey)?;
        Credentials::from_key_text(text)
    }

    /// The key a key file's text holds.
    pub fn from_key_text(text: &str) -> Result<Credentials, KeyError> {
        // Decoded into a buffer that is wiped when dropped, so what the decoder wrote before it
        // found the text is not a key is wiped too.
        let mut decoded = Zeroizing::new(Vec::new());
        STANDARD
            .decode_vec(
                text.trim_matches(|c: char| c.is_ascii_whitespace()),
                &mut decoded,
            )
            .map_err(|_| KeyError::NotAKey)?;
        if decoded.len() != KEY_BYTES {
            return Err(KeyError::NotAKey);
        }
        let key = UnboundKey::new(&AES_256_GCM, &decoded).map_err(|_| KeyError::NotAKey)?;
        Ok(Credentials {
            key: Some(Arc::new(LessSafeKey::new(key))),
        })
    }

    /// Whether a key is configured.
    pub fn is_configured(&self) -> bool {
        self.key.is_some()
    }

    /// `plaintext` sealed for the record `record_id` as `purpose`: the text to store.
    pub fn seal(
        &self,
        purpose: &str,
        record_id: &str,
        plaintext: &str,
    ) -> Result<String, SecretError> {
        let key = self.key.as_deref().ok_or(SecretError::Unconfigured)?;
        let context = context(purpose, record_id)?;
        if plaintext.is_empty() {
            return Err(SecretError::Empty);
        }
        if plaintext.len() > MAX_SECRET_BYTES {
            return Err(SecretError::TooLong);
        }
        let mut nonce = [0u8; NONCE_LEN];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| SecretError::Random)?;
        // Room for the tag, so the plaintext's buffer is never copied elsewhere as it grows.
        let mut sealed = Zeroizing::new(Vec::with_capacity(plaintext.len() + TAG_LEN));
        sealed.extend_from_slice(plaintext.as_bytes());
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(context.as_slice()),
            &mut *sealed,
        )
        .map_err(|_| SecretError::TooLong)?;
        let mut stored = Vec::with_capacity(NONCE_LEN + sealed.len());
        stored.extend_from_slice(&nonce);
        stored.extend_from_slice(&sealed);
        Ok(format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(stored)))
    }

    /// The secret `envelope` holds, if it was sealed with this key for `record_id` as `purpose`.
    pub fn open(
        &self,
        purpose: &str,
        record_id: &str,
        envelope: &str,
    ) -> Result<Secret, SecretError> {
        let key = self.key.as_deref().ok_or(SecretError::Unconfigured)?;
        let context = context(purpose, record_id)?;
        let body = envelope
            .strip_prefix(PREFIX)
            .ok_or(SecretError::Malformed)?;
        if body.len() > encoded_len(NONCE_LEN + MAX_SECRET_BYTES + TAG_LEN) {
            return Err(SecretError::Malformed);
        }
        let stored = URL_SAFE_NO_PAD
            .decode(body)
            .map_err(|_| SecretError::Malformed)?;
        if stored.len() <= NONCE_LEN + TAG_LEN {
            return Err(SecretError::Malformed);
        }
        let (nonce, sealed) = stored.split_at(NONCE_LEN);
        let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| SecretError::Malformed)?;
        let mut sealed = Zeroizing::new(sealed.to_vec());
        let opened = key
            .open_in_place(nonce, Aad::from(context.as_slice()), &mut sealed)
            .map_err(|_| SecretError::DoesNotOpen)?;
        let text = std::str::from_utf8(opened).map_err(|_| SecretError::Malformed)?;
        Ok(Secret(Zeroizing::new(text.to_owned())))
    }
}

/// The authenticated context: [`CONTEXT`], the version, then the purpose and the record ID, each
/// after its length as four big-endian bytes.
fn context(purpose: &str, record_id: &str) -> Result<Vec<u8>, SecretError> {
    let usable = |label: &str| {
        (1..=MAX_LABEL_BYTES).contains(&label.len())
            && label.bytes().all(|byte| byte.is_ascii_graphic())
    };
    if !usable(purpose) || !usable(record_id) {
        return Err(SecretError::Context);
    }
    let mut context = Vec::with_capacity(CONTEXT.len() + 9 + purpose.len() + record_id.len());
    context.extend_from_slice(CONTEXT);
    context.push(VERSION);
    for label in [purpose, record_id] {
        context.extend_from_slice(&(label.len() as u32).to_be_bytes());
        context.extend_from_slice(label.as_bytes());
    }
    Ok(context)
}

/// How long `bytes` bytes are in base64 without padding.
const fn encoded_len(bytes: usize) -> usize {
    (bytes * 4).div_ceil(3)
}
