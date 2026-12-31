//! Literal JSON projections of one aggregation snapshot. Empty bytes clear retained state.
use super::{MAX_FIELD, MAX_PACKET, MAX_TOPIC};
use crate::measurement::Value;
use bigdecimal::{BigDecimal, RoundingMode, Signed, num_bigint::BigInt};
use hdb_config::{Config, Cursor, Errors, yaml::Kind};
use std::collections::{BTreeMap, HashMap};

// Leave room for the largest fixed header, topic length and QoS 1 packet ID.
const MAX_PAYLOAD: usize = MAX_PACKET - MAX_TOPIC - 16;
const MAX_PLACES: i64 = 12;

pub(super) struct Message {
    pub(super) topic: String,
    require_sources: Vec<Source>,
    fields: BTreeMap<String, Field>,
}

struct Field {
    source: Source,
    required: bool,
    gate: Option<Gate>,
    format: Format,
}

enum Format {
    Number {
        divide: Option<Decimal>,
        round: Option<(i64, RoundingMode)>,
    },
    Compass,
}

#[derive(Config)]
struct Gate {
    source: Source,
    value: Decimal,
}

struct Source(String);
impl Config for Source {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let text = c.scalar(errors)?;
        if let Some((source, metric)) = text.split_once('.')
            && [source, metric]
                .iter()
                .all(|s| !s.trim().is_empty() && s.len() <= MAX_FIELD)
        {
            return Some(Self(text.to_owned()));
        }
        c.error(
            errors,
            "expected sourceId.metricName with each part 1 to 256 bytes",
        );
        None
    }
}

struct Decimal(Value);
impl Config for Decimal {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        c.scalar(errors)?
            .parse()
            .map(Self)
            .map_err(|why| c.error(errors, why))
            .ok()
    }
}

impl Config for Message {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let mut f = c.fields(errors)?;
        let at = f.location("topic");
        let topic = f.non_empty::<String>("topic", errors).filter(|s| {
            if s.len() > MAX_TOPIC || s.contains('\0') || !rumqttc::valid_topic(s) {
                at.error(
                    errors,
                    "expected a literal MQTT topic of at most 1024 bytes",
                );
                return false;
            }
            true
        });
        let at = f.location("format");
        let format = f.read::<String>("format", errors).filter(|s| {
            if s != "JSON" {
                at.error(errors, "expected JSON");
                return false;
            }
            true
        });
        let at = f.location("requireSources");
        let require_sources = f.read::<Option<Vec<Source>>>("requireSources", errors);
        if let Some(Some(sources)) = &require_sources
            && !(1..=32).contains(&sources.len())
        {
            at.error(errors, "expected 1 to 32 required sources");
        }
        let fields = f.read::<Projection>("fields", errors);
        f.finish(errors);
        format?;
        Some(Self {
            topic: topic?,
            require_sources: require_sources?.unwrap_or_default(),
            fields: fields?.0,
        })
    }
}

struct Projection(BTreeMap<String, Field>);
impl Config for Projection {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let Kind::Mapping(entries) = &c.node.kind else {
            c.error(errors, "expected a mapping");
            return None;
        };
        if !(1..=32).contains(&entries.len()) {
            c.error(errors, "expected 1 to 32 JSON fields");
            return None;
        }
        let mut fields = BTreeMap::new();
        for (key, value) in entries {
            let at = c.child(key, c.path.clone());
            let field = Field::decode(c.child(value, c.path.clone()), errors);
            if let Some(name) = at.scalar(errors) {
                if name.trim().is_empty() || name.len() > 64 {
                    at.error(errors, "expected a nonblank JSON key of at most 64 bytes");
                } else if let Some(field) = field
                    && fields.insert(name.to_owned(), field).is_some()
                {
                    at.error(errors, "duplicate JSON key");
                }
            }
        }
        (fields.len() == entries.len()).then_some(Self(fields))
    }
}

