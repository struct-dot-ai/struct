//! The supervisor's runtime. It starts the image's units in order, each only once every unit
//! before it is up; restarts a process that stops by itself, within a budget; and on a stop
//! signal, or when the budget runs out, stops them in order and returns the container's exit
//! code. It is the container's first process, so it also reaps every child that ends, its own
//! or one left behind by another process.
//!
//! One thread does all of this. Signals are blocked in every thread and read with
//! `sigtimedwait`, so waiting, reaping and stopping happen in one place and in order; the only
//! other threads copy the processes' output to standard output.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::{self, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::log;

/// How many times a process may stop by itself within `WINDOW` and still be restarted. The next
/// failure within the window stops the container with exit code 1.
pub const RESTARTS: usize = 5;
pub const WINDOW: Duration = Duration::from_secs(5 * 60);
/// The longest wait before a restart. The waits are 1, 2, 4, 8 and 16 seconds.
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// How long a helper asked to end, by its timeout or a stop, gets before SIGKILL.
const HELPER_STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// The most of a helper's standard output the supervisor keeps. A helper that writes more has
/// failed: what it reads are ClickHouse's answers and the binary's usage, a few kilobytes each.
const CAPTURE_LIMIT: usize = 1 << 20;
/// How long the shutdown waits for a process it killed before it leaves it and goes on. A killed
/// process ends at once unless it is stuck in the kernel.
const AFTER_KILL: Duration = Duration::from_secs(1);

/// Exit codes of the container.
pub const EXIT_STOPPED: i32 = 0;
pub const EXIT_FAILED: i32 = 1;
pub const EXIT_MISCONFIGURED: i32 = 2;

pub type Pid = libc::pid_t;

/// Blocks the signals the supervisor reads, then reads them one at a time.
pub struct Signals {
    set: libc::sigset_t,
}

impl Signals {
    /// Blocks SIGTERM, SIGINT, SIGQUIT, SIGHUP and SIGCHLD in this thread and in every thread
    /// started after it. Call it before starting any thread. A child would inherit the blocked
    /// signals, so every child is started through [`reset_child_signals`].
    pub fn block() -> Signals {
        // SAFETY: sigset_t is plain data; the calls only read and write the set and the
        // calling thread's mask.
        unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut set);
            for signal in [
                libc::SIGTERM,
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGHUP,
                libc::SIGCHLD,
            ] {
                libc::sigaddset(&mut set, signal);
            }
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
            Signals { set }
        }
    }

    /// The next blocked signal, waiting up to `timeout` for one; `None` if none came.
    fn next(&self, timeout: Duration) -> Option<libc::c_int> {
        let timeout = libc::timespec {
            tv_sec: timeout.as_secs() as libc::time_t,
            tv_nsec: timeout.subsec_nanos() as libc::c_long,
        };
        loop {
            // SAFETY: the set and the timeout outlive the call; no siginfo is asked for.
            let signal = unsafe { libc::sigtimedwait(&self.set, std::ptr::null_mut(), &timeout) };
            if signal > 0 {
                return Some(signal);
            }
            if io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                return None;
            }
        }
    }
}

/// How a process ended, from its wait status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Exit(pub libc::c_int);

impl Exit {
    pub fn code(self) -> Option<i32> {
        libc::WIFEXITED(self.0).then(|| libc::WEXITSTATUS(self.0))
    }

    pub fn signal(self) -> Option<i32> {
        libc::WIFSIGNALED(self.0).then(|| libc::WTERMSIG(self.0))
    }

    pub fn success(self) -> bool {
        self.code() == Some(0)
    }
}

impl fmt::Display for Exit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.code(), self.signal()) {
            (Some(code), _) => write!(f, "exited with code {code}"),
            (_, Some(signal)) => write!(f, "was killed by {}", signal_name(signal)),
            _ => write!(f, "ended with wait status {}", self.0),
        }
    }
}

pub fn signal_name(signal: libc::c_int) -> String {
    let name = match signal {
        libc::SIGHUP => "SIGHUP",
        libc::SIGINT => "SIGINT",
        libc::SIGQUIT => "SIGQUIT",
        libc::SIGILL => "SIGILL",
        libc::SIGABRT => "SIGABRT",
        libc::SIGBUS => "SIGBUS",
        libc::SIGKILL => "SIGKILL",
        libc::SIGSEGV => "SIGSEGV",
        libc::SIGPIPE => "SIGPIPE",
        libc::SIGTERM => "SIGTERM",
        _ => return format!("signal {signal}"),
    };
    name.to_owned()
}

/// Whether a process that stops by itself is started again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restart {
    /// Always: any exit the supervisor did not ask for is a failure.
    Always,
    /// Only after a failure: an exit with code 0 means the process had nothing more to do; it
    /// stays down and the others keep running.
    OnFailure,
}

/// One thing the supervisor runs, in start order.
#[derive(Clone, Debug)]
pub struct Unit {
    pub name: &'static str,
    pub restart: Restart,
    /// The signal that asks the process to stop, and how long it gets before SIGKILL.
    pub stop_signal: libc::c_int,
    pub stop_timeout: Duration,
    /// Units stop from the highest rank to the lowest; units of one rank stop together.
    pub stop_rank: u8,
    /// Whether its start waits until it answers a readiness check.
    pub ready_check: bool,
}

