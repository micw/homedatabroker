use super::*;
use crate::Component;
use hdb_config::{Cursor, Errors, Record, yaml};
use std::path::Path;

fn program(specs: &[(&str, &str)]) -> Program {
    try_program(specs).unwrap()
}

fn try_program(specs: &[(&str, &str)]) -> Result<Program, Vec<Diagnostic>> {
    let mut plan = Plan::default();
    for (id, metrics) in specs {
        let root = yaml::parse(&format!("cron: '* * * * * *'\nmetrics:\n{metrics}")).unwrap();
        let cursor = Cursor {
            file: Path::new("test"),
            path: "sources[0]".into(),
            node: &root,
        };
        let mut errors = Errors::default();
        let agg = Aggregation::decode_fields(cursor.fields(&mut errors).unwrap(), &mut errors);
        plan.sources.push(Component {
            id: id.to_string(),
            config: Source::Aggregation(errors.finish(agg)?.unwrap()),
        });
    }
    Program::compile(&plan).map_err(|error| vec![error])
}

fn sample(name: &str, value: &str) -> Measurement {
    Measurement {
        key: MetricKey {
            source: SourceId("in".into()),
            name: MetricName(name.into()),
            labels: Default::default(),
        },
        value: value.parse().unwrap(),
        timestamp: SystemTime::UNIX_EPOCH,
        unit: None,
    }
}

fn tick(program: &mut Program, due: &[bool], at: Instant) -> Vec<(String, String)> {
    let stats = vec![metrics::Source::default(); due.len()];
    let batch = program.evaluate(due, at, SystemTime::UNIX_EPOCH, &stats, |_| {});
    batch
        .measurements
        .into_iter()
        .map(|m| (m.key.name.0, m.value.to_string()))
        .collect()
}

#[test]
fn exact_slots_last_arrival_and_per_consumer_expiry() {
    let mut p = program(&[(
        "totals",
        r#"
- {id: strict, aggregation: sum, inputMetrics: [in.a.b, in.c], requireAllInputs: true, expireInputsAfter: 30s}
- {id: partial, aggregation: sum, inputMetrics: [in.a.b, in.c], expireInputsAfter: 30s}
- {id: repeated, aggregation: sum, inputMetrics: [in.a.b, in.a.b], expireInputsAfter: PT1M}
- {id: permanent, aggregation: sum, inputMetrics: [in.a.b], requireAllInputs: true}"#,
    )]);
    let start = Instant::now();
    assert_eq!(
        tick(&mut p, &[true], start),
        [
            ("partial".into(), "0".into()),
            ("repeated".into(), "0".into())
        ]
    );
    let mut tagged = sample("a.b", "999");
    tagged.key.labels.insert("channel".into(), "X".into());
    let mut later_device = sample("a.b", "123");
    later_device.timestamp = SystemTime::now();
    p.inputs.observe(&MeasurementBatch {
        received_at: start,
        measurements: vec![
            later_device,
            sample("a.b", "1.20"),
            tagged,
            sample("unused", "7"),
        ],
    });
    assert_eq!(p.inputs.slots.len(), 2);
    p.inputs.observe(&MeasurementBatch {
        received_at: start + Duration::from_secs(5),
        measurements: vec![sample("c", "0.1")],
    });
    let boundary = start + Duration::from_secs(30);
    assert_eq!(
        tick(&mut p, &[true], boundary),
        [
            ("strict".into(), "1.30".into()),
            ("partial".into(), "1.30".into()),
            ("repeated".into(), "2.40".into()),
            ("permanent".into(), "1.20".into())
        ]
    );
    assert_eq!(
        tick(&mut p, &[true], boundary + Duration::from_nanos(1)),
        [
            ("partial".into(), "0.1".into()),
            ("repeated".into(), "2.40".into()),
            ("permanent".into(), "1.20".into())
        ]
    );
}

#[test]
fn same_tick_orders_metrics_not_whole_sources_and_absence_is_an_update() {
    let mut p = program(&[
        (
            "a",
            r#"
- {id: end, aggregation: sum, inputMetrics: [b.mid], requireAllInputs: true}
- {id: start, aggregation: sum, inputMetrics: [in.x], requireAllInputs: true, expireInputsAfter: 1s}"#,
        ),
        (
            "b",
            r#"
- {id: mid, aggregation: sum, inputMetrics: [a.start], requireAllInputs: true}
- {id: available, aggregation: sum, inputMetrics: [b.partial], requireAllInputs: true}
- {id: partial, aggregation: sum, inputMetrics: [a.start]}"#,
        ),
    ]);
    let at = Instant::now();
    p.inputs.observe(&MeasurementBatch {
        received_at: at,
        measurements: vec![sample("x", "23")],
    });
    let initial = tick(&mut p, &[true, true], at);
    assert_eq!(initial.len(), 5);
    assert!(initial.iter().all(|(_, v)| v == "23"));
    // A is not due: B sees the last published value, not a recalculation.
    let later = at + Duration::from_secs(2);
    let repeated = tick(&mut p, &[false, true], later);
    assert_eq!(repeated.len(), 3);
    assert!(repeated.iter().all(|(_, v)| v == "23"));
    // A is due: its missing operand invalidates mid and end, not partial's zero.
    assert_eq!(
        tick(&mut p, &[true, true], later),
        [
            ("partial".into(), "0".into()),
            ("available".into(), "0".into())
        ]
    );
}

