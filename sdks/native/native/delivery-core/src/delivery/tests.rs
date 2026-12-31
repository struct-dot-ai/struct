//! The sender loop against a scripted local HTTP receiver: the retry rules, timeouts, routing
//! sets and shutdown, with real sockets and real threads.
use super::*;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::AtomicBool;

mod wakes;

/// What the receiver does with one request.
#[derive(Clone, Debug)]
enum Reply {
    Status(u16, Option<&'static str>),
    /// Reads the request and closes without answering.
    Close,
    /// Reads the request and never answers.
    Hang,
}

struct Seen {
    at: Instant,
    body: Vec<u8>,
    connection: usize,
}

struct Receiver {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    stop: Arc<AtomicBool>,
    /// Start probes (`GET`s), answered outside the script.
    probes: Arc<AtomicUsize>,
    accept: Option<std::thread::JoinHandle<()>>,
    /// Every accepted connection, shut down at teardown so no handler stays blocked on one.
    streams: Arc<Mutex<Vec<TcpStream>>>,
    handlers: Arc<Mutex<Vec<std::thread::JoinHandle<()>>>>,
}

/// Picks a reply from a request's body, before the script is consulted; `None` leaves it to the
/// script.
type Matcher = Arc<dyn Fn(&[u8]) -> Option<Reply> + Send + Sync>;

impl Receiver {
    /// Answers requests in order from `script`, then `fallback` for the rest.
    fn start(script: Vec<Reply>, fallback: Reply) -> Self {
        Self::start_matching(script, fallback, None)
    }

    /// `start`, with `matcher` answering the requests whose body it recognises.
    fn start_matching(script: Vec<Reply>, fallback: Reply, matcher: Option<Matcher>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/v1/logs", listener.local_addr().expect("address"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let connections = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let probes = Arc::new(AtomicUsize::new(0));
        let script = Arc::new(Mutex::new(VecDeque::from(script)));
        let streams = Arc::new(Mutex::new(Vec::new()));
        let handlers = Arc::new(Mutex::new(Vec::new()));
        let accept = {
            let (seen, connections, stop, probes) = (
                seen.clone(),
                connections.clone(),
                stop.clone(),
                probes.clone(),
            );
            let (streams, handlers) = (streams.clone(), handlers.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let Ok(stream) = stream else { continue };
                    if let (Ok(mut streams), Ok(clone)) = (streams.lock(), stream.try_clone()) {
                        streams.push(clone);
                    }
                    let id = connections.fetch_add(1, Ordering::Relaxed);
                    let (seen, script, fallback, probes) = (
                        seen.clone(),
                        script.clone(),
                        fallback.clone(),
                        probes.clone(),
                    );
                    let stop = stop.clone();
                    let matcher = matcher.clone();
                    let handler = std::thread::spawn(move || {
                        serve(
                            stream,
                            id,
                            &seen,
                            &script,
                            &fallback,
                            &probes,
                            &stop,
                            matcher.as_ref(),
                        );
                    });
                    if let Ok(mut handlers) = handlers.lock() {
                        handlers.push(handler);
                    }
                }
            })
        };
        Self {
            url,
            seen,
            stop,
            probes,
            accept: Some(accept),
            streams,
            handlers,
        }
    }

    fn requests(&self) -> usize {
        self.seen.lock().map(|seen| seen.len()).unwrap_or(0)
    }
}

impl Drop for Receiver {
    /// Stops accepting, shuts every connection down so no handler stays blocked, and joins every
    /// thread: nothing of the receiver outlives its test.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(
            self.url
                .trim_start_matches("http://")
                .split('/')
                .next()
                .unwrap_or(""),
        );
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
        if let Ok(streams) = self.streams.lock() {
            for stream in streams.iter() {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        }
        let handlers = self
            .handlers
            .lock()
            .map(|mut handlers| std::mem::take(&mut *handlers))
            .unwrap_or_default();
        for handler in handlers {
            let _ = handler.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn serve(
    stream: TcpStream,
    connection: usize,
    seen: &Mutex<Vec<Seen>>,
    script: &Mutex<VecDeque<Reply>>,
    fallback: &Reply,
    probes: &AtomicUsize,
    stop: &AtomicBool,
    matcher: Option<&Matcher>,
) {
    /// However the handler ends, its connection closes: the receiver keeps a copy of it for
    /// teardown, so dropping this one alone would leave the socket open.
    struct Closing(TcpStream);
    impl Drop for Closing {
        fn drop(&mut self) {
            let _ = self.0.shutdown(std::net::Shutdown::Both);
        }
    }
    let _closing = Closing(stream.try_clone().expect("clone"));
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let mut stream = stream;
    loop {
        let mut length = 0_usize;
        let mut line = String::new();
        let mut probe = false;
        // Request line and headers.
        let mut first = true;
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            if line == "\r\n" {
                break;
            }
            if first {
                probe = line.starts_with("GET ");
            } else {
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
            }
            first = false;
        }
        let mut body = vec![0_u8; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        if probe {
            probes.fetch_add(1, Ordering::Relaxed);
            // The start probe: answered as ingest's batch route answers a GET, outside the script.
            if stream
                .write_all(b"HTTP/1.1 405 X\r\nContent-Length: 0\r\n\r\n")
                .is_err()
            {
                return;
            }
            continue;
        }
        let matched = matcher.and_then(|matcher| matcher(&body));
        if let Ok(mut seen) = seen.lock() {
            seen.push(Seen {
                at: Instant::now(),
                body,
                connection,
            });
        }
        let reply = matched.unwrap_or_else(|| {
            script
                .lock()
                .ok()
                .and_then(|mut script| script.pop_front())
                .unwrap_or_else(|| fallback.clone())
        });
        match reply {
            Reply::Status(code, retry_after) => {
                let extra = retry_after
                    .map(|value| format!("Retry-After: {value}\r\n"))
                    .unwrap_or_default();
                let answer = format!("HTTP/1.1 {code} X\r\nContent-Length: 0\r\n{extra}\r\n");
                if stream.write_all(answer.as_bytes()).is_err() {
                    return;
                }
            }
            Reply::Close => return,
            Reply::Hang => {
                // Never answers; ends when the receiver is dropped.
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                return;
            }
        }
    }
}

/// A test batch: a body and a flag set when it settles.
struct TestBatch {
    body: Vec<u8>,
    records: usize,
    owned: Arc<AtomicBool>,
    settled: Arc<AtomicUsize>,
    acknowledged: Arc<AtomicUsize>,
    withdrawn: Arc<AtomicBool>,
    gate_calls: Arc<AtomicUsize>,
    refuse_from: Arc<AtomicUsize>,
}

impl Batch for TestBatch {
    fn send_gate(&self) -> Option<SendGate> {
        let (withdrawn, calls, refuse_from) = (
            Arc::clone(&self.withdrawn),
            Arc::clone(&self.gate_calls),
            Arc::clone(&self.refuse_from),
        );
        Some(Arc::new(move |_| {
            let call = calls.fetch_add(1, Ordering::AcqRel) + 1;
            let from = refuse_from.load(Ordering::Acquire);
            !withdrawn.load(Ordering::Acquire) && (from == 0 || call < from)
        }))
    }
    fn body(&self) -> &[u8] {
        &self.body
    }
    fn records(&self) -> usize {
        self.records
    }
    fn settle(self: Box<Self>) -> bool {
        self.settled.fetch_add(1, Ordering::Relaxed);
        self.owned.swap(false, Ordering::AcqRel)
    }
    fn accepted(&self) {
        self.acknowledged.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct TestSource {
    queue: Mutex<VecDeque<Box<dyn Batch>>>,
    /// Leases of batches taken: (records, owned).
    taken: Mutex<Vec<(usize, Arc<AtomicBool>)>>,
    ready: Condvar,
    closed: AtomicBool,
    settled: Arc<AtomicUsize>,
    /// Batches told the receiver accepted them (`Batch::accepted`).
    acknowledged: Arc<AtomicUsize>,
    takes: AtomicUsize,
    panic_next: AtomicBool,
    /// Set by the test: every batch, taken or not, is withdrawn (its gate refuses).
    withdrawn: Arc<AtomicBool>,
    /// Every batch's gate calls, counted together.
    gate_calls: Arc<AtomicUsize>,
    /// When non-zero, the gate refuses from this call on.
    refuse_from: Arc<AtomicUsize>,
}

impl TestSource {
    fn push(&self, body: &[u8], records: usize) {
        let owned = Arc::new(AtomicBool::new(true));
        if let Ok(mut taken) = self.taken.lock() {
            taken.push((records, owned.clone()));
        }
        if let Ok(mut queue) = self.queue.lock() {
            queue.push_back(Box::new(TestBatch {
                body: body.to_vec(),
                records,
                owned,
                settled: self.settled.clone(),
                acknowledged: self.acknowledged.clone(),
                withdrawn: self.withdrawn.clone(),
                gate_calls: self.gate_calls.clone(),
                refuse_from: self.refuse_from.clone(),
            }));
        }
        self.ready.notify_all();
    }
}

impl Source for TestSource {
    fn take(&self, until: Instant, _seen: u64) -> Option<Box<dyn Batch>> {
        self.takes.fetch_add(1, Ordering::Relaxed);
        let mut queue = self.queue.lock().ok()?;
        loop {
            // Checked after every wake too, so a sender already waiting here can be the one that
            // panics. The lock is let go first, so the panic poisons nothing.
            if self.panic_next.swap(false, Ordering::AcqRel) {
                drop(queue);
                panic!("injected");
            }
            if let Some(batch) = queue.pop_front() {
                return Some(batch);
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            queue = self.ready.wait_timeout(queue, remaining).ok()?.0;
        }
    }
    fn wakes(&self) -> u64 {
        // A wake here closes the source for good, so there is no wake to miss.
        0
    }
    fn drained(&self) -> bool {
        self.closed.load(Ordering::Acquire)
            && self.queue.lock().map(|q| q.is_empty()).unwrap_or(true)
    }
    fn wake(&self) {
        self.closed.store(true, Ordering::Release);
        self.ready.notify_all();
    }
    fn abandon_in_hand(&self) -> (usize, usize) {
        let queued = self.queue.lock().map(|q| q.len()).unwrap_or(0);
        let Ok(taken) = self.taken.lock() else {
            return (0, 0);
        };
        // The first `len - queued` were taken (a FIFO): end those still owned.
        let records = taken
            .iter()
            .take(taken.len().saturating_sub(queued))
            .filter(|(_, owned)| owned.swap(false, Ordering::AcqRel))
            .map(|(records, _)| *records)
            .sum();
        (records, 0)
    }
}

fn fast() -> Policy {
    Policy {
        budget: Duration::from_secs(5),
        initial_backoff: Duration::from_millis(20),
        attempt_base: Duration::from_millis(500),
    }
}

fn delivery(receiver: &Receiver, policy: Policy) -> (Delivery, Arc<TestSource>) {
    let source = Arc::new(TestSource::default());
    let route = Route::new(
        &receiver.url,
        &[("x-key".into(), "k".into())],
        http::COMPACT,
    )
    .expect("route");
    let delivery = Delivery::new(source.clone(), route, policy);
    delivery.set_routing(
        1,
        http::Routing::default()
            .client(Vec::new(), false, http::TEST_USER_AGENT)
            .into(),
    );
    assert_eq!(delivery.start(), SENDERS);
    // One sender first probes the routing set current when it runs. Waited for here, so a test
    // that changes the set next never has the probe go through that set instead (a proxy that
    // holds it would keep the sender from taking a batch). On one CPU the senders often run
    // only after the test has moved on.
    assert!(eventually(Duration::from_secs(5), || delivery
        .stats()
        .probe
        .is_some()));
    (delivery, source)
}

/// A test peer: accepts connections until dropped, each handled on its own thread with a flag
/// that is set when the peer is dropped. Dropping it stops accepting, joins every thread and so
/// closes the listener and every connection.
struct Peer {
    address: String,
    stop: Arc<AtomicBool>,
    accept: Option<std::thread::JoinHandle<()>>,
}

impl Peer {
    fn start(handle: impl Fn(TcpStream, &AtomicBool) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address").to_string();
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let handle = Arc::new(handle);
        let accept = {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut handlers = Vec::new();
                while !stop.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            stream.set_nonblocking(false).expect("blocking");
                            let (stop, handle) = (Arc::clone(&stop), Arc::clone(&handle));
                            handlers.push(std::thread::spawn(move || handle(stream, &stop)));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
                for handler in handlers {
                    let _ = handler.join();
                }
            })
        };
        Self {
            address,
            stop,
            accept: Some(accept),
        }
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(accept) = self.accept.take() {
            let _ = accept.join();
        }
    }
}

/// Waits until `done` holds, at most `limit`.
fn eventually(limit: Duration, done: impl Fn() -> bool) -> bool {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    done()
}

fn count(delivery: &Delivery, outcome: &str) -> u64 {
    delivery
        .stats()
        .outcomes
        .iter()
        .filter(|(name, _, _)| *name == outcome)
        .map(|(_, _, count)| *count)
        .sum()
}

fn shut(delivery: &Delivery) {
    delivery.close(Duration::from_secs(2));
    assert!(delivery.join(Instant::now() + Duration::from_secs(5)));
}

#[test]
fn a_retried_batch_resends_the_same_bytes_until_accepted() {
    let receiver = Receiver::start(
        vec![Reply::Status(503, None), Reply::Status(503, None)],
        Reply::Status(200, None),
    );
    let (delivery, source) = delivery(&receiver, fast());
    source.push(b"one batch", 3);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery, "accepted"
    ) == 3));
    let seen = receiver.seen.lock().expect("seen");
    assert_eq!(seen.len(), 3);
    assert!(seen.iter().all(|s| s.body == b"one batch"));
    drop(seen);
    // Told once, on the answer that accepted it: what its trailer carried may now be dropped.
    assert_eq!(source.acknowledged.load(Ordering::Relaxed), 1);
    shut(&delivery);
}

