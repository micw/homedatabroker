//! Bounded HTTP/1 POST transport. No device formats or probe routes here.
use super::{WorkerResult, health::Worker};
use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Body, Incoming},
    header,
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use std::{collections::HashMap, convert::Infallible, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{net::TcpListener, sync::mpsc, task::JoinSet, time};

const MAX_BODY: usize = 16 * 1024;

pub(crate) fn path(raw: &str) -> Option<&str> {
    if raw.is_empty()
        || !raw.starts_with('/')
        || raw.len() > 256
        || raw.contains("//")
        || raw.split('/').any(|p| matches!(p, "." | ".."))
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/-_.~".contains(&b))
    {
        return None;
    }
    Some(if raw == "/" {
        raw
    } else {
        raw.trim_end_matches('/')
    })
}

pub(super) struct Listener<T> {
    socket: TcpListener,
    routes: HashMap<String, T>,
}

pub(super) async fn bind<T>(
    entries: Vec<(SocketAddr, String, T)>,
) -> Result<Vec<Listener<T>>, &'static str> {
    let mut groups = HashMap::<_, HashMap<_, _>>::new();
    for (addr, path, route) in entries {
        if groups
            .entry(addr)
            .or_default()
            .insert(path, route)
            .is_some()
        {
            return Err("duplicate HTTP push route");
        }
    }
    let mut result = Vec::new();
    for (addr, routes) in groups {
        let socket = TcpListener::bind(addr)
            .await
            .map_err(|_| "cannot bind HTTP push listener")?;
        result.push(Listener { socket, routes });
    }
    Ok(result)
}

async fn body(mut input: Incoming) -> Result<Vec<u8>, StatusCode> {
    if input.size_hint().lower() > MAX_BODY as u64 {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    let mut bytes = Vec::new();
    while let Some(frame) = input.frame().await {
        let chunk = frame
            .map_err(|_| StatusCode::BAD_REQUEST)?
            .into_data()
            .map_err(|_| StatusCode::BAD_REQUEST)?;
        if chunk.len() > MAX_BODY - bytes.len() {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

type Handler<T> =
    dyn Fn(&T, &header::HeaderMap, &[u8]) -> Result<StatusCode, &'static str> + Send + Sync;

struct Service<T> {
    routes: HashMap<String, T>,
    // Idle clients must not retain output senders when the source stops.
    handler: std::sync::Weak<Handler<T>>,
    failure: mpsc::Sender<&'static str>,
}

impl<T> Service<T> {
    async fn respond(&self, request: Request<Incoming>) -> StatusCode {
        let (parts, input) = request.into_parts();
        let Some(route) = path(parts.uri.path()).and_then(|p| self.routes.get(p)) else {
            return StatusCode::NOT_FOUND;
        };
        if parts.method != Method::POST {
            return StatusCode::METHOD_NOT_ALLOWED;
        }
        if parts.uri.query().is_some() {
            return StatusCode::BAD_REQUEST;
        }
        let data = match body(input).await {
            Ok(data) => data,
            Err(status) => return status,
        };
        let Some(handler) = self.handler.upgrade() else {
            return StatusCode::SERVICE_UNAVAILABLE;
        };
        handler(route, &parts.headers, &data).unwrap_or_else(|why| {
            // A local failure is fatal even if the peer disconnects before the reply.
            let _ = self.failure.try_send(why);
            StatusCode::INTERNAL_SERVER_ERROR
        })
    }

    async fn connection(self: Arc<Self>, stream: tokio::net::TcpStream) {
        let service = service_fn(|request| async {
            let status = self.respond(request).await;
            let mut reply = Response::new(Empty::<Bytes>::new());
            *reply.status_mut() = status;
            if status == StatusCode::METHOD_NOT_ALLOWED {
                reply
                    .headers_mut()
                    .insert(header::ALLOW, header::HeaderValue::from_static("POST"));
            }
            Ok::<_, Infallible>(reply)
        });
        let conn = http1::Builder::new()
            .keep_alive(false)
            .max_headers(32)
            .max_buf_size(8192)
            .serve_connection(TokioIo::new(stream), service);
        let _ = time::timeout(Duration::from_secs(5), conn).await;
    }
}

impl<T: Send + Sync + 'static> Listener<T> {
    pub(super) async fn serve(
        self,
        worker: Worker,
        handle: impl Fn(&T, &header::HeaderMap, &[u8]) -> Result<StatusCode, &'static str>
        + Send
        + Sync
        + 'static,
    ) -> WorkerResult {
        let handler: Arc<Handler<T>> = Arc::new(handle);
        let (failure, mut failed) = mpsc::channel(1);
        let service = Arc::new(Service {
            routes: self.routes,
            handler: Arc::downgrade(&handler),
            failure,
        });
        let mut clients = JoinSet::new();
        loop {
            worker.checkpoint();
            tokio::select! {
                biased;
                Some(reason) = failed.recv() => return Err(reason),
                Some(done) = clients.join_next(), if !clients.is_empty() => {
                    done.map_err(|_| "HTTP push handler failed")?;
                }
                accepted = self.socket.accept(), if clients.len() < 32 => {
                    match accepted {
                        Ok((stream, _)) => { clients.spawn(service.clone().connection(stream)); }
                        Err(e) if matches!(e.kind(), std::io::ErrorKind::InvalidInput | std::io::ErrorKind::NotConnected) => {
                            return Err("HTTP push listener failed");
                        }
                        Err(_) => time::sleep(Duration::from_millis(100)).await,
                    }
                }
                _ = time::sleep(Duration::from_secs(5)) => (),
            }
        }
    }
}
