use super::*;
use crate::measurement::Value;
use hdb_config::yaml;
use rumqttc::Publish;
use std::{path::Path, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time,
};

async fn peer(listener: &TcpListener) -> (TcpStream, u8) {
    let (mut socket, _) = listener.accept().await.unwrap();
    assert_eq!(socket.read_u8().await.unwrap(), 0x10);
    let mut connect = vec![0; socket.read_u8().await.unwrap() as usize];
    socket.read_exact(&mut connect).await.unwrap();
    assert_eq!(connect[7], 2); // clean session, no auth
    assert!(connect[12..].starts_with(b"hdb"));
    socket.write_all(&[0x20, 2, 0, 0]).await.unwrap();
    let mut subscribe = [0; 12];
    socket.read_exact(&mut subscribe).await.unwrap();
    let id = subscribe[3];
    assert_eq!(subscribe, [0x82, 10, 0, id, 0, 1, b'a', 2, 0, 1, b'b', 1]);
    (socket, id)
}

// Keep real time for loopback I/O so Tokio cannot auto-advance past a socket
// event. Only skip the actual handshake, keepalive and backoff waits.
async fn skip(seconds: u64) {
    time::pause();
    time::advance(Duration::from_secs(seconds)).await;
    time::resume();
}

#[tokio::test]
async fn complete_current_suback_required_even_with_early_publishes() {
    use crate::{Component, runtime::Supervisor};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = config("- topics: [a]\n  metric: a\n- topics: [b]\n  metric: b\n  qos: 1");
    config.mqtt_port = Some(Port(listener.local_addr().unwrap().port()));
    let source = Component {
        id: "test".into(),
        config,
    };
    let mut tasks = Supervisor::default();
    let health = tasks.health();
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    tasks.source(|worker| {
        run(source, worker, move |batch| {
            tx.try_send(batch.measurements[0].value)
                .map_err(|_| "unexpected publish")
        })
    });
    let exercise = async {
        let publish = [0x30, 4, 0, 1, b'a', b'7'];
        let (mut first, id) = peer(&listener).await;
        assert!(health.probes().ready);
        first.write_all(&publish).await.unwrap();
        assert_eq!(rx.recv().await, Some(Value::Integer(7)));
        first.write_all(&[0x90, 4, 0, id, 1, 0x80]).await.unwrap();
        assert_eq!(first.read(&mut [0]).await.unwrap(), 0);
        skip(1).await;
        let (mut second, id) = peer(&listener).await;
        second.write_all(&[0x90, 4, 0, id, 2, 1]).await.unwrap();
        second.write_all(&publish).await.unwrap();
        assert_eq!(rx.recv().await, Some(Value::Integer(7)));
        for _ in 0..4 {
            skip(11).await;
            assert_eq!(second.read_u16().await.unwrap(), 0xc000);
            second.write_all(&[0xd0, 0]).await.unwrap();
            assert!(health.probes().ready);
        }
        drop(second);
        let (mut third, _) = peer(&listener).await;
        // A previous connection's complete grant cannot outlive that socket.
        skip(4).await;
        third.write_all(&publish).await.unwrap();
        assert_eq!(rx.recv().await, Some(Value::Integer(7)));
        skip(2).await;
        assert_eq!(third.read(&mut [0]).await.unwrap(), 0);
        assert!(health.probes().ready);
    };
    // Dropping intake during backoff must not wait for another connection.
    let result = time::timeout(Duration::from_secs(60), tasks.run(exercise))
        .await
        .unwrap();
    assert_eq!(result, Ok(()));
}

fn decode(text: &str) -> Result<Mqtt, Vec<hdb_config::Diagnostic>> {
    let mut errors = Errors::default();
    let config = Mqtt::decode(
        Cursor {
            file: Path::new("test.yaml"),
            path: "sources[0]".into(),
            node: &yaml::parse(text).unwrap(),
        },
        &mut errors,
    );
    errors.finish(config).map(Option::unwrap)
}

fn config(mappings: &str) -> Mqtt {
    let config = decode(&format!("mqttHost: 127.0.0.1\nsubscribe:\n{mappings}")).unwrap();
    config.validate().unwrap();
    config
}

#[test]
fn reject_invalid_fields_at_their_yaml_paths() {
    let errors = decode("mqttHost: mqtt\nmqttPort: 0\nsubscribe:\n- topics: ['a/#/b', 'prefix+', '']\n  metric: $(TOPIC:0)\n  unit: $(TOPIC:x)\n  extract: JSON\n  qos: 3\n  retained: true\n  labels: {id: 1, id: 2}").err().unwrap();
    for suffix in [
        "mqttPort",
        "topics[0]",
        "topics[1]",
        "topics[2]",
        "metric",
        "unit",
        "extract",
        "qos",
        "retained",
        "labels.id",
    ] {
        assert!(
            errors.iter().any(|e| e.path.ends_with(suffix)),
            "{suffix}: {errors:?}"
        );
    }
    for metric in ["''", "$(TOPIC:2)", "$(UNIT)"] {
        let c = decode(&format!(
            "mqttHost: mqtt\nsubscribe: [{{topics: [single], metric: {metric}}}]"
        ))
        .unwrap();
        assert!(c.validate().is_err());
    }
}

#[test]
fn reject_oversized_configuration_before_routing() {
    let many = "- topics: [meter]\n  metric: power\n".repeat(33);
    let c = decode(&format!("mqttHost: mqtt\nsubscribe:\n{many}")).unwrap();
    assert!(c.validate().is_err());
    let labels = (0..17)
        .map(|i| format!("k{i}: v"))
        .collect::<Vec<_>>()
        .join(", ");
    assert!(
        decode(&format!(
            "mqttHost: mqtt\nsubscribe:\n- topics: [a]\n  metric: b\n  labels: {{{labels}}}"
        ))
        .is_err()
    );
}