#[test]
fn a_withdrawn_batch_settles_retired_before_its_next_attempt() {
    let receiver = Receiver::start(vec![], Reply::Status(503, None));
    let (delivery, source) = delivery(&receiver, fast());
    source.push(b"held", 3);
    assert!(eventually(Duration::from_secs(5), || receiver.requests() >= 1));
    source.withdrawn.store(true, Ordering::Release);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery, "retired"
    ) == 3));
    let sent = receiver.requests();
    source.push(b"later", 2);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery, "retired"
    ) == 5));
    assert_eq!(receiver.requests(), sent, "a withdrawn batch is never sent");
    shut(&delivery);
}

/// A batch waiting out a 20-second Retry-After asks its gate every `GATE_SLICE`: withdrawn, it
/// settles `retired` (and lets go of its records) within a second, not at its next attempt.
#[test]
fn a_batch_withdrawn_during_a_long_backoff_is_retired_within_a_gate_slice() {
    let receiver = Receiver::start(vec![], Reply::Status(503, Some("20")));
    let policy = Policy {
        budget: Duration::from_secs(60),
        ..fast()
    };
    let (delivery, source) = delivery(&receiver, policy);
    source.push(b"held", 3);
    assert!(eventually(Duration::from_secs(5), || receiver.requests() >= 1));
    std::thread::sleep(Duration::from_millis(100));
    let withdrawn = Instant::now();
    source.withdrawn.store(true, Ordering::Release);
    assert!(eventually(Duration::from_secs(3), || count(
        &delivery, "retired"
    ) == 3));
    assert!(
        withdrawn.elapsed() < Duration::from_secs(1),
        "{:?}",
        withdrawn.elapsed()
    );
    assert_eq!(receiver.requests(), 1);
    shut(&delivery);
}

/// The gate allows the attempt (call 1) and refuses just before its first write (call 2), as when a
/// withdrawal lands while the attempt connects: nothing reaches the receiver.
#[test]
fn a_batch_withdrawn_while_connecting_writes_nothing() {
    let receiver = Receiver::start(vec![], Reply::Status(200, None));
    let (delivery, source) = delivery(&receiver, fast());
    source.refuse_from.store(2, Ordering::Release);
    source.push(b"connecting", 4);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery, "retired"
    ) == 4));
    assert_eq!(receiver.requests(), 0, "no request was written");
    assert_eq!(
        source.gate_calls.load(Ordering::Acquire),
        2,
        "retired at the first write's refusal, with no backoff or second attempt"
    );
    assert_eq!(
        delivery.stats().last_failure,
        None,
        "a withdrawal is not a network failure"
    );
    shut(&delivery);
}

#[test]
fn a_batch_withdrawn_before_its_final_retry_is_retired_not_exhausted() {
    let receiver = Receiver::start(vec![], Reply::Status(503, None));
    let policy = Policy {
        budget: Duration::from_millis(300),
        ..fast()
    };
    let (delivery, source) = delivery(&receiver, policy);
    // Gate calls: the first attempt's two pass (it gets a 503), the second attempt's first-write
    // check refuses.
    source.refuse_from.store(4, Ordering::Release);
    source.push(b"x", 3);
    assert!(eventually(Duration::from_secs(3), || count(
        &delivery, "retired"
    ) == 3));
    assert_eq!(count(&delivery, "retry_exhausted"), 0);
    assert_eq!(receiver.requests(), 1);
    assert_eq!(delivery.stats().last_failure, Some(Reason::Status(503)));
    shut(&delivery);
}

#[test]
fn the_retry_budget_ends_a_batch_as_retry_exhausted() {
    let receiver = Receiver::start(vec![], Reply::Status(503, None));
    let policy = Policy {
        budget: Duration::from_millis(300),
        ..fast()
    };
    let (delivery, source) = delivery(&receiver, policy);
    let started = Instant::now();
    source.push(b"x", 2);
    assert!(eventually(Duration::from_secs(3), || {
        count(&delivery, "retry_exhausted") == 2
    }));
    assert!(started.elapsed() < Duration::from_secs(2));
    let stats = delivery.stats();
    assert!(stats
        .outcomes
        .iter()
        .any(|(name, cause, _)| *name == "retry_exhausted" && cause == "503"));
    assert_eq!(stats.last_failure, Some(Reason::Status(503)));
    assert!(receiver.requests() >= 2);
    // Never accepted: what its trailer carried is kept for a later batch.
    assert_eq!(source.acknowledged.load(Ordering::Relaxed), 0);
    shut(&delivery);
}

