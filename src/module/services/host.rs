//! Node-hosted inbound services (design 19.3).
//!
//! Operators bind listeners. A module with `host_service` handles `http`
//! (hyper HTTP/1.1) or `stream` (TCP). Unload and crash drop the listeners.
//!
//! Limits that already exist elsewhere:
//! - invocation timeout: 30s, same as `IpcRpcHandler`
//!   (`Duration::from_secs(30)` in `module/rpc/ipc_handler.rs`)
//! - a hosted stream stays open while the client is idle, so a subscribed
//!   Electrum client is not dropped after 30s of silence
//! - a silent stream still closes after `DEFAULT_STREAM_IDLE_CEILING`
//! - connection cap when `max_connections` is unset: 256, the figure in the
//!   `[services.*]` example
//! - per-peer rate: `ConnectionRateLimiter` with the RPC defaults
//!   `max_connections_per_ip_per_minute` (10) and
//!   `connection_rate_limit_window_seconds` (60)
//! - concurrent sockets from one IP: `DEFAULT_MAX_CONNECTIONS_PER_IP`
//! - accepted sockets enable TCP keepalive
//! - `StreamSend` uses a bounded queue; a full queue closes that connection
//! - one stream read is capped at `rpc::server::DEFAULT_MAX_REQUEST_SIZE`
//!
//! `tls_cert`, when set, refuses a plaintext listener. This host does not
//! terminate TLS.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::info;

use crate::network::dos_protection::ConnectionRateLimiter;
use crate::rpc::server::DEFAULT_MAX_REQUEST_SIZE;

/// Same timeout as `IpcRpcHandler`.
pub const SERVICE_INVOCATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Same HTTP/1 header read timeout as the REST server (`rpc/rest/server.rs`).
pub const SERVICE_HTTP_HEADER_TIMEOUT: Duration = Duration::from_secs(10);

/// `[services.*] max_connections` when the operator leaves it unset.
pub const DEFAULT_MAX_CONNECTIONS: u32 = 256;

/// RPC `max_connections_per_ip_per_minute`.
const PER_PEER_PER_MINUTE: usize = 10;
/// RPC `connection_rate_limit_window_seconds`.
const PER_PEER_WINDOW_SECS: u64 = 60;
/// Concurrent hosted sockets from one IP. Separate from the accept-rate limit.
pub const DEFAULT_MAX_CONNECTIONS_PER_IP: usize = 8;
/// Hard idle ceiling. The short idle tick only rechecks shutdown.
pub const DEFAULT_STREAM_IDLE_CEILING: Duration = Duration::from_secs(10 * 60);
/// Bound on queued `StreamSend` frames for one connection.
pub const STREAM_SEND_QUEUE: usize = 32;
/// How long one hosted stream write may stall.
pub const SERVICE_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// TCP keepalive idle time for hosted sockets.
const TCP_KEEPALIVE_IDLE: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceKind {
    Http,
    Stream,
}

