//! Sealing and opening secrets, and reading the key: what opens, what does not, and that nothing
//! prints a value or the key.

use std::path::PathBuf;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use struct_credentials::{
    Credentials, KeyError, SecretError, MAX_LABEL_BYTES, MAX_SECRET_BYTES, PREFIX,
};

/// Bytes 0 to 31, as a key file holds them.
const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
/// Bytes 32 to 63.
const OTHER_KEY: &str = "ICEiIyQlJicoKSorLC0uLzAxMjM0NTY3ODk6Ozw9Pj8=";
const HEADERS: &str = r#"{"Authorization":"Bearer not-a-real-token","X-Team":"payments"}"#;
/// `HEADERS` sealed with `KEY` for `mon-1` as `synthetic.headers` by the first version of this
/// form: what is stored keeps opening.
const KNOWN: &str = "sv1.ocFABX-HdSTZnJtPXXaHpkPa3kxB9MYoMQ5ljed9U8f-qAHGi4d0Fk2qiLHzXtWt2csIGIzNn4sZHZ3LC2GIVXJp-iqrTSAaskKIP2OwqYGgNIeaiLOb8xLuBQ";

fn credentials(key: &str) -> Credentials {
    Credentials::from_key_text(key).expect("a usable key")
}

/// A directory of one test's own, made fresh for it and removed when the test ends, even when it
/// fails: never one that was there before.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let pid = std::process::id();
        (0u32..)
            .find_map(|attempt| {
                let dir =
                    std::env::temp_dir().join(format!("struct-credentials-{name}-{pid}-{attempt}"));
                match std::fs::create_dir(&dir) {
                    Ok(()) => Some(Scratch(dir)),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
                    Err(error) => panic!("no scratch directory: {error}"),
                }
            })
            .unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The context the documented form binds: the label, version 1, then the purpose and the record
/// ID, each after its length in four big-endian bytes.
fn documented_context(purpose: &str, record_id: &str) -> Vec<u8> {
    let mut context = b"struct-credentials\0".to_vec();
    context.push(1);
    for label in [purpose, record_id] {
        context.extend_from_slice(&(label.len() as u32).to_be_bytes());
        context.extend_from_slice(label.as_bytes());
    }
    context
}

#[test]
fn a_sealed_secret_opens_for_its_purpose_and_record_only() {
    let credentials = credentials(KEY);
    let sealed = credentials
        .seal("synthetic.headers", "mon-1", HEADERS)
        .unwrap();
    assert!(sealed.starts_with(PREFIX), "{sealed}");
    let opened = credentials
        .open("synthetic.headers", "mon-1", &sealed)
        .unwrap();
    assert_eq!(opened.expose(), HEADERS);
    for (purpose, record_id) in [
        ("synthetic.headers", "mon-2"),
        ("scrape.credentials", "mon-1"),
        // The same bytes split differently: the lengths tell them apart.
        ("synthetic.header", "smon-1"),
        ("synthetic.headersmon-", "1"),
    ] {
        assert_eq!(
            credentials.open(purpose, record_id, &sealed).unwrap_err(),
            SecretError::DoesNotOpen,
            "{purpose} {record_id}"
        );
    }
}

#[test]
fn every_seal_is_fresh_and_shows_nothing_of_the_value() {
    let credentials = credentials(KEY);
    let first = credentials
        .seal("scrape.credentials", "e1", HEADERS)
        .unwrap();
    let second = credentials
        .seal("scrape.credentials", "e1", HEADERS)
        .unwrap();
    assert_ne!(first, second, "a fresh nonce for every seal");
    for sealed in [&first, &second] {
        assert!(!sealed.contains("not-a-real-token"));
        assert!(!sealed.contains(&STANDARD.encode(HEADERS)[..16]));
        assert!(!sealed.contains(&URL_SAFE_NO_PAD.encode(HEADERS)[..16]));
        assert!(sealed.is_ascii() && !sealed.contains(char::is_whitespace));
    }
}

#[test]
fn the_stored_text_is_the_documented_form_and_what_was_stored_keeps_opening() {
    // The nonce, then the ciphertext and its tag, opened with AES-256-GCM over the documented
    // context, without this crate.
    let stored = URL_SAFE_NO_PAD
        .decode(KNOWN.strip_prefix(PREFIX).unwrap())
        .unwrap();
    assert_eq!(stored.len(), 12 + HEADERS.len() + 16);
    let (nonce, sealed) = stored.split_at(12);
    let key =
        LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &STANDARD.decode(KEY).unwrap()).unwrap());
    let mut sealed = sealed.to_vec();
    let opened = key
        .open_in_place(
            Nonce::try_assume_unique_for_key(nonce).unwrap(),
            Aad::from(documented_context("synthetic.headers", "mon-1")),
            &mut sealed,
        )
        .unwrap();
    assert_eq!(opened, HEADERS.as_bytes());
    // And through the crate, as a later version reads what an earlier one stored.
    let opened = credentials(KEY)
        .open("synthetic.headers", "mon-1", KNOWN)
        .unwrap();
    assert_eq!(opened.expose(), HEADERS);
}

