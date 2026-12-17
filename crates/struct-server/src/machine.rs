//! The machine the server runs on, and the ingest limits sized from it.
//!
//! Without a setting, ingest's queue, requests in flight and gzip bodies grow with the cores and
//! memory the process may use, and never fall below the fixed values earlier versions shipped.
//! Each limit's memory share stays small, so the sum fits beside ClickHouse on the same machine:
//!
//! | Limit | Per core | At most | At least |
//! |---|---|---|---|
//! | Queue of Observation batches | 32 MiB | 1/32 of memory | 64 MiB |
//! | Requests in flight | 32 | 1/32 of memory at 2 MiB (the largest body read) each | 64 |
//! | Gzip bodies at once | 4 | 1/16 of memory at 34 MiB each | 8 |
//! | Unpacked copies of Observation batches being written | 256 MiB | 1/16 of memory | 256 MiB |
//!
//! On 8 cores and 32 GiB that is a 256 MiB queue, 256 requests, 32 gzip bodies and 2 GiB of
//! unpacked batches. On 2 cores and 8 GiB it is 64 MiB, 64, 8 and 512 MiB.
//!
//! The queue holds batches packed. A batch being written holds about twelve times its packed size
//! (its decoded events and the rows built from them) until ClickHouse answers, so the queue alone
//! does not bound it: while ClickHouse is slow, every queued batch would be unpacked at once. The
//! bound leaves room for what a core writes at full speed: a batch is held about a second while
//! its group fills, so 128 MiB a core held writing back, and 256 MiB a core does not.
//!
//! The queue rides out a stall of the writer: a full queue answers `503`, and holds about seven
//! seconds of what 8 cores write at 32 MiB a core. Requests in flight only need to cover bodies
//! being read and checked once the queue has room. A gzip body may hold up to 34 MiB while it is
//! decoded ([`struct_ingest::limits::GZIP_PERMIT_BYTES`]).

use struct_ingest::limits::{
    GZIP_PERMIT_BYTES, MAX_CONCURRENT_GZIP_BODIES, MAX_IN_FLIGHT, WIRE_BODY_LIMIT,
};

const MIB: u64 = 1024 * 1024;

/// The queue each core adds.
pub const QUEUE_BYTES_PER_CORE: u64 = 32 * MIB;
/// The smallest queue a size gives: the default before the queue was sized.
pub const MIN_SIZED_QUEUE_BYTES: u64 = 64 * MIB;
/// Requests in flight each core adds.
pub const IN_FLIGHT_PER_CORE: u64 = 32;
/// Gzip bodies each core adds.
pub const GZIP_BODIES_PER_CORE: u64 = 4;
/// Unpacked copies of Observation batches each core adds.
pub const UNPACKED_BYTES_PER_CORE: u64 = 256 * MIB;
/// The smallest bound on unpacked copies a size gives.
pub const MIN_SIZED_UNPACKED_BYTES: u64 = 256 * MIB;

/// The cores and memory this process may use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Machine {
    pub cores: u64,
    /// Bytes; 0 when it could not be read, which leaves each limit at its floor.
    pub memory_bytes: u64,
}

impl Machine {
    /// This process's machine: the cores it may run on (its CPU quota and affinity included), and
    /// the least of the machine's memory and the cgroup's limit.
    pub fn detect() -> Machine {
        let read = |path: &str| std::fs::read_to_string(path).ok();
        Machine {
            cores: std::thread::available_parallelism().map_or(1, |n| n.get() as u64),
            memory_bytes: memory_limit(
                read("/proc/meminfo").as_deref(),
                read("/sys/fs/cgroup/memory.max").as_deref(),
                read("/sys/fs/cgroup/memory/memory.limit_in_bytes").as_deref(),
            )
            .unwrap_or(0),
        }
    }

    /// What the in-process queue of Observation batches holds by default.
    pub fn ingest_queue_bytes(&self) -> u64 {
        (QUEUE_BYTES_PER_CORE.saturating_mul(self.cores))
            .min(self.memory_bytes / 32)
            .max(MIN_SIZED_QUEUE_BYTES)
            .min(u64::from(u32::MAX))
    }

    /// Requests ingest serves at once by default.
    pub fn ingest_max_in_flight(&self) -> u64 {
        (IN_FLIGHT_PER_CORE.saturating_mul(self.cores))
            .min(self.memory_bytes / 32 / WIRE_BODY_LIMIT as u64)
            .max(MAX_IN_FLIGHT as u64)
    }

    /// What the Observation consumer's unpacked copies of batches being written hold by default.
    pub fn observation_unpacked_bytes(&self) -> u64 {
        (UNPACKED_BYTES_PER_CORE.saturating_mul(self.cores))
            .min(self.memory_bytes / 16)
            .max(MIN_SIZED_UNPACKED_BYTES)
    }

