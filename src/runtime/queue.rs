//! Per-output FIFO. The budget follows each batch through dequeue and retries.

use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::{Semaphore, mpsc};

use crate::measurement::{Measurement, MeasurementBatch};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Reject {
    Full,
    Oversize,
    Closed,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Snapshot {
    pub queued_batches: usize,
    pub queued_samples: usize,
    pub in_flight_batches: usize,
    pub in_flight_samples: usize,
    pub pending_bytes: usize,
    pub dropped_batches: u64,
    pub dropped_samples: u64,
    pub unsent_samples: u64,
    pub unknown_samples: u64,
}

impl Snapshot {
    fn reject(&mut self, samples: usize, reason: Reject) -> Reject {
        self.dropped_batches = self.dropped_batches.saturating_add(1);
        self.dropped_samples = self.dropped_samples.saturating_add(samples as u64);
        reason
    }
}

#[derive(Clone)]
pub struct Stats(Arc<Mutex<Snapshot>>);

impl Stats {
    // Only counter updates under this lock, never channel operations or awaits.
    fn lock(&self) -> MutexGuard<'_, Snapshot> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub fn snapshot(&self) -> Snapshot {
        *self.lock()
    }
}

#[derive(Clone)]
pub struct Sender {
    tx: mpsc::Sender<Pending>,
    stats: Stats,
    max_bytes: usize,
}

pub struct Receiver(mpsc::Receiver<Pending>);

pub fn channel(
    max_batches: usize,
    max_bytes: usize,
) -> Result<(Sender, Receiver, Stats), &'static str> {
    if !(1..=Semaphore::MAX_PERMITS).contains(&max_batches) {
        return Err("invalid output queue batch limit");
    }
    if max_bytes == 0 {
        return Err("output queue byte limit must be positive");
    }
    let (tx, rx) = mpsc::channel(max_batches);
    let stats = Stats(Arc::default());
    let sender = Sender {
        tx,
        stats: stats.clone(),
        max_bytes,
    };
    Ok((sender, Receiver(rx), stats))
}

// Payload budget, not RSS: count owned capacities and label pairs, excluding
// allocator, BTreeMap node slack and channel bookkeeping.
fn charge(batch: &MeasurementBatch) -> Option<usize> {
    let slots = batch
        .measurements
        .capacity()
        .checked_mul(size_of::<Measurement>())?;
    let mut bytes = size_of::<MeasurementBatch>().checked_add(slots)?;
    for sample in &batch.measurements {
        let key = &sample.key;
        bytes = bytes
            .checked_add(key.source.0.capacity())?
            .checked_add(key.name.0.capacity())?
            .checked_add(sample.unit.as_ref().map_or(0, String::capacity))?;
        for (name, value) in &key.labels {
            bytes = bytes
                .checked_add(size_of::<(String, String)>())?
                .checked_add(name.capacity())?
                .checked_add(value.capacity())?;
        }
    }
    Some(bytes)
}

impl Sender {
    pub fn try_send(&self, batch: MeasurementBatch) -> Result<(), Reject> {
        if self.tx.is_closed() {
            return Err(Reject::Closed);
        }
        let samples = batch.measurements.len();
        let bytes = charge(&batch);
        let mut state = self.stats.lock();
        let Some(bytes) = bytes.filter(|&n| n <= self.max_bytes) else {
            return Err(state.reject(samples, Reject::Oversize));
        };
        if state.queued_batches + state.in_flight_batches >= self.tx.max_capacity()
            || bytes > self.max_bytes - state.pending_bytes
        {
            return Err(state.reject(samples, Reject::Full));
        }
        // Both gauge sums are bounded by charged bytes (even empty batches cost space).
        state.queued_batches += 1;
        state.queued_samples += samples;
        state.pending_bytes += bytes;
        drop(state);

        let permit = Permit {
            stats: self.stats.clone(),
            samples,
            bytes,
            in_flight: false,
            settled: false,
        };
        // A failed send was never accepted; release it before locking again.
        match self.tx.try_send(Pending { batch, permit }) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(item)) => {
                item.complete();
                Err(Reject::Closed)
            }
            Err(mpsc::error::TrySendError::Full(item)) => {
                item.complete();
                Err(self.stats.lock().reject(samples, Reject::Full))
            }
        }
    }
}

impl Receiver {
    pub async fn recv(&mut self) -> Option<Pending> {
        let mut pending = self.0.recv().await?;
        let permit = &mut pending.permit;
        let mut state = permit.stats.lock();
        state.queued_batches -= 1;
        state.queued_samples -= permit.samples;
        state.in_flight_batches += 1;
        state.in_flight_samples += permit.samples;
        permit.in_flight = true;
        drop(state);
        Some(pending)
    }
}

pub struct Pending {
    batch: MeasurementBatch,
    // Declared last to release capacity only after the payload is dropped.
    permit: Permit,
}

impl Pending {
    pub fn batch(&self) -> &MeasurementBatch {
        &self.batch
    }

    pub fn complete(mut self) {
        self.permit.settled = true;
    }
}

