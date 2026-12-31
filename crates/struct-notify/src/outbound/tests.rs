use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;
use crate::destination::BoxFuture;

/// A resolver that answers from a table, and counts its lookups.
#[derive(Default)]
struct Answers {
    table: Vec<(&'static str, Vec<IpAddr>)>,
    lookups: AtomicUsize,
}

impl Answers {
    fn of(table: &[(&'static str, &[&str])]) -> Answers {
        Answers {
            table: table
                .iter()
                .map(|(name, found)| (*name, found.iter().map(|a| ip(a)).collect()))
                .collect(),
            lookups: AtomicUsize::new(0),
        }
    }
}

impl Resolve for Answers {
    fn lookup<'a>(
        &'a self,
        host: &'a str,
        _port: u16,
    ) -> BoxFuture<'a, std::io::Result<Vec<IpAddr>>> {
        self.lookups.fetch_add(1, Ordering::SeqCst);
        let found = self
            .table
            .iter()
            .find(|(name, _)| *name == host)
            .map(|(_, found)| found.clone());
        Box::pin(async move {
            found.ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no such host"))
        })
    }
}

fn ip(text: &str) -> IpAddr {
    text.parse().unwrap()
}

fn networks(list: &[&str]) -> Vec<Network> {
    list.iter().map(|text| text.parse().unwrap()).collect()
}

fn public() -> Answers {
    Answers::of(&[
        ("checks.example", &["93.184.216.34"]),
        // A name with its root's dot is looked up as it is written.
        ("checks.example.", &["93.184.216.34"]),
    ])
}

#[tokio::test]
async fn addresses_that_are_not_http_urls_are_refused_before_any_lookup() {
    let http = JobHttp::default();
    let answers = public();
    for (url, expected) in [
        ("", JobError::Url),
        ("checks.example/x", JobError::Url),
        ("ftp://checks.example/x", JobError::Url),
        ("file:///etc/passwd", JobError::Url),
        ("http:checks.example/x", JobError::Url),
        ("http:///checks.example/x", JobError::Url),
        ("https://checks.example:99999/x", JobError::Url),
        ("https://checks.example:0/x", JobError::Url),
        ("https://checks.example:http/x", JobError::Url),
        ("https://[checks.example]/x", JobError::Url),
        (" https://checks.example/x", JobError::Url),
        ("https://checks.example/x ", JobError::Url),
        ("https://checks.example/a b", JobError::Url),
        ("https://checks.example/\tx", JobError::Url),
        ("https://checks.example\\@10.0.0.1/", JobError::Url),
        ("https://checks.example/\u{7f}", JobError::Url),
        ("https://user:pass@checks.example/x", JobError::UserInfo),
        ("https://@checks.example/x", JobError::UserInfo),
        ("https://user@checks.example/x", JobError::UserInfo),
        ("http://checks.example@10.0.0.1/", JobError::UserInfo),
    ] {
        assert_eq!(http.check(url, &answers).await, Err(expected), "{url:?}");
    }
    let long = format!("https://checks.example/{}", "a".repeat(MAX_URL_BYTES));
    assert_eq!(http.check(&long, &answers).await, Err(JobError::Url));
    assert_eq!(answers.lookups.load(Ordering::SeqCst), 0);
    // Both schemes, any case, a path, a query and a port of their own pass.
    for url in [
        "http://checks.example",
        "HTTPS://Checks.Example:8443/metrics?format=prometheus",
        "https://checks.example./x",
        "http://93.184.216.34:9100/metrics",
        "http://[2606:4700:4700::1111]/x",
    ] {
        assert_eq!(http.check(url, &answers).await, Ok(()), "{url}");
    }
}

#[tokio::test]
async fn names_and_addresses_never_reached_stay_refused_whatever_the_networks_allow() {
    // Every network allowed: what stays refused is refused for what it is.
    let http = JobHttp::new(networks(&["0.0.0.0/0", "::/0"]), None).unwrap();
    let answers = Answers::of(&[
        ("metadata.example", &["169.254.169.254"]),
        ("alias.example", &["93.184.216.34", "100.100.100.200"]),
        ("ecs.example", &["169.254.170.2"]),
    ]);
    for url in [
        "http://localhost/",
        "http://LOCALHOST./",
        "http://api.localhost/",
        "http://metadata/",
        "http://metadata.google.internal/computeMetadata/v1/",
        "http://metadata.googleapis.com./",
        "http://169.254.169.254/latest/meta-data/",
        "http://169.254.170.2/v2/credentials",
        "http://[::ffff:169.254.169.254]/",
        "http://[::ffff:a9fe:a9fe]/",
        "http://[64:ff9b::a9fe:a9fe]/",
        "http://[fd00:ec2::254]/",
        "http://[fd00:ec2::23]/",
        "http://[fe80::1]/",
        "http://100.100.100.200/",
        "http://168.63.129.16/",
        "http://192.0.0.192/",
        "http://0.0.0.0/",
        "http://0/",
        "http://[::]/",
        "http://255.255.255.255/",
        "http://224.0.0.1/",
        "http://[ff02::1]/",
        "http://metadata.example/",
        "http://alias.example/",
        "http://ecs.example/",
    ] {
        assert_eq!(
            http.check(url, &answers).await,
            Err(JobError::Blocked),
            "{url}"
        );
    }
    // Loopback and private networks are reached only when allowed: here they are.
    for url in [
        "http://127.0.0.1:9090/",
        "http://10.1.2.3/",
        "http://[::1]/",
        "http://[fd12::1]/",
    ] {
        assert_eq!(http.check(url, &answers).await, Ok(()), "{url}");
    }
}

#[tokio::test]
async fn non_public_addresses_need_the_jobs_own_networks() {
    let answers = Answers::of(&[
        ("inside.example", &["10.0.0.7"]),
        ("mixed.example", &["93.184.216.34", "10.0.0.7"]),
        ("mapped.example", &["::ffff:192.168.1.20"]),
        ("nat64.example", &["64:ff9b::a00:7"]),
        ("empty.example", &[]),
        ("twice.example", &["93.184.216.34", "93.184.216.34"]),
    ]);
    let public_only = JobHttp::default();
    for (url, expected) in [
        ("http://10.0.0.7/", JobError::Disallowed),
        ("http://127.0.0.1/", JobError::Disallowed),
        ("http://2130706433/", JobError::Disallowed),
        ("http://0x7f.1/", JobError::Disallowed),
        ("http://[::1]/", JobError::Disallowed),
        ("http://[::ffff:10.0.0.7]/", JobError::Disallowed),
        ("http://100.64.0.1/", JobError::Disallowed),
        ("http://inside.example/", JobError::Disallowed),
        // One address outside refuses the whole answer.
        ("http://mixed.example/", JobError::Disallowed),
        ("http://mapped.example/", JobError::Disallowed),
        ("http://nat64.example/", JobError::Disallowed),
        ("http://[64:ff9b::a00:7]/", JobError::Disallowed),
        // No answer, and an empty one.
        ("http://unknown.example/", JobError::Dns),
        ("http://empty.example/", JobError::NoAddresses),
    ] {
        assert_eq!(
            public_only.check(url, &answers).await,
            Err(expected),
            "{url}"
        );
    }
    assert_eq!(
        public_only.check("http://twice.example/", &answers).await,
        Ok(())
    );
    assert_eq!(JobError::Dns.kind(), JobError::NoAddresses.kind());
    assert_ne!(JobError::Dns.kind(), JobError::Disallowed.kind());
    // The job's own networks open exactly what they hold.
    let inside = JobHttp::new(networks(&["10.0.0.0/8", "192.168.1.20"]), None).unwrap();
    for url in [
        "http://10.0.0.7/",
        "http://[::ffff:10.0.0.7]/",
        "http://inside.example/",
        "http://mixed.example/",
        "http://mapped.example/",
        "http://nat64.example/",
    ] {
        assert_eq!(inside.check(url, &answers).await, Ok(()), "{url}");
    }
    for url in ["http://127.0.0.1/", "http://192.168.1.21/"] {
        assert_eq!(
            inside.check(url, &answers).await,
            Err(JobError::Disallowed),
            "{url}"
        );
    }
}

#[tokio::test]
async fn a_send_refuses_other_methods_and_headers_that_steer_the_request_before_any_lookup() {
    let http = JobHttp::default();
    let answers = public();
    let url = "https://checks.example/x";
    for method in [Method::POST, Method::PUT, Method::DELETE, Method::OPTIONS] {
        assert_eq!(
            http.send(
                method,
                url,
                HeaderMap::new(),
                Duration::from_secs(1),
                &answers
            )
            .await
            .unwrap_err(),
            JobError::Method
        );
    }
    for name in [
        "Host",
        "content-length",
        "Transfer-Encoding",
        "Connection",
        "Upgrade",
        "TE",
        "Trailer",
        "Keep-Alive",
        "Proxy-Authorization",
        "Proxy-Connection",
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            "10.0.0.1".parse().unwrap(),
        );
        assert_eq!(
            http.send(Method::GET, url, headers, Duration::from_secs(1), &answers)
                .await
                .unwrap_err(),
            JobError::Header,
            "{name}"
        );
    }
    assert_eq!(answers.lookups.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_send_checks_again_and_its_lookup_counts_against_its_time() {
    /// Public for the first lookup, private after: what a check before the send can't see.
    struct Rebinding(AtomicUsize);
    impl Resolve for Rebinding {
        fn lookup<'a>(
            &'a self,
            _host: &'a str,
            _port: u16,
        ) -> BoxFuture<'a, std::io::Result<Vec<IpAddr>>> {
            let first = self.0.fetch_add(1, Ordering::SeqCst) == 0;
            Box::pin(async move {
                Ok(vec![if first {
                    ip("93.184.216.34")
                } else {
                    ip("10.0.0.7")
                }])
            })
        }
    }
    let http = JobHttp::default();
    let rebinding = Rebinding(AtomicUsize::new(0));
    let url = "http://checks.example/x";
    assert_eq!(http.check(url, &rebinding).await, Ok(()));
    assert_eq!(
        http.send(
            Method::GET,
            url,
            HeaderMap::new(),
            Duration::from_secs(5),
            &rebinding
        )
        .await
        .unwrap_err(),
        JobError::Disallowed
    );
    /// A lookup that never answers.
    struct Silent;
    impl Resolve for Silent {
        fn lookup<'a>(
            &'a self,
            _host: &'a str,
            _port: u16,
        ) -> BoxFuture<'a, std::io::Result<Vec<IpAddr>>> {
            Box::pin(std::future::pending())
        }
    }
    let started = Instant::now();
    assert_eq!(
        http.send(
            Method::GET,
            url,
            HeaderMap::new(),
            Duration::from_millis(200),
            &Silent
        )
        .await
        .unwrap_err(),
        JobError::Timeout
    );
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn a_redirect_is_returned_and_never_followed() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    /// Answers one request on `listener` with `reply`, and returns the request's head.
    async fn answer_once(listener: TcpListener, reply: String) -> String {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        let mut buffer = [0; 1024];
        while !request.windows(4).any(|end| end == b"\r\n\r\n") {
            let read = stream.read(&mut buffer).await.unwrap();
            assert_ne!(read, 0, "the request ended before its headers did");
            request.extend_from_slice(&buffer[..read]);
        }
        stream.write_all(reply.as_bytes()).await.unwrap();
        String::from_utf8(request).unwrap()
    }

    // The redirect points inside the job's networks, so only the redirect policy keeps the request
    // from reaching it.
    let target = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let location = format!("http://{}/elsewhere", target.local_addr().unwrap());
    let reached = tokio::spawn(answer_once(
        target,
        "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
    ));
    let redirecting = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = redirecting.local_addr().unwrap().port();
    let answered = tokio::spawn(answer_once(
        redirecting,
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        ),
    ));
    let http = JobHttp::new(networks(&["127.0.0.1/32"]), None).unwrap();
    let names = Answers::of(&[("checks.example", &["127.0.0.1"])]);
    let answer = http
        .send(
            Method::GET,
            &format!("http://checks.example:{port}/"),
            HeaderMap::new(),
            Duration::from_secs(5),
            &names,
        )
        .await
        .unwrap();
    assert_eq!(answer.status(), 302);
    assert_eq!(answer.headers()["location"], location.as_str());
    let request = answered.await.unwrap();
    assert!(request.starts_with("GET / HTTP/1.1\r\n"), "{request}");
    assert!(!reached.is_finished(), "the redirect's target was reached");
    reached.abort();
}

