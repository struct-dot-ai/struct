use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;

use super::*;
use crate::watermark::{TelemetryWatermarkService, WATERMARK_MARGIN_SECONDS};

const TRACES: &str = "otlp-traces-proto";
const GROUP: &str = "struct-collector-traces-proto";
const BATCHES: &str = "observation-batches";
const CONSUMER: &str = "struct-observation-consumer";

#[derive(Default)]
struct Broker {
    partitions: HashMap<String, Vec<i32>>,
    end: HashMap<PartitionKey, i64>,
    begin: HashMap<PartitionKey, i64>,
    committed: HashMap<String, HashMap<PartitionKey, i64>>,
    stamps: HashMap<PartitionKey, BTreeMap<i64, f64>>,
    record_reads: Vec<HashMap<PartitionKey, i64>>,
    unreadable: HashSet<PartitionKey>,
    fail_partitions: Option<String>,
}

impl Broker {
    fn new() -> Self {
        let mut broker = Self::default();
        for (_, topic) in group_topics(true) {
            broker.partitions.insert(topic, vec![0, 1]);
        }
        broker
    }

    fn produce(&mut self, key: &PartitionKey, at: f64, count: usize) {
        for _ in 0..count {
            let offset = self.end.get(key).copied().unwrap_or(0);
            self.stamps
                .entry(key.clone())
                .or_default()
                .insert(offset, at);
            self.end.insert(key.clone(), offset + 1);
        }
    }

    fn commit(&mut self, key: &PartitionKey, offset: i64) {
        let group = group_topics(true)
            .into_iter()
            .find(|(_, topic)| *topic == key.0)
            .map(|(group, _)| group)
            .unwrap();
        self.committed
            .entry(group)
            .or_default()
            .insert(key.clone(), offset);
    }
}

struct FakeOffsets(Arc<Mutex<Broker>>);

impl KafkaOffsets for FakeOffsets {
    fn partitions(
        &self,
        topics: Vec<String>,
    ) -> BoxFuture<'_, Result<HashMap<String, Vec<i32>>, String>> {
        let broker = self.0.lock().unwrap();
        let answer = match &broker.fail_partitions {
            Some(error) => Err(error.clone()),
            None => Ok(topics
                .iter()
                .filter_map(|topic| {
                    broker
                        .partitions
                        .get(topic)
                        .map(|numbers| (topic.clone(), numbers.clone()))
                })
                .collect()),
        };
        Box::pin(async move { answer })
    }

    fn end_offsets(
        &self,
        partitions: Vec<PartitionKey>,
    ) -> BoxFuture<'_, Result<HashMap<PartitionKey, i64>, String>> {
        let broker = self.0.lock().unwrap();
        let answer = partitions
            .into_iter()
            .map(|key| {
                let end = broker.end.get(&key).copied().unwrap_or(0);
                (key, end)
            })
            .collect();
        Box::pin(async move { Ok(answer) })
    }

    fn beginning_offsets(
        &self,
        partitions: Vec<PartitionKey>,
    ) -> BoxFuture<'_, Result<HashMap<PartitionKey, i64>, String>> {
        let broker = self.0.lock().unwrap();
        let answer = partitions
            .into_iter()
            .map(|key| {
                let begin = broker.begin.get(&key).copied().unwrap_or(0);
                (key, begin)
            })
            .collect();
        Box::pin(async move { Ok(answer) })
    }

    fn committed_offsets(
        &self,
        group: String,
        partitions: Vec<PartitionKey>,
    ) -> BoxFuture<'_, Result<HashMap<PartitionKey, i64>, String>> {
        let broker = self.0.lock().unwrap();
        let committed = broker.committed.get(&group).cloned().unwrap_or_default();
        let answer = partitions
            .into_iter()
            .filter_map(|key| committed.get(&key).map(|offset| (key, *offset)))
            .collect();
        Box::pin(async move { Ok(answer) })
    }

    fn record_times(
        &self,
        offsets: HashMap<PartitionKey, i64>,
        budget_seconds: f64,
    ) -> BoxFuture<'_, Result<HashMap<PartitionKey, f64>, String>> {
        assert_eq!(budget_seconds, RECORD_READ_BUDGET_SECONDS);
        let mut broker = self.0.lock().unwrap();
        broker.record_reads.push(offsets.clone());
        let answer = offsets
            .iter()
            .filter(|(key, _)| !broker.unreadable.contains(*key))
            .filter_map(|(key, offset)| {
                broker
                    .stamps
                    .get(key)
                    .and_then(|stamps| stamps.range(*offset..).next())
                    .map(|(_, at)| (key.clone(), *at))
            })
            .collect();
        Box::pin(async move { Ok(answer) })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

