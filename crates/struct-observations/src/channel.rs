//! A batch source in the same process: ingest hands batches to the consumer through a bounded
//! channel, when there is no queue between them ([`channel`]).
//!
//! - **Bounded by bytes, with back-pressure.** The channel holds at most `max_bytes` of batches
//!   (each counts at least one byte) from when a batch is sent until the consumer has
//!   acknowledged it, so the bound covers the batches waiting and the batch being written.
//!   [`BatchSender::send`] waits for room; [`BatchSender::try_send`] says [`SendError::Full`] at
//!   once. A batch larger than the whole channel is refused, [`SendError::TooLarge`].
//! - **Acknowledged after its rows are written.** Every send hands back an [`Acknowledgement`]: it
//!   resolves `Ok` once the consumer has written everything the batch produced (its typed rows,
//!   its OTLP and its dead letters), and `Err` when the batch was dropped unwritten. A sender
//!   that answers its own sender only then (ingest answering an SDK) loses no typed row or dead
//!   letter it answered for if the consumer dies: a batch queued or in flight was not
//!   acknowledged, so its sender sends it again, and the typed rows it may have written already
//!   are dropped as repeats by ClickHouse (a dead letter written again is not; see
//!   [`crate::dead_letter_table`]). The OTLP is acknowledged when the collector accepts it, so a
//!   collector that dies, or gives up its retries, can still lose those logs and metrics.
//! - **When every sender is gone**, the consumer still takes, writes and acknowledges every batch
//!   already queued, and then stops: its source has ended. Dropping the senders after ingest has
//!   stopped is how one installation stops without dropping a batch.
//! - **When the source is gone** (its consumer ended), a send fails at once, `Closed`, also one
//!   that was waiting for room; the batches still queued go back unacknowledged.
//! - **On a stop signal**, the consumer finishes and acknowledges the batch in flight and stops.
//!   The channel is closed: a send fails at once, [`SendError::Closed`], and every batch still
//!   queued is dropped unacknowledged, so its sender sees `Err` and can send it again later.
//!
//! The source numbers batches in the order it hands them out, from 0; that number and the
//! arrival time the sender gave stand in for a queue's offset and timestamp in dead letters.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};

use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};

use crate::process::Origin;
use crate::source::{Batch, BatchSource};

/// A channel that holds at most `max_bytes` of batches (at least 1, at most `u32::MAX`): its
/// sending half, which can be cloned, and the source the consumer reads.
pub fn channel(max_bytes: usize) -> (BatchSender, ChannelSource) {
    let max_bytes = u32::try_from(max_bytes.max(1)).unwrap_or(u32::MAX);
    let room = Arc::new(Semaphore::new(max_bytes as usize));
    let (sender, receiver) = mpsc::unbounded_channel();
    (
        BatchSender {
            sender,
            room: room.clone(),
            max_bytes,
        },
        ChannelSource {
            receiver: tokio::sync::Mutex::new(receiver),
            room,
            taken: AtomicU64::new(0),
        },
    )
}

/// Why a batch was not sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError {
    /// No room now ([`BatchSender::try_send`] only).
    Full,
    /// Larger than the whole channel.
    TooLarge,
    /// The consumer has stopped taking batches.
    Closed,
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Full => "the consumer's channel is full",
            Self::TooLarge => "the batch is larger than the consumer's channel",
            Self::Closed => "the consumer has stopped taking batches",
        })
    }
}

/// A batch dropped before it was written: on a stop, or because the consumer is gone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotAcknowledged;

impl std::fmt::Display for NotAcknowledged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the batch was dropped before it was written")
    }
}

/// Resolves once the consumer has written everything a batch produced, or dropped it unwritten.
/// It can be dropped instead of awaited: the batch is written all the same.
pub struct Acknowledgement {
    written: oneshot::Receiver<()>,
}

impl Future for Acknowledgement {
    type Output = Result<(), NotAcknowledged>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.written)
            .poll(cx)
            .map(|written| written.map_err(|_| NotAcknowledged))
    }
}

/// One batch on its way to the consumer.
struct Queued {
    payload: Vec<u8>,
    arrival_time_unix_ms: u64,
    written: oneshot::Sender<()>,
    /// The batch's share of the channel's bytes, given back when the batch is dropped.
    room: OwnedSemaphorePermit,
}

/// The sending half: ingest's end.
#[derive(Clone)]
pub struct BatchSender {
    sender: mpsc::UnboundedSender<Queued>,
    room: Arc<Semaphore>,
    max_bytes: u32,
}

impl BatchSender {
    /// How many of the channel's bytes a batch takes.
    fn size_of(&self, payload: &[u8]) -> Result<u32, SendError> {
        u32::try_from(payload.len().max(1))
            .ok()
            .filter(|size| *size <= self.max_bytes)
            .ok_or(SendError::TooLarge)
    }