#[test]
fn overflow_clears_a_previously_valid_result() {
    let mut p = program(&[(
        "a",
        r#"
- {id: out, aggregation: sum, inputMetrics: [a.total], requireAllInputs: true}
- {id: total, aggregation: sum, inputMetrics: [in.x,in.y]}"#,
    )]);
    let at = Instant::now();
    p.inputs.observe(&MeasurementBatch {
        received_at: at,
        measurements: vec![sample("x", "1")],
    });
    assert_eq!(tick(&mut p, &[true], at).len(), 2);
    p.inputs.observe(&MeasurementBatch {
        received_at: at,
        measurements: vec![sample("y", "1e1024")],
    });
    assert!(tick(&mut p, &[true], at).is_empty());
}

#[test]
fn window_and_freshness_have_independent_inclusive_boundaries() {
    let mut p = program(&[(
        "a",
        r#"
- {id: total, aggregation: sum, inputMetrics: [a.low,a.high], requireAllInputs: true}
- {id: low, aggregation: min, inputMetrics: [in.x], window: 10m, expireInputsAfter: 30s}
- {id: high, aggregation: max, inputMetrics: [in.x], window: 10m, expireInputsAfter: 30s}
- {id: mean, aggregation: avg, inputMetrics: [in.x], window: 10m, expireInputsAfter: 30s}
- {id: latest, aggregation: last, inputMetrics: [in.x], expireInputsAfter: 30s}"#,
    )]);
    let start = Instant::now();
    assert!(tick(&mut p, &[true], start).is_empty());
    p.inputs.observe(&MeasurementBatch {
        received_at: start,
        measurements: vec![sample("x", "9"), sample("x", "-3")],
    });
    assert!(tick(&mut p, &[true], start + Duration::from_secs(31)).is_empty());
    p.inputs.observe(&MeasurementBatch {
        received_at: start + Duration::from_secs(580),
        measurements: vec![sample("x", "0.3")],
    });
    assert_eq!(
        tick(&mut p, &[true], start + Duration::from_secs(600)),
        [
            ("low".into(), "-3".into()),
            ("high".into(), "9".into()),
            ("total".into(), "6".into()),
            ("mean".into(), "2.1".into()),
            ("latest".into(), "0.3".into())
        ]
    );
    let boundary = start + Duration::from_secs(610);
    let updated = tick(&mut p, &[true], boundary);
    assert_eq!(updated.len(), 5);
    assert_eq!(updated[2].1, "0.6");
    assert_eq!(updated[3].1, "0.3");
    assert!(tick(&mut p, &[true], boundary + Duration::from_nanos(1)).is_empty());
}

#[test]
fn decimal_mean_preserves_exact_values_and_rounds_recurring_quotients_once() {
    let mean = |parts: &[&str]| {
        let values = parts
            .iter()
            .map(|s| s.parse().unwrap())
            .collect::<Vec<Value>>();
        Value::checked_mean(values.iter())
    };
    for (parts, expected) in [
        (["1e1024", "-1e1024", "3"], "1"),
        (["0", "0", "1"], "0.3333333333333333333333333333333333"),
        (["-2", "0", "0"], "-0.6666666666666666666666666666666667"),
        (
            ["9007199254740993", "9007199254740994", "9007199254740995"],
            "9007199254740994",
        ),
    ] {
        assert_eq!(mean(&parts), Some(expected.parse().unwrap()));
    }
    assert_eq!(
        mean(&["10e1024", "10e1024"]),
        Some("10e1024".parse().unwrap())
    );
    assert_eq!(mean(&["1e-1024", "0"]), None);
    assert_eq!(mean(&["1e1024", "1"]), None);
}

