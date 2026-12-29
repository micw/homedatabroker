use std::time::Duration;

use hdb_config::{Config, Cursor, Errors, Fields, Record};
use reqwest::Url;

use super::encode;
use crate::routing::Rule;

pub struct OpenMetrics {
    pub metrics: Vec<Rule>,
    pub(super) url: Url,
    pub(super) username: Option<String>,
    pub(super) password: Option<String>,
    pub(super) batch: Batch,
    queue: Queue,
}

// Keep the actual routing rules in the plan, not a second projection model.
// The wrapper adds output-specific checks while field locations are available.
struct Mapping(Rule);

impl Config for Mapping {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let fields = c.fields(errors)?;
        let source = fields.location("source");
        let name = fields.location("name");
        let labels = fields.location("labels");
        let rule = Rule::decode_fields(fields, errors)?;
        if !valid_metric(&rule) {
            let at = if rule.name.is_some() { name } else { source };
            at.error(errors, "invalid Prometheus metric name");
        }
        if !encode::valid_labels(&rule.labels) {
            labels.error(errors, "invalid Prometheus label key");
        }
        Some(Self(rule))
    }
}

fn valid_metric(rule: &Rule) -> bool {
    encode::metric_name(rule.name.as_deref().unwrap_or_else(|| rule.metric_name()))
}

impl Record for OpenMetrics {
    fn decode_fields(mut fields: Fields<'_>, errors: &mut Errors) -> Option<Self> {
        let url = fields.read::<Endpoint>("url", errors);
        let username = fields.read("username", errors);
        let password = fields.read("password", errors);
        let metrics = fields.non_empty::<Vec<Mapping>>("metrics", errors);
        let batch = fields.read_or("batch", errors, Batch::default);
        let queue = fields.read_or("queue", errors, Queue::default);
        fields.finish(errors);
        Some(Self {
            metrics: metrics?.into_iter().map(|m| m.0).collect(),
            url: url?.0,
            username: username?,
            password: password?,
            batch: batch?,
            queue: queue?,
        })
    }
}

impl Config for OpenMetrics {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        Self::decode_fields(c.fields(errors)?, errors)
    }
}

impl OpenMetrics {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.metrics.is_empty()
            || self
                .metrics
                .iter()
                .any(|r| !valid_metric(r) || !encode::valid_labels(&r.labels))
        {
            return Err("invalid OpenMetrics mapping");
        }
        Ok(())
    }

    pub fn limits(&self) -> (usize, usize) {
        (
            self.queue.max_batches.map_or(1024, |n| n.0),
            self.queue.max_bytes.map_or(4 * 1024 * 1024, |n| n.0),
        )
    }
}

struct Endpoint(Url);

// The URL library normalizes dot segments (including encoded '..'). Refuse
// silently changing the import path or tenant query supplied by the operator.
fn target_unchanged(authority_and_target: &str, url: &Url) -> bool {
    let target = authority_and_target
        .find(['/', '?'])
        .map_or("", |i| &authority_and_target[i..]);
    let (path, query) = target
        .split_once('?')
        .map_or((target, None), |(path, q)| (path, Some(q)));
    url.path() == if path.is_empty() { "/" } else { path } && url.query() == query
}

impl Config for Endpoint {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let value = c.scalar(errors)?;
        // URL userinfo could implicitly enable Basic auth in reqwest.
        if let Some((_, rest)) = value.split_once("://")
            && !rest.starts_with('/')
            && !value.contains(['\\', '#'])
            && !value
                .chars()
                .any(|ch| ch.is_control() || ch.is_whitespace())
            && let Ok(url) = Url::parse(value)
            && matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && target_unchanged(rest, &url)
            && url.username().is_empty()
            && url.password().is_none()
            && url.as_str().len() <= u16::MAX as usize
        {
            return Some(Self(url));
        }
        c.error(
            errors,
            "expected absolute HTTP(S) URL without userinfo, fragment or path/query normalization",
        );
        None
    }
}

#[derive(Config, Default)]
pub(super) struct Batch {
    flush_interval: Option<Interval>,
    max_samples: Option<Count>,
    max_bytes: Option<Size>,
}

impl Batch {
    pub(super) fn interval(&self) -> Duration {
        self.flush_interval.map_or(Duration::from_secs(1), |i| i.0)
    }
    pub(super) fn samples(&self) -> usize {
        self.max_samples.map_or(256, |n| n.0)
    }
    pub(super) fn bytes(&self) -> usize {
        self.max_bytes.map_or(256 * 1024, |n| n.0)
    }
}

#[derive(Config, Default)]
struct Queue {
    max_batches: Option<Count>,
    max_bytes: Option<Size>,
}

#[derive(Clone, Copy)]
struct Count(usize);
#[derive(Clone, Copy)]
struct Size(usize);
#[derive(Clone, Copy)]
struct Interval(Duration);

fn positive(text: &str) -> Option<usize> {
    let n = text.parse::<usize>().ok()?;
    (n > 0 && !text.starts_with('+')).then_some(n)
}

impl Config for Count {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        if let Some(n) = positive(c.scalar(errors)?)
            && n <= tokio::sync::Semaphore::MAX_PERMITS
        {
            return Some(Self(n));
        }
        c.error(
            errors,
            "expected positive count within queue capacity range",
        );
        None
    }
}

impl Config for Size {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let text = c.scalar(errors)?;
        for (suffix, factor) in [("MiB", 1024 * 1024), ("KiB", 1024), ("B", 1), ("", 1)] {
            if let Some(bytes) = text
                .strip_suffix(suffix)
                .and_then(positive)
                .and_then(|n| n.checked_mul(factor))
                && bytes <= isize::MAX as usize
            {
                return Some(Self(bytes));
            }
        }
        c.error(errors, "expected positive byte size (B, KiB or MiB)");
        None
    }
}

impl Config for Interval {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let text = c.scalar(errors)?;
        for (suffix, factor) in [("ms", 1), ("s", 1000), ("m", 60000)] {
            if let Some(ms) = text
                .strip_suffix(suffix)
                .and_then(positive)
                .and_then(|n| n.checked_mul(factor))
            {
                return Some(Self(Duration::from_millis(ms as u64)));
            }
        }
        c.error(errors, "expected positive duration (ms, s or m)");
        None
    }
}
