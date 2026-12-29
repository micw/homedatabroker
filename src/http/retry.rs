use std::error::Error;
use std::hash::{BuildHasher, RandomState};
use std::time::{Duration, SystemTime};

use reqwest::{Response, header};

/// Increasing uncertainty across failed attempts; only a 2xx settles the body.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Outcome {
    Unsent,
    Rejected,
    Unknown,
}

pub(super) struct Failure {
    pub outcome: Outcome,
    pub reason: String,
    pub retry_after: Option<Duration>,
}

impl Failure {
    pub fn classify(result: Result<Response, reqwest::Error>) -> Option<Self> {
        let response = match result {
            Ok(response) => response,
            Err(error) => {
                let (outcome, reason, retry) = if error.is_connect() && certificate_error(&error) {
                    (Outcome::Unsent, "TLS certificate", false)
                } else if error.is_builder() {
                    (Outcome::Unsent, "request construction", false)
                } else if error.is_connect() {
                    (Outcome::Unsent, "connect", true)
                } else {
                    (Outcome::Unknown, "lost response", true)
                };
                return Some(Self {
                    outcome,
                    reason: reason.into(),
                    retry_after: retry.then_some(Duration::ZERO),
                });
            }
        };
        if response.status().is_success() {
            return None;
        }
        // Never read a response body or expose a reason phrase from the peer.
        let status = response.status().as_u16();
        let retry_after = match status {
            429 | 503 => Some(
                response
                    .headers()
                    .get(header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(retry_after)
                    .unwrap_or_default(),
            ),
            408 | 500 | 502 | 504 => Some(Duration::ZERO),
            _ => None,
        };
        Some(Self {
            outcome: Outcome::Rejected,
            reason: status.to_string(),
            retry_after,
        })
    }
}

// io::Error::source skips the immediate inner error (the rustls error
// itself in tokio-rustls), so follow get_ref for those wrappers.
fn certificate_error(mut err: &(dyn Error + 'static)) -> bool {
    loop {
        if let Some(reason) = err.downcast_ref::<rustls::Error>() {
            return matches!(
                reason,
                rustls::Error::InvalidCertificate(_) | rustls::Error::NoCertificatesPresented
            );
        }
        let Some(next) = err
            .downcast_ref::<std::io::Error>()
            .and_then(|e| e.get_ref())
            .map(|e| e as &dyn Error)
            .or_else(|| err.source())
        else {
            return false;
        };
        err = next;
    }
}

fn retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)));
    }
    httpdate::parse_http_date(value)
        .ok()?
        .duration_since(SystemTime::now())
        .ok()
}

#[derive(Default)]
pub(super) struct Backoff(u64);

impl Backoff {
    pub fn next(&mut self) -> Duration {
        self.0 = (self.0 * 2).clamp(1, 30);
        // Fresh per-attempt randomness, no shared PRNG or security requirement.
        let jitter = RandomState::new().hash_one(self.0) % 201;
        Duration::from_millis(self.0 * (900 + jitter)).min(Duration::from_secs(30))
    }
}
