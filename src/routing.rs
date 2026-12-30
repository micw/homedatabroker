//! Exact, synchronous routing (ADR 0004). No registry of observed series or I/O.
use crate::measurement::{Labels, Measurement, MeasurementBatch, MetricKey, MetricName, SourceId};
use hdb_config::{Config, Cursor, Errors};

#[derive(Debug, Clone)]
struct Selector {
    source: SourceId,
    name: MetricName,
}

impl Selector {
    fn parse(reference: &str) -> Result<Self, &'static str> {
        let (source, name) = reference
            .split_once('.')
            .filter(|(source, name)| !source.is_empty() && !name.is_empty())
            .ok_or("expected sourceId.metricName")?;
        Ok(Self {
            source: SourceId(source.into()),
            name: MetricName(name.into()),
        })
    }
}

impl Config for Selector {
    fn decode(cursor: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        Self::parse(cursor.scalar(errors)?)
            .map_err(|why| cursor.error(errors, why))
            .ok()
    }
}

/// One output mapping. Labels affect projection only, never selection.
#[derive(Config, Debug, Clone)]
pub struct Rule {
    source: Selector,
    pub name: Option<String>,
    #[config(default = true)]
    pub inherit_labels: bool,
    #[config(default = Labels::new())]
    pub labels: Labels,
}

impl Rule {
    pub fn metric_name(&self) -> &str {
        &self.source.name.0
    }
    pub(crate) fn source_id(&self) -> &str {
        &self.source.source.0
    }

    pub fn new(reference: &str) -> Result<Self, &'static str> {
        Ok(Self {
            source: Selector::parse(reference)?,
            name: None,
            inherit_labels: true,
            labels: Labels::new(),
        })
    }

    fn project(&self, input: &Measurement) -> Option<Measurement> {
        if input.key.source != self.source.source || input.key.name != self.source.name {
            return None;
        }
        let mut labels = if self.inherit_labels {
            input.key.labels.clone()
        } else {
            Labels::new()
        };
        labels.extend(self.labels.clone());
        let name = self
            .name
            .as_ref()
            .map_or_else(|| input.key.name.clone(), |n| MetricName(n.clone()));
        Some(Measurement {
            key: MetricKey {
                source: input.key.source.clone(),
                name,
                labels,
            },
            value: input.value.clone(),
            unit: input.unit.clone(),
            timestamp: input.timestamp,
        })
    }
}

/// One nonempty output batch per destination, in first registration order.
#[derive(Debug, PartialEq)]
pub struct Delivery {
    pub output_id: String,
    pub batch: MeasurementBatch,
}

#[derive(Default)]
pub struct Router {
    outputs: Vec<(String, Vec<Rule>)>,
}

impl Router {
    pub fn add(&mut self, output_id: &str, rule: Rule) {
        if let Some((_, rules)) = self.outputs.iter_mut().find(|(id, _)| id == output_id) {
            rules.push(rule);
        } else {
            self.outputs.push((output_id.into(), vec![rule]));
        }
    }

    /// Check the full acquisition before allocating repeated projections.
    pub(crate) fn within_limit(&self, input: &MeasurementBatch, limit: usize) -> bool {
        input
            .measurements
            .iter()
            .flat_map(|m| {
                self.outputs
                    .iter()
                    .flat_map(|(_, rules)| rules)
                    .filter(move |r| m.key.source == r.source.source && m.key.name == r.source.name)
            })
            .nth(limit)
            .is_none()
    }

    pub fn route(&self, input: &MeasurementBatch) -> Vec<Delivery> {
        let mut deliveries = Vec::new();
        for (id, rules) in &self.outputs {
            let mut measurements = Vec::new();
            for sample in &input.measurements {
                measurements.extend(rules.iter().filter_map(|rule| rule.project(sample)));
            }
            if !measurements.is_empty() {
                deliveries.push(Delivery {
                    output_id: id.clone(),
                    batch: MeasurementBatch {
                        received_at: input.received_at,
                        measurements,
                    },
                });
            }
        }
        deliveries
    }
}
