/// The exact Ruby gem and service/environment pairs approved in one installation.
#[derive(Debug, Clone)]
pub struct RubyPreview {
    pub(super) gem_version: String,
    pub(super) gem_sha256: String,
    scopes: Vec<(String, String)>,
}

impl RubyPreview {
    pub fn new(
        gem_version: String,
        gem_sha256: String,
        scopes: Vec<(String, String)>,
    ) -> Result<Self, &'static str> {
        if gem_version.split('.').count() != 3
            || gem_version.split('.').any(|part| {
                part.is_empty()
                    || part.len() > 9
                    || (part.len() > 1 && part.starts_with('0'))
                    || !part.bytes().all(|byte| byte.is_ascii_digit())
            })
        {
            return Err("rubyPreview.gemVersion must have three numeric parts.");
        }
        if gem_sha256.len() != 64
            || !gem_sha256
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err("rubyPreview.gemSha256 must be 64 lowercase hexadecimal characters.");
        }
        if scopes.is_empty()
            || scopes.iter().any(|(service, environment)| {
                !(1..=255).contains(&service.chars().count())
                    || !(1..=255).contains(&environment.chars().count())
            })
        {
            return Err("rubyPreview needs one or more exact service/environment pairs.");
        }
        Ok(Self {
            gem_version,
            gem_sha256,
            scopes,
        })
    }

    pub(super) fn allows_scope(&self, service: &str, environment: &str) -> bool {
        self.scopes
            .iter()
            .any(|(s, e)| s == service && e == environment)
    }
}
