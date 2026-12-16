//! Telemetry's consumer lag, read from Redpanda in seconds of record age
//! for the consumer group.
//!
//! A group's lag is the age of the oldest record it hasn't committed, 0 when it is caught up: each
//! group's committed offsets and each partition's end offset, and, only for a partition still
//! behind, the timestamp of its first uncommitted record. A partition whose committed offset has
//! reached the end offset of the previous read (at most [`BOUND_SECONDS`] earlier) holds nothing
//! older than that read, so normal running reads no record at all. A stalled partition's record is
//! read once and remembered by its offset.
//!
//! While the broker answers that the Observation consumer's topic doesn't exist, that group is left
//! out; any other answer for it (not authorized, no leader), like a collector topic the broker
//! doesn't report, fails the read. The reader joins no group and commits nothing.
//!
//! [`RedpandaConsumerLag`] computes lag from [`KafkaOffsets`]. Tests supply a fake broker.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;

use crate::watermark::ConsumerLagSource;

/// The collector's consumer groups and the topic each reads.
pub const COLLECTOR_GROUP_TOPICS: [(&str, &str); 6] = [
    ("struct-collector-traces-proto", "otlp-traces-proto"),
    ("struct-collector-traces-json", "otlp-traces-json"),
    ("struct-collector-metrics-proto", "otlp-metrics-proto"),
    ("struct-collector-metrics-json", "otlp-metrics-json"),
    ("struct-collector-logs-proto", "otlp-logs-proto"),
    ("struct-collector-logs-json", "otlp-logs-json"),
];
/// The Observation consumer's group and its input topic.
pub const OBSERVATION_CONSUMER_GROUP_TOPICS: [(&str, &str); 1] =
    [("struct-observation-consumer", "observation-batches")];
/// Topics a cluster created before them gets by hand: while the broker answers that one doesn't
/// exist, its group is left out of the reading.
pub const ADDED_BY_HAND: [&str; 1] = ["observation-batches"];
/// How old the previous read's end offsets may be and still bound a partition's lag.
pub const BOUND_SECONDS: f64 = 30.0;
/// How long one read may spend reading first-uncommitted records, inside the watermark's 2 s.
pub const RECORD_READ_BUDGET_SECONDS: f64 = 1.5;
/// One Kafka request's timeout: the watermark gives up on the whole read before this.
pub const REQUEST_TIMEOUT_MS: u64 = 5000;

/// The groups read: the collector's, and the Observation consumer's when it is turned on
/// (`MONITOR_EVALUATOR_OBSERVATION_CONSUMER_LAG`).
pub fn group_topics(observation_consumer: bool) -> Vec<(String, String)> {
    let mut groups: Vec<(String, String)> = COLLECTOR_GROUP_TOPICS
        .iter()
        .map(|(group, topic)| (group.to_string(), topic.to_string()))
        .collect();
    if observation_consumer {
        groups.extend(
            OBSERVATION_CONSUMER_GROUP_TOPICS
                .iter()
                .map(|(group, topic)| (group.to_string(), topic.to_string())),
        );
    }
    groups
}

/// `(topic, partition)`.
pub type PartitionKey = (String, i32);

/// One consumer group's lag.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupLag {
    pub group: String,
    /// The age of the oldest record the group hasn't committed, in seconds; 0 when caught up.
    pub lag_seconds: f64,
    pub records_behind: i64,
    pub partitions_behind: i64,
}

/// One read of every group.
#[derive(Clone, Debug, PartialEq)]
pub struct ConsumerLagReading {
    /// The largest group lag.
    pub lag_seconds: f64,
    pub groups: Vec<GroupLag>,
    /// First-uncommitted records read for their timestamps this time (0 in normal running).
    pub records_read: usize,
}

impl ConsumerLagReading {
    /// The group with the largest lag (the first of equals, as Python's `max`).
    pub fn worst(&self) -> Option<&GroupLag> {
        let mut worst: Option<&GroupLag> = None;
        for group in &self.groups {
            if worst
                .map(|best| group.lag_seconds > best.lag_seconds)
                .unwrap_or(true)
            {
                worst = Some(group);
            }
        }
        worst
    }
}

