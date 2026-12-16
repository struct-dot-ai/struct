//! The client over TLS, against stand-ins for ClickHouse on this machine whose certificates
//! authorities made for the test signed: refused without the authority, said why, and answered
//! with it. And a file of authorities, read or refused.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair, SanType};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use struct_telemetry::{Authorities, ClickHouse, Connection, Error, ProbeError};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;

/// A certificate authority made for one test.
struct Authority {
    certificate: rcgen::Certificate,
    key: KeyPair,
}

impl Authority {
    fn new(name: &str) -> Authority {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.distinguished_name.push(DnType::CommonName, name);
        Authority {
            certificate: params.self_signed(&key).unwrap(),
            key,
        }
    }

    fn pem(&self) -> String {
        self.certificate.pem()
    }

    /// A server's TLS settings, with a certificate this authority signed for `names` (and for
    /// 127.0.0.1 when `with_address`).
    fn server(&self, names: &[&str], with_address: bool) -> rustls::ServerConfig {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>(),
        )
        .unwrap();
        if with_address {
            params
                .subject_alt_names
                .push(SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        }
        let leaf = params
            .signed_by(&key, &self.certificate, &self.key)
            .unwrap();
        let chain: Vec<CertificateDer<'static>> = vec![leaf.der().clone()];
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
        // The ring provider reqwest's rustls uses too; post-quantum key exchange doesn't matter to
        // a stand-in.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap()
    }
}

/// A stand-in ClickHouse over TLS on a port of 127.0.0.1, answering `1` to every request it reads:
/// its port.
async fn stand_in(config: rustls::ServerConfig) -> u16 {
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                // A client that refuses the certificate ends the handshake here.
                let Ok(mut stream) = acceptor.accept(stream).await else {
                    return;
                };
                read_request(&mut stream).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n1\n",
                    )
                    .await;
                let _ = stream.shutdown().await;
            });
        }
    });
    port
}

/// Reads a request's head and its body, by its `Content-Length`.
async fn read_request(stream: &mut (impl AsyncRead + AsyncWrite + Unpin)) {
    let mut seen = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let Ok(read) = stream.read(&mut chunk).await else {
            return;
        };
        if read == 0 {
            return;
        }
        seen.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&seen);
        let Some(end) = text.find("\r\n\r\n") else {
            continue;
        };
        let length = text[..end]
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.eq_ignore_ascii_case("content-length") {
                    value.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        if seen.len() >= end + 4 + length {
            return;
        }
    }
}

fn client(port: u16) -> ClickHouse {
    client_of(format!("https://127.0.0.1:{port}"))
}

fn client_of(endpoint: String) -> ClickHouse {
    ClickHouse::new(Connection {
        endpoint,
        user: "default".into(),
        password: String::new(),
        timeout: Duration::from_secs(10),
    })
    .unwrap()
}

fn trusted(authority: &Authority) -> Authorities {
    Authorities::from_pem(authority.pem().as_bytes()).unwrap()
}