/// What starting a unit came to.
#[derive(Debug)]
pub enum Start {
    /// The process is ready, or the step is done.
    Up,
    /// It failed; it counts against the restart budget.
    Failed(String),
    /// The process ended before it was ready.
    Ended(Exit),
    /// Trying again cannot help: the container stops with exit code 1.
    Fatal(String),
    /// A setting is wrong, as the process itself found: the container stops with exit code 2.
    Misconfigured(String),
    /// Something it needs went down while it waited; it starts again once that is back, and
    /// this does not count as a failure.
    Abandoned,
    /// A stop was asked for while it started.
    Stopping,
}

/// Starts units. The image implements it; the runtime calls it in order.
pub trait Starter {
    /// Starts unit `index`: a process unit spawns its process with [`Runtime::spawn`] and returns
    /// once it is ready.
    fn start(&mut self, index: usize, runtime: &mut Runtime) -> Start;
}

#[derive(Clone, Copy, Debug)]
enum State {
    /// Not running: it starts once `due` has passed and every unit before it is up.
    Waiting {
        due: Instant,
    },
    Starting {
        pid: Option<Pid>,
    },
    /// A ready process, or a finished step (no pid).
    Up {
        pid: Option<Pid>,
    },
    /// It exited with code 0 by itself and is not restarted.
    Finished,
    Stopped,
}

enum Stop {
    /// A stop signal arrived.
    Asked,
    /// A unit could not be kept up.
    Failed,
    /// A unit found a setting wrong.
    Misconfigured,
}

/// The output of a short helper command.
pub struct Helper {
    pub exit: Exit,
    pub stdout: Vec<u8>,
}

/// Where a helper's standard output goes.
pub enum Output {
    /// Read and returned.
    Capture,
    /// Printed under this name.
    Log(&'static str),
}

pub struct Runtime {
    signals: Signals,
    units: Vec<Unit>,
    states: Vec<State>,
    failures: Vec<VecDeque<Instant>>,
    /// Children someone waits for: the units' processes and helpers.
    watched: HashSet<Pid>,
    /// Exits of watched children that nobody has collected yet.
    exits: HashMap<Pid, Exit>,
    stop: Option<Stop>,
    stopping: bool,
    /// A second stop signal: kill what is left without waiting.
    force: bool,
    announced: bool,
}

impl Runtime {
    pub fn new(signals: Signals, units: Vec<Unit>) -> Runtime {
        let now = Instant::now();
        Runtime {
            signals,
            states: vec![State::Waiting { due: now }; units.len()],
            failures: vec![VecDeque::new(); units.len()],
            units,
            watched: HashSet::new(),
            exits: HashMap::new(),
            stop: None,
            stopping: false,
            force: false,
            announced: false,
        }
    }

    /// Runs until a stop is asked for or a unit cannot be kept up, then stops everything and
    /// returns the container's exit code.
    pub fn run(mut self, starter: &mut dyn Starter) -> i32 {
        while self.stop.is_none() {
            let next = self
                .states
                .iter()
                .position(|state| !matches!(state, State::Up { .. } | State::Finished));
            let Some(index) = next else {
                if !self.announced {
                    self.announced = true;
                    log::say("all processes are up");
                }
                self.pump(Duration::from_secs(1));
                continue;
            };
            let State::Waiting { due } = self.states[index] else {
                // Only a unit being started is Starting, and none is here.
                unreachable!("unit {index} is neither up nor waiting");
            };
            let now = Instant::now();
            if due > now {
                self.pump((due - now).min(Duration::from_secs(1)));
                continue;
            }
            self.states[index] = State::Starting { pid: None };
            let began = Instant::now();
            let result = starter.start(index, &mut self);
            // A unit before this one that went down meanwhile is first in line again; the loop
            // starts it next.
            self.started(index, result, began);
        }
        self.shutdown()
    }

