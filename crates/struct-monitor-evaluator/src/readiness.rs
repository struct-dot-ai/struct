//! TCP readiness probes connect to `0.0.0.0:<WORKER_READINESS_PORT>`.
//! The listener accepts and immediately closes each connection.
//!
//! It opens only once the evaluator is checking (the roster's first read and the first
//! claim round) and closes first on shutdown. The port is bound before anything is claimed
//! ([`ReadinessListener::reserve`]), so a port conflict fails startup before the first claim.
//! The bound port refuses probes until the listener opens. A dedicated thread accepts connections, so a
//! probe still succeeds while the runtime is briefly busy; a task on the runtime beats a pulse every
//! second, and if it can't for [`PROBE_LOOP_STALL_SECONDS`] the thread closes the socket (the
//! kernel's accept queue would still complete the handshake) and opens it again once the pulse
//! comes back.

use std::io::ErrorKind;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Past this long with no pulse, the thread closes the listening socket so TCP probes fail.
pub const PROBE_LOOP_STALL_SECONDS: f64 = 30.0;
pub const PROBE_PULSE_INTERVAL_SECONDS: f64 = 1.0;

struct Shared {
    pulse: Mutex<Instant>,
    socket: Mutex<Option<TcpListener>>,
    listen_port: Mutex<Option<u16>>,
    closed: AtomicBool,
}

impl Shared {
    fn beat(&self) {
        if let Ok(mut pulse) = self.pulse.lock() {
            *pulse = Instant::now();
        }
    }

    fn pulse_age(&self) -> Duration {
        self.pulse
            .lock()
            .map(|pulse| pulse.elapsed())
            .unwrap_or_default()
    }

    fn drop_socket(&self) {
        if let Ok(mut socket) = self.socket.lock() {
            socket.take();
        }
    }

    fn has_socket(&self) -> bool {
        self.socket
            .lock()
            .map(|socket| socket.is_some())
            .unwrap_or(false)
    }
}

/// A port bound before anything is claimed, not yet listening: probes are refused until it opens.
pub struct ReservedPort {
    socket: tokio::net::TcpSocket,
    port: u16,
}

impl ReservedPort {
    pub fn port(&self) -> u16 {
        self.port
    }
}

/// The listener before it opens.
pub struct ReadinessListener {
    port: u16,
    stall: Duration,
    pulse_interval: Duration,
}

/// An open listener; [`ReadinessHandle::close`] closes it.
pub struct ReadinessHandle {
    shared: Arc<Shared>,
    pulse_task: Option<tokio::task::JoinHandle<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl ReadinessListener {
    pub fn new(port: u16) -> Self {
        Self::with_timing(port, PROBE_LOOP_STALL_SECONDS, PROBE_PULSE_INTERVAL_SECONDS)
    }

    /// Refuses a pulse interval that isn't positive and shorter than the stall window.
    pub fn with_timing(port: u16, stall_seconds: f64, pulse_interval_seconds: f64) -> Self {
        let pulse = if pulse_interval_seconds > 0.0 && stall_seconds > pulse_interval_seconds {
            pulse_interval_seconds
        } else {
            PROBE_PULSE_INTERVAL_SECONDS
        };
        let stall = stall_seconds.max(pulse * 2.0);
        Self {
            port,
            stall: Duration::from_secs_f64(stall),
            pulse_interval: Duration::from_secs_f64(pulse),
        }
    }

    /// Bind `port` without listening (as the Python listener, with `SO_REUSEADDR`), so a port another
    /// process holds fails the start before any claim. Must run on the tokio runtime.
    pub fn reserve(port: u16) -> std::io::Result<ReservedPort> {
        let socket = tokio::net::TcpSocket::new_v4()?;
        socket.set_reuseaddr(true)?;
        socket.bind(SocketAddr::from(([0, 0, 0, 0], port)))?;
        let port = socket.local_addr()?.port();
        Ok(ReservedPort { socket, port })
    }

    /// Start answering probes on a port [`ReadinessListener::reserve`] bound.
    pub fn open_reserved(self, reserved: ReservedPort) -> std::io::Result<ReadinessHandle> {
        let listener = reserved.socket.listen(1024)?.into_std()?;
        listener.set_nonblocking(true)?;
        let shared = self.shared();
        if let Ok(mut socket) = shared.socket.lock() {
            *socket = Some(listener);
        }
        if let Ok(mut listen_port) = shared.listen_port.lock() {
            *listen_port = Some(reserved.port);
        }
        self.start(shared)
    }

    fn shared(&self) -> Arc<Shared> {
        Arc::new(Shared {
            pulse: Mutex::new(Instant::now()),
            socket: Mutex::new(None),
            listen_port: Mutex::new(None),
            closed: AtomicBool::new(false),
        })
    }

    /// Bind the port and start answering probes. Must run on the tokio runtime (the pulse task).
    pub fn open(self) -> std::io::Result<ReadinessHandle> {
        let shared = self.shared();
        open_socket(&shared, self.port)?;
        self.start(shared)
    }

    fn start(self, shared: Arc<Shared>) -> std::io::Result<ReadinessHandle> {
        let pulse_task = {
            let shared = shared.clone();
            let interval = self.pulse_interval;
            tokio::spawn(async move {
                loop {
                    shared.beat();
                    tokio::time::sleep(interval).await;
                }
            })
        };
        let accept_timeout = Duration::from_secs_f64((self.stall.as_secs_f64() / 2.0).min(0.2));
        let thread = {
            let shared = shared.clone();
            let stall = self.stall;
            std::thread::Builder::new()
                .name("readiness-listener".to_string())
                .spawn(move || serve(&shared, stall, accept_timeout))?
        };
        let handle = ReadinessHandle {
            shared,
            pulse_task: Some(pulse_task),
            thread: Some(thread),
        };
        tracing::info!(
            "Readiness listener open on :{}",
            handle.bound_port().unwrap_or(self.port)
        );
        Ok(handle)
    }
}

impl ReadinessHandle {
    /// The port bound (useful with port 0 in tests).
    pub fn bound_port(&self) -> Option<u16> {
        *self.shared.listen_port.lock().ok()?
    }