#[derive(Debug, Clone)]
pub struct BindRequest {
    pub name: String,
    pub kind: ServiceKind,
    pub listen: SocketAddr,
    pub max_connections: u32,
    pub tls_cert: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ServiceHttpRequest {
    pub service: String,
    pub method: String,
    pub path_and_query: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct ServiceHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    Open {
        conn_id: u64,
        peer: String,
    },
    Data {
        conn_id: u64,
        seq: u64,
        bytes: Vec<u8>,
    },
    Close {
        conn_id: u64,
    },
}

#[async_trait]
pub trait HostedModule: Send + Sync {
    async fn http(&self, req: ServiceHttpRequest) -> Result<ServiceHttpResponse, String>;
    async fn stream(&self, event: StreamEvent) -> Result<Vec<u8>, String>;
}

struct LiveConn {
    module: String,
    tx: mpsc::Sender<Vec<u8>>,
    close: watch::Sender<bool>,
}

struct Bindings {
    shutdown: watch::Sender<bool>,
    /// Long-lived listener accept tasks (one per bound service).
    tasks: Mutex<Vec<JoinHandle<()>>>,
    /// In-flight connection tasks, reaped automatically when each connection exits.
    conn_tasks: Arc<std::sync::Mutex<HashMap<u64, JoinHandle<()>>>>,
    next_task_id: AtomicU64,
    addrs: Mutex<Vec<SocketAddr>>,
}

struct Inner {
    modules: Mutex<HashMap<String, Arc<Bindings>>>,
    conns: Mutex<HashMap<u64, LiveConn>>,
    next_conn: AtomicU64,
    provides: Mutex<HashMap<String, Vec<String>>>,
    /// How long a stream read waits before the loop checks shutdown again.
    /// A timeout does not close the connection.
    stream_idle: std::sync::Mutex<Duration>,
    /// Close a stream that stays silent this long. Separate from `stream_idle`.
    stream_idle_ceiling: std::sync::Mutex<Duration>,
    /// How long one hosted stream write may stall.
    write_timeout: std::sync::Mutex<Duration>,
}

/// Listeners owned by the node, keyed by module name.
#[derive(Clone)]
pub struct ServiceHost {
    inner: Arc<Inner>,
}

impl Default for ServiceHost {
    fn default() -> Self {
        Self::new()
    }
}

impl ServiceHost {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                modules: Mutex::new(HashMap::new()),
                conns: Mutex::new(HashMap::new()),
                next_conn: AtomicU64::new(1),
                provides: Mutex::new(HashMap::new()),
                stream_idle: std::sync::Mutex::new(SERVICE_INVOCATION_TIMEOUT),
                stream_idle_ceiling: std::sync::Mutex::new(DEFAULT_STREAM_IDLE_CEILING),
                write_timeout: std::sync::Mutex::new(SERVICE_WRITE_TIMEOUT),
            }),
        }
    }

    #[cfg(test)]
    fn set_stream_idle(&self, idle: Duration) {
        *self
            .inner
            .stream_idle
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = idle;
    }

    fn stream_idle(&self) -> Duration {
        *self
            .inner
            .stream_idle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    fn set_stream_idle_ceiling(&self, ceiling: Duration) {
        *self
            .inner
            .stream_idle_ceiling
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = ceiling;
    }

    fn stream_idle_ceiling(&self) -> Duration {
        *self
            .inner
            .stream_idle_ceiling
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    fn set_write_timeout(&self, timeout: Duration) {
        *self
            .inner
            .write_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = timeout;
    }

    fn write_timeout(&self) -> Duration {
        *self
            .inner
            .write_timeout
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub async fn bind(
        &self,
        module: &str,
        services: Vec<BindRequest>,
        handler: Arc<dyn HostedModule>,
    ) -> Result<Vec<SocketAddr>, String> {
        if services.is_empty() {
            return Ok(Vec::new());
        }
        if services
            .iter()
            .any(|svc| svc.tls_cert.as_deref().is_some_and(|cert| !cert.is_empty()))
        {
            return Err(
                "tls_cert is set; refusing to serve the hosted service in plaintext".to_string(),
            );
        }
        self.unbind(module).await;
        let (shutdown, _) = watch::channel(false);
        let bindings = Arc::new(Bindings {
            shutdown,
            tasks: Mutex::new(Vec::new()),
            conn_tasks: Arc::new(std::sync::Mutex::new(HashMap::new())),
            next_task_id: AtomicU64::new(1),
            addrs: Mutex::new(Vec::new()),
        });
        self.inner
            .modules
            .lock()
            .await
            .insert(module.to_string(), Arc::clone(&bindings));

        for svc in services {
            if let Err(err) = self
                .spawn_listener(module, &bindings, &svc, Arc::clone(&handler))
                .await
            {
                self.unbind(module).await;
                return Err(err);
            }
        }
        let addrs = bindings.addrs.lock().await.clone();
        info!(module = %module, ?addrs, "hosted service listeners bound");
        Ok(addrs)
    }

    async fn spawn_listener(
        &self,
        module: &str,
        bindings: &Arc<Bindings>,
        svc: &BindRequest,
        handler: Arc<dyn HostedModule>,
    ) -> Result<(), String> {
        let listener = TcpListener::bind(svc.listen)
            .await
            .map_err(|err| format!("bind {} ({}): {err}", svc.name, svc.listen))?;
        let addr = listener
            .local_addr()
            .map_err(|err| format!("local_addr {}: {err}", svc.name))?;
        bindings.addrs.lock().await.push(addr);
        let max = if svc.max_connections == 0 {
            DEFAULT_MAX_CONNECTIONS
        } else {
            svc.max_connections
        };
        let host = self.clone();
        let module = module.to_string();
        let name = svc.name.clone();
        let kind = svc.kind;
        let mut shutdown = bindings.shutdown.subscribe();
        let task_slot = Arc::clone(bindings);
        let task = tokio::spawn(async move {
            let inflight = Arc::new(AtomicUsize::new(0));
            let per_ip = Arc::new(std::sync::Mutex::new(HashMap::<IpAddr, usize>::new()));
            let rates = Arc::new(Mutex::new(ConnectionRateLimiter::new(
                PER_PEER_PER_MINUTE,
                PER_PEER_WINDOW_SECS,
            )));
            loop {
                tokio::select! {
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        let Ok((stream, peer)) = accepted else { break };
                        {
                            let mut rates = rates.lock().await;
                            if !rates.check_connection(peer.ip()) {
                                continue;
                            }
                        }
                        let prev = inflight.fetch_add(1, Ordering::SeqCst);
                        if prev >= max as usize {
                            inflight.fetch_sub(1, Ordering::SeqCst);
                            continue;
                        }
                        let guard = InflightGuard(Arc::clone(&inflight));
                        if !acquire_ip(&per_ip, peer.ip()) {
                            continue;
                        }
                        let ip_guard = PerIpGuard {
                            counts: Arc::clone(&per_ip),
                            ip: peer.ip(),
                        };
                        if let Err(err) = enable_keepalive(&stream) {
                            tracing::debug!(error = %err, "hosted keepalive");
                        }
                        let host = host.clone();
                        let handler = Arc::clone(&handler);
                        let module = module.clone();
                        let name = name.clone();
                        let shutdown = task_slot.shutdown.subscribe();
                        let task_id = task_slot.next_task_id.fetch_add(1, Ordering::Relaxed);
                        let conn_tasks_for_task = Arc::clone(&task_slot.conn_tasks);
                        // Hold the sync mutex across spawn + insert so ConnTaskGuard::drop
                        // cannot remove `task_id` before it is inserted.
                        let mut conn_tasks = task_slot
                            .conn_tasks
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        let conn = tokio::spawn(async move {
                            let _guard = guard;
                            let _ip_guard = ip_guard;
                            let _task_guard = ConnTaskGuard {
                                tasks: conn_tasks_for_task,
                                id: task_id,
                            };
                            match kind {
                                ServiceKind::Http => {
                                    serve_http(host, module, name, stream, handler, shutdown).await;
                                }
                                ServiceKind::Stream => {
                                    serve_stream(host, module, peer, stream, handler, shutdown).await;
                                }
                            }
                        });
                        conn_tasks.insert(task_id, conn);
                        drop(conn_tasks);
                    }
                }
            }
        });
        bindings.tasks.lock().await.push(task);
        Ok(())
    }

    /// Drop listeners and connections for `module`.
    pub async fn unbind(&self, module: &str) {
        let removed = self.inner.modules.lock().await.remove(module);
        if let Some(bindings) = removed {
            let _ = bindings.shutdown.send(true);
            let tasks: Vec<_> = bindings.tasks.lock().await.drain(..).collect();
            for task in tasks {
                task.abort();
            }
            let conn_tasks: Vec<_> = bindings
                .conn_tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .drain()
                .map(|(_, task)| task)
                .collect();
            for task in conn_tasks {
                task.abort();
            }
            info!(module = %module, "hosted service listeners closed");
        }
        let mut conns = self.inner.conns.lock().await;
        let ids: Vec<u64> = conns
            .iter()
            .filter(|(_, conn)| conn.module == module)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some(conn) = conns.remove(&id) {
                let _ = conn.close.send(true);
            }
        }
    }

    pub async fn bound_addrs(&self, module: &str) -> Vec<SocketAddr> {
        let modules = self.inner.modules.lock().await;
        match modules.get(module) {
            Some(bindings) => bindings.addrs.lock().await.clone(),
            None => Vec::new(),
        }
    }

    /// `StreamSend` from the module that owns `conn_id`.
    pub async fn write(&self, module: &str, conn_id: u64, bytes: &[u8]) -> Result<(), String> {
        let conns = self.inner.conns.lock().await;
        let Some(conn) = conns.get(&conn_id) else {
            return Err(format!("unknown connection {conn_id}"));
        };
        if conn.module != module {
            return Err(format!("connection {conn_id} is not owned by {module}"));
        }
        match conn.tx.try_send(bytes.to_vec()) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                let _ = conn.close.send(true);
                Err(format!("connection {conn_id} send queue is full"))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                Err(format!("connection {conn_id} is closed"))
            }
        }
    }

    /// `StreamClose` from the module that owns `conn_id`.
    pub async fn close(&self, module: &str, conn_id: u64) -> Result<(), String> {
        let conns = self.inner.conns.lock().await;
        let Some(conn) = conns.get(&conn_id) else {
            return Err(format!("unknown connection {conn_id}"));
        };
        if conn.module != module {
            return Err(format!("connection {conn_id} is not owned by {module}"));
        }
        conn.close
            .send(true)
            .map_err(|_| format!("connection {conn_id} is closed"))?;
        Ok(())
    }

    pub async fn record_provides(&self, module: &str, apis: Vec<String>) {
        self.inner
            .provides
            .lock()
            .await
            .insert(module.to_string(), apis);
    }

    pub async fn forget(&self, module: &str) {
        self.inner.provides.lock().await.remove(module);
        self.unbind(module).await;
    }

    pub async fn provides_api(&self, api: &str) -> bool {
        self.inner
            .provides
            .lock()
            .await
            .values()
            .any(|apis| apis.iter().any(|name| name == api))
    }

    #[cfg(test)]
    async fn live_connection_task_count(&self, module: &str) -> usize {
        let modules = self.inner.modules.lock().await;
        match modules.get(module) {
            Some(bindings) => bindings
                .conn_tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len(),
            None => 0,
        }
    }
}