/// The probe's refusal, which must be one of a certificate.
async fn refused(clickhouse: &ClickHouse) -> String {
    match clickhouse.probe().await {
        Err(ProbeError::Unanswered(unanswered)) => {
            assert!(unanswered.certificate_refused, "{unanswered:?}");
            unanswered.causes
        }
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_private_authority_s_certificate_is_refused_and_the_probe_says_why() {
    let authority = Authority::new("a stand-in authority");
    let port = stand_in(authority.server(&["localhost"], true)).await;
    let clickhouse = client(port);
    let causes = refused(&clickhouse).await;
    assert!(
        causes.ends_with("invalid peer certificate: UnknownIssuer"),
        "{causes}"
    );
    assert!(causes.starts_with("error sending request"), "{causes}");
    assert!(!causes.contains("127.0.0.1"), "{causes}");
    // Every other call keeps reqwest's own words, which answers and log lines quote.
    let error = clickhouse.execute("SELECT 1", &[]).await.unwrap_err();
    assert!(matches!(error, Error::Transport(_)), "{error:?}");
    assert_eq!(
        error.to_string(),
        "ClickHouse could not be reached: error sending request"
    );
}

#[tokio::test]
async fn a_client_that_trusts_the_authority_gets_its_answer() {
    let authority = Authority::new("a stand-in authority");
    let port = stand_in(authority.server(&["localhost"], true)).await;
    let clickhouse = client(port).trusting(&trusted(&authority)).unwrap();
    clickhouse.probe().await.unwrap();
    assert_eq!(clickhouse.text("SELECT 1", &[]).await.unwrap(), "1\n");
    // By the name the certificate holds too.
    let by_name = client_of(format!("https://localhost:{port}"))
        .trusting(&trusted(&authority))
        .unwrap();
    by_name.probe().await.unwrap();
}

#[tokio::test]
async fn another_authority_is_still_refused() {
    let signer = Authority::new("a stand-in authority");
    let other = Authority::new("another authority");
    let port = stand_in(signer.server(&["localhost"], true)).await;
    let clickhouse = client(port).trusting(&trusted(&other)).unwrap();
    let causes = refused(&clickhouse).await;
    assert!(
        causes.ends_with("invalid peer certificate: UnknownIssuer"),
        "{causes}"
    );
}

#[tokio::test]
async fn a_certificate_for_another_name_is_refused_as_a_certificate() {
    let authority = Authority::new("a stand-in authority");
    // Made out for clickhouse.example only, and reached at 127.0.0.1.
    let port = stand_in(authority.server(&["clickhouse.example"], false)).await;
    let clickhouse = client(port).trusting(&trusted(&authority)).unwrap();
    let causes = refused(&clickhouse).await;
    assert!(causes.contains("invalid peer certificate"), "{causes}");
}

#[tokio::test]
async fn a_server_that_is_not_there_is_not_a_refused_certificate() {
    let port = {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.local_addr().unwrap().port()
    };
    let clickhouse = client(port);
    match clickhouse.probe().await {
        Err(ProbeError::Unanswered(unanswered)) => {
            assert!(!unanswered.certificate_refused, "{unanswered:?}");
            // The cause is told, not only reqwest's own words.
            assert!(
                unanswered.causes.starts_with("error sending request: "),
                "{unanswered:?}"
            );
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_file_of_authorities_is_read_or_refused_saying_why() {
    let dir = std::env::temp_dir().join(format!("struct-telemetry-tls-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let write = |name: &str, contents: &[u8]| {
        let path = dir.join(name);
        std::fs::write(&path, contents).unwrap();
        path
    };
    let one = Authority::new("authority one");
    let two = Authority::new("authority two");

    let single = Authorities::read(&write("one.pem", one.pem().as_bytes())).unwrap();
    assert_eq!(single.len(), 1);
    let bundle = format!(
        "{}{}{}",
        one.pem(),
        // A key's block is passed over.
        KeyPair::generate().unwrap().serialize_pem(),
        two.pem()
    );
    assert_eq!(
        Authorities::read(&write("bundle.pem", bundle.as_bytes()))
            .unwrap()
            .len(),
        2
    );

    let refusal =
        |name: &str, contents: &[u8]| Authorities::read(&write(name, contents)).unwrap_err();
    let none = "holds no PEM certificate (no -----BEGIN CERTIFICATE----- line)";
    assert_eq!(refusal("empty.pem", b""), none);
    assert_eq!(refusal("text.pem", b"this is not a certificate\n"), none);
    assert_eq!(refusal("der.cer", one.certificate.der()), none);
    assert_eq!(
        refusal(
            "broken.pem",
            b"-----BEGIN CERTIFICATE-----\nnot base64 at all!\n-----END CERTIFICATE-----\n"
        ),
        "a PEM block in it can't be read (invalid certificate encoding)"
    );
    let junk = "-----BEGIN CERTIFICATE-----\nAAECAwQFBgcICQ==\n-----END CERTIFICATE-----\n";
    let unusable = refusal("junk.pem", format!("{}{junk}", one.pem()).as_bytes());
    assert!(
        unusable.starts_with("its certificate 2 of 2 can't be used ("),
        "{unusable}"
    );
    let missing = Authorities::read(&dir.join("missing.pem")).unwrap_err();
    assert!(missing.contains("No such file or directory"), "{missing}");
    assert!(Authorities::read(&dir).is_err());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn authorities_print_their_count_only() {
    let one = Authority::new("authority one");
    let authorities = Authorities::from_pem(one.pem().as_bytes()).unwrap();
    assert_eq!(
        format!("{authorities:?}"),
        "Authorities { certificates: 1 }"
    );
    assert!(Authorities::default().is_empty());
}
