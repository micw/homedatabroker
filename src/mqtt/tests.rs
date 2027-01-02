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
    config.broker.mqtt_port = Some(Port(listener.local_addr().unwrap().port()));
    let source = Component {
        id: "test".into(),
        config,
    };
    let mut tasks = Supervisor::default();
    let health = tasks.health();
    let stats = crate::runtime::metrics::Source::default();
    let (tx, mut rx) = tokio::sync::mpsc::channel(2);
    tasks.source(|worker| {
        run_observed(
            source,
            worker,
            stats.clone(),
            move |batch| {
                tx.try_send(batch.measurements[0].value.clone())
                    .map_err(|_| "unexpected publish")
            },
            |_, _, _| {},
        )
    });
    let exercise = async {
        let publish = [0x30, 4, 0, 1, b'a', b'7'];
        let (mut first, id) = peer(&listener).await;
        assert!(health.probes().ready);
        first.write_all(&publish).await.unwrap();
        assert_eq!(rx.recv().await, Some(Value::from(7_i64)));
        assert!(!stats.connected());
        first.write_all(&[0x90, 4, 0, id, 1, 0x80]).await.unwrap();
        assert_eq!(first.read(&mut [0]).await.unwrap(), 0);
        skip(1).await;
        let (mut second, id) = peer(&listener).await;
        second.write_all(&[0x90, 4, 0, id, 2, 1]).await.unwrap();
        second.write_all(&publish).await.unwrap();
        assert_eq!(rx.recv().await, Some(Value::from(7_i64)));
        assert!(stats.connected());
        for _ in 0..4 {
            skip(11).await;
            assert_eq!(second.read_u16().await.unwrap(), 0xc000);
            second.write_all(&[0xd0, 0]).await.unwrap();
            assert!(health.probes().ready);
        }
        drop(second);
        let (mut third, _) = peer(&listener).await;
        assert!(!stats.connected());
        // A previous connection's complete grant cannot outlive that socket.
        skip(4).await;
        third.write_all(&publish).await.unwrap();
        assert_eq!(rx.recv().await, Some(Value::from(7_i64)));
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

#[tokio::test]
async fn cancelling_a_subscribed_source_clears_its_gauge() {
    use crate::{Component, runtime::Supervisor};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = config("- topics: [a]\n  metric: a\n- topics: [b]\n  metric: b\n  qos: 1");
    config.broker.mqtt_port = Some(Port(listener.local_addr().unwrap().port()));
    let stats = crate::runtime::metrics::Source::default();
    let mut tasks = Supervisor::default();
    let source = Component {
        id: "test".into(),
        config,
    };
    tasks.source(|worker| run_observed(source, worker, stats.clone(), |_| Ok(()), |_, _, _| {}));
    let mut socket = None;
    let shutdown = async {
        let (mut client, id) = peer(&listener).await;
        client.write_all(&[0x90, 4, 0, id, 2, 1]).await.unwrap();
        socket = Some(client);
        while !stats.connected() {
            tokio::task::yield_now().await;
        }
    };
    time::timeout(Duration::from_secs(5), tasks.run(shutdown))
        .await
        .unwrap()
        .unwrap();
    assert!(!stats.connected());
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

pub(crate) fn config(mappings: &str) -> Mqtt {
    let config = decode(&format!("mqttHost: 127.0.0.1\nsubscribe:\n{mappings}")).unwrap();
    config.validate().unwrap();
    config
}

#[test]
fn only_matched_payload_errors_count_once_per_packet() {
    let c = config(
        "- topics: ['a/#']\n  metrics: [{name: x}, {name: y, value: '$(PAYLOAD)'}]\n- topics: [b]\n  retained: accept\n  metric: z",
    );
    let stats = crate::runtime::metrics::Source::default();
    for topic in [
        "a/ignored".to_owned(),
        format!("a/{}", "x".repeat(MAX_TOPIC)),
    ] {
        let mut p = Publish::new(topic, QoS::AtMostOnce, "bad");
        p.retain = true;
        assert!(c.observed_acquisition("s", &p, &stats).is_none());
    }
    assert_eq!(stats.decode_errors(), 0);
    for length in [MAX_FIELD, MAX_FIELD + 1] {
        let p = Publish::new("a/live", QoS::AtMostOnce, "x".repeat(length));
        assert!(c.observed_acquisition("s", &p, &stats).is_none());
    }
    assert_eq!(stats.decode_errors(), 2);
}

#[test]
fn reject_invalid_fields_at_their_yaml_paths() {
    let errors = decode("mqttHost: mqtt\nmqttPort: 0\nsubscribe:\n- topics: ['a/#/b', 'prefix+', '']\n  metric: $(TOPIC:0)\n  unit: $(TOPIC:x)\n  extract: UNKNOWN\n  qos: 3\n  retained: true\n  labels: {id: 1, id: 2}").err().unwrap();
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
        let errors = decode(&format!(
            "mqttHost: mqtt\nsubscribe: [{{topics: [single], metric: {metric}}}]"
        ))
        .err()
        .unwrap();
        assert_eq!(errors[0].path, "sources[0].subscribe[0].metric");
    }
}

#[test]
fn value_map_limits_count_entries_and_utf8_bytes() {
    let key = "é".repeat(128);
    let mut entries = (1..64).map(|i| format!("k{i}: {i}")).collect::<Vec<_>>();
    entries.push(format!("'{key}': 64"));
    let mapping = |items: &str| format!("- topics: [meter]\n  metric: x\n  valueMap: {{{items}}}");
    let c = config(&mapping(&entries.join(", ")));
    let packet = Publish::new("meter", QoS::AtMostOnce, key.clone());
    assert_eq!(
        c.acquisition("s", &packet).unwrap().measurements[0].value,
        Value::from(64_i64)
    );
    entries.push("extra: 65".into());
    for items in [String::new(), entries.join(", "), format!("'{key}x': 1")] {
        let errors = decode(&format!("mqttHost: mqtt\nsubscribe:\n{}", mapping(&items)))
            .err()
            .unwrap();
        assert_eq!(errors[0].path, "sources[0].subscribe[0].valueMap");
    }
}

#[test]
fn value_map_diagnostics_mark_invalid_entries_without_echoing_data() {
    let errors = decode(
        r#"mqttHost: mqtt
subscribe:
- topics: [meter]
  metrics:
    - name: x
      valueMap:
        privateKey: privateValue
        other: 1e1025
    - name: y
      valueMap:
        privateKey: 0
        privateKey: 1"#,
    )
    .err()
    .unwrap();
    for (line, index) in [(7, 0), (8, 0), (12, 1)] {
        let path = format!("sources[0].subscribe[0].metrics[{index}].valueMap");
        assert!(
            errors.iter().any(|e| e.line == line && e.path == path),
            "{errors:?}"
        );
    }
    assert!(!format!("{errors:?}").contains("private"));
}

#[test]
fn value_map_rejects_sml_and_subscription_defaults_for_lists() {
    for (spec, field) in [
        ("extract: SML\n  metric: x\n  valueMap: {ON: 1}", "valueMap"),
        (
            "extract: SML_HEX\n  metrics: [{name: x, valueMap: {ON: 1}}]",
            "metrics[0].valueMap",
        ),
        ("metrics: [{name: x}]\n  valueMap: {ON: 1}", "valueMap"),
    ] {
        let errors = decode(&format!(
            "mqttHost: mqtt\nsubscribe:\n- topics: [meter]\n  {spec}"
        ))
        .err()
        .unwrap();
        assert_eq!(errors[0].path, format!("sources[0].subscribe[0].{field}"));
    }
}

#[test]
fn reject_cross_extractor_placeholders_before_opening_a_socket() {
    for (extract, field) in [
        ("RAW", "$(SML:NAME)"),
        ("JSON", "$(SML:OBIS)"),
        ("SML", "$(JSON:x)"),
        ("SML_HEX", "$(KEY)"),
        ("SML", "$(PAYLOAD)"),
    ] {
        let errors = decode(&format!(
            "mqttHost: mqtt\nsubscribe:\n- topics: [meter]\n  extract: {extract}\n  metric: {field}"
        ))
        .err()
        .unwrap();
        assert_eq!(errors[0].path, "sources[0].subscribe[0].metric");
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
    c.broker.mqtt_username = Some("user".into());
    for password in [None, Some("  ".into()), Some("\u{1c}".into())] {
        c.broker.mqtt_password = password;
        let options = c.broker.options().await.unwrap();
        assert_eq!(options.broker().tcp_address(), Some(("127.0.0.1", 1883)));
        assert!(matches!(options.auth(), rumqttc::ConnectAuth::None));
    }
    c.broker.mqtt_password = Some("test-only".into());
    assert!(matches!(
        c.broker.options().await.unwrap().auth(),
        rumqttc::ConnectAuth::UsernamePassword { .. }
    ));
}

#[test]
fn raw_numeric_boundaries_and_errors() {
    let c = config("- topics: [meter]\n  metric: power");
    let parse = |text: &str| {
        c.acquisition("solar", &Publish::new("meter", QoS::AtMostOnce, text))
            .map(|b| b.measurements[0].value.clone())
    };
    assert_eq!(parse("-9223372036854775808"), Some(Value::from(i64::MIN)));
    assert_eq!(parse("18446744073709551615"), Some(Value::from(u64::MAX)));
    assert_eq!(parse("1.25e2"), Some("125.0".parse::<Value>().unwrap()));
    assert_eq!(parse("0"), Some(Value::from(0_i64)));
    for text in [
        "18446744073709551616",
        "-9223372036854775809",
        "9007199254740993.0100",
    ] {
        assert_eq!(parse(text).unwrap().to_string(), text);
    }
    assert_eq!(
        parse("1e999").unwrap().to_string(),
        format!("1{}", "0".repeat(999))
    );
    for text in ["NaN", "inf", "1e1025", "", "bad"] {
        assert_eq!(parse(text), None);
    }
    assert_eq!(parse(&"0".repeat(MAX_FIELD + 1)), None);
    assert!(
        c.acquisition("solar", &Publish::new("meter", QoS::AtMostOnce, [0xff]))
            .is_none()
    );
}

#[test]
fn raw_value_map_matches_exact_text_before_decimal_fallback() {
    let c = config(
        "- topics: [meter]\n  metric: state\n  valueMap: {ON: 9007199254740993.0100, '1': -2, 'false': 0}",
    );
    let stats = crate::runtime::metrics::Source::default();
    let parse = |text: &str| {
        let packet = Publish::new("meter", QoS::AtMostOnce, text);
        c.observed_acquisition("s", &packet, &stats)
            .map(|batch| batch.measurements[0].value.to_string())
    };
    for (text, expected) in [
        ("ON", "9007199254740993.0100"),
        ("false", "0"),
        ("1", "-2"),
        ("1.0", "1.0"),
        ("5e2", "500"),
    ] {
        assert_eq!(parse(text).as_deref(), Some(expected));
    }
    for text in ["on", " ON", "ON ", "unknown"] {
        assert_eq!(parse(text), None);
    }
    assert_eq!(stats.decode_errors(), 0);
}

#[test]
fn direct_json_value_maps_are_local_to_each_metric() {
    let c = config(
        r#"- topics: [meter]
  extract: JSON
  metrics:
    - {name: ignored, value: '$(JSON:state)', valueMap: {OFF: 0}}
    - {name: state, value: '$(JSON:state)', valueMap: {ON: 1}}
    - {name: active, value: '$(JSON:active)', valueMap: {'true': 2, 'false': -1}}
    - {name: code, value: '$(JSON:reading)', valueMap: {'7': 42}}
    - {name: reading, value: '$(JSON:reading)'}"#,
    );
    let stats = crate::runtime::metrics::Source::default();
    for (active, expected) in [(true, 2_i64), (false, -1)] {
        let payload = format!(r#"{{"active":{active},"state":"ON","reading":7}}"#);
        let packet = Publish::new("meter", QoS::AtMostOnce, payload);
        let batch = c.observed_acquisition("s", &packet, &stats).unwrap();
        let samples = batch.measurements;
        assert_eq!(samples.len(), 4);
        for (sample, (name, value)) in samples.iter().zip([
            ("state", 1),
            ("active", expected),
            ("code", 42),
            ("reading", 7),
        ]) {
            assert_eq!(sample.key.name.0, name);
            assert_eq!(sample.value, Value::from(value));
        }
    }
    assert_eq!(stats.decode_errors(), 0);
    let bad = Publish::new(
        "meter",
        QoS::AtMostOnce,
        r#"{"state":"ON","reading":"bad"}"#,
    );
    let samples = c
        .observed_acquisition("s", &bad, &stats)
        .unwrap()
        .measurements;
    assert_eq!(samples.len(), 1);
    assert_eq!(samples[0].key.name.0, "state");
    assert_eq!(stats.decode_errors(), 1);
}

#[test]
fn generic_json_value_map_includes_boolean_and_string_leaves_only_for_mapped_entries() {
    let c = config(
        r#"- topics: [meter]
  extract: JSON
  metrics:
    - name: mapped.$(KEY)
      value: $(VALUE)
      valueMap: {'true': 1, 'false': 0, ON: 2, '7': -7, 'null': 8}
    - name: plain.$(KEY)"#,
    );
    let stats = crate::runtime::metrics::Source::default();
    let packet = Publish::new(
        "meter",
        QoS::AtMostOnce,
        r#"{"z":7,"a":[true,false,"ON","on",null,"7","4",3]}"#,
    );
    let samples = c
        .observed_acquisition("s", &packet, &stats)
        .unwrap()
        .measurements;
    let expected = [
        ("mapped.a.1", 1_i64),
        ("mapped.a.2", 0),
        ("mapped.a.3", 2),
        ("mapped.a.6", -7),
        ("mapped.a.7", 4),
        ("mapped.a.8", 3),
        ("mapped.z", -7),
        ("plain.a.6", 7),
        ("plain.a.7", 4),
        ("plain.a.8", 3),
        ("plain.z", 7),
    ];
    assert_eq!(samples.len(), expected.len());
    for (sample, (name, value)) in samples.iter().zip(expected) {
        assert_eq!(sample.key.name.0, name);
        assert_eq!(sample.value, Value::from(value));
    }
    assert_eq!(stats.decode_errors(), 0);
}

#[test]
fn value_map_charges_all_scalar_candidates_before_matching_rendered_text() {
    let c = config(
        r#"- topics: [meter]
  extract: JSON
  metrics:
    - {name: first.$(KEY), value: 'prefix$(VALUE)', valueMap: {prefixON: 1}}
    - {name: second.$(KEY), value: 'prefix$(VALUE)', valueMap: {prefixON: 2}}
    - {name: numeric.$(KEY), value: '$(JSON:n)', valueMap: {'7': 3}}
    - {name: direct, value: '$(JSON:n)'}"#,
    );
    // Two iterations over 255 scalars, one numeric-only iteration and one direct lookup.
    for (unknown, expected) in [(253, vec![1_i64, 2, 3, 7]), (254, vec![7])] {
        let payload = format!(r#"{{"n":7,"states":["ON"{}]}}"#, ",false".repeat(unknown));
        let packet = Publish::new("meter", QoS::AtMostOnce, payload);
        let samples = c.acquisition("s", &packet).unwrap().measurements;
        assert_eq!(samples.len(), expected.len());
        for (sample, value) in samples.iter().zip(expected) {
            assert_eq!(sample.value, Value::from(value));
        }
    }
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
    assert_eq!(first.value, "427.5".parse::<Value>().unwrap());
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
fn json_preserves_sorted_dotted_paths_and_exact_numeric_boundaries() {
    let c = config(
        "- topics: [meter]\n  extract: JSON\n  metric: prefix.$(JSON:KEY)\n  time: $(JSON:meta.Time)\n  labels: {field: $(JSON:KEY)}",
    );
    let parse = |text: &str| c.acquisition("socket", &Publish::new("meter", QoS::AtMostOnce, text));
    let m = parse(r#"{"meta":{"Time":"2024-01-01T00:00:00.123Z"},"z":[0,{"x":"1.5e2"}],"a":18446744073709551615,"b":-9223372036854775808,"bad":[null,true,"NaN",1e999,18446744073709551616,-9223372036854775809,1e1025]}"#).unwrap().measurements;
    assert_eq!(m.len(), 7);
    for (sample, (key, value)) in m.iter().zip([
        ("a", Value::from(u64::MAX)),
        ("b", Value::from(i64::MIN)),
        ("bad.4", "1e999".parse().unwrap()),
        ("bad.5", "18446744073709551616".parse().unwrap()),
        ("bad.6", "-9223372036854775809".parse().unwrap()),
        ("z.1", Value::from(0_i64)),
        ("z.2.x", "150.0".parse::<Value>().unwrap()),
    ]) {
        assert_eq!(sample.key.name.0, format!("prefix.{key}"));
        assert_eq!(sample.key.labels["field"], key);
        assert_eq!(sample.value, value);
        assert_eq!(
            sample.timestamp,
            std::time::UNIX_EPOCH + Duration::from_millis(1704067200123)
        );
    }
    assert_eq!(
        parse("42").unwrap().measurements[0].key.name.0,
        "prefix.VALUE"
    );
    assert!(parse(r#"{"a.b":2,"a":{"b":1}}"#).is_none());
    assert!(parse("{'a':1}").is_none());
}

#[test]
fn json_limits_are_atomic_and_do_not_discard_raw_siblings() {
    let mapping = "- topics: [meter]\n  extract: JSON\n  metric: $(JSON:KEY)\n";
    let c = config(&(mapping.repeat(2) + "- topics: [meter]\n  metric: raw\n  value: 7"));
    let count = |text: &str| {
        let samples = c
            .acquisition("s", &Publish::new("meter", QoS::AtMostOnce, text))
            .unwrap()
            .measurements;
        assert_eq!(samples.last().unwrap().key.name.0, "raw");
        samples.len()
    };
    let array = |n: usize| format!("[{}]", vec!["1"; n].join(","));
    assert_eq!(count(&array(255)), 511);
    assert_eq!(count(&array(256)), 1);
    assert_eq!(count("{"), 1);
    assert_eq!(count(r#"{"a.b":2,"a":{"b":false}}"#), 1);
    assert_eq!(count(&format!("[1{}]", ",null".repeat(256))), 1);
    assert_eq!(count(&format!("[1{}]", ",null".repeat(255))), 3);
    assert_eq!(count(&format!("{}1{}", "[".repeat(25), "]".repeat(25))), 1);
    let single = config(mapping);
    assert_eq!(
        single
            .acquisition("s", &Publish::new("meter", QoS::AtMostOnce, array(256)))
            .unwrap()
            .measurements
            .len(),
        256
    );
    assert!(
        single
            .acquisition("s", &Publish::new("meter", QoS::AtMostOnce, array(257)))
            .is_none()
    );
}

#[test]
fn time_requires_a_json_field_and_json_extraction() {
    for selector in ["$(VALUE)", "$(JSON:)", "$(JSON:a..b)", "$(JSON:a)$(JSON:b)"] {
        let err=decode(&format!("mqttHost: mqtt\nsubscribe:\n- topics: [meter]\n  metric: x\n  extract: JSON\n  time: '{selector}'")).err().unwrap();
        assert_eq!(err[0].path, "sources[0].subscribe[0].time");
    }
    for field in ["time: $(JSON:Time)", "unit: $(JSON:KEY)"] {
        let errors = decode(&format!(
            "mqttHost: mqtt\nsubscribe:\n- topics: [meter]\n  metric: x\n  {field}"
        ))
        .err()
        .unwrap();
        assert_eq!(
            errors[0].path,
            format!(
                "sources[0].subscribe[0].{}",
                field.split_once(':').unwrap().0
            )
        );
    }
}

#[test]
fn direct_and_iterated_entries_share_one_document_in_declaration_order() {
    let c = config(
        r#"- topics: [meter/+]
  extract: JSON
  time: $(JSON:Time)
  unit: W
  labels: {meter: '$(TOPIC:2)', field: '$(KEY)', model: '$(JSON:meta.model)'}
  metrics:
    - name: first
      value: $(JSON:ENERGY.Power)
      labels: {field: power}
    - name: auto.$(KEY)
      time: $(JSON:meta.Time)
      unit: $(JSON:meta.unit)
    - name: last
      value: $(JSON:$.KEY)
      labels: {field: realKey}
    - name: repeated
      value: $(JSON:ENERGY.Power)
"#,
    );
    let p = Publish::new(
        "meter/01",
        QoS::AtLeastOnce,
        r#"{"Time":"2024-01-01T00:00:00Z","ENERGY":{"Power":0},"KEY":18446744073709551615,"meta":{"model":"S","unit":"V","Time":"2024-01-01T00:00:01Z"}}"#,
    );
    let m = c.acquisition("mqtt", &p).unwrap().measurements;
    assert_eq!(
        m.iter().map(|s| s.key.name.0.as_str()).collect::<Vec<_>>(),
        [
            "first",
            "auto.ENERGY.Power",
            "auto.KEY",
            "last",
            "repeated",
            "repeated"
        ]
    );
    assert!(
        m.iter()
            .all(|s| s.key.labels["meter"] == "01" && s.key.labels["model"] == "S")
    );
    assert_eq!(m[0].key.labels["field"], "power");
    assert_eq!(m[0].unit.as_deref(), Some("W"));
    assert_eq!(m[1].unit.as_deref(), Some("V"));
    assert_eq!(m[1].timestamp, m[0].timestamp + Duration::from_secs(1));
    assert_eq!(m[0].timestamp, m[3].timestamp);
    assert_eq!(m[3].value, Value::from(u64::MAX));
    assert_eq!(m[5].key.labels["field"], "KEY");
    assert_eq!(m[5].value, Value::from(0_i64));
}

#[test]
fn shorthand_and_list_use_the_same_defaults_and_evaluation() {
    for spec in [
        "metric: x\n  value: $(JSON:a.1)",
        "metrics: [{name: x, value: '$(JSON:a.1)'}]",
    ] {
        let c = config(&format!("- topics: [x]\n  extract: JSON\n  {spec}"));
        let input = |v: &str| c.acquisition("s", &Publish::new("x", QoS::AtMostOnce, v));
        let m = input(r#"{"a":["1.5",7],"unrelated":4}"#)
            .unwrap()
            .measurements;
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].value, "1.5".parse::<Value>().unwrap());
        assert!(input(r#"{"a":[null,7]}"#).is_none());
    }
    let c = config("- topics: [x]\n  metrics: [{name: a}, {name: b, value: '$(PAYLOAD)'}]");
    let m = c
        .acquisition("s", &Publish::new("x", QoS::AtMostOnce, "72"))
        .unwrap()
        .measurements;
    assert_eq!(m.len(), 2);
    assert!(m.iter().all(|s| s.value == Value::from(72_i64)));
}

#[test]
fn ambiguous_and_empty_mappings_fail_at_the_subscription() {
    for (spec, field) in [
        ("metric: x\n  metrics: [{name: y}]", "metrics"),
        ("metrics: []", "metrics"),
        ("value: 2", "metrics"),
        ("value: 2\n  metrics: [{name: y}]", "value"),
        ("metrics: [{value: 2}]", "metrics[0].name"),
        (
            "metrics: [{name: x, value: '$(JSON:a..b)'}]",
            "metrics[0].value",
        ),
    ] {
        let errors = decode(&format!(
            "mqttHost: mqtt\nsubscribe:\n- topics: [x]\n  {spec}"
        ))
        .err()
        .unwrap();
        assert_eq!(errors[0].path, format!("sources[0].subscribe[0].{field}"));
    }
}

#[test]
fn label_diagnostics_mark_the_offending_value() {
    let errors = decode("mqttHost: mqtt\nsubscribe:\n- topics: [meter]\n  metrics:\n    - name: x\n      labels:\n        type: test\n        room: $(JSON:x)\n        id: $(TOPIC:2)").err().unwrap();
    assert_eq!(errors.len(), 2);
    for (key, line) in [("room", 8), ("id", 9)] {
        assert!(errors.iter().any(|e| e.line == line
            && e.path == format!("sources[0].subscribe[0].metrics[0].labels.{key}")));
    }
}

#[test]
fn list_diagnostics_point_at_each_invalid_mapping_field() {
    let errors=decode("mqttHost: mqtt\nsubscribe:\n- topics: [meter]\n  metrics:\n    - name: ok\n    - name: ''\n    - name: z\n      value: bad\n    - name: x\n      unit: $(JSON:field)\n      time: $(JSON:Time)\n    - name: $(TOPIC:2)").err().unwrap();
    let marks: Vec<_> = errors
        .iter()
        .map(|e| {
            (
                e.line,
                e.path
                    .strip_prefix("sources[0].subscribe[0].metrics")
                    .unwrap(),
            )
        })
        .collect();
    for mark in [
        (6, "[1].name"),
        (8, "[2].value"),
        (10, "[3].unit"),
        (11, "[3].time"),
        (12, "[4].name"),
    ] {
        assert!(marks.contains(&mark), "{marks:?}");
    }
}

#[test]
fn explicit_heating_sized_lists_do_not_multiply_by_leaf_count() {
    let mut mappings = String::new();
    for (index, count) in [35, 14, 4, 22, 5].into_iter().enumerate() {
        mappings.push_str(&format!("- topics: [device/{index}]\n  extract: JSON\n  labels: {{source: '$(TOPIC:2)'}}\n  metrics:\n"));
        for n in 0..count {
            mappings.push_str(&format!("    - name: reading\n      value: $(JSON:v{n})\n      labels: {{parameter: v{n}}}\n"));
        }
    }
    let c = config(&mappings);
    let payload: serde_json::Value = (0..35)
        .map(|i| (format!("v{i}"), serde_json::Value::from(i)))
        .collect();
    for (index, count) in [35, 14, 4, 22, 5].into_iter().enumerate() {
        let batch = c
            .acquisition(
                "mqtt",
                &Publish::new(
                    format!("device/{index}"),
                    QoS::AtLeastOnce,
                    payload.to_string(),
                ),
            )
            .unwrap();
        assert_eq!(batch.measurements.len(), count);
        for (i, sample) in batch.measurements.iter().enumerate() {
            assert_eq!(sample.key.labels["source"], index.to_string());
            assert_eq!(sample.key.labels["parameter"], format!("v{i}"));
            assert_eq!(sample.value, Value::from(i as i64));
        }
    }
}

#[test]
fn explicit_root_escapes_the_legacy_key_and_selects_packet_time() {
    let c = config(
        "- topics: [m]\n  extract: JSON\n  metric: x\n  value: $(JSON:$.KEY)\n  time: $(JSON:$.Time)",
    );
    let m = c
        .acquisition(
            "s",
            &Publish::new(
                "m",
                QoS::AtMostOnce,
                r#"{"$":{"Time":"2024-01-01T00:00:00Z"},"KEY":2,"Time":"2025-01-01T00:00:00Z"}"#,
            ),
        )
        .unwrap()
        .measurements;
    assert_eq!(m.len(), 1);
    assert_eq!(
        m[0].timestamp,
        std::time::UNIX_EPOCH + Duration::from_secs(1735689600)
    );
}

#[test]
fn oversize_and_null_fields_skip_only_dependent_entries() {
    let c = config(
        r#"- topics: [x]
  extract: JSON
  metrics:
    - {name: normal, value: '$(JSON:ok)'}
    - {name: extra, value: '$(JSON:ok)', labels: {id: '$(JSON:id)'}}
    - {name: other, value: '$(JSON:missing)'}"#,
    );
    for id in ["null".to_string(), format!("\"{}\"", "a".repeat(257))] {
        let p = Publish::new("x", QoS::AtMostOnce, format!(r#"{{"ok":2,"id":{id}}}"#));
        let m = c.acquisition("s", &p).unwrap().measurements;
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].key.name.0, "normal");
    }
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
