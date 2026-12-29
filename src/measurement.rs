//! Transport-independent values and series identity (ADR 0003).

use std::collections::BTreeMap;
use std::time::{Instant, SystemTime};

#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct SourceId(pub String);

#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct MetricName(pub String);

/// Exact string values; insertion order is irrelevant to series identity.
pub type Labels = BTreeMap<String, String>;

/// Keep source and name separate: a dot may be part of either identifier.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct MetricKey {
    pub source: SourceId,
    pub name: MetricName,
    pub labels: Labels,
}

/// Preserve counters at native precision. Absence is not a numeric sentinel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Value {
    Integer(i64),
    Unsigned(u64),
    Float(f64),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Measurement {
    pub key: MetricKey,
    pub value: Value,
    pub unit: Option<String>,
    /// Absolute device time, or reception wall time if the device supplied none.
    pub timestamp: SystemTime,
}

/// One acquisition, not an output buffer. Preserve order and repeated keys.
#[derive(Clone, Debug, PartialEq)]
pub struct MeasurementBatch {
    /// Process-local monotonic time for elapsed-time checks, never for export.
    pub received_at: Instant,
    pub measurements: Vec<Measurement>,
}

/// Availability for a known key. Staleness does not change the original sample.
#[derive(Clone, Debug, PartialEq)]
pub enum MetricState {
    Available(Measurement),
    Stale(Measurement),
    Unavailable,
}
