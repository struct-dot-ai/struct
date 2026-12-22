//! The machine the server runs on, and the ingest limits and Observation bound sized from it.
//!
//! Without a setting, ingest's queue, requests in flight and gzip bodies grow with the cores and
//! memory the process may use, and never fall below the fixed values earlier versions shipped.
//! Each limit's memory share stays small, so the sum fits beside ClickHouse on the same machine:
//!
//! | Limit | Per core | At least, by memory | At most | At least |
//! |---|---|---|---|---|
//! | Queue of Observation batches | 32 MiB | 1/64 of memory | 1/32 of memory | 64 MiB |
//! | Requests in flight | 32 | | 1/32 of memory at 2 MiB (the largest body read) each | 64 |
//! | Gzip bodies at once | 4 | | 1/16 of memory at 34 MiB each | 8 |
//! | All-native (`SOC2`) batches checked at once | 2 | | | 4 |
//!
//! On 8 cores and 32 GiB that is a 512 MiB queue, 256 requests, 32 gzip bodies and 16 batch
//! checks. On 2 cores and 8 GiB it is 128 MiB, 64, 8 and 4.
//!
//! An all-native (`SOC2`) batch larger than 16 KiB is checked on the blocking pool and holds one
//! batch check, with its batch of at most 1 MiB, until the check ends; one more gets a retryable
//! `503`. Compact (`SOC1`) batches take gzip-body places instead. The check takes microseconds of
//! CPU, but while ClickHouse merges on the same cores it can wait far longer for a thread and a
//! core, so two a core keep short stalls from refusing batches. The batches held come to at most
//! max(4, 2 × cores) MiB.
//!
//! The queue rides out a stall of the writer: a full queue answers `503`, and the consumer keeps a
//! batch charged to the queue until all its required writes finish, including OTLP requests and
//! dead letters. For event batches at about 73 bytes an event packed, the 90% that admission
//! allows is about 2.5 seconds of 1 million events a second at 192 MiB, and about 6.5 seconds at
//! 512 MiB. A machine
//! that shares its cores with ClickHouse writes more per core than the cores alone suggest, so the
//! queue also takes 1/64 of memory when that is more than the cores give. Requests in flight only
//! need to cover bodies being read and checked once the queue has room. A gzip body may hold up to
//! 34 MiB while it is decoded ([`struct_ingest::limits::GZIP_PERMIT_BYTES`]).
//!
//! Without a setting, the bound on the Observation consumer's unpacked batches
//! (`STRUCT_INGEST_UNPACKED_BYTES`) grows the same way: 256 MiB a core, at most 1/16 of memory, at
//! least 256 MiB. That is 2 GiB on 8 cores and 32 GiB, and 512 MiB on 2 cores and 8 GiB.
//!
//! The queue holds batches packed. A batch being written holds about twelve times its packed size,
//! or more for many small records (its decoded events and the rows built from them), until
//! ClickHouse answers, so the queue alone does not bound it: while ClickHouse is slow, every queued
//! batch would be unpacked at once. The bound leaves room for what a core writes at full speed: a
//! batch is held about a second while its group fills, so 128 MiB a core held writing back, and
//! 256 MiB a core does not.

use struct_ingest::limits::{
    GZIP_PERMIT_BYTES, MAX_CONCURRENT_GZIP_BODIES, MAX_IN_FLIGHT, WIRE_BODY_LIMIT,
};
use struct_ingest::native_batches::BLOCKING_CHECKS;

use std::path::{Path, PathBuf};

const MIB: u64 = 1024 * 1024;

