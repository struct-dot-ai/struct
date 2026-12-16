//! Certificate trust decided by the host, for a host whose own HTTP stack verifies with OpenSSL
//! (Ruby's Net::HTTP). `rustls` still makes the connection and checks the handshake's signatures
//! with the server certificate's key, but whether the server's chain is trusted for its name is the
//! host's answer: a sender hands the chain to the host through `HostTrust` and waits for it. Rust
//! never calls the host; the host's own thread takes each question (`wait`) and answers it
//! (`answer`), so the native sender trusts no chain the host's HTTP stack would refuse.

use std::collections::{HashSet, VecDeque};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme,
    StreamOwned,
};
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout, Transport,
    TransportAdapter,
};

/// How long a sender waits for the host's answer; none in time refuses the connection, and the
/// attempt is retried.
pub const HOST_TRUST_WAIT: Duration = Duration::from_secs(2);
/// The most questions waiting at once (two senders and a probe ask one each); past it, a question
/// is refused without asking.
const MAX_WAITING: usize = 16;
/// The most certificates a chain handed to the host may hold; a longer one is refused.
const MAX_CHAIN: usize = 16;

/// A server's chain for the host to judge: the server certificate first, then what else the
/// server sent, each as DER, and the name the connection is for.
pub struct Question {
    pub number: u64,
    pub host: String,
    pub chain: Vec<Vec<u8>>,
}

/// The questions senders asked and the host's answers.
#[derive(Default)]
pub struct HostTrust {
    state: Mutex<State>,
    asked: Condvar,
    answered: Condvar,
    /// Handshakes the server refused because it does not speak TLS 1.3 (`version_refused`).
    versions_refused: AtomicU64,
}

#[derive(Default)]
struct State {
    closed: bool,
    next: u64,
    /// Asked and not yet taken by the host.
    waiting: VecDeque<Question>,
    /// Asked and still awaited by their sender: only these are answered.
    open: HashSet<u64>,
    answers: Vec<(u64, bool)>,
}

impl std::fmt::Debug for HostTrust {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostTrust").finish()
    }
}

impl HostTrust {
    /// A sender's question: whether the host trusts `chain` for `host`. Waits up to `wait`; false
    /// when the host refuses, does not answer in time, or has stopped answering.
    pub fn ask(&self, host: &str, chain: Vec<Vec<u8>>, wait: Duration) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if state.closed || state.open.len() >= MAX_WAITING || chain.len() > MAX_CHAIN {
            return false;
        }
        let Some(until) = Instant::now().checked_add(wait) else {
            return false;
        };
        state.next = state.next.saturating_add(1);
        let number = state.next;
        state.open.insert(number);
        state.waiting.push_back(Question {
            number,
            host: host.to_owned(),
            chain,
        });
        self.asked.notify_all();
        let trusted = loop {
            if let Some(index) = state.answers.iter().position(|(n, _)| *n == number) {
                break state.answers.swap_remove(index).1;
            }
            let remaining = until.saturating_duration_since(Instant::now());
            if state.closed || remaining.is_zero() {
                break false;
            }
            match self.answered.wait_timeout(state, remaining) {
                Ok((next, _)) => state = next,
                Err(_) => return false,
            }
        };
        state.open.remove(&number);
        state.waiting.retain(|question| question.number != number);
        trusted
    }

    /// The host's next question, waiting up to `wait`; None on timeout or once closed.
    pub fn wait(&self, wait: Duration) -> Option<Question> {
        let mut state = self.state.lock().ok()?;
        let until = Instant::now().checked_add(wait)?;
        loop {
            if state.closed {
                return None;
            }
            if let Some(question) = state.waiting.pop_front() {
                return Some(question);
            }
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (next, _) = self.asked.wait_timeout(state, remaining).ok()?;
            state = next;
        }
    }

    /// The host's answer to question `number`; one its sender no longer awaits is dropped.
    pub fn answer(&self, number: u64, trusted: bool) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.open.contains(&number) && !state.answers.iter().any(|(n, _)| *n == number) {
            state.answers.push((number, trusted));
        }
        drop(state);
        self.answered.notify_all();
    }

    /// Handshakes refused so far because the server does not speak TLS 1.3, the only version
    /// `config` offers: the host then sends with its own TLS instead.
    pub fn versions_refused(&self) -> u64 {
        self.versions_refused.load(Ordering::Relaxed)
    }

    /// The host answers no more: every waiting question is refused, and every later one.
    pub fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.closed = true;
            state.waiting.clear();
        }
        self.asked.notify_all();
        self.answered.notify_all();
    }
}

