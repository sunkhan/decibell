//! Shared loopback HTTP ingest server (`127.0.0.1:<port>`) for game integrations
//! such as Valve's Dota 2 Game State Integration (GSI).
//!
//! Zero idle cost: the TCP listener binds and spawns its accept task ONLY when
//! the first route is registered, and shuts down cleanly when the last route is
//! removed.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};

use bytes::Bytes;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::task::JoinHandle;

use crate::error::PluginError;

pub const DEFAULT_INGEST_PORT: u16 = 41970;

#[derive(Debug, Clone)]
pub struct IngestMessage {
    pub path: String,
    pub body: String,
}

#[derive(Clone)]
struct RouteEntry {
    max_body_bytes: usize,
    tx: mpsc::Sender<IngestMessage>,
}

struct RunningServer {
    port: u16,
    shutdown: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

/// Manages routes and the lazily-started loopback HTTP server.
pub struct LocalHttpIngest {
    preferred_port: u16,
    handle: tokio::runtime::Handle,
    routes: Arc<RwLock<HashMap<String, RouteEntry>>>,
    server: Mutex<Option<RunningServer>>,
}

impl LocalHttpIngest {
    pub fn new(preferred_port: u16, handle: tokio::runtime::Handle) -> Self {
        Self {
            preferred_port,
            handle,
            routes: Arc::new(RwLock::new(HashMap::new())),
            server: Mutex::new(None),
        }
    }

    pub async fn is_running(&self) -> bool {
        self.server.lock().await.is_some()
    }

    pub async fn bound_port(&self) -> Option<u16> {
        self.server.lock().await.as_ref().map(|s| s.port)
    }

    /// Registers a `POST <path>` route and starts the loopback listener if it is
    /// not yet running. Returns the bound port.
    pub async fn register(
        &self,
        path: String,
        max_body_bytes: usize,
        tx: mpsc::Sender<IngestMessage>,
    ) -> Result<u16, PluginError> {
        {
            let mut map = self.routes.write().unwrap_or_else(|e| e.into_inner());
            map.insert(
                path.clone(),
                RouteEntry {
                    max_body_bytes,
                    tx,
                },
            );
        }

        let mut guard = self.server.lock().await;
        if let Some(running) = guard.as_ref() {
            return Ok(running.port);
        }

        let addr = SocketAddr::from(([127, 0, 0, 1], self.preferred_port));
        let listener = {
            let std_listener = std::net::TcpListener::bind(addr).map_err(|e| {
                self.routes.write().unwrap_or_else(|e| e.into_inner()).remove(&path);
                PluginError::Ingest(format!("failed to bind loopback ingest server on {addr}: {e}"))
            })?;
            std_listener.set_nonblocking(true).map_err(|e| {
                self.routes.write().unwrap_or_else(|e| e.into_inner()).remove(&path);
                PluginError::Ingest(format!("failed to set nonblocking on {addr}: {e}"))
            })?;
            let _enter = self.handle.enter();
            TcpListener::from_std(std_listener).map_err(|e| {
                self.routes.write().unwrap_or_else(|e| e.into_inner()).remove(&path);
                PluginError::Ingest(format!("failed to register listener on {addr}: {e}"))
            })?
        };
        let port = listener
            .local_addr()
            .map_err(|e| PluginError::Ingest(e.to_string()))?
            .port();

        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let routes = self.routes.clone();
        let task = self.handle.spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        let Ok((stream, remote)) = accepted else {
                            continue;
                        };
                        if !remote.ip().is_loopback() {
                            continue;
                        }
                        let routes = routes.clone();
                        tokio::spawn(async move {
                            let io = TokioIo::new(stream);
                            let svc = service_fn(move |req| {
                                handle_request(req, routes.clone())
                            });
                            let _ = http1::Builder::new().serve_connection(io, svc).await;
                        });
                    }
                }
            }
        });

        *guard = Some(RunningServer {
            port,
            shutdown: shutdown_tx,
            task,
        });
        Ok(port)
    }

    /// Removes a route; stops and joins the listener task when no routes remain.
    pub async fn unregister(&self, path: &str) {
        let empty = {
            let mut map = self.routes.write().unwrap_or_else(|e| e.into_inner());
            map.remove(path);
            map.is_empty()
        };
        if empty {
            self.stop_server().await;
        }
    }

    pub async fn shutdown(&self) {
        self.routes.write().unwrap_or_else(|e| e.into_inner()).clear();
        self.stop_server().await;
    }

    async fn stop_server(&self) {
        let running = self.server.lock().await.take();
        if let Some(s) = running {
            let _ = s.shutdown.send(());
            let _ = s.task.await;
        }
    }
}

