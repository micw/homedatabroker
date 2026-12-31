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
        let quadrant = BigDecimal::from(90);
        let one = BigDecimal::from(1);
        let (mut x, mut y, mut total) = (
            BigDecimal::default(),
            BigDecimal::default(),
            BigDecimal::default(),
        );
        for sample in &self.0 {
            // Reduce in decimal. Opposite directions use the same trig values
            // with opposite signs, and cardinals use exactly sin(0), cos(0).
            let mut degrees = sample.value.decimal() % &turn;
            if degrees.is_negative() {
                degrees += &turn;
            }
            let mut quarter = 0;
            while degrees >= quadrant {
                degrees -= &quadrant;
                quarter += 1;
            }
            if degrees > 45 {
                degrees -= &quadrant;
                quarter = (quarter + 1) % 4;
            }
            let angle = degrees
                .to_string()
                .parse::<f64>()
                .map_err(|_| Failure::Arithmetic)?;
            let (sin, cos) = angle.to_radians().sin_cos();
            let (dx, dy) = match quarter {
                0 => (cos, sin),
                1 => (-sin, cos),
                2 => (-cos, -sin),
                _ => (sin, -cos),
            };
            let weight = sample.weight.as_ref().map_or(&one, Value::decimal);
            let component = |v| {
                Value::from_f64(v)
                    .map(|v| weight * v.decimal())
                    .map_err(|_| Failure::Arithmetic)
            };
            x += component(dx)?;
            y += component(dy)?;
            total += weight;
        }
        // Accumulate and compare in decimal, even when individual speeds or
        // their sum cannot be represented in binary64. Equality is unavailable.
        // Reserve 1e-15 of total weight for binary64 unit-vector error.
        // Otherwise rotating an exactly antipodal pair can reintroduce a
        // direction at the inclusive 1e-12 cancellation boundary.
        let limit = &total * BigDecimal::new(1001.into(), 15);
        if &x * &x + &y * &y <= &limit * &limit {
            return Err(Failure::Missing);
        }
        // A common power of ten keeps atan2 inputs in range without dividing
        // or rounding the independent components before cancellation.
        let scale = BigDecimal::new(
            1.into(),
            total.digits() as i64 - total.fractional_digit_count(),
        );
        let scaled = |v: BigDecimal| {
            (v * &scale)
                .to_string()
                .parse::<f64>()
                .map_err(|_| Failure::Arithmetic)
        };
        let degrees = scaled(y)?.atan2(scaled(x)?).to_degrees().rem_euclid(360.0);
        // Rounding near north can produce 360 instead of zero.
        Value::from_f64(if degrees >= 360.0 { 0.0 } else { degrees })
            .map_err(|_| Failure::Arithmetic)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(angle: i64, speed: &str) -> Arc<Sample> {
        Arc::new(Sample {
            at: Instant::now(),
            value: Value::from(angle),
            weight: Some(speed.parse().unwrap()),
        })
    }

    #[test]
    fn speed_scale_does_not_change_direction() {
        for speed in ["1e-310", "1e400", "1e308", "1e-1024", "1e1024"] {
            let pair = Snapshot(vec![sample(0, speed), sample(90, speed)]);
            assert_eq!(
                pair.circular_mean().ok(),
                Some(Value::from(45_i64)),
                "{speed}"
            );
        }
    }

    #[test]
    fn inclusive_cancellation_limit_uses_all_weighted_samples() {
        let threshold = Snapshot(vec![
            sample(0, "1000000000001"),
            sample(180, "999999999999"),
        ]);
        assert!(matches!(threshold.circular_mean(), Err(Failure::Missing)));
        for samples in [
            vec![sample(45, "1000000000001"), sample(225, "999999999999")],
            vec![
                sample(0, "1000000000002"),
                sample(120, "999999999999"),
                sample(240, "999999999999"),
            ],
        ] {
            assert!(matches!(
                Snapshot(samples).circular_mean(),
                Err(Failure::Missing)
            ));
        }
        let above = Snapshot(vec![
            sample(0, "1000000000002"),
            sample(180, "999999999999"),
        ]);
        assert_eq!(above.circular_mean().ok(), Some(Value::from(0_i64)));

        let mut samples = vec![sample(0, "1")];
        samples.resize(4095, sample(180, "1e-17"));
        samples.push(sample(180, "0.99999999999799"));
        assert!(matches!(
            Snapshot(samples).circular_mean(),
            Err(Failure::Missing)
        ));
    }
}
