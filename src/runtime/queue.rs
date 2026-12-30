//! Per-output FIFO. The budget follows each batch through dequeue and retries.

use std::collections::{BTreeMap, btree_map::Entry};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::{Semaphore, mpsc};
use tokio::time::Instant;

use crate::measurement::{Measurement, MeasurementBatch, Value};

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
    pub invalid_samples: u64,
    pub superseded_samples: u64,
    pub expired_samples: u64,
    pub mqtt_connected: bool,
    /// Valid lines rejected locally because the encoded delivery exceeds the body limit.
    pub oversize_samples: u64,
    pub accepted_samples: u64,
    pub rejected_samples: u64,
    pub attempts: u64,
    pub retries: u64,
    pub unsent_samples: u64,
    pub unknown_samples: u64,
}

const SUMMARY_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Default)]
struct Losses {
    sequence: u64,
    last_report: Option<Instant>,
    batches: u64,
    samples: u64,
    oversize: u64,
}

#[derive(Default)]
struct State {
    counts: Snapshot,
    losses: Losses,
    // One count per held permit; admissions can tie and settle out of order.
    admissions: BTreeMap<Instant, usize>,
}

impl State {
    fn dropped(&mut self, now: Instant, samples: usize, reason: Reject) -> Option<Losses> {
        self.counts.dropped_batches = self.counts.dropped_batches.saturating_add(1);
        self.counts.dropped_samples = self.counts.dropped_samples.saturating_add(samples as u64);
        let losses = &mut self.losses;
        losses.batches = losses.batches.saturating_add(1);
        losses.samples = losses.samples.saturating_add(samples as u64);
        if reason == Reject::Oversize {
            losses.oversize = losses.oversize.saturating_add(1);
        }
        if losses
            .last_report
            .is_some_and(|last| now.duration_since(last) < SUMMARY_INTERVAL)
        {
            return None;
        }
        losses.sequence = losses.sequence.saturating_add(1);
        losses.last_report = Some(now);
        Some(*losses)
    }

    fn recovered(&mut self) -> Option<Losses> {
        if self.losses.batches == 0 {
            return None;
        }
        let mut recovery = std::mem::take(&mut self.losses);
        recovery.sequence = recovery.sequence.saturating_add(1);
        self.losses.sequence = recovery.sequence;
        Some(recovery)
    }
}

#[derive(Clone)]
pub struct Stats(Arc<Mutex<State>>);

impl Stats {
    // Only queue accounting under this lock, never channel operations or awaits.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// During concurrent receiver teardown a reserved delivery can still be
    /// settling. Final accounting is valid after joining *all* senders and workers.
    pub fn snapshot(&self) -> Snapshot {
        self.lock().counts
    }

    /// Sample counters and the oldest queued or in-flight admission together.
    pub(crate) fn telemetry(&self) -> (Snapshot, Duration) {
        let state = self.lock();
        let age = state
            .admissions
            .first_key_value()
            .map_or(Duration::ZERO, |(at, _)| at.elapsed());
        (state.counts, age)
    }
}

#[derive(Clone)]
pub struct Sender {
    tx: mpsc::Sender<Pending>,
    stats: Stats,
    max_bytes: usize,
    id: Option<Arc<str>>,
}

