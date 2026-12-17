//! The consumer's fixed settings.

use std::time::Duration;

/// Largest OTLP request written: the codec's cap on a rebuilt request.
pub const MAX_REQUEST_BYTES: usize = struct_observation_codec::MAX_OTLP_BYTES;
/// Definitions cached by encoding ID; an entry never changes.
pub const DEFINITION_CACHE_ENTRIES: u64 = 100_000;
/// Retry backoff for a failed lookup or write: doubling from the first to the cap.
pub const BACKOFF_FIRST: Duration = Duration::from_secs(1);
pub const BACKOFF_CAP: Duration = Duration::from_secs(30);
/// A wait longer than this is logged at ERROR, which an alert can match.
pub const ALERT_AFTER: Duration = Duration::from_secs(300);
/// Dead letters per reason per minute that one process writes; the rest are counted
/// `dead_letter_dropped`.
pub const DEAD_LETTERS_PER_MINUTE: u32 = 1_000;
/// How often the totals line is logged.
pub const TOTALS_INTERVAL: Duration = Duration::from_secs(60);
/// Batches of one partition in flight at once, and their bytes (always at least one batch): the
/// collector's `partition_processing.max_in_flight`. What a restart reads
/// again behind a batch that fails on every try is at most this.
pub const BATCHES_IN_FLIGHT: usize = 16;
pub const BATCH_BYTES_IN_FLIGHT: usize = 256 * 1024;
/// Bytes of definitions (their canonical form) one process's batches in flight hold at once. A
/// batch reserves the codec's largest definition for each encoding ID it names before its lookup,
/// keeps what its definitions weigh once they are read, and releases it when it is written. A
/// batch of a few KiB can name 256 definitions near 64 KiB each: without it, batches in flight
/// would hold their own copies of every one. A batch over it reserves all of it.
pub const DEFINITION_BYTES_IN_FLIGHT: usize = 64 << 20;
/// What a batch reserves of the unpacked bound while it is processed and written (its decoded
/// events and the rows built from them): the larger of these per packed byte and per record, plus
/// [`UNPACKED_PER_BATCH`]. Measured (`tests/unpacked_charge.rs`), a batch held 420 to 510 bytes a
/// record, with as few as 6 packed bytes a record, and about 3 KiB for a batch of one; compact
/// events of about 73 bytes held about 820 bytes each.
pub const UNPACKED_PER_PACKED: usize = 12;
pub const UNPACKED_PER_RECORD: usize = 640;
pub const UNPACKED_PER_BATCH: usize = 4096;
