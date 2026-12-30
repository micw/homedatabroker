use crate::{
    measurement::{MetricKey, MetricName, SourceId},
    runtime::schedule::Schedule,
};
use hdb_config::{Config, Cursor, Diagnostic, Errors, Fields, Record};
use std::time::Duration;

pub struct Aggregation {
    pub(super) schedule: Schedule,
    pub(super) metrics: Vec<Sum>,
}

impl Record for Aggregation {
    fn decode_fields(mut fields: Fields<'_>, errors: &mut Errors) -> Option<Self> {
        let at = fields.location("cron");
        let schedule = fields.read::<String>("cron", errors).and_then(|s| {
            Schedule::parse(&s).or_else(|| {
                at.error(
                    errors,
                    "expected *, n, */step or n/step followed by five stars",
                );
                None
            })
        });
        let metrics = fields.non_empty("metrics", errors);
        fields.finish(errors);
        Some(Self {
            schedule: schedule?,
            metrics: metrics?,
        })
    }
}

pub(super) struct Sum {
    pub id: String,
    pub unit: Option<String>,
    pub inputs: Vec<Input>,
    pub require_all: bool,
    pub ttl: Option<Duration>,
    pub location: Diagnostic,
}

impl Config for Sum {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let mut f = c.fields(errors)?;
        let at = f.location("id");
        let id = f.non_empty::<String>("id", errors);
        if id.as_ref().is_some_and(|s| s.len() > 256) {
            at.error(errors, "metric id exceeds 256 bytes");
        }
        let location = Diagnostic {
            file: at.file.into(),
            line: at.node.line,
            column: at.node.column,
            path: at.path,
            message: "",
        };
        let at = f.location("aggregation");
        if f.read::<String>("aggregation", errors)
            .is_some_and(|op| op != "sum")
        {
            at.error(errors, "expected sum");
        }
        let at = f.location("unit");
        let unit = f.read::<Option<String>>("unit", errors);
        if let Some(Some(s)) = &unit
            && s.len() > 256
        {
            at.error(errors, "unit exceeds 256 bytes");
        }
        let at = f.location("inputMetrics");
        let inputs = f.non_empty::<Vec<Input>>("inputMetrics", errors);
        if inputs.as_ref().is_some_and(|v| v.len() > 256) {
            at.error(errors, "expected at most 256 inputs per sum");
        }
        let require_all = f.read_or("requireAllInputs", errors, || false);
        let ttl = f.read::<Option<Expiry>>("expireInputsAfter", errors);
        f.finish(errors);
        Some(Self {
            id: id?,
            unit: unit?,
            inputs: inputs?,
            require_all: require_all?,
            ttl: ttl?.map(|t| t.0),
            location,
        })
    }
}

pub(super) struct Input(pub MetricKey);
impl Config for Input {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        if let Some((source, metric)) = c.scalar(errors)?.split_once('.')
            && (1..=256).contains(&source.len())
            && (1..=256).contains(&metric.len())
        {
            return Some(Self(MetricKey {
                source: SourceId(source.to_owned()),
                name: MetricName(metric.to_owned()),
                labels: Default::default(),
            }));
        }
        c.error(
            errors,
            "expected sourceId.metricName with each part 1 to 256 bytes",
        );
        None
    }
}

struct Expiry(Duration);
impl Config for Expiry {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let text = c.scalar(errors)?;
        parse_duration(text).map(Self).or_else(|| {
            c.error(
                errors,
                "expected a nonnegative duration (e.g. 30s or PT30S)",
            );
            None
        })
    }
}

fn parse_duration(text: &str) -> Option<Duration> {
    if text.starts_with('P') {
        return Duration::try_from(text.parse::<jiff::SignedDuration>().ok()?).ok();
    }
    let split = text
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(text.len());
    let (digits, suffix) = text.split_at(split);
    let n = digits.parse::<u64>().ok()?;
    Some(match suffix {
        "ns" => Duration::from_nanos(n),
        "us" => Duration::from_micros(n),
        "ms" | "" => Duration::from_millis(n),
        "s" => Duration::from_secs(n),
        "m" => Duration::from_secs(n.checked_mul(60)?),
        "h" => Duration::from_secs(n.checked_mul(3600)?),
        "d" => Duration::from_secs(n.checked_mul(86400)?),
        _ => return None,
    })
}
