//! Retained state has a separate clean session and one outstanding PUBACK.
use super::state::Stats;
use crate::runtime::{WorkerResult, health::Worker};
use rumqttc::{
    AsyncClient, Event, EventLoop, Incoming, LastWill, MqttOptions, Outgoing, PublishOptions,
    PublishResult, QoS,
};
use std::time::Duration;
use tokio::{sync::watch, time};

type Snapshots = watch::Receiver<Vec<(String, Vec<u8>)>>;
const INITIAL: Duration = Duration::from_millis(500);
const TIMEOUT: Duration = Duration::from_secs(5);

pub(super) async fn run(
    mut options: MqttOptions,
    availability: String,
    mut snapshots: Snapshots,
    worker: Worker,
    stats: Stats,
) -> WorkerResult {
    options.set_clean_session(true).set_last_will(LastWill::new(
        availability.clone(),
        "offline",
        QoS::AtLeastOnce,
        true,
    ));
    let mut delay = INITIAL;
    while snapshots.has_changed().is_ok() {
        worker.checkpoint();
        // Never poll a failed event loop again: its pending requests may now
        // describe expired or replaced values. Reconcile from watch instead.
        {
            let (client, mut connection) = AsyncClient::builder(options.clone())
                .capacity(1)
                .try_build()
                .map_err(|_| "invalid MQTT state output options")?;
            let handshake = tokio::select! {
                _ = closed(&mut snapshots) => return Ok(()),
                event = time::timeout(TIMEOUT, connection.poll()) => event,
            };
            if matches!(handshake, Ok(Ok(Event::Incoming(Incoming::ConnAck(_))))) {
                stats.connected(true);
                let session = Session {
                    client,
                    stats: &stats,
                };
                // Keep poll alive across watch updates, ticket completions and
                // keepalives. Cancellation always drops the entire connection.
                let driver = drive(&mut connection, &worker);
                tokio::pin!(driver);
                let drained = tokio::select! {
                    biased;
                    result = session.reconcile(&availability, &mut snapshots, &mut delay) => result.is_ok(),
                    _ = &mut driver => false,
                };
                if drained {
                    // Offline was acknowledged. A graceful DISCONNECT avoids a
                    // duplicate will; losing it cannot undo the retained write.
                    if session.client.try_disconnect().is_ok() {
                        let _ = time::timeout(TIMEOUT, driver).await;
                    }
                    return Ok(());
                }
                if snapshots.has_changed().is_err() {
                    stats.failed();
                    return Err("MQTT state shutdown incomplete");
                }
            }
        }
        stats.failed();
        worker.checkpoint();
        let jitter = getrandom::u32().map_err(|_| "cannot jitter MQTT reconnect")? % 251;
        tokio::select! {
            _ = closed(&mut snapshots) => return Ok(()),
            _ = time::sleep(delay * (750 + jitter) / 1000) => {}
        }
        delay = (delay * 2).min(Duration::from_secs(10));
    }
    Ok(())
}

async fn closed(snapshots: &mut Snapshots) {
    while snapshots.changed().await.is_ok() {}
}

async fn drive(connection: &mut EventLoop, worker: &Worker) {
    // Broker options request 10 s keepalives; bound a stalled write below
    // the 30 s watchdog even when the producer has nothing to send.
    while let Ok(Ok(event)) = time::timeout(Duration::from_secs(20), connection.poll()).await {
        if matches!(
            event,
            Event::Incoming(Incoming::Disconnect | Incoming::ConnAck(_))
                | Event::Outgoing(Outgoing::Disconnect)
        ) {
            return;
        }
        worker.checkpoint();
        tokio::task::yield_now().await;
    }
}

struct Session<'a> {
    client: AsyncClient,
    stats: &'a Stats,
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        self.stats.connected(false);
    }
}

impl Session<'_> {
    async fn reconcile(
        &self,
        availability: &str,
        snapshots: &mut Snapshots,
        delay: &mut Duration,
    ) -> Result<(), ()> {
        // The producer always supplies the same ordered topics. None forces
        // an initial refresh even for empty (retained deletion) payloads.
        let mut acknowledged = vec![None; snapshots.borrow().len()];
        let mut online = false;
        while snapshots.has_changed().is_ok() {
            snapshots.mark_unchanged();
            for (index, previous) in acknowledged.iter_mut().enumerate() {
                if snapshots.has_changed().is_err() {
                    break;
                }
                // Read each topic immediately before handoff, not from a
                // batch captured before waiting for earlier PUBACKs.
                let (topic, payload) = {
                    let current = snapshots.borrow();
                    let (topic, payload) = &current[index];
                    if previous.as_ref() == Some(payload) {
                        continue;
                    }
                    (topic.clone(), payload.clone())
                };
                self.publish(topic, payload.clone()).await?;
                *previous = Some(payload);
            }
            // One acknowledged pass suffices. A slow broker may never see a
            // quiet pass. changed() below also sees updates made during ACKs.
            if snapshots.has_changed().is_err() {
                break;
            }
            if !online {
                self.publish(availability.to_owned(), b"online".to_vec())
                    .await?;
                online = true;
                *delay = INITIAL;
            }
            if snapshots.changed().await.is_err() {
                break;
            }
        }
        let topics: Vec<_> = snapshots
            .borrow()
            .iter()
            .map(|(topic, _)| topic.clone())
            .collect();
        for topic in topics {
            self.publish(topic, Vec::new()).await?;
        }
        self.publish(availability.to_owned(), b"offline".to_vec())
            .await
    }

    async fn publish(&self, topic: String, payload: Vec<u8>) -> Result<(), ()> {
        let bytes = topic.len() + payload.len();
        let ticket = self
            .client
            .try_publish_tracked(topic, payload, PublishOptions::at_least_once().retained())
            .map_err(|_| ())?;
        self.stats.attempted(bytes);
        let mut attempt = Attempt(Some(self.stats));
        match time::timeout(TIMEOUT, ticket.wait_async()).await {
            Ok(Ok(PublishResult::Qos1(_))) => {
                attempt.0 = None;
                self.stats.accepted();
                Ok(())
            }
            _ => Err(()),
        }
    }
}

// Includes cancellation by a failed driver or by the shared drain deadline.
struct Attempt<'a>(Option<&'a Stats>);
impl Drop for Attempt<'_> {
    fn drop(&mut self) {
        if let Some(stats) = self.0 {
            stats.unknown();
        }
    }
}
