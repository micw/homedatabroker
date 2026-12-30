//! One replaceable publication per configured topic, plus one worker-owned flight.
//! TTL starts at monotonic acquisition, not enqueue. At or after the deadline a
//! pending value expires on admission, replacement, sweep or take. A flight is
//! no longer replaceable: its worker owns the deadline and transmission outcome.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::Instant;

use crate::measurement::MeasurementBatch;
use crate::runtime::queue::{Reject, Snapshot};

pub(crate) struct Sender {
    topics: HashMap<String, usize>,
    ttl: Duration,
    wake: mpsc::Sender<()>,
    stats: Stats,
}

pub(crate) struct Receiver {
    next: usize,
    wake: mpsc::Receiver<()>,
    stats: Stats,
}

#[derive(Clone)]
pub(crate) struct Stats(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    slots: Vec<Option<Pending>>,
    flight: Option<Charge>,
    counts: Snapshot,
}

struct Charge {
    admitted: Instant,
    bytes: usize,
}

struct Pending {
    topic: String,
    payload: String,
    deadline: Instant,
    charge: Charge,
}

pub(crate) fn channel(
    topics: impl IntoIterator<Item = String>,
    ttl: Duration,
) -> (Sender, Receiver, Stats) {
    let mut indices = HashMap::new();
    for topic in topics {
        let next = indices.len();
        indices.entry(topic).or_insert(next);
    }
    let mut state = State::default();
    state.slots.resize_with(indices.len(), || None);
    let stats = Stats(Arc::new(Mutex::new(state)));
    // Only a hint to rescan. A burst needs no more space than a single update.
    let (tx, rx) = mpsc::channel(1);
    let sender = Sender {
        topics: indices,
        ttl,
        wake: tx,
        stats: stats.clone(),
    };
    let receiver = Receiver {
        next: 0,
        wake: rx,
        stats: stats.clone(),
    };
    (sender, receiver, stats)
}

impl Stats {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(crate) fn connected(&self, connected: bool) {
        self.lock().counts.mqtt_connected = connected;
    }

    pub(crate) fn telemetry(&self) -> (Snapshot, Duration) {
        let state = self.lock();
        let mut counts = state.counts;
        let now = Instant::now();
        let mut oldest = now;
        for pending in state.slots.iter().flatten() {
            counts.queued_samples += 1;
            counts.pending_bytes += pending.charge.bytes;
            oldest = oldest.min(pending.charge.admitted);
        }
        // Each topic is an independent single-sample publication.
        counts.queued_batches = counts.queued_samples;
        if let Some(charge) = &state.flight {
            counts.in_flight_batches = 1;
            counts.in_flight_samples = 1;
            counts.pending_bytes += charge.bytes;
            oldest = oldest.min(charge.admitted);
        }
        (counts, now - oldest)
    }
}

fn increment(counter: &mut u64) {
    *counter = counter.saturating_add(1);
}

impl State {
    fn clear(&mut self, index: usize, now: Instant) {
        if let Some(old) = self.slots[index].take() {
            if old.deadline <= now {
                increment(&mut self.counts.expired_samples);
            } else {
                increment(&mut self.counts.superseded_samples);
            }
        }
    }

    fn expire(&mut self, now: Instant) {
        for slot in &mut self.slots {
            if slot.take_if(|pending| pending.deadline <= now).is_some() {
                increment(&mut self.counts.expired_samples);
            }
        }
    }
}

impl Sender {
    pub(crate) fn try_send(&self, batch: MeasurementBatch) -> Result<(), Reject> {
        let deadline = Instant::from_std(batch.received_at).checked_add(self.ttl);
        let mut state = self.stats.lock();
        if self.wake.is_closed() {
            return Err(Reject::Closed);
        }
        let now = Instant::now();
        for sample in batch.measurements {
            let topic = sample.key.name.0;
            let Some(&index) = self.topics.get(&topic) else {
                increment(&mut state.counts.invalid_samples);
                continue;
            };
            state.clear(index, now);
            let Some(deadline) = deadline.filter(|&at| at > now) else {
                increment(&mut state.counts.expired_samples);
                continue;
            };
            let payload = sample.value.to_string();
            // Live publication storage only; not allocator or static plan overhead.
            let bytes = size_of::<Pending>() + topic.capacity() + payload.capacity();
            state.slots[index] = Some(Pending {
                topic,
                payload,
                deadline,
                charge: Charge {
                    admitted: now,
                    bytes,
                },
            });
        }
        drop(state);
        let _ = self.wake.try_send(());
        Ok(())
    }