impl Config for Field {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let mut f = c.fields(errors)?;
        let source = f.read("source", errors);
        let required = f.read_or("required", errors, || false);
        let gate = f.read("whenAtLeast", errors);
        let format = if let Some(at) = f.take("format") {
            match at.scalar(errors) {
                Some("compass16") => Some(Format::Compass),
                Some(_) => {
                    at.error(errors, "expected compass16");
                    None
                }
                None => None,
            }
        } else {
            let at = f.location("divide");
            let divide = f.read::<Option<Decimal>>("divide", errors).filter(|n| {
                if n.as_ref().is_some_and(|v| !v.0.decimal().is_positive()) {
                    at.error(errors, "expected a positive divisor");
                    return false;
                }
                true
            });
            let round = f.take("round").and_then(|at| {
                let text = at.scalar(errors)?;
                match text.parse::<i64>() {
                    Ok(n @ 0..=MAX_PLACES) => Some(n),
                    _ => {
                        at.error(errors, "expected 0 to 12 decimal places");
                        None
                    }
                }
            });
            let round = round.map(|places| {
                let mode = match f.take("rounding") {
                    None => RoundingMode::HalfEven,
                    Some(at) => match at.scalar(errors) {
                        Some("halfUp") => RoundingMode::HalfUp,
                        Some("halfEven") | None => RoundingMode::HalfEven,
                        Some(_) => {
                            at.error(errors, "expected halfEven or halfUp");
                            RoundingMode::HalfEven
                        }
                    },
                };
                (places, mode)
            });
            divide.map(|divide| Format::Number { divide, round })
        };
        f.finish(errors);
        Some(Self {
            source: source?,
            required: required?,
            gate: gate?,
            format: format?,
        })
    }
}

impl Message {
    pub(super) fn references(&self) -> impl Iterator<Item = &str> {
        self.require_sources
            .iter()
            .map(|s| s.0.as_str())
            .chain(self.fields.values().flat_map(|field| {
                std::iter::once(field.source.0.as_str())
                    .chain(field.gate.iter().map(|gate| gate.source.0.as_str()))
            }))
    }

    pub(super) fn render(&self, values: &HashMap<String, Value>) -> Vec<u8> {
        if self
            .require_sources
            .iter()
            .any(|source| !values.contains_key(&source.0))
        {
            return Vec::new();
        }
        let mut json = vec![b'{'];
        for (name, field) in &self.fields {
            let value = values.get(&field.source.0).filter(|_| {
                field.gate.as_ref().is_none_or(|gate| {
                    values
                        .get(&gate.source.0)
                        .is_some_and(|v| v.decimal() >= gate.value.0.decimal())
                })
            });
            let Some(value) = value else {
                if field.required {
                    return Vec::new();
                }
                continue;
            };
            if json.len() > 1 {
                json.push(b',');
            }
            if serde_json::to_writer(&mut json, name).is_err() {
                return Vec::new();
            }
            json.push(b':');
            match &field.format {
                Format::Compass => {
                    json.push(b'"');
                    json.extend_from_slice(compass(value.decimal()).as_bytes());
                    json.push(b'"');
                }
                Format::Number { divide, round } => {
                    let n = number(value.decimal(), divide.as_ref(), *round);
                    json.extend_from_slice(n.to_plain_string().as_bytes());
                }
            }
            if json.len() >= MAX_PAYLOAD {
                return Vec::new();
            }
        }
        if json.len() == 1 {
            return Vec::new();
        }
        json.push(b'}');
        json
    }
}

fn number(
    value: &BigDecimal,
    divide: Option<&Decimal>,
    round: Option<(i64, RoundingMode)>,
) -> BigDecimal {
    let Some(divide) = divide else {
        return match round {
            Some((places, mode)) => value.with_scale_round(places, mode),
            None => value.normalized(),
        };
    };
    // Scale *before* division. BigDecimal's precision-limited quotient can lose
    // low digits on large counters or double-round a value near a tie.
    let (places, mode) = round.unwrap_or((MAX_PLACES, RoundingMode::HalfEven));
    let (mut n, ns) = value.as_bigint_and_exponent();
    let (mut d, ds) = divide.0.decimal().as_bigint_and_exponent();
    let shift = ds - ns + places; // ADR 0010: at most 2060 powers of ten.
    if shift >= 0 {
        n *= BigInt::from(10).pow(shift as u32);
    } else {
        d *= BigInt::from(10).pow((-shift) as u32);
    }
    let mut q = &n / &d;
    let twice = (&n % &d).abs() * 2u32;
    if twice > d || (twice == d && (matches!(mode, RoundingMode::HalfUp) || q.bit(0))) {
        q += if n.is_negative() { -1 } else { 1 };
    }
    let result = BigDecimal::new(q, places);
    if round.is_some() {
        result
    } else {
        result.normalized()
    }
}

