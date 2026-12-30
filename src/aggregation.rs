//! Scheduled sums over a fixed set of unlabeled inputs (ADR 0013).
mod config;
#[cfg(test)]
mod tests;

use crate::{
    Plan, Source,
    measurement::{Measurement, MeasurementBatch, MetricKey, MetricName, SourceId, Value},
    runtime::{WorkerResult, health::Worker, metrics, schedule::Schedule},
};
pub use config::Aggregation;
use hdb_config::Diagnostic;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};

#[derive(Clone)]
struct Last {
    value: Value,
    received_at: Instant,
}

/// Shared only by the physical sources and the single scheduler. No new keys at runtime.
#[derive(Default)]
pub(crate) struct Inputs {
    slots: HashMap<MetricKey, usize>,
    latest: Mutex<Vec<Option<Last>>>,
}

impl Inputs {
    pub(crate) fn observe(&self, batch: &MeasurementBatch) {
        if self.slots.is_empty() {
            return;
        }
        let mut latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        for m in &batch.measurements {
            if m.key.labels.is_empty()
                && let Some(&slot) = self.slots.get(&m.key)
            {
                latest[slot] = Some(Last {
                    value: m.value.clone(),
                    received_at: batch.received_at,
                });
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Slot {
    Physical(usize),
    Derived(usize),
}
struct Node {
    source: usize,
    key: MetricKey,
    unit: Option<String>,
    terms: Vec<Slot>,
    ttl: Option<Duration>,
    strict: bool,
}

pub(crate) struct Program {
    pub(crate) inputs: Arc<Inputs>,
    schedules: Vec<Schedule>,
    nodes: Vec<Node>,
    order: Vec<usize>,
    derived: Vec<Option<Last>>,
}

fn error(sum: &config::Sum, message: &'static str) -> Diagnostic {
    let at = &sum.location;
    Diagnostic {
        file: at.file.clone(),
        line: at.line,
        column: at.column,
        path: at.path.clone(),
        message,
    }
}

impl Program {
    pub(crate) fn compile(plan: &Plan) -> Result<Self, Diagnostic> {
        let mut schedules = Vec::new();
        let mut definitions = Vec::new();
        let mut derived = HashMap::new();
        let mut count = 0;
        for component in &plan.sources {
            let Source::Aggregation(a) = &component.config else {
                continue;
            };
            let source = schedules.len();
            schedules.push(a.schedule);
            for sum in &a.metrics {
                count += sum.inputs.len();
                if definitions.len() >= 256 {
                    return Err(error(sum, "expected at most 256 aggregation results"));
                }
                if count > 4096 {
                    return Err(error(
                        sum,
                        "expected at most 4096 aggregation input references",
                    ));
                }
                let key = MetricKey {
                    source: SourceId(component.id.clone()),
                    name: MetricName(sum.id.clone()),
                    labels: Default::default(),
                };
                if derived.insert(key.clone(), definitions.len()).is_some() {
                    return Err(error(sum, "duplicate aggregation result"));
                }
                definitions.push((source, key, sum));
            }
        }
        let mut slots = HashMap::new();
        let mut nodes = Vec::new();
        for (source, key, sum) in &definitions {
            let terms = sum
                .inputs
                .iter()
                .map(|config::Input(k)| {
                    if let Some(&i) = derived.get(k) {
                        Slot::Derived(i)
                    } else {
                        let next = slots.len();
                        Slot::Physical(*slots.entry(k.clone()).or_insert(next))
                    }
                })
                .collect();
            nodes.push(Node {
                source: *source,
                key: key.clone(),
                unit: sum.unit.clone(),
                terms,
                ttl: sum.ttl,
                strict: sum.require_all,
            });
        }
        // Bounded stable topological sort. Edges connect metrics, not whole sources.
        let mut placed = vec![false; nodes.len()];
        let mut order = Vec::new();
        while order.len() < nodes.len() {
            let next = nodes.iter().enumerate().position(|(i, node)| {
                !placed[i]
                    && node.terms.iter().all(|slot| match slot {
                        Slot::Physical(_) => true,
                        Slot::Derived(j) => placed[*j],
                    })
            });
            let Some(i) = next else {
                let blocked = placed.iter().position(|p| !*p).unwrap_or(0);
                return Err(error(
                    definitions[blocked].2,
                    "aggregation result blocked by a dependency cycle",
                ));
            };
            placed[i] = true;
            order.push(i);
        }
        let latest = Mutex::new(vec![None; slots.len()]);
        Ok(Self {
            inputs: Arc::new(Inputs { slots, latest }),
            schedules,
            derived: vec![None; nodes.len()],
            nodes,
            order,
        })
    }

    fn evaluate(
        &mut self,
        due: &[bool],
        received_at: Instant,
        timestamp: SystemTime,
        stats: &[metrics::Source],
        clear: impl Fn(&MetricKey),
    ) -> MeasurementBatch {
        let physical = self
            .inputs
            .latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut measurements = Vec::new();
        for &i in &self.order {
            let node = &self.nodes[i];
            if !due[node.source] {
                continue;
            }
            let terms: Vec<_> = node
                .terms
                .iter()
                .filter_map(|slot| {
                    let last = match slot {
                        Slot::Physical(j) => physical[*j].as_ref(),
                        Slot::Derived(j) => self.derived[*j].as_ref(),
                    }?;
                    if node.ttl.is_some_and(|ttl| {
                        received_at.saturating_duration_since(last.received_at) > ttl
                    }) {
                        return None;
                    }
                    Some(&last.value)
                })
                .collect();
            let counters = &stats[node.source];
            let missing = node.strict && terms.len() != node.terms.len();
            let value = if missing {
                None
            } else {
                Value::checked_sum(terms)
            };
            // A due None is an update. A non-due result was left alone above.
            self.derived[i] = value.as_ref().map(|v| Last {
                value: v.clone(),
                received_at,
            });
            if let Some(value) = value {
                counters.measurements(1);
                measurements.push(Measurement {
                    key: node.key.clone(),
                    unit: node.unit.clone(),
                    value,
                    timestamp,
                });
            } else {
                counters.unavailable(!missing);
                clear(&node.key);
            }
        }
        MeasurementBatch {
            received_at,
            measurements,
        }
    }

    pub(crate) async fn run(
        mut self,
        worker: Worker,
        stats: Vec<metrics::Source>,
        emit: impl Fn(MeasurementBatch) -> WorkerResult,
        clear: impl Fn(&MetricKey),
    ) -> WorkerResult {
        let start = SystemTime::now();
        let mut deadlines: Vec<_> = self
            .schedules
            .iter()
            .map(|s| start + s.delay(start))
            .collect();
        loop {
            worker.checkpoint();
            let next = deadlines.iter().min().ok_or("empty aggregation plan")?;
            let now = SystemTime::now();
            let delay = next.duration_since(now).unwrap_or_default();
            if !delay.is_zero() {
                tokio::time::sleep(delay.min(Duration::from_secs(5))).await;
                continue;
            }
            let due: Vec<_> = deadlines.iter().map(|&deadline| deadline <= now).collect();
            let batch = self.evaluate(&due, Instant::now(), now, &stats, &clear);
            if !batch.measurements.is_empty() {
                emit(batch)?;
            }
            let finished = SystemTime::now();
            for (i, deadline) in deadlines.iter_mut().enumerate() {
                if due[i] {
                    *deadline = finished + self.schedules[i].delay(finished);
                }
            }
            tokio::task::yield_now().await;
        }
    }
}
