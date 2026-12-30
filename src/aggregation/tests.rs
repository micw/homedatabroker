use super::*;
use crate::Component;
use hdb_config::{Cursor, Errors, Record, yaml};
use std::path::Path;

fn program(specs: &[(&str, &str)]) -> Program {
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
            config: Source::Aggregation(errors.finish(agg).unwrap().unwrap()),
        });
    }
    Program::compile(&plan).unwrap()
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
