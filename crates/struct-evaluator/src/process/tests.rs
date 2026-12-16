use super::*;

fn settings(ca_file: Option<&str>) -> Settings {
    let mut vars = vec![
        (
            "STRUCT_POSTGRES_URL",
            "postgresql://struct@db/struct".to_string(),
        ),
        (
            "STRUCT_CLICKHOUSE_URL",
            "https://ch.example.com".to_string(),
        ),
    ];
    if let Some(file) = ca_file {
        vars.push(("STRUCT_CLICKHOUSE_CA_FILE", file.to_string()));
    }
    Settings::from_vars(|name| {
        vars.iter()
            .find(|(var, _)| *var == name)
            .map(|(_, value)| value.clone())
    })
    .unwrap()
}

#[test]
fn the_clickhouse_authorities_are_the_file_s_or_none_and_a_bad_file_is_named() {
    assert!(clickhouse_authorities(&settings(None)).unwrap().is_empty());
    let error =
        clickhouse_authorities(&settings(Some("/nonexistent/clickhouse-ca.pem"))).unwrap_err();
    assert!(
        error.starts_with(
            "STRUCT_CLICKHOUSE_CA_FILE /nonexistent/clickhouse-ca.pem: No such file or directory"
        ),
        "{error}"
    );
    let key = rcgen::KeyPair::generate().unwrap();
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let authority = params.self_signed(&key).unwrap();
    let path = std::env::temp_dir().join(format!(
        "struct-evaluator-clickhouse-ca-{}.pem",
        std::process::id()
    ));
    std::fs::write(&path, authority.pem()).unwrap();
    let read = clickhouse_authorities(&settings(path.to_str())).unwrap();
    assert_eq!(read.len(), 1);
    std::fs::write(&path, "not a certificate\n").unwrap();
    let error = clickhouse_authorities(&settings(path.to_str())).unwrap_err();
    assert_eq!(
        error,
        format!(
            "STRUCT_CLICKHOUSE_CA_FILE {}: holds no PEM certificate (no -----BEGIN \
                 CERTIFICATE----- line)",
            path.display()
        )
    );
    std::fs::remove_file(&path).ok();
}