    fn queue(
        &self,
        payload: Vec<u8>,
        arrival_time_unix_ms: u64,
        room: OwnedSemaphorePermit,
    ) -> Result<Acknowledgement, SendError> {
        let (written, acknowledgement) = oneshot::channel();
        self.sender
            .send(Queued {
                payload,
                arrival_time_unix_ms,
                written,
                room,
            })
            .map_err(|_| SendError::Closed)?;
        Ok(Acknowledgement {
            written: acknowledgement,
        })
    }

    /// Send one batch that ingest accepted at `arrival_time_unix_ms`, waiting for room.
    pub async fn send(
        &self,
        payload: Vec<u8>,
        arrival_time_unix_ms: u64,
    ) -> Result<Acknowledgement, SendError> {
        let size = self.size_of(&payload)?;
        let waited = std::time::Instant::now();
        let room = self
            .room
            .clone()
            .acquire_many_owned(size)
            .await
            .map_err(|_| SendError::Closed)?;
        crate::diag::BRIDGE_WAIT_MAX_US.fetch_max(waited.elapsed().as_micros() as u64, Ordering::Relaxed);
        crate::diag::CHANNEL_FREE.store(self.room.available_permits() as u64, Ordering::Relaxed);
        self.queue(payload, arrival_time_unix_ms, room)
    }

    /// Send one batch if there is room now.
    pub fn try_send(
        &self,
        payload: Vec<u8>,
        arrival_time_unix_ms: u64,
    ) -> Result<Acknowledgement, SendError> {
        let size = self.size_of(&payload)?;
        let room = self
            .room
            .clone()
            .try_acquire_many_owned(size)
            .map_err(|error| match error {
                tokio::sync::TryAcquireError::NoPermits => SendError::Full,
                tokio::sync::TryAcquireError::Closed => SendError::Closed,
            })?;
        self.queue(payload, arrival_time_unix_ms, room)
    }

    /// Whether the consumer has stopped taking batches.
    pub fn is_closed(&self) -> bool {
        self.sender.is_closed() || self.room.is_closed()
    }
}

/// The receiving half: the consumer's source.
pub struct ChannelSource {
    receiver: tokio::sync::Mutex<mpsc::UnboundedReceiver<Queued>>,
    room: Arc<Semaphore>,
    /// Batches handed out, for their origin.
    taken: AtomicU64,
}

/// One batch, as the consumer takes it from the channel.
pub struct ChannelBatch {
    payload: Vec<u8>,
    origin: Origin,
    written: Mutex<Option<oneshot::Sender<()>>>,
    _room: OwnedSemaphorePermit,
}

impl Batch for ChannelBatch {
    type Context = ();

    fn payload(&self) -> &[u8] {
        &self.payload
    }

    fn origin(&self) -> Origin {
        self.origin
    }

    fn context(&self) -> &() {
        &()
    }
}

impl BatchSource for ChannelSource {
    type Context = ();
    type Batch<'a> = ChannelBatch;

    async fn next(&self) -> Result<Option<ChannelBatch>, String> {
        let mut receiver = self.receiver.lock().await;
        let Some(queued) = receiver.recv().await else {
            return Ok(None);
        };
        Ok(Some(ChannelBatch {
            payload: queued.payload,
            origin: Origin {
                partition: 0,
                offset: self.taken.fetch_add(1, Ordering::Relaxed),
                arrival_time_unix_ms: queued.arrival_time_unix_ms,
            },
            written: Mutex::new(Some(queued.written)),
            _room: queued.room,
        }))
    }

    fn acknowledge(&self, batch: &ChannelBatch) {
        let written = batch
            .written
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        // A sender that stopped waiting still had its batch written; there is nobody to tell.
        if let Some(written) = written {
            let _ = written.send(());
        }
    }

    fn stopping(&self) {
        // A send fails at once, and a send waiting for room too, though the batches in flight
        // still give their room back as they finish.
        self.room.close();
    }

    fn stop(&self) {
        // No batch is taken any more: a send fails at once, and a send waiting for room too.
        self.room.close();
        match self.receiver.try_lock() {
            Ok(mut receiver) => {
                receiver.close();
                let mut dropped = 0u64;
                while receiver.try_recv().is_ok() {
                    dropped += 1;
                }
                tracing::info!(
                    dropped,
                    "Observation consumer stopped taking batches; those still queued go back unacknowledged"
                );
            }
            // Only the consumer's own wait holds the receiver, and it has ended; the batches go
            // back when the source is dropped.
            Err(_) => tracing::warn!("Observation consumer could not close its channel"),
        }
    }
}

