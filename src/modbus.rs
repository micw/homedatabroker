//! Scheduled, read-only Modbus IP (ADR 0012). One owner per endpoint.
mod config;
mod wire;

use crate::{
    measurement::{Measurement, MeasurementBatch, MetricKey, MetricName, SourceId},
    runtime::{WorkerResult, health::Worker, metrics, notice, schedule::Schedule},
};
use std::{
    collections::HashMap,
    time::{Duration, Instant, SystemTime},
};
use tokio::time;

#[derive(Clone, Copy, Eq, PartialEq, Hash)]
enum Protocol {
    Tcp,
    Udp,
}

#[derive(Eq, PartialEq, Hash)]
struct Endpoint {
    protocol: Protocol,
    host: String,
    port: u16,
}

pub struct Modbus {
    endpoint: Endpoint,
    unit: u8,
    schedule: Schedule,
    metrics: Vec<config::Metric>,
}

struct Poll {
    id: String,
    unit: u8,
    schedule: Schedule,
    metrics: Vec<config::Metric>,
    stats: metrics::Source,
    next: SystemTime,
    last_warning: Option<time::Instant>,
}

#[derive(Default)]
pub(crate) struct Groups(HashMap<Endpoint, Vec<Poll>>);

impl Groups {
    pub(crate) fn add(&mut self, id: String, cfg: Modbus, stats: metrics::Source) {
        self.0.entry(cfg.endpoint).or_default().push(Poll {
            id,
            unit: cfg.unit,
            schedule: cfg.schedule,
            metrics: cfg.metrics,
            stats,
            next: SystemTime::UNIX_EPOCH,
            last_warning: None,
        });
    }

    pub(crate) fn start(
        self,
        tasks: &mut crate::runtime::Supervisor,
        emit: impl Fn(MeasurementBatch) -> WorkerResult + Send + Clone + 'static,
    ) {
        for (endpoint, polls) in self.0 {
            tasks.source(|worker| run(worker, wire::Client::new(endpoint), polls, emit.clone()));
        }
    }
}

impl Poll {
    fn schedule_next(&mut self, now: SystemTime) {
        self.next = now + self.schedule.delay(now);
    }

    fn failed(&mut self, reason: wire::Error) {
        self.stats.poll_failed();
        let now = time::Instant::now();
        if self
            .last_warning
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(30))
        {
            self.last_warning = Some(now);
            let category = match reason {
                wire::Error::Transport => "transport",
                wire::Error::Timeout => "timeout",
                wire::Error::Frame => "invalid response",
                wire::Error::Exception(_) => "device exception",
            };
            notice(format!("WARN Modbus poll failed: {category}"));
        }
    }
}

async fn run(
    worker: Worker,
    mut client: wire::Client,
    mut polls: Vec<Poll>,
    emit: impl Fn(MeasurementBatch) -> WorkerResult,
) -> WorkerResult {
    let now = SystemTime::now();
    for p in &mut polls {
        p.schedule_next(now);
    }
    loop {
        worker.checkpoint();
        // Declaration order breaks ties; only the completed poll is rescheduled.
        let poll = polls
            .iter_mut()
            .min_by_key(|p| p.next)
            .ok_or("empty Modbus group")?;
        let delay = poll
            .next
            .duration_since(SystemTime::now())
            .unwrap_or_default();
        if !delay.is_zero() {
            time::sleep(delay.min(Duration::from_secs(5))).await;
            continue;
        }
        for metric in &poll.metrics {
            worker.checkpoint();
            let data = match client
                .read(poll.unit, metric.register, metric.format.words())
                .await
            {
                Ok(data) => data,
                Err(reason) => {
                    poll.failed(reason);
                    break;
                }
            };
            let Some(value) = metric.format.decode_value(&data, metric.scale) else {
                poll.failed(wire::Error::Frame);
                break;
            };
            let sample = Measurement {
                key: MetricKey {
                    source: SourceId(poll.id.clone()),
                    name: MetricName(metric.id.clone()),
                    labels: Default::default(),
                },
                value,
                unit: metric.unit.clone(),
                timestamp: SystemTime::now(),
            };
            poll.stats.measurements(1);
            emit(MeasurementBatch {
                received_at: Instant::now(),
                measurements: vec![sample],
            })?;
        }
        poll.schedule_next(SystemTime::now());
        tokio::task::yield_now().await;
    }
}
