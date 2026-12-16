//! Kernel counters for probe and stall investigations, off unless
//! `INGEST_HOST_SAMPLER=1`.
//!
//! Once a second it reads the replica's TCP counters (`/proc/net/netstat`, `/proc/net/snmp`),
//! CPU throttling (`cpu.stat` of the cgroup), CPU steal (`/proc/stat`) and the cgroup's own
//! pressure (`cpu.pressure`, `io.pressure`, `memory.pressure`, cgroup v2), and logs
//! `Host counters changed` with the deltas when a counter that only moves when something is
//! wrong moved: listen-queue overflows or drops, failed connection attempts, a throttled period,
//! steal, or the replica's own tasks stalling. Lined up with probe failures it tells apart a full
//! accept queue (ListenOverflows), a throttled or starved replica (nr_throttled, steal, pressure)
//! and a connection that never reached the replica (none of them, PassiveOpens unchanged). The
//! host's pressure (`/proc/pressure/*`, `host_pressure.*`) rides along as context only: other
//! workloads on the host move it, so on its own it says nothing about this replica. At start it
//! logs what the process sees: CPUs, the cgroup CPU limit and Tokio's worker count. Only reads;
//! files that do not exist (macOS, cgroup v1, or a field the kernel lacks) count as zero.

use std::collections::BTreeMap;
use std::time::Duration;

/// Counters by name, for example `TcpExt.ListenDrops` or `cpu.nr_throttled`.
pub type Counters = BTreeMap<String, u64>;

/// Moving any of these logs a line; the others ride along for context.
const ALARMS: &[&str] = &[
    "TcpExt.ListenOverflows",
    "TcpExt.ListenDrops",
    "TcpExt.TCPReqQFullDrop",
    "Tcp.AttemptFails",
    "cpu.nr_throttled",
    "stat.steal_ticks",
    // The cgroup's own: stalls of this replica's tasks.
    "pressure.cpu.some_us",
    "pressure.io.some_us",
    "pressure.memory.some_us",
];
/// Logged with every line.
const CONTEXT: &[&str] = &[
    "Tcp.PassiveOpens",
    "Tcp.ActiveOpens",
    "Tcp.RetransSegs",
    "TcpExt.TCPTimeouts",
    "cpu.throttled_usec",
    "pressure.io.full_us",
    "pressure.memory.full_us",
    // The whole host's, which other workloads move too.
    "host_pressure.cpu.some_us",
    "host_pressure.io.some_us",
    "host_pressure.memory.some_us",
];

/// `/proc/net/netstat` and `/proc/net/snmp`: pairs of lines, names then values, same prefix.
pub fn parse_proc_net(text: &str, out: &mut Counters) {
    let mut lines = text.lines();
    while let (Some(names), Some(values)) = (lines.next(), lines.next()) {
        let (Some((prefix, names)), Some((same, values))) =
            (names.split_once(':'), values.split_once(':'))
        else {
            continue;
        };
        if prefix != same {
            continue;
        }
        for (name, value) in names.split_whitespace().zip(values.split_whitespace()) {
            if let Ok(value) = value.parse::<u64>() {
                out.insert(format!("{prefix}.{name}"), value);
            }
        }
    }
}

/// `cpu.stat` (cgroup v2, or v1 where `throttled_time` is in ns): `name value` lines.
pub fn parse_cpu_stat(text: &str, out: &mut Counters) {
    for line in text.lines() {
        if let Some((name, value)) = line.split_once(' ') {
            if let Ok(value) = value.trim().parse::<u64>() {
                let (name, value) = match name {
                    "throttled_time" => ("throttled_usec", value / 1_000),
                    other => (other, value),
                };
                out.insert(format!("cpu.{name}"), value);
            }
        }
    }
}

/// `/proc/stat`'s first line: `cpu user nice system idle iowait irq softirq steal …`, in ticks.
pub fn parse_proc_stat(text: &str, out: &mut Counters) {
    if let Some(line) = text.lines().next() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.first() == Some(&"cpu") {
            if let Some(Ok(steal)) = fields.get(8).map(|v| v.parse::<u64>()) {
                out.insert("stat.steal_ticks".into(), steal);
            }
        }
    }
}

