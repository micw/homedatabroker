use std::collections::HashSet;
use std::time::{Duration, Instant, UNIX_EPOCH};

use homedatabroker::measurement::*;

fn key(source: &str, name: &str, labels: &[(&str, &str)]) -> MetricKey {
    MetricKey {
        source: SourceId(source.into()),
        name: MetricName(name.into()),
        labels: labels.iter().map(|&(k, v)| (k.into(), v.into())).collect(),
    }
}

#[test]
fn series_lookup_uses_exact_source_name_and_unordered_labels() {
    let labels = [("channel", "01"), ("phase", "A")];
    let series = HashSet::from([key("East", "power", &labels)]);
    assert!(series.contains(&key("East", "power", &[labels[1], labels[0]])));
    assert!(!series.contains(&key("West", "power", &labels)));
    assert!(!series.contains(&key("East", "Power", &labels)));
    assert!(!series.contains(&key("East", "power", &[("channel", "1"), labels[1]])));
    assert!(!series.contains(&key("East", "power", &[("input", "01"), labels[1]])));
    assert!(!series.contains(&key("East", "power", &[])));
}

#[test]
fn dots_do_not_change_unlabeled_series_boundaries() {
    let power = key("roof.East", "ac.power", &[]);
    assert!(power.labels.is_empty());
    assert_eq!(power.source.0, "roof.East");
    assert_eq!(power.name.0, "ac.power");
    assert_ne!(power, key("roof", "East.ac.power", &[]));
}

#[test]
fn numeric_variants_preserve_precision_and_kind() {
    use Value::{Float, Integer, Unsigned};
    assert_ne!(Integer(i64::MIN), Integer(i64::MIN + 1));
    assert_ne!(Integer(i64::MAX), Integer(i64::MAX - 1));
    assert_ne!(Unsigned(u64::MAX), Unsigned(u64::MAX - 1));
    assert_ne!(Float(0.5), Float(0.0));
    assert_ne!(Integer(1), Unsigned(1));
    assert_ne!(Integer(1), Float(1.0));
    assert_ne!(Unsigned(1), Float(1.0));
}

#[test]
fn acquisition_keeps_repeated_series_in_input_order_not_device_time_order() {
    let first = Measurement {
        key: key("East", "power", &[]),
        value: Value::Integer(500),
        unit: Some("W".into()),
        timestamp: UNIX_EPOCH + Duration::from_secs(10),
    };
    let second = Measurement {
        key: first.key.clone(),
        value: Value::Float(0.5),
        unit: Some("kW".into()),
        timestamp: UNIX_EPOCH,
    };
    let received_at = Instant::now();
    let batch = MeasurementBatch {
        received_at,
        measurements: vec![first.clone(), second.clone()],
    };
    assert_eq!(batch.received_at, received_at);
    assert_eq!(batch.measurements, [first, second]);
    assert_eq!(batch.measurements[0].key, batch.measurements[1].key);
}

#[test]
fn stale_retains_real_zero_and_is_not_unavailable() {
    let zero = Measurement {
        key: key("East", "power", &[]),
        value: Value::Integer(0),
        unit: None,
        timestamp: UNIX_EPOCH,
    };
    let available = MetricState::Available(zero.clone());
    let stale = MetricState::Stale(zero.clone());
    assert_ne!(available, stale);
    assert_ne!(available, MetricState::Unavailable);
    assert_ne!(stale, MetricState::Unavailable);
    assert!(matches!(stale, MetricState::Stale(original) if original == zero));
}