struct Permit {
    stats: Stats,
    samples: usize,
    bytes: usize,
    in_flight: bool,
    settled: bool,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self.stats.lock();
        state.pending_bytes -= self.bytes;
        if self.in_flight {
            state.in_flight_batches -= 1;
            state.in_flight_samples -= self.samples;
            if !self.settled {
                state.unknown_samples = state.unknown_samples.saturating_add(self.samples as u64);
            }
        } else {
            state.queued_batches -= 1;
            state.queued_samples -= self.samples;
            if !self.settled {
                state.unsent_samples = state.unsent_samples.saturating_add(self.samples as u64);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::measurement::{MetricKey, MetricName, SourceId, Value};
    use std::time::{Instant, UNIX_EPOCH};

    fn batch(samples: usize) -> MeasurementBatch {
        MeasurementBatch {
            received_at: Instant::now(),
            measurements: vec![
                Measurement {
                    key: MetricKey {
                        source: SourceId("solar".into()),
                        name: MetricName("power".into()),
                        labels: [("meter".into(), "01".into())].into(),
                    },
                    value: Value::Integer(42),
                    unit: Some("W".into()),
                    timestamp: UNIX_EPOCH,
                };
                samples
            ],
        }
    }

    #[tokio::test]
    async fn stalled_output_does_not_block_others_even_on_close() {
        let (slow, stuck, stats) = channel(1, 4096).unwrap();
        let (fast, mut working, _) = channel(1, 4096).unwrap();
        let outputs = [("slow".to_owned(), slow), ("fast".to_owned(), fast)].into();
        let publish = || {
            super::super::dispatch(
                &outputs,
                ["slow", "fast"]
                    .map(|id| crate::routing::Delivery {
                        output_id: id.into(),
                        batch: batch(2),
                    })
                    .into(),
            )
        };
        for _ in 0..3 {
            publish().unwrap();
            working.recv().await.unwrap().complete();
        }
        assert_eq!(stats.snapshot().dropped_samples, 4);
        drop(stuck);
        assert_eq!(publish(), Err("output closed"));
        working.recv().await.unwrap().complete();
        assert_eq!(stats.snapshot().unsent_samples, 2);
    }

    #[test]
    fn rejects_invalid_limits_and_saturates_drop_counters() {
        assert!(channel(0, 1).is_err());
        assert!(channel(1, 0).is_err());
        assert!(channel(usize::MAX, 1).is_err());
        let (tx, _rx, stats) = channel(1, 1).unwrap();
        stats.lock().dropped_batches = u64::MAX;
        stats.lock().dropped_samples = u64::MAX - 1;
        assert_eq!(tx.try_send(batch(2)), Err(Reject::Oversize));
        assert_eq!(stats.snapshot().dropped_batches, u64::MAX);
        assert_eq!(stats.snapshot().dropped_samples, u64::MAX);
    }

    #[tokio::test]
    async fn keeps_oldest_whole_batches_and_drains_after_last_sender() {
        let (tx, mut rx, stats) = channel(2, usize::MAX).unwrap();
        let other = tx.clone();
        let first = batch(2);
        let second = batch(1);
        tx.try_send(first.clone()).unwrap();
        other.try_send(second.clone()).unwrap();
        drop(tx);
        let pending = rx.recv().await.unwrap();
        assert_eq!(pending.batch(), &first);
        assert_eq!(other.try_send(batch(3)), Err(Reject::Full));
        let snapshot = stats.snapshot();
        assert_eq!(snapshot.queued_samples, 1);
        assert_eq!(snapshot.in_flight_samples, 2);
        pending.complete();
        other.try_send(batch(4)).unwrap();
        drop(other);
        let next = rx.recv().await.unwrap();
        assert_eq!(next.batch(), &second);
        next.complete();
        let last = rx.recv().await.unwrap();
        assert_eq!(last.batch().measurements.len(), 4);
        last.complete();
        assert!(rx.recv().await.is_none());
        assert_eq!(
            stats.snapshot(),
            Snapshot {
                dropped_batches: 1,
                dropped_samples: 3,
                ..Snapshot::default()
            }
        );
    }

    #[tokio::test]
    async fn byte_limit_includes_spare_capacity_and_in_flight_work() {
        let first = batch(1);
        let bytes = charge(&first).unwrap();
        let (tx, mut rx, stats) = channel(3, bytes).unwrap();
        tx.try_send(first).unwrap();
        let pending = rx.recv().await.unwrap();
        assert_eq!(stats.snapshot().pending_bytes, bytes);
        assert_eq!(tx.try_send(batch(1)), Err(Reject::Full));
        drop(pending);
        let mut big = batch(1);
        big.measurements[0]
            .key
            .labels
            .get_mut("meter")
            .unwrap()
            .reserve(bytes);
        assert_eq!(tx.try_send(big), Err(Reject::Oversize));
        let mut spare = batch(1);
        spare.measurements.reserve(4);
        assert_eq!(tx.try_send(spare), Err(Reject::Oversize));
        tx.try_send(batch(1)).unwrap();
        drop(rx);
        assert_eq!(tx.try_send(batch(2)), Err(Reject::Closed));
        assert_eq!(
            stats.snapshot(),
            Snapshot {
                dropped_batches: 3,
                dropped_samples: 3,
                unknown_samples: 1,
                unsent_samples: 1,
                ..Snapshot::default()
            }
        );
    }
}
