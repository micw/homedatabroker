//! A state output consumes whole scheduler ticks, never partial physical updates.
use super::{Broker, MAX_TOPIC, state_fields::Message, state_transport};
use crate::{
    Output, Plan, Source,
    measurement::{MeasurementBatch, MetricKey, Value},
    runtime::{WorkerResult, health::Worker, queue::Snapshot},
};
use hdb_config::{Config, Cursor, Diagnostic, Errors, Fields, Record};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::sync::watch;

struct Availability(String);
impl Config for Availability {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let mut f = c.fields(errors)?;
        let at = f.location("topic");
        let topic = f.non_empty::<String>("topic", errors);
        f.finish(errors);
        let topic = topic?;
        if topic.len() > MAX_TOPIC || topic.contains('\0') || !rumqttc::valid_topic(&topic) {
            at.error(errors, "expected literal availability topic");
            return None;
        }
        Some(Self(topic))
    }
}

pub struct Publisher {
    broker: Broker,
    availability: Availability,
    messages: Vec<Message>,
    site: Diagnostic,
}
impl Record for Publisher {
    fn decode_fields(mut f: Fields<'_>, errors: &mut Errors) -> Option<Self> {
        let host = f.location("mqttHost");
        let broker = Broker::read(&mut f, errors);
        if let Some(b) = &broker
            && let Err(why) = b.validate()
        {
            host.error(errors, why);
        }
        let at = f.location("messages");
        let messages = f.non_empty::<Vec<Message>>("messages", errors);
        let availability = f.read::<Availability>("availability", errors);
        let qos = f.read::<String>("qos", errors);
        let retain = f.read::<bool>("retain", errors);
        let change = f.read::<bool>("publishOnChange", errors);
        f.finish(errors);
        if qos.as_deref() != Some("1") || retain != Some(true) || change != Some(true) {
            at.error(
                errors,
                "state messages require qos: 1, retain: true and publishOnChange: true",
            );
        }
        let messages = messages?;
        if messages.len() > 16 {
            at.error(errors, "expected at most 16 state messages");
        }
        let site = Diagnostic {
            file: at.file.into(),
            line: at.node.line,
            column: at.node.column,
            path: at.path,
            message: "invalid MQTT state output",
        };
        Some(Self {
            broker: broker?,
            availability: availability?,
            messages,
            site,
        })
    }
}

impl Broker {
    fn same_endpoint(&self, other: &Self) -> bool {
        self.port() == other.port()
            && self
                .mqtt_host
                .trim_end_matches('.')
                .eq_ignore_ascii_case(other.mqtt_host.trim_end_matches('.'))
    }
}

pub(crate) fn validate(plan: &Plan) -> Result<(), Diagnostic> {
    let mut seen = HashSet::new();
    for output in &plan.outputs {
        let Output::State(p) = &output.config else {
            continue;
        };
        let error = |message| Diagnostic {
            message,
            ..p.site.clone()
        };
        for topic in p
            .messages
            .iter()
            .map(|m| m.topic.as_str())
            .chain([p.availability.0.as_str()])
        {
            let levels = topic.split('/').collect::<Vec<_>>();
            let matches_input = plan.sources.iter().any(|s| {
                let Source::Mqtt(m) = &s.config else {
                    return false;
                };
                p.broker.same_endpoint(&m.broker)
                    && m.subscribe
                        .iter()
                        .flat_map(|x| &x.topics)
                        .any(|filter| super::mapping::overlaps(&filter.0, &levels))
            });
            if matches_input {
                return Err(error(
                    "MQTT state topic matches a local subscription on the same endpoint",
                ));
            }
            let conflict = plan.outputs.iter().any(|o| {
                let Output::Mqtt(m) = &o.config else {
                    return false;
                };
                p.broker.same_endpoint(&m.broker)
                    && m.routes.iter().any(|r| r.name.as_deref() == Some(topic))
            });
            let endpoint = p
                .broker
                .mqtt_host
                .trim_end_matches('.')
                .to_ascii_lowercase();
            if conflict || !seen.insert((endpoint, p.broker.port(), topic)) {
                return Err(error("duplicate MQTT output topic"));
            }
        }
        for reference in p.messages.iter().flat_map(|m| m.references()) {
            if !reference.split_once('.').is_some_and(|(id, name)| {
                plan.sources.iter().any(|c| {
                    c.id == id
                        && matches!(&c.config,Source::Aggregation(a) if a.contains_metric(name))
                })
            }) {
                return Err(error(
                    "state fields must reference configured aggregation results",
                ));
            }
        }
    }
    Ok(())
}

