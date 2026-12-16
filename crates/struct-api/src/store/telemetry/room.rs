//! Waiting for room at a ClickHouse login's query cap, as the hosted service waits for it
//! (`ClickHouseClient._send` and `clickhouse_admission.wait_budget`).
//!
//! A ClickHouse login may be given a cap on the queries it runs at once
//! (`max_concurrent_queries_for_user`). ClickHouse refuses a query past it before running anything
//! (`TOO_MANY_SIMULTANEOUS_QUERIES`, 202, "for user"), and most reads finish within a second, so a
//! read someone waits on is sent again after short pauses while its wait for room lasts: the
//! reader's wait ([`DEFAULT_ROOM_WAIT`] unless set), counted from the read's start, cut so the
//! call's deadline ([`answer_by`]) still leaves a whole query to run. The pauses start at
//! [`FIRST_PAUSE`] and double up to [`MAX_PAUSE`], each drawn from its upper half so readers don't
//! try in step, and each cut to the time left. The first try always goes, however little of the
//! wait is left, and no retry starts at or after its end. A read still refused then fails with
//! ClickHouse's last refusal, which the routes answer busy (`503 telemetry_query_busy`). Each try is
//! a request of its own, so ClickHouse logs each refused try.
//!
//! Only that refusal is waited out. The server's own cap (202 without "for user"), a full queue
//! (745), the login's memory total and every other failure fail at once, and so does any read no
//! caller waits on ([`advisory`]): one the call answers without (a name check's lookup, the sample
//! of known keys, the rollup catalog read, a row estimate, the first hour a rollup holds), or one
//! left running for the next call. It is tried once, and its caller keeps its fallback.
//!
//! A read that waited says so in one line, at the end of its wait: how long, how many tries
//! ClickHouse refused, and whether it got room (info) or ended busy (warning). A read that never
//! waited says nothing here.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

/// How long a read someone waits on may wait for room at its login's query cap, unless the reader
/// is given another wait: the hosted service's wait for an interactive read.
pub const DEFAULT_ROOM_WAIT: Duration = Duration::from_secs(20);
/// What a call's deadline must still leave a read to run, the longest a query runs.
pub const WHOLE_QUERY: Duration = Duration::from_secs(30);
/// The first pause before a read is sent again.
pub const FIRST_PAUSE: Duration = Duration::from_millis(50);
/// The longest pause: they double up to it.
pub const MAX_PAUSE: Duration = Duration::from_millis(500);

/// How a pause is drawn: a duration between the two given, the lower half's end and the pause.
pub type Jitter = Arc<dyn Fn(Duration, Duration) -> Duration + Send + Sync>;

tokio::task_local! {
    /// Set for the reads no caller waits on ([`advisory`]).
    static ADVISORY: ();
    /// The latest a retry for room may start in the call: its deadline, less what it leaves for
    /// the read itself ([`answer_by`], [`answer_by_leaving`]).
    static ROOM_BY: Instant;
}

/// `read`, with every ClickHouse read it makes tried once at its login's query cap: a read the
/// call can answer without, or one left running for the next call and the caches. Its caller keeps
/// its fallback when the read is refused.
pub async fn advisory<F: Future>(read: F) -> F::Output {
    ADVISORY.scope((), read).await
}

/// `call`, whose reads wait for room only while `deadline` still leaves a whole query
/// ([`WHOLE_QUERY`]) to run. A deadline already set and earlier holds.
pub async fn answer_by<F: Future>(deadline: Instant, call: F) -> F::Output {
    answer_by_leaving(deadline, WHOLE_QUERY, call).await
}

/// [`answer_by`], for a call whose own time is shorter than a whole query: its reads wait for room
/// only while `deadline` still leaves `leave` for the read itself. The services list's reads have
/// 30 seconds in all and leave 10, so they wait the hosted service's 20 seconds, and no longer
/// whatever the reader's wait: then they end busy before those 30 seconds do. A limit already set
/// and earlier holds.
pub async fn answer_by_leaving<F: Future>(
    deadline: Instant,
    leave: Duration,
    call: F,
) -> F::Output {
    let by = deadline.checked_sub(leave).unwrap_or_else(Instant::now);
    let by = ROOM_BY.try_with(|outer| (*outer).min(by)).unwrap_or(by);
    ROOM_BY.scope(by, call).await
}

/// Whether ClickHouse refused a read because its login already runs as many queries as it may
/// (`TOO_MANY_SIMULTANEOUS_QUERIES`, 202, "Too many simultaneous queries for user"): the one
/// refusal a read waits out. Not the server's own cap, which is 202 too.
pub fn at_login_query_cap(code: Option<u32>, message: &str) -> bool {
    const CAP: &str = "Too many simultaneous queries for user";
    code == Some(202)
        && message.match_indices(CAP).any(|(at, _)| {
            !message[at + CAP.len()..]
                .chars()
                .next()
                .is_some_and(|next| next.is_alphanumeric() || next == '_')
        })
}