struct InflightGuard(Arc<AtomicUsize>);

impl Drop for InflightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

struct PerIpGuard {
    counts: Arc<std::sync::Mutex<HashMap<IpAddr, usize>>>,
    ip: IpAddr,
}

impl Drop for PerIpGuard {
    fn drop(&mut self) {
        let mut counts = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = counts.get_mut(&self.ip) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.ip);
            }
        }
    }
}

fn acquire_ip(counts: &std::sync::Mutex<HashMap<IpAddr, usize>>, ip: IpAddr) -> bool {
    let mut counts = counts.lock().unwrap_or_else(|e| e.into_inner());
    let count = counts.entry(ip).or_insert(0);
    if *count >= DEFAULT_MAX_CONNECTIONS_PER_IP {
        return false;
    }
    *count += 1;
    true
}

fn enable_keepalive(stream: &TcpStream) -> std::io::Result<()> {
    let sock = socket2::SockRef::from(stream);
    sock.set_keepalive(true)?;
    sock.set_tcp_keepalive(&socket2::TcpKeepalive::new().with_time(TCP_KEEPALIVE_IDLE))?;
    Ok(())
}

async fn write_with_timeout(
    write_half: &mut tokio::net::tcp::OwnedWriteHalf,
    bytes: &[u8],
    timeout: Duration,
) -> bool {
    matches!(
        tokio::time::timeout(timeout, write_half.write_all(bytes)).await,
        Ok(Ok(()))
    )
}

