//! Iroh transport implementation
//!
//! Provides QUIC-based transport using Iroh for modern P2P networking.
//! This transport offers encryption, NAT traversal, and public key-based
//! peer identity.

#[cfg(feature = "iroh")]
use crate::network::transport::{
    Transport, TransportAddr, TransportConnection, TransportListener, TransportType,
};
#[cfg(feature = "iroh")]
use anyhow::Result;
#[cfg(feature = "iroh")]
use iroh::endpoint::{Connection, Endpoint};
#[cfg(feature = "iroh")]
use iroh::{EndpointAddr, EndpointId, PublicKey, SecretKey, TransportAddr as IrohTransportAddr};
#[cfg(feature = "iroh")]
use std::collections::VecDeque;
#[cfg(feature = "iroh")]
use std::net::SocketAddr;
#[cfg(feature = "iroh")]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(feature = "iroh")]
use tracing::{debug, info};

/// Iroh transport implementation
///
/// Implements the Transport trait for QUIC-based connections using Iroh.
/// Provides modern P2P networking with encryption and NAT traversal.
#[cfg(feature = "iroh")]
const IROH_ALPN: &[u8] = b"bitcoin/1.0";

#[cfg(feature = "iroh")]
#[derive(Debug)]
pub struct IrohTransport {
    endpoint: Endpoint,
    max_message_length: usize,
}

#[cfg(feature = "iroh")]
impl IrohTransport {
    /// Create a new Iroh transport
    pub async fn new() -> Result<Self> {
        Self::with_max_message_length(crate::network::protocol::MAX_PROTOCOL_MESSAGE_LENGTH).await
    }

    /// Bind a local endpoint with Number 0 relays and `iroh.link` DNS lookup off.
    ///
    /// Production `new` keeps preset `N0`. Tests use this so a bind does not
    /// dial the public relay servers.
    pub async fn without_relays() -> Result<Self> {
        let max_message_length = crate::network::protocol::MAX_PROTOCOL_MESSAGE_LENGTH;
        let endpoint = Endpoint::builder(iroh::endpoint::presets::Minimal)
            .relay_mode(iroh::RelayMode::Disabled)
            .alpns(vec![IROH_ALPN.to_vec()])
            .bind()
            .await?;
        info!(
            "Iroh transport initialized with endpoint ID: {}",
            endpoint.id()
        );
        Ok(Self {
            endpoint,
            max_message_length: crate::network::protocol::clamp_protocol_message_length(
                max_message_length,
            ),
        })
    }

    /// Create with configurable max message length (for constrained networks).
    pub async fn with_max_message_length(max_message_length: usize) -> Result<Self> {
        let endpoint = Endpoint::builder(iroh::endpoint::presets::N0)
            .alpns(vec![IROH_ALPN.to_vec()])
            .bind()
            .await?;
        info!(
            "Iroh transport initialized with endpoint ID: {}",
            endpoint.id()
        );
        Ok(Self {
            endpoint,
            max_message_length: crate::network::protocol::clamp_protocol_message_length(
                max_message_length,
            ),
        })
    }

    /// Get the endpoint ID (public key) for this transport
    pub fn node_id(&self) -> EndpointId {
        self.endpoint.id()
    }

    /// Get the secret key (for persistence if needed)
    pub fn secret_key(&self) -> &SecretKey {
        self.endpoint.secret_key()
    }

    /// Connect when the peer's direct UDP socket is known (local/LAN bootstrap).
    pub async fn connect_direct(
        &self,
        remote_id: EndpointId,
        direct_addr: SocketAddr,
    ) -> Result<IrohConnection> {
        let endpoint_addr =
            EndpointAddr::from_parts(remote_id, [IrohTransportAddr::Ip(direct_addr)]);
        let conn = self.endpoint.connect(endpoint_addr, IROH_ALPN).await?;
        let peer_id = conn.remote_id();
        let peer_addr_bytes = peer_id.as_bytes().to_vec();
        Ok(IrohConnection {
            conn,
            peer_node_id: peer_id,
            peer_addr: TransportAddr::Iroh(peer_addr_bytes),
            connected: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            recv_queue: std::sync::Arc::new(std::sync::Mutex::new(VecDeque::new())),
            prefetching: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            owners: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1)),
            max_message_length: self.max_message_length,
        })
    }
}

