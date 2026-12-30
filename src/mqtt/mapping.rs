use super::{Extract, Filter, MAX_FIELD, MAX_TOPIC, Mqtt, Retained, Subscription, json};
use crate::measurement::{
    Labels, Measurement, MeasurementBatch, MetricKey, MetricName, SourceId, Value,
};
use hdb_config::{Config, Cursor, Errors};
use rumqttc::Publish;
use std::time::{Instant, SystemTime};

#[derive(Default)]
pub(super) struct Template(Vec<Part>);

enum Part {
    Literal(String),
    Topic(usize),
    JsonKey,
    Value,
}

impl Template {
    pub(super) fn value() -> Self {
        Self(vec![Part::Value])
    }

    fn parse(mut text: &str) -> Result<Self, &'static str> {
        if text.len() > MAX_FIELD {
            return Err("MQTT template exceeds 256 bytes");
        }
        let mut parts = Vec::new();
        while let Some((literal, suffix)) = text.split_once("$(") {
            if !literal.is_empty() {
                parts.push(Part::Literal(literal.into()));
            }
            let (name, rest) = suffix
                .split_once(')')
                .ok_or("unterminated MQTT placeholder")?;
            text = rest;
            match name {
                "UNIT" => {} // RAW supplies no unit.
                "VALUE" => parts.push(Part::Value),
                "JSON:KEY" => parts.push(Part::JsonKey),
                _ => {
                    let index = name
                        .strip_prefix("TOPIC:")
                        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                        .and_then(|s| s.parse::<usize>().ok())
                        .and_then(|n| n.checked_sub(1))
                        .filter(|&i| i <= MAX_TOPIC)
                        .ok_or("expected VALUE, UNIT, JSON:KEY or one-based TOPIC:n")?;
                    parts.push(Part::Topic(index));
                }
            }
        }
        if !text.is_empty() {
            parts.push(Part::Literal(text.into()));
        }
        Ok(Self(parts))
    }

    fn literal(&self) -> Option<String> {
        if self.0.iter().all(|p| matches!(p, Part::Literal(_))) {
            self.render(&[], "", "")
        } else {
            None
        }
    }

    fn render(&self, levels: &[&str], key: &str, payload: &str) -> Option<String> {
        let mut out = String::new();
        for part in &self.0 {
            let next = match part {
                Part::Literal(s) => s.as_str(),
                // A parent matched by `meter/#` has no second level. The Java
                // placeholder contract substitutes an empty string in that case.
                Part::Topic(i) => levels.get(*i).copied().unwrap_or(""),
                Part::JsonKey => key,
                Part::Value => payload,
            };
            if out.len() + next.len() > MAX_FIELD {
                return None;
            }
            out.push_str(next);
        }
        Some(out)
    }
}

impl Config for Template {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        Self::parse(c.scalar(errors)?)
            .map_err(|why| c.error(errors, why))
            .ok()
    }
}

#[derive(Default)]
pub(super) struct LabelTemplates(Vec<(String, Template)>);

impl Config for LabelTemplates {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let labels = Labels::decode(c.clone(), errors)?;
        if labels.len() > 16 {
            c.error(errors, "expected at most 16 MQTT labels");
            return None;
        }
        let mut entries = Vec::new();
        for (key, value) in labels {
            if key.trim().is_empty() || key.len() > MAX_FIELD {
                c.error(
                    errors,
                    "expected a nonblank label name of at most 256 bytes",
                );
                return None;
            }
            let template = Template::parse(&value)
                .map_err(|why| c.error(errors, why))
                .ok()?;
            entries.push((key, template));
        }
        Some(Self(entries))
    }
}

pub(super) fn number(text: &str) -> Option<Value> {
    let text = text.trim();
    if text.contains(['.', 'e', 'E']) {
        text.parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
            .map(Value::Float)
    } else {
        // Never round an overflowing integer through f64.
        text.parse()
            .map(Value::Integer)
            .or_else(|_| text.parse().map(Value::Unsigned))
            .ok()
    }
}

