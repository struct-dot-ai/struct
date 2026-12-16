//! Signed API keys: `sk-v1.<installation>.<key id>.<nonce>.<tag>`.
//!
//! Legacy signed ingest keys use `pk-v2.` instead. The prefix is part of the authenticated text.
//!
//! - `installation`: 1 to 64 of `A-Z a-z 0-9 _ -`. This server writes its installation id there.
//! - `key id`: 1 to 8 of `a-z 0-9`, naming the signing secret, so a new secret can be added beside
//!   an old one.
//! - `nonce`: 32 random bytes, base64url without padding (43 characters).
//! - `tag`: the HMAC-SHA256, keyed with the key id's secret, of everything before the last dot: 32
//!   bytes, base64url without padding.
//!
//! Base64url text must be the canonical spelling of its bytes (the last character's unused bits are
//! zero), so one key has exactly one spelling. The tag only filters out keys this installation did
//! not make, with no store read; a key is accepted only if its hash is stored too.

use std::collections::BTreeMap;
use std::fmt;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ring::hmac;

use super::keys::random_bytes;

pub const SIGNED_PREFIX: &str = "pk-v2.";
pub const SIGNED_API_PREFIX: &str = "sk-v1.";

/// A signing secret: its key id and 32 secret bytes. Its `Debug` never shows the bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct SigningSecret {
    pub key_id: String,
    pub secret: [u8; 32],
}

impl fmt::Debug for SigningSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SigningSecret")
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

impl SigningSecret {
    /// A new secret for `key_id`, from the system's random generator.
    pub fn generate(key_id: &str) -> Result<Self, String> {
        if !is_key_id(key_id) {
            return Err("a signing key id is 1 to 8 lowercase letters or digits".into());
        }
        Ok(Self {
            key_id: key_id.to_owned(),
            secret: random_bytes(),
        })
    }

    /// A secret from its key id and its base64url text, as an operator configures one.
    pub fn from_text(key_id: &str, text: &str) -> Result<Self, String> {
        if !is_key_id(key_id) {
            return Err("a signing key id is 1 to 8 lowercase letters or digits".into());
        }
        let bytes = decode_32(text.trim())
            .ok_or("a signing secret is 32 bytes, base64url without padding")?;
        Ok(Self {
            key_id: key_id.to_owned(),
            secret: bytes,
        })
    }

    /// The secret as base64url text.
    pub fn to_text(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.secret)
    }

    fn hmac_key(&self) -> hmac::Key {
        hmac::Key::new(hmac::HMAC_SHA256, &self.secret)
    }

    fn tag(&self, signed_text: &str) -> [u8; 32] {
        let tag = hmac::sign(&self.hmac_key(), signed_text.as_bytes());
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(tag.as_ref());
        bytes
    }

    /// A signed ingest key for `installation`. `nonce` is for test vectors only.
    pub fn mint(&self, installation: &str, nonce: Option<[u8; 32]>) -> Result<String, String> {
        self.mint_with_prefix(SIGNED_PREFIX, installation, nonce)
    }

    /// A signed API key for `installation`. `nonce` is for test vectors only.
    pub fn mint_api(&self, installation: &str, nonce: Option<[u8; 32]>) -> Result<String, String> {
        self.mint_with_prefix(SIGNED_API_PREFIX, installation, nonce)
    }

    fn mint_with_prefix(
        &self,
        prefix: &str,
        installation: &str,
        nonce: Option<[u8; 32]>,
    ) -> Result<String, String> {
        if !is_installation(installation) {
            return Err("an installation id is 1 to 64 letters, digits, '_' or '-'".into());
        }
        let nonce = URL_SAFE_NO_PAD.encode(nonce.unwrap_or_else(random_bytes));
        let signed_text = format!("{prefix}{installation}.{}.{nonce}", self.key_id);
        let tag = URL_SAFE_NO_PAD.encode(self.tag(&signed_text));
        Ok(format!("{signed_text}.{tag}"))
    }
}