/// What the reader asks the broker (`KafkaOffsets`). Errors are the failure's text.
pub trait KafkaOffsets: Send + Sync {
    /// Each topic's partition numbers. A topic the broker says doesn't exist maps to an empty list;
    /// one it can't describe (not authorized, no leader) is left out.
    fn partitions(
        &self,
        topics: Vec<String>,
    ) -> BoxFuture<'_, Result<HashMap<String, Vec<i32>>, String>>;
    /// The offset the next record in each partition will get.
    fn end_offsets(
        &self,
        partitions: Vec<PartitionKey>,
    ) -> BoxFuture<'_, Result<HashMap<PartitionKey, i64>, String>>;
    /// The oldest offset each partition still holds.
    fn beginning_offsets(
        &self,
        partitions: Vec<PartitionKey>,
    ) -> BoxFuture<'_, Result<HashMap<PartitionKey, i64>, String>>;
    /// The group's committed offsets for `partitions`; a partition it never committed is left out.
    fn committed_offsets(
        &self,
        group: String,
        partitions: Vec<PartitionKey>,
    ) -> BoxFuture<'_, Result<HashMap<PartitionKey, i64>, String>>;
    /// The timestamp (Unix seconds) of the first record at or after each offset; a partition not
    /// read within `budget_seconds` is left out.
    fn record_times(
        &self,
        offsets: HashMap<PartitionKey, i64>,
        budget_seconds: f64,
    ) -> BoxFuture<'_, Result<HashMap<PartitionKey, f64>, String>>;
    /// The library's last warning since the last good read, for the failure's text.
    fn last_library_warning(&self) -> Option<String> {
        None
    }
    fn clear_library_warning(&self) {}
    fn close(&self) -> BoxFuture<'_, ()>;
}

/// Hears every read: `(Some(reading), None)` after one that worked and `(None, Some(why))` after
/// one that failed or was cancelled. Must not panic.
pub type LagReport = Arc<dyn Fn(Option<&ConsumerLagReading>, Option<&str>) + Send + Sync>;

#[derive(Default)]
struct ReaderState {
    /// Per partition: when the previous read asked for the end offsets, and what they were.
    previous_ends: HashMap<PartitionKey, (f64, i64)>,
    /// (partition, offset) -> the record's timestamp, for the first uncommitted records.
    record_times: HashMap<(PartitionKey, i64), f64>,
}

/// The [`ConsumerLagSource`] for `MONITOR_EVALUATOR_CONSUMER_LAG_SOURCE=redpanda`.
pub struct RedpandaConsumerLag {
    offsets: Arc<dyn KafkaOffsets>,
    report: LagReport,
    group_topics: Vec<(String, String)>,
    wall: Box<dyn Fn() -> f64 + Send + Sync>,
    monotonic: Box<dyn Fn() -> f64 + Send + Sync>,
    state: Mutex<ReaderState>,
}

fn unavailable(error: impl std::fmt::Display) -> String {
    format!("ConsumerLagUnavailable: {error}")
}

/// Reports a read that never finished (the watermark's timeout dropped it).
struct CancelledRead<'a> {
    reader: &'a RedpandaConsumerLag,
    armed: bool,
}

impl Drop for CancelledRead<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.reader.tell(
                None,
                Some(&self.reader.why("the read was cancelled (timed out)")),
            );
        }
    }
}