#[cfg(feature = "iroh")]
#[async_trait::async_trait]
impl Transport for IrohTransport {
    type Connection = IrohConnection;
    type Listener = IrohListener;

    fn transport_type(&self) -> TransportType {
        TransportType::Iroh
    }

    async fn listen(&self, _addr: SocketAddr) -> Result<Self::Listener> {
        // Iroh uses QUIC which listens on UDP, not TCP
        // The endpoint is already bound in new()
        // We use the endpoint's accept method for incoming connections
        let bound_sockets = self.endpoint.bound_sockets();
        let local_addr = bound_sockets
            .first()
            .copied()
            .ok_or_else(|| anyhow::anyhow!("No bound sockets available"))?;
        Ok(IrohListener {
            endpoint: self.endpoint.clone(),
            local_addr,
            max_message_length: self.max_message_length,
        })
    }

    async fn connect(&self, addr: TransportAddr) -> Result<Self::Connection> {
        let public_key = match addr {
            TransportAddr::Iroh(key) => {
                // Convert public key bytes to Iroh PublicKey
                // PublicKey is 32 bytes
                if key.len() != 32 {
                    return Err(anyhow::anyhow!(
                        "Invalid Iroh public key length: expected 32 bytes, got {}",
                        key.len()
                    ));
                }
                let mut key_bytes = [0u8; 32];
                key_bytes.copy_from_slice(&key[..32]);
                PublicKey::from_bytes(&key_bytes)
                    .map_err(|e| anyhow::anyhow!("Invalid Iroh public key: {e}"))?
            }
            _ => {
                return Err(anyhow::anyhow!(
                    "Iroh transport can only connect to Iroh addresses"
                ));
            }
        };

        // Create endpoint address - can convert directly from PublicKey
        let endpoint_addr: EndpointAddr = public_key.into();

        // Dial peer using endpoint
        // ALPN identifier for Bitcoin protocol over Iroh
        let conn = self.endpoint.connect(endpoint_addr, IROH_ALPN).await?;

        // Get peer's public key from connection
        let peer_id = conn.remote_id();
        let peer_addr_bytes = peer_id.as_bytes().to_vec();

        Ok(IrohConnection {
            conn,
            peer_node_id: peer_id,
            peer_addr: TransportAddr::Iroh(peer_addr_bytes),
            connected: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            recv_queue: std::sync::Arc::new(std::sync::Mutex::new(VecDeque::new())),
            prefetching: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            owners: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1)),
            max_message_length: self.max_message_length,
        })
    }
}

/// Iroh listener implementation
#[cfg(feature = "iroh")]
pub struct IrohListener {
    endpoint: Endpoint,
    local_addr: SocketAddr,
    max_message_length: usize,
}

#[cfg(feature = "iroh")]
#[async_trait::async_trait]
impl TransportListener for IrohListener {
    type Connection = IrohConnection;

    async fn accept(&mut self) -> Result<(Self::Connection, TransportAddr)> {
        // Accept incoming Iroh connection
        // accept() returns Accept<'_> which yields Option<Incoming>
        let accept_future = self.endpoint.accept();
        let incoming = accept_future
            .await
            .ok_or_else(|| anyhow::anyhow!("Accept stream ended"))?;

        // Accept the incoming connection - returns Accepting future
        let accepting = incoming.accept()?;

        // Await connection establishment
        let conn = accepting.await?;

        // Get peer's endpoint ID from connection
        let peer_id = conn.remote_id();

        // Extract peer node_id from connection (can also use conn.remote_id() after connection)
        let peer_node_id = peer_id; // Already have it from connecting.id()
        let peer_addr = TransportAddr::Iroh(peer_node_id.as_bytes().to_vec());

        debug!(
            "Iroh connection accepted - peer endpoint ID: {}",
            peer_node_id
        );

        Ok((
            IrohConnection {
                conn,
                peer_node_id,
                peer_addr: peer_addr.clone(),
                connected: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
                recv_queue: std::sync::Arc::new(std::sync::Mutex::new(VecDeque::new())),
                prefetching: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                owners: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(1)),
                max_message_length: self.max_message_length,
            },
            peer_addr,
        ))
    }

    fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.local_addr)
    }
}

