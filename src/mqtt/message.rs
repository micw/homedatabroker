//! MESSAGE is a separate, byte-preserving path. Validation never rewrites an event.
use super::{Extract, Filter, Level, Retained, Subscription};
use hdb_config::{Config, Cursor, Errors, Fields, Record};
use rumqttc::QoS;
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Value, value::RawValue};
use std::collections::BTreeMap;

const MAX_BYTES: usize = 8192;

pub(super) struct Mapping {
    pub(super) name: String,
    max_bytes: usize,
    validate: Option<Validator>,
}

#[derive(Config)]
struct Input {
    topics: Vec<Filter>,
    #[config(default = Level(QoS::AtMostOnce))]
    qos: Level,
    #[config(default = Retained::Ignore)]
    retained: Retained,
    message: String,
    max_payload_bytes: Option<String>,
    validate: Option<Validator>,
}

pub(super) fn decode(fields: Fields<'_>, errors: &mut Errors) -> Option<Subscription> {
    let topics = fields.location("topics");
    let qos = fields.location("qos");
    let retained = fields.location("retained");
    let name = fields.location("message");
    let limit = fields.location("maxPayloadBytes");
    let input = Input::decode_fields(fields, errors)?;
    if !matches!(input.topics.as_slice(), [Filter(t)] if !t.is_empty()
        && !t.contains(['+', '#']) && !t.starts_with("$share/") && !t.starts_with("$queue/"))
    {
        topics.error(errors, "MESSAGE requires one literal MQTT topic");
    }
    if input.qos.0 != QoS::AtMostOnce {
        qos.error(errors, "MESSAGE requires QoS 0");
    }
    if !matches!(input.retained, Retained::Ignore) {
        retained.error(errors, "MESSAGE requires retained: ignore");
    }
    if !(1..=64).contains(&input.message.len())
        || !input
            .message
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        name.error(
            errors,
            "expected 1 to 64 ASCII letters, digits, underscores, dots or hyphens",
        );
    }
    let max_bytes = match input.max_payload_bytes {
        None => MAX_BYTES,
        Some(text) => match text.parse::<usize>() {
            Ok(n @ 1..=MAX_BYTES) if text.bytes().all(|b| b.is_ascii_digit()) => n,
            _ => {
                limit.error(errors, "expected 1 to 8192 payload bytes");
                return None;
            }
        },
    };
    Some(Subscription {
        topics: input.topics,
        qos: input.qos,
        retained: input.retained,
        extract: Extract::Message,
        metrics: Vec::new(),
        message: Some(Mapping {
            name: input.message,
            max_bytes,
            validate: input.validate,
        }),
    })
}

struct Validator {
    kind: String,
    origin: String,
}

impl Config for Validator {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let mut fields = c.fields(errors)?;
        let kind_at = fields.location("type");
        let origin_at = fields.location("originId");
        let kind = fields.read::<String>("type", errors);
        let origin = fields.read::<String>("originId", errors);
        fields.finish(errors);
        let kind = kind?;
        if !matches!(kind.as_str(), "meshcorePacket" | "meshcoreStatus") {
            kind_at.error(errors, "expected meshcorePacket or meshcoreStatus");
        }
        let origin = origin?;
        if origin.len() != 64
            || !origin
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase())
        {
            origin_at.error(errors, "expected 64 uppercase hexadecimal digits");
        }
        Some(Self { kind, origin })
    }
}

impl Mapping {
    pub(super) fn validator(&self) -> Option<(&str, &str)> {
        self.validate
            .as_ref()
            .map(|v| (v.kind.as_str(), v.origin.as_str()))
    }