#[tokio::test]
async fn credentials_require_both_nonblank_fields() {
    let mut c = config("- topics: [meter]\n  metric: power");
    c.mqtt_username = Some("user".into());
    for password in [None, Some("  ".into()), Some("\u{1c}".into())] {
        c.mqtt_password = password;
        let options = c.options().await.unwrap();
        assert_eq!(options.broker().tcp_address(), Some(("127.0.0.1", 1883)));
        assert!(matches!(options.auth(), rumqttc::ConnectAuth::None));
    }
    c.mqtt_password = Some("test-only".into());
    assert!(matches!(
        c.options().await.unwrap().auth(),
        rumqttc::ConnectAuth::UsernamePassword { .. }
    ));
}

#[test]
fn raw_numeric_boundaries_and_errors() {
    let c = config("- topics: [meter]\n  metric: power");
    let parse = |text: &str| {
        c.acquisition("solar", &Publish::new("meter", QoS::AtMostOnce, text))
            .map(|b| b.measurements[0].value)
    };
    assert_eq!(
        parse("-9223372036854775808"),
        Some(Value::Integer(i64::MIN))
    );
    assert_eq!(
        parse("18446744073709551615"),
        Some(Value::Unsigned(u64::MAX))
    );
    assert_eq!(parse("1.25e2"), Some(Value::Float(125.0)));
    assert_eq!(parse("0"), Some(Value::Integer(0)));
    for text in [
        "18446744073709551616",
        "-9223372036854775809",
        "NaN",
        "inf",
        "1e999",
        "",
        "bad",
    ] {
        assert_eq!(parse(text), None);
    }
    assert_eq!(parse(&"0".repeat(MAX_FIELD + 1)), None);
    assert!(
        c.acquisition("solar", &Publish::new("meter", QoS::AtMostOnce, [0xff]))
            .is_none()
    );
}

#[test]
fn overlapping_filters_preserve_mapping_order_identity_and_retention_policy() {
    let c = config(
        "- topics: [solar/+/+/power, 'solar/#']\n  qos: 0\n  metric: $(TOPIC:4)\n  labels: {channel: $(TOPIC:3), meter: $(TOPIC:2), code: 01}\n- topics: [solar/+/+/power]\n  retained: accept\n  extract: RAW\n  metric: legacy.$(TOPIC:4)\n  value: $(VALUE)\n  unit: W",
    );
    let filters = c.filters();
    assert_eq!(filters.len(), 2);
    assert_eq!(filters[0].qos, QoS::ExactlyOnce);
    assert_eq!(filters[1].qos, QoS::AtMostOnce);
    let mut p = Publish::new("solar/WR17/01/power", QoS::AtLeastOnce, "427.5");
    let samples = c.acquisition("solar", &p).unwrap().measurements;
    assert_eq!(samples.len(), 2);
    let first = &samples[0];
    assert_eq!(first.key.name.0, "power");
    assert_eq!(first.key.labels["channel"], "01");
    assert_eq!(first.key.labels["code"], "01");
    assert_eq!(first.key.labels["meter"], "WR17");
    assert_eq!(first.value, Value::Float(427.5));
    assert_eq!(first.unit, None);
    assert_eq!(samples[1].timestamp, first.timestamp);
    assert_eq!(samples[1].key.name.0, "legacy.power");
    assert_eq!(samples[1].unit.as_deref(), Some("W"));
    p.retain = true;
    let retained = c.acquisition("solar", &p).unwrap().measurements;
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].key, samples[1].key);
}

#[test]
fn shorter_topic_preserves_samples_with_optional_unit() {
    for filters in ["['meter/#']", "[meter, 'meter/+']"] {
        let c = config(&format!(
            "- topics: {filters}\n  metric: power\n  unit: $(TOPIC:2)"
        ));
        for (topic, expected) in [("meter", None), ("meter/W", Some("W"))] {
            let m = c
                .acquisition("solar", &Publish::new(topic, QoS::AtMostOnce, "7"))
                .unwrap();
            assert_eq!(m.measurements[0].unit.as_deref(), expected);
        }
    }
}

#[test]
fn wildcards_match_levels_not_regex_and_isolate_invalid_siblings() {
    let c = config(
        "- topics: ['a.b/#']\n  metric: parent\n- topics: ['a.b/+']\n  metric: child\n- topics: ['a.b/#']\n  metric: $(TOPIC:2)\n- topics: ['#']\n  metric: all\n- topics: ['$SYS/+']\n  metric: explicit",
    );
    let names = |topic: &str| {
        c.acquisition("solar", &Publish::new(topic, QoS::AtMostOnce, "1"))
            .unwrap()
            .measurements
            .into_iter()
            .map(|m| m.key.name.0)
            .collect::<Vec<_>>()
    };
    assert_eq!(names("a.b"), ["parent", "all"]);
    assert_eq!(names("a.b/"), ["parent", "child", "all"]);
    assert_eq!(names("a.b/c/d"), ["parent", "c", "all"]);
    assert_eq!(names("axb/c"), ["all"]);
    assert_eq!(names("$SYS/x"), ["explicit"]);
    assert_eq!(
        names(&format!("a.b/{}", "x".repeat(MAX_FIELD + 1))),
        ["parent", "child", "all"]
    );
}
