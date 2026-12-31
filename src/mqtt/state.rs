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
                        .any(|filter| super::mapping::matches(&filter.0, &levels))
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
#[derive(Default, Clone)]
pub(crate) struct Stats(Arc<Mutex<Snapshot>>);
impl Stats {
    fn counts(&self) -> MutexGuard<'_, Snapshot> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub(crate) fn telemetry(&self) -> (Snapshot, Duration) {
        (*self.counts(), Duration::ZERO)
    }
    pub(super) fn connected(&self, on: bool) {
        self.counts().mqtt_connected = on;
    }
    pub(super) fn attempted(&self) {
        let mut s = self.counts();
        s.attempts += 1;
        s.in_flight_batches = 1;
    }
    pub(super) fn failed(&self) {
        self.counts().retries += 1;
    }
    pub(super) fn accepted(&self) {
        let mut s = self.counts();
        s.accepted_samples += 1;
        s.in_flight_batches = 0;
    }
    pub(super) fn unknown(&self) {
        let mut s = self.counts();
        s.unknown_samples += 1;
        s.in_flight_batches = 0;
    }
}
