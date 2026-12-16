use super::*;

struct Answers(Vec<(&'static str, Vec<IpAddr>)>);

impl Resolve for Answers {
    fn lookup<'a>(
        &'a self,
        host: &'a str,
        _port: u16,
    ) -> BoxFuture<'a, std::io::Result<Vec<IpAddr>>> {
        let found = self
            .0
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

#[test]
fn write_time_checks_refuse_what_they_always_have() {
    let cases = [
        ("http://hooks.example/x", "bad_scheme"),
        ("ftp://hooks.example/x", "bad_scheme"),
        ("hooks.example/x", "bad_scheme"),
        ("https:hooks.example/x", "missing_hostname"),
        ("https:///x", "missing_hostname"),
        ("https://hooks.example:99999/x", "invalid_port"),
        ("https://hooks.example:http/x", "invalid_port"),
        (
            "https://user:pass@hooks.example/x",
            "url_userinfo_forbidden",
        ),
        ("https://@hooks.example/x", "url_userinfo_forbidden"),
        ("https://LOCALHOST/x", "blocked_literal_host"),
        ("https://metadata.google.internal/x", "blocked_literal_host"),
        ("https://[fd00:ec2::254]/x", "blocked_literal_host"),
        ("https://127.0.0.1/x", "unsafe_ip_literal"),
        ("https://10.1.2.3/x", "unsafe_ip_literal"),
        ("https://169.254.169.254/latest", "unsafe_ip_literal"),
        ("https://[::1]/x", "unsafe_ip_literal"),
        ("https://[::ffff:192.168.0.1]/x", "unsafe_ip_literal"),
    ];
    for (url, reason) in cases {
        let refusal = check_written(url, &[]).expect_err(url);
        assert_eq!(refusal.reason, reason, "{url}: {}", refusal.message);
    }
    assert!(check_written(" https://hooks.example:8443/x?a=1 ", &[]).is_ok());
    assert!(check_written("HTTPS://8.8.8.8/x", &[]).is_ok());
}

#[tokio::test]
async fn every_resolved_address_must_be_public() {
    let resolver = Answers(vec![
        (
            "public.example",
            vec![
                ip("93.184.215.14"),
                ip("2606:2800:21f:cb07:6820:80da:af6b:8b2c"),
            ],
        ),
        ("mixed.example", vec![ip("93.184.215.14"), ip("10.0.0.7")]),
        ("empty.example", vec![]),
        ("inside.example", vec![ip("10.20.30.40")]),
    ]);
    let checked = check("https://public.example/hook", &[], &resolver)
        .await
        .unwrap();
    assert_eq!(checked.domain.as_deref(), Some("public.example"));
    assert_eq!(checked.addresses.len(), 2);
    let refusal = check("https://mixed.example/hook", &[], &resolver)
        .await
        .unwrap_err();
    assert_eq!(refusal.reason, "unsafe_resolved_ip");
    let refusal = check("https://empty.example/hook", &[], &resolver)
        .await
        .unwrap_err();
    assert_eq!(refusal.reason, "no_dns_records");
    let refusal = check("https://nowhere.example/hook", &[], &resolver)
        .await
        .unwrap_err();
    assert_eq!(refusal.reason, "dns_resolution_failed");
    // A network the installer allows is reachable; others stay refused.
    let allowed: Vec<Network> = vec!["10.20.0.0/16".parse().unwrap()];
    let checked = check("https://inside.example/hook", &allowed, &resolver)
        .await
        .unwrap();
    assert_eq!(checked.addresses, vec![ip("10.20.30.40")]);
    let refusal = check("https://mixed.example/hook", &allowed, &resolver)
        .await
        .unwrap_err();
    assert_eq!(refusal.reason, "unsafe_resolved_ip");
    // A blocked name stays blocked whatever is allowed.
    let everything: Vec<Network> = vec!["0.0.0.0/0".parse().unwrap(), "::/0".parse().unwrap()];
    let refusal = check("https://localhost/hook", &everything, &resolver)
        .await
        .unwrap_err();
    assert_eq!(refusal.reason, "blocked_literal_host");
}

#[test]
fn networks_parse_and_contain() {
    let network: Network = "192.168.0.0/16".parse().unwrap();
    assert!(network.contains(ip("192.168.4.5")));
    assert!(network.contains(ip("::ffff:192.168.4.5")));
    assert!(!network.contains(ip("192.169.0.1")));
    let one: Network = "fd12::1".parse().unwrap();
    assert!(one.contains(ip("fd12::1")));
    assert!(!one.contains(ip("fd12::2")));
    // An allowed IPv4-mapped address or network holds the mapped and the plain forms.
    let mapped: Network = "::ffff:10.20.30.40".parse().unwrap();
    assert!(mapped.contains(ip("::ffff:10.20.30.40")));
    assert!(mapped.contains(ip("10.20.30.40")));
    assert!(!mapped.contains(ip("10.20.30.41")));
    let mapped: Network = "::ffff:10.0.0.0/104".parse().unwrap();
    assert_eq!(mapped.to_string(), "10.0.0.0/8");
    assert!(mapped.contains(ip("::ffff:10.9.8.7")));
    // A shorter IPv6 network keeps matching IPv6 addresses as written.
    let wide: Network = "::ffff:0:0/80".parse().unwrap();
    assert!(wide.contains(ip("::ffff:10.1.2.3")));
    assert!("10.0.0.0/33".parse::<Network>().is_err());
    assert!("nonsense".parse::<Network>().is_err());
}