    pub(super) fn accepts(&self, payload: &[u8]) -> bool {
        if payload.len() > self.max_bytes {
            return false;
        }
        let Some((kind, origin)) = self.validator() else {
            return true;
        };
        let Ok(Unique(body)) = serde_json::from_slice(payload) else {
            return false;
        };
        if body["origin_id"] != origin || !body["origin"].is_string() {
            return false;
        }
        match kind {
            "meshcoreStatus" => matches!(body["status"].as_str(), Some("online" | "offline")),
            "meshcorePacket" => {
                body["type"] == "PACKET"
                    && body["raw"].as_str().is_some_and(|raw| {
                        (4..=510).contains(&raw.len())
                            && raw.len().is_multiple_of(2)
                            && raw.bytes().all(|b| b.is_ascii_hexdigit())
                    })
                    && (body["direction"] == "rx"
                        || (body["direction"] == "tx"
                            && (body["packet_type"] == "4"
                                || (body["packet_type"].is_number() && exact_four(payload)))))
            }
            _ => false,
        }
    }
}

// serde_json::Value normally collapses duplicate object keys. Check every object,
// including those in unknown fields and arrays, before forwarding the original.
struct Unique(Value);
impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(UniqueVisitor).map(Self)
    }
}
struct UniqueVisitor;
impl<'de> Visitor<'de> for UniqueVisitor {
    type Value = Value;
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("JSON with unique object keys")
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut object = serde_json::Map::new();
        while let Some((key, Unique(value))) = map.next_entry()? {
            if object.insert(key, value).is_some() {
                return Err(serde::de::Error::custom("duplicate member"));
            }
        }
        Ok(Value::Object(object))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        // Arrays are never valid in the checked fields; only validate their content.
        while seq.next_element::<Unique>()?.is_some() {}
        Ok(Value::Null)
    }
    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_bool<E>(self, value: bool) -> Result<Value, E> {
        Ok(value.into())
    }
    fn visit_str<E>(self, value: &str) -> Result<Value, E> {
        Ok(value.into())
    }
    fn visit_f64<E>(self, value: f64) -> Result<Value, E> {
        Ok(value.into())
    }
    fn visit_i64<E>(self, value: i64) -> Result<Value, E> {
        Ok(value.into())
    }
    fn visit_u64<E>(self, value: u64) -> Result<Value, E> {
        Ok(value.into())
    }
}

