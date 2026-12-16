use std::future::Future;
use std::sync::Arc;

use crate::check_loop::CheckLoop;

pub trait CheckDriver: Send + Sync + 'static {
    fn claims_ok(&self) -> bool;
    fn run(self: Arc<Self>) -> impl Future<Output = ()> + Send;
    fn renewals(self: Arc<Self>) -> impl Future<Output = ()> + Send;
    fn wake(&self);
    fn wait_for_first_round(&self) -> impl Future<Output = ()> + Send;
    fn stop_claiming(&self);
    fn record_draining_heartbeat(&self) -> impl Future<Output = ()> + Send;
    fn drain(&self, deadline: f64) -> impl Future<Output = ()> + Send;
}

impl CheckDriver for CheckLoop {
    fn claims_ok(&self) -> bool {
        CheckLoop::claims_ok(self)
    }

    fn run(self: Arc<Self>) -> impl Future<Output = ()> + Send {
        CheckLoop::run(self)
    }

    fn renewals(self: Arc<Self>) -> impl Future<Output = ()> + Send {
        CheckLoop::renewals(self)
    }

    fn wake(&self) {
        CheckLoop::wake(self);
    }

    fn wait_for_first_round(&self) -> impl Future<Output = ()> + Send {
        self.first_round.wait()
    }

    fn stop_claiming(&self) {
        CheckLoop::stop_claiming(self);
    }

    fn record_draining_heartbeat(&self) -> impl Future<Output = ()> + Send {
        CheckLoop::record_draining_heartbeat(self)
    }

    fn drain(&self, deadline: f64) -> impl Future<Output = ()> + Send {
        CheckLoop::drain(self, deadline)
    }
}