/// How long a read that starts at `now` may wait for room: `wait`, cut to what the call's deadline
/// leaves after the read itself; nothing for an advisory read.
fn budget(wait: Duration, now: Instant) -> Duration {
    if ADVISORY.try_with(|_| ()).is_ok() {
        return Duration::ZERO;
    }
    match ROOM_BY.try_with(|by| *by) {
        Ok(by) => wait.min(by.saturating_duration_since(now)),
        Err(_) => wait,
    }
}

/// A pause drawn uniformly from `[low, high]`, from the system's random generator; `high` when it
/// gives nothing.
pub fn random_jitter() -> Jitter {
    Arc::new(|low: Duration, high: Duration| {
        use ring::rand::SecureRandom;
        let mut bytes = [0u8; 8];
        if ring::rand::SystemRandom::new().fill(&mut bytes).is_err() || high <= low {
            return high;
        }
        let fraction = (u64::from_le_bytes(bytes) >> 11) as f64 / (1u64 << 53) as f64;
        low + (high - low).mul_f64(fraction)
    })
}

/// Send a read with `send` until ClickHouse no longer refuses it at its login's query cap, or the
/// read's wait for room (`wait`, [`budget`]) is over; then its last answer. `refused` tells a
/// refusal at the cap from any other failure, which is answered at once.
pub async fn with_room<T, E, F, Fut>(
    wait: Duration,
    jitter: &Jitter,
    refused: impl Fn(&E) -> bool,
    mut send: F,
) -> Result<T, E>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let started = Instant::now();
    let until = started + budget(wait, started);
    let mut pause = FIRST_PAUSE;
    let (mut refusals, mut waited) = (0u32, false);
    loop {
        match send().await {
            Err(error) if refused(&error) => {
                refusals += 1;
                match pause_before_retry(pause, until, jitter).await {
                    Some(true) => waited = true,
                    slept => {
                        if waited || slept.is_some() {
                            tracing::warn!(
                                waited_ms = started.elapsed().as_millis() as u64,
                                refusals,
                                outcome = "busy",
                                "a ClickHouse read waited for room at its login's query cap and \
                                 is answered busy"
                            );
                        }
                        return Err(error);
                    }
                }
                pause = (pause * 2).min(MAX_PAUSE);
            }
            answer => {
                if waited {
                    tracing::info!(
                        waited_ms = started.elapsed().as_millis() as u64,
                        refusals,
                        outcome = "room",
                        "a ClickHouse read waited for room at its login's query cap and got it"
                    );
                }
                return answer;
            }
        }
    }
}

