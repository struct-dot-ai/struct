use std::sync::Arc;

use super::assembly::LoopFuture;
use super::check_driver::CheckDriver;
use super::{MonitorEvaluator, RefreshDriver};
use crate::event::Event;
use crate::readiness::{ReadinessListener, ReservedPort};

/// How the supervisor opens the readiness port; `Off` turns it off (`WORKER_READINESS_PORT=0`).
pub enum Readiness {
    Off,
    /// Bound when it opens (tests).
    Port(u16),
    /// Bound at start, before any claim ([`ReadinessListener::reserve`]); listening once ready.
    Reserved(ReservedPort),
}

impl<D: CheckDriver, R: RefreshDriver> MonitorEvaluator<D, R> {
    /// The readiness port while it is open.
    pub fn readiness_port(&self) -> Option<u16> {
        self.readiness_port.lock().ok().and_then(|port| *port)
    }

    fn set_readiness_port(&self, port: Option<u16>) {
        if let Ok(mut current) = self.readiness_port.lock() {
            *current = port;
        }
    }

    /// Run until `stop` is set (0 after the drain) or a loop exits ([`super::EXIT_LOOP_DIED`]).
    pub async fn run(self: &Arc<Self>, stop: Arc<Event>, readiness: Readiness) -> u8 {
        self.run_loops(stop, readiness, self.loops()).await
    }

    /// [`Self::run`] with the given loops (tests replace them).
    pub async fn run_loops(
        self: &Arc<Self>,
        stop: Arc<Event>,
        mut readiness: Readiness,
        loops: Vec<(&'static str, LoopFuture)>,
    ) -> u8 {
        let open = move || {
            let (port, opened) = match std::mem::replace(&mut readiness, Readiness::Off) {
                Readiness::Off => return Ok(None),
                Readiness::Port(port) => (port, ReadinessListener::new(port).open()),
                Readiness::Reserved(reserved) => {
                    let port = reserved.port();
                    (port, ReadinessListener::new(port).open_reserved(reserved))
                }
            };
            match opened {
                Ok(opened) => {
                    self.set_readiness_port(opened.bound_port());
                    Ok(Some(async move {
                        opened.close().await;
                        self.set_readiness_port(None);
                    }))
                }
                Err(error) => {
                    tracing::event!(
                        target: "struct_monitor_evaluator::app",
                        tracing::Level::ERROR,
                        exception.message = %error,
                        "Could not open the readiness port :{}",
                        port
                    );
                    Err(())
                }
            }
        };
        self.supervise(stop, open, loops).await
    }
}