fn compass(degrees: &BigDecimal) -> &'static str {
    const DIRECTIONS: [&str; 16] = [
        "N", "NNE", "NE", "ENE", "E", "ESE", "SE", "SSE", "S", "SSW", "SW", "WSW", "W", "WNW",
        "NW", "NNW",
    ];
    // Quarter-degrees make 11.25° and 22.5° integer boundaries. As in
    // weather-state-publisher, an exact half-sector goes clockwise.
    let mut angle = (degrees * 4i32 + BigDecimal::from(45)) % BigDecimal::from(1440);
    if angle.is_negative() {
        angle += BigDecimal::from(1440);
    }
    let sector = (1..16).take_while(|i| angle >= i * 90).count();
    DIRECTIONS[sector]
}

#[cfg(test)]
mod tests {
    use super::*;
    use hdb_config::yaml;

    fn decode(text: &str) -> Option<Message> {
        let node = yaml::parse(text).unwrap();
        let mut errors = Errors::default();
        let cursor = Cursor {
            node: &node,
            file: "synthetic.yaml".as_ref(),
            path: "messages[0]".into(),
        };
        let message = Message::decode(cursor, &mut errors);
        errors.finish(message).ok().flatten()
    }

    fn message(fields: &str) -> Message {
        decode(&format!("topic: test\nformat: JSON\nfields: {{{fields}}}")).unwrap()
    }