/// A pressure file, the cgroup's `<resource>.pressure` or the host's `/proc/pressure/<resource>`:
/// `some … total=<µs>` and `full … total=<µs>`, stored as `<scope>.<resource>.<kind>_us`.
pub fn parse_pressure(scope: &str, resource: &str, text: &str, out: &mut Counters) {
    for line in text.lines() {
        let mut words = line.split_whitespace();
        let Some(kind @ ("some" | "full")) = words.next() else {
            continue;
        };
        if let Some(total) = words.find_map(|word| word.strip_prefix("total=")) {
            if let Ok(total) = total.parse::<u64>() {
                out.insert(format!("{scope}.{resource}.{kind}_us"), total);
            }
        }
    }
}

fn read(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

/// One reading of every counter this process can see.
pub fn sample() -> Counters {
    let mut out = Counters::new();
    parse_proc_net(&read("/proc/net/netstat"), &mut out);
    parse_proc_net(&read("/proc/net/snmp"), &mut out);
    let cpu_stat = read("/sys/fs/cgroup/cpu.stat");
    if cpu_stat.contains("nr_throttled") {
        parse_cpu_stat(&cpu_stat, &mut out);
    } else {
        parse_cpu_stat(&read("/sys/fs/cgroup/cpu/cpu.stat"), &mut out);
    }
    parse_proc_stat(&read("/proc/stat"), &mut out);
    for resource in ["cpu", "io", "memory"] {
        let own = read(&format!("/sys/fs/cgroup/{resource}.pressure"));
        parse_pressure("pressure", resource, &own, &mut out);
        let host = read(&format!("/proc/pressure/{resource}"));
        parse_pressure("host_pressure", resource, &host, &mut out);
    }
    out
}

/// How much each counter grew from `before` to `after` (a counter that went down, or appeared,
/// counts as zero).
pub fn deltas(before: &Counters, after: &Counters) -> Counters {
    after
        .iter()
        .map(|(name, value)| {
            let grew = before.get(name).map_or(0, |old| value.saturating_sub(*old));
            (name.clone(), grew)
        })
        .collect()
}

/// The deltas worth a line: `None` unless an alarm counter moved; then the alarm and context
/// counters that are known, moved or not.
pub fn worth_logging(deltas: &Counters) -> Option<Counters> {
    if !ALARMS
        .iter()
        .any(|name| deltas.get(*name).is_some_and(|v| *v > 0))
    {
        return None;
    }
    Some(
        ALARMS
            .iter()
            .chain(CONTEXT)
            .filter_map(|name| deltas.get(*name).map(|v| ((*name).to_string(), *v)))
            .collect(),
    )
}

/// Starts the sampler when `INGEST_HOST_SAMPLER=1`. Logs what the process sees once, then a line
/// per second in which an alarm counter moved.
pub fn spawn_if_enabled() {
    if std::env::var("INGEST_HOST_SAMPLER").as_deref() != Ok("1") {
        return;
    }
    let cpus = std::thread::available_parallelism().map_or(0, |n| n.get());
    let workers = tokio::runtime::Handle::current().metrics().num_workers();
    let cpu_max = read("/sys/fs/cgroup/cpu.max");
    tracing::info!(
        cpus,
        tokio_workers = workers,
        cgroup_cpu_max = cpu_max.trim(),
        counters = sample().len(),
        "Host sampler started"
    );
    tokio::spawn(async {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut before = sample();
        let mut last = tokio::time::Instant::now();
        loop {
            tick.tick().await;
            let after = sample();
            let elapsed = last.elapsed();
            last = tokio::time::Instant::now();
            if let Some(moved) = worth_logging(&deltas(&before, &after)) {
                let moved: Vec<String> = moved.iter().map(|(k, v)| format!("{k}={v}")).collect();
                tracing::warn!(
                    elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                    deltas = moved.join(" "),
                    "Host counters changed"
                );
            }
            before = after;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_net_pairs_names_with_values() {
        let mut out = Counters::new();
        parse_proc_net(
            "TcpExt: SyncookiesSent ListenOverflows ListenDrops\nTcpExt: 0 3 4\n\
             IpExt: InOctets\nIpExt: 99\n",
            &mut out,
        );
        parse_proc_net(
            "Tcp: RtoAlgorithm ActiveOpens PassiveOpens AttemptFails\nTcp: 1 10 20 2\n",
            &mut out,
        );
        assert_eq!(out["TcpExt.ListenOverflows"], 3);
        assert_eq!(out["TcpExt.ListenDrops"], 4);
        assert_eq!(out["IpExt.InOctets"], 99);
        assert_eq!(out["Tcp.PassiveOpens"], 20);
        assert_eq!(out["Tcp.AttemptFails"], 2);
    }

    #[test]
    fn cpu_stat_reads_v2_and_converts_v1() {
        let mut v2 = Counters::new();
        parse_cpu_stat(
            "usage_usec 100\nnr_periods 50\nnr_throttled 7\nthrottled_usec 3500\n",
            &mut v2,
        );
        assert_eq!(v2["cpu.nr_throttled"], 7);
        assert_eq!(v2["cpu.throttled_usec"], 3500);
        let mut v1 = Counters::new();
        parse_cpu_stat(
            "nr_periods 50\nnr_throttled 7\nthrottled_time 3500000\n",
            &mut v1,
        );
        assert_eq!(v1["cpu.throttled_usec"], 3500);
    }

    #[test]
    fn proc_stat_takes_steal_and_pressure_takes_totals() {
        let mut out = Counters::new();
        parse_proc_stat(
            "cpu  10 0 5 1000 2 0 1 42 0 0\ncpu0 1 0 1 1 0 0 0 0 0 0\n",
            &mut out,
        );
        assert_eq!(out["stat.steal_ticks"], 42);
        let io = "some avg10=0.00 avg60=0.00 avg300=0.00 total=1234\n\
                  full avg10=0.00 avg60=0.00 avg300=0.00 total=99\n";
        parse_pressure("pressure", "io", io, &mut out);
        parse_pressure("host_pressure", "io", io, &mut out);
        assert_eq!(out["pressure.io.some_us"], 1234);
        assert_eq!(out["pressure.io.full_us"], 99);
        assert_eq!(out["host_pressure.io.some_us"], 1234);
    }

    #[test]
    fn only_alarm_counters_make_a_line() {
        let before: Counters = [
            ("Tcp.PassiveOpens", 10),
            ("TcpExt.ListenDrops", 0),
            ("host_pressure.cpu.some_us", 100),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let mut after = before.clone();
        after.insert("Tcp.PassiveOpens".into(), 15);
        // The host's pressure moves with other workloads' load: context, never a line on its own.
        after.insert("host_pressure.cpu.some_us".into(), 600);
        assert_eq!(worth_logging(&deltas(&before, &after)), None);

        after.insert("TcpExt.ListenDrops".into(), 2);
        let line = worth_logging(&deltas(&before, &after)).unwrap();
        assert_eq!(line["TcpExt.ListenDrops"], 2);
        assert_eq!(line["Tcp.PassiveOpens"], 5);
        assert_eq!(line["host_pressure.cpu.some_us"], 500);
    }

    #[test]
    fn a_counter_that_resets_or_appears_counts_as_zero() {
        let before: Counters = [("cpu.nr_throttled".to_string(), 9)].into_iter().collect();
        let after: Counters = [
            ("cpu.nr_throttled".to_string(), 3),
            ("stat.steal_ticks".to_string(), 5),
        ]
        .into_iter()
        .collect();
        let moved = deltas(&before, &after);
        assert_eq!(moved["cpu.nr_throttled"], 0);
        assert_eq!(moved["stat.steal_ticks"], 0);
        assert_eq!(worth_logging(&moved), None);
    }
}