#[derive(Clone)]
struct Clocks(Arc<Mutex<(f64, f64)>>);

impl Clocks {
    fn new() -> Self {
        Self(Arc::new(Mutex::new((1_000_000.0, 500.0))))
    }

    fn wall(&self) -> f64 {
        self.0.lock().unwrap().0
    }

    fn advance(&self, seconds: f64) {
        let mut clocks = self.0.lock().unwrap();
        clocks.0 += seconds;
        clocks.1 += seconds;
    }
}

type Reports = Arc<Mutex<Vec<(Option<ConsumerLagReading>, Option<String>)>>>;

fn reader(broker: &Arc<Mutex<Broker>>, clocks: &Clocks, reports: &Reports) -> RedpandaConsumerLag {
    let (wall, mono) = (clocks.clone(), clocks.clone());
    let reports = reports.clone();
    RedpandaConsumerLag::with_clocks(
        Arc::new(FakeOffsets(broker.clone())),
        Arc::new(move |reading, error| {
            reports
                .lock()
                .unwrap()
                .push((reading.cloned(), error.map(str::to_string)))
        }),
        group_topics(true),
        Box::new(move || wall.0.lock().unwrap().0),
        Box::new(move || mono.0.lock().unwrap().1),
    )
}

fn key(topic: &str, partition: i32) -> PartitionKey {
    (topic.to_string(), partition)
}

fn group<'a>(reading: &'a ConsumerLagReading, name: &str) -> &'a GroupLag {
    reading.groups.iter().find(|lag| lag.group == name).unwrap()
}

fn close_to(actual: f64, expected: f64) -> bool {
    (actual - expected).abs() < 1e-6
}

#[test]
fn the_six_collectors_are_joined_by_the_observation_consumer_only_when_requested() {
    assert_eq!(group_topics(false).len(), 6);
    assert_eq!(
        group_topics(true).last().cloned(),
        Some((CONSUMER.to_string(), BATCHES.to_string()))
    );
}

#[tokio::test]
async fn caught_up_groups_have_no_lag_and_no_record_is_read() {
    let broker = Arc::new(Mutex::new(Broker::new()));
    let clocks = Clocks::new();
    {
        let mut broker = broker.lock().unwrap();
        broker.produce(&key(TRACES, 0), clocks.wall() - 50.0, 3);
        broker.commit(&key(TRACES, 0), 3);
    }
    let reading = reader(&broker, &clocks, &Reports::default())
        .read()
        .await
        .unwrap();
    assert!(reading.lag_seconds == 0.0 && reading.records_read == 0);
    assert!(broker.lock().unwrap().record_reads.is_empty());
    assert_eq!(reading.groups.len(), 7);
    assert!(reading
        .groups
        .iter()
        .all(|lag| lag.lag_seconds == 0.0 && lag.records_behind == 0));
}

#[tokio::test]
async fn a_stalled_partition_is_as_late_as_its_first_uncommitted_record_read_once_then_growing() {
    let broker = Arc::new(Mutex::new(Broker::new()));
    let clocks = Clocks::new();
    let stalled = key(TRACES, 1);
    {
        let mut broker = broker.lock().unwrap();
        broker.produce(&stalled, clocks.wall() - 300.0, 1);
        broker.produce(&stalled, clocks.wall() - 240.0, 1);
        broker.produce(&stalled, clocks.wall() - 10.0, 4);
        broker.commit(&stalled, 1);
    }
    let reader = reader(&broker, &clocks, &Reports::default());
    let first = reader.read().await.unwrap();
    clocks.advance(60.0);
    broker.lock().unwrap().produce(&stalled, clocks.wall(), 1);
    let second = reader.read().await.unwrap();
    assert_eq!(
        broker.lock().unwrap().record_reads,
        vec![HashMap::from([(stalled.clone(), 1)])]
    );
    assert!(close_to(first.lag_seconds, 240.0) && first.records_read == 1);
    assert!(close_to(second.lag_seconds, 300.0) && second.records_read == 0);
    let traces = group(&second, GROUP);
    assert_eq!((traces.records_behind, traces.partitions_behind), (6, 1));
}