#[test]
fn retry_after_is_waited_out() {
    let receiver = Receiver::start(
        vec![Reply::Status(429, Some("1"))],
        Reply::Status(200, None),
    );
    let (delivery, source) = delivery(&receiver, fast());
    source.push(b"x", 1);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery, "accepted"
    ) == 1));
    let seen = receiver.seen.lock().expect("seen");
    let gap = seen[1].at.duration_since(seen[0].at);
    assert!(gap >= Duration::from_millis(950), "{gap:?}");
    drop(seen);
    shut(&delivery);
}

#[test]
fn a_retry_after_past_the_budget_ends_the_batch_at_once() {
    let receiver = Receiver::start(vec![], Reply::Status(503, Some("120")));
    let (delivery, source) = delivery(&receiver, fast());
    source.push(b"x", 1);
    assert!(eventually(Duration::from_secs(3), || {
        count(&delivery, "retry_exhausted") == 1
    }));
    assert_eq!(receiver.requests(), 1);
    shut(&delivery);
}

#[test]
fn a_permanent_refusal_is_not_retried_and_keeps_earlier_uncertainty() {
    let receiver = Receiver::start(vec![Reply::Status(502, None)], Reply::Status(400, None));
    let (delivery, source) = delivery(&receiver, fast());
    source.push(b"x", 4);
    assert!(eventually(Duration::from_secs(3), || count(
        &delivery, "rejected"
    ) == 4));
    assert_eq!(receiver.requests(), 2);
    assert_eq!(delivery.stats().acceptance_unknown, 4);
    assert_eq!(source.acknowledged.load(Ordering::Relaxed), 0);
    shut(&delivery);
}

#[test]
fn a_request_with_no_answer_is_retried_after_backoff_never_at_once() {
    let receiver = Receiver::start(vec![Reply::Close], Reply::Status(200, None));
    let policy = Policy {
        initial_backoff: Duration::from_millis(400),
        ..fast()
    };
    let (delivery, source) = delivery(&receiver, policy);
    source.push(b"x", 1);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery, "accepted"
    ) == 1));
    let seen = receiver.seen.lock().expect("seen");
    assert_eq!(seen.len(), 2);
    // Equal jitter: at least half the first ceiling.
    assert!(seen[1].at.duration_since(seen[0].at) >= Duration::from_millis(190));
    drop(seen);
    shut(&delivery);
}

#[test]
fn a_stalled_connection_times_out_and_the_batch_is_retried() {
    let receiver = Receiver::start(vec![Reply::Hang], Reply::Status(200, None));
    let policy = Policy {
        attempt_base: Duration::from_millis(300),
        ..fast()
    };
    let (delivery, source) = delivery(&receiver, policy);
    let started = Instant::now();
    source.push(b"x", 1);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery, "accepted"
    ) == 1));
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert_eq!(receiver.requests(), 2);
    shut(&delivery);
}

#[test]
fn the_connection_is_reused_across_a_retryable_answer() {
    let receiver = Receiver::start(vec![Reply::Status(503, None)], Reply::Status(200, None));
    let source = Arc::new(TestSource::default());
    let route = Route::new(&receiver.url, &[], http::COMPACT).expect("route");
    let delivery = Delivery::new(source.clone(), route, fast());
    delivery.set_routing(
        1,
        http::Routing::default()
            .client(Vec::new(), false, http::TEST_USER_AGENT)
            .into(),
    );
    // One sender, so both attempts are its own.
    if let Ok(mut threads) = delivery.threads.lock() {
        let shared = Arc::clone(&delivery.shared);
        threads.push(std::thread::spawn(move || shared.sender(false)));
    }
    source.push(b"x", 1);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery, "accepted"
    ) == 1));
    let seen = receiver.seen.lock().expect("seen");
    assert_eq!(seen[0].connection, seen[1].connection);
    drop(seen);
    shut(&delivery);
}

#[test]
fn every_attempt_uses_the_routing_set_current_when_it_starts() {
    let first = Receiver::start(vec![], Reply::Status(503, None));
    let second = Receiver::start(vec![], Reply::Status(200, None));
    let (delivery, source) = delivery(&first, fast());
    // A proxy is how a set changes the destination: route the second set through `second`.
    source.push(b"x", 1);
    assert!(eventually(Duration::from_secs(3), || first.requests() >= 1));
    let proxy = second.url.trim_end_matches("/v1/logs").to_owned();
    delivery.set_routing(
        2,
        http::Routing {
            proxy: Some(proxy),
            ..Default::default()
        }
        .client(Vec::new(), false, http::TEST_USER_AGENT)
        .into(),
    );
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery, "accepted"
    ) == 1));
    assert!(second.requests() >= 1);
    shut(&delivery);
}

#[test]
fn shutdown_wakes_a_sender_waiting_out_a_long_backoff() {
    let receiver = Receiver::start(vec![], Reply::Status(503, Some("30")));
    let policy = Policy {
        budget: Duration::from_secs(60),
        ..fast()
    };
    let (delivery, source) = delivery(&receiver, policy);
    source.push(b"x", 5);
    assert!(eventually(Duration::from_secs(3), || receiver.requests() == 1));
    let started = Instant::now();
    delivery.close(Duration::from_secs(1));
    assert!(delivery.join(Instant::now() + Duration::from_secs(3)));
    assert!(
        started.elapsed() < Duration::from_millis(500),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(count(&delivery, "shutdown_abandoned"), 5);
    assert_eq!(delivery.in_hand(), 0);
}

#[test]
fn shutdown_is_bounded_by_its_deadline_with_a_hung_receiver() {
    let receiver = Receiver::start(vec![], Reply::Hang);
    let policy = Policy {
        attempt_base: Duration::from_secs(20),
        ..fast()
    };
    let (delivery, source) = delivery(&receiver, policy);
    source.push(b"a", 1);
    source.push(b"b", 1);
    source.push(b"c", 1);
    assert!(eventually(Duration::from_secs(3), || receiver.requests() == 2));
    let started = Instant::now();
    // The senders are still blocked in their attempts at the deadline.
    assert!(!delivery.shutdown(Duration::from_millis(400)));
    let took = started.elapsed();
    assert!(
        took >= Duration::from_millis(350) && took < Duration::from_secs(1),
        "{took:?}"
    );
    // The two in flight are given up at the deadline; the third was never taken.
    assert_eq!(count(&delivery, "shutdown_abandoned"), 2);
    assert_eq!(delivery.stats().acceptance_unknown, 2);
    assert_eq!(source.queue.lock().map(|q| q.len()).unwrap_or(0), 1);
}

#[test]
fn shutdown_notes_only_a_batch_that_may_have_arrived() {
    // One sender is blocked on a hung receiver; the other waits out a 30 s `Retry-After` after a
    // 503, which proves nothing arrived.
    let receiver = Receiver::start(
        vec![Reply::Hang, Reply::Status(503, Some("30"))],
        Reply::Status(200, None),
    );
    let policy = Policy {
        attempt_base: Duration::from_secs(20),
        budget: Duration::from_secs(60),
        ..fast()
    };
    let (delivery, source) = delivery(&receiver, policy);
    source.push(b"a", 2);
    source.push(b"b", 2);
    assert!(eventually(Duration::from_secs(3), || receiver.requests() == 2));
    // The 503 has been read: that sender knows its batch did not arrive.
    assert!(eventually(Duration::from_secs(3), || delivery
        .stats()
        .last_failure
        == Some(Reason::Status(503))));
    assert!(!delivery.shutdown(Duration::from_millis(300)));
    assert_eq!(count(&delivery, "shutdown_abandoned"), 4);
    assert_eq!(delivery.stats().acceptance_unknown, 2);
}

#[test]
fn what_is_queued_is_sent_before_shutdown_ends() {
    let receiver = Receiver::start(vec![], Reply::Status(200, None));
    let (delivery, source) = delivery(&receiver, fast());
    for _ in 0..10 {
        source.push(b"x", 2);
    }
    delivery.close(Duration::from_secs(3));
    assert!(delivery.join(Instant::now() + Duration::from_secs(5)));
    assert_eq!(count(&delivery, "accepted"), 20);
}

#[test]
fn a_panicking_sender_is_counted_and_runs_again() {
    let receiver = Receiver::start(vec![], Reply::Status(200, None));
    let (delivery, source) = delivery(&receiver, fast());
    source.panic_next.store(true, Ordering::Release);
    source.ready.notify_all();
    // Whichever sender takes next panics; push after it has.
    assert!(eventually(Duration::from_secs(3), || {
        source.takes.load(Ordering::Relaxed) >= 1 && !source.panic_next.load(Ordering::Acquire)
    }));
    source.push(b"x", 1);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery, "accepted"
    ) == 1));
    let stats = delivery.stats();
    assert!(stats
        .counters
        .iter()
        .any(|(name, value)| *name == "sender_panics" && *value == 1));
    shut(&delivery);
}