/// A source dropped (its consumer gone) stops admission at once: a send waiting for room, or one
/// made later, fails `Closed` instead of waiting for room that a batch still held elsewhere might
/// never give back. Batches still queued go back unacknowledged with the receiver.
impl Drop for ChannelSource {
    fn drop(&mut self) {
        self.room.close();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    async fn next(source: &ChannelSource) -> ChannelBatch {
        source.next().await.unwrap().unwrap()
    }

    #[tokio::test]
    async fn a_batch_is_acknowledged_only_once_the_consumer_says_so() {
        let (sender, source) = channel(1 << 20);
        let mut acknowledgement = sender.send(b"one".to_vec(), 7).await.unwrap();
        let batch = next(&source).await;
        assert_eq!(batch.payload(), b"one");
        assert_eq!(
            batch.origin(),
            Origin {
                partition: 0,
                offset: 0,
                arrival_time_unix_ms: 7
            }
        );
        // Taken but not yet written: not acknowledged.
        assert!(futures::poll!(&mut acknowledgement).is_pending());
        source.acknowledge(&batch);
        assert_eq!(acknowledgement.await, Ok(()));
        // The next batch is numbered after it.
        // Not waited for: its acknowledgement is dropped.
        drop(sender.send(b"two".to_vec(), 8).await.unwrap());
        assert_eq!(next(&source).await.origin().offset, 1);
    }

    #[tokio::test]
    async fn the_channel_holds_its_bytes_until_a_batch_is_written() {
        let (sender, source) = channel(10);
        let _first = sender.try_send(vec![1; 6], 0).unwrap();
        // Taken by the consumer but not written: its bytes are still held.
        let batch = next(&source).await;
        assert_eq!(sender.try_send(vec![2; 6], 0).err(), Some(SendError::Full));
        assert_eq!(
            sender.try_send(vec![3; 11], 0).err(),
            Some(SendError::TooLarge)
        );
        // A send waits for room, and gets it once the batch is written and let go.
        let waiting = tokio::spawn({
            let sender = sender.clone();
            async move { sender.send(vec![4; 6], 0).await.map(|_| ()) }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiting.is_finished(), "back-pressure: no room yet");
        source.acknowledge(&batch);
        drop(batch);
        assert_eq!(waiting.await.unwrap(), Ok(()));
        assert_eq!(next(&source).await.payload(), [4; 6]);
    }

    #[tokio::test]
    async fn when_every_sender_is_gone_the_queued_batches_are_still_taken_then_the_source_ends() {
        let (sender, source) = channel(1 << 20);
        let first = sender.send(b"a".to_vec(), 0).await.unwrap();
        let second = sender.send(b"b".to_vec(), 0).await.unwrap();
        drop(sender);
        for acknowledgement in [first, second] {
            let batch = next(&source).await;
            source.acknowledge(&batch);
            assert_eq!(acknowledgement.await, Ok(()));
        }
        assert!(
            source.next().await.unwrap().is_none(),
            "the source has ended"
        );
    }

    #[tokio::test]
    async fn a_stop_closes_the_channel_and_hands_back_what_was_queued() {
        let (sender, source) = channel(1 << 20);
        let in_flight = sender.send(b"in flight".to_vec(), 0).await.unwrap();
        let queued = sender.send(b"queued".to_vec(), 0).await.unwrap();
        let batch = next(&source).await;
        // The batch in flight is finished and acknowledged before the source stops.
        source.acknowledge(&batch);
        source.stop();
        assert_eq!(in_flight.await, Ok(()));
        assert_eq!(queued.await, Err(NotAcknowledged));
        assert!(sender.is_closed());
        assert_eq!(
            sender.send(b"late".to_vec(), 0).await.err(),
            Some(SendError::Closed)
        );
        assert_eq!(
            sender.try_send(b"late".to_vec(), 0).err(),
            Some(SendError::Closed)
        );
    }

    #[tokio::test]
    async fn a_dropped_source_refuses_sends_even_while_a_batch_holds_the_room() {
        let (sender, source) = channel(10);
        let _held = sender.try_send(vec![1; 10], 0).unwrap();
        // The batch is taken and kept, holding the whole channel, when its consumer goes away.
        let batch = next(&source).await;
        let waiting = tokio::spawn({
            let sender = sender.clone();
            async move { sender.send(vec![2; 4], 0).await.err() }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiting.is_finished(), "waiting for room");
        drop(source);
        assert_eq!(waiting.await.unwrap(), Some(SendError::Closed));
        assert_eq!(
            sender.try_send(vec![3; 1], 0).err(),
            Some(SendError::Closed)
        );
        assert!(sender.is_closed());
        drop(batch);
    }

    #[tokio::test]
    async fn a_batch_dropped_unwritten_is_not_acknowledged() {
        let (sender, source) = channel(1 << 20);
        let acknowledgement = sender.send(b"lost".to_vec(), 0).await.unwrap();
        // The consumer dies with the batch in hand, before writing it.
        drop(next(&source).await);
        assert_eq!(acknowledgement.await, Err(NotAcknowledged));
        // A sender that stopped waiting does not stop its batch being written.
        drop(sender.send(b"kept".to_vec(), 0).await.unwrap());
        let batch = next(&source).await;
        source.acknowledge(&batch);
        assert_eq!(batch.payload(), b"kept");
    }
}