fn plain_response(status: StatusCode, msg: &'static str) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Full::new(Bytes::from_static(msg.as_bytes())))
        .expect("static response")
}

async fn handle_request(
    req: Request<Incoming>,
    routes: Arc<RwLock<HashMap<String, RouteEntry>>>,
) -> Result<Response<Full<Bytes>>, hyper::Error> {
    if req.method() != Method::POST {
        return Ok(plain_response(
            StatusCode::METHOD_NOT_ALLOWED,
            "POST only",
        ));
    }
    let path = req.uri().path().to_string();
    let entry = {
        let map = routes.read().unwrap_or_else(|e| e.into_inner());
        map.get(&path).cloned()
    };
    let Some(entry) = entry else {
        return Ok(plain_response(StatusCode::NOT_FOUND, "unknown route"));
    };

    // Stream body incrementally while enforcing max_body_bytes.
    let mut body_stream = req.into_body();
    let mut buf = Vec::new();
    while let Some(frame_res) = body_stream.frame().await {
        let Ok(frame) = frame_res else {
            return Ok(plain_response(StatusCode::BAD_REQUEST, "bad body"));
        };
        if let Ok(chunk) = frame.into_data() {
            if buf.len().saturating_add(chunk.len()) > entry.max_body_bytes {
                return Ok(plain_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "payload too large",
                ));
            }
            buf.extend_from_slice(&chunk);
        }
    }

    let Ok(text) = String::from_utf8(buf) else {
        return Ok(plain_response(StatusCode::BAD_REQUEST, "utf-8 required"));
    };

    match entry.tx.try_send(IngestMessage { path, body: text }) {
        Ok(()) => Ok(plain_response(StatusCode::OK, "ok")),
        Err(_) => Ok(plain_response(StatusCode::SERVICE_UNAVAILABLE, "busy")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    async fn send_raw(port: u16, req: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        resp
    }

    #[tokio::test]
    async fn lazy_lifecycle_routing_and_limits() {
        let ingest = LocalHttpIngest::new(0, tokio::runtime::Handle::current());
        assert!(!ingest.is_running().await);

        let (tx, mut rx) = mpsc::channel(4);
        let port = ingest
            .register("/ingest/org.decibell.test".into(), 64, tx)
            .await
            .unwrap();
        assert!(ingest.is_running().await);

        // Happy path POST.
        let r = send_raw(
            port,
            "POST /ingest/org.decibell.test HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 7\r\nConnection: close\r\n\r\n{\"a\":1}",
        )
        .await;
        assert!(r.starts_with("HTTP/1.1 200"), "{r}");
        let msg = rx.recv().await.unwrap();
        assert_eq!(msg.body, "{\"a\":1}");

        // GET rejected with 405.
        let r = send_raw(
            port,
            "GET /ingest/org.decibell.test HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(r.starts_with("HTTP/1.1 405"), "{r}");

        // Unknown path rejected with 404.
        let r = send_raw(
            port,
            "POST /ingest/other HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )
        .await;
        assert!(r.starts_with("HTTP/1.1 404"), "{r}");

        // Oversize body rejected with 413.
        let big = "a".repeat(128);
        let r = send_raw(
            port,
            &format!("POST /ingest/org.decibell.test HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 128\r\nConnection: close\r\n\r\n{big}"),
        )
        .await;
        assert!(r.starts_with("HTTP/1.1 413"), "{r}");

        // Unregistering last route shuts down the server cleanly.
        ingest.unregister("/ingest/org.decibell.test").await;
        assert!(!ingest.is_running().await);
    }
}