#[test]
fn another_key_does_not_open_it() {
    let sealed = credentials(KEY)
        .seal("synthetic.headers", "mon-1", HEADERS)
        .unwrap();
    assert_eq!(
        credentials(OTHER_KEY)
            .open("synthetic.headers", "mon-1", &sealed)
            .unwrap_err(),
        SecretError::DoesNotOpen
    );
}

#[test]
fn a_changed_or_malformed_value_does_not_open() {
    let credentials = credentials(KEY);
    let open = |text: &str| {
        credentials
            .open("synthetic.headers", "mon-1", text)
            .map(|secret| secret.expose().to_owned())
    };
    let stored = URL_SAFE_NO_PAD
        .decode(KNOWN.strip_prefix(PREFIX).unwrap())
        .unwrap();
    let text = |bytes: &[u8]| format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes));
    // Any changed byte: the nonce, the ciphertext or the tag.
    for at in 0..stored.len() {
        let mut changed = stored.clone();
        changed[at] ^= 0x01;
        assert_eq!(open(&text(&changed)), Err(SecretError::DoesNotOpen), "{at}");
    }
    // Cut short, or longer.
    assert_eq!(
        open(&text(&stored[..stored.len() - 1])),
        Err(SecretError::DoesNotOpen)
    );
    let mut longer = stored.clone();
    longer.push(0);
    assert_eq!(open(&text(&longer)), Err(SecretError::DoesNotOpen));
    // Too short to hold a nonce, a tag and one byte.
    assert_eq!(open(&text(&stored[..28])), Err(SecretError::Malformed));
    let body = KNOWN.strip_prefix(PREFIX).unwrap();
    for malformed in [
        String::new(),
        PREFIX.to_string(),
        body.to_string(),
        format!("sv2.{body}"),
        format!("SV1.{body}"),
        format!(" {KNOWN}"),
        format!("{KNOWN}\n"),
        format!("{KNOWN}="),
        format!("{PREFIX}{}", STANDARD.encode(&stored)),
        format!("{PREFIX}{}", "A".repeat(6 * 1024 * 1024)),
        HEADERS.to_string(),
    ] {
        assert_eq!(
            open(&malformed),
            Err(SecretError::Malformed),
            "{}",
            &malformed[..malformed.len().min(40)]
        );
    }
}

#[test]
fn without_a_key_nothing_is_sealed_or_opened() {
    let unconfigured = Credentials::default();
    assert!(!unconfigured.is_configured());
    assert!(credentials(KEY).is_configured());
    assert_eq!(
        unconfigured.seal("synthetic.headers", "mon-1", HEADERS),
        Err(SecretError::Unconfigured)
    );
    assert_eq!(
        unconfigured
            .open("synthetic.headers", "mon-1", KNOWN)
            .unwrap_err(),
        SecretError::Unconfigured
    );
    assert_eq!(
        format!("{unconfigured:?}"),
        "Credentials { configured: false }"
    );
}

#[test]
fn an_empty_or_oversized_secret_is_refused() {
    let credentials = credentials(KEY);
    assert_eq!(
        credentials.seal("synthetic.headers", "mon-1", ""),
        Err(SecretError::Empty)
    );
    // The largest secret a default-sized request can carry seals and opens.
    let largest = "\\".repeat(MAX_SECRET_BYTES);
    let sealed = credentials
        .seal("synthetic.headers", "mon-1", &largest)
        .unwrap();
    assert_eq!(
        credentials
            .open("synthetic.headers", "mon-1", &sealed)
            .unwrap()
            .expose()
            .len(),
        MAX_SECRET_BYTES
    );
    assert_eq!(
        credentials.seal("synthetic.headers", "mon-1", &format!("{largest}x")),
        Err(SecretError::TooLong)
    );
}

#[test]
fn a_purpose_or_record_id_that_cant_be_bound_is_refused() {
    let credentials = credentials(KEY);
    let longest = "r".repeat(MAX_LABEL_BYTES);
    let sealed = credentials.seal("p", &longest, "v").unwrap();
    assert_eq!(
        credentials.open("p", &longest, &sealed).unwrap().expose(),
        "v"
    );
    let too_long = "r".repeat(MAX_LABEL_BYTES + 1);
    for (purpose, record_id) in [
        ("", "mon-1"),
        ("synthetic.headers", ""),
        ("synthetic headers", "mon-1"),
        ("synthetic.headers", "mon\n1"),
        ("synthétique", "mon-1"),
        (too_long.as_str(), "mon-1"),
        ("synthetic.headers", too_long.as_str()),
    ] {
        assert_eq!(
            credentials.seal(purpose, record_id, HEADERS),
            Err(SecretError::Context)
        );
        assert_eq!(
            credentials.open(purpose, record_id, KNOWN).unwrap_err(),
            SecretError::Context
        );
    }
}

