use std::time::{Duration, Instant, UNIX_EPOCH};

use homedatabroker::measurement::*;
use homedatabroker::routing::{Router, Rule};

use hdb_config::{Config, Cursor, Errors, yaml};
use std::path::Path;

fn rules(text: &str) -> Result<Vec<Rule>, Vec<hdb_config::Diagnostic>> {
    let root = yaml::parse(text).unwrap();
    let mut errors = Errors::default();
    let rules = Vec::<Rule>::decode(
        Cursor {
            file: Path::new("rules.yaml"),
            path: "metrics".into(),
            node: &root,
        },
        &mut errors,
    );
    errors.finish(rules).map(Option::unwrap)
}

#[test]
fn yaml_mapping_defaults_and_manual_overrides() {
    let config = rules("- source: solar.power\n- source: solar.power\n  name: watts\n  labels: {channel: 01}\n- source: solar.power\n  inheritLabels: false\n  labels: {site: home}\n- source: solar.power\n  inheritLabels: false").unwrap();
    let mut router = Router::default();
    for rule in config {
        router.add("vm", rule);
    }
    let input = batch(vec![power("WR17", "0")]);
    let deliveries = router.route(&input);
    let readings = &deliveries[0].batch.measurements;
    assert_eq!(readings.len(), 4);
    assert_eq!(readings[0], input.measurements[0]);
    assert_eq!(readings[1].key.name.0, "watts");
    assert_eq!(readings[1].key.labels["channel"], "01");
    assert_eq!(readings[1].key.labels["meter"], "WR17");
    assert_eq!(
        readings[2].key.labels,
        Labels::from([("site".into(), "home".into())])
    );
    assert!(readings[3].key.labels.is_empty());
}

#[test]
fn mapping_diagnostics_are_independent_and_positioned() {
    let errors = rules(
        "- source: solar.\n  inheritLabels: typo\n  labels: {site: home, site: garage, meter: []}",
    )
    .unwrap_err();
    let positions: Vec<_> = errors.iter().map(|d| (d.line, d.path.as_str())).collect();
    assert_eq!(
        positions,
        [
            (1, "metrics[0].source"),
            (2, "metrics[0].inheritLabels"),
            (3, "metrics[0].labels.site"),
            (3, "metrics[0].labels.meter")
        ]
    );
}

#[test]
fn existing_console_plan_selects_only_mapped_measurements() {
    let plan = homedatabroker::load(Path::new("tests/fixtures/dummy-console.yaml")).unwrap();
    let router = plan.router().unwrap();
    let incoming = batch(vec![
        sample("dummy", "dummy3"),
        sample("dummy", "dummy2"),
        sample("dummy", "dummy1"),
    ]);
    let outputs = router.route(&incoming);
    assert_eq!(outputs.len(), 1);
    assert_eq!(outputs[0].output_id, "console");
    assert_eq!(
        outputs[0].batch.measurements,
        [sample("dummy", "dummy3"), sample("dummy", "dummy1")]
    );
}

fn sample(source: &str, name: &str) -> Measurement {
    Measurement {
        key: MetricKey {
            source: SourceId(source.into()),
            name: MetricName(name.into()),
            labels: Labels::new(),
        },
        value: "427.50".parse().unwrap(),
        unit: Some("W".into()),
        timestamp: UNIX_EPOCH + Duration::from_secs(123),
    }
}

fn power(meter: &str, channel: &str) -> Measurement {
    let mut m = sample("solar", "power");
    m.key.labels = Labels::from([
        ("type".into(), "solar".into()),
        ("meter".into(), meter.into()),
        ("channel".into(), channel.into()),
    ]);
    m
}

fn batch(measurements: Vec<Measurement>) -> MeasurementBatch {
    MeasurementBatch {
        received_at: Instant::now(),
        measurements,
    }
}

#[test]
fn one_rule_preserves_distinct_solar_series() {
    let mut router = Router::default();
    router.add("vm", Rule::new("solar.power").unwrap());
    let input = batch(vec![
        power("WR17", "01"),
        power("WR18", "01"),
        power("WR17", "1"),
    ]);
    let deliveries = router.route(&input);
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].output_id, "vm");
    assert_eq!(deliveries[0].batch, input);
}

#[test]
fn fan_out_preserves_observation_then_rule_order_and_isolates_projections() {
    let mut router = Router::default();
    let mut renamed = Rule::new("solar.power").unwrap();
    renamed.name = Some("watts".into());
    renamed.labels.insert("channel".into(), "manual".into());
    router.add("vm", renamed);
    router.add("archive", Rule::new("solar.power").unwrap());
    let mut stripped = Rule::new("solar.power").unwrap();
    stripped.inherit_labels = false;
    stripped.labels.insert("site".into(), "home".into());
    router.add("vm", stripped);

    let first = power("WR17", "01");
    let mut second = first.clone();
    second.value = Value::from(u64::MAX);
    second.timestamp += Duration::from_secs(1);
    let input = batch(vec![first, second]);
    let original = input.clone();
    let deliveries = router.route(&input);
    assert_eq!(input, original);
    assert_eq!(deliveries.len(), 2);
    assert_eq!(deliveries[0].output_id, "vm");
    assert_eq!(deliveries[1].output_id, "archive");
    assert_eq!(deliveries[1].batch, original);
    assert_eq!(deliveries[0].batch.received_at, original.received_at);
    let mut expected = Vec::new();
    for mut m in original.measurements {
        let mut watts = m.clone();
        watts.key.name = MetricName("watts".into());
        watts.key.labels.insert("channel".into(), "manual".into());
        m.key.labels = Labels::from([("site".into(), "home".into())]);
        expected.extend([watts, m]);
    }
    assert_eq!(deliveries[0].batch.measurements, expected);
}

#[test]
fn exact_references_preserve_dotted_metrics_and_literal_stars() {
    for invalid in ["", "solar", ".power", "solar."] {
        assert!(Rule::new(invalid).is_err(), "accepted {invalid:?}");
    }
    let mut router = Router::default();
    router.add("vm", Rule::new("solar.*").unwrap());
    router.add("unused", Rule::new("other.power").unwrap());
    let mut legacy = Rule::new("mqtt.wetter.temp").unwrap();
    legacy.name = Some("temperature".into());
    legacy.labels.insert("room".into(), "garden".into());
    router.add("vm", legacy);
    assert!(router.route(&batch(vec![])).is_empty());
    let mut input = batch(vec![
        sample("solar", "power"),
        sample("mqtt.wetter", "temp"),
        sample("MQTT", "wetter.temp"),
        sample("mqtt", "Wetter.temp"),
    ]);
    assert!(router.route(&input).is_empty());
    input
        .measurements
        .extend([sample("mqtt", "wetter.temp"), sample("solar", "*")]);
    let deliveries = router.route(&input);
    assert_eq!(deliveries.len(), 1);
    let mut garden = sample("mqtt", "temperature");
    garden.key.labels.insert("room".into(), "garden".into());
    assert_eq!(
        deliveries[0].batch.measurements,
        [garden, sample("solar", "*")]
    );
}
