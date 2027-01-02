use super::{Broker, MAX_PACKET, Mqtt};
use crate::{
    Component,
    measurement::MeasurementBatch,
    runtime::{WorkerResult, health::Worker, metrics::Source, notice},
};
use rumqttc::{
    AsyncClient, Event, Incoming, MqttOptions, Outgoing, SubAck, SubscribeFilter,
    SubscribeReasonCode, Transport,
};
use std::time::Duration;
use tokio::time::{self, Instant};

const HANDSHAKE: Duration = Duration::from_secs(5);
const INITIAL: Duration = Duration::from_millis(500);
const CAP: Duration = Duration::from_secs(10);

impl Broker {
    pub(super) async fn options(&self) -> Result<MqttOptions, &'static str> {
        let nonce = getrandom::u64().map_err(|_| "cannot generate MQTT client id")?;
        let port = self.port();
        let mut options = MqttOptions::new(format!("hdb{nonce:016x}"), (&self.mqtt_host, port));
        options
            .set_clean_session(true)
            .set_keep_alive(10)
            // Incoming limit applies to Remaining Length; reserve the fixed header.
            .set_max_packet_size(MAX_PACKET - 5, MAX_PACKET)
            .set_read_batch_size(1);
        if self.mqtt_tls {
            // Reading platform roots can block, and need not repeat on reconnect.
            let transport = tokio::task::spawn_blocking(Transport::try_tls_with_default_config)
                .await
                .map_err(|_| "MQTT TLS setup failed")?
                .map_err(|_| "cannot load MQTT TLS roots")?;
            options.set_transport(transport);
        }
        self.apply_credentials(&mut options);
        Ok(options)
    }

    pub(super) fn apply_credentials(&self, options: &mut MqttOptions) {
        if let (Some(user), Some(password)) = (&self.mqtt_username, &self.mqtt_password)
            && !crate::java_blank(user)
            && !crate::java_blank(password)
        {
            options.set_credentials(user, password.clone());
        }
    }
}

enum Phase {
    Connecting,
    Subscribing(Option<u16>),
    Subscribed,
}

fn granted(ack: &SubAck, filters: &[SubscribeFilter]) -> bool {
    ack.return_codes.len() == filters.len() && ack.return_codes.iter().zip(filters)
        .all(|(code, requested)| matches!(code, SubscribeReasonCode::Success(qos) if *qos <= requested.qos))
}

/// The session, including packet ids and buffered events, is discarded on any
/// network failure. A new clean session sends exactly one multi-filter SUBSCRIBE.
pub async fn run(
    source: Component<Mqtt>,
    worker: Worker,
    emit: impl FnMut(MeasurementBatch) -> WorkerResult + Send,
) -> WorkerResult {
    run_observed(source, worker, Source::default(), emit, |_, _, _| {}).await
}

// The supervisor cancels intake by dropping the future during output drain.
struct Session<'a>(&'a Source);
impl Drop for Session<'_> {
    fn drop(&mut self) {
        self.0.disconnected();
    }
}

pub(crate) async fn run_observed(
    source: Component<Mqtt>,
    worker: Worker,
    stats: Source,
    mut emit: impl FnMut(MeasurementBatch) -> WorkerResult + Send,
    mut forward: impl FnMut(&str, &str, bytes::Bytes) + Send,
) -> WorkerResult {
    source.config.validate()?;
    if source
        .config
        .subscribe
        .iter()
        .flat_map(|s| &s.metrics)
        .any(|m| m.has_legacy_key())
    {
        notice("MQTT: $(JSON:KEY) is deprecated, use $(KEY) for iteration".into());
    }
    let filters = source.config.filters();
    let options = source.config.broker.options().await?;
    let mut backoff = INITIAL;
    let mut next_notice = Instant::now();
    loop {
        worker.checkpoint();
        let (client, mut connection) = AsyncClient::builder(options.clone())
            .capacity(1)
            .try_build()
            .map_err(|_| "invalid MQTT options")?;
        let session = Session(&stats);
        let mut phase = Phase::Connecting;
        let mut deadline = Instant::now() + HANDSHAKE;
        let reason = loop {
            // Absolute SUBACK deadline: even a flood of early publishes must
            // not keep an unacknowledged session alive indefinitely.
            if Instant::now() >= deadline {
                break "timeout";
            }
            let event = match time::timeout_at(deadline, connection.poll()).await {
                Ok(Ok(event)) => event,
                Ok(Err(_)) => break "connection failure",
                Err(_) => break "timeout",
            };
            match event {
                Event::Incoming(Incoming::ConnAck(_)) if matches!(phase, Phase::Connecting) => {
                    client
                        .try_subscribe_many(filters.iter().cloned())
                        .map_err(|_| "cannot enqueue MQTT subscriptions")?;
                    phase = Phase::Subscribing(None);
                    deadline = Instant::now() + HANDSHAKE;
                }
                Event::Outgoing(Outgoing::Subscribe(id)) => phase = Phase::Subscribing(Some(id)),
                Event::Incoming(Incoming::SubAck(ack)) => {
                    if !matches!(phase, Phase::Subscribing(Some(id)) if id == ack.pkid)
                        || !granted(&ack, &filters)
                    {
                        break "invalid or refused subscription";
                    }
                    phase = Phase::Subscribed;
                    stats.subscribed();
                    backoff = INITIAL;
                }
                Event::Incoming(Incoming::Publish(publish)) => {
                    if let Some(batch) =
                        source
                            .config
                            .dispatch(&source.id, &publish, &stats, &mut forward)
                    {
                        stats.measurements(batch.measurements.len());
                        emit(batch)?;
                    }
                }
                Event::Incoming(Incoming::Disconnect | Incoming::ConnAck(_)) => {
                    break "disconnected";
                }
                _ => {}
            }
            // Healthy quiet sessions produce a keepalive event every 10 s.
            // Bound even a stalled network write below the 30 s watchdog.
            if matches!(phase, Phase::Subscribed) {
                deadline = Instant::now() + Duration::from_secs(20);
            }
            worker.checkpoint();
            tokio::task::yield_now().await;
        };
        drop(session);
        stats.session_failed();
        drop(connection);
        drop(client);
        worker.checkpoint();
        if Instant::now() >= next_notice {
            notice(format!("MQTT {:?}: {reason}; reconnecting", source.id));
            next_notice = Instant::now() + Duration::from_secs(30);
        }
        let jitter = getrandom::u32().map_err(|_| "cannot jitter MQTT reconnect")? % 251;
        time::sleep(backoff * (750 + jitter) / 1000).await;
        backoff = (backoff * 2).min(CAP);
        stats.reconnect();
    }
}
