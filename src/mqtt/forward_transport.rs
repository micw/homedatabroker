//! A clean session owns all events admitted since its CONNACK. Only the latest
//! observed state survives the session; its original expiry travels with it.
use super::forward::Target;
use crate::runtime::{WorkerResult, health::Worker, queue::Snapshot};
use bytes::Bytes;
use rumqttc::{AsyncClient, Event, EventLoop, Incoming, Outgoing, PublishOptions, PublishResult};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::{
    sync::watch,
    time::{self, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(5);
const INITIAL: Duration = Duration::from_millis(500);

#[derive(Clone)]
struct Message {
    route: usize,
    payload: Bytes,
    received: Instant,
}

enum Delivery {
    Data(Message),
    Offline,
}

struct Flight {
    received: Instant,
    bytes: usize,
    state: bool,
}

#[derive(Default)]
struct Queue {
    counts: Snapshot,
    events: VecDeque<Message>,
    flights: VecDeque<Flight>,
    latest: Option<Message>,
    expires: Option<Instant>,
    // Pending with no latest value denotes an expired observation, not startup.
    pending: bool,
    expired_at: Option<Instant>,
    fallback_bytes: usize,
}

impl Queue {
    fn expire(&mut self) {
        if self.expires.is_some_and(|at| at <= Instant::now()) {
            self.latest = None;
            self.expired_at = self.expires.take();
            self.pending = true;
            self.counts.expired_samples = self.counts.expired_samples.saturating_add(1);
        }
    }

    fn next(&mut self, capacity: usize, draining: bool, prefer_event: bool) -> Option<Delivery> {
        // Never displace an admitted event. Give state and events alternate
        // turns when both are ready, with at most one outstanding state ACK.
        if !draining
            && self.pending
            && self.flights.len() + self.events.len() < capacity
            && (!prefer_event || self.events.is_empty())
            && !self.flights.iter().any(|f| f.state)
        {
            self.expire();
            self.pending = false;
            return Some(
                self.latest
                    .clone()
                    .map_or(Delivery::Offline, Delivery::Data),
            );
        }
        self.events.pop_front().map(Delivery::Data)
    }

    fn disconnected(&mut self) {
        self.counts.mqtt_connected = false;
        self.counts.unsent_samples = self
            .counts
            .unsent_samples
            .saturating_add(self.events.len() as u64);
        self.counts.unknown_samples = self
            .counts
            .unknown_samples
            .saturating_add(self.flights.len() as u64);
        self.events.clear();
        self.flights.clear();
        self.pending = self.latest.is_some() || self.expired_at.is_some();
    }
}

#[derive(Clone, Default)]
pub(crate) struct Stats(Arc<Mutex<Queue>>);

impl Stats {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn telemetry(&self) -> (Snapshot, Duration) {
        let q = self.lock();
        let mut s = q.counts;
        let mut age = Duration::ZERO;
        for item in q.events.iter().chain(q.latest.iter().filter(|_| q.pending)) {
            s.queued_samples += 1;
            s.pending_bytes += item.payload.len();
            age = age.max(item.received.elapsed());
        }
        if q.pending
            && let Some(since) = q.expired_at
        {
            s.queued_samples += 1;
            s.pending_bytes += q.fallback_bytes;
            age = age.max(since.elapsed());
        }
        for item in &q.flights {
            s.in_flight_samples += 1;
            s.pending_bytes += item.bytes;
            age = age.max(item.received.elapsed());
        }
        s.queued_batches = s.queued_samples;
        s.in_flight_batches = s.in_flight_samples;
        (s, age)
    }
}

pub(crate) struct Sender {
    stats: Stats,
    changed: watch::Sender<()>,
    state: Option<(usize, Duration)>,
    capacity: usize,
}

impl Sender {
    pub(crate) fn send(&self, route: usize, payload: Bytes) {
        let mut q = self.stats.lock();
        let message = Message {
            route,
            payload,
            received: Instant::now(),
        };
        if let Some((_, ttl)) = self.state.filter(|(index, _)| *index == route) {
            q.expire();
            if q.pending && q.latest.is_some() {
                q.counts.superseded_samples = q.counts.superseded_samples.saturating_add(1);
            }
            q.expires = Some(message.received + ttl);
            q.latest = Some(message);
            q.pending = true;
            q.expired_at = None;
        } else if !q.counts.mqtt_connected || q.events.len() + q.flights.len() >= self.capacity {
            q.counts.dropped_samples = q.counts.dropped_samples.saturating_add(1);
            q.counts.dropped_batches = q.counts.dropped_batches.saturating_add(1);
            return;
        } else {
            q.events.push_back(message);
        }
        drop(q);
        self.changed.send_replace(());
    }
}

pub(crate) struct Session {
    renewal: Option<Duration>,
    target: Target,
    stats: Stats,
    changed: watch::Receiver<()>,
}

pub(crate) fn channel(target: Target) -> (Sender, Session, Stats) {
    let (tx, rx) = watch::channel(());
    let stats = Stats::default();
    if let Some(will) = &target.will {
        stats.lock().fallback_bytes = will.payload().len();
    }
    let sender = Sender {
        stats: stats.clone(),
        changed: tx,
        state: target
            .routes
            .iter()
            .enumerate()
            .find_map(|(i, r)| r.expiry.map(|ttl| (i, ttl))),
        capacity: target.max_in_flight,
    };
    let session = Session {
        renewal: target.renewal(),
        target,
        stats: stats.clone(),
        changed: rx,
    };
    (sender, session, stats)
}

impl Drop for Session {
    fn drop(&mut self) {
        let mut q = self.stats.lock();
        q.disconnected();
        q.latest = None;
        q.expires = None;
        q.expired_at = None;
        q.pending = false;
    }
}

async fn until(at: Option<Instant>) {
    match at {
        Some(at) => time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

// Also age the state during backoff, even if the broker stays down indefinitely.
async fn closed(changed: &mut watch::Receiver<()>, stats: &Stats) {
    loop {
        let expiry = {
            let mut q = stats.lock();
            q.expire();
            q.expires
        };
        tokio::select! {
            result = changed.changed() => if result.is_err() { return; },
            _ = until(expiry) => {}
        }
    }
}

impl Session {
    pub(crate) async fn run(mut self, worker: Worker) -> WorkerResult {
        let mut delay = INITIAL;
        while self.changed.has_changed().is_ok() {
            worker.checkpoint();
            let handshake = async {
                let options = self.target.options().await?;
                let (client, mut connection) = AsyncClient::builder(options)
                    .capacity(self.target.max_in_flight)
                    .try_build()
                    .map_err(|_| "invalid MQTT forward options")?;
                Ok::<_, &'static str>(
                    matches!(
                        connection.poll().await,
                        Ok(Event::Incoming(Incoming::ConnAck(_)))
                    )
                    .then_some((client, connection)),
                )
            };
            let connected = tokio::select! {
                biased;
                _ = closed(&mut self.changed, &self.stats) => return Ok(()),
                result = time::timeout(TIMEOUT, handshake) => result.ok().transpose()?.flatten(),
            };
            if let Some((client, mut connection)) = connected {
                delay = INITIAL;
                worker.checkpoint();
                self.stats.lock().counts.mqtt_connected = true;
                // Pin a single driver across notifications, deadlines and all
                // ticket completions. Never poll a failed connection again.
                let driver = drive(&mut connection, &worker);
                tokio::pin!(driver);
                let drained = tokio::select! {
                    biased;
                    result = self.forward(&client) => result.is_ok(),
                    _ = &mut driver => false,
                };
                self.stats.lock().disconnected();
                if drained {
                    if client.try_disconnect().is_ok() {
                        let _ = time::timeout(TIMEOUT, driver).await;
                    }
                    continue;
                }
                if self.changed.has_changed().is_err() {
                    return Err("MQTT forward shutdown incomplete");
                }
            }
            worker.checkpoint();
            let jitter = getrandom::u32().map_err(|_| "cannot jitter MQTT reconnect")? % 251;
            tokio::select! {
                _ = closed(&mut self.changed, &self.stats) => return Ok(()),
                _ = time::sleep(delay * (750 + jitter) / 1000) => {}
            }
            delay = (delay * 2).min(Duration::from_secs(10));
            let mut q = self.stats.lock();
            q.counts.retries = q.counts.retries.saturating_add(1);
        }
        Ok(())
    }

    async fn forward(&mut self, client: &AsyncClient) -> Result<(), ()> {
        let renew = self.renewal.map(|ttl| Instant::now() + ttl);
        let mut tickets = VecDeque::new();
        let mut sent_offline = false;
        let mut prefer_event = false;
        loop {
            let stopping = self.changed.has_changed().is_err();
            let rotating = renew.is_some_and(|at| at <= Instant::now());
            let deadline = {
                let mut q = self.stats.lock();
                q.expire();
                if stopping || rotating {
                    q.counts.mqtt_connected = false;
                }
                while tickets.len() < self.target.max_in_flight {
                    let delivery = match q.next(
                        self.target.max_in_flight,
                        stopping || rotating,
                        prefer_event,
                    ) {
                        Some(delivery) => delivery,
                        None if (stopping || rotating) && tickets.is_empty() => {
                            // A clean rotation suppresses the broker Will too. The next
                            // handshake may fail, so never leave retained online behind.
                            if sent_offline || self.target.will.is_none() {
                                return Ok(());
                            }
                            sent_offline = true;
                            Delivery::Offline
                        }
                        None => break,
                    };
                    let (topic, payload, received, retained) = match delivery {
                        Delivery::Data(m) => {
                            let route = &self.target.routes[m.route];
                            (&route.topic, m.payload, m.received, route.expiry.is_some())
                        }
                        Delivery::Offline => {
                            let will = self.target.will.as_ref().ok_or(())?;
                            (
                                &will.topic,
                                Bytes::from(will.payload()),
                                Instant::now(),
                                true,
                            )
                        }
                    };
                    prefer_event = retained;
                    let options = PublishOptions::at_least_once();
                    let bytes = payload.len();
                    let ticket = client
                        .try_publish_tracked(
                            topic.clone(),
                            payload,
                            if retained {
                                options.retained()
                            } else {
                                options
                            },
                        )
                        .map_err(|_| {
                            q.counts.unsent_samples = q.counts.unsent_samples.saturating_add(1);
                        })?;
                    q.flights.push_back(Flight {
                        received,
                        bytes,
                        state: retained,
                    });
                    q.counts.attempts = q.counts.attempts.saturating_add(1);
                    tickets.push_back(Box::pin(time::timeout(TIMEOUT, ticket.wait_async())));
                }
                (!stopping && !rotating)
                    .then(|| q.expires.into_iter().chain(renew).min())
                    .flatten()
            };
            // MQTT 3.1.1 orders PUBACKs. Each deadline starts at handoff, not
            // when the publication reaches the head of the acknowledgement FIFO.
            tokio::select! {
                biased;
                ack = async { tickets.front_mut().unwrap().await }, if !tickets.is_empty() => {
                    if !matches!(ack, Ok(Ok(PublishResult::Qos1(_)))) { return Err(()); }
                    tickets.pop_front();
                    let mut q = self.stats.lock();
                    q.flights.pop_front();
                    q.counts.accepted_samples = q.counts.accepted_samples.saturating_add(1);
                }
                _ = until(deadline) => {}
                _ = self.changed.changed(), if !stopping => {}
            }
        }
    }
}

async fn drive(connection: &mut EventLoop, worker: &Worker) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::health::Health;
    use hdb_config::{Cursor, Errors, Record, yaml};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
    };

    async fn connect(listener: &TcpListener) -> TcpStream {
        let (mut socket, _) = listener.accept().await.unwrap();
        assert_eq!(socket.read_u8().await.unwrap(), 0x10);
        let mut body = vec![0; socket.read_u8().await.unwrap() as usize];
        socket.read_exact(&mut body).await.unwrap();
        assert_eq!(body[7], 0x2e); // clean, QoS 1 retained will
        assert!(body.ends_with(br#"{"state":"off"}"#));
        socket.write_all(&[0x20, 2, 0, 0]).await.unwrap();
        socket
    }

    async fn publish(socket: &mut TcpStream, topic: u8, payload: &[u8], ack: bool) {
        assert_eq!(
            socket.read_u8().await.unwrap(),
            if topic == b's' { 0x33 } else { 0x32 }
        );
        let mut body = vec![0; socket.read_u8().await.unwrap() as usize];
        socket.read_exact(&mut body).await.unwrap();
        assert_eq!(&body[..3], &[0, 1, topic]);
        assert_eq!(&body[5..], payload);
        if ack {
            socket
                .write_all(&[0x40, 2, body[3], body[4]])
                .await
                .unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_does_not_extend_the_observer_deadline() {
        let stats = Stats::default();
        let (changed, _rx) = watch::channel(());
        let sender = Sender {
            stats: stats.clone(),
            changed,
            state: Some((0, Duration::from_secs(150))),
            capacity: 1,
        };
        sender.send(0, Bytes::from_static(b"online"));
        time::advance(Duration::from_secs(149)).await;
        stats.lock().disconnected();
        assert!(matches!(
            stats.lock().next(1, false, false),
            Some(Delivery::Data(_))
        ));
        time::advance(Duration::from_secs(1)).await;
        stats.lock().fallback_bytes = 42;
        stats.lock().expire();
        time::advance(Duration::from_secs(3)).await;
        let (snapshot, age) = stats.telemetry();
        assert_eq!(
            (snapshot.queued_batches, snapshot.pending_bytes, age),
            (1, 42, Duration::from_secs(3))
        );
        let mut q = stats.lock();
        assert!(matches!(q.next(1, false, false), Some(Delivery::Offline)));
        assert!(q.next(1, false, false).is_none());
        assert_eq!(q.counts.expired_samples, 1);
    }

    async fn setup(port: u16) -> (Sender, Session, Stats) {
        let node = yaml::parse(&format!(
            r#"mqttHost: 127.0.0.1
mqttPort: {port}
maxInFlight: 2
lastWill: {{topic: s, qos: 1, retain: true, payload: {{state: off}}}}
forward:
- {{source: test.event, topic: e, delivery: event, qos: 1, retain: false}}
- {{source: test.state, topic: s, delivery: state, qos: 1, retain: true, expireAfter: 3s, onExpire: lastWill}}
"#
        ))
        .unwrap();
        let mut errors = Errors::default();
        let cursor = Cursor {
            file: std::path::Path::new("test"),
            path: "test".into(),
            node: &node,
        };
        let target = Target::decode_fields(cursor.fields(&mut errors).unwrap(), &mut errors);
        let mut target = errors.finish(target).unwrap().unwrap();
        target.prepare().await.unwrap();
        channel(target)
    }

    #[tokio::test]
    async fn renewal_invalidates_upstream_before_a_failed_reconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (tx, mut session, stats) = setup(listener.local_addr().unwrap().port()).await;
        session.renewal = Some(Duration::from_secs(2));
        tx.send(1, Bytes::from_static(b"online"));
        let task = tokio::spawn(session.run(Health::default().register()));
        time::timeout(Duration::from_secs(12), async {
            let mut socket = connect(&listener).await;
            publish(&mut socket, b's', b"online", true).await;
            while stats.telemetry().0.accepted_samples == 0 {
                tokio::task::yield_now().await;
            }
            time::pause();
            time::advance(Duration::from_secs(2)).await;
            time::resume();
            publish(&mut socket, b's', br#"{"state":"off"}"#, true).await;
            assert_eq!(socket.read_u16().await.unwrap(), 0xe000);
            let (mut second, _) = listener.accept().await.unwrap();
            assert_eq!(second.read_u8().await.unwrap(), 0x10);
            // No CONNACK for the replacement session.
            assert_eq!(stats.telemetry().0.accepted_samples, 2);
            assert!(!stats.telemetry().0.mqtt_connected);
            drop(tx);
            task.await.unwrap().unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn unacked_events_are_lost_but_state_ages_across_sessions() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (tx, session, stats) = setup(listener.local_addr().unwrap().port()).await;
        tx.send(0, Bytes::from_static(b"before"));
        tx.send(1, Bytes::from_static(b"old"));
        tx.send(1, Bytes::from_static(b"current"));
        let task = tokio::spawn(session.run(Health::default().register()));
        let exercise = async {
            let mut socket = connect(&listener).await;
            publish(&mut socket, b's', b"current", true).await;
            while stats.telemetry().0.accepted_samples == 0 {
                tokio::task::yield_now().await;
            }
            for _ in 0..3 {
                tx.send(0, Bytes::from_static(b"same"));
            }
            publish(&mut socket, b'e', b"same", false).await;
            publish(&mut socket, b'e', b"same", false).await;
            tx.send(0, Bytes::from_static(b"full"));
            let counts = stats.telemetry().0;
            assert_eq!(counts.in_flight_samples, 2);
            assert_eq!(counts.dropped_samples, 3);
            assert_eq!(counts.superseded_samples, 1);
            time::pause();
            time::advance(TIMEOUT + Duration::from_secs(1)).await;
            time::resume();
            assert_eq!(socket.read(&mut [0]).await.unwrap(), 0);
            let mut socket = connect(&listener).await;
            publish(&mut socket, b's', br#"{"state":"off"}"#, true).await;
            tx.send(0, Bytes::from_static(b"last"));
            drop(tx);
            publish(&mut socket, b'e', b"last", true).await;
            publish(&mut socket, b's', br#"{"state":"off"}"#, true).await;
            assert_eq!(socket.read_u16().await.unwrap(), 0xe000);
            task.await.unwrap().unwrap();
            let counts = stats.telemetry().0;
            assert_eq!(counts.unknown_samples, 2);
            assert_eq!(counts.expired_samples, 1);
            assert_eq!(counts.accepted_samples, 4);
            assert!(!counts.mqtt_connected);
        };
        time::timeout(Duration::from_secs(15), exercise)
            .await
            .unwrap();
    }
}