#[test]
fn a_batch_shutdown_already_settled_is_not_counted_twice() {
    let receiver = Receiver::start(vec![], Reply::Status(200, None));
    let source = Arc::new(TestSource::default());
    let route = Route::new(&receiver.url, &[], http::COMPACT).expect("route");
    let delivery = Delivery::new(source.clone(), route, fast());
    delivery.set_routing(
        1,
        http::Routing::default()
            .client(Vec::new(), false, http::TEST_USER_AGENT)
            .into(),
    );
    let owned = Arc::new(AtomicBool::new(false));
    if let Ok(mut taken) = source.taken.lock() {
        taken.push((7, owned.clone()));
    }
    if let Ok(mut queue) = source.queue.lock() {
        queue.push_back(Box::new(TestBatch {
            body: b"x".to_vec(),
            records: 7,
            owned,
            settled: source.settled.clone(),
            acknowledged: source.acknowledged.clone(),
            withdrawn: source.withdrawn.clone(),
            gate_calls: source.gate_calls.clone(),
            refuse_from: source.refuse_from.clone(),
        }));
    }
    delivery.start();
    assert!(eventually(Duration::from_secs(3), || {
        source.settled.load(Ordering::Relaxed) == 1
    }));
    assert_eq!(count(&delivery, "accepted"), 0);
    shut(&delivery);
}

#[test]
fn a_panic_after_shutdown_counted_a_written_batch_counts_it_no_more() {
    let receiver = Receiver::start(vec![], Reply::Status(200, None));
    let source = Arc::new(TestSource::default());
    let route = Route::new(&receiver.url, &[], http::COMPACT).expect("route");
    let delivery = Delivery::new(source, route, fast());
    let shared = Arc::clone(&delivery.shared);
    // Panics run contained, as a sender's do, so the process's panic hook never sees them.
    let unwound = guard::contain(|| {
        let held = Held::new(&shared, 3);
        // An attempt wrote some of it; shutdown's deadline then counts it as possibly delivered.
        held.flag.set_maybe(true);
        assert_eq!(shared.abandon_unwritten(), 3);
        panic!("a sender fault while it still holds the batch");
    });
    assert!(unwound.is_err());
    // The panic notes nothing more: shutdown already counted those three.
    assert_eq!(delivery.stats().acceptance_unknown, 0);
    // A written batch shutdown never reached is noted by the panic, once.
    let unwound = guard::contain(|| {
        let held = Held::new(&shared, 2);
        held.flag.set_maybe(true);
        panic!("a sender fault before any shutdown");
    });
    assert!(unwound.is_err());
    assert_eq!(delivery.stats().acceptance_unknown, 2);
}

#[test]
fn an_inherited_delivery_does_nothing_in_a_child() {
    let receiver = Receiver::start(vec![], Reply::Status(200, None));
    let source = Arc::new(TestSource::default());
    let route = Route::new(&receiver.url, &[], http::COMPACT).expect("route");
    let delivery = Delivery::new(source, route, fast());
    // As a forked child would see it: the generation has moved past the one it was made in.
    let inherited = Delivery {
        shared: Arc::new(Shared {
            armed: delivery.shared.armed.wrapping_sub(1),
            source: Arc::new(TestSource::default()),
            route: Route::new(&receiver.url, &[], http::COMPACT).expect("route"),
            policy: fast(),
            routing: Mutex::new(None),
            halt: Mutex::new(None),
            halted: Condvar::new(),
            tally: Mutex::new(Tally::default()),
            last_success_ms: AtomicU64::new(0),
            last_success_at: AtomicU64::new(0),
            in_hand: AtomicUsize::new(0),
            holds: Mutex::new(Vec::new()),
            next_hold: AtomicU64::new(0),
            attempts: AtomicU64::new(0),
            batches: AtomicU64::new(0),
            panics: AtomicU64::new(0),
            spawn_failures: AtomicU64::new(0),
            rng: AtomicU64::new(1),
        }),
        threads: Mutex::new(Vec::new()),
        senders: SENDERS,
        health: None,
    };
    assert_eq!(inherited.start(), 0);
    assert!(inherited.join(Instant::now()));
}

#[test]
fn a_redirect_is_refused_not_retried() {
    let receiver = Receiver::start(vec![Reply::Status(307, None)], Reply::Status(200, None));
    let (delivery, source) = delivery(&receiver, fast());
    source.push(b"x", 2);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery, "rejected"
    ) == 2));
    assert_eq!(receiver.requests(), 1);
    assert_eq!(delivery.stats().last_failure, Some(Reason::Status(307)));
    shut(&delivery);
}

#[test]
fn an_older_routing_set_never_replaces_a_newer_one() {
    let receiver = Receiver::start(vec![], Reply::Status(200, None));
    let (delivery, _source) = delivery(&receiver, fast());
    let client =
        || Arc::new(http::Routing::default().client(Vec::new(), false, http::TEST_USER_AGENT));
    delivery.set_routing(5, client());
    delivery.set_routing(3, client());
    assert_eq!(
        delivery.shared.current().map(|(version, _)| version),
        Some(5)
    );
    delivery.set_routing(6, client());
    assert_eq!(
        delivery.shared.current().map(|(version, _)| version),
        Some(6)
    );
    shut(&delivery);
}

#[test]
fn a_closed_source_ends_the_senders_with_no_deadline_set() {
    let receiver = Receiver::start(vec![], Reply::Status(200, None));
    let (delivery, source) = delivery(&receiver, fast());
    source.push(b"x", 1);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery, "accepted"
    ) == 1));
    // The source closes without `close`: the senders end instead of looping.
    source.wake();
    assert!(delivery.join(Instant::now() + Duration::from_secs(2)));
    assert!(source.takes.load(Ordering::Relaxed) < 100);
}

#[test]
fn a_refused_proxy_was_not_delivered() {
    let closed = TcpListener::bind("127.0.0.1:0").expect("bind");
    let proxy = format!("http://{}", closed.local_addr().expect("address"));
    drop(closed);
    let receiver = Receiver::start(vec![], Reply::Status(200, None));
    let (delivery, source) = delivery(
        &receiver,
        Policy {
            budget: Duration::from_millis(300),
            ..fast()
        },
    );
    let routing = http::Routing {
        proxy: Some(proxy),
        ..http::Routing::default()
    };
    delivery.set_routing(
        2,
        Arc::new(routing.client(Vec::new(), false, http::TEST_USER_AGENT)),
    );
    source.push(b"x", 4);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery,
        "retry_exhausted"
    ) == 4));
    assert_eq!(receiver.requests(), 0);
    let stats = delivery.stats();
    assert_eq!(stats.acceptance_unknown, 0);
    assert!(matches!(
        stats.last_failure,
        Some(Reason::Proxy | Reason::ConnectionRefused)
    ));
    shut(&delivery);
}

#[test]
fn twelve_thousand_records_each_get_exactly_one_outcome_under_mixed_answers() {
    // 300 batches of 40 against answers cycling through acceptance, retryable and final
    // refusals, closed connections and partial success, with a short budget.
    let script: Vec<Reply> = (0..2000)
        .map(|i| match i % 7 {
            0 | 3 => Reply::Status(503, None),
            1 => Reply::Status(400, None),
            2 => Reply::Close,
            4 => Reply::Status(429, Some("0")),
            _ => Reply::Status(200, None),
        })
        .collect();
    let receiver = Receiver::start(script, Reply::Status(200, None));
    let (delivery, source) = delivery(
        &receiver,
        Policy {
            budget: Duration::from_millis(200),
            initial_backoff: Duration::from_millis(5),
            attempt_base: Duration::from_millis(500),
        },
    );
    for batch in 0..300_u32 {
        source.push(&batch.to_le_bytes(), 40);
    }
    assert!(eventually(Duration::from_secs(60), || source
        .settled
        .load(Ordering::Relaxed)
        == 300));
    let stats = delivery.stats();
    let total: u64 = stats.outcomes.iter().map(|(_, _, n)| *n).sum();
    assert_eq!(total, 12_000);
    assert!(stats.acceptance_unknown <= total);
    // A sender settles a batch before it drops its hold, so the last hold can outlive `settled`.
    assert!(eventually(Duration::from_secs(5), || delivery.in_hand() == 0));
    assert_eq!(delivery.shared.maybe_in_hand(), 0);
    shut(&delivery);
}

#[test]
fn a_proxy_that_trickles_its_answer_is_held_to_the_attempt() {
    // Reads the CONNECT, then sends one byte every 50 ms and never finishes its answer.
    let peer = Peer::start(|mut stream, stop| {
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
            line.clear();
        }
        // A valid status line, then a header that never ends: each byte is progress, so only an
        // absolute end stops the read.
        if stream.write_all(b"HTTP/1.1 200 OK\r\nX-Slow: ").is_err() {
            return;
        }
        for _ in 0..200 {
            if stop.load(Ordering::Acquire) || stream.write_all(b"a").is_err() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    let proxy = format!("http://{}", peer.address);
    let receiver = Receiver::start(vec![], Reply::Status(200, None));
    let (delivery, source) = delivery(
        &receiver,
        Policy {
            budget: Duration::from_millis(300),
            initial_backoff: Duration::from_millis(20),
            attempt_base: Duration::from_millis(300),
        },
    );
    let routing = http::Routing {
        proxy: Some(proxy),
        ..http::Routing::default()
    };
    delivery.set_routing(
        2,
        Arc::new(routing.client(Vec::new(), false, http::TEST_USER_AGENT)),
    );
    let started = Instant::now();
    source.push(b"x", 1);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery,
        "retry_exhausted"
    ) == 1));
    // Connecting may take half of the 1.3 s attempt (300 ms, plus 1 s for the body's first
    // 64 KiB): the tunnel is given up at 650 ms, not the 1.3 s attempt or the 10 s the proxy
    // keeps trickling for.
    assert!(
        started.elapsed() < Duration::from_millis(1250),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(delivery.stats().acceptance_unknown, 0);
    assert_eq!(receiver.requests(), 0);
    shut(&delivery);
}