    fn started(&mut self, index: usize, result: Start, began: Instant) {
        let name = self.units[index].name;
        let pid = match self.states[index] {
            State::Starting { pid } => pid,
            _ => None,
        };
        if self.stop.is_some() {
            // Stopping, asked for or after a failure: nothing counts as a failure now and nothing
            // starts again. A process this start left running is the shutdown's to stop.
            self.states[index] = match (result, pid) {
                (Start::Up, pid) => State::Up { pid },
                (Start::Ended(_), pid) => {
                    self.ended_before_ready(pid);
                    State::Stopped
                }
                (_, Some(pid)) => State::Starting { pid: Some(pid) },
                (_, None) => State::Stopped,
            };
            return;
        }
        match result {
            Start::Up => {
                self.states[index] = State::Up { pid };
                if pid.is_some() {
                    let elapsed = began.elapsed().as_secs_f64();
                    if self.units[index].ready_check {
                        log::say(format!("{name} is ready ({elapsed:.1}s)"));
                    } else {
                        log::say(format!(
                            "{name} started; it has no readiness check, so nothing waits for it"
                        ));
                    }
                }
            }
            Start::Ended(exit) => {
                self.ended_before_ready(pid);
                if self.units[index].restart == Restart::OnFailure && exit.success() {
                    log::say(format!(
                        "{name} {exit} by itself; it is not restarted, and the other processes \
                         keep running"
                    ));
                    self.states[index] = State::Finished;
                } else {
                    log::say(format!("{name} {exit} before it was ready"));
                    self.failed(index);
                }
            }
            Start::Failed(reason) => {
                log::say(format!("{name} {reason}"));
                self.kill_and_wait(pid);
                self.failed(index);
            }
            Start::Fatal(reason) => {
                log::say(format!("{name}: {reason}"));
                self.kill_and_wait(pid);
                self.states[index] = State::Stopped;
                self.fail();
            }
            Start::Misconfigured(reason) => {
                log::say(format!("{name}: {reason}"));
                self.kill_and_wait(pid);
                self.states[index] = State::Stopped;
                self.stop = Some(Stop::Misconfigured);
            }
            Start::Abandoned => {
                self.kill_and_wait(pid);
                self.states[index] = State::Waiting {
                    due: Instant::now(),
                };
            }
            // The state stays Starting, so the shutdown stops its process.
            Start::Stopping => {}
        }
    }

    /// Counts a failure of unit `index`: it starts again after a backoff, or, past the budget,
    /// the container stops.
    fn failed(&mut self, index: usize) {
        let name = self.units[index].name;
        let now = Instant::now();
        let count = count_failure(&mut self.failures[index], now);
        if count > RESTARTS {
            log::say(format!(
                "{name} failed {count} times within {} minutes; stopping the container",
                WINDOW.as_secs() / 60
            ));
            self.states[index] = State::Stopped;
            self.fail();
            return;
        }
        let backoff = backoff(count);
        log::say(format!(
            "{name} starts again in {}s (failure {count}; failure {} within {} minutes stops the \
             container)",
            backoff.as_secs(),
            RESTARTS + 1,
            WINDOW.as_secs() / 60
        ));
        self.states[index] = State::Waiting { due: now + backoff };
    }

    fn fail(&mut self) {
        if !matches!(self.stop, Some(Stop::Failed)) {
            self.stop = Some(Stop::Failed);
        }
    }

    /// True once a stop is asked for or the container is failing.
    pub fn stopping(&self) -> bool {
        self.stop.is_some()
    }

    /// True when every unit before `index` is up (or has finished on purpose).
    pub fn all_up_before(&self, index: usize) -> bool {
        self.states[..index]
            .iter()
            .all(|state| matches!(state, State::Up { .. } | State::Finished))
    }

    /// Spawns unit `index`'s process in its own process group, with its output copied to
    /// standard output under the unit's name.
    pub fn spawn(&mut self, index: usize, mut command: Command) -> Result<Pid, String> {
        let name = self.units[index].name;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        let pid = self.spawn_logged(name, command)?;
        self.states[index] = State::Starting { pid: Some(pid) };
        Ok(pid)
    }

    fn spawn_logged(&mut self, name: &'static str, mut command: Command) -> Result<Pid, String> {
        let program = command.get_program().to_string_lossy().into_owned();
        reset_child_signals(&mut command);
        let mut child = command
            .spawn()
            .map_err(|error| format!("could not start {program}: {error}"))?;
        let pid = child.id() as Pid;
        self.watched.insert(pid);
        for source in [
            child
                .stdout
                .take()
                .map(|out| Box::new(out) as Box<dyn Read + Send>),
            child
                .stderr
                .take()
                .map(|err| Box::new(err) as Box<dyn Read + Send>),
        ]
        .into_iter()
        .flatten()
        {
            let copier = thread::Builder::new()
                .name(format!("{name}-output"))
                .spawn(move || log::copy_lines(name, source));
            if let Err(error) = copier {
                // Its output would fill the pipe and stop it; better not to run it at all. Nothing
                // waits for it now: the runtime reaps it as a child nobody watches.
                signal(-pid, libc::SIGKILL);
                signal(pid, libc::SIGKILL);
                self.forget(Some(pid));
                return Err(format!("could not read the output of {program}: {error}"));
            }
        }
        // The child is never waited on through `child`: the runtime reaps it.
        Ok(pid)
    }

    /// Waits until the process `pid` is ready, checking with `ready` about four times a second,
    /// for at most `timeout`. It ends early if the process ends or a stop is asked for.
    pub fn wait_until_ready(
        &mut self,
        pid: Pid,
        timeout: Duration,
        mut ready: impl FnMut(&mut Runtime) -> bool,
    ) -> Start {
        let began = Instant::now();
        loop {
            if self.stopping() {
                return Start::Stopping;
            }
            if let Some(exit) = self.take_exit(pid) {
                return Start::Ended(exit);
            }
            if ready(self) {
                return Start::Up;
            }
            if began.elapsed() >= timeout {
                return Start::Failed(format!("was not ready within {}s", timeout.as_secs()));
            }
            self.pump(Duration::from_millis(250));
        }
    }

