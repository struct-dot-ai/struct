use std::sync::{Arc, Mutex, RwLock};

use struct_monitors::words::Words;

use crate::app::RefreshDriver;
use crate::backoff::DependencyBackoff;
use crate::check_loop::CheckProgress;
use crate::clock::{Clock, Wall};
use crate::config::POLL_HOLD_BOUND_SECONDS;
use crate::logline::py_repr;
use crate::model::PolledHold;
use crate::poll_progress::{poll_overdue_error, unknown_hold};
use crate::watermark::TelemetryWatermark;

pub struct Refresh {
    pub(crate) schema: String,
    clock: Arc<dyn Clock>,
    words: Words,
    ready: RwLock<bool>,
    known: Mutex<bool>,
}

impl Refresh {
    pub(crate) fn new(schema: String, clock: Arc<dyn Clock>, words: Words) -> Arc<Self> {
        Arc::new(Self {
            schema,
            clock,
            words,
            ready: RwLock::new(false),
            known: Mutex::new(false),
        })
    }

    pub(crate) fn current(&self) -> Option<&str> {
        let ready = self.ready.read().unwrap_or_else(|error| error.into_inner());
        ready.then_some(self.schema.as_str())
    }

    pub(crate) fn publish(&self, log: bool) {
        let mut ready = self
            .ready
            .write()
            .unwrap_or_else(|error| error.into_inner());
        if !*ready && log {
            tracing::info!(
                target: "struct_monitor_evaluator::roster",
                "monitor_evaluator.roster checks=[{}] (probe failed: [])",
                py_repr(&self.schema)
            );
        }
        *ready = true;
    }

    pub(crate) fn refresh(&self) {
        let _ = self.clock.now();
        let _ = self.clock.monotonic();
        self.publish(self.words.lists_shares());
    }

    pub(crate) fn record_progress(&self, ready: bool) {
        let _ = self.clock.monotonic();
        let _ = self.clock.now();
        *self
            .known
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = ready;
    }

    pub(crate) fn hold(&self, schema: &str) -> Option<PolledHold> {
        let known = self
            .known
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !*known || self.schema != schema {
            return Some(unknown_hold(POLL_HOLD_BOUND_SECONDS));
        }
        let _ = self.clock.monotonic();
        let _ = self.clock.now();
        None
    }
}

impl CheckProgress for Refresh {
    fn hold(&self, id: &str, _: &TelemetryWatermark) -> Option<PolledHold> {
        Refresh::hold(self, id)
    }

    fn read_through(&self, _: &str) -> Option<Wall> {
        None
    }

    fn overdue_error(&self, _: &str, point: Wall) -> String {
        poll_overdue_error(point, None)
    }
}

impl RefreshDriver for Arc<Refresh> {
    async fn refresh_once(&self, backoff: &mut DependencyBackoff, interval: f64) -> f64 {
        self.refresh();
        backoff.succeeded();
        self.record_progress(self.current().is_some());
        interval
    }

    fn ready_names(&self) -> String {
        if self.words.lists_shares() {
            match self.current() {
                Some(schema) => format!("[{}]", py_repr(schema)),
                None => "[]".to_string(),
            }
        } else {
            String::new()
        }
    }
}