#[test]
fn origins_compare_as_requests_read_them() {
    let origin = |url: &str| Origin::of(url).unwrap();
    assert_eq!(
        origin("https://Checks.Example/a?b"),
        origin("https://checks.example:443/c")
    );
    assert_eq!(
        origin("http://checks.example/"),
        origin("http://checks.example:80/x")
    );
    for (one, other) in [
        ("https://checks.example/", "http://checks.example/"),
        ("https://checks.example/", "https://checks.example:8443/"),
        ("https://checks.example/", "https://other.example/"),
        ("https://checks.example/", "https://checks.example./"),
        ("http://10.0.0.1/", "http://10.0.0.2/"),
    ] {
        assert_ne!(origin(one), origin(other), "{one} {other}");
    }
    assert_eq!(
        Origin::of("https://user@checks.example/").unwrap_err(),
        JobError::UserInfo
    );
    assert_eq!(
        format!("{:?}", origin("https://checks.example/")),
        "Origin { .. }"
    );
}

#[test]
fn authorities_that_cant_be_used_are_refused_and_nothing_is_printed() {
    assert_eq!(
        JobHttp::new(Vec::new(), Some(b"")).unwrap_err(),
        AuthorityError::NoCertificate
    );
    assert_eq!(
        JobHttp::new(Vec::new(), Some(b"not a certificate\n")).unwrap_err(),
        AuthorityError::NoCertificate
    );
    assert_eq!(
        JobHttp::new(
            Vec::new(),
            Some(b"-----BEGIN CERTIFICATE-----\nnot base64!\n-----END CERTIFICATE-----\n")
        )
        .unwrap_err(),
        AuthorityError::BadPem
    );
    let http = JobHttp::new(networks(&["10.0.0.0/8"]), None).unwrap();
    assert_eq!(
        http.allowed_networks(),
        networks(&["10.0.0.0/8"]).as_slice()
    );
    assert_eq!(http.extra_authorities(), 0);
    assert_eq!(
        format!("{http:?}"),
        "JobHttp { allowed_networks: [Network { address: 10.0.0.0, prefix: 8 }], extra_authorities: 0 }"
    );
    let default = JobHttp::default();
    assert!(default.allowed_networks().is_empty());
    for error in [
        JobError::Url,
        JobError::UserInfo,
        JobError::Blocked,
        JobError::Disallowed,
        JobError::Dns,
        JobError::NoAddresses,
        JobError::Method,
        JobError::Header,
        JobError::Timeout,
        JobError::Connect,
        JobError::Tls,
        JobError::Transport,
    ] {
        let text = error.to_string();
        assert!(
            !text.contains("checks.example") && !text.contains("10.0.0"),
            "{text}"
        );
    }
}

#[test]
fn a_bundle_with_one_certificate_a_client_cant_use_is_refused_whole() {
    let key = rcgen::KeyPair::generate().unwrap();
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let usable = params.self_signed(&key).unwrap().pem();
    let http = JobHttp::new(Vec::new(), Some(usable.as_bytes())).unwrap();
    assert_eq!(http.extra_authorities(), 1);
    // A PEM block whose base64 holds no certificate: read as one, refused when a client adds it.
    let unusable = "-----BEGIN CERTIFICATE-----\nAAECAwQFBgcICQ==\n-----END CERTIFICATE-----\n";
    for bundle in [format!("{usable}{unusable}"), format!("{unusable}{usable}")] {
        assert_eq!(
            JobHttp::new(Vec::new(), Some(bundle.as_bytes())).unwrap_err(),
            AuthorityError::Unusable
        );
    }
}