// Unique has checked the bounded document, but its f64 can round a nearby
// decimal to four. Compare the original coefficient and exponent instead.
fn exact_four(payload: &[u8]) -> bool {
    let Ok(fields) = serde_json::from_slice::<BTreeMap<String, &RawValue>>(payload) else {
        return false;
    };
    let Some(number) = fields.get("packet_type") else {
        return false;
    };
    let text = number.get();
    let (mantissa, exponent) = text.split_once(['e', 'E']).unwrap_or((text, "0"));
    let fraction = mantissa.split_once('.').map_or(0, |(_, part)| part.len());
    let digits = mantissa.replace('.', "");
    let trailing = digits.len() - digits.trim_end_matches('0').len();
    digits.trim_matches('0') == "4"
        && exponent.parse::<isize>().ok() == Some(fraction as isize - trailing as isize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mqtt::{Mqtt, tests::config};
    use crate::runtime::metrics::Source;
    use rumqttc::Publish;
    use std::path::Path;

    const ID: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

    fn valid(subscriptions: &str) -> bool {
        let yaml = format!("mqttHost: localhost\nsubscribe:\n{subscriptions}");
        let node = hdb_config::yaml::parse(&yaml).unwrap();
        let mut errors = Errors::default();
        let mqtt = Mqtt::decode(
            Cursor {
                file: Path::new("test.yaml"),
                path: "test".into(),
                node: &node,
            },
            &mut errors,
        );
        errors
            .finish(mqtt)
            .is_ok_and(|plan| plan.is_some_and(|mqtt| mqtt.validate().is_ok()))
    }

    #[test]
    fn disjoint_schema_and_limits() {
        let base = "- topics: [a]\n  extract: MESSAGE\n  message: events";
        assert!(valid(base));
        assert!(valid(&format!(
            "{base}\n  maxPayloadBytes: 8192\n  qos: 0\n  retained: ignore"
        )));
        assert!(!valid(&format!("{base}\n{base}")));
        assert!(!valid("- topics: [a]\n  metric: x\n  message: events"));
        assert!(!valid("- topics: [a]\n  extract: MESSAGE"));
        for topics in [
            "[]",
            "[a, b]",
            "['a/#']",
            "['+']",
            "['$share/group/a']",
            "['$queue/a']",
        ] {
            assert!(!valid(&base.replace("[a]", topics)), "{topics}");
        }
        for extra in [
            "metric: x",
            "metrics: [{name: x}]",
            "value: 1",
            "valueMap: {a: 1}",
            "time: $(JSON:x)",
            "unit: W",
            "labels: {}",
            "retained: accept",
            "qos: 1",
            "qos: 2",
            "maxPayloadBytes: 0",
            "maxPayloadBytes: 8193",
            "validate: {}",
            "validate: {type: meshcorePacket, originId: A}",
        ] {
            assert!(!valid(&format!("{base}\n  {extra}")), "{extra}");
        }
        for name in ["''", "'$(TOPIC:1)'", "'+'", &"a".repeat(65)] {
            assert!(!valid(&base.replace("events", name)));
        }
        let checked = format!("{base}\n  validate: {{type: meshcorePacket, originId: {ID}}}");
        assert!(valid(&checked));
        assert!(!valid(&checked.replace(ID, &ID.to_ascii_lowercase())));
        assert!(!valid(&checked.replace("meshcorePacket", "packet")));
    }

    #[test]
    fn message_bytes_retention_exact_topic_and_numeric_isolation() {
        let mqtt = config(
            "- {topics: [a], extract: MESSAGE, message: bytes}\n- {topics: [a], extract: MESSAGE, message: small, maxPayloadBytes: 1}\n- {topics: ['+'], metric: meter}",
        );
        assert_eq!(mqtt.filters()[0].qos, QoS::AtMostOnce);
        assert_eq!(mqtt.filters()[1].qos, QoS::ExactlyOnce);
        let stats = Source::default();
        let dispatch = |topic: &str, retain: bool, bytes: Vec<u8>| {
            let mut publish = Publish::new(topic.to_owned(), QoS::AtMostOnce, bytes);
            publish.retain = retain;
            let mut out = vec![];
            mqtt.dispatch("test", &publish, &stats, &mut |source, name, payload| {
                assert_eq!(source, "test");
                assert_eq!(payload, publish.payload);
                out.push(name.to_owned());
            });
            out
        };
        assert_eq!(dispatch("a", false, vec![]), ["bytes", "small"]);
        assert_eq!(dispatch("a", false, vec![0xff]), ["bytes", "small"]);
        assert!(dispatch("a", true, vec![1]).is_empty());
        assert!(dispatch("a/b", false, vec![1]).is_empty());
        // Both live packets failed numeric decoding but still reached both messages.
        assert_eq!(stats.decode_errors(), 2);
        assert_eq!(dispatch("a", false, vec![0; MAX_BYTES]), ["bytes"]);
        assert_eq!(stats.decode_errors(), 3);
        // Two MESSAGE limits and numeric decoding fail on the same publication.
        assert!(dispatch("a", false, vec![0; MAX_BYTES + 1]).is_empty());
        assert_eq!(stats.decode_errors(), 4);
        let publish = Publish::new("a", QoS::AtMostOnce, "123");
        let batch = mqtt
            .dispatch("test", &publish, &stats, &mut |_, name, _| {
                assert_eq!(name, "bytes");
            })
            .unwrap();
        assert_eq!(batch.measurements.len(), 1);
        assert_eq!(stats.decode_errors(), 5); // Only the small message failed.
    }

    #[test]
    fn multiple_message_failures_count_once_with_or_without_numeric_failure() {
        let mqtt = config(
            "- {topics: [a], extract: MESSAGE, message: x, maxPayloadBytes: 1}\n- {topics: [a], extract: MESSAGE, message: y, maxPayloadBytes: 2}\n- {topics: [a], metric: meter}",
        );
        let stats = Source::default();
        for (text, expected_errors, has_batch) in [("123", 1, true), ("bad", 2, false)] {
            let publish = Publish::new("a", QoS::AtMostOnce, text);
            let batch = mqtt.dispatch("test", &publish, &stats, &mut |_, _, _| {
                panic!("oversized message was forwarded")
            });
            assert_eq!(batch.is_some(), has_batch);
            assert_eq!(stats.decode_errors(), expected_errors);
        }
    }

    #[test]
    fn packet_and_status_are_distinct_and_fail_closed() {
        let mqtt = config(&format!(
            "- topics: [a]\n  extract: MESSAGE\n  message: packets\n  validate: {{type: meshcorePacket, originId: {ID}}}\n- topics: [b]\n  extract: MESSAGE\n  message: status\n  validate: {{type: meshcoreStatus, originId: {ID}}}"
        ));
        let packet = mqtt.subscribe[0].message.as_ref().unwrap();
        let status = mqtt.subscribe[1].message.as_ref().unwrap();
        let event = |fields: &str| format!(r#"{{"origin_id":"{ID}","origin":"test",{fields}}}"#);
        let rx = event(r#""type":"PACKET","raw":"00Af","direction":"rx""#);
        assert!(packet.accepts(rx.as_bytes()));
        assert!(!status.accepts(rx.as_bytes()));
        assert!(packet.accepts(rx.replace("00Af", &"aa".repeat(255)).as_bytes()));
        for raw in ["AB", "ABCDE", "00GG", &"aa".repeat(256)] {
            assert!(!packet.accepts(rx.replace("00Af", raw).as_bytes()));
        }
        let tx = rx.replace("rx", "tx");
        assert!(!packet.accepts(tx.as_bytes()));
        for (typ, ok) in [
            ("4", true),
            ("4.0", true),
            ("4e0", true),
            ("40.00e-1", true),
            ("0.0040E+3", true),
            ("4.000000000000000001", false),
            ("3.999999999999999999", false),
            ("40e0", false),
            (r#"4,"packet_\u0074ype":4"#, false),
            (r#"4,"unknown":[{"k":1,"k":1}]"#, false),
            (r#""4.0""#, false),
            (r#""4""#, true),
            ("3", false),
            ("[4]", false),
            ("null", false),
        ] {
            assert_eq!(
                packet.accepts(
                    tx.replace("}", &format!(r#", "packet_type":{typ}}}"#))
                        .as_bytes()
                ),
                ok
            );
        }
        let online = event(r#""status":"online""#);
        assert!(status.accepts(online.as_bytes()));
        assert!(status.accepts(online.replace("online", "offline").as_bytes()));
        assert!(!packet.accepts(online.as_bytes()));
        for bad in [
            online.replace("online", "other"),
            online.replace(ID, "X"),
            online.replace("\"test\"", "true"),
            event(r#""status":"online","statu\u0073":"online""#),
            event(r#""status":"online","unknown":[{"k":1,"k":1}]"#),
            format!("{online} trailing"),
            "[]".into(),
        ] {
            assert!(!status.accepts(bad.as_bytes()));
        }
        assert!(!status.accepts(&[0xff]));
        let nested = format!("{}0{}", "[".repeat(2000), "]".repeat(2000));
        assert!(!status.accepts(event(&format!(r#""status":"online","x":{nested}"#)).as_bytes()));

        let original = format!(" \n{online}\n");
        let publish = Publish::new("b", QoS::AtMostOnce, original.clone());
        let mut forwarded = None;
        mqtt.dispatch(
            "s",
            &publish,
            &Source::default(),
            &mut |_, name, payload| {
                assert_eq!(name, "status");
                forwarded = Some(payload);
            },
        );
        assert_eq!(forwarded.as_deref(), Some(original.as_bytes()));
    }
}