async fn write_or_close(
    write_half: &mut tokio::net::tcp::OwnedWriteHalf,
    bytes: &[u8],
    timeout: Duration,
    close_rx: &mut watch::Receiver<bool>,
    shutdown: &mut watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        ok = write_with_timeout(write_half, bytes, timeout) => ok,
        changed = close_rx.changed() => {
            !(changed.is_err() || *close_rx.borrow())
        }
        changed = shutdown.changed() => {
            !(changed.is_err() || *shutdown.borrow())
        }
    }
}

struct ConnTaskGuard {
    tasks: Arc<std::sync::Mutex<HashMap<u64, JoinHandle<()>>>>,
    id: u64,
}

impl Drop for ConnTaskGuard {
    fn drop(&mut self) {
        self.tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.id);
    }
}

async fn serve_http(
    host: ServiceHost,
    module: String,
    service: String,
    stream: TcpStream,
    handler: Arc<dyn HostedModule>,
    shutdown: watch::Receiver<bool>,
) {
    serve_http_with_timeouts(
        host,
        module,
        service,
        stream,
        handler,
        shutdown,
        SERVICE_HTTP_HEADER_TIMEOUT,
        SERVICE_INVOCATION_TIMEOUT,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn serve_http_with_timeouts(
    _host: ServiceHost,
    _module: String,
    service: String,
    stream: TcpStream,
    handler: Arc<dyn HostedModule>,
    mut shutdown: watch::Receiver<bool>,
    header_timeout: Duration,
    body_timeout: Duration,
) {
    let io = TokioIo::new(stream);
    let service_fn = service_fn(move |req: Request<Incoming>| {
        let handler = Arc::clone(&handler);
        let service = service.clone();
        async move {
            Ok::<_, std::convert::Infallible>(
                dispatch_http(handler, service, req, body_timeout).await,
            )
        }
    });
    let mut builder = http1::Builder::new();
    builder
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(header_timeout)
        .keep_alive(false);
    let conn = builder.serve_connection(io, service_fn);
    tokio::select! {
        _ = conn => {}
        _ = async {
            while !*shutdown.borrow() {
                if shutdown.changed().await.is_err() {
                    break;
                }
            }
        } => {}
    }
}

async fn dispatch_http(
    handler: Arc<dyn HostedModule>,
    service: String,
    req: Request<Incoming>,
    body_timeout: Duration,
) -> Response<Full<Bytes>> {
    let method = req.method().to_string();
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| req.uri().path().to_string());
    let headers = req
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_string(), text.to_string()))
        })
        .collect();
    let limited = Limited::new(req.into_body(), DEFAULT_MAX_REQUEST_SIZE);
    let body = match tokio::time::timeout(body_timeout, limited.collect()).await {
        Ok(Ok(collected)) => collected.to_bytes().to_vec(),
        Ok(Err(_)) => {
            return plain(
                StatusCode::PAYLOAD_TOO_LARGE,
                b"request body exceeds size limit",
            );
        }
        Err(_) => {
            return plain(StatusCode::REQUEST_TIMEOUT, b"request body read timed out");
        }
    };
    let call = handler.http(ServiceHttpRequest {
        service,
        method,
        path_and_query,
        headers,
        body,
    });
    match tokio::time::timeout(SERVICE_INVOCATION_TIMEOUT, call).await {
        Ok(Ok(response)) => http_response(response),
        Ok(Err(err)) => plain(StatusCode::BAD_GATEWAY, err.as_bytes()),
        Err(_) => plain(StatusCode::GATEWAY_TIMEOUT, b"service timed out"),
    }
}

fn http_response(response: ServiceHttpResponse) -> Response<Full<Bytes>> {
    let status = StatusCode::from_u16(response.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut builder = Response::builder().status(status);
    for (name, value) in response.headers {
        builder = builder.header(name, value);
    }
    builder
        .body(Full::new(Bytes::from(response.body)))
        .unwrap_or_else(|_| plain(StatusCode::INTERNAL_SERVER_ERROR, b"bad response"))
}

fn plain(status: StatusCode, body: &[u8]) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .body(Full::new(Bytes::copy_from_slice(body)))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
}