/// The queue each core adds.
pub const QUEUE_BYTES_PER_CORE: u64 = 32 * MIB;
/// The smallest queue a size gives: the default before the queue was sized.
pub const MIN_SIZED_QUEUE_BYTES: u64 = 64 * MIB;
/// Requests in flight each core adds.
pub const IN_FLIGHT_PER_CORE: u64 = 32;
/// Gzip bodies each core adds.
pub const GZIP_BODIES_PER_CORE: u64 = 4;
/// All-native Observation batches checked at once on the blocking pool each core adds.
pub const BATCH_CHECKS_PER_CORE: u64 = 2;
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
    /// the least of the machine's memory and the memory limits of the cgroup the process is in and
    /// of each cgroup above it that is visible.
    pub fn detect() -> Machine {
        let read = |path: &Path| std::fs::read_to_string(path).ok();
        let pid = std::process::id().to_string();
        let files = limit_files_seen(
            &read(Path::new("/proc/self/cgroup")).unwrap_or_default(),
            &read(Path::new("/proc/self/mountinfo")).unwrap_or_default(),
            |dir| {
                read(&dir.join("cgroup.procs"))
                    .is_some_and(|procs| procs.lines().any(|line| line.trim() == pid))
            },
        );
        let limits: Vec<String> = files.iter().filter_map(|file| read(file)).collect();
        Machine {
            cores: std::thread::available_parallelism().map_or(1, |n| n.get() as u64),
            memory_bytes: memory_limit(
                read(Path::new("/proc/meminfo")).as_deref(),
                limits.iter().map(String::as_str),
            )
            .unwrap_or(0),
        }
    }

    /// What the in-process queue of Observation batches holds by default.
    pub fn ingest_queue_bytes(&self) -> u64 {
        (QUEUE_BYTES_PER_CORE.saturating_mul(self.cores))
            .max(self.memory_bytes / 64)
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

    /// Gzip bodies ingest decodes at once by default.
    pub fn ingest_gzip_bodies(&self) -> u64 {
        (GZIP_BODIES_PER_CORE.saturating_mul(self.cores))
            .min(self.memory_bytes / 16 / GZIP_PERMIT_BYTES as u64)
            .max(MAX_CONCURRENT_GZIP_BODIES as u64)
    }

    /// All-native Observation batches ingest checks at once on the blocking pool by default. Each
    /// holds its batch, at most 1 MiB, while it is checked.
    pub fn ingest_blocking_checks(&self) -> u64 {
        BATCH_CHECKS_PER_CORE
            .saturating_mul(self.cores)
            .max(BLOCKING_CHECKS as u64)
    }

    /// What the Observation consumer's unpacked copies of batches being written hold by default.
    pub fn observation_unpacked_bytes(&self) -> u64 {
        (UNPACKED_BYTES_PER_CORE.saturating_mul(self.cores))
            .min(self.memory_bytes / 16)
            .max(MIN_SIZED_UNPACKED_BYTES)
    }
}

/// The least of `MemTotal` in `/proc/meminfo` and the finite cgroup memory limits in `limits`
/// (the contents of `memory.max` or `memory.limit_in_bytes` files). v2's `max` and v1's "no limit"
/// value, a number near 2^63, are no limit. `None` when neither gives a size.
fn memory_limit<'a>(
    meminfo: Option<&str>,
    limits: impl IntoIterator<Item = &'a str>,
) -> Option<u64> {
    let total = meminfo.and_then(|text| {
        text.lines()
            .find_map(|line| line.strip_prefix("MemTotal:"))
            .and_then(|rest| rest.trim().strip_suffix("kB"))
            .and_then(|kib| kib.trim().parse::<u64>().ok())
            .map(|kib| kib.saturating_mul(1024))
    });
    let limits = limits
        .into_iter()
        .filter_map(|text| text.trim().parse::<u64>().ok())
        .filter(|&bytes| bytes < V1_NO_LIMIT);
    total
        .into_iter()
        .chain(limits)
        .filter(|&bytes| bytes > 0)
        .min()
}

/// At or above this, a cgroup v1 limit is "no limit": the kernel writes the largest page-aligned
/// signed 64-bit number.
const V1_NO_LIMIT: u64 = 1 << 62;