/// `rustls`'s server certificate verifier, deferring the chain to the host.
#[derive(Debug)]
struct HostVerifier {
    trust: Arc<HostTrust>,
    algorithms: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for HostVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let host = match server_name {
            ServerName::DnsName(name) => name.as_ref().to_owned(),
            ServerName::IpAddress(address) => std::net::IpAddr::from(*address).to_string(),
            _ => return Err(CertificateError::NotValidForName.into()),
        };
        let chain = std::iter::once(end_entity)
            .chain(intermediates)
            .map(|cert| cert.as_ref().to_vec())
            .collect();
        // The wait ends with the attempt, or its connecting, if sooner than HOST_TRUST_WAIT.
        if self
            .trust
            .ask(&host, chain, super::http::host_wait(HOST_TRUST_WAIT, true))
        {
            Ok(ServerCertVerified::assertion())
        } else {
            super::http::host_wait_lapsed(HOST_TRUST_WAIT, true);
            Err(CertificateError::UnknownIssuer.into())
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}

/// The client configuration whose server chains `trust`'s host judges: TLS 1.3 only, with
/// rustls's defaults (AEAD suites; X25519, P-256 and P-384; modern signature schemes), so no
/// TLS 1.2 choice of the host's OpenSSL configuration needs mirroring. A server that does not
/// speak TLS 1.3 refuses the handshake, and the host sends with its own TLS instead.
pub(super) fn config(
    trust: Arc<HostTrust>,
    provider: Arc<CryptoProvider>,
) -> Option<Arc<ClientConfig>> {
    let verifier = HostVerifier {
        trust,
        algorithms: provider.signature_verification_algorithms,
    };
    let config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .ok()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    Some(Arc::new(config))
}

/// `ureq`'s TLS step with a host-trusting configuration: TLS over the chained transport when the
/// connection needs it.
pub(super) struct Tls {
    pub(super) config: Arc<ClientConfig>,
    pub(super) trust: Arc<HostTrust>,
}

impl std::fmt::Debug for Tls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tls").finish()
    }
}

impl<In: Transport> Connector<In> for Tls {
    type Out = Either<In, TlsTransport>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        let Some(transport) = chained else {
            return Ok(None);
        };
        if !details.needs_tls() || transport.is_tls() {
            return Ok(Some(Either::A(transport)));
        }
        let config = &self.config;
        let host = details
            .uri
            .host()
            .ok_or(ureq::Error::Tls("no host to verify"))?;
        let host = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host);
        let name = ServerName::try_from(host)
            .map_err(|_| ureq::Error::Tls("invalid server name"))?
            .to_owned();
        let mut connection = ClientConnection::new(config.clone(), name)?;
        let mut socket = TransportAdapter::new(transport.boxed(), details.current_time.clone());
        socket.set_timeout(details.timeout);
        if let Err(error) = connection.complete_io(&mut socket) {
            if refuses_tls13(&error) {
                self.trust.versions_refused.fetch_add(1, Ordering::Relaxed);
            }
            // Ruby's answer did not come before the attempt's end: a timeout, not a refusal.
            return Err(if super::http::cut() {
                ureq::Error::Timeout(details.timeout.reason)
            } else {
                error.into()
            });
        }
        let buffers = LazyBuffers::new(
            details.config.input_buffer_size(),
            details.config.output_buffer_size(),
        );
        Ok(Some(Either::B(TlsTransport {
            buffers,
            stream: StreamOwned::new(connection, socket),
        })))
    }
}

/// The server does not speak TLS 1.3: it answered with a `protocol_version` alert, or with an
/// older version's hello.
fn refuses_tls13(error: &std::io::Error) -> bool {
    use rustls::{AlertDescription, Error, PeerIncompatible};
    matches!(
        error
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<Error>()),
        Some(
            Error::AlertReceived(AlertDescription::ProtocolVersion)
                | Error::PeerIncompatible(
                    PeerIncompatible::ServerTlsVersionIsDisabledByOurConfig
                        | PeerIncompatible::ServerDoesNotSupportTls12Or13
                )
        )
    )
}

/// A TLS connection `Tls` made.
pub(super) struct TlsTransport {
    buffers: LazyBuffers,
    stream: StreamOwned<ClientConnection, TransportAdapter>,
}

impl std::fmt::Debug for TlsTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsTransport").finish()
    }
}

