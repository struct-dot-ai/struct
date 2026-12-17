//! Slack's request signing, as Slack documents it and as Struct's hosted service checks it: the
//! `X-Slack-Signature` header is `v0=` and the lowercase hex HMAC-SHA256, keyed by the Slack app's
//! signing secret, of `v0:<X-Slack-Request-Timestamp>:<the request's body>`, and the timestamp must be
//! within five minutes of now, either way.
//!
//! [`verify`] refuses a request when the secret is empty, when either header is missing or empty,
//! when the timestamp isn't an integer, when it is more than [`WINDOW_SECONDS`] from now, or when the
//! signature differs. The signature is compared in constant time. It never logs the secret, the
//! body or the signature.

use ring::hmac;

use crate::receivers::Secret;

/// How far a request's timestamp may be from now, in seconds, either way.
pub const WINDOW_SECONDS: i64 = 60 * 5;
/// The header that carries the signature.
pub const SIGNATURE_HEADER: &str = "X-Slack-Signature";
/// The header that carries the timestamp the signature covers.
pub const TIMESTAMP_HEADER: &str = "X-Slack-Request-Timestamp";

/// Why a request was refused, for the log line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    NoSecret,
    MissingHeaders,
    BadTimestamp,
    OutsideWindow,
    Mismatch,
}

impl Refusal {
    /// What the log says.
    pub fn describe(self) -> &'static str {
        match self {
            Refusal::NoSecret => "Slack signing secret is not configured",
            Refusal::MissingHeaders => "Missing Slack signature headers",
            Refusal::BadTimestamp => "Invalid Slack request timestamp",
            Refusal::OutsideWindow => "Slack request timestamp outside allowed window",
            Refusal::Mismatch => "Slack signature verification failed",
        }
    }
}

/// The signature Slack sends for `body` at `timestamp`: `v0=` and the lowercase hex HMAC-SHA256.
pub fn signature(secret: &Secret, timestamp: &str, body: &[u8]) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.expose().as_bytes());
    let mut context = hmac::Context::with_key(&key);
    context.update(b"v0:");
    context.update(timestamp.as_bytes());
    context.update(b":");
    context.update(body);
    let tag = context.sign();
    let mut text = String::with_capacity(3 + 64);
    text.push_str("v0=");
    for byte in tag.as_ref() {
        text.push(char::from(HEX[usize::from(byte >> 4)]));
        text.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    text
}

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Whether `body` was signed with `secret`, given the two headers as sent (`None` when absent)
/// and the time now in seconds since the epoch.
pub fn verify(
    signature_header: Option<&str>,
    timestamp_header: Option<&str>,
    body: &[u8],
    secret: &Secret,
    now: f64,
) -> Result<(), Refusal> {
    if secret.is_empty() {
        return Err(Refusal::NoSecret);
    }
    let (Some(given), Some(timestamp)) = (
        signature_header.filter(|value| !value.is_empty()),
        timestamp_header.filter(|value| !value.is_empty()),
    ) else {
        return Err(Refusal::MissingHeaders);
    };
    let Some(request_time) = integer(timestamp) else {
        return Err(Refusal::BadTimestamp);
    };
    if (now - request_time as f64).abs() > WINDOW_SECONDS as f64 {
        return Err(Refusal::OutsideWindow);
    }
    let Some(tag) = lowercase_hex_tag(given) else {
        return Err(Refusal::Mismatch);
    };
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.expose().as_bytes());
    let mut message = Vec::with_capacity(4 + timestamp.len() + body.len());
    message.extend_from_slice(b"v0:");
    message.extend_from_slice(timestamp.as_bytes());
    message.push(b':');
    message.extend_from_slice(body);
    hmac::verify(&key, &message, &tag).map_err(|_| Refusal::Mismatch)
}

/// The tag a signature names, only when it is written as [`signature`] writes one: `v0=` and 64
/// lowercase hex digits. Anything else can't equal the expected signature.
fn lowercase_hex_tag(given: &str) -> Option<Vec<u8>> {
    let digits = given.strip_prefix("v0=")?.as_bytes();
    if digits.len() != 64 {
        return None;
    }
    let digit = |byte: u8| HEX.iter().position(|hex| *hex == byte).map(|at| at as u8);
    digits
        .chunks(2)
        .map(|pair| Some(digit(pair[0])? << 4 | digit(pair[1])?))
        .collect()
}

