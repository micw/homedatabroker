//! Synthetic measurements for the dummy test source. The runtime owns the timer.

use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::measurement::{Measurement, MeasurementBatch, MetricKey, MetricName, SourceId, Value};
use crate::{Component, Dummy};

pub(crate) struct Generator {
    source: Component<Dummy>,
    first: i128,
    step: i128,
    state: u64,
}

impl Generator {
    pub(crate) fn new(source: Component<Dummy>) -> Result<Self, &'static str> {
        let (first, step) = schedule(&source.config.cron).ok_or(
            "unsupported dummy cron: expected *, */1 through */60 or 0 through 59 followed by * * * * *",
        )?;
        for metric in &source.config.metrics {
            let width = metric.max_value - metric.min_value;
            if !width.is_finite() || width <= 0.0 {
                return Err("dummy maxValue minus minValue must be finite and positive");
            }
        }
        Ok(Self {
            source,
            first,
            step,
            state: 1,
        })
    }

    pub(crate) fn delay(&self, now: SystemTime) -> Duration {
        const SECOND: i128 = 1_000_000_000;
        let nanos = match now.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(e) => -(e.duration().as_nanos() as i128),
        };
        // Steps restart at the minute boundary, even when the step doesn't divide 60.
        let elapsed = (nanos - self.first * SECOND).rem_euclid(60 * SECOND);
        let next = ((elapsed / SECOND / self.step + 1) * self.step).min(60);
        Duration::from_nanos((next * SECOND - elapsed) as u64)
    }

    pub(crate) fn sample(
        &mut self,
        timestamp: SystemTime,
        received_at: Instant,
    ) -> Result<MeasurementBatch, &'static str> {
        let mut measurements = Vec::with_capacity(self.source.config.metrics.len());
        for metric in &self.source.config.metrics {
            // Deterministic xorshift64 for test data only. Use 53 bits for a fraction below one.
            self.state ^= self.state << 13;
            self.state ^= self.state >> 7;
            self.state ^= self.state << 17;
            let fraction = (self.state >> 11) as f64 / (1_u64 << 53) as f64;
            let value = metric.min_value + fraction * (metric.max_value - metric.min_value);
            measurements.push(Measurement {
                key: MetricKey {
                    source: SourceId(self.source.id.clone()),
                    name: MetricName(metric.id.clone()),
                    labels: Default::default(),
                },
                // Rounding can otherwise produce the excluded upper endpoint.
                value: Value::from_f64(value.min(metric.max_value.next_down()))?,
                unit: metric.unit.clone(),
                timestamp,
            });
        }
        Ok(MeasurementBatch {
            received_at,
            measurements,
        })
    }
}

// A fixed second is a once-per-minute schedule with an offset.
fn schedule(cron: &str) -> Option<(i128, i128)> {
    let mut fields = cron.split_ascii_whitespace();
    let seconds = fields.next()?;
    if !fields.eq(["*"; 5]) {
        return None;
    }
    if seconds == "*" {
        return Some((0, 1));
    }
    let step = seconds.strip_prefix("*/");
    let digits = step.unwrap_or(seconds);
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match (step, digits.parse().ok()?) {
        (Some(_), n @ 1..=60) => Some((0, n)),
        (None, n @ 0..=59) => Some((n, 60)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DummyMetric;

    fn source(cron: &str, min_value: f64, max_value: f64) -> Component<Dummy> {
        Component {
            id: "test".into(),
            config: Dummy {
                cron: cron.into(),
                metrics: vec![DummyMetric {
                    id: "a.b".into(),
                    unit: Some("W".into()),
                    min_value,
                    max_value,
                }],
            },
        }
    }

    #[test]
    fn delay_targets_the_strictly_next_wall_second() {
        for (seconds, now_ms, delay_ms) in [
            ("*", 500, 500),
            ("*/7", 56_000, 4_000),
            ("*/7", 60_000, 7_000),
            ("59", 59_000, 60_000),
            ("0", 59_999, 1),
        ] {
            let generator =
                Generator::new(source(&format!("{seconds} * * * * *"), 0.0, 1.0)).unwrap();
            assert_eq!(
                generator.delay(UNIX_EPOCH + Duration::from_millis(now_ms)),
                Duration::from_millis(delay_ms)
            );
        }
    }

    #[test]
    fn reject_unsupported_schedules_and_unusable_ranges() {
        for cron in [
            "* * * * *",
            "*/0 * * * * *",
            "60 * * * * *",
            "* 1 * * * *",
            "1,2 * * * * *",
        ] {
            assert!(Generator::new(source(cron, 0.0, 1.0)).is_err());
        }
        for (min, max) in [
            (0.0, 0.0),
            (1.0, 0.0),
            (-f64::MAX, f64::MAX),
            (f64::NAN, 1.0),
        ] {
            assert!(Generator::new(source("* * * * * *", min, max)).is_err());
        }
    }

    #[test]
    fn preserves_clocks_and_excludes_upper_bound_even_for_adjacent_floats() {
        let mut generator =
            Generator::new(source("* * * * * *", -1.0, (-1.0_f64).next_up())).unwrap();
        let received = Instant::now();
        for _ in 0..16 {
            let batch = generator.sample(UNIX_EPOCH, received).unwrap();
            assert_eq!(batch.received_at, received);
            let m = &batch.measurements[0];
            assert_eq!(m.timestamp, UNIX_EPOCH);
            assert_eq!(m.key.source.0, "test");
            assert_eq!(m.key.name.0, "a.b");
            assert!(m.key.labels.is_empty());
            assert_eq!(m.unit.as_deref(), Some("W"));
            assert_eq!(m.value, Value::from(-1_i64));
        }
    }
}