#[tokio::test]
async fn in_normal_running_the_previous_read_bounds_the_lag_without_reading_a_record() {
    let broker = Arc::new(Mutex::new(Broker::new()));
    let clocks = Clocks::new();
    let partition = key(TRACES, 0);
    {
        let mut broker = broker.lock().unwrap();
        broker.produce(&partition, clocks.wall() - 1.0, 2);
        broker.commit(&partition, 1);
    }
    let reader = reader(&broker, &clocks, &Reports::default());
    reader.read().await.unwrap();
    assert_eq!(broker.lock().unwrap().record_reads.len(), 1);
    clocks.advance(5.0);
    {
        let mut broker = broker.lock().unwrap();
        broker.commit(&partition, 2);
        broker.produce(&partition, clocks.wall() - 0.5, 3);
    }
    let reading = reader.read().await.unwrap();
    assert_eq!(broker.lock().unwrap().record_reads.len(), 1);
    assert!(close_to(reading.lag_seconds, 5.0));
}

#[tokio::test]
async fn a_bound_older_than_its_limit_reads_the_record_instead() {
    let broker = Arc::new(Mutex::new(Broker::new()));
    let clocks = Clocks::new();
    let partition = key(TRACES, 0);
    {
        let mut broker = broker.lock().unwrap();
        broker.produce(&partition, clocks.wall() - 1.0, 1);
        broker.commit(&partition, 1);
    }
    let reader = reader(&broker, &clocks, &Reports::default());
    reader.read().await.unwrap();
    clocks.advance(BOUND_SECONDS + 1.0);
    broker
        .lock()
        .unwrap()
        .produce(&partition, clocks.wall() - 2.0, 1);
    let reading = reader.read().await.unwrap();
    assert_eq!(
        broker.lock().unwrap().record_reads,
        vec![HashMap::from([(partition, 1)])]
    );
    assert!(close_to(reading.lag_seconds, 2.0));
}

#[tokio::test]
async fn a_group_that_never_committed_is_as_late_as_the_oldest_record_kept() {
    let broker = Arc::new(Mutex::new(Broker::new()));
    let clocks = Clocks::new();
    let partition = key("otlp-logs-json", 0);
    broker
        .lock()
        .unwrap()
        .produce(&partition, clocks.wall() - 3600.0, 2);
    let reading = reader(&broker, &clocks, &Reports::default())
        .read()
        .await
        .unwrap();
    assert_eq!(
        broker.lock().unwrap().record_reads,
        vec![HashMap::from([(partition, 0)])]
    );
    assert!(close_to(
        group(&reading, "struct-collector-logs-json").lag_seconds,
        3600.0
    ));
    assert!(close_to(reading.lag_seconds, 3600.0));
}

#[tokio::test]
async fn records_past_retention_count_from_the_oldest_record_kept() {
    let broker = Arc::new(Mutex::new(Broker::new()));
    let clocks = Clocks::new();
    let partition = key(TRACES, 0);
    {
        let mut broker = broker.lock().unwrap();
        broker.produce(&partition, clocks.wall() - 72.0 * 3600.0, 5);
        broker.commit(&partition, 1);
        broker.begin.insert(partition.clone(), 3);
        broker
            .stamps
            .get_mut(&partition)
            .unwrap()
            .retain(|offset, _| *offset >= 3);
    }
    let reading = reader(&broker, &clocks, &Reports::default())
        .read()
        .await
        .unwrap();
    assert_eq!(
        broker.lock().unwrap().record_reads,
        vec![HashMap::from([(partition, 3)])]
    );
    assert_eq!(group(&reading, GROUP).records_behind, 2);
}

#[tokio::test]
async fn records_not_read_within_the_budget_fail_the_read_and_are_asked_for_again() {
    let broker = Arc::new(Mutex::new(Broker::new()));
    let clocks = Clocks::new();
    let (slow, quick) = (key(TRACES, 0), key(TRACES, 1));
    {
        let mut broker = broker.lock().unwrap();
        broker.produce(&slow, clocks.wall() - 100.0, 1);
        broker.produce(&quick, clocks.wall() - 100.0, 1);
        broker.unreadable.insert(slow.clone());
    }
    let reports = Reports::default();
    let reader = reader(&broker, &clocks, &reports);
    let error = reader.read_lag().await.unwrap_err();
    assert!(
        error.contains("read 1 of 2 first uncommitted records"),
        "{error}"
    );
    broker.lock().unwrap().unreadable.clear();
    let lag = reader.read_lag().await.unwrap();
    let reads = broker.lock().unwrap().record_reads.clone();
    assert_eq!(
        reads,
        vec![
            HashMap::from([(slow.clone(), 0), (quick, 0)]),
            HashMap::from([(slow, 0)])
        ]
    );
    assert!(close_to(lag, 100.0));
    let reports = reports.lock().unwrap();
    assert!(
        reports[0].0.is_none()
            && reports[0]
                .1
                .as_deref()
                .unwrap()
                .starts_with("ConsumerLagUnavailable: ")
    );
    assert!(reports[1].1.is_none() && close_to(reports[1].0.as_ref().unwrap().lag_seconds, 100.0));
}