/// Iroh connection implementation
#[cfg(feature = "iroh")]
pub struct IrohConnection {
    conn: Connection,
    peer_node_id: EndpointId,
    peer_addr: TransportAddr,
    connected: std::sync::Arc<std::sync::atomic::AtomicBool>,
    max_message_length: usize,
    /// Buffered messages from additional incoming uni streams (multi-stream QUIC).
    recv_queue: std::sync::Arc<std::sync::Mutex<VecDeque<Vec<u8>>>>,
    prefetching: std::sync::Arc<std::sync::atomic::AtomicBool>,
    owners: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(feature = "iroh")]
impl IrohConnection {
    fn queued_bytes(queue: &VecDeque<Vec<u8>>) -> usize {
        queue.iter().map(Vec::len).sum()
    }

    fn release_queued(&self) {
        let mut queue = self.recv_queue.lock().unwrap_or_else(|e| e.into_inner());
        for data in queue.drain(..) {
            if !data.is_empty() {
                crate::network::peer::release_frame_budget(data.len());
            }
        }
    }

    async fn read_message_from_stream(
        mut stream: iroh::endpoint::RecvStream,
        max_message_length: usize,
    ) -> Result<Vec<u8>> {
        let mut len_bytes = [0u8; 4];
        match tokio::time::timeout(
            crate::network::peer::FRAME_READ_TIMEOUT,
            stream.read_exact(&mut len_bytes),
        )
        .await
        {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => return Err(anyhow::anyhow!("length read timed out")),
        }
        let len = u32::from_be_bytes(len_bytes) as usize;

        if len == 0 {
            return Ok(Vec::new());
        }

        if len > max_message_length {
            return Err(anyhow::anyhow!(
                "Message too large: {len} bytes (max: {max_message_length} bytes)"
            ));
        }

        // Command is unknown until the payload is read, so use the non-block budget.
        if !crate::network::peer::reserve_transport_frame(len, false).await {
            return Err(anyhow::anyhow!("receive queue is full"));
        }
        let mut budget = crate::network::peer::RxBudgetGuard::new(len);

        let mut buffer = vec![0u8; len];
        let read = tokio::time::timeout(
            crate::network::peer::FRAME_READ_TIMEOUT,
            stream.read_exact(&mut buffer),
        )
        .await;
        if !matches!(read, Ok(Ok(_))) {
            return Err(anyhow::anyhow!("payload read timed out or failed"));
        }
        budget.disarm();
        Ok(buffer)
    }

    fn kick_prefetch(&self) {
        if self
            .prefetching
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return;
        }
        let conn = self.conn.clone();
        let recv_queue = std::sync::Arc::clone(&self.recv_queue);
        let connected = std::sync::Arc::clone(&self.connected);
        let prefetching = std::sync::Arc::clone(&self.prefetching);
        let max_message_length = self.max_message_length;
        tokio::spawn(async move {
            Self::prefetch_ready_streams(conn, recv_queue, connected, max_message_length).await;
            prefetching.store(false, std::sync::atomic::Ordering::Release);
        });
    }

    async fn prefetch_ready_streams(
        conn: Connection,
        recv_queue: std::sync::Arc<std::sync::Mutex<VecDeque<Vec<u8>>>>,
        connected: std::sync::Arc<std::sync::atomic::AtomicBool>,
        max_message_length: usize,
    ) {
        const PREFETCH_CAP: usize = 32;
        let byte_cap = max_message_length.saturating_mul(2);
        while let Ok(Ok(stream)) =
            tokio::time::timeout(std::time::Duration::from_millis(0), conn.accept_uni()).await
        {
            if !connected.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            {
                let queue = recv_queue.lock().unwrap_or_else(|e| e.into_inner());
                if queue.len() >= PREFETCH_CAP || Self::queued_bytes(&queue) >= byte_cap {
                    break;
                }
            }
            match Self::read_message_from_stream(stream, max_message_length).await {
                Ok(data) if data.is_empty() => {
                    connected.store(false, std::sync::atomic::Ordering::Relaxed);
                    break;
                }
                Ok(data) => {
                    let mut queue = recv_queue.lock().unwrap_or_else(|e| e.into_inner());
                    if !connected.load(std::sync::atomic::Ordering::Relaxed)
                        || Self::queued_bytes(&queue).saturating_add(data.len()) > byte_cap
                    {
                        crate::network::peer::release_frame_budget(data.len());
                        break;
                    }
                    queue.push_back(data);
                }
                Err(e) => {
                    debug!("Iroh prefetch stream read error: {e}");
                    break;
                }
            }
        }
    }
}