#[test]
fn weighted_direction_uses_only_same_acquisition_and_exact_labels() {
    let mut p = program(&[(
        "a",
        r#"
- {id: wind, aggregation: circularMean, window: 1m, inputMetrics: [in.direction], weightMetric: in.speed, inputLabels: {sensor: east}, expireInputsAfter: 1s}
- {id: now, aggregation: last, inputMetrics: [in.speed], inputLabels: {sensor: east}}"#,
    )]);
    let start = Instant::now();
    let east = |key, value| {
        let mut m = sample(key, value);
        m.key.labels.insert("sensor".into(), "east".into());
        m
    };
    let mut extra = east("speed", "99");
    extra.key.labels.insert("extra".into(), "X".into());
    for measurements in [
        vec![east("direction", "90"), sample("speed", "19"), extra],
        vec![east("speed", "2"), sample("direction", "90")],
        vec![east("direction", "180"), east("speed", "0")],
        vec![east("direction", "180"), east("speed", "-2")],
    ] {
        p.inputs.observe(&MeasurementBatch {
            received_at: start,
            measurements,
        });
        assert!(
            !tick(&mut p, &[true], start)
                .iter()
                .any(|(id, _)| id == "wind")
        );
    }
    p.inputs.observe(&MeasurementBatch {
        received_at: start,
        measurements: vec![
            east("speed", "3"),
            east("direction", "0"),
            east("direction", "90"),
            east("speed", "1"),
        ],
    });
    let result = tick(&mut p, &[true], start);
    assert_eq!(result[0].0, "wind");
    assert!((result[0].1.parse::<f64>().unwrap() - 18.4349488229).abs() < 1e-9);
    let stale = start + Duration::from_secs(2);
    p.inputs.observe(&MeasurementBatch {
        received_at: stale,
        measurements: vec![east("direction", "180"), east("speed", "0")],
    });
    assert_eq!(tick(&mut p, &[true], stale), [("now".into(), "0".into())]);
}

#[test]
fn direction_wraps_north_and_cancellation_is_unavailable() {
    let mut p = program(&[(
        "a",
        "- {id: angle, aggregation: circularMean, window: 1s, inputMetrics: [in.x]}",
    )]);
    let start = Instant::now();
    p.inputs.observe(&MeasurementBatch {
        received_at: start,
        measurements: vec![sample("x", "350"), sample("x", "10")],
    });
    assert_eq!(tick(&mut p, &[true], start), [("angle".into(), "0".into())]);
    let later = start + Duration::from_secs(2);
    p.inputs.observe(&MeasurementBatch {
        received_at: later,
        measurements: vec![sample("x", "37"), sample("x", "217")],
    });
    assert!(tick(&mut p, &[true], later).is_empty());
}

#[test]
fn overflow_blocks_publication_until_the_lost_observation_ages_out() {
    let mut p = program(&[(
        "a",
        "- {id: result, aggregation: avg, window: 10s, inputMetrics: [in.x]}",
    )]);
    let start = Instant::now();
    p.inputs.observe(&MeasurementBatch {
        received_at: start,
        measurements: vec![sample("x", "0")],
    });
    assert_eq!(tick(&mut p, &[true], start).len(), 1);
    p.inputs.observe(&MeasurementBatch {
        received_at: start + Duration::from_secs(1),
        measurements: vec![sample("x", "1"); 4096],
    });
    let boundary = start + Duration::from_secs(10);
    assert!(tick(&mut p, &[true], boundary).is_empty());
    assert_eq!(
        tick(&mut p, &[true], boundary + Duration::from_nanos(1)),
        [("result".into(), "1".into())]
    );
}

#[test]
fn window_validation_rejects_ambiguous_or_unbounded_specs() {
    for spec in [
        "aggregation: avg",
        "aggregation: max, window: 0s",
        "aggregation: min, window: -1s",
        "aggregation: last, window: 10m",
        "aggregation: last, requireAllInputs: false",
        "aggregation: avg, window: 1s, weightMetric: in.y",
        "aggregation: circularMean, window: 1s, weightMetric: out.y",
        "aggregation: circularMean, window: 1s, weightMetric: in.x",
        "aggregation: last, inputLabels: {id: one, id: two}",
    ] {
        let text = format!("- {{id: result, inputMetrics: [in.x], {spec}}}");
        assert!(try_program(&[("a", &text)]).is_err(), "{spec}");
    }
    for input in ["in.x, in.y", "a.result"] {
        let text =
            format!("- {{id: result, inputMetrics: [{input}], aggregation: avg, window: 1s}}");
        assert!(try_program(&[("a", &text)]).is_err());
    }
    let spec = (0..17)
        .map(|id| format!("- {{id: m{id}, inputMetrics: [in.x], aggregation: max, window: 10m}}\n"))
        .collect::<String>();
    assert!(try_program(&[("a", &spec)]).is_err());
}
