//! A record queue inside the process: what ingest hands batches to when there is no Kafka.
//!
//! [`channel`] returns the sending half, an [`InProcessQueue`] that the pipeline uses like any
//! [`RecordQueue`], and the receiving half, [`Records`], for whatever reads them in the same
//! process (the Observation consumer).
//!
//! - **Bounded by bytes.** The queue holds records that cost at most `max_bytes` in all. A
//!   record costs its body, its topic and its headers, plus [`RECORD_OVERHEAD_BYTES`] for the
//!   record itself and its place in the channel ([`record_cost`]), so a flood of empty records
//!   is bounded as tightly as large ones. A record is counted from when it is queued until the
//!   receiver drops it, so the bound covers records waiting in the channel and records the
//!   receiver is still working on.
//! - **Back-pressure.** A send waits up to `enqueue_timeout` for room, as the Redpanda producer
//!   waits for room in its buffer, and then fails with [`QueueError::Unavailable`]: the sender
//!   gets a retryable `503`. A record that costs more than the whole queue fails at once with
//!   [`QueueError::TooLarge`].
//! - **In order.** The receiver gets records in the order they entered the channel, and numbers
//!   them as it takes them ([`Record::sequence`]): the numbers rise by one however many sends
//!   raced to queue them.
//! - **Acknowledged when queued.** A send succeeds once the record is in the channel. Nothing is
//!   kept on disk: if the process dies, records still in the channel are lost, as requests the
//!   collector has accepted but not yet written are.
//! - **When the receiver is gone.** Every send fails at once with [`QueueError::Unavailable`],
//!   a send already waiting for room included, and [`RecordQueue::topic_visible`] says no, so the all-native batch path answers its
//!   retryable `topic_unavailable` from its next check on. Records still queued when the
//!   receiver is dropped are dropped with it.
//! - **Shutdown.** [`RecordQueue::flush`] waits, at most its timeout, until the receiver has
//!   taken and dropped every queued record.

use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use bytes::Bytes;
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};

use crate::queue::{QueueError, RecordQueue, SendFuture, TopicFuture};

/// What a record costs the queue beyond its body, topic and headers: the record itself, its slot
/// in the channel and what the allocator keeps beside them. Generous, so the queue's bound holds
/// for empty records too.
pub const RECORD_OVERHEAD_BYTES: usize = 256;
const _: () = assert!(size_of::<Record>() + 64 <= RECORD_OVERHEAD_BYTES);