    pub fn is_listening(&self) -> bool {
        self.shared.has_socket() && !self.shared.closed.load(Ordering::SeqCst)
    }

    /// Stop answering probes: the socket closes now; the thread sees the flag within its accept
    /// timeout (0.2 s) and ends by itself, so nothing waits for it.
    pub async fn close(mut self) {
        self.shared.closed.store(true, Ordering::SeqCst);
        if let Some(task) = self.pulse_task.take() {
            task.abort();
        }
        self.shared.drop_socket();
        self.thread.take();
    }
}

impl Drop for ReadinessHandle {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::SeqCst);
        if let Some(task) = self.pulse_task.take() {
            task.abort();
        }
        self.shared.drop_socket();
    }
}

fn open_socket(shared: &Shared, port: u16) -> std::io::Result<()> {
    let wanted = shared
        .listen_port
        .lock()
        .ok()
        .and_then(|bound| *bound)
        .unwrap_or(port);
    // Rust's listener sets SO_REUSEADDR on Unix, as the Python one does, so a port just closed
    // binds again at once.
    let listener = TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], wanted)))?;
    listener.set_nonblocking(true)?;
    let bound = listener.local_addr()?.port();
    if shared.closed.load(Ordering::SeqCst) {
        return Ok(());
    }
    if let Ok(mut socket) = shared.socket.lock() {
        *socket = Some(listener);
    }
    if let Ok(mut listen_port) = shared.listen_port.lock() {
        *listen_port = Some(bound);
    }
    Ok(())
}

fn serve(shared: &Shared, stall: Duration, accept_timeout: Duration) {
    let mut silenced = false;
    let mut reopen_error_logged = false;
    while !shared.closed.load(Ordering::SeqCst) {
        if shared.pulse_age() > stall {
            if !silenced {
                // Drop the socket before logging: probes must already be failing.
                shared.drop_socket();
                silenced = true;
                tracing::warn!(
                    "Event loop has not run for {}s; closing the probe port until it does",
                    shared.pulse_age().as_secs()
                );
            }
            std::thread::sleep(accept_timeout);
            continue;
        }
        if !shared.has_socket() {
            match open_socket(shared, 0) {
                Ok(()) => {
                    if silenced || reopen_error_logged {
                        let port = shared
                            .listen_port
                            .lock()
                            .ok()
                            .and_then(|port| *port)
                            .unwrap_or(0);
                        tracing::warn!("Probe port reopened on :{}", port);
                        silenced = false;
                        reopen_error_logged = false;
                    }
                }
                Err(error) => {
                    // One line per outage: the thread retries every accept timeout.
                    if !reopen_error_logged {
                        tracing::error!(exception.message = %error, "Could not reopen the probe port; retrying until it binds");
                        reopen_error_logged = true;
                    }
                    std::thread::sleep(accept_timeout);
                    continue;
                }
            }
        }
        let accepted = match shared.socket.lock() {
            Ok(socket) => socket.as_ref().map(TcpListener::accept),
            Err(_) => None,
        };
        match accepted {
            Some(Ok((connection, _))) => drop(connection),
            Some(Err(error)) if error.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(accept_timeout)
            }
            Some(Err(_)) | None => std::thread::sleep(accept_timeout),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn connects(port: u16) -> bool {
        tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
    }

    /// Bound at start, the port refuses probes until it opens, and a port another process holds
    /// fails the reservation at once (the Python process fails only after its first claim round).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reserved_port_refuses_probes_until_it_opens_and_a_taken_one_fails_at_once() {
        let reserved = ReadinessListener::reserve(0).unwrap();
        let port = reserved.port();
        assert!(!connects(port).await);
        let handle = ReadinessListener::new(port)
            .open_reserved(reserved)
            .unwrap();
        assert!(connects(port).await && handle.bound_port() == Some(port));
        assert!(ReadinessListener::reserve(port).is_err());
        handle.close().await;
        assert!(!connects(port).await);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_port_answers_once_open_and_refuses_once_closed() {
        let handle = ReadinessListener::new(0).open().unwrap();
        let port = handle.bound_port().unwrap();
        assert!(port > 0 && handle.is_listening());
        assert!(connects(port).await);
        handle.close().await;
        assert!(!connects(port).await);
    }

    #[test]
    fn a_runtime_that_stops_pulsing_closes_the_port_and_reopens_it_when_it_runs_again() {
        // The pulse task runs on this runtime; blocking it in place stalls the pulse.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let handle =
            runtime.block_on(async { ReadinessListener::with_timing(0, 0.6, 0.1).open().unwrap() });
        let port = handle.bound_port().unwrap();
        let probe = |port: u16| std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();
        assert!(probe(port));
        std::thread::sleep(Duration::from_millis(1200)); // the runtime isn't polled: no pulse
        assert!(!probe(port), "a stalled runtime closes the probe port");
        runtime.block_on(async { tokio::time::sleep(Duration::from_millis(800)).await });
        assert!(probe(port), "the port reopens once the pulse runs again");
        runtime.block_on(handle.close());
    }
}