/// The memory limit files of this process's cgroup and of each cgroup above it, through every
/// mount that shows them, from `/proc/self/cgroup` and `/proc/self/mountinfo`: v2's `memory.max`
/// under `cgroup2` mounts, or v1's `memory.limit_in_bytes` under mounts of the `memory`
/// controller. A mount's root is the part of the cgroup path the mount does not show; a mount
/// whose root does not contain the path shows none of its cgroups. Where the path leads to the
/// process's own cgroup (`is_own`: its `cgroup.procs` lists the process), either below a mount
/// whose root contains it or, in a cgroup namespace whose root the mount table names from outside,
/// below the mount itself, only those mounts are read, each with the cgroups above it up to the
/// mount. Otherwise every mount whose root contains the path is read; and when none does, each
/// mount's own directory.
fn limit_files_seen(cgroup: &str, mountinfo: &str, is_own: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for line in cgroup.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some(_), Some(controllers), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let (v2, file) = if controllers.is_empty() {
            (true, "memory.max")
        } else if controllers.split(',').any(|name| name == "memory") {
            (false, "memory.limit_in_bytes")
        } else {
            continue;
        };
        let mounts: Vec<(String, String)> = mountinfo
            .lines()
            .filter_map(|line| cgroup_mount(line, v2))
            .collect();
        let shown: Vec<(&str, &str)> = mounts
            .iter()
            .filter_map(|(root, mount)| {
                let rest = if root == "/" {
                    Some(path)
                } else {
                    path.strip_prefix(root.as_str())
                        .filter(|rest| rest.is_empty() || rest.starts_with('/'))
                };
                rest.map(|rest| (rest, mount.as_str()))
            })
            .collect();
        // Where the path leads to the process's own cgroup, through a mount that names it or
        // below a namespace's mount, only those are read: a mount whose root merely precedes the
        // path textually (a full hierarchy bound beside a namespace's) may show other cgroups.
        let own_shown: Vec<(&str, &str)> = shown
            .iter()
            .copied()
            .filter(|(rest, mount)| is_own(&below(mount, rest)))
            .collect();
        let own_below: Vec<&str> = mounts
            .iter()
            .map(|(_, mount)| mount.as_str())
            .filter(|mount| is_own(&below(mount, path)))
            .filter(|mount| !own_shown.iter().any(|(_, shown)| shown == mount))
            .collect();
        if !own_shown.is_empty() || !own_below.is_empty() {
            for (rest, mount) in own_shown {
                up_to(&mut files, mount, rest, file);
            }
            for mount in own_below {
                up_to(&mut files, mount, path, file);
            }
            continue;
        }
        if shown.is_empty() {
            files.extend(mounts.iter().map(|(_, mount)| Path::new(mount).join(file)));
            continue;
        }
        for (rest, mount) in shown {
            up_to(&mut files, mount, rest, file);
        }
    }
    files
}

/// [`limit_files_seen`] for a process whose own cgroup no fallback mount shows.
#[cfg(test)]
fn limit_files(cgroup: &str, mountinfo: &str) -> Vec<PathBuf> {
    limit_files_seen(cgroup, mountinfo, |_| false)
}

/// The directory `rest` leads to below `mount`, skipping `.` and `..`.
fn below(mount: &str, rest: &str) -> PathBuf {
    let mut dir = PathBuf::from(mount);
    dir.extend(
        rest.split('/')
            .filter(|part| !part.is_empty() && *part != ".." && *part != "."),
    );
    dir
}

/// Push `file` in the directory `rest` leads to below `mount` and in each one above it, up to the
/// mount.
fn up_to(files: &mut Vec<PathBuf>, mount: &str, rest: &str, file: &str) {
    let mut dir = below(mount, rest);
    loop {
        files.push(dir.join(file));
        if dir == Path::new(mount) || !dir.pop() {
            break;
        }
    }
}

/// The root and mount point of a `/proc/self/mountinfo` line that mounts cgroup v2 (`v2`), or v1's
/// `memory` controller, with the kernel's octal escapes (`\040` for a space, `\134` for a
/// backslash) decoded.
fn cgroup_mount(line: &str, v2: bool) -> Option<(String, String)> {
    let (before, after) = line.split_once(" - ")?;
    let mut fields = before.split(' ');
    let root = fields.nth(3)?;
    let mount = fields.next()?;
    let mut after = after.split(' ');
    let kind = after.next()?;
    let options = after.nth(1).unwrap_or_default();
    let matches = if v2 {
        kind == "cgroup2"
    } else {
        kind == "cgroup" && options.split(',').any(|option| option == "memory")
    };
    matches.then(|| (unescape(root), unescape(mount)))
}