#[test]
fn the_start_probe_is_answered_once_and_ages_follow_outcomes() {
    let receiver = Receiver::start(vec![Reply::Status(503, None)], Reply::Status(200, None));
    let (delivery, source) = delivery(&receiver, fast());
    // A reachable batch route answers the probe's GET (405 here, as ingest does): `Ok`.
    assert!(eventually(Duration::from_secs(3), || delivery
        .stats()
        .probe
        == Some(Ok(()))));
    let stats = delivery.stats();
    assert!(stats.success_age.is_none() && stats.failure_age.is_none());
    source.push(b"x", 1);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery, "accepted"
    ) == 1));
    let stats = delivery.stats();
    assert!(stats.success_age.is_some_and(|age| age < 5.0));
    assert!(stats.failure_age.is_some_and(|age| age < 5.0));
    assert_eq!(stats.last_failure, Some(Reason::Status(503)));
    // The probe is not a batch: the receiver's script saw only the two batch attempts, and one
    // probe for the two senders.
    assert_eq!(receiver.requests(), 2);
    assert_eq!(receiver.probes.load(Ordering::Relaxed), 1);
    shut(&delivery);
}

#[test]
fn a_dropped_owner_ends_its_senders_and_shutdown_releases_the_pool() {
    let receiver = Receiver::start(vec![], Reply::Status(200, None));
    let (closed, source) = delivery(&receiver, fast());
    source.push(b"x", 1);
    assert!(eventually(Duration::from_secs(5), || count(
        &closed, "accepted"
    ) == 1));
    let shared = Arc::downgrade(&closed.shared);
    // Shutdown lets go of the routing set's client.
    closed.close(Duration::from_secs(1));
    assert!(closed.finish());
    closed.release_routing();
    assert!(closed.shared.current().is_none());
    drop(closed);
    // Nothing holds the shared state once both senders ended.
    assert!(eventually(Duration::from_secs(2), || shared.strong_count() == 0));
    // An owner dropped with no shutdown at all: its senders, waiting on an empty source, end too.
    let (unattended, _source) = delivery(&receiver, fast());
    let shared = Arc::downgrade(&unattended.shared);
    std::thread::sleep(Duration::from_millis(50));
    drop(unattended);
    assert!(eventually(Duration::from_secs(2), || shared.strong_count() == 0));
}

#[test]
fn shutdown_does_not_note_a_batch_still_connecting() {
    // A proxy that takes the CONNECT and never answers: the sender is held, nothing was written.
    let peer = Peer::start(|stream, stop| {
        while !stop.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(5));
        }
        drop(stream);
    });
    let proxy = format!("http://{}", peer.address);
    let receiver = Receiver::start(vec![], Reply::Status(200, None));
    let (delivery, source) = delivery(
        &receiver,
        Policy {
            budget: Duration::from_secs(60),
            initial_backoff: Duration::from_millis(20),
            attempt_base: Duration::from_secs(20),
        },
    );
    let routing = http::Routing {
        proxy: Some(proxy),
        ..http::Routing::default()
    };
    delivery.set_routing(
        2,
        Arc::new(routing.client(Vec::new(), false, http::TEST_USER_AGENT)),
    );
    source.push(b"a", 2);
    source.push(b"b", 2);
    assert!(eventually(Duration::from_secs(3), || delivery.in_hand() == 2));
    std::thread::sleep(Duration::from_millis(100));
    assert!(!delivery.shutdown(Duration::from_millis(100)));
    assert_eq!(count(&delivery, "shutdown_abandoned"), 4);
    assert_eq!(delivery.stats().acceptance_unknown, 0);
    assert_eq!(receiver.requests(), 0);
}

/// A source that never closes: `wake` only moves a count, as the ring's does. Its `wakes` can
/// run a hook once, to land a `close` exactly between a sender's two reads.
#[derive(Default)]
struct CountingSource {
    count: Mutex<u64>,
    moved: Condvar,
    hook: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Source for CountingSource {
    fn take(&self, until: Instant, seen: u64) -> Option<Box<dyn Batch>> {
        let mut count = self.count.lock().ok()?;
        while *count == seen {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            count = self.moved.wait_timeout(count, left).ok()?.0;
        }
        None
    }
    fn wakes(&self) -> u64 {
        let hook = self.hook.lock().ok().and_then(|mut hook| hook.take());
        if let Some(hook) = hook {
            hook();
        }
        self.count.lock().map(|count| *count).unwrap_or(0)
    }
    fn drained(&self) -> bool {
        false
    }
    fn wake(&self) {
        if let Ok(mut count) = self.count.lock() {
            *count += 1;
        }
        self.moved.notify_all();
    }
    fn abandon_in_hand(&self) -> (usize, usize) {
        (0, 0)
    }
}

#[test]
fn a_sender_reads_the_wake_count_before_its_deadline() {
    // Shutdown lands inside a sender's read of the wake count. Read before the deadline, the
    // deadline is then seen and the sender ends; read after it, the sender would take with a
    // count that already includes shutdown's wake and sleep out its hour.
    let receiver = Receiver::start(vec![], Reply::Status(200, None));
    let source = Arc::new(CountingSource::default());
    let route = Route::new(&receiver.url, &[], http::COMPACT).expect("route");
    let delivery = Arc::new(Delivery::new(source.clone(), route, fast()));
    delivery.set_routing(
        1,
        http::Routing::default()
            .client(Vec::new(), false, http::TEST_USER_AGENT)
            .into(),
    );
    assert_eq!(delivery.start(), SENDERS);
    let running = |delivery: &Delivery| {
        delivery
            .stats()
            .counters
            .iter()
            .find(|(name, _)| *name == "senders")
            .map_or(0, |(_, count)| *count)
    };
    assert!(eventually(Duration::from_secs(2), || running(&delivery) == 2));
    // Both senders are waiting. The hook closes delivery the next time a sender reads the
    // count; a plain wake (which closes nothing) sends them round to read it.
    let closing = Arc::downgrade(&delivery);
    if let Ok(mut hook) = source.hook.lock() {
        *hook = Some(Box::new(move || {
            if let Some(delivery) = closing.upgrade() {
                delivery.close(Duration::ZERO);
            }
        }));
    }
    source.wake();
    assert!(eventually(Duration::from_secs(3), || running(&delivery) == 0));
}

#[test]
fn a_probe_that_cannot_connect_names_its_reason() {
    let closed = TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}/v1/logs", closed.local_addr().expect("address"));
    drop(closed);
    let source = Arc::new(TestSource::default());
    let route = Route::new(&url, &[], http::COMPACT).expect("route");
    let delivery = Delivery::new(source, route, fast());
    delivery.set_routing(
        1,
        http::Routing::default()
            .client(Vec::new(), false, http::TEST_USER_AGENT)
            .into(),
    );
    assert_eq!(delivery.start(), SENDERS);
    assert!(eventually(Duration::from_secs(3), || delivery
        .stats()
        .probe
        .is_some()));
    assert_eq!(delivery.stats().probe, Some(Err(Reason::ConnectionRefused)));
    shut(&delivery);
}