#[test]
fn nothing_prints_a_secret_or_the_key() {
    let credentials = credentials(KEY);
    let shown = format!("{credentials:?}");
    assert_eq!(shown, "Credentials { configured: true }");
    let opened = credentials
        .open("synthetic.headers", "mon-1", KNOWN)
        .unwrap();
    assert_eq!(format!("{opened:?}"), "[redacted]");
    for error in [
        SecretError::Unconfigured,
        SecretError::Empty,
        SecretError::TooLong,
        SecretError::Context,
        SecretError::Malformed,
        SecretError::DoesNotOpen,
        SecretError::Random,
    ] {
        let text = format!("{error} {error:?} {}", error.kind());
        assert!(
            !text.contains("mon-1") && !text.contains("synthetic"),
            "{text}"
        );
    }
}

#[test]
fn the_key_file_holds_standard_base64_of_32_bytes() {
    let scratch = Scratch::new("key-files");
    let dir = scratch.0.clone();
    let file = |name: &str, contents: &[u8]| {
        let path = dir.join(name);
        std::fs::write(&path, contents).unwrap();
        path
    };
    // As `head -c 32 /dev/urandom | base64` writes it, and with white space around it.
    for (name, contents) in [
        ("newline", format!("{KEY}\n")),
        ("spaced", format!(" \t{KEY}\r\n\n")),
    ] {
        let read = Credentials::from_key_file(&file(name, contents.as_bytes())).unwrap();
        assert_eq!(
            read.open("synthetic.headers", "mon-1", KNOWN)
                .unwrap()
                .expose(),
            HEADERS
        );
    }
    let all_ones = STANDARD.encode([0xff_u8; 32]);
    assert!(all_ones.contains('/'));
    let refused: Vec<(&str, Vec<u8>)> = vec![
        ("empty", Vec::new()),
        ("short", STANDARD.encode([7_u8; 31]).into_bytes()),
        ("long", STANDARD.encode([7_u8; 33]).into_bytes()),
        ("unpadded", KEY.trim_end_matches('=').as_bytes().to_vec()),
        ("url-safe", all_ones.replace('/', "_").into_bytes()),
        ("two-lines", format!("{KEY}\n{OTHER_KEY}\n").into_bytes()),
        (
            "wrapped",
            format!("{}\n{}", &KEY[..20], &KEY[20..]).into_bytes(),
        ),
        ("hex", "00".repeat(32).into_bytes()),
        ("bad-suffix", format!("{KEY}!").into_bytes()),
        ("not-text", vec![0xff, 0xfe, 0x00, 0x41]),
        ("large", "A".repeat(2000).into_bytes()),
    ];
    for (name, contents) in refused {
        let error = Credentials::from_key_file(&file(name, &contents)).unwrap_err();
        assert_eq!(error, KeyError::NotAKey, "{name}");
    }
    assert_eq!(
        Credentials::from_key_file(&dir.join("missing")).unwrap_err(),
        KeyError::Unreadable
    );
    assert_eq!(
        Credentials::from_key_file(&dir).unwrap_err(),
        KeyError::Unreadable
    );
    // The text names neither the file nor what it holds.
    for error in [KeyError::Unreadable, KeyError::NotAKey] {
        let text = format!("{error} {error:?}");
        assert!(!text.contains(KEY) && !text.contains("key-files"), "{text}");
    }
}

#[test]
fn the_same_key_file_read_again_opens_what_was_sealed_before() {
    // What a restart does: a new reading of the same file.
    let scratch = Scratch::new("restart");
    let dir = scratch.0.clone();
    let path = dir.join("key");
    std::fs::write(&path, format!("{OTHER_KEY}\n")).unwrap();
    let sealed = Credentials::from_key_file(&path)
        .unwrap()
        .seal("scrape.credentials", "endpoint-7", r#"{"token":"t"}"#)
        .unwrap();
    let again = Credentials::from_key_file(&path).unwrap();
    assert_eq!(
        again
            .open("scrape.credentials", "endpoint-7", &sealed)
            .unwrap()
            .expose(),
        r#"{"token":"t"}"#
    );
    // A clone shares the key.
    let cloned = again.clone();
    assert!(cloned
        .open("scrape.credentials", "endpoint-7", &sealed)
        .is_ok());
}
