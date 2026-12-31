use super::{Failure, MeasurementBatch, MetricKey, Value, config::Statistic};
use bigdecimal::{BigDecimal, Signed};
use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

pub(super) const MAX_WINDOWS: usize = 16;
const MAX_SAMPLES: usize = 4096;

struct Sample {
    at: Instant,
    value: Value,
    weight: Option<Value>,
}

pub(super) struct Window {
    input: MetricKey,
    weight: Option<MetricKey>,
    span: Duration,
    samples: VecDeque<Arc<Sample>>,
    dropped: Option<Instant>,
}

pub(super) struct Snapshot(Vec<Arc<Sample>>);

impl Window {
    pub(super) fn new(input: MetricKey, weight: Option<MetricKey>, span: Duration) -> Self {
        Self {
            input,
            weight,
            span,
            samples: VecDeque::new(),
            dropped: None,
        }
    }

    pub(super) fn observe(&mut self, batch: &MeasurementBatch) {
        let at = batch.received_at;
        let mut weights = batch
            .measurements
            .iter()
            .filter(|m| Some(&m.key) == self.weight.as_ref());
        for m in batch.measurements.iter().filter(|m| m.key == self.input) {
            // Pair by occurrence within this acquisition, never with cached speed.
            let weight = if self.weight.is_some() {
                let Some(speed) = weights.next() else { break };
                if !speed.value.decimal().is_positive() {
                    continue;
                }
                Some(speed.value.clone())
            } else {
                None
            };
            if self.samples.len() == MAX_SAMPLES
                && let Some(lost) = self.samples.pop_front()
            {
                // Keep the newest observations but withhold results until no
                // dropped observation could still affect the answer.
                self.dropped = self.dropped.max(Some(lost.at));
            }
            self.samples.push_back(Arc::new(Sample {
                at,
                value: m.value.clone(),
                weight,
            }));
        }
    }

    pub(super) fn snapshot(&mut self, now: Instant) -> Result<Snapshot, Failure> {
        let current = |at| now.saturating_duration_since(at) <= self.span;
        self.samples.retain(|s| current(s.at));
        if self.dropped.is_some_and(current) {
            return Err(Failure::Arithmetic);
        }
        self.dropped = None;
        Ok(Snapshot(self.samples.iter().cloned().collect()))
    }
}

impl Snapshot {
    pub(super) fn evaluate(
        &self,
        statistic: Statistic,
        now: Instant,
        ttl: Option<Duration>,
    ) -> Result<Value, Failure> {
        if !self
            .0
            .iter()
            .any(|s| ttl.is_none_or(|t| now.saturating_duration_since(s.at) <= t))
        {
            return Err(Failure::Missing);
        }
        let values = self.0.iter().map(|s| &s.value);
        let compare = |a: &&Value, b: &&Value| a.decimal().cmp(b.decimal());
        match statistic {
            Statistic::Min => values.min_by(compare).cloned().ok_or(Failure::Missing),
            Statistic::Max => values.max_by(compare).cloned().ok_or(Failure::Missing),
            Statistic::Avg => Value::checked_mean(values).ok_or(Failure::Arithmetic),
            Statistic::CircularMean => self.circular_mean(),
        }
    }

    fn circular_mean(&self) -> Result<Value, Failure> {
        let turn = BigDecimal::from(360);
        let (mut x, mut y, mut total) = (0.0, 0.0, 0.0);
        for sample in &self.0 {
            // Reduce before conversion: a large whole-turn offset must not
            // swallow the direction in the low decimal digits.
            let degrees = (sample.value.decimal() % &turn)
                .to_string()
                .parse::<f64>()
                .map_err(|_| Failure::Arithmetic)?;
            let weight = match &sample.weight {
                Some(speed) => speed
                    .to_string()
                    .parse::<f64>()
                    .ok()
                    .filter(|w| w.is_normal())
                    .ok_or(Failure::Arithmetic)?,
                None => 1.0,
            };
            let (sin, cos) = degrees.to_radians().sin_cos();
            x += weight * cos;
            y += weight * sin;
            total += weight;
        }
        if !total.is_finite() {
            return Err(Failure::Arithmetic);
        }
        if x.hypot(y) <= total * 1e-12 {
            return Err(Failure::Missing);
        }
        let degrees = y.atan2(x).to_degrees().rem_euclid(360.0);
        // Rounding near north can produce 360 instead of zero.
        Value::from_f64(if degrees >= 360.0 { 0.0 } else { degrees })
            .map_err(|_| Failure::Arithmetic)
    }
}