/// The real compact ring as delivery's source, sending to a receiver that fails three times and
/// then accepts: the per-definition refusal counters ride every retry of the batch that carries
/// them, unchanged, and the retired ones go once that batch is accepted. The trailer stays within
/// its 64 KiB however many definitions refused, and only the latest 256 retired definitions are
/// kept. Prints each request's trailer, for the record.
#[test]
fn refusal_counters_ride_every_retry_of_a_compact_batch_and_the_retired_go_once_it_is_accepted() {
    use crate::event_budget::Budget;
    use crate::event_compact::tests::{big_record, plan, plan_in, record, resource};
    use crate::event_compact::{CompactPlan, CompactRecord};
    use crate::event_queue::{EventQueue, Limits, Offered, PlanSlot, RingSource};
    use crate::testing::Held as _;
    use std::collections::HashSet;
    use struct_observation_codec::format2::{self, MAX_REFUSAL_BYTES, MAX_TRAILER_BYTES};

    let budget = Arc::new(Budget::new(10_000, 1 << 26));
    // Records over 1 kB are refused `record_too_large`.
    let queue = EventQueue::new_compact(
        budget,
        Limits {
            record_bytes: 1024,
            batch_records: 4096,
            batch_bytes: 1 << 25,
            delay: Duration::ZERO,
        },
        resource(),
        Arc::new(std::sync::atomic::AtomicU64::new(0)),
        crate::testing::host_reasons,
    )
    .expect("ring");
    let epoch = |plan: &CompactPlan| plan.counters.get().expect("registered").epoch;
    let register = |plan: &Arc<CompactPlan>| queue.register_plan(Arc::clone(plan)).expect("slot");
    let handled = |record: &CompactRecord, slot: &PlanSlot| {
        assert!(matches!(
            queue.offer_compact(record, slot.slot(), slot.plan()),
            Offered::Handled
        ));
    };
    // Offered until admitted: the keeper may be late to provision under load.
    let admit = |record: CompactRecord, slot: &PlanSlot| {
        let before = queue.stats()["admitted"];
        assert!(eventually(Duration::from_secs(5), || {
            handled(&record, slot);
            queue.stats()["admitted"] > before
        }));
    };
    let anchor = plan();
    let anchor_slot = register(&anchor);
    // 300 definitions refuse a record each and go: past 256 kept, the oldest 44 are dropped.
    let mut retired = Vec::new();
    let gone: Vec<(Arc<CompactPlan>, PlanSlot)> = (0..300)
        .map(|index| {
            let plan = plan_in(&format!("r{index}"));
            let slot = register(&plan);
            handled(&big_record(&plan, 0), &slot);
            retired.push(epoch(&plan));
            (plan, slot)
        })
        .collect();
    drop(gone);
    // Their slots free now, so their counters are retired before the first batch is built.
    queue.collect_retired_plans(true);
    // 2,000 live definitions refuse one each: more counters than one trailer's 64 KiB.
    let live: Vec<(Arc<CompactPlan>, PlanSlot)> = (0..2000)
        .map(|index| {
            let plan = plan_in(&format!("l{index}"));
            let slot = register(&plan);
            handled(&big_record(&plan, 0), &slot);
            (plan, slot)
        })
        .collect();
    let live_epochs: HashSet<u64> = live.iter().map(|(plan, _)| epoch(plan)).collect();
    let kept: HashSet<u64> = retired[44..].iter().copied().collect();
    let dropped: HashSet<u64> = retired[..44].iter().copied().collect();

    let receiver = Receiver::start(
        vec![
            Reply::Status(503, None),
            Reply::Status(503, None),
            Reply::Status(503, None),
        ],
        Reply::Status(200, None),
    );
    let route = Route::new(&receiver.url, &[], http::COMPACT).expect("route");
    // As the owner starts Rust delivery: the ring keeper wakes waiting senders.
    queue.connect_reader();
    let delivery = Delivery::new(Arc::new(RingSource(Arc::clone(&queue))), route, fast());
    delivery.set_routing(
        1,
        http::Routing::default()
            .client(Vec::new(), false, http::TEST_USER_AGENT)
            .into(),
    );
    assert_eq!(delivery.start(), SENDERS);
    // One batch, refused three times and then accepted; then another.
    admit(record(&anchor, 1, 1), &anchor_slot);
    assert!(eventually(Duration::from_secs(10), || receiver.requests() >= 4));
    // The receiver records a request before it answers: the next batch is admitted only once the
    // sender has the acceptance, so its trailer is built after the acknowledgement.
    assert!(eventually(Duration::from_secs(10), || count(
        &delivery, "accepted"
    ) == 1));
    admit(record(&anchor, 2, 1), &anchor_slot);
    assert!(
        eventually(Duration::from_secs(10), || receiver.requests() >= 5),
        "{} requests; queue {:?}; delivery {:?}",
        receiver.requests(),
        queue.stats(),
        delivery.stats().counters,
    );
    shut(&delivery);

    let bodies: Vec<Vec<u8>> = receiver
        .seen
        .lock()
        .expect("seen")
        .iter()
        .map(|seen| seen.body.clone())
        .collect();
    assert_eq!(
        bodies.len(),
        5,
        "three refusals, the retry accepted, the next batch"
    );
    let statuses = [503, 503, 503, 200, 200];
    let mut trailers = Vec::new();
    for (index, body) in bodies.iter().enumerate() {
        let mut raw = Vec::new();
        flate2::read::GzDecoder::new(body.as_slice())
            .read_to_end(&mut raw)
            .expect("gzip");
        let batch = format2::parse(&raw).expect("a format 2 batch");
        let header = &batch.header;
        let trailer_bytes = header.as_bytes().len() - header.record_header_bytes().len();
        let epochs: HashSet<u64> = header.refusal_counters().map(|c| c.epoch).collect();
        let reasons: Vec<(String, u64)> = header
            .refusal_reasons()
            .map(|(reason, count)| (reason.to_string(), count))
            .collect();
        println!(
            "request {}: status {}, sequence {}, trailer {} bytes, {} counters: {} of the 256 kept retired, {} of the 44 dropped, {} live; reason totals {:?}",
            index + 1,
            statuses[index],
            header.sequence,
            trailer_bytes,
            header.refusal_counter_count(),
            epochs.intersection(&kept).count(),
            epochs.intersection(&dropped).count(),
            epochs.intersection(&live_epochs).count(),
            reasons,
        );
        assert!(trailer_bytes <= MAX_TRAILER_BYTES, "{trailer_bytes}");
        assert!(
            trailer_bytes > MAX_REFUSAL_BYTES / 2,
            "a full trailer: {trailer_bytes}"
        );
        assert!(reasons.contains(&("record_too_large".to_string(), 2300)));
        assert!(epochs.is_disjoint(&dropped), "request {}", index + 1);
        let carried_live = epochs.intersection(&live_epochs).count();
        assert!(carried_live > 0 && carried_live < live_epochs.len());
        trailers.push(epochs);
    }
    // Every attempt of the first batch sent the same bytes, every kept retired counter in them.
    assert!(bodies[..4].iter().all(|body| *body == bodies[0]));
    assert!(kept.is_subset(&trailers[0]));
    // Accepted: the next batch carries no retired counter; live ones go on in turn.
    assert!(
        trailers[4].is_disjoint(&kept),
        "{:?}",
        trailers[4].intersection(&kept).count()
    );
    drop(live);
}

/// A system suspend past the host's permit, simulated by moving the suspend-aware clock 15 s
/// ahead (`BOOT_AHEAD`) while `Instant`, which a suspend stops on Linux, barely moves: two
/// batches held between 503 retries (20 s `Retry-After` each) and one queued settle `retired`
/// within a gate slice, with no further request, and release their budget. After a renewed
/// permit, a fresh record is delivered.
#[test]
fn a_suspend_past_the_permit_retires_held_and_queued_records_without_sending() {
    use crate::event_budget::Budget;
    use crate::event_compact::tests::{plan, record, resource};
    use crate::event_queue::{EventQueue, Limits, Offered, RingSource, BOOT_AHEAD};
    use crate::testing::Held as _;
    let queue = EventQueue::new_compact(
        Arc::new(Budget::new(100, 1 << 20)),
        Limits {
            record_bytes: 1024,
            batch_records: 1,
            batch_bytes: 1 << 20,
            delay: Duration::ZERO,
        },
        resource(),
        Arc::new(std::sync::atomic::AtomicU64::new(0)),
        crate::testing::host_reasons,
    )
    .expect("ring");
    let receiver = Receiver::start(
        vec![
            Reply::Status(503, Some("20")),
            Reply::Status(503, Some("20")),
        ],
        Reply::Status(200, None),
    );
    let route = Route::new(&receiver.url, &[], http::COMPACT).expect("route");
    queue.connect_reader();
    let policy = Policy {
        budget: Duration::from_secs(60),
        ..fast()
    };
    let delivery = Delivery::new(Arc::new(RingSource(Arc::clone(&queue))), route, policy);
    delivery.set_routing(
        1,
        http::Routing::default()
            .client(Vec::new(), false, http::TEST_USER_AGENT)
            .into(),
    );
    assert_eq!(delivery.start(), SENDERS);
    let anchor = plan();
    let slot = queue.register_plan(Arc::clone(&anchor)).expect("slot");
    let admit = |value: i64| {
        let before = queue.stats()["admitted"];
        assert!(eventually(Duration::from_secs(5), || {
            matches!(
                queue.offer_compact(&record(&anchor, value, 1), slot.slot(), slot.plan()),
                Offered::Handled
            ) && queue.stats()["admitted"] > before
        }));
    };
    queue.permit(Duration::from_secs(10));
    admit(1);
    admit(2);
    assert!(eventually(Duration::from_secs(5), || receiver.requests() >= 2));
    admit(3);
    assert_eq!(queue.stats()["outstanding_records"], 3);
    let suspended = Instant::now();
    BOOT_AHEAD.fetch_add(15_000_000_000, Ordering::AcqRel);
    assert!(eventually(Duration::from_secs(2), || count(
        &delivery, "retired"
    ) == 3));
    assert!(
        suspended.elapsed() < Duration::from_secs(1),
        "{:?}",
        suspended.elapsed()
    );
    assert_eq!(receiver.requests(), 2, "no request after the permit ended");
    assert_eq!(queue.stats()["outstanding_records"], 0);
    assert_eq!(queue.stats()["outstanding_bytes"], 0);
    queue.permit(Duration::from_secs(10));
    admit(4);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery, "accepted"
    ) == 1));
    assert_eq!(receiver.requests(), 3);
    shut(&delivery);
}

