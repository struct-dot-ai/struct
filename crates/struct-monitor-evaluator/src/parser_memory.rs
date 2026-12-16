//! Compatibility path for evaluators that report prediction contexts.
//!
//! Struct QL parses without persistent prediction state. Its counters are zero, so this
//! guard remains idle. Keep the configuration and metrics stable during rolling upgrades.
//!
//! Each health sweep reports the caches as gauges and hands the contexts to
//! [`ParserMemoryGuard::check`]. Past `MONITOR_EVALUATOR_PARSER_CONTEXTS_LIMIT` (default
//! [`DEFAULT_PARSER_CONTEXTS_LIMIT`]: 2,000,000 contexts × about 100 bytes ≈ 191 MiB, about
//! 200 MiB of a replica's 2 GiB):
//!
//! - **Another replica reports a healthy heartbeat** (fresh within 60 s, `claims_ok`, not draining,
//!   read from this evaluator's heartbeat hash) **and this replica takes the restart lease**
//!   ([`HeartbeatStore::take_restart_lease`], set only if absent, for
//!   [`RESTART_LEASE_SECONDS`]: one holder across the evaluator's replicas): one WARNING,
//!   `monitor_evaluator.parser_contexts_restart` naming the figure and the limit, then the drain
//!   SIGTERM starts (its first act is a heartbeat that says `draining`, so peers and the staff switch
//!   stop counting it), and exit 0, so the platform starts a fresh process. At most once per
//!   process. The lease is freed early only by the holder's own successor: the first healthy
//!   heartbeat of a process under the holder's replica name that started after the lease was taken
//!   (Container Apps restarts the exited container in place, in the same replica, so the default
//!   `<hostname>-<pid>` comes back as it was). A newer process under another name (a rollout's new
//!   replica, another replica's replacement) never frees it, as the holder may still be draining;
//!   when the holder comes back under another name, the lease expires. One restart at a time.
//! - **Another replica holds the lease** (also when that replica, draining, is why no healthy peer
//!   is left): it keeps running and tries again each sweep, logging
//!   `monitor_evaluator.parser_contexts_waiting` (WARNING) at most once an hour.
//! - **No other replica is healthy, or the hash or the lease can't be read**: it keeps running, since
//!   a restart would leave the installation unchecked meanwhile, and logs an ERROR,
//!   `monitor_evaluator.parser_contexts_over_limit`, at most once an hour, until another replica is
//!   healthy.

use std::sync::{Arc, Mutex};

use crate::clock::Clock;
use crate::event::Event;
use crate::heartbeats::HeartbeatStore;

/// The default limit on the parsers' shared prediction contexts: 2,000,000 at about 100 bytes each
/// is about 191 MiB.
pub const DEFAULT_PARSER_CONTEXTS_LIMIT: u32 = 2_000_000;
/// While it can't restart, the over-limit ERROR (or the waiting WARNING) repeats at most this often.
pub const ALONE_ERROR_EVERY_SECONDS: f64 = 3600.0;
/// How long the restart lease lasts unless the holder's successor frees it: the drain's budget (240 s)
/// and a fresh process's start, with room.
pub const RESTART_LEASE_SECONDS: u64 = 600;

#[derive(Debug, Default)]
struct GuardState {
    restarting: bool,
    alone_logged_at: Option<f64>,
}

/// Why an over-limit replica isn't restarting now.
enum Held {
    Alone,
    Unreadable,
    Waiting,
}

/// Restarts the process, once, when the parsers' shared prediction contexts pass the limit and
/// another replica can take its work.
pub struct ParserMemoryGuard {
    limit: usize,
    replica: String,
    heartbeats: Option<Arc<dyn HeartbeatStore>>,
    clock: Arc<dyn Clock>,
    restart: Arc<Event>,
    state: Mutex<GuardState>,
}

impl ParserMemoryGuard {
    pub fn new(
        limit: usize,
        replica: String,
        heartbeats: Option<Arc<dyn HeartbeatStore>>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            limit,
            replica,
            heartbeats,
            clock,
            restart: Arc::new(Event::new()),
            state: Mutex::new(GuardState::default()),
        }
    }

    /// Set when the process should drain as on SIGTERM and exit 0.
    pub fn restart(&self) -> Arc<Event> {
        self.restart.clone()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, GuardState> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// The sweep's look at the shared prediction contexts.
    pub async fn check(&self, contexts: usize) {
        if contexts <= self.limit || self.state().restarting {
            return;
        }
        let others = match &self.heartbeats {
            Some(heartbeats) => heartbeats.others_healthy(self.replica.clone()).await,
            None => None,
        };
        let held = match (others, &self.heartbeats) {
            (Some(others), Some(heartbeats)) if others > 0 => {
                // The lease, set only if absent, is what makes this one replica's decision.
                match heartbeats
                    .take_restart_lease(self.replica.clone(), RESTART_LEASE_SECONDS)
                    .await
                {
                    Some(true) => {
                        {
                            let mut state = self.state();
                            if state.restarting {
                                return;
                            }
                            state.restarting = true;
                        }
                        tracing::warn!(
                            "monitor_evaluator.parser_contexts_restart replica={} contexts={} limit={} \
                             healthy_replicas={}: shared parser prediction contexts passed the \
                             limit; draining as on SIGTERM and exiting 0 so the platform starts a fresh process",
                            self.replica,
                            contexts,
                            self.limit,
                            others
                        );
                        self.restart.set();
                        return;
                    }
                    Some(false) => Held::Waiting,
                    None => Held::Unreadable,
                }
            }
            // No healthy peer, but one that took the lease and is draining now is a restart under way
            // (two replicas past the limit at once: the loser sees the winner draining), not a lone
            // replica.
            (Some(_), Some(heartbeats)) => match heartbeats.restart_lease_held().await {
                Some(true) => Held::Waiting,
                _ => Held::Alone,
            },
            _ => Held::Unreadable,
        };
        let now = self.clock.monotonic();
        {
            let mut state = self.state();
            if state
                .alone_logged_at
                .is_some_and(|at| now - at < ALONE_ERROR_EVERY_SECONDS)
            {
                return;
            }
            state.alone_logged_at = Some(now);
        }
        match held {
            Held::Waiting => tracing::warn!(
                "monitor_evaluator.parser_contexts_waiting replica={} contexts={} limit={}: another replica holds \
                 the restart lease, so this one keeps running and restarts after it",
                self.replica,
                contexts,
                self.limit
            ),
            Held::Alone | Held::Unreadable => tracing::error!(
                "monitor_evaluator.parser_contexts_over_limit replica={} contexts={} limit={}: {}, so this replica \
                 keeps running instead of restarting; it restarts once another is healthy",
                self.replica,
                contexts,
                self.limit,
                if matches!(held, Held::Alone) {
                    "no other replica reports a healthy heartbeat"
                } else {
                    "the heartbeats or the restart lease can't be read"
                }
            ),
        }
    }
}

#[cfg(test)]
mod tests;