pub struct Receiver {
    rx: mpsc::Receiver<Pending>,
    stats: Stats,
    max_bytes: usize,
}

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
        id: None,
        stats: stats.clone(),
        max_bytes,
    };
    let receiver = Receiver {
        rx,
        stats: stats.clone(),
        max_bytes,
    };
    Ok((sender, receiver, stats))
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
            .checked_add(Value::HEAP_BUDGET)?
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
    pub fn with_id(mut self, id: &str) -> Self {
        self.id = Some(id.chars().take(128).collect::<String>().into());
        self
    }

    fn report(&self, event: &str, losses: Losses) {
        if let Some(id) = &self.id {
            crate::runtime::notice(format!(
                "output {}: {event} sequence={} dropped_batches={} dropped_samples={} full={} oversize={}",
                id.escape_debug(),
                losses.sequence,
                losses.batches,
                losses.samples,
                losses.batches - losses.oversize,
                losses.oversize
            ));
        }
    }

    pub fn try_send(&self, batch: MeasurementBatch) -> Result<(), Reject> {
        let samples = batch.measurements.len();
        let bytes = charge(&batch).filter(|&n| n <= self.max_bytes);
        // Reserve first so the final send is infallible. Even with a free
        // channel slot, dequeued work may still occupy the delivery budget.
        let slot = self.tx.try_reserve();
        if matches!(slot, Err(mpsc::error::TrySendError::Closed(_))) {
            return Err(Reject::Closed);
        }
        let max_batches = self.tx.max_capacity();
        let mut state = self.stats.lock();
        let enqueued_at = Instant::now();
        let counts = &mut state.counts;
        let fits = counts.queued_batches + counts.in_flight_batches < max_batches
            && bytes.is_some_and(|n| n <= self.max_bytes - counts.pending_bytes);
        let (slot, bytes) = match (slot, bytes, fits) {
            (Ok(slot), Some(bytes), true) => (slot, bytes),
            (slot, bytes, _) => {
                let reason = if bytes.is_some() {
                    Reject::Full
                } else {
                    Reject::Oversize
                };
                let report = state.dropped(enqueued_at, samples, reason);
                drop(state);
                drop(slot);
                if let Some(losses) = report {
                    self.report("ERROR queue drop", losses);
                }
                return Err(reason);
            }
        };
        // Both gauge sums are bounded by charged bytes (even empty batches cost space).
        counts.queued_batches += 1;
        counts.queued_samples += samples;
        counts.pending_bytes += bytes;
        *state.admissions.entry(enqueued_at).or_default() += 1;
        let recovery = state.recovered();
        drop(state);

        let permit = Permit {
            stats: self.stats.clone(),
            enqueued_at,
            samples,
            bytes,
            in_flight: false,
            outcome: Outcome::Unsent,
        };
        slot.send(Pending { batch, permit });
        if let Some(losses) = recovery {
            self.report("queue recovered", losses);
        }
        Ok(())
    }
}

impl Receiver {
    pub async fn recv(&mut self) -> Option<Pending> {
        self.rx.recv().await.map(Pending::dequeued)
    }

    pub fn try_recv(&mut self) -> Result<Pending, mpsc::error::TryRecvError> {
        self.rx.try_recv().map(Pending::dequeued)
    }

    pub fn snapshot(&self) -> Snapshot {
        self.stats.snapshot()
    }

    pub fn is_full(&self) -> bool {
        let counts = self.snapshot();
        counts.queued_batches + counts.in_flight_batches >= self.rx.max_capacity()
            || self.max_bytes - counts.pending_bytes < size_of::<MeasurementBatch>()
    }

    /// One attempt per request, independent of how many deliveries it includes.
    pub fn record_attempt(&self, retry: bool) {
        let counts = &mut self.stats.lock().counts;
        counts.attempts = counts.attempts.saturating_add(1);
        if retry {
            counts.retries = counts.retries.saturating_add(1);
        }
    }
}

pub struct Pending {
    batch: MeasurementBatch,
    // Declared last to release capacity only after the payload is dropped.
    permit: Permit,
}

impl Pending {
    fn dequeued(mut self) -> Self {
        let permit = &mut self.permit;
        {
            let counts = &mut permit.stats.lock().counts;
            counts.queued_batches -= 1;
            counts.queued_samples -= permit.samples;
            counts.in_flight_batches += 1;
            counts.in_flight_samples += permit.samples;
        }
        permit.in_flight = true;
        self
    }

    pub fn batch(&self) -> &MeasurementBatch {
        &self.batch
    }

    pub fn enqueued_at(&self) -> Instant {
        self.permit.enqueued_at
    }

    /// Settle invalid siblings without releasing storage still owned by the batch.
    pub fn discard_invalid(&mut self, count: usize) {
        let permit = &mut self.permit;
        let count = count.min(permit.samples);
        let counts = &mut permit.stats.lock().counts;
        permit.samples -= count;
        counts.in_flight_samples -= count;
        counts.invalid_samples = counts.invalid_samples.saturating_add(count as u64);
    }

    pub fn mark_attempted(&mut self) {
        self.permit.outcome = Outcome::Unknown;
    }

    /// Only when no attempt, including any earlier retry, could have transmitted.
    pub fn mark_unsent(&mut self) {
        self.permit.outcome = Outcome::Unsent;
    }

    pub fn mark_rejected(&mut self) {
        self.permit.outcome = Outcome::Rejected;
    }

    pub fn reject(mut self) {
        self.mark_rejected();
    }