/// The timestamp as an integer, read as Python's `int` reads text: surrounding whitespace, an
/// optional sign, and decimal digits with single underscores between them.
fn integer(text: &str) -> Option<i128> {
    let text = text.trim();
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    if digits.is_empty()
        || digits.starts_with('_')
        || digits.ends_with('_')
        || digits.contains("__")
    {
        return None;
    }
    let mut value: i128 = 0;
    for byte in digits.bytes() {
        match byte {
            b'_' => continue,
            b'0'..=b'9' => {
                value = value
                    .saturating_mul(10)
                    .saturating_add(i128::from(byte - b'0'));
            }
            _ => return None,
        }
    }
    Some(if negative { -value } else { value })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "8f742231b10e8888abcd99yyyzzz85a5";
    const BODY: &[u8] = b"token=xyzz0WbapA4vBCDEFasx0q6G&team_id=T1DC2JH3J&team_domain=testteamnow&channel_id=G8PSS9T3V&channel_name=foobar&user_id=U2CERLKJA&user_name=roadrunner&command=%2Fwebhook-collect&text=&response_url=https%3A%2F%2Fhooks.slack.com%2Fcommands%2FT1DC2JH3J%2F397700885554%2F96rGlfmibIGlgcZRskXaIFfN&trigger_id=398738663015.47445629121.803a0bc887a14d10d2c447fce8b6703c";
    const AT: &str = "1531420618";

    fn secret() -> Secret {
        Secret::new(SECRET)
    }

    #[test]
    fn slacks_documented_example_signs_as_slack_says() {
        assert_eq!(
            signature(&secret(), AT, BODY),
            "v0=a2114d57b48eac39b9ad189dd8316235a7b4a8d21a10bd27519666489c69b503"
        );
    }

    #[test]
    fn a_request_signed_with_the_secret_within_five_minutes_either_way_is_taken() {
        let signed = signature(&secret(), AT, BODY);
        let at = 1_531_420_618.0;
        for now in [at, at + 300.0, at - 300.0] {
            assert_eq!(
                verify(Some(&signed), Some(AT), BODY, &secret(), now),
                Ok(()),
                "{now}"
            );
        }
        for now in [at + 300.001, at - 300.001, at + 301.0] {
            assert_eq!(
                verify(Some(&signed), Some(AT), BODY, &secret(), now),
                Err(Refusal::OutsideWindow),
                "{now}"
            );
        }
    }

    #[test]
    fn missing_or_wrong_parts_are_refused_for_what_they_are() {
        let signed = signature(&secret(), AT, BODY);
        let now = 1_531_420_618.0;
        let refused = |sig: Option<&str>, ts: Option<&str>, body: &[u8], key: &str| {
            verify(sig, ts, body, &Secret::new(key), now)
        };
        assert_eq!(
            refused(Some(&signed), Some(AT), BODY, ""),
            Err(Refusal::NoSecret)
        );
        assert_eq!(
            refused(None, Some(AT), BODY, SECRET),
            Err(Refusal::MissingHeaders)
        );
        assert_eq!(
            refused(Some(""), Some(AT), BODY, SECRET),
            Err(Refusal::MissingHeaders)
        );
        assert_eq!(
            refused(Some(&signed), None, BODY, SECRET),
            Err(Refusal::MissingHeaders)
        );
        assert_eq!(
            refused(Some(&signed), Some("soon"), BODY, SECRET),
            Err(Refusal::BadTimestamp)
        );
        assert_eq!(
            refused(Some(&signed), Some("1.5"), BODY, SECRET),
            Err(Refusal::BadTimestamp)
        );
        assert_eq!(
            refused(Some(&signed), Some(AT), b"other", SECRET),
            Err(Refusal::Mismatch)
        );
        assert_eq!(
            refused(Some(&signed), Some(AT), BODY, "another"),
            Err(Refusal::Mismatch)
        );
        assert_eq!(
            refused(Some(&signed.to_uppercase()), Some(AT), BODY, SECRET),
            Err(Refusal::Mismatch)
        );
        assert_eq!(
            refused(Some(&signed[3..]), Some(AT), BODY, SECRET),
            Err(Refusal::Mismatch)
        );
        assert_eq!(
            refused(Some(&format!("{signed}0")), Some(AT), BODY, SECRET),
            Err(Refusal::Mismatch)
        );
    }

    #[test]
    fn the_timestamp_reads_as_pythons_int_and_is_signed_as_sent() {
        assert_eq!(integer(" 1531420618\n"), Some(1_531_420_618));
        assert_eq!(integer("+1_531_420_618"), Some(1_531_420_618));
        assert_eq!(integer("-5"), Some(-5));
        for bad in ["", "_1", "1_", "1__0", "0x10", "1e3", "+", "1 2"] {
            assert_eq!(integer(bad), None, "{bad:?}");
        }
        let spaced = " 1531420618";
        let signed = signature(&secret(), spaced, BODY);
        assert_eq!(
            verify(
                Some(&signed),
                Some(spaced),
                BODY,
                &secret(),
                1_531_420_618.0
            ),
            Ok(())
        );
        assert_eq!(
            verify(Some(&signed), Some(AT), BODY, &secret(), 1_531_420_618.0),
            Err(Refusal::Mismatch)
        );
    }
}