/// The secrets a key may be signed with, by key id: the one new keys are signed with, and any
/// kept to verify keys signed before a rotation.
#[derive(Clone, Debug, Default)]
pub struct Verifier {
    secrets: BTreeMap<String, SigningSecret>,
}

impl Verifier {
    pub fn new(secrets: impl IntoIterator<Item = SigningSecret>) -> Self {
        Self {
            secrets: secrets.into_iter().map(|s| (s.key_id.clone(), s)).collect(),
        }
    }

    /// The parts of `key` if it is a signed ingest key whose tag one of these secrets made.
    pub fn verify<'a>(&self, key: &'a str) -> Option<ParsedKey<'a>> {
        self.verify_tag(parse(key)?)
    }

    /// The parts of `key` if it is a signed API key whose tag one of these secrets made.
    pub fn verify_api<'a>(&self, key: &'a str) -> Option<ParsedKey<'a>> {
        self.verify_tag(parse_api(key)?)
    }

    fn verify_tag<'a>(&self, parsed: ParsedKey<'a>) -> Option<ParsedKey<'a>> {
        let secret = self.secrets.get(parsed.key_id)?;
        // Compared in constant time.
        hmac::verify(
            &secret.hmac_key(),
            parsed.signed_text.as_bytes(),
            &parsed.tag,
        )
        .ok()?;
        Some(parsed)
    }
}

/// The parts of a key in the signed format. Parsing proves nothing about who made it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedKey<'a> {
    pub installation: &'a str,
    pub key_id: &'a str,
    pub nonce: &'a str,
    pub tag: [u8; 32],
    /// Everything before the last dot: what the tag covers.
    pub signed_text: &'a str,
}

/// Split a signed ingest key into its parts, or `None` if it has another shape.
pub fn parse(key: &str) -> Option<ParsedKey<'_>> {
    parse_with_prefix(key, SIGNED_PREFIX)
}

/// Split a signed API key into its parts, or `None` if it has another shape.
pub fn parse_api(key: &str) -> Option<ParsedKey<'_>> {
    parse_with_prefix(key, SIGNED_API_PREFIX)
}

fn parse_with_prefix<'a>(key: &'a str, prefix: &str) -> Option<ParsedKey<'a>> {
    let mut parts = key.strip_prefix(prefix)?.split('.');
    let (Some(installation), Some(key_id), Some(nonce), Some(tag_text), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return None;
    };
    if !(is_installation(installation) && is_key_id(key_id)) {
        return None;
    }
    decode_32(nonce)?;
    let tag = decode_32(tag_text)?;
    Some(ParsedKey {
        installation,
        key_id,
        nonce,
        tag,
        signed_text: &key[..key.rfind('.')?],
    })
}

/// 43 characters of canonical base64url without padding, as 32 bytes.
fn decode_32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 43
        || !text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(text).ok()?;
    let bytes: [u8; 32] = bytes.try_into().ok()?;
    // One spelling per value: the last character's two unused bits must be zero.
    (URL_SAFE_NO_PAD.encode(bytes) == text).then_some(bytes)
}

