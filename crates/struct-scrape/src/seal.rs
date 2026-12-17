//! A scrape's sign-in, sealed where it is stored and opened only to scrape.

use struct_credentials::Credentials;

/// The purpose a sign-in is sealed for, beside the endpoint's ID.
pub const PURPOSE: &str = "scrape.auth";

/// A sign-in that could not be sealed or opened. It carries no text: never the value or the
/// stored text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SealError;

/// Seals and opens an endpoint's sign-in, bound to the endpoint's ID. Errors carry no text: they
/// never hold the value or the stored text.
pub trait Sealer: Send + Sync + 'static {
    /// Why nothing can be sealed, in words to show the caller; `None` when sealing works.
    fn unconfigured(&self) -> Option<&'static str>;
    fn seal(&self, endpoint_id: &str, plain: &str) -> Result<String, SealError>;
    fn open(&self, endpoint_id: &str, sealed: &str) -> Result<String, SealError>;
}

/// What the open server tells a caller whose sign-in can't be sealed.
pub const NO_KEY: &str =
    "A scrape endpoint with a sign-in needs STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE: \
    without it the server can't seal the sign-in. Endpoints that need none can be added.";

/// The installation's key (`STRUCT_CREDENTIAL_ENCRYPTION_KEY_FILE`).
impl Sealer for Credentials {
    fn unconfigured(&self) -> Option<&'static str> {
        (!self.is_configured()).then_some(NO_KEY)
    }

    fn seal(&self, endpoint_id: &str, plain: &str) -> Result<String, SealError> {
        Credentials::seal(self, PURPOSE, endpoint_id, plain).map_err(|_| SealError)
    }

    fn open(&self, endpoint_id: &str, sealed: &str) -> Result<String, SealError> {
        Credentials::open(self, PURPOSE, endpoint_id, sealed)
            .map(|secret| secret.expose().to_owned())
            .map_err(|_| SealError)
    }
}