async fn serve_stream(
    host: ServiceHost,
    module: String,
    peer: SocketAddr,
    stream: TcpStream,
    handler: Arc<dyn HostedModule>,
    mut shutdown: watch::Receiver<bool>,
) {
    let conn_id = host.inner.next_conn.fetch_add(1, Ordering::SeqCst);
    let (tx, mut rx) = mpsc::channel(STREAM_SEND_QUEUE);
    let (close_tx, mut close_rx) = watch::channel(false);
    host.inner.conns.lock().await.insert(
        conn_id,
        LiveConn {
            module: module.clone(),
            tx,
            close: close_tx,
        },
    );
    if handler
        .stream(StreamEvent::Open {
            conn_id,
            peer: peer.to_string(),
        })
        .await
        .is_err()
    {
        host.inner.conns.lock().await.remove(&conn_id);
        return;
    }
    let (mut read_half, mut write_half) = stream.into_split();
    let mut buf = vec![0u8; DEFAULT_MAX_REQUEST_SIZE];
    let mut seq = 0u64;
    let mut last_activity = Instant::now();
    loop {
        if *shutdown.borrow() || *close_rx.borrow() {
            break;
        }
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            changed = close_rx.changed() => {
                if changed.is_err() || *close_rx.borrow() {
                    break;
                }
            }
            outgoing = rx.recv() => {
                match outgoing {
                    Some(bytes) => {
                        if !write_or_close(
                            &mut write_half,
                            &bytes,
                            host.write_timeout(),
                            &mut close_rx,
                            &mut shutdown,
                        )
                        .await
                        {
                            break;
                        }
                        last_activity = Instant::now();
                    }
                    None => break,
                }
            }
            incoming = tokio::time::timeout(
                host.stream_idle(),
                read_half.read(&mut buf),
            ) => {
                match incoming {
                    Ok(Ok(0)) | Ok(Err(_)) => break,
                    // Idle tick is normal for a subscribed client. The ceiling closes silence.
                    Err(_) => {
                        if last_activity.elapsed() >= host.stream_idle_ceiling() {
                            break;
                        }
                    }
                    Ok(Ok(n)) => {
                        last_activity = Instant::now();
                        seq = seq.saturating_add(1);
                        match handler
                            .stream(StreamEvent::Data {
                                conn_id,
                                seq,
                                bytes: buf[..n].to_vec(),
                            })
                            .await
                        {
                            Ok(echo) if !echo.is_empty() => {
                                if !write_or_close(
                                    &mut write_half,
                                    &echo,
                                    host.write_timeout(),
                                    &mut close_rx,
                                    &mut shutdown,
                                )
                                .await
                                {
                                    break;
                                }
                            }
                            Ok(_) => {}
                            Err(_) => break,
                        }
                    }
                }
            }
        }
    }
    host.inner.conns.lock().await.remove(&conn_id);
    let _ = handler.stream(StreamEvent::Close { conn_id }).await;
}

/// Node → module adapter. One connection is read by one task, and each
/// `invoke_hosted` send on the unbounded channel happens only after the
/// previous frame's result arrives, so frames of that connection stay ordered.
pub struct IpcHostedModule {
    pub handle: crate::module::ipc::server::ModuleIpcHandle,
    pub module_id: String,
}

#[async_trait]
impl HostedModule for IpcHostedModule {
    async fn http(&self, req: ServiceHttpRequest) -> Result<ServiceHttpResponse, String> {
        use crate::module::ipc::protocol::{InvocationResultPayload, InvocationType};
        let result = self
            .handle
            .invoke_hosted(
                &self.module_id,
                InvocationType::ServiceHttp {
                    service: req.service,
                    method: req.method,
                    path_and_query: req.path_and_query,
                    headers: req.headers,
                    body: req.body,
                },
                SERVICE_INVOCATION_TIMEOUT,
            )
            .await
            .map_err(|err| err.to_string())?;
        if !result.success {
            return Err(result
                .error
                .unwrap_or_else(|| "service http failed".to_string()));
        }
        match result.payload {
            Some(InvocationResultPayload::ServiceHttp {
                status,
                headers,
                body,
            }) => Ok(ServiceHttpResponse {
                status,
                headers,
                body,
            }),
            _ => Err("module returned no service http result".to_string()),
        }
    }