    pub(crate) fn clear(&self, topic: &str) {
        if let Some(&index) = self.topics.get(topic) {
            self.stats.lock().clear(index, Instant::now());
        }
    }
}

impl Receiver {
    pub(crate) async fn changed(&mut self) -> bool {
        self.wake.recv().await.is_some()
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.wake.is_closed()
    }

    pub(crate) fn expire(&mut self) {
        self.stats.lock().expire(Instant::now());
    }

    pub(crate) fn take(&mut self) -> Option<Flight> {
        let mut state = self.stats.lock();
        if state.flight.is_some() {
            return None;
        }
        let len = state.slots.len();
        for _ in 0..len {
            let index = self.next;
            self.next = (self.next + 1) % len;
            if let Some(pending) = state.slots[index].take() {
                if pending.deadline <= Instant::now() {
                    increment(&mut state.counts.expired_samples);
                    continue;
                }
                state.flight = Some(pending.charge);
                return Some(Flight {
                    topic: pending.topic,
                    payload: pending.payload,
                    deadline: pending.deadline,
                    stats: self.stats.clone(),
                    outcome: Outcome::Unsent,
                });
            }
        }
        None
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.wake.close();
        let mut state = self.stats.lock();
        state.counts.mqtt_connected = false;
        state.expire(Instant::now());
        let unsent = state.slots.iter_mut().filter_map(Option::take).count();
        state.counts.unsent_samples = state.counts.unsent_samples.saturating_add(unsent as u64);
    }
}

pub(crate) struct Flight {
    pub(crate) topic: String,
    pub(crate) payload: String,
    pub(crate) deadline: Instant,
    stats: Stats,
    outcome: Outcome,
}

enum Outcome {
    Unsent,
    Unknown,
    Accepted,
}

impl Flight {
    pub(crate) fn attempted(&mut self) {
        self.outcome = Outcome::Unknown;
        increment(&mut self.stats.lock().counts.attempts);
    }

    pub(crate) fn complete(mut self) {
        self.outcome = Outcome::Accepted;
    }
}