    /// Waits `duration`, still reading signals and reaping, and returns early with `false` if a
    /// stop is asked for or `keep_waiting` says to give up.
    pub fn pause(
        &mut self,
        duration: Duration,
        mut keep_waiting: impl FnMut(&Runtime) -> bool,
    ) -> bool {
        let until = Instant::now() + duration;
        loop {
            if self.stopping() || !keep_waiting(self) {
                return false;
            }
            let now = Instant::now();
            if now >= until {
                return true;
            }
            self.pump((until - now).min(Duration::from_millis(250)));
        }
    }

    /// Runs a short command to its end, at most `timeout`, with `input` on its standard input.
    /// Its standard error is printed under `name`. A stop asked for meanwhile ends it. It runs in
    /// its own process group, which goes with it: when it ends, anything it started and left
    /// behind is killed, so its output is read to the end and nothing outlives it.
    pub fn run_helper(
        &mut self,
        name: &'static str,
        mut command: Command,
        input: Option<&[u8]>,
        output: Output,
        timeout: Duration,
    ) -> Result<Helper, String> {
        let program = command.get_program().to_string_lossy().into_owned();
        if self.stopping() {
            return Err(format!(
                "{program} was not run because the container is stopping"
            ));
        }
        command
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        reset_child_signals(&mut command);
        let mut child = command
            .spawn()
            .map_err(|error| format!("could not run {program}: {error}"))?;
        let pid = child.id() as Pid;
        self.watched.insert(pid);
        if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
            // Small enough for the pipe's buffer; dropping it closes the helper's input.
            let _ = stdin.write_all(input);
        }
        let stdout = child.stdout.take();
        let reader = match output {
            Output::Capture => {
                stdout.map(|stdout| thread::spawn(move || read_capped(stdout, CAPTURE_LIMIT)))
            }
            Output::Log(name) => {
                if let Some(stdout) = stdout {
                    thread::spawn(move || log::copy_lines(name, stdout));
                }
                None
            }
        };
        if let Some(stderr) = child.stderr.take() {
            thread::spawn(move || log::copy_lines(name, stderr));
        }
        let began = Instant::now();
        let mut asked_to_end: Option<Instant> = None;
        let exit = loop {
            if let Some(exit) = self.take_exit(pid) {
                break exit;
            }
            match asked_to_end {
                None if self.stopping() || began.elapsed() >= timeout => {
                    // SIGTERM to the helper alone first: initdb removes what it made when asked
                    // to stop, and stops the postgres it runs itself.
                    signal(pid, libc::SIGTERM);
                    asked_to_end = Some(Instant::now());
                }
                // Then SIGKILL to its whole group; at once after a second stop signal.
                Some(at) if self.force || at.elapsed() >= HELPER_STOP_TIMEOUT => {
                    signal(-pid, libc::SIGKILL);
                }
                _ => {}
            }
            self.pump(Duration::from_millis(50));
        };
        // Whatever it started and left in its group goes with it, so its output pipes close.
        signal(-pid, libc::SIGKILL);
        let (stdout, overflowed) = reader
            .map(|reader| reader.join().unwrap_or_default())
            .unwrap_or_default();
        if asked_to_end.is_some() {
            return Err(if self.stopping() {
                format!("{program} was stopped because the container is stopping")
            } else {
                format!("{program} did not finish within {}s", timeout.as_secs())
            });
        }
        if overflowed {
            return Err(format!(
                "{program} wrote more than {} KiB to its standard output; its answer was not used",
                CAPTURE_LIMIT / 1024
            ));
        }
        Ok(Helper { exit, stdout })
    }

    /// Reads the signals that have arrived, waiting up to `timeout` for the first, and reaps
    /// every child that has ended.
    pub fn pump(&mut self, timeout: Duration) {
        let mut wait = timeout;
        while let Some(signal) = self.signals.next(wait) {
            wait = Duration::ZERO;
            match signal {
                libc::SIGTERM | libc::SIGINT | libc::SIGQUIT => self.asked_to_stop(signal),
                // SIGCHLD: reaped below. SIGHUP: nothing to reload; ignored.
                _ => {}
            }
        }
        self.reap();
    }

    /// The first stop signal stops everything in order; another one, at any time after it, kills
    /// whatever is still running without waiting.
    fn asked_to_stop(&mut self, signal: libc::c_int) {
        if self.stop.is_none() {
            log::say(format!("{}: stopping", signal_name(signal)));
            self.stop = Some(Stop::Asked);
        } else if !self.force {
            self.force = true;
            log::say(format!(
                "{} again: killing what is still running",
                signal_name(signal)
            ));
        }
    }

    fn reap(&mut self) {
        loop {
            let mut status = 0;
            // SAFETY: status is a valid place for the wait status.
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid <= 0 {
                return;
            }
            self.ended(pid, Exit(status));
        }
    }