impl RedpandaConsumerLag {
    pub fn new(
        offsets: Arc<dyn KafkaOffsets>,
        report: LagReport,
        group_topics: Vec<(String, String)>,
    ) -> Self {
        Self::with_clocks(
            offsets,
            report,
            group_topics,
            Box::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_secs_f64())
                    .unwrap_or(0.0)
            }),
            Box::new({
                let origin = std::time::Instant::now();
                move || origin.elapsed().as_secs_f64()
            }),
        )
    }

    pub fn with_clocks(
        offsets: Arc<dyn KafkaOffsets>,
        report: LagReport,
        group_topics: Vec<(String, String)>,
        wall: Box<dyn Fn() -> f64 + Send + Sync>,
        monotonic: Box<dyn Fn() -> f64 + Send + Sync>,
    ) -> Self {
        Self {
            offsets,
            report,
            group_topics,
            wall,
            monotonic,
            state: Mutex::new(ReaderState::default()),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, ReaderState> {
        match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// The groups this reader reads, in order.
    pub fn groups(&self) -> Vec<String> {
        self.group_topics
            .iter()
            .map(|(group, _)| group.clone())
            .collect()
    }

    /// Record times remembered now (tests).
    pub fn remembered_records(&self) -> usize {
        self.state().record_times.len()
    }

    /// The failure, with the library's last warning since the last good read (say, the SASL
    /// refusal behind a connection error), which its dropped log lines would have said.
    fn why(&self, error: &str) -> String {
        match self.offsets.last_library_warning() {
            Some(last) => format!("{error} (librdkafka: {last})"),
            None => error.to_string(),
        }
    }

    fn tell(&self, reading: Option<&ConsumerLagReading>, error: Option<&str>) {
        let report = self.report.clone();
        let reading = reading.cloned();
        let error = error.map(str::to_string);
        // Reporting never changes a reading.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            report(reading.as_ref(), error.as_deref())
        }));
    }

    /// The lag in seconds, reporting the read; an error when any part of it can't be read.
    pub async fn read_lag(&self) -> Result<f64, String> {
        let mut guard = CancelledRead {
            reader: self,
            armed: true,
        };
        let result = self.read().await;
        guard.armed = false;
        match result {
            Ok(reading) => {
                self.offsets.clear_library_warning();
                self.tell(Some(&reading), None);
                Ok(reading.lag_seconds)
            }
            Err(error) => {
                let why = self.why(&error);
                self.tell(None, Some(&why));
                Err(why)
            }
        }
    }

    /// Read every group's lag now.
    pub async fn read(&self) -> Result<ConsumerLagReading, String> {
        let topics: Vec<String> = self
            .group_topics
            .iter()
            .map(|(_, topic)| topic.clone())
            .collect::<BTreeSet<String>>()
            .into_iter()
            .collect();
        let partitions = self.offsets.partitions(topics.clone()).await?;
        let mut keys_by_topic: BTreeMap<String, Vec<PartitionKey>> = BTreeMap::new();
        for topic in &topics {
            let numbers = partitions.get(topic).cloned().unwrap_or_default();
            if numbers.is_empty() {
                if ADDED_BY_HAND.contains(&topic.as_str()) && partitions.contains_key(topic) {
                    continue; // the broker says it doesn't exist yet
                }
                return Err(unavailable(format!(
                    "the broker reports no partitions for {topic}"
                )));
            }
            keys_by_topic.insert(
                topic.clone(),
                numbers
                    .into_iter()
                    .map(|number| (topic.clone(), number))
                    .collect(),
            );
        }
        let group_topics: Vec<(String, String)> = self
            .group_topics
            .iter()
            .filter(|(_, topic)| keys_by_topic.contains_key(topic))
            .cloned()
            .collect();
        let keys: Vec<PartitionKey> = keys_by_topic.values().flatten().cloned().collect();
        // Records at or past the end offsets read next were produced after this moment.
        let sampled = (self.monotonic)();
        let end = self.offsets.end_offsets(keys.clone()).await?;
        let begin = self.offsets.beginning_offsets(keys.clone()).await?;
        let mut committed: HashMap<String, HashMap<PartitionKey, i64>> = HashMap::new();
        for (group, topic) in &group_topics {
            let wanted = keys_by_topic.get(topic).cloned().unwrap_or_default();
            committed.insert(
                group.clone(),
                self.offsets
                    .committed_offsets(group.clone(), wanted)
                    .await?,
            );
        }
        let (now_mono, now_wall) = ((self.monotonic)(), (self.wall)());
        let absent: Vec<&PartitionKey> = keys
            .iter()
            .filter(|key| !end.contains_key(*key) || !begin.contains_key(*key))
            .collect();
        if let Some((topic, partition)) = absent.first() {
            return Err(unavailable(format!(
                "no offsets for {} partition(s), such as ('{topic}', {partition})",
                absent.len()
            )));
        }
        let end_of = |key: &PartitionKey| end.get(key).copied().unwrap_or(0);
        // Each partition's first uncommitted record: the committed offset, or the oldest record
        // still held for a group that never committed there, never before the oldest record kept.
        let mut first: HashMap<PartitionKey, i64> = HashMap::new();
        for (group, topic) in &group_topics {
            for key in keys_by_topic.get(topic).map(Vec::as_slice).unwrap_or(&[]) {
                let start = begin.get(key).copied().unwrap_or(0);
                let offset = match committed.get(group).and_then(|offsets| offsets.get(key)) {
                    None => start,
                    Some(committed) => (*committed).max(start),
                };
                first.insert(key.clone(), offset);
            }
        }
        let behind: HashMap<PartitionKey, i64> = first
            .iter()
            .filter(|(key, offset)| **offset < end_of(key))
            .map(|(key, offset)| (key.clone(), *offset))
            .collect();
        let mut ages: HashMap<PartitionKey, f64> = HashMap::new();
        let mut wanted: HashMap<PartitionKey, i64> = HashMap::new();
        {
            let mut state = self.state();
            // Keep only the times of records still first-uncommitted, before reading any: a read
            // that fails below must not leave a moved-on partition's old record behind on every retry.
            state
                .record_times
                .retain(|(key, offset), _| behind.get(key) == Some(offset));
            for (key, offset) in &behind {
                match state.previous_ends.get(key) {
                    Some((read_at, previous_end))
                        if *offset >= *previous_end && now_mono - read_at <= BOUND_SECONDS =>
                    {
                        // Every record older than the previous read is committed.
                        ages.insert(key.clone(), now_mono - read_at);
                    }
                    _ => match state.record_times.get(&(key.clone(), *offset)) {
                        Some(stamp) => {
                            ages.insert(key.clone(), (now_wall - stamp).max(0.0));
                        }
                        None => {
                            wanted.insert(key.clone(), *offset);
                        }
                    },
                }
            }
        }
        if !wanted.is_empty() {
            let times = self
                .offsets
                .record_times(wanted.clone(), RECORD_READ_BUDGET_SECONDS)
                .await?;
            let mut state = self.state();
            for (key, stamp) in &times {
                if let Some(offset) = wanted.get(key) {
                    state.record_times.insert((key.clone(), *offset), *stamp);
                }
            }
            let unread = wanted
                .keys()
                .filter(|key| !times.contains_key(*key))
                .count();
            if unread > 0 {
                return Err(unavailable(format!(
                    "read {} of {} first uncommitted records within {:.1} s; the rest are read next time",
                    times.len(),
                    wanted.len(),
                    RECORD_READ_BUDGET_SECONDS
                )));
            }
            for (key, offset) in &wanted {
                if let Some(stamp) = state.record_times.get(&(key.clone(), *offset)) {
                    ages.insert(key.clone(), (now_wall - stamp).max(0.0));
                }
            }
        }
        self.state().previous_ends = keys
            .iter()
            .map(|key| (key.clone(), (sampled, end_of(key))))
            .collect();
        let groups: Vec<GroupLag> = group_topics
            .iter()
            .map(|(group, topic)| {
                let lagging: Vec<&PartitionKey> = keys_by_topic
                    .get(topic)
                    .map(|keys| {
                        keys.iter()
                            .filter(|key| behind.contains_key(*key))
                            .collect()
                    })
                    .unwrap_or_default();
                GroupLag {
                    group: group.clone(),
                    lag_seconds: lagging
                        .iter()
                        .filter_map(|key| ages.get(*key))
                        .fold(0.0, |most, age| f64::max(most, *age)),
                    records_behind: lagging
                        .iter()
                        .map(|key| end_of(key) - first.get(*key).copied().unwrap_or(0))
                        .sum(),
                    partitions_behind: lagging.len() as i64,
                }
            })
            .collect();
        Ok(ConsumerLagReading {
            lag_seconds: groups
                .iter()
                .map(|group| group.lag_seconds)
                .fold(0.0, f64::max),
            groups,
            records_read: wanted.len(),
        })
    }
}

impl ConsumerLagSource for RedpandaConsumerLag {
    fn read_lag_seconds(&self) -> BoxFuture<'_, Result<Option<f64>, String>> {
        Box::pin(async move { self.read_lag().await.map(Some) })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        self.offsets.close()
    }
}

#[cfg(test)]
mod tests;