/// The host's gates hold captured data only. With data's permit ended, its records withdrawn, or
/// its first write refused by the host's fence, data settles `retired` without a write, while a
/// health record offered beside it is sent once and accepted.
#[test]
fn health_is_sent_while_the_hosts_gates_retire_captured_data() {
    use crate::event_budget::Budget;
    use crate::event_compact::tests::{plan, record, resource};
    use crate::event_compact::{BuiltinValue, CompactPlan};
    use crate::event_queue::{EventQueue, HealthLimits, HealthSource, Limits, Offered, RingSource};
    use crate::testing::Held as _;
    use struct_observation_codec::format2::health;
    for gate in ["permit", "withdraw", "fence"] {
        let queue = EventQueue::new_compact(
            Arc::new(Budget::new(100, 1 << 20)),
            Limits {
                record_bytes: 1024,
                batch_records: 16,
                batch_bytes: 1 << 20,
                delay: Duration::ZERO,
            },
            resource(),
            Arc::new(std::sync::atomic::AtomicU64::new(0)),
            crate::testing::host_reasons,
        )
        .expect("ring");
        queue.attach_health(HealthLimits {
            records: 16,
            bytes: 1 << 16,
            delay: Duration::ZERO,
        });
        let condition = queue
            .register_plan(Arc::new(
                CompactPlan::builtin(health::condition(), queue.compact_resource()).unwrap(),
            ))
            .unwrap();
        let anchor = plan();
        let slot = queue.register_plan(Arc::clone(&anchor)).expect("slot");
        let receiver = Receiver::start(vec![], Reply::Status(200, None));
        let route = Route::new(&receiver.url, &[], http::COMPACT).expect("route");
        queue.connect_reader();
        let delivery = Delivery::with_health(
            Arc::new(RingSource(Arc::clone(&queue))),
            route,
            fast(),
            1,
            Arc::new(HealthSource(Arc::clone(&queue))),
            fast(),
        );
        delivery.set_routing(
            1,
            http::Routing::default()
                .client(Vec::new(), false, http::TEST_USER_AGENT)
                .into(),
        );
        match gate {
            "permit" => queue.permit_until(0, Duration::from_secs(60)),
            _ => queue.fence_on(true),
        }
        delivery.start_lanes();
        assert!(eventually(Duration::from_secs(5), || delivery
            .stats()
            .probe
            .is_some()));
        assert!(eventually(Duration::from_secs(5), || {
            let before = queue.stats()["admitted"];
            matches!(
                queue.offer_compact(&record(&anchor, 1, 1), slot.slot(), slot.plan()),
                Offered::Handled
            ) && queue.stats()["admitted"] > before
        }));
        let report = condition
            .plan()
            .builtin_record(&[
                BuiltinValue::Str("obs-1"),
                BuiltinValue::Str("binding:obs-1"),
                BuiltinValue::Str("recovered"),
                BuiltinValue::Str(""),
                BuiltinValue::Int(1),
                BuiltinValue::Int(0),
            ])
            .unwrap();
        assert!(queue.offer_health(&condition, &report));
        // Health does not wait on the host: it is accepted while data is still held.
        assert!(
            eventually(Duration::from_secs(5), || health_count(
                &delivery, "accepted"
            ) == 1),
            "{gate}"
        );
        match gate {
            "withdraw" => {
                // Withdrawn while the data batch waits at its first write; the host then lets
                // it go ahead, and the withdrawal still holds it back.
                let asked = queue.fence_wait(Duration::from_secs(5)).expect("asked");
                queue.withdraw();
                queue.fence_answer(asked, true);
            }
            "fence" => {
                let asked = queue.fence_wait(Duration::from_secs(5)).expect("asked");
                queue.fence_answer(asked, false);
            }
            _ => {}
        }
        assert!(
            eventually(Duration::from_secs(5), || count(&delivery, "retired") == 1),
            "{gate}"
        );
        assert_eq!(
            receiver.requests(),
            1,
            "{gate}: only the health batch was written"
        );
        assert_eq!(count(&delivery, "accepted"), 0, "{gate}");
        shut(&delivery);
        assert_eq!(health_count(&delivery, "accepted"), 1, "{gate}");
    }
}

#[test]
fn a_health_batch_shutdown_reaches_before_its_sender_takes_it_is_lost_once_and_never_sent() {
    use crate::event_budget::Budget;
    use crate::event_compact::tests::resource;
    use crate::event_compact::{BuiltinValue, CompactPlan};
    use crate::event_queue::{EventQueue, HealthLimits, HealthSource, Limits, RingSource};
    use struct_observation_codec::format2::health;
    // Stopped while framed or compressed, or before its sender takes it; or taken and sent.
    for step in ["compress", "claim", "sent"] {
        let queue = EventQueue::new_compact(
            Arc::new(Budget::new(100, 1 << 20)),
            Limits {
                record_bytes: 1024,
                batch_records: 16,
                batch_bytes: 1 << 20,
                delay: Duration::ZERO,
            },
            resource(),
            Arc::new(AtomicU64::new(0)),
            crate::testing::host_reasons,
        )
        .expect("ring");
        queue.attach_health(HealthLimits {
            records: 16,
            bytes: 1 << 16,
            delay: Duration::ZERO,
        });
        let condition = queue
            .register_plan(Arc::new(
                CompactPlan::builtin(health::condition(), queue.compact_resource()).unwrap(),
            ))
            .unwrap();
        let receiver = Receiver::start(
            vec![],
            if step == "sent" {
                Reply::Hang
            } else {
                Reply::Status(200, None)
            },
        );
        let route = Route::new(&receiver.url, &[], http::COMPACT).expect("route");
        queue.connect_reader();
        let delivery = Delivery::with_health(
            Arc::new(RingSource(Arc::clone(&queue))),
            route,
            fast(),
            1,
            Arc::new(HealthSource(Arc::clone(&queue))),
            fast(),
        );
        delivery.set_routing(
            1,
            http::Routing::default()
                .client(Vec::new(), false, http::TEST_USER_AGENT)
                .into(),
        );
        delivery.start_lanes();
        assert!(eventually(Duration::from_secs(5), || delivery
            .stats()
            .probe
            .is_some()));
        if step != "sent" {
            queue.pause_health_at(Some(step));
        }
        let report = condition
            .plan()
            .builtin_record(&[
                BuiltinValue::Str("obs-1"),
                BuiltinValue::Str("binding:obs-1"),
                BuiltinValue::Str("recovered"),
                BuiltinValue::Str(""),
                BuiltinValue::Int(1),
                BuiltinValue::Int(0),
            ])
            .unwrap();
        assert!(queue.offer_health(&condition, &report));
        if step == "sent" {
            assert!(eventually(Duration::from_secs(5), || receiver.requests() == 1));
        } else {
            assert!(queue.health_paused(Duration::from_secs(5)), "{step}");
        }
        queue.close();
        let began = Instant::now();
        delivery.close(Duration::from_millis(200));
        assert!(!delivery.finish(), "{step}: its sender is still stopped");
        let took = began.elapsed();
        assert!(
            took >= Duration::from_millis(190) && took < Duration::from_secs(2),
            "{step}: {took:?}"
        );
        let lost = |queue: &EventQueue| queue.stats()["health_shutdown_abandoned"];
        let at_deadline = (lost(&queue), health_count(&delivery, "shutdown_abandoned"));
        queue.pause_health_at(None);
        assert!(
            delivery.join(Instant::now() + Duration::from_secs(5)),
            "{step}"
        );
        let stats = queue.stats();
        assert_eq!(
            (
                stats["health_queued_records"],
                stats["health_in_flight_records"]
            ),
            (0, 0),
            "{step}"
        );
        // The same counts once the sender went on: nothing counted twice.
        let after = (lost(&queue), health_count(&delivery, "shutdown_abandoned"));
        assert_eq!(after, at_deadline, "{step}");
        let outcomes: u64 = delivery
            .stats()
            .health
            .map_or(0, |health| health.outcomes.iter().map(|(_, _, n)| n).sum());
        if step == "sent" {
            // Its sender held it: an export outcome, as before.
            assert_eq!(
                (after, outcomes, receiver.requests()),
                ((0, 1), 1, 1),
                "{step}"
            );
        } else {
            // A loss before export, and no request.
            assert_eq!(
                (after, outcomes, receiver.requests()),
                ((1, 0), 0, 0),
                "{step}"
            );
        }
    }
}

/// A delivery with the health lane: `data_senders` data senders over one test source, and the
/// health sender over another.
fn lanes(
    receiver: &Receiver,
    data_policy: Policy,
    data_senders: usize,
    health_policy: Policy,
) -> (Delivery, Arc<TestSource>, Arc<TestSource>) {
    let (data, health) = (
        Arc::new(TestSource::default()),
        Arc::new(TestSource::default()),
    );
    let route = Route::new(&receiver.url, &[], http::COMPACT).expect("route");
    let delivery = Delivery::with_health(
        data.clone(),
        route,
        data_policy,
        data_senders,
        health.clone(),
        health_policy,
    );
    delivery.set_routing(
        1,
        http::Routing::default()
            .client(Vec::new(), false, http::TEST_USER_AGENT)
            .into(),
    );
    assert_eq!(
        delivery.start_lanes(),
        Started {
            data: data_senders,
            health: 1
        }
    );
    assert!(eventually(Duration::from_secs(5), || delivery
        .stats()
        .probe
        .is_some()));
    (delivery, data, health)
}

/// Health batches' bodies start with `health`; anything else is data.
fn health_body(body: &[u8]) -> bool {
    body.starts_with(b"health")
}

fn health_count(delivery: &Delivery, outcome: &str) -> u64 {
    delivery.stats().health.map_or(0, |health| {
        health
            .outcomes
            .iter()
            .filter(|(name, _, _)| *name == outcome)
            .map(|(_, _, count)| *count)
            .sum()
    })
}