#[cfg(feature = "iroh")]
impl Drop for IrohConnection {
    fn drop(&mut self) {
        if self
            .owners
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst)
            == 1
        {
            self.connected
                .store(false, std::sync::atomic::Ordering::SeqCst);
            self.release_queued();
        }
    }
}

#[cfg(feature = "iroh")]
#[async_trait::async_trait]
impl TransportConnection for IrohConnection {
    async fn send(&mut self, data: &[u8]) -> Result<()> {
        if !self.connected.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(anyhow::anyhow!("Connection closed"));
        }

        // Open a new QUIC stream for sending data
        let mut stream = self.conn.open_uni().await?;

        // Write length prefix (4 bytes, big-endian)
        let len = data.len() as u32;
        stream.write_all(&len.to_be_bytes()).await?;

        // Write data
        stream.write_all(data).await?;
        stream.finish()?;

        Ok(())
    }

    /// Send data on a specific channel stream (opens a dedicated uni stream per message).
    async fn send_on_channel(&mut self, _channel_id: Option<u32>, data: &[u8]) -> Result<()> {
        self.send(data).await
    }

    async fn recv(&mut self) -> Result<Vec<u8>> {
        if !self.connected.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(Vec::new()); // Graceful close
        }

        let queued = self
            .recv_queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front();
        if let Some(data) = queued {
            // Return the finished message before any further stream read.
            self.kick_prefetch();
            return Ok(data);
        }

        let stream = match self.conn.accept_uni().await {
            Ok(stream) => stream,
            Err(e) => {
                self.connected
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                return Err(anyhow::anyhow!("Failed to accept stream: {e}"));
            }
        };

        let data = Self::read_message_from_stream(stream, self.max_message_length).await?;
        if data.is_empty() {
            self.connected
                .store(false, std::sync::atomic::Ordering::Relaxed);
            return Ok(Vec::new());
        }

        // Return the finished message before prefetching the next stream.
        self.kick_prefetch();
        Ok(data)
    }

    fn peer_addr(&self) -> TransportAddr {
        self.peer_addr.clone()
    }

    fn is_connected(&self) -> bool {
        self.connected.load(std::sync::atomic::Ordering::Relaxed)
            && self.conn.close_reason().is_none()
    }

    async fn close(&mut self) -> Result<()> {
        if self.connected.load(std::sync::atomic::Ordering::Relaxed) {
            self.conn.close(0u32.into(), b"Connection closed");
            self.connected
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
        self.release_queued();
        Ok(())
    }

    fn try_clone_connection(&self) -> Option<Box<dyn TransportConnection>> {
        self.owners
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Some(Box::new(Self {
            conn: self.conn.clone(),
            peer_node_id: self.peer_node_id,
            peer_addr: self.peer_addr.clone(),
            connected: std::sync::Arc::clone(&self.connected),
            max_message_length: self.max_message_length,
            recv_queue: std::sync::Arc::clone(&self.recv_queue),
            prefetching: std::sync::Arc::clone(&self.prefetching),
            owners: std::sync::Arc::clone(&self.owners),
        }))
    }

    fn recv_accounts_rx(&self) -> bool {
        true
    }
}

#[cfg(all(test, feature = "iroh"))]
mod tests {
    use super::*;
    use crate::network::transport::{Transport, TransportConnection, TransportListener};
    use std::time::Duration;

    #[tokio::test]
    #[serial_test::serial(peer_rx)]
    async fn recv_returns_a_finished_message_before_a_stalled_prefetch() {
        let server = IrohTransport::without_relays().await.unwrap();
        let client = IrohTransport::without_relays().await.unwrap();
        let server_id = server.node_id();
        let mut listener = server.listen("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let direct_addr = listener.local_addr().unwrap();

        let server_task = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let first = tokio::time::timeout(Duration::from_secs(2), conn.recv())
                .await
                .expect("finished message must return before a stalled stream")
                .unwrap();
            first
        });

        let client_conn = tokio::time::timeout(
            Duration::from_secs(10),
            client.connect_direct(server_id, direct_addr),
        )
        .await
        .unwrap()
        .unwrap();
        let payload = vec![7u8; 32];
        let mut client_conn = client_conn;
        client_conn.send(&payload).await.unwrap();

        // Open a second uni stream that advertises a body and then stalls.
        let mut stalled = client_conn.conn.open_uni().await.unwrap();
        stalled.write_all(&64u32.to_be_bytes()).await.unwrap();