#[tokio::test]
async fn a_topic_the_broker_doesnt_report_fails_the_read() {
    let broker = Arc::new(Mutex::new(Broker::new()));
    broker
        .lock()
        .unwrap()
        .partitions
        .insert("otlp-metrics-json".into(), vec![]);
    let error = reader(&broker, &Clocks::new(), &Reports::default())
        .read()
        .await
        .unwrap_err();
    assert_eq!(
        error,
        "ConsumerLagUnavailable: the broker reports no partitions for otlp-metrics-json"
    );
}

#[tokio::test]
async fn the_observation_consumers_group_counts_once_its_topic_exists() {
    let clocks = Clocks::new();
    let broker = Arc::new(Mutex::new(Broker::new()));
    broker
        .lock()
        .unwrap()
        .partitions
        .insert(BATCHES.into(), vec![]);
    let reading = reader(&broker, &clocks, &Reports::default())
        .read()
        .await
        .unwrap();
    let groups: HashSet<String> = reading.groups.iter().map(|lag| lag.group.clone()).collect();
    assert_eq!(
        groups,
        COLLECTOR_GROUP_TOPICS
            .iter()
            .map(|(group, _)| group.to_string())
            .collect()
    );
    assert_eq!(reading.lag_seconds, 0.0);
    broker.lock().unwrap().partitions.remove(BATCHES);
    let error = reader(&broker, &clocks, &Reports::default())
        .read()
        .await
        .unwrap_err();
    assert!(error.ends_with("no partitions for observation-batches"));
    let broker = Arc::new(Mutex::new(Broker::new()));
    {
        let mut broker = broker.lock().unwrap();
        broker.produce(&key(BATCHES, 1), clocks.wall() - 600.0, 4);
        broker.commit(&key(BATCHES, 1), 1);
    }
    let reading = reader(&broker, &clocks, &Reports::default())
        .read()
        .await
        .unwrap();
    assert!(close_to(group(&reading, CONSUMER).lag_seconds, 600.0));
    assert_eq!(group(&reading, CONSUMER).records_behind, 3);
    assert!(reading
        .groups
        .iter()
        .filter(|lag| lag.group != CONSUMER)
        .all(|lag| lag.lag_seconds == 0.0));
    assert!(close_to(reading.lag_seconds, 600.0));
}

#[tokio::test]
async fn a_due_check_waits_while_the_consumer_lags_ten_minutes_and_the_collector_none() {
    let clocks = Clocks::new();
    let broker = Arc::new(Mutex::new(Broker::new()));
    broker
        .lock()
        .unwrap()
        .produce(&key(BATCHES, 0), clocks.wall() - 600.0, 1);
    let clock = Arc::new(crate::clock::ManualClock::new(chrono::Utc::now()));
    let source: Arc<dyn ConsumerLagSource> =
        Arc::new(reader(&broker, &clocks, &Reports::default()));
    let watermark = TelemetryWatermarkService::new(source, clock.clone(), 120.0)
        .unwrap()
        .current_watermark()
        .await;
    assert!(watermark.lag_read && close_to(watermark.measured_lag_seconds.unwrap(), 600.0));
    let now = crate::clock::Clock::now(clock.as_ref());
    assert!(!watermark.covers(crate::clock::add_seconds(now, -240.0)));
    assert!(watermark.covers(crate::clock::add_seconds(
        now,
        -(600.0 + WATERMARK_MARGIN_SECONDS)
    )));
}