    pub fn reject_oversize(mut self) {
        self.permit.outcome = Outcome::Oversize;
    }

    pub fn complete(mut self) {
        self.permit.outcome = Outcome::Accepted;
    }
}

enum Outcome {
    Oversize,
    Unsent,
    Unknown,
    Accepted,
    Rejected,
}

struct Permit {
    stats: Stats,
    enqueued_at: Instant,
    samples: usize,
    bytes: usize,
    in_flight: bool,
    outcome: Outcome,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self.stats.lock();
        if let Entry::Occupied(mut entry) = state.admissions.entry(self.enqueued_at) {
            *entry.get_mut() -= 1;
            if *entry.get() == 0 {
                entry.remove();
            }
        }
        let counts = &mut state.counts;
        counts.pending_bytes -= self.bytes;
        if self.in_flight {
            counts.in_flight_batches -= 1;
            counts.in_flight_samples -= self.samples;
        } else {
            counts.queued_batches -= 1;
            counts.queued_samples -= self.samples;
        }
        let counter = match self.outcome {
            Outcome::Oversize => &mut counts.oversize_samples,
            Outcome::Unsent => &mut counts.unsent_samples,
            Outcome::Unknown => &mut counts.unknown_samples,
            Outcome::Accepted => &mut counts.accepted_samples,
            Outcome::Rejected => &mut counts.rejected_samples,
        };
        *counter = counter.saturating_add(self.samples as u64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::measurement::{MetricKey, MetricName, SourceId};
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
                    value: Value::from(42_i64),
                    unit: Some("W".into()),
                    timestamp: UNIX_EPOCH,
                };
                samples
            ],
        }
    }

    #[test]
    fn queue_charges_coefficient_storage_per_live_sample() {
        let mut data = batch(2);
        data.measurements[0].value = "9".repeat(256).parse().unwrap();
        let bytes = charge(&data).unwrap();
        let min =
            size_of::<MeasurementBatch>() + 2 * (size_of::<Measurement>() + Value::HEAP_BUDGET);
        assert!(bytes >= min);
        let (sender, _rx, stats) = channel(1, bytes - 1).unwrap();
        assert_eq!(sender.try_send(data), Err(Reject::Oversize));
        assert_eq!(stats.snapshot().pending_bytes, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn residence_and_pressure_follow_work_through_dequeue() {
        let first = batch(2);
        let bytes = charge(&first).unwrap();
        let (tx, mut rx, stats) = channel(2, bytes).unwrap();
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        tokio::time::advance(Duration::from_secs(10)).await;
        let admitted = tokio::time::Instant::now();
        tx.try_send(first).unwrap();
        assert!(rx.is_full());
        tokio::time::advance(Duration::from_secs(5)).await;
        let mut pending = rx.try_recv().unwrap();
        assert_eq!(pending.enqueued_at(), admitted);
        pending.discard_invalid(1);
        assert_eq!(rx.snapshot().pending_bytes, bytes);
        assert_eq!(rx.snapshot().in_flight_samples, 1);
        assert!(rx.is_full());
        drop(pending);
        assert!(!rx.is_full());
        drop(tx);
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));
        assert_eq!(
            stats.snapshot(),
            Snapshot {
                invalid_samples: 1,
                unsent_samples: 1,
                ..Snapshot::default()
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn oldest_admission_survives_retry_and_out_of_order_settlement() {
        let (tx, mut rx, stats) = channel(3, usize::MAX).unwrap();
        tx.try_send(batch(1)).unwrap();
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(
            stats.telemetry(),
            (stats.snapshot(), Duration::from_secs(2))
        );
        let mut first = rx.try_recv().unwrap();
        rx.record_attempt(false);
        first.mark_attempted();
        tx.try_send(batch(1)).unwrap();
        let middle = rx.try_recv().unwrap();
        tokio::time::advance(Duration::from_secs(3)).await;
        tx.try_send(batch(1)).unwrap();
        let lookahead = rx.try_recv().unwrap();
        middle.reject_oversize();
        rx.record_attempt(true);
        first.mark_attempted();
        tokio::time::advance(Duration::from_secs(1)).await;
        let (counts, age) = stats.telemetry();
        assert_eq!(counts, stats.snapshot());
        assert_eq!(counts.retries, 1);
        assert_eq!(age, Duration::from_secs(6));
        first.complete();
        assert_eq!(stats.telemetry().1, Duration::from_secs(1));
        drop(lookahead);
        assert_eq!(stats.telemetry().1, Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn simultaneous_admissions_age_until_the_last_permit_drops() {
        let (tx, mut rx, stats) = channel(2, usize::MAX).unwrap();
        tx.try_send(batch(1)).unwrap();
        tx.try_send(batch(1)).unwrap();
        tokio::time::advance(Duration::from_millis(250)).await;
        assert_eq!(tx.try_send(batch(1)), Err(Reject::Full));
        rx.try_recv().unwrap().complete();
        let mut invalid = rx.try_recv().unwrap();
        invalid.discard_invalid(1);
        let (counts, age) = stats.telemetry();
        assert_eq!(counts.in_flight_samples, 0);
        assert_eq!(counts.invalid_samples, 1);
        assert_eq!(age, Duration::from_millis(250));
        drop(invalid);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(stats.telemetry().1, Duration::ZERO);
    }

    #[test]
    fn counts_attempts_per_request_and_settles_valid_samples_once() {
        let (tx, mut rx, stats) = channel(2, usize::MAX).unwrap();
        tx.try_send(batch(3)).unwrap();
        tx.try_send(batch(1)).unwrap();
        let mut first = rx.try_recv().unwrap();
        let mut second = rx.try_recv().unwrap();
        assert!(rx.is_full());
        first.discard_invalid(1);
        for retry in [false, true] {
            rx.record_attempt(retry);
            first.mark_attempted();
            second.mark_attempted();
        }
        first.complete();
        second.complete();
        assert!(!rx.is_full());
        tx.try_send(batch(4)).unwrap();
        let mut large = rx.try_recv().unwrap();
        large.discard_invalid(1);
        large.reject_oversize();
        assert_eq!(
            stats.snapshot(),
            Snapshot {
                invalid_samples: 2,
                oversize_samples: 3,
                accepted_samples: 3,
                attempts: 2,
                retries: 1,
                ..Snapshot::default()
            }
        );
    }

    #[test]
    fn cancellation_distinguishes_collection_connect_send_and_rejected_backoff() {
        let (tx, mut rx, stats) = channel(1, usize::MAX).unwrap();
        let mut next = |samples| {
            tx.try_send(batch(samples)).unwrap();
            rx.try_recv().unwrap()
        };
        drop(next(1));
        let mut connect = next(2);
        connect.mark_attempted();
        connect.mark_unsent();
        drop(connect);
        let mut sending = next(3);
        sending.mark_attempted();
        drop(sending);
        let mut backoff = next(4);
        backoff.mark_attempted();
        backoff.mark_rejected();
        drop(backoff);
        let mut terminal = next(5);
        terminal.mark_attempted();
        terminal.reject();
        assert_eq!(
            stats.snapshot(),
            Snapshot {
                unsent_samples: 3,
                unknown_samples: 3,
                rejected_samples: 9,
                ..Snapshot::default()
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn reports_first_drop_periodic_totals_and_one_recovery_per_episode() {
        let mut state = State::default();
        let now = tokio::time::Instant::now();
        let first = state.dropped(now, 2, Reject::Full).unwrap();
        assert_eq!((first.batches, first.samples, first.oversize), (1, 2, 0));
        for _ in 0..100 {
            assert!(state.dropped(now, 3, Reject::Oversize).is_none());
        }
        tokio::time::advance(SUMMARY_INTERVAL).await;
        let now = tokio::time::Instant::now();
        let summary = state.dropped(now, 1, Reject::Full).unwrap();
        assert_eq!(
            (summary.batches, summary.samples, summary.oversize),
            (102, 303, 100)
        );
        assert!(state.dropped(now, 1, Reject::Full).is_none());
        let recovered = state.recovered().unwrap();
        assert_eq!(
            (recovered.batches, recovered.samples, recovered.oversize),
            (103, 304, 100)
        );
        assert!(first.sequence < summary.sequence && summary.sequence < recovered.sequence);
        assert!(state.recovered().is_none());
        assert_eq!(state.dropped(now, 1, Reject::Oversize).unwrap().batches, 1);
        assert_eq!(state.counts.dropped_batches, 104);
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
        stats.lock().counts.dropped_batches = u64::MAX;
        stats.lock().counts.dropped_samples = u64::MAX - 1;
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
                accepted_samples: 7,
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
        let mut pending = rx.recv().await.unwrap();
        pending.mark_attempted();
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