    /// A child ended. A running unit that ended by itself is handled here; any other watched
    /// child's exit is kept for whoever waits on it. Children nobody watches, such as processes
    /// a unit left behind, are only reaped.
    fn ended(&mut self, pid: Pid, exit: Exit) {
        let unit = self
            .states
            .iter()
            .position(|state| matches!(state, State::Up { pid: Some(up) } if *up == pid));
        match unit {
            // After a stop is asked for, an exit is the shutdown's to collect, not a failure.
            Some(index) if self.stop.is_none() => {
                self.watched.remove(&pid);
                // Anything the process started and left behind goes with it.
                signal(-pid, libc::SIGKILL);
                let name = self.units[index].name;
                if self.units[index].restart == Restart::OnFailure && exit.success() {
                    log::say(format!(
                        "{name} {exit} by itself; it is not restarted, and the other processes \
                         keep running"
                    ));
                    self.states[index] = State::Finished;
                } else {
                    log::say(format!("{name} stopped unexpectedly: it {exit}"));
                    self.failed(index);
                }
            }
            _ if self.watched.contains(&pid) => {
                self.exits.insert(pid, exit);
            }
            _ => {}
        }
    }

    /// The exit of a watched child, once it has ended.
    pub fn take_exit(&mut self, pid: Pid) -> Option<Exit> {
        let exit = self.exits.remove(&pid)?;
        self.watched.remove(&pid);
        Some(exit)
    }

    fn forget(&mut self, pid: Option<Pid>) {
        if let Some(pid) = pid {
            self.watched.remove(&pid);
            self.exits.remove(&pid);
        }
    }

    /// A unit's process ended before it was ready. As when a running unit ends, whatever it left in
    /// its process group goes too, so nothing it started holds its output or outlives it. A
    /// process that leaves its group, as PostgreSQL's own processes do, is its own to end:
    /// PostgreSQL's end when their postmaster is gone.
    fn ended_before_ready(&mut self, pid: Option<Pid>) {
        if let Some(pid) = pid {
            signal(-pid, libc::SIGKILL);
        }
        self.forget(pid);
    }

    /// Kills a unit's process group and waits, briefly, until its process has ended, so a
    /// process is never started twice.
    fn kill_and_wait(&mut self, pid: Option<Pid>) {
        let Some(pid) = pid else { return };
        signal(-pid, libc::SIGKILL);
        signal(pid, libc::SIGKILL);
        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(10) {
            if self.take_exit(pid).is_some() {
                return;
            }
            if !self.watched.contains(&pid) {
                return;
            }
            self.pump(Duration::from_millis(50));
        }
        log::say(format!("process {pid} did not end after SIGKILL"));
    }

    /// Stops every unit still running, from the highest stop rank down, and returns the exit
    /// code: 0 after a stop signal, 1 when a unit could not be kept up.
    fn shutdown(&mut self) -> i32 {
        self.stopping = true;
        let code = match self.stop {
            Some(Stop::Failed) => EXIT_FAILED,
            Some(Stop::Misconfigured) => EXIT_MISCONFIGURED,
            _ => EXIT_STOPPED,
        };
        let mut ranks: Vec<u8> = self.units.iter().map(|unit| unit.stop_rank).collect();
        ranks.sort_unstable_by(|a, b| b.cmp(a));
        ranks.dedup();
        for rank in ranks {
            let mut running: Vec<(usize, Pid, bool)> = Vec::new();
            for (index, unit) in self.units.iter().enumerate() {
                if unit.stop_rank != rank {
                    continue;
                }
                if let State::Up { pid: Some(pid) } | State::Starting { pid: Some(pid) } =
                    self.states[index]
                {
                    log::say(format!(
                        "stopping {} ({})",
                        unit.name,
                        signal_name(unit.stop_signal)
                    ));
                    signal(pid, unit.stop_signal);
                    running.push((index, pid, false));
                }
            }
            let began = Instant::now();
            while !running.is_empty() {
                let mut still = Vec::new();
                for (index, pid, killed) in running {
                    let name = self.units[index].name;
                    if let Some(exit) = self.take_exit(pid) {
                        log::say(format!(
                            "{name} stopped ({exit}, {:.1}s)",
                            began.elapsed().as_secs_f64()
                        ));
                        self.states[index] = State::Stopped;
                        // Whatever it left in its process group goes too.
                        signal(-pid, libc::SIGKILL);
                        continue;
                    }
                    let limit = self.units[index].stop_timeout;
                    if killed && began.elapsed() >= limit + AFTER_KILL {
                        log::say(format!(
                            "{name} (process {pid}) has not ended {}s after SIGKILL; not waiting \
                             for it",
                            AFTER_KILL.as_secs()
                        ));
                        self.states[index] = State::Stopped;
                        continue;
                    }
                    if !killed && (self.force || began.elapsed() >= limit) {
                        if !self.force {
                            log::say(format!(
                                "{name} did not stop within {}s; killing it",
                                limit.as_secs()
                            ));
                        }
                        signal(-pid, libc::SIGKILL);
                        signal(pid, libc::SIGKILL);
                        still.push((index, pid, true));
                    } else {
                        still.push((index, pid, killed));
                    }
                }
                running = still;
                if running.is_empty() {
                    break;
                }
                self.pump(Duration::from_millis(50));
            }
        }
        // Reap anything left behind, briefly.
        self.pump(Duration::from_millis(100));
        match code {
            EXIT_STOPPED => log::say("stopped"),
            EXIT_MISCONFIGURED => {
                log::say(format!("stopped: a setting is wrong; exit code {code}"))
            }
            _ => log::say(format!("stopped after a failure; exit code {code}")),
        }
        code
    }
}

