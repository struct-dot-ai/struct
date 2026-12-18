//! The typed writer's inserts and the dead-letter table over TLS, against a stand-in ClickHouse on
//! this machine whose certificate an authority made for the test signed: refused until the client
//! trusts that authority.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use struct_observations::clickhouse::{ClickHouse, Settings};
use struct_observations::dead_letter_table::ClickHouseDeadLetters;
use struct_observations::deadletter::{DeadLetter, Kept};
use struct_observations::process::Origin;
use struct_observations::sink::DeadLetterSink;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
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

    fn roots(&self) -> Vec<reqwest::Certificate> {
        vec![reqwest::Certificate::from_pem(self.certificate.pem().as_bytes()).unwrap()]
    }
}

/// A stand-in ClickHouse over TLS on 127.0.0.1, its certificate signed by `authority`, accepting
/// every insert it reads: its address.
async fn stand_in(authority: &Authority) -> String {
    let key = KeyPair::generate().unwrap();
    let leaf = CertificateParams::new(vec!["127.0.0.1".to_string()])
        .unwrap()
        .signed_by(&key, &authority.certificate, &authority.key)
        .unwrap();
    let chain: Vec<CertificateDer<'static>> = vec![leaf.der().clone()];
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
    // The ring provider reqwest's rustls uses too; post-quantum key exchange doesn't matter to a
    // stand-in.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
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
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                let _ = stream.shutdown().await;
            });
        }
    });
    format!("https://127.0.0.1:{port}")
}

/// Reads a request's head and its body, by its `Content-Length`.
async fn read_request(stream: &mut (impl AsyncRead + Unpin)) {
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

fn settings(endpoint: String) -> Settings {
    Settings {
        endpoint,
        username: "observation_writer".into(),
        password: "secret".into(),
        database: "default".into(),
        timeout: Duration::from_secs(10),
    }
}

async fn insert(clickhouse: &ClickHouse) -> Result<(), String> {
    clickhouse
        .insert("observation_spans", &[("Value", "UInt8")], 1, || vec![1])
        .await
}

#[tokio::test]
async fn an_insert_is_refused_until_the_client_trusts_the_authority() {
    let authority = Authority::new("a stand-in authority");
    let endpoint = stand_in(&authority).await;
    let clickhouse = ClickHouse::new(settings(endpoint)).unwrap();
    let refused = insert(&clickhouse).await.unwrap_err();
    assert!(
        refused.starts_with("insert into observation_spans: error sending request"),
        "{refused}"
    );
    let trusting = clickhouse.trusting(&authority.roots()).unwrap();
    insert(&trusting).await.unwrap();
}

#[tokio::test]
async fn another_authority_is_still_refused() {
    let signer = Authority::new("a stand-in authority");
    let other = Authority::new("another authority");
    let endpoint = stand_in(&signer).await;
    let clickhouse = ClickHouse::new(settings(endpoint))
        .unwrap()
        .trusting(&other.roots())
        .unwrap();
    assert!(insert(&clickhouse).await.is_err());
}

#[tokio::test]
async fn the_dead_letter_table_trusts_the_authority_too() {
    let authority = Authority::new("a stand-in authority");
    let endpoint = stand_in(&authority).await;
    let letter = DeadLetter {
        reason: "unreadable_batch",
        origin: Origin {
            partition: 0,
            offset: 1,
            arrival_time_unix_ms: 1_800_000_000_000,
        },
        kept: Kept::Batch(b"not a batch"),
    };
    let table = ClickHouseDeadLetters::new(settings(endpoint.clone())).unwrap();
    assert!(table.write_once(&(), &letter).await.is_err());
    let table = ClickHouseDeadLetters::new(settings(endpoint))
        .unwrap()
        .trusting(&authority.roots())
        .unwrap();
    table.write_once(&(), &letter).await.unwrap();
}

#[tokio::test]
async fn letters_submitted_before_and_after_the_table_trusts_the_authority_are_written() {
    let authority = Authority::new("a stand-in authority");
    let endpoint = stand_in(&authority).await;
    let letter = |offset| DeadLetter {
        reason: "unreadable_batch",
        origin: Origin {
            partition: 0,
            offset,
            arrival_time_unix_ms: 1_800_000_000_000,
        },
        kept: Kept::Batch(b"not a batch"),
    };
    let table = ClickHouseDeadLetters::new(settings(endpoint)).unwrap();
    // Submitted before: its insert is refused, and retried.
    let mut before = DeadLetterSink::<()>::submit(&table, &(), &letter(1)).unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        futures::FutureExt::now_or_never(&mut before).is_none(),
        "not written while the authority is not trusted"
    );
    let table = table.trusting(&authority.roots()).unwrap();
    let after = DeadLetterSink::<()>::submit(&table, &(), &letter(2)).unwrap();
    let written = tokio::time::timeout(
        Duration::from_secs(10),
        futures::future::join(before, after),
    )
    .await
    .expect("both letters are written once the table trusts the authority");
    assert_eq!(written, (true, true));
}
