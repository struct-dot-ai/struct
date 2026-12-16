//! Monitor reads share the process's places. Each scheduling key has a queue. For the one
//! workload this process runs: at most [`MONITOR_PLACES`] reads at once, fair across queues (a queue
//! already holding half the places gets no new one while another queue's read waits; a lone queue
//! may use them all), a freed place going to the queue running the fewest and then to the read waiting
//! longest. A read that waits past [`MONITOR_WAIT_SECONDS`] is refused (`QueryCapacityBusy`) and never
//! sent; a read cancelled while it waits gives back its spot, or the place it was just given.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::oneshot;

/// The monitor workload's places (`_per_workload`): the evaluator runs up to 16 checks per replica.
pub const MONITOR_PLACES: usize = 16;
/// How long a monitor read waits for a place (`_wait_seconds`).
pub const MONITOR_WAIT_SECONDS: f64 = 10.0;
/// The share of the places one queue may hold while another queue's read waits.
pub const CONTEXT_SHARE: f64 = 0.5;

struct Waiter {
    order: u64,
    granted: oneshot::Sender<()>,
}

#[derive(Default)]
struct State {
    running: usize,
    by_context: HashMap<String, usize>,
    /// Waiting reads per queue, oldest first.
    queues: HashMap<String, VecDeque<Waiter>>,
    waiting: usize,
    /// Waiters given a place their read hasn't taken up yet.
    granted: HashSet<u64>,
    next_order: u64,
}

/// The admission; clone the `Arc` to share it.
pub struct Admission {
    places: usize,
    context_places: usize,
    wait: Duration,
    state: Mutex<State>,
}

/// A place, held until dropped.
pub struct Place {
    admission: Arc<Admission>,
    context_key: String,
}

impl std::fmt::Debug for Place {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Place")
            .field("context_key", &self.context_key)
            .finish()
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.admission.release(&self.context_key);
    }
}

/// No place came in time: the read was never sent.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Busy {
    pub waited_seconds: f64,
}

/// Takes back a waiter that leaves before its place is taken up (cancelled, or refused).
struct Leaving<'a> {
    admission: &'a Admission,
    context_key: &'a str,
    order: u64,
    armed: bool,
}

impl Drop for Leaving<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.admission.withdraw(self.context_key, self.order);
        }
    }
}

impl Admission {
    pub fn new(places: usize, context_share: f64, wait_seconds: f64) -> Arc<Admission> {
        let context_places = ((places as f64 * context_share).ceil() as usize).max(1);
        Arc::new(Admission {
            places: places.max(1),
            context_places,
            wait: Duration::from_secs_f64(wait_seconds.max(0.0)),
            state: Mutex::new(State::default()),
        })
    }

    /// The monitor workload's admission, as the Python evaluator's process has it.
    pub fn monitor() -> Arc<Admission> {
        Admission::new(MONITOR_PLACES, CONTEXT_SHARE, MONITOR_WAIT_SECONDS)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn running(&self) -> usize {
        self.state().running
    }

    pub fn waiting(&self) -> usize {
        self.state().waiting
    }

    /// Wait for a place for `context_key`, up to the wait limit.
    pub async fn admit(self: &Arc<Self>, context_key: &str) -> Result<Place, Busy> {
        let started = tokio::time::Instant::now();
        let (sender, receiver) = oneshot::channel();
        let order = {
            let mut state = self.state();
            let order = state.next_order;
            state.next_order += 1;
            state
                .queues
                .entry(context_key.to_string())
                .or_default()
                .push_back(Waiter {
                    order,
                    granted: sender,
                });
            state.waiting += 1;
            self.offer(&mut state);
            order
        };
        let mut leaving = Leaving {
            admission: self,
            context_key,
            order,
            armed: true,
        };
        let granted = tokio::time::timeout(self.wait, receiver).await;
        if let Ok(Ok(())) = granted {
            let mut state = self.state();
            if state.granted.remove(&order) {
                leaving.armed = false;
                return Ok(Place {
                    admission: self.clone(),
                    context_key: context_key.to_string(),
                });
            }
        }
        // Refused, always: a place given between the timer and now goes back (the guard's drop).
        drop(leaving);
        Err(Busy {
            waited_seconds: started.elapsed().as_secs_f64(),
        })
    }

    fn withdraw(&self, queue_key: &str, order: u64) {
        let mut state = self.state();
        if state.granted.remove(&order) {
            Self::count_release(&mut state, queue_key);
        } else if let Some(queue) = state.queues.get_mut(queue_key) {
            if let Some(position) = queue.iter().position(|waiter| waiter.order == order) {
                queue.remove(position);
                if queue.is_empty() {
                    state.queues.remove(queue_key);
                }
                state.waiting -= 1;
            }
        }
        self.offer(&mut state);
    }

    fn release(&self, queue_key: &str) {
        let mut state = self.state();
        Self::count_release(&mut state, queue_key);
        self.offer(&mut state);
    }

    fn count_release(state: &mut State, queue_key: &str) {
        state.running = state.running.saturating_sub(1);
        if let Some(count) = state.by_context.get_mut(queue_key) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                state.by_context.remove(queue_key);
            }
        }
    }

    fn may_run(&self, state: &State, queue_key: &str) -> bool {
        if state.running >= self.places {
            return false;
        }
        if state.by_context.get(queue_key).copied().unwrap_or(0) < self.context_places {
            return true;
        }
        // Past its share: only while no other queue's read waits.
        state.waiting == state.queues.get(queue_key).map(VecDeque::len).unwrap_or(0)
    }

    /// Hand free places to the waiters that should have them, best first.
    fn offer(&self, state: &mut State) {
        loop {
            let chosen = state
                .queues
                .iter()
                .filter(|(key, _)| self.may_run(state, key))
                .filter_map(|(key, queue)| queue.front().map(|waiter| (key, waiter.order)))
                .min_by_key(|(key, order)| {
                    (state.by_context.get(*key).copied().unwrap_or(0), *order)
                })
                .map(|(key, _)| key.clone());
            let Some(queue_key) = chosen else {
                return;
            };
            let Some(queue) = state.queues.get_mut(&queue_key) else {
                return;
            };
            let Some(waiter) = queue.pop_front() else {
                return;
            };
            if queue.is_empty() {
                state.queues.remove(&queue_key);
            }
            state.waiting -= 1;
            // A waiter whose read is gone (its receiver dropped) takes no place.
            if waiter.granted.send(()).is_ok() {
                state.running += 1;
                *state.by_context.entry(queue_key).or_insert(0) += 1;
                state.granted.insert(waiter.order);
            }
        }
    }
}