/// What a record costs the queue: its body, its topic, each header's place in the record and its
/// value, and [`RECORD_OVERHEAD_BYTES`].
pub fn record_cost(topic: &str, headers: &[(&'static str, String)], body: &[u8]) -> usize {
    let headers: usize = headers
        .iter()
        .map(|(_, value)| size_of::<(&'static str, String)>() + value.len())
        .sum();
    RECORD_OVERHEAD_BYTES + topic.len() + headers + body.len()
}

/// One queued record, as the receiver gets it. Dropping it gives its cost back to the queue.
#[derive(Debug)]
pub struct Record {
    topic: String,
    headers: Vec<(&'static str, String)>,
    body: Bytes,
    sequence: u64,
    queued_at: SystemTime,
    /// The record's share of the queue, given back when the record is dropped.
    _room: OwnedSemaphorePermit,
}

impl Record {
    /// The topic the pipeline wrote it to, as it would name a Kafka topic
    /// (`observation-batches` for an all-native Observation batch).
    pub fn topic(&self) -> &str {
        &self.topic
    }

    /// The headers admission put on the record, in order. One installation puts none.
    pub fn headers(&self) -> &[(&'static str, String)] {
        &self.headers
    }

    /// The record's body, byte for byte as the pipeline queued it.
    pub fn body(&self) -> &Bytes {
        &self.body
    }

    /// The record's place in the queue: 0 for the first record the receiver takes, then one more
    /// for each, in the order the records entered the queue. Stands in for a Kafka offset.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }

    /// When the record was queued, which stands in for a Kafka record's timestamp.
    pub fn queued_at(&self) -> SystemTime {
        self.queued_at
    }
}

/// The receiving half: the records in the order they were queued.
#[derive(Debug)]
pub struct Records {
    receiver: mpsc::UnboundedReceiver<Record>,
    /// How many records have been taken: the next one's sequence number.
    taken: u64,
}

impl Records {
    /// The next record, waiting for one; `None` once the sending half is dropped and every
    /// record has been taken. Cancel-safe: dropping the future never loses a record.
    pub async fn recv(&mut self) -> Option<Record> {
        let record = self.receiver.recv().await?;
        Some(self.number(record))
    }

    /// The next record if one is waiting, without waiting.
    pub fn try_recv(&mut self) -> Option<Record> {
        let record = self.receiver.try_recv().ok()?;
        Some(self.number(record))
    }

    /// Numbered as it is taken, so the numbers follow the channel's order, which is the order
    /// the records were queued in, whatever order their sends started in.
    fn number(&mut self, mut record: Record) -> Record {
        record.sequence = self.taken;
        self.taken += 1;
        record
    }
}

/// The sending half: a [`RecordQueue`] whose records go to [`Records`] in the same process.
#[derive(Debug)]
pub struct InProcessQueue {
    sender: mpsc::UnboundedSender<Record>,
    /// One permit per byte the queue may hold, counted by [`record_cost`].
    room: Arc<Semaphore>,
    max_bytes: usize,
    enqueue_timeout: Duration,
}

/// A queue that holds records costing at most `max_bytes` in all ([`record_cost`]), whose sends
/// wait at most `enqueue_timeout` for room. `max_bytes` is at least 1 and at most `u32::MAX`.
pub fn channel(max_bytes: usize, enqueue_timeout: Duration) -> (InProcessQueue, Records) {
    let max_bytes = max_bytes.clamp(1, u32::MAX as usize);
    let (sender, receiver) = mpsc::unbounded_channel();
    (
        InProcessQueue {
            sender,
            room: Arc::new(Semaphore::new(max_bytes)),
            max_bytes,
            enqueue_timeout,
        },
        Records { receiver, taken: 0 },
    )
}

/// What `send` says when the receiving half is gone.
const RECEIVER_GONE: &str = "the in-process queue's receiver is gone";

impl InProcessQueue {
    /// What the records queued and not yet dropped by the receiver cost ([`record_cost`]).
    pub fn queued_bytes(&self) -> usize {
        self.max_bytes - self.room.available_permits()
    }

    /// Whether the records queued cost at least `percent` of what the queue may hold.
    pub fn is_at_least(&self, percent: usize) -> bool {
        self.queued_bytes() as u128 * 100 >= self.max_bytes as u128 * percent as u128
    }

    /// Whether the receiving half has been dropped.
    pub fn is_closed(&self) -> bool {
        self.sender.is_closed()
    }
}

impl RecordQueue for InProcessQueue {
    fn send<'a>(
        &'a self,
        topic: &'a str,
        headers: &'a [(&'static str, String)],
        body: &'a [u8],
    ) -> SendFuture<'a> {
        Box::pin(async move {
            let cost = record_cost(topic, headers, body);
            if cost > self.max_bytes {
                return Err(QueueError::TooLarge);
            }
            let gone = || Err(QueueError::Unavailable(RECEIVER_GONE.to_string()));
            if self.sender.is_closed() {
                return gone();
            }
            // Fits a u32: at most `max_bytes`, which `channel` keeps under `u32::MAX`.
            let wait_for_room = tokio::time::timeout(
                self.enqueue_timeout,
                self.room.clone().acquire_many_owned(cost as u32),
            );
            let room = tokio::select! {
                // A receiver that goes while this send waits ends the wait at once: what it
                // still holds may never give room back.
                biased;
                () = self.sender.closed() => return gone(),
                waited = wait_for_room => match waited {
                    Ok(Ok(room)) => room,
                    // The semaphore is never closed.
                    Ok(Err(_)) => return gone(),
                    Err(_) => {
                        return Err(QueueError::Unavailable(format!(
                            "the in-process queue had no room for {} bytes within {} ms",
                            cost,
                            self.enqueue_timeout.as_millis()
                        )))
                    }
                },
            };
            let record = Record {
                topic: topic.to_string(),
                headers: headers.to_vec(),
                body: Bytes::copy_from_slice(body),
                // Numbered by the receiver as it takes the record.
                sequence: 0,
                queued_at: SystemTime::now(),
                _room: room,
            };
            // A receiver gone since: the record comes back in the error and is dropped here,
            // which gives its room back.
            self.sender.send(record).or_else(|_| gone())
        })
    }

    /// Wait, at most `timeout`, until the receiver has taken and dropped every queued record, or
    /// is gone. Runs on a blocking thread (`stop`), so it polls.
    fn flush(&self, timeout: Duration) {
        let until = Instant::now() + timeout;
        while self.queued_bytes() > 0 && !self.sender.is_closed() {
            if Instant::now() >= until {
                tracing::error!(
                    target: "struct_ingest",
                    queued_bytes = self.queued_bytes(),
                    "Records still unread at shutdown"
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Whether the receiver is still there: every topic of this queue is visible while it is.
    fn topic_visible<'a>(&'a self, _topic: &'a str) -> TopicFuture<'a> {
        let open = !self.sender.is_closed();
        Box::pin(async move { Ok(open) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOPIC: &str = "observation-batches";

    fn headers() -> Vec<(&'static str, String)> {
        vec![("x-example", "1".to_string())]
    }

    #[tokio::test]
    async fn records_arrive_in_order_with_their_topic_headers_and_body() {
        let (queue, mut records) = channel(1024, Duration::from_millis(100));
        queue.send(TOPIC, &headers(), b"first").await.unwrap();
        queue.send("otlp-logs-proto", &[], b"second").await.unwrap();
        let first = records.recv().await.unwrap();
        assert_eq!(first.topic(), TOPIC);
        assert_eq!(first.headers(), &headers()[..]);
        assert_eq!(&first.body()[..], b"first");
        assert_eq!(first.sequence(), 0);
        assert!(first.queued_at() <= SystemTime::now());
        let second = records.recv().await.unwrap();
        assert_eq!(
            (second.topic(), second.headers(), &second.body()[..]),
            ("otlp-logs-proto", &[][..], &b"second"[..])
        );
        assert_eq!(second.sequence(), 1);
    }

    #[tokio::test]
    async fn a_record_holds_its_cost_until_the_receiver_drops_it() {
        let (queue, mut records) = channel(4096, Duration::from_millis(100));
        queue.send(TOPIC, &headers(), &[7; 100]).await.unwrap();
        queue.send(TOPIC, &[], b"").await.unwrap();
        let first = record_cost(TOPIC, &headers(), &[7; 100]);
        // An empty record costs what the record itself takes.
        let empty = record_cost(TOPIC, &[], b"");
        assert_eq!(empty, RECORD_OVERHEAD_BYTES + TOPIC.len());
        assert_eq!(first, empty + size_of::<(&str, String)>() + 1 + 100);
        assert_eq!(queue.queued_bytes(), first + empty);
        let taken = records.recv().await.unwrap();
        // Taken from the channel but still held by the receiver: still counted.
        assert_eq!(queue.queued_bytes(), first + empty);
        drop(taken);
        assert_eq!(queue.queued_bytes(), empty);
        drop(records.recv().await.unwrap());
        assert_eq!(queue.queued_bytes(), 0);
    }

    #[tokio::test]
    async fn a_queue_is_at_a_share_once_its_records_cost_that_share_and_not_before() {
        let one = record_cost(TOPIC, &[], b"");
        let (queue, mut records) = channel(10 * one, Duration::from_millis(100));
        for _ in 0..8 {
            queue.send(TOPIC, &[], b"").await.unwrap();
        }
        assert!(queue.is_at_least(80));
        assert!(!queue.is_at_least(90), "80% is below 90%");
        queue.send(TOPIC, &[], b"").await.unwrap();
        assert!(queue.is_at_least(90), "90% is at 90%");
        assert!(!queue.is_at_least(91));
        // A record the consumer still holds is still counted; one it drops is not.
        let taken = records.recv().await.unwrap();
        assert!(queue.is_at_least(90));
        drop(taken);
        assert!(!queue.is_at_least(90));
    }

    #[tokio::test(start_paused = true)]
    async fn empty_records_are_bounded_like_any_other() {
        let empty = record_cost(TOPIC, &[], b"");
        let (queue, mut records) = channel(10 * empty, Duration::from_millis(100));
        for _ in 0..10 {
            queue.send(TOPIC, &[], b"").await.unwrap();
        }
        // The eleventh waits for room, then fails retryably, while nobody reads.
        let full = queue.send(TOPIC, &[], b"").await;
        assert!(
            matches!(&full, Err(QueueError::Unavailable(why)) if why.contains("no room")),
            "{full:?}"
        );
        assert_eq!(queue.queued_bytes(), 10 * empty);
        // Reading gives room back.
        drop(records.recv().await.unwrap());
        assert!(queue.send(TOPIC, &[], b"").await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_queue_makes_a_send_wait_then_fail_retryably() {
        let (queue, mut records) = channel(
            record_cost(TOPIC, &[], &[0; 10]),
            Duration::from_millis(250),
        );
        queue.send(TOPIC, &[], &[1; 8]).await.unwrap();
        let started = tokio::time::Instant::now();
        // A second record does not fit while the first is held.
        let full = queue.send(TOPIC, &[], &[2; 3]).await;
        assert!(
            matches!(&full, Err(QueueError::Unavailable(why)) if why.contains("no room")),
            "{full:?}"
        );
        assert_eq!(started.elapsed(), Duration::from_millis(250));
        // Room comes back as the receiver drops what it took, and a waiting send goes through.
        let waiting = tokio::spawn(async move {
            let sent = queue.send(TOPIC, &[], &[3; 3]).await;
            (sent, queue)
        });
        tokio::task::yield_now().await;
        drop(records.recv().await.unwrap());
        let (sent, queue) = waiting.await.unwrap();
        assert!(sent.is_ok(), "{sent:?}");
        assert_eq!(queue.queued_bytes(), record_cost(TOPIC, &[], &[3; 3]));
        assert_eq!(&records.recv().await.unwrap().body()[..], &[3; 3]);
    }

    #[tokio::test]
    async fn a_record_larger_than_the_queue_is_refused_at_once() {
        let (queue, _records) = channel(record_cost(TOPIC, &[], &[0; 10]), Duration::from_secs(60));
        assert!(matches!(
            queue.send(TOPIC, &[], &[0; 11]).await,
            Err(QueueError::TooLarge)
        ));
        assert!(queue.send(TOPIC, &[], &[0; 10]).await.is_ok());
    }

    #[tokio::test]
    async fn without_a_receiver_every_send_fails_at_once_and_no_topic_is_visible() {
        let (queue, mut records) = channel(1024, Duration::from_secs(60));
        queue.send(TOPIC, &[], b"queued").await.unwrap();
        assert!(queue.topic_visible(TOPIC).await.unwrap());
        // A receiver that goes away drops what it had not taken, and its bytes come back.
        assert!(records.try_recv().is_some());
        queue.send(TOPIC, &[], b"never read").await.unwrap();
        drop(records);
        assert!(queue.is_closed());
        assert_eq!(queue.queued_bytes(), 0);
        let started = std::time::Instant::now();
        let sent = queue.send(TOPIC, &[], b"late").await;
        assert!(
            matches!(&sent, Err(QueueError::Unavailable(why)) if why == RECEIVER_GONE),
            "{sent:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(!queue.topic_visible(TOPIC).await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn a_send_waiting_for_room_fails_at_once_when_the_receiver_goes() {
        let (queue, mut records) =
            channel(record_cost(TOPIC, &[], &[0; 10]), Duration::from_secs(60));
        queue.send(TOPIC, &[], &[1; 8]).await.unwrap();
        // The receiver takes the record and keeps it: its room stays taken.
        let held = records.recv().await.unwrap();
        let queue = Arc::new(queue);
        let sending = queue.clone();
        let started = tokio::time::Instant::now();
        let waiting = tokio::spawn(async move { sending.send(TOPIC, &[], &[2; 8]).await });
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());
        // The receiver goes while the record it took is still held somewhere.
        drop(records);
        let sent = waiting.await.unwrap();
        assert!(
            matches!(&sent, Err(QueueError::Unavailable(why)) if why == RECEIVER_GONE),
            "{sent:?}"
        );
        // At once, not at the end of the minute the send could have waited.
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(queue.queued_bytes(), record_cost(TOPIC, &[], &[1; 8]));
        drop(held);
        assert_eq!(queue.queued_bytes(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sequence_numbers_follow_the_queue_whatever_order_the_sends_started_in() {
        const SENDERS: usize = 8;
        const EACH: usize = 200;
        let (queue, mut records) = channel(1 << 20, Duration::from_secs(5));
        let queue = Arc::new(queue);
        // Senders race: which send takes its room first and which enters the channel first need
        // not agree.
        let sends: Vec<_> = (0..SENDERS)
            .map(|sender| {
                let queue = queue.clone();
                tokio::spawn(async move {
                    for i in 0..EACH {
                        let body = format!("{sender}:{i}");
                        queue.send(TOPIC, &[], body.as_bytes()).await.unwrap();
                    }
                })
            })
            .collect();
        let mut next_from = [0usize; SENDERS];
        for expected in 0..(SENDERS * EACH) as u64 {
            let record = records.recv().await.unwrap();
            assert_eq!(record.sequence(), expected);
            // Each sender's own records keep the order it sent them in.
            let body = std::str::from_utf8(record.body()).unwrap();
            let (sender, i) = body.split_once(':').unwrap();
            let sender: usize = sender.parse().unwrap();
            assert_eq!(i.parse::<usize>().unwrap(), next_from[sender]);
            next_from[sender] += 1;
        }
        for send in sends {
            send.await.unwrap();
        }
        assert!(records.try_recv().is_none());
    }

    #[tokio::test]
    async fn flush_waits_until_the_receiver_has_dropped_every_record() {
        let (queue, mut records) = channel(1024, Duration::from_secs(1));
        let queue = Arc::new(queue);
        queue.send(TOPIC, &[], b"one").await.unwrap();
        queue.send(TOPIC, &[], b"two").await.unwrap();
        let reader = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            for _ in 0..2 {
                drop(records.recv().await.unwrap());
            }
            records
        });
        let flushing = queue.clone();
        let started = std::time::Instant::now();
        tokio::task::spawn_blocking(move || flushing.flush(Duration::from_secs(5)))
            .await
            .unwrap();
        assert_eq!(queue.queued_bytes(), 0);
        assert!(started.elapsed() < Duration::from_secs(5));
        let _records = reader.await.unwrap();

        // With nobody reading, it gives up at its timeout.
        let (stuck, _unread) = channel(1024, Duration::from_secs(1));
        stuck.send(TOPIC, &[], b"unread").await.unwrap();
        let started = std::time::Instant::now();
        tokio::task::spawn_blocking(move || stuck.flush(Duration::from_millis(100)))
            .await
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(100));
    }
}
