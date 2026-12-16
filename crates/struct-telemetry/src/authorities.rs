//! Certificate authorities that ClickHouse's TLS certificate is checked against as well as the
//! public ones built into the client: for a ClickHouse over `https://` whose certificate a private
//! authority signed.

use std::fmt;
use std::path::Path;

/// The variable that names a PEM file of them, which the Struct server and its evaluator read; this
/// crate reads no variable itself. A rename also changes the supervisor's mirrored constant and docs.
pub const CA_FILE_VARIABLE: &str = "STRUCT_CLICKHOUSE_CA_FILE";

/// Certificate authorities trusted for ClickHouse's certificate as well as the public ones built
/// into the client ([`ClickHouse::trusting`](crate::ClickHouse::trusting)). The default has none:
/// the public ones only.
#[derive(Clone, Default)]
pub struct Authorities(Vec<reqwest::Certificate>);

impl Authorities {
    /// The certificates of the PEM file at `path`: every `CERTIFICATE` block in it, other blocks
    /// passed over. A file that can't be read, that holds no certificate, or that holds one the
    /// client can't use is refused, saying which: a file that is named is meant to be used, so it
    /// never counts as none. The text names neither the file nor a variable; its caller adds them.
    pub fn read(path: &Path) -> Result<Authorities, String> {
        let pem = std::fs::read(path).map_err(|error| error.to_string())?;
        Authorities::from_pem(&pem)
    }

    /// The certificates in `pem`, refused as [`Authorities::read`] refuses a file's.
    pub fn from_pem(pem: &[u8]) -> Result<Authorities, String> {
        let certificates = reqwest::Certificate::from_pem_bundle(pem)
            .map_err(|error| format!("a PEM block in it can't be read ({})", innermost(&error)))?;
        if certificates.is_empty() {
            return Err("holds no PEM certificate (no -----BEGIN CERTIFICATE----- line)".into());
        }
        // Each is added as a client adds it, so one the client can't use is refused here, not at
        // the first request.
        let count = certificates.len();
        for (index, certificate) in certificates.iter().enumerate() {
            if let Err(error) = reqwest::Client::builder()
                .add_root_certificate(certificate.clone())
                .build()
            {
                return Err(format!(
                    "its certificate {} of {count} can't be used ({})",
                    index + 1,
                    innermost(&error)
                ));
            }
        }
        Ok(Authorities(certificates))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The certificates, for another client that trusts them too.
    pub fn certificates(&self) -> &[reqwest::Certificate] {
        &self.0
    }

    /// `builder`, trusting these as well as the public authorities it has built in.
    pub(crate) fn added_to(&self, builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
        self.0.iter().fold(builder, |builder, certificate| {
            builder.add_root_certificate(certificate.clone())
        })
    }
}

impl fmt::Debug for Authorities {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Authorities")
            .field("certificates", &self.0.len())
            .finish()
    }
}

/// The last of an error's causes: reqwest's own text for these is only `builder error`.
fn innermost(error: &(dyn std::error::Error + 'static)) -> String {
    let mut last = error;
    while let Some(cause) = last.source() {
        last = cause;
    }
    last.to_string()
}
