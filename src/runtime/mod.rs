//! Local lifecycle for long-lived workers. See ADR 0005.
mod dummy;
pub mod health;
pub(crate) mod metrics;
mod pipeline;
mod probes;
pub(crate) mod push;
pub mod queue;
pub(crate) mod schedule;

pub use pipeline::{run, run_with_probes};

use health::{Health, Worker};
use std::time::Duration;
use tokio::time::{self, Instant};

const DRAIN: Duration = Duration::from_secs(20);

use crate::routing::Delivery;
use std::{collections::HashMap, future::Future, io};
use tokio::{sync::watch, task::JoinSet};

/// Diagnostics must not block the executor if the log collector stops reading.
/// A saturated reporting channel drops log records, never measurement data.
pub(crate) fn notice(message: String) {
    use std::{
        io::Write,
        sync::{OnceLock, mpsc},
        thread,
    };
    static LOG: OnceLock<mpsc::SyncSender<String>> = OnceLock::new();
    let tx = LOG.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<String>(64);
        let _ = thread::Builder::new()
            .name("diagnostics".into())
            .spawn(move || {
                for line in rx {
                    let _ = writeln!(io::stderr(), "{line}");
                }
            });
        tx
    });
    let _ = tx.try_send(message);
}

/// The synchronous CLI only enters Tokio for commands doing actual work.
pub fn block_on<T>(work: impl Future<Output = T>) -> io::Result<T> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(work);
    // The supervisor already drained the workers. A cancelled DNS lookup or
    // native root load on Tokio's blocking pool must not extend that deadline.
    runtime.shutdown_background();
    Ok(result)
}

/// An error denotes a local worker failure. Remote errors belong inside the worker.
pub type WorkerResult = Result<(), &'static str>;

/// Submit complete acquisition groups without awaiting external work. A dead worker
/// is fatal, but must not prevent this acquisition reaching the other destinations.
pub fn dispatch(
    outputs: &HashMap<String, queue::Sender>,
    deliveries: Vec<Delivery>,
) -> WorkerResult {
    dispatch_to(deliveries, |id, batch| {
        outputs.get(id).map(|tx| tx.try_send(batch))
    })
}

fn dispatch_to(
    deliveries: Vec<Delivery>,
    send: impl Fn(&str, crate::measurement::MeasurementBatch) -> Option<Result<(), queue::Reject>>,
) -> WorkerResult {
    let mut result = Ok(());
    for Delivery { output_id, batch } in deliveries {
        match send(&output_id, batch) {
            Some(Ok(()) | Err(queue::Reject::Full | queue::Reject::Oversize)) => (),
            Some(Err(queue::Reject::Closed)) => result = Err("output closed"),
            None => result = Err("unconfigured output"),
        }
    }
    result
}

/// Own all task handles. No detached tasks and no implicit restart on panic.
#[derive(Default)]
pub struct Supervisor {
    tasks: JoinSet<WorkerResult>,
    stop: watch::Sender<bool>,
    health: Health,
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.health.fail();
    }
}

impl Supervisor {
    pub fn health(&self) -> Health {
        self.health.clone()
    }

    /// A source must be cancellation-safe; dropping it closes its producer handles.
    pub fn source<F>(&mut self, start: impl FnOnce(Worker) -> F)
    where
        F: Future<Output = WorkerResult> + Send + 'static,
    {
        let work = start(self.health.register());
        let mut stop = self.stop.subscribe();
        self.tasks.spawn(async move {
            tokio::select! {
                biased;
                _ = stop.changed() => Ok(()),
                result = work => result.and(Err("source exited unexpectedly")),
            }
        });
    }

    /// Outputs run until their producers are gone and all accepted work is handled.
    pub fn output<F>(&mut self, start: impl FnOnce(Worker) -> F)
    where
        F: Future<Output = WorkerResult> + Send + 'static,
    {
        let work = start(self.health.register());
        let stop = self.stop.subscribe();
        self.tasks.spawn(async move {
            work.await?;
            if *stop.borrow() {
                Ok(())
            } else {
                Err("output exited unexpectedly")
            }
        });
    }

    pub async fn run(mut self, shutdown: impl Future<Output = ()>) -> WorkerResult {
        if self.tasks.is_empty() {
            return Err("no workers configured");
        }
        self.health.running(true);
        let watchdog = async {
            while self.health.probes().live {
                time::sleep(Duration::from_secs(1)).await;
            }
        };
        let mut result = tokio::select! {
            biased;
            done = self.tasks.join_next() => match done {
                Some(Ok(Err(reason))) => Err(reason),
                _ => Err("critical worker failed"),
            },
            _ = watchdog => Err("worker watchdog expired"),
            _ = shutdown => Ok(()),
        };
        let deadline = Instant::now() + DRAIN;
        if result.is_err() {
            self.health.fail();
        }
        self.health.running(false);
        self.stop.send_replace(true);
        loop {
            match time::timeout_at(deadline, self.tasks.join_next()).await {
                Ok(Some(done)) => {
                    result = result.and(done.unwrap_or(Err("critical worker failed")));
                    if result.is_err() {
                        self.health.fail();
                    }
                }
                Ok(None) => return result,
                Err(_) => {
                    self.health.fail();
                    self.tasks.shutdown().await;
                    return result.and(Err("shutdown deadline exceeded"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::pending;

    #[test]
    fn current_thread_and_no_workers() {
        block_on(async {
            assert_eq!(
                tokio::runtime::Handle::current().runtime_flavor(),
                tokio::runtime::RuntimeFlavor::CurrentThread
            );
            assert!(Supervisor::default().run(pending()).await.is_err());
        })
        .unwrap();
    }

    #[tokio::test]
    async fn cancellation_releases_senders_and_drains_output() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let (signal, stop) = tokio::sync::oneshot::channel();
        let (flushed, observed) = tokio::sync::oneshot::channel();
        let mut tasks = Supervisor::default();
        tasks.output(|_| async move {
            assert_eq!(rx.recv().await, Some(42));
            assert_eq!(rx.recv().await, None);
            flushed.send(()).unwrap();
            Ok(())
        });
        tasks.source(|_| async move {
            tx.send(42).await.unwrap();
            signal.send(()).unwrap();
            pending().await
        });
        assert_eq!(tasks.run(async { stop.await.unwrap() }).await, Ok(()));
        observed.await.unwrap();
    }

    #[tokio::test]
    async fn unexpected_completion_error_and_panic_are_fatal() {
        let mut tasks = Supervisor::default();
        tasks.source(|_| async { Ok(()) });
        assert!(tasks.run(pending()).await.is_err());
        let mut tasks = Supervisor::default();
        tasks.output(|_| async { Err("failed") });
        assert_eq!(tasks.run(pending()).await, Err("failed"));
        let mut tasks = Supervisor::default();
        tasks.output(|_| async { panic!("lost worker") });
        assert!(tasks.run(pending()).await.is_err());
    }
}
