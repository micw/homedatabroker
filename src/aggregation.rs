//! Scheduled aggregates over fixed input keys.
mod config;
mod window;
use config::{Operation, Statistic};
use window::Window;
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
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    latest: Vec<Option<Last>>,
    windows: Vec<Window>,
}

impl Inputs {
    pub(crate) fn observe(&self, batch: &MeasurementBatch) {
        if self.slots.is_empty() {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for m in &batch.measurements {
            if let Some(&slot) = self.slots.get(&m.key) {
                state.latest[slot] = Some(Last {
                    value: m.value.clone(),
                    received_at: batch.received_at,
                });
            }
        }
        for window in &mut state.windows {
            window.observe(batch);
        }
    }
}

#[derive(Clone, Copy)]
enum Failure {
    Missing,
    Arithmetic,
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
    window: Option<(usize, Statistic)>,
}

pub(crate) struct Program {
    pub(crate) inputs: Arc<Inputs>,
    schedules: Vec<Schedule>,
    nodes: Vec<Node>,
    order: Vec<usize>,
    derived: Vec<Option<Last>>,
}

fn error(metric: &config::Metric, message: &'static str) -> Diagnostic {
    let at = &metric.location;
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
            for metric in &a.metrics {
                count += metric.inputs.len() + usize::from(metric.weight.is_some());
                if definitions.len() >= 256 {
                    return Err(error(metric, "expected at most 256 aggregation results"));
                }
                if count > 4096 {
                    return Err(error(
                        metric,
                        "expected at most 4096 aggregation input references",
                    ));
                }
                let key = MetricKey {
                    source: SourceId(component.id.clone()),
                    name: MetricName(metric.id.clone()),
                    labels: Default::default(),
                };
                if derived.insert(key.clone(), definitions.len()).is_some() {
                    return Err(error(metric, "duplicate aggregation result"));
                }
                definitions.push((source, key, metric));
            }
        }
        let mut slots = HashMap::new();
        let mut nodes = Vec::new();
        let mut windows = Vec::new();
        for (source, key, metric) in &definitions {
            if metric.operation != Operation::Sum {
                let input = &metric.inputs[0].0;
                if let Some(agg) =
                    plan.sources
                        .iter()
                        .find_map(|component| match &component.config {
                            Source::Aggregation(a) if component.id == input.source.0 => Some(a),
                            _ => None,
                        })
                {
                    return Err(error(
                        metric,
                        if agg.contains_metric(&input.name.0) {
                            "expected a physical input, not an aggregation result"
                        } else {
                            "unknown metric on an aggregation source"
                        },
                    ));
                }
            }
            let window = if let Operation::Window(statistic, span) = metric.operation {
                if windows.len() >= window::MAX_WINDOWS {
                    return Err(error(metric, "expected at most 16 aggregation windows"));
                }
                let index = windows.len();
                windows.push(Window::new(
                    metric.inputs[0].0.clone(),
                    metric.weight.as_ref().map(|w| w.0.clone()),
                    span,
                ));
                Some((index, statistic))
            } else {
                None
            };
            let terms = metric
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
                unit: metric.unit.clone(),
                terms,
                ttl: metric.ttl,
                strict: metric.require_all,
                window,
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
        let state = Mutex::new(State {
            latest: vec![None; slots.len()],
            windows,
        });
        Ok(Self {
            inputs: Arc::new(Inputs { slots, state }),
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
        mut clear: impl FnMut(&MetricKey),
    ) -> MeasurementBatch {
        let (physical, windows) = {
            let mut state = self.inputs.state.lock().unwrap_or_else(|e| e.into_inner());
            let windows: Vec<_> = state
                .windows
                .iter_mut()
                .map(|w| w.snapshot(received_at))
                .collect();
            (state.latest.clone(), windows)
        };
        let mut measurements = Vec::new();
        for &i in &self.order {
            let node = &self.nodes[i];
            if !due[node.source] {
                continue;
            }
            let counters = &stats[node.source];
            let value = if let Some((index, statistic)) = node.window {
                windows[index]
                    .as_ref()
                    .map_err(|e| *e)
                    .and_then(|w| w.evaluate(statistic, received_at, node.ttl))
            } else {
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
                if node.strict && terms.len() != node.terms.len() {
                    Err(Failure::Missing)
                } else {
                    // Last is the strict, single-input case without implicit zero.
                    Value::checked_sum(terms).ok_or(Failure::Arithmetic)
                }
            };
            // A due None is an update. A non-due result was left alone above.
            self.derived[i] = value.as_ref().ok().map(|v| Last {
                value: v.clone(),
                received_at,
            });
            if let Ok(value) = value {
                counters.measurements(1);
                measurements.push(Measurement {
                    key: node.key.clone(),
                    unit: node.unit.clone(),
                    value,
                    timestamp,
                });
            } else {
                counters.unavailable(matches!(value, Err(Failure::Arithmetic)));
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
        mut emit: impl FnMut(MeasurementBatch, &[MetricKey]) -> WorkerResult,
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
            let mut missing = Vec::new();
            let batch = self.evaluate(&due, Instant::now(), now, &stats, |k| {
                missing.push(k.clone())
            });
            // Even an empty tick can commit staged invalidations.
            emit(batch, &missing)?;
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
