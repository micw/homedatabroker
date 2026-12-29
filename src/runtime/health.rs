//! Local progress only. Remote connectivity and delivery statistics are not probes.
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::time::Instant;

pub(super) const WATCHDOG: Duration = Duration::from_secs(30);

#[derive(Default)]
struct State {
    running: bool,
    failed: bool,
    workers: Vec<Progress>,
}

struct Progress {
    started: bool,
    last: Instant,
}

#[derive(Clone, Default)]
pub struct Health(Arc<Mutex<State>>);

#[derive(Debug, PartialEq)]
pub struct Probes {
    pub live: bool,
    pub ready: bool,
}

impl Health {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn register(&self) -> Worker {
        let mut state = self.lock();
        let index = state.workers.len();
        state.workers.push(Progress {
            started: false,
            last: Instant::now(),
        });
        Worker {
            health: self.clone(),
            index,
        }
    }

    pub(super) fn running(&self, running: bool) {
        self.lock().running = running;
    }

    pub(super) fn fail(&self) {
        self.lock().failed = true;
    }

    pub fn probes(&self) -> Probes {
        let state = self.lock();
        let live = !state.failed
            && (!state.running || state.workers.iter().all(|w| w.last.elapsed() < WATCHDOG));
        let ready = live
            && state.running
            && !state.workers.is_empty()
            && state.workers.iter().all(|w| w.started);
        Probes { live, ready }
    }
}

/// Held by the worker itself. Check in after local setup and at bounded idle or
/// retry intervals; never use an independent timer to mask a stuck operation.
pub struct Worker {
    health: Health,
    index: usize,
}

impl Worker {
    pub fn checkpoint(&self) {
        let mut state = self.health.lock();
        let worker = &mut state.workers[self.index];
        worker.last = Instant::now();
        worker.started = true;
    }
}