    /// Gzip bodies ingest decodes at once by default.
    pub fn ingest_gzip_bodies(&self) -> u64 {
        (GZIP_BODIES_PER_CORE.saturating_mul(self.cores))
            .min(self.memory_bytes / 16 / GZIP_PERMIT_BYTES as u64)
            .max(MAX_CONCURRENT_GZIP_BODIES as u64)
    }
}

/// The least of `MemTotal` in `/proc/meminfo` and a cgroup v2 (`memory.max`) or v1
/// (`memory.limit_in_bytes`) limit. `max` and v1's "no limit" value are no limit.
fn memory_limit(meminfo: Option<&str>, v2: Option<&str>, v1: Option<&str>) -> Option<u64> {
    let total = meminfo.and_then(|text| {
        text.lines()
            .find_map(|line| line.strip_prefix("MemTotal:"))
            .and_then(|rest| rest.trim().strip_suffix("kB"))
            .and_then(|kib| kib.trim().parse::<u64>().ok())
            .map(|kib| kib.saturating_mul(1024))
    });
    let limit = |text: Option<&str>| text.and_then(|text| text.trim().parse::<u64>().ok());
    [total, limit(v2), limit(v1)]
        .into_iter()
        .flatten()
        .filter(|&bytes| bytes > 0)
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * MIB;

    fn machine(cores: u64, memory_gib: u64) -> Machine {
        Machine {
            cores,
            memory_bytes: memory_gib * GIB,
        }
    }

    #[test]
    fn eight_cores_and_32_gib_get_a_256_mib_queue_256_requests_32_gzip_bodies_and_2_gib_unpacked() {
        let m = machine(8, 32);
        assert_eq!(m.ingest_queue_bytes(), 256 * MIB);
        assert_eq!(m.ingest_max_in_flight(), 256);
        assert_eq!(m.ingest_gzip_bodies(), 32);
        assert_eq!(m.observation_unpacked_bytes(), 2048 * MIB);
    }

    #[test]
    fn a_small_machine_keeps_the_earlier_fixed_limits() {
        for m in [
            machine(1, 1),
            machine(2, 8),
            Machine {
                cores: 4,
                memory_bytes: 0,
            },
        ] {
            assert_eq!(m.ingest_queue_bytes(), 64 * MIB, "{m:?}");
            assert_eq!(m.ingest_max_in_flight(), 64, "{m:?}");
            assert_eq!(m.ingest_gzip_bodies(), 8, "{m:?}");
        }
        assert_eq!(machine(1, 1).observation_unpacked_bytes(), 256 * MIB);
        assert_eq!(machine(2, 8).observation_unpacked_bytes(), 512 * MIB);
        // Six cores, as a machine sharing two with ClickHouse gives Struct: 1.5 GiB unpacked.
        assert_eq!(machine(6, 32).observation_unpacked_bytes(), 1536 * MIB);
    }

    #[test]
    fn memory_caps_each_limit_on_a_machine_with_many_cores() {
        // 64 cores and 32 GiB: the cores ask for 2 GiB, 2,048, 256 and 16 GiB; memory allows 1 GiB,
        // 512, 60 and 2 GiB.
        let m = machine(64, 32);
        assert_eq!(m.ingest_queue_bytes(), GIB);
        assert_eq!(m.ingest_max_in_flight(), 512);
        assert_eq!(m.ingest_gzip_bodies(), 60);
        assert_eq!(m.observation_unpacked_bytes(), 2 * GIB);
    }

    #[test]
    fn the_queue_never_passes_what_the_queue_can_count() {
        let m = Machine {
            cores: u64::MAX,
            memory_bytes: u64::MAX,
        };
        assert_eq!(m.ingest_queue_bytes(), u64::from(u32::MAX));
    }

    #[test]
    fn memory_is_the_least_of_the_machine_and_its_cgroup() {
        let meminfo = "MemTotal:       32768000 kB\nMemFree:         1000 kB\n";
        assert_eq!(
            memory_limit(Some(meminfo), None, None),
            Some(32_768_000 * 1024)
        );
        assert_eq!(
            memory_limit(Some(meminfo), Some("8589934592\n"), None),
            Some(8 * GIB)
        );
        assert_eq!(
            memory_limit(Some(meminfo), Some("max\n"), None),
            Some(32_768_000 * 1024)
        );
        // cgroup v1 writes a huge number for no limit: the machine's memory is less.
        assert_eq!(
            memory_limit(Some(meminfo), None, Some("9223372036854771712\n")),
            Some(32_768_000 * 1024)
        );
        assert_eq!(memory_limit(None, Some("max"), None), None);
        assert_eq!(memory_limit(Some("garbage"), None, None), None);
    }
}