impl Drop for Flight {
    fn drop(&mut self) {
        let mut state = self.stats.lock();
        state.flight = None;
        increment(match self.outcome {
            Outcome::Unsent => &mut state.counts.unsent_samples,
            Outcome::Unknown => &mut state.counts.unknown_samples,
            Outcome::Accepted => &mut state.counts.accepted_samples,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::measurement::{Measurement, MetricKey, MetricName, SourceId};
    use std::time::UNIX_EPOCH;
    use tokio::time::advance;

    const TTL: Duration = Duration::from_secs(10);

    fn batch(samples: &[(&str, &str)]) -> MeasurementBatch {
        MeasurementBatch {
            received_at: Instant::now().into_std(),
            measurements: samples
                .iter()
                .map(|&(topic, value)| Measurement {
                    key: MetricKey {
                        source: SourceId("test".into()),
                        name: MetricName(topic.into()),
                        labels: [("meter".into(), "01".into())].into(),
                    },
                    value: value.parse().unwrap(),
                    unit: Some("W".into()),
                    timestamp: UNIX_EPOCH,
                })
                .collect(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_updates_share_one_slot_and_one_wake_even_after_close() {
        let (tx, mut rx, stats) = channel(["a".into()], TTL);
        tx.try_send(batch(&[("a", "1"), ("other", "9"), ("a", "2")]))
            .unwrap();
        tx.try_send(batch(&[("a", "-9007199254740993.0100")]))
            .unwrap();
        drop(tx);
        assert!(rx.is_closed());
        assert!(rx.changed().await);
        assert!(!rx.changed().await);
        let (counts, _) = stats.telemetry();
        assert_eq!((counts.queued_batches, counts.queued_samples), (1, 1));
        assert_eq!(counts.superseded_samples, 2);
        assert_eq!(counts.invalid_samples, 1);
        let mut flight = rx.take().unwrap();
        assert_eq!(flight.topic, "a");
        assert_eq!(flight.payload, "-9007199254740993.0100");
        flight.attempted();
        flight.complete();
        assert!(rx.take().is_none());
        assert_eq!(stats.telemetry().0.accepted_samples, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn hot_topic_cannot_starve_siblings_or_lose_replacement_on_completion() {
        let (tx, mut rx, stats) = channel(["a".into(), "b".into(), "c".into()], TTL);
        tx.try_send(batch(&[("a", "1")])).unwrap();
        let mut first = rx.take().unwrap();
        first.attempted();
        let bytes = stats.telemetry().0.pending_bytes;
        assert!(bytes > 0);
        advance(Duration::from_secs(2)).await;
        tx.try_send(batch(&[("c", "3"), ("a", "4"), ("b", "2")]))
            .unwrap();
        assert!(rx.take().is_none());
        let (counts, age) = stats.telemetry();
        assert_eq!(age, Duration::from_secs(2));
        assert_eq!((counts.in_flight_batches, counts.in_flight_samples), (1, 1));
        assert_eq!(counts.queued_samples, 3);
        assert!(counts.pending_bytes > bytes);
        first.complete();
        assert_eq!(stats.telemetry().1, Duration::ZERO);
        for (topic, value) in [("b", "2"), ("c", "3"), ("a", "4")] {
            let mut next = rx.take().unwrap();
            assert_eq!(next.topic, topic);
            assert_eq!(next.payload, value);
            next.attempted();
            next.complete();
        }
        assert_eq!(
            stats.telemetry().0,
            Snapshot {
                attempts: 4,
                accepted_samples: 4,
                ..Snapshot::default()
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn acquisition_deadline_is_exclusive_on_admission_sweep_and_take() {
        let (tx, mut rx, stats) = channel(["a".into(), "b".into()], TTL);
        let start = Instant::now();
        let old = batch(&[("a", "1"), ("b", "2")]);
        advance(Duration::from_secs(9)).await;
        tx.try_send(old.clone()).unwrap();
        rx.expire();
        let mut first = rx.take().unwrap();
        assert_eq!(first.deadline, start + TTL);
        first.attempted();
        advance(Duration::from_secs(1)).await;
        rx.expire();
        assert_eq!(stats.telemetry().0.expired_samples, 1);
        drop(first);
        tx.try_send(old).unwrap();
        assert_eq!(stats.telemetry().0.expired_samples, 3);
        tx.try_send(batch(&[("a", "3")])).unwrap();
        advance(TTL).await;
        assert!(rx.take().is_none());
        assert_eq!(
            stats.telemetry(),
            (
                Snapshot {
                    attempts: 1,
                    unknown_samples: 1,
                    expired_samples: 4,
                    ..Snapshot::default()
                },
                Duration::ZERO
            )
        );
    }

    #[tokio::test(start_paused = true)]
    async fn invalidation_replaces_only_pending_work() {
        let (tx, mut rx, stats) = channel(["a".into(), "b".into()], TTL);
        tx.try_send(batch(&[("a", "1")])).unwrap();
        let mut first = rx.take().unwrap();
        first.attempted();
        tx.try_send(batch(&[("a", "2"), ("b", "3")])).unwrap();
        tx.clear("a");
        tx.clear("a");
        tx.clear("unknown");
        first.complete();
        let mut other = rx.take().unwrap();
        assert_eq!(other.topic, "b");
        other.attempted();
        other.complete();
        assert!(rx.take().is_none());
        assert_eq!(stats.telemetry().0.superseded_samples, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn closure_between_expiry_sweeps_only_counts_fresh_work_as_unsent() {
        let (tx, rx, stats) = channel(["old".into(), "fresh".into()], TTL);
        tx.try_send(batch(&[("old", "1")])).unwrap();
        advance(TTL).await;
        tx.try_send(batch(&[("fresh", "2")])).unwrap();
        drop(tx);
        drop(rx);
        let s = stats.telemetry().0;
        assert_eq!(
            (s.expired_samples, s.unsent_samples, s.pending_bytes),
            (1, 1, 0)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancellation_separates_unsent_and_uncertain_without_retries() {
        let (tx, mut rx, stats) = channel(["a".into()], TTL);
        stats.connected(true);
        assert!(stats.telemetry().0.mqtt_connected);
        tx.try_send(batch(&[("a", "1")])).unwrap();
        drop(rx.take().unwrap());
        tx.try_send(batch(&[("a", "2")])).unwrap();
        let mut flight = rx.take().unwrap();
        flight.attempted();
        tx.try_send(batch(&[("a", "3")])).unwrap();
        drop(rx);
        assert_eq!(tx.try_send(batch(&[("a", "4")])), Err(Reject::Closed));
        drop(flight);
        assert_eq!(
            stats.telemetry(),
            (
                Snapshot {
                    attempts: 1,
                    unknown_samples: 1,
                    unsent_samples: 2,
                    ..Snapshot::default()
                },
                Duration::ZERO
            )
        );
    }
}
