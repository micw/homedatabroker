use super::{
    Extract, Filter, Locations, MAX_FIELD, MAX_TOPIC, MetricConfig, Mqtt, Retained,
    SubscriptionConfig, json,
};
use crate::measurement::{
    Labels, Measurement, MeasurementBatch, MetricKey, MetricName, SourceId, Value,
};
use hdb_config::{Config, Cursor, Errors};
use rumqttc::Publish;
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Instant, SystemTime},
};

#[derive(Default, Clone)]
pub(super) struct Template(Arc<[Part]>);

struct Input<'a> {
    levels: &'a [&'a str],
    payload: &'a str,
    fields: Option<&'a json::Fields>,
    entry: Option<(&'a str, &'a str)>,
}

enum Part {
    Literal(String),
    Topic(usize),
    Key,
    LegacyKey,
    Field(String),
    Payload,
    Value,
}

impl Template {
    pub(super) fn value() -> Self {
        Self(Arc::new([Part::Value]))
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
                "KEY" => parts.push(Part::Key),
                "JSON:KEY" => parts.push(Part::LegacyKey),
                "PAYLOAD" => parts.push(Part::Payload),
                _ if name.starts_with("JSON:") => {
                    let path = json::path(&name[5..]).ok_or("expected JSON field path")?;
                    parts.push(Part::Field(path.into()));
                }
                _ => {
                    let index = name
                        .strip_prefix("TOPIC:")
                        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
                        .and_then(|s| s.parse::<usize>().ok())
                        .and_then(|n| n.checked_sub(1))
                        .filter(|&i| i <= MAX_TOPIC)
                        .ok_or(
                            "expected KEY, VALUE, UNIT, PAYLOAD, JSON:field or one-based TOPIC:n",
                        )?;
                    parts.push(Part::Topic(index));
                }
            }
        }
        if !text.is_empty() {
            parts.push(Part::Literal(text.into()));
        }
        Ok(Self(parts.into()))
    }

    fn literal(&self) -> Option<String> {
        if self.0.iter().all(|p| matches!(p, Part::Literal(_))) {
            self.render(&Input {
                levels: &[],
                payload: "",
                fields: None,
                entry: None,
            })
        } else {
            None
        }
    }

    fn render(&self, input: &Input<'_>) -> Option<String> {
        let mut out = String::new();
        for part in self.0.iter() {
            let next = match part {
                Part::Literal(s) => s.as_str(),
                // A parent matched by `meter/#` has no second level. The Java
                // placeholder contract substitutes an empty string in that case.
                Part::Topic(i) => input.levels.get(*i).copied().unwrap_or(""),
                Part::Key | Part::LegacyKey => input.entry?.0,
                Part::Value => input.entry?.1,
                Part::Payload => input.payload,
                Part::Field(path) => input.fields?.get(path)?,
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

#[derive(Default, Clone)]
pub(super) struct LabelTemplates(BTreeMap<Arc<str>, Template>);

impl Config for LabelTemplates {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let labels = Labels::decode(c.clone(), errors)?;
        if labels.len() > 16 {
            c.error(errors, "expected at most 16 MQTT labels");
            return None;
        }
        let mut entries = BTreeMap::new();
        for (key, value) in labels {
            if key.trim().is_empty() || key.len() > MAX_FIELD {
                c.error(
                    errors,
                    "expected a nonblank label name of at most 256 bytes",
                );
                return None;
            }
            match Template::parse(&value) {
                Ok(template) => {
                    entries.insert(key.into(), template);
                }
                Err(why) => {
                    // The string map already checked key types and duplicates.
                    c.clone()
                        .fields(&mut Errors::default())?
                        .location(&key)
                        .error(errors, why);
                }
            }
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

impl SubscriptionConfig {
    fn check_template(&self, t: &Template, at: &Cursor<'_>, errors: &mut Errors) {
        if self.extract == Extract::Raw
            && t.0
                .iter()
                .any(|p| matches!(p, Part::Key | Part::LegacyKey | Part::Field(_)))
        {
            at.error(errors, "KEY and JSON fields require extract: JSON");
        }
        let required =
            t.0.iter()
                .filter_map(|p| match p {
                    Part::Topic(i) => Some(i + 1),
                    _ => None,
                })
                .max()
                .unwrap_or(0);
        if self
            .topics
            .iter()
            .all(|Filter(f)| !f.ends_with('#') && f.split('/').count() < required)
        {
            at.error(errors, "MQTT TOPIC index exceeds filter depth");
        }
    }

    fn check_options(
        &self,
        unit: Option<&Template>,
        time: Option<&json::TimeField>,
        labels: &LabelTemplates,
        at: &Locations<'_>,
        errors: &mut Errors,
    ) {
        if self.extract == Extract::Raw && time.is_some() {
            at.time.error(errors, "time requires extract: JSON");
        }
        if let Some(t) = unit {
            self.check_template(t, &at.unit, errors);
        }
        if !labels.0.is_empty()
            && let Some(fields) = at.labels.clone().fields(&mut Errors::default())
        {
            for (name, t) in &labels.0 {
                self.check_template(t, &fields.location(name), errors);
            }
        }
    }

    pub(super) fn check_defaults(&self, at: &Locations<'_>, errors: &mut Errors) {
        self.check_options(
            self.unit.as_ref(),
            self.time.as_ref(),
            &self.labels,
            at,
            errors,
        );
    }
}

impl MetricConfig {
    pub(super) fn check(&self, cfg: &SubscriptionConfig, at: &Locations<'_>, errors: &mut Errors) {
        if self.name.literal().is_some_and(|s| s.trim().is_empty()) {
            at.name.error(errors, "empty MQTT metric");
        }
        if self.value.literal().is_some_and(|s| number(&s).is_none()) {
            at.value.error(errors, "expected a finite MQTT value");
        }
        cfg.check_template(&self.name, &at.name, errors);
        cfg.check_template(&self.value, &at.value, errors);
        cfg.check_options(
            self.unit.as_ref(),
            self.time.as_ref(),
            &self.labels,
            at,
            errors,
        );
    }
}

pub(super) struct Metric {
    metric: Template,
    value: Template,
    unit: Template,
    time: Option<json::TimeField>,
    labels: LabelTemplates,
    iterate: bool,
}

impl Metric {
    pub(super) fn bind(
        entry: MetricConfig,
        cfg: &SubscriptionConfig,
        at: &Locations<'_>,
        errors: &mut Errors,
    ) -> Self {
        entry.check(cfg, at, errors);
        let mut merged = cfg.labels.clone();
        merged.0.extend(entry.labels.0);
        if merged.0.len() > 16 {
            at.labels
                .error(errors, "expected at most 16 merged MQTT labels");
        }
        let mut metric = Self {
            metric: entry.name,
            value: entry.value,
            unit: entry.unit.or_else(|| cfg.unit.clone()).unwrap_or_default(),
            time: entry.time.or_else(|| cfg.time.clone()),
            labels: merged,
            iterate: false,
        };
        let per_value = metric
            .parts()
            .any(|p| matches!(p, Part::Key | Part::LegacyKey | Part::Value));
        // Java HDB also repeats literal/topic-only JSON mappings for every numeric leaf.
        let packet = metric
            .parts()
            .any(|p| matches!(p, Part::Field(_) | Part::Payload));
        metric.iterate = per_value || !packet;
        metric
    }

    fn parts(&self) -> impl Iterator<Item = &Part> {
        [&self.metric, &self.value, &self.unit]
            .into_iter()
            .chain(self.labels.0.values())
            .flat_map(|t| t.0.iter())
    }

    pub(super) fn has_legacy_key(&self) -> bool {
        self.parts().any(|p| matches!(p, Part::LegacyKey))
    }

    fn sample(
        &self,
        source: &str,
        input: &Input<'_>,
        timestamp: SystemTime,
    ) -> Option<Measurement> {
        let value = number(&self.value.render(input)?)?;
        let metric = self.metric.render(input)?;
        if metric.trim().is_empty() {
            return None;
        }
        let unit = self.unit.render(input)?;
        let mut labels = Labels::new();
        for (key, template) in &self.labels.0 {
            labels.insert(key.to_string(), template.render(input)?);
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
        let json = mappings.iter().filter(|s| s.extract == Extract::Json);
        let fields = if json.clone().next().is_some() {
            json::Fields::parse(payload)
        } else {
            None
        };
        let mut input = Input {
            levels: &levels,
            payload,
            fields: fields.as_ref(),
            entry: None,
        };
        let iterations = json.flat_map(|s| &s.metrics).filter(|m| m.iterate).count();
        let mut numbers = Vec::new();
        if iterations > 0
            && let Some(fields) = &fields
        {
            numbers.extend(fields.numbers());
        }
        // Count each packet-wide metric once. Bound expansion before cloning labels.
        let direct = mappings.iter().map(|s| s.metrics.len()).sum::<usize>() - iterations;
        if direct + iterations * numbers.len() > 512 {
            numbers.clear();
        }
        let mut measurements = Vec::new();
        for subscription in mappings {
            if subscription.extract == Extract::Json && fields.is_none() {
                continue;
            }
            for metric in &subscription.metrics {
                let time = metric
                    .time
                    .as_ref()
                    .and_then(|selector| fields.as_ref()?.timestamp(selector))
                    .unwrap_or(timestamp);
                if subscription.extract == Extract::Json && metric.iterate {
                    for entry in &numbers {
                        input.entry = Some(*entry);
                        measurements.extend(metric.sample(source, &input, time));
                    }
                } else {
                    input.entry = (subscription.extract == Extract::Raw).then_some(("", payload));
                    measurements.extend(metric.sample(source, &input, time));
                }
            }
        }
        (!measurements.is_empty()).then_some(MeasurementBatch {
            received_at,
            measurements,
        })
    }
}