#[tokio::test]
async fn a_cancelled_read_is_reported_and_a_failing_reporter_changes_nothing() {
    struct Hanging;
    impl KafkaOffsets for Hanging {
        fn partitions(
            &self,
            _topics: Vec<String>,
        ) -> BoxFuture<'_, Result<HashMap<String, Vec<i32>>, String>> {
            Box::pin(futures::future::pending())
        }
        fn end_offsets(
            &self,
            _: Vec<PartitionKey>,
        ) -> BoxFuture<'_, Result<HashMap<PartitionKey, i64>, String>> {
            Box::pin(futures::future::pending())
        }
        fn beginning_offsets(
            &self,
            _: Vec<PartitionKey>,
        ) -> BoxFuture<'_, Result<HashMap<PartitionKey, i64>, String>> {
            Box::pin(futures::future::pending())
        }
        fn committed_offsets(
            &self,
            _: String,
            _: Vec<PartitionKey>,
        ) -> BoxFuture<'_, Result<HashMap<PartitionKey, i64>, String>> {
            Box::pin(futures::future::pending())
        }
        fn record_times(
            &self,
            _: HashMap<PartitionKey, i64>,
            _: f64,
        ) -> BoxFuture<'_, Result<HashMap<PartitionKey, f64>, String>> {
            Box::pin(futures::future::pending())
        }
        fn close(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }
    let reports = Reports::default();
    let hanging = {
        let reports = reports.clone();
        RedpandaConsumerLag::new(
            Arc::new(Hanging),
            Arc::new(move |reading, error| {
                reports
                    .lock()
                    .unwrap()
                    .push((reading.cloned(), error.map(str::to_string)))
            }),
            group_topics(false),
        )
    };
    let timed_out =
        tokio::time::timeout(std::time::Duration::from_millis(20), hanging.read_lag()).await;
    assert!(timed_out.is_err());
    assert_eq!(
        reports.lock().unwrap().clone(),
        vec![(None, Some("the read was cancelled (timed out)".to_string()))]
    );
    let calm = RedpandaConsumerLag::new(
        Arc::new(FakeOffsets(Arc::new(Mutex::new(Broker::new())))),
        Arc::new(|_reading, _error| panic!("metrics exporter down")),
        group_topics(false),
    );
    assert_eq!(calm.read_lag().await.unwrap(), 0.0);
}

#[tokio::test]
async fn failed_reads_remember_only_the_records_still_first_uncommitted() {
    let broker = Arc::new(Mutex::new(Broker::new()));
    let clocks = Clocks::new();
    let (stuck, moving) = (key(TRACES, 0), key(TRACES, 1));
    {
        let mut broker = broker.lock().unwrap();
        broker.produce(&stuck, clocks.wall() - 100.0, 1);
        broker.unreadable.insert(stuck.clone());
    }
    let reader = reader(&broker, &clocks, &Reports::default());
    for step in 0..50 {
        {
            let mut broker = broker.lock().unwrap();
            broker.produce(&moving, clocks.wall() - 1.0, 1);
            broker.commit(&moving, step);
        }
        let error = reader.read().await.unwrap_err();
        assert!(error.contains("read 1 of 2 first uncommitted records"));
        assert_eq!(reader.remembered_records(), 1);
        clocks.advance(5.0);
    }
    broker.lock().unwrap().unreadable.clear();
    let reading = reader.read().await.unwrap();
    assert_eq!(
        broker.lock().unwrap().record_reads.last().cloned(),
        Some(HashMap::from([(stuck, 0)]))
    );
    assert!(close_to(reading.lag_seconds, 350.0));
}

#[tokio::test]
async fn a_failure_carries_the_librarys_last_warning_until_a_read_works() {
    struct Refused(Mutex<Option<String>>);
    impl KafkaOffsets for Refused {
        fn partitions(
            &self,
            _topics: Vec<String>,
        ) -> BoxFuture<'_, Result<HashMap<String, Vec<i32>>, String>> {
            *self.0.lock().unwrap() =
                Some("FAIL: SASL authentication error: Authentication failed".into());
            Box::pin(async {
                Err("KafkaError: Meta data fetch error: OperationTimedOut".to_string())
            })
        }
        fn end_offsets(
            &self,
            _: Vec<PartitionKey>,
        ) -> BoxFuture<'_, Result<HashMap<PartitionKey, i64>, String>> {
            Box::pin(async { Ok(HashMap::new()) })
        }
        fn beginning_offsets(
            &self,
            _: Vec<PartitionKey>,
        ) -> BoxFuture<'_, Result<HashMap<PartitionKey, i64>, String>> {
            Box::pin(async { Ok(HashMap::new()) })
        }
        fn committed_offsets(
            &self,
            _: String,
            _: Vec<PartitionKey>,
        ) -> BoxFuture<'_, Result<HashMap<PartitionKey, i64>, String>> {
            Box::pin(async { Ok(HashMap::new()) })
        }
        fn record_times(
            &self,
            _: HashMap<PartitionKey, i64>,
            _: f64,
        ) -> BoxFuture<'_, Result<HashMap<PartitionKey, f64>, String>> {
            Box::pin(async { Ok(HashMap::new()) })
        }
        fn last_library_warning(&self) -> Option<String> {
            self.0.lock().unwrap().clone()
        }
        fn close(&self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }
    let reader = RedpandaConsumerLag::new(
        Arc::new(Refused(Mutex::new(None))),
        Arc::new(|_, _| {}),
        group_topics(false),
    );
    let error = reader.read_lag().await.unwrap_err();
    assert_eq!(
        error,
        "KafkaError: Meta data fetch error: OperationTimedOut (librdkafka: FAIL: SASL authentication error: Authentication failed)"
    );
}