#[test]
fn the_data_sender_count_is_the_hosts_and_new_keeps_two_with_no_health_sender() {
    let receiver = Receiver::start(vec![], Reply::Status(200, None));
    let (delivery, _, _) = lanes(&receiver, fast(), 1, fast());
    assert!(delivery.stats().health.is_some());
    shut(&delivery);
    let (three, _, _) = lanes(&receiver, fast(), 3, fast());
    assert_eq!(three.stats().counters[5], ("senders", 3));
    assert_eq!(
        three.stats().health.map(|health| health.counters[5]),
        Some(("senders", 1))
    );
    shut(&three);
    let (plain, _) = delivery_without_probe_wait(&receiver);
    assert_eq!(
        plain.start_lanes(),
        Started {
            data: SENDERS,
            health: 0
        }
    );
    assert!(plain.stats().health.is_none());
    shut(&plain);
}

fn delivery_without_probe_wait(receiver: &Receiver) -> (Delivery, Arc<TestSource>) {
    let source = Arc::new(TestSource::default());
    let route = Route::new(&receiver.url, &[], http::COMPACT).expect("route");
    (Delivery::new(source.clone(), route, fast()), source)
}

#[test]
fn a_health_batch_is_sent_while_the_data_sender_waits_on_a_hung_receiver() {
    let matcher: Matcher = Arc::new(|body: &[u8]| {
        Some(if health_body(body) {
            Reply::Status(200, None)
        } else {
            Reply::Hang
        })
    });
    let receiver = Receiver::start_matching(vec![], Reply::Status(200, None), Some(matcher));
    let policy = Policy {
        attempt_base: Duration::from_secs(30),
        ..fast()
    };
    let (delivery, data, health) = lanes(&receiver, policy, 1, policy);
    data.push(b"data-1", 3);
    data.push(b"data-2", 3);
    assert!(eventually(Duration::from_secs(5), || receiver.requests() == 1));
    let offered = Instant::now();
    health.push(b"health-1", 2);
    assert!(eventually(Duration::from_secs(5), || health_count(
        &delivery, "accepted"
    ) == 2));
    // Well inside the data attempt's 30 seconds: health never waited for it.
    assert!(offered.elapsed() < Duration::from_secs(2));
    assert_eq!(count(&delivery, "accepted"), 0);
    // One close ends both kinds of sender at the same deadline. The data sender is still in its
    // attempt, so it has not ended; its batch in hand is given up, and the one queued is left.
    delivery.close(Duration::from_millis(200));
    assert!(!delivery.finish());
    assert_eq!(count(&delivery, "shutdown_abandoned"), 3);
    assert_eq!(health_count(&delivery, "shutdown_abandoned"), 0);
}

#[test]
fn health_retries_under_its_own_policy_and_a_final_answer_ends_it_at_once() {
    let matcher: Matcher = Arc::new(|body: &[u8]| {
        Some(match body {
            b"health-final" => Reply::Status(400, None),
            body if health_body(body) => Reply::Status(503, None),
            _ => Reply::Status(503, None),
        })
    });
    let receiver = Receiver::start_matching(vec![], Reply::Status(200, None), Some(matcher));
    let data_policy = Policy {
        budget: Duration::from_secs(30),
        initial_backoff: Duration::from_secs(10),
        ..fast()
    };
    let health_policy = Policy {
        budget: Duration::from_millis(300),
        ..fast()
    };
    let (delivery, data, health) = lanes(&receiver, data_policy, 1, health_policy);
    data.push(b"data-1", 1);
    health.push(b"health-1", 4);
    // Health's short budget ends its batch while data waits out its own 10-second backoff.
    assert!(eventually(Duration::from_secs(5), || health_count(
        &delivery,
        "retry_exhausted"
    ) == 4));
    assert_eq!(count(&delivery, "retry_exhausted"), 0);
    let seen = |prefix: &[u8]| {
        receiver
            .seen
            .lock()
            .map(|seen| seen.iter().filter(|s| s.body.starts_with(prefix)).count())
            .unwrap_or(0)
    };
    assert_eq!(seen(b"data"), 1);
    assert!(seen(b"health-1") >= 2);
    // A final answer (any non-2xx but 429, 502, 503 and 504) ends a health batch on its first
    // attempt, with no budget spent.
    health.push(b"health-final", 1);
    assert!(eventually(Duration::from_secs(5), || health_count(
        &delivery, "rejected"
    ) == 1));
    assert_eq!(seen(b"health-final"), 1);
    let stats = delivery.stats();
    let lane = stats.health.expect("health stats");
    assert_eq!(lane.last_failure, Some(http::Reason::Status(400)));
    assert!(lane.failure_age.is_some());
    // Data's own record of failures is data's: its one attempt so far.
    assert_eq!(stats.last_failure, Some(http::Reason::Status(503)));
    shut_quietly(&delivery);
}

/// Closes with no wait for the senders to end.
fn shut_quietly(delivery: &Delivery) {
    delivery.close(Duration::ZERO);
    let _ = delivery.finish();
}

#[test]
fn a_health_failure_after_a_data_success_is_the_latest_answer_in_the_status() {
    let matcher: Matcher = Arc::new(|body: &[u8]| {
        Some(if health_body(body) {
            Reply::Status(400, None)
        } else {
            Reply::Status(200, None)
        })
    });
    let receiver = Receiver::start_matching(vec![], Reply::Status(200, None), Some(matcher));
    let (delivery, data, health) = lanes(&receiver, fast(), 1, fast());
    data.push(b"data-1", 1);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery, "accepted"
    ) == 1));
    std::thread::sleep(Duration::from_millis(20));
    health.push(b"health-1", 1);
    assert!(eventually(Duration::from_secs(5), || health_count(
        &delivery, "rejected"
    ) == 1));
    let read = status::status(&AtomicU64::new(0), None, Some(&delivery), None);
    let senders = read.senders.expect("the senders' side");
    assert_eq!(senders.failure.as_deref(), Some("http_400"));
    let (ok, failed) = (senders.ok_age.unwrap(), senders.failure_age.unwrap());
    assert!(failed < ok, "failure {failed} s ago, success {ok} s ago");
    // A later data success is the latest answer again.
    data.push(b"data-2", 1);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery, "accepted"
    ) == 2));
    let read = status::status(&AtomicU64::new(0), None, Some(&delivery), None);
    let senders = read.senders.expect("the senders' side");
    assert!(senders.ok_age.unwrap() < senders.failure_age.unwrap());
    shut_quietly(&delivery);
}

#[test]
fn a_delayed_read_of_the_health_lane_keeps_its_newer_failure_the_latest_answer() {
    let matcher: Matcher = Arc::new(|body: &[u8]| {
        Some(if health_body(body) {
            Reply::Status(400, None)
        } else {
            Reply::Status(200, None)
        })
    });
    let receiver = Receiver::start_matching(vec![], Reply::Status(200, None), Some(matcher));
    let (delivery, data, health) = lanes(&receiver, fast(), 1, fast());
    data.push(b"data-1", 1);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery, "accepted"
    ) == 1));
    std::thread::sleep(Duration::from_millis(20));
    health.push(b"health-1", 1);
    assert!(eventually(Duration::from_secs(5), || health_count(
        &delivery, "rejected"
    ) == 1));
    // The data lane read now, the health lane once its failure's age exceeds the success's in
    // that read, though the failure came after it.
    let mut read = delivery.stats();
    let ok_age = read.success_age.unwrap();
    let older = || {
        delivery
            .stats()
            .health
            .filter(|health| health.failure_age.is_some_and(|age| age > ok_age))
    };
    assert!(eventually(Duration::from_secs(5), || older().is_some()));
    read.health = older();
    let failure_age = read.health.as_ref().unwrap().failure_age.unwrap();
    assert!(
        failure_age > ok_age,
        "failure {failure_age} s, success {ok_age} s"
    );
    let senders = status::senders(&read, crate::event_queue::monotonic_nanos());
    assert_eq!(senders.failure.as_deref(), Some("http_400"));
    let (ok, failed) = (senders.ok_age.unwrap(), senders.failure_age.unwrap());
    assert!(failed < ok, "failure {failed} s ago, success {ok} s ago");
    shut_quietly(&delivery);
}

#[test]
fn finish_is_true_only_when_the_health_sender_ended_too() {
    let matcher: Matcher = Arc::new(|body: &[u8]| health_body(body).then_some(Reply::Hang));
    let receiver = Receiver::start_matching(vec![], Reply::Status(200, None), Some(matcher));
    let policy = Policy {
        attempt_base: Duration::from_secs(30),
        ..fast()
    };
    let (delivery, data, health) = lanes(&receiver, policy, 1, policy);
    health.push(b"health-1", 2);
    data.push(b"data-1", 5);
    assert!(eventually(Duration::from_secs(5), || count(
        &delivery, "accepted"
    ) == 5));
    delivery.close(Duration::from_millis(200));
    assert!(!delivery.finish());
    assert_eq!(health_count(&delivery, "shutdown_abandoned"), 2);
    assert_eq!(count(&delivery, "shutdown_abandoned"), 0);
    // A routing set released after shutdown is released for both.
    delivery.release_routing();
    assert!(delivery.shared.current().is_none());
    assert!(delivery
        .health
        .as_ref()
        .is_some_and(|lane| lane.shared.current().is_none()));
}