/// Wait before the next try: `pause` drawn from its upper half, cut to the time left before
/// `until`. Whether the next try may start, which is never at or after `until`: `Some(false)` after
/// a cut pause, and `None` with no time left, at once and without waiting.
async fn pause_before_retry(pause: Duration, until: Instant, jitter: &Jitter) -> Option<bool> {
    let left = until.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return None;
    }
    let drawn = jitter(pause / 2, pause);
    tokio::time::sleep(left.min(drawn)).await;
    Some(drawn < left && Instant::now() < until)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    const AT_CAP: &str = "Code: 202. DB::Exception: Too many simultaneous queries for user \
        telemetry_interactive. Current: 8, maximum: 8. (TOO_MANY_SIMULTANEOUS_QUERIES)";

    fn upper_bound() -> Jitter {
        Arc::new(|_, high| high)
    }

    /// A read ClickHouse refuses at the login's cap `refusals` times, then answers; the tries'
    /// times since the start.
    async fn refused_then_answered(
        wait: Duration,
        refusals: usize,
    ) -> (Result<&'static str, (u32, String)>, Vec<Duration>) {
        let started = Instant::now();
        let tries = Mutex::new(Vec::new());
        let answer = with_room(
            wait,
            &upper_bound(),
            |(code, message): &(u32, String)| at_login_query_cap(Some(*code), message),
            || {
                let mut tries = tries.lock().unwrap();
                tries.push(started.elapsed());
                let refused = tries.len() <= refusals;
                async move {
                    if refused {
                        Err((202, AT_CAP.to_owned()))
                    } else {
                        Ok("rows")
                    }
                }
            },
        )
        .await;
        (answer, tries.into_inner().unwrap())
    }

    fn pauses(tries: &[Duration]) -> Vec<u64> {
        tries
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).as_millis() as u64)
            .collect()
    }

    #[test]
    fn only_the_login_s_query_cap_is_waited_out() {
        assert!(at_login_query_cap(Some(202), AT_CAP));
        // The server's own cap is 202 too.
        assert!(!at_login_query_cap(
            Some(202),
            "Code: 202. DB::Exception: Too many simultaneous queries. Maximum: 100."
        ));
        assert!(!at_login_query_cap(
            Some(745),
            "Code: 745. DB::Exception: Too many simultaneous queries for user x"
        ));
        assert!(!at_login_query_cap(
            Some(241),
            "Code: 241. DB::Exception: User memory limit exceeded"
        ));
        assert!(!at_login_query_cap(
            Some(202),
            "Too many simultaneous queries for users"
        ));
        assert!(!at_login_query_cap(None, AT_CAP));
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_refused_at_the_cap_is_sent_again_until_it_gets_in() {
        let (answer, tries) = refused_then_answered(DEFAULT_ROOM_WAIT, 2).await;
        assert_eq!(answer, Ok("rows"));
        assert_eq!(pauses(&tries), [50, 100]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_pauses_double_to_half_a_second_and_stop_at_the_wait_s_end() {
        // The hosted vectors: a wait of 1 s, every try refused, the jitter at each pause's upper
        // bound: pauses of 0.05, 0.1, 0.2, 0.4 and the 0.25 s left, then the last refusal.
        let (answer, tries) = refused_then_answered(Duration::from_secs(1), usize::MAX).await;
        assert_eq!(answer.unwrap_err().0, 202);
        assert_eq!(pauses(&tries), [50, 100, 200, 400]);
        assert_eq!(tries.len(), 5);
        // A whole wait: 20 s of pauses at most, then the refusal.
        let (answer, tries) = refused_then_answered(DEFAULT_ROOM_WAIT, usize::MAX).await;
        assert!(answer.is_err());
        assert!(*tries.last().unwrap() < DEFAULT_ROOM_WAIT);
        assert!(pauses(&tries).iter().all(|pause| *pause <= 500));
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_s_deadline_cuts_the_wait_to_what_it_leaves_after_a_whole_query() {
        // A deadline that leaves 0.5 s after a whole query: pauses of 0.05, 0.1, 0.2, then 0.15 s
        // and no retry.
        let started = Instant::now();
        let deadline = started + WHOLE_QUERY + Duration::from_millis(500);
        let (answer, tries) = answer_by(
            deadline,
            refused_then_answered(DEFAULT_ROOM_WAIT, usize::MAX),
        )
        .await;
        assert!(answer.is_err());
        assert_eq!(pauses(&tries), [50, 100, 200]);
        assert_eq!(started.elapsed(), Duration::from_millis(500));
        // One that leaves nothing: one try, no pause.
        let (answer, tries) = answer_by(
            Instant::now() + WHOLE_QUERY,
            refused_then_answered(DEFAULT_ROOM_WAIT, usize::MAX),
        )
        .await;
        assert!(answer.is_err());
        assert_eq!(tries.len(), 1);
        // An earlier deadline already set holds inside a later one.
        let outer = Instant::now() + WHOLE_QUERY + Duration::from_millis(100);
        let (_, tries) = answer_by(
            outer,
            answer_by(
                outer + Duration::from_secs(60),
                refused_then_answered(DEFAULT_ROOM_WAIT, usize::MAX),
            ),
        )
        .await;
        assert_eq!(pauses(&tries), [50]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_with_0_4_seconds_left_cuts_its_last_pause() {
        // The hosted vector of a read with 0.4 s of its wait left (19.6 of its 20 s spent): pauses
        // of 0.05, 0.1 and 0.2 s, then the 0.05 s left, and no retry after it.
        let deadline = Instant::now() + WHOLE_QUERY + Duration::from_millis(400);
        let (_, tries) = answer_by(
            deadline,
            refused_then_answered(DEFAULT_ROOM_WAIT, usize::MAX),
        )
        .await;
        assert_eq!(pauses(&tries), [50, 100, 200]);
        assert_eq!(tries.len(), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn an_advisory_read_and_a_read_without_a_wait_are_tried_once() {
        let (answer, tries) = advisory(refused_then_answered(DEFAULT_ROOM_WAIT, 2)).await;
        assert!(answer.is_err());
        assert_eq!(tries.len(), 1);
        let (answer, tries) = refused_then_answered(Duration::ZERO, 2).await;
        assert!(answer.is_err());
        assert_eq!(tries.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn any_other_refusal_is_answered_at_once() {
        let tries = Mutex::new(0);
        let answer: Result<(), (u32, String)> = with_room(
            DEFAULT_ROOM_WAIT,
            &upper_bound(),
            |(code, message): &(u32, String)| at_login_query_cap(Some(*code), message),
            || {
                *tries.lock().unwrap() += 1;
                async {
                    Err((
                        202,
                        "Code: 202. DB::Exception: Too many simultaneous queries. Maximum: 100"
                            .to_owned(),
                    ))
                }
            },
        )
        .await;
        assert!(answer.is_err());
        assert_eq!(*tries.lock().unwrap(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_cancelled_while_it_waits_sends_nothing_more() {
        let tries = Arc::new(Mutex::new(0));
        let counted = tries.clone();
        let read = tokio::spawn(async move {
            with_room(
                DEFAULT_ROOM_WAIT,
                &upper_bound(),
                |(code, message): &(u32, String)| at_login_query_cap(Some(*code), message),
                || {
                    *counted.lock().unwrap() += 1;
                    async { Err::<(), _>((202, AT_CAP.to_owned())) }
                },
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(120)).await;
        read.abort();
        let sent = *tries.lock().unwrap();
        assert_eq!(sent, 2, "tries at 0 and 50 ms, the next due at 150 ms");
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(*tries.lock().unwrap(), sent);
    }

    #[test]
    fn the_random_pause_stays_in_its_upper_half() {
        let jitter = random_jitter();
        for _ in 0..1000 {
            let drawn = jitter(Duration::from_millis(25), Duration::from_millis(50));
            assert!(drawn >= Duration::from_millis(25) && drawn <= Duration::from_millis(50));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_call_shorter_than_a_whole_query_leaves_the_read_what_it_says() {
        // The services list's reads: 30 seconds in all, 10 left for the read. A wait of 60 is cut
        // to 20, and the hosted 20 stays 20.
        for wait in [60, 20] {
            let started = Instant::now();
            let (answer, tries) = answer_by_leaving(
                started + Duration::from_secs(30),
                Duration::from_secs(10),
                refused_then_answered(Duration::from_secs(wait), usize::MAX),
            )
            .await;
            assert!(answer.is_err());
            let last = *tries.last().unwrap();
            assert!(last >= Duration::from_millis(19_500), "{wait}: {last:?}");
            assert!(last < Duration::from_secs(20), "{wait}: {last:?}");
            assert_eq!(started.elapsed(), Duration::from_secs(20), "{wait}");
        }
        // Inside a call whose own limit is earlier, the earlier holds.
        let started = Instant::now();
        let (_, tries) = answer_by(
            started + Duration::from_secs(31),
            answer_by_leaving(
                started + Duration::from_secs(30),
                Duration::from_secs(10),
                refused_then_answered(Duration::from_secs(60), usize::MAX),
            ),
        )
        .await;
        assert!(*tries.last().unwrap() < Duration::from_secs(1), "{tries:?}");
    }

    /// Every line logged while `run` runs.
    async fn logged<F: Future>(run: F) -> Vec<String> {
        #[derive(Clone)]
        struct Lines(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Lines {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let lines = Lines(Arc::new(Mutex::new(Vec::new())));
        let writer = lines.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        {
            let _guard = tracing::subscriber::set_default(subscriber);
            // Another test may have met these lines first with no subscriber, which tracing keeps
            // as "never": ask again now that one listens.
            tracing::callsite::rebuild_interest_cache();
            run.await;
        }
        let text = String::from_utf8(lines.0.lock().unwrap().clone()).unwrap();
        text.lines().map(str::to_owned).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_that_waited_says_so_once_and_one_that_did_not_says_nothing() {
        let lines = logged(async {
            // Waited through two refusals and got room.
            let _ = refused_then_answered(Duration::from_secs(20), 2).await;
            // Waited its second and is answered busy.
            let _ = refused_then_answered(Duration::from_secs(1), usize::MAX).await;
            // No wait: refused once, busy at once. Never refused.
            let _ = refused_then_answered(Duration::ZERO, usize::MAX).await;
            let _ = refused_then_answered(Duration::from_secs(20), 0).await;
        })
        .await;
        assert_eq!(lines.len(), 2, "{lines:#?}");
        let (room, busy) = (&lines[0], &lines[1]);
        assert!(room.contains("INFO") && room.contains("got it"), "{room}");
        assert!(
            room.contains("waited_ms=150") && room.contains("refusals=2"),
            "{room}"
        );
        assert!(
            busy.contains("WARN") && busy.contains("answered busy"),
            "{busy}"
        );
        assert!(
            busy.contains("waited_ms=1000") && busy.contains("refusals=5"),
            "{busy}"
        );
    }
}
