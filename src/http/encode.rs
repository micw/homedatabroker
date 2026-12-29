//! VictoriaMetrics Prometheus import format, not a scrape exposition.
use std::fmt::{self, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::measurement::{Labels, Measurement, Value};
use crate::runtime::queue::Pending;

fn identifier(text: &str, metric: bool) -> bool {
    !text.is_empty()
        && text.bytes().enumerate().all(|(i, b)| {
            b.is_ascii_alphabetic()
                || b == b'_'
                || (i > 0 && b.is_ascii_digit())
                || (metric && b == b':')
        })
}

pub(super) fn metric_name(text: &str) -> bool {
    identifier(text, true)
}

pub(super) fn valid_labels(labels: &Labels) -> bool {
    labels
        .keys()
        .all(|k| !k.contains(['\n', '\r']) && (crate::java_blank(k) || identifier(k, false)))
}

fn unix_seconds(time: SystemTime) -> i128 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => i128::from(d.as_secs()),
        Err(e) => {
            -i128::from(e.duration().as_secs()) - i128::from(e.duration().subsec_nanos() != 0)
        }
    }
}

fn line(out: &mut impl Write, sample: &Measurement) -> fmt::Result {
    out.write_str(&sample.key.name.0)?;
    let mut first = true;
    for (key, value) in &sample.key.labels {
        if crate::java_blank(key) || crate::java_blank(value) {
            continue;
        }
        out.write_char(if first { '{' } else { ',' })?;
        first = false;
        write!(out, "{key}=\"")?;
        for c in value.chars() {
            match c {
                '\\' => out.write_str("\\\\")?,
                '"' => out.write_str("\\\"")?,
                '\n' => out.write_str("\\n")?,
                _ => out.write_char(c)?,
            }
        }
        out.write_char('"')?;
    }
    if !first {
        out.write_char('}')?;
    }
    match sample.value {
        Value::Integer(v) => write!(out, " {v}")?,
        Value::Unsigned(v) => write!(out, " {v}")?,
        Value::Float(v) => write!(out, " {v}")?,
    }
    writeln!(out, " {}", unix_seconds(sample.timestamp))
}

// Stop during escaping, not after allocating the whole expanded string.
struct Limited {
    text: String,
    limit: usize,
}

impl Write for Limited {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if s.len() > self.limit - self.text.len() {
            return Err(fmt::Error);
        }
        self.text.push_str(s);
        Ok(())
    }
}

pub(super) struct Candidate {
    pub item: Pending,
    pub body: String,
    pub samples: usize,
}

impl Candidate {
    pub async fn encode(mut item: Pending, limit: usize) -> Option<Self> {
        let mut out = Limited {
            text: String::new(),
            limit,
        };
        let mut oversize = false;
        let mut invalid = 0;
        let measurements = &item.batch().measurements;
        for (i, sample) in measurements.iter().enumerate() {
            if i % 256 == 0 {
                tokio::task::yield_now().await;
            }
            if !metric_name(&sample.key.name.0)
                || !valid_labels(&sample.key.labels)
                || matches!(sample.value, Value::Float(f) if !f.is_finite())
            {
                invalid += 1;
            } else if !oversize {
                oversize = line(&mut out, sample).is_err();
            }
        }
        let samples = measurements.len() - invalid;
        if invalid > 0 {
            item.discard_invalid(invalid);
        }
        if oversize {
            item.reject_oversize();
            None
        } else if samples == 0 {
            None
        } else {
            Some(Self {
                item,
                body: out.text,
                samples,
            })
        }
    }
}