/// `field` with each `\` and three octal digits replaced by the byte they name.
fn unescape(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let octal = bytes
            .get(index + 1..index + 4)
            .filter(|digits| {
                bytes[index] == b'\\' && digits.iter().all(|d| (b'0'..=b'7').contains(d))
            })
            .and_then(|digits| u8::from_str_radix(std::str::from_utf8(digits).ok()?, 8).ok());
        match octal {
            Some(byte) => {
                out.push(byte);
                index += 4;
            }
            None => {
                out.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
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
    fn eight_cores_and_32_gib_get_a_512_mib_queue_256_requests_and_32_gzip_bodies() {
        let m = machine(8, 32);
        assert_eq!(m.ingest_queue_bytes(), 512 * MIB);
        assert_eq!(m.ingest_max_in_flight(), 256);
        assert_eq!(m.ingest_gzip_bodies(), 32);
    }

    #[test]
    fn batch_checks_are_two_a_core_and_never_fewer_than_the_fixed_four() {
        for (cores, checks) in [(1, 4), (2, 4), (3, 6), (6, 12), (8, 16), (64, 128)] {
            assert_eq!(
                machine(cores, 4).ingest_blocking_checks(),
                checks,
                "{cores} cores"
            );
        }
        assert_eq!(machine(u64::MAX, 32).ingest_blocking_checks(), u64::MAX);
    }

    #[test]
    fn each_limit_grows_with_the_cores_at_4_gib_a_core() {
        // (cores, queue MiB, requests in flight, gzip bodies): 1/64 of memory, 64 MiB a core, is
        // more than the cores give.
        for (cores, queue_mib, in_flight, gzip) in [
            (1, 64, 64, 8),
            (2, 128, 64, 8),
            (6, 384, 192, 24),
            (8, 512, 256, 32),
        ] {
            let m = machine(cores, 4 * cores);
            assert_eq!(m.ingest_queue_bytes(), queue_mib * MIB, "{m:?}");
            assert_eq!(m.ingest_max_in_flight(), in_flight, "{m:?}");
            assert_eq!(m.ingest_gzip_bodies(), gzip, "{m:?}");
        }
    }

    #[test]
    fn a_small_machine_keeps_the_earlier_fixed_limits() {
        for m in [
            machine(1, 1),
            machine(1, 2),
            Machine {
                cores: 4,
                memory_bytes: 0,
            },
        ] {
            assert_eq!(m.ingest_queue_bytes(), 64 * MIB, "{m:?}");
            assert_eq!(m.ingest_max_in_flight(), 64, "{m:?}");
            assert_eq!(m.ingest_gzip_bodies(), 8, "{m:?}");
        }
    }

    #[test]
    fn the_queue_takes_a_sixty_fourth_of_memory_when_the_cores_give_less() {
        // Six cores give 192 MiB; 32 GiB gives 512.
        assert_eq!(machine(6, 32).ingest_queue_bytes(), 512 * MIB);
        // 16 cores give 512 MiB, as much as 32 GiB does.
        assert_eq!(machine(16, 32).ingest_queue_bytes(), 512 * MIB);
        // 24 cores give 768 MiB, more than 1/64 of 32 GiB and less than 1/32.
        assert_eq!(machine(24, 32).ingest_queue_bytes(), 768 * MIB);
        // Two cores on 8 GiB: 128 MiB, where the cores alone gave 64.
        assert_eq!(machine(2, 8).ingest_queue_bytes(), 128 * MIB);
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
    fn a_small_machine_or_unknown_memory_keeps_the_unpacked_floor() {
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
    fn memory_caps_each_limit_on_a_machine_with_many_cores() {
        // 64 cores and 32 GiB: the cores ask for 2 GiB, 2,048 and 256; memory allows 1 GiB, 512
        // and 60.
        let m = machine(64, 32);
        assert_eq!(m.ingest_queue_bytes(), GIB);
        assert_eq!(m.ingest_max_in_flight(), 512);
        assert_eq!(m.ingest_gzip_bodies(), 60);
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
    fn memory_is_the_least_of_the_machine_and_its_cgroups() {
        let meminfo = "MemTotal:       32768000 kB\nMemFree:         1000 kB\n";
        let total = 32_768_000 * 1024;
        assert_eq!(memory_limit(Some(meminfo), []), Some(total));
        assert_eq!(memory_limit(Some(meminfo), ["8589934592\n"]), Some(8 * GIB));
        assert_eq!(memory_limit(Some(meminfo), ["max\n"]), Some(total));
        // A child's limit and a tighter parent's: the least holds.
        assert_eq!(
            memory_limit(Some(meminfo), ["8589934592", "max", "4294967296"]),
            Some(4 * GIB)
        );
        // cgroup v1 writes a huge number for no limit: the machine's memory is less.
        assert_eq!(
            memory_limit(Some(meminfo), ["9223372036854771712\n"]),
            Some(total)
        );
        assert_eq!(memory_limit(None, ["max"]), None);
        assert_eq!(memory_limit(Some("garbage"), []), None);
    }

    #[test]
    fn unreadable_memory_and_no_limit_leave_the_floor() {
        // No MemTotal and v1's "no limit": nothing gives a size, so each limit keeps its floor.
        for meminfo in [None, Some(""), Some("MemTotal: lots\n")] {
            let memory = memory_limit(meminfo, ["9223372036854771712\n", "max"]);
            assert_eq!(memory, None, "{meminfo:?}");
            let m = Machine {
                cores: 8,
                memory_bytes: memory.unwrap_or(0),
            };
            assert_eq!(
                (
                    m.ingest_queue_bytes(),
                    m.ingest_max_in_flight(),
                    m.ingest_gzip_bodies()
                ),
                (64 * MIB, 64, 8)
            );
        }
        // A finite limit still counts without MemTotal.
        assert_eq!(memory_limit(None, ["4294967296"]), Some(4 * GIB));
    }

    const V2_MOUNT: &str = "29 23 0:26 / /sys/fs/cgroup rw,nosuid,nodev,noexec,relatime shared:4 - cgroup2 cgroup2 rw,nsdelegate,memory_recursiveprot\n";

    #[test]
    fn v2_reads_the_process_cgroup_and_each_one_above_it() {
        let files = limit_files("0::/system.slice/docker-abc.scope\n", V2_MOUNT);
        assert_eq!(
            files,
            [
                "/sys/fs/cgroup/system.slice/docker-abc.scope/memory.max",
                "/sys/fs/cgroup/system.slice/memory.max",
                "/sys/fs/cgroup/memory.max",
            ]
            .map(PathBuf::from)
        );
        // A container in its own cgroup namespace sees its cgroup as the root.
        assert_eq!(
            limit_files("0::/\n", V2_MOUNT),
            [PathBuf::from("/sys/fs/cgroup/memory.max")]
        );
    }

    #[test]
    fn a_mount_root_is_the_part_of_the_path_it_does_not_show() {
        let mountinfo = "1000 999 0:26 /kubepods/pod1 /sys/fs/cgroup rw - cgroup2 cgroup2 rw\n";
        assert_eq!(
            limit_files("0::/kubepods/pod1/ctr\n", mountinfo),
            ["/sys/fs/cgroup/ctr/memory.max", "/sys/fs/cgroup/memory.max"].map(PathBuf::from)
        );
        // A namespace whose root the mount table names from outside: the mount is the cgroup.
        assert_eq!(
            limit_files("0::/\n", mountinfo),
            [PathBuf::from("/sys/fs/cgroup/memory.max")]
        );
    }

    #[test]
    fn a_full_hierarchy_bind_does_not_hide_the_namespace_mount_that_holds_the_process() {
        // The process's namespace root is `/kubepods/pod1`, which its own mount shows; a bind of
        // the whole hierarchy (root `/`) matches the path textually but shows another cgroup.
        let namespace = "1000 999 0:26 /kubepods/pod1 /sys/fs/cgroup rw - cgroup2 cgroup2 rw\n";
        let host = "41 23 0:26 / /host-cgroup rw - cgroup2 cgroup2 rw\n";
        let own = |dir: &Path| dir == Path::new("/sys/fs/cgroup/worker");
        for mountinfo in [format!("{namespace}{host}"), format!("{host}{namespace}")] {
            assert_eq!(
                limit_files_seen("0::/worker\n", &mountinfo, own),
                [
                    "/sys/fs/cgroup/worker/memory.max",
                    "/sys/fs/cgroup/memory.max"
                ]
                .map(PathBuf::from)
            );
        }
        // Where the full bind does lead to the process's cgroup, it is read with its ancestors.
        let own = |dir: &Path| dir == Path::new("/host-cgroup/worker");
        assert_eq!(
            limit_files_seen("0::/worker\n", host, own),
            ["/host-cgroup/worker/memory.max", "/host-cgroup/memory.max"].map(PathBuf::from)
        );
    }

    #[test]
    fn a_namespace_child_is_read_below_the_mount_that_holds_it() {
        // The namespace's root is the mount's directory; the process sits in a child of it. An
        // unrelated subtree mount comes first and lends none of its limits.
        let mountinfo = concat!(
            "40 23 0:26 /other /mnt/other rw - cgroup2 cgroup2 rw\n",
            "1000 999 0:26 /kubepods/pod1 /sys/fs/cgroup rw - cgroup2 cgroup2 rw\n",
        );
        let own = |dir: &Path| dir == Path::new("/sys/fs/cgroup/worker");
        let files = limit_files_seen("0::/worker\n", mountinfo, own);
        assert_eq!(
            files,
            [
                "/sys/fs/cgroup/worker/memory.max",
                "/sys/fs/cgroup/memory.max"
            ]
            .map(PathBuf::from)
        );
        // The worker is limited to 1 GiB, the namespace's root is not.
        let memory = memory_limit(Some("MemTotal: 33554432 kB\n"), ["1073741824\n", "max\n"]);
        assert_eq!(memory, Some(GIB));
        let m = Machine {
            cores: 8,
            memory_bytes: GIB,
        };
        let limits = (
            m.ingest_queue_bytes(),
            m.ingest_max_in_flight(),
            m.ingest_gzip_bodies(),
        );
        assert_eq!(limits, (64 * MIB, 64, 8));
        // Where the path does not lead to the process's cgroup, each mount gives only its own
        // directory, as before.
        assert_eq!(
            limit_files("0::/worker\n", mountinfo),
            ["/mnt/other/memory.max", "/sys/fs/cgroup/memory.max"].map(PathBuf::from)
        );
    }

    #[test]
    fn every_mount_that_shows_the_cgroup_or_a_parent_is_read() {
        // A bind mount rooted at the process's own cgroup comes first; the full hierarchy, where
        // the tighter parent is visible, comes after; an unrelated subtree mount shows nothing.
        let mountinfo = concat!(
            "40 23 0:26 /other /mnt/other rw - cgroup2 cgroup2 rw\n",
            "41 23 0:26 /tenant/worker /run/worker-cgroup rw - cgroup2 cgroup2 rw\n",
            "29 23 0:26 / /sys/fs/cgroup rw - cgroup2 cgroup2 rw\n",
        );
        let files = limit_files("0::/tenant/worker\n", mountinfo);
        assert_eq!(
            files,
            [
                "/run/worker-cgroup/memory.max",
                "/sys/fs/cgroup/tenant/worker/memory.max",
                "/sys/fs/cgroup/tenant/memory.max",
                "/sys/fs/cgroup/memory.max",
            ]
            .map(PathBuf::from)
        );
        // The leaf is unlimited and the parent holds 4 GiB: on 8 cores and 32 GiB of host memory,
        // the limits are sized for 4 GiB.
        let limits = ["max\n", "max\n", "4294967296\n", "max\n"];
        let memory = memory_limit(Some("MemTotal: 33554432 kB\n"), limits);
        assert_eq!(memory, Some(4 * GIB));
        let m = Machine {
            cores: 8,
            memory_bytes: memory.unwrap(),
        };
        assert_eq!(
            (
                m.ingest_queue_bytes(),
                m.ingest_max_in_flight(),
                m.ingest_gzip_bodies()
            ),
            (128 * MIB, 64, 8)
        );
        // The same mounts listed the other way round read the same files.
        let reversed: String = mountinfo
            .lines()
            .rev()
            .map(|line| format!("{line}\n"))
            .collect();
        let mut again = limit_files("0::/tenant/worker\n", &reversed);
        let mut sorted = files.clone();
        again.sort();
        sorted.sort();
        assert_eq!(again, sorted);
    }

    #[test]
    fn escaped_mount_points_and_roots_are_decoded() {
        // A v2 hierarchy mounted at "/run/cgroup view", the only one, and a bind mount whose root
        // has a space: mountinfo writes each space as \040.
        let v2 = concat!(
            "29 23 0:26 / /run/cgroup\\040view rw - cgroup2 cgroup2 rw\n",
            "41 23 0:26 /team\\040a/app /run/app\\134view rw - cgroup2 cgroup2 rw\n",
        );
        assert_eq!(
            limit_files("0::/team a/app\n", v2),
            [
                "/run/cgroup view/team a/app/memory.max",
                "/run/cgroup view/team a/memory.max",
                "/run/cgroup view/memory.max",
                "/run/app\\view/memory.max",
            ]
            .map(PathBuf::from)
        );
        let v1 = "31 23 0:28 / /sys/fs/cgroup/mem\\011ory rw - cgroup cgroup rw,memory\n";
        assert_eq!(
            limit_files("4:memory:/docker/abc\n", v1),
            [
                "/sys/fs/cgroup/mem\tory/docker/abc/memory.limit_in_bytes",
                "/sys/fs/cgroup/mem\tory/docker/memory.limit_in_bytes",
                "/sys/fs/cgroup/mem\tory/memory.limit_in_bytes",
            ]
            .map(PathBuf::from)
        );
        assert_eq!(unescape("a\\134b\\04"), "a\\b\\04");
    }

    #[test]
    fn v1_reads_the_memory_controller_mount() {
        let mountinfo = concat!(
            "30 23 0:27 / /sys/fs/cgroup/cpu,cpuacct rw - cgroup cgroup rw,cpu,cpuacct\n",
            "31 23 0:28 / /sys/fs/cgroup/memory rw - cgroup cgroup rw,memory\n",
        );
        let cgroup = "5:cpu,cpuacct:/docker/abc\n4:memory:/docker/abc\n0::/\n";
        // An unrelated v1 mount of another controller comes first and is not read.
        assert_eq!(
            limit_files(cgroup, mountinfo),
            [
                "/sys/fs/cgroup/memory/docker/abc/memory.limit_in_bytes",
                "/sys/fs/cgroup/memory/docker/memory.limit_in_bytes",
                "/sys/fs/cgroup/memory/memory.limit_in_bytes",
            ]
            .map(PathBuf::from)
        );
        assert!(limit_files("", mountinfo).is_empty());
        // A bind mount of the process's own v1 cgroup listed before the controller's full mount.
        let bound = concat!(
            "32 23 0:28 /docker/abc /run/abc rw - cgroup cgroup rw,memory\n",
            "30 23 0:27 / /sys/fs/cgroup/cpu,cpuacct rw - cgroup cgroup rw,cpu,cpuacct\n",
            "31 23 0:28 / /sys/fs/cgroup/memory rw - cgroup cgroup rw,memory\n",
        );
        assert_eq!(
            limit_files(cgroup, bound),
            [
                "/run/abc/memory.limit_in_bytes",
                "/sys/fs/cgroup/memory/docker/abc/memory.limit_in_bytes",
                "/sys/fs/cgroup/memory/docker/memory.limit_in_bytes",
                "/sys/fs/cgroup/memory/memory.limit_in_bytes",
            ]
            .map(PathBuf::from)
        );
    }
}