/// Records a failure at `now`, forgets those more than `WINDOW` before it, and returns how many
/// are left.
fn count_failure(failures: &mut VecDeque<Instant>, now: Instant) -> usize {
    failures.push_back(now);
    while failures
        .front()
        .is_some_and(|at| now.duration_since(*at) > WINDOW)
    {
        failures.pop_front();
    }
    failures.len()
}

/// The wait before the `failures`th restart: 1, 2, 4, 8, 16 seconds, at most `MAX_BACKOFF`.
fn backoff(failures: usize) -> Duration {
    let exponent = failures.saturating_sub(1).min(16) as u32;
    Duration::from_secs(1u64 << exponent).min(MAX_BACKOFF)
}

/// Reads `source` to its end and keeps at most `limit` bytes of it, and whether there was more. It
/// reads on past the limit, so the writer never waits on a full pipe.
fn read_capped(mut source: impl Read, limit: usize) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut more = false;
    let mut chunk = [0u8; 8192];
    loop {
        match source.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                let room = limit.saturating_sub(kept.len());
                kept.extend_from_slice(&chunk[..read.min(room)]);
                more |= read > room;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    (kept, more)
}

/// Tests that start processes hold this while they run, and so do tests whose runtime reaps
/// (`pump`, which `shutdown` calls). A runtime reaps every child of the process it runs in, so one
/// test's runtime would otherwise take another test's child.
#[cfg(test)]
pub(crate) fn children() -> std::sync::MutexGuard<'static, ()> {
    static CHILDREN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    CHILDREN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Makes `command`'s process start with no signal blocked and SIGPIPE at its default, whatever
/// the supervisor blocks or ignores. A child inherits blocked signals across exec. In the image,
/// ClickHouse started with the supervisor's set blocked in all its threads (`SigBlk` 0x15007:
/// that set and its own SIGPIPE), never saw SIGTERM and was killed at every stop; PostgreSQL and
/// the collector unblock what they need themselves. Clearing the mask just before exec holds
/// whichever way the standard library spawns.
pub fn reset_child_signals(command: &mut Command) {
    // SAFETY: the closure runs in the child between fork and exec and calls only functions that
    // are async-signal-safe (sigemptyset, sigprocmask, signal).
    unsafe {
        command.pre_exec(|| {
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            if libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
            Ok(())
        });
    }
}

