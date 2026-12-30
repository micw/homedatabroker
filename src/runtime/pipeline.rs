//! First runnable slice: scheduled test measurements to serial console workers.
use super::{Supervisor, WorkerResult, dispatch, dummy::Generator, health::Worker, metrics, queue};
use crate::{Plan, measurement::MeasurementBatch, routing::Router};
use std::{
    collections::HashMap,
    future::Future,
    io::{self, Write},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, SystemTime},
};
use tokio::{
    sync::oneshot,
    time::{self, Instant},
};

const IDLE_CHECK: Duration = Duration::from_secs(5);
const MAX_FIELD: usize = 256;

// Bound work before the synchronous router materializes its complete fan-out.
// This ceiling is for the synthetic source only, not a general ingress policy.
fn preflight(plan: &Plan) -> WorkerResult {
    if plan.sources.is_empty() || plan.outputs.is_empty() {
        return Err("run requires at least one source and one output");
    }
    if plan.sources.len() > 32 || plan.outputs.len() > 8 {
        return Err("test pipeline supports at most 32 sources and 8 outputs");
    }
    let mut routes = HashMap::new();
    for output in &plan.outputs {
        if output.id.len() > MAX_FIELD {
            return Err("output ID exceeds 256 bytes");
        }
        match &output.config {
            crate::Output::Console(config) => {
                for metric in &config.metrics {
                    *routes.entry(metric.source.clone()).or_insert(0usize) += 1;
                }
            }
            crate::Output::OpenMetrics(config) => {
                for rule in &config.metrics {
                    if rule.labels.len() > 16
                        || rule
                            .labels
                            .iter()
                            .any(|(k, v)| k.len() > MAX_FIELD || v.len() > MAX_FIELD)
                        || rule.name.as_ref().is_some_and(|s| s.len() > MAX_FIELD)
                    {
                        return Err("OpenMetrics mapping exceeds label or name limits");
                    }
                    *routes
                        .entry(format!("{}.{}", rule.source_id(), rule.metric_name()))
                        .or_insert(0usize) += 1;
                }
            }
        }
    }
    if routes.values().sum::<usize>() > 512 {
        return Err("test pipeline supports at most 512 output rules");
    }
    for source in &plan.sources {
        if source.id.len() > MAX_FIELD {
            return Err("source ID exceeds 256 bytes");
        }
        let crate::Source::Dummy(dummy) = &source.config else {
            continue;
        };
        if dummy.metrics.len() > 256 {
            return Err("dummy source exceeds metric limit");
        }
        let mut projected = 0;
        for metric in &dummy.metrics {
            if metric.id.len() > MAX_FIELD
                || metric.unit.as_ref().is_some_and(|s| s.len() > MAX_FIELD)
            {
                return Err("dummy id or unit exceeds field limit");
            }
            let key = format!("{}.{}", source.id, metric.id);
            projected += routes.get(key.as_str()).copied().unwrap_or(0);
            if projected > 512 {
                return Err("too many projections per dummy acquisition");
            }
        }
    }
    Ok(())
}

/// Start only after the entire local plan and all generator parameters check out.
/// Return loss diagnostics to the CLI; never block the executor on stderr.
pub async fn run(plan: Plan, shutdown: impl Future<Output = ()>) -> Result<String, String> {
    run_with_probes(plan, shutdown, None).await
}