impl Subscription {
    pub(super) fn validate(&self) -> Result<(), &'static str> {
        if self.metric.literal().is_some_and(|s| s.trim().is_empty()) {
            return Err("empty MQTT metric");
        }
        if self.value.literal().is_some_and(|s| number(&s).is_none()) {
            return Err("expected a finite MQTT value");
        }
        let templates = [&self.metric, &self.value, &self.unit]
            .into_iter()
            .chain(self.labels.0.iter().map(|(_, t)| t));
        if self.extract == Extract::Raw
            && (self.time.is_some()
                || templates
                    .clone()
                    .flat_map(|t| &t.0)
                    .any(|p| matches!(p, Part::JsonKey)))
        {
            return Err("JSON:KEY and time require extract: JSON");
        }
        let required = templates
            .flat_map(|t| &t.0)
            .filter_map(|p| match p {
                Part::Topic(index) => Some(index + 1),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        if self
            .topics
            .iter()
            .all(|Filter(f)| !f.ends_with('#') && f.split('/').count() < required)
        {
            return Err("MQTT TOPIC index exceeds filter depth");
        }
        Ok(())
    }

    fn sample(
        &self,
        source: &str,
        levels: &[&str],
        field: &str,
        payload: &str,
        timestamp: SystemTime,
    ) -> Option<Measurement> {
        let value = number(&self.value.render(levels, field, payload)?)?;
        let metric = self.metric.render(levels, field, payload)?;
        if metric.trim().is_empty() {
            return None;
        }
        let unit = self.unit.render(levels, field, payload)?;
        let mut labels = Labels::new();
        for (key, template) in &self.labels.0 {
            labels.insert(key.clone(), template.render(levels, field, payload)?);
        }
        Some(Measurement {
            key: MetricKey {
                source: SourceId(source.into()),
                name: MetricName(metric),
                labels,
            },
            value,
            unit: (!unit.is_empty()).then_some(unit),
            timestamp,
        })
    }
}

// The library's matches() excludes even explicit $SYS subscriptions. MQTT only
// excludes these names when the filter starts with a wildcard.
fn matches(filter: &str, levels: &[&str]) -> bool {
    if levels.first().is_some_and(|s| s.starts_with('$')) && filter.starts_with(['+', '#']) {
        return false;
    }
    let mut topic = levels.iter();
    for part in filter.split('/') {
        if part == "#" {
            return true;
        }
        if !topic.next().is_some_and(|&s| part == "+" || part == s) {
            return false;
        }
    }
    topic.next().is_none()
}

impl Mqtt {
    pub(super) fn acquisition(&self, source: &str, publish: &Publish) -> Option<MeasurementBatch> {
        let received_at = Instant::now();
        let timestamp = SystemTime::now();
        if publish.topic.len() > MAX_TOPIC {
            return None;
        }
        let topic = std::str::from_utf8(&publish.topic).ok()?;
        let payload = std::str::from_utf8(&publish.payload).ok()?;
        let levels: Vec<_> = topic.split('/').collect();
        let mappings: Vec<_> = self
            .subscribe
            .iter()
            .filter(|s| !publish.retain || matches!(s.retained, Retained::Accept))
            .filter(|s| s.topics.iter().any(|Filter(f)| matches(f, &levels)))
            .collect();
        let json_count = mappings
            .iter()
            .filter(|s| s.extract == Extract::Json)
            .count();
        let fields = if json_count == 0 {
            None
        } else {
            json::Fields::parse(payload)
        };
        let mut numbers: Vec<_> = fields.iter().flat_map(json::Fields::numbers).collect();
        // Bound expansion before cloning keys and labels. RAW siblings are independent.
        if numbers.len() * json_count + (mappings.len() - json_count) > 512 {
            numbers.clear();
        }
        let mut measurements = Vec::new();
        for mapping in mappings {
            match mapping.extract {
                Extract::Raw => {
                    measurements.extend(mapping.sample(source, &levels, "", payload, timestamp))
                }
                Extract::Json => {
                    let time = mapping
                        .time
                        .as_ref()
                        .and_then(|selector| fields.as_ref()?.timestamp(selector))
                        .unwrap_or(timestamp);
                    measurements.extend(numbers.iter().filter_map(|&(key, value)| {
                        mapping.sample(source, &levels, key, value, time)
                    }));
                }
            }
        }
        (!measurements.is_empty()).then_some(MeasurementBatch {
            received_at,
            measurements,
        })
    }
}
