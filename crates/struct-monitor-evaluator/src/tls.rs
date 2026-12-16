//! The evaluator's HTTPS clients trust the PEM bundle named by `SSL_CERT_FILE`
//! in addition to the bundled web roots.

/// The certificates in `SSL_CERT_FILE`, or none when it is unset. A file that can't be read or holds
/// no certificate is an error: the start fails with it.
pub fn extra_roots() -> Result<Vec<reqwest::Certificate>, String> {
    match std::env::var_os("SSL_CERT_FILE") {
        None => Ok(Vec::new()),
        Some(path) => roots_from(&std::path::PathBuf::from(path)),
    }
}

pub fn roots_from(path: &std::path::Path) -> Result<Vec<reqwest::Certificate>, String> {
    let pem = std::fs::read(path)
        .map_err(|error| format!("SSL_CERT_FILE {}: {error}", path.display()))?;
    let roots = reqwest::Certificate::from_pem_bundle(&pem)
        .map_err(|error| format!("SSL_CERT_FILE {}: {error}", path.display()))?;
    if roots.is_empty() {
        return Err(format!(
            "SSL_CERT_FILE {} holds no certificate",
            path.display()
        ));
    }
    Ok(roots)
}

/// A client builder that trusts `roots` as well as the bundled web roots.
pub fn trusting(
    mut builder: reqwest::ClientBuilder,
    roots: &[reqwest::Certificate],
) -> reqwest::ClientBuilder {
    for root in roots {
        builder = builder.add_root_certificate(root.clone());
    }
    builder
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bundle_without_certificates_or_a_missing_file_is_an_error() {
        let dir = std::env::temp_dir().join(format!("evaluator-tls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let empty = dir.join("empty.pem");
        std::fs::write(&empty, "not a certificate\n").unwrap();
        assert!(roots_from(&empty)
            .unwrap_err()
            .contains("holds no certificate"));
        assert!(roots_from(&dir.join("missing.pem")).is_err());
        // The system bundle reads as many roots.
        let system = std::path::Path::new("/etc/ssl/certs/ca-certificates.crt");
        if system.exists() {
            assert!(roots_from(system).unwrap().len() > 10);
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