type Payloads = Vec<(String, Vec<u8>)>;
pub(crate) struct Producer {
    messages: Vec<Message>,
    values: HashMap<String, Value>,
    sender: watch::Sender<Payloads>,
}
impl Producer {
    pub(crate) fn tick(&mut self, batch: &MeasurementBatch, missing: &[MetricKey]) {
        for key in missing {
            self.values
                .remove(&format!("{}.{}", key.source.0, key.name.0));
        }
        for m in &batch.measurements {
            self.values.insert(
                format!("{}.{}", m.key.source.0, m.key.name.0),
                m.value.clone(),
            );
        }
        let next: Payloads = self
            .messages
            .iter()
            .map(|m| (m.topic.clone(), m.render(&self.values)))
            .collect();
        self.sender.send_if_modified(|old| {
            if *old == next {
                return false;
            }
            *old = next;
            true
        });
    }
}
pub(crate) struct Session {
    broker: Broker,
    availability: String,
    receiver: watch::Receiver<Payloads>,
}
impl Publisher {
    pub(crate) fn split(self) -> (Producer, Session) {
        let (sender, receiver) = watch::channel(
            self.messages
                .iter()
                .map(|m| (m.topic.clone(), Vec::new()))
                .collect(),
        );
        (
            Producer {
                messages: self.messages,
                values: HashMap::new(),
                sender,
            },
            Session {
                broker: self.broker,
                availability: self.availability.0,
                receiver,
            },
        )
    }
}
impl Session {
    pub(crate) async fn run(self, worker: Worker, stats: Stats) -> WorkerResult {
        worker.checkpoint();
        state_transport::run(
            self.broker.options().await?,
            self.availability,
            self.receiver,
            worker,
            stats,
        )
        .await
    }
}
#[derive(Default)]
struct Accounting {
    snapshot: Snapshot,
    flight: Option<(tokio::time::Instant, usize)>,
}

#[derive(Default, Clone)]
pub(crate) struct Stats(Arc<Mutex<Accounting>>);
impl Stats {
    fn counts(&self) -> MutexGuard<'_, Accounting> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(crate) fn telemetry(&self) -> (Snapshot, Duration) {
        let s = self.counts();
        let mut snapshot = s.snapshot;
        let age = if let Some((start, bytes)) = s.flight {
            snapshot.in_flight_batches = 1;
            snapshot.in_flight_samples = 1;
            snapshot.pending_bytes = bytes;
            start.elapsed()
        } else {
            Duration::ZERO
        };
        (snapshot, age)
    }
    pub(super) fn connected(&self, on: bool) {
        self.counts().snapshot.mqtt_connected = on;
    }
    pub(super) fn attempted(&self, bytes: usize) {
        let mut s = self.counts();
        s.snapshot.attempts = s.snapshot.attempts.saturating_add(1);
        s.flight = Some((tokio::time::Instant::now(), bytes));
    }
    pub(super) fn failed(&self) {
        let mut s = self.counts();
        s.snapshot.retries = s.snapshot.retries.saturating_add(1);
    }
    pub(super) fn accepted(&self) {
        let mut s = self.counts();
        s.snapshot.accepted_samples = s.snapshot.accepted_samples.saturating_add(1);
        s.flight = None;
    }
    pub(super) fn unknown(&self) {
        let mut s = self.counts();
        s.snapshot.unknown_samples = s.snapshot.unknown_samples.saturating_add(1);
        s.flight = None;
    }
}

#[tokio::test(start_paused = true)]
async fn outstanding_state_charged_until_ack_or_cancellation() {
    let stats = Stats::default();
    for finish in [Stats::accepted, Stats::unknown] {
        stats.attempted(42);
        tokio::time::advance(Duration::from_secs(2)).await;
        let (s, age) = stats.telemetry();
        assert_eq!(
            (s.in_flight_batches, s.pending_bytes, age),
            (1, 42, Duration::from_secs(2))
        );
        finish(&stats);
        let (s, age) = stats.telemetry();
        assert_eq!(
            (s.in_flight_batches, s.pending_bytes, age),
            (0, 0, Duration::ZERO)
        );
    }
}