        let first = tokio::time::timeout(Duration::from_secs(3), server_task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first, payload);
        crate::network::peer::release_frame_budget(first.len());
        drop(stalled);
    }

    async fn wait_for_rx(pred: impl Fn(usize) -> bool, timeout: Duration) -> usize {
        let start = std::time::Instant::now();
        loop {
            let now = crate::network::parse_offload::peer_rx_bytes();
            if pred(now) {
                return now;
            }
            if start.elapsed() > timeout {
                panic!("peer RX bytes stayed at {now}");
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    #[serial_test::serial(peer_rx)]
    async fn drop_releases_rx_budget_held_by_a_prefetched_frame() {
        let server = IrohTransport::without_relays().await.unwrap();
        let client = IrohTransport::without_relays().await.unwrap();
        let server_id = server.node_id();
        let mut listener = server.listen("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let direct_addr = listener.local_addr().unwrap();

        let accept = tokio::spawn(async move { listener.accept().await.unwrap().0 });
        let mut client_conn = tokio::time::timeout(
            Duration::from_secs(10),
            client.connect_direct(server_id, direct_addr),
        )
        .await
        .unwrap()
        .unwrap();
        let mut server_conn = tokio::time::timeout(Duration::from_secs(5), accept)
            .await
            .unwrap()
            .unwrap();
        let write_half = server_conn.try_clone_connection().expect("iroh clones");

        let first = vec![7u8; 32];
        let second = vec![8u8; 48];
        let before = crate::network::parse_offload::peer_rx_bytes();
        client_conn.send(&first).await.unwrap();
        let got = tokio::time::timeout(Duration::from_secs(3), server_conn.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got, first);

        client_conn.send(&second).await.unwrap();
        // Keep prefetch alive after the second frame is queued.
        let mut stalled = client_conn.conn.open_uni().await.unwrap();
        stalled.write_all(&64u32.to_be_bytes()).await.unwrap();
        wait_for_rx(
            |now| now >= before + first.len() + second.len() + 64,
            Duration::from_secs(3),
        )
        .await;

        drop(write_half);
        drop(server_conn);
        crate::network::peer::release_frame_budget(first.len());
        drop(stalled);
        wait_for_rx(|now| now <= before, Duration::from_secs(3)).await;
        assert_eq!(crate::network::parse_offload::peer_rx_bytes(), before);
    }

    #[tokio::test]
    #[serial_test::serial(peer_rx)]
    async fn shutdown_releases_rx_budget_reserved_for_an_unfinished_iroh_payload() {
        let server = IrohTransport::without_relays().await.unwrap();
        let client = IrohTransport::without_relays().await.unwrap();
        let server_id = server.node_id();
        let mut listener = server.listen("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let direct_addr = listener.local_addr().unwrap();

        let accept = tokio::spawn(async move { listener.accept().await.unwrap() });
        let mut client_conn = tokio::time::timeout(
            Duration::from_secs(10),
            client.connect_direct(server_id, direct_addr),
        )
        .await
        .unwrap()
        .unwrap();
        let (conn, iroh_addr) = tokio::time::timeout(Duration::from_secs(5), accept)
            .await
            .unwrap()
            .unwrap();

        let (message_tx, _message_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut peer = crate::network::peer::Peer::from_transport_connection(
            conn,
            "127.0.0.1:0".parse().unwrap(),
            iroh_addr,
            message_tx,
        );

        let before = crate::network::parse_offload::peer_rx_bytes();
        let mut stalled = client_conn.conn.open_uni().await.unwrap();
        stalled.write_all(&32u32.to_be_bytes()).await.unwrap();
        wait_for_rx(|now| now >= before + 32, Duration::from_secs(2)).await;

        peer.shutdown_connection();
        wait_for_rx(|now| now <= before, Duration::from_secs(2)).await;
        assert_eq!(crate::network::parse_offload::peer_rx_bytes(), before);
        drop(stalled);
    }
}

// Placeholder implementation when Iroh feature is disabled
#[cfg(not(feature = "iroh"))]
pub struct IrohTransport;

#[cfg(not(feature = "iroh"))]
impl IrohTransport {
    pub async fn new() -> Result<Self> {
        Err(anyhow::anyhow!("Iroh transport requires 'iroh' feature"))
    }
}