/// Sends a signal; a negative pid sends it to that process group. Errors (the process is
/// already gone) do not matter here.
pub fn signal(pid: Pid, signal: libc::c_int) {
    // SAFETY: kill has no memory effects.
    unsafe {
        libc::kill(pid, signal);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_from_one_second_up_to_a_cap() {
        let waits: Vec<u64> = (1..=8).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(waits, vec![1, 2, 4, 8, 16, 30, 30, 30]);
        assert_eq!(backoff(0).as_secs(), 1);
    }

    #[test]
    fn exits_describe_codes_and_signals() {
        // Wait statuses as the kernel encodes them: code << 8, or the signal number.
        assert_eq!(Exit(3 << 8).to_string(), "exited with code 3");
        assert!(Exit(0).success());
        assert!(!Exit(1 << 8).success());
        assert_eq!(Exit(libc::SIGKILL).to_string(), "was killed by SIGKILL");
        assert_eq!(Exit(libc::SIGSEGV).signal(), Some(libc::SIGSEGV));
        assert_eq!(signal_name(64), "signal 64");
    }

    fn unit(name: &'static str, restart: Restart) -> Unit {
        Unit {
            name,
            restart,
            stop_signal: libc::SIGTERM,
            stop_timeout: Duration::from_secs(1),
            stop_rank: 0,
            ready_check: true,
        }
    }

    /// A runtime of a store and a server, with no processes: the budget and the states only.
    fn runtime() -> Runtime {
        Runtime::new(
            Signals::block(),
            vec![
                unit("store", Restart::Always),
                unit("server", Restart::OnFailure),
            ],
        )
    }

    fn due_in(runtime: &Runtime, index: usize) -> Option<Duration> {
        match runtime.states[index] {
            State::Waiting { due } => Some(due.saturating_duration_since(Instant::now())),
            _ => None,
        }
    }

    #[test]
    fn five_failures_start_again_with_longer_waits_and_the_sixth_stops_the_container() {
        let mut runtime = runtime();
        let mut waits = Vec::new();
        for _ in 0..RESTARTS {
            runtime.failed(0);
            waits.push(
                due_in(&runtime, 0)
                    .expect("it starts again")
                    .as_secs_f64()
                    .round() as u64,
            );
            assert!(!runtime.stopping());
        }
        assert_eq!(waits, vec![1, 2, 4, 8, 16]);
        runtime.failed(0);
        assert!(matches!(runtime.states[0], State::Stopped));
        assert!(matches!(runtime.stop, Some(Stop::Failed)));
    }

    #[test]
    fn failures_older_than_the_window_do_not_count() {
        // Instants are added to, never subtracted from: a machine up for less than the window
        // has no instant that far back.
        let first = Instant::now();
        let mut failures = VecDeque::from(vec![first; RESTARTS]);
        assert_eq!(count_failure(&mut failures, first + WINDOW), RESTARTS + 1);
        let later = first + WINDOW + Duration::from_secs(1);
        assert_eq!(count_failure(&mut failures, later), 2);
    }

    #[test]
    fn a_clean_exit_leaves_an_on_failure_unit_down_and_any_other_exit_is_a_failure() {
        let mut runtime = runtime();
        runtime.states[1] = State::Starting { pid: None };
        runtime.started(1, Start::Ended(Exit(0)), Instant::now());
        assert!(matches!(runtime.states[1], State::Finished));
        assert!(runtime.failures[1].is_empty());

        runtime.states[1] = State::Starting { pid: None };
        runtime.started(1, Start::Ended(Exit(2 << 8)), Instant::now());
        assert!(due_in(&runtime, 1).is_some());
        assert_eq!(runtime.failures[1].len(), 1);

        // For a unit that always restarts, even a clean exit is a failure.
        runtime.states[0] = State::Starting { pid: None };
        runtime.started(0, Start::Ended(Exit(0)), Instant::now());
        assert_eq!(runtime.failures[0].len(), 1);
    }

    #[test]
    fn a_unit_that_cannot_help_stops_the_container_at_once() {
        let mut runtime = runtime();
        runtime.states[0] = State::Starting { pid: None };
        runtime.started(
            0,
            Start::Fatal("its data is from another version".into()),
            Instant::now(),
        );
        assert!(matches!(runtime.states[0], State::Stopped));
        assert!(matches!(runtime.stop, Some(Stop::Failed)));
        assert!(runtime.failures[0].is_empty());
    }

    #[test]
    fn a_setting_the_process_refuses_stops_the_container_with_exit_code_2() {
        // Its shutdown reaps, and would take the child of a test that waits for one.
        let _children = children();
        let mut runtime = runtime();
        runtime.states[0] = State::Starting { pid: None };
        runtime.started(
            0,
            Start::Misconfigured("migrate exited with code 2".into()),
            Instant::now(),
        );
        assert!(matches!(runtime.states[0], State::Stopped));
        assert!(matches!(runtime.stop, Some(Stop::Misconfigured)));
        assert!(runtime.failures[0].is_empty());
        assert_eq!(runtime.shutdown(), EXIT_MISCONFIGURED);
    }

    #[test]
    fn nothing_counts_as_a_failure_once_a_stop_is_asked_for() {
        let mut runtime = runtime();
        runtime.asked_to_stop(libc::SIGTERM);
        runtime.states[0] = State::Starting { pid: None };
        runtime.started(0, Start::Failed("was stopped".into()), Instant::now());
        assert!(runtime.failures[0].is_empty());
        assert!(matches!(runtime.states[0], State::Stopped));
        assert!(matches!(runtime.stop, Some(Stop::Asked)));
        assert!(!runtime.force);
        // A second signal, even before the shutdown begins, kills what is left without waiting.
        runtime.asked_to_stop(libc::SIGINT);
        assert!(runtime.force);
    }

    #[test]
    fn children_start_with_no_signal_blocked() {
        let _children = children();
        // This thread blocks the supervisor's signals, as the supervisor's threads do. The smoke
        // test checks the same in the image, where it failed before: every process stops on its
        // signal, without SIGKILL.
        let _signals = Signals::block();
        let mut command = Command::new("sh");
        command.args(["-c", "grep '^SigBlk:' /proc/self/status"]);
        reset_child_signals(&mut command);
        let output = command.output().expect("sh runs");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "SigBlk:\t0000000000000000"
        );
    }

    #[test]
    fn a_unit_waits_for_everything_before_it() {
        let mut runtime = runtime();
        assert!(runtime.all_up_before(0));
        assert!(!runtime.all_up_before(1));
        runtime.states[0] = State::Up { pid: None };
        assert!(runtime.all_up_before(1));
        runtime.states[0] = State::Finished;
        assert!(runtime.all_up_before(1));
    }

    #[test]
    fn captured_output_keeps_up_to_its_limit_and_says_when_there_was_more() {
        assert_eq!(read_capped(&b"0123456789"[..], 4), (b"0123".to_vec(), true));
        assert_eq!(
            read_capped(&b"0123456789"[..], 10),
            (b"0123456789".to_vec(), false)
        );
        assert_eq!(read_capped(&b""[..], 0), (Vec::new(), false));
    }

    /// How many processes of the process group `group` are alive, zombies left out, from /proc.
    fn alive_in_group(group: Pid) -> usize {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return 0;
        };
        entries
            .flatten()
            .filter(|entry| {
                let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                    return false;
                };
                // "pid (name) state ppid pgrp ...": the name may hold spaces, so read after it.
                let Some((_, rest)) = stat.rsplit_once(')') else {
                    return false;
                };
                let fields: Vec<&str> = rest.split_whitespace().collect();
                fields.len() > 2 && fields[0] != "Z" && fields[2] == group.to_string()
            })
            .count()
    }

    /// Whether the process group `group` has no live process, within two seconds.
    fn group_ends(group: Pid) -> bool {
        let began = Instant::now();
        while began.elapsed() < Duration::from_secs(2) {
            if alive_in_group(group) == 0 {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// A file for a helper to write its pid to, so the test knows its process group.
    fn pid_file(test: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("struct-supervisor-{test}-{}", std::process::id()))
    }

    fn read_pid(file: &std::path::Path) -> Pid {
        let pid = std::fs::read_to_string(file).expect("the helper wrote its pid");
        let _ = std::fs::remove_file(file);
        pid.trim().parse().expect("a pid")
    }

    #[test]
    fn a_helper_past_its_timeout_ends_with_everything_it_started() {
        let _children = children();
        let mut runtime = runtime();
        let file = pid_file("timeout");
        let mut command = Command::new("sh");
        // A helper that never ends by itself, and a child of it that holds its output open.
        command.args(["-c", "echo $$ > \"$1\"; sleep 60 & wait", "sh"]);
        command.arg(&file);
        let began = Instant::now();
        let problem = runtime
            .run_helper(
                "test",
                command,
                None,
                Output::Capture,
                Duration::from_secs(1),
            )
            .err()
            .expect("it timed out");
        assert!(problem.ends_with("did not finish within 1s"), "{problem}");
        // Its output was read to the end without waiting for the child's 60 seconds.
        assert!(
            began.elapsed() < Duration::from_secs(4),
            "{:?}",
            began.elapsed()
        );
        assert!(
            group_ends(read_pid(&file)),
            "the child it left behind is gone"
        );
        assert!(runtime.watched.is_empty());
    }

    #[test]
    fn a_second_stop_signal_kills_a_helper_at_once() {
        let _children = children();
        let mut runtime = runtime();
        // SAFETY: pthread_self has no preconditions.
        let this = unsafe { libc::pthread_self() };
        // Two stop signals to this thread, which blocks them and reads them with sigtimedwait as
        // the supervisor's thread does. A signal to the whole process could reach a test thread
        // that does not block it, and end the test run.
        let sender = thread::spawn(move || {
            for _ in 0..2 {
                thread::sleep(Duration::from_millis(300));
                // SAFETY: the test thread joins this thread before it ends, so it is alive.
                unsafe { libc::pthread_kill(this, libc::SIGTERM) };
            }
        });
        let mut command = Command::new("sh");
        // A helper that ignores SIGTERM, as a stuck one would.
        command.args(["-c", "trap '' TERM; sleep 60 & wait"]);
        let began = Instant::now();
        let result = runtime.run_helper(
            "test",
            command,
            None,
            Output::Capture,
            Duration::from_secs(60),
        );
        sender.join().expect("the signals were sent");
        let problem = result.err().expect("it was stopped");
        assert!(
            problem.ends_with("was stopped because the container is stopping"),
            "{problem}"
        );
        assert!(runtime.force);
        // Killed after the second signal, at about 0.6 seconds, not 5 seconds after the first.
        assert!(
            began.elapsed() < Duration::from_secs(3),
            "{:?}",
            began.elapsed()
        );
    }

    #[test]
    fn a_helper_that_writes_more_than_the_limit_has_failed() {
        let _children = children();
        let mut runtime = runtime();
        let mut command = Command::new("head");
        command.args(["-c", "2000000", "/dev/zero"]);
        let problem = runtime
            .run_helper(
                "test",
                command,
                None,
                Output::Capture,
                Duration::from_secs(20),
            )
            .err()
            .expect("its answer is refused");
        assert!(problem.contains("wrote more than 1024 KiB"), "{problem}");
    }

    #[test]
    fn a_process_that_ends_before_it_is_ready_takes_what_it_started_with_it() {
        let _children = children();
        // The server unit is restarted only after a failure: code 0 leaves it down, code 3 counts.
        for (code, finished) in [(0, true), (3, false)] {
            let mut runtime = runtime();
            let mut command = Command::new("sh");
            // A child that holds the output open and would outlive the process.
            command.args(["-c", &format!("sleep 60 & exit {code}")]);
            let began = Instant::now();
            let pid = runtime.spawn(1, command).expect("sh starts");
            let result = runtime.wait_until_ready(pid, Duration::from_secs(10), |_| false);
            assert!(
                matches!(result, Start::Ended(exit) if exit.code() == Some(code)),
                "{result:?}"
            );
            runtime.started(1, result, began);
            assert!(
                group_ends(pid),
                "exit {code}: the child it left behind is gone"
            );
            assert_eq!(matches!(runtime.states[1], State::Finished), finished);
            assert_eq!(runtime.failures[1].len(), usize::from(!finished));
            assert!(runtime.watched.is_empty());
        }
    }
}
