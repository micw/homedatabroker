//! Wire configured sources, scheduled sums and independent output workers.
use super::metrics::Counters;
use super::{
    Supervisor, WorkerResult, dispatch_to, dummy::Generator, health::Worker, metrics, queue,
};
use crate::{
    Plan,
    measurement::{MeasurementBatch, MetricKey},
    mqtt::latest,
    routing::Router,
};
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
    // A caller can compose or modify a public Plan after loading it. Never
    // allow an unvalidated source to alias a validated source.message route.
    let mut ids = std::collections::HashSet::new();
    if plan
        .sources
        .iter()
        .any(|s| s.id.is_empty() || s.id.contains('.') || !ids.insert(&s.id))
    {
        return Err("source IDs must be unique, nonempty and contain no dots");
    }
    ids.clear();
    if plan
        .outputs
        .iter()
        .any(|o| o.id.is_empty() || !ids.insert(&o.id))
    {
        return Err("output IDs must be unique and nonempty");
    }
    for source in &plan.sources {
        if let crate::Source::Mqtt(mqtt) = &source.config {
            mqtt.validate()?;
        }
    }
    crate::mqtt::state::validate(plan).map_err(|why| why.message)?;
    crate::mqtt::forward::validate(plan).map_err(|why| why.message)?;
    let mut routes = HashMap::new();
    for output in &plan.outputs {
        if output.id.len() > MAX_FIELD {
            return Err("output ID exceeds 256 bytes");
        }
        match &output.config {
            // Validated together, including cross-output topic ownership.
            crate::Output::State(_) | crate::Output::Forward(_) => {}
            crate::Output::Console(config) => {
                for metric in &config.metrics {
                    *routes.entry(metric.source.clone()).or_insert(0usize) += 1;
                }
            }
            crate::Output::Mqtt(config) => {
                if plan.sources.iter().any(
                    |source| matches!(&source.config,crate::Source::Mqtt(m) if config.overlaps(m)),
                ) {
                    return Err(
                        "MQTT output topic matches a local subscription on the same endpoint",
                    );
                }
                for rule in &config.routes {
                    *routes
                        .entry(format!("{}.{}", rule.source_id(), rule.metric_name()))
                        .or_insert(0usize) += 1;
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

#[test]
fn composed_plans_cannot_alias_observer_inputs() {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/meshcore.yaml");
    let mut plan = crate::load(&fixture).unwrap();
    assert!(preflight(&plan).is_ok());
    let other = crate::load(&fixture).unwrap().sources.remove(0);
    plan.sources.push(other);
    assert!(preflight(&plan).is_err());
    plan.sources[1].id = "observer.extra".into();
    assert!(preflight(&plan).is_err());
    plan.sources[1].id = "other".into();
    assert!(preflight(&plan).is_ok());

    // A caller can use Config::decode directly, bypassing Loader::component.
    use hdb_config::{Config, Cursor, Errors, yaml};
    let node=yaml::parse("mqttHost: localhost\nsubscribe:\n- {topics: [a], extract: MESSAGE, message: packets}\n- {topics: [b], extract: MESSAGE, message: packets}").unwrap();
    let mut errors = Errors::default();
    let decoded = crate::mqtt::Mqtt::decode(
        Cursor {
            file: &fixture,
            path: "test".into(),
            node: &node,
        },
        &mut errors,
    );
    plan.sources[1].config = crate::Source::Mqtt(errors.finish(decoded).unwrap().unwrap());
    assert_eq!(
        preflight(&plan),
        Err("duplicate MQTT message name within source")
    );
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
    // Resolve every mounted identity before binding or starting any worker.
    let mut plan = plan;
    for out in &mut plan.outputs {
        if let crate::Output::Forward(target) = &mut out.config {
            target.prepare().await?;
        }
    }
    let router = Arc::new(plan.router()?);
    let program = crate::aggregation::Program::compile(&plan).map_err(|why| why.to_string())?;
    let mut sum_stats = Vec::new();
    let mut telemetry = metrics::Metrics::default();
    let mut generators = Vec::new();
    let mut brokers = Vec::new();
    let mut pushes = Vec::new();
    #[cfg(target_os = "linux")]
    let mut ports = Vec::new();
    let mut groups = crate::modbus::Groups::default();
    for crate::Component { id, config } in plan.sources {
        match config {
            crate::Source::Ecowitt(config) => {
                let stats = telemetry.source(metrics::Kind::Ecowitt);
                pushes.push((config.listen, config.path.clone(), (id, config, stats)));
            }
            crate::Source::Aggregation(_) => {
                sum_stats.push(telemetry.source(metrics::Kind::Aggregation))
            }
            crate::Source::Dummy(config) => generators.push((
                Generator::new(crate::Component { id, config })?,
                telemetry.source(metrics::Kind::Dummy),
            )),
            crate::Source::Modbus(config) => {
                groups.add(id, config, telemetry.source(metrics::Kind::Modbus))
            }
            #[cfg(target_os = "linux")]
            crate::Source::Serial(config) => ports.push((
                crate::Component { id, config },
                telemetry.source(metrics::Kind::Serial),
            )),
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
    let listeners = super::push::bind(pushes).await?;
    let mut tasks = Supervisor::default();
    let mut outputs = HashMap::new();
    let mut states = Vec::new();
    let mut forwards = crate::mqtt::forward::Router::default();
    let mut stats = Vec::new();
    for (index, output) in plan.outputs.into_iter().enumerate() {
        let (sender, counters) = match output.config {
            crate::Output::Forward(target) => {
                let (session, counters) = forwards.add(*target);
                tasks.output(|worker| session.run(worker));
                let counters = Counters::Forward(counters);
                telemetry.output(counters.clone());
                stats.push((output.id, counters));
                continue;
            }
            crate::Output::State(config) => {
                let (producer, session) = config.split();
                let counters = crate::mqtt::state::Stats::default();
                tasks.output(|worker| session.run(worker, counters.clone()));
                let counters = Counters::State(counters);
                telemetry.output(counters.clone());
                stats.push((output.id, counters));
                states.push(producer);
                continue;
            }
            crate::Output::Console(_) => {
                let (tx, rx, counters) = queue::channel(64, 1024 * 1024)?;
                let writer = console_thread()?;
                tasks.output(|worker| console(worker, rx, writer));
                (
                    Sink::Fifo(tx.with_id(&output.id)),
                    Counters::Console(counters),
                )
            }
            crate::Output::OpenMetrics(config) => {
                let (n, bytes) = config.limits();
                let (tx, rx, counters) = queue::channel(n, bytes)?;
                let sink = config.prepare()?.with_index(index);
                tasks.output(|worker| sink.run(worker, rx));
                (Sink::Fifo(tx.with_id(&output.id)), Counters::Http(counters))
            }
            crate::Output::Mqtt(config) => {
                let (tx, rx, counters) = config.channel();
                let routes = config.routes.clone();
                tasks.output(|worker| config.run(index, worker, rx, counters.clone()));
                (Sink::Latest(tx, routes), Counters::Mqtt(counters))
            }
        };
        telemetry.output(counters.clone());
        stats.push((output.id.clone(), counters));
        outputs.insert(output.id, sender);
    }
    let ingress = Ingress {
        router,
        outputs: Arc::new(outputs),
        inputs: program.inputs.clone(),
    };
    for listener in listeners {
        let sink = ingress.clone();
        tasks.source(|worker| {
            listener.serve(
                worker,
                move |(id, config, stats), headers, bytes| match config.report(id, headers, bytes) {
                    Ok(batch) => {
                        stats.measurements(batch.measurements.len());
                        sink.receive(&batch, stats)?;
                        Ok(hyper::StatusCode::NO_CONTENT)
                    }
                    Err(status) => {
                        stats.rejected_push(status == hyper::StatusCode::FORBIDDEN);
                        Ok(status)
                    }
                },
            )
        });
    }
    if !sum_stats.is_empty() {
        let sink = ingress.clone();
        tasks.source(|worker| {
            program.run(worker, sum_stats, move |batch, missing| {
                for key in missing {
                    sink.unavailable(key);
                }
                for state in &mut states {
                    state.tick(&batch, missing);
                }
                sink.forward(&batch)
            })
        });
    }
    for (generator, source_stats) in generators {
        tasks.source(|worker| produce(worker, generator, source_stats, ingress.clone()));
    }
    #[cfg(target_os = "linux")]
    for (source, stats) in ports {
        let sink = ingress.clone();
        tasks.source(|worker| {
            crate::serial::run(source, worker, stats.clone(), move |batch| {
                sink.receive(&batch, &stats)
            })
        });
    }
    let forwards = Arc::new(forwards);
    for (source, source_stats) in brokers {
        let messages = forwards.clone();
        let sink = ingress.clone();
        tasks.source(|worker| {
            crate::mqtt::run_observed(
                source,
                worker,
                source_stats.clone(),
                move |batch| sink.receive(&batch, &source_stats),
                move |source, name, bytes| messages.send(source, name, bytes),
            )
        });
    }
    drop(forwards);
    // Each register read emits one measurement, so the total rule limit
    // also bounds Modbus fan-out. Only sources may retain senders during drain.
    groups.start(&mut tasks, move |batch| {
        ingress.inputs.observe(&batch);
        ingress.forward(&batch)
    });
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
        let s = counters.telemetry().0;
        if s.dropped_batches != 0
            || s.unsent_samples != 0
            || s.unknown_samples != 0
            || s.expired_samples != 0
            || s.invalid_samples != 0
            || s.rejected_samples != 0
            || s.oversize_samples != 0
        {
            report.push_str(&format!(
                "output {}: dropped_batches={} dropped_samples={} unsent_samples={} unknown_samples={} rejected_samples={} invalid_samples={} oversize_samples={} expired_samples={} superseded_samples={}\n",
                id.escape_debug(), s.dropped_batches, s.dropped_samples, s.unsent_samples, s.unknown_samples, s.rejected_samples, s.invalid_samples, s.oversize_samples,s.expired_samples,s.superseded_samples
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

enum Sink {
    Fifo(queue::Sender),
    Latest(latest::Sender, Vec<crate::routing::Rule>),
}

#[derive(Clone)]
struct Ingress {
    router: Arc<Router>,
    outputs: Arc<HashMap<String, Sink>>,
    inputs: Arc<crate::aggregation::Inputs>,
}

impl Ingress {
    fn receive(&self, batch: &MeasurementBatch, stats: &metrics::Source) -> WorkerResult {
        self.inputs.observe(batch);
        if !self.router.within_limit(batch, 512) {
            stats.projection_failed();
            super::notice("ERROR acquisition exceeds projection limit".into());
            return Ok(());
        }
        self.forward(batch)
    }

    fn forward(&self, batch: &MeasurementBatch) -> WorkerResult {
        dispatch_to(self.router.route(batch), |id, batch| {
            self.outputs.get(id).map(|s| match s {
                Sink::Fifo(tx) => tx.try_send(batch),
                Sink::Latest(tx, _) => tx.try_send(batch),
            })
        })
    }

    fn unavailable(&self, key: &MetricKey) {
        for sink in self.outputs.values() {
            if let Sink::Latest(tx, routes) = sink {
                for rule in routes {
                    if rule.source_id() == key.source.0
                        && rule.metric_name() == key.name.0
                        && let Some(topic) = &rule.name
                    {
                        tx.clear(topic);
                    }
                }
            }
        }
    }
}

async fn produce(
    worker: Worker,
    mut source: Generator,
    stats: metrics::Source,
    ingress: Ingress,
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
        ingress.receive(&batch, &stats)?;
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
