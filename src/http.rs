//! Serial, best-effort VictoriaMetrics import. See ADR 0007.
mod config;
mod encode;
pub(crate) use encode::valid_labels;
mod retry;
#[cfg(test)]
mod tests;

use bytes::Bytes;
pub use config::OpenMetrics;
use encode::Candidate;
use reqwest::{Client, RequestBuilder, header};
use std::time::Duration;
use tokio::time::{Instant, sleep, timeout};

use crate::runtime::{
    WorkerResult,
    health::Worker,
    notice,
    queue::{Pending, Receiver},
};
use retry::{Failure, Outcome};

const CHECK_IN: Duration = Duration::from_secs(5);

impl OpenMetrics {
    /// Multiple output IDs may address the same import destination.
    pub(crate) fn destination(&self) -> &str {
        self.url.as_str()
    }

    pub fn prepare(self) -> Result<Output, &'static str> {
        self.validate()?;
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| "could not initialize HTTP client")?;
        let mut post = client
            .post(self.url)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8");
        if let (Some(user), Some(password)) = (self.username, self.password)
            && !crate::java_blank(&user)
            && !crate::java_blank(&password)
        {
            post = post.basic_auth(user, Some(password));
        }
        Ok(Output {
            post,
            batch: self.batch,
            index: 0,
            last_report: None,
            last_invalid: None,
            cooldown: None,
        })
    }
}

pub struct Output {
    post: RequestBuilder,
    batch: config::Batch,
    index: usize,
    last_report: Option<Instant>,
    last_invalid: Option<Instant>,
    cooldown: Option<Instant>,
}

#[derive(Default)]
struct Body {
    items: Vec<Pending>,
    text: String,
    samples: usize,
}

fn report_due(last: &mut Option<Instant>) -> bool {
    if last.is_some_and(|time| time.elapsed() < Duration::from_secs(30)) {
        return false;
    }
    *last = Some(Instant::now());
    true
}

impl Output {
    pub fn with_index(mut self, index: usize) -> Self {
        self.index = index;
        self
    }

    pub async fn run(mut self, worker: Worker, mut rx: Receiver) -> WorkerResult {
        let mut next = None;
        loop {
            let body = self.collect(&worker, &mut rx, &mut next).await;
            if body.items.is_empty() {
                return Ok(());
            }
            if let Some(last) = self.cooldown.take() {
                sleep(Duration::from_secs(1).saturating_sub(last.elapsed())).await;
            }
            self.deliver(&worker, &rx, body).await?;
        }
    }

    async fn collect(
        &mut self,
        worker: &Worker,
        rx: &mut Receiver,
        next: &mut Option<Candidate>,
    ) -> Body {
        let mut body = Body::default();
        let mut backlog = None;
        loop {
            worker.checkpoint();
            let candidate = if let Some(saved) = next.take() {
                saved
            } else {
                let mut wait = CHECK_IN;
                if let Some(first) = body.items.first() {
                    wait = wait.min(
                        self.batch
                            .interval()
                            .saturating_sub(first.enqueued_at().elapsed()),
                    );
                    // Once due, finish packing already available backlog without
                    // allowing a steady stream of new arrivals to defer the POST.
                    if (wait.is_zero() || rx.is_full()) && backlog.is_none() {
                        backlog = Some(rx.snapshot().queued_batches);
                    }
                }
                let item = if let Some(left) = &mut backlog {
                    if *left == 0 {
                        break;
                    }
                    *left -= 1;
                    let Ok(item) = rx.try_recv() else {
                        break;
                    };
                    item
                } else {
                    match timeout(wait, rx.recv()).await {
                        Err(_) => continue,
                        Ok(None) => break,
                        Ok(Some(item)) => item,
                    }
                };
                let Some(encoded) = self.encode(item).await else {
                    continue;
                };
                encoded
            };
            if !body.items.is_empty()
                && (candidate.samples > self.batch.samples() - body.samples
                    || candidate.body.len() > self.batch.bytes() - body.text.len())
            {
                *next = Some(candidate);
                break;
            }
            body.items.push(candidate.item);
            body.samples += candidate.samples;
            body.text.push_str(&candidate.body);
            if body.samples >= self.batch.samples() || body.text.len() == self.batch.bytes() {
                break;
            }
        }
        body
    }

    async fn deliver(&mut self, worker: &Worker, rx: &Receiver, body: Body) -> WorkerResult {
        let Body {
            mut items, text, ..
        } = body;
        let data = Bytes::from(text);
        let started = Instant::now();
        let mut backoff = retry::Backoff::default();
        let mut history = Outcome::Unsent;
        let mut retry = false;
        loop {
            worker.checkpoint();
            let request = self
                .post
                .try_clone()
                .ok_or("invalid HTTP template")?
                .body(data.clone());
            rx.record_attempt(retry);
            for item in &mut items {
                item.mark_attempted();
            }
            let Some(failure) = Failure::classify(request.send().await) else {
                for item in items {
                    item.complete();
                }
                return Ok(());
            };
            // A later rejection or connect failure doesn't resolve a lost response.
            history = history.max(failure.outcome);
            for item in &mut items {
                match history {
                    Outcome::Unsent => item.mark_unsent(),
                    Outcome::Rejected => item.mark_rejected(),
                    Outcome::Unknown => (),
                }
            }
            self.report(rx, &failure, started);
            let Some(minimum) = failure.retry_after else {
                self.cooldown = Some(Instant::now());
                return Ok(());
            };
            retry = true;
            let delay = backoff.next().max(minimum);
            let since = Instant::now();
            while since.elapsed() < delay {
                worker.checkpoint();
                sleep(delay.saturating_sub(since.elapsed()).min(CHECK_IN)).await;
                self.report(rx, &failure, started);
            }
        }
    }

    fn report_invalid(&mut self, invalid: usize) {
        if report_due(&mut self.last_invalid) {
            notice(format!(
                "WARN output[{}] HTTP invalid samples discarded in delivery: {invalid}",
                self.index
            ));
        }
    }

    fn report(&mut self, rx: &Receiver, failure: &Failure, started: Instant) {
        if !report_due(&mut self.last_report) {
            return;
        }
        let counts = rx.snapshot();
        let action = if failure.retry_after.is_some() {
            "retrying"
        } else {
            "terminal"
        };
        notice(format!(
            "ERROR output[{}] HTTP {} {action}, age={}s pending={} deliveries/{} bytes attempts={} retries={}",
            self.index,
            failure.reason,
            started.elapsed().as_secs(),
            counts.queued_batches + counts.in_flight_batches,
            counts.pending_bytes,
            counts.attempts,
            counts.retries
        ));
    }
}