    #[test]
    fn wind_gate_uses_unrounded_source_and_required_absence_clears() {
        let msg = message("speed_kn: {source: display.speed, divide: 1.852, round: 0, required: true},
            direction: {source: display.dir, format: compass16, whenAtLeast: {source: display.speed, value: 1.852}}");
        assert_eq!(
            msg.references().collect::<Vec<_>>(),
            ["display.dir", "display.speed", "display.speed"]
        );
        let mut values = HashMap::from([("display.dir".to_owned(), "337.5".parse().unwrap())]);
        assert!(msg.render(&values).is_empty());
        values.insert(
            "display.speed".into(),
            "1.851999999999999999999".parse().unwrap(),
        );
        assert_eq!(msg.render(&values), br#"{"speed_kn":1}"#);
        values.insert("display.speed".into(), "1.852".parse().unwrap());
        assert_eq!(msg.render(&values), br#"{"direction":"NNW","speed_kn":1}"#);
        values.remove("display.dir");
        assert_eq!(msg.render(&values), br#"{"speed_kn":1}"#);
    }

    #[test]
    fn exact_json_numbers_escaped_keys_and_single_half_even_rounding() {
        let msg = message(
            r#"'z"': {source: a.z}, a: {source: a.x, round: 1}, b: {source: a.y, divide: 2, round: 0}, c: {source: a.x, divide: 3}"#,
        );
        assert!(msg.render(&HashMap::new()).is_empty());
        let mut values = HashMap::from([
            ("a.x".into(), "-1.25".parse().unwrap()),
            ("a.y".into(), "18014398509481987".parse().unwrap()),
            ("a.z".into(), "9007199254740993.12500".parse().unwrap()),
        ]);
        assert_eq!(
            msg.render(&values),
            br#"{"a":-1.2,"b":9007199254740994,"c":-0.416666666667,"z\"":9007199254740993.125}"#
        );
        values.clear();
        let zeros = "0".repeat(150);
        values.insert("a.y".into(), format!("-2{zeros}3").parse().unwrap());
        assert_eq!(
            msg.render(&values),
            format!("{{\"b\":-1{zeros}2}}").as_bytes()
        );
    }

    #[test]
    fn raw_direction_must_be_fresh_even_when_weighted_direction_is_undefined() {
        let msg = decode(
            "topic: wind\nformat: JSON\nrequireSources: [s.raw]\nfields:
          speed: {source: s.speed, divide: 1.852, round: 0, rounding: halfUp}
          direction: {source: s.dir, format: compass16}",
        )
        .unwrap();
        assert!(msg.references().any(|name| name == "s.raw"));
        let mut values = HashMap::from([("s.speed".into(), "0.926".parse().unwrap())]);
        assert!(msg.render(&values).is_empty());
        values.insert("s.raw".into(), Value::from(0_i64));
        assert_eq!(msg.render(&values), br#"{"speed":1}"#);
        values.remove("s.raw");
        values.insert("s.dir".into(), Value::from(90_i64));
        assert!(msg.render(&values).is_empty());
    }

    #[test]
    fn half_up_is_opt_in_for_numeric_ties() {
        let msg = message(
            "a: {source: s.x, round: 0}, b: {source: s.x, round: 0, rounding: halfUp},
            c: {source: s.x, round: 0, divide: 5, rounding: halfEven},
            d: {source: s.x, round: 0, divide: 5, rounding: halfUp}",
        );
        let values = HashMap::from([("s.x".into(), "-2.5".parse().unwrap())]);
        assert_eq!(msg.render(&values), br#"{"a":-2,"b":-3,"c":0,"d":-1}"#);
    }

    #[test]
    fn compass_wraps_and_half_sectors_go_clockwise() {
        for (text, expected) in [
            ("11.24999999999999999999", "N"),
            ("11.25", "NNE"),
            ("-11.25", "N"),
            ("-11.251", "NNW"),
            ("-450", "W"),
            ("720", "N"),
            ("9e2", "S"),
        ] {
            assert_eq!(compass(&text.parse().unwrap()), expected, "{text}");
        }
    }

    #[test]
    fn rejects_invalid_schema_topics_and_transforms() {
        for topic in [
            "".to_owned(),
            "a/+".into(),
            "a/#".into(),
            "a\\0b".into(),
            "a".repeat(1025),
        ] {
            assert!(
                decode(&format!(
                    "topic: \"{topic}\"\nformat: JSON\nfields: {{x: {{source: s.x}}}}"
                ))
                .is_none()
            );
        }
        for sources in [String::new(), "bad".into(), vec!["s.x"; 33].join(", ")] {
            assert!(decode(&format!("topic: t\nformat: JSON\nrequireSources: [{sources}]\nfields: {{x: {{source: s.x}}}}")).is_none());
        }
        for body in [
            "fields: {x: {source: s.x}}",
            "format: RAW\nfields: {x: {source: s.x}}",
            "format: JSON\nfields: {}",
            "format: JSON\nfields: {x: {source: s.x}, x: {source: s.y}}",
            "format: JSON\nfields: {'': {source: s.x}}",
        ] {
            assert!(decode(&format!("topic: t\n{body}")).is_none());
        }
        for field in [
            "source: bad",
            "source: a.",
            "source: .b",
            "source: a.b, divide: 0",
            "source: a.b, divide: -1",
            "source: a.b, divide: 1e1025",
            "source: a.b, rounding: halfUp",
            "source: a.b, round: 1, rounding: bad",
            "source: a.b, round: 13",
            "source: a.b, round: -1",
            "source: a.b, round: 0.1",
            "source: a.b, format: compass16, round: 1",
            "source: a.b, labels: {}",
            "source: a.b, whenAtLeast: {source: bad, value: 0}",
            "source: a.b, whenAtLeast: {source: a.b, value: NaN}",
        ] {
            assert!(
                decode(&format!(
                    "topic: t\nformat: JSON\nfields: {{x: {{{field}}}}}"
                ))
                .is_none(),
                "{field}"
            );
        }
    }

    #[test]
    fn oversized_packet_clears_instead_of_truncating() {
        let fields = (0..32)
            .map(|i| format!("f{i}: {{source: s.x, divide: 1e-1024}}"))
            .collect::<Vec<_>>()
            .join(", ");
        let msg = message(&fields);
        let values = HashMap::from([("s.x".into(), "1e1024".parse().unwrap())]);
        assert!(msg.render(&values).is_empty());
        assert!(
            decode(&format!(
                "topic: t\nformat: JSON\nfields: {{{fields}, extra: {{source: s.x}}}}"
            ))
            .is_none()
        );
    }
}