    async fn stream(&self, event: StreamEvent) -> Result<Vec<u8>, String> {
        use crate::module::ipc::protocol::InvocationType;
        let invocation = match event {
            StreamEvent::Open { conn_id, peer } => InvocationType::StreamOpen { conn_id, peer },
            StreamEvent::Data {
                conn_id,
                seq,
                bytes,
            } => InvocationType::StreamData {
                conn_id,
                seq,
                bytes,
            },
            StreamEvent::Close { conn_id } => InvocationType::StreamClose { conn_id },
        };
        let result = self
            .handle
            .invoke_hosted(&self.module_id, invocation, SERVICE_INVOCATION_TIMEOUT)
            .await
            .map_err(|err| err.to_string())?;
        if !result.success {
            return Err(result
                .error
                .unwrap_or_else(|| "stream invocation failed".to_string()));
        }
        match result.payload {
            Some(crate::module::ipc::protocol::InvocationResultPayload::Stream(bytes)) => Ok(bytes),
            _ => Ok(Vec::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::module::ipc::protocol::{
        InvocationMessage, InvocationResultMessage, InvocationResultPayload, InvocationType,
        ModuleMessage,
    };
    use crate::module::ipc::server::ModuleIpcHandle;
    use std::sync::atomic::AtomicU64;

    /// `ModuleIpcHandle::outgoing_tx_by_module` is an unbounded channel.
    /// Sends from one task stay in order while another task interleaves.
    #[tokio::test]
    async fn one_task_keeps_stream_frames_in_order() {
        let (tx, mut rx) = mpsc::unbounded_channel::<Bytes>();
        let tx_noise = tx.clone();
        let noise = tokio::spawn(async move {
            for i in 0..40u64 {
                let msg = ModuleMessage::Invocation(InvocationMessage {
                    correlation_id: 10_000 + i,
                    invocation_type: InvocationType::StreamOpen {
                        conn_id: 2,
                        peer: "noise".to_string(),
                    },
                });
                let _ = tx_noise.send(Bytes::from(bincode::serialize(&msg).unwrap()));
                tokio::task::yield_now().await;
            }
        });
        for seq in 1..=20u64 {
            let msg = ModuleMessage::Invocation(InvocationMessage {
                correlation_id: seq,
                invocation_type: InvocationType::StreamData {
                    conn_id: 1,
                    seq,
                    bytes: vec![1],
                },
            });
            tx.send(Bytes::from(bincode::serialize(&msg).unwrap()))
                .unwrap();
        }
        drop(tx);
        noise.await.unwrap();
        let mut seqs = Vec::new();
        while let Some(bytes) = rx.recv().await {
            let ModuleMessage::Invocation(invocation) = bincode::deserialize(&bytes).unwrap()
            else {
                continue;
            };
            if let InvocationType::StreamData { seq, .. } = invocation.invocation_type {
                seqs.push(seq);
            }
        }
        assert_eq!(seqs, (1..=20).collect::<Vec<_>>());
    }

    /// A subprocess `Stream` payload is what the node writes on the socket.
    #[tokio::test]
    async fn stream_result_bytes_are_written_on_the_socket() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let pending = Arc::new(Mutex::new(HashMap::<
            u64,
            tokio::sync::oneshot::Sender<InvocationResultMessage>,
        >::new()));
        let handle = ModuleIpcHandle {
            outgoing_tx_by_module: Arc::new(tokio::sync::RwLock::new(HashMap::from([(
                "blvm-index".to_string(),
                tx,
            )]))),
            pending_invocations: Arc::clone(&pending),
            pending_invocation_modules: Arc::new(Mutex::new(HashMap::new())),
            next_invocation_id: Arc::new(AtomicU64::new(1)),
            cli_registry: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
            issued_module_ids: Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
            issued_module_names: Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
            issued_module_pids: Arc::new(std::sync::RwLock::new(std::collections::HashMap::new())),
            rpc_channels: Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new())),
        };
        let pending_reply = Arc::clone(&pending);
        let reply = tokio::spawn(async move {
            while let Some(bytes) = rx.recv().await {
                let Ok(ModuleMessage::Invocation(invocation)) = bincode::deserialize(&bytes) else {
                    continue;
                };
                let payload = match invocation.invocation_type {
                    InvocationType::StreamData { bytes, .. } => {
                        Some(InvocationResultPayload::Stream(bytes))
                    }
                    _ => None,
                };
                let Some(sender) = pending_reply
                    .lock()
                    .await
                    .remove(&invocation.correlation_id)
                else {
                    continue;
                };
                let _ = sender.send(InvocationResultMessage {
                    correlation_id: invocation.correlation_id,
                    success: true,
                    payload,
                    error: None,
                });
            }
        });

        let host = ServiceHost::new();
        let addrs = host
            .bind(
                "blvm-index",
                vec![BindRequest {
                    name: "electrum".to_string(),
                    kind: ServiceKind::Stream,
                    listen: "127.0.0.1:0".parse().unwrap(),
                    max_connections: DEFAULT_MAX_CONNECTIONS,
                    tls_cert: None,
                }],
                Arc::new(IpcHostedModule {
                    handle,
                    module_id: "blvm-index".to_string(),
                }),
            )
            .await
            .unwrap();
        let mut socket = TcpStream::connect(addrs[0]).await.unwrap();
        let line = b"{\"id\":1,\"method\":\"server.ping\",\"params\":[]}\n";
        socket.write_all(line).await.unwrap();
        let mut buf = vec![0u8; 128];
        let n = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut buf))
            .await
            .expect("stream reply")
            .unwrap();
        assert_eq!(&buf[..n], line);
        host.unbind("blvm-index").await;
        reply.abort();
    }

    #[tokio::test]
    async fn idle_stream_stays_open_for_a_later_request() {
        struct Echo;

        #[async_trait]
        impl HostedModule for Echo {
            async fn http(&self, _req: ServiceHttpRequest) -> Result<ServiceHttpResponse, String> {
                Err("http is unused".to_string())
            }

            async fn stream(&self, event: StreamEvent) -> Result<Vec<u8>, String> {
                match event {
                    StreamEvent::Data { bytes, .. } => Ok(bytes),
                    StreamEvent::Open { .. } | StreamEvent::Close { .. } => Ok(Vec::new()),
                }
            }
        }

        let host = ServiceHost::new();
        host.set_stream_idle(Duration::from_millis(50));
        let addrs = host
            .bind(
                "idle-mod",
                vec![BindRequest {
                    name: "electrum".to_string(),
                    kind: ServiceKind::Stream,
                    listen: "127.0.0.1:0".parse().unwrap(),
                    max_connections: DEFAULT_MAX_CONNECTIONS,
                    tls_cert: None,
                }],
                Arc::new(Echo),
            )
            .await
            .unwrap();
        let mut socket = TcpStream::connect(addrs[0]).await.unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        socket.write_all(b"ping\n").await.unwrap();
        let mut buf = vec![0u8; 16];
        let n = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut buf))
            .await
            .expect("idle stream reply")
            .unwrap();
        assert_eq!(&buf[..n], b"ping\n");
        host.unbind("idle-mod").await;
    }

    #[tokio::test]
    async fn silent_stream_closes_after_the_idle_ceiling() {
        struct Echo;

        #[async_trait]
        impl HostedModule for Echo {
            async fn http(&self, _req: ServiceHttpRequest) -> Result<ServiceHttpResponse, String> {
                Err("http is unused".to_string())
            }

            async fn stream(&self, event: StreamEvent) -> Result<Vec<u8>, String> {
                match event {
                    StreamEvent::Data { bytes, .. } => Ok(bytes),
                    StreamEvent::Open { .. } | StreamEvent::Close { .. } => Ok(Vec::new()),
                }
            }
        }

        let host = ServiceHost::new();
        host.set_stream_idle(Duration::from_millis(20));
        host.set_stream_idle_ceiling(Duration::from_millis(80));
        let addrs = host
            .bind(
                "ceiling-mod",
                vec![BindRequest {
                    name: "electrum".to_string(),
                    kind: ServiceKind::Stream,
                    listen: "127.0.0.1:0".parse().unwrap(),
                    max_connections: DEFAULT_MAX_CONNECTIONS,
                    tls_cert: None,
                }],
                Arc::new(Echo),
            )
            .await
            .unwrap();
        let mut socket = TcpStream::connect(addrs[0]).await.unwrap();
        let mut buf = vec![0u8; 8];
        let closed = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut buf))
            .await
            .expect("ceiling should close the silent stream")
            .unwrap();
        assert_eq!(closed, 0);
        host.unbind("ceiling-mod").await;
    }

    #[tokio::test]
    async fn one_ip_cannot_hold_more_than_the_concurrent_cap() {
        struct Hold;

        #[async_trait]
        impl HostedModule for Hold {
            async fn http(&self, _req: ServiceHttpRequest) -> Result<ServiceHttpResponse, String> {
                Err("http is unused".to_string())
            }

            async fn stream(&self, _event: StreamEvent) -> Result<Vec<u8>, String> {
                Ok(Vec::new())
            }
        }

        let host = ServiceHost::new();
        let addrs = host
            .bind(
                "cap-mod",
                vec![BindRequest {
                    name: "electrum".to_string(),
                    kind: ServiceKind::Stream,
                    listen: "127.0.0.1:0".parse().unwrap(),
                    max_connections: DEFAULT_MAX_CONNECTIONS,
                    tls_cert: None,
                }],
                Arc::new(Hold),
            )
            .await
            .unwrap();
        let mut held = Vec::new();
        for _ in 0..DEFAULT_MAX_CONNECTIONS_PER_IP {
            held.push(TcpStream::connect(addrs[0]).await.unwrap());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let mut extra = TcpStream::connect(addrs[0]).await.unwrap();
        let mut buf = vec![0u8; 8];
        let closed = tokio::time::timeout(Duration::from_secs(2), extra.read(&mut buf))
            .await
            .expect("extra connection from the same IP should be closed")
            .unwrap();
        assert_eq!(closed, 0);
        drop(held);
        host.unbind("cap-mod").await;
    }

    struct OkHttpModule;

    #[async_trait]
    impl HostedModule for OkHttpModule {
        async fn http(&self, _req: ServiceHttpRequest) -> Result<ServiceHttpResponse, String> {
            Ok(ServiceHttpResponse {
                status: 200,
                headers: Vec::new(),
                body: b"ok".to_vec(),
            })
        }

        async fn stream(&self, _event: StreamEvent) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn completed_connection_tasks_are_reaped() {
        let host = ServiceHost::new();
        let addrs = host
            .bind(
                "http-mod",
                vec![BindRequest {
                    name: "api".to_string(),
                    kind: ServiceKind::Http,
                    listen: "127.0.0.1:0".parse().unwrap(),
                    max_connections: 8,
                    tls_cert: None,
                }],
                Arc::new(OkHttpModule),
            )
            .await
            .unwrap();

        for _ in 0..5 {
            let mut socket = TcpStream::connect(addrs[0]).await.unwrap();
            socket
                .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .await
                .unwrap();
            let mut resp = Vec::new();
            tokio::time::timeout(Duration::from_secs(2), socket.read_to_end(&mut resp))
                .await
                .expect("http response + close")
                .unwrap();
            assert!(
                String::from_utf8_lossy(&resp).contains("200"),
                "unexpected response: {}",
                String::from_utf8_lossy(&resp)
            );
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while host.live_connection_task_count("http-mod").await != 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "connection task handles leaked: {} remaining",
                host.live_connection_task_count("http-mod").await
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        host.unbind("http-mod").await;
    }

    #[tokio::test]
    async fn http_slowloris_incomplete_headers_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let host = ServiceHost::new();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            serve_http_with_timeouts(
                host,
                "slow".to_string(),
                "api".to_string(),
                stream,
                Arc::new(OkHttpModule),
                shutdown_rx,
                Duration::from_millis(80),
                Duration::from_millis(80),
            )
            .await;
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n")
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("slowloris header connection must time out instead of hanging")
            .unwrap();
    }

    #[tokio::test]
    async fn http_slowloris_stalled_body_returns_408_and_closes() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let host = ServiceHost::new();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            serve_http_with_timeouts(
                host,
                "slow".to_string(),
                "api".to_string(),
                stream,
                Arc::new(OkHttpModule),
                shutdown_rx,
                Duration::from_millis(200),
                Duration::from_millis(80),
            )
            .await;
        });

        let mut client = TcpStream::connect(addr).await.unwrap();
        client
            .write_all(b"POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 100\r\n\r\n")
            .await
            .unwrap();

        let mut resp = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), client.read_to_end(&mut resp))
            .await
            .expect("stalled body must time out and close")
            .unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(text.contains("408"), "expected 408 Request Timeout: {text}");
        tokio::time::timeout(Duration::from_secs(1), server)
            .await
            .expect("server task should exit")
            .unwrap();
    }

    struct Hold;

    #[async_trait]
    impl HostedModule for Hold {
        async fn http(&self, _req: ServiceHttpRequest) -> Result<ServiceHttpResponse, String> {
            Err("http is unused".to_string())
        }

        async fn stream(&self, _event: StreamEvent) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }
    }

    async fn wait_for_conn(host: &ServiceHost, module: &str, conn_id: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            match host.write(module, conn_id, b"").await {
                Ok(()) => return,
                Err(err) if err.contains("unknown connection") => {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "connection {conn_id} never registered"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(err) => panic!("waiting for connection {conn_id}: {err}"),
            }
        }
    }

    fn shrink_recv_buffer(socket: &TcpStream) {
        let sock = socket2::SockRef::from(socket);
        sock.set_recv_buffer_size(1024).expect("recv buffer");
    }

    async fn drain_until_closed(socket: &mut TcpStream) {
        let mut buf = vec![0u8; 64 * 1024];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let read = tokio::time::timeout(remaining, socket.read(&mut buf))
                .await
                .expect("connection should close");
            match read {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    }

    #[tokio::test]
    async fn accepted_socket_enables_keepalive() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        let (server, _) = listener.accept().await.unwrap();
        enable_keepalive(&server).unwrap();
        let sock = socket2::SockRef::from(&server);
        assert!(sock.keepalive().unwrap());
        drop(client);
    }

    #[tokio::test]
    async fn full_stream_send_queue_closes_the_connection() {
        let host = ServiceHost::new();
        let addrs = host
            .bind(
                "queue-mod",
                vec![BindRequest {
                    name: "electrum".to_string(),
                    kind: ServiceKind::Stream,
                    listen: "127.0.0.1:0".parse().unwrap(),
                    max_connections: DEFAULT_MAX_CONNECTIONS,
                    tls_cert: None,
                }],
                Arc::new(Hold),
            )
            .await
            .unwrap();
        let socket = TcpStream::connect(addrs[0]).await.unwrap();
        wait_for_conn(&host, "queue-mod", 1).await;

        let payload = vec![0u8; 64 * 1024];
        let mut filled = false;
        for _ in 0..256 {
            match host.write("queue-mod", 1, &payload).await {
                Ok(()) => tokio::task::yield_now().await,
                Err(err) if err.contains("send queue is full") => {
                    filled = true;
                    break;
                }
                Err(err) => panic!("unexpected write error: {err}"),
            }
        }
        assert!(filled, "StreamSend queue never filled");

        let mut socket = socket;
        drain_until_closed(&mut socket).await;
        host.unbind("queue-mod").await;
    }

    #[tokio::test]
    async fn stalled_stream_write_closes_after_the_write_timeout() {
        let host = ServiceHost::new();
        host.set_write_timeout(Duration::from_millis(80));
        let addrs = host
            .bind(
                "write-mod",
                vec![BindRequest {
                    name: "electrum".to_string(),
                    kind: ServiceKind::Stream,
                    listen: "127.0.0.1:0".parse().unwrap(),
                    max_connections: DEFAULT_MAX_CONNECTIONS,
                    tls_cert: None,
                }],
                Arc::new(Hold),
            )
            .await
            .unwrap();
        let socket = TcpStream::connect(addrs[0]).await.unwrap();
        wait_for_conn(&host, "write-mod", 1).await;

        let payload = vec![0u8; 1024 * 1024];
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            match host.write("write-mod", 1, &payload).await {
                Ok(()) => {}
                Err(_) => break,
            }
            if tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::task::yield_now().await;
        }

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while host.live_connection_task_count("write-mod").await != 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "stalled write should close the connection"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        drop(socket);
        host.unbind("write-mod").await;
    }

    #[tokio::test]
    async fn write_with_timeout_fails_when_the_peer_stops_reading() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        shrink_recv_buffer(&client);
        let (server, _) = listener.accept().await.unwrap();
        let sock = socket2::SockRef::from(&server);
        sock.set_send_buffer_size(1024).expect("send buffer");
        let (_read_half, mut write_half) = server.into_split();
        let payload = vec![0u8; 1024 * 1024];
        let mut timed_out = false;
        for _ in 0..16 {
            if !write_with_timeout(&mut write_half, &payload, Duration::from_millis(80)).await {
                timed_out = true;
                break;
            }
        }
        assert!(
            timed_out,
            "write should time out when the peer does not read"
        );
        drop(client);
    }
}