pub fn is_installation(text: &str) -> bool {
    (1..=64).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn is_key_id(text: &str) -> bool {
    (1..=8).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    // The vector the existing SDKs, ingest and server share: secret bytes 0x00..=0x1f for key
    // id k1, nonce bytes 0x20..=0x3f.
    const VECTOR_KEY: &str = "pk-v2.t_demo123.k1.ICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj8.UR4PW8RH4Ue0e64RgngSor8CG-iIt3nzMyB7zNk6Ol0";
    const API_VECTOR_KEY: &str = "sk-v1.t_demo123.k1.ICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj8.hha7aRkVrxhpz4hF0Vl4x4GlEeixWrGj9eDfZrlEKB8";

    fn vector_secret() -> SigningSecret {
        SigningSecret {
            key_id: "k1".into(),
            secret: std::array::from_fn(|i| i as u8),
        }
    }

    fn vector_nonce() -> [u8; 32] {
        std::array::from_fn(|i| (i + 32) as u8)
    }

    #[test]
    fn mints_the_shared_test_vector_byte_for_byte() {
        assert_eq!(
            vector_secret()
                .mint("t_demo123", Some(vector_nonce()))
                .unwrap(),
            VECTOR_KEY
        );
        assert_eq!(
            vector_secret().to_text(),
            "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8"
        );
    }

    #[test]
    fn signed_api_keys_authenticate_their_own_scheme_and_survive_rotation() {
        let key = vector_secret()
            .mint_api("t_demo123", Some(vector_nonce()))
            .unwrap();
        assert_eq!(key, API_VECTOR_KEY);
        let other = SigningSecret::generate("k2").unwrap();
        let verifier = Verifier::new([vector_secret(), other.clone()]);
        let parsed = verifier.verify_api(&key).unwrap();
        assert_eq!((parsed.installation, parsed.key_id), ("t_demo123", "k1"));
        assert_eq!(super::super::keys::display_prefix(&key), "sk-v1.ICEi");
        assert!(verifier.verify(&key).is_none());
        assert!(verifier.verify_api(VECTOR_KEY).is_none());
        assert!(verifier
            .verify(&key.replacen("sk-v1", "pk-v2", 1))
            .is_none());
        assert!(verifier
            .verify_api(&VECTOR_KEY.replacen("pk-v2", "sk-v1", 1))
            .is_none());
        assert!(verifier
            .verify_api(&other.mint_api("local", None).unwrap())
            .is_some());
        assert!(Verifier::new([other]).verify_api(&key).is_none());
        assert!(Verifier::default().verify_api(&key).is_none());
    }

    #[test]
    fn verifies_only_a_tag_its_own_secrets_made() {
        let verifier = Verifier::new([vector_secret()]);
        let parsed = verifier.verify(VECTOR_KEY).expect("the vector verifies");
        assert_eq!((parsed.installation, parsed.key_id), ("t_demo123", "k1"));
        let other = SigningSecret {
            key_id: "k1".into(),
            secret: [42; 32],
        };
        assert!(Verifier::new([other]).verify(VECTOR_KEY).is_none());
        assert!(Verifier::new([]).verify(VECTOR_KEY).is_none());
        let mut forged = VECTOR_KEY.to_owned();
        forged.replace_range(forged.len() - 1.., "1");
        assert!(verifier.verify(&forged).is_none());
    }

    #[test]
    fn refuses_every_other_shape() {
        let verifier = Verifier::new([vector_secret()]);
        for key in [
            VECTOR_KEY.replacen("pk-v2", "pk-v3", 1),
            VECTOR_KEY.replacen(".k1.", ".K1.", 1),
            VECTOR_KEY.replacen(".k1.", ".keyidtoolong.", 1),
            VECTOR_KEY.replacen("t_demo123", "t demo", 1),
            format!("{VECTOR_KEY}.x"),
            "pk-ICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj8".into(),
            // The same nonce bytes, spelled with the last character's unused bits set.
            VECTOR_KEY.replacen("Pj8.", "Pj9.", 1),
        ] {
            assert!(verifier.verify(&key).is_none(), "{key}");
        }
    }

    #[test]
    fn a_minted_key_verifies_and_shows_its_nonce_in_lists() {
        let secret = SigningSecret::generate("k1").unwrap();
        let key = secret.mint("local", None).unwrap();
        let parsed = Verifier::new([secret]).verify(&key).unwrap();
        assert_eq!(
            super::super::keys::display_prefix(&key),
            format!("pk-v2.{}", &parsed.nonce[..4])
        );
        assert!(SigningSecret::generate("K1").is_err());
        assert!(SigningSecret::from_text("k2", "short").is_err());
    }

    #[test]
    fn debug_never_shows_the_secret() {
        let text = format!("{:?}", vector_secret());
        assert!(text.contains("k1") && !text.contains("secret: ["), "{text}");
    }
}
