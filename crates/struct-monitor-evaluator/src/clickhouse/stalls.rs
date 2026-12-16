use super::request::{python_url, yarl_quote, ClientSettings};
use super::transport::{Incoming, NoAnswer, Outgoing, Transport};
use super::{Admission, CheckBudget, Connections, Login, Reader, Settings};
use futures::future::BoxFuture;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use struct_ql::scope::ReadScope;
use struct_ql::ReadRequest;

fn settings(port: u16, secure: bool) -> Settings {
    Settings {
        host: "CH.EXAMPLE".into(),
        port,
        database: "metrics".into(),
        username: "reader".into(),
        password: String::new(),
        login: Login::Monitor,
        secure,
    }
}

struct Stalled(AtomicUsize);

impl Transport for Stalled {
    fn send<'a>(
        &'a self,
        request: Outgoing<'a>,
    ) -> BoxFuture<'a, Result<Box<dyn Incoming>, NoAnswer>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        assert!(request
            .query
            .iter()
            .any(|(k, v)| k == "database" && v == "metrics"));
        Box::pin(std::future::pending())
    }
}

#[tokio::test(start_paused = true)]
async fn a_stall_spends_the_sent_and_queued_budgets_without_leaking_places() {
    let stalled = Arc::new(Stalled(AtomicUsize::new(0)));
    let admission = Admission::new(2, 1.0, 10.0);
    let pool = Connections::new(1, 10.0);
    let reader = Reader::with_transport(
        settings(443, true),
        admission.clone(),
        ClientSettings::python_defaults(),
        stalled.clone(),
        pool.clone(),
        ReadScope::single("metrics"),
    );
    let request = ReadRequest {
        sql: "SELECT 1".into(),
        parameters: Vec::new(),
        settings: Vec::new(),
    };
    let started = tokio::time::Instant::now();
    let sent = CheckBudget::start(4.0);
    let waiting = CheckBudget::start(2.0);
    let queued = async {
        let answer = reader.read("local", &request, &waiting).await;
        assert_eq!(started.elapsed().as_secs(), 2);
        assert_eq!(
            (pool.in_use(), pool.waiting(), admission.running()),
            (1, 0, 1)
        );
        answer
    };
    let (sent, queued) = tokio::join!(biased; reader.read("local", &request, &sent), queued);
    for (answer, was_sent) in [(sent, true), (queued, false)] {
        assert_eq!(answer.query_id.is_some(), was_sent);
        let error = answer.result.unwrap_err();
        assert_eq!(error.sent, was_sent);
        assert_eq!(error.error.type_name, "ConditionTimeBudgetError");
    }
    assert_eq!(started.elapsed().as_secs(), 4);
    assert_eq!(stalled.0.load(Ordering::SeqCst), 1);
    assert_eq!(
        (
            pool.in_use(),
            pool.waiting(),
            admission.running(),
            admission.waiting()
        ),
        (0, 0, 0, 0)
    );
}

#[test]
fn a_requests_url_quotes_parameters_and_places_compression_after_the_query_id() {
    for (port, secure, base) in [
        (80, false, "http://ch.example/"),
        (443, true, "https://ch.example/"),
        (8123, false, "http://ch.example:8123/"),
        (8443, true, "https://ch.example:8443/"),
    ] {
        let query = vec![
            ("database".into(), "metrics".into()),
            ("query_id".into(), "q".into()),
            ("param_p0".into(), "a b+&é".into()),
        ];
        let mut client = ClientSettings::python_defaults();
        assert_eq!(python_url(&settings(port,secure),&client,&query),format!("{base}?database=metrics&query_id=q&enable_http_compression=1&param_p0=a+b%2B%26%C3%A9"));
        client.compression = false;
        assert_eq!(
            python_url(&settings(port, secure), &client, &query),
            format!("{base}?database=metrics&query_id=q&param_p0=a+b%2B%26%C3%A9")
        );
    }
    assert_eq!(yarl_quote("~é "), "~%C3%A9+");
}