/// Bind explicitly when requested. Port-free by default for local configurations.
pub async fn run_with_probes(
    plan: Plan,
    shutdown: impl Future<Output = ()>,
    address: Option<std::net::SocketAddr>,
) -> Result<String, String> {
    preflight(&plan)?;
    let router = Arc::new(plan.router()?);
    let mut telemetry = metrics::Metrics::default();
    let mut generators = Vec::new();
    let mut brokers = Vec::new();
    let mut groups = crate::modbus::Groups::default();
    for crate::Component { id, config } in plan.sources {
        match config {
            crate::Source::Dummy(config) => generators.push((
                Generator::new(crate::Component { id, config })?,
                telemetry.source(metrics::Kind::Dummy),
            )),
            crate::Source::Modbus(config) => {
                groups.add(id, config, telemetry.source(metrics::Kind::Modbus))
            }
            crate::Source::Mqtt(config) => brokers.push((
                crate::Component { id, config },
                telemetry.source(metrics::Kind::Mqtt),
            )),
        }
    }
    let listener = match address {
        Some(addr) => Some(
            tokio::net::TcpListener::bind(addr)
                .await
                .map_err(|_| "cannot bind health listener")?,
        ),
        None => None,
    };
    let mut tasks = Supervisor::default();
    let mut outputs = HashMap::new();
    let mut stats = Vec::new();
    for (index, output) in plan.outputs.into_iter().enumerate() {
        let (batches, bytes) = match &output.config {
            crate::Output::Console(_) => (64, 1024 * 1024),
            crate::Output::OpenMetrics(config) => config.limits(),
        };
        let (sender, receiver, counters) = queue::channel(batches, bytes)?;
        telemetry.output(
            matches!(&output.config, crate::Output::OpenMetrics(_)),
            counters.clone(),
        );
        stats.push((output.id.clone(), counters));
        outputs.insert(output.id.clone(), sender.with_id(&output.id));
        match output.config {
            crate::Output::Console(_) => {
                let writer = console_thread()?;
                tasks.output(|worker| console(worker, receiver, writer));
            }
            crate::Output::OpenMetrics(config) => {
                let sink = config.prepare()?.with_index(index);
                tasks.output(|worker| sink.run(worker, receiver));
            }
        }
    }
    let outputs = Arc::new(outputs);
    for (generator, source_stats) in generators {
        tasks.source(|worker| {
            produce(
                worker,
                generator,
                source_stats,
                router.clone(),
                outputs.clone(),
            )
        });
    }
    for (source, source_stats) in brokers {
        let outputs = outputs.clone();
        let router = router.clone();
        tasks.source(|worker| {
            crate::mqtt::run_observed(source, worker, source_stats.clone(), move |batch| {
                if !router.within_limit(&batch, 512) {
                    source_stats.projection_failed();
                    super::notice("ERROR MQTT acquisition exceeds projection limit".into());
                    return Ok(());
                }
                dispatch(&outputs, router.route(&batch))
            })
        });
    }
    // Each successful register read emits one measurement. The preflight
    // limit on total rules therefore also bounds this acquisition's fan-out.
    groups.start(&mut tasks, move |batch| {
        dispatch(&outputs, router.route(&batch))
    });
    // Only source tasks retain senders during shutdown.
    let result = if let Some(listener) = listener {
        let health = tasks.health();
        supervise(
            tasks,
            shutdown,
            super::probes::serve(listener, health, telemetry),
        )
        .await
    } else {
        tasks.run(shutdown).await
    };
    let mut report = String::new();
    for (id, counters) in stats {
        let s = counters.snapshot();
        if s.dropped_batches != 0
            || s.unsent_samples != 0
            || s.unknown_samples != 0
            || s.invalid_samples != 0
            || s.rejected_samples != 0
            || s.oversize_samples != 0
        {
            report.push_str(&format!(
                "output {}: dropped_batches={} dropped_samples={} unsent_samples={} unknown_samples={} rejected_samples={} invalid_samples={} oversize_samples={}\n",
                id.escape_debug(), s.dropped_batches, s.dropped_samples, s.unsent_samples, s.unknown_samples, s.rejected_samples, s.invalid_samples, s.oversize_samples
            ));
        }
    }
    match result {
        Ok(()) => Ok(report),
        Err(reason) => Err(format!("{reason}\n{report}")),
    }
}

