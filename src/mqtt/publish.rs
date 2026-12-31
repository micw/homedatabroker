//! Latest-only state delivery, not a second historical queue (ADR 0014).
use super::{Broker, MAX_TOPIC, latest};
use crate::{
    routing::Rule,
    runtime::{WorkerResult, health::Worker, notice},
};
use hdb_config::{Config, Cursor, Errors, Fields, Record};
use rumqttc::{AsyncClient, Event, EventLoop, Incoming, PublishOptions, PublishResult, QoS};
use std::{collections::HashSet, time::Duration};
use tokio::time::{self, Instant};

pub struct Publisher {
    pub(super) broker: Broker,
    pub(crate) routes: Vec<Rule>,
    max_age: Duration,
}
struct Mapping(Rule);
impl Config for Mapping {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let mut f = c.fields(errors)?;
        let at = f.location("source");
        let rule = f
            .read::<String>("source", errors)
            .and_then(|s| Rule::new(&s).map_err(|why| at.error(errors, why)).ok());
        let at = f.location("topic");
        let topic = f.non_empty::<String>("topic", errors);
        f.finish(errors);
        let topic = topic?;
        if topic.len() > MAX_TOPIC || topic.contains('\0') || !rumqttc::valid_topic(&topic) {
            at.error(
                errors,
                "expected a literal MQTT topic of at most 1024 bytes",
            );
        }
        let mut rule = rule?;
        rule.name = Some(topic);
        rule.inherit_labels = false;
        Some(Self(rule))
    }
}

struct MaxAge(Duration);
impl Config for MaxAge {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let text = c.scalar(errors)?;
        for (suffix, factor) in [("ms", 1), ("s", 1000), ("m", 60_000)] {
            if let Some(ms) = text
                .strip_suffix(suffix)
                .and_then(|s| s.parse::<u64>().ok())
                .and_then(|n| n.checked_mul(factor))
                && (1..=86_400_000).contains(&ms)
            {
                return Some(Self(Duration::from_millis(ms)));
            }
        }
        c.error(errors, "expected maxAge from 1ms to 1440m (ms, s or m)");
        None
    }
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
        let max_age = f.read_or("maxAge", errors, || MaxAge(Duration::from_secs(30)));
        let at = f.location("metrics");
        let metrics = f.non_empty::<Vec<Mapping>>("metrics", errors);
        f.finish(errors);
        let routes: Vec<_> = metrics?.into_iter().map(|m| m.0).collect();
        let mut seen = HashSet::new();
        if routes.len() > 512 || !routes.iter().all(|r| seen.insert(&r.name)) {
            at.error(errors, "expected at most 512 unique MQTT target topics");
        }
        Some(Self {
            broker: broker?,
            max_age: max_age?.0,
            routes,
        })
    }
}

impl Publisher {
    pub(crate) fn channel(&self) -> (latest::Sender, latest::Receiver, latest::Stats) {
        latest::channel(
            self.routes.iter().filter_map(|r| r.name.clone()),
            self.max_age,
        )
    }

    pub(crate) fn overlaps(&self, source: &super::Mqtt) -> bool {
        self.broker
            .mqtt_host
            .eq_ignore_ascii_case(&source.broker.mqtt_host)
            && self.broker.port() == source.broker.port()
            && self
                .routes
                .iter()
                .filter_map(|r| r.name.as_deref())
                .any(|topic| {
                    let levels = topic.split('/').collect::<Vec<_>>();
                    source
                        .subscribe
                        .iter()
                        .flat_map(|s| &s.topics)
                        .any(|filter| super::mapping::overlaps(&filter.0, &levels))
                })
    }

    pub(crate) async fn run(
        self,
        index: usize,
        worker: Worker,
        mut rx: latest::Receiver,
        stats: latest::Stats,
    ) -> WorkerResult {
        worker.checkpoint();
        let options = self.broker.options().await?;
        let mut delay = Duration::from_millis(500);
        let mut next_notice = Instant::now();
        while !rx.is_closed() {
            worker.checkpoint();
            let (client, mut connection) = AsyncClient::builder(options.clone())
                .capacity(1)
                .try_build()
                .map_err(|_| "invalid MQTT output options")?;
            // Keep the handshake future alive across wakeups and expiry sweeps.
            let ready = {
                let handshake = time::timeout(Duration::from_secs(5), connection.poll());
                tokio::pin!(handshake);
                loop {
                    tokio::select! {
                        event=&mut handshake=>break matches!(event,Ok(Ok(Event::Incoming(Incoming::ConnAck(_))))),
                        changed=rx.changed()=>if !changed {return Ok(());},
                        _=time::sleep(Duration::from_secs(1))=>{},
                    }
                    rx.expire();
                }
            };
            if ready {
                stats.connected(true);
                delay = Duration::from_millis(500);
                online(&client, &mut connection, &worker, &mut rx).await;
                stats.connected(false);
            }
            // Never let a disconnected event loop resubmit a pending publish.
            drop(connection);
            drop(client);
            if rx.is_closed() {
                break;
            }
            if Instant::now() >= next_notice {
                notice(format!(
                    "WARN output[{index}] MQTT disconnected; reconnecting"
                ));
                next_notice = Instant::now() + Duration::from_secs(30);
            }
            let jitter = getrandom::u32().map_err(|_| "cannot jitter MQTT reconnect")? % 251;
            let until = Instant::now() + delay * (750 + jitter) / 1000;
            while Instant::now() < until {
                worker.checkpoint();
                rx.expire();
                tokio::select! {
                    _=time::sleep_until(until.min(Instant::now()+Duration::from_secs(1)))=>{},
                    changed=rx.changed()=>if !changed {return Ok(());},
                }
            }
            delay = (delay * 2).min(Duration::from_secs(10));
        }
        Ok(())
    }
}

async fn online(
    client: &AsyncClient,
    connection: &mut EventLoop,
    worker: &Worker,
    rx: &mut latest::Receiver,
) {
    // A mailbox wake must not cancel an in-progress keepalive write. Reuse
    // this pinned driver until we discard the entire session, never just poll().
    let driver = async {
        while let Ok(event) = time::timeout(Duration::from_secs(20), connection.poll()).await {
            if !alive(event) {
                break;
            }
            worker.checkpoint();
            tokio::task::yield_now().await;
        }
    };
    tokio::pin!(driver);
    loop {
        worker.checkpoint();
        // Check producer closure before taking so a last concurrent admission
        // cannot be missed between an empty scan and the shutdown decision.
        let closed = rx.is_closed();
        if let Some(mut item) = rx.take() {
            let options = PublishOptions::new(QoS::AtMostOnce);
            let Ok(ticket) = client.try_publish_tracked(
                std::mem::take(&mut item.topic),
                std::mem::take(&mut item.payload),
                options,
            ) else {
                return;
            };
            item.attempted();
            let done = ticket.wait_async();
            tokio::pin!(done);
            let until = item.deadline.min(Instant::now() + Duration::from_secs(5));
            tokio::select! {
                biased;
                result = &mut done => {
                    if !matches!(result, Ok(PublishResult::Qos0Flushed)) { return; }
                    item.complete();
                }
                _ = time::sleep_until(until) => return,
                _ = &mut driver => return,
            }
            tokio::task::yield_now().await;
        } else if closed {
            return;
        } else {
            tokio::select! {
                _ = &mut driver => return,
                _ = rx.changed() => {}
            }
        }
    }
}

fn alive(event: Result<Event, rumqttc::ConnectionError>) -> bool {
    !matches!(
        event,
        Err(_) | Ok(Event::Incoming(Incoming::Disconnect | Incoming::ConnAck(_)))
    )
}