impl Transport for TlsTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.stream.get_mut().set_timeout(timeout);
        let output = self
            .buffers
            .output()
            .get(..amount)
            .ok_or(ureq::Error::Tls("output past its buffer"))?;
        self.stream.write_all(output)?;
        Ok(())
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.stream.get_mut().set_timeout(timeout);
        let input = self.buffers.input_append_buf();
        let amount = self.stream.read(input)?;
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }

    fn is_open(&mut self) -> bool {
        self.stream.get_mut().get_mut().is_open()
    }

    fn is_tls(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tls13_suites_match_the_ruby_policy_gate() {
        use rustls::{CipherSuite, ProtocolVersion};
        let suites: HashSet<_> = rustls::crypto::ring::default_provider()
            .cipher_suites
            .iter()
            .filter(|suite| suite.version().version == ProtocolVersion::TLSv1_3)
            .map(|suite| u16::from(suite.suite()))
            .collect();
        assert_eq!(
            suites,
            HashSet::from(
                [
                    CipherSuite::TLS13_AES_256_GCM_SHA384,
                    CipherSuite::TLS13_AES_128_GCM_SHA256,
                    CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
                ]
                .map(u16::from)
            )
        );
    }

    fn answering(
        trust: &Arc<HostTrust>,
        trusted: bool,
    ) -> std::thread::JoinHandle<Option<(String, usize)>> {
        let trust = Arc::clone(trust);
        std::thread::spawn(move || {
            let question = trust.wait(Duration::from_secs(5))?;
            trust.answer(question.number, trusted);
            Some((question.host, question.chain.len()))
        })
    }

    /// The host sees the name and the whole chain, and its answer is the sender's.
    #[test]
    fn a_sender_gets_the_hosts_answer() {
        let trust = Arc::new(HostTrust::default());
        for trusted in [true, false] {
            let host = answering(&trust, trusted);
            let chain = vec![b"leaf".to_vec(), b"intermediate".to_vec()];
            assert_eq!(
                trust.ask("ingest.example", chain, Duration::from_secs(5)),
                trusted
            );
            assert_eq!(
                host.join().expect("host"),
                Some(("ingest.example".to_owned(), 2))
            );
        }
    }

    /// No answer in time refuses, and an answer that comes after is dropped, not kept.
    #[test]
    fn an_unanswered_question_is_refused_and_a_late_answer_dropped() {
        let trust = HostTrust::default();
        assert!(!trust.ask(
            "ingest.example",
            vec![b"leaf".to_vec()],
            Duration::from_millis(50)
        ));
        trust.answer(1, true);
        let state = trust.state.lock().expect("state");
        assert!(state.waiting.is_empty() && state.open.is_empty() && state.answers.is_empty());
    }

    /// Once closed, a waiting sender is refused at once, a later one without asking, and the host
    /// gets no question.
    #[test]
    fn closing_refuses_every_question() {
        let trust = Arc::new(HostTrust::default());
        let asking = {
            let trust = Arc::clone(&trust);
            std::thread::spawn(move || {
                let started = Instant::now();
                let trusted = trust.ask(
                    "ingest.example",
                    vec![b"leaf".to_vec()],
                    Duration::from_secs(30),
                );
                (trusted, started.elapsed())
            })
        };
        while trust.state.lock().expect("state").waiting.is_empty() {
            std::thread::sleep(Duration::from_millis(5));
        }
        trust.close();
        let (trusted, waited) = asking.join().expect("sender");
        assert!(!trusted && waited < Duration::from_secs(5));
        assert!(!trust.ask(
            "ingest.example",
            vec![b"leaf".to_vec()],
            Duration::from_secs(5)
        ));
        assert!(trust.wait(Duration::from_millis(10)).is_none());
    }

    /// Past `MAX_WAITING` open questions, or `MAX_CHAIN` certificates, a question is refused
    /// without reaching the host.
    #[test]
    fn questions_are_bounded() {
        let trust = Arc::new(HostTrust::default());
        assert!(!trust.ask(
            "ingest.example",
            vec![Vec::new(); MAX_CHAIN + 1],
            Duration::from_secs(5)
        ));
        let senders: Vec<_> = (0..MAX_WAITING)
            .map(|_| {
                let trust = Arc::clone(&trust);
                std::thread::spawn(move || {
                    trust.ask("ingest.example", Vec::new(), Duration::from_secs(5))
                })
            })
            .collect();
        while trust.state.lock().expect("state").open.len() < MAX_WAITING {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!trust.ask("ingest.example", Vec::new(), Duration::from_secs(5)));
        let mut asked = 0;
        while let Some(question) = trust.wait(Duration::from_millis(50)) {
            trust.answer(question.number, true);
            asked += 1;
        }
        assert_eq!(asked, MAX_WAITING);
        assert!(senders
            .into_iter()
            .all(|sender| sender.join().expect("sender")));
    }
}