// Even a terminal listener error must stop producers and drain accepted data.
async fn supervise(
    tasks: Supervisor,
    shutdown: impl Future<Output = ()>,
    probes: impl Future<Output = WorkerResult>,
) -> WorkerResult {
    let (fail, failed) = oneshot::channel();
    let health = tasks.health();
    let supervised = tasks.run(async {
        tokio::select! { _ = shutdown => (), _ = failed => () }
    });
    tokio::pin!(supervised);
    tokio::select! {
        result = &mut supervised => result,
        result = probes => {
            health.fail();
            let _ = fail.send(());
            let drain = supervised.await;
            result.and(drain).and(Err("health listener stopped"))
        }
    }
}

#[tokio::test(start_paused = true)]
async fn probe_failure_does_not_cancel_drain() {
    let mut tasks = Supervisor::default();
    let (finish, drained) = oneshot::channel();
    tasks.output(|_| async move {
        time::sleep(Duration::from_secs(2)).await;
        finish.send(()).unwrap();
        Ok(())
    });
    let result = supervise(tasks, std::future::pending(), async {
        Err("listener failure")
    })
    .await;
    assert_eq!(result, Err("listener failure"));
    drained.await.unwrap();
}

async fn produce(
    worker: Worker,
    mut source: Generator,
    stats: metrics::Source,
    router: Arc<Router>,
    outputs: Arc<HashMap<String, queue::Sender>>,
) -> WorkerResult {
    loop {
        let tick = Instant::now() + source.delay(SystemTime::now());
        loop {
            worker.checkpoint();
            time::sleep_until(tick.min(Instant::now() + IDLE_CHECK)).await;
            if Instant::now() >= tick {
                break;
            }
        }
        let batch = source.sample(SystemTime::now(), std::time::Instant::now())?;
        stats.measurements(batch.measurements.len());
        dispatch(&outputs, router.route(&batch))?;
    }
}

type WriteRequest = (Vec<u8>, oneshot::Sender<io::Result<()>>);

// A pipe reader can disappear or stop consuming. A blocked stdout write must
// neither stall Tokio nor keep its blocking pool alive past the drain deadline.
fn console_thread() -> Result<mpsc::SyncSender<WriteRequest>, &'static str> {
    let (tx, rx) = mpsc::sync_channel::<WriteRequest>(1);
    thread::Builder::new()
        .name("console".into())
        .spawn(move || {
            while let Ok((text, ack)) = rx.recv() {
                let result = {
                    let mut out = io::stdout().lock();
                    out.write_all(&text).and_then(|_| out.flush())
                };
                let _ = ack.send(result);
            }
        })
        .map_err(|_| "cannot start console writer")?;
    Ok(tx)
}

fn format_batch(batch: &MeasurementBatch) -> Result<Vec<u8>, &'static str> {
    let mut text = Vec::new();
    for m in &batch.measurements {
        let timestamp = jiff::Timestamp::try_from(m.timestamp)
            .map_err(|_| "invalid console timestamp")?
            .to_zoned_datetime(jiff::tz::TimeZone::system());
        let value = &m.value;
        writeln!(
            text,
            "{} {}.{} = {value} {}",
            timestamp.strftime("%Y-%m-%dT%H:%M:%S%.3f%:z"),
            m.key.source.0.escape_debug(),
            m.key.name.0.escape_debug(),
            m.unit.as_deref().unwrap_or_default().escape_debug()
        )
        .map_err(|_| "cannot format console output")?;
    }
    Ok(text)
}

async fn console(
    worker: Worker,
    mut rx: queue::Receiver,
    writer: mpsc::SyncSender<WriteRequest>,
) -> WorkerResult {
    loop {
        worker.checkpoint();
        let mut item = match time::timeout(IDLE_CHECK, rx.recv()).await {
            Err(_) => continue,
            Ok(None) => return Ok(()),
            Ok(Some(item)) => item,
        };
        let (ack, done) = oneshot::channel();
        writer
            .try_send((format_batch(item.batch())?, ack))
            .map_err(|_| "console writer unavailable")?;
        item.mark_attempted();
        done.await
            .map_err(|_| "console writer stopped")?
            .map_err(|_| "console write failed")?;
        item.complete();
    }
}
