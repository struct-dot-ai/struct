//! The machine the server runs on, and the bound sized from it.
//!
//! Without a setting, the bound on the Observation consumer's unpacked batches
//! (`STRUCT_INGEST_UNPACKED_BYTES`) grows with the cores and memory the process may use: 256 MiB a
//! core, at most 1/16 of memory, at least 256 MiB. That is 2 GiB on 8 cores and 32 GiB, and 512 MiB
//! on 2 cores and 8 GiB.
//!
//! The queue holds batches packed. A batch being written holds about twelve times its packed size
//! (its decoded events and the rows built from them) until ClickHouse answers, so the queue alone
//! does not bound it: while ClickHouse is slow, every queued batch would be unpacked at once. The
//! bound leaves room for what a core writes at full speed: a batch is held about a second while
//! its group fills, so 128 MiB a core held writing back, and 256 MiB a core does not.

const MIB: u64 = 1024 * 1024;

/// Unpacked copies of Observation batches each core adds.
pub const UNPACKED_BYTES_PER_CORE: u64 = 256 * MIB;
/// The smallest bound on unpacked copies a size gives.
pub const MIN_SIZED_UNPACKED_BYTES: u64 = 256 * MIB;

/// The cores and memory this process may use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Machine {
    pub cores: u64,
    /// Bytes; 0 when it could not be read, which leaves the bound at its floor.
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

    /// What the Observation consumer's unpacked copies of batches being written hold by default.
    pub fn observation_unpacked_bytes(&self) -> u64 {
        (UNPACKED_BYTES_PER_CORE.saturating_mul(self.cores))
            .min(self.memory_bytes / 16)
            .max(MIN_SIZED_UNPACKED_BYTES)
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
    fn the_unpacked_bound_grows_with_the_cores_within_a_sixteenth_of_memory() {
        assert_eq!(machine(8, 32).observation_unpacked_bytes(), 2 * GIB);
        // Six cores, as a machine sharing two with ClickHouse gives Struct.
        assert_eq!(machine(6, 32).observation_unpacked_bytes(), 1536 * MIB);
        assert_eq!(machine(2, 8).observation_unpacked_bytes(), 512 * MIB);
        // 64 cores ask for 16 GiB; 32 GiB of memory allows 2.
        assert_eq!(machine(64, 32).observation_unpacked_bytes(), 2 * GIB);
    }

    #[test]
    fn a_small_machine_or_unknown_memory_keeps_the_floor() {
        for m in [
            machine(1, 1),
            Machine {
                cores: 4,
                memory_bytes: 0,
            },
        ] {
            assert_eq!(m.observation_unpacked_bytes(), 256 * MIB, "{m:?}");
        }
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
