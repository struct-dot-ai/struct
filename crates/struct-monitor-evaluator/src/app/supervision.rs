use std::future::Future;
use std::sync::{Arc, Mutex};

use futures::FutureExt;

use super::assembly::LoopFuture;
use super::check_driver::CheckDriver;
use super::{MonitorEvaluator, RefreshDriver};
use crate::event::Event;

/// A loop died: the replica is replaced.
pub const EXIT_LOOP_DIED: u8 = 1;

/// The loops that ended, and how (a panic's text).
type Exits = Arc<Mutex<Vec<(&'static str, Option<String>)>>>;

impl<D: CheckDriver, R: RefreshDriver> MonitorEvaluator<D, R> {
    pub(super) async fn supervise<Close: Future<Output = ()>>(
        self: &Arc<Self>,
        stop: Arc<Event>,
        mut open: impl FnMut() -> Result<Option<Close>, ()>,
        loops: Vec<(&'static str, LoopFuture)>,
    ) -> u8 {
        // The parser-memory restart is SIGTERM's drain: the same stop.
        {
            let (stop, restart) = (stop.clone(), self.parser_memory.restart());
            tokio::spawn(async move {
                restart.wait().await;
                stop.set();
            });
        }
        let ended = Arc::new(Event::new());
        let exits: Exits = Arc::new(Mutex::new(Vec::new()));
        let mut tasks = Vec::new();
        for (name, future) in loops {
            let ended = ended.clone();
            let exits = exits.clone();
            tasks.push((
                name,
                tokio::spawn(async move {
                    let error = match std::panic::AssertUnwindSafe(future).catch_unwind().await {
                        Ok(()) => None,
                        Err(panic) => Some(panic_text(panic.as_ref())),
                    };
                    if let Ok(mut exits) = exits.lock() {
                        exits.push((name, error));
                    }
                    ended.set();
                }),
            ));
        }
        let mut close_readiness = None;
        let mut ready = false;
        let mut exit_code = 0;
        let mut open_failed = false;
        loop {
            tokio::select! {
                biased;
                _ = stop.wait() => {
                    tracing::info!(
                        target: "struct_monitor_evaluator::app",
                        "monitor_evaluator.stopping replica={}: draining",
                        self.config.replica
                    );
                    break;
                }
                _ = ended.wait() => {
                    let exited = exits.lock().map(|exits| exits.clone()).unwrap_or_default();
                    for (name, error) in exited {
                        match error {
                            Some(error) => tracing::event!(
                                target: "struct_monitor_evaluator::app",
                                tracing::Level::ERROR,
                                exception.message = %error,
                                critical = true,
                                "monitor_evaluator.loop_exited loop={} error={}: closing readiness and exiting so the \
                                 replica is replaced",
                                name,
                                error
                            ),
                            None => tracing::event!(
                                target: "struct_monitor_evaluator::app",
                                tracing::Level::ERROR,
                                critical = true,
                                "monitor_evaluator.loop_exited loop={} error=None: closing readiness and exiting so the \
                                 replica is replaced",
                                name
                            ),
                        }
                    }
                    exit_code = EXIT_LOOP_DIED;
                    break;
                }
                _ = self.check_loop.wait_for_first_round(), if !ready => {
                    ready = true;
                    match open() {
                        Ok(close) => close_readiness = close,
                        Err(()) => {
                            open_failed = true;
                            break;
                        }
                    }
                    tracing::info!(
                        target: "struct_monitor_evaluator::app",
                        "Monitor evaluator ready: replica={}{}",
                        self.config.replica,
                        self.config.words.list(self.refresh.ready_names())
                    );
                }
            }
        }
        // The readiness port closes first, so the replica stops reporting ready before the drain.
        if let Some(close) = close_readiness {
            close.await;
        }
        self.shutdown(tasks, exit_code != 0).await;
        if open_failed {
            return EXIT_LOOP_DIED;
        }
        exit_code
    }
}

fn panic_text(panic: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = panic.downcast_ref::<&str>() {
        format!("panic: {text}")
    } else if let Some(text) = panic.downcast_ref::<String>() {
        format!("panic: {text}")
    } else {
        "panic".to_string()
    }
}
