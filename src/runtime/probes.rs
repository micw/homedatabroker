//! Optional, bounded HTTP/1 listener for kubelet. No remote health checks.
use super::{health::Health, metrics::Metrics};
use bytes::Bytes;
use http_body_util::Full;
use hyper::{
    Method, Request, Response, StatusCode, body::Incoming, server::conn::http1, service::service_fn,
};
use hyper_util::rt::TokioIo;
use std::sync::Arc;
use std::{convert::Infallible, time::Duration};
use tokio::{net::TcpListener, task::JoinSet, time::timeout};

fn response(
    health: &Health,
    metrics: &Metrics,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    if request.method() == Method::GET && request.uri().path() == "/metrics" {
        let mut reply = Response::new(Full::new(Bytes::from(metrics.render())));
        reply.headers_mut().insert(
            hyper::header::CONTENT_TYPE,
            hyper::header::HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
        );
        return Ok(reply);
    }
    let state = health.probes();
    let status = match (request.method(), request.uri().path()) {
        (&Method::GET, "/health/live" | "/healthcheck") if state.live => StatusCode::OK,
        (&Method::GET, "/health/ready") if state.ready => StatusCode::OK,
        (&Method::GET, "/health/live" | "/healthcheck" | "/health/ready") => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        _ => StatusCode::NOT_FOUND,
    };
    let text = if status == StatusCode::OK {
        "OK"
    } else {
        "Not available"
    };
    let mut reply = Response::new(Full::new(Bytes::from_static(text.as_bytes())));
    *reply.status_mut() = status;
    Ok(reply)
}

pub(super) async fn serve(
    listener: TcpListener,
    health: Health,
    metrics: Metrics,
) -> Result<(), &'static str> {
    let metrics = Arc::new(metrics);
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            Some(done) = clients.join_next(), if !clients.is_empty() => {
                done.map_err(|_| "health handler failed")?;
            }
            accepted = listener.accept(), if clients.len() < 32 => {
                let (stream, _) = match accepted {
                    Ok(pair) => pair,
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::InvalidInput | std::io::ErrorKind::NotConnected) => return Err("health listener failed"),
                    Err(_) => {
                        // A peer may abort between queuing the connection and accept().
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                let state = health.clone();
                let metrics = metrics.clone();
                clients.spawn(async move {
                    let service = service_fn(move |request| std::future::ready(response(&state, &metrics, request)));
                    let connection = http1::Builder::new().keep_alive(false).max_headers(32).max_buf_size(8192)
                        .serve_connection(TokioIo::new(stream), service);
                    // A client disconnect or slow request is not a worker failure.
                    let _ = timeout(Duration::from_secs(3), connection).await;
                });
            }
        }
    }
}
