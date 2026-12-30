//! Synthetic measurements for the dummy test source. The runtime owns the timer.

use std::time::{Duration, Instant, SystemTime};

use super::schedule::Schedule;
use crate::measurement::{Measurement, MeasurementBatch, MetricKey, MetricName, SourceId, Value};
use crate::{Component, Dummy};

pub(crate) struct Generator {
    source: Component<Dummy>,
    schedule: Schedule,
    state: u64,
}

impl Generator {
    pub(crate) fn new(source: Component<Dummy>) -> Result<Self, &'static str> {
        let schedule = Schedule::parse(&source.config.cron).ok_or(
            "unsupported dummy cron: expected *, n, */step or n/step followed by * * * * * (n: 0-59, step: 1-60)",
        )?;
        for metric in &source.config.metrics {
            let width = metric.max_value - metric.min_value;
            if !width.is_finite() || width <= 0.0 {
                return Err("dummy maxValue minus minValue must be finite and positive");
            }
        }
        Ok(Self {
            source,
            schedule,
            state: 1,
        })
    }

    pub(crate) fn delay(&self, now: SystemTime) -> Duration {
        self.schedule.delay(now)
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

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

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
            ("14/15", 14_000, 15_000),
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
